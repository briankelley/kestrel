//! Headless video recorder. The desktop client can exit independently.
use anyhow::{bail, ensure, Context, Result};
use gst::prelude::*;
use kestrel_wall::{
    model::{Camera, Config},
    stream,
};
use rusqlite::Connection;
use std::os::unix::fs::DirBuilderExt;
use std::{
    collections::HashMap,
    fs,
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

const GIB: u64 = 1 << 30;
const RESERVE: u64 = 10 * GIB;
const SEGMENT_SECS: u64 = 10;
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
    last: Instant,
}
impl Drop for Capture {
    fn drop(&mut self) {
        let _ = self.pipeline.set_state(gst::State::Null);
    }
}
enum State {
    Running,
    Closed,
    Denied,
}
impl Capture {
    fn connect(cfg: &Config, cam: &Camera, directory: &Path) -> Result<Self> {
        let source = stream::input(cam, true);
        let parse = match cam.codec.as_str() {
            "h264" => "h264parse",
            "h265" => "h265parse",
            _ => bail!("Unknown codec"),
        };
        let desc=format!("{source} ! {parse} ! queue ! splitmuxsink name=writer async-finalize=true muxer-factory=mp4mux max-size-time={}",SEGMENT_SECS*1_000_000_000);
        let pipe = gst::parse_launch(&desc)?
            .downcast::<gst::Pipeline>()
            .ok()
            .context("Missing pipeline")?;
        stream::configure(
            &pipe.by_name("source").context("Missing RTSP source")?,
            cfg,
            cam,
        );
        let prefix = directory.to_str().context("Store path must use UTF-8")?;
        ensure!(!prefix.contains('%'), "Unsupported store path");
        let pattern = format!(
            "{prefix}/{}-{}-%08d.part",
            cam.id,
            chrono::Utc::now()
                .timestamp_nanos_opt()
                .context("Clock outside range")?
        );
        pipe.by_name("writer")
            .context("Missing splitmuxsink")?
            .set_property("location", pattern);
        let stream = Self {
            pipeline: pipe,
            start: None,
            fragments: HashMap::new(),
            last: Instant::now(),
        };
        stream.pipeline.set_state(gst::State::Playing)?;
        Ok(stream)
    }
    fn poll(&mut self, db: &Connection, cam: &Camera) -> Result<State> {
        let bus = self.pipeline.bus().context("Missing message bus")?;
        while let Some(m) = bus.pop() {
            match m.view() {
                gst::MessageView::Error(e) => {
                    if e.error().matches(gst::ResourceError::NotAuthorized) {
                        return Ok(State::Denied);
                    }
                    if e.error().matches(gst::ResourceError::NoSpaceLeft)
                        || e.error().matches(gst::ResourceError::Write)
                    {
                        bail!("Disk write failed. Check the store.")
                    }
                    return Ok(State::Closed);
                }
                gst::MessageView::Eos(_) => return Ok(State::Closed),
                gst::MessageView::Element(_) => {
                    let Some(s) = m.structure() else { continue };
                    let opened = s.name() == "splitmuxsink-fragment-opened";
                    if !opened && s.name() != "splitmuxsink-fragment-closed" {
                        continue;
                    }
                    let path = PathBuf::from(s.get::<String>("location")?);
                    let stamp = s.get::<u64>("running-time")? as f64 / 1e9;
                    let base = *self.start.get_or_insert_with(|| now() - stamp);
                    self.last = Instant::now();
                    if opened {
                        self.fragments.insert(path, (stamp, base + stamp));
                    } else if let Some((start, wall)) = self.fragments.remove(&path) {
                        let length = stamp - start;
                        if length > 0. && length < 3600. {
                            let final_path = path.with_extension("mp4");
                            ensure!(!final_path.exists(), "File already exists");
                            fs::rename(&path, &final_path)?;
                            db.execute("INSERT INTO recordings(camera,path,start_time,end_time,bytes) VALUES (?1,?2,?3,?4,?5)",
                        (&cam.id,final_path.to_str().context("Invalid recording path")?,wall,wall+length,fs::metadata(&final_path)?.len()))?;
                        }
                    }
                }
                _ => {}
            }
        }
        Ok(if self.last.elapsed() > Duration::from_secs(90) {
            State::Closed
        } else {
            State::Running
        })
    }
}

struct Source {
    cam: Camera,
    feed: Option<Capture>,
    retry: Instant,
    denied: bool,
}
fn main() -> Result<()> {
    let Some(options) = kestrel_wall::options::Program::Recorder.options()? else {
        return Ok(());
    };
    let path = options.path;
    let cfg = Config::load(&path)?;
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
    ensure!(root.is_absolute(), "Use an absolute store path");
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(root)?;
    let root = root.canonicalize()?;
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
    let mut reason = None;
    while exit.is_none_or(|t| Instant::now() < t) {
        if exit.is_none() && Instant::now() >= check {
            let used: u64 =
                db.query_row("SELECT COALESCE(SUM(bytes),0) FROM recordings", [], |r| {
                    r.get(0)
                })?;
            if used >= limit || fs2::available_space(&root)? < RESERVE {
                reason =
                    Some("Recording limit or free-space reserve reached. No files were deleted.");
                stop.store(true, Ordering::Relaxed);
            }
            check = Instant::now() + Duration::from_secs(3);
        }
        if stop.load(Ordering::Relaxed) && exit.is_none() {
            exit = Some(Instant::now() + Duration::from_secs(8));
            for s in &sources {
                if let Some(f) = &s.feed {
                    f.pipeline.send_event(gst::event::Eos::new());
                }
            }
        }
        for s in &mut sources {
            if s.denied {
                continue;
            }
            if s.feed.is_none() && exit.is_none() && Instant::now() >= s.retry {
                s.feed = Some(Capture::connect(&cfg, &s.cam, &root)?);
            }
            let Some(f) = &mut s.feed else { continue };
            match f.poll(&db, &s.cam)? {
                State::Running => {}
                State::Denied => {
                    eprintln!("{}: authentication refused. Stopping this input.", s.cam.id);
                    s.denied = true;
                    s.feed = None;
                }
                State::Closed => {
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
        bail!(problem);
    }
    if sources.iter().any(|s| s.feed.is_some()) {
        bail!("Some streams did not finish within eight seconds.");
    }
    Ok(())
}
