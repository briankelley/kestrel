//! A single writer owns SQLite and every durable motion operation. Backpressure
//! and failed publication must be reported, never mistaken for a clean drain.
use super::{events, motion::Segment, now, store::StoreLock, Camera, Config, Store, RESERVE};
use anyhow::{bail, ensure, Context, Result};
use kestrel_wall::activity::Storage;
use rusqlite::Connection;
use std::{
    cell::Cell,
    fs::File,
    path::Path,
    sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
        mpsc::{self, SyncSender, TrySendError},
        Arc, Mutex,
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

// One simultaneous clip per supported input, plus a dedicated maintenance
// slot. Count work in progress as well as queued files against this limit.
const MAX_CLIPS: usize = 36;
const WRITER_DRAIN: Duration = Duration::from_secs(5);
const STALE_AFTER: Duration = Duration::from_secs(10);
const RESCAN_AFTER: Duration = Duration::from_secs(300);

fn indexed_bytes(db: &Connection) -> Result<u64> {
    Ok(
        db.query_row("SELECT COALESCE(SUM(bytes),0) FROM recordings", [], |r| {
            r.get(0)
        })?,
    )
}

// Share only the small observation. Never hold this lock over storage I/O.
#[derive(Default)]
struct StorageCache(Mutex<Option<(Instant, Storage)>>);

impl StorageCache {
    fn check(&self, root: &Path, used_bytes: u64, budget_bytes: u64) -> Result<bool> {
        let available_bytes = fs2::available_space(root)?;
        let sample = Storage {
            used_bytes,
            budget_bytes,
            available_bytes,
            stale: false,
        };
        if let Ok(mut previous) = self.0.lock() {
            *previous = Some((Instant::now(), sample));
        }
        Ok(used_bytes < budget_bytes && available_bytes >= RESERVE)
    }

    fn snapshot(&self) -> Option<Storage> {
        let (time, mut sample) = (*self.0.try_lock().ok()?)?;
        sample.stale |= time.elapsed() >= STALE_AFTER;
        Some(sample)
    }

    fn mark_stale(&self) {
        if let Ok(mut previous) = self.0.lock() {
            if let Some((_, sample)) = previous.as_mut() {
                sample.stale = true;
            }
        }
    }
}

#[derive(Default)]
pub(super) struct Continuous {
    storage: StorageCache,
    // Seed before the first capture. Only successful local inserts advance
    // this total. SQLite invalidates data_version on another writer's commit.
    total: Cell<Option<(i64, u64)>>,
}

impl Continuous {
    fn used(&self, db: &Connection) -> Result<u64> {
        let version = db.query_row("PRAGMA data_version", [], |row| row.get(0))?;
        if let Some((seen, bytes)) = self.total.get() {
            if seen == version {
                return Ok(bytes);
            }
        }
        let bytes = indexed_bytes(db)?;
        self.total.set(Some((version, bytes)));
        Ok(bytes)
    }
}

struct Total {
    bytes: u64,
    version: i64,
    local_changes: u64,
    scanned: Instant,
}

/// Private to the single motion writer. The seed includes continuous and
/// held recordings too. A saved file or a disputed clip can change the total
/// only by its committed effect on the shared recordings index.
#[derive(Default)]
struct MotionBudget {
    total: Option<Total>,
    retention: events::Retention,
}

impl MotionBudget {
    // Take the previous observation before a fallible operation. Even a
    // partly committed expiry batch then forces a fresh count on failure.
    fn take(&mut self, db: &Connection) -> Option<Total> {
        self.total
            .take()
            .filter(|t| t.local_changes == db.total_changes())
    }

    fn publish(
        &mut self,
        db: &Connection,
        store: &Store,
        camera: &Camera,
        segment: &Segment,
        file: &mut File,
    ) -> Result<()> {
        let previous = self.take(db);
        let added = events::save_from(db, &store.media, &store.root, camera, segment, file)?;
        self.retention.published(segment.end);
        self.total = previous.and_then(|mut total| {
            total.bytes = total
                .bytes
                .checked_add(added)
                .filter(|v| *v <= i64::MAX as u64)?;
            total.local_changes = db.total_changes();
            Some(total)
        });
        Ok(())
    }

    fn expire(&mut self, db: &Connection, store: &Store, cutoff: f64) -> Result<usize> {
        let previous = self.take(db);
        let batch = self.retention.expire(db, store, cutoff)?;
        self.total = previous.and_then(|mut total| {
            total.bytes = total.bytes.checked_sub(batch.removed_bytes)?;
            total.local_changes = db.total_changes();
            Some(total)
        });
        Ok(batch.processed)
    }

    fn used(&mut self, db: &Connection) -> Result<u64> {
        let previous = self.take(db);
        let version = db.query_row("PRAGMA main.data_version", [], |row| row.get(0))?;
        // RETURNING excludes side effects of custom triggers. Fall back to
        // exact scans for modified schemas instead of guessing their effects.
        let triggers: bool = db
            .prepare_cached(
                "SELECT EXISTS(SELECT 1 FROM main.sqlite_schema WHERE type='trigger')
                 OR EXISTS(SELECT 1 FROM temp.sqlite_schema WHERE type='trigger')",
            )?
            .query_row([], |row| row.get(0))?;
        if let Some(total) = previous
            .filter(|t| !triggers && t.version == version && t.scanned.elapsed() < RESCAN_AFTER)
        {
            let bytes = total.bytes;
            self.total = Some(total);
            return Ok(bytes);
        }
        let bytes = indexed_bytes(db)?;
        if !triggers {
            self.total = Some(Total {
                bytes,
                version,
                local_changes: db.total_changes(),
                scanned: Instant::now(),
            });
        }
        Ok(bytes)
    }
}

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
    storage: Arc<StorageCache>,
    worker: JoinHandle<Result<()>>,
}

pub(super) enum Output {
    Direct(Connection, Continuous),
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
    storage: &StorageCache,
    budget: &mut MotionBudget,
) -> Result<()> {
    let cutoff = cfg
        .retention_hours
        .map(|hours| now() - hours as f64 * 3600.);
    while !stop.load(Ordering::Relaxed) {
        store.verify_catalog(cfg, db)?;
        let expired = match cutoff {
            Some(t) => budget.expire(db, store, t)?,
            None => 0,
        };
        let mut used = budget.used(db)?;
        if expired == 0 && used >= limit {
            // Confirm the full index before reporting a budget stop. Avoid
            // rescanning between productive backlog batches.
            budget.total = None;
            used = budget.used(db)?;
        }
        if storage.check(&store.media, used, limit)? {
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
        lock: Arc<StoreLock>,
        limit: u64,
        stop: Arc<AtomicBool>,
    ) -> Result<Self> {
        let storage = Arc::new(StorageCache::default());
        let mut budget = MotionBudget::default();
        maintain(&db, &cfg, &store, limit, &stop, &storage, &mut budget)?;
        let checks = storage.clone();
        let (pending, jobs) = mpsc::sync_channel(MAX_CLIPS + 1);
        let worker = thread::Builder::new()
            .name("motion-writer".into())
            .spawn(move || {
                // A drain timeout detaches this thread. Retain the lock here,
                // until the last accepted save and closing SQLite both finish.
                let _lock = lock;
                let index = db;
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
                            budget.publish(&index, &store, &camera, &segment, &mut file)
                            .with_context(|| {
                                format!("{}: cannot publish motion clip", camera.id)
                            })
                        }
                        Job::Maintain(_slot) => maintain(&index, &cfg, &store, limit, &stop, &checks, &mut budget),
                    };
                    if let Err(error) = result {
                        // Signal shutdown immediately. Keep the receiver alive
                        // for already accepted files and final camera drains.
                        stop.store(true, Ordering::Relaxed);
                        checks.mark_stale();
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
            storage,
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
        lock: Arc<StoreLock>,
        limit: u64,
        stop: Arc<AtomicBool>,
    ) -> Result<Self> {
        if cfg.motion_only {
            Ok(Self::Motion(Publisher::spawn(
                db,
                cfg.clone(),
                store,
                lock,
                limit,
                stop,
            )?))
        } else {
            Ok(Self::Direct(db, Continuous::default()))
        }
    }

    #[cfg(test)]
    pub fn direct(&self) -> Result<&Connection> {
        match self {
            Self::Direct(db, _) => Ok(db),
            _ => bail!("Unexpected continuous recording"),
        }
    }

    pub fn index_recording(
        &self,
        camera: &str,
        path: &str,
        start: f64,
        end: f64,
        bytes: u64,
    ) -> Result<()> {
        let Self::Direct(db, counter) = self else {
            bail!("Unexpected continuous recording");
        };
        db.execute(
            "INSERT INTO recordings(camera,path,start_time,end_time,bytes) VALUES (?1,?2,?3,?4,?5)",
            (camera, path, start, end, bytes),
        )?;
        if let Some((version, used)) = counter.total.get() {
            counter
                .total
                .set(Some((version, used.saturating_add(bytes))));
        }
        Ok(())
    }

    pub fn motion(&self) -> Result<&Publisher> {
        match self {
            Self::Motion(p) => Ok(p),
            _ => bail!("Unexpected motion recording"),
        }
    }

    pub fn refresh(&self, cfg: &Config, store: &Store, limit: u64) -> Result<()> {
        match self {
            Self::Direct(db, counter) => {
                let enough = store
                    .verify(cfg)
                    .and_then(|()| {
                        counter
                            .storage
                            .check(&store.media, counter.used(db)?, limit)
                    })
                    .inspect_err(|_| counter.storage.mark_stale())?;
                ensure!(enough, "Recording budget or free-space reserve reached");
                Ok(())
            }
            Self::Motion(p) => {
                store
                    .check_mount(cfg)
                    .inspect_err(|_| p.storage.mark_stale())?;
                ensure!(
                    fs2::available_space(glib::user_runtime_dir())? > 256 * 1024 * 1024,
                    "Low motion buffer space"
                );
                p.request_maintenance()
            }
        }
    }

    fn storage_cache(&self) -> &StorageCache {
        match self {
            Self::Direct(_, counter) => &counter.storage,
            Self::Motion(p) => &p.storage,
        }
    }

    pub fn storage(&self) -> Option<Storage> {
        self.storage_cache().snapshot()
    }

    pub fn pending(&self) -> usize {
        match self {
            Self::Direct(..) => 0,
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
    use std::os::fd::AsRawFd;

    #[test]
    fn storage_starts_unavailable_and_ages_without_a_capture_thread_query() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let cache = StorageCache::default();
        assert_eq!(cache.snapshot(), None);
        cache.check(temp.path(), 0, 100)?;
        let empty = cache.snapshot().unwrap();
        assert_eq!(
            (empty.used_bytes, empty.budget_bytes, empty.stale),
            (0, 100, false)
        );
        cache.0.lock().unwrap().as_mut().unwrap().0 -= STALE_AFTER;
        assert!(cache.snapshot().unwrap().stale);
        // A valid reading is still current when the budget is exhausted.
        assert!(!cache.check(temp.path(), 100, 100)?);
        assert!(!cache.snapshot().unwrap().stale);
        cache.mark_stale();
        assert!(cache.snapshot().unwrap().stale);
        Ok(())
    }

    #[test]
    fn continuous_totals_follow_committed_inserts_and_external_index_edits() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let mut cfg = Config::load(Path::new("cameras.example.toml"))?;
        cfg.store = Some(temp.path().join("store"));
        let store = Store::open(&cfg, false)?;
        let db = store.open_index()?;
        db.execute_batch(
            "CREATE TABLE recordings(camera,path PRIMARY KEY,start_time,end_time,bytes);
             INSERT INTO recordings VALUES('a','old.mp4',1,2,20)",
        )?;
        let output = Output::Direct(db, Continuous::default());
        // A tiny limit makes the budget check independent of host capacity.
        let latest = || {
            assert!(output.refresh(&cfg, &store, 1).is_err());
            let reading = output.storage().unwrap();
            assert!(!reading.stale);
            reading.used_bytes
        };
        assert_eq!(latest(), 20);
        output.index_recording("a", "new.mp4", 2., 3., 5)?;
        assert!(output.index_recording("a", "new.mp4", 3., 4., 100).is_err());
        assert_eq!(latest(), 25);
        let external = Connection::open(store.root.join("index.db"))?;
        external.execute("DELETE FROM recordings WHERE path='old.mp4'", [])?;
        assert_eq!(latest(), 5);
        Ok(())
    }

    fn accounting_store() -> Result<(tempfile::TempDir, Config, Store, Connection)> {
        let temp = tempfile::tempdir()?;
        let mut cfg = Config::load(Path::new("cameras.example.toml"))?;
        cfg.store = Some(temp.path().join("store"));
        cfg.motion_only = true;
        let store = Store::open(&cfg, false)?;
        let db = store.open_index()?;
        db.execute_batch(
            "CREATE TABLE recordings(camera,path PRIMARY KEY,start_time,end_time,bytes);
             INSERT INTO recordings VALUES('old','continuous.mp4',0,1,20);
             INSERT INTO recordings VALUES('other','/former/motion-held.mp4',0,1,30);",
        )?;
        events::init(&db)?;
        db.execute_batch(
            "INSERT INTO motion_clips VALUES('/former/motion-held.mp4','other',0,1,30,1,'held',1);",
        )?;
        Ok((temp, cfg, store, db))
    }

    fn insert(
        budget: &mut MotionBudget,
        db: &Connection,
        cfg: &Config,
        store: &Store,
        n: u32,
    ) -> Result<()> {
        use std::io::Write;
        let mut file = tempfile::tempfile_in(&store.media)?;
        file.write_all(&vec![1; n as usize])?;
        let segment = Segment {
            path: format!("segment-{n}.part").into(),
            start: f64::from(n),
            end: f64::from(n + 1),
        };
        budget.publish(db, store, &cfg.camera[0], &segment, &mut file)
    }

    #[test]
    fn motion_total_tracks_only_rows_inserted_and_removed_including_disputes() -> Result<()> {
        let (_temp, cfg, store, db) = accounting_store()?;
        let mut budget = MotionBudget::default();
        assert_eq!(budget.used(&db)?, 50);
        let seed = budget.total.as_ref().unwrap().scanned;
        for n in 1..=5 {
            insert(&mut budget, &db, &cfg, &store, n)?;
            assert_eq!(budget.used(&db)?, indexed_bytes(&db)?);
        }
        assert_eq!(budget.total.as_ref().unwrap().scanned, seed);
        // A missing file, a disputed file, a mismatched row, an absent row,
        // and normal expiry each have different effects on the index.
        std::fs::remove_file(store.media.join("motion-segment-1.mp4"))?;
        std::fs::write(store.media.join("motion-segment-2.mp4"), b"edited")?;
        db.execute_batch(
            "UPDATE recordings SET bytes=80 WHERE start_time=3;
             DELETE FROM recordings WHERE start_time=4;",
        )?;
        assert_eq!(budget.used(&db)?, 138);
        let seed = budget.total.as_ref().unwrap().scanned;
        assert_eq!(budget.expire(&db, &store, 100.)?, 5);
        assert_eq!(budget.used(&db)?, 130);
        assert_eq!(budget.total.as_ref().unwrap().scanned, seed);
        assert_eq!(budget.used(&db)?, indexed_bytes(&db)?);
        assert_eq!(
            db.query_row("SELECT COUNT(*) FROM motion_disputes", [], |r| r
                .get::<_, u64>(0))?,
            3
        );
        Ok(())
    }

    #[test]
    fn partial_expiry_and_publication_failure_discard_the_previous_count() -> Result<()> {
        let (_temp, cfg, store, db) = accounting_store()?;
        let mut budget = MotionBudget::default();
        insert(&mut budget, &db, &cfg, &store, 1)?;
        insert(&mut budget, &db, &cfg, &store, 2)?;
        assert_eq!(budget.used(&db)?, 53);
        db.execute_batch(
            "CREATE TEMP TRIGGER abort_second AFTER DELETE ON recordings
             WHEN OLD.start_time=2 BEGIN SELECT RAISE(ABORT,'stop'); END;",
        )?;
        assert!(budget.expire(&db, &store, 10.).is_err());
        assert!(budget.total.is_none());
        db.execute_batch("DROP TRIGGER temp.abort_second")?;
        assert_eq!(budget.used(&db)?, 52);
        events::recover(&db, &store)?;
        assert_eq!(budget.used(&db)?, 50);
        std::fs::write(store.media.join("motion-segment-3.mp4"), b"unrelated")?;
        assert!(insert(&mut budget, &db, &cfg, &store, 3).is_err());
        assert!(budget.total.is_none());
        assert_eq!(budget.used(&db)?, 50);
        Ok(())
    }

    #[test]
    fn motion_total_rechecks_external_commits_periodically_and_before_budget_stop() -> Result<()> {
        let (_temp, cfg, store, db) = accounting_store()?;
        let mut budget = MotionBudget::default();
        assert_eq!(budget.used(&db)?, 50);
        let other = Connection::open(store.root.join("index.db"))?;
        other.execute("UPDATE recordings SET bytes=1 WHERE camera='old'", [])?;
        insert(&mut budget, &db, &cfg, &store, 3)?;
        assert_eq!(budget.used(&db)?, 34);
        let stale = budget.total.as_mut().unwrap();
        stale.bytes = 0;
        stale.scanned -= RESCAN_AFTER;
        assert_eq!(budget.used(&db)?, 34);
        budget.total.as_mut().unwrap().bytes = u64::MAX;
        let storage = StorageCache::default();
        let stop = AtomicBool::new(false);
        let result = maintain(&db, &cfg, &store, 35, &stop, &storage, &mut budget);
        let reading = storage.snapshot().unwrap();
        assert_eq!(result.is_ok(), reading.available_bytes >= RESERVE);
        assert_eq!(reading.used_bytes, 34);
        assert!(maintain(&db, &cfg, &store, 34, &stop, &storage, &mut budget).is_err());
        assert_eq!(storage.snapshot().unwrap().used_bytes, 34);
        Ok(())
    }

    #[test]
    fn invalid_arithmetic_discards_the_estimate_instead_of_clamping() -> Result<()> {
        let (_temp, cfg, store, db) = accounting_store()?;
        let mut budget = MotionBudget::default();
        assert_eq!(budget.used(&db)?, 50);
        budget.total.as_mut().unwrap().bytes = i64::MAX as u64;
        insert(&mut budget, &db, &cfg, &store, 2)?;
        assert!(budget.total.is_none());
        assert_eq!(budget.used(&db)?, 52);
        budget.total.as_mut().unwrap().bytes = 1;
        assert_eq!(budget.expire(&db, &store, 10.)?, 1);
        assert!(budget.total.is_none());
        assert_eq!(budget.used(&db)?, 50);
        Ok(())
    }

    #[test]
    fn custom_trigger_side_effects_use_full_accounting() -> Result<()> {
        let (_temp, cfg, store, db) = accounting_store()?;
        let mut budget = MotionBudget::default();
        assert_eq!(budget.used(&db)?, 50);
        db.execute_batch(
            "CREATE TEMP TRIGGER other_bytes AFTER INSERT ON recordings BEGIN
             UPDATE recordings SET bytes=bytes+7 WHERE camera='old'; END;",
        )?;
        insert(&mut budget, &db, &cfg, &store, 2)?;
        assert_eq!(budget.used(&db)?, 59);
        assert!(budget.total.is_none());
        Ok(())
    }

    #[test]
    fn backlog_can_require_multiple_batches_before_cameras_start() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let mut cfg = Config::load(Path::new("cameras.example.toml"))?;
        cfg.store = Some(temp.path().join("store"));
        cfg.retention_hours = Some(24);
        let store = Store::open(&cfg, false)?;
        let db = store.open_index()?;
        db.execute_batch(
            "CREATE TABLE recordings(camera,path PRIMARY KEY,start_time,end_time,bytes)",
        )?;
        events::init(&db)?;
        db.execute_batch(
            "INSERT INTO motion_clips VALUES('/former/motion-0.mp4','sample',0,1,1,1,'held',1);
             INSERT INTO recordings VALUES('sample','/former/motion-0.mp4',0,1,1);
             INSERT INTO motion_origins VALUES('/former/motion-0.mp4','original');",
        )?;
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
        let storage = StorageCache::default();
        let mut budget = MotionBudget::default();
        // tmpfs on small runners can be smaller than the free-space reserve.
        if fs2::available_space(&store.media)? >= super::super::RESERVE {
            maintain(&db, &cfg, &store, 2, &stop, &storage, &mut budget)?;
            assert!(storage.snapshot().unwrap().used_bytes < 2);
        }
        let failure = maintain(&db, &cfg, &store, 1, &stop, &storage, &mut budget).unwrap_err();
        assert!(failure.to_string().contains("Recording budget"));
        assert_eq!(storage.snapshot().unwrap().used_bytes, 1);
        assert_eq!(
            db.query_row(
                "SELECT source FROM motion_origins JOIN motion_clips USING(path)
             JOIN recordings USING(path) WHERE state=1",
                [],
                |r| r.get::<_, String>(0)
            )?,
            "original"
        );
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
            storage: Arc::default(),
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
    fn timed_out_writer_retains_the_store_lock_until_the_last_publication() -> Result<()> {
        use std::io::Write;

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
        db.busy_timeout(Duration::from_secs(10))?;
        // Hold the journal insertion behind another transaction until after
        // both the capture lock and the writer's join handle have gone away.
        let blocker = Connection::open(store.root.join("index.db"))?;
        blocker.execute_batch("BEGIN IMMEDIATE")?;
        let stop = Arc::new(AtomicBool::new(true));
        let p = Publisher::spawn(db, cfg.clone(), store.clone(), lock.clone(), 1024, stop)?;
        let mut source = tempfile::tempfile_in(temp.path())?;
        source.write_all(b"synthetic")?;
        assert!(p.save(&cfg.camera[0], segment(), source)?.is_none());
        let deadline = Instant::now() + Duration::from_secs(4);
        while !store.media.join("motion-synthetic.part").try_exists()? {
            assert!(Instant::now() < deadline);
            thread::sleep(Duration::from_millis(5));
        }
        let timeout = p.finish(Instant::now()).unwrap_err();
        assert!(timeout.to_string().contains("timed out"));
        drop(lock);
        assert!(store.lock().is_err());
        blocker.execute_batch("ROLLBACK")?;
        let _next = loop {
            if let Ok(lock) = store.lock() {
                break lock;
            }
            assert!(Instant::now() < deadline);
            thread::sleep(Duration::from_millis(5));
        };
        assert_eq!(
            std::fs::read(store.media.join("motion-synthetic.mp4"))?,
            b"synthetic"
        );
        assert_eq!(
            blocker.query_row("SELECT COUNT(*) FROM recordings", [], |r| r
                .get::<_, u64>(0))?,
            1
        );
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
        let lock = Arc::new(store.lock()?);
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
        let p = Publisher::spawn(db, cfg.clone(), store.clone(), lock.clone(), 1024, stop)?;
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
        // The capture side still excludes replacement writers after join.
        assert!(store.lock().is_err());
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
