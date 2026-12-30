//! Decode one verified local clip on the review worker. The display and
//! detector branches share the same sampled frames, with no live cameras.
use crate::model::Camera;
use anyhow::{bail, ensure, Context, Result};
use gst::prelude::*;
use kestrel_wall::{changes::Sample, mp4, stream, zones};
use std::{
    fs::File,
    os::fd::AsRawFd,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

const MAX_SECONDS: u64 = 30;
const MAX_FRAMES: usize = MAX_SECONDS as usize * 3 + 1;
const MAX_JPEGS: usize = 32 << 20;
pub(super) const TIMEOUT: Duration = Duration::from_secs(12);

pub(super) struct Frame {
    pub offset: f64,
    pub jpeg: Vec<u8>,
    pub aspect: f64,
    pub sample: Option<Sample>,
}

#[derive(Default)]
struct Batch {
    images: Vec<Frame>,
    samples: Vec<(f64, Option<Sample>)>,
    square: bool,
    aspect: f64,
    bytes: usize,
    previous: Vec<u8>,
    interval: Option<f64>,
    cadence: Option<f64>,
    variable: bool,
    changes: Sample,
    comparisons: u8,
    end: f64,
    failure: Option<anyhow::Error>,
}

fn offset(pad: &gst::Pad, buffer: &gst::BufferRef) -> Result<f64> {
    let segment = pad
        .sticky_event::<gst::event::Segment>(0)
        .context("Missing clip segment")?;
    let stamp = segment
        .segment()
        .downcast_ref::<gst::ClockTime>()
        .and_then(|s| s.to_stream_time(buffer.pts()?))
        .context("Missing clip time")?;
    ensure!(
        stamp <= gst::ClockTime::from_seconds(MAX_SECONDS),
        "Clip exceeds 30 seconds"
    );
    Ok(stamp.nseconds() as f64 / 1e9)
}

fn aspect(caps: &gst::CapsRef, square: bool) -> Result<f64> {
    let video = caps.structure(0).context("Missing picture dimensions")?;
    let w = video.get::<i32>("width")?;
    let h = video.get::<i32>("height")?;
    ensure!(w > 0 && h > 0, "Invalid picture dimensions");
    let mut ratio = f64::from(w) / f64::from(h);
    if !square {
        if let Ok(par) = video.get::<gst::Fraction>("pixel-aspect-ratio") {
            if par.numer() > 0 {
                ratio *= f64::from(par.numer()) / f64::from(par.denom());
            }
        }
    }
    Ok(ratio)
}

impl Batch {
    fn image(&mut self, offset: f64, buf: &gst::BufferRef) -> Result<()> {
        ensure!(
            self.aspect.is_finite() && self.aspect > 0.,
            "Missing picture aspect"
        );
        ensure!(
            self.images.len() < MAX_FRAMES && (1..=MAX_JPEGS - self.bytes).contains(&buf.size()),
            "Clip preview exceeds its memory budget"
        );
        let jpeg = buf.map_readable()?;
        self.bytes += jpeg.len();
        self.images.push(Frame {
            offset,
            jpeg: jpeg.to_vec(),
            aspect: self.aspect,
            sample: None,
        });
        Ok(())
    }

    fn reset_comparisons(&mut self) {
        self.previous.clear();
        self.changes = Sample::default();
        self.comparisons = 0;
        self.cadence = None;
        self.variable = false;
    }

    fn observe_time(&mut self, time: f64) {
        // Mirror the recorder's drop-only sampler. The caps are a ceiling,
        // so learn the source cadence before treating a long gap as a pause.
        let Some(&(last, _)) = self.samples.last() else {
            return;
        };
        let gap = time - last;
        let tolerance = 1. + 1e-9;
        if gap < 0. || gap > 30. + tolerance {
            self.reset_comparisons();
            return;
        }
        let limit = self.interval.unwrap_or_default().max(2.) + tolerance;
        let steady = self
            .cadence
            .is_some_and(|prior| (gap - prior).abs() <= tolerance);
        let variable = self.cadence.is_some_and(|prior| {
            (self.variable && (gap > limit || prior > limit))
                || (prior > limit && !steady && self.comparisons < 2)
        });
        if gap > limit && !steady && !variable {
            self.reset_comparisons();
        }
        self.variable = variable;
        self.cadence = Some(gap.min(30.));
    }

    fn record(&mut self, branch: &str, pad: &gst::Pad, info: &gst::PadProbeInfo<'_>) -> Result<()> {
        if let Some(event) = info.event() {
            ensure!(event.type_() != gst::EventType::Gap, "Missing clip frames");
            if let gst::EventView::Caps(caps) = event.view() {
                if branch == "rate" {
                    self.aspect = aspect(caps.caps(), self.square)?;
                } else if branch == "gray" {
                    self.interval = Some(
                        caps.caps()
                            .structure(0)
                            .and_then(|s| s.get::<gst::Fraction>("framerate").ok())
                            .filter(|fps| fps.numer() > 0 && fps.denom() > 0)
                            .map_or(0., |fps| {
                                (f64::from(fps.denom()) / f64::from(fps.numer())).min(30.)
                            }),
                    );
                }
            }
            return Ok(());
        }
        let buf = info.buffer().context("Missing decoded frame")?;
        ensure!(
            !buf.flags()
                .intersects(gst::BufferFlags::CORRUPTED | gst::BufferFlags::GAP),
            "Damaged clip frame"
        );
        let time = offset(pad, buf)?;
        match branch {
            "rate" => {
                // videorate can clear DISCONT. Neither branch has a queue,
                // so earlier observations are complete before this reset.
                if buf.flags().contains(gst::BufferFlags::DISCONT) {
                    self.reset_comparisons();
                }
                self.end = time
                    + buf
                        .duration()
                        .map_or(1. / 3., |d| d.nseconds() as f64 / 1e9);
            }
            "gray" => {
                ensure!(self.samples.len() < MAX_FRAMES, "Too many motion samples");
                let data = buf.map_readable()?;
                ensure!(
                    data.len() == zones::WIDTH * zones::HEIGHT,
                    "Invalid motion sample"
                );
                self.observe_time(time);
                if !self.previous.is_empty() {
                    ensure!(
                        self.changes.advance(&self.previous, &data),
                        "Invalid comparison"
                    );
                    self.comparisons = (self.comparisons + 1).min(2);
                }
                self.previous.clear();
                self.previous.extend_from_slice(&data);
                self.samples
                    .push((time, (self.comparisons == 2).then_some(self.changes)));
            }
            "image" => self.image(time, buf)?,
            _ => bail!("Unknown replay branch"),
        }
        Ok(())
    }

    fn finish(mut self, duration: f64) -> Result<Vec<Frame>> {
        // MP4 movie and track clocks may round to different ticks.
        ensure!(
            self.images
                .first()
                .is_some_and(|first| first.offset <= 0.02)
                && self.images.len() == self.samples.len()
                && self.end + 0.02 >= duration,
            "Incomplete clip"
        );
        let mut last = None;
        for (frame, (stamp, sample)) in self.images.iter_mut().zip(self.samples) {
            ensure!(
                frame.offset == stamp && last.is_none_or(|t| stamp > t),
                "Inconsistent clip timestamps"
            );
            frame.sample = sample;
            last = Some(stamp);
        }
        Ok(self.images)
    }
}

// A driver can stall even while transitioning to NULL. The reader must
// be reusable once its reply is cancelled. A second slot admits the next
// clip, but repeated stalls must never create unbounded decoder threads.
static DECODERS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(2);

pub(super) fn isolated<T: Send + 'static>(
    active: &dyn Fn() -> bool,
    run: impl FnOnce(&dyn Fn() -> bool) -> Result<T> + Send + 'static,
) -> Result<Option<T>> {
    let Ok(slot) = DECODERS.try_acquire() else {
        return Ok(None);
    };
    super::super::isolated("replay-decoder", slot, active, run).map(Some)
}

pub(super) fn analyze_indexed(
    file: &File,
    cam: &Camera,
    indexed: f64,
    active: &dyn Fn() -> bool,
) -> Result<Vec<Frame>> {
    let started = Instant::now();
    let check = || -> Result<()> {
        ensure!(active(), "Clip analysis cancelled");
        ensure!(started.elapsed() < TIMEOUT, "Clip analysis timed out");
        Ok(())
    };
    check()?;
    let fallback = match cam.codec.as_str() {
        "h264" => "h264",
        "h265" => "h265",
        _ => bail!("Unsupported camera codec"),
    };
    let meta = file.metadata()?;
    ensure!(
        meta.is_file() && (1..=512 << 20).contains(&meta.len()),
        "Invalid clip size"
    );
    let source = format!("/proc/self/fd/{}", file.as_raw_fd());
    // Fragmented movies may leave the movie-header duration at zero.
    // The index is a fallback, never permission to exceed the frame, time
    // or memory limits. Storage errors must still stop replay.
    let movie = mp4::duration(file)?;
    let length = movie.map_or(indexed, |d| d.as_secs_f64());
    ensure!(
        length > 0. && length <= MAX_SECONDS as f64,
        "Invalid duration or clip exceeds 30 seconds"
    );
    // The camera may have changed its encoder since this clip was recorded.
    let codec = mp4::playback_codec(file).unwrap_or(fallback);
    check()?;
    // Follow the recorder's scaling and grayscale order exactly. Stretch
    // the image branch without borders, then let GTK apply the native PAR.
    let caps = stream::motion_caps(false);
    let pipeline = gst::parse::launch(&format!(
        "filesrc name=input ! qtdemux name=demux demux.video_0 ! {codec}parse name=parsed ! \
         video/x-{codec},width=[1,4096],height=[1,4096] ! avdec_{codec} max-threads=1 ! \
         videorate name=rate drop-only=true ! {caps} ! tee name=views \
         views. ! videoscale add-borders=false ! video/x-raw,width=160,height=90 ! videoconvert ! \
         video/x-raw,format=GRAY8 ! fakesink name=gray sync=false async=false enable-last-sample=false \
         views. ! videoconvertscale add-borders=false ! video/x-raw,width=960,height=540,format=I420 ! \
         jpegenc quality=82 ! fakesink name=image sync=false async=false enable-last-sample=false"
    ))?.downcast::<gst::Pipeline>().ok().context("Missing replay pipeline")?;
    let element = |name: &str| pipeline.by_name(name).context("Missing replay element");
    element("input")?.set_property("location", source);
    stream::wait_for_keyframe(&element("parsed")?)?;
    let batch = Arc::new(Mutex::new(Batch {
        square: cam.force_square_pixels,
        ..Default::default()
    }));
    for name in ["rate", "gray", "image"] {
        let state = batch.clone();
        element(name)?
            .static_pad("sink")
            .context("Missing replay pad")?
            .add_probe(
                gst::PadProbeType::BUFFER | gst::PadProbeType::EVENT_DOWNSTREAM,
                move |pad, info| {
                    let Ok(mut state) = state.lock() else {
                        return stream::DISCARD_PROBE_DATA;
                    };
                    if state.failure.is_none() {
                        state.failure = state.record(name, pad, info).err();
                    }
                    if state.failure.is_some() {
                        stream::DISCARD_PROBE_DATA
                    } else {
                        gst::PadProbeReturn::Ok
                    }
                },
            )
            .context("Could not monitor replay")?;
    }
    let bus = pipeline.bus().context("Missing replay bus")?;
    let state = || {
        batch
            .lock()
            .map_err(|_| anyhow::anyhow!("Clip analysis failed"))
    };
    let result = (|| {
        check()?;
        pipeline.set_state(gst::State::Playing)?;
        loop {
            let message = bus.timed_pop_filtered(
                gst::ClockTime::from_mseconds(20),
                &[gst::MessageType::Eos, gst::MessageType::Error],
            );
            check()?;
            if let Some(error) = state()?.failure.take() {
                return Err(error);
            }
            let Some(message) = message else { continue };
            ensure!(
                message.type_() == gst::MessageType::Eos,
                "Cannot decode clip"
            );
            let batch = std::mem::take(&mut *state()?);
            if movie.is_none() {
                ensure!(
                    batch.end <= MAX_SECONDS as f64 + 0.02,
                    "Clip exceeds 30 seconds"
                );
            }
            return batch.finish(length);
        }
    })();
    let stopped = pipeline.set_state(gst::State::Null);
    let frames = result?;
    stopped?;
    check()?;
    Ok(frames)
}

#[cfg(test)]
mod tests {
    use super::*;
    use kestrel_wall::zones::Settings;
    use std::{cell::Cell, sync::mpsc};

    #[test]
    fn timestamp_gaps_break_comparisons_but_allow_slow_video() {
        for (interval, next, reset) in [
            (0.333, 3., false),
            (0.333, 5., true),
            (3., 5., false),
            (3., 5.1, true),
            (1., 0.8, true),
        ] {
            let mut batch = Batch {
                interval: Some(interval),
                samples: vec![(1., None)],
                previous: vec![1],
                comparisons: 2,
                ..Default::default()
            };
            batch.observe_time(next);
            assert_eq!(batch.previous.is_empty(), reset);
            assert_eq!(batch.comparisons == 0, reset);
        }
    }

    #[test]
    fn cancelled_teardown_does_not_block_next_replay_or_accumulate_workers() -> Result<()> {
        let done = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let completed = done.clone();
        assert!(isolated(
            &|| !done.load(std::sync::atomic::Ordering::Acquire),
            move |_| {
                completed.store(true, std::sync::atomic::Ordering::Release);
                Ok(42)
            }
        )
        .is_err());
        // Both settings publications are stuck. They cannot consume either
        // decoder or the next practice replay's archive worker.
        let mut blocked = Vec::new();
        for _ in 0..2 {
            let (running, started) = mpsc::sync_channel(1);
            let (release, wait) = mpsc::sync_channel(1);
            assert!(
                super::super::settings(&|| started.try_recv().is_err(), move |_| {
                    running.send(())?;
                    wait.recv_timeout(Duration::from_secs(5))?;
                    Ok(())
                })
                .is_err()
            );
            blocked.push(release);
        }
        let busy = super::super::settings(&|| true, |_| Ok(None));
        use super::super::{replay_result, Decoded, DECODER_BUSY};
        let result = replay_result(Ok(Some(Decoded::Ready(vec![], "test".into(), busy))));
        assert_eq!(result.err(), Some(super::super::BUSY));
        assert_ne!(
            super::super::replay_result(Ok(None)).err(),
            Some(super::super::BUSY)
        );
        assert_ne!(
            super::super::replay_result(Err(glib::FutureWithTimeoutError)).err(),
            Some(super::super::BUSY)
        );
        assert_eq!(isolated(&|| true, |_| Ok(18))?, Some(18));
        for release in blocked {
            release.send(())?;
        }
        let mut stalled = Vec::new();
        for _ in 0..2 {
            let (running, started) = mpsc::sync_channel(1);
            let (release, wait) = mpsc::sync_channel(1);
            let (finish, finished) = mpsc::sync_channel(1);
            let active = || started.try_recv().is_err();
            let result = isolated(&active, move |active| {
                running.send(())?;
                wait.recv_timeout(Duration::from_secs(3))?;
                finish.send(active())?;
                Ok(())
            });
            assert!(result.is_err());
            stalled.push((release, finished));
            if stalled.len() == 1 {
                assert_eq!(isolated(&|| true, |_| Ok(17))?, Some(17));
            }
        }
        assert_eq!(isolated(&|| true, |_| Ok(0))?, None);
        assert_eq!(
            replay_result(Ok(Some(Decoded::Busy))).err(),
            Some(DECODER_BUSY)
        );
        assert_ne!(replay_result(Ok(None)).err(), Some(DECODER_BUSY));
        assert_ne!(
            replay_result(Err(glib::FutureWithTimeoutError)).err(),
            Some(DECODER_BUSY)
        );
        for (release, finished) in stalled {
            release.send(())?;
            assert!(!finished.recv_timeout(Duration::from_secs(2))?);
        }
        Ok(())
    }

    // Non-fragmented fixtures must also work without an indexed fallback.
    fn analyze(file: &File, cam: &Camera, active: &dyn Fn() -> bool) -> Result<Vec<Frame>> {
        analyze_indexed(file, cam, 0., active)
    }

    fn camera(codec: &str) -> Camera {
        Camera {
            id: "synthetic".into(),
            name: "Test".into(),
            codec: codec.into(),
            url: String::new(),
            force_square_pixels: false,
        }
    }

    fn fixture(codec: &str, pattern: &str, count: u32, fps: u32) -> Result<File> {
        fixture_rate(codec, pattern, count, fps, 1)
    }

    fn fixture_rate(codec: &str, pattern: &str, count: u32, fps: u32, period: u32) -> Result<File> {
        fixture_mux(codec, pattern, count, fps, period, "mp4mux")
    }

    fn fixture_mux(
        codec: &str,
        pattern: &str,
        count: u32,
        fps: u32,
        period: u32,
        mux: &str,
    ) -> Result<File> {
        gst::init()?;
        let file = tempfile::tempfile_in("/dev/shm")?;
        let encoder = if codec == "h264" {
            "x264enc threads=1"
        } else {
            "x265enc option-string=pools=none:frame-threads=1"
        };
        let pipeline = gst::parse::launch(&format!(
            "videotestsrc num-buffers={count} pattern={pattern} ! \
             video/x-raw,width=320,height=240,framerate={fps}/{period},pixel-aspect-ratio=4/3,format=I420 ! \
             {encoder} tune=zerolatency speed-preset=ultrafast key-int-max=6 ! \
             {codec}parse ! {mux} ! filesink name=fixture"
        ))?
        .downcast::<gst::Pipeline>()
        .unwrap();
        pipeline
            .by_name("fixture")
            .unwrap()
            .set_property("location", format!("/proc/self/fd/{}", file.as_raw_fd()));
        pipeline.set_state(gst::State::Playing)?;
        let done = pipeline.bus().unwrap().timed_pop_filtered(
            gst::ClockTime::from_seconds(6),
            &[gst::MessageType::Error, gst::MessageType::Eos],
        );
        pipeline.set_state(gst::State::Null)?;
        ensure!(
            done.is_some_and(|m| m.type_() == gst::MessageType::Eos),
            "Could not generate fixture"
        );
        Ok(file)
    }

    #[test]
    fn both_codecs_pair_moving_images_and_two_sample_motion_at_their_clip_times() -> Result<()> {
        for codec in ["h264", "h265"] {
            let input = fixture(codec, "ball", 18, 6)?;
            let cam = camera(codec);
            let frames = analyze(&input, &cam, &|| true)?;
            assert_eq!(frames.len(), 9);
            for (i, frame) in frames.iter().enumerate() {
                assert!(
                    (frame.offset - i as f64 / 3.).abs() < 0.002,
                    "offset {} for sample {i}",
                    frame.offset
                );
                assert!(
                    (frame.aspect - 16. / 9.).abs() < 0.001,
                    "aspect {}",
                    frame.aspect
                );
                assert_eq!(frame.sample.is_some(), i >= 2);
                let image =
                    gtk::gdk_pixbuf::Pixbuf::from_read(std::io::Cursor::new(frame.jpeg.clone()))?;
                assert_eq!((image.width(), image.height()), (960, 540));
            }
            assert!(frames.iter().any(|f| f
                .sample
                .is_some_and(|s| s.score(&Settings::default()).triggered)));
        }
        Ok(())
    }

    #[test]
    fn discont_resets_the_picture_without_forgetting_the_preceding_timestamp() {
        for (times, reset, expected) in [
            (vec![0., 1., 6., 11., 16., 21.], Some(6.), vec![16., 21.]),
            (
                vec![0., 2., 6., 8., 12., 14., 18.],
                None,
                vec![12., 14., 18.],
            ),
        ] {
            let mut batch = Batch {
                interval: Some(1. / 3.),
                ..Default::default()
            };
            let mut scores = Vec::new();
            for at in times {
                if reset == Some(at) {
                    batch.reset_comparisons();
                }
                batch.observe_time(at);
                if !batch.previous.is_empty() {
                    batch.comparisons = (batch.comparisons + 1).min(2);
                }
                batch.previous = vec![1];
                batch.samples.push((at, None));
                if batch.comparisons == 2 {
                    scores.push(at);
                }
            }
            assert_eq!(scores, expected);
        }
    }

    #[test]
    fn slow_replay_learns_cadence_then_breaks_on_a_real_pause() -> Result<()> {
        for seconds in [2, 5] {
            let input = fixture_rate("h264", "ball", 5, 1, seconds)?;
            let frames = analyze(&input, &camera("h264"), &|| true)?;
            assert_eq!(frames.len(), 5);
            for (i, frame) in frames.iter().enumerate() {
                assert_eq!(frame.offset, i as f64 * f64::from(seconds));
                // Some negotiated caps retain their true slow rate and
                // need no extra baseline. Both paths must establish a pair.
                if i != 2 || seconds == 2 {
                    assert_eq!(frame.sample.is_some(), i >= 2);
                }
            }
        }
        let mut batch = Batch {
            interval: Some(1. / 3.),
            ..Default::default()
        };
        for (at, expected) in [(0., 0), (5., 0), (10., 1), (15., 2)] {
            batch.observe_time(at);
            if !batch.previous.is_empty() {
                batch.comparisons += 1;
            }
            batch.previous = vec![1];
            batch.samples.push((at, None));
            assert_eq!(batch.comparisons, expected);
        }
        batch.observe_time(24.);
        assert!(batch.previous.is_empty());
        assert_eq!(batch.comparisons, 0);
        Ok(())
    }

    #[test]
    fn slow_clips_keep_every_sample_at_its_original_time() -> Result<()> {
        for codec in ["h264", "h265"] {
            for fps in [1, 2] {
                let input = fixture(codec, "ball", 6, fps)?;
                let frames = analyze(&input, &camera(codec), &|| true)?;
                assert_eq!(frames.len(), 6);
                for (i, frame) in frames.iter().enumerate() {
                    assert!((frame.offset - i as f64 / f64::from(fps)).abs() < 0.002);
                    assert_eq!(frame.sample.is_some(), i >= 2);
                }
            }
        }
        Ok(())
    }

    #[test]
    fn still_frames_keep_the_camera_pixel_override_and_never_trigger() -> Result<()> {
        let input = fixture("h264", "white", 12, 6)?;
        let mut cam = camera("h264");
        cam.force_square_pixels = true;
        let frames = analyze(&input, &cam, &|| true)?;
        assert_eq!(frames.len(), 6);
        let white =
            gtk::gdk_pixbuf::Pixbuf::from_read(std::io::Cursor::new(frames[0].jpeg.clone()))?;
        // The editor fits the full image. Embedded bars would misalign zones.
        assert!(white.read_pixel_bytes().iter().all(|&value| value > 220));
        for frame in &frames[2..] {
            assert!((frame.aspect - 4. / 3.).abs() < 0.001);
            assert_eq!(frame.sample, Some(Sample::default()));
        }
        Ok(())
    }

    #[test]
    fn replay_follows_the_clip_after_a_profile_codec_change() -> Result<()> {
        for (recorded, live) in [("h264", "h265"), ("h265", "h264")] {
            let input = fixture(recorded, "ball", 18, 6)?;
            assert_eq!(mp4::video_codec(&input)?, Some(recorded));
            let frames = analyze(&input, &camera(live), &|| true)?;
            assert_eq!(frames.len(), 9);
            assert!((frames[8].offset - 8. / 3.).abs() < 0.002);
        }
        Ok(())
    }

    #[test]
    fn cancellation_and_damage_never_return_a_partial_batch() -> Result<()> {
        let input = fixture("h264", "ball", 30, 6)?;
        let cam = camera("h264");
        for allowed in [0, 2] {
            let calls = Cell::new(0);
            let result = analyze(&input, &cam, &|| {
                calls.set(calls.get() + 1);
                calls.get() <= allowed
            });
            assert!(result.err().unwrap().to_string().contains("cancelled"));
        }
        assert!(analyze(&input, &camera("invalid"), &|| true).is_err());
        assert_eq!(analyze(&input, &cam, &|| true)?.len(), 15);
        input.set_len(input.metadata()?.len() / 2)?;
        assert!(analyze(&input, &cam, &|| true).is_err());
        Ok(())
    }

    #[test]
    fn fragmented_replay_uses_the_index_when_the_movie_clock_is_zero() -> Result<()> {
        let input = fixture_mux(
            "h264",
            "ball",
            18,
            6,
            1,
            "mp4mux fragment-duration=1000 streamable=true",
        )?;
        assert!(mp4::duration(&input)?.is_none());
        let cam = camera("h264");
        let frames = analyze_indexed(&input, &cam, 3., &|| true)?;
        assert_eq!(frames.len(), 9);
        for invalid in [0., f64::NAN, 4., 31.] {
            assert!(analyze_indexed(&input, &cam, invalid, &|| true).is_err());
        }
        Ok(())
    }

    #[test]
    fn oversized_clips_are_rejected_before_playback() -> Result<()> {
        let input = fixture("h264", "black", 181, 6)?;
        let error = analyze(&input, &camera("h264"), &|| true).err().unwrap();
        assert!(error.to_string().contains("30 seconds"));
        Ok(())
    }

    #[test]
    fn oversized_or_incomplete_output_is_never_returned() -> Result<()> {
        gst::init()?;
        let frame = gst::Buffer::from_slice([1, 2, 3, 4]);
        let mut batch = Batch {
            bytes: MAX_JPEGS - 4,
            aspect: 1.,
            ..Default::default()
        };
        batch.image(0., &frame)?;
        assert_eq!(batch.bytes, MAX_JPEGS);
        assert!(batch.image(0.3, &frame).is_err());
        assert_eq!(batch.images.len(), 1);
        batch.samples.push((0., None));
        batch.end = 0.4;
        assert!(batch.finish(3.).is_err());

        let mut late = Batch {
            end: 3.,
            aspect: 1.,
            ..Default::default()
        };
        late.image(2., &frame)?;
        late.samples.push((2., None));
        assert!(late.finish(3.).is_err());

        let mut unmatched = Batch {
            end: 1.,
            aspect: 1.,
            ..Default::default()
        };
        unmatched.image(0., &frame)?;
        unmatched.samples.push((0.3, None));
        assert!(unmatched.finish(1.).is_err());
        Ok(())
    }
}
