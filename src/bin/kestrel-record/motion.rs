//! Motion analysis runs on a low-resolution branch of the same camera stream.
//! Unselected, compressed fragments live in a private, memory-backed directory.
use super::Camera;
use anyhow::{ensure, Context, Result};
use gst::prelude::*;
use kestrel_wall::zones::{self, Settings};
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
const PIXELS: usize = zones::WIDTH * zones::HEIGHT;

struct Detector {
    previous: Vec<u8>,
    changed: bool,
    hits: VecDeque<f64>,
    last_frame: Option<Instant>,
    settings: Settings,
    mask: Vec<bool>,
    threshold: usize,
}

impl Default for Detector {
    fn default() -> Self {
        let settings = Settings::default();
        Self {
            previous: Vec::new(),
            changed: false,
            hits: VecDeque::new(),
            last_frame: None,
            mask: vec![true; PIXELS],
            threshold: settings.threshold(),
            settings,
        }
    }
}

impl Detector {
    fn configure(&mut self, settings: Settings) {
        if settings == self.settings {
            return;
        }
        self.mask = settings.mask();
        let active = self.mask.iter().filter(|&&on| on).count();
        // Very small zones must be able to trigger. Keep the previous threshold
        // for ordinary coverage and cap it at a quarter of the watched pixels.
        self.threshold = settings.threshold().min(active.div_ceil(4).max(1));
        self.settings = settings;
        self.changed = false;
        self.previous.clear();
        // Preserve earlier hits so editing a zone cannot truncate an event.
    }

    // Use the pipeline's running time, like splitmuxsink's fragment messages.
    // Wall-clock jumps and decode latency must not shift hits to a different clip.
    fn observe_buffer(&mut self, pad: &gst::Pad, buf: &gst::BufferRef) -> Option<()> {
        let segment = pad.sticky_event::<gst::event::Segment>(0)?;
        let segment = segment.segment().downcast_ref::<gst::ClockTime>()?;
        let stamp = segment.to_running_time(buf.pts()?)?;
        let data = buf.map_readable().ok()?;
        self.observe(&data, stamp.nseconds() as f64 / 1e9);
        Some(())
    }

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
            .zip(&self.mask)
            .filter(|((a, b), enabled)| **enabled && a.abs_diff(**b) >= 24)
            .take(self.threshold)
            .count();
        let changed = count == self.threshold;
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
    waiting: VecDeque<(Instant, f64, Segment)>,
    invalid_settings: bool,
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
            .add_probe(gst::PadProbeType::BUFFER, move |pad, info| {
                if let (Some(buf), Ok(mut d)) = (info.buffer(), state.lock()) {
                    d.observe_buffer(pad, buf);
                }
                gst::PadProbeReturn::Ok
            })
            .context("Could not attach motion detector")?;
        Ok(Self {
            buffer,
            output: output.to_owned(),
            detector,
            waiting: VecDeque::new(),
            invalid_settings: false,
        })
    }

    pub fn reload(&mut self, config: &Path, cam: &Camera) {
        match zones::load(&zones::settings_path(config, &cam.id)) {
            Ok(settings) => {
                if let Ok(mut d) = self.detector.lock() {
                    d.configure(settings);
                }
                self.invalid_settings = false;
            }
            Err(_) => {
                if !self.invalid_settings {
                    eprintln!(
                        "{}: invalid motion zones, keeping previous settings",
                        cam.id
                    );
                }
                self.invalid_settings = true;
            }
        }
    }

    pub fn push(&mut self, start: f64, segment: Segment) {
        self.waiting.push_back((Instant::now(), start, segment));
    }

    pub fn flush(&mut self, db: &Connection, cam: &Camera, root: &Path, drain: bool) -> Result<()> {
        while let Some((closed, start, seg)) = self.waiting.front() {
            let hit = self
                .detector
                .lock()
                .map_err(|_| anyhow::anyhow!("Motion detector failed"))?
                .overlaps(*start, start + (seg.end - seg.start));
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
    fn exclusion_wins_and_edits_keep_prior_hits() {
        let mut d = Detector::default();
        let top = zones::Zone {
            x: 0.,
            y: 0.,
            w: 1.,
            h: 0.5,
            exclude: false,
        };
        d.configure(Settings {
            zones: vec![
                top.clone(),
                zones::Zone {
                    w: 0.5,
                    exclude: true,
                    ..top
                },
            ],
            ..Default::default()
        });
        let mut frame = vec![0; PIXELS];
        for i in 0..3 {
            frame[..80].fill(if i == 1 { 255 } else { 0 });
            frame[PIXELS / 2..].fill(if i == 1 { 255 } else { 0 });
            d.observe(&frame, i as f64);
        }
        assert!(d.hits.is_empty());
        frame[80..160].fill(255);
        d.observe(&frame, 3.);
        frame[80..160].fill(0);
        d.observe(&frame, 4.);
        d.configure(Settings::default());
        assert_eq!(d.hits, [4.]);
        assert!(!d.changed);
    }

    #[test]
    fn movement_uses_running_time_even_with_a_nonzero_pts_origin() {
        gst::init().unwrap();
        let pad = gst::Pad::builder(gst::PadDirection::Sink).build();
        pad.set_active(true).unwrap();
        assert!(pad.send_event(gst::event::StreamStart::new("test")));
        let mut segment = gst::FormattedSegment::<gst::ClockTime>::new();
        segment.set_start(gst::ClockTime::from_seconds(400));
        assert!(pad.send_event(gst::event::Segment::new(&segment)));
        let mut detector = Detector::default();
        for (second, value) in [(400, 10), (401, 150), (402, 10)] {
            let mut buf = gst::Buffer::from_slice(vec![value as u8; PIXELS]);
            buf.get_mut()
                .unwrap()
                .set_pts(gst::ClockTime::from_seconds(second));
            detector.observe_buffer(&pad, &buf).unwrap();
        }
        assert_eq!(detector.hits, [2.0]);
        assert!(detector.overlaps(0., 10.));
        assert!(!detector.overlaps(400., 410.));
        pad.set_active(false).unwrap();
    }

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
