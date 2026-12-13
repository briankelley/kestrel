//! Motion analysis runs on a low-resolution branch of the same camera stream.
//! Unselected fragments have no directory entries and disappear on process exit.
use super::{publish::Publisher, Camera};
use anyhow::{ensure, Context, Result};
use gst::prelude::*;
use kestrel_wall::zones::{self, Settings};
use nix::sys::statfs::{statfs, TMPFS_MAGIC};

use std::{
    collections::{HashMap, VecDeque},
    fs::File,
    os::fd::AsRawFd,
    path::PathBuf,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

const BEFORE: f64 = 5.;
const AFTER: f64 = 10.;
const PIXELS: usize = zones::WIDTH * zones::HEIGHT;
// Bound fragments retained outside the writer, even on a burst of unusually
// short segments. Give the writer time to drain during the six-second EOS wait.
const MAX_WAITING: usize = 4;
const WRITER_TIMEOUT: Duration = Duration::from_secs(5);

struct Detector {
    previous: Vec<u8>,
    changed: bool,
    hits: VecDeque<f64>,
    last_frame: Option<Instant>,
    last_motion: Option<u64>,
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
            last_motion: None,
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
            self.last_motion = Some(super::now() as u64);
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

type Buffers = Arc<Mutex<HashMap<PathBuf, (File, PathBuf)>>>;

struct Pending {
    closed: Instant,
    retry_since: Option<Instant>,
    start: f64,
    segment: Segment,
    file: File,
}

pub(super) struct Motion {
    buffers: Buffers,
    detector: Arc<Mutex<Detector>>,
    waiting: VecDeque<Pending>,
}

impl Motion {
    pub fn attach(
        sink: &gst::Element,
        writer: &gst::Element,
        stem: String,
        settings: &Settings,
    ) -> Result<Self> {
        let ram = glib::user_runtime_dir();
        ensure!(
            statfs(&ram)?.filesystem_type() == TMPFS_MAGIC,
            "Motion buffering requires a tmpfs runtime directory"
        );
        // splitmuxsink needs a location string for each new sink. Hold the file
        // open until the matching closed message and pass ownership to the writer.
        // If allocation fails, force an open error instead of a disk fallback.
        let buffers = Buffers::default();
        let open = buffers.clone();
        const INVALID: &str = "/dev/null/missing-motion-buffer";
        writer.set_property("location", INVALID);
        writer.connect("format-location", false, move |args| {
            let allocate = || {
                let index = args.get(1)?.get::<u32>().ok()?;
                let file = tempfile::tempfile_in(&ram).ok()?;
                let path = format!("/proc/self/fd/{}", file.as_raw_fd());
                let name = PathBuf::from(format!("{stem}-{index:08}.part"));
                open.lock().ok()?.insert(PathBuf::from(&path), (file, name));
                Some(path)
            };
            Some(allocate().unwrap_or_else(|| INVALID.to_owned()).to_value())
        });
        let mut d = Detector::default();
        d.configure(settings.clone());
        let detector = Arc::new(Mutex::new(d));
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
            buffers,
            detector,
            waiting: VecDeque::new(),
        })
    }

    pub fn configure(&self, settings: &Settings) {
        if let Ok(mut d) = self.detector.lock() {
            d.configure(settings.clone());
        }
    }

    pub fn push(&mut self, start: f64, mut segment: Segment) -> Result<()> {
        ensure!(
            self.waiting.len() < MAX_WAITING,
            "Motion buffer full. Check storage performance."
        );
        let (file, name) = self
            .buffers
            .lock()
            .map_err(|_| anyhow::anyhow!("Motion buffer failed"))?
            .remove(&segment.path)
            .context("Missing motion fragment")?;
        segment.path = name;
        self.waiting.push_back(Pending {
            closed: Instant::now(),
            retry_since: None,
            start,
            segment,
            file,
        });
        Ok(())
    }

    pub fn pending(&self) -> bool {
        !self.waiting.is_empty() || self.buffers.lock().map_or(true, |open| !open.is_empty())
    }

    pub fn flush(
        &mut self,
        writer: &Publisher,
        camera: &Camera,
        draining: bool,
        eos: bool,
    ) -> Result<()> {
        self.flush_to(draining, eos, |segment, file| {
            writer.save(camera, segment, file)
        })
    }

    fn flush_to(
        &mut self,
        draining: bool,
        eos: bool,
        mut enqueue: impl FnMut(Segment, File) -> Result<Option<(Segment, File)>>,
    ) -> Result<()> {
        let mut i = 0;
        while let Some(front) = self.waiting.get(i) {
            // A selected clip stays selected while waiting for a writer slot.
            let hit = front.retry_since.is_some()
                || self
                    .detector
                    .lock()
                    .map_err(|_| anyhow::anyhow!("Motion detector failed"))?
                    .overlaps(
                        front.start,
                        front.start + (front.segment.end - front.segment.start),
                    );
            // A muxer can finish before the decoder has delivered its final
            // frames. Hold that clip without blocking later confirmed hits.
            if !hit && !eos && (draining || front.closed.elapsed().as_secs_f64() < BEFORE) {
                i += 1;
                continue;
            }
            let mut clip = self.waiting.remove(i).context("Missing buffered clip")?;
            if hit {
                if let Some((segment, file)) = enqueue(clip.segment, clip.file)? {
                    clip.segment = segment;
                    clip.file = file;
                    let elapsed = clip.retry_since.get_or_insert_with(Instant::now).elapsed();
                    self.waiting.insert(i, clip);
                    ensure!(
                        elapsed < WRITER_TIMEOUT,
                        "Motion writer backlog timed out. Check storage performance."
                    );
                    break;
                }
            }
        }
        Ok(())
    }

    pub fn status(&self) -> (kestrel_wall::activity::State, Option<u64>) {
        use kestrel_wall::activity::State;
        let Ok(d) = self.detector.lock() else {
            return (State::Stalled, None);
        };
        let state = match d.last_frame {
            Some(at) if at.elapsed() > Duration::from_secs(5) => State::Stalled,
            Some(_) => State::Watching,
            None => State::Connecting,
        };
        (state, d.last_motion)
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

    fn pending(start: f64) -> Result<Pending> {
        Ok(Pending {
            closed: Instant::now(),
            retry_since: None,
            start,
            segment: Segment {
                path: format!("synthetic-{start}.part").into(),
                start: start + 100.,
                end: start + 110.,
            },
            file: tempfile::tempfile()?,
        })
    }

    #[test]
    fn a_selected_clip_survives_backpressure_and_drain_until_accepted() -> Result<()> {
        let selected = pending(20.)?;
        let fd = selected.file.as_raw_fd();
        let mut motion = Motion {
            buffers: Buffers::default(),
            detector: Arc::default(),
            waiting: VecDeque::from([pending(0.)?, selected]),
        };
        motion.detector.lock().unwrap().hits.push_back(22.);
        // The earlier clip still awaits decoder EOS. It must not hold up
        // the later confirmed hit, even if fragments close out of order.
        motion.flush_to(true, false, |segment, file| {
            assert_eq!(file.as_raw_fd(), fd);
            Ok(Some((segment, file)))
        })?;
        assert!(motion.waiting[1].retry_since.is_some());
        // Selection is sticky even if the detector no longer retains the hit.
        motion.detector.lock().unwrap().hits.clear();
        motion.flush_to(true, true, |segment, file| Ok(Some((segment, file))))?;
        assert_eq!(motion.waiting.len(), 1);
        assert!(motion.pending());
        let mut saved = Vec::new();
        motion.flush_to(true, true, |segment, file| {
            saved.push((segment.start, file.as_raw_fd()));
            Ok(None)
        })?;
        assert_eq!(saved, [(120., fd)]);
        assert!(!motion.pending());
        Ok(())
    }

    #[test]
    fn persistent_backpressure_is_bounded_and_never_reports_a_clean_drain() -> Result<()> {
        let mut clip = pending(0.)?;
        clip.retry_since = Some(Instant::now() - WRITER_TIMEOUT);
        let mut motion = Motion {
            buffers: Buffers::default(),
            detector: Arc::default(),
            waiting: VecDeque::from([clip]),
        };
        let err = motion
            .flush_to(true, true, |segment, file| Ok(Some((segment, file))))
            .unwrap_err();
        assert!(err.to_string().contains("backlog timed out"));
        assert!(motion.pending());
        for i in 1..MAX_WAITING {
            motion.waiting.push_back(pending(i as f64)?);
        }
        let error = motion.push(50., pending(50.)?.segment).unwrap_err();
        assert!(error.to_string().contains("buffer full"));
        assert_eq!(motion.waiting.len(), MAX_WAITING);
        Ok(())
    }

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
