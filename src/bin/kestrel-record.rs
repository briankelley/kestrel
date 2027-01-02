//! Headless video recorder. The desktop client can exit independently.
use anyhow::{bail, ensure, Context, Result};
use gst::prelude::*;
use kestrel_wall::{
    activity::{Address, CameraStatus, Snapshot, State as CameraState},
    hours,
    model::{Camera, Config},
    mp4, seal, stream, zones,
};
use nix::sys::stat::{umask, Mode};
#[path = "kestrel-record/buffer.rs"]
mod buffer;
#[path = "kestrel-record/continuous.rs"]
mod continuous;
#[path = "kestrel-record/desk.rs"]
mod desk;
#[path = "kestrel-record/events.rs"]
mod events;
#[path = "kestrel-record/motion.rs"]
mod motion;
#[path = "kestrel-record/objects.rs"]
mod objects;
#[path = "kestrel-record/pause.rs"]
mod pause;
#[path = "kestrel-record/publish.rs"]
mod publish;
use publish::{Admission, Closed, Finalized, Output};
#[path = "kestrel-record/store.rs"]
mod store;
#[path = "kestrel-record/timing.rs"]
mod timing;
use std::{
    cell::LazyCell,
    collections::{HashMap, VecDeque},
    path::PathBuf,
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc, Arc, OnceLock,
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use store::Store;

fn capture_stamp(time: SystemTime) -> Result<i128> {
    let (sign, elapsed) = match time.duration_since(UNIX_EPOCH) {
        Ok(duration) => (1, duration),
        Err(before) => (-1, before.duration()),
    };
    Ok(sign * i128::try_from(elapsed.as_nanos())?)
}

// The recovery parser reserves '-' as a delimiter. Preserve all bits of
// pre-epoch timestamps in the upper half of its unsigned namespace so they
// cannot look like an ordinary timestamp on a camera whose ID ends in '-'.
fn capture_id(time: SystemTime) -> Result<u128> {
    Ok(capture_stamp(time)?.cast_unsigned())
}

const GIB: u64 = 1 << 30;
const RESERVE: u64 = kestrel_wall::RECORDING_RESERVE_BYTES;
const SEGMENT_SECS: u64 = 10;
const DRAIN_TIMEOUT: Duration = Duration::from_secs(6);
const STALL_TIMEOUT: Duration = Duration::from_secs(90);
const MUX_TIMEOUT: Duration = Duration::from_secs(6 * SEGMENT_SECS);
const RETRY: Duration = Duration::from_secs(10);
const MAX_MUX_RETRY: Duration = Duration::from_secs(60);
fn now() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs_f64()
}

// splitmuxsink splits at keyframes. One IDR followed by an endless stream
// of delta frames keeps the input and detector alive but never closes an MP4.
// Track actual fragment completion, before any motion selection is applied.
#[derive(Default)]
struct MuxWatch {
    progress: Option<Instant>,
    turned_over: bool,
    timed_out: bool,
    invalid_timing: bool,
}

impl MuxWatch {
    fn closed(&mut self, now: Instant, timing_verified: bool) {
        self.progress = Some(now);
        self.turned_over |= timing_verified;
    }

    fn stalled(&mut self, now: Instant, receiving: bool, oldest: Option<Instant>) -> bool {
        if !receiving && oldest.is_none() {
            return false;
        }
        let last = *self.progress.get_or_insert(now);
        // Finalization is asynchronous. A newer fragment can finish while
        // an older one is still holding a buffer and a file descriptor.
        self.timed_out = now.saturating_duration_since(last) >= MUX_TIMEOUT
            || oldest.is_some_and(|at| now.saturating_duration_since(at) >= MUX_TIMEOUT);
        self.timed_out
    }

    fn retry_delay(&self, next: &mut Duration) -> Duration {
        let failed = self.timed_out || self.invalid_timing;
        let delay = if failed && !self.turned_over {
            *next
        } else {
            RETRY
        };
        *next = if failed {
            (delay * 2).min(MAX_MUX_RETRY)
        } else {
            RETRY
        };
        delay
    }
}

struct Fragment {
    // An untimed open still owns a file until the matching close arrives.
    timing: Option<(Duration, f64)>,
    opened: Instant,
}

fn running_time(s: &gst::StructureRef) -> Option<Duration> {
    s.get::<u64>("running-time")
        .ok()
        .filter(|&ns| ns != u64::MAX)
        .map(Duration::from_nanos)
}

impl Fragment {
    fn open(stamp: Option<Duration>, start: &mut Option<f64>, activity: &InputActivity) -> Self {
        let timing = stamp.map(|time| {
            let seconds = time.as_secs_f64();
            let base = *start.get_or_insert_with(|| {
                activity.first_wall.get().copied().unwrap_or_else(now) - seconds
            });
            (time, base + seconds)
        });
        Self {
            timing,
            opened: Instant::now(),
        }
    }
    fn span(
        &self,
        end: Option<Duration>,
        movie: Option<Duration>,
        frame_ns: u64,
    ) -> Option<(Duration, f64, Duration)> {
        let (start, wall) = self.timing?;
        let length = movie.or_else(|| {
            let end = end?;
            // A single frame has identical first and last timestamps.
            Some(if end == start {
                Duration::from_nanos(frame_ns)
            } else {
                end.checked_sub(start)?
            })
        })?;
        (!length.is_zero()
            && length < Duration::from_secs(3600)
            && wall + length.as_secs_f64() > wall)
            .then_some((start, wall, length))
    }
}

// One lease per configured input. Capture, its EOS callback and its NULL
// transition all keep a reference. A blocked teardown holds just this slot
// and the store pins, even after the recorder's shutdown deadline.
struct Session {
    store: Arc<Store>,
    _lock: Arc<store::StoreLock>,
    failed: AtomicBool,
}

impl Session {
    fn new(store: &Arc<Store>, lock: &Arc<store::StoreLock>) -> Arc<Self> {
        Arc::new(Self {
            store: store.clone(),
            _lock: lock.clone(),
            failed: AtomicBool::new(false),
        })
    }

    fn reap(slot: &mut Option<Arc<Self>>) -> Result<bool> {
        let Some(session) = slot else { return Ok(true) };
        // Only the poller can create a new callback. Once it is the sole
        // owner, both asynchronous operations have definitively returned.
        let Some(done) = Arc::get_mut(session) else {
            return Ok(false);
        };
        let failed = *done.failed.get_mut();
        *slot = None;
        ensure!(!failed, "Video pipeline failed to shut down");
        Ok(true)
    }
}

// An EOS sent to a never-started splitmuxsink can open an empty fragment
// without ever closing it. Decide atomically between admitting the first
// frame and closing an empty input. A late buffer cannot race that decision.
#[derive(Default)]
struct InputActivity {
    last_ms: AtomicU64,
    first_wall: OnceLock<f64>,
}

impl InputActivity {
    const EMPTY_DRAIN: u64 = u64::MAX;

    fn admit(&self, elapsed: Duration) -> bool {
        let stamp = (elapsed.as_millis() as u64).clamp(1, Self::EMPTY_DRAIN - 1);
        let Ok(previous) = self
            .last_ms
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |last| {
                (last != Self::EMPTY_DRAIN).then_some(stamp)
            })
        else {
            return false;
        };
        if previous == 0 {
            // Anchor to the first accepted picture. The mux may wait for
            // several more pictures to reconstruct decode timestamps.
            self.first_wall.get_or_init(now);
        }
        true
    }

    fn close_if_empty(&self) -> bool {
        matches!(
            self.last_ms.compare_exchange(
                0,
                Self::EMPTY_DRAIN,
                Ordering::Relaxed,
                Ordering::Relaxed
            ),
            Ok(_) | Err(Self::EMPTY_DRAIN)
        )
    }

    fn empty_drain(&self) -> bool {
        self.last_ms.load(Ordering::Relaxed) == Self::EMPTY_DRAIN
    }

    fn last(&self) -> Duration {
        match self.last_ms.load(Ordering::Relaxed) {
            Self::EMPTY_DRAIN => Duration::ZERO,
            ms => Duration::from_millis(ms),
        }
    }
}

struct WaitingClose {
    closed: Closed,
    since: Instant,
    before_drain: bool,
}

struct PendingClose {
    reply: std::sync::mpsc::Receiver<Finalized>,
    before_drain: bool,
}

// splitmuxsink 1.24 can post two closes with different message sequence
// numbers when a single frame reaches EOS. Retain only the previous close,
// without keeping a finalized filesink or its descriptor alive.
struct Completion {
    path: PathBuf,
    stamp: Duration,
    sink: glib::WeakRef<gst::Element>,
}

struct Capture {
    session: Arc<Session>,
    pipeline: gst::Pipeline,
    finalizing: Vec<PendingClose>,
    handoffs: Option<Arc<continuous::handoff::Handoffs>>,
    waiting: Option<WaitingClose>,
    motion: Option<motion::Motion>,
    start: Option<f64>,
    fragments: HashMap<PathBuf, Fragment>,
    completion: Option<Completion>,
    mux: MuxWatch,
    writer: gst::Element,
    ingress: gst::Element,
    origin: Instant,
    activity: Arc<InputActivity>,
    frame_duration_ns: Arc<AtomicU64>,
    incomplete: bool,
    drain_until: Option<Instant>,
    eos: bool,
    denied: bool,
    detector_stalled: bool,
}
impl Drop for Capture {
    fn drop(&mut self) {
        // Even after the drain timeout, NULL can wait indefinitely on a
        // sink's streaming thread. Never do this on the shared poller.
        let session = self.session.clone();
        session.failed.store(true, Ordering::Relaxed);
        self.pipeline.call_async(move |pipeline| {
            if pipeline.set_state(gst::State::Null).is_ok() {
                session.failed.store(false, Ordering::Relaxed);
            }
        });
    }
}
#[derive(Clone, Copy, Debug, PartialEq)]
enum State {
    Running,
    Closed,
    TimedOut { unfinished: bool },
}

impl State {
    fn drain_status(eos: bool, unfinished: bool, expired: bool) -> Self {
        if eos && !unfinished {
            Self::Closed
        } else if expired {
            Self::TimedOut { unfinished }
        } else {
            Self::Running
        }
    }

    fn cutoff_status(awaiting_writer: bool, drain_until: Option<Instant>) -> Result<Self> {
        // A cutoff can never be a clean drain. Allow an already selected
        // clip to retry, without extending the camera's own drain deadline.
        ensure!(
            awaiting_writer,
            "Cannot reserve motion buffer space on tmpfs"
        );
        Ok(Self::drain_status(
            false,
            true,
            drain_until.is_some_and(|until| Instant::now() >= until),
        ))
    }

    fn finalization_error(self, stop: &AtomicBool) -> Option<anyhow::Error> {
        // Paused feeds can reconnect. Missing EOS alone is fatal only
        // on actual shutdown, but unfinished fragments always matter.
        let Self::TimedOut { unfinished } = self else {
            return None;
        };
        (unfinished || stop.load(Ordering::Relaxed)).then(|| {
            anyhow::anyhow!(
                "Video finalization timed out. Check the store for unfinished segments."
            )
        })
    }
}

fn recording_branch(codec: &str) -> String {
    // RTP carries presentation times. MP4 also needs decode times when B
    // frames arrive out of presentation order. Reconstruct them only on
    // the mux branch so any lookahead cannot delay motion detection.
    let name = format!("{codec}timestamper");
    let timing = if gst::ElementFactory::find(&name)
        .and_then(|factory| factory.load().ok())
        .is_some()
    {
        format!("{name} name=timing ! ")
    } else {
        // Older plugin sets can still record cameras without reordering.
        String::new()
    };
    format!(
        "queue ! {timing}splitmuxsink name=writer async-finalize=true muxer-factory=mp4mux max-size-time={}",
        SEGMENT_SECS * 1_000_000_000
    )
}

impl Capture {
    fn connect(
        cfg: &Config,
        cam: &Camera,
        session: Arc<Session>,
        rules: &motion::Rules,
    ) -> Result<Self> {
        let source = stream::input(cam, true);
        let parse = match cam.codec.as_str() {
            "h264" => "h264parse",
            "h265" => "h265parse",
            _ => bail!("Unknown codec"),
        };
        let analyze = if cfg.is_motion(&cam.id) {
            motion::branch(&cam.codec)
        } else {
            String::new()
        };
        let writer = recording_branch(&cam.codec);
        let desc =
            format!("{source} ! {parse} name=parsed ! queue name=ingress ! {analyze}{writer}");
        let pipe = gst::parse::launch(&desc)?
            .downcast::<gst::Pipeline>()
            .ok()
            .context("Missing pipeline")?;
        stream::configure(
            &pipe.by_name("source").context("Missing RTSP source")?,
            cfg,
            cam,
        );
        stream::wait_for_keyframe(&pipe.by_name("parsed").context("Missing parser")?)?;
        let mut capture = Self::start(pipe, cam, session, rules)?;
        if let Some(motion) = &mut capture.motion {
            motion.configure_buffer(cfg.policy(&cam.id));
        }
        Ok(capture)
    }
    fn start(
        pipe: gst::Pipeline,
        cam: &Camera,
        session: Arc<Session>,
        rules: &motion::Rules,
    ) -> Result<Self> {
        timing::attach(&pipe)?;
        let stamp = capture_id(SystemTime::now())?;
        let writer = pipe.by_name("writer").context("Missing splitmuxsink")?;
        let motion = if let Some(sink) = pipe.by_name("detector") {
            let stem = events::motion_stem(cam, stamp);
            Some(motion::Motion::attach(&sink, &writer, stem, rules)?)
        } else {
            None
        };
        Self::start_with_writer(pipe, cam, session, writer, stamp, motion)
    }

    fn start_with_writer(
        pipe: gst::Pipeline,
        cam: &Camera,
        session: Arc<Session>,
        writer: gst::Element,
        stamp: u128,
        motion: Option<motion::Motion>,
    ) -> Result<Self> {
        let ingress = pipe.by_name("ingress").context("Missing queue")?;
        let origin = Instant::now();
        let activity = Arc::new(InputActivity::default());
        let input = activity.clone();
        let frame_duration_ns = Arc::new(AtomicU64::new(0));
        let duration = frame_duration_ns.clone();
        ingress
            .static_pad("sink")
            .context("Missing queue input")?
            .add_probe(
                gst::PadProbeType::BUFFER
                    | gst::PadProbeType::BUFFER_LIST
                    | gst::PadProbeType::EVENT_DOWNSTREAM,
                move |_, info| {
                    if let Some(event) = info.event() {
                        if event.type_() == gst::EventType::Eos && input.close_if_empty() {
                            return stream::DISCARD_PROBE_DATA;
                        }
                        return gst::PadProbeReturn::Ok;
                    }
                    if !input.admit(origin.elapsed()) {
                        return stream::DISCARD_PROBE_DATA;
                    }
                    if let Some(d) = info.buffer().and_then(|b| b.duration()) {
                        duration.store(d.nseconds(), Ordering::Relaxed);
                    }
                    gst::PadProbeReturn::Ok
                },
            )
            .context("Cannot monitor incoming video")?;
        let handoffs = if motion.is_none() {
            Some(continuous::handoff::Handoffs::attach(
                &pipe,
                &writer,
                cam.id.clone(),
                stamp,
                session.clone(),
                activity.clone(),
                frame_duration_ns.clone(),
            )?)
        } else {
            None
        };
        let stream = Self {
            handoffs,
            session,
            pipeline: pipe,
            finalizing: vec![],
            waiting: None,
            motion,
            start: None,
            fragments: HashMap::new(),
            completion: None,
            mux: MuxWatch::default(),
            writer,
            ingress,
            origin,
            activity,
            frame_duration_ns,
            incomplete: false,
            drain_until: None,
            eos: false,
            denied: false,
            detector_stalled: false,
        };
        stream::play(&stream.pipeline)?;
        Ok(stream)
    }
    fn drain(&mut self) {
        if self.drain_until.is_some() {
            return;
        }
        self.drain_until = Some(Instant::now() + DRAIN_TIMEOUT);
        if self.activity.close_if_empty() {
            return;
        }
        // Send EOS downstream of the failed RTSP source. Neither a stalled input
        // nor another camera's muxer should block this thread.
        let session = self.session.clone();
        self.ingress.call_async(move |queue| {
            queue.send_event(gst::event::Eos::new());
            drop(session);
        });
    }
    fn stalled(&self) -> bool {
        self.origin.elapsed().saturating_sub(self.activity.last()) >= STALL_TIMEOUT
    }
    fn invalid_timing(&mut self, cam: &Camera) {
        if self.mux.invalid_timing {
            return;
        }
        self.mux.invalid_timing = true;
        if self.motion.is_some() {
            eprintln!("{}: unusable video timestamps. Discarding untimed motion fragments and draining this camera.", cam.id);
        } else {
            self.incomplete = true;
            eprintln!("{}: unusable video timestamps. Preserving unfinished files and draining this camera.", cam.id);
        }
        self.drain();
    }
    fn defer_closes(&mut self) -> Option<continuous::handoff::Deferred> {
        let closes = self.handoffs.take()?;
        Some(continuous::handoff::Deferred::new(
            closes,
            self.waiting.take().map(|w| w.closed),
        ))
    }

    fn submit(&mut self, output: &Output, cam: &Camera, waiting: WaitingClose) -> Result<()> {
        match output.close(&cam.id, waiting.closed)? {
            Admission::Queued(reply) => self.finalizing.push(PendingClose {
                reply,
                before_drain: waiting.before_drain,
            }),
            Admission::Busy(closed) => {
                // Keep exactly one refused fragment. Leave later messages
                // on this input's bus and continue to poll the other cameras.
                if waiting.since.elapsed() >= DRAIN_TIMEOUT {
                    self.drain();
                }
                self.waiting = Some(WaitingClose { closed, ..waiting });
            }
        }
        Ok(())
    }
    fn poll(&mut self, output: &Output, cam: &Camera) -> Result<State> {
        if let Some(waiting) = self.waiting.take() {
            self.submit(output, cam, waiting)?;
        }
        let bus = self.pipeline.bus().context("Missing message bus")?;
        while self.waiting.is_none() {
            // A burst may include more closes after the one that started
            // the drain. Leave them on this camera's bus, with their tmpfs
            // descriptors pinned, until the writer accepts a selected clip.
            if let Some(motion) = &mut self.motion {
                if motion.drain_slot_occupied()? {
                    motion.flush(output.motion()?, cam, true)?;
                    if motion.drain_slot_occupied()? {
                        break;
                    }
                }
            }
            let Some(m) = bus.pop() else { break };
            if self
                .motion
                .as_ref()
                .is_some_and(|motion| !motion.accept(&m))
            {
                break;
            }
            match m.view() {
                gst::MessageView::Error(e) => {
                    if e.error().matches(gst::ResourceError::NotAuthorized) {
                        // An established camera can reject reauthentication
                        // after delivering frames. Drain once, then stay off.
                        self.denied = true;
                        self.drain();
                        continue;
                    }
                    let output = m.src().is_some_and(|s| {
                        s == self.writer.upcast_ref::<gst::Object>()
                            || s.has_as_ancestor(&self.writer)
                    });
                    if output
                        && (e.error().matches(gst::ResourceError::NoSpaceLeft)
                            || e.error().matches(gst::ResourceError::Write)
                            || e.error().matches(gst::ResourceError::OpenWrite))
                    {
                        bail!("Disk write failed. Check the store.")
                    }
                    self.drain();
                }
                gst::MessageView::Eos(_) => {
                    self.eos = true;
                    self.drain_until
                        .get_or_insert_with(|| Instant::now() + DRAIN_TIMEOUT);
                }
                gst::MessageView::Element(_) => {
                    let Some(s) = m.structure() else { continue };
                    let opened = s.name() == "splitmuxsink-fragment-opened";
                    if !opened && s.name() != "splitmuxsink-fragment-closed" {
                        continue;
                    }
                    let path = PathBuf::from(s.get::<String>("location")?);
                    let stamp = running_time(s);
                    if opened {
                        self.completion = None;
                        let fragment = Fragment::open(stamp, &mut self.start, &self.activity);
                        if fragment.timing.is_none() {
                            self.invalid_timing(cam);
                        }
                        self.fragments.insert(path, fragment);
                    } else {
                        let sink = if m.src() == Some(self.writer.upcast_ref::<gst::Object>()) {
                            s.get::<gst::Element>("sink").ok()
                        } else {
                            None
                        };
                        let Some(fragment) = self.fragments.remove(&path) else {
                            if self.completion.as_ref().is_some_and(|last| {
                                path.as_os_str() == last.path.as_os_str()
                                    && stamp == Some(last.stamp)
                                    && sink
                                        .as_ref()
                                        .is_some_and(|s| last.sink.upgrade().as_ref() == Some(s))
                            }) {
                                continue;
                            }
                            bail!("Unexpected fragment closure");
                        };
                        self.completion = sink.zip(stamp).map(|(sink, stamp)| Completion {
                            path: path.clone(),
                            stamp,
                            sink: sink.downgrade(),
                        });
                        let frame_ns = self.frame_duration_ns.load(Ordering::Relaxed);
                        if let Some(motion) = &mut self.motion {
                            // Only anonymous tmpfs files may be inspected here.
                            let movie = match std::fs::File::open(&path)
                                .and_then(|file| mp4::duration(&file))
                            {
                                Ok(movie) => movie,
                                Err(error) => {
                                    motion.discard_closed(&path)?;
                                    eprintln!("{}: cannot read a closed motion fragment ({error}). Discarding it and draining this camera.", cam.id);
                                    self.mux.invalid_timing = true;
                                    self.drain();
                                    continue;
                                }
                            };
                            let Some((start, wall, length)) = fragment.span(stamp, movie, frame_ns)
                            else {
                                motion.discard_closed(&path)?;
                                self.invalid_timing(cam);
                                continue;
                            };
                            // Several close messages can arrive together after
                            // a stall. Process older candidates before admission.
                            motion.flush(output.motion()?, cam, false)?;
                            let full = motion.full()?;
                            if full {
                                // The decoder can exhaust the pre-roll queue
                                // before its frame watchdog fires. Drain selected
                                // clips, retaining refused saves for normal retry.
                                motion.flush(output.motion()?, cam, true)?;
                            }
                            motion.push(
                                start,
                                length,
                                motion::Segment {
                                    path,
                                    start: wall,
                                    end: wall + length.as_secs_f64(),
                                    triggers: None,
                                },
                            )?;
                            if full && self.drain_until.is_none() {
                                eprintln!("{}: motion analysis backlog, reconnecting", cam.id);
                                self.detector_stalled = true;
                                self.drain();
                            }
                        } else {
                            self.submit(
                                output,
                                cam,
                                WaitingClose {
                                    closed: self
                                        .handoffs
                                        .as_ref()
                                        .context("Missing continuous writer")?
                                        .take(&path)?,
                                    before_drain: self.drain_until.is_none(),
                                    since: Instant::now(),
                                },
                            )?;
                        }
                        // Forced EOS can close a stalled GOP. It does not
                        // demonstrate that the camera can split unaided.
                        if self.drain_until.is_none() {
                            // Wait for the writer to confirm that a timed
                            // continuous clip was successfully indexed.
                            self.mux.closed(Instant::now(), self.motion.is_some());
                        }
                    }
                }
                _ => {}
            }
        }
        for i in (0..self.finalizing.len()).rev() {
            let pending = &self.finalizing[i];
            match pending.reply.try_recv() {
                Ok(Finalized::Indexed) => self.mux.turned_over |= pending.before_drain,
                Ok(Finalized::Untimed) => self.invalid_timing(cam),
                Err(std::sync::mpsc::TryRecvError::Empty) => continue,
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    bail!("Continuous finalization failed")
                }
            }
            self.finalizing.swap_remove(i);
        }
        if let Some(m) = &mut self.motion {
            if m.cut_off() {
                // A partially written MP4 must never enter the publication
                // queue. Give already selected complete clips a final drain.
                m.flush(output.motion()?, cam, true)?;
                let waiting = m.awaiting_writer();
                if m.reserve_refused() {
                    output.buffer_refused();
                    // Only already closed, selected clips may drain. Drop
                    // all open fragments with the exhausted pipeline.
                    if !waiting {
                        return Ok(State::Closed);
                    }
                    self.drain();
                }
                return State::cutoff_status(waiting, self.drain_until);
            }
            m.flush(
                output.motion()?,
                cam,
                self.detector_stalled || self.eos || self.activity.empty_drain(),
            )?;
            if self.drain_until.is_none() && !m.healthy(self.origin) {
                self.detector_stalled = true;
                eprintln!("{}: no motion analysis frames, reconnecting", cam.id);
                self.drain();
            }
        }
        if self.drain_until.is_none()
            && self.mux.stalled(
                Instant::now(),
                !self.activity.last().is_zero(),
                self.fragments.values().map(|f| f.opened).min(),
            )
        {
            eprintln!(
                "{}: no video fragment finished within {} seconds. Check camera keyframes and storage.",
                cam.id, MUX_TIMEOUT.as_secs()
            );
            self.drain();
        }
        if !self.eos && self.stalled() {
            self.drain();
        }
        Ok(State::drain_status(
            self.eos || self.activity.empty_drain(),
            !self.fragments.is_empty()
                || self.waiting.is_some()
                || !self.finalizing.is_empty()
                || self.motion.as_ref().is_some_and(motion::Motion::pending),
            self.drain_until
                .is_some_and(|until| Instant::now() >= until),
        ))
    }
}

// One worker and at most one outstanding read per motion input. A stalled
// filesystem must not block another camera's initial load, mux or shutdown.
// The worker owns only its sidecar path and channels, never the store lease.
struct ZoneReader {
    request: mpsc::SyncSender<()>,
    results: mpsc::Receiver<Result<zones::Profile>>,
    pending: bool,
    ready: bool,
}

impl ZoneReader {
    fn spawn(mut load: impl FnMut() -> Result<zones::Profile> + Send + 'static) -> Result<Self> {
        let (request, requests) = mpsc::sync_channel(1);
        let (send, results) = mpsc::sync_channel(1);
        std::thread::Builder::new()
            .name("motion-zones".into())
            .spawn(move || {
                while requests.recv().is_ok() {
                    if send.send(load()).is_err() {
                        break;
                    }
                }
            })?;
        Ok(Self {
            request,
            results,
            pending: false,
            ready: false,
        })
    }

    fn poll(&mut self, refresh: bool) -> Option<Result<zones::Profile>> {
        if self.pending {
            let result = match self.results.try_recv() {
                Ok(result) => result,
                Err(mpsc::TryRecvError::Empty) => return None,
                Err(mpsc::TryRecvError::Disconnected) => {
                    Err(anyhow::anyhow!("Motion settings worker stopped"))
                }
            };
            self.pending = false;
            self.ready |= result.is_ok();
            return Some(result);
        }
        if refresh {
            if self.request.try_send(()).is_err() {
                return Some(Err(anyhow::anyhow!("Motion settings worker stopped")));
            }
            self.pending = true;
        }
        None
    }
}

struct Source {
    cam: Camera,
    reader: Option<ZoneReader>,
    feed: Option<Capture>,
    session: Option<Arc<Session>>,
    deferred: VecDeque<continuous::handoff::Deferred>,
    retry: Instant,
    mux_retry: Duration,
    denied: bool,
    rules: motion::Rules,
    detector_stalled: bool,
    last_motion: Option<(u64, u64)>,
}

impl Source {
    fn new(c: &Camera, reader: Option<ZoneReader>) -> Self {
        Self {
            cam: c.clone(),
            reader,
            feed: None,
            session: None,
            deferred: VecDeque::new(),
            retry: Instant::now(),
            mux_retry: RETRY,
            denied: false,
            detector_stalled: false,
            rules: motion::Rules::default(),
            last_motion: None,
        }
    }

    fn reap(&mut self, output: &Output) -> Result<bool> {
        // One reconnected input may overlap its previous writer backlog.
        // A second drain fills the last slot, so repeated failures cannot
        // accumulate unbounded file descriptors or outstanding receipts.
        const MAX_DEFERRED: usize = 2;
        let active = self.feed.is_some();
        let released = active || Session::reap(&mut self.session)?;
        let older = self.deferred.len() > 1;
        if let Some(deferred) = self.deferred.front_mut() {
            // A late mux callback can add a receipt to the newest entry
            // until its teardown finishes. Older entries are always sealed.
            if deferred.flush(output, &self.cam.id)? && (released || older) {
                self.deferred.pop_front();
            }
        }
        Ok(released && (active || self.deferred.len() < MAX_DEFERRED))
    }

    fn drained(&self) -> bool {
        self.session.is_none() && self.deferred.is_empty()
    }

    fn status(&mut self) -> CameraStatus {
        let state = match &self.feed {
            _ if self.denied => CameraState::Denied,
            _ if self.detector_stalled => CameraState::Stalled,
            None if !self.drained() && Instant::now() >= self.retry => CameraState::Stalled,
            None => CameraState::Retry,
            Some(f) if f.drain_until.is_some() => CameraState::Retry,
            Some(f) => {
                let last = f.activity.last();
                let age = f.origin.elapsed().saturating_sub(last);
                if let Some(m) = &f.motion {
                    m.status(age, f.origin.elapsed())
                } else if age > Duration::from_secs(5) {
                    CameraState::Stalled
                } else if last.is_zero() {
                    CameraState::Connecting
                } else {
                    CameraState::Recording
                }
            }
        };
        CameraStatus {
            state,
            last_motion: self.last_motion.map(|(wall, _)| wall),
            invalid_zones: self.rules.invalid,
        }
    }

    fn reload(&mut self, refresh: bool, minute: impl FnOnce() -> Option<u16>) -> bool {
        let Some(reader) = self.reader.as_mut() else {
            return true;
        };
        let result = reader.poll(refresh);
        // Only a good initial read permits capture. Later failures keep
        // the last profile and still advance its day/night schedule.
        if let (false, Some(Err(error))) = (reader.ready, &result) {
            if !self.rules.invalid {
                eprintln!(
                    "{}: waiting for valid motion settings before capture",
                    self.cam.id
                );
            }
            self.rules.invalid = true;
            if !zones::busy(error) {
                self.retry = Instant::now() + Duration::from_secs(3);
            }
            return false;
        }
        if result.is_some() || refresh {
            self.rules.update(
                result,
                &self.cam.id,
                minute(),
                self.feed.as_ref().and_then(|f| f.motion.as_ref()),
            );
        }
        reader.ready
    }
}

fn main() -> Result<()> {
    // Set before initializing GStreamer or creating any threads and files.
    umask(Mode::S_IRWXG | Mode::S_IRWXO);
    let Some(options) = kestrel_wall::options::Program::Recorder.options()? else {
        return Ok(());
    };
    let path = Config::resolve(&options.path)?;
    let cfg = Config::load(&path)?;
    if options.check_store {
        let store = Store::open(&cfg, true)?;
        let free = store.check_space()?;
        let guard = if cfg.store_uuid.is_some() {
            "verified filesystem UUID"
        } else {
            "no UUID configured"
        };
        println!(
            "Store directory checked ({guard}), {} GiB available",
            free / GIB
        );
        return Ok(());
    }
    cfg.check_transport()?;
    let limit_gib: u64 = std::env::var("KESTREL_LIMIT_GIB")
        .unwrap_or_else(|_| "30".into())
        .parse()?;
    let limit = limit_gib.checked_mul(GIB).context("Invalid limit")?;
    ensure!(limit > 0, "Use a positive limit");
    let (store, lock) = Store::open_profile(&cfg, &path)?;
    // Capture and publication can finish independently. The last writer
    // out of the store releases the capture lease and both archive locks.
    let store = Arc::new(store);
    let lock = Arc::new(lock);
    store.verify(&cfg)?;
    let db = store.open_index()?;
    gst::init()?;
    db.execute_batch("CREATE TABLE IF NOT EXISTS recordings(camera TEXT NOT NULL,path TEXT PRIMARY KEY,start_time REAL NOT NULL,end_time REAL NOT NULL,bytes INTEGER NOT NULL);
 CREATE VIEW IF NOT EXISTS event AS SELECT camera,'footage' AS label,MIN(start_time) AS start_time,MAX(end_time) AS end_time FROM recordings GROUP BY camera,CAST(start_time/300 AS INTEGER);")?;
    events::prepare_index(&db, &cfg, &store)?;
    let mut sources = cfg
        .camera
        .iter()
        .map(|c| {
            let reader = if cfg.is_motion(&c.id) {
                let sidecar = zones::camera_path_resolved(&path, c);
                Some(ZoneReader::spawn(move || zones::load_profile(&sidecar))?)
            } else {
                None
            };
            Ok(Source::new(c, reader))
        })
        .collect::<Result<Vec<_>>>()?;
    let stop = Arc::new(AtomicBool::new(false));
    let sig = stop.clone();
    ctrlc::set_handler(move || sig.store(true, Ordering::Relaxed))?;
    let output = Output::new(db, &cfg, store.clone(), lock.clone(), limit, stop.clone())?;
    // A status channel failure never interferes with recording.
    let address = Address::from_resolved(&path, &cfg).ok();
    let status = address.as_ref().and_then(|a| a.listen().ok());
    let probes = if cfg.any_motion() {
        (0..sources.len())
            .map(|i| {
                if !cfg.is_motion(&sources[i].cam.id) {
                    return None;
                }
                address
                    .as_ref()
                    .and_then(|a| a.probe(i).and_then(|p| p.listen_timed()).ok())
            })
            .collect::<Vec<_>>()
    } else {
        Vec::new()
    };
    if status.is_none() {
        eprintln!("Local recorder status unavailable");
    }
    let mut check = Instant::now();
    let mut exit = None;
    let mut reason: Option<anyhow::Error> = None;
    while exit.is_none_or(|t| Instant::now() < t) {
        if output.failed() {
            stop.store(true, Ordering::Relaxed);
        }
        let refresh = !stop.load(Ordering::Relaxed) && Instant::now() >= check;
        if refresh {
            if let Err(error) = output.refresh(&cfg, &store) {
                reason = Some(error);
                stop.store(true, Ordering::Relaxed);
            }
            check = Instant::now() + Duration::from_secs(3);
        }
        if stop.load(Ordering::Relaxed) && exit.is_none() {
            exit = Some(Instant::now() + Duration::from_secs(8));
        }
        // Apply a single snapshot to every detector before reporting it.
        // A motion pause never enters the storage drain path.
        let motion_status = output.motion_status();
        let hold =
            motion_status.is_some_and(|s| s.mode != kestrel_wall::activity::MotionMode::Running);
        for source in &mut sources {
            let motion = source.feed.as_ref().and_then(|f| f.motion.as_ref());
            source.rules.pause(hold, motion);
        }
        let paused = output.paused();
        if paused || exit.is_some() {
            for s in &mut sources {
                if let Some(f) = &mut s.feed {
                    f.drain();
                }
            }
        }
        // Read the clock only when updating motion rules. Cameras
        // on this tick must agree even if the minute changes in the loop.
        let minute = LazyCell::new(hours::local_week_minute);
        for s in &mut sources {
            match s.reap(&output) {
                Ok(true) => {}
                Ok(false) => continue,
                Err(error) => {
                    s.deferred.clear(); // Any unsent receipts remain durable.
                    reason.get_or_insert_with(|| {
                        error.context(format!("{}: teardown failed", s.cam.id))
                    });
                    stop.store(true, Ordering::Relaxed);
                    continue;
                }
            }
            if s.denied {
                continue;
            }
            let connecting = !paused
                && !output.paused()
                && s.feed.is_none()
                && !stop.load(Ordering::Relaxed)
                && Instant::now() >= s.retry;
            if s.reader
                .as_ref()
                .is_some_and(|r| refresh || connecting || r.pending)
                && !s.reload(refresh || connecting, || *minute)
            {
                continue;
            }
            if connecting {
                let session = Session::new(&store, &lock);
                s.session = Some(session.clone());
                match Capture::connect(&cfg, &s.cam, session, &s.rules) {
                    Ok(feed) => s.feed = Some(feed),
                    Err(error) => {
                        reason =
                            Some(error.context(format!("{}: cannot start recording", s.cam.id)));
                        stop.store(true, Ordering::Relaxed);
                        continue;
                    }
                }
            }
            let Some(f) = &mut s.feed else { continue };
            let poll = f.poll(&output, &s.cam);
            // Keep the reason through drain and retry, up to the next capture.
            s.detector_stalled = f.detector_stalled;
            if let Some(m) = &f.motion {
                s.last_motion = m.last_motion().or(s.last_motion);
            }
            let state = match poll {
                Ok(state) => state,
                Err(error) => {
                    // Give the other inputs their normal shutdown path on an output failure.
                    reason.get_or_insert_with(|| {
                        error.context(format!("{}: recording failed", s.cam.id))
                    });
                    s.feed = None;
                    stop.store(true, Ordering::Relaxed);
                    continue;
                }
            };
            if f.incomplete {
                reason.get_or_insert_with(|| anyhow::anyhow!(
                    "One or more segments lack usable timestamps. Check the store for unfinished files."
                ));
            }
            let failure = state.finalization_error(&stop);
            if matches!(state, State::TimedOut { .. }) && (paused || failure.is_some()) {
                eprintln!(
                    "{}: video finalization timed out (received video {}, EOS {}, open fragments {}, awaiting index {}, buffered motion {})",
                    s.cam.id,
                    !f.activity.last().is_zero(),
                    f.eos,
                    f.fragments.len(),
                    f.finalizing.len()+usize::from(f.waiting.is_some()),
                    f.motion.as_ref().is_some_and(motion::Motion::pending)
                );
            }
            if let Some(error) = failure {
                reason.get_or_insert(error);
            }
            if matches!(state, State::TimedOut { .. }) {
                s.deferred.extend(f.defer_closes());
            }
            match state {
                State::Running => {}
                State::Closed | State::TimedOut { .. } if f.denied => {
                    eprintln!("{}: authentication refused. Stopping this input.", s.cam.id);
                    s.denied = true;
                    s.feed = None;
                }
                State::Closed | State::TimedOut { .. } => {
                    let delay = if paused {
                        Duration::ZERO
                    } else {
                        f.mux.retry_delay(&mut s.mux_retry)
                    };
                    s.feed = None;
                    s.retry = Instant::now() + delay;
                    if !paused && exit.is_none() {
                        eprintln!(
                            "{}: stream ended. Retrying once cleanup finishes, in at least {} seconds.",
                            s.cam.id,
                            delay.as_secs()
                        );
                    }
                }
            }
        }
        for (s, probe) in sources.iter().zip(&probes) {
            if let Some(probe) = probe {
                let _ = probe.publish_timed(|| {
                    let feed = s.feed.as_ref()?;
                    if feed.drain_until.is_some() {
                        return None;
                    }
                    feed.motion.as_ref()?.timed_sample()
                });
            }
        }
        if let Some(server) = &status {
            let cameras = sources.iter_mut().map(Source::status).collect();
            let ticks = sources
                .iter()
                .map(|s| s.last_motion.map_or(0, |(_, tick)| tick));
            let _ = server.publish_motion(
                &Snapshot {
                    cameras,
                    pending: output.pending(),
                    storage: output.storage(),
                    paused: output.pause(),
                },
                ticks,
                motion_status,
            );
        }
        if sources.iter().all(|s| s.denied) {
            reason.get_or_insert_with(|| {
                anyhow::anyhow!("No camera accepted the configured credentials")
            });
            stop.store(true, Ordering::Relaxed);
            exit.get_or_insert_with(|| Instant::now() + Duration::from_secs(8));
        }
        if exit.is_some() && sources.iter().all(Source::drained) {
            break;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    if sources.iter().any(|s| !s.drained()) {
        reason.get_or_insert_with(|| {
            anyhow::anyhow!("Some streams did not finish within eight seconds.")
        });
    }
    drop(sources);
    shutdown_result(reason, output.finish())
}

// A lost mount may also leave the writer blocked. Preserve the initiating
// failure and the final drain result so operators can distinguish both.
fn shutdown_result(reason: Option<anyhow::Error>, drain: Result<()>) -> Result<()> {
    match (reason, drain) {
        (None, result) => result,
        (Some(problem), Ok(())) => Err(problem),
        (Some(problem), Err(error)) => Err(error.context(format!("{problem:#}"))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rusqlite::Connection;
    use std::{fs, path::Path};
    use zones::Settings;

    fn session(cfg: &Config, root: &Path) -> Result<Arc<Session>> {
        let mut cfg = cfg.clone();
        cfg.store = Some(root.join("store"));
        let store = Arc::new(Store::open(&cfg, false)?);
        Ok(Session::new(&store, &Arc::new(store.lock()?)))
    }

    fn continuous(lease: &Arc<Session>) -> Result<(Output, Connection)> {
        let mut cfg = Config::load(Path::new("cameras.example.toml"))?;
        cfg.store = Some(lease.store.root.clone());
        let db = lease.store.open_index()?;
        db.execute_batch("CREATE TABLE IF NOT EXISTS recordings(camera,path PRIMARY KEY,start_time,end_time,bytes);")?;
        // Bypass the startup disk-size requirement on small test filesystems.
        let output = Output::new(
            db,
            &cfg,
            lease.store.clone(),
            lease._lock.clone(),
            1024,
            Arc::new(AtomicBool::new(true)),
        )?;
        Ok((output, Connection::open(lease.store.root.join("index.db"))?))
    }

    #[test]
    fn sidecar_refresh_is_bounded_and_keeps_each_cameras_last_mask() -> Result<()> {
        let cfg = Config::load(Path::new("cameras.example.toml"))?;
        let (release, blocked) = mpsc::channel();
        let (attempt, attempts) = mpsc::channel();
        let reader = ZoneReader::spawn(move || {
            attempt.send(())?;
            let sensitivity = blocked.recv_timeout(Duration::from_secs(5))?;
            if sensitivity == 1 {
                return Err(fs::TryLockError::WouldBlock.into());
            }
            ensure!(sensitivity != 0, "Malformed sidecar");
            Ok(Settings {
                sensitivity,
                ..Settings::default()
            }
            .into())
        })?;
        let mut slow = Source::new(&cfg.camera[0], Some(reader));
        let mut peer = Source::new(
            &cfg.camera[1],
            Some(ZoneReader::spawn(|| {
                Ok(Settings {
                    sensitivity: 78,
                    ..Settings::default()
                }
                .into())
            })?),
        );
        let finish = |source: &mut Source| {
            let until = Instant::now() + Duration::from_secs(2);
            while source.reader.as_ref().unwrap().pending {
                source.reload(false, || Some(0));
                assert!(Instant::now() < until);
                std::thread::sleep(Duration::from_millis(5));
            }
        };
        assert!(!slow.reload(true, || Some(0)));
        attempts.recv_timeout(Duration::from_secs(2))?;
        assert!(!peer.reload(true, || Some(0)));
        finish(&mut peer);
        assert_eq!(peer.rules.active().sensitivity, 78);
        assert!(!slow.reload(true, || Some(0)));
        for failed in [1, 0] {
            release.send(failed)?;
            finish(&mut slow);
            assert!(!slow.reload(false, || Some(0)));
            assert!(slow.status().invalid_zones);
            let mut clock_read = false;
            assert!(peer.reload(false, || {
                clock_read = true;
                Some(0)
            }));
            assert!(!clock_read);
            assert!(!slow.reload(true, || Some(0)));
            attempts.recv_timeout(Duration::from_secs(2))?;
        }
        release.send(21)?;
        finish(&mut slow);
        assert!(slow.reload(true, || Some(0)));
        attempts.recv_timeout(Duration::from_secs(2))?;
        for _ in 0..100 {
            assert!(slow.reload(true, || Some(0)));
            assert_eq!(slow.rules.active().sensitivity, 21);
        }
        release.send(0)?;
        finish(&mut slow);
        assert!(slow.rules.invalid && attempts.try_recv().is_err());
        assert_eq!(slow.rules.active().sensitivity, 21);
        assert!(slow.reload(true, || Some(0)));
        release.send(37)?;
        finish(&mut slow);
        assert!(!slow.rules.invalid);
        assert_eq!(slow.rules.active().sensitivity, 37);
        assert_eq!(peer.rules.active().sensitivity, 78);
        Ok(())
    }

    #[test]
    fn writer_timeout_does_not_hide_mount_loss() {
        let mount = || anyhow::anyhow!("mount changed").context("recording stopped");
        let timeout = || anyhow::anyhow!("writer timeout");
        let both = shutdown_result(Some(mount()), Err(timeout())).unwrap_err();
        let report = format!("{both:#}");
        assert!(report.contains("recording stopped") && report.contains("mount changed"));
        assert!(report.contains("writer timeout"));
        assert_eq!(
            shutdown_result(None, Err(timeout()))
                .unwrap_err()
                .to_string(),
            "writer timeout"
        );
        assert_eq!(
            shutdown_result(Some(mount()), Ok(()))
                .unwrap_err()
                .root_cause()
                .to_string(),
            "mount changed"
        );
        assert!(shutdown_result(None, Ok(())).is_ok());
    }

    #[test]
    fn mux_progress_is_per_camera_and_independent_of_motion_selection() {
        let start = Instant::now();
        let mut quiet = MuxWatch::default();
        let mut stuck = MuxWatch::default();
        // Waiting for the first frame is the input watchdog's job.
        assert!(!stuck.stalled(start, false, None));
        let first = start + MUX_TIMEOUT;
        assert!(!stuck.stalled(first, true, None));
        assert!(!quiet.stalled(first, true, None));
        for step in 1..=12 {
            let now = first + Duration::from_secs(step * SEGMENT_SECS);
            quiet.closed(now, true);
            assert!(!quiet.stalled(now, true, None));
        }
        assert!(!stuck.stalled(first + MUX_TIMEOUT - Duration::from_millis(1), true, None));
        // Missing even the first open message must not disable the timeout.
        assert!(stuck.stalled(first + MUX_TIMEOUT, true, None));
        // Later async finalizers can complete around a stuck older one.
        assert!(quiet.stalled(first + MUX_TIMEOUT * 2, true, Some(first)));
    }

    #[test]
    fn mux_reconnect_backoff_is_bounded_and_normal_turnover_resets_it() {
        let mut delay = RETRY;
        for expected in [10, 20, 40, 60, 60] {
            let mut mux = MuxWatch::default();
            let now = Instant::now();
            assert!(!mux.stalled(now, true, None));
            assert!(mux.stalled(now + MUX_TIMEOUT, true, None));
            assert_eq!(mux.retry_delay(&mut delay), Duration::from_secs(expected));
        }
        let mut recovered = MuxWatch::default();
        let now = Instant::now();
        recovered.closed(now, true);
        assert!(recovered.stalled(now + MUX_TIMEOUT, true, None));
        assert_eq!(recovered.retry_delay(&mut delay), RETRY);
        assert_eq!(MuxWatch::default().retry_delay(&mut delay), RETRY);
        assert_eq!(delay, RETRY);
    }

    #[test]
    fn invalid_timing_backs_off_and_metadata_errors_remain_distinct() -> Result<()> {
        let mut delay = RETRY;
        for expected in [10, 20, 40, 60, 60] {
            let mut watch = MuxWatch::default();
            let now = Instant::now();
            watch.closed(now, false);
            assert_eq!(watch.progress, Some(now));
            watch.invalid_timing = true;
            assert_eq!(watch.retry_delay(&mut delay), Duration::from_secs(expected));
        }
        let start = Duration::from_secs(10);
        let fragment = Fragment {
            timing: Some((start, 110.)),
            opened: Instant::now(),
        };
        let movie = Duration::from_millis(1250);
        assert_eq!(
            fragment.span(None, Some(movie), 0),
            Some((start, 110., movie))
        );
        assert_eq!(
            fragment.span(Some(start), None, 100_000_000),
            Some((start, 110., Duration::from_millis(100)))
        );
        assert!(fragment.span(Some(start), None, 0).is_none());
        assert!(fragment
            .span(Some(Duration::from_secs(9)), None, 0)
            .is_none());
        assert!(fragment.span(None, None, 0).is_none());
        let temp = tempfile::tempdir()?;
        let path = temp.path().join("file");
        let write_only = fs::File::create(&path)?;
        write_only.set_len(8)?;
        assert!(mp4::duration(&write_only).is_err());
        assert_eq!(mp4::duration(&fs::File::open(&path)?)?, None);
        Ok(())
    }

    #[test]
    fn motion_cutoff_retries_cannot_extend_the_camera_drain() -> Result<()> {
        let now = Instant::now();
        assert_eq!(State::cutoff_status(true, None)?, State::Running);
        assert_eq!(
            State::cutoff_status(true, Some(now + DRAIN_TIMEOUT))?,
            State::Running
        );
        assert_eq!(
            State::cutoff_status(true, Some(now))?,
            State::TimedOut { unfinished: true }
        );
        assert!(State::cutoff_status(false, Some(now)).is_err());
        Ok(())
    }

    #[test]
    fn capture_names_keep_signed_nanoseconds() -> Result<()> {
        let elapsed = Duration::new(1, 234);
        assert_eq!(capture_id(UNIX_EPOCH + elapsed)?, elapsed.as_nanos());
        assert_eq!(
            capture_id(UNIX_EPOCH - elapsed)?.cast_signed(),
            -1_000_000_234
        );
        assert_eq!(capture_id(UNIX_EPOCH - Duration::from_nanos(1))?, u128::MAX);
        assert_eq!(
            capture_stamp(UNIX_EPOCH - elapsed)?.to_string(),
            "-1000000234"
        );
        assert_eq!(capture_stamp(UNIX_EPOCH)?, 0);
        assert_eq!(
            capture_stamp(UNIX_EPOCH + elapsed)?.to_string(),
            "1000000234"
        );
        Ok(())
    }

    #[test]
    fn recoverable_pause_does_not_poison_a_later_clean_shutdown() {
        let stop = AtomicBool::new(false);
        let no_ack = State::drain_status(false, false, true);
        let reason = no_ack.finalization_error(&stop);
        stop.store(true, Ordering::Relaxed);
        assert!(shutdown_result(reason, Ok(())).is_ok());
        assert!(no_ack.finalization_error(&stop).is_some());
        for eos in [false, true] {
            let timeout = State::drain_status(eos, true, true);
            assert!(timeout.finalization_error(&stop).is_some());
            assert!(timeout
                .finalization_error(&AtomicBool::new(false))
                .is_some());
            assert_eq!(State::drain_status(eos, true, false), State::Running);
        }
        assert_eq!(State::drain_status(true, false, true), State::Closed);
        assert!(State::Closed.finalization_error(&stop).is_none());
    }

    #[test]
    fn first_frame_and_empty_input_shutdown_are_mutually_exclusive() {
        let opened = InputActivity::default();
        assert!(opened.admit(Duration::ZERO));
        assert!(!opened.close_if_empty());
        assert_eq!(opened.last(), Duration::from_millis(1));
        let first = *opened.first_wall.get().unwrap();
        assert!(opened.admit(Duration::from_secs(1)));
        assert_eq!(opened.first_wall.get(), Some(&first));
        let closed = InputActivity::default();
        assert!(closed.close_if_empty());
        assert!(closed.close_if_empty());
        assert!(!closed.admit(Duration::from_millis(50)));
        assert!(closed.last().is_zero());
        assert!(closed.first_wall.get().is_none());

        for _ in 0..8 {
            let input = InputActivity::default();
            let barrier = std::sync::Barrier::new(2);
            std::thread::scope(|s| {
                let frame = s.spawn(|| {
                    barrier.wait();
                    input.admit(Duration::from_millis(100))
                });
                barrier.wait();
                let closed = input.close_if_empty();
                assert_ne!(closed, frame.join().unwrap());
                assert_eq!(input.empty_drain(), closed);
                assert_ne!(closed, input.admit(Duration::from_millis(101)));
            });
        }
    }

    #[test]
    fn empty_inputs_close_without_opening_a_fragment_or_waiting_for_the_mux() -> Result<()> {
        gst::init()?;
        let temp = tempfile::tempdir()?;
        let cfg = Config::load(Path::new("cameras.example.toml"))?;
        let cam = &cfg.camera[0];
        let lease = session(&cfg, temp.path())?;
        let store = lease.store.clone();
        let (output, reader) = continuous(&lease)?;
        for error in [
            None,
            Some(gst::ResourceError::NotFound),
            Some(gst::ResourceError::NotAuthorized),
        ] {
            let pipe = gst::parse::launch(
                "appsrc name=source is-live=true ! queue name=ingress ! \
                 splitmuxsink name=writer async-finalize=true muxer-factory=mp4mux",
            )?
            .downcast::<gst::Pipeline>()
            .unwrap();
            let mut capture = Capture::start(
                pipe,
                cam,
                Session::new(&store, &lease._lock),
                &motion::Rules::default(),
            )?;
            if let Some(code) = error {
                let source = capture.pipeline.by_name("source").unwrap();
                capture.pipeline.bus().unwrap().post(
                    gst::message::Error::builder(code, "No input")
                        .src(&source)
                        .build(),
                )?;
            } else {
                // Upstream EOS with no video must never reach splitmuxsink.
                capture.ingress.send_event(gst::event::Eos::new());
            }
            assert_eq!(capture.poll(&output, cam)?, State::Closed);
            assert_eq!(
                capture.denied,
                error == Some(gst::ResourceError::NotAuthorized)
            );
            assert!(capture.activity.empty_drain());
            assert!(capture.fragments.is_empty());
            let mut slot = Some(capture.session.clone());
            drop(capture);
            let deadline = Instant::now() + Duration::from_secs(3);
            while !Session::reap(&mut slot)? {
                assert!(Instant::now() < deadline);
                std::thread::sleep(Duration::from_millis(5));
            }
        }
        output.finish()?;
        assert_eq!(
            reader.query_row("SELECT COUNT(*) FROM recordings", [], |r| r
                .get::<_, i64>(0))?,
            0
        );
        for file in store.media.read_dir()? {
            assert!(!file?
                .path()
                .extension()
                .is_some_and(|ext| ext == "part" || ext == "mp4"));
        }
        Ok(())
    }

    #[test]
    fn blocked_sink_teardown_cannot_stall_peers_or_reopen_the_camera() -> Result<()> {
        blocked_sink(false)?;
        blocked_sink(true)
    }

    fn blocked_sink(shutdown_timeout: bool) -> Result<()> {
        use std::sync::{mpsc, Mutex};

        gst::init()?;
        let temp = tempfile::tempdir()?;
        let cfg = Config::load(Path::new("cameras.example.toml"))?;
        let lease = session(&cfg, temp.path())?;
        let store = lease.store.clone();
        let peer = Session::new(&store, &lease._lock);
        let mut slot = Some(lease.clone());
        let pipe = gst::parse::launch(
            "videotestsrc is-live=true ! video/x-raw,width=160,height=90,framerate=5/1 ! \
             x264enc tune=zerolatency speed-preset=ultrafast ! h264parse ! \
             queue name=ingress ! splitmuxsink name=writer async-finalize=true",
        )?
        .downcast::<gst::Pipeline>()
        .unwrap();
        let weak = pipe.downgrade();
        let (blocked, entered) = mpsc::channel();
        let (release, wait) = mpsc::channel();
        let wait = Mutex::new(wait);
        pipe.by_name("writer")
            .unwrap()
            .static_pad("video")
            .unwrap()
            .add_probe(gst::PadProbeType::BUFFER, move |_, _| {
                // Hold a real streaming thread until the peer finishes.
                // Bound even the failing path if NULL ever becomes synchronous.
                let _ = blocked.send(());
                if let Ok(wait) = wait.lock() {
                    let _ = wait.recv_timeout(Duration::from_secs(8));
                }
                gst::PadProbeReturn::Remove
            })
            .context("Missing test probe")?;
        let (output, _) = continuous(&lease)?;
        let mut capture = Capture::start(pipe, &cfg.camera[0], lease, &motion::Rules::default())?;
        entered.recv_timeout(Duration::from_secs(3))?;
        capture.mux.progress = Some(Instant::now() - MUX_TIMEOUT);
        assert_eq!(capture.poll(&output, &cfg.camera[0])?, State::Running);
        assert!(capture.mux.timed_out);
        capture.drain_until = Some(Instant::now());
        assert!(matches!(
            capture.poll(&output, &cfg.camera[0])?,
            State::TimedOut { .. }
        ));
        drop(capture);
        output.finish()?;

        // A different input still reaches EOS and indexes a real MP4 while
        // the first camera's retry slot remains occupied.
        record_single_frame(&cfg.camera[1], peer)?;
        for _ in 0..100 {
            assert!(!Session::reap(&mut slot)?);
        }
        if shutdown_timeout {
            // The main loop's deadline can expire before the streaming
            // thread returns. The callback alone must keep both locks.
            drop(slot.take());
        }
        assert!(store.lock().is_err());
        release.send(())?;
        let deadline = Instant::now() + Duration::from_secs(3);
        while !Session::reap(&mut slot)? || weak.upgrade().is_some() || store.lock().is_err() {
            assert!(
                Instant::now() < deadline,
                "teardown leaked a pipeline or callback"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(slot.is_none());
        Ok(())
    }

    #[test]
    fn repeated_completion_requires_the_same_muxer_sink_path_and_running_time() -> Result<()> {
        gst::init()?;
        let temp = tempfile::tempdir()?;
        let cfg = Config::load(Path::new("cameras.example.toml"))?;
        let cam = &cfg.camera[0];
        let lease = session(&cfg, temp.path())?;
        let (output, reader) = continuous(&lease)?;
        let pipe = gst::parse::launch(
            "appsrc is-live=true ! queue name=ingress ! splitmuxsink name=writer async-finalize=true"
        )?.downcast::<gst::Pipeline>().unwrap();
        let mut capture = Capture::start(pipe, cam, lease.clone(), &motion::Rules::default())?;
        let location = capture
            .writer
            .emit_by_name::<String>("format-location", &[&0u32]);
        let location = location.as_str();
        let file = fs::read_link(location)?;
        fs::write(location, b"clip")?;
        capture
            .frame_duration_ns
            .store(100_000_000, Ordering::Relaxed);
        let bus = capture.pipeline.bus().unwrap();
        let writer = capture.writer.clone();
        let sink = gst::ElementFactory::make("filesink").build()?;
        let other = gst::ElementFactory::make("filesink").build()?;
        let post = |name: &str,
                    source: &gst::Element,
                    file_sink: &gst::Element,
                    path: &str,
                    stamp: u64| {
            bus.post(
                gst::message::Element::builder(
                    gst::Structure::builder(name)
                        .field("location", path)
                        .field("running-time", stamp)
                        .field("sink", file_sink)
                        .build(),
                )
                .src(source)
                .build(),
            )
        };
        let close = "splitmuxsink-fragment-closed";
        post(close, &writer, &sink, location, 0)?;
        assert_eq!(
            capture.poll(&output, cam).unwrap_err().to_string(),
            "Unexpected fragment closure"
        );
        post("splitmuxsink-fragment-opened", &writer, &sink, location, 0)?;
        post(close, &writer, &sink, location, 0)?;
        capture.poll(&output, cam)?;
        // The very same sink can post a second close on a different poll,
        // with a new message sequence number, as one-frame input reaches EOS.
        post(close, &writer, &sink, location, 0)?;
        capture.poll(&output, cam)?;
        for (source, sink, path, time) in [
            (&writer, &sink, location, 1),
            (&writer, &other, location, 0),
            (&other, &sink, location, 0),
            (&writer, &sink, "other.part", 0),
        ] {
            post(close, source, sink, path, time)?;
            assert_eq!(
                capture.poll(&output, cam).unwrap_err().to_string(),
                "Unexpected fragment closure"
            );
        }
        drop(capture);
        output.finish()?;
        assert_eq!(
            reader.query_one("SELECT count(*) FROM recordings", [], |r| r
                .get::<_, usize>(0))?,
            1
        );
        assert_eq!(fs::read(file.with_extension("mp4"))?, b"clip");
        Ok(())
    }

    #[test]
    fn continuous_backoff_uses_verified_timing_and_original_close_state() -> Result<()> {
        gst::init()?;
        let temp = tempfile::tempdir()?;
        let cfg = Config::load(Path::new("cameras.example.toml"))?;
        let cam = &cfg.camera[0];
        let lease = session(&cfg, temp.path())?;
        let (output, _reader) = continuous(&lease)?;
        let pipe = gst::parse::launch(
            "appsrc is-live=true ! queue name=ingress ! splitmuxsink name=writer async-finalize=true",
        )?.downcast::<gst::Pipeline>().unwrap();
        let mut capture = Capture::start(pipe, cam, lease, &motion::Rules::default())?;
        let location = capture
            .writer
            .emit_by_name::<String>("format-location", &[&0u32]);
        fs::write(&location, b"no movie header")?;
        let bus = capture.pipeline.bus().unwrap();
        for (event, stamp) in [
            ("splitmuxsink-fragment-opened", 0u64),
            ("splitmuxsink-fragment-closed", u64::MAX),
        ] {
            bus.post(
                gst::message::Element::builder(
                    gst::Structure::builder(event)
                        .field("location", &location)
                        .field("running-time", stamp)
                        .build(),
                )
                .src(&capture.writer)
                .build(),
            )?;
        }
        let deadline = Instant::now() + Duration::from_secs(3);
        while !capture.mux.invalid_timing {
            capture.poll(&output, cam)?;
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(capture.mux.progress.is_some());
        assert!(!capture.mux.turned_over);
        assert!(capture.drain_until.is_some());
        let mut delay = MAX_MUX_RETRY;
        assert_eq!(capture.mux.retry_delay(&mut delay), MAX_MUX_RETRY);
        // Both replies arrive during drain. Only the earlier close counts.
        for before_drain in [false, true] {
            let (sender, reply) = std::sync::mpsc::sync_channel(1);
            sender.send(Finalized::Indexed)?;
            capture.finalizing.push(PendingClose {
                reply,
                before_drain,
            });
            capture.poll(&output, cam)?;
            assert_eq!(capture.mux.turned_over, before_drain);
        }
        assert_eq!(capture.mux.retry_delay(&mut delay), RETRY);
        output.finish()
    }

    #[test]
    fn stalled_continuous_writer_cannot_block_peer_poll_or_its_deadline() -> Result<()> {
        gst::init()?;
        let temp = tempfile::tempdir()?;
        let cfg = Config::load(Path::new("cameras.example.toml"))?;
        let lease = session(&cfg, temp.path())?;
        let (output, reader) = continuous(&lease)?;
        let cam = &cfg.camera[1];
        let first = lease.store.media.join("continuous-first-1-00000000.part");
        fs::write(&first, b"first")?;
        // Keep the first publication waiting at the journal insertion.
        reader.execute_batch("BEGIN IMMEDIATE")?;
        let Admission::Queued(blocked) = output.close(
            "first",
            Closed::prepare(
                &lease.store,
                "first",
                &first,
                Fragment {
                    timing: Some((Duration::ZERO, 1.)),
                    opened: Instant::now(),
                },
                Some(Duration::from_secs(1)),
                0,
            )?,
        )?
        else {
            bail!("First job was refused")
        };
        assert!(matches!(
            blocked.recv_timeout(Duration::from_millis(50)),
            Err(std::sync::mpsc::RecvTimeoutError::Timeout)
        ));
        assert!(first.try_exists()? && !first.with_extension("mp4").try_exists()?);

        let mut movie = [0u8; 116];
        movie[..8].copy_from_slice(b"\0\0\x00\x74moov");
        movie[8..16].copy_from_slice(b"\0\0\x00\x6cmvhd");
        movie[28..32].copy_from_slice(&1000u32.to_be_bytes());
        movie[32..36].copy_from_slice(&1250u32.to_be_bytes());
        let pipe = gst::parse::launch(
            "appsrc is-live=true ! queue name=ingress ! splitmuxsink name=writer async-finalize=true",
        )?.downcast::<gst::Pipeline>().unwrap();
        let mut capture = Capture::start(pipe, cam, lease, &motion::Rules::default())?;
        let location = capture
            .writer
            .emit_by_name::<String>("format-location", &[&0u32]);
        fs::write(&location, movie)?;
        let bus = capture.pipeline.bus().unwrap();
        for (event, stamp) in [
            ("splitmuxsink-fragment-opened", 0u64),
            ("splitmuxsink-fragment-closed", 2_000_000_000u64),
        ] {
            bus.post(
                gst::message::Element::builder(
                    gst::Structure::builder(event)
                        .field("location", &location)
                        .field("running-time", stamp)
                        .build(),
                )
                .src(&capture.writer)
                .build(),
            )?;
        }
        // The second close already has a synced receipt despite the blocked
        // database. Both the poller's deadline and status remain usable.
        capture.eos = true;
        capture.drain_until = Some(Instant::now() + DRAIN_TIMEOUT);
        let slots = (0..35).map(|_| output.occupy_slot()).collect::<Vec<_>>();
        assert_eq!(capture.poll(&output, cam)?, State::Running);
        assert!(capture.waiting.as_ref().unwrap().closed.receipt.is_some());
        assert_eq!(output.pending(), 36);
        capture.drain_until = Some(Instant::now());
        assert_eq!(
            capture.poll(&output, cam)?,
            State::TimedOut { unfinished: true }
        );
        drop(slots);
        // Retry with room before a fresh drain deadline.
        capture.drain_until = Some(Instant::now() + DRAIN_TIMEOUT);
        assert_eq!(capture.poll(&output, cam)?, State::Running);
        assert!(capture.waiting.is_none());
        assert_eq!(output.pending(), 2);
        drop(capture);
        reader.execute_batch("ROLLBACK")?;
        assert_eq!(
            blocked.recv_timeout(Duration::from_secs(2))?,
            Finalized::Indexed
        );
        // A dropped camera cannot cancel the accepted job. The movie header
        // wins over the two-second estimate from splitmuxsink.
        output.finish()?;
        let length: f64 = reader.query_row(
            "SELECT end_time-start_time FROM recordings WHERE camera=?1",
            [&cam.id],
            |row| row.get(0),
        )?;
        assert!((length - 1.25).abs() < 0.001);
        Ok(())
    }

    #[test]
    fn continuous_close_never_indexes_a_replacement_under_the_active_name() -> Result<()> {
        gst::init()?;
        let temp = tempfile::tempdir()?;
        let cfg = Config::load(Path::new("cameras.example.toml"))?;
        let cam = &cfg.camera[0];
        let lease = session(&cfg, temp.path())?;
        let (output, db) = continuous(&lease)?;
        let writer = recording_branch("h264");
        let pipe = gst::parse::launch(&format!(
            "videotestsrc is-live=true ! video/x-raw,width=160,height=90,framerate=10/1 ! \
             x264enc tune=zerolatency speed-preset=ultrafast ! h264parse ! \
             queue name=ingress ! {writer}"
        ))?
        .downcast::<gst::Pipeline>()
        .unwrap();
        let mut capture = Capture::start(pipe, cam, lease.clone(), &motion::Rules::default())?;
        let deadline = Instant::now() + Duration::from_secs(8);
        while capture.fragments.is_empty() {
            assert_eq!(capture.poll(&output, cam)?, State::Running);
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(10));
        }
        let part = fs::read_dir(&lease.store.media)?
            .filter_map(Result::ok)
            .map(|e| e.path())
            .find(|p| p.extension().is_some_and(|ext| ext == "part"))
            .context("Missing active fragment")?;
        let saved = part.with_extension("original");
        fs::rename(&part, &saved)?;
        fs::write(&part, b"replacement")?;
        capture.drain();
        let result = loop {
            match capture.poll(&output, cam) {
                Ok(State::Running) => {
                    assert!(Instant::now() < deadline);
                    std::thread::sleep(Duration::from_millis(10));
                }
                other => break other,
            }
        };
        drop(capture);
        output.finish()?;
        assert_eq!(
            db.query_one("SELECT count(*) FROM recordings", [], |r| r
                .get::<_, usize>(0))?,
            0
        );
        assert!(result
            .unwrap_err()
            .to_string()
            .contains("Continuous fragment replaced"));
        assert_eq!(fs::read(&part)?, b"replacement");
        assert!(saved.metadata()?.len() > 0);
        assert!(!part.with_extension("mp4").exists());
        Ok(())
    }

    #[test]
    fn single_frame_uses_the_input_frame_period() -> Result<()> {
        gst::init()?;
        let temp = tempfile::tempdir()?;
        let cfg = Config::load(Path::new("cameras.example.toml"))?;
        record_single_frame(&cfg.camera[1], session(&cfg, temp.path())?)
    }

    fn record_single_frame(cam: &Camera, lease: Arc<Session>) -> Result<()> {
        let writer = recording_branch("h264");
        let pipe = gst::parse::launch(&format!(
            "videotestsrc num-buffers=1 ! video/x-raw,width=160,height=90,framerate=10/1 ! \
             x264enc tune=zerolatency speed-preset=ultrafast ! h264parse ! \
             queue name=ingress ! {writer}"
        ))?
        .downcast::<gst::Pipeline>()
        .unwrap();
        let (output, db) = continuous(&lease)?;
        let mut slot = Some(lease.clone());
        let mut capture = Capture::start(pipe, cam, lease, &motion::Rules::default())?;
        let deadline = Instant::now() + Duration::from_secs(8);
        while capture.poll(&output, cam)? == State::Running {
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(!capture.incomplete);
        let (start, duration): (f64, f64) = db.query_row(
            "SELECT start_time,end_time-start_time FROM recordings",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        assert!((start - capture.activity.first_wall.get().unwrap()).abs() < 0.001);
        assert!((duration - 0.1).abs() < 0.001);
        drop(capture);
        output.finish()?;
        while !Session::reap(&mut slot)? {
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(10));
        }
        Ok(())
    }

    #[test]
    fn reordered_rtp_frames_keep_their_duration_through_a_split_and_short_tail() -> Result<()> {
        gst::init()?;
        for (codec, encoder) in [
            ("h264", "x264enc threads=1 bframes=2 b-adapt=false"),
            (
                "h265",
                "x265enc option-string=pools=none:frame-threads=1:bframes=2:b-adapt=0:open-gop=0",
            ),
        ] {
            if gst::ElementFactory::find(&format!("{codec}timestamper")).is_none() {
                continue;
            }
            for fps in [1, 2, 5, 15] {
                reordered_clip(codec, encoder, fps)?;
            }
        }
        Ok(())
    }

    fn reordered_clip(codec: &str, encoder: &str, fps: u64) -> Result<()> {
        let temp = tempfile::tempdir()?;
        let writer = recording_branch(codec);
        let count = 10 + 10 * fps + 3;
        let pipe = gst::parse::launch(&format!(
            "videotestsrc num-buffers={count} pattern=ball ! \
             video/x-raw,width=160,height=90,framerate={fps}/1,format=I420 ! \
             {encoder} speed-preset=ultrafast key-int-max=10 ! {codec}parse name=parsed ! {writer}"
        ))?
        .downcast::<gst::Pipeline>()
        .unwrap();
        timing::attach(&pipe)?;
        pipe.by_name("writer")
            .unwrap()
            .set_property("location", temp.path().join("%d.mp4").to_str().unwrap());
        // Join mid-GOP with no decode timestamps, just as on RTP. The
        // keyframe gate should discard all of the first ten pictures.
        let parsed = pipe.by_name("parsed").unwrap();
        let first = AtomicBool::new(true);
        parsed
            .static_pad("src")
            .unwrap()
            .add_probe(gst::PadProbeType::BUFFER, move |_, info| {
                if first.swap(false, Ordering::Relaxed) {
                    return stream::DISCARD_PROBE_DATA;
                }
                info.buffer_mut()
                    .unwrap()
                    .make_mut()
                    .set_dts(gst::ClockTime::NONE);
                gst::PadProbeReturn::Ok
            })
            .unwrap();
        stream::wait_for_keyframe(&parsed)?;
        pipe.set_state(gst::State::Playing)?;
        let done = pipe.bus().unwrap().timed_pop_filtered(
            gst::ClockTime::from_seconds(8),
            &[gst::MessageType::Error, gst::MessageType::Eos],
        );
        pipe.set_state(gst::State::Null)?;
        assert!(done.is_some_and(|m| m.type_() == gst::MessageType::Eos));
        for (i, ms) in [(0, 10000), (1, 3000 / fps)] {
            let file = fs::File::open(temp.path().join(format!("{i}.mp4")))?;
            assert_eq!(
                mp4::duration(&file)?,
                Some(Duration::from_millis(ms)),
                "{codec} at {fps} fps, clip {i}"
            );
        }
        Ok(())
    }

    #[test]
    fn refused_mux_close_survives_drain_timeout_and_recovers_once() -> Result<()> {
        refused_mux_close(true)
    }

    #[test]
    fn refused_mux_close_rejoins_the_writer_after_capture_is_dropped() -> Result<()> {
        refused_mux_close(false)
    }

    fn refused_mux_close(restart: bool) -> Result<()> {
        gst::init()?;
        let temp = tempfile::tempdir()?;
        let cfg = Config::load(Path::new("cameras.example.toml"))?;
        let cam = &cfg.camera[1];
        let pipe = gst::parse::launch(
            "videotestsrc num-buffers=7 ! video/x-raw,width=160,height=90,framerate=5/1 ! \
             x264enc tune=zerolatency speed-preset=ultrafast ! h264parse ! \
             queue name=ingress ! splitmuxsink name=writer async-finalize=true muxer-factory=mp4mux"
        )?.downcast::<gst::Pipeline>().unwrap();
        let lease = session(&cfg, temp.path())?;
        let (output, db) = continuous(&lease)?;
        let mut source = Source::new(cam, None);
        let session = Session::new(&lease.store, &lease._lock);
        source.session = Some(session.clone());
        let mut capture = Capture::start(pipe, cam, session.clone(), &motion::Rules::default())?;
        let slots = (0..36).map(|_| output.occupy_slot()).collect::<Vec<_>>();
        let deadline = Instant::now() + Duration::from_secs(5);
        while capture.waiting.is_none() {
            assert_eq!(capture.poll(&output, cam)?, State::Running);
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(5));
        }
        capture.drain_until = Some(Instant::now());
        assert_eq!(
            capture.poll(&output, cam)?,
            State::TimedOut { unfinished: true }
        );
        source.deferred.extend(capture.defer_closes());
        drop(capture);
        // A real outstanding teardown reference must still block reopening.
        assert!(!source.reap(&output)?);
        drop(session);
        while !source.reap(&output)? {
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(source.session.is_none());
        assert_eq!(source.deferred.len(), 1);
        assert!(!source.drained());
        if !restart {
            // The old receipt does not prevent opening the replacement
            // pipeline, and its retries must continue with that feed active.
            let pipe = gst::parse::launch(
                "appsrc is-live=true ! queue name=ingress ! splitmuxsink name=writer async-finalize=true"
            )?.downcast::<gst::Pipeline>().unwrap();
            source.session = Some(lease.clone());
            source.feed = Some(Capture::start(
                pipe,
                cam,
                lease.clone(),
                &motion::Rules::default(),
            )?);
            assert!(source.reap(&output)?);
            assert!(source.session.is_some() && !source.deferred.is_empty());
        }
        drop(slots);
        if !restart {
            while !source.deferred.is_empty() {
                assert!(source.reap(&output)?);
                assert!(source.session.is_some() && Instant::now() < deadline);
                std::thread::sleep(Duration::from_millis(5));
            }
        }
        drop(source);
        output.finish()?;
        assert_eq!(
            db.query_one("SELECT COUNT(*) FROM recordings", [], |r| r
                .get::<_, usize>(0))?,
            usize::from(!restart)
        );
        drop(db);
        let db = lease.store.open_index()?;
        continuous::recover(&db, &lease.store)?;
        continuous::recover(&db, &lease.store)?;
        let (path, duration): (String, f64) = db.query_one(
            "SELECT path,end_time-start_time FROM recordings WHERE camera=?1",
            [&cam.id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        assert!((duration - 1.4).abs() < 0.001);
        assert_eq!(
            mp4::duration(&fs::File::open(path)?)?,
            Some(Duration::from_millis(1400))
        );
        Ok(())
    }

    #[test]
    fn last_fragment_includes_the_entire_last_frame() -> Result<()> {
        gst::init()?;
        let temp = tempfile::tempdir()?;
        let mut cfg = Config::load(Path::new("cameras.example.toml"))?;
        // The raw ID plus a current timestamp would exceed NAME_MAX.
        cfg.camera[1].id = "x".repeat(212);
        let cam = &cfg.camera[1];
        let pipe = gst::parse::launch(
            "videotestsrc num-buffers=7 ! video/x-raw,width=160,height=90,framerate=5/1 ! \
             x264enc tune=zerolatency speed-preset=ultrafast ! h264parse ! \
             queue name=ingress ! splitmuxsink name=writer async-finalize=true muxer-factory=mp4mux"
        )?.downcast::<gst::Pipeline>().unwrap();
        let lease = session(&cfg, temp.path())?;
        let (output, db) = continuous(&lease)?;
        let mut capture = Capture::start(pipe, cam, lease, &motion::Rules::default())?;
        let deadline = Instant::now() + Duration::from_secs(8);
        while capture.poll(&output, cam)? == State::Running {
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(20));
        }
        let (path, duration): (String, f64) = db.query_row(
            "SELECT path,end_time-start_time FROM recordings WHERE camera=?1",
            [&cam.id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        assert_eq!(
            mp4::duration(&fs::File::open(path)?)?,
            Some(Duration::from_millis(1400))
        );
        assert!((duration - 1.4).abs() < 0.001);
        output.finish()
    }

    #[test]
    fn transport_write_error_finishes_the_open_fragment() -> Result<()> {
        interrupted_capture(Some(gst::ResourceError::Write))
    }

    #[test]
    fn reauthentication_failure_preserves_the_open_fragment_and_disables_retry() -> Result<()> {
        interrupted_capture(Some(gst::ResourceError::NotAuthorized))
    }

    #[test]
    fn no_keyframe_turnover_drains_the_open_gop_without_a_transport_error() -> Result<()> {
        interrupted_capture(None)
    }

    fn interrupted_capture(reason: Option<gst::ResourceError>) -> Result<()> {
        gst::init()?;
        let temp = tempfile::tempdir()?;
        let cfg = Config::load(Path::new("cameras.example.toml"))?;
        let cam = &cfg.camera[1];
        // Keyframes every two minutes. The first fragment stays open until EOS.
        let pipe = gst::parse::launch(
            "videotestsrc name=source is-live=true ! video/x-raw,width=160,height=90,framerate=10/1 ! \
             x264enc tune=zerolatency speed-preset=ultrafast key-int-max=1200 option-string=scenecut=0 ! h264parse ! \
             queue name=ingress ! splitmuxsink name=writer async-finalize=true muxer-factory=mp4mux max-size-time=10000000000"
        )?.downcast::<gst::Pipeline>().unwrap();
        let lease = session(&cfg, temp.path())?;
        let (output, db) = continuous(&lease)?;
        let mut capture = Capture::start(pipe, cam, lease, &motion::Rules::default())?;
        let deadline = Instant::now() + Duration::from_secs(8);
        while capture.activity.last() < Duration::from_millis(600) || capture.fragments.is_empty() {
            assert!(Instant::now() < deadline, "Missing video input");
            assert!(matches!(capture.poll(&output, cam)?, State::Running));
            std::thread::sleep(Duration::from_millis(30));
        }
        assert!(!capture.stalled());
        let src = capture.pipeline.by_name("source").unwrap();
        let bus = capture.pipeline.bus().unwrap();
        if let Some(error) = reason {
            bus.post(
                gst::message::Error::builder(error, "Connection dropped")
                    .src(&src)
                    .build(),
            )?;
        } else {
            // Advance only the mux clock. Parser buffers continue to arrive.
            capture.mux.progress = Some(Instant::now() - MUX_TIMEOUT);
        }
        while matches!(capture.poll(&output, cam)?, State::Running) {
            assert!(Instant::now() < deadline, "Pipeline did not drain");
            std::thread::sleep(Duration::from_millis(30));
        }
        let (path, size): (String, u64) =
            db.query_row("SELECT path,bytes FROM recordings", [], |r| {
                Ok((r.get(0)?, r.get(1)?))
            })?;
        assert!(size > 0 && path.ends_with(".mp4"));
        assert_eq!(fs::metadata(path)?.len(), size);
        assert!(capture.fragments.is_empty());
        assert_eq!(
            capture.denied,
            reason == Some(gst::ResourceError::NotAuthorized)
        );
        assert_eq!(capture.mux.timed_out, reason.is_none());
        assert!(!capture.mux.turned_over);
        bus.post(
            gst::message::Error::builder(gst::ResourceError::Write, "Storage failed")
                .src(&capture.writer)
                .build(),
        )?;
        assert!(capture.poll(&output, cam).is_err());
        output.finish()
    }
}
