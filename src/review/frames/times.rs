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

const MAX_SAMPLES: usize = 32_768;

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
    index(file, active, demux)
}

fn index(
    file: &File,
    active: &dyn Fn() -> bool,
    run: impl FnOnce(&File, &dyn Fn() -> bool) -> Result<Vec<f64>> + Send + 'static,
) -> Result<Vec<f64>> {
    let started = Instant::now();
    ensure!(active(), "Cancelled");
    let meta = file.metadata()?;
    ensure!(
        meta.is_file() && (1..=512 << 20).contains(&meta.len()),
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
        move |active| run(&file, active),
    )
}

fn demux(file: &File, active: &dyn Fn() -> bool) -> Result<Vec<f64>> {
    let started = Instant::now();
    ensure!(active(), "Cancelled");
    let pipeline = gst::parse::launch(
        "filesrc name=input ! qtdemux name=m m.video_0 ! \
         fakesink name=packets enable-last-sample=false sync=false async=false",
    )?
    .downcast::<gst::Pipeline>()
    .ok()
    .context("Missing index pipeline")?;
    pipeline
        .by_name("input")
        .context("Missing source")?
        .set_property("location", format!("/proc/self/fd/{}", file.as_raw_fd()));
    let bus = pipeline.bus().context("Missing bus")?;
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
    let result: Result<()> = (|| {
        pipeline.set_state(gst::State::Playing)?;
        loop {
            let message = bus.timed_pop_filtered(
                gst::ClockTime::from_mseconds(20),
                &[gst::MessageType::Error, gst::MessageType::Eos],
            );
            ensure!(
                active() && started.elapsed() < Duration::from_secs(3),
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
        Ok(())
    })();
    let stopped = pipeline.set_state(gst::State::Null);
    result?;
    stopped?;
    let mut stamps = std::mem::take(&mut *stamps()?);
    // A B frame can arrive after a reference frame with a later PTS.
    stamps.sort_unstable();
    stamps.dedup();
    ensure!(!stamps.is_empty(), "Missing presentation times");
    Ok(stamps.into_iter().map(|ns| ns as f64 / 1e9).collect())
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
    let pipeline = gst::parse::launch(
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
    fn orders_reordered_frames_in_the_playback_clock() -> Result<()> {
        let file = fixture()?;
        assert!(read(&file, &|| false).is_err());
        let times = read(&file, &|| true)?;
        assert_eq!(times, (0..50).map(|i| i as f64 / 25.).collect::<Vec<_>>());
        assert!(read(&tempfile::tempfile()?, &|| true).is_err());
        Ok(())
    }

    #[test]
    fn stalled_demux_teardown_cannot_exhaust_private_readers_with_repeated_steps() -> Result<()> {
        use std::sync::mpsc;
        let healthy = fixture()?;
        let mut blocked = Vec::new();
        for _ in 0..2 {
            let file = fixture()?;
            let (running, started) = mpsc::sync_channel(1);
            let (release, wait) = mpsc::sync_channel(1);
            let (stopped, done) = mpsc::sync_channel(1);
            let active = || started.try_recv().is_err();
            let result = index(&file, &active, move |file, active| {
                // Hold a streaming thread in a pad probe while NULL waits.
                let pipeline =
                    gst::parse::launch("filesrc name=src ! fakesink name=out sync=false")?
                        .downcast::<gst::Pipeline>()
                        .unwrap();
                pipeline
                    .by_name("src")
                    .unwrap()
                    .set_property("location", format!("/proc/self/fd/{}", file.as_raw_fd()));
                let (signal, entered) = mpsc::sync_channel(1);
                let wait = Mutex::new(wait);
                pipeline
                    .by_name("out")
                    .unwrap()
                    .static_pad("sink")
                    .unwrap()
                    .add_probe(gst::PadProbeType::BUFFER, move |_, _| {
                        let _ = signal.send(());
                        let _ = wait.lock().unwrap().recv_timeout(Duration::from_secs(5));
                        gst::PadProbeReturn::Remove
                    })
                    .context("No blocking probe")?;
                pipeline.set_state(gst::State::Playing)?;
                entered.recv_timeout(Duration::from_secs(2))?;
                running.send(())?;
                pipeline.set_state(gst::State::Null)?;
                stopped.send(active())?;
                Ok(vec![])
            });
            assert!(result.is_err());
            assert_eq!(
                read(&file, &|| true).unwrap_err().to_string(),
                "Frame lookup busy"
            );
            blocked.push((release, done));
        }
        assert_eq!(read(&healthy, &|| true)?.len(), 50);
        for (release, done) in blocked {
            release.send(())?;
            assert!(!done.recv_timeout(Duration::from_secs(2))?);
        }
        Ok(())
    }
}
