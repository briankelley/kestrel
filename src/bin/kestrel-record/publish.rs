//! A single writer owns SQLite and every durable motion operation. Backpressure
//! and failed publication must be reported, never mistaken for a clean drain.
use super::{
    continuous, events, motion::Segment, now, store::StoreLock, Camera, Config, Fragment, Store,
    RESERVE,
};
use anyhow::{bail, ensure, Context, Result};
use kestrel_wall::activity::{Pause, Storage};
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
    paused: AtomicBool,
    buffer_low: AtomicUsize,
    #[cfg(test)]
    available: Option<u64>,
    #[cfg(test)]
    buffer_available: Option<u64>,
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

    fn pause(&self) -> Option<Pause> {
        if self.buffer_low.load(Ordering::Acquire) != 0 {
            Some(Pause::Buffer)
        } else if self.paused.load(Ordering::Acquire) {
            Some(Pause::Archive)
        } else {
            None
        }
    }

    // A failed runtime probe is also a reason to pause. Only the writer
    // can resume after measuring archive space and the motion buffer.
    fn check_buffer(&self, result: std::io::Result<u64>) -> bool {
        if result.is_ok_and(|bytes| bytes >= super::buffer::READY) {
            return true;
        }
        self.buffer_refused();
        false
    }

    fn buffer_refused(&self) {
        // Zero means ready. Even a second refusal while paused must
        // invalidate a concurrent writer's free-space measurement.
        if self
            .buffer_low
            .try_update(Ordering::AcqRel, Ordering::Acquire, |n| {
                Some(n.wrapping_add(1).max(1))
            })
            == Ok(0)
        {
            eprintln!("Capture paused. Check free space on the motion buffer filesystem.");
        }
    }

    fn resume(&self, motion: bool, available: impl FnOnce() -> std::io::Result<u64>) -> bool {
        let before = self.buffer_low.load(Ordering::Acquire);
        if self.pause().is_none()
            || (motion && !self.check_buffer(available()))
            || self
                .buffer_low
                .compare_exchange(before, 0, Ordering::AcqRel, Ordering::Acquire)
                .is_err()
        {
            return false;
        }
        self.paused.store(false, Ordering::Release);
        true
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

fn can_resume_saves(sample: Storage) -> bool {
    !sample.stale && storage_limit(sample).is_none()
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
    (!reasons.is_empty()).then(|| reasons.join(" "))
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
    reserved_bytes: u64,
    retention: events::Retention,
    interrupted: events::Interrupted,
    continuous: continuous::Sweep,
    resume_pages: bool,
    camera_retention: std::collections::HashMap<String, events::Retention>,
}

// Never spend a whole runtime page hashing old clips ahead of a new save.
// One productive claim per turn still allows progress under sustained load.
fn yield_expiry(stop: &AtomicBool, clips: &AtomicUsize, processed: usize) -> bool {
    stop.load(Ordering::Relaxed) || (processed != 0 && clips.load(Ordering::Relaxed) != 0)
}

impl Budget {
    // Take the previous observation before a fallible operation. Even a
    // partly committed expiry batch then forces a fresh count on failure.
    fn take(&mut self, db: &Connection) -> Option<Total> {
        if self
            .total
            .as_ref()
            .is_some_and(|t| t.local_changes != db.total_changes())
        {
            self.invalidate_pins();
        }
        self.total.take()
    }

    fn publish(
        &mut self,
        db: &Connection,
        store: &Store,
        camera: &Camera,
        segment: &Segment,
        file: File,
    ) -> Result<events::Publication> {
        let previous = self.take(db);
        let added = events::save_from(db, store, camera, segment, file)?;
        self.retention.published(segment.end);
        if let Some(cursor) = self.camera_retention.get_mut(&camera.id) {
            cursor.published(segment.end);
        }
        self.added(db, previous, added.bytes);
        Ok(added)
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
        let batch = self.retention.expire_until(db, store, cutoff, None, |n| {
            yield_expiry(stop, &self.clips, n)
        })?;
        Ok(self.removed(db, previous, batch))
    }

    // Take account of earlier eligibility changes before recording just
    // the writes made by classifier result and skip transactions. Neither
    // moves footage or releases a bookmark. Desk edits invalidate below.
    fn annotations<T>(&mut self, db: &Connection, write: impl FnOnce() -> T) -> T {
        let previous = self.take(db);
        let result = write();
        self.added(db, previous, 0);
        result
    }

    fn service(
        &mut self,
        control: &mut super::desk::Control,
        db: &Connection,
        store: &Store,
        cfg: &Config,
    ) {
        if self.annotations(db, || control.tick(db, store, cfg)) {
            self.invalidate_pins();
            self.continuous.revisit_holds();
        }
    }

    // An unpinned clip can predate the watermark of every camera.
    fn invalidate_pins(&mut self) {
        self.retention = events::Retention::default();
        self.camera_retention.clear();
        self.resume_pages = false;
        self.total = None;
    }

    #[cfg(test)]
    fn expire_cameras(
        &mut self,
        db: &Connection,
        store: &Store,
        cfg: &Config,
        now: f64,
    ) -> Result<usize> {
        self.expire_cameras_until(db, store, cfg, now, &AtomicBool::new(false))
    }

    fn expire_cameras_until(
        &mut self,
        db: &Connection,
        store: &Store,
        cfg: &Config,
        now: f64,
        stop: &AtomicBool,
    ) -> Result<usize> {
        // A pressure continuation advances only unfinished sweeps. Two
        // different page lengths must not restart each other indefinitely.
        if !self.resume_pages || self.interrupted.scanning() {
            let previous = self.take(db);
            let retry = self
                .interrupted
                .retry(db, store, |n| yield_expiry(stop, &self.clips, n))?;
            let resumed = self.removed(db, previous, retry);
            if self.interrupted.take_restored() {
                self.invalidate_pins();
            }
            if resumed != 0 || stop.load(Ordering::Relaxed) {
                return Ok(resumed);
            }
        }
        if !self.resume_pages || self.continuous.retrying() {
            let previous = self.take(db);
            let retry = self
                .continuous
                .retry(db, store, |n| yield_expiry(stop, &self.clips, n))?;
            let resumed = self.removed(db, previous, retry);
            if resumed != 0 || stop.load(Ordering::Relaxed) {
                return Ok(resumed);
            }
        }
        let resume_pages = std::mem::take(&mut self.resume_pages);
        if cfg.recording.is_empty() {
            // Preserve expiry across cameras removed from older profiles.
            return match cfg.recording_default().retention_hours {
                Some(hours) => self.expire_until(db, store, now - f64::from(hours) * 3600., stop),
                None => Ok(0),
            };
        }
        // After an empty pass under pressure, only advance continuous
        // cursors that still have pages. Restarting completed cameras on
        // each turn could keep two uneven scans chasing each other forever.
        // With overrides, retired camera IDs are held. Never use another
        // camera's shorter cutoff. Stop after one productive batch per tick.
        for cam in &cfg.camera {
            let rule = cfg.policy(&cam.id);
            let Some(hours) = rule.retention_hours else {
                continue;
            };
            if resume_pages && !rule.motion() && !self.continuous.scanning(Some(&cam.id)) {
                continue;
            }
            let cutoff = now - f64::from(hours) * 3600.;
            let previous = self.take(db);
            let batch = if rule.motion() {
                self.camera_retention
                    .entry(cam.id.clone())
                    .or_default()
                    .expire_until(db, store, cutoff, Some(&cam.id), |n| {
                        yield_expiry(stop, &self.clips, n)
                    })?
            } else {
                let mut batch = self.continuous.expire(db, store, &cam.id, cutoff, |n| {
                    yield_expiry(stop, &self.clips, n)
                })?;
                // A committed but unreadable or disputed claim is not free space.
                if batch.removed_bytes == 0 {
                    batch.processed = 0;
                }
                batch
            };
            let count = self.removed(db, previous, batch);
            if count != 0 {
                return Ok(count);
            }
        }
        Ok(0)
    }

    fn scanning(&self) -> bool {
        self.interrupted.scanning()
            || self.continuous.retrying()
            || self.continuous.scanning(None)
            || self.retention.scanning()
            || self
                .camera_retention
                .values()
                .any(events::Retention::scanning)
    }

    fn removed(&mut self, db: &Connection, previous: Option<Total>, batch: events::Batch) -> usize {
        self.reserved_bytes = self.reserved_bytes.saturating_add(batch.reserved_bytes);
        self.total = previous.and_then(|mut total| {
            total.bytes = total.bytes.checked_sub(batch.removed_bytes)?;
            total.local_changes = db.total_changes();
            Some(total)
        });
        batch.processed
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
    motion_switch: Option<super::pause::Switch>,
    classifiers: super::objects::Shutdown,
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
    Mixed(Publisher),
}

#[cfg(test)]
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

// A full store can need another page, even if every row was protected.
// Check the stop flag, catalog and limits on every continuation.
fn maintain_batch(
    db: &Connection,
    cfg: &Config,
    store: &Store,
    limit: u64,
    stop: &AtomicBool,
    storage: &StorageCache,
    budget: &mut Budget,
) -> Result<bool> {
    if stop.load(Ordering::Relaxed) {
        return Ok(false);
    }
    let as_of = now();
    let mut measure = || -> Result<_> {
        store.verify_catalog(cfg, db)?;
        let expired = budget.expire_cameras_until(db, store, cfg, as_of, stop)?;
        if stop.load(Ordering::Relaxed) {
            return Ok(None);
        }
        let mut effective = limit.saturating_sub(budget.reserved_bytes);
        let mut used = budget.used(db)?;
        if expired == 0 && used >= effective && !budget.scanning() {
            // Confirm the full index before reporting a budget stop. Avoid
            // rescanning between productive backlog batches.
            budget.total = None;
            used = budget.used(db)?;
            if budget.reserved_bytes != 0 {
                // A verified partial can be moved off the store while capture
                // is paused. Recount the remaining deduction before deciding.
                let reserved = events::refresh_reserve(store, db)?;
                store.verify_catalog(cfg, db)?;
                budget.reserved_bytes = reserved;
                effective = limit.saturating_sub(reserved);
            }
        }
        Ok(Some((
            storage.check(&store.media, used, effective)?,
            expired,
        )))
    };
    // Keep a trustworthy last observation when the limit itself stops
    // capture. Only a failed verification or measurement invalidates it.
    let Some((sample, expired)) = measure().inspect_err(|_| storage.mark_stale())? else {
        return Ok(false);
    };
    let queued = budget.clips.load(Ordering::Relaxed) > 0;
    let Some(reason) = storage_limit(sample) else {
        if storage.resume(cfg.any_motion(), || {
            #[cfg(test)]
            if let Some(bytes) = storage.buffer_available {
                return Ok(bytes);
            }
            fs2::available_space(glib::user_runtime_dir())
        }) {
            eprintln!("Recording space available again. Resuming capture.");
        }
        return Ok(expired > 0 && queued);
    };
    // A claimed recording can already be missing. An index deletion
    // alone does not prove there is space to continue capturing. Tell
    // every input to drain before yielding to the bounded accepted queue.
    // The next periodic check can resume capture after a fresh measurement.
    if queued {
        if !storage.paused.swap(true, Ordering::Release) {
            eprintln!("{reason} Capture paused while accepted clips finish.");
        }
        budget.resume_pages |= budget.scanning();
        return Ok(false);
    }
    if budget.scanning() || expired != 0 {
        // A productive final page can still leave the disk below reserve.
        // Drain active inputs even when the writer queue is empty.
        if !storage.paused.swap(true, Ordering::Release) {
            eprintln!("{reason} Capture paused while checking further expiry pages.");
        }
        if expired == 0 {
            budget.resume_pages = true;
        }
        return Ok(true);
    }
    // A protected store must still accept release requests through
    // its only writer. Keep the control loop and mount checks alive
    // while the camera pipelines drain. Resume only on a fresh,
    // successful measurement, never merely on a release request.
    let holds = db.table_exists(Some("main"), "kestrel_bookmarks")?
        && db.query_row(
            "SELECT EXISTS(SELECT 1 FROM main.kestrel_bookmarks WHERE protected=1)",
            [],
            |r| r.get::<_, bool>(0),
        )?;
    if storage.pause().is_some()
        || holds
        || (budget.reserved_bytes != 0 && sample.used_bytes < limit)
        || events::Interrupted::unfinished(db)?
        || budget.continuous.unfinished(db)?
    {
        if !storage.paused.swap(true, Ordering::Release) {
            eprintln!("{reason} Capture paused. Check open expiry claims, release protected footage or free space to resume.");
        }
        return Ok(false);
    }
    bail!("{reason} Restart the recorder once there is room to record.")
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
        let mut control = super::desk::Control::new(&db, &cfg);
        let motion_switch = control.motion.clone();
        // Keep the same authenticated listener through recovery and normal
        // operation. No camera can start until recovery and accounting finish.
        if !stop.load(Ordering::Relaxed) {
            budget.reserved_bytes = events::replay(
                &db,
                &store,
                || stop.load(Ordering::Relaxed),
                || {
                    store.verify_catalog(&cfg, &db)?;
                    control.tick(&db, &store, &cfg);
                    Ok(())
                },
            )?;
            // Never compete with journal recovery for index build space.
            if !stop.load(Ordering::Relaxed) {
                super::store::prepare_camera_time(&db, store.check_space().unwrap_or_default())?;
            }
        }
        let classifiers = control.objects.shutdown.clone();
        // Before opening cameras the writer can spend its full turn on
        // maintenance, but must accept desk edits between bounded batches.
        while !stop.load(Ordering::Relaxed) {
            budget.service(&mut control, &db, &store, &cfg);
            if !maintain_batch(&db, &cfg, &store, limit, &stop, &storage, &mut budget)? {
                break;
            }
        }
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
                loop {
                    if !stop.load(Ordering::Relaxed) {
                        budget.service(&mut control, &index, &store, &cfg);
                    }
                    let job = match ready
                        .pop_front()
                        .map_or_else(|| jobs.recv_timeout(Duration::from_millis(150)), Ok)
                    {
                        Ok(job) => job,
                        Err(mpsc::RecvTimeoutError::Timeout) => continue,
                        Err(mpsc::RecvTimeoutError::Disconnected) => break,
                    };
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
                            file,
                            slot: _slot,
                        } => budget
                            .publish(&index, &store, &camera, &segment, file)
                            .map(|published| {
                                budget.annotations(&index, || {
                                    control.objects.submit(&index, &store, published)
                                })
                            })
                            .with_context(|| format!("{}: cannot publish motion clip", camera.id)),
                        Job::Maintain(slot) => {
                            maintain_batch(&index, &cfg, &store, limit, &stop, &checks, &mut budget)
                                .map(|more| {
                                    if more {
                                        // A save may arrive after the pressure check. Only
                                        // yield to it on a verified, in-budget observation.
                                        if checks.snapshot().is_some_and(can_resume_saves) {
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
            motion_switch,
            classifiers,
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
        loop {
            let reaped = self.classifiers.cancel_and_reap();
            if self.worker.is_finished() && reaped {
                break;
            }
            if Instant::now() >= deadline {
                if self.worker.is_finished() && !reaped {
                    return self
                        .failures
                        .result(Err(anyhow::anyhow!("Classifier shutdown timed out")));
                }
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
        Ok(match (cfg.any_motion(), cfg.any_continuous()) {
            (true, true) => Self::Mixed(writer),
            (true, false) => Self::Motion(writer),
            _ => Self::Continuous(writer),
        })
    }

    #[cfg(test)]
    pub fn occupy_slot(&self) -> impl Drop {
        Slot::reserve(&self.writer().clips, MAX_CLIPS).unwrap()
    }

    pub fn close(&self, camera: &str, closed: Closed) -> Result<Admission> {
        let (Self::Continuous(writer) | Self::Mixed(writer)) = self else {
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
            Self::Motion(p) | Self::Mixed(p) => Ok(p),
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
        if matches!(self, Self::Motion(_) | Self::Mixed(_)) {
            self.writer()
                .storage
                .check_buffer(fs2::available_space(glib::user_runtime_dir()));
        }
        self.writer().request_maintenance()
    }

    fn writer(&self) -> &Publisher {
        match self {
            Self::Continuous(p) | Self::Motion(p) | Self::Mixed(p) => p,
        }
    }

    pub fn buffer_refused(&self) {
        self.writer().storage.buffer_refused();
    }

    pub fn paused(&self) -> bool {
        self.pause().is_some()
    }

    pub fn pause(&self) -> Option<Pause> {
        self.writer().storage.pause()
    }

    pub fn motion_status(&self) -> Option<kestrel_wall::activity::MotionStatus> {
        self.writer().motion_switch.as_ref()?.status()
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
        let (Self::Continuous(p) | Self::Motion(p) | Self::Mixed(p)) = self;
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
        assert!(can_resume_saves(sample));
        assert!(!can_resume_saves(Storage {
            stale: true,
            ..sample
        }));
        sample.available_bytes -= 1;
        // Even a productive expiry page must not yield to queued saves
        // when it only removed an index entry and the disk is still low.
        assert!(!can_resume_saves(sample));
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
        assert!(!can_resume_saves(sample));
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
        budget
            .publish(db, store, &cfg.camera[0], &segment, file)
            .map(|_| ())
    }

    #[test]
    fn a_low_runtime_probe_pauses_before_any_disk_pressure_without_stopping_the_writer() {
        let storage = StorageCache::default();
        assert_eq!(storage.pause(), None);
        assert!(!storage.check_buffer(Ok(super::super::buffer::RESERVE)));
        assert_eq!(storage.pause(), Some(Pause::Buffer));
        assert!(storage.check_buffer(Ok(u64::MAX)));
        assert_eq!(storage.pause(), Some(Pause::Buffer));
        assert!(!storage.resume(true, || Ok(0)));
        assert!(storage.resume(true, || Ok(u64::MAX)));
        assert_eq!(storage.pause(), None);
    }

    #[test]
    fn a_newer_buffer_refusal_survives_the_writers_resume_check() {
        let storage = StorageCache::default();
        storage.buffer_refused();
        assert!(!storage.resume(true, || {
            storage.buffer_refused();
            Ok(u64::MAX)
        }));
        assert_eq!(storage.pause(), Some(Pause::Buffer));
        assert!(storage.resume(true, || Ok(u64::MAX)));
        assert_eq!(storage.pause(), None);
    }

    #[test]
    fn resume_requires_fresh_buffer_space_only_for_motion_or_mixed() {
        let storage = StorageCache::default();
        storage.paused.store(true, Ordering::Release);
        assert!(!storage.resume(true, || Err(std::io::ErrorKind::PermissionDenied.into())));
        assert!(!storage.resume(true, || Ok(super::super::buffer::RESERVE)));
        assert!(storage.paused.load(Ordering::Acquire));
        assert!(!storage.resume(true, || Ok(super::super::buffer::RESERVE + 4096)));
        assert!(storage.resume(true, || Ok(super::super::buffer::READY)));
        assert!(!storage.paused.load(Ordering::Acquire));
        storage.paused.store(true, Ordering::Release);
        assert!(storage.resume(false, || panic!(
            "continuous capture needs no motion buffer"
        )));
    }

    #[test]
    fn retry_skips_a_page_of_nonlocal_claims_and_checks_the_persisted_version() -> Result<()> {
        let (_temp, cfg, store, db) = accounting_store()?;
        let mut budget = Budget::default();
        insert(&mut budget, &db, &cfg, &store, 5)?;
        insert(&mut budget, &db, &cfg, &store, 6)?;
        db.execute_batch(
            "WITH RECURSIVE n(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM n WHERE i<16)
             INSERT INTO kestrel_motion_expiry SELECT '/former/'||i,'other',0,1,1,1,'bad',2,2 FROM n;
             UPDATE motion_clips SET state=2 WHERE start_time IN (5,6);
             INSERT INTO kestrel_motion_expiry
             SELECT path,camera,start_time,end_time,bytes,inode,modified,state,end_time+1
             FROM motion_clips WHERE state=2;
             UPDATE kestrel_motion_expiry SET camera='other' WHERE start_time=5;",
        )?;
        let mut retry = events::Interrupted::default();
        assert_eq!(retry.retry(&db, &store, |_| false)?.processed, 0);
        assert_eq!(retry.retry(&db, &store, |_| true)?.processed, 0);
        let batch = retry.retry(&db, &store, |_| false)?;
        assert_eq!((batch.processed, batch.removed_bytes), (1, 6));
        assert!(store.media.join("motion-segment-5.mp4").exists());
        assert!(!store.media.join("motion-segment-6.mp4").exists());
        Ok(())
    }

    #[test]
    fn full_protected_store_accepts_release_before_restarting_capture() -> Result<()> {
        use kestrel_wall::activity::desk::{change, Action, Answer};
        for (startup, interrupted) in [(true, false), (false, false), (true, true)] {
            let (_temp, mut cfg, store, db) = accounting_store()?;
            cfg.retention_hours = Some(1);
            let store = Arc::new(store);
            let lock = Arc::new(store.lock()?);
            super::super::desk::tables(&db)?;
            insert(&mut Budget::default(), &db, &cfg, &store, 5)?;
            let path = store.media.join("motion-segment-5.mp4");
            if interrupted {
                db.execute_batch(
                    "UPDATE motion_clips SET state=2 WHERE start_time=5;
                     INSERT INTO kestrel_motion_expiry
                     SELECT path,camera,start_time,end_time,bytes,inode,modified,state,end_time+1
                     FROM motion_clips WHERE state=2;",
                )?;
            }
            // Simulate a missed late pin on an older index and restart.
            db.execute_batch("INSERT INTO kestrel_bookmarks VALUES(1,'gate','Test',5,6,1)")?;
            super::super::desk::tables(&db)?;
            // A second hold needs its own release before the clip can expire.
            db.execute_batch("INSERT INTO kestrel_bookmarks VALUES(2,'gate','Second',5,6,1)")?;
            super::super::desk::tables(&db)?;
            if interrupted {
                events::recover(&db, &store)?;
                assert!(path.exists());
            }
            let generation = db.query_row(
                "SELECT generation FROM kestrel_notebook WHERE id=1",
                [],
                |row| row.get(0),
            )?;
            let holds = [1, 2].map(|id| {
                db.query_row(
                    "SELECT activation FROM kestrel_hold_tokens WHERE bookmark_id=?1",
                    [id],
                    |r| r.get::<_, [u8; 16]>(0),
                )
                .unwrap()
            });
            let stop = Arc::new(AtomicBool::new(!startup));
            let output = Output::new(db, &cfg, store.clone(), lock, 54, stop.clone())?;
            let check = || -> Result<()> {
                output.writer().request_maintenance()?;
                let deadline = Instant::now() + Duration::from_secs(3);
                while output.writer().maintenance.load(Ordering::Relaxed) != 0 {
                    assert!(Instant::now() < deadline);
                    thread::sleep(Duration::from_millis(10));
                }
                assert!(!stop.load(Ordering::Relaxed));
                Ok(())
            };
            if !startup {
                assert!(!output.paused());
                stop.store(false, Ordering::Relaxed);
                check()?;
            }
            assert!(output.paused());
            assert_eq!(output.storage().unwrap().used_bytes, 55);
            for (id, activation) in [1, 2].into_iter().zip(holds) {
                assert_eq!(std::fs::read(&path)?, vec![1; 5]);
                assert_eq!(
                    change(
                        &cfg,
                        &Action::Release {
                            id,
                            generation,
                            activation
                        }
                    )?,
                    Answer::Saved
                );
                // Success on the desk is insufficient to start recording.
                assert!(output.paused());
                check()?;
            }
            assert!(!path.exists());
            let sample = output.storage().unwrap();
            assert_eq!(sample.used_bytes, 50);
            let low_buffer =
                fs2::available_space(glib::user_runtime_dir())? < super::super::buffer::READY;
            assert_eq!(
                output.paused(),
                sample.available_bytes < RESERVE || low_buffer
            );
            output.finish()?;
        }
        Ok(())
    }

    #[test]
    fn startup_restores_only_verified_interrupted_holds_to_free_names() -> Result<()> {
        use std::{fs, os::unix::fs::DirBuilderExt};
        let (_temp, cfg, store, db) = accounting_store()?;
        events::prepare(&db, &cfg, &store, 100)?;
        let dir = store.media.join(".kestrel-expiring");
        fs::DirBuilder::new().mode(0o700).create(&dir)?;
        let mut budget = Budget::default();
        let mut clips = Vec::new();
        for n in 5..=7 {
            insert(&mut budget, &db, &cfg, &store, n)?;
            let staged = store.media.join(format!("continuous-garage-1-{n:08}.part"));
            fs::write(&staged, b"video")?;
            continuous::Stage::open(&store, "garage", &staged)?.publish(
                &db,
                &store,
                f64::from(n),
                f64::from(n) + 1.,
            )?;
            for file in [
                store.media.join(format!("motion-segment-{n}.mp4")),
                staged.with_extension("mp4"),
            ] {
                let retired = dir.join(file.file_name().unwrap());
                let original = fs::read(&file)?;
                fs::rename(&file, &retired)?;
                if n == 6 {
                    fs::write(&file, b"replacement")?;
                }
                if n == 7 {
                    let mtime = retired.metadata()?.modified()?;
                    fs::write(&retired, vec![2; original.len()])?;
                    File::open(&retired)?.set_modified(mtime)?;
                }
                clips.push((n, file, retired, original));
            }
        }
        db.execute_batch("UPDATE motion_clips SET state=2 WHERE camera='gate';
             INSERT INTO kestrel_motion_expiry
             SELECT path,camera,start_time,end_time,bytes,inode,modified,state,end_time+1
             FROM motion_clips WHERE state=2;
             UPDATE kestrel_continuous_clips SET state=2;
             INSERT INTO kestrel_bookmarks VALUES(1,'gate','Hold',5,9,1),(2,'garage','Hold',5,9,1);")?;
        drop(db);
        for _ in 0..2 {
            let db = store.open_index()?;
            events::prepare(&db, &cfg, &store, 100)?;
            let reader = kestrel_wall::model::Archive::motion_reader(&cfg)?;
            for camera in &cfg.camera {
                let clip = reader
                    .verified_clip_at(camera, 5.5, || true)?
                    .context("Restored hold cannot play")?;
                assert_eq!(reader.open_clip(&clip)?.metadata()?.len(), 5);
                assert!(reader.verified_clip_at(camera, 6.5, || true)?.is_none());
                assert!(reader.verified_clip_at(camera, 7.5, || true)?.is_none());
            }
            for (n, file, retired, original) in &clips {
                match n {
                    5 => {
                        assert_eq!(&fs::read(file)?, original);
                        assert!(!retired.exists());
                    }
                    6 => {
                        assert_eq!(fs::read(file)?, b"replacement");
                        assert_eq!(&fs::read(retired)?, original);
                    }
                    _ => {
                        assert!(!file.exists());
                        assert_eq!(fs::read(retired)?, vec![2; original.len()]);
                    }
                }
            }
            assert_eq!(
                db.query_one("SELECT COUNT(*) FROM kestrel_protected", [], |r| r
                    .get::<_, usize>(0))?,
                6
            );
            assert_eq!(
                db.query_one(
                    "SELECT state FROM motion_clips WHERE camera='gate' AND start_time=5",
                    [],
                    |r| r.get::<_, usize>(0)
                )?,
                1
            );
            assert_eq!(
                db.query_one("SELECT COUNT(*) FROM kestrel_motion_expiry", [], |r| r
                    .get::<_, usize>(0))?,
                2
            );
        }
        Ok(())
    }

    #[test]
    fn enrolled_continuous_playback_rechecks_the_seal_and_journal() -> Result<()> {
        use kestrel_wall::model::Archive;
        use std::fs;
        let (_temp, cfg, store, db) = accounting_store()?;
        events::prepare(&db, &cfg, &store, 100)?;
        let stage = store.media.join("continuous-gate-1-00000001.part");
        fs::write(&stage, b"video")?;
        continuous::Stage::open(&store, "gate", &stage)?.publish(&db, &store, 8., 9.)?;
        let file = stage.with_extension("mp4");
        let time = file.metadata()?.modified()?;
        let reader = Archive::motion_reader(&cfg)?;
        let lookup = || reader.verified_clip_at(&cfg.camera[0], 8.5, || true);
        let clip = lookup()?.context("Original continuous clip unavailable")?;
        for data in [b"other", b"video"] {
            fs::write(&file, data)?;
            File::open(&file)?.set_modified(time)?;
            assert_eq!(lookup()?.is_some(), data == b"video");
            assert_eq!(reader.open_clip(&clip).is_ok(), data == b"video");
        }
        db.execute("UPDATE kestrel_continuous_clips SET modified='invalid'", [])?;
        assert!(reader.open_clip(&clip).is_err());
        assert!(lookup()?.is_none());
        db.execute("DELETE FROM kestrel_continuous_clips", [])?;
        assert!(reader.open_clip(&clip).is_err());
        // A new lookup of an unenrolled legacy recording still works.
        assert!(lookup()?.is_some());
        Ok(())
    }

    #[test]
    fn motion_and_continuous_publication_join_each_active_hold() -> Result<()> {
        let (_temp, cfg, store, db) = accounting_store()?;
        super::super::desk::tables(&db)?;
        db.execute_batch(
            "INSERT INTO kestrel_bookmarks VALUES
            (1,'gate','First',5,8,1),(2,'gate','Second',6,7,1),
            (3,'gate','Released',5,7,0),(4,'garage','Other',5,8,1)",
        )?;
        crate::desk::repair(&db)?;
        let mut budget = Budget::default();
        for n in [4, 5, 6, 7, 8] {
            insert(&mut budget, &db, &cfg, &store, n)?;
        }
        let path = store.media.join("continuous-garage-1-00000001.part");
        std::fs::write(&path, b"video")?;
        continuous::Stage::open(&store, "garage", &path)?.publish(&db, &store, 5., 7.)?;
        let held = || -> Result<Vec<(i64, String)>> {
            let mut statement = db.prepare(
                "SELECT bookmark_id,path FROM kestrel_protected ORDER BY bookmark_id,path",
            )?;
            let list = statement
                .query_map([], |row| Ok((row.get(0)?, row.get::<_, String>(1)?)))?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            Ok(list)
        };
        let pins = held()?;
        assert_eq!(pins.len(), 5);
        for ((actual, path), (id, name)) in pins.iter().zip([
            (1, "motion-segment-5.mp4"),
            (1, "motion-segment-6.mp4"),
            (1, "motion-segment-7.mp4"),
            (2, "motion-segment-6.mp4"),
            (4, "continuous-garage-1-00000001.mp4"),
        ]) {
            assert_eq!(*actual, id);
            assert!(path.ends_with(name));
        }
        assert_eq!(budget.expire(&db, &store, 20.)?, 2);
        assert_eq!(continuous::expire(&db, &store, "garage", 20.)?.processed, 0);
        assert_eq!(held()?, pins);
        Ok(())
    }

    #[test]
    fn suppressed_pin_keeps_publication_pending_until_recovery() -> Result<()> {
        for trigger in [
            "AFTER INSERT ON recordings BEGIN
                UPDATE kestrel_hold_tokens SET activation=x'01010101010101010101010101010101';
             END",
            "AFTER INSERT ON kestrel_protected BEGIN DELETE FROM kestrel_hold_tokens; END",
            "BEFORE INSERT ON kestrel_protected BEGIN SELECT RAISE(IGNORE); END",
            "AFTER INSERT ON kestrel_protected BEGIN
                DELETE FROM kestrel_protected WHERE bookmark_id=NEW.bookmark_id;
                UPDATE kestrel_bookmarks SET protected=0 WHERE id=NEW.bookmark_id;
             END",
        ] {
            let (_temp, cfg, store, db) = accounting_store()?;
            super::super::desk::tables(&db)?;
            db.execute_batch(&format!(
                "INSERT INTO kestrel_bookmarks VALUES(1,'gate','Foo',5,8,1);
                 INSERT INTO kestrel_hold_tokens VALUES(1,zeroblob(16));
                 CREATE TEMP TRIGGER skip_pin {trigger}"
            ))?;
            assert!(insert(&mut Budget::default(), &db, &cfg, &store, 6).is_err());
            let path = store.media.join("continuous-gate-1-00000001.part");
            std::fs::write(&path, b"video")?;
            assert!(continuous::Stage::open(&store, "gate", &path)?
                .publish(&db, &store, 5., 7.)
                .is_err());
            let count = || -> Result<(usize, usize)> {
                Ok(db.query_row(
                    "SELECT (SELECT COUNT(*) FROM recordings WHERE camera='gate'),
                (SELECT COUNT(*) FROM kestrel_protected)",
                    [],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )?)
            };
            assert_eq!(count()?, (0, 0));
            assert!(db
                .prepare(
                    "SELECT 1 FROM kestrel_hold_tokens
                          WHERE bookmark_id=1 AND activation=zeroblob(16)"
                )?
                .exists([])?);
            db.execute_batch("DROP TRIGGER skip_pin")?;
            events::prepare(&db, &cfg, &store, 100)?;
            assert_eq!(count()?, (2, 2));
            assert_eq!(std::fs::read(path.with_extension("mp4"))?, b"video");
            assert_eq!(
                std::fs::read(store.media.join("motion-segment-6.mp4"))?,
                vec![1; 6]
            );
        }
        Ok(())
    }

    #[test]
    fn live_retry_restores_verified_held_motion_after_access_returns() -> Result<()> {
        use std::{
            fs,
            os::unix::fs::{DirBuilderExt, PermissionsExt},
        };
        if nix::unistd::Uid::effective().is_root() {
            return Ok(());
        }
        let (_temp, mut cfg, store, db) = accounting_store()?;
        cfg.retention_hours = Some(1);
        events::prepare(&db, &cfg, &store, 100)?;
        let mut budget = Budget::default();
        insert(&mut budget, &db, &cfg, &store, 5)?;
        let file = store.media.join("motion-segment-5.mp4");
        let dir = store.media.join(".kestrel-expiring");
        fs::DirBuilder::new().mode(0o700).create(&dir)?;
        let held = dir.join(file.file_name().unwrap());
        fs::rename(&file, &held)?;
        fs::set_permissions(&held, fs::Permissions::from_mode(0o000))?;
        db.execute_batch("UPDATE motion_clips SET state=2 WHERE camera='gate';
            INSERT INTO kestrel_motion_expiry SELECT path,camera,start_time,end_time,bytes,inode,modified,state,end_time+1
            FROM motion_clips WHERE state=2;
            INSERT INTO kestrel_bookmarks VALUES(1,'gate','Hold',5,9,1);")?;
        events::prepare(&db, &cfg, &store, 100)?;
        budget.expire_cameras(&db, &store, &cfg, 7200.)?;
        assert!(held.exists() && !file.exists());
        fs::set_permissions(&held, fs::Permissions::from_mode(0o600))?;
        budget.expire_cameras(&db, &store, &cfg, 7200.)?;
        assert!(file.exists() && !held.exists());
        assert!(!events::Interrupted::unfinished(&db)?);
        assert_eq!(budget.used(&db)?, 55);
        budget.expire_cameras(&db, &store, &cfg, 7200.)?;
        assert!(file.exists());
        db.execute_batch(
            "DELETE FROM kestrel_protected; UPDATE kestrel_bookmarks SET protected=0;",
        )?;
        budget.invalidate_pins();
        budget.expire_cameras(&db, &store, &cfg, 7200.)?;
        assert!(!file.exists());
        assert_eq!(budget.used(&db)?, 50);
        Ok(())
    }

    #[test]
    fn released_unreadable_motion_claim_waits_while_other_clips_expire() -> Result<()> {
        use std::os::unix::fs::PermissionsExt;
        if nix::unistd::Uid::effective().is_root() {
            return Ok(());
        }
        let (_temp, cfg, store, db) = accounting_store()?;
        let mut budget = Budget::default();
        for n in [5, 6] {
            insert(&mut budget, &db, &cfg, &store, n)?;
        }
        let file = store.media.join("motion-segment-5.mp4");
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o000))?;
        db.execute_batch(
            "UPDATE motion_clips SET state=2 WHERE start_time IN (5,6);
             INSERT INTO kestrel_motion_expiry
             SELECT path,camera,start_time,end_time,bytes,inode,modified,state,end_time+1
             FROM motion_clips WHERE state=2 ORDER BY start_time;
             INSERT INTO kestrel_protected SELECT path,1 FROM motion_clips WHERE state=2;",
        )?;
        events::recover(&db, &store)?;
        db.execute_batch("DELETE FROM kestrel_protected")?;
        let cache = StorageCache::default();
        let stop = AtomicBool::new(false);
        maintain(&db, &cfg, &store, 54, &stop, &cache, &mut budget)?;
        assert!(cache.paused.load(Ordering::Acquire));
        assert_eq!(cache.snapshot().unwrap().used_bytes, 55);
        assert!(file.exists());
        assert!(!store.media.join("motion-segment-6.mp4").exists());
        events::recover(&db, &store)?;
        assert_eq!(
            db.query_one("SELECT start_time FROM kestrel_motion_expiry", [], |r| r
                .get::<_, f64>(0))?,
            5.
        );
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o600))?;
        maintain(&db, &cfg, &store, 54, &stop, &cache, &mut budget)?;
        assert!(!file.exists());
        assert_eq!(cache.snapshot().unwrap().used_bytes, 50);
        Ok(())
    }

    #[test]
    fn paused_capture_retries_an_unreadable_continuous_expiry() -> Result<()> {
        use std::os::unix::fs::PermissionsExt;
        if nix::unistd::Uid::effective().is_root() {
            return Ok(());
        }
        let (_temp, mut cfg, store, db) = accounting_store()?;
        cfg.motion_only = false;
        let mut policy = cfg.recording_default();
        policy.retention_hours = Some(1);
        cfg.recording.insert("garage".into(), policy);
        events::prepare(&db, &cfg, &store, 100)?;
        let staged = store.media.join("continuous-garage-1-00000001.part");
        std::fs::write(&staged, b"video")?;
        continuous::Stage::open(&store, "garage", &staged)?.publish(&db, &store, 5., 7.)?;
        let file = staged.with_extension("mp4");
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o000))?;
        let cache = StorageCache::default();
        let mut budget = Budget::default();
        let stop = AtomicBool::new(false);
        for _ in 0..2 {
            maintain(&db, &cfg, &store, 54, &stop, &cache, &mut budget)?;
            assert!(file.exists());
            assert_eq!(cache.snapshot().unwrap().used_bytes, 55);
            assert!(cache.paused.load(Ordering::Acquire));
        }
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o600))?;
        maintain(&db, &cfg, &store, 54, &stop, &cache, &mut budget)?;
        assert!(!file.exists());
        let sample = cache.snapshot().unwrap();
        assert_eq!(sample.used_bytes, 50);
        assert_eq!(
            cache.paused.load(Ordering::Acquire),
            sample.available_bytes < RESERVE
        );
        Ok(())
    }

    #[test]
    fn startup_accepts_release_before_the_next_continuous_claim_page() -> Result<()> {
        use kestrel_wall::activity::desk::{change, Action, Answer};

        let (_temp, cfg, store, db) = accounting_store()?;
        events::prepare(&db, &cfg, &store, 100)?;
        db.execute_batch(
            "WITH RECURSIVE n(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM n WHERE i<64)
             INSERT INTO kestrel_continuous_clips
             SELECT 'unknown-'||i,'garage',1.,2.,1,1,x'01',1,2 FROM n;
             WITH RECURSIVE n(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM n WHERE i<64)
             INSERT INTO motion_clips SELECT 'held-'||i,'garage',1.,2.,1,1,x'01',2 FROM n;
             INSERT INTO kestrel_bookmarks VALUES(1,'garage','Test',5,7,1);",
        )?;
        crate::desk::repair(&db)?;
        let staged = store.media.join("continuous-garage-1-00000001.part");
        std::fs::write(&staged, b"video")?;
        continuous::Stage::open(&store, "garage", &staged)?.publish(&db, &store, 5., 7.)?;
        let file = staged.with_extension("mp4");
        db.execute_batch(
            "UPDATE kestrel_continuous_clips SET state=2 WHERE start_time=5;
             INSERT INTO kestrel_protected SELECT path,2 FROM motion_clips WHERE state=2;",
        )?;
        events::prepare_index(&db, &cfg, &store)?;
        let generation: [u8; 16] = db.query_row(
            "SELECT generation FROM kestrel_notebook WHERE id=1",
            [],
            |row| row.get(0),
        )?;
        assert!(events::protected(
            &db,
            store.root.join(file.file_name().unwrap()).to_str().unwrap()
        )?);
        let activation = db.query_row(
            "SELECT activation FROM kestrel_hold_tokens WHERE bookmark_id=1",
            [],
            |r| r.get::<_, [u8; 16]>(0),
        )?;
        let mut control = super::super::desk::Control::new(&db, &cfg);
        let mut turns = 0;
        events::replay(
            &db,
            &store,
            || false,
            || {
                turns += 1;
                if turns == 2 {
                    // Deliver a real authenticated request after the first page
                    // and before the last, while the recording is still pinned.
                    assert!(file.exists());
                    let client = cfg.clone();
                    let reply = thread::spawn(move || {
                        change(
                            &client,
                            &Action::Release {
                                id: 1,
                                generation,
                                activation,
                            },
                        )
                    });
                    let until = Instant::now() + Duration::from_secs(3);
                    while !reply.is_finished() {
                        assert!(Instant::now() < until);
                        control.tick(&db, &store, &cfg);
                        thread::sleep(Duration::from_millis(1));
                    }
                    assert_eq!(reply.join().unwrap()?, Answer::Saved);
                }
                Ok(())
            },
        )?;
        assert!(turns >= 6);
        assert!(!file.exists());
        assert_eq!(
            db.query_one(
                "SELECT count(*) FROM kestrel_continuous_clips WHERE state=2",
                [],
                |r| r.get::<_, usize>(0)
            )?,
            64
        );
        assert_eq!(
            db.query_one("SELECT count(*) FROM motion_clips WHERE state=2", [], |r| r
                .get::<_, usize>(0))?,
            64
        );
        Ok(())
    }

    #[test]
    fn an_upgrade_can_reclaim_a_legacy_motion_claim_before_new_ddl() -> Result<()> {
        for partial in [
            "none",
            "pins",
            "bookmarks",
            "prior_desk",
            "pending",
            "desk",
            "legacy_hold",
            "orphan",
        ] {
            let (_temp, cfg, store, db) = accounting_store()?;
            insert(&mut Budget::default(), &db, &cfg, &store, 7)?;
            let path = store.media.join("motion-segment-7.mp4");
            let staged = store.media.join("continuous-garage-1-00000001.part");
            if partial == "legacy_hold" {
                // A prior desktop release has pins and a generation but
                // cannot identify the current activation yet.
                super::super::desk::tables(&db)?;
                db.execute_batch(
                    "DROP TABLE kestrel_hold_tokens;
                     INSERT INTO kestrel_bookmarks VALUES(1,'gate','Hold',7,8,1);
                     INSERT INTO kestrel_protected SELECT path,1 FROM motion_clips WHERE start_time=7;"
                )?;
            } else if partial == "prior_desk" {
                // A pre-notebook archive already has both hold tables.
                // Creating only the new generation table can exhaust SQLite.
                super::super::desk::tables(&db)?;
                db.execute_batch("DROP TABLE kestrel_notebook; DROP TABLE kestrel_hold_tokens")?;
            } else if matches!(partial, "desk" | "pending") {
                crate::desk::tables(&db)?;
                if partial == "pending" {
                    // Leave a sealed continuous publication pending across the
                    // upgrade, without creating its new retention journal.
                    std::fs::write(&staged, b"video")?;
                    db.execute_batch(
                        "CREATE TEMP TRIGGER interrupt BEFORE INSERT ON recordings
                         BEGIN SELECT RAISE(ABORT,'interrupted'); END;",
                    )?;
                    assert!(continuous::Stage::open(&store, "garage", &staged)?
                        .publish(&db, &store, 8., 9.)
                        .is_err());
                    db.execute_batch("DROP TRIGGER interrupt")?;
                    assert!(db
                        .prepare("SELECT 1 FROM kestrel_continuous_pending")?
                        .exists([])?);
                }
                assert!(!db.table_exists(Some("main"), "kestrel_continuous_clips")?);
            } else if partial != "pins" {
                db.execute_batch("DROP TABLE kestrel_protected")?;
            }
            if partial == "orphan" {
                db.execute_batch("CREATE TABLE kestrel_hold_tokens(bookmark_id INTEGER PRIMARY KEY,activation BLOB);
                     INSERT INTO kestrel_hold_tokens VALUES(1,randomblob(16));")?;
            }
            if partial == "bookmarks" {
                db.execute_batch(
                    "CREATE TABLE kestrel_bookmarks(id,camera,title,start_time,end_time,protected);
                    INSERT INTO kestrel_bookmarks VALUES(1,'gate','Hold',7,8,1);",
                )?;
            }
            db.execute_batch(
                "UPDATE motion_clips SET state=2 WHERE camera='gate';
                 INSERT INTO kestrel_motion_expiry SELECT path,camera,start_time,end_time,bytes,inode,modified,state,end_time+1
                   FROM motion_clips WHERE state=2;
                 CREATE TABLE filler(bytes);
                 INSERT INTO filler VALUES(zeroblob(262144));
                 CREATE TRIGGER reclaim AFTER DELETE ON recordings WHEN old.start_time=7
                    BEGIN DELETE FROM filler; END;
                 VACUUM;",
            )?;
            let pages: u64 = db.query_one("PRAGMA page_count", [], |r| r.get(0))?;
            db.execute_batch(&format!("PRAGMA max_page_count={pages}"))?;
            let result = events::prepare_index(&db, &cfg, &store);
            assert!(db.is_autocommit());
            if matches!(partial, "none" | "prior_desk" | "desk" | "pending") {
                result?;
                assert!(db.prepare("SELECT generation FROM kestrel_notebook WHERE id=1 AND length(generation)=16")?.exists([])?);
                if matches!(partial, "desk" | "pending") {
                    events::replay(&db, &store, || false, || Ok(()))?;
                }
                if partial == "pending" {
                    assert_eq!(std::fs::read(staged.with_extension("mp4"))?, b"video");
                    assert!(!db
                        .prepare("SELECT 1 FROM kestrel_continuous_pending")?
                        .exists([])?);
                    assert!(db
                        .prepare(
                            "SELECT 1 FROM recordings JOIN kestrel_continuous_clips
                         USING(path,camera,start_time,end_time,bytes)
                         WHERE camera='garage' AND state=1",
                        )?
                        .exists([])?);
                }
                assert!(!path.exists());
                assert!(db.table_exists(Some("main"), "kestrel_bookmarks")?);
                assert!(!events::Interrupted::unfinished(&db)?);
            } else {
                assert!(result.is_err());
                assert_eq!(std::fs::read(&path)?, vec![1; 7]);
                assert!(events::Interrupted::unfinished(&db)?);
                if partial == "legacy_hold" {
                    assert!(!db.table_exists(Some("main"), "kestrel_hold_tokens")?);
                    db.execute_batch(&format!("PRAGMA max_page_count={}", pages + 100))?;
                    events::prepare_index(&db, &cfg, &store)?;
                    assert!(db.prepare(
                        "SELECT 1 FROM kestrel_hold_tokens h JOIN kestrel_protected p USING(bookmark_id)
                         WHERE h.bookmark_id=1 AND length(h.activation)=16"
                    )?.exists([])?);
                    assert_eq!(std::fs::read(&path)?, vec![1; 7]);
                } else if partial == "orphan" {
                    db.execute_batch(&format!("PRAGMA max_page_count={}", pages + 100))?;
                    assert!(events::prepare_index(&db, &cfg, &store).is_err());
                    assert_eq!(std::fs::read(&path)?, vec![1; 7]);
                }
            }
        }
        Ok(())
    }

    #[test]
    fn pressure_finishes_uneven_claim_pages_without_restarting_the_shorter_sweep() -> Result<()> {
        for released in [None, Some("motion"), Some("continuous")] {
            let (_temp, mut cfg, store, db) = accounting_store()?;
            cfg.retention_hours = None;
            cfg.motion_only = false;
            events::prepare(&db, &cfg, &store, 100)?;
            db.execute_batch(
                "WITH RECURSIVE n(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM n WHERE i<16)
                   INSERT INTO kestrel_motion_expiry SELECT '/former/'||i,'old',0,1,1,1,'bad',2,2 FROM n;
                 WITH RECURSIVE n(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM n WHERE i<96)
                   INSERT INTO kestrel_continuous_clips SELECT '/former/'||i,'old',0,1,1,1,'bad',1,2 FROM n;",
            )?;
            let mut budget = Budget::default();
            let limit = match released {
                Some("motion") => {
                    insert(&mut budget, &db, &cfg, &store, 5)?;
                    db.execute_batch("UPDATE motion_clips SET state=2 WHERE camera='gate';
                        INSERT INTO kestrel_motion_expiry SELECT path,camera,start_time,end_time,bytes,inode,modified,state,end_time+1
                            FROM motion_clips WHERE state=2;")?;
                    54
                }
                Some(_) => {
                    let stage = store.media.join("continuous-garage-1-00000005.part");
                    std::fs::write(&stage, b"video")?;
                    continuous::Stage::open(&store, "garage", &stage)?
                        .publish(&db, &store, 5., 6.)?;
                    db.execute_batch("UPDATE kestrel_continuous_clips SET state=2")?;
                    54
                }
                None => 49,
            };
            let stop = AtomicBool::new(false);
            let cache = StorageCache {
                available: Some(RESERVE + 1),
                ..Default::default()
            };
            let mut pages = 0;
            while maintain_batch(&db, &cfg, &store, limit, &stop, &cache, &mut budget)? {
                pages += 1;
                assert!(
                    pages < 5,
                    "retry sweep restarted before periodic maintenance"
                );
                assert_eq!(cache.pause(), Some(Pause::Archive));
            }
            assert_eq!(pages, if released == Some("motion") { 1 } else { 3 });
            assert_eq!(cache.snapshot().unwrap().used_bytes, 50);
            assert_eq!(cache.pause().is_some(), released.is_none());
            if released.is_none() {
                assert!(maintain_batch(
                    &db,
                    &cfg,
                    &store,
                    limit,
                    &stop,
                    &cache,
                    &mut budget
                )?);
            }
        }
        Ok(())
    }

    #[test]
    fn full_pin_repair_reclaims_only_unheld_interrupted_work() -> Result<()> {
        let (_temp, cfg, store, db) = accounting_store()?;
        events::prepare(&db, &cfg, &store, 100)?;
        let mut budget = Budget::default();
        for n in 5..=7 {
            insert(&mut budget, &db, &cfg, &store, n)?;
            let staged = store.media.join(format!("continuous-garage-1-{n:08}.part"));
            std::fs::write(&staged, b"video")?;
            continuous::Stage::open(&store, "garage", &staged)?.publish(
                &db,
                &store,
                f64::from(n),
                f64::from(n) + 1.,
            )?;
        }
        db.execute_batch("UPDATE motion_clips SET state=2 WHERE camera='gate';
            INSERT INTO kestrel_motion_expiry SELECT path,camera,start_time,end_time,bytes,inode,modified,state,end_time+1
            FROM motion_clips WHERE state=2;
            UPDATE kestrel_continuous_clips SET state=2;
            INSERT INTO kestrel_bookmarks VALUES(1,'gate','Hold',5,6,1),(2,'garage','Hold',5,6,1),(3,'bulk','Hold',0,1000,1);
            INSERT INTO kestrel_protected SELECT path,99 FROM recordings WHERE start_time=6;
            WITH RECURSIVE n(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM n WHERE i<600)
                INSERT INTO recordings SELECT 'bulk','report-'||i,i,i+1,1 FROM n;
            CREATE TABLE filler(bytes);
            INSERT INTO filler VALUES(zeroblob(262144));
            CREATE TRIGGER reclaim AFTER DELETE ON recordings WHEN old.start_time=7 BEGIN DELETE FROM filler; END;
            VACUUM;")?;
        let pages: u64 = db.query_one("PRAGMA page_count", [], |r| r.get(0))?;
        db.execute_batch(&format!("PRAGMA max_page_count={pages}"))?;
        // The missing pins do not fit until a legitimate deletion frees pages.
        assert!(super::super::desk::tables(&db).is_err());
        assert!(db.is_autocommit());
        events::prepare_index(&db, &cfg, &store)?;
        assert_eq!(
            db.query_one("SELECT count(*) FROM kestrel_protected", [], |r| r
                .get::<_, usize>(0))?,
            604
        );
        for n in 5..=7 {
            for name in [
                format!("motion-segment-{n}.mp4"),
                format!("continuous-garage-1-{n:08}.mp4"),
            ] {
                assert_eq!(store.media.join(name).exists(), n != 7);
            }
        }
        Ok(())
    }

    #[test]
    fn continued_classifier_results_do_not_starve_expiry() -> Result<()> {
        let (_temp, mut cfg, store, db) = accounting_store()?;
        cfg.retention_hours = Some(1);
        events::prepare(&db, &cfg, &store, 100)?;
        let mut budget = Budget::default();
        insert(&mut budget, &db, &cfg, &store, 5)?;
        let file = store.media.join("motion-segment-5.mp4");
        db.execute_batch("INSERT INTO kestrel_classifiers VALUES('gate','x',50,'Waiting',0);")?;
        db.execute("WITH RECURSIVE n(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM n WHERE i<96)
             INSERT INTO motion_clips SELECT printf('%s/motion-skip-%d.mp4',?1,i),'gate',1,3,1,1,x'01',1 FROM n",
            [store.root.to_str().unwrap()])?;
        db.execute_batch(
            "INSERT INTO kestrel_protected SELECT path,1 FROM motion_clips WHERE start_time=1;",
        )?;
        for _ in 0..3 {
            budget.expire_cameras(&db, &store, &cfg, 7200.)?;
            budget.used(&db)?;
            budget.annotations(&db, || {
                db.execute_batch("UPDATE kestrel_classifiers SET last_seen=last_seen+1")
            })?;
        }
        assert!(!file.exists());
        assert_eq!(budget.used(&db)?, 50);
        Ok(())
    }

    #[test]
    fn clearing_an_unindexed_partial_resumes_without_a_restart() -> Result<()> {
        let (_temp, mut cfg, store, db) = accounting_store()?;
        cfg.motion_only = false;
        cfg.retention_hours = None;
        let part = store.media.join("motion-orphan.part");
        std::fs::write(&part, b"abc")?;
        let effective = events::prepare(&db, &cfg, &store, 52)?;
        assert_eq!(effective, 49);
        let mut budget = Budget {
            reserved_bytes: 52 - effective,
            ..Budget::default()
        };
        let storage = StorageCache::default();
        let stop = AtomicBool::new(false);
        maintain(&db, &cfg, &store, 52, &stop, &storage, &mut budget)?;
        assert!(storage.paused.load(Ordering::Acquire));
        assert_eq!(storage.snapshot().unwrap().budget_bytes, 49);
        std::fs::remove_file(part)?;
        maintain(&db, &cfg, &store, 52, &stop, &storage, &mut budget)?;
        let sample = storage.snapshot().unwrap();
        assert_eq!(
            storage.paused.load(Ordering::Acquire),
            sample.available_bytes < RESERVE
        );
        assert_eq!(sample.budget_bytes, 52);
        Ok(())
    }

    #[test]
    fn motion_retention_can_page_after_a_full_index_upgrade() -> Result<()> {
        let (_temp, mut cfg, store, db) = accounting_store()?;
        cfg.retention_hours = Some(1);
        cfg.recording.insert("gate".into(), cfg.recording_default());
        events::prepare(&db, &cfg, &store, 100)?;
        let mut budget = Budget::default();
        insert(&mut budget, &db, &cfg, &store, 5)?;
        let file = store.media.join("motion-segment-5.mp4");
        db.execute_batch(
            "DROP INDEX IF EXISTS motion_camera_expiry;
             WITH RECURSIVE n(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM n WHERE i<2000)
             INSERT INTO motion_clips SELECT 'former-'||i,'other',0,2,10,1,x'01',1 FROM n;",
        )?;
        let pages: u64 = db.query_one("PRAGMA page_count", [], |r| r.get(0))?;
        db.execute_batch(&format!("PRAGMA max_page_count={}", pages + 2))?;
        events::prepare_index(&db, &cfg, &store)?;
        events::replay(&db, &store, || false, || Ok(()))?;
        super::super::store::prepare_camera_time(&db, u64::MAX)?;
        let installed = || {
            db.query_one(
                "SELECT EXISTS(SELECT 1 FROM main.sqlite_schema WHERE name='motion_camera_expiry')",
                [],
                |r| r.get::<_, bool>(0),
            )
        };
        assert!(!installed()? && db.is_autocommit());
        budget.expire_cameras(&db, &store, &cfg, 7200.)?;
        assert!(file.exists(), "fallback scan must yield between raw pages");
        for _ in 0..45 {
            budget.expire_cameras(&db, &store, &cfg, 7200.)?;
            if !file.exists() {
                break;
            }
        }
        assert!(!file.exists());
        db.execute_batch("PRAGMA max_page_count=10000")?;
        super::super::store::prepare_camera_time(&db, u64::MAX)?;
        assert!(installed()?);
        assert_eq!(
            db.query_one(
                "SELECT sql FROM main.sqlite_schema WHERE name='motion_camera_expiry'",
                [],
                |r| r.get::<_, String>(0)
            )?,
            "CREATE INDEX motion_camera_expiry ON motion_clips(camera,state,end_time)"
        );
        Ok(())
    }

    #[test]
    fn tied_motion_prefixes_yield_even_when_every_row_is_pinned_or_invalid() -> Result<()> {
        for per_camera in [false, true] {
            let (_temp, mut cfg, store, mut db) = accounting_store()?;
            cfg.retention_hours = Some(1);
            if per_camera {
                cfg.recording.insert("gate".into(), cfg.recording_default());
            }
            events::prepare(&db, &cfg, &store, 100)?;
            db.execute(
                "WITH RECURSIVE n(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM n WHERE i<2048)
                 INSERT INTO motion_clips
                 SELECT printf('%s/motion-skip-%d.mp4',?1,i),'gate',5,6,1,1,x'01',1 FROM n",
                [store.root.to_str().unwrap()],
            )?;
            db.execute_batch(
                "INSERT INTO kestrel_protected SELECT path,1 FROM motion_clips WHERE rowid%2=0;",
            )?;
            let mut budget = Budget::default();
            insert(&mut budget, &db, &cfg, &store, 5)?;
            let file = store.media.join("motion-segment-5.mp4");
            let calls = Arc::new(AtomicUsize::new(0));
            let counter = calls.clone();
            db.progress_handler(
                1,
                Some(move || {
                    counter.fetch_add(1, Ordering::Relaxed);
                    false
                }),
            )?;
            for _ in 0..2 {
                budget.expire_cameras(&db, &store, &cfg, 7200.)?;
            }
            db.progress_handler(0, None::<fn() -> bool>)?;
            assert!(
                calls.load(Ordering::Relaxed) < 10000,
                "visited {} VM instructions",
                calls.load(Ordering::Relaxed)
            );
            assert!(file.exists());
            let storage = StorageCache::default();
            let stop = AtomicBool::new(false);
            for _ in 0..65 {
                maintain(&db, &cfg, &store, 54, &stop, &storage, &mut budget)?;
                if !file.exists() {
                    break;
                }
                assert!(storage.paused.load(Ordering::Acquire));
            }
            assert!(!file.exists());
            assert_eq!(budget.used(&db)?, 50);
            assert_eq!(
                db.query_one(
                    "SELECT count(*) FROM motion_clips WHERE camera='gate'",
                    [],
                    |r| r.get::<_, usize>(0)
                )?,
                2048
            );
        }
        Ok(())
    }

    #[test]
    fn malformed_continuous_pages_are_bounded_and_eventually_reach_a_valid_clip() -> Result<()> {
        let (_temp, mut cfg, store, mut db) = accounting_store()?;
        cfg.motion_only = false;
        let mut policy = cfg.recording_default();
        policy.retention_hours = Some(1);
        cfg.recording.insert("garage".into(), policy);
        events::prepare(&db, &cfg, &store, 100)?;
        let staged = store.media.join("continuous-garage-1-00000001.part");
        std::fs::write(&staged, b"video")?;
        continuous::Stage::open(&store, "garage", &staged)?.publish(&db, &store, 5., 7.)?;
        let file = staged.with_extension("mp4");
        db.execute("WITH RECURSIVE ids(n) AS (SELECT 1 UNION ALL SELECT n+1 FROM ids WHERE n<1024)
        INSERT INTO kestrel_continuous_clips
         SELECT printf('%s/continuous-garage-1-%08d.mp4',?1,n+1),camera,1.,2.,bytes,inode,x'01',directory_inode,1
          FROM ids CROSS JOIN kestrel_continuous_clips WHERE start_time=5",[store.root.to_str().unwrap()])?;
        db.execute("INSERT INTO recordings SELECT camera,path,start_time,end_time,bytes FROM kestrel_continuous_clips WHERE start_time=1",[])?;
        let calls = Arc::new(AtomicUsize::new(0));
        let counter = calls.clone();
        db.progress_handler(
            1,
            Some(move || {
                counter.fetch_add(1, Ordering::Relaxed);
                false
            }),
        )?;
        let mut budget = Budget::default();
        for _ in 0..2 {
            budget.expire_cameras(&db, &store, &cfg, 7200.)?;
        }
        db.progress_handler(0, None::<fn() -> bool>)?;
        assert!(
            calls.load(Ordering::Relaxed) < 10000,
            "visited {} VM instructions",
            calls.load(Ordering::Relaxed)
        );
        let storage = StorageCache::default();
        let stop = AtomicBool::new(false);
        let limit = budget.used(&db)?;
        let mut pages = 0;
        while maintain_batch(&db, &cfg, &store, limit, &stop, &storage, &mut budget)? {
            pages += 1;
            assert_eq!(storage.pause(), Some(Pause::Archive));
            assert!(
                pages <= 33,
                "pressure scan failed to yield after the last page"
            );
        }
        assert!(pages >= 30);
        assert!(!file.exists());
        assert_eq!(
            db.query_one("SELECT count(*) FROM kestrel_continuous_clips", [], |r| {
                r.get::<_, usize>(0)
            })?,
            1024
        );
        Ok(())
    }

    #[test]
    fn mixed_policy_checks_the_camera_cutoff_and_all_pins_in_both_modes() -> Result<()> {
        use kestrel_wall::model::RecordingMode;
        let (_temp, mut cfg, store, db) = accounting_store()?;
        let mut budget = Budget::default();
        let mut gate = cfg.recording_default();
        gate.retention_hours = Some(1);
        cfg.recording.insert("gate".into(), gate);
        let mut garage = gate;
        garage.mode = RecordingMode::Continuous;
        garage.retention_hours = Some(4);
        cfg.recording.insert("garage".into(), garage);
        insert(&mut budget, &db, &cfg, &store, 4)?;
        let staged = store.media.join("continuous-garage-1-00000001.part");
        std::fs::write(&staged, b"video")?;
        let continuous = staged.with_extension("mp4");
        continuous::Stage::open(&store, "garage", &staged)?.publish(&db, &store, 3., 5.)?;
        let motion = store.media.join("motion-segment-4.mp4");
        let mut sweep = |time| -> Result<(usize, u64)> {
            let count = budget.expire_cameras(&db, &store, &cfg, time)?;
            Ok((count, budget.used(&db)?))
        };
        assert_eq!(sweep(3605.)?, (0, 59));
        db.execute_batch("INSERT INTO kestrel_protected SELECT path,1 FROM recordings;
                          INSERT INTO kestrel_protected SELECT path,2 FROM recordings WHERE camera='gate';")?;
        assert_eq!(sweep(20000.)?, (0, 59));
        db.execute("DELETE FROM kestrel_protected WHERE bookmark_id=1", [])?;
        assert_eq!(sweep(7200.)?, (0, 59));
        assert!(motion.exists() && continuous.exists());
        db.execute("DELETE FROM kestrel_protected WHERE bookmark_id=2", [])?;
        assert_eq!(sweep(7200.)?, (1, 55));
        assert!(!motion.exists() && continuous.exists());
        assert_eq!(sweep(14405.)?, (0, 55));
        assert_eq!(sweep(14406.)?, (1, 50));
        assert!(!continuous.exists());
        // Neither the held legacy entry nor the old continuous row is enrolled.
        assert_eq!(sweep(1e10)?, (0, 50));
        Ok(())
    }

    #[test]
    fn mixed_expiry_yields_to_saves_and_resumes_each_kind_of_claim() -> Result<()> {
        use kestrel_wall::model::RecordingMode;
        for interrupted in [false, true] {
            let (_temp, mut cfg, store, db) = accounting_store()?;
            let mut budget = Budget::default();
            cfg.retention_hours = Some(1);
            let mut policy = cfg.recording_default();
            policy.mode = RecordingMode::Continuous;
            cfg.recording.insert("garage".into(), policy);
            for n in 1..=3 {
                insert(&mut budget, &db, &cfg, &store, n)?;
                let part = store.media.join(format!("continuous-garage-1-{n:08}.part"));
                std::fs::write(&part, b"video")?;
                continuous::Stage::open(&store, "garage", &part)?.publish(&db, &store, 3., 5.)?;
            }
            if interrupted {
                db.execute_batch(
                    "UPDATE motion_clips SET state=2 WHERE camera='gate';
                     INSERT INTO kestrel_motion_expiry
                     SELECT path,camera,start_time,end_time,bytes,inode,modified,state,end_time+1
                     FROM motion_clips WHERE state=2;
                     UPDATE kestrel_continuous_clips SET state=2;",
                )?;
            }
            let slot = Slot::reserve(&budget.clips, MAX_CLIPS).unwrap();
            for _ in 0..4 {
                assert_eq!(budget.expire_cameras(&db, &store, &cfg, 7200.)?, 1);
            }
            assert_eq!(budget.used(&db)?, 60);
            drop(slot);
            // All continuous rows have equal end times. The continuation
            // must still visit both unprocessed rows on the same page.
            assert_eq!(budget.expire_cameras(&db, &store, &cfg, 7200.)?, 2);
            assert_eq!(budget.used(&db)?, 50);
        }
        Ok(())
    }

    #[test]
    fn per_camera_motion_expiry_never_uses_a_neighbors_deadline() -> Result<()> {
        let (_temp, mut cfg, store, db) = accounting_store()?;
        let mut budget = Budget::default();
        cfg.retention_hours = Some(1);
        let mut garage = cfg.recording_default();
        garage.retention_hours = Some(24);
        cfg.recording.insert("garage".into(), garage);
        insert(&mut budget, &db, &cfg, &store, 1)?;
        cfg.camera.swap(0, 1);
        insert(&mut budget, &db, &cfg, &store, 2)?;
        assert_eq!(budget.expire_cameras(&db, &store, &cfg, 7200.)?, 1);
        assert!(!store.media.join("motion-segment-1.mp4").exists());
        assert!(store.media.join("motion-segment-2.mp4").exists());
        assert_eq!(budget.expire_cameras(&db, &store, &cfg, 90000.)?, 1);
        assert!(!store.media.join("motion-segment-2.mp4").exists());
        Ok(())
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
        assert!(!maintain_batch(
            &db,
            &cfg,
            &store,
            100,
            &stop,
            &cache,
            &mut budget
        )?);
        let sample = cache.snapshot().unwrap();
        assert_eq!(cache.pause().is_some(), sample.available_bytes < RESERVE);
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
        let storage = StorageCache {
            available: Some(super::super::RESERVE + 1),
            buffer_available: Some(super::super::buffer::READY),
            ..StorageCache::default()
        };
        let mut budget = Budget::default();
        maintain(&db, &cfg, &store, 2, &stop, &storage, &mut budget)?;
        assert!(storage.snapshot().unwrap().used_bytes < 2);
        assert!(storage.pause().is_none());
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
            motion_switch: None,
            classifiers: Default::default(),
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

    #[test]
    fn finish_cancels_and_reaps_a_classifier_blocked_in_inference() -> Result<()> {
        let (publisher, _jobs, release) = held_queue(1);
        let (pid, reader) = publisher.classifiers.stalled_worker()?;
        let child = std::path::PathBuf::from(format!("/proc/{pid}"));
        release.send(())?;
        let deadline = Instant::now() + Duration::from_secs(2);
        while !publisher.worker.is_finished() {
            assert!(Instant::now() < deadline);
            thread::sleep(Duration::from_millis(5));
        }
        // Finishing the writer alone never interrupted inference.
        assert!(child.exists() && !reader.is_finished());
        publisher.finish(deadline)?;
        assert!(
            !child.exists(),
            "Classifier child still running or unreaped"
        );
        assert!(reader.join().unwrap().is_err());
        assert!(Instant::now() < deadline);
        Ok(())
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
    fn productive_expiry_still_pauses_active_inputs_below_the_reserve() -> Result<()> {
        let (_temp, mut cfg, store, db) = accounting_store()?;
        cfg.retention_hours = Some(1);
        let mut budget = Budget::default();
        insert(&mut budget, &db, &cfg, &store, 1)?;
        std::fs::remove_file(store.media.join("motion-segment-1.mp4"))?;
        let stop = AtomicBool::new(false);
        let mut cache = StorageCache {
            available: Some(RESERVE - 1),
            buffer_available: Some(super::super::buffer::READY),
            ..StorageCache::default()
        };
        assert!(maintain_batch(
            &db,
            &cfg,
            &store,
            100,
            &stop,
            &cache,
            &mut budget
        )?);
        assert_eq!(cache.snapshot().unwrap().used_bytes, 50);
        assert!(!budget.scanning());
        assert_eq!(cache.pause(), Some(Pause::Archive));
        cache.available = Some(RESERVE + 1);
        assert!(!maintain_batch(
            &db,
            &cfg,
            &store,
            100,
            &stop,
            &cache,
            &mut budget
        )?);
        assert_eq!(cache.pause(), None);
        Ok(())
    }

    #[test]
    fn clearing_a_missing_clip_cannot_let_capture_continue_above_budget() -> Result<()> {
        let (_temp, mut cfg, store, db) = accounting_store()?;
        cfg.retention_hours = Some(1);
        let mut budget = Budget::default();
        insert(&mut budget, &db, &cfg, &store, 1)?;
        std::fs::remove_file(store.media.join("motion-segment-1.mp4"))?;
        budget.clips.store(1, Ordering::Relaxed);
        let stop = AtomicBool::new(false);
        let cache = StorageCache::default();
        let again = maintain_batch(&db, &cfg, &store, 49, &stop, &cache, &mut budget)?;
        assert_eq!(cache.snapshot().unwrap().used_bytes, 50);
        assert_eq!(cache.pause(), Some(Pause::Archive));
        assert!(!again, "allow the accepted queue to drain");
        budget.clips.store(0, Ordering::Relaxed);
        maintain(&db, &cfg, &store, 49, &stop, &cache, &mut budget)?;
        assert_eq!(cache.pause(), Some(Pause::Archive));
        cfg.motion_only = false;
        maintain(&db, &cfg, &store, 51, &stop, &cache, &mut budget)?;
        assert_eq!(
            cache.pause().is_none(),
            cache.snapshot().unwrap().available_bytes >= RESERVE
        );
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
