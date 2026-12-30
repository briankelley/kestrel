//! A single writer owns SQLite and every durable motion operation. Backpressure
//! and failed publication must be reported, never mistaken for a clean drain.
use super::{
    continuous, events, motion::Segment, now, store::StoreLock, Camera, Config, Fragment, Store,
    RESERVE,
};
use anyhow::{bail, ensure, Context, Result};
use kestrel_wall::activity::Storage;
use rusqlite::Connection;
use std::{
    collections::VecDeque,
    fs::File,
    path::Path,
    sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
        mpsc::{self, SyncSender, TrySendError},
        Arc, Mutex, OnceLock,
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
struct StorageCache {
    reading: Mutex<Option<(Instant, Storage)>>,
    detached: AtomicBool,
    #[cfg(test)]
    available: Option<u64>,
}

impl StorageCache {
    fn available_space(&self, root: &Path) -> Result<u64> {
        #[cfg(test)]
        if let Some(bytes) = self.available {
            return Ok(bytes);
        }
        fs2::available_space(root).context("Cannot read recording disk free space")
    }

    fn check(&self, root: &Path, used_bytes: u64, budget_bytes: u64) -> Result<Storage> {
        let available_bytes = self.available_space(root)?;
        let sample = Storage {
            used_bytes,
            budget_bytes,
            available_bytes,
            stale: false,
        };
        if let Ok(mut previous) = self.reading.lock() {
            *previous = Some((Instant::now(), sample));
        }
        Ok(sample)
    }

    fn snapshot(&self) -> Option<Storage> {
        let (time, mut sample) = (*self.reading.try_lock().ok()?)?;
        // Mount loss is terminal for this writer. A measurement that was
        // already in flight must never make the detached disk current again.
        sample.stale |= self.detached.load(Ordering::Acquire) || time.elapsed() >= STALE_AFTER;
        Some(sample)
    }

    fn mark_stale(&self) {
        if let Ok(mut previous) = self.reading.lock() {
            if let Some((_, sample)) = previous.as_mut() {
                sample.stale = true;
            }
        }
    }
}

fn storage_limit(s: Storage) -> Option<String> {
    let mut reasons = Vec::new();
    if s.used_bytes >= s.budget_bytes {
        reasons.push(format!(
            "Recording budget reached ({} bytes indexed, effective limit {} bytes). Check KESTREL_LIMIT_GIB and unindexed motion .part files.",
            s.used_bytes, s.budget_bytes
        ));
    }
    if s.available_bytes < RESERVE {
        reasons.push(format!(
            "Recording disk is below the {} GiB free-space reserve ({} bytes free). Free up space on the recording disk.",
            RESERVE / super::GIB, s.available_bytes
        ));
    }
    (!reasons.is_empty()).then(|| {
        format!(
            "{} Restart the recorder once there is room to record.",
            reasons.join(" ")
        )
    })
}

struct Total {
    bytes: u64,
    version: i64,
    local_changes: u64,
    scanned: Instant,
}

/// Private to the single writer in either mode. The seed includes continuous and
/// held recordings too. A saved file or a disputed clip can change the total
/// only by its committed effect on the shared recordings index.
#[derive(Default)]
struct Budget {
    clips: Arc<AtomicUsize>,
    total: Option<Total>,
    retention: events::Retention,
    // prepare() already deducted files held at startup. Carry new disputes
    // outside the index cache so rescans cannot lose their reservation.
    reserved_bytes: u64,
    // Last overage and remaining continuations while accepted saves wait.
    queued_pressure: Option<(u64, usize)>,
}

impl Budget {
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
        let added = events::save_from(db, store, camera, segment, file)?;
        self.retention.published(segment.end);
        self.added(db, previous, added);
        Ok(())
    }

    fn added(&mut self, db: &Connection, previous: Option<Total>, added: u64) {
        self.total = previous.and_then(|mut total| {
            total.bytes = total
                .bytes
                .checked_add(added)
                .filter(|v| *v <= i64::MAX as u64)?;
            total.local_changes = db.total_changes();
            Some(total)
        });
    }

    #[cfg(test)]
    fn expire(&mut self, db: &Connection, store: &Store, cutoff: f64) -> Result<usize> {
        self.expire_until(db, store, cutoff, &AtomicBool::new(false))
    }

    fn expire_until(
        &mut self,
        db: &Connection,
        store: &Store,
        cutoff: f64,
        stop: &AtomicBool,
    ) -> Result<usize> {
        let previous = self.take(db);
        let batch = self
            .retention
            .expire_until(db, store, cutoff, |processed| {
                // Keep making progress under sustained traffic, but don't
                // spend a full batch hashing old footage ahead of new saves.
                stop.load(Ordering::Relaxed)
                    || (processed > 0 && self.clips.load(Ordering::Relaxed) > 0)
            })?;
        self.reserved_bytes = self.reserved_bytes.saturating_add(batch.reserved_bytes);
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

/// Valid closes already own a synced receipt before queue admission.
/// Untimed closes are explicitly reported to the camera for drain and retry.
pub(super) struct Closed {
    pub receipt: Option<Box<continuous::handoff::Receipt>>,
}

#[derive(Debug, PartialEq)]
pub(super) enum Finalized {
    Indexed,
    Untimed,
}

impl Closed {
    #[cfg(test)]
    pub fn prepare(
        store: &Store,
        camera: &str,
        path: &Path,
        fragment: Fragment,
        stamp: Option<Duration>,
        frame_ns: u64,
    ) -> Result<Self> {
        Self::from_stage(
            store,
            camera,
            continuous::Stage::open(store, camera, path),
            fragment,
            stamp,
            frame_ns,
        )
    }

    pub fn from_stage(
        store: &Store,
        camera: &str,
        stage: Result<continuous::Stage>,
        fragment: Fragment,
        stamp: Option<Duration>,
        frame_ns: u64,
    ) -> Result<Self> {
        let inspected = stage.and_then(|stage| {
            let movie = stage.duration()?;
            Ok((stage, movie))
        });
        Self::from_read(store, camera, fragment, stamp, frame_ns, inspected)
    }

    fn from_read(
        store: &Store,
        camera: &str,
        fragment: Fragment,
        stamp: Option<Duration>,
        frame_ns: u64,
        inspected: Result<(continuous::Stage, Option<Duration>)>,
    ) -> Result<Self> {
        let (stage, movie) = match inspected {
            Ok(pair) => pair,
            Err(error)
                if error.downcast_ref::<std::io::Error>().is_some_and(|e| {
                    matches!(
                        e.kind(),
                        std::io::ErrorKind::PermissionDenied | std::io::ErrorKind::UnexpectedEof
                    ) || e.raw_os_error() == Some(nix::libc::EIO)
                }) =>
            {
                // A read failure is not an absent duration. Preserve the
                // original without guessing its timing. Drain this camera
                // only if the shared directory and writer lock still match.
                // Receipt, sync and catalog failures remain fatal.
                store.check_directory()?;
                eprintln!("{camera}: cannot read a closed continuous fragment ({error}). Preserving the unindexed file. Check the recording disk.");
                return Ok(Self { receipt: None });
            }
            Err(error) => return Err(error),
        };
        let receipt = if let Some((_, wall, length)) = fragment.span(stamp, movie, frame_ns) {
            Some(Box::new(continuous::handoff::Receipt::persist(
                stage,
                store,
                wall,
                wall + length.as_secs_f64(),
            )?))
        } else {
            // Report at the mux close, even if drain times out before
            // admission or the camera never receives the writer's reply.
            eprintln!("{camera}: preserving an untimed continuous fragment without a timing receipt. Automatic indexing cannot recover this file.");
            None
        };
        Ok(Self { receipt })
    }

    fn finalize(
        self,
        camera: &str,
        db: &Connection,
        store: &Store,
        budget: &mut Budget,
    ) -> Result<Finalized> {
        let Some(receipt) = self.receipt else {
            return Ok(Finalized::Untimed);
        };
        let previous = budget.take(db);
        let bytes = receipt.publish(camera, db, store)?;
        budget.added(db, previous, bytes);
        Ok(Finalized::Indexed)
    }
}

enum Job {
    Continuous {
        camera: String,
        closed: Closed,
        reply: SyncSender<Finalized>,
        slot: Slot,
    },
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
    failures: Arc<Failures>,
    worker: JoinHandle<()>,
}

// A limit can stop capture before the last clips have reached the writer.
// Preserve both causes, even if the writer then stalls past its deadline.
#[derive(Default)]
struct Failures {
    maintenance: OnceLock<anyhow::Error>,
    first_clip: OnceLock<anyhow::Error>,
    failed_clips: AtomicUsize,
}

impl Failures {
    fn record(&self, maintenance: bool, error: anyhow::Error) {
        if maintenance {
            self.maintenance.get_or_init(|| error);
        } else {
            self.failed_clips.fetch_add(1, Ordering::Relaxed);
            self.first_clip.get_or_init(|| error);
        }
    }

    fn result(&self, drain: Result<()>) -> Result<()> {
        let mut messages = Vec::new();
        if let Some(reason) = self.maintenance.get() {
            messages.push(format!("{reason:#}"));
        }
        if let Some(error) = self.first_clip.get() {
            let count = self.failed_clips.load(Ordering::Relaxed);
            let unit = if count == 1 { "clip" } else { "clips" };
            messages.push(format!("Failed to save {count} {unit}. {error:#}"));
        }
        if let Err(error) = drain {
            messages.push(format!("{error:#}"));
        }
        ensure!(messages.is_empty(), "{}", messages.join("\n"));
        Ok(())
    }
}

pub(super) enum Admission {
    Queued(mpsc::Receiver<Finalized>),
    Busy(Closed),
}

pub(super) enum Output {
    Continuous(Publisher),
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
    budget: &mut Budget,
) -> Result<()> {
    while maintain_batch(db, cfg, store, limit, stop, storage, budget)? {}
    Ok(())
}

// True means the store is still under pressure and the last batch made
// progress. Recheck the stop flag, catalog and limits on every continuation.
fn maintain_batch(
    db: &Connection,
    cfg: &Config,
    store: &Store,
    limit: u64,
    stop: &AtomicBool,
    storage: &StorageCache,
    budget: &mut Budget,
) -> Result<bool> {
    // A continuous-mode restart replays the journal once, but can never
    // claim a new expiry, even if the profile still has a retention value.
    let cutoff = cfg
        .retention_hours
        .filter(|_| cfg.motion_only)
        .map(|hours| now() - hours as f64 * 3600.);
    if stop.load(Ordering::Relaxed) {
        return Ok(false);
    }
    let mut measure = || -> Result<_> {
        store.verify_catalog(cfg, db)?;
        let expired = match cutoff {
            Some(t) => budget.expire_until(db, store, t, stop)?,
            None => 0,
        };
        if stop.load(Ordering::Relaxed) {
            return Ok(None);
        }
        let limit = limit.saturating_sub(budget.reserved_bytes);
        let mut used = budget.used(db)?;
        if expired == 0 && used >= limit {
            // Confirm the full index before reporting a budget stop. Avoid
            // rescanning between productive backlog batches.
            budget.total = None;
            used = budget.used(db)?;
        }
        Ok(Some((storage.check(&store.media, used, limit)?, expired)))
    };
    // Keep a trustworthy last observation when the limit itself stops
    // capture. Only a failed verification or measurement invalidates it.
    let Some((sample, expired)) = measure().inspect_err(|_| storage.mark_stale())? else {
        return Ok(false);
    };
    let queued = budget.clips.load(Ordering::Relaxed) > 0;
    budget.more_maintenance(sample, expired, queued)
}

impl Budget {
    fn more_maintenance(&mut self, sample: Storage, expired: usize, queued: bool) -> Result<bool> {
        let previous = self.queued_pressure.take();
        let Some(reason) = storage_limit(sample) else {
            return Ok(expired > 0 && queued);
        };
        // An absent file clears an index row without freeing any space.
        // Never defer accepted saves under the physical free-space floor.
        if expired == 0 || (queued && sample.available_bytes < RESERVE) {
            bail!(reason);
        }
        if queued {
            // A queued save yields after one expiry. Keep maintenance at
            // the front until the overage clears, only while improving
            // and at most one extra expiry per writer slot.
            let over = sample.used_bytes.saturating_sub(sample.budget_bytes);
            let remaining = previous.map_or(MAX_CLIPS, |(_, left)| left);
            if remaining == 0 || previous.is_some_and(|(prior, _)| over >= prior) {
                bail!(reason);
            }
            self.queued_pressure = Some((over, remaining - 1));
        }
        Ok(true)
    }
}

// Keep the maintenance slot while handing the writer to queued clips. A
// finite snapshot also lets retention run under sustained save traffic.
fn resume_after_saves(ready: &mut VecDeque<Job>, jobs: &mpsc::Receiver<Job>, slot: Slot) {
    ready.extend(jobs.try_iter().take(MAX_CLIPS));
    ready.push_back(Job::Maintain(slot));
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
        let mut budget = Budget::default();
        maintain(&db, &cfg, &store, limit, &stop, &storage, &mut budget)?;
        let clips = budget.clips.clone();
        let checks = storage.clone();
        let failures = Arc::new(Failures::default());
        let report = failures.clone();
        let (pending, jobs) = mpsc::sync_channel(MAX_CLIPS + 1);
        let worker = thread::Builder::new()
            .name("recording-writer".into())
            .spawn(move || {
                // A drain timeout detaches this thread. Retain the lock here,
                // until the last accepted save and closing SQLite both finish.
                let _lock = lock;
                let index = db;
                let mut ready = VecDeque::new();
                while let Some(job) = ready.pop_front().or_else(|| jobs.recv().ok()) {
                    let maintenance = matches!(job, Job::Maintain(_));
                    let result = match job {
                        Job::Continuous {
                            camera,
                            closed,
                            reply,
                            slot: _slot,
                        } => {
                            closed
                                .finalize(&camera, &index, &store, &mut budget)
                                .with_context(|| {
                                    format!("{camera}: cannot finalize continuous clip")
                                })
                                .map(|outcome| {
                                    // A camera may have reached its drain deadline.
                                    // Its accepted work still completes on this thread.
                                    let _ = reply.try_send(outcome);
                                })
                        }
                        Job::Save {
                            camera,
                            segment,
                            mut file,
                            slot: _slot,
                        } => budget
                            .publish(&index, &store, &camera, &segment, &mut file)
                            .with_context(|| format!("{}: cannot publish motion clip", camera.id)),
                        Job::Maintain(slot) => {
                            maintain_batch(&index, &cfg, &store, limit, &stop, &checks, &mut budget)
                                .map(|more| {
                                    if more {
                                        // A save may arrive after the pressure check. Only
                                        // yield to it on a verified, in-budget observation.
                                        if checks
                                            .snapshot()
                                            .is_some_and(|s| !s.stale && storage_limit(s).is_none())
                                        {
                                            resume_after_saves(&mut ready, &jobs, slot);
                                        } else {
                                            ready.push_front(Job::Maintain(slot));
                                        }
                                    }
                                })
                        }
                    };
                    if let Err(error) = result {
                        // Signal shutdown immediately. Keep the receiver alive
                        // for already accepted files and final camera drains.
                        if !maintenance {
                            checks.mark_stale();
                        }
                        report.record(maintenance, error);
                        stop.store(true, Ordering::Relaxed);
                    }
                }
            })?;
        Ok(Self {
            pending,
            storage,
            failures,
            worker,
            clips,
            maintenance: Arc::default(),
        })
    }

    fn request_maintenance(&self) -> Result<()> {
        let Some(slot) = Slot::reserve(&self.maintenance, 1) else {
            return Ok(());
        };
        self.pending
            .try_send(Job::Maintain(slot))
            .map_err(|_| anyhow::anyhow!("Recording writer unavailable for maintenance"))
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
            Err(_) => bail!("Recording writer stopped"),
        }
    }

    fn finish(self, deadline: Instant) -> Result<()> {
        drop(self.pending);
        while !self.worker.is_finished() {
            if Instant::now() >= deadline {
                let count = self.clips.load(Ordering::Relaxed);
                return self.failures.result(Err(anyhow::anyhow!(
                    "Recording writer timed out ({count} pending). Check the store for incomplete clips."
                )));
            }
            thread::sleep(Duration::from_millis(10));
        }
        let drain = self
            .worker
            .join()
            .map_err(|_| anyhow::anyhow!("Recording writer panicked"));
        self.failures.result(drain)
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
        let writer = Publisher::spawn(db, cfg.clone(), store, lock, limit, stop)?;
        if cfg.motion_only {
            Ok(Self::Motion(writer))
        } else {
            Ok(Self::Continuous(writer))
        }
    }

    #[cfg(test)]
    pub fn occupy_slot(&self) -> impl Drop {
        Slot::reserve(&self.writer().clips, MAX_CLIPS).unwrap()
    }

    pub fn close(&self, camera: &str, closed: Closed) -> Result<Admission> {
        let Self::Continuous(writer) = self else {
            bail!("Unexpected continuous recording");
        };
        let Some(slot) = Slot::reserve(&writer.clips, MAX_CLIPS) else {
            return Ok(Admission::Busy(closed));
        };
        let (reply, completed) = mpsc::sync_channel(1);
        match writer.pending.try_send(Job::Continuous {
            camera: camera.into(),
            closed,
            reply,
            slot,
        }) {
            Ok(()) => Ok(Admission::Queued(completed)),
            Err(TrySendError::Full(Job::Continuous { closed, .. })) => Ok(Admission::Busy(closed)),
            Err(_) => bail!("Continuous writer unavailable. Preserving unfinished files"),
        }
    }

    pub fn motion(&self) -> Result<&Publisher> {
        match self {
            Self::Motion(p) => Ok(p),
            _ => bail!("Unexpected motion recording"),
        }
    }

    pub fn refresh(&self, cfg: &Config, store: &Store) -> Result<()> {
        // A queued maintenance job may be behind a blocked disk write.
        // Neither mode should keep capturing on a detached mount meanwhile.
        store.check_mount(cfg).inspect_err(|_| {
            self.writer()
                .storage
                .detached
                .store(true, Ordering::Release)
        })?;
        if let Self::Motion(_) = self {
            ensure!(
                fs2::available_space(glib::user_runtime_dir())? > super::buffer::RESERVE,
                "Low motion buffer space"
            );
        }
        self.writer().request_maintenance()
    }

    fn writer(&self) -> &Publisher {
        match self {
            Self::Continuous(p) | Self::Motion(p) => p,
        }
    }

    pub fn storage(&self) -> Option<Storage> {
        self.writer().storage.snapshot()
    }

    pub fn pending(&self) -> usize {
        self.writer().clips.load(Ordering::Relaxed)
    }

    pub fn failed(&self) -> bool {
        self.writer().worker.is_finished()
    }

    pub fn finish(self) -> Result<()> {
        // The last selected clip may arrive at the capture deadline.
        let (Self::Continuous(p) | Self::Motion(p)) = self;
        p.finish(Instant::now() + WRITER_DRAIN)
    }
}

#[cfg(test)]
mod tests {
    use super::super::motion::TriggerWindow;
    use super::*;
    use std::os::fd::AsRawFd;

    #[test]
    fn limit_diagnostics_identify_each_threshold_and_the_effective_budget() {
        let mut sample = Storage {
            used_bytes: 39,
            budget_bytes: 40,
            available_bytes: RESERVE,
            stale: false,
        };
        assert!(storage_limit(sample).is_none());
        let mut pressure = Budget::default();
        assert!(pressure.more_maintenance(sample, 1, true).unwrap());
        sample.available_bytes -= 1;
        assert!(pressure.more_maintenance(sample, 1, false).unwrap());
        assert!(pressure.more_maintenance(sample, 1, true).is_err());
        let low = storage_limit(sample).unwrap();
        assert!(
            low.contains("free-space reserve") && low.contains(&sample.available_bytes.to_string())
        );
        assert!(!low.contains("KESTREL_LIMIT_GIB"));
        sample.used_bytes = 40;
        let both = storage_limit(sample).unwrap();
        assert!(both.contains("Recording budget") && both.contains("free-space reserve"));
        sample.available_bytes = RESERVE;
        sample.used_bytes = 49;
        assert!(pressure.more_maintenance(sample, 1, true).unwrap());
        assert!(pressure.more_maintenance(sample, 1, true).is_err());
        assert!(pressure.more_maintenance(sample, 0, true).is_err());
        let budget = storage_limit(sample).unwrap();
        assert!(budget.contains("49 bytes indexed") && budget.contains("limit 40 bytes"));
        assert!(budget.contains("KESTREL_LIMIT_GIB") && !budget.contains("free-space reserve"));
        sample.used_bytes = 0;
        sample.budget_bytes = 0;
        assert!(storage_limit(sample).is_some());
    }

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
        cache.reading.lock().unwrap().as_mut().unwrap().0 -= STALE_AFTER;
        assert!(cache.snapshot().unwrap().stale);
        // A valid reading is still current when the budget is exhausted.
        assert!(storage_limit(cache.check(temp.path(), 100, 100)?).is_some());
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
        let mut budget = Budget::default();
        let stop = AtomicBool::new(false);
        let cache = StorageCache::default();
        // A tiny limit makes the budget check independent of host capacity.
        let latest = |budget: &mut Budget| {
            assert!(maintain(&db, &cfg, &store, 1, &stop, &cache, budget).is_err());
            let reading = cache.snapshot().unwrap();
            assert!(!reading.stale);
            reading.used_bytes
        };
        assert_eq!(latest(&mut budget), 20);
        index_continuous(&db, &store, &mut budget, 5)?;
        assert!(index_continuous(&db, &store, &mut budget, 100).is_err());
        assert_eq!(latest(&mut budget), 25);
        let external = Connection::open(store.root.join("index.db"))?;
        external.execute("DELETE FROM recordings WHERE path='old.mp4'", [])?;
        assert_eq!(latest(&mut budget), 5);
        Ok(())
    }

    fn index_continuous(
        db: &Connection,
        store: &Store,
        budget: &mut Budget,
        size: usize,
    ) -> Result<()> {
        let path = store.media.join("continuous-a-1-00000000.part");
        std::fs::write(&path, vec![0; size])?;
        let closed = Closed::prepare(
            store,
            "a",
            &path,
            Fragment {
                timing: Some((Duration::ZERO, 2.)),
                opened: Instant::now(),
            },
            Some(Duration::from_secs(1)),
            0,
        )?;
        assert_eq!(closed.finalize("a", db, store, budget)?, Finalized::Indexed);
        Ok(())
    }

    #[test]
    fn continuous_recounts_trigger_changes_before_applying_the_limit() -> Result<()> {
        let (_temp, mut cfg, store, db) = accounting_store()?;
        cfg.motion_only = false;
        db.execute("DELETE FROM recordings WHERE camera='other'", [])?;
        let mut budget = Budget::default();
        assert_eq!(budget.used(&db)?, 20);
        db.execute_batch(
            "CREATE TEMP TRIGGER adjust AFTER INSERT ON recordings
             BEGIN UPDATE recordings SET bytes=bytes+7 WHERE camera='old'; END;",
        )?;
        index_continuous(&db, &store, &mut budget, 5)?;
        assert_eq!(budget.used(&db)?, 32);
        let cache = StorageCache::default();
        assert!(maintain(
            &db,
            &cfg,
            &store,
            30,
            &AtomicBool::new(false),
            &cache,
            &mut budget
        )
        .is_err());
        assert_eq!(cache.snapshot().unwrap().used_bytes, 32);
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
        budget: &mut Budget,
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
            triggers: Some(TriggerWindow::fixture()),
        };
        budget.publish(db, store, &cfg.camera[0], &segment, &mut file)
    }

    #[test]
    fn motion_total_tracks_only_rows_inserted_and_removed_including_disputes() -> Result<()> {
        let (_temp, cfg, store, db) = accounting_store()?;
        let mut budget = Budget::default();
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
    fn disputed_files_still_reduce_the_effective_runtime_limit() -> Result<()> {
        let (_temp, mut cfg, store, db) = accounting_store()?;
        let mut budget = Budget::default();
        cfg.retention_hours = Some(1);
        insert(&mut budget, &db, &cfg, &store, 1)?;
        std::fs::write(store.media.join("motion-segment-1.mp4"), b"edited")?;
        let cache = StorageCache::default();
        let stop = AtomicBool::new(false);
        maintain_batch(&db, &cfg, &store, 100, &stop, &cache, &mut budget)?;
        assert_eq!(cache.snapshot().unwrap().budget_bytes, 94);
        assert_eq!(cache.snapshot().unwrap().used_bytes, 50);
        budget.total = None;
        let result = maintain_batch(&db, &cfg, &store, 100, &stop, &cache, &mut budget);
        let sample = cache.snapshot().unwrap();
        assert_eq!(result.is_ok(), sample.available_bytes >= RESERVE);
        assert_eq!(sample.budget_bytes, 94);
        assert_eq!(events::prepare(&db, &cfg, &store, 100)?, 94);
        Ok(())
    }

    #[test]
    fn partial_expiry_and_publication_failure_discard_the_previous_count() -> Result<()> {
        let (_temp, cfg, store, db) = accounting_store()?;
        let mut budget = Budget::default();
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
        let mut budget = Budget::default();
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
    fn measured_limit_stays_visible_but_a_failed_verification_marks_it_stale() -> Result<()> {
        for replace_index in [false, true] {
            let (temp, cfg, store, db) = accounting_store()?;
            let store = Arc::new(store);
            let lock = Arc::new(store.lock()?);
            // Start without consulting the real free-space limit.
            let stop = Arc::new(AtomicBool::new(true));
            let writer = Publisher::spawn(db, cfg, store.clone(), lock, 49, stop.clone())?;
            writer.storage.check(&store.media, 0, 49)?;
            if replace_index {
                std::fs::rename(store.root.join("index.db"), temp.path().join("old.db"))?;
            }
            stop.store(false, Ordering::Relaxed);
            writer.request_maintenance()?;
            let deadline = Instant::now() + Duration::from_secs(3);
            while writer.maintenance.load(Ordering::Relaxed) != 0 || !stop.load(Ordering::Relaxed) {
                assert!(Instant::now() < deadline);
                thread::sleep(Duration::from_millis(5));
            }
            let storage = writer.storage.clone();
            let report = writer.finish(deadline).unwrap_err().to_string();
            if !replace_index {
                assert!(report.contains("Recording budget"));
                assert!(!report.contains("Failed to save") && !report.contains("missing"));
            }
            let sample = storage.snapshot().unwrap();
            assert_eq!(sample.stale, replace_index);
            assert_eq!(sample.used_bytes, if replace_index { 0 } else { 50 });
        }
        Ok(())
    }

    #[test]
    fn a_budget_stop_and_a_failed_final_save_report_both_causes() -> Result<()> {
        use std::io::Write;

        let (_temp, cfg, store, db) = accounting_store()?;
        let store = Arc::new(store);
        let lock = Arc::new(store.lock()?);
        db.execute_batch(
            "CREATE TEMP TRIGGER refuse_tail BEFORE INSERT ON motion_clips
             BEGIN SELECT RAISE(ABORT,'final journal write failed'); END;",
        )?;
        // Skip the initial measurement, then hit the limit at runtime.
        let stop = Arc::new(AtomicBool::new(true));
        let writer = Publisher::spawn(db, cfg.clone(), store.clone(), lock, 49, stop.clone())?;
        stop.store(false, Ordering::Relaxed);
        writer.request_maintenance()?;
        let deadline = Instant::now() + Duration::from_secs(3);
        while !stop.load(Ordering::Relaxed) {
            assert!(Instant::now() < deadline);
            thread::sleep(Duration::from_millis(5));
        }
        let mut file = tempfile::tempfile_in(&store.media)?;
        file.write_all(b"tail")?;
        assert!(writer.save(&cfg.camera[0], segment(), file)?.is_none());
        let report = writer.finish(deadline).unwrap_err().to_string();
        assert!(report.contains("Recording budget"));
        assert!(report.contains("Failed to save 1 clip."));
        assert!(report.contains("final journal write failed"));
        assert_eq!(
            std::fs::read(store.media.join("motion-synthetic.part"))?,
            b"tail"
        );
        Ok(())
    }

    #[test]
    fn invalid_arithmetic_discards_the_estimate_instead_of_clamping() -> Result<()> {
        let (_temp, cfg, store, db) = accounting_store()?;
        let mut budget = Budget::default();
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
        let mut budget = Budget::default();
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
        cfg.motion_only = true;
        let store = Store::open(&cfg, false)?;
        let db = store.open_index()?;
        db.execute_batch(
            "CREATE TABLE recordings(camera,path PRIMARY KEY,start_time,end_time,bytes)",
        )?;
        events::init(&db)?;
        db.execute_batch(
            "INSERT INTO motion_clips VALUES('/former/motion-0.mp4','sample',0,1,1,1,'held',1);
             INSERT INTO recordings VALUES('sample','/former/motion-0.mp4',0,1,1);
             INSERT INTO motion_origins(path,source) VALUES('/former/motion-0.mp4','original');",
        )?;
        for end in 1..=35 {
            let path = store.root.join(format!("motion-{end}.mp4"));
            db.execute(
                "INSERT INTO motion_clips VALUES(?1,'sample',0,?2,1,1,'0-0:sha256:'||lower(hex(zeroblob(32))),1)",
                (path.to_str().unwrap(), end),
            )?;
            db.execute(
                "INSERT INTO recordings VALUES('sample',?1,0,?2,1)",
                (path.to_str().unwrap(), end),
            )?;
        }
        let stop = AtomicBool::new(false);
        let storage = StorageCache::default();
        let mut budget = Budget::default();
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
        });
        let p = Publisher {
            pending,
            worker,
            failures: Arc::default(),
            storage: Arc::new(StorageCache {
                available: Some(RESERVE),
                ..Default::default()
            }),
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
            triggers: Some(TriggerWindow::fixture()),
        }
    }

    #[test]
    fn refresh_detects_replacement_while_writer_is_busy_and_allows_a_final_drain() -> Result<()> {
        for motion_only in [false, true] {
            replacement_during_maintenance(motion_only)?;
        }
        Ok(())
    }

    fn replacement_during_maintenance(motion_only: bool) -> Result<()> {
        let temp = tempfile::tempdir()?;
        let mut cfg = Config::load(Path::new("cameras.example.toml"))?;
        cfg.store = Some(temp.path().join("store"));
        cfg.motion_only = motion_only;
        let store = Store::open(&cfg, false)?;
        let (p, _jobs, release) = held_queue(MAX_CLIPS + 1);
        p.storage.check(&store.media, 0, 1024)?;
        p.request_maintenance()?;
        std::fs::rename(&store.root, temp.path().join("old"))?;
        std::fs::create_dir(&store.root)?;
        let output = if motion_only {
            Output::Motion(p)
        } else {
            Output::Continuous(p)
        };
        let error = output.refresh(&cfg, &store).unwrap_err();
        assert!(error.to_string().contains("mount changed"));
        assert!(output.storage().unwrap().stale);
        // A previous measurement finishes after refresh observed the loss.
        output.writer().storage.check(&store.media, 42, 1024)?;
        assert!(output.storage().unwrap().stale);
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
        p.failures.record(true, anyhow::anyhow!("budget stop"));
        let timeout = p.finish(Instant::now()).unwrap_err();
        assert!(timeout.to_string().contains("timed out (1 pending)"));
        assert!(timeout.to_string().contains("budget stop"));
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
             WHEN NEW.path LIKE '%/motion-clip-1.mp4' AND NEW.kestrel_trigger_ms IS NOT NULL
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
    fn queued_saves_wait_for_a_bounded_productive_budget_recovery() -> Result<()> {
        let (_temp, mut cfg, store, db) = accounting_store()?;
        cfg.retention_hours = Some(1);
        let mut budget = Budget::default();
        for n in [10, 20] {
            insert(&mut budget, &db, &cfg, &store, n)?;
        }
        let (p, jobs, release) = held_queue(MAX_CLIPS + 1);
        budget.clips = p.clips.clone();
        assert!(p
            .save(&cfg.camera[0], segment(), tempfile::tempfile()?)?
            .is_none());
        let stop = AtomicBool::new(false);
        for expected in [70, 50] {
            assert!(maintain_batch(
                &db,
                &cfg,
                &store,
                60,
                &stop,
                &p.storage,
                &mut budget
            )?);
            let sample = p.storage.snapshot().unwrap();
            assert_eq!(sample.used_bytes, expected);
            assert_eq!(storage_limit(sample).is_some(), expected >= 60);
            assert_eq!(p.clips.load(Ordering::Relaxed), 1);
        }
        assert!(budget.queued_pressure.is_none());
        assert!(matches!(jobs.try_recv()?, Job::Save { .. }));
        release.send(())?;
        p.finish(Instant::now() + Duration::from_secs(1))?;

        let mut sample = Storage {
            used_bytes: MAX_CLIPS as u64 + 1,
            budget_bytes: 1,
            available_bytes: RESERVE,
            stale: false,
        };
        for _ in 0..MAX_CLIPS {
            assert!(budget.more_maintenance(sample, 1, true)?);
            sample.used_bytes -= 1;
        }
        assert!(budget.more_maintenance(sample, 1, true).is_err());
        Ok(())
    }

    #[test]
    fn runtime_retention_yields_with_a_single_maintenance_slot() -> Result<()> {
        let (_temp, mut cfg, store, db) = accounting_store()?;
        cfg.motion_only = true;
        cfg.retention_hours = Some(1);
        let mut budget = Budget::default();
        for n in 1..=33 {
            insert(&mut budget, &db, &cfg, &store, n)?;
        }
        let (p, jobs, release) = held_queue(MAX_CLIPS + 1);
        budget.clips = p.clips.clone();
        p.request_maintenance()?;
        let Job::Maintain(slot) = jobs.try_recv()? else {
            panic!("missing maintenance")
        };
        let stop = AtomicBool::new(false);
        assert!(p
            .save(&cfg.camera[0], segment(), tempfile::tempfile()?)?
            .is_none());
        assert!(maintain_batch(
            &db,
            &cfg,
            &store,
            u64::MAX,
            &stop,
            &p.storage,
            &mut budget
        )?);
        assert_eq!(
            db.query_one(
                "SELECT count(*) FROM recordings WHERE camera=?1",
                [&cfg.camera[0].id],
                |r| r.get::<_, u32>(0)
            )?,
            32
        );
        let mut ready = VecDeque::new();
        resume_after_saves(&mut ready, &jobs, slot);
        p.request_maintenance()?;
        assert!(jobs.try_recv().is_err());
        assert!(matches!(ready.pop_front(), Some(Job::Save { .. })));
        assert_eq!(p.clips.load(Ordering::Relaxed), 0);
        assert!(matches!(ready.pop_front(), Some(Job::Maintain(_))));
        assert_eq!(p.maintenance.load(Ordering::Relaxed), 0);
        release.send(())?;
        p.finish(Instant::now() + Duration::from_secs(1))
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
    fn accepted_continuous_close_can_replay_before_writer_starts() -> Result<()> {
        let (p, jobs, release) = held_queue(1);
        let output = Output::Continuous(p);
        let (_temp, _cfg, store, db) = accounting_store()?;
        let path = store.media.join("continuous-a-1-00000000.part");
        std::fs::write(&path, b"queued")?;
        let closed = Closed::prepare(
            &store,
            "a",
            &path,
            Fragment {
                timing: Some((Duration::ZERO, 1.)),
                opened: Instant::now(),
            },
            Some(Duration::from_secs(8)),
            42,
        )?;
        let Admission::Queued(reply) = output.close("a", closed)? else {
            bail!("not admitted")
        };
        drop(jobs);
        assert!(reply.recv().is_err());
        release.send(())?;
        output.finish()?;
        drop(db);
        let db = store.open_index()?;
        continuous::recover(&db, &store)?;
        assert_eq!(
            db.query_one(
                "SELECT start_time,end_time FROM recordings WHERE camera='a'",
                [],
                |r| Ok((r.get::<_, f64>(0)?, r.get::<_, f64>(1)?))
            )?,
            (1., 9.)
        );
        assert_eq!(std::fs::read(path.with_extension("mp4"))?, b"queued");
        Ok(())
    }

    #[test]
    fn closed_fragment_read_failure_is_local_for_live_and_deferred_inputs() -> Result<()> {
        use continuous::handoff::{Deferred, Handoffs};
        use std::os::unix::fs::PermissionsExt;

        let (temp, _cfg, store, db) = accounting_store()?;
        let part = store.media.join("continuous-b-1-00000000.part");
        std::fs::write(&part, b"unreadable")?;
        let fragment = || Fragment {
            timing: Some((Duration::ZERO, 10.)),
            opened: Instant::now(),
        };
        let stamp = Some(Duration::from_secs(1));
        let failed_read = || {
            Closed::from_read(
                &store,
                "b",
                fragment(),
                stamp,
                0,
                Err(std::io::Error::from_raw_os_error(nix::libc::EIO).into()),
            )
        };
        let mut budget = Budget::default();
        let closed = failed_read()?;
        assert_eq!(
            closed.finalize("b", &db, &store, &mut budget)?,
            Finalized::Untimed
        );
        if !nix::unistd::Uid::effective().is_root() {
            std::fs::set_permissions(&part, std::fs::Permissions::from_mode(0o200))?;
            let closed = Closed::prepare(&store, "b", &part, fragment(), stamp, 0);
            std::fs::set_permissions(&part, std::fs::Permissions::from_mode(0o600))?;
            assert!(closed?.receipt.is_none());
        }

        let (p, jobs, release) = held_queue(1);
        let output = Output::Continuous(p);
        let mut deferred = Deferred::new(Arc::new(Handoffs::default()), Some(failed_read()?));
        assert!(!deferred.flush(&output, "b")?);
        assert!(deferred.flush(&output, "b")?);
        assert!(jobs.try_recv().is_err());
        release.send(())?;
        output.finish()?;
        index_continuous(&db, &store, &mut budget, 12)?;
        continuous::recover(&db, &store)?;
        assert_eq!(indexed_bytes(&db)?, 62);
        assert_eq!(std::fs::read(&part)?, b"unreadable");
        assert!(!part.with_extension("mp4").exists());

        std::fs::rename(&store.root, temp.path().join("detached"))?;
        assert!(failed_read().is_err());
        Ok(())
    }

    #[test]
    fn deferred_untimed_close_leaves_the_stage_without_a_receipt_or_index() -> Result<()> {
        use continuous::handoff::{Deferred, Handoffs};
        let (_temp, _cfg, store, db) = accounting_store()?;
        let path = store.media.join("continuous-a-1-00000000.part");
        std::fs::write(&path, b"untimed")?;
        let closed = Closed::prepare(
            &store,
            "a",
            &path,
            Fragment {
                timing: None,
                opened: Instant::now(),
            },
            None,
            0,
        )?;
        assert!(closed.receipt.is_none());
        let (p, jobs, release) = held_queue(1);
        let output = Output::Continuous(p);
        let mut deferred = Deferred::new(Arc::new(Handoffs::default()), Some(closed));
        assert!(!deferred.flush(&output, "a")?);
        assert!(deferred.flush(&output, "a")?);
        assert!(jobs.try_recv().is_err());
        release.send(())?;
        output.finish()?;
        continuous::recover(&db, &store)?;
        assert_eq!(std::fs::read(path)?, b"untimed");
        assert_eq!(indexed_bytes(&db)?, 50);
        Ok(())
    }

    #[test]
    fn continuous_admission_preserves_the_close_and_distinguishes_writer_failure() -> Result<()> {
        let (p, jobs, release) = held_queue(1);
        let output = Output::Continuous(p);
        output.writer().request_maintenance()?;
        let (_temp, _cfg, store, _db) = accounting_store()?;
        let path = store.media.join("continuous-a-1-00000000.part");
        std::fs::write(&path, b"queued")?;
        let closed = Closed::prepare(
            &store,
            "a",
            &path,
            Fragment {
                timing: Some((Duration::ZERO, 1.)),
                opened: Instant::now(),
            },
            Some(Duration::from_secs(8)),
            42,
        )?;
        let Admission::Busy(closed) = output.close("a", closed)? else {
            bail!("Full queue accepted clip")
        };
        assert!(closed.receipt.is_some());
        assert_eq!(output.pending(), 0);
        drop(jobs);
        assert!(output.close("a", closed).is_err());
        release.send(())?;
        output.finish()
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
