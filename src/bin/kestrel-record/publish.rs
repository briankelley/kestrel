//! A single writer owns SQLite and every durable motion operation. Backpressure
//! and failed publication must be reported, never mistaken for a clean drain.
use super::{check_storage, events, motion::Segment, now, Camera, Config, Store};
use anyhow::{bail, ensure, Context, Result};
use rusqlite::Connection;
use std::{
    fs::File,
    sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
        mpsc::{self, SyncSender, TrySendError},
        Arc,
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

// One simultaneous clip per supported input, plus a dedicated maintenance
// slot. Count work in progress as well as queued files against this limit.
const MAX_CLIPS: usize = 36;
const WRITER_DRAIN: Duration = Duration::from_secs(5);

struct Slot(Arc<AtomicUsize>);

impl Slot {
    fn reserve(count: &Arc<AtomicUsize>, limit: usize) -> Option<Self> {
        count
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |n| {
                (n < limit).then_some(n + 1)
            })
            .ok()?;
        Some(Self(count.clone()))
    }
}

impl Drop for Slot {
    fn drop(&mut self) {
        // Also release failed sends, failed saves and jobs abandoned if
        // the receiver exits. Only live jobs count as pending.
        self.0.fetch_sub(1, Ordering::Relaxed);
    }
}

enum Job {
    Save {
        camera: Camera,
        segment: Segment,
        file: File,
        slot: Slot,
    },
    Maintain(Slot),
}

pub(super) struct Publisher {
    pending: SyncSender<Job>,
    clips: Arc<AtomicUsize>,
    maintenance: Arc<AtomicUsize>,
    worker: JoinHandle<Result<()>>,
}

pub(super) enum Output {
    Direct(Connection),
    Motion(Publisher),
}

// Run bounded batches. At startup a backlog can exceed the entire budget.
// Recheck the mount and the stop flag between batches before opening cameras.
fn maintain(
    db: &Connection,
    cfg: &Config,
    store: &Store,
    limit: u64,
    stop: &AtomicBool,
) -> Result<()> {
    let cutoff = cfg
        .retention_hours
        .map(|hours| now() - hours as f64 * 3600.);
    while !stop.load(Ordering::Relaxed) {
        store.verify(cfg)?;
        let expired = match cutoff {
            Some(t) => events::expire(db, store, t)?,
            None => 0,
        };
        if check_storage(db, &store.media, limit)? {
            return Ok(());
        }
        ensure!(
            expired > 0,
            "Recording budget or free-space reserve reached"
        );
    }
    Ok(())
}

impl Publisher {
    fn spawn(
        db: Connection,
        cfg: Config,
        store: Arc<Store>,
        limit: u64,
        stop: Arc<AtomicBool>,
    ) -> Result<Self> {
        maintain(&db, &cfg, &store, limit, &stop)?;
        let (pending, jobs) = mpsc::sync_channel(MAX_CLIPS + 1);
        let worker = thread::Builder::new()
            .name("motion-writer".into())
            .spawn(move || {
                let mut failure = None;
                let mut failures = 0;
                for job in jobs {
                    let result = match job {
                        Job::Save {
                            camera,
                            segment,
                            mut file,
                            slot: _slot,
                        } => {
                            events::save_from(
                                &db,
                                &store.media,
                                &store.root,
                                &camera,
                                &segment,
                                &mut file,
                            )
                            .with_context(|| {
                                format!("{}: cannot publish motion clip", camera.id)
                            })
                        }
                        Job::Maintain(_slot) => maintain(&db, &cfg, &store, limit, &stop),
                    };
                    if let Err(error) = result {
                        // Signal shutdown immediately. Keep the receiver alive
                        // for already accepted files and final camera drains.
                        stop.store(true, Ordering::Relaxed);
                        failures += 1;
                        failure.get_or_insert(error);
                    }
                }
                match failure {
                    Some(error) => Err(error.context(format!(
                        "Motion writer recorded {failures} failed operation(s). Some clips may be missing."
                    ))),
                    None => Ok(()),
                }
            })?;
        Ok(Self {
            pending,
            worker,
            clips: Arc::default(),
            maintenance: Arc::default(),
        })
    }

    fn request_maintenance(&self) -> Result<()> {
        let Some(slot) = Slot::reserve(&self.maintenance, 1) else {
            return Ok(());
        };
        self.pending
            .try_send(Job::Maintain(slot))
            .map_err(|_| anyhow::anyhow!("Motion writer unavailable for maintenance"))
    }

    /// Return the original anonymous source for a later poll on backpressure.
    pub fn save(
        &self,
        camera: &Camera,
        segment: Segment,
        file: File,
    ) -> Result<Option<(Segment, File)>> {
        let Some(slot) = Slot::reserve(&self.clips, MAX_CLIPS) else {
            return Ok(Some((segment, file)));
        };
        match self.pending.try_send(Job::Save {
            camera: camera.clone(),
            segment,
            file,
            slot,
        }) {
            Ok(()) => Ok(None),
            Err(TrySendError::Full(Job::Save { segment, file, .. })) => Ok(Some((segment, file))),
            Err(_) => bail!("Motion writer stopped"),
        }
    }

    fn finish(self, deadline: Instant) -> Result<()> {
        drop(self.pending);
        while !self.worker.is_finished() {
            ensure!(
                Instant::now() < deadline,
                "Motion writer timed out. Some clips may be incomplete."
            );
            thread::sleep(Duration::from_millis(10));
        }
        self.worker
            .join()
            .map_err(|_| anyhow::anyhow!("Motion writer panicked"))?
    }
}

impl Output {
    pub fn new(
        db: Connection,
        cfg: &Config,
        store: Arc<Store>,
        limit: u64,
        stop: Arc<AtomicBool>,
    ) -> Result<Self> {
        if cfg.motion_only {
            Ok(Self::Motion(Publisher::spawn(
                db,
                cfg.clone(),
                store,
                limit,
                stop,
            )?))
        } else {
            Ok(Self::Direct(db))
        }
    }

    pub fn direct(&self) -> Result<&Connection> {
        match self {
            Self::Direct(db) => Ok(db),
            _ => bail!("Unexpected continuous recording"),
        }
    }

    pub fn motion(&self) -> Result<&Publisher> {
        match self {
            Self::Motion(p) => Ok(p),
            _ => bail!("Unexpected motion recording"),
        }
    }

    pub fn refresh(&self, cfg: &Config, store: &Store, limit: u64) -> Result<()> {
        match self {
            Self::Direct(db) => {
                store.verify(cfg)?;
                ensure!(
                    check_storage(db, &store.media, limit)?,
                    "Recording budget or free-space reserve reached"
                );
                Ok(())
            }
            Self::Motion(p) => {
                store.check_mount(cfg)?;
                ensure!(
                    fs2::available_space(glib::user_runtime_dir())? > 256 * 1024 * 1024,
                    "Low motion buffer space"
                );
                p.request_maintenance()
            }
        }
    }

    pub fn pending(&self) -> usize {
        match self {
            Self::Direct(_) => 0,
            Self::Motion(p) => p.clips.load(Ordering::Relaxed),
        }
    }

    pub fn failed(&self) -> bool {
        matches!(self, Self::Motion(p) if p.worker.is_finished())
    }

    pub fn finish(self) -> Result<()> {
        if let Self::Motion(p) = self {
            // The last selected clip may arrive at the capture deadline.
            p.finish(Instant::now() + WRITER_DRAIN)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{os::fd::AsRawFd, path::Path};

    #[test]
    fn backlog_can_require_multiple_batches_before_cameras_start() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let mut cfg = Config::load(Path::new("cameras.example.toml"))?;
        cfg.store = Some(temp.path().join("store"));
        cfg.retention_hours = Some(24);
        let store = Store::open(&cfg, false)?;
        let db = Connection::open_in_memory()?;
        db.execute_batch(
            "CREATE TABLE recordings(camera,path PRIMARY KEY,start_time,end_time,bytes)",
        )?;
        events::init(&db)?;
        for end in 1..=35 {
            let path = store.root.join(format!("motion-{end}.mp4"));
            db.execute(
                "INSERT INTO motion_clips VALUES(?1,'sample',0,?2,1,1,'missing',1)",
                (path.to_str().unwrap(), end),
            )?;
            db.execute(
                "INSERT INTO recordings VALUES('sample',?1,0,?2,1)",
                (path.to_str().unwrap(), end),
            )?;
        }
        let stop = AtomicBool::new(false);
        // tmpfs on small runners can be smaller than the free-space reserve.
        if fs2::available_space(&store.media)? >= super::super::RESERVE {
            maintain(&db, &cfg, &store, 2, &stop)?;
            assert!(check_storage(&db, &store.media, 2)?);
        }
        assert!(maintain(&db, &cfg, &store, 0, &stop).is_err());
        Ok(())
    }

    fn held_queue(capacity: usize) -> (Publisher, mpsc::Receiver<Job>, mpsc::Sender<()>) {
        let (pending, jobs) = mpsc::sync_channel(capacity);
        let (release, hold) = mpsc::channel::<()>();
        let worker = thread::spawn(move || {
            let _ = hold.recv();
            Ok(())
        });
        let p = Publisher {
            pending,
            worker,
            clips: Arc::default(),
            maintenance: Arc::default(),
        };
        (p, jobs, release)
    }

    fn segment() -> Segment {
        Segment {
            path: "synthetic.part".into(),
            start: 1.,
            end: 2.,
        }
    }

    #[test]
    fn refresh_detects_replacement_while_writer_is_busy_and_allows_a_final_drain() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let mut cfg = Config::load(Path::new("cameras.example.toml"))?;
        cfg.store = Some(temp.path().join("store"));
        let store = Store::open(&cfg, false)?;
        let (p, _jobs, release) = held_queue(MAX_CLIPS + 1);
        p.request_maintenance()?;
        std::fs::rename(&store.root, temp.path().join("old"))?;
        std::fs::create_dir(&store.root)?;
        let output = Output::Motion(p);
        let error = output.refresh(&cfg, &store, 100).unwrap_err();
        assert!(error.to_string().contains("mount changed"));
        // The capture deadline may already have passed when finish starts.
        let sender = thread::spawn(move || {
            thread::sleep(Duration::from_millis(30));
            release.send(()).unwrap();
        });
        output.finish()?;
        sender.join().unwrap();
        Ok(())
    }

    #[test]
    fn shutdown_drains_accepted_saves_and_reports_origin_commit_failure() -> Result<()> {
        use std::{fs, io::Write};

        let temp = tempfile::tempdir()?;
        let mut cfg = Config::load(Path::new("cameras.example.toml"))?;
        cfg.store = Some(temp.path().join("store"));
        cfg.motion_only = true;
        cfg.retention_hours = Some(24);
        let store = Arc::new(Store::open(&cfg, false)?);
        let db = store.open_index()?;
        db.execute_batch(
            "CREATE TABLE recordings(camera,path PRIMARY KEY,start_time,end_time,bytes)",
        )?;
        events::init(&db)?;
        db.execute_batch(
            "CREATE TEMP TRIGGER fail_second BEFORE INSERT ON motion_origins
             WHEN NEW.path LIKE '%/motion-clip-1.mp4'
             BEGIN SELECT RAISE(ABORT,'origin insert interrupted'); END;",
        )?;
        // During shutdown skip maintenance, but still finish camera fragments.
        let stop = Arc::new(AtomicBool::new(true));
        let p = Publisher::spawn(db, cfg.clone(), store.clone(), 1024, stop)?;
        let pending = p.clips.clone();
        for i in 0..3 {
            if i == 1 {
                p.request_maintenance()?;
            }
            let mut file = tempfile::tempfile_in(temp.path())?;
            file.write_all(b"motion")?;
            let clip = Segment {
                path: format!("clip-{i}.part").into(),
                ..segment()
            };
            assert!(p.save(&cfg.camera[0], clip, file)?.is_none());
        }
        let error = p
            .finish(Instant::now() + Duration::from_secs(5))
            .unwrap_err();
        assert!(format!("{error:#}").contains("origin insert interrupted"));
        assert_eq!(pending.load(Ordering::Relaxed), 0);
        let db = store.open_index()?;
        assert_eq!(events::recover(&db, &store)?, 6);
        assert_eq!(fs::read(store.media.join("motion-clip-0.mp4"))?, b"motion");
        assert_eq!(fs::read(store.media.join("motion-clip-1.part"))?, b"motion");
        assert!(!store.media.join("motion-clip-1.mp4").exists());
        assert_eq!(fs::read(store.media.join("motion-clip-2.mp4"))?, b"motion");
        let counts: (u32, u32, u32) = db.query_row(
            "SELECT (SELECT COUNT(*) FROM recordings),(SELECT COUNT(*) FROM motion_clips),
                    (SELECT COUNT(*) FROM motion_origins)",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )?;
        assert_eq!(counts, (2, 2, 2));
        Ok(())
    }

    #[test]
    fn simultaneous_shutdown_burst_reserves_one_maintenance_job() -> Result<()> {
        let (p, jobs, release) = held_queue(MAX_CLIPS + 1);
        let mut camera = Config::load(Path::new("cameras.example.toml"))?
            .camera
            .remove(0);
        let original = camera.url.clone();
        for i in 0..36 {
            camera.id = format!("camera-{i}");
            assert!(p.save(&camera, segment(), tempfile::tempfile()?)?.is_none());
        }
        assert_eq!(p.clips.load(Ordering::Relaxed), 36);
        p.request_maintenance()?;
        p.request_maintenance()?;
        let (segment, file) = p.save(&camera, segment(), tempfile::tempfile()?)?.unwrap();
        let first = jobs.try_recv()?;
        assert!(matches!(&first, Job::Save { camera, .. } if camera.id == "camera-0"));
        // A camera whose clip is currently being copied still owns its slot.
        assert_eq!(p.clips.load(Ordering::Relaxed), 36);
        drop(first);
        assert!(p.save(&camera, segment, file)?.is_none());
        camera.url.push_str("-changed");
        for _ in 1..36 {
            assert!(matches!(jobs.try_recv()?, Job::Save { .. }));
        }
        assert!(matches!(jobs.try_recv()?, Job::Maintain(_)));
        assert!(matches!(jobs.try_recv()?, Job::Save { camera, .. } if camera.url == original));
        assert!(jobs.try_recv().is_err());
        assert_eq!(p.clips.load(Ordering::Relaxed), 0);
        assert_eq!(p.maintenance.load(Ordering::Relaxed), 0);
        release.send(())?;
        p.finish(Instant::now() + Duration::from_secs(1))
    }

    #[test]
    fn full_queue_returns_the_same_file_and_abandoned_jobs_release_slots() -> Result<()> {
        let (p, jobs, release) = held_queue(1);
        let cfg = Config::load(Path::new("cameras.example.toml"))?;
        let cam = &cfg.camera[0];
        assert!(p.save(cam, segment(), tempfile::tempfile()?)?.is_none());
        let file = tempfile::tempfile()?;
        let original = file.as_raw_fd();
        let (clip, file) = p.save(cam, segment(), file)?.unwrap();
        assert_eq!(file.as_raw_fd(), original);
        assert_eq!(p.clips.load(Ordering::Relaxed), 1);
        drop(jobs);
        assert_eq!(p.clips.load(Ordering::Relaxed), 0);
        assert!(p.save(cam, clip, file).is_err());
        assert_eq!(p.clips.load(Ordering::Relaxed), 0);
        assert!(p.finish(Instant::now()).is_err());
        drop(release);
        Ok(())
    }
}
