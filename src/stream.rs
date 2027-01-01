//! Shared RTSP setup for the viewer and the independent recorder.
use crate::model::{Camera, Config};
use gst::prelude::*;

fn libav_notice(version: &str) -> Option<&'static str> {
    // gst-libav 1.24.2 fixed packet disposal in avviddec (GStreamer !6545).
    // A distribution may have backported the fix without changing this tag.
    matches!(version, "1.24.0" | "1.24.1").then_some(
        "Software decoding may use more memory over time. Check for gst-libav 1.24.2 or newer.",
    )
}

pub fn software_notice() -> Option<&'static str> {
    static NOTICE: std::sync::OnceLock<Option<&'static str>> = std::sync::OnceLock::new();
    *NOTICE.get_or_init(|| {
        let plugin = gst::Registry::get().find_plugin("libav")?;
        libav_notice(&plugin.version())
    })
}

/// Each live camera gets its own pool. Do not let libav create a worker
/// for every CPU on every feed. Warn once, even on repeated reconnects.
pub fn software_live(codec: &str) -> String {
    static CHECK: std::sync::Once = std::sync::Once::new();
    CHECK.call_once(|| {
        if let Some(message) = software_notice() {
            eprintln!("{message}");
        }
    });
    format!("avdec_{codec} max-threads=2")
}

/// Some NVDEC plugins support the codec but predate the latency option.
/// Inspect the class without allocating a decoder for every camera.
pub fn low_delay(codec: &str) -> &'static str {
    let supported = gst::ElementFactory::find(&format!("nv{codec}dec"))
        .and_then(|factory| factory.load().ok())
        .and_then(|factory| glib::Class::<gst::Element>::from_type(factory.element_type()))
        .and_then(|class| class.find_property("max-display-delay"))
        .is_some_and(|prop| prop.flags().contains(glib::ParamFlags::WRITABLE));
    if supported {
        " max-display-delay=0"
    } else {
        ""
    }
}

/// Drop-only sampling cannot negotiate a fixed 3 fps output from slower
/// cameras. Prefer 3 fps, then allow the input rate down to one frame per
/// 30 seconds. Accepting 0/1 would let variable-rate feeds bypass sampling.
pub fn motion_caps(cuda: bool) -> String {
    let raw = if cuda {
        "video/x-raw(memory:CUDAMemory)"
    } else {
        "video/x-raw"
    };
    format!("{raw},framerate=3/1;{raw},framerate=[1/30,3/1]")
}

/// Live detection and recorded motion tests must sample the same grid.
/// Two-tap scaling can fill a cell from just four source pixels, turning
/// fine texture flicker into motion. Scale the filter with the reduction
/// ratio, keeping the Lanczos window short to preserve thin moving edges
/// and limit the cost on high-resolution sources.
pub fn motion_grid() -> String {
    use crate::zones::{HEIGHT, WIDTH};
    format!(
        "videoscale method=lanczos envelope=1.25 sharpness=1.5 add-borders=false ! \
         video/x-raw,width={WIDTH},height={HEIGHT} ! videoconvert ! video/x-raw,format=GRAY8"
    )
}

/// The only interpolated values are a validated codec and fixed latency options.
/// Camera URLs and credentials go through GObject properties.
pub fn input(cam: &Camera, record: bool) -> String {
    let c = match cam.codec.as_str() {
        "h265" => "h265",
        _ => "h264",
    };
    let options = if record {
        // A reference picture can arrive two seconds ahead of its B
        // pictures at 1 fps. A shorter jitter window can rewrite valid
        // RTP times before either the detector or the muxer sees them.
        "latency=2500"
    } else {
        "latency=120 drop-on-latency=true"
    };
    format!("rtspsrc name=source protocols=tcp {options} tcp-timeout=5000000 ! application/x-rtp,media=video,encoding-name={} ! rtp{c}depay",c.to_ascii_uppercase())
}
pub fn configure(source: &gst::Element, config: &Config, cam: &Camera) {
    source.set_property("location", &cam.url);
    if !config.username.is_empty() {
        source.set_property("user-id", &config.username);
        source.set_property("user-pw", &config.password);
    }
}

pub fn play(pipeline: &gst::Pipeline) -> Result<gst::StateChangeSuccess, gst::StateChangeError> {
    start(pipeline, gst::State::Playing, Startup::Native, || true)
        .unwrap_or(Err(gst::StateChangeError))
}

/// Browser workers check demand immediately before opening the source.
/// None means the caller declined this transition.
pub fn play_if(
    pipeline: &gst::Pipeline,
    ready: impl FnOnce() -> bool,
) -> Option<Result<gst::StateChangeSuccess, gst::StateChangeError>> {
    start(pipeline, gst::State::Playing, Startup::Browser, ready)
}

/// Prepare a recording for seeking without playing its lead-in.
pub fn preroll(pipeline: &gst::Pipeline) -> Result<gst::StateChangeSuccess, gst::StateChangeError> {
    start(pipeline, gst::State::Paused, Startup::Native, || true)
        .unwrap_or(Err(gst::StateChangeError))
}

enum Startup {
    Native,
    Browser,
}

/// Give each decoder the process's existing CUDA context. On a multi-camera
/// wall, creating a CUDA context per input can serialize several seconds of
/// driver startup. Weak references let the final idle preview release the GPU.
fn start(
    pipeline: &gst::Pipeline,
    state: gst::State,
    startup: Startup,
    ready: impl FnOnce() -> bool,
) -> Option<Result<gst::StateChangeSuccess, gst::StateChangeError>> {
    use std::sync::Mutex;
    const CUDA: &str = "gst.cuda.context";
    static ACTIVE: Mutex<Vec<glib::WeakRef<gst::Pipeline>>> = Mutex::new(Vec::new());
    let transition = || ready().then(|| pipeline.set_state(state));
    let Ok(mut active) = ACTIVE.lock() else {
        return transition();
    };
    // A review pipeline may be restarted for every segment in a long event.
    active.retain(|p| p.upgrade().is_some_and(|live| &live != pipeline));
    let context = active
        .iter()
        .filter_map(|p| p.upgrade())
        .find_map(|p| p.context(CUDA));
    // Native playback serializes first-context creation. A browser worker
    // can block inside set_state even after its HTTP request has ended.
    // Release the registry before any such transition, accepting concurrent
    // context creation until the first successful worker registers one.
    let retained = (context.is_none() && matches!(startup, Startup::Native)).then_some(active);
    if let Some(context) = context {
        pipeline.set_context(&context);
    }
    let result = transition()?;
    if result.is_ok() && pipeline.context(CUDA).is_some() {
        if let Some(mut active) = retained.or_else(|| ACTIVE.lock().ok()) {
            active.push(pipeline.downgrade());
        }
    }
    Some(result)
}

/// Discard a buffer, buffer list or downstream event in a data probe.
/// The Rust 0.25 bindings already release the item. Handled tells native
/// GStreamer to stop forwarding it without attempting a second release.
pub const DISCARD_PROBE_DATA: gst::PadProbeReturn = gst::PadProbeReturn::Handled;

/// A live input can start partway through a group of pictures. Wait until a
/// clean access unit can be decoded independently before using it for video,
/// motion comparison or the first file. Subsequent delta frames pass unchanged.
pub fn wait_for_keyframe(parsed: &gst::Element) -> anyhow::Result<()> {
    use anyhow::Context;
    parsed
        .static_pad("src")
        .context("Missing parsed video")?
        .add_probe(gst::PadProbeType::BUFFER, |_, info| {
            if info.buffer().is_some_and(independent) {
                gst::PadProbeReturn::Remove
            } else {
                DISCARD_PROBE_DATA
            }
        })
        .context("Cannot monitor the first keyframe")?;
    Ok(())
}

fn independent(buffer: &gst::Buffer) -> bool {
    !buffer
        .flags()
        .intersects(gst::BufferFlags::DELTA_UNIT | gst::BufferFlags::CORRUPTED)
        && buffer.pts().is_some()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_stalled_browser_transition_cannot_block_another_camera() -> anyhow::Result<()> {
        use std::{
            sync::{mpsc, Mutex},
            thread,
            time::Duration,
        };
        gst::init()?;
        let fake = || {
            gst::parse::launch("fakesrc num-buffers=1 ! fakesink")
                .unwrap()
                .downcast::<gst::Pipeline>()
                .unwrap()
        };
        let first = fake();
        let (entered, wait) = mpsc::channel();
        let (release, resume) = mpsc::channel();
        let resume = Mutex::new(Some(resume));
        first.bus().unwrap().set_sync_handler(move |_, _| {
            if let Some(gate) = resume.lock().unwrap().take() {
                let _ = entered.send(());
                let _ = gate.recv_timeout(Duration::from_secs(10));
            }
            gst::BusSyncReply::Pass
        });
        let start = |pipeline: gst::Pipeline| {
            let playing = play_if(&pipeline, || true).unwrap();
            pipeline.set_state(gst::State::Null)?;
            playing
        };
        let stalled = thread::spawn(move || start(first));
        wait.recv_timeout(Duration::from_secs(5))?;
        let (finished, done) = mpsc::channel();
        let other = thread::spawn(move || finished.send(start(fake())));
        let result = done.recv_timeout(Duration::from_secs(2));
        release.send(())?;
        stalled.join().unwrap()?;
        other.join().unwrap().unwrap();
        result??;
        Ok(())
    }

    #[test]
    fn only_known_affected_software_plugin_releases_get_the_packet_notice() {
        for version in ["1.24.0", "1.24.1"] {
            assert!(libav_notice(version).is_some());
        }
        for version in ["1.22.8", "1.24.2", "1.24.10", "1.26.0", ""] {
            assert!(libav_notice(version).is_none());
        }
    }

    #[test]
    fn motion_sampler_keeps_slow_frames_and_limits_variable_rates() -> anyhow::Result<()> {
        gst::init()?;
        // videorate only needs timestamps. Exercise both memory features
        // without loading a CUDA device or allocating real video frames.
        for cuda in [false, true] {
            let memory = if cuda { "(memory:CUDAMemory)" } else { "" };
            let caps = motion_caps(cuda);
            for (advertised, actual) in [(0, 30u64), (1, 1), (2, 2), (3, 3), (30, 30)] {
                let pipe = gst::parse::launch(&format!(
                    "fakesrc num-buffers={actual} format=time sizetype=fixed sizemax=1 datarate={actual} ! \
                     video/x-raw{memory},format=GRAY8,width=1,height=1,framerate={advertised}/1 ! \
                     videorate name=rate drop-only=true ! {caps} ! fakesink sync=false"
                ))?.downcast::<gst::Pipeline>().unwrap();
                pipe.set_state(gst::State::Playing)?;
                let done = pipe.bus().unwrap().timed_pop_filtered(
                    gst::ClockTime::from_seconds(2),
                    &[gst::MessageType::Error, gst::MessageType::Eos],
                );
                let count = pipe.by_name("rate").unwrap().property::<u64>("out");
                pipe.set_state(gst::State::Null)?;
                assert!(done.is_some_and(|m| m.type_() == gst::MessageType::Eos));
                assert_eq!(count, actual.min(3), "{memory} at {advertised} fps");
            }
        }
        Ok(())
    }

    #[test]
    fn discarded_probe_data_is_released_once() -> anyhow::Result<()> {
        // GLib normally only logs an invalid release. Make it fatal in a
        // private process so other tests can run in parallel unchanged.
        if std::env::var("G_DEBUG").as_deref() != Ok("fatal-criticals") {
            let result = std::process::Command::new(std::env::current_exe()?)
                .args([
                    "--exact",
                    "stream::tests::discarded_probe_data_is_released_once",
                ])
                .env("G_DEBUG", "fatal-criticals")
                .output()?;
            let stdout = String::from_utf8_lossy(&result.stdout);
            assert!(
                result.status.success() && stdout.contains("1 passed;"),
                "{stdout}{}",
                String::from_utf8_lossy(&result.stderr)
            );
            return Ok(());
        }

        gst::init()?;
        let pad = gst::Pad::builder(gst::PadDirection::Sink)
            .chain_function(|_, _, _| Err(gst::FlowError::Error))
            .chain_list_function(|_, _, _| Err(gst::FlowError::Error))
            .event_function(|_, _, event| event.type_() != gst::EventType::Eos)
            .build();
        pad.set_active(true)?;
        assert!(pad.send_event(gst::event::StreamStart::new("test")));
        let segment = gst::FormattedSegment::<gst::ClockTime>::new();
        assert!(pad.send_event(gst::event::Segment::new(&segment)));
        pad.add_probe(gst::PadProbeType::DATA_DOWNSTREAM, |_, _| {
            DISCARD_PROBE_DATA
        })
        .unwrap();

        // No item should reach the rejecting sink, even after a discarded EOS.
        let eos = gst::event::Eos::new();
        assert!(pad.send_event(eos.clone()));
        assert!(eos.is_writable());
        let buffer = gst::Buffer::new();
        assert_eq!(pad.chain(buffer.clone()), Ok(gst::FlowSuccess::Ok));
        assert!(buffer.is_writable());
        let mut list = gst::BufferList::new();
        list.get_mut().unwrap().add(buffer);
        assert_eq!(pad.chain_list(list.clone()), Ok(gst::FlowSuccess::Ok));
        assert!(list.is_writable());
        pad.set_active(false)?;
        Ok(())
    }

    fn textured_frame(step: usize) -> Vec<u8> {
        let mut pixels = vec![128u8; 1920 * 1080 * 3 / 2];
        // At 1080p each detection cell covers 12 by 12 pixels.
        // Flicker just the central 2 by 2 on scattered cells.
        for y in (40..80).step_by(4) {
            for x in (10..150).step_by(4) {
                for row in [12 * y + 5, 12 * y + 6] {
                    let offset = 1920 * row + 12 * x + 5;
                    pixels[offset..offset + 2].fill([96, 160][step % 2]);
                }
            }
        }
        // Move a two-cell-wide silhouette on the final two checks.
        // Its contrast is just above the 24-level change cutoff.
        let x = 240 + step.saturating_sub(2) * 24;
        for row in 192..408 {
            let offset = row * 1920 + x;
            pixels[offset..offset + 24].fill(153);
        }
        pixels
    }

    #[test]
    fn motion_grid_rejects_fine_flicker_but_keeps_a_dim_moving_target() -> anyhow::Result<()> {
        use crate::changes::Sample;
        use crate::zones::Settings;
        use anyhow::Context;

        gst::init()?;
        let least_sensitive = Settings {
            sensitivity: 1,
            ..Settings::default()
        };
        for format in ["NV12", "I420"] {
            let grid = motion_grid();
            let pipe = gst::parse::launch(&format!(
                "appsrc name=source format=time caps=\"video/x-raw,format={format},\
                 width=1920,height=1080,framerate=3/1\" ! {grid} ! appsink name=out sync=false"
            ))?
            .downcast::<gst::Pipeline>()
            .unwrap();
            let input = pipe.by_name("source").unwrap();
            let output = pipe.by_name("out").unwrap();
            let run = || -> anyhow::Result<_> {
                pipe.set_state(gst::State::Playing)?;
                let mut frames = Vec::new();
                for step in 0..5 {
                    let mut frame = gst::Buffer::from_mut_slice(textured_frame(step));
                    frame
                        .get_mut()
                        .unwrap()
                        .set_pts(gst::ClockTime::from_mseconds(step as u64 * 333));
                    input
                        .emit_by_name::<gst::FlowReturn>("push-buffer", &[&frame])
                        .into_result()?;
                    let sample = output
                        .emit_by_name::<Option<gst::Sample>>(
                            "try-pull-sample",
                            &[&3_000_000_000u64],
                        )
                        .context("Missing detector image")?;
                    frames.push(
                        sample
                            .buffer()
                            .context("Missing detector buffer")?
                            .map_readable()?
                            .to_vec(),
                    );
                }
                Ok(frames)
            };
            let result = run();
            let stopped = pipe.set_state(gst::State::Null);
            let frames = result?;
            stopped?;
            let mut changes = Sample::default();
            for (n, pair) in frames.windows(2).enumerate() {
                assert!(changes.advance(&pair[0], &pair[1]));
                assert!(
                    (40..80).all(|y| (0..crate::zones::WIDTH).all(|x| !changes.changed_at(x, y)))
                );
                let score = changes.score(&least_sensitive);
                if n < 2 {
                    assert_eq!(score.changed, 0, "{format} flicker");
                }
                assert_eq!(score.triggered, n == 3, "{format} check {n}: {score:?}");
            }
        }
        Ok(())
    }

    #[test]
    fn keyframe_gate_rejects_mid_group_and_corrupt_starts() {
        gst::init().unwrap();
        let mut buffer = gst::Buffer::new();
        assert!(!independent(&buffer));
        buffer.get_mut().unwrap().set_pts(gst::ClockTime::ZERO);
        for flag in [gst::BufferFlags::DELTA_UNIT, gst::BufferFlags::CORRUPTED] {
            buffer.get_mut().unwrap().set_flags(flag);
            assert!(!independent(&buffer));
            buffer.get_mut().unwrap().unset_flags(flag);
        }
        assert!(independent(&buffer));
    }
    #[test]
    fn private_source_properties_and_independent_recording_latency() -> anyhow::Result<()> {
        gst::init()?;
        let camera = Camera {
            id: "a".into(),
            name: "Gate".into(),
            url: "rtsp://invalid.example/ ! fakesink".into(),
            codec: "h265".into(),
            force_square_pixels: false,
        };
        for record in [false, true] {
            let desc = input(&camera, record);
            assert!(!desc.contains("invalid.example"));
            assert!(desc.contains("rtph265depay"));
            let pipe = gst::parse::launch(&format!("{desc} ! fakesink"))?
                .downcast::<gst::Pipeline>()
                .unwrap();
            let source = pipe.by_name("source").unwrap();
            assert_eq!(
                source.property::<u32>("latency"),
                if record { 2500 } else { 120 }
            );
            assert_eq!(source.property::<bool>("drop-on-latency"), !record);
        }
        Ok(())
    }
}
