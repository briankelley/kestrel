//! Motion analysis runs on a low-resolution branch of the same camera stream.
//! Unselected fragments have no directory entries and disappear on process exit.
use super::{buffer::Buffers, publish::Publisher, Camera};
use anyhow::{ensure, Context, Result};
use gst::prelude::*;
use kestrel_wall::{
    changes::{CompiledMask, Sample, Tracker},
    model::{
        recording::{DEFAULT_POST, DEFAULT_PRE},
        RecordingPolicy, MAX_MARKS,
    },
    stream,
    zones::{self, Settings},
};

use std::{
    collections::VecDeque,
    fs::File,
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
    time::{Duration, Instant},
};

const MAX_INTERVAL: Duration = Duration::from_secs(30);

const PIXELS: usize = zones::WIDTH * zones::HEIGHT;
const SAMPLE_LIFETIME: Duration = Duration::from_secs(2);
// Two B pictures and their reference may leave the decoder together.
// The queue's default one-second limit discards slow samples even when
// there is room. Keep the byte limit and drop stale work on overload.
const SAMPLE_QUEUE: &str = "queue leaky=downstream max-size-buffers=3 max-size-time=0";
// Keep dropping stale access units before a slow decoder can block the
// shared tee. The recording queue remains lossless.
const ANALYSIS_QUEUE: &str = "queue name=motion_input leaky=downstream max-size-buffers=16 max-size-time=0 max-size-bytes=4194304";
const STREAM_BREAK: &str = "kestrel-motion-break";
const INVALID_FRAME: gst::BufferFlags = gst::BufferFlags::CORRUPTED.union(gst::BufferFlags::GAP);
// Bound fragments retained outside the writer, even on a burst of unusually
// short segments. Give the writer time to drain during the six-second EOS wait.
const MAX_WAITING: usize = 4;
const WRITER_TIMEOUT: Duration = Duration::from_secs(5);

// Keep the validated pair with the camera, across capture reconnects.
// A malformed replacement must not freeze the schedule on the last rule.
#[derive(Default)]
pub(super) struct Rules {
    profile: zones::Profile,
    paused: bool,
    minute: Option<u16>,
    pub(super) invalid: bool,
}

impl Rules {
    pub(super) fn pause(&mut self, paused: bool, motion: Option<&Motion>) {
        if self.paused != paused {
            self.paused = paused;
            self.apply(motion, false);
        }
    }

    fn apply(&self, motion: Option<&Motion>, clock_only: bool) {
        if let Some(motion) = motion {
            if let Ok(mut detector) = motion.detector.lock() {
                detector.apply(self, clock_only);
            }
        }
    }

    pub(super) fn active(&self) -> &Settings {
        self.minute
            .map_or(&self.profile.day, |minute| self.profile.at(minute))
    }

    #[cfg(test)]
    pub(super) fn reload(
        &mut self,
        path: &Path,
        camera: &str,
        minute: Option<u16>,
        motion: Option<&Motion>,
    ) {
        self.update(Some(zones::load_profile(path)), camera, minute, motion);
    }

    pub(super) fn update(
        &mut self,
        result: Option<Result<zones::Profile>>,
        camera: &str,
        minute: Option<u16>,
        motion: Option<&Motion>,
    ) {
        // If the clock is temporarily unavailable, keep the last local
        // minute. Use the day rule until the first successful clock read.
        let minute = minute.or(self.minute);
        let before = self.minute;
        let mut clock_only = minute != before;
        self.minute = minute;
        match result {
            Some(Ok(profile)) => {
                // A simultaneous edit elsewhere in the schedule must not
                // interrupt a qualifying pair across this boundary.
                clock_only &= before.zip(minute).is_some_and(|(from, to)| {
                    self.profile.at(from) == profile.at(from)
                        && self.profile.at(to) == profile.at(to)
                });
                self.profile = profile;
                self.invalid = false;
            }
            None => {}
            Some(Err(_)) => {
                if !self.invalid {
                    eprintln!("{camera}: invalid motion settings, keeping previous rules");
                }
                self.invalid = true;
            }
        }
        self.apply(motion, clock_only);
    }
}

struct Detector {
    previous: Vec<u8>,
    changes: Sample,
    comparisons: u8,
    // A clock switch can discard a motion comparison without changing
    // the camera's cadence or restarting its warmup allowance.
    cadence_samples: u8,
    comparison_id: u64,
    interval: Option<Duration>,
    cadence: Option<Duration>,
    variable: bool,
    hits: VecDeque<Duration>,
    before: Duration,
    after: Duration,
    last_frame: Option<Instant>,
    analyzed_through: Option<Duration>,
    last_motion: Option<(u64, u64)>,
    settings: Settings,
    paused: bool,
    mask: CompiledMask,
    tracker: Tracker,
}

impl Default for Detector {
    fn default() -> Self {
        let settings = Settings::default();
        Self {
            previous: Vec::new(),
            changes: Sample::default(),
            comparisons: 0,
            cadence_samples: 0,
            comparison_id: 0,
            interval: None,
            cadence: None,
            variable: false,
            hits: VecDeque::new(),
            before: Duration::from_secs(u64::from(DEFAULT_PRE)),
            after: Duration::from_secs(u64::from(DEFAULT_POST)),
            last_frame: None,
            analyzed_through: None,
            last_motion: None,
            paused: false,
            mask: CompiledMask::new(&settings),
            tracker: Tracker::default(),
            settings,
        }
    }
}

impl Detector {
    fn apply(&mut self, rules: &Rules, clock_only: bool) {
        if self.paused != rules.paused {
            self.paused = rules.paused;
            // Do not carry a qualifying pair or a hold timer across a pause.
            // Already earned hits still select their original buffered clips.
            self.reset_comparisons();
        }
        self.configure(rules.active(), clock_only);
    }

    fn configure(&mut self, settings: &Settings, clock_only: bool) {
        if settings == &self.settings {
            return;
        }
        let mask = CompiledMask::new(settings);
        self.tracker.reset();
        if clock_only && !settings.advanced() && !self.settings.advanced() {
            // The video is continuous. Keep the baseline and at most the
            // last qualifying comparison, never a completed sample from
            // the old period. Leave the raw change maps intact for drafts.
            self.comparisons = u8::from(self.comparisons > 0 && self.can_carry(&mask));
        } else {
            self.reset_comparisons();
        }
        self.mask = mask;
        self.settings.clone_from(settings);
    }

    fn can_carry(&self, mask: &CompiledMask) -> bool {
        // The last comparison must qualify under each complete rule. The
        // watched areas can differ, even when both see the same movement.
        // The next frame still needs to pass the incoming rule as usual.
        let old = self.mask.score(&self.changes);
        let new = mask.score(&self.changes);
        old.changed >= old.threshold && new.changed >= new.threshold
    }

    fn reset_comparisons(&mut self) {
        // Preserve earlier hits across zone edits and stream discontinuities.
        self.previous.clear();
        self.changes = Sample::default();
        self.comparisons = 0;
        self.cadence_samples = 0;
        self.comparison_id = 0;
        self.tracker.reset();
        self.cadence = None;
        self.variable = false;
    }

    fn set_rate(&mut self, caps: &gst::CapsRef) {
        let interval = caps
            .structure(0)
            .and_then(|s| s.get::<gst::Fraction>("framerate").ok())
            .filter(|fps| fps.numer() > 0 && fps.denom() > 0)
            .map(|fps| {
                Duration::from_secs_f64(
                    (f64::from(fps.denom()) / f64::from(fps.numer()))
                        .min(MAX_INTERVAL.as_secs_f64()),
                )
            })
            .unwrap_or_default();
        self.interval = Some(interval);
    }

    fn late_after(&self) -> Duration {
        // Allow for RTSP jitter buffering and decode at slow negotiated rates.
        Duration::from_secs(5).max(self.period() + Duration::from_secs(3))
    }

    fn period(&self) -> Duration {
        // Drop-only caps set a ceiling. Until a slow cadence settles,
        // allow a camera at the supported floor plus RTSP jitter.
        let learning_slow = self.cadence_samples == 0
            && self.cadence.is_some_and(|gap| gap > Duration::from_secs(3));
        if self.variable || learning_slow {
            return MAX_INTERVAL;
        }
        self.interval
            .unwrap_or_default()
            .max(self.cadence.unwrap_or(MAX_INTERVAL))
    }

    fn deadline(&self) -> Duration {
        Duration::from_secs(30).max(self.period() + Duration::from_secs(8))
    }

    fn attach(sink: &gst::Element, state: Arc<Mutex<Self>>) -> Result<()> {
        let rate = sink
            .parent()
            .and_downcast::<gst::Bin>()
            .and_then(|bin| bin.by_name("motion_rate"))
            .context("Missing motion sampler")?;
        let output = rate.static_pad("src").context("Missing sampler output")?;
        if let Some(input) = sink
            .parent()
            .and_downcast::<gst::Bin>()
            .and_then(|bin| bin.by_name("motion_input"))
        {
            guard_analysis(&input, output.clone())?;
        }
        let probes = gst::PadProbeType::BUFFER | gst::PadProbeType::EVENT_DOWNSTREAM;
        // videorate can consume GAP events and clear DISCONT and GAP flags.
        // Send a serialized marker through the downstream queue so that older
        // frames waiting there are still scored before we reset the baseline.
        rate.static_pad("sink")
            .context("Missing sampler input")?
            .add_probe(probes, move |_, info| {
                let flags = info
                    .buffer()
                    .map_or(gst::BufferFlags::empty(), |b| b.flags());
                let gap = info
                    .event()
                    .is_some_and(|e| e.type_() == gst::EventType::Gap);
                if gap || flags.intersects(INVALID_FRAME | gst::BufferFlags::DISCONT) {
                    output.push_event(gst::event::CustomDownstream::new(
                        gst::Structure::new_empty(STREAM_BREAK),
                    ));
                }
                if flags.intersects(INVALID_FRAME) {
                    stream::DISCARD_PROBE_DATA
                } else {
                    gst::PadProbeReturn::Ok
                }
            })
            .context("Could not monitor motion continuity")?;

        // A gap can be a serialized event with no corresponding buffer.
        let pad = sink.static_pad("sink").context("Missing detector input")?;
        pad.add_probe(probes, move |pad, info| {
            if let Ok(mut detector) = state.lock() {
                if let Some(buf) = info.buffer() {
                    detector.observe_buffer(pad, buf);
                } else if let Some(gst::EventView::Caps(event)) = info.event().map(|e| e.view()) {
                    detector.set_rate(event.caps());
                } else if info.event().is_some_and(|e| {
                    e.type_() == gst::EventType::Gap
                        || e.structure().is_some_and(|s| s.name() == STREAM_BREAK)
                }) {
                    detector.reset_comparisons();
                }
            }
            gst::PadProbeReturn::Ok
        })
        .context("Could not attach motion detector")?;
        Ok(())
    }

    // Use the pipeline's running time, like splitmuxsink's fragment messages.
    // Wall-clock jumps and decode latency must not shift hits to a different clip.
    fn observe_buffer(&mut self, pad: &gst::Pad, buf: &gst::BufferRef) {
        let read = || {
            // A gap or damaged frame followed by a clean image can otherwise
            // look like two consecutive changes, even on a static scene.
            if buf.flags().intersects(INVALID_FRAME) {
                return None;
            }
            let segment = pad.sticky_event::<gst::event::Segment>(0)?;
            let segment = segment.segment().downcast_ref::<gst::ClockTime>()?;
            let stamp = segment.to_running_time(buf.pts()?)?;
            Some((
                buf.map_readable().ok()?,
                Duration::from_nanos(stamp.nseconds()),
            ))
        };
        if let Some((data, time)) = read() {
            // A clean first frame after a break is a new baseline. Do not
            // compare it to an unrelated image from before the interruption.
            if buf.flags().contains(gst::BufferFlags::DISCONT) {
                self.reset_comparisons();
            }
            self.observe(&data, time);
        } else {
            self.reset_comparisons();
        }
    }

    fn observe(&mut self, frame: &[u8], time: Duration) {
        if frame.len() != PIXELS {
            self.reset_comparisons();
            return;
        }
        // A drop-only sampler advertises a ceiling. A healthy feed can
        // run more slowly. An isolated long gap starts a new baseline,
        // but repeatedly slow samples need not be evenly spaced. A feed
        // varying during warmup could otherwise fail to produce even one
        // comparison. A pause after an established steady rate still resets.
        if let Some(last) = self.analyzed_through {
            let gap = time.saturating_sub(last);
            let tolerance = Duration::from_secs(1);
            let period = self
                .interval
                .unwrap_or_default()
                .max(Duration::from_secs(2));
            let steady = self
                .cadence
                .is_some_and(|previous| gap.abs_diff(previous) <= tolerance);
            let slow = gap > period + tolerance;
            // A slow baseline followed by a shorter interval can be
            // variable too. Two normal intervals end that allowance.
            let variable = self.cadence.is_some_and(|previous| {
                let was_slow = previous > period + tolerance;
                (self.variable && (slow || was_slow))
                    || (was_slow && !steady && self.cadence_samples < 2)
            });
            if time < last || gap > MAX_INTERVAL + tolerance {
                self.reset_comparisons();
            } else {
                if slow && !steady && !variable {
                    self.reset_comparisons();
                }
                self.variable = variable;
                self.cadence = Some(gap.min(MAX_INTERVAL));
            }
        }
        self.last_frame = Some(Instant::now());
        self.analyzed_through = Some(time);
        if self.previous.is_empty() {
            self.previous.extend_from_slice(frame);
            return;
        }
        if !self.changes.advance(&self.previous, frame) {
            self.reset_comparisons();
            return;
        }
        self.previous.copy_from_slice(frame);
        self.comparisons = (self.comparisons + 1).min(2);
        self.cadence_samples = (self.cadence_samples + 1).min(2);
        // Count quiet pairs too. A polling editor must see every pair in
        // this stream before crediting an uninterrupted duration.
        self.comparison_id = kestrel_wall::activity::next_comparison(self.comparison_id);
        // Keep the analysis watermark, health and zone previews live.
        if !self.paused && self.qualified(time) {
            self.hits.push_back(time);
            self.last_motion = Some((super::now() as u64, glib::monotonic_time() as u64));
            if self.hits.len() > MAX_MARKS {
                self.hits.pop_front();
            }
        }
    }

    fn qualified(&mut self, time: Duration) -> bool {
        self.comparisons == 2
            && self
                .tracker
                .observe(&self.mask, &self.changes, time)
                .score
                .triggered
    }

    fn overlaps(&self, start: Duration, end: Duration) -> bool {
        let earliest = start.saturating_sub(self.after);
        let latest = end.saturating_add(self.before);
        self.hits.iter().any(|&t| t >= earliest && t <= latest)
    }
}

// A downstream-leaky queue sets DISCONT on its next output after a drop.
// Keep deltas out of the decoder until a clean independent picture arrives.
// Serialize the break with analysis output even if a decoder clears flags.
fn guard_analysis(input: &gst::Element, sampler: gst::Pad) -> Result<()> {
    let waiting = AtomicBool::new(true);
    input
        .static_pad("src")
        .context("Missing motion input")?
        .add_probe(
            gst::PadProbeType::BUFFER | gst::PadProbeType::EVENT_DOWNSTREAM,
            move |_, info| {
                let flags = info
                    .buffer()
                    .map_or(gst::BufferFlags::empty(), |buf| buf.flags());
                let gap = info
                    .event()
                    .is_some_and(|e| e.type_() == gst::EventType::Gap);
                if (gap || flags.intersects(INVALID_FRAME | gst::BufferFlags::DISCONT))
                    && !waiting.swap(true, Ordering::Relaxed)
                {
                    sampler.push_event(gst::event::CustomDownstream::new(
                        gst::Structure::new_empty(STREAM_BREAK),
                    ));
                }
                if let Some(buf) = info.buffer_mut() {
                    if waiting.load(Ordering::Relaxed) {
                        if flags.intersects(INVALID_FRAME | gst::BufferFlags::DELTA_UNIT)
                            || buf.pts().is_none()
                        {
                            return stream::DISCARD_PROBE_DATA;
                        }
                        buf.make_mut().set_flags(gst::BufferFlags::DISCONT);
                        waiting.store(false, Ordering::Relaxed);
                    }
                }
                gst::PadProbeReturn::Ok
            },
        )
        .context("Cannot monitor motion input")?;
    Ok(())
}

pub(super) fn branch(codec: &str) -> String {
    let cuda = gst::ElementFactory::find(&format!("nv{codec}dec")).is_some()
        && gst::ElementFactory::find("cudadownload").is_some();
    let caps = stream::motion_caps(cuda);
    let grid = stream::motion_grid();
    let decode = if cuda {
        let delay = stream::low_delay(codec);
        format!(
            "nv{codec}dec{delay} ! video/x-raw(memory:CUDAMemory) ! \
            videorate name=motion_rate drop-only=true ! {caps} ! cudadownload ! video/x-raw"
        )
    } else {
        let decode = stream::software_live(codec);
        format!("{decode} ! videorate name=motion_rate drop-only=true ! {caps}")
    };
    format!(
        "tee name=encoded encoded. ! {ANALYSIS_QUEUE} ! {decode} ! {SAMPLE_QUEUE} ! \
        {grid} ! fakesink name=detector sync=false async=false encoded. ! "
    )
}

pub(super) struct Segment {
    pub path: PathBuf,
    pub start: f64,
    pub end: f64,
    pub triggers: Option<TriggerWindow>,
}

pub(super) struct TriggerWindow {
    known: Vec<u32>,
    detector: Arc<Mutex<Detector>>,
    start: Duration,
    end: Duration,
}

impl TriggerWindow {
    fn marks(
        detector: &Detector,
        start: Duration,
        end: Duration,
    ) -> impl Iterator<Item = u32> + '_ {
        detector
            .hits
            .iter()
            .copied()
            .filter(move |stamp| (start..end).contains(stamp))
            .filter_map(move |stamp| (stamp - start).as_millis().try_into().ok())
    }

    // Keep the selection snapshot even when later activity has evicted
    // those hits. Also include any late analysis available after copying.
    pub fn packed(&self) -> Option<Vec<u8>> {
        let mut millis = self.known.clone();
        if let Ok(detector) = self.detector.lock() {
            millis.extend(Self::marks(&detector, self.start, self.end));
        }
        // Arrival order can change across a discontinuity. Sort outside the
        // detector lock and collapse hits falling in the same millisecond.
        millis.sort_unstable();
        millis.dedup();
        Some(
            millis
                .into_iter()
                .take(MAX_MARKS)
                .flat_map(u32::to_le_bytes)
                .collect(),
        )
    }
}

struct Pending {
    retry_since: Option<Instant>,
    start: Duration,
    end: Duration,
    segment: Segment,
    file: File,
}

impl Pending {
    // Snapshot a confirmed hit even when a previous clip is still waiting
    // on the writer. The detector ring can advance before the next retry.
    fn select(&mut self, source: &Arc<Mutex<Detector>>) -> Result<(bool, bool)> {
        let end = self.end;
        let detector = source
            .lock()
            .map_err(|_| anyhow::anyhow!("Motion detector failed"))?;
        let hit = self.segment.triggers.is_some()
            || self.retry_since.is_some()
            || detector.overlaps(self.start, end);
        if hit && self.segment.triggers.is_none() {
            self.segment.triggers = Some(TriggerWindow {
                known: TriggerWindow::marks(&detector, self.start, end).collect(),
                detector: source.clone(),
                start: self.start,
                end,
            });
        }
        Ok((
            hit,
            detector
                .analyzed_through
                .is_some_and(|t| t > end.saturating_add(detector.before)),
        ))
    }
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
        rules: &Rules,
    ) -> Result<Self> {
        let buffers = Buffers::attach(writer, stem)?;
        let mut d = Detector::default();
        d.apply(rules, false);
        let detector = Arc::new(Mutex::new(d));
        Detector::attach(sink, detector.clone())?;
        Ok(Self {
            buffers,
            detector,
            waiting: VecDeque::new(),
        })
    }

    // Set once when this stream starts. Stored alongside the observations
    // so selection and the decoder watermark use the exact same interval.
    pub(super) fn configure_buffer(&mut self, policy: RecordingPolicy) {
        if let Ok(mut detector) = self.detector.lock() {
            detector.before = Duration::from_secs(policy.pre_trigger_seconds.into());
            detector.after = Duration::from_secs(policy.post_trigger_seconds.into());
        }
    }

    #[cfg(test)]
    fn configure(&self, settings: &Settings, clock_only: bool) {
        if let Ok(mut d) = self.detector.lock() {
            d.configure(settings, clock_only);
        }
    }

    #[cfg(test)]
    fn sample(&self) -> Option<Sample> {
        self.timed_sample().map(|(_, _, sample)| sample)
    }

    pub fn timed_sample(&self) -> Option<(u64, Duration, Sample)> {
        let d = self.detector.lock().ok()?;
        // Expire the editor's view only. Slow cameras must still trigger
        // on consecutive changes even when frames arrive seconds apart.
        (d.comparisons == 2 && d.last_frame?.elapsed() <= SAMPLE_LIFETIME).then_some((
            d.comparison_id,
            d.analyzed_through?,
            d.changes,
        ))
    }

    fn take_closed(&self, path: &Path) -> Result<(File, PathBuf)> {
        self.buffers
            .files
            .lock()
            .map_err(|_| anyhow::anyhow!("Motion buffer failed"))?
            .remove(path)
            .context("Missing motion fragment")
    }

    pub fn full(&self) -> Result<bool> {
        Ok(self.waiting.len() >= self.waiting_limit()?)
    }

    pub fn drain_slot_occupied(&self) -> Result<bool> {
        // Avoid locking the detector on every bus message below the
        // minimum bound. Extended pre-roll has its own normal capacity.
        Ok(self.waiting.len() > MAX_WAITING && self.waiting.len() > self.waiting_limit()?)
    }

    pub fn discard_closed(&self, path: &Path) -> Result<()> {
        // Drop only the matching closed anonymous file. Earlier selected
        // fragments still have to reach the publisher during this drain.
        self.take_closed(path).map(drop)
    }

    fn waiting_limit(&self) -> Result<usize> {
        let detector = self
            .detector
            .lock()
            .map_err(|_| anyhow::anyhow!("Motion detector failed"))?;
        // Keep the normal backlog bound, allowing one extra buffer per
        // five seconds of requested pre-roll. Tmpfs reservation still applies.
        let extra = detector.before.as_secs().saturating_sub(DEFAULT_PRE.into());
        Ok(MAX_WAITING + usize::try_from(extra.div_ceil(5))?)
    }

    pub fn push(
        &mut self,
        start: Duration,
        duration: Duration,
        mut segment: Segment,
    ) -> Result<()> {
        let limit = self.waiting_limit()?;
        ensure!(
            self.waiting.len() <= limit,
            "Motion drain slot already occupied"
        );
        let (file, name) = self.take_closed(&segment.path)?;
        segment.path = name;
        let mut pending = Pending {
            retry_since: None,
            start,
            end: start + duration,
            segment,
            file,
        };
        // The poller initiates a drain at the normal bound.
        // Reserve exactly one extra slot for the close that caused it,
        // and only when that fragment is already selected for publication.
        if self.waiting.len() < limit || pending.select(&self.detector)?.0 {
            self.waiting.push_back(pending);
        }
        Ok(())
    }

    pub fn pending(&self) -> bool {
        self.awaiting_writer()
            || self
                .buffers
                .files
                .lock()
                .map_or(true, |open| !open.is_empty())
    }

    pub fn awaiting_writer(&self) -> bool {
        !self.waiting.is_empty()
    }

    pub fn accept(&self, message: &gst::MessageRef) -> bool {
        self.buffers.accept(message)
    }

    pub fn reserve_refused(&self) -> bool {
        self.buffers.reserve_refused()
    }

    pub fn cut_off(&self) -> bool {
        self.buffers.cut_off()
    }

    pub fn flush(&mut self, writer: &Publisher, camera: &Camera, eos: bool) -> Result<()> {
        self.flush_to(eos, |segment, file| writer.save(camera, segment, file))
    }

    fn flush_to(
        &mut self,
        eos: bool,
        mut enqueue: impl FnMut(Segment, File) -> Result<Option<(Segment, File)>>,
    ) -> Result<()> {
        let mut i = 0;
        while let Some(front) = self.waiting.get_mut(i) {
            // Fragment closure follows the muxer. A delayed decoder can still
            // report motion within the pre-roll window long after that close.
            // Compare timestamps from the same stream, never host elapsed time.
            // Wall timestamps lose sub-microsecond precision at modern epochs.
            let (hit, analyzed) = front.select(&self.detector)?;
            // Don't let a clip awaiting analysis block later confirmed hits.
            if !hit && !eos && !analyzed {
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

    pub fn last_motion(&self) -> Option<(u64, u64)> {
        self.detector.lock().ok()?.last_motion
    }

    pub fn status(
        &self,
        input_age: Duration,
        capture_age: Duration,
    ) -> kestrel_wall::activity::State {
        use kestrel_wall::activity::State;
        let Ok(d) = self.detector.lock() else {
            return State::Stalled;
        };
        if d.last_frame.is_none() {
            return if capture_age >= d.deadline() {
                State::Stalled
            } else {
                State::Connecting
            };
        }
        if input_age > d.late_after() {
            return State::Stalled;
        }
        match d.last_frame {
            Some(at) if at.elapsed() > d.late_after() => State::Stalled,
            Some(_) => State::Watching,
            None => State::Connecting,
        }
    }

    pub fn healthy(&self, since: Instant) -> bool {
        self.detector.lock().is_ok_and(|d| {
            // Raw CAPS can arrive with the first picture. Until then allow
            // one slow frame plus the usual connection and decode margin.
            d.last_frame.unwrap_or(since).elapsed() < d.deadline()
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::fd::AsRawFd;

    impl TriggerWindow {
        pub fn fixture() -> Self {
            let detector = Detector {
                hits: VecDeque::from([Duration::from_millis(500)]),
                ..Default::default()
            };
            Self {
                known: Vec::new(),
                detector: Arc::new(Mutex::new(detector)),
                start: Duration::ZERO,
                end: Duration::from_secs(1),
            }
        }
    }

    fn secs(value: f64) -> Duration {
        Duration::from_secs_f64(value)
    }

    fn synthetic() -> Motion {
        Motion {
            buffers: Buffers::default(),
            detector: Arc::default(),
            waiting: VecDeque::new(),
        }
    }

    #[test]
    fn blocked_analysis_keeps_mux_lossless_and_restarts_on_a_clean_keyframe() -> Result<()> {
        use std::sync::mpsc;
        gst::init()?;
        let pipe=gst::parse::launch(&format!(
            "appsrc name=source format=time is-live=true ! tee name=encoded \
             encoded. ! {ANALYSIS_QUEUE} ! identity name=decoded ! fakesink name=analysis sync=false async=false \
             encoded. ! fakesink name=mux sync=false async=false"
        ))?.downcast::<gst::Pipeline>().unwrap();
        let source = pipe.by_name("source").unwrap();
        let queue = pipe.by_name("motion_input").unwrap();
        let decoded = pipe.by_name("decoded").unwrap().static_pad("src").unwrap();
        guard_analysis(&queue, decoded.clone())?;
        let (release, wait) = mpsc::channel();
        let wait = Mutex::new(wait);
        let (frames, received) = mpsc::channel();
        decoded
            .add_probe(
                gst::PadProbeType::BUFFER | gst::PadProbeType::EVENT_DOWNSTREAM,
                move |_, info| {
                    if let Some(b) = info.buffer() {
                        let n = b.pts().unwrap().mseconds();
                        let _ = frames.send((n, b.flags().contains(gst::BufferFlags::DISCONT)));
                        if n == 0 {
                            let _ = wait.lock().unwrap().recv_timeout(Duration::from_secs(5));
                        }
                    } else if info
                        .event()
                        .and_then(|e| e.structure())
                        .is_some_and(|s| s.name() == STREAM_BREAK)
                    {
                        let _ = frames.send((u64::MAX, false));
                    }
                    gst::PadProbeReturn::Ok
                },
            )
            .unwrap();
        let (accepted, mux) = mpsc::channel();
        pipe.by_name("mux")
            .unwrap()
            .static_pad("sink")
            .unwrap()
            .add_probe(gst::PadProbeType::BUFFER, move |_, info| {
                let _ = accepted.send(info.buffer().unwrap().pts().unwrap().mseconds());
                gst::PadProbeReturn::Ok
            })
            .unwrap();
        pipe.set_state(gst::State::Playing)?;
        let push = |n| {
            let mut b = gst::Buffer::from_slice(vec![0u8; 16]);
            let buf = b.get_mut().unwrap();
            buf.set_pts(gst::ClockTime::from_mseconds(n));
            if n != 0 && n != 39 {
                buf.set_flags(gst::BufferFlags::DELTA_UNIT);
            }
            source.emit_by_name::<gst::FlowReturn>("push-buffer", &[&b])
        };
        assert_eq!(push(0), gst::FlowReturn::Ok);
        let timeout = Duration::from_secs(2);
        let first = received.recv_timeout(timeout);
        for n in 1..=40 {
            assert_eq!(push(n), gst::FlowReturn::Ok);
        }
        let recorded = (0..=40)
            .map(|_| mux.recv_timeout(timeout))
            .collect::<Result<Vec<_>, _>>();
        release.send(())?;
        let _ = source.emit_by_name::<gst::FlowReturn>("end-of-stream", &[]);
        let done = pipe.bus().unwrap().timed_pop_filtered(
            gst::ClockTime::from_seconds(2),
            &[gst::MessageType::Error, gst::MessageType::Eos],
        );
        pipe.set_state(gst::State::Null)?;
        assert_eq!(recorded?, (0..=40).collect::<Vec<_>>());
        assert_eq!(first?, (0, true));
        assert!(done.is_some_and(|m| m.type_() == gst::MessageType::Eos));
        assert_eq!(
            received.try_iter().collect::<Vec<_>>(),
            [(u64::MAX, false), (39, true), (40, false)]
        );
        Ok(())
    }

    #[test]
    fn sample_queue_takes_a_slow_burst_and_stays_bounded() -> Result<()> {
        gst::init()?;
        let pipe = gst::parse::launch(&format!(
            "fakesrc num-buffers=3 format=time sizetype=fixed sizemax=1 datarate=1 ! \
             {SAMPLE_QUEUE} name=samples ! fakesink name=tail async=false sync=false"
        ))?
        .downcast::<gst::Pipeline>()
        .unwrap();
        let queue = pipe.by_name("samples").unwrap();
        let out = queue.static_pad("src").unwrap();
        // Hold the first sample until all three decoded pictures arrived.
        let block = out
            .add_probe(
                gst::PadProbeType::BLOCK | gst::PadProbeType::BUFFER,
                |_, _| gst::PadProbeReturn::Ok,
            )
            .unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        queue
            .static_pad("sink")
            .unwrap()
            .add_probe(gst::PadProbeType::EVENT_DOWNSTREAM, move |_, info| {
                if info
                    .event()
                    .is_some_and(|e| e.type_() == gst::EventType::Eos)
                {
                    let _ = tx.send(());
                }
                gst::PadProbeReturn::Ok
            })
            .unwrap();
        pipe.set_state(gst::State::Playing)?;
        let ready = rx.recv_timeout(Duration::from_secs(2));
        out.remove_probe(block);
        let done = pipe.bus().unwrap().timed_pop_filtered(
            gst::ClockTime::from_seconds(2),
            &[gst::MessageType::Error, gst::MessageType::Eos],
        );
        let stats = pipe
            .by_name("tail")
            .unwrap()
            .property::<gst::Structure>("stats");
        pipe.set_state(gst::State::Null)?;
        ready?;
        assert!(done.is_some_and(|m| m.type_() == gst::MessageType::Eos));
        assert_eq!(stats.get::<u64>("rendered")?, 3);
        assert_eq!(queue.property::<u32>("max-size-buffers"), 3);
        Ok(())
    }

    #[test]
    fn pausing_preserves_earned_clips_and_probes_but_requires_fresh_hits_on_resume() -> Result<()> {
        let mut motion = synthetic();
        let mut rules = Rules::default();
        let observe = |motion: &Motion, at: u64| {
            let v = if at.is_multiple_of(2) { 0 } else { 255 };
            motion
                .detector
                .lock()
                .unwrap()
                .observe(&[v; PIXELS], Duration::from_secs(at));
        };
        for at in 0..=2 {
            observe(&motion, at);
        }
        let earned = motion.last_motion();
        assert!(earned.is_some());
        rules.pause(true, Some(&motion));
        let mut settings = Settings::default();
        settings.filters.minimum_ms = 1000;
        rules.update(
            Some(Ok(settings.into())),
            "fixture",
            Some(600),
            Some(&motion),
        );
        for at in 3..=20 {
            observe(&motion, at);
        }
        assert_eq!(motion.last_motion(), earned);
        let sample = motion.sample().unwrap();
        assert!(sample.score(&Settings::default()).triggered);
        {
            let d = motion.detector.lock().unwrap();
            assert_eq!(d.analyzed_through, Some(secs(20.)));
            assert_eq!(d.hits, [secs(2.)]);
        }
        let mut saved = Vec::new();
        motion.waiting.push_back(pending(0.)?);
        motion.waiting.push_back(pending(15.)?);
        motion.flush_to(true, |segment, _| {
            saved.push(segment.start);
            Ok(None)
        })?;
        assert_eq!(saved, [100.]);

        // A new pipeline also inherits the override before frame one.
        let peer = synthetic();
        peer.detector.lock().unwrap().apply(&rules, false);
        for at in 0..=10 {
            observe(&peer, at);
        }
        assert_eq!(peer.last_motion(), None);
        rules.pause(false, Some(&peer));
        for at in 11..=13 {
            observe(&peer, at);
        }
        assert_eq!(peer.last_motion(), None);
        observe(&peer, 14);
        assert_eq!(peer.detector.lock().unwrap().hits, [secs(14.)]);
        Ok(())
    }

    #[test]
    fn unsaved_scores_do_not_change_hits_and_reload_needs_two_new_comparisons() {
        let motion = synthetic();
        let excluded = Settings {
            zones: vec![zones::Zone {
                sensitivity: None,
                x: 0.,
                y: 0.,
                w: 0.5,
                h: 1.,
                exclude: true,
            }],
            ..Settings::default()
        };
        let all = Settings::default();
        let dark = vec![10; PIXELS];
        let mut patch = dark.clone();
        patch[..35].fill(34); // exactly the default threshold and minimum contrast
        patch[35..].fill(33); // just below the contrast cutoff
        let observe =
            |frame: &[u8], time| motion.detector.lock().unwrap().observe(frame, secs(time));
        motion.configure(&excluded, false);
        assert!(motion.sample().is_none());
        observe(&dark, 0.);
        observe(&patch, 1.);
        assert!(motion.sample().is_none());
        observe(&dark, 2.);
        let sample = motion.sample().unwrap();
        let saved = sample.score(&excluded);
        let draft = sample.score(&all);
        assert_eq!(
            (saved.changed, saved.ignored, saved.triggered),
            (0, 35, false)
        );
        assert_eq!(
            (draft.changed, draft.ignored, draft.triggered),
            (35, 0, true)
        );
        assert_eq!(&sample.current[..6], &[255, 255, 255, 255, 7, 0]);
        assert_eq!(sample.current, sample.previous);
        assert!(motion.detector.lock().unwrap().hits.is_empty());
        motion.configure(&excluded, false);
        assert_eq!(motion.sample(), Some(sample));
        motion.configure(&all, false);
        assert!(motion.sample().is_none());
        observe(&patch, 3.);
        observe(&dark, 4.);
        assert!(motion.sample().is_none());
        assert!(motion.detector.lock().unwrap().hits.is_empty());
        observe(&patch, 5.);
        assert!(motion.sample().unwrap().score(&all).triggered);
        motion.configure(&excluded, false);
        assert!(motion.sample().is_none());
        assert_eq!(motion.detector.lock().unwrap().hits, [secs(5.)]);
    }

    fn scheduled_fixture() -> Result<(tempfile::TempDir, PathBuf, zones::Profile)> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("fixture.toml");
        let half = |x, sensitivity| Settings {
            filters: Default::default(),
            sensitivity,
            zones: vec![zones::Zone {
                sensitivity: None,
                x,
                y: 0.,
                w: 0.5,
                h: 1.,
                exclude: false,
            }],
        };
        let profile = zones::Profile {
            windows: vec![],
            day: half(0., 50),
            night: Some(zones::Night {
                start: 18 * 60,
                end: 6 * 60,
                settings: half(0.5, 100),
            }),
        };
        assert_eq!(
            zones::save_profile_checked(&path, &zones::Profile::default(), &profile)?,
            zones::SaveOutcome::Saved
        );
        Ok((dir, path, profile))
    }

    #[test]
    fn weekly_rule_uses_running_time_and_keeps_earned_hits_across_resets() -> Result<()> {
        let (_dir, path, original) = scheduled_fixture()?;
        let mut profile = original.clone();
        let mut custom = original.day.clone();
        custom.zones[0].sensitivity = Some(100);
        custom.filters = zones::Filters {
            minimum_ms: 500,
            minimum_area: 3,
            suppress_flashes: true,
        };
        profile.windows.push(zones::Window {
            days: 1 << 5,
            start: 0,
            end: 0,
            settings: custom.clone(),
        });
        assert_eq!(
            zones::save_profile_checked(&path, &original, &profile)?,
            zones::SaveOutcome::Saved
        );
        let m = synthetic();
        let mut rules = Rules::default();
        rules.reload(
            &path,
            "sample",
            Some(5 * kestrel_wall::hours::DAY),
            Some(&m),
        );
        assert_eq!(rules.active(), &custom);
        let dark = vec![0; PIXELS];
        let mut patch = dark.clone();
        patch[..3].fill(64);
        {
            let mut d = m.detector.lock().unwrap();
            for (time, frame) in [(0., &dark), (0.2, &patch), (0.4, &dark), (0.8, &patch)] {
                d.observe(frame, secs(time));
            }
            assert!(d.hits.is_empty());
            d.observe(&dark, secs(0.9));
            assert_eq!(d.hits, [secs(0.9)]);
            d.reset_comparisons();
            for (time, frame) in [(1., &patch), (1.2, &dark), (1.6, &patch)] {
                d.observe(frame, secs(time));
            }
            assert_eq!(d.hits, [secs(0.9)]);
            d.observe(&vec![255; PIXELS], secs(2.1));
            assert_eq!(d.hits, [secs(0.9)]);
        }
        rules.reload(
            &path,
            "sample",
            Some(6 * kestrel_wall::hours::DAY + 720),
            Some(&m),
        );
        assert_eq!(rules.active(), &original.day);
        let mut d = m.detector.lock().unwrap();
        for (time, frame) in [(2.2, &dark), (2.5, &patch), (3., &dark)] {
            d.observe(frame, secs(time));
        }
        assert_eq!(d.hits, [secs(0.9)]);
        Ok(())
    }

    #[test]
    fn scheduled_switch_rechecks_the_prior_comparison_under_each_rule() -> Result<()> {
        let (_dir, path, original) = scheduled_fixture()?;
        let mut profile = original.clone();
        // Day watches the left half at 35 pixels, Night the whole frame at one.
        profile.night.as_mut().unwrap().settings.zones.clear();
        assert_eq!(
            zones::save_profile_checked(&path, &original, &profile)?,
            zones::SaveOutcome::Saved
        );

        for (before, after, left, right, expected) in [
            (1079, 1080, 35, 0, true),  // A pulse at dusk.
            (359, 360, 35, 0, true),    // The same pulse at dawn.
            (1079, 1080, 34, 1, false), // The old threshold was not met.
            (1079, 1080, 0, 35, false), // Night cannot inherit ignored pixels.
            (359, 360, 34, 35, false),  // The incoming day rule requires 35 on the left.
        ] {
            let mut rules = Rules::default();
            let motion = synthetic();
            let dark = [0; PIXELS];
            let mut pulse = dark;
            pulse[..left].fill(255);
            let x = zones::WIDTH / 2;
            pulse[x..x + right].fill(255);
            rules.reload(&path, "fixture", Some(before), Some(&motion));
            let observe =
                |frame: &[u8], time| motion.detector.lock().unwrap().observe(frame, secs(time));
            observe(&dark, 0.);
            observe(&pulse, 1.);
            rules.reload(&path, "fixture", Some(after), Some(&motion));
            assert!(motion.sample().is_none());
            observe(&dark, 2.);
            let hits = motion.detector.lock().unwrap().hits.clone();
            assert_eq!(
                hits.len(),
                usize::from(expected),
                "minute {after}, {left}/{right}"
            );
            if expected {
                assert_eq!(hits, [secs(2.)]);
                assert!(motion.sample().unwrap().score(rules.active()).triggered);
            }
        }
        Ok(())
    }

    #[test]
    fn changing_the_morning_cutoff_does_not_break_the_evening_transition() -> Result<()> {
        let (_dir, path, profile) = scheduled_fixture()?;
        let mut rules = Rules::default();
        let motion = synthetic();
        rules.reload(&path, "fixture", Some(1079), Some(&motion));
        let dark = [0; PIXELS];
        let mut pulse = dark;
        pulse[..35].fill(255);
        pulse[zones::WIDTH / 2] = 255;
        let observe = |frame: &[u8], at| motion.detector.lock().unwrap().observe(frame, secs(at));
        observe(&dark, 0.);
        observe(&pulse, 1.);
        let mut changed = profile.clone();
        changed.night.as_mut().unwrap().end += 10;
        assert_eq!(
            zones::save_profile_checked(&path, &profile, &changed)?,
            zones::SaveOutcome::Saved
        );
        rules.reload(&path, "fixture", Some(1080), Some(&motion));
        observe(&dark, 2.);
        assert_eq!(motion.detector.lock().unwrap().hits, [secs(2.)]);
        Ok(())
    }

    #[test]
    fn scheduled_switch_preserves_a_pulse_qualifying_in_both_distinct_zones() -> Result<()> {
        let (_dir, path, profile) = scheduled_fixture()?;
        let night = &profile.night.as_ref().unwrap().settings;
        // Day watches the left half, night watches the right. A pulse can
        // satisfy each rule independently without any shared pixels.
        for (before, after) in [(1079, 1080), (359, 360)] {
            for (left, right) in [(35, 1), (34, 1), (35, 0), (0, 1)] {
                let mut rules = Rules::default();
                let motion = synthetic();
                let dark = [0; PIXELS];
                let mut pulse = dark;
                pulse[..left].fill(255);
                let x = zones::WIDTH / 2;
                pulse[x..x + right].fill(255);
                let mut pair = Sample::default();
                assert!(pair.advance(&dark, &pulse));
                assert!(pair.advance(&pulse, &dark));
                let both = pair.score(&profile.day).triggered && pair.score(night).triggered;
                assert_eq!(both, left >= 35 && right >= 1);

                rules.reload(&path, "fixture", Some(before), Some(&motion));
                let observe =
                    |frame: &[u8], time| motion.detector.lock().unwrap().observe(frame, secs(time));
                observe(&dark, 0.);
                observe(&pulse, 1.);
                rules.reload(&path, "fixture", Some(after), Some(&motion));
                assert!(motion.sample().is_none());
                observe(&dark, 2.);
                let hits = motion.detector.lock().unwrap().hits.clone();
                assert_eq!(
                    hits.len(),
                    usize::from(both),
                    "minute {after}, {left}/{right}"
                );
            }
        }
        Ok(())
    }

    #[test]
    fn scheduled_masks_and_thresholds_change_without_dropping_queued_motion() -> Result<()> {
        let (_dir, path, _) = scheduled_fixture()?;
        let mut rules = Rules::default();
        let mut motion = synthetic();
        motion.waiting.push_back(pending(5.)?);
        let observe = |time, left, right| {
            let mut frame = [0; PIXELS];
            frame[..left].fill(255);
            let x = zones::WIDTH / 2;
            frame[x..x + right].fill(255);
            motion.detector.lock().unwrap().observe(&frame, secs(time));
        };

        // Day requires 35 pixels on the left. Ignore the right half.
        rules.reload(&path, "fixture", Some(18 * 60 - 1), Some(&motion));
        observe(0., 0, 0);
        observe(1., 0, 35);
        observe(2., 0, 0);
        observe(3., 34, 0);
        observe(4., 0, 0);
        assert!(motion.detector.lock().unwrap().hits.is_empty());
        observe(5., 35, 0);
        observe(6., 0, 0);
        assert_eq!(motion.detector.lock().unwrap().hits, [secs(6.)]);
        let last = motion.last_motion();

        // A left-only change at 6 s and a right-only change at 7 s
        // cannot combine to trigger either rule. Night qualifies at 8 s.
        rules.reload(&path, "fixture", Some(18 * 60), Some(&motion));
        assert!(motion.sample().is_none());
        assert_eq!(motion.last_motion(), last);
        observe(7., 0, 1);
        assert!(motion.sample().is_none());
        assert_eq!(motion.detector.lock().unwrap().hits, [secs(6.)]);
        observe(8., 0, 0);
        assert!(motion.sample().unwrap().score(rules.active()).triggered);
        observe(9., 35, 0);
        observe(10., 0, 0);
        observe(11., 0, 1);
        rules.reload(&path, "fixture", Some(0), Some(&motion));
        observe(12., 0, 0);
        assert_eq!(
            motion.detector.lock().unwrap().hits,
            [secs(6.), secs(8.), secs(12.)]
        );

        rules.reload(&path, "fixture", Some(6 * 60), Some(&motion));
        assert!(motion.sample().is_none());
        assert!(motion.pending());
        let mut marks = None;
        motion.flush_to(false, |segment, _| {
            marks = segment.triggers.unwrap().packed();
            Ok(None)
        })?;
        assert_eq!(
            marks,
            Some([1000u32, 3000, 7000].map(u32::to_le_bytes).concat())
        );
        assert!(!motion.pending());
        Ok(())
    }

    #[test]
    fn malformed_edits_keep_the_last_complete_schedule_through_reconnects() -> Result<()> {
        let (_dir, path, profile) = scheduled_fixture()?;
        let mut rules = Rules::default();
        let night = &profile.night.as_ref().unwrap().settings;
        rules.reload(&path, "fixture", None, None);
        assert_eq!(rules.active(), &profile.day);

        let saved = std::fs::read_to_string(&path)?;
        let mut edited: toml::Value = toml::from_str(&saved)?;
        edited["settings"]["sensitivity"] = 80.into();
        edited["night"]["settings"]["sensitivity"] = 101.into();
        std::fs::write(&path, toml::to_string(&edited)?)?;
        let mut cold = Rules::default();
        cold.reload(&path, "fixture", Some(0), None);
        assert!(cold.invalid);
        assert_eq!(cold.active(), &Settings::default());

        let motion = synthetic();
        for (time, expected) in [
            (Some(18 * 60 - 1), &profile.day),
            (Some(18 * 60), night),
            (None, night),
            (Some(6 * 60 - 1), night),
            (Some(6 * 60), &profile.day),
        ] {
            // Select the right rule even when reconnecting, then check
            // that the running detector also follows the retained pair.
            rules.reload(&path, "fixture", time, None);
            assert!(rules.invalid);
            assert_eq!(rules.active(), expected);
            rules.reload(&path, "fixture", time, Some(&motion));
            assert_eq!(&motion.detector.lock().unwrap().settings, expected);
        }
        std::fs::write(&path, saved)?;
        rules.reload(&path, "fixture", Some(0), None);
        assert!(!rules.invalid);
        assert_eq!(rules.active(), night);
        Ok(())
    }

    #[test]
    fn only_changes_to_the_effective_rule_restart_comparisons() -> Result<()> {
        let (_dir, path, profile) = scheduled_fixture()?;
        let mut rules = Rules::default();
        let motion = synthetic();
        let mut refresh = |minute| rules.reload(&path, "fixture", Some(minute), Some(&motion));
        let observe = |time, value| {
            motion
                .detector
                .lock()
                .unwrap()
                .observe(&[value; PIXELS], secs(time));
        };
        refresh(12 * 60);
        observe(0., 0);
        observe(1., 255);
        let mut edited = profile.clone();
        edited.night.as_mut().unwrap().settings.sensitivity = 65;
        assert_eq!(
            zones::save_profile_checked(&path, &profile, &edited)?,
            zones::SaveOutcome::Saved
        );
        refresh(12 * 60);
        observe(2., 0);
        assert_eq!(motion.detector.lock().unwrap().hits, [secs(2.)]);
        let sample = motion.timed_sample().unwrap();
        refresh(12 * 60);
        assert_eq!(motion.timed_sample(), Some(sample));

        // Move the start time across the current minute while running.
        let mut moved = edited.clone();
        moved.night.as_mut().unwrap().start = 11 * 60;
        assert_eq!(
            zones::save_profile_checked(&path, &edited, &moved)?,
            zones::SaveOutcome::Saved
        );
        refresh(12 * 60);
        assert!(motion.sample().is_none());
        assert_eq!(motion.detector.lock().unwrap().settings.sensitivity, 65);
        observe(3., 255);
        observe(4., 0);
        assert!(motion.sample().is_none());
        observe(5., 255);
        assert_eq!(motion.detector.lock().unwrap().hits, [secs(2.), secs(5.)]);
        let single: zones::Profile = moved.night.as_ref().unwrap().settings.clone().into();
        assert_eq!(
            zones::save_profile_checked(&path, &moved, &single)?,
            zones::SaveOutcome::Saved
        );
        refresh(6 * 60);
        assert!(motion.sample().is_some());
        Ok(())
    }

    #[test]
    fn timed_comparisons_match_the_running_time_of_a_sustained_hit() {
        let m = synthetic();
        let mut settings = Settings::default();
        settings.filters.minimum_ms = 650;
        m.configure(&settings, false);
        let mut previous = None;
        for i in 0..=4 {
            let at = Duration::from_millis(i * 333);
            let frame = if i % 2 == 0 { 0 } else { 255 };
            m.detector.lock().unwrap().observe(&[frame; PIXELS], at);
            if i < 2 {
                assert!(m.timed_sample().is_none());
                continue;
            }
            let (id, running, _) = m.timed_sample().unwrap();
            assert_eq!(running, at);
            if let Some(last) = previous {
                assert!(kestrel_wall::activity::consecutive(last, id));
            }
            previous = Some(id);
        }
        assert_eq!(
            m.detector.lock().unwrap().hits,
            [Duration::from_millis(1332)]
        );
    }

    #[test]
    fn same_picture_only_advances_the_number_on_a_new_comparison() {
        let sample = |m: &Motion, start: usize| {
            for frame in start..3 {
                m.detector
                    .lock()
                    .unwrap()
                    .observe(&[0; PIXELS], secs(frame as f64));
            }
            m.timed_sample().unwrap()
        };
        let first = synthetic();
        let (id, at, mask) = sample(&first, 0);
        assert_eq!(at, secs(2.));
        assert_eq!(first.timed_sample(), Some((id, at, mask)));
        let (next, _, unchanged) = sample(&first, 2);
        assert_eq!(mask, unchanged);
        assert_ne!(id, next);
        assert_ne!(next, sample(&synthetic(), 0).0);
    }

    #[test]
    fn detector_watchdog_follows_slow_negotiated_frames_but_stays_bounded() {
        use kestrel_wall::activity::State;
        gst::init().unwrap();
        let motion = synthetic();
        let set = |rate: &str, seconds: f64| {
            let mut detector = motion.detector.lock().unwrap();
            let caps = format!("video/x-raw,framerate={rate}")
                .parse::<gst::Caps>()
                .unwrap();
            detector.set_rate(&caps);
            detector.last_frame = Some(Instant::now() - secs(seconds));
        };
        assert_eq!(motion.status(Duration::ZERO, secs(25.)), State::Connecting);
        assert_eq!(motion.status(Duration::ZERO, secs(40.)), State::Stalled);
        assert!(motion.healthy(Instant::now() - secs(35.)));
        assert!(!motion.healthy(Instant::now() - secs(40.)));
        set("1/30", 30.1);
        assert_eq!(motion.status(secs(30.1), secs(40.)), State::Watching);
        assert!(motion.healthy(Instant::now()));
        set("1/30", 40.);
        assert_eq!(motion.status(secs(0.1), secs(40.)), State::Stalled);
        assert!(!motion.healthy(Instant::now()));
        set("3/1", 31.);
        assert_eq!(motion.status(secs(31.), secs(40.)), State::Watching);
        assert!(motion.healthy(Instant::now()));
        set("3/1", 39.);
        assert!(!motion.healthy(Instant::now()));
        motion.detector.lock().unwrap().cadence = Some(secs(1. / 3.));
        set("3/1", 31.);
        assert!(!motion.healthy(Instant::now()));
        set("1/999", 40.);
        assert!(!motion.healthy(Instant::now()));
    }

    #[test]
    fn varying_slow_frames_keep_comparisons_until_a_real_stall() {
        let mut d = Detector {
            interval: Some(secs(1. / 3.)),
            ..Default::default()
        };
        for (at, value) in [
            (0., 0),
            (4., 255),
            (10., 0),
            (14., 255),
            (20., 0),
            (45., 255),
        ] {
            d.observe(&[value; PIXELS], secs(at));
            assert!(d.deadline() > MAX_INTERVAL);
        }
        assert_eq!(d.hits, [secs(14.), secs(20.), secs(45.)]);
        d.observe(&[0; PIXELS], secs(83.));
        assert_eq!(d.comparisons, 0);
        assert_eq!(d.hits.back(), Some(&secs(45.)));
    }

    #[test]
    fn alternating_gaps_across_the_slow_threshold_still_detect_motion() {
        let mut d = Detector {
            interval: Some(secs(1. / 3.)),
            ..Default::default()
        };
        for (i, at) in [0., 2., 6., 8., 12., 14., 18.].into_iter().enumerate() {
            d.observe(&[if i % 2 == 0 { 0 } else { 255 }; PIXELS], secs(at));
        }
        assert_eq!(d.hits, [secs(12.), secs(14.), secs(18.)]);
        d.observe(&[255; PIXELS], secs(50.));
        assert_eq!(d.comparisons, 0);
        assert!(!d.variable);
    }

    #[test]
    fn drop_only_sampling_preserves_slow_cadence_and_resets_on_a_pause() {
        for period in [2., 5., 30., 30.2] {
            let mut d = Detector {
                interval: Some(secs(1. / 3.)),
                ..Default::default()
            };
            for (n, v) in [0, 255, 0, 255].into_iter().enumerate() {
                d.observe(&[v; PIXELS], secs(period * n as f64));
            }
            assert_eq!(d.hits.back(), Some(&secs(period * 3.)));
            d.observe(&[0; PIXELS], secs(period * 4. + 4.));
            assert_eq!(d.comparisons, 0);
        }
    }

    #[test]
    fn scheduled_switch_preserves_slow_cadence_but_does_not_bridge_a_pause() {
        for last in [255, 0] {
            let mut d = Detector {
                interval: Some(secs(1. / 3.)),
                ..Default::default()
            };
            for (n, v) in [0, 255, 0, last].into_iter().enumerate() {
                d.observe(&[v; PIXELS], secs(5. * n as f64));
            }
            let hits = d.hits.clone();
            let night = Settings {
                sensitivity: 80,
                ..Settings::default()
            };
            d.configure(&night, true);
            assert_eq!(d.period(), secs(5.));
            d.observe(&[255 - last; PIXELS], secs(24.));
            assert_eq!(d.hits, hits);
            assert_eq!(d.comparisons, 0);
        }
    }

    #[test]
    fn expiring_the_preview_does_not_interrupt_slow_camera_detection() {
        let motion = synthetic();
        motion.detector.lock().unwrap().interval = Some(secs(3.));
        for (i, value) in [0, 255, 0, 255].into_iter().enumerate() {
            let mut detector = motion.detector.lock().unwrap();
            detector.observe(&[value; PIXELS], secs(i as f64 * 3.));
            drop(detector);
            assert_eq!(motion.sample().is_some(), i >= 2);
            motion.detector.lock().unwrap().last_frame =
                Some(Instant::now() - Duration::from_secs(3));
            assert!(motion.sample().is_none());
        }
        assert_eq!(motion.detector.lock().unwrap().hits, [secs(6.), secs(9.)]);
    }

    #[test]
    fn invalid_or_failed_detectors_have_no_sample() {
        let motion = synthetic();
        let observe = |value, time| {
            motion
                .detector
                .lock()
                .unwrap()
                .observe(&[value; PIXELS], secs(time))
        };
        observe(0, 0.);
        observe(255, 1.);
        observe(0, 2.);
        assert!(motion.sample().is_some());
        motion.detector.lock().unwrap().observe(&[], secs(3.));
        assert!(motion.sample().is_none());
        observe(0, 4.);
        observe(255, 5.);
        assert!(motion.sample().is_none());
        observe(0, 6.);
        assert!(motion.sample().is_some());
        let detector = motion.detector.clone();
        let _ = std::panic::catch_unwind(|| {
            let _guard = detector.lock().unwrap();
            panic!("synthetic detector failure");
        });
        assert!(motion.detector.is_poisoned());
        assert!(motion.sample().is_none());
    }

    #[test]
    fn packed_scores_match_the_original_per_pixel_hit_rule() {
        for settings in [
            Settings::default(),
            Settings {
                filters: Default::default(),
                zones: vec![],
                sensitivity: 1,
            },
            Settings {
                filters: Default::default(),
                zones: vec![zones::Zone {
                    sensitivity: None,
                    x: 0.,
                    y: 0.,
                    w: 7. / zones::WIDTH as f64,
                    h: 1. / zones::HEIGHT as f64,
                    exclude: false,
                }],
                sensitivity: 50,
            },
            Settings {
                filters: Default::default(),
                zones: vec![zones::Zone {
                    sensitivity: None,
                    x: 0.75,
                    y: 0.,
                    w: 0.25,
                    h: 1.,
                    exclude: false,
                }],
                sensitivity: 100,
            },
        ] {
            let mut detector = Detector::default();
            detector.configure(&settings, false);
            let watched = settings.mask();
            let active = watched.iter().filter(|&&on| on).count();
            let threshold = settings.threshold().min(active.div_ceil(4).max(1));
            let mut frame = vec![80u8; PIXELS];
            detector.observe(&frame, secs(0.));
            let mut previous = false;
            let mut hits = Vec::new();
            for (i, count) in [0, 1, 2, 3, 34, 35, 35, 34, 68, 69, 68, PIXELS, 0]
                .into_iter()
                .enumerate()
            {
                let stamp = (i + 1) as f64;
                for value in &mut frame[..count] {
                    *value = 240 - *value;
                }
                let changed = detector
                    .previous
                    .iter()
                    .zip(&frame)
                    .zip(&watched)
                    .filter(|((a, b), enabled)| **enabled && a.abs_diff(**b) >= 24)
                    .take(threshold)
                    .count()
                    == threshold;
                if changed && previous {
                    hits.push(secs(stamp));
                }
                previous = changed;
                detector.observe(&frame, secs(stamp));
                assert_eq!(detector.hits, hits);
            }
        }
    }

    fn pending(start: f64) -> Result<Pending> {
        Ok(Pending {
            retry_since: None,
            start: secs(start),
            end: secs(start + 10.),
            segment: Segment {
                path: format!("synthetic-{start}.part").into(),
                start: start + 100.,
                end: start + 110.,
                triggers: None,
            },
            file: tempfile::tempfile()?,
        })
    }

    #[test]
    fn marks_use_half_open_running_time_and_include_late_hits_known_at_publication() -> Result<()> {
        let mut motion = synthetic();
        let start = Duration::from_nanos(233_333_333);
        let end = start + Duration::from_millis(2250);
        let tick = Duration::from_nanos(1);
        let mut clip = pending(0.)?;
        clip.start = start;
        clip.end = end;
        clip.segment.start = 1_800_000_000.;
        clip.segment.end = clip.segment.start + 2.25;
        motion.waiting.push_back(clip);
        motion.detector.lock().unwrap().hits.extend([
            start - tick,
            end,
            end - tick,
            start,
            start + tick,
            start + Duration::from_millis(2) - tick,
            end + tick,
        ]);
        let mut window = None;
        motion.flush_to(false, |segment, _| {
            window = segment.triggers;
            Ok(None)
        })?;
        // Analysis finishes another comparison after enqueue. The camera
        // can then disconnect before the writer commits the segment.
        motion
            .detector
            .lock()
            .unwrap()
            .hits
            .push_back(start + Duration::from_millis(1234));
        drop(motion);
        let expected = [0u32, 1, 1234, 2249].map(u32::to_le_bytes).concat();
        assert_eq!(window.unwrap().packed(), Some(expected));
        Ok(())
    }

    #[test]
    fn packed_marks_are_bounded_and_never_wrap() {
        let mut window = TriggerWindow::fixture();
        window.end = Duration::from_millis(u64::from(u32::MAX) + 2);
        window.detector.lock().unwrap().hits =
            VecDeque::from([window.end - Duration::from_millis(1)]);
        assert_eq!(window.packed(), Some(vec![]));
        window
            .detector
            .lock()
            .unwrap()
            .hits
            .extend((0..=MAX_MARKS as u64).map(Duration::from_millis));
        let bytes = window.packed().unwrap();
        assert_eq!(bytes.len(), MAX_MARKS * 4);
        assert_eq!(
            bytes.last_chunk::<4>().unwrap(),
            &((MAX_MARKS - 1) as u32).to_le_bytes()
        );
    }

    #[test]
    fn bad_timestamps_drain_only_that_input_and_keep_other_confirmed_motion() -> Result<()> {
        use super::super::{events, Capture, Config, Output, Session, State, Store};
        use std::{
            fs,
            io::Write,
            sync::atomic::{AtomicBool, Ordering},
        };

        gst::init()?;
        let temp = tempfile::tempdir()?;
        let mut cfg = Config::load(Path::new("cameras.example.toml"))?;
        cfg.store = Some(temp.path().join("store"));
        cfg.motion_only = true;
        let store = Arc::new(Store::open(&cfg, false)?);
        let lock = Arc::new(store.lock()?);
        let db = store.open_index()?;
        db.execute_batch(
            "CREATE TABLE recordings(camera,path PRIMARY KEY,start_time,end_time,bytes)",
        )?;
        events::init(&db)?;
        // Fixture mode skips the host disk reserve check. Exercise the real
        // worker and use the stop flag to detect any global writer failure.
        let stop = Arc::new(AtomicBool::new(true));
        let output = Output::new(db, &cfg, store.clone(), lock.clone(), 1024, stop.clone())?;
        stop.store(false, Ordering::Relaxed);
        let feed = |cam: &Camera, name: &str| -> Result<Capture> {
            // The idle appsrc supplies a real asynchronous EOS path. Drive
            // the mux notifications explicitly to model malformed clocks.
            let pipe = gst::parse::launch(
                "appsrc is-live=true ! queue name=ingress ! fakesink name=writer sync=false async=false"
            )?.downcast::<gst::Pipeline>().unwrap();
            let writer = pipe.by_name("writer").context("Missing fixture sink")?;
            let mut motion = synthetic();
            let mut clip = pending(0.)?;
            clip.segment.path = format!("{name}.part").into();
            clip.file.write_all(b"selected")?;
            motion.waiting.push_back(clip);
            motion.detector.lock().unwrap().hits.push_back(secs(2.));
            Capture::start_with_writer(
                pipe,
                cam,
                Session::new(&store, &lock),
                writer,
                0,
                Some(motion),
            )
        };
        // Fresh encoded input can hide a detector that never delivered a picture.
        let mut stalled = feed(&cfg.camera[0], "stalled")?;
        stalled.motion = Some(synthetic());
        stalled.origin = Instant::now() - secs(40.);
        assert!(stalled.activity.admit(stalled.origin.elapsed()));
        stalled.poll(&output, &cfg.camera[0])?;
        assert!(stalled.detector_stalled && stalled.drain_until.is_some());
        drop(stalled);
        // A decoder can still be within its watchdog when the fifth
        // fragment closes. Keep a refused selected clip for normal retry.
        for backlogged in [false, true] {
            let mut slow = feed(&cfg.camera[0], "slow")?;
            assert!(slow.activity.admit(secs(1.)));
            let motion = slow.motion.as_mut().unwrap();
            motion.detector.lock().unwrap().analyzed_through = Some(Duration::ZERO);
            if backlogged {
                motion
                    .detector
                    .lock()
                    .unwrap()
                    .hits
                    .extend([secs(22.), secs(42.), secs(52.)]);
            } else {
                motion.detector.lock().unwrap().hits.clear();
            }
            for i in 1..MAX_WAITING {
                let mut clip = pending(i as f64 * 10.)?;
                clip.file.write_all(b"post-roll")?;
                motion.waiting.push_back(clip);
            }
            // A burst can include the tail of the same stream. A brief
            // writer refusal must not lose this sixth confirmed fragment.
            for (file_name, start) in [("fifth.part", 40_u64), ("sixth.part", 50)] {
                let mut file = tempfile::tempfile_in(temp.path())?;
                file.write_all(file_name.as_bytes())?;
                let path = format!("/proc/self/fd/{}", file.as_raw_fd());
                motion
                    .buffers
                    .files
                    .lock()
                    .unwrap()
                    .insert(path.clone().into(), (file, file_name.into()));
                for (name, time) in [
                    ("splitmuxsink-fragment-opened", start),
                    ("splitmuxsink-fragment-closed", start + 10),
                ] {
                    let fields = gst::Structure::builder(name)
                        .field("location", &path)
                        .field("running-time", time * 1_000_000_000)
                        .build();
                    slow.pipeline.bus().unwrap().post(
                        gst::message::Element::builder(fields)
                            .src(&slow.writer)
                            .build(),
                    )?;
                }
            }
            let slots =
                backlogged.then(|| (0..36).map(|_| output.occupy_slot()).collect::<Vec<_>>());
            slow.poll(&output, &cfg.camera[0])?;
            assert!(slow.detector_stalled && slow.drain_until.is_some());
            let motion = slow.motion.as_ref().unwrap();
            assert_eq!(motion.awaiting_writer(), backlogged);
            if backlogged {
                assert_eq!(motion.waiting.len(), MAX_WAITING + 1);
                // The hit may leave the detector ring before the writer catches up.
                motion
                    .detector
                    .lock()
                    .unwrap()
                    .hits
                    .retain(|t| *t != secs(42.));
            }
            assert_eq!(
                motion.buffers.files.lock().unwrap().len(),
                usize::from(backlogged)
            );
            drop(slots);
            let deadline = Instant::now() + Duration::from_secs(3);
            while slow.poll(&output, &cfg.camera[0])? != State::Closed {
                assert!(Instant::now() < deadline);
                std::thread::sleep(Duration::from_millis(5));
            }
            assert!(!slow.motion.as_ref().unwrap().pending());
        }
        let mut bad = feed(&cfg.camera[0], "earlier")?;
        let mut peer = feed(&cfg.camera[1], "peer")?;
        // An incomplete local fragment cannot end the shared writer. Even
        // with no queued clip, reserve pressure must stay recoverable.
        let mut exhausted = feed(&cfg.camera[0], "exhausted")?;
        let motion = synthetic();
        motion.buffers.simulate_reserve_refusal();
        exhausted.motion = Some(motion);
        assert_eq!(exhausted.poll(&output, &cfg.camera[0])?, State::Closed);
        assert_eq!(output.pause(), Some(kestrel_wall::activity::Pause::Buffer));
        assert!(!output.failed() && !stop.load(Ordering::Relaxed));
        drop(exhausted);
        let bus = bad.pipeline.bus().unwrap();
        for (name, start, end) in [
            ("unreadable", Some(0), Some(1_000_000_000)),
            ("backwards", Some(10_000_000_000u64), Some(9_000_000_000u64)),
            ("unknown", Some(u64::MAX), None),
            ("later", Some(11_000_000_000), Some(12_000_000_000)),
        ] {
            let mut file = tempfile::tempfile_in(temp.path())?;
            file.write_all(b"data")?; // no movie duration
            let location = if name == "unreadable" {
                // Reading a directory yields EISDIR even when running as root.
                temp.path().to_string_lossy().into_owned()
            } else {
                format!("/proc/self/fd/{}", file.as_raw_fd())
            };
            bad.motion
                .as_ref()
                .unwrap()
                .buffers
                .files
                .lock()
                .unwrap()
                .insert(
                    PathBuf::from(&location),
                    (file, format!("{name}.part").into()),
                );
            for (event, time) in [
                ("splitmuxsink-fragment-opened", start),
                ("splitmuxsink-fragment-closed", end),
            ] {
                let mut fields = gst::Structure::builder(event)
                    .field("location", &location)
                    .build();
                if let Some(time) = time {
                    fields.set("running-time", time);
                }
                bus.post(
                    gst::message::Element::builder(fields)
                        .src(&bad.writer)
                        .build(),
                )?;
            }
        }
        let deadline = Instant::now() + Duration::from_secs(3);
        while bad.poll(&output, &cfg.camera[0])? == State::Running {
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(bad.mux.invalid_timing && !bad.mux.turned_over);
        assert!(!bad.motion.as_ref().unwrap().pending());
        assert_eq!(peer.poll(&output, &cfg.camera[1])?, State::Running);
        assert!(peer.drain_until.is_none());
        peer.drain();
        while peer.poll(&output, &cfg.camera[1])? == State::Running {
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(10));
        }
        output.finish()?;
        assert!(!stop.load(Ordering::Relaxed));
        let index = store.open_index()?;
        let marks = |name| {
            index.query_row(
                "SELECT kestrel_trigger_ms FROM motion_origins WHERE path=?1",
                [store
                    .root
                    .join(format!("motion-{name}.mp4"))
                    .to_str()
                    .unwrap()],
                |row| row.get::<_, Vec<u8>>(0),
            )
        };
        for name in ["earlier", "peer", "slow"] {
            assert_eq!(
                fs::read(store.media.join(format!("motion-{name}.mp4")))?,
                b"selected"
            );
            assert_eq!(marks(name)?, 2000u32.to_le_bytes());
        }
        for name in ["fifth", "sixth"] {
            let path = store.media.join(format!("motion-{name}.mp4"));
            assert!(path.is_file(), "Clean drain lost {name} motion clip");
            assert_eq!(fs::read(path)?, format!("{name}.part").as_bytes());
            assert_eq!(marks(name)?, 2000u32.to_le_bytes());
        }
        assert_eq!(fs::read(store.media.join("motion-later.mp4"))?, b"data");
        // Kept only as post-roll. Distinguish no hits from missing history.
        assert!(marks("later")?.is_empty());
        assert!(!store.media.join("motion-unreadable.mp4").exists());
        assert!(!store.media.join("motion-backwards.mp4").exists());
        assert!(!store.media.join("motion-unknown.mp4").exists());
        Ok(())
    }

    #[test]
    fn pre_roll_waits_for_detector_time_even_with_a_late_hit_on_the_boundary() -> Result<()> {
        let mut motion = synthetic();
        motion.waiting.push_back(pending(0.)?);
        motion.waiting.push_back(pending(30.)?);
        let mut saved = vec![];
        let mut collect = |segment: Segment, _: File| {
            saved.push(segment.start);
            Ok(None)
        };
        // Decoder has reached 14 s. The first segment ends at 10 s.
        for (time, pixel) in [(13., 0), (14., 255)] {
            motion
                .detector
                .lock()
                .unwrap()
                .observe(&[pixel; PIXELS], secs(time));
            motion.flush_to(false, &mut collect)?;
            assert_eq!(motion.waiting.len(), 2);
        }
        motion
            .detector
            .lock()
            .unwrap()
            .observe(&[0; PIXELS], secs(15.));
        motion.flush_to(false, &mut collect)?;
        assert_eq!(motion.waiting.len(), 1);
        motion
            .detector
            .lock()
            .unwrap()
            .observe(&[0; PIXELS], secs(45.1));
        motion.flush_to(false, &mut collect)?;
        assert!(!motion.pending());
        assert_eq!(saved, [100.]);
        Ok(())
    }

    #[test]
    fn fractional_pre_roll_boundary_is_not_rounded_by_epoch_time() -> Result<()> {
        let mut motion = synthetic();
        let mut clip = pending(0.)?;
        clip.segment.start = 1_800_000_000.;
        clip.segment.end = clip.segment.start + 10.1;
        assert!(clip.segment.end - clip.segment.start < 10.1);
        motion.buffers.files.lock().unwrap().insert(
            clip.segment.path.clone(),
            (clip.file, clip.segment.path.clone()),
        );
        motion.push(secs(0.), secs(10.1), clip.segment)?;
        let mut saved = Vec::new();
        for (time, pixel) in [(13.1, 0), (14.1, 255), (15.1, 0)] {
            motion
                .detector
                .lock()
                .unwrap()
                .observe(&[pixel; PIXELS], secs(time));
            motion.flush_to(false, |segment, _| {
                saved.push(segment.start);
                Ok(None)
            })?;
        }
        assert_eq!(saved, [1_800_000_000.]);
        assert!(!motion.pending());
        Ok(())
    }

    #[test]
    fn fractional_running_time_keeps_the_exact_last_nanosecond_of_pre_roll() -> Result<()> {
        let start = Duration::from_nanos(233_333_333);
        let duration = Duration::from_millis(10_100);
        // Adding these as floating-point seconds rounds the boundary down.
        for (stamp, expected) in [
            (15_333_333_332, true),
            (15_333_333_333, true),
            (15_333_333_334, false),
        ] {
            let mut motion = synthetic();
            let clip = pending(0.)?;
            motion.buffers.files.lock().unwrap().insert(
                clip.segment.path.clone(),
                (clip.file, clip.segment.path.clone()),
            );
            motion.push(start, duration, clip.segment)?;
            let mut selected = false;
            for (time, pixel) in [
                (secs(13.), 0),
                (secs(14.), 255),
                (Duration::from_nanos(stamp), 0),
            ] {
                motion
                    .detector
                    .lock()
                    .unwrap()
                    .observe(&[pixel; PIXELS], time);
                motion.flush_to(false, |_, _| {
                    selected = true;
                    Ok(None)
                })?;
            }
            assert_eq!(selected, expected);
            assert!(!motion.pending());
        }
        Ok(())
    }

    #[test]
    fn delayed_poll_can_drain_a_burst_of_analyzed_fragments() -> Result<()> {
        let mut motion = synthetic();
        motion
            .detector
            .lock()
            .unwrap()
            .observe(&[0; PIXELS], secs(140.));
        for i in 0..12 {
            let start = 10. * f64::from(i);
            let clip = pending(start)?;
            motion.buffers.files.lock().unwrap().insert(
                clip.segment.path.clone(),
                (clip.file, clip.segment.path.clone()),
            );
            motion.flush_to(false, |_, _| panic!("Still image"))?;
            motion.push(secs(start), secs(10.), clip.segment)?;
        }
        assert_eq!(motion.waiting.len(), 1);
        motion.flush_to(false, |_, _| panic!("Still image"))?;
        assert!(!motion.pending());
        Ok(())
    }

    #[test]
    fn a_camera_uses_its_configured_roll_for_selection_and_waiting() -> Result<()> {
        let mut m = synthetic();
        let mut policy =
            super::super::Config::load(Path::new("cameras.example.toml"))?.recording_default();
        policy.pre_trigger_seconds = 30;
        policy.post_trigger_seconds = 60;
        m.configure_buffer(policy);
        assert_eq!(m.waiting_limit()?, MAX_WAITING + 5);
        for n in 0..=4 {
            m.waiting.push_back(pending(n as f64 * 10.)?);
        }
        m.detector.lock().unwrap().analyzed_through = Some(secs(40.));
        m.flush_to(false, |_, _| anyhow::bail!("No motion yet"))?;
        assert_eq!(m.waiting.len(), 5);
        m.detector.lock().unwrap().hits.push_back(secs(40.));
        let mut saves = Vec::new();
        m.flush_to(false, |clip, _| {
            saves.push(clip.start);
            Ok(None)
        })?;
        assert_eq!(saves, [100., 110., 120., 130., 140.]);
        {
            let d = m.detector.lock().unwrap();
            assert!(d.overlaps(secs(100.), secs(110.)));
            assert!(!d.overlaps(secs(100.1), secs(110.)));
        }
        policy.pre_trigger_seconds = 0;
        policy.post_trigger_seconds = 0;
        m.configure_buffer(policy);
        let d = m.detector.lock().unwrap();
        assert!(!d.overlaps(secs(25.), secs(39.99)));
        assert!(d.overlaps(secs(35.), secs(45.)));
        assert!(!d.overlaps(secs(40.01), secs(55.)));
        Ok(())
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
        motion.detector.lock().unwrap().hits.push_back(secs(22.));
        // The earlier clip still awaits decoder EOS. It must not hold up
        // the later confirmed hit, even if fragments close out of order.
        motion.flush_to(false, |segment, file| {
            assert_eq!(file.as_raw_fd(), fd);
            Ok(Some((segment, file)))
        })?;
        assert!(motion.waiting[1].retry_since.is_some());
        // Selection is sticky even if the detector no longer retains the hit.
        motion.detector.lock().unwrap().hits.clear();
        motion.flush_to(true, |segment, file| Ok(Some((segment, file))))?;
        assert_eq!(motion.waiting.len(), 1);
        assert!(motion.pending());
        let mut saved = Vec::new();
        motion.flush_to(true, |segment, file| {
            let window = segment.triggers.unwrap();
            // Time passed in the writer. Late marks and repeated marks
            // arrive after the original hit has left the detector history.
            window
                .detector
                .lock()
                .unwrap()
                .hits
                .extend([secs(23.), secs(23.), secs(30.)]);
            assert_eq!(
                window.packed(),
                Some([2000u32, 3000].map(u32::to_le_bytes).concat())
            );
            saved.push((segment.start, file.as_raw_fd()));
            Ok(None)
        })?;
        assert_eq!(saved, [(120., fd)]);
        assert!(!motion.pending());
        Ok(())
    }

    #[test]
    fn persistent_backpressure_is_bounded_and_never_reports_a_clean_drain() -> Result<()> {
        check_drain_capacity(DEFAULT_PRE, MAX_WAITING)?;
        check_drain_capacity(30, MAX_WAITING + 5)
    }

    fn check_drain_capacity(pre: u8, limit: usize) -> Result<()> {
        let mut clip = pending(0.)?;
        clip.retry_since = Some(Instant::now() - WRITER_TIMEOUT);
        let mut motion = Motion {
            buffers: Buffers::default(),
            detector: Arc::default(),
            waiting: VecDeque::from([clip]),
        };
        let err = motion
            .flush_to(true, |segment, file| Ok(Some((segment, file))))
            .unwrap_err();
        assert!(err.to_string().contains("backlog timed out"));
        assert!(motion.pending());
        let mut policy =
            super::super::Config::load(Path::new("cameras.example.toml"))?.recording_default();
        policy.pre_trigger_seconds = pre;
        motion.configure_buffer(policy);
        for i in 1..limit {
            assert!(!motion.full()? && !motion.drain_slot_occupied()?);
            let clip = pending(i as f64 * 10.)?;
            motion.buffers.files.lock().unwrap().insert(
                clip.segment.path.clone(),
                (clip.file, clip.segment.path.clone()),
            );
            motion.push(clip.start, secs(10.), clip.segment)?;
        }
        assert!(motion.full()?);
        // Only one selected close may use the slot beyond normal pre-roll.
        for (offset, count, occupied) in [(0., 0, false), (10., 1, false), (20., 1, true)] {
            let time = limit as f64 * 10. + offset;
            let clip = pending(time)?;
            motion.buffers.files.lock().unwrap().insert(
                clip.segment.path.clone(),
                (clip.file, clip.segment.path.clone()),
            );
            if offset > 0. {
                motion.detector.lock().unwrap().hits.push_back(secs(time));
            }
            assert_eq!(motion.drain_slot_occupied()?, occupied);
            let result = motion.push(secs(time), secs(10.), clip.segment);
            assert_eq!(result.is_err(), occupied);
            assert_eq!(motion.waiting.len(), limit + count);
            assert_eq!(
                motion.buffers.files.lock().unwrap().len(),
                usize::from(occupied)
            );
        }
        Ok(())
    }

    #[test]
    fn exclusion_wins_and_edits_keep_prior_hits() {
        let mut d = Detector::default();
        let top = zones::Zone {
            sensitivity: None,
            x: 0.,
            y: 0.,
            w: 1.,
            h: 0.5,
            exclude: false,
        };
        d.configure(
            &Settings {
                zones: vec![
                    top.clone(),
                    zones::Zone {
                        w: 0.5,
                        exclude: true,
                        ..top
                    },
                ],
                ..Default::default()
            },
            false,
        );
        let mut frame = vec![0; PIXELS];
        for i in 0..3 {
            frame[..80].fill(if i == 1 { 255 } else { 0 });
            frame[PIXELS / 2..].fill(if i == 1 { 255 } else { 0 });
            d.observe(&frame, secs(i as f64));
        }
        assert!(d.hits.is_empty());
        frame[80..160].fill(255);
        d.observe(&frame, secs(3.));
        frame[80..160].fill(0);
        d.observe(&frame, secs(4.));
        d.configure(&Settings::default(), false);
        assert_eq!(d.hits, [secs(4.)]);
        assert_eq!(d.comparisons, 0);
    }

    #[test]
    fn stream_breaks_reset_the_motion_test_without_losing_earned_hits() {
        gst::init().unwrap();
        let motion = synthetic();
        let caps = stream::motion_caps(false);
        let pipe = gst::parse::launch(&format!(
            "videorate name=motion_rate drop-only=true ! {caps} ! \
             videoscale ! videoconvert ! fakesink name=detector sync=false async=false",
        ))
        .unwrap()
        .downcast::<gst::Pipeline>()
        .unwrap();
        Detector::attach(&pipe.by_name("detector").unwrap(), motion.detector.clone()).unwrap();
        let pad = pipe
            .by_name("motion_rate")
            .unwrap()
            .static_pad("sink")
            .unwrap();
        pipe.set_state(gst::State::Playing).unwrap();
        assert!(pad.send_event(gst::event::StreamStart::new("test")));
        let caps = "video/x-raw,framerate=15/1,format=GRAY8,width=160,height=90"
            .parse()
            .unwrap();
        assert!(pad.send_event(gst::event::Caps::new(&caps)));
        assert_eq!(
            motion.detector.lock().unwrap().interval,
            Some(secs(1. / 3.))
        );
        let segment = gst::FormattedSegment::<gst::ClockTime>::new();
        assert!(pad.send_event(gst::event::Segment::new(&segment)));
        let frame = |second, value, flags| {
            let mut buf = gst::Buffer::from_slice(vec![value as u8; PIXELS]);
            let data = buf.get_mut().unwrap();
            data.set_pts(gst::ClockTime::from_seconds(second));
            data.set_flags(flags);
            pad.chain(buf).unwrap();
        };
        let clean = gst::BufferFlags::empty();
        frame(0, 0, clean);
        frame(1, 255, clean);
        frame(2, 0, clean);
        assert!(motion.sample().is_some());

        frame(3, 255, gst::BufferFlags::DISCONT);
        assert!(motion.sample().is_none());
        frame(4, 0, clean);
        assert!(motion.sample().is_none());
        frame(5, 255, clean);
        assert!(motion.sample().is_some());

        assert!(pad.send_event(gst::event::Gap::new(
            gst::ClockTime::from_seconds(6),
            gst::ClockTime::from_seconds(1),
        )));
        assert!(motion.sample().is_none());
        assert_eq!(
            motion.detector.lock().unwrap().analyzed_through,
            Some(secs(5.))
        );
        frame(7, 0, clean);
        frame(8, 255, clean);
        assert!(motion.sample().is_none());
        frame(9, 0, clean);
        assert!(motion.sample().is_some());
        // Four seconds of silence, with no discontinuity or gap marker.
        frame(13, 255, clean);
        assert_eq!(motion.detector.lock().unwrap().comparisons, 0);
        frame(14, 0, clean);
        assert!(motion.sample().is_none());
        frame(15, 255, clean);
        assert!(motion.sample().is_some());
        frame(16, 0, gst::BufferFlags::GAP);
        assert!(motion.sample().is_none());
        pipe.set_state(gst::State::Null).unwrap();
        assert_eq!(
            motion.detector.lock().unwrap().analyzed_through,
            Some(secs(15.))
        );
        assert_eq!(
            motion.detector.lock().unwrap().hits,
            [secs(2.), secs(5.), secs(9.), secs(15.)]
        );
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
            detector.observe_buffer(&pad, &buf);
        }
        assert_eq!(detector.hits, [secs(2.0)]);
        assert!(detector.overlaps(secs(0.), secs(10.)));
        assert!(!detector.overlaps(secs(400.), secs(410.)));
        for flag in [gst::BufferFlags::CORRUPTED, gst::BufferFlags::GAP] {
            let mut buf = gst::Buffer::from_slice(vec![255u8; PIXELS]);
            let frame = buf.get_mut().unwrap();
            frame.set_pts(gst::ClockTime::from_seconds(403));
            frame.set_flags(flag);
            detector.observe_buffer(&pad, &buf);
            assert_eq!(detector.comparisons, 0);
            assert_eq!(detector.hits, [secs(2.0)]);
        }
        pad.set_active(false).unwrap();
    }

    #[test]
    fn noise_is_ignored_and_a_moving_patch_keeps_pre_and_post_roll() {
        let mut d = Detector::default();
        let mut frame = vec![80; PIXELS];
        d.observe(&frame, secs(0.));
        frame.fill(85);
        d.observe(&frame, secs(1.));
        frame.fill(110);
        d.observe(&frame, secs(2.));
        d.observe(&frame, secs(3.));
        assert!(d.hits.is_empty());
        d.observe(&frame, secs(18.));
        frame[100..170].fill(230);
        d.observe(&frame, secs(19.));
        frame[100..170].fill(110);
        d.observe(&frame, secs(20.));
        assert!(!d.overlaps(secs(1.), secs(14.9)));
        assert!(d.overlaps(secs(5.), secs(15.)));
        assert!(d.overlaps(secs(30.), secs(40.)));
        assert!(!d.overlaps(secs(30.1), secs(40.)));
    }
}
