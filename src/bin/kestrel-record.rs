//! Headless video recorder. The desktop client can exit independently.
use anyhow::{bail, ensure, Context, Result};
use gst::prelude::*;
use kestrel_wall::{
    model::{Camera, Config},
    stream,
};
use nix::sys::stat::{umask, Mode};
use nix::unistd::Uid;
use rusqlite::Connection;
use std::os::unix::fs::{DirBuilderExt, MetadataExt};
use std::{
    collections::HashMap,
    fs,
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        Arc,
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

fn capture_stamp(time: SystemTime) -> Result<i128> {
    let (sign, elapsed) = match time.duration_since(UNIX_EPOCH) {
        Ok(duration) => (1, duration),
        Err(before) => (-1, before.duration()),
    };
    Ok(sign * i128::try_from(elapsed.as_nanos())?)
}

const GIB: u64 = 1 << 30;
const RESERVE: u64 = 10 * GIB;
const SEGMENT_SECS: u64 = 10;
const DRAIN_TIMEOUT: Duration = Duration::from_secs(6);
const STALL_TIMEOUT: Duration = Duration::from_secs(90);
fn now() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs_f64()
}

struct Capture {
    pipeline: gst::Pipeline,
    start: Option<f64>,
    fragments: HashMap<PathBuf, (f64, f64)>,
    writer: gst::Element,
    ingress: gst::Element,
    origin: Instant,
    last_buffer_ms: Arc<AtomicU64>,
    frame_duration_ns: Arc<AtomicU64>,
    incomplete: bool,
    drain_until: Option<Instant>,
    eos: bool,
}
impl Drop for Capture {
    fn drop(&mut self) {
        let _ = self.pipeline.set_state(gst::State::Null);
    }
}
#[derive(Clone, Copy, Debug, PartialEq)]
enum State {
    Running,
    Closed,
    TimedOut { unfinished: bool },
    Denied,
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
    fn connect(cfg: &Config, cam: &Camera, directory: &Path) -> Result<Self> {
        let source = stream::input(cam, true);
        let parse = match cam.codec.as_str() {
            "h264" => "h264parse",
            "h265" => "h265parse",
            _ => bail!("Unknown codec"),
        };
        let desc = format!(
            "{source} ! {parse} ! queue name=ingress ! splitmuxsink name=writer \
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
        Self::start(pipe, cam, directory)
    }
    fn start(pipe: gst::Pipeline, cam: &Camera, directory: &Path) -> Result<Self> {
        let prefix = directory.to_str().context("Store path must use UTF-8")?;
        ensure!(!prefix.contains('%'), "Unsupported store path");
        let pattern = format!(
            "{prefix}/{}-{}-%08d.part",
            cam.id,
            capture_stamp(SystemTime::now())?
        );
        let writer = pipe.by_name("writer").context("Missing splitmuxsink")?;
        writer.set_property("location", pattern);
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
                activity.store(origin.elapsed().as_millis() as u64, Ordering::Relaxed);
                if let Some(d) = info.buffer().and_then(|b| b.duration()) {
                    duration.store(d.nseconds(), Ordering::Relaxed);
                }
                gst::PadProbeReturn::Ok
            })
            .context("Cannot monitor incoming video")?;
        let stream = Self {
            pipeline: pipe,
            start: None,
            fragments: HashMap::new(),
            writer,
            ingress,
            origin,
            last_buffer_ms,
            frame_duration_ns,
            incomplete: false,
            drain_until: None,
            eos: false,
        };
        stream.pipeline.set_state(gst::State::Playing)?;
        Ok(stream)
    }
    fn drain(&mut self) {
        if self.drain_until.is_some() {
            return;
        }
        self.drain_until = Some(Instant::now() + DRAIN_TIMEOUT);
        // Send EOS downstream of the failed RTSP source. Neither a stalled input
        // nor another camera's muxer should block this thread.
        self.ingress.call_async(|queue| {
            queue.send_event(gst::event::Eos::new());
        });
    }
    fn stalled(&self) -> bool {
        let last = Duration::from_millis(self.last_buffer_ms.load(Ordering::Relaxed));
        self.origin.elapsed().saturating_sub(last) >= STALL_TIMEOUT
    }
    fn poll(&mut self, db: &Connection, cam: &Camera) -> Result<State> {
        let bus = self.pipeline.bus().context("Missing message bus")?;
        while let Some(m) = bus.pop() {
            match m.view() {
                gst::MessageView::Error(e) => {
                    if e.error().matches(gst::ResourceError::NotAuthorized) {
                        return Ok(State::Denied);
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
                    let stamp = s.get::<u64>("running-time")? as f64 / 1e9;
                    let base = *self.start.get_or_insert_with(|| now() - stamp);
                    if opened {
                        self.fragments.insert(path, (stamp, base + stamp));
                    } else {
                        let &(start, wall) = self
                            .fragments
                            .get(&path)
                            .context("Unexpected fragment closure")?;
                        // With one frame the first and last timestamps coincide.
                        // Fall back to the frame period reported by this input.
                        let length = if stamp == start {
                            self.frame_duration_ns.load(Ordering::Relaxed) as f64 / 1e9
                        } else {
                            stamp - start
                        };
                        if !(length > 0. && length < 3600.) {
                            eprintln!("{}: invalid timing. Preserving unfinished segment.", cam.id);
                            self.incomplete = true;
                            self.fragments.remove(&path);
                            continue;
                        }
                        let final_path = path.with_extension("mp4");
                        ensure!(!final_path.exists(), "File already exists");
                        fs::rename(&path, &final_path)?;
                        db.execute(
                            "INSERT INTO recordings(camera,path,start_time,end_time,bytes)
                                 VALUES (?1,?2,?3,?4,?5)",
                            (
                                &cam.id,
                                final_path.to_str().context("Invalid recording path")?,
                                wall,
                                wall + length,
                                fs::metadata(&final_path)?.len(),
                            ),
                        )?;
                        self.fragments.remove(&path);
                    }
                }
                _ => {}
            }
        }
        if !self.eos && self.stalled() {
            self.drain();
        }
        Ok(State::drain_status(
            self.eos,
            !self.fragments.is_empty(),
            self.drain_until
                .is_some_and(|until| Instant::now() >= until),
        ))
    }
}

struct Source {
    cam: Camera,
    feed: Option<Capture>,
    retry: Instant,
    denied: bool,
}
fn prepare_store(root: &Path) -> Result<PathBuf> {
    ensure!(root.is_absolute(), "Use an absolute store path");
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(root)?;
    let root = root.canonicalize()?;
    let info = root.metadata()?;
    ensure!(
        info.uid() == Uid::effective().as_raw() && info.mode() & 0o077 == 0,
        "Use a dedicated store owned by the recorder user with mode 700"
    );
    Ok(root)
}

fn check_storage(db: &Connection, root: &Path, limit: u64) -> Result<()> {
    let used: u64 = db.query_row("SELECT COALESCE(SUM(bytes),0) FROM recordings", [], |r| {
        r.get(0)
    })?;
    ensure!(
        used < limit && fs2::available_space(root)? >= RESERVE,
        "Recording limit or free-space reserve reached. No files were deleted."
    );
    Ok(())
}

fn main() -> Result<()> {
    // Set before initializing GStreamer or creating any threads and files.
    umask(Mode::S_IRWXG | Mode::S_IRWXO);
    let Some(options) = kestrel_wall::options::Program::Recorder.options()? else {
        return Ok(());
    };
    let path = options.path;
    let cfg = Config::load(&path)?;
    ensure!(
        !cfg.motion_only && cfg.store_uuid.is_none() && cfg.store_identity.is_none(),
        "Motion capture and volume-bound stores require the updated recorder"
    );
    cfg.check_transport()?;
    let limit_gib: u64 = std::env::var("KESTREL_LIMIT_GIB")
        .unwrap_or_else(|_| "30".into())
        .parse()?;
    let limit = limit_gib.checked_mul(GIB).context("Invalid limit")?;
    ensure!(limit > 0, "Use a positive limit");
    gst::init()?;
    let root = cfg
        .store
        .as_ref()
        .context("Set store to a dedicated output directory before recording")?;
    let root = prepare_store(root)?;
    let lock = fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .open(root.join("recorder.lock"))?;
    lock.try_lock()
        .context("A recorder is already active in this directory")?;
    let db = Connection::open(root.join("index.db"))?;
    db.execute_batch("PRAGMA journal_mode=WAL;
 CREATE TABLE IF NOT EXISTS recordings(camera TEXT NOT NULL,path TEXT PRIMARY KEY,start_time REAL NOT NULL,end_time REAL NOT NULL,bytes INTEGER NOT NULL);
 CREATE INDEX IF NOT EXISTS camera_time ON recordings(camera,start_time);
 CREATE VIEW IF NOT EXISTS event AS SELECT camera,'footage' AS label,MIN(start_time) AS start_time,MAX(end_time) AS end_time FROM recordings GROUP BY camera,CAST(start_time/300 AS INTEGER);")?;
    let mut sources = cfg
        .camera
        .iter()
        .map(|c| Source {
            cam: c.clone(),
            feed: None,
            retry: Instant::now(),
            denied: false,
        })
        .collect::<Vec<_>>();
    let stop = Arc::new(AtomicBool::new(false));
    let sig = stop.clone();
    ctrlc::set_handler(move || sig.store(true, Ordering::Relaxed))?;
    let mut check = Instant::now();
    let mut exit = None;
    let mut reason: Option<anyhow::Error> = None;
    while exit.is_none_or(|t| Instant::now() < t) {
        if !stop.load(Ordering::Relaxed) && Instant::now() >= check {
            if let Err(error) = check_storage(&db, &root, limit) {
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
            if s.denied {
                continue;
            }
            if s.feed.is_none() && !stop.load(Ordering::Relaxed) && Instant::now() >= s.retry {
                match Capture::connect(&cfg, &s.cam, &root) {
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
            let state = match f.poll(&db, &s.cam) {
                Ok(state) => state,
                Err(error) => {
                    // Give the other inputs their normal shutdown path on an output failure.
                    reason = Some(error.context(format!("{}: recording failed", s.cam.id)));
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
                State::Denied => {
                    eprintln!("{}: authentication refused. Stopping this input.", s.cam.id);
                    s.denied = true;
                    s.feed = None;
                }
                State::Closed | State::TimedOut { .. } => {
                    s.feed = None;
                    s.retry = Instant::now() + Duration::from_secs(10);
                    if exit.is_none() {
                        eprintln!("{}: stream ended. Retrying in 10 seconds.", s.cam.id);
                    }
                }
            }
        }
        if sources.iter().all(|s| s.denied) {
            bail!("No camera accepted the configured credentials");
        }
        if exit.is_some() && sources.iter().all(|s| s.feed.is_none()) {
            break;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    if let Some(problem) = reason {
        return Err(problem);
    }
    if sources.iter().any(|s| s.feed.is_some()) {
        bail!("Some streams did not finish within eight seconds.");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn capture_names_keep_signed_nanoseconds() -> Result<()> {
        let elapsed = Duration::new(1, 234);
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
    fn existing_store_must_be_private() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let store = dir.path().join("media");
        prepare_store(&store)?;
        assert_eq!(store.metadata()?.mode() & 0o077, 0);
        fs::set_permissions(&store, fs::Permissions::from_mode(0o755))?;
        assert!(prepare_store(&store).is_err());
        assert_eq!(store.metadata()?.mode() & 0o777, 0o755);
        Ok(())
    }

    #[test]
    fn single_frame_uses_the_input_frame_period() -> Result<()> {
        gst::init()?;
        let temp = tempfile::tempdir()?;
        let cfg = Config::load(Path::new("cameras.example.toml"))?;
        let cam = &cfg.camera[1];
        let db = Connection::open_in_memory()?;
        db.execute_batch("CREATE TABLE recordings(camera,path,start_time,end_time,bytes);")?;
        let pipe = gst::parse_launch(
            "videotestsrc num-buffers=1 ! video/x-raw,width=160,height=90,framerate=10/1 ! \
             x264enc tune=zerolatency speed-preset=ultrafast ! h264parse ! \
             queue name=ingress ! splitmuxsink name=writer async-finalize=true muxer-factory=mp4mux"
        )?.downcast::<gst::Pipeline>().unwrap();
        let mut capture = Capture::start(pipe, cam, temp.path())?;
        let deadline = Instant::now() + Duration::from_secs(8);
        while capture.poll(&db, cam)? == State::Running {
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(!capture.incomplete);
        let duration: f64 =
            db.query_row("SELECT end_time-start_time FROM recordings", [], |r| {
                r.get(0)
            })?;
        assert!((duration - 0.1).abs() < 0.001);
        Ok(())
    }

    #[test]
    fn transport_write_error_finishes_the_open_fragment() -> Result<()> {
        gst::init()?;
        let temp = tempfile::tempdir()?;
        let cfg = Config::load(Path::new("cameras.example.toml"))?;
        let cam = &cfg.camera[1];
        let db = Connection::open_in_memory()?;
        db.execute_batch("CREATE TABLE recordings(camera,path,start_time,end_time,bytes);")?;
        // Keyframes every two minutes. The first fragment stays open until EOS.
        let pipe = gst::parse_launch(
            "videotestsrc name=source is-live=true ! video/x-raw,width=160,height=90,framerate=10/1 ! \
             x264enc tune=zerolatency speed-preset=ultrafast key-int-max=1200 ! h264parse ! \
             queue name=ingress ! splitmuxsink name=writer async-finalize=true muxer-factory=mp4mux"
        )?.downcast::<gst::Pipeline>().unwrap();
        let mut capture = Capture::start(pipe, cam, temp.path())?;
        let deadline = Instant::now() + Duration::from_secs(8);
        while capture.last_buffer_ms.load(Ordering::Relaxed) < 600 || capture.fragments.is_empty() {
            assert!(Instant::now() < deadline, "Missing video input");
            assert!(matches!(capture.poll(&db, cam)?, State::Running));
            std::thread::sleep(Duration::from_millis(30));
        }
        assert!(!capture.stalled());
        let src = capture.pipeline.by_name("source").unwrap();
        let bus = capture.pipeline.bus().unwrap();
        bus.post(
            gst::message::Error::builder(gst::ResourceError::Write, "Connection dropped")
                .src(&src)
                .build(),
        )?;
        while matches!(capture.poll(&db, cam)?, State::Running) {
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
        bus.post(
            gst::message::Error::builder(gst::ResourceError::Write, "Storage failed")
                .src(&capture.writer)
                .build(),
        )?;
        assert!(capture.poll(&db, cam).is_err());
        Ok(())
    }
}
