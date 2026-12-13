//! Headless video recorder. The desktop client can exit independently.
use anyhow::{bail, ensure, Context, Result};
use gst::prelude::*;
use kestrel_wall::{
    activity::{Address, CameraStatus, Snapshot, State as CameraState},
    model::{Camera, Config},
    stream,
    zones::{self, Settings},
};
use nix::sys::stat::{umask, Mode};
#[path = "kestrel-record/duration.rs"]
mod duration;
#[path = "kestrel-record/events.rs"]
mod events;
#[path = "kestrel-record/motion.rs"]
mod motion;
#[path = "kestrel-record/publish.rs"]
mod publish;
use publish::Output;
#[path = "kestrel-record/store.rs"]
mod store;
use std::{
    collections::HashMap,
    fs,
    path::PathBuf,
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        Arc,
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use store::Store;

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
    fn closed(&mut self, now: Instant) {
        self.progress = Some(now);
        self.turned_over = true;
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

impl Fragment {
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

struct Capture {
    session: Arc<Session>,
    pipeline: gst::Pipeline,
    index_root: PathBuf,
    motion: Option<motion::Motion>,
    start: Option<f64>,
    fragments: HashMap<PathBuf, Fragment>,
    mux: MuxWatch,
    writer: gst::Element,
    ingress: gst::Element,
    origin: Instant,
    last_buffer_ms: Arc<AtomicU64>,
    frame_duration_ns: Arc<AtomicU64>,
    incomplete: bool,
    drain_until: Option<Instant>,
    eos: bool,
    denied: bool,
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

    fn lost_finalization(self, shutting_down: bool) -> bool {
        match self {
            Self::TimedOut { unfinished } => unfinished || shutting_down,
            _ => false,
        }
    }
}
impl Capture {
    fn connect(
        cfg: &Config,
        cam: &Camera,
        session: Arc<Session>,
        settings: &Settings,
    ) -> Result<Self> {
        let source = stream::input(cam, true);
        let parse = match cam.codec.as_str() {
            "h264" => "h264parse",
            "h265" => "h265parse",
            _ => bail!("Unknown codec"),
        };
        let analyze = if cfg.motion_only {
            motion::branch(&cam.codec)
        } else {
            String::new()
        };
        let desc = format!(
            "{source} ! {parse} name=parsed ! queue name=ingress ! {analyze}queue ! splitmuxsink name=writer \
             async-finalize=true muxer-factory=mp4mux max-size-time={}",
            SEGMENT_SECS * 1_000_000_000
        );
        let pipe = gst::parse_launch(&desc)?
            .downcast::<gst::Pipeline>()
            .ok()
            .context("Missing pipeline")?;
        stream::configure(
            &pipe.by_name("source").context("Missing RTSP source")?,
            cfg,
            cam,
        );
        stream::wait_for_keyframe(&pipe.by_name("parsed").context("Missing parser")?)?;
        Self::start(pipe, cam, session, settings)
    }
    fn start(
        pipe: gst::Pipeline,
        cam: &Camera,
        session: Arc<Session>,
        settings: &Settings,
    ) -> Result<Self> {
        // Resolve the durable name once. A lazy unmount can make the name
        // unreachable while the open directory is still draining fragments.
        let directory = &session.store.media;
        let index_root = directory.canonicalize()?;
        let stem = format!(
            "{}-{}",
            cam.id,
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .context("Clock outside range")?
                .as_nanos()
        );
        let writer = pipe.by_name("writer").context("Missing splitmuxsink")?;
        let motion = if let Some(sink) = pipe.by_name("detector") {
            Some(motion::Motion::attach(&sink, &writer, stem, settings)?)
        } else {
            let prefix = directory.to_str().context("Store path must use UTF-8")?;
            ensure!(!prefix.contains('%'), "Unsupported store path");
            writer.set_property("location", format!("{prefix}/{stem}-%08d.part"));
            None
        };
        let ingress = pipe.by_name("ingress").context("Missing queue")?;
        let origin = Instant::now();
        let last_buffer_ms = Arc::new(AtomicU64::new(0));
        let activity = last_buffer_ms.clone();
        let frame_duration_ns = Arc::new(AtomicU64::new(0));
        let duration = frame_duration_ns.clone();
        ingress
            .static_pad("sink")
            .context("Missing queue input")?
            .add_probe(gst::PadProbeType::BUFFER, move |_, info| {
                // Zero is reserved for a pipeline still waiting for its first frame.
                activity.store(
                    (origin.elapsed().as_millis() as u64).max(1),
                    Ordering::Relaxed,
                );
                if let Some(d) = info.buffer().and_then(|b| b.duration()) {
                    duration.store(d.nseconds(), Ordering::Relaxed);
                }
                gst::PadProbeReturn::Ok
            })
            .context("Cannot monitor incoming video")?;
        let stream = Self {
            session,
            pipeline: pipe,
            index_root,
            motion,
            start: None,
            fragments: HashMap::new(),
            mux: MuxWatch::default(),
            writer,
            ingress,
            origin,
            last_buffer_ms,
            frame_duration_ns,
            incomplete: false,
            drain_until: None,
            eos: false,
            denied: false,
        };
        stream::play(&stream.pipeline)?;
        Ok(stream)
    }
    fn drain(&mut self) {
        if self.drain_until.is_some() {
            return;
        }
        self.drain_until = Some(Instant::now() + DRAIN_TIMEOUT);
        // Send EOS downstream of the failed RTSP source. Neither a stalled input
        // nor another camera's muxer should block this thread.
        let session = self.session.clone();
        self.ingress.call_async(move |queue| {
            queue.send_event(gst::event::Eos::new());
            drop(session);
        });
    }
    fn stalled(&self) -> bool {
        let last = Duration::from_millis(self.last_buffer_ms.load(Ordering::Relaxed));
        self.origin.elapsed().saturating_sub(last) >= STALL_TIMEOUT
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
    fn poll(&mut self, output: &Output, cam: &Camera) -> Result<State> {
        let bus = self.pipeline.bus().context("Missing message bus")?;
        while let Some(m) = bus.pop() {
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
                    let stamp = s
                        .get::<u64>("running-time")
                        .ok()
                        .filter(|&ns| ns != u64::MAX)
                        .map(Duration::from_nanos);
                    if opened {
                        let timing = stamp.map(|start| {
                            let seconds = start.as_secs_f64();
                            let base = *self.start.get_or_insert_with(|| now() - seconds);
                            (start, base + seconds)
                        });
                        if timing.is_none() {
                            self.invalid_timing(cam);
                        }
                        self.fragments.insert(
                            path,
                            Fragment {
                                timing,
                                opened: Instant::now(),
                            },
                        );
                    } else {
                        let fragment = self
                            .fragments
                            .remove(&path)
                            .context("Unexpected fragment closure")?;
                        let movie = duration::read_duration(&path)
                            .context("Cannot read a closed recording fragment. Check storage.")?;
                        let Some((start, wall, length)) = fragment.span(
                            stamp,
                            movie,
                            self.frame_duration_ns.load(Ordering::Relaxed),
                        ) else {
                            if let Some(motion) = &self.motion {
                                motion.discard_untimed(&path)?;
                            }
                            self.invalid_timing(cam);
                            continue;
                        };
                        // Forced EOS can close a stalled GOP. It does not
                        // demonstrate that the camera can split unaided.
                        if self.drain_until.is_none() {
                            self.mux.closed(Instant::now());
                        }
                        if let Some(motion) = &mut self.motion {
                            // Several close messages can arrive together after
                            // a stall. Process older candidates before admission.
                            motion.flush(output.motion()?, cam, false)?;
                            motion.push(
                                start,
                                length,
                                motion::Segment {
                                    path,
                                    start: wall,
                                    end: wall + length.as_secs_f64(),
                                },
                            )?;
                            continue;
                        }
                        let final_path = path.with_extension("mp4");
                        ensure!(!final_path.exists(), "File already exists");
                        fs::rename(&path, &final_path)?;
                        let indexed = self
                            .index_root
                            .join(final_path.file_name().context("Missing file name")?);
                        output.index_recording(
                            &cam.id,
                            indexed.to_str().context("Invalid recording path")?,
                            wall,
                            wall + length.as_secs_f64(),
                            fs::metadata(&final_path)?.len(),
                        )?;
                    }
                }
                _ => {}
            }
        }
        if let Some(m) = &mut self.motion {
            m.flush(output.motion()?, cam, self.eos)?;
            if self.drain_until.is_none() && !m.healthy(self.origin) {
                eprintln!("{}: no motion analysis frames, reconnecting", cam.id);
                self.drain();
            }
        }
        if self.drain_until.is_none()
            && self.mux.stalled(
                Instant::now(),
                self.last_buffer_ms.load(Ordering::Relaxed) != 0,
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
            self.eos,
            !self.fragments.is_empty() || self.motion.as_ref().is_some_and(motion::Motion::pending),
            self.drain_until
                .is_some_and(|until| Instant::now() >= until),
        ))
    }
}

struct Source {
    cam: Camera,
    zone_path: PathBuf,
    feed: Option<Capture>,
    session: Option<Arc<Session>>,
    retry: Instant,
    mux_retry: Duration,
    denied: bool,
    settings: Settings,
    invalid_settings: bool,
    last_motion: Option<u64>,
}

impl Source {
    fn status(&mut self) -> CameraStatus {
        let state = match &self.feed {
            _ if self.denied => CameraState::Denied,
            None if self.session.is_some() && Instant::now() >= self.retry => CameraState::Stalled,
            None => CameraState::Retry,
            Some(f) if f.drain_until.is_some() => CameraState::Retry,
            Some(f) => {
                let last = Duration::from_millis(f.last_buffer_ms.load(Ordering::Relaxed));
                if f.origin.elapsed().saturating_sub(last) > Duration::from_secs(5) {
                    CameraState::Stalled
                } else if let Some(m) = &f.motion {
                    m.status().0
                } else if last.is_zero() {
                    CameraState::Connecting
                } else {
                    CameraState::Recording
                }
            }
        };
        CameraStatus {
            state,
            last_motion: self.last_motion,
            invalid_zones: self.invalid_settings,
        }
    }

    fn reload(&mut self) {
        match zones::load(&self.zone_path) {
            Ok(settings) => {
                if let Some(m) = self.feed.as_ref().and_then(|f| f.motion.as_ref()) {
                    m.configure(&settings);
                }
                self.settings = settings;
                self.invalid_settings = false;
            }
            Err(_) => {
                if !self.invalid_settings {
                    eprintln!(
                        "{}: invalid motion zones, keeping previous settings",
                        self.cam.id
                    );
                }
                self.invalid_settings = true;
            }
        }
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
        let free = fs2::available_space(&store.media)?;
        ensure!(
            free >= RESERVE,
            "Recording disk is below the free-space reserve"
        );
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
    let store = Arc::new(Store::open(&cfg, false)?);
    // Capture and publication can finish independently. The last writer
    // out of the store releases both the directory and legacy file locks.
    let lock = Arc::new(store.lock()?);
    store.verify(&cfg)?;
    let db = store.open_index()?;
    gst::init()?;
    db.execute_batch("CREATE TABLE IF NOT EXISTS recordings(camera TEXT NOT NULL,path TEXT PRIMARY KEY,start_time REAL NOT NULL,end_time REAL NOT NULL,bytes INTEGER NOT NULL);
 CREATE INDEX IF NOT EXISTS camera_time ON recordings(camera,start_time);
 CREATE VIEW IF NOT EXISTS event AS SELECT camera,'footage' AS label,MIN(start_time) AS start_time,MAX(end_time) AS end_time FROM recordings GROUP BY camera,CAST(start_time/300 AS INTEGER);")?;
    let limit = events::prepare(&db, &cfg, &store, limit)?;
    let mut sources = cfg
        .camera
        .iter()
        .map(|c| Source {
            cam: c.clone(),
            zone_path: zones::camera_path(&path, c),
            feed: None,
            session: None,
            retry: Instant::now(),
            mux_retry: RETRY,
            denied: false,
            settings: Settings::default(),
            invalid_settings: false,
            last_motion: None,
        })
        .collect::<Vec<_>>();
    let stop = Arc::new(AtomicBool::new(false));
    let sig = stop.clone();
    ctrlc::set_handler(move || sig.store(true, Ordering::Relaxed))?;
    let output = Output::new(db, &cfg, store.clone(), lock.clone(), limit, stop.clone())?;
    // A status channel failure never interferes with recording.
    let address = Address::new(&path, &cfg).ok();
    let status = address.as_ref().and_then(|a| a.listen().ok());
    let probes = if cfg.motion_only {
        (0..sources.len())
            .map(|i| {
                address
                    .as_ref()
                    .and_then(|a| a.probe(i).and_then(|p| p.listen()).ok())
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
            if let Err(error) = output.refresh(&cfg, &store, limit) {
                reason = Some(error);
                stop.store(true, Ordering::Relaxed);
            }
            check = Instant::now() + Duration::from_secs(3);
        }
        if stop.load(Ordering::Relaxed) && exit.is_none() {
            exit = Some(Instant::now() + Duration::from_secs(8));
            for s in &mut sources {
                if let Some(f) = &mut s.feed {
                    f.drain();
                }
            }
        }
        for s in &mut sources {
            if s.feed.is_none() {
                match Session::reap(&mut s.session) {
                    Ok(true) => {}
                    Ok(false) => continue,
                    Err(error) => {
                        reason.get_or_insert_with(|| {
                            error.context(format!("{}: teardown failed", s.cam.id))
                        });
                        stop.store(true, Ordering::Relaxed);
                        continue;
                    }
                }
            }
            if s.denied {
                continue;
            }
            let connecting =
                s.feed.is_none() && !stop.load(Ordering::Relaxed) && Instant::now() >= s.retry;
            if cfg.motion_only && (refresh || connecting) {
                s.reload();
            }
            if connecting {
                let session = Session::new(&store, &lock);
                s.session = Some(session.clone());
                match Capture::connect(&cfg, &s.cam, session, &s.settings) {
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
            if let Some(m) = &f.motion {
                s.last_motion = m.status().1.or(s.last_motion);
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
            if state.lost_finalization(stop.load(Ordering::Relaxed)) {
                eprintln!("{}: video finalization timed out", s.cam.id);
                reason.get_or_insert_with(|| {
                    anyhow::anyhow!(
                        "Video finalization timed out. Check the store for unfinished segments."
                    )
                });
            }
            match state {
                State::Running => {}
                State::Closed | State::TimedOut { .. } if f.denied => {
                    eprintln!("{}: authentication refused. Stopping this input.", s.cam.id);
                    s.denied = true;
                    s.feed = None;
                }
                State::Closed | State::TimedOut { .. } => {
                    let delay = f.mux.retry_delay(&mut s.mux_retry);
                    s.feed = None;
                    s.retry = Instant::now() + delay;
                    if exit.is_none() {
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
                let _ = probe.publish(|| {
                    let feed = s.feed.as_ref()?;
                    if feed.drain_until.is_some() {
                        return None;
                    }
                    feed.motion.as_ref()?.sample()
                });
            }
        }
        if let Some(server) = &status {
            let cameras = sources.iter_mut().map(Source::status).collect();
            let _ = server.publish(&Snapshot {
                cameras,
                pending: output.pending(),
                storage: output.storage(),
            });
        }
        if sources.iter().all(|s| s.denied) {
            reason.get_or_insert_with(|| {
                anyhow::anyhow!("No camera accepted the configured credentials")
            });
            stop.store(true, Ordering::Relaxed);
            exit.get_or_insert_with(|| Instant::now() + Duration::from_secs(8));
        }
        if exit.is_some() && sources.iter().all(|s| s.session.is_none()) {
            break;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    if sources.iter().any(|s| s.session.is_some()) {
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
    use std::path::Path;

    fn session(cfg: &Config, root: &Path) -> Result<Arc<Session>> {
        let mut cfg = cfg.clone();
        cfg.store = Some(root.join("store"));
        let store = Arc::new(Store::open(&cfg, false)?);
        Ok(Session::new(&store, &Arc::new(store.lock()?)))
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
            quiet.closed(now);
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
        recovered.closed(now);
        assert!(recovered.stalled(now + MUX_TIMEOUT, true, None));
        assert_eq!(recovered.retry_delay(&mut delay), RETRY);
        assert_eq!(MuxWatch::default().retry_delay(&mut delay), RETRY);
        assert_eq!(delay, RETRY);
    }

    #[test]
    fn invalid_timing_backs_off_and_metadata_errors_remain_distinct() -> Result<()> {
        let mut delay = RETRY;
        for expected in [10, 20, 40, 60, 60] {
            let watch = MuxWatch {
                invalid_timing: true,
                ..MuxWatch::default()
            };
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
        assert!(duration::read_duration(&path).is_err());
        fs::write(&path, [0, 0, 0, 1, 0, 0, 0, 0])?;
        assert_eq!(duration::read_duration(&path)?, None);
        Ok(())
    }

    #[test]
    fn timeout_is_not_a_clean_shutdown() {
        for eos in [false, true] {
            let timeout = State::drain_status(eos, true, true);
            assert!(timeout.lost_finalization(true));
            assert!(timeout.lost_finalization(false));
            assert_eq!(State::drain_status(eos, true, false), State::Running);
        }
        let no_ack = State::drain_status(false, false, true);
        assert!(no_ack.lost_finalization(true));
        assert!(!no_ack.lost_finalization(false));
        assert_eq!(State::drain_status(true, false, true), State::Closed);
        assert!(!State::Closed.lost_finalization(true));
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
        let pipe = gst::parse_launch(
            "videotestsrc is-live=true ! video/x-raw,width=160,height=90,framerate=5/1 ! \
             queue name=ingress ! filesink name=writer sync=false async=false",
        )?
        .downcast::<gst::Pipeline>()
        .unwrap();
        let weak = pipe.downgrade();
        let (blocked, entered) = mpsc::channel();
        let (release, wait) = mpsc::channel();
        let wait = Mutex::new(wait);
        pipe.by_name("writer")
            .unwrap()
            .static_pad("sink")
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
        let mut capture = Capture::start(pipe, &cfg.camera[0], lease, &Settings::default())?;
        entered.recv_timeout(Duration::from_secs(3))?;
        let output = Output::Direct(Connection::open_in_memory()?, Default::default());
        capture.mux.progress = Some(Instant::now() - MUX_TIMEOUT);
        assert_eq!(capture.poll(&output, &cfg.camera[0])?, State::Running);
        assert!(capture.mux.timed_out);
        capture.drain_until = Some(Instant::now());
        assert!(matches!(
            capture.poll(&output, &cfg.camera[0])?,
            State::TimedOut { .. }
        ));
        drop(capture);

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
    fn single_frame_uses_the_input_frame_period() -> Result<()> {
        gst::init()?;
        let temp = tempfile::tempdir()?;
        let cfg = Config::load(Path::new("cameras.example.toml"))?;
        record_single_frame(&cfg.camera[1], session(&cfg, temp.path())?)
    }

    fn record_single_frame(cam: &Camera, lease: Arc<Session>) -> Result<()> {
        let db = Connection::open_in_memory()?;
        db.execute_batch("CREATE TABLE recordings(camera,path,start_time,end_time,bytes);")?;
        let pipe = gst::parse_launch(
            "videotestsrc num-buffers=1 ! video/x-raw,width=160,height=90,framerate=10/1 ! \
             x264enc tune=zerolatency speed-preset=ultrafast ! h264parse ! \
             queue name=ingress ! splitmuxsink name=writer async-finalize=true muxer-factory=mp4mux"
        )?.downcast::<gst::Pipeline>().unwrap();
        let output = Output::Direct(db, Default::default());
        let db = output.direct()?;
        let mut slot = Some(lease.clone());
        let mut capture = Capture::start(pipe, cam, lease, &Settings::default())?;
        let deadline = Instant::now() + Duration::from_secs(8);
        while capture.poll(&output, cam)? == State::Running {
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(!capture.incomplete);
        let duration: f64 =
            db.query_row("SELECT end_time-start_time FROM recordings", [], |r| {
                r.get(0)
            })?;
        assert!((duration - 0.1).abs() < 0.001);
        drop(capture);
        while !Session::reap(&mut slot)? {
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(10));
        }
        Ok(())
    }

    #[test]
    fn last_fragment_includes_the_entire_last_frame() -> Result<()> {
        gst::init()?;
        let temp = tempfile::tempdir()?;
        let cfg = Config::load(Path::new("cameras.example.toml"))?;
        let cam = &cfg.camera[1];
        let db = Connection::open_in_memory()?;
        db.execute_batch("CREATE TABLE recordings(camera,path,start_time,end_time,bytes);")?;
        let pipe = gst::parse_launch(
            "videotestsrc num-buffers=7 ! video/x-raw,width=160,height=90,framerate=5/1 ! \
             x264enc tune=zerolatency speed-preset=ultrafast ! h264parse ! \
             queue name=ingress ! splitmuxsink name=writer async-finalize=true muxer-factory=mp4mux"
        )?.downcast::<gst::Pipeline>().unwrap();
        let output = Output::Direct(db, Default::default());
        let db = output.direct()?;
        let mut capture =
            Capture::start(pipe, cam, session(&cfg, temp.path())?, &Settings::default())?;
        let deadline = Instant::now() + Duration::from_secs(8);
        while capture.poll(&output, cam)? == State::Running {
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(20));
        }
        let (path, duration): (String, f64) =
            db.query_row("SELECT path,end_time-start_time FROM recordings", [], |r| {
                Ok((r.get(0)?, r.get(1)?))
            })?;
        assert_eq!(duration::movie_seconds(Path::new(&path)), Some(1.4));
        assert!((duration - 1.4).abs() < 0.001);
        Ok(())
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
        let db = Connection::open_in_memory()?;
        db.execute_batch("CREATE TABLE recordings(camera,path,start_time,end_time,bytes);")?;
        // Keyframes every two minutes. The first fragment stays open until EOS.
        let pipe = gst::parse_launch(
            "videotestsrc name=source is-live=true ! video/x-raw,width=160,height=90,framerate=10/1 ! \
             x264enc tune=zerolatency speed-preset=ultrafast key-int-max=1200 option-string=scenecut=0 ! h264parse ! \
             queue name=ingress ! splitmuxsink name=writer async-finalize=true muxer-factory=mp4mux max-size-time=10000000000"
        )?.downcast::<gst::Pipeline>().unwrap();
        let output = Output::Direct(db, Default::default());
        let db = output.direct()?;
        let mut capture =
            Capture::start(pipe, cam, session(&cfg, temp.path())?, &Settings::default())?;
        let deadline = Instant::now() + Duration::from_secs(8);
        while capture.last_buffer_ms.load(Ordering::Relaxed) < 600 || capture.fragments.is_empty() {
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
        Ok(())
    }
}
