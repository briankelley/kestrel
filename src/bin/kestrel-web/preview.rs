//! On-demand JPEG previews. Authenticate and authorize each poll before calling
//! jpeg(). A camera has at most one decoder and a single replaceable frame.
use anyhow::{ensure, Context, Result};
use gst::prelude::*;
use kestrel_wall::{model::Config, stream};
use std::{
    fs::File,
    os::fd::AsRawFd,
    sync::{Arc, Mutex, Weak},
    thread,
    time::{Duration, Instant},
};

const IDLE: Duration = Duration::from_secs(10);
const STALE: Duration = Duration::from_secs(2);
const STALLED: Duration = Duration::from_secs(12);
const RETRY: Duration = Duration::from_secs(10);
const MAX_JPEG: usize = 2 * 1024 * 1024;

enum State {
    Idle,
    Running,
    Retry(Instant),
    Refused,
}

struct Slot {
    state: State,
    requested: Instant,
    frame: Option<(Instant, Arc<Vec<u8>>)>,
}

pub struct Previews {
    config: Arc<Config>,
    // None means live. Some always means offline, even if a file is missing.
    samples: Option<Vec<Option<Arc<File>>>>,
    slots: Vec<Arc<Mutex<Slot>>>,
}

impl Previews {
    pub fn new(config: Arc<Config>, samples: Option<Vec<Option<File>>>) -> Self {
        let slots = config
            .camera
            .iter()
            .map(|_| {
                Arc::new(Mutex::new(Slot {
                    state: State::Idle,
                    requested: Instant::now(),
                    frame: None,
                }))
            })
            .collect();
        // Archive::sample_file already pinned and validated these descriptors.
        let samples = samples.map(|files| files.into_iter().map(|f| f.map(Arc::new)).collect());
        Self {
            config,
            samples,
            slots,
        }
    }

    pub fn jpeg(&self, camera: usize) -> Result<Option<Arc<Vec<u8>>>> {
        let slot = self.slots.get(camera).context("Unknown camera")?;
        let shared = Arc::downgrade(slot);
        let mut slot = slot
            .lock()
            .map_err(|_| anyhow::anyhow!("Preview unavailable"))?;
        slot.requested = Instant::now();
        match slot.state {
            State::Running => {
                return Ok(slot
                    .frame
                    .as_ref()
                    .filter(|(at, _)| at.elapsed() < STALE)
                    .map(|(_, jpeg)| Arc::clone(jpeg)));
            }
            State::Refused => anyhow::bail!("Camera rejected preview credentials"),
            State::Retry(at) if slot.requested < at => return Ok(None),
            _ => (),
        }
        let sample = self
            .samples
            .as_ref()
            .map(|files| {
                files
                    .get(camera)
                    .cloned()
                    .flatten()
                    .context("Preview sample unavailable")
            })
            .transpose()?;
        let cfg = self.config.clone();
        // Hold the slot lock through spawn so concurrent requests cannot start
        // another worker. All media operations, including shutdown, run off it.
        thread::Builder::new()
            .name(format!("preview-{camera}"))
            .spawn(move || {
                let codec = &cfg.camera[camera].codec;
                let hardware = gst::ElementFactory::find(&format!("nv{codec}dec")).is_some()
                    && gst::ElementFactory::find("cudadownload").is_some();
                let state = try_decoders(hardware, |hw| {
                    run(&cfg, camera, sample.as_deref(), &shared, hw)
                })
                .unwrap_or_else(|_| State::Retry(Instant::now() + RETRY));
                if let Some(slot) = shared.upgrade() {
                    if let Ok(mut slot) = slot.lock() {
                        slot.frame = None;
                        slot.state = state;
                    }
                }
            })?;
        slot.state = State::Running;
        Ok(None)
    }
}

// Fall back once, after the failed pipeline has shut down. A refused login,
// disconnected camera or idle viewer must not trigger a second connection.
fn try_decoders(hardware: bool, mut run: impl FnMut(bool) -> Result<State>) -> Result<State> {
    if hardware {
        if let Ok(state) = run(true) {
            return Ok(state);
        }
    }
    run(false)
}

struct Pipeline(gst::Pipeline);
impl Drop for Pipeline {
    fn drop(&mut self) {
        let _ = self.0.set_state(gst::State::Null);
    }
}

fn run(
    cfg: &Config,
    camera: usize,
    sample: Option<&File>,
    shared: &Weak<Mutex<Slot>>,
    hardware: bool,
) -> Result<State> {
    let cam = &cfg.camera[camera];
    let codec = match cam.codec.as_str() {
        "h264" => "h264",
        "h265" => "h265",
        _ => anyhow::bail!("Unsupported preview codec"),
    };
    let input = if sample.is_some() {
        "filesrc name=source ! qtdemux name=m m.video_0 ! queue max-size-buffers=4".to_owned()
    } else {
        stream::input(cam, false)
    };
    let decode = if hardware {
        // Avoid downloading high resolution frames the web viewer never sees.
        format!(
            "nv{codec}dec{} ! video/x-raw(memory:CUDAMemory) ! \
            videorate max-rate=4 ! video/x-raw(memory:CUDAMemory) ! cudadownload ! video/x-raw",
            stream::low_delay(codec),
        )
    } else {
        format!("avdec_{codec} max-threads=2 ! videorate max-rate=4")
    };
    // JPEG clients assume square pixels. Override incorrect camera metadata
    // before fitting both dimensions into the bounding box.
    let aspect = if cam.force_square_pixels {
        r#"capssetter caps="video/x-raw,pixel-aspect-ratio=1/1" ! "#
    } else {
        ""
    };
    let desc = format!(
        "{input} ! {codec}parse name=parsed ! {decode} ! {aspect}videoconvertscale add-borders=false ! \
         video/x-raw,width=[1,960],height=[1,960],pixel-aspect-ratio=1/1,format=I420 ! \
         jpegenc quality=76 ! fakesink name=preview sync={} signal-handoffs=true enable-last-sample=false",
        sample.is_some(),
    );
    let pipe = Pipeline(
        gst::parse_launch(&desc)?
            .downcast::<gst::Pipeline>()
            .ok()
            .context("Missing preview pipeline")?,
    );
    let source = pipe.0.by_name("source").context("Missing preview input")?;
    if let Some(file) = sample {
        source.set_property("location", format!("/proc/self/fd/{}", file.as_raw_fd()));
    } else {
        stream::configure(&source, cfg, cam);
        stream::wait_for_keyframe(&pipe.0.by_name("parsed").context("Missing parser")?)?;
    }
    let sink = pipe.0.by_name("preview").context("Missing preview sink")?;
    let target = shared.clone();
    sink.connect("handoff", false, move |values| {
        let slot = target.upgrade()?;
        let buffer = values.get(1)?.get::<gst::Buffer>().ok()?;
        if (1..=MAX_JPEG).contains(&buffer.size()) {
            let jpeg = Arc::new(buffer.map_readable().ok()?.to_vec());
            slot.lock().ok()?.frame = Some((Instant::now(), jpeg));
        }
        None
    });
    let bus = pipe.0.bus().context("Missing preview bus")?;
    let start = Instant::now();
    let mut looped = start;
    let playing = stream::play(&pipe.0);
    loop {
        // A synchronous state change can fail after posting an authorization
        // error. Check the bus before treating it as a retryable failure.
        if let Some(msg) = bus.timed_pop(gst::ClockTime::from_mseconds(150)) {
            match msg.view() {
                gst::MessageView::Error(e)
                    if e.error().matches(gst::ResourceError::NotAuthorized) =>
                {
                    return Ok(State::Refused)
                }
                gst::MessageView::Error(e)
                    if msg.src() == Some(source.upcast_ref())
                        && e.error().is::<gst::ResourceError>() =>
                {
                    return Ok(State::Retry(Instant::now() + RETRY));
                }
                gst::MessageView::Error(_) => anyhow::bail!("Preview failed"),
                gst::MessageView::Eos(_) if sample.is_some() => {
                    thread::sleep(Duration::from_millis(250).saturating_sub(looped.elapsed()));
                    looped = Instant::now();
                    pipe.0.seek_simple(
                        gst::SeekFlags::FLUSH | gst::SeekFlags::KEY_UNIT,
                        gst::ClockTime::ZERO,
                    )?;
                }
                gst::MessageView::Eos(_) => return Ok(State::Retry(Instant::now() + RETRY)),
                _ => (),
            }
        } else {
            ensure!(playing.is_ok(), "Preview could not start");
        }
        let Some(slot) = shared.upgrade() else {
            return Ok(State::Idle);
        };
        let slot = slot
            .lock()
            .map_err(|_| anyhow::anyhow!("Preview unavailable"))?;
        if slot.requested.elapsed() >= IDLE {
            return Ok(State::Idle);
        }
        ensure!(
            slot.frame
                .as_ref()
                .map_or(start, |v| v.0.max(start))
                .elapsed()
                < STALLED,
            "Preview stalled"
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{fs, path::Path};

    #[test]
    fn only_hardware_failures_retry_once_in_software() -> Result<()> {
        let mut attempts = Vec::new();
        let result = try_decoders(true, |hw| {
            attempts.push(hw);
            ensure!(!hw, "Unsupported decoder");
            Ok(State::Idle)
        })?;
        assert!(matches!(result, State::Idle));
        assert_eq!(attempts, [true, false]);
        for state in [State::Refused, State::Idle, State::Retry(Instant::now())] {
            let mut value = Some(state);
            try_decoders(true, |hw| {
                assert!(hw);
                Ok(value.take().unwrap())
            })?;
        }
        let mut attempts = 0;
        assert!(try_decoders(false, |hw| {
            assert!(!hw);
            attempts += 1;
            anyhow::bail!("Software decoding failed")
        })
        .is_err());
        assert_eq!(attempts, 1);
        Ok(())
    }

    #[test]
    fn offline_samples_never_fall_back_to_a_camera() -> Result<()> {
        let cfg = Arc::new(Config::load(Path::new("cameras.example.toml"))?);
        for samples in [vec![], vec![None]] {
            let previews = Previews::new(cfg.clone(), Some(samples));
            assert!(previews.jpeg(0).is_err());
            assert!(previews.jpeg(usize::MAX).is_err());
            assert!(matches!(
                previews.slots[0].lock().unwrap().state,
                State::Idle
            ));
        }
        Ok(())
    }

    #[test]
    fn share_current_frame_but_suppress_stale_and_refused_inputs() -> Result<()> {
        let cfg = Arc::new(Config::load(Path::new("cameras.example.toml"))?);
        let previews = Previews::new(cfg, Some(vec![]));
        let slot = &previews.slots[0];
        let frame = Arc::new(vec![1, 2]);
        {
            let mut slot = slot.lock().unwrap();
            slot.state = State::Running;
            slot.frame = Some((Instant::now(), frame.clone()));
        }
        assert!(Arc::ptr_eq(&previews.jpeg(0)?.unwrap(), &frame));
        slot.lock().unwrap().frame = Some((Instant::now() - STALE, frame));
        assert!(previews.jpeg(0)?.is_none());
        slot.lock().unwrap().state = State::Retry(Instant::now() + RETRY);
        assert!(previews.jpeg(0)?.is_none());
        slot.lock().unwrap().state = State::Refused;
        assert!(previews.jpeg(0).is_err());
        assert!(matches!(slot.lock().unwrap().state, State::Refused));
        Ok(())
    }

    #[test]
    fn sample_previews_correct_pixel_aspect_and_pin_files() -> Result<()> {
        gst::init()?;
        let dir = tempfile::tempdir()?;
        let sample = dir.path().join("sample.mp4");
        let fixture = Pipeline(
            gst::parse_launch(
                "videotestsrc num-buffers=8 ! video/x-raw,format=I420,width=352,height=288,pixel-aspect-ratio=12/11,framerate=8/1 ! \
                 x264enc tune=zerolatency speed-preset=ultrafast ! h264parse ! mp4mux ! filesink name=output",
            )?.downcast::<gst::Pipeline>().unwrap(),
        );
        fixture
            .0
            .by_name("output")
            .unwrap()
            .set_property("location", sample.to_str().unwrap());
        fixture.0.set_state(gst::State::Playing)?;
        let msg = fixture
            .0
            .bus()
            .unwrap()
            .timed_pop_filtered(
                gst::ClockTime::from_seconds(5),
                &[gst::MessageType::Eos, gst::MessageType::Error],
            )
            .context("Sample encoding timed out")?;
        assert_eq!(msg.type_(), gst::MessageType::Eos);
        drop(fixture);

        let mut cfg = Config::load(Path::new("cameras.example.toml"))?;
        for (i, cam) in cfg.camera.iter_mut().take(2).enumerate() {
            cam.codec = "h264".into();
            cam.force_square_pixels = i == 1;
        }
        let previews = Previews::new(
            Arc::new(cfg),
            Some(vec![Some(File::open(&sample)?), Some(File::open(&sample)?)]),
        );
        fs::rename(&sample, dir.path().join("original.mp4"))?;
        fs::write(&sample, b"replacement")?;
        for (camera, width) in [384, 352].into_iter().enumerate() {
            let deadline = Instant::now() + Duration::from_secs(8);
            let jpeg = loop {
                if let Some(frame) = previews.jpeg(camera)? {
                    break frame;
                }
                ensure!(Instant::now() < deadline, "No sample JPEG");
                thread::sleep(Duration::from_millis(30));
            };
            assert!(jpeg.starts_with(&[0xff, 0xd8]) && jpeg.ends_with(&[0xff, 0xd9]));
            // jpegenc produces baseline JPEG. Check the SOF0 header's height and width.
            let sof = jpeg
                .windows(9)
                .find(|w| w.starts_with(&[0xff, 0xc0]))
                .context("Missing SOF0")?;
            assert_eq!(u16::from_be_bytes([sof[5], sof[6]]), 288);
            assert_eq!(u16::from_be_bytes([sof[7], sof[8]]), width);
        }
        Ok(())
    }
}
