//! Read presentation timestamps from the same video track as the viewer.
//! No pixel decode and no fixed frame rate assumption. Demux only on
//! demand, independently of the archive reader and playback pipelines.
use anyhow::{ensure, Context, Result};
use gst::prelude::*;
use std::{
    fs::File,
    os::{fd::AsRawFd, unix::fs::MetadataExt},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

pub(super) const MAX_SAMPLES: usize = 32_768;

// Bound even a GStreamer state change blocked indefinitely on disk.
// Repeating a step on the same stuck inode cannot consume a second slot.
static INDEXING: Mutex<Vec<(u64, u64)>> = Mutex::new(Vec::new());
struct Permit((u64, u64));

impl Drop for Permit {
    fn drop(&mut self) {
        if let Ok(mut open) = INDEXING.lock() {
            open.retain(|key| *key != self.0);
        }
    }
}

pub(super) fn read(file: &File, active: &dyn Fn() -> bool) -> Result<Vec<f64>> {
    index(file, active, None)
}

// For a still we need a small region around one point, even in a long
// import. Demux from the preceding keyframe to retain original PTS values.
#[cfg(test)]
pub(super) fn around(file: &File, offset: f64, active: &dyn Fn() -> bool) -> Result<Vec<f64>> {
    let target = gst::ClockTime::try_from_seconds_f64(offset)?;
    index(file, active, Some(target.nseconds()))
}

fn index(file: &File, active: &dyn Fn() -> bool, target: Option<u64>) -> Result<Vec<f64>> {
    let started = Instant::now();
    ensure!(active(), "Cancelled");
    let meta = file.metadata()?;
    ensure!(
        meta.is_file() && meta.len() > 0 && (target.is_some() || meta.len() <= 512 << 20),
        "Invalid segment"
    );
    let key = (meta.dev(), meta.ino());
    let slot = {
        let mut open = INDEXING
            .lock()
            .map_err(|_| anyhow::anyhow!("Frame lookup unavailable"))?;
        ensure!(open.len() < 4 && !open.contains(&key), "Frame lookup busy");
        open.push(key);
        Permit(key)
    };
    let file = file.try_clone()?;
    super::super::isolated(
        "frame-index",
        slot,
        &|| active() && started.elapsed() < Duration::from_secs(3),
        move |active| {
            super::worker::lookup(&file, target, &|| {
                active() && started.elapsed() < Duration::from_millis(2900)
            })
        },
    )
}

pub(super) fn demux(file: &File, target: Option<u64>) -> Result<Vec<u64>> {
    let started = Instant::now();
    let pipeline = gst::parse_launch(
        "filesrc name=input ! qtdemux name=m m.video_0 ! \
         fakesink name=packets enable-last-sample=false sync=false",
    )?
    .downcast::<gst::Pipeline>()
    .ok()
    .context("Missing index pipeline")?;
    pipeline
        .by_name("input")
        .context("Missing source")?
        .set_property("location", format!("/proc/self/fd/{}", file.as_raw_fd()));
    let bus = pipeline.bus().context("Missing bus")?;
    let result = (|| {
        if target.is_some() {
            pipeline.set_state(gst::State::Paused)?;
            let ready = bus.timed_pop_filtered(
                gst::ClockTime::from_seconds(2),
                &[gst::MessageType::Error, gst::MessageType::AsyncDone],
            );
            ensure!(
                ready.is_some_and(|m| m.type_() == gst::MessageType::AsyncDone),
                "Cannot preroll recording"
            );
        }
        let times = Arc::new(Mutex::new(Vec::new()));
        let output = times.clone();
        pipeline
            .by_name("packets")
            .and_then(|s| s.static_pad("sink"))
            .context("Missing sink")?
            .add_probe(gst::PadProbeType::BUFFER, move |pad, info| {
                if let Some(time) = presentation_time(pad, info) {
                    if let Ok(mut stamps) = output.lock() {
                        if stamps.len() <= MAX_SAMPLES {
                            stamps.push(time);
                        }
                    }
                }
                gst::PadProbeReturn::Ok
            })
            .context("Cannot observe video timestamps")?;
        let stamps = || {
            times
                .lock()
                .map_err(|_| anyhow::anyhow!("Cannot index video"))
        };
        if let Some(ns) = target {
            let end = ns
                .checked_add(500_000_000)
                .filter(|&n| n < u64::MAX)
                .context("Invalid seek")?;
            pipeline.seek(
                1.,
                gst::SeekFlags::FLUSH | gst::SeekFlags::KEY_UNIT | gst::SeekFlags::SNAP_BEFORE,
                gst::SeekType::Set,
                gst::ClockTime::from_nseconds(ns.saturating_sub(500_000_000)),
                gst::SeekType::Set,
                gst::ClockTime::from_nseconds(end),
            )?;
        }
        pipeline.set_state(gst::State::Playing)?;
        loop {
            let message = bus.timed_pop_filtered(
                gst::ClockTime::from_mseconds(20),
                &[gst::MessageType::Error, gst::MessageType::Eos],
            );
            ensure!(
                started.elapsed() < Duration::from_secs(3),
                "Frame lookup interrupted"
            );
            ensure!(stamps()?.len() <= MAX_SAMPLES, "Too many samples");
            if let Some(message) = message {
                ensure!(
                    message.type_() == gst::MessageType::Eos,
                    "Cannot read timestamps"
                );
                break;
            }
        }
        let mut stamps = std::mem::take(&mut *stamps()?);
        // A B frame can arrive after a reference frame with a later PTS.
        stamps.sort_unstable();
        stamps.dedup();
        ensure!(!stamps.is_empty(), "Missing presentation times");
        Ok(stamps)
    })();
    pipeline.set_state(gst::State::Null)?;
    result
}

fn presentation_time(pad: &gst::Pad, info: &gst::PadProbeInfo<'_>) -> Option<u64> {
    let buffer = info.buffer()?;
    if buffer
        .flags()
        .intersects(gst::BufferFlags::DECODE_ONLY | gst::BufferFlags::CORRUPTED)
    {
        return None;
    }
    let event = pad.sticky_event::<gst::event::Segment>(0)?;
    let segment = event.segment().downcast_ref::<gst::ClockTime>()?;
    Some(segment.to_stream_time(buffer.pts()?)?.nseconds())
}

#[cfg(test)]
pub(in crate::review) fn fixture() -> Result<File> {
    gst::init()?;
    let file = tempfile::tempfile_in("/dev/shm")?;
    let pipeline = gst::parse_launch(
        "videotestsrc num-buffers=50 pattern=ball ! \
             video/x-raw,width=160,height=90,framerate=25/1,format=I420 ! \
             x264enc threads=1 bframes=3 b-adapt=false key-int-max=25 ! \
             h264parse ! mp4mux ! filesink name=output",
    )?
    .downcast::<gst::Pipeline>()
    .unwrap();
    pipeline
        .by_name("output")
        .unwrap()
        .set_property("location", format!("/proc/self/fd/{}", file.as_raw_fd()));
    pipeline.set_state(gst::State::Playing)?;
    let done = pipeline.bus().unwrap().timed_pop_filtered(
        gst::ClockTime::from_seconds(5),
        &[gst::MessageType::Error, gst::MessageType::Eos],
    );
    pipeline.set_state(gst::State::Null)?;
    ensure!(
        done.is_some_and(|m| m.type_() == gst::MessageType::Eos),
        "Fixture failed"
    );
    Ok(file)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn stalled_demux_teardown_cannot_exhaust_private_readers() -> Result<()> {
        // Own the entire pool without blocking unrelated parallel tests.
        const ISOLATED: &str = "KESTREL_TEST_INDEX_POOL";
        if std::env::var_os(ISOLATED).is_none() {
            let done = std::process::Command::new("/proc/self/exe")
                .env_clear()
                .envs(super::super::worker::plugin_paths())
                .env(ISOLATED, "1")
                .arg("stalled_demux_teardown_cannot_exhaust_private_readers")
                .output()?;
            ensure!(
                done.status.success(),
                "{}",
                String::from_utf8_lossy(&done.stdout)
            );
            return Ok(());
        }
        let healthy = fixture()?;
        let files = (0..4).map(|_| fixture()).collect::<Result<Vec<_>>>()?;
        let mut tasks = Vec::new();
        let started = Instant::now();
        for file in &files {
            let input = file.try_clone()?;
            tasks.push(std::thread::spawn(move || {
                index(&input, &|| true, Some(u64::MAX))
            }));
        }
        for file in &files {
            // The helper holds an independent lock only once its streaming
            // thread is wedged. Its eventual release proves process exit.
            loop {
                match file.try_lock() {
                    Err(std::fs::TryLockError::WouldBlock) => break,
                    Err(std::fs::TryLockError::Error(e)) => return Err(e.into()),
                    Ok(()) => file.unlock()?,
                }
                ensure!(
                    started.elapsed() < Duration::from_secs(2),
                    "Stall not reached"
                );
                std::thread::sleep(Duration::from_millis(5));
            }
            assert_eq!(
                read(file, &|| true).unwrap_err().to_string(),
                "Frame lookup busy"
            );
        }
        assert_eq!(
            read(&healthy, &|| true).unwrap_err().to_string(),
            "Frame lookup busy"
        );
        for task in tasks {
            assert!(task.join().unwrap().is_err());
        }
        // The caller's timeout may fire before its supervisor reaps the
        // helper. The permit covers the entire lifetime of that helper.
        let cleanup = Instant::now();
        while !INDEXING.lock().unwrap().is_empty() {
            ensure!(
                cleanup.elapsed() < Duration::from_secs(3),
                "Index worker was not reaped"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
        for file in &files {
            file.try_lock()?;
            file.unlock()?;
        }
        assert_eq!(read(&healthy, &|| true)?.len(), 50);
        assert_eq!(
            super::super::covering_frame(&healthy, 1.025, &|| true),
            Some(1.)
        );
        Ok(())
    }
    #[test]
    fn orders_reordered_frames_in_the_playback_clock() -> Result<()> {
        let file = fixture()?;
        assert!(read(&file, &|| false).is_err());
        let times = read(&file, &|| true)?;
        assert_eq!(times, (0..50).map(|i| i as f64 / 25.).collect::<Vec<_>>());
        assert!(read(&tempfile::tempfile()?, &|| true).is_err());
        Ok(())
    }

    #[test]
    fn targeted_lookup_preserves_reordered_pts() -> Result<()> {
        let file = fixture()?;
        for i in [0, 5, 24, 25, 41, 49] {
            let original = i as f64 / 25.;
            let at = original + 0.025;
            assert_eq!(
                super::super::covering_frame(&file, at, &|| true),
                Some(original)
            );
        }
        Ok(())
    }
}
