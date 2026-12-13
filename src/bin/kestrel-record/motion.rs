//! Motion analysis runs on a low-resolution branch of the same camera stream.
//! Unselected, compressed fragments live in a private, memory-backed directory.
use super::{now, Camera};
use anyhow::{ensure, Context, Result};
use gst::prelude::*;
use nix::sys::statfs::{statfs, TMPFS_MAGIC};
use rusqlite::Connection;
use std::{
    collections::VecDeque,
    fs,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

const BEFORE: f64 = 5.;
const AFTER: f64 = 10.;
const PIXELS: usize = 160 * 90;

#[derive(Default)]
struct Detector {
    previous: Vec<u8>,
    changed: bool,
    hits: VecDeque<f64>,
    last_frame: Option<Instant>,
}

impl Detector {
    fn observe(&mut self, frame: &[u8], time: f64) {
        if frame.len() != PIXELS {
            return;
        }
        self.last_frame = Some(Instant::now());
        // Ignore small per-pixel noise. Require two successive changes to
        // reject a single exposure adjustment or isolated compression glitch.
        let count = self
            .previous
            .iter()
            .zip(frame)
            .filter(|(a, b)| a.abs_diff(**b) >= 24)
            .count();
        let changed = count >= 35;
        if changed && self.changed {
            self.hits.push_back(time);
            if self.hits.len() > 2048 {
                self.hits.pop_front();
            }
        }
        self.changed = changed;
        self.previous.clear();
        self.previous.extend_from_slice(frame);
    }

    fn overlaps(&self, start: f64, end: f64) -> bool {
        self.hits
            .iter()
            .any(|&t| t >= start - AFTER && t <= end + BEFORE)
    }
}

pub(super) fn branch(codec: &str) -> String {
    let decode = if gst::ElementFactory::find(&format!("nv{codec}dec")).is_some()
        && gst::ElementFactory::find("cudadownload").is_some()
    {
        format!("nv{codec}dec max-display-delay=0 ! video/x-raw(memory:CUDAMemory) ! \
            videorate drop-only=true ! video/x-raw(memory:CUDAMemory),framerate=3/1 ! cudadownload ! video/x-raw")
    } else {
        format!("avdec_{codec} ! videorate drop-only=true ! video/x-raw,framerate=3/1")
    };
    format!("tee name=encoded encoded. ! queue ! {decode} ! queue leaky=downstream max-size-buffers=2 ! \
        videoscale add-borders=false ! video/x-raw,width=160,height=90 ! videoconvert ! \
        video/x-raw,format=GRAY8 ! fakesink name=detector sync=false async=false encoded. ! ")
}

pub(super) struct Segment {
    pub path: PathBuf,
    pub start: f64,
    pub end: f64,
}

pub(super) struct Motion {
    pub buffer: tempfile::TempDir,
    output: PathBuf,
    detector: Arc<Mutex<Detector>>,
    waiting: VecDeque<(Instant, Segment)>,
}

impl Motion {
    pub fn attach(sink: &gst::Element, output: &Path) -> Result<Self> {
        let ram = glib::user_runtime_dir();
        ensure!(
            statfs(&ram)?.filesystem_type() == TMPFS_MAGIC,
            "Motion buffering requires a tmpfs runtime directory"
        );
        let buffer = tempfile::Builder::new()
            .prefix("kestrel-buffer-")
            .tempdir_in(ram)?;
        let detector = Arc::new(Mutex::new(Detector::default()));
        let state = detector.clone();
        sink.static_pad("sink")
            .context("Missing detector input")?
            .add_probe(gst::PadProbeType::BUFFER, move |_, info| {
                if let Some(buf) = info.buffer() {
                    if let Ok(data) = buf.map_readable() {
                        if let Ok(mut d) = state.lock() {
                            d.observe(&data, now());
                        }
                    }
                }
                gst::PadProbeReturn::Ok
            })
            .context("Could not attach motion detector")?;
        Ok(Self {
            buffer,
            output: output.to_owned(),
            detector,
            waiting: VecDeque::new(),
        })
    }

    pub fn push(&mut self, segment: Segment) {
        self.waiting.push_back((Instant::now(), segment));
    }

    pub fn flush(&mut self, db: &Connection, cam: &Camera, root: &Path, drain: bool) -> Result<()> {
        while let Some((closed, seg)) = self.waiting.front() {
            let hit = self
                .detector
                .lock()
                .map_err(|_| anyhow::anyhow!("Motion detector failed"))?
                .overlaps(seg.start, seg.end);
            if !hit && !drain && closed.elapsed().as_secs_f64() < BEFORE {
                break;
            }
            if hit {
                super::events::save(db, &self.output, root, cam, seg)?;
            }
            fs::remove_file(&seg.path)?;
            self.waiting.pop_front();
        }
        Ok(())
    }

    pub fn healthy(&self, since: Instant) -> bool {
        self.detector
            .lock()
            .is_ok_and(|d| d.last_frame.unwrap_or(since).elapsed() < Duration::from_secs(30))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn noise_is_ignored_and_a_moving_patch_keeps_pre_and_post_roll() {
        let mut d = Detector::default();
        let mut frame = vec![80; PIXELS];
        d.observe(&frame, 0.);
        frame.fill(85);
        d.observe(&frame, 1.);
        frame.fill(110);
        d.observe(&frame, 2.);
        d.observe(&frame, 3.);
        assert!(d.hits.is_empty());
        frame[100..170].fill(230);
        d.observe(&frame, 19.);
        frame[100..170].fill(110);
        d.observe(&frame, 20.);
        assert!(!d.overlaps(1., 14.9));
        assert!(d.overlaps(5., 15.));
        assert!(d.overlaps(30., 40.));
        assert!(!d.overlaps(30.1, 40.));
    }
}
