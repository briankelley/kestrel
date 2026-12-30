//! Browser playback derivatives live entirely in a sealed anonymous file.
use anyhow::{bail, ensure, Context, Result};
use gst::prelude::*;
use kestrel_wall::{model::Camera, mp4};
use nix::{
    fcntl::{fcntl, FcntlArg, SealFlag},
    sys::memfd::{memfd_create, MFdFlags},
};
use std::{
    fs::File,
    io::Seek,
    os::fd::AsRawFd,
    path::PathBuf,
    sync::atomic::{AtomicUsize, Ordering},
    time::{Duration, Instant},
};

const MAX_INPUT: u64 = 128 * 1024 * 1024;
const MAX_OUTPUT: usize = 16 * 1024 * 1024;
const MAX_SECONDS: f64 = 30.;
pub const TIMEOUT: Duration = Duration::from_secs(20);
const SOFTWARE: &str =
    "x264enc bitrate=1800 key-int-max=30 speed-preset=veryfast tune=zerolatency threads=2";

fn descriptor(file: &File) -> PathBuf {
    PathBuf::from(format!("/proc/self/fd/{}", file.as_raw_fd()))
}

fn movie_seconds(file: &File) -> Option<f64> {
    Some(mp4::duration(file).ok()??.as_secs_f64())
}

fn anonymous_file() -> Result<File> {
    Ok(File::from(memfd_create(
        "kestrel-playback",
        MFdFlags::MFD_CLOEXEC | MFdFlags::MFD_ALLOW_SEALING,
    )?))
}

// Finish all potentially blocking source I/O under the ordinary bounded
// reader quota before taking the sole hardware converter. Stop between
// blocks when the client leaves, including after a delayed read returns.
pub(super) fn snapshot(input: &File, active: impl Fn() -> bool) -> Result<File> {
    snapshot_up_to(input, MAX_INPUT, active)
}

pub(super) fn snapshot_up_to(input: &File, limit: u64, active: impl Fn() -> bool) -> Result<File> {
    use std::{io::Write, os::unix::fs::FileExt};
    let meta = input.metadata()?;
    ensure!(
        meta.is_file() && (1..=MAX_INPUT.min(limit)).contains(&meta.len()),
        "Invalid clip size"
    );
    let mut output = anonymous_file()?;
    let mut block = vec![0; 64 * 1024];
    let mut offset = 0;
    while offset < meta.len() {
        ensure!(active(), "Conversion expired");
        let n = (meta.len() - offset).min(block.len() as u64) as usize;
        input.read_exact_at(&mut block[..n], offset)?;
        output.write_all(&block[..n])?;
        offset += n as u64;
    }
    ensure!(active(), "Conversion expired");
    output.rewind()?;
    fcntl(
        &output,
        FcntlArg::F_ADD_SEALS(
            SealFlag::F_SEAL_SHRINK
                | SealFlag::F_SEAL_GROW
                | SealFlag::F_SEAL_WRITE
                | SealFlag::F_SEAL_SEAL,
        ),
    )?;
    Ok(output)
}

pub fn convert(
    input: &File,
    cam: &Camera,
    deadline: Instant,
    active: impl Fn() -> bool,
) -> Result<File> {
    ensure!(Instant::now() < deadline, "Conversion timed out");
    let meta = input.metadata()?;
    ensure!(
        meta.is_file() && (1..=MAX_INPUT).contains(&meta.len()),
        "Invalid clip size"
    );
    let seconds = movie_seconds(input).context("Missing clip duration")?;
    ensure!(seconds <= MAX_SECONDS, "Clip too long");
    let fallback = match cam.codec.as_str() {
        "h264" => "h264",
        "h265" => "h265",
        _ => bail!("Unsupported clip codec"),
    };
    let codec = mp4::playback_codec(input).unwrap_or(fallback);
    let hardware_decode = gst::ElementFactory::find(&format!("nv{codec}dec")).is_some();
    // Some distributions ship the legacy NVENC plugin alongside its CUDA
    // successor. Newer drivers may reject all the legacy preset identifiers.
    let hardware_encode = if gst::ElementFactory::find("nvcudah264enc").is_some() {
        Some("nvcudah264enc bitrate=1800 gop-size=30")
    } else if gst::ElementFactory::find("nvh264enc").is_some() {
        Some("nvh264enc bitrate=1800 gop-size=30")
    } else {
        None
    };
    attempts(
        hardware_decode,
        hardware_encode,
        deadline,
        &active,
        |decode, encoder| {
            let file = transcode(
                input,
                codec,
                cam.force_square_pixels,
                decode,
                encoder,
                deadline,
                &active,
            )
            .ok()?;
            let out = movie_seconds(&file)?;
            (out <= MAX_SECONDS + 0.1 && (out - seconds).abs() < 0.5).then_some(file)
        },
    )
}

// Each attempt owns the pipeline through its shutdown. A failed hardware
// attempt must not launch another pipeline for a disconnected browser.
fn attempts<T>(
    hardware_decode: bool,
    hardware_encode: Option<&'static str>,
    deadline: Instant,
    active: impl Fn() -> bool,
    mut run: impl FnMut(bool, &'static str) -> Option<T>,
) -> Result<T> {
    for decode in [true, false] {
        if decode && !hardware_decode {
            continue;
        }
        for encoder in hardware_encode.into_iter().chain([SOFTWARE]) {
            ensure!(Instant::now() < deadline && active(), "Conversion expired");
            if let Some(result) = run(decode, encoder) {
                // Output validation can outlive the request too.
                ensure!(active() && Instant::now() < deadline, "Conversion expired");
                return Ok(result);
            }
        }
    }
    bail!("Clip conversion failed")
}

fn transcode(
    input: &File,
    codec: &str,
    square: bool,
    hardware_decode: bool,
    encoder: &'static str,
    deadline: Instant,
    active: impl Fn() -> bool,
) -> Result<File> {
    let decoder = if hardware_decode {
        format!("nv{codec}dec")
    } else {
        format!("avdec_{codec} max-threads=2")
    };
    let aspect = if square {
        "capssetter caps=\"video/x-raw,pixel-aspect-ratio=(fraction)1/1\" !"
    } else {
        ""
    };
    // mp4mux's faststart mode uses a temporary file. Feed the normal, seekable
    // muxer a memfd instead. No source locations or credentials enter this graph.
    let pipeline = gst::parse::launch(&format!(
        "filesrc name=input ! qtdemux name=demux demux.video_0 ! {codec}parse ! \
         video/x-{codec},width=(int)[1,8192],height=(int)[1,4320] ! {decoder} ! \
         video/x-raw ! {aspect} videorate drop-only=true max-rate=30 ! \
         videoconvertscale add-borders=true n-threads=2 ! \
         video/x-raw,format=NV12,width=1280,height=720,pixel-aspect-ratio=1/1 ! \
         {encoder} ! video/x-h264,profile=main ! h264parse ! \
         video/x-h264,stream-format=avc,alignment=au ! mp4mux faststart=false ! \
         fdsink name=output sync=false enable-last-sample=false"
    ))?
    .downcast::<gst::Pipeline>()
    .ok()
    .context("Missing converter")?;
    let mut output = anonymous_file()?;
    pipeline
        .by_name("input")
        .context("Missing source")?
        .set_property("location", descriptor(input).to_str().unwrap());
    let sink = pipeline.by_name("output").context("Missing sink")?;
    sink.set_property("fd", output.as_raw_fd());
    limit_output(&sink, &pipeline)?;
    play(&pipeline, deadline, active)?;
    ensure!(
        (1..=MAX_OUTPUT as u64).contains(&output.metadata()?.len()),
        "Invalid output size"
    );
    output.rewind()?;
    fcntl(
        &output,
        FcntlArg::F_ADD_SEALS(
            SealFlag::F_SEAL_SHRINK
                | SealFlag::F_SEAL_GROW
                | SealFlag::F_SEAL_WRITE
                | SealFlag::F_SEAL_SEAL,
        ),
    )?;
    Ok(output)
}

// Count all writes, including rewrites of the MP4 header, before the sink.
fn limit_output(sink: &gst::Element, pipeline: &gst::Pipeline) -> Result<()> {
    let bus = pipeline.bus().context("No converter bus")?;
    let used = AtomicUsize::new(0);
    sink.static_pad("sink")
        .context("No output pad")?
        .add_probe(
            gst::PadProbeType::BUFFER | gst::PadProbeType::BUFFER_LIST,
            move |_, info| {
                let bytes = if let Some(buf) = info.buffer() {
                    buf.size()
                } else if let Some(list) = info.buffer_list() {
                    list.iter().map(|b| b.size()).sum()
                } else {
                    return gst::PadProbeReturn::Ok;
                };
                let previous = used.fetch_add(bytes, Ordering::Relaxed);
                if previous.saturating_add(bytes) > MAX_OUTPUT {
                    if previous <= MAX_OUTPUT {
                        let _ = bus.post(
                            gst::message::Error::builder(
                                gst::ResourceError::NoSpaceLeft,
                                "Conversion exceeds size limit",
                            )
                            .build(),
                        );
                    }
                    return kestrel_wall::stream::DISCARD_PROBE_DATA;
                }
                gst::PadProbeReturn::Ok
            },
        )
        .context("Cannot bound output")?;
    Ok(())
}

fn play(pipeline: &gst::Pipeline, deadline: Instant, active: impl Fn() -> bool) -> Result<()> {
    let bus = pipeline.bus().context("Missing bus")?;
    let result = (|| {
        kestrel_wall::stream::play_if(pipeline, || active() && Instant::now() < deadline)
            .context("Conversion expired")??;
        loop {
            ensure!(active(), "Conversion expired");
            let wait = deadline
                .checked_duration_since(Instant::now())
                .context("Conversion timed out")?
                .min(Duration::from_millis(100));
            let Some(msg) = bus.timed_pop(gst::ClockTime::from_nseconds(wait.as_nanos() as u64))
            else {
                continue;
            };
            match msg.view() {
                gst::MessageView::Error(_) => bail!("Cannot convert this clip"),
                gst::MessageView::Eos(_) => return Ok(()),
                _ => {}
            }
        }
    })();
    pipeline.set_state(gst::State::Null)?;
    result?;
    // EOS does not finish a conversion until synchronous teardown returns.
    ensure!(active() && Instant::now() < deadline, "Conversion expired");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::{FileExt, MetadataExt};

    fn fixture(codec: &str, frames: u32) -> Result<File> {
        let encoder = if codec == "h265" {
            "x265enc option-string=pools=none:frame-threads=1"
        } else {
            "x264enc threads=1"
        };
        let movie = anonymous_file()?;
        let pipeline = gst::parse::launch(&format!(
            "videotestsrc num-buffers={frames} pattern=white ! \
             video/x-raw,format=I420,width=320,height=240,framerate=5/1,pixel-aspect-ratio=4/3 ! \
             {encoder} tune=zerolatency speed-preset=ultrafast ! {codec}parse ! mp4mux ! \
             fdsink name=output sync=false"
        ))?
        .downcast::<gst::Pipeline>()
        .unwrap();
        pipeline
            .by_name("output")
            .unwrap()
            .set_property("fd", movie.as_raw_fd());
        play(&pipeline, Instant::now() + TIMEOUT, || true)?;
        Ok(movie)
    }

    fn check_output(movie: &mut File, square: bool) -> Result<()> {
        assert_eq!(movie.metadata()?.nlink(), 0);
        assert_eq!(movie.stream_position()?, 0);
        assert!(movie.write_at(&[0], 0).is_err());
        let play = gst::parse::launch(
            "filesrc name=input ! qtdemux name=demux demux.video_0 ! h264parse ! \
             avdec_h264 max-threads=1 ! video/x-raw,width=1280,height=720,pixel-aspect-ratio=1/1 ! \
             videoconvert ! video/x-raw,format=GRAY8 ! fakesink name=frame sync=false",
        )?
        .downcast::<gst::Pipeline>()
        .unwrap();
        play.by_name("input")
            .unwrap()
            .set_property("location", descriptor(movie).to_str().unwrap());
        let result = (|| -> Result<()> {
            play.set_state(gst::State::Paused)?;
            let wait = gst::ClockTime::from_seconds(5);
            play.state(wait).0?;
            play.seek_simple(
                gst::SeekFlags::FLUSH | gst::SeekFlags::ACCURATE,
                gst::ClockTime::SECOND,
            )?;
            play.state(wait).0?;
            let sample = play
                .by_name("frame")
                .unwrap()
                .property::<Option<gst::Sample>>("last-sample")
                .context("No preroll")?;
            let frame = sample.buffer().context("No frame")?;
            ensure!(frame.pts().is_some_and(|pts| pts >= gst::ClockTime::SECOND));
            let pixels = frame.map_readable()?;
            ensure!(pixels[360 * 1280 + 640] > 210, "Missing white center");
            ensure!(
                (pixels[360 * 1280 + 8] < 40) == square,
                "Incorrect pixel aspect correction"
            );
            Ok(())
        })();
        play.set_state(gst::State::Null)?;
        result
    }

    #[test]
    fn conversion_rechecks_demand_after_the_pipeline_reaches_null() -> Result<()> {
        gst::init()?;
        let pipeline = gst::parse::launch("fakesrc num-buffers=1 ! fakesink sync=false")?
            .downcast::<gst::Pipeline>()
            .unwrap();
        let started = std::cell::Cell::new(false);
        let result = play(&pipeline, Instant::now() + TIMEOUT, || {
            !started.replace(true) || pipeline.current_state() != gst::State::Null
        });
        assert_eq!(pipeline.current_state(), gst::State::Null);
        assert_eq!(result.unwrap_err().to_string(), "Conversion expired");
        Ok(())
    }

    #[test]
    fn a_completed_attempt_cannot_ignore_cancellation_during_validation() {
        let active = std::cell::Cell::new(true);
        let result = attempts(
            false,
            None,
            Instant::now() + TIMEOUT,
            || active.get(),
            |_, _| {
                active.set(false);
                Some(())
            },
        );
        assert!(result.is_err());
    }

    #[test]
    fn disconnect_during_a_failed_attempt_stops_only_unneeded_fallbacks() {
        for disconnect in [true, false] {
            let waiting = std::cell::Cell::new(true);
            let mut tried = Vec::new();
            let result = attempts(
                true,
                Some("hardware"),
                Instant::now() + TIMEOUT,
                || waiting.get(),
                |decode, encoder| {
                    tried.push((decode, encoder));
                    waiting.set(!disconnect);
                    (!decode && encoder == SOFTWARE).then_some(())
                },
            );
            assert_eq!(result.is_err(), disconnect);
            assert_eq!(tried[0], (true, "hardware"));
            assert_eq!(tried.len(), if disconnect { 1 } else { 4 });
        }
    }

    #[test]
    fn both_codecs_become_seekable_anonymous_avc() -> Result<()> {
        gst::init()?;
        for (codec, square) in [("h265", true), ("h264", false)] {
            let input = fixture(codec, 10)?;
            let cam = Camera {
                id: "test".into(),
                name: "Test".into(),
                url: String::new(),
                codec: codec.into(),
                force_square_pixels: square,
            };
            let mut output = convert(&input, &cam, Instant::now() + TIMEOUT, || true)?;
            check_output(&mut output, square)?;
        }
        Ok(())
    }

    #[test]
    fn conversion_follows_the_clip_after_a_profile_codec_change() -> Result<()> {
        gst::init()?;
        for (recorded, live) in [("h264", "h265"), ("h265", "h264")] {
            let input = fixture(recorded, 10)?;
            let cam = Camera {
                id: "test".into(),
                name: "Test".into(),
                url: String::new(),
                codec: live.into(),
                force_square_pixels: false,
            };
            let mut movie = convert(&input, &cam, Instant::now() + TIMEOUT, || true)?;
            check_output(&mut movie, false)?;
        }
        Ok(())
    }

    #[test]
    fn software_path_and_input_limits() -> Result<()> {
        gst::init()?;
        let input = fixture("h264", 10)?;
        let mut movie = transcode(
            &input,
            "h264",
            true,
            false,
            SOFTWARE,
            Instant::now() + TIMEOUT,
            || true,
        )?;
        check_output(&mut movie, true)?;
        let cam = Camera {
            id: "test".into(),
            name: "Test".into(),
            url: String::new(),
            codec: "h264".into(),
            force_square_pixels: false,
        };
        assert!(convert(&input, &cam, Instant::now(), || true).is_err());
        assert!(convert(
            &fixture("h264", 155)?,
            &cam,
            Instant::now() + TIMEOUT,
            || true
        )
        .is_err());
        input.set_len(MAX_INPUT + 1)?;
        assert!(convert(&input, &cam, Instant::now() + TIMEOUT, || true).is_err());
        assert!(convert(&anonymous_file()?, &cam, Instant::now() + TIMEOUT, || true).is_err());
        Ok(())
    }

    #[test]
    fn abandoned_conversion_stops_even_when_the_bus_is_silent() -> Result<()> {
        gst::init()?;
        let pipe = gst::parse::launch("appsrc ! fakesink")?
            .downcast::<gst::Pipeline>()
            .unwrap();
        // Never supply a buffer or EOS. Suppress startup messages too, so
        // cancellation depends on polling during the blocked conversion.
        pipe.bus()
            .unwrap()
            .set_sync_handler(|_, _| gst::BusSyncReply::Drop);
        let checks = std::cell::Cell::new(0);
        let result = play(&pipe, Instant::now() + Duration::from_secs(3), || {
            checks.set(checks.get() + 1);
            checks.get() <= 2
        });
        assert_eq!(pipe.current_state(), gst::State::Null);
        assert_eq!(result.unwrap_err().to_string(), "Conversion expired");
        Ok(())
    }

    #[test]
    fn output_limit_and_timeout_stop_the_pipeline() -> Result<()> {
        gst::init()?;
        let output = anonymous_file()?;
        let pipeline = gst::parse::launch(
            "fakesrc num-buffers=17 sizetype=fixed sizemax=1048576 ! fdsink name=output sync=false",
        )?
        .downcast::<gst::Pipeline>()
        .unwrap();
        let sink = pipeline.by_name("output").unwrap();
        sink.set_property("fd", output.as_raw_fd());
        limit_output(&sink, &pipeline)?;
        assert!(play(&pipeline, Instant::now() + TIMEOUT, || true).is_err());
        assert_eq!(pipeline.current_state(), gst::State::Null);
        assert_eq!(output.metadata()?.len(), MAX_OUTPUT as u64);

        let live = gst::parse::launch("videotestsrc is-live=true ! fakesink")?
            .downcast::<gst::Pipeline>()
            .unwrap();
        assert!(play(&live, Instant::now() + Duration::from_millis(20), || true).is_err());
        assert_eq!(live.current_state(), gst::State::Null);
        Ok(())
    }
}
