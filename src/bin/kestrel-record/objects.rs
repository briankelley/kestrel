//! Sample published motion *after* the recording commit. GPU work never
//! gates retention, alerts, or publication. A later result must still match
//! the original sealed clip and the same camera's current classifier policy.
use super::{events::Publication, seal, Config, Store};
use anyhow::{ensure, Context, Result};
use kestrel_wall::model::{stream_identity, Camera, Classifier};
use nix::sys::memfd::{memfd_create, MFdFlags};
use rusqlite::{Connection, OpenFlags, OptionalExtension, Transaction, TransactionBehavior};
use std::{
    collections::HashMap,
    fs::File,
    io::{Read, Seek, Write},
    os::{
        fd::OwnedFd,
        unix::{
            fs::{MetadataExt, OpenOptionsExt},
            net::UnixStream,
        },
    },
    path::{Path, PathBuf},
    process::{Child, Command, ExitStatus, Stdio},
    sync::{
        mpsc::{self, Receiver, SyncSender},
        Arc, Mutex, Weak,
    },
    thread,
    time::{Duration, Instant},
};

const FRAME: usize = 320 * 320 * 3;
const IDLE: Duration = Duration::from_secs(120);

// The writer can be blocked on disk and the classifier can be blocked on
// a socket. Give the publisher its own way to stop and reap both helpers.
// Only nonblocking operations run under this lock.
#[derive(Clone, Default)]
pub(super) struct Shutdown(Arc<Mutex<Children>>);

#[derive(Default)]
struct Children {
    stopping: bool,
    next: u64,
    // A reserved slot also covers spawn and normal teardown. Shutdown
    // cannot report success while a child is between owners.
    processes: HashMap<u64, Option<Child>>,
}

struct Process {
    shutdown: Shutdown,
    id: u64,
}

impl Shutdown {
    fn children(&self) -> std::sync::MutexGuard<'_, Children> {
        self.0.lock().unwrap_or_else(|poison| poison.into_inner())
    }

    fn spawn(&self, command: &mut Command) -> Result<Process> {
        let id = {
            let mut children = self.children();
            ensure!(!children.stopping, "Analysis stopped");
            let id = children.next;
            children.next = id.checked_add(1).context("Too many analysis processes")?;
            children.processes.insert(id, None);
            id
        };
        let process = Process {
            shutdown: self.clone(),
            id,
        };
        let child = command.spawn()?;
        let mut children = self.children();
        children.processes.insert(id, Some(child));
        ensure!(!children.stopping, "Analysis stopped");
        Ok(process)
    }

    // Called once per drain tick, using the same deadline as the publisher.
    pub(super) fn cancel_and_reap(&self) -> bool {
        let mut children = self.children();
        children.stopping = true;
        children.processes.retain(|_, slot| {
            let Some(child) = slot else { return true };
            let _ = child.kill();
            !matches!(child.try_wait(), Ok(Some(_)))
        });
        children.processes.is_empty()
    }
}

impl Process {
    fn try_wait(&self) -> Result<Option<ExitStatus>> {
        let mut children = self.shutdown.children();
        let child = children
            .processes
            .get_mut(&self.id)
            .and_then(Option::as_mut)
            .context("Analysis stopped")?;
        Ok(child.try_wait()?)
    }
}

impl Drop for Process {
    fn drop(&mut self) {
        let child = self
            .shutdown
            .children()
            .processes
            .get_mut(&self.id)
            .and_then(Option::take);
        if let Some(mut child) = child {
            let _ = child.kill();
            let _ = child.wait();
        }
        self.shutdown.children().processes.remove(&self.id);
    }
}

struct Service {
    program: PathBuf,
    assets: PathBuf,
}
impl Service {
    fn local() -> Result<Self> {
        let program = std::env::current_exe()?.with_file_name("kestrel-objects");
        let assets = glib::user_data_dir().join("kestrel/objects");
        Ok(Self { program, assets })
    }
    fn installed(&self) -> bool {
        self.assets.is_absolute()
            && self.program.is_file()
            && [
                "libonnxruntime.so",
                "libonnxruntime_providers_cuda.so",
                "model.onnx",
            ]
            .iter()
            .all(|p| self.assets.join(p).is_file())
            && Path::new("/usr/bin/ffmpeg").is_file()
            && Path::new("/usr/bin/prlimit").is_file()
    }
    fn start(&self, shutdown: &Shutdown) -> Result<Worker> {
        ensure!(self.installed(), "GPU worker unavailable");
        let mut command = Command::new(&self.program);
        command
            .env_clear()
            .env("LD_LIBRARY_PATH", &self.assets)
            .env("CUDA_CACHE_DISABLE", "1")
            .arg(&self.assets);
        Worker::start(command, shutdown)
    }
}

struct Worker {
    child: Process,
    pipe: UnixStream,
    idle_at: Instant,
}

impl Worker {
    fn start(mut command: Command, shutdown: &Shutdown) -> Result<Self> {
        let (input, output) = UnixStream::pair()?;
        input.set_read_timeout(Some(Duration::from_secs(12)))?;
        input.set_write_timeout(Some(Duration::from_secs(4)))?;
        let child = shutdown.spawn(
            command
                .stdin(Stdio::from(OwnedFd::from(output.try_clone()?)))
                .stdout(Stdio::from(OwnedFd::from(output)))
                .stderr(Stdio::null()),
        )?;
        // Command keeps copies of the child's socket until dropped. Close
        // them before waiting so cancellation can interrupt startup too.
        drop(command);
        let mut worker = Worker {
            child,
            pipe: input,
            idle_at: Instant::now() + IDLE,
        };
        let mut ready = [0; 4];
        worker.pipe.read_exact(&mut ready)?;
        ensure!(ready == *b"KOB1", "Unrecognized object worker");
        Ok(worker)
    }

    // Check before waiting and again on reuse. Even a perpetually nonempty
    // queue of revoked jobs or undecodable clips cannot renew this lease.
    fn remaining(slot: &mut Option<Self>, now: Instant) -> Duration {
        if let Some(worker) = slot {
            if worker.idle_at > now {
                return worker.idle_at - now;
            }
            *slot = None;
        }
        IDLE
    }

    fn infer(
        slot: &mut Option<Self>,
        rgb: &[u8],
        start: impl FnOnce() -> Result<Self>,
    ) -> Result<[u8; 3]> {
        Self::remaining(slot, Instant::now());
        if slot
            .as_ref()
            .is_some_and(|w| !matches!(w.child.try_wait(), Ok(None)))
        {
            *slot = None;
        }
        if slot.is_none() {
            *slot = Some(start()?);
        }
        exchange(slot, |worker| {
            worker.pipe.write_all(rgb)?;
            let mut score = [0; 3];
            worker.pipe.read_exact(&mut score)?;
            ensure!(score.iter().all(|&v| v <= 100), "Invalid score");
            worker.idle_at = Instant::now() + IDLE;
            Ok(score)
        })
    }
}

#[cfg(test)]
impl Shutdown {
    pub(super) fn stalled_worker(&self) -> Result<(u32, thread::JoinHandle<std::io::Result<()>>)> {
        let mut command = Command::new("/usr/bin/python3");
        command.env_clear().args([
            "-I",
            "-c",
            "import os, sys, time
os.write(1, b'KOB1')
assert len(sys.stdin.buffer.read(320 * 320 * 3)) == 320 * 320 * 3
os.write(1, os.getpid().to_bytes(4, 'little'))
time.sleep(30)",
        ]);
        let mut worker = Worker::start(command, self)?;
        worker.pipe.write_all(&vec![0; FRAME])?;
        let mut pid = [0; 4];
        worker.pipe.read_exact(&mut pid)?;
        let reader = thread::spawn(move || {
            let result = worker.pipe.read_exact(&mut [0; 3]);
            drop(worker);
            result
        });
        Ok((u32::from_le_bytes(pid), reader))
    }
}

// One decoder at a time. Limit its entire address space before exec,
// including codec reference pictures and any dynamically loaded libraries.
// Never fall back to a decoder without this ceiling.
fn decoder() -> Command {
    let mut cmd = Command::new("/usr/bin/prlimit");
    cmd.env_clear().env("OPENBLAS_NUM_THREADS", "1").args([
        "--as=805306368",
        "--",
        "/usr/bin/ffmpeg",
    ]);
    cmd
}

fn frame(clip: &File, ms: u32, shutdown: &Shutdown) -> Result<Vec<u8>> {
    // Keep the raw frame in anonymous memory even on systems with a disk-backed /tmp.
    let mut rgb = File::from(memfd_create("kestrel-rgb", MFdFlags::MFD_CLOEXEC)?);
    let child=shutdown.spawn(decoder().args(["-nostdin","-loglevel","error","-threads","1","-filter_threads","1",
        "-protocol_whitelist","file","-ss",&format!("{:.3}",f64::from(ms)/1000.),"-f","mp4",
        "-i","/proc/self/fd/0","-an","-sn","-frames:v","1","-vf",
        "scale=320:320:force_original_aspect_ratio=decrease,pad=320:320:(ow-iw)/2:(oh-ih)/2:color=0x727272",
        "-pix_fmt","rgb24","-threads","1","-f","rawvideo","pipe:1"])
        .stdin(Stdio::from(clip.try_clone()?)).stdout(Stdio::from(rgb.try_clone()?))
        .stderr(Stdio::null()))?;
    let deadline = Instant::now() + Duration::from_secs(4);
    loop {
        if let Some(result) = child.try_wait()? {
            ensure!(result.success(), "Video frame unavailable");
            break;
        }
        if Instant::now() >= deadline {
            anyhow::bail!("Video decoder timed out");
        }
        thread::sleep(Duration::from_millis(10));
    }
    rgb.rewind()?;
    let mut bytes = vec![0; FRAME];
    rgb.read_exact(&mut bytes)?;
    Ok(bytes)
}

// Only the current camera policy owns a strong reference. Revoking it
// cancels pending samples without blocking the writer on FFmpeg or CUDA.
struct Policy {
    source: String,
    threshold: u8,
}

const MAX_CLIP_BYTES: u64 = 32 << 20;

struct Job {
    published: Publication,
    verified: Option<std::fs::Metadata>,
    problem: Option<&'static str>,
    threshold: u8,
    policy: Weak<Policy>,
}
impl Job {
    fn active(&self) -> bool {
        self.policy.strong_count() != 0
    }

    fn current(&self, db: &Connection) -> rusqlite::Result<bool> {
        let p = &self.published;
        db.prepare_cached(
            "SELECT 1 FROM main.motion_clips m
             JOIN main.recordings r ON r.path COLLATE BINARY=?1 AND typeof(r.path)='text'
               AND r.camera COLLATE BINARY=?2 AND typeof(r.camera)='text'
               AND r.start_time=m.start_time AND r.end_time=m.end_time AND r.bytes=m.bytes
             JOIN main.motion_origins o ON o.path COLLATE BINARY=?1 AND typeof(o.path)='text'
               AND o.source COLLATE BINARY=?4 AND typeof(o.source)='text'
             JOIN main.kestrel_classifiers c ON c.camera COLLATE BINARY=?2 AND typeof(c.camera)='text'
               AND c.source COLLATE BINARY=?4 AND typeof(c.source)='text'
             WHERE m.state=1 AND m.path COLLATE BINARY=?1 AND typeof(m.path)='text'
               AND m.camera COLLATE BINARY=?2 AND typeof(m.camera)='text'
               AND m.modified COLLATE BINARY=?3 AND typeof(m.modified)='text'
               AND c.threshold=?5 AND m.start_time=?6 AND m.end_time=?7
               AND m.bytes=?8 AND m.inode=?9 AND o.kestrel_trigger_ms=?10",
        )?
        .exists((
            &p.path,
            &p.camera,
            &p.stamp,
            &p.source,
            self.threshold,
            p.start,
            p.end,
            p.bytes,
            p.inode,
            &p.marks,
        ))
    }

    fn media(&self, store: &Store) -> Result<PathBuf> {
        let path = Path::new(&self.published.path);
        ensure!(
            path.parent() == Some(&store.root),
            "Unexpected publication directory"
        );
        Ok(store
            .media
            .join(path.file_name().context("Missing recording name")?))
    }

    // Deferred work must not retain the tmpfs fragment, the recorded file
    // or a SQLite snapshot while waiting. Only the worker hashes the file.
    fn open(&mut self, store: &Store) -> Result<File> {
        let db = Connection::open_with_flags(
            store.root.join("index.db"),
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NOFOLLOW,
        )?;
        db.busy_timeout(Duration::from_millis(150))?;
        store.check_catalog(&db)?;
        ensure!(self.active() && self.current(&db)?, "Recording expired");
        let path = self.media(store)?;
        let file = File::options()
            .read(true)
            .custom_flags(nix::libc::O_NOFOLLOW | nix::libc::O_NONBLOCK)
            .open(&path)?;
        let info = file.metadata()?;
        let p = &self.published;
        ensure!(
            info.is_file()
                && info.nlink() == 1
                && info.ino() == p.inode
                && info.dev() == store.media.metadata()?.dev()
                && info.uid() == nix::unistd::Uid::effective().as_raw()
                && info.len() == p.bytes
                && p.bytes <= MAX_CLIP_BYTES
                && seal::same_time(&info, &p.stamp),
            "Unverified classifier input"
        );
        // At most one bounded clip is ever copied. Retention can reclaim
        // the original immediately, even if a decoder or GPU gets stuck.
        let mut snapshot = File::from(memfd_create("kestrel-analysis", MFdFlags::MFD_CLOEXEC)?);
        seal::verified_copy(&file, &info, &p.stamp, &snapshot)?;
        drop(file);
        snapshot.rewind()?;
        store.check_catalog(&db)?;
        ensure!(
            self.active()
                && self.current(&db)?
                && seal::unchanged(&info, &path.symlink_metadata()?),
            "Recording changed"
        );
        self.verified = Some(info);
        Ok(snapshot)
    }

    // Publication has already committed. Save the scores and success status
    // together, then check both the original binding and the final label row
    // after any triggers have run.
    fn save_result(
        &self,
        db: &Connection,
        store: &Store,
        policy: &Policy,
        scores: Result<[u8; 3], &'static str>,
    ) -> Result<()> {
        store.check_catalog(db)?;
        let tx = Transaction::new_unchecked(db, TransactionBehavior::Immediate)?;
        store.check_catalog(&tx)?;
        let current = || -> Result<bool> {
            Ok(policy.source == self.published.source
                && self.current(&tx)?
                && match &self.verified {
                    Some(info) => self
                        .media(store)?
                        .symlink_metadata()
                        .is_ok_and(|m| seal::unchanged(info, &m)),
                    None => true,
                })
        };
        if !current()? {
            // Expiry or a policy change can legitimately win this race.
            return Ok(());
        }
        // Failure and skip statuses must not create evidence or alter
        // previously verified labels, even through catalog triggers.
        let labels = || {
            tx.query_row(
                "SELECT path,camera,stamp,start_time,person,vehicle,animal,end_time,bytes,inode,source,trigger_ms
                 FROM main.kestrel_objects WHERE path=?1",
                [&self.published.path],
                |r| {
                    Ok([
                        r.get::<_, rusqlite::types::Value>(0)?,
                        r.get(1)?,
                        r.get(2)?,
                        r.get(3)?,
                        r.get(4)?,
                        r.get(5)?,
                        r.get(6)?,
                        r.get(7)?,
                        r.get(8)?,
                        r.get(9)?,
                        r.get(10)?,
                        r.get(11)?,
                    ])
                },
            )
            .optional()
        };
        let before = tx.total_changes();
        let previous = if scores.is_err() { labels()? } else { None };
        let expected = scores.ok().map(|[person, vehicle, animal]| {
            (
                &self.published.path,
                &self.published.camera,
                &self.published.stamp,
                self.published.start,
                person,
                vehicle,
                animal,
                self.published.end,
                self.published.bytes,
                self.published.inode,
                &self.published.source,
                &self.published.marks,
            )
        });
        if let Some(values) = expected {
            let inserted = tx.execute(
                "INSERT INTO main.kestrel_objects
                 (path,camera,stamp,start_time,person,vehicle,animal,end_time,bytes,inode,source,trigger_ms)
                 VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12)
                 ON CONFLICT(path) DO UPDATE SET camera=excluded.camera,stamp=excluded.stamp,
                 start_time=excluded.start_time,person=excluded.person,
                 vehicle=excluded.vehicle,animal=excluded.animal,
                 end_time=excluded.end_time,bytes=excluded.bytes,inode=excluded.inode,
                 source=excluded.source,trigger_ms=excluded.trigger_ms",
                values,
            )?;
            ensure!(inserted == 1, "Classifier insert suppressed");
        }
        let status = scores.err().unwrap_or("GPU active");
        let seen = super::now();
        let updated = tx.execute(
            "UPDATE main.kestrel_classifiers SET status=?2,last_seen=?3 WHERE camera=?1",
            (&self.published.camera, status, seen),
        )?;
        // changes() excludes trigger side effects. total_changes() includes
        // them, without scanning labels for every other camera. Use a
        // targeted UPSERT above because REPLACE can silently delete rows.
        ensure!(
            updated == 1
                && tx.total_changes().checked_sub(before)
                    == Some(1 + u64::from(expected.is_some())),
            "Unexpected changes while saving classifier status"
        );
        let verified: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM main.kestrel_classifiers
             WHERE camera=?1 AND status=?2 AND last_seen=?3)",
            (&self.published.camera, status, seen),
            |r| r.get(0),
        )?;
        ensure!(
            verified && current()?,
            "Classifier status or recording changed during save"
        );
        if let Some(values) = expected {
            let verified: bool = tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM main.kestrel_objects
                 WHERE path=?1 AND camera=?2 AND stamp=?3 AND start_time=?4
                   AND person=?5 AND vehicle=?6 AND animal=?7
                   AND end_time=?8 AND bytes=?9 AND inode=?10 AND source=?11 AND trigger_ms=?12)",
                values,
                |r| r.get(0),
            )?;
            ensure!(verified, "Object labels changed during save");
        } else {
            ensure!(
                labels()? == previous,
                "Object labels changed while reporting failure"
            );
        }
        store.check_catalog(&tx)?;
        tx.commit()?;
        Ok(())
    }

    fn analyze(
        &self,
        shutdown: &Shutdown,
        clip: &File,
        mut infer: impl FnMut(&[u8]) -> Result<[u8; 3]>,
    ) -> Result<Option<[u8; 3]>> {
        let mut best = [0; 3];
        let mut sampled = false;
        for ms in samples(self.published.marks.as_deref().unwrap_or_default()) {
            ensure!(self.active(), "Analysis cancelled");
            // A container may end just before its reported final mark.
            let Ok(rgb) = frame(clip, ms, shutdown) else {
                continue;
            };
            ensure!(self.active(), "Analysis cancelled");
            let score = infer(&rgb)?;
            for (seen, v) in best.iter_mut().zip(score) {
                if v >= self.threshold {
                    *seen = (*seen).max(v);
                }
            }
            sampled = true;
        }
        // No completed frame means there was no exchange to corrupt.
        Ok(sampled.then_some(best))
    }
}

fn samples(packed: &[u8]) -> Vec<u32> {
    let times = packed.as_chunks::<4>().0;
    if times.is_empty() {
        return vec![];
    }
    let mut result = vec![];
    for i in [0, times.len() / 2, times.len() - 1] {
        let ms = u32::from_le_bytes(times[i]);
        if result.last().is_none_or(|t| ms.saturating_sub(*t) >= 500) {
            result.push(ms);
        }
    }
    result
}

// An incomplete exchange can leave a late score on the socket. Discard it
// before the cancellation check, even if no result will be delivered.
fn exchange<W>(
    worker: &mut Option<W>,
    run: impl FnOnce(&mut W) -> Result<[u8; 3]>,
) -> Result<[u8; 3]> {
    let result = run(worker.as_mut().context("Missing worker")?);
    if result.is_err() {
        *worker = None;
    }
    result
}

// Keep the worker warm while the writer is consuming results. A full
// channel can stall indefinitely, so release the GPU before waiting for
// space. Preserve both the pending reply and its place in the queue.
fn deliver<T>(worker: &mut Option<Worker>, results: &SyncSender<T>, value: T) -> bool {
    match results.try_send(value) {
        Ok(()) => true,
        Err(mpsc::TrySendError::Full(pending)) => {
            *worker = None;
            results.send(pending).is_ok()
        }
        Err(mpsc::TrySendError::Disconnected(_)) => false,
    }
}

type Reply = (Job, Option<[u8; 3]>);
struct Queue {
    tx: SyncSender<Job>,
    rx: Receiver<Reply>,
}
impl Queue {
    fn start(shutdown: Shutdown, store: Arc<Store>) -> Result<Self> {
        let service = Service::local()?;
        let (tx, jobs) = mpsc::sync_channel::<Job>(3);
        let (results, rx) = mpsc::sync_channel(2);
        thread::Builder::new()
            .name("classify-motion".into())
            .spawn(move || {
                let mut worker = None;
                let mut retry = Instant::now();
                loop {
                    let mut job =
                        match jobs.recv_timeout(Worker::remaining(&mut worker, Instant::now())) {
                            Ok(job) => job,
                            Err(mpsc::RecvTimeoutError::Timeout) => {
                                worker = None;
                                continue;
                            }
                            Err(mpsc::RecvTimeoutError::Disconnected) => break,
                        };
                    if !job.active() {
                        continue;
                    }
                    let scores = if Instant::now() >= retry {
                        let Ok(clip) = job.open(&store) else {
                            // The receiver checks publication and permission again
                            // under the same transaction as the status update.
                            job.problem = Some("Cannot read recording");
                            if !deliver(&mut worker, &results, (job, None)) {
                                break;
                            }
                            continue;
                        };
                        // Start only when a real frame needs inference.
                        let result = job.analyze(&shutdown, &clip, |rgb| {
                            Worker::infer(&mut worker, rgb, || service.start(&shutdown))
                        });
                        if !job.active() {
                            // Finishing an in-flight frame for a revoked job is
                            // neither a label nor a reason to pause other cameras.
                            continue;
                        }
                        match result {
                            Ok(scores) => {
                                job.problem =
                                    scores.is_none().then_some("No decodable motion frames");
                                scores
                            }
                            Err(_) => {
                                retry = Instant::now() + Duration::from_secs(20);
                                None
                            }
                        }
                    } else {
                        None
                    };
                    if !deliver(&mut worker, &results, (job, scores)) {
                        break;
                    }
                }
            })?;
        Ok(Self { tx, rx })
    }
}

pub(super) struct Objects {
    pub(super) shutdown: Shutdown,
    enabled: HashMap<String, Arc<Policy>>,
    queue: Option<Queue>,
}

impl Objects {
    pub fn new(db: &Connection, cfg: &Config) -> Self {
        let mut s = Self {
            shutdown: Shutdown::default(),
            enabled: HashMap::new(),
            queue: None,
        };
        s.reload(db, cfg);
        s
    }

    #[cfg(test)]
    pub(super) fn threshold(&self, camera: &str) -> Option<u8> {
        self.enabled.get(camera).map(|policy| policy.threshold)
    }

    pub fn available(&self) -> bool {
        Service::local().is_ok_and(|s| s.installed())
    }

    pub(super) fn committed(&mut self, cam: &Camera, threshold: Option<u8>) {
        // Revoke only a changed policy token, never the worker. Queued jobs
        // on other cameras or an unchanged setting remain valid.
        let Some(threshold) = threshold else {
            self.enabled.remove(&cam.id);
            return;
        };
        let source = stream_identity(cam);
        if self
            .enabled
            .get(&cam.id)
            .is_some_and(|p| p.threshold == threshold && p.source == source)
        {
            return;
        }
        self.enabled
            .insert(cam.id.clone(), Arc::new(Policy { source, threshold }));
    }

    fn reload(&mut self, db: &Connection, cfg: &Config) {
        if !Classifier::supports_samples(db) {
            if !self.enabled.is_empty() {
                eprintln!("Object labels paused. Motion sample support could not be verified.");
            }
            self.enabled.clear();
            return;
        }
        self.enabled.retain(|id, policy| {
            cfg.is_motion(id)
                && cfg
                    .camera
                    .iter()
                    .any(|cam| cam.id == *id && stream_identity(cam) == policy.source)
        });
        for cam in cfg.camera.iter().filter(|cam| cfg.is_motion(&cam.id)) {
            match db
                .query_row(
                    "SELECT threshold FROM main.kestrel_classifiers
                 WHERE camera COLLATE BINARY=?1 AND typeof(camera)='text'
                   AND source COLLATE BINARY=?2 AND typeof(source)='text' AND threshold BETWEEN 10 AND 99",
                    (&cam.id, stream_identity(cam)),
                    |r| r.get::<_, u8>(0),
                )
                .optional()
            {
                Ok(threshold) => self.committed(cam, threshold),
                Err(_) => eprintln!("Cannot load an object label setting. Recording continues."),
            }
        }
    }

    pub fn submit(&mut self, db: &Connection, store: &Arc<Store>, published: Publication) {
        let Some(policy) = self.enabled.get(&published.camera) else {
            return;
        };
        if self.shutdown.children().stopping
            || !Classifier::supports_samples(db)
            || policy.source != published.source
            || !published.marks.as_ref().is_some_and(|marks| {
                (4..=8192).contains(&marks.len()) && marks.len().is_multiple_of(4)
            })
        {
            return;
        }
        let job = Job {
            published,
            verified: None,
            problem: None,
            threshold: policy.threshold,
            policy: Arc::downgrade(policy),
        };
        if !job.current(db).unwrap_or(false) {
            return;
        }
        let skipped = |job: Job| {
            let _ = job.save_result(db, store, policy, Err("Skipped a clip · busy or too large"));
        };
        if job.published.bytes > MAX_CLIP_BYTES {
            return skipped(job);
        }
        if self.queue.is_none() {
            self.queue = Queue::start(self.shutdown.clone(), store.clone()).ok();
        }
        let Some(queue) = self.queue.as_ref() else {
            return skipped(job);
        };
        match queue.tx.try_send(job) {
            Ok(()) => (),
            Err(mpsc::TrySendError::Full(job)) => skipped(job),
            Err(mpsc::TrySendError::Disconnected(job)) => {
                self.queue = None;
                skipped(job);
            }
        }
    }

    pub fn receive(&mut self, db: &Connection, store: &Store, cfg: &Config) {
        let Some(queue) = &self.queue else { return };
        while let Ok((job, score)) = queue.rx.try_recv() {
            let Some(policy) = job.policy.upgrade() else {
                continue;
            };
            if store.verify_catalog(cfg, db).is_err() || !Classifier::supports_samples(db) {
                continue;
            }
            let status = if let Some(scores) = score {
                if job.save_result(db, store, &policy, Ok(scores)).is_ok() {
                    continue;
                }
                "Could not save labels"
            } else {
                job.problem.unwrap_or("Check GPU, model and decoder")
            };
            // Failure reporting must not let the same trigger mutate the clip
            // outside the transaction that guarded the attempted label write.
            let _ = job.save_result(db, store, &policy, Err(status));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shutdown_reaps_idle_children_and_fences_new_spawns() -> Result<()> {
        let shutdown = Shutdown::default();
        let root = tempfile::tempdir()?;
        assert!(shutdown
            .spawn(&mut Command::new(root.path().join("absent")))
            .is_err());
        let idle = shutdown.spawn(Command::new("/bin/sleep").arg("30"))?;
        let pid = shutdown.children().processes[&idle.id]
            .as_ref()
            .unwrap()
            .id();
        let child = PathBuf::from(format!("/proc/{pid}"));
        assert!(child.exists());
        let deadline = Instant::now() + Duration::from_secs(2);
        while !shutdown.cancel_and_reap() {
            assert!(Instant::now() < deadline);
            thread::sleep(Duration::from_millis(10));
        }
        assert!(!child.exists());
        assert!(shutdown.spawn(&mut Command::new("/bin/true")).is_err());
        drop(idle);
        assert!(shutdown.cancel_and_reap());
        Ok(())
    }

    #[test]
    fn revocation_stops_queued_work_only_for_the_edited_stream() -> Result<()> {
        let mut cfg = Config::parse(
            "motion_only=true
            [[camera]]
            id='a'
            name='One'
            url='rtsp://127.0.0.1/a'
            codec='h264'
            [[camera]]
            id='b'
            name='Two'
            url='rtsp://127.0.0.1/b'
            codec='h265'",
        )?;
        let db = Connection::open_in_memory()?;
        db.execute_batch(
            "CREATE TABLE recordings(path TEXT PRIMARY KEY,camera,start_time,end_time);",
        )?;
        db.execute_batch(kestrel_wall::model::MARKED_ORIGINS)?;
        super::super::desk::tables(&db)?;
        for c in &cfg.camera {
            db.execute(
                "INSERT INTO kestrel_classifiers(camera,source,threshold) VALUES(?1,?2,50)",
                (&c.id, stream_identity(c)),
            )?;
        }
        let mut objects = Objects::new(&db, &cfg);
        let queued = |id: &str| -> Result<Job> {
            let policy = &objects.enabled[id];
            Ok(Job {
                published: Publication {
                    camera: id.to_owned(),
                    ..Publication::default()
                },
                verified: None,
                problem: None,
                policy: Arc::downgrade(policy),
                threshold: policy.threshold,
            })
        };
        let first = queued("a")?;
        let second = queued("b")?;
        // A failed policy query is not an instruction to turn off a stream.
        db.execute_batch("ALTER TABLE kestrel_classifiers RENAME TO temporarily_unavailable;")?;
        objects.reload(&db, &cfg);
        assert!(first.active() && second.active());
        db.execute_batch("ALTER TABLE temporarily_unavailable RENAME TO kestrel_classifiers;")?;
        db.execute("DELETE FROM kestrel_classifiers WHERE camera='a'", [])?;
        objects.reload(&db, &cfg);
        assert!(!first.active() && second.active());
        db.execute(
            "INSERT INTO kestrel_classifiers(camera,source,threshold) VALUES('a',?1,50)",
            [stream_identity(&cfg.camera[0])],
        )?;
        objects.reload(&db, &cfg);
        assert!(!first.active() && second.active());
        db.execute(
            "UPDATE kestrel_classifiers SET threshold=65 WHERE camera='b'",
            [],
        )?;
        objects.reload(&db, &cfg);
        assert!(!second.active());
        cfg.camera[0].url.push('2');
        objects.reload(&db, &cfg);
        assert!(!objects.enabled.contains_key("a"));
        db.execute_batch(
            "DROP TABLE motion_origins;
             CREATE TABLE motion_origins(path TEXT PRIMARY KEY,source TEXT NOT NULL);",
        )?;
        objects.reload(&db, &cfg);
        assert!(objects.enabled.is_empty());
        Ok(())
    }

    fn fixture() -> Result<(
        tempfile::TempDir,
        Config,
        Arc<Store>,
        Connection,
        Publication,
    )> {
        let mut cfg = Config::parse(
            "motion_only=true
             [[camera]]
             id='a'
             name='A'
             url='rtsp://127.0.0.1/a'
             codec='h264'",
        )?;
        let temp = tempfile::tempdir()?;
        cfg.store = Some(temp.path().join("recordings"));
        let store = Store::open(&cfg, false)?;
        let db = store.open_index()?;
        let file = store.root.join("motion-clip.mp4");
        let path = file.to_str().unwrap();
        db.execute_batch(
            "CREATE TABLE recordings(path TEXT PRIMARY KEY,camera,start_time,end_time,bytes)",
        )?;
        db.execute("INSERT INTO recordings VALUES(?1,'a',1,2,4)", [path])?;
        super::super::events::init(&db)?;
        super::super::desk::tables(&db)?;
        let source = stream_identity(&cfg.camera[0]);
        db.execute(
            "INSERT INTO motion_origins(path,source,kestrel_trigger_ms) VALUES (?1,?2,x'00000000')",
            (path, &source),
        )?;
        db.execute(
            "INSERT INTO motion_clips VALUES(?1,'a',1,2,4,10,'stamp',1)",
            [path],
        )?;
        db.execute(
            "INSERT INTO kestrel_classifiers(camera,source,threshold,status)
             VALUES('a',?1,50,'Waiting for motion')",
            [&source],
        )?;
        let published = Publication {
            path: path.into(),
            camera: "a".into(),
            source,
            start: 1.,
            end: 2.,
            bytes: 4,
            inode: 10,
            stamp: "stamp".into(),
            marks: Some(vec![0; 4]),
        };
        Ok((temp, cfg, Arc::new(store), db, published))
    }

    #[test]
    fn classifier_requires_exact_camera_and_stream_on_restored_catalogs() -> Result<()> {
        let (_temp, cfg, store, db, published) = fixture()?;
        db.execute_batch(
            "ALTER TABLE kestrel_classifiers RENAME TO old_policy;
             CREATE TABLE kestrel_classifiers(camera TEXT COLLATE NOCASE PRIMARY KEY,
                source TEXT COLLATE NOCASE,threshold,status,last_seen);
             INSERT INTO kestrel_classifiers SELECT * FROM old_policy;
             ALTER TABLE motion_clips RENAME TO old_clips;
             CREATE TABLE motion_clips(path TEXT COLLATE NOCASE PRIMARY KEY,
                camera TEXT COLLATE NOCASE,start_time,end_time,bytes,inode,modified,state);
             INSERT INTO motion_clips SELECT * FROM old_clips;",
        )?;
        let mut objects = Objects::new(&db, &cfg);
        let (_results, rx) = mpsc::sync_channel(1);
        let (tx, jobs) = mpsc::sync_channel(1);
        objects.queue = Some(Queue { tx, rx });
        objects.submit(&db, &store, published);
        let job = jobs.try_recv()?;
        for change in [
            "UPDATE kestrel_classifiers SET camera='A'",
            "UPDATE kestrel_classifiers SET source=upper(source)",
            "UPDATE motion_clips SET camera='A'",
            "UPDATE motion_clips SET path=upper(path)",
            "UPDATE recordings SET camera='A'",
        ] {
            let tx = db.unchecked_transaction()?;
            tx.execute_batch(change)?;
            assert!(!job.current(&tx)?, "{change}");
            if change.contains("classifiers") {
                assert!(Objects::new(&tx, &cfg).enabled.is_empty(), "{change}");
            }
            tx.rollback()?;
            assert!(job.current(&db)?);
        }
        Ok(())
    }

    #[test]
    fn turning_the_last_policy_off_and_back_on_reuses_one_queue() -> Result<()> {
        let (_temp, cfg, store, db, published) = fixture()?;
        let mut objects = Objects::new(&db, &cfg);
        let (results, rx) = mpsc::sync_channel(1);
        let (tx, jobs) = mpsc::sync_channel(1);
        objects.queue = Some(Queue { tx, rx });
        let camera = &cfg.camera[0];
        objects.submit(&db, &store, published.clone());
        let in_flight = jobs.try_recv()?;
        db.execute("DELETE FROM kestrel_classifiers", [])?;
        objects.reload(&db, &cfg);
        assert!(!in_flight.active());
        assert!(objects.queue.is_some());
        db.execute(
            "INSERT INTO kestrel_classifiers(camera,source,threshold) VALUES('a',?1,50)",
            [stream_identity(camera)],
        )?;
        objects.reload(&db, &cfg);
        assert!(!in_flight.active());
        objects.submit(&db, &store, published.clone());
        assert!(jobs.try_recv()?.active());
        results.send((in_flight, Some([93, 0, 0]))).unwrap();
        objects.receive(&db, &store, &cfg);
        assert!(!db.prepare("SELECT 1 FROM kestrel_objects")?.exists([])?);
        db.execute_batch("DROP TABLE motion_origins")?;
        objects.reload(&db, &cfg);
        assert!(objects.enabled.is_empty() && objects.queue.is_some());
        Ok(())
    }

    #[test]
    fn failed_inference_cannot_insert_or_replace_object_evidence() -> Result<()> {
        let (_temp, cfg, store, db, published) = fixture()?;
        let mut objects = Objects::new(&db, &cfg);
        let (results, rx) = mpsc::sync_channel(1);
        let (tx, jobs) = mpsc::sync_channel(1);
        objects.queue = Some(Queue { tx, rx });
        db.execute_batch("CREATE TEMP TRIGGER forge AFTER UPDATE OF status ON kestrel_classifiers
            WHEN NEW.status='Check GPU, model and decoder' BEGIN
            INSERT OR REPLACE INTO kestrel_objects(path,camera,stamp,start_time,person,vehicle,animal) SELECT path,camera,modified,start_time,93,0,0 FROM motion_clips; END;")?;
        for previous in [None, Some(51)] {
            if previous.is_some() {
                db.execute_batch("INSERT INTO kestrel_objects(path,camera,stamp,start_time,person,vehicle,animal) SELECT path,camera,modified,start_time,51,0,0 FROM motion_clips;")?;
            }
            objects.submit(&db, &store, published.clone());
            results.send((jobs.try_recv()?, None)).unwrap();
            objects.receive(&db, &store, &cfg);
            assert_eq!(
                db.query_row("SELECT person FROM kestrel_objects", [], |r| r
                    .get::<_, u8>(0))
                    .optional()?,
                previous
            );
            assert_eq!(
                db.query_row("SELECT status FROM kestrel_classifiers", [], |r| r
                    .get::<_, String>(0))?,
                "Waiting for motion"
            );
        }
        db.execute_batch("DROP TRIGGER forge")?;
        objects.submit(&db, &store, published.clone());
        results.send((jobs.try_recv()?, None)).unwrap();
        objects.receive(&db, &store, &cfg);
        assert_eq!(
            db.query_row("SELECT status FROM kestrel_classifiers", [], |r| r
                .get::<_, String>(0))?,
            "Check GPU, model and decoder"
        );
        Ok(())
    }

    #[test]
    fn classifier_status_cannot_erase_a_different_cameras_evidence() -> Result<()> {
        let (_temp, cfg, store, db, published) = fixture()?;
        let mut objects = Objects::new(&db, &cfg);
        let (_results, rx) = mpsc::sync_channel(1);
        let (tx, jobs) = mpsc::sync_channel(1);
        objects.queue = Some(Queue { tx, rx });
        objects.submit(&db, &store, published.clone());
        let job = jobs.try_recv()?;
        let policy = job.policy.upgrade().unwrap();
        db.execute_batch(
            "INSERT INTO recordings VALUES('other','b',1,2,4);
             INSERT INTO kestrel_objects(path,camera,stamp,start_time,person,vehicle,animal) VALUES('other','b','other-seal',1,93,0,0);
             CREATE TEMP TRIGGER clear_other AFTER UPDATE OF status ON kestrel_classifiers
             BEGIN DELETE FROM kestrel_objects WHERE camera='b'; END;",
        )?;
        for result in [
            Err("Check GPU, model and decoder"),
            Err("Skipped a clip · busy or too large"),
            Ok([80, 0, 0]),
        ] {
            assert!(job.save_result(&db, &store, &policy, result).is_err());
            assert_eq!(
                db.query_one("SELECT person FROM kestrel_objects", [], |r| r
                    .get::<_, u8>(0))?,
                93
            );
        }
        db.execute_batch("DROP TRIGGER clear_other")?;
        job.save_result(&db, &store, &policy, Ok([80, 0, 0]))?;
        assert_eq!(
            db.query_one("SELECT count(*) FROM kestrel_objects", [], |r| r
                .get::<_, usize>(0))?,
            2
        );
        Ok(())
    }

    #[test]
    fn queued_analysis_reopens_only_a_current_sealed_publication() -> Result<()> {
        use super::super::{
            events,
            motion::{Segment, TriggerWindow},
        };
        use std::os::fd::AsRawFd;
        let (_temp, cfg, store, db, _) = fixture()?;
        let mut objects = Objects::new(&db, &cfg);
        let (results, rx) = mpsc::sync_channel(1);
        let (tx, jobs) = mpsc::sync_channel(1);
        objects.queue = Some(Queue { tx, rx });
        let mut source = tempfile::tempfile_in("/dev/shm")?;
        source.write_all(b"sealed")?;
        let probe = File::open(format!("/proc/self/fd/{}", source.as_raw_fd()))?;
        fs2::FileExt::lock_exclusive(&source)?;
        assert!(fs2::FileExt::try_lock_exclusive(&probe).is_err());
        let segment = Segment {
            path: "new.part".into(),
            start: 4.,
            end: 5.,
            triggers: Some(TriggerWindow::fixture()),
        };
        let binding = events::save_from(&db, &store, &cfg.camera[0], &segment, source)?;
        let path = PathBuf::from(&binding.path);
        objects.submit(&db, &store, binding.clone());
        // Even with the receiver stalled, nothing retains the original
        // open file description or its tmpfs pages.
        fs2::FileExt::try_lock_exclusive(&probe)?;
        drop(probe);
        let mut job = jobs.try_recv()?;
        let mut bytes = Vec::new();
        let mut snapshot = job.open(&store)?;
        let archive = path.metadata()?;
        let info = snapshot.metadata()?;
        assert_ne!((info.dev(), info.ino()), (archive.dev(), archive.ino()));
        snapshot.read_to_end(&mut bytes)?;
        assert_eq!(bytes, b"sealed");
        results.send((job, Some([91, 0, 0]))).unwrap();
        objects.receive(&db, &store, &cfg);
        assert_eq!(
            db.query_one(
                "SELECT person FROM kestrel_objects WHERE path=?1",
                [&binding.path],
                |r| r.get::<_, u8>(0)
            )?,
            91
        );

        objects.submit(&db, &store, binding.clone());
        let mut expired = jobs.try_recv()?;
        db.execute(
            "UPDATE motion_clips SET state=2 WHERE path=?1",
            [&binding.path],
        )?;
        assert!(expired.open(&store).is_err());
        db.execute(
            "UPDATE motion_clips SET state=1 WHERE path=?1",
            [&binding.path],
        )?;
        objects.submit(&db, &store, binding.clone());
        let mut changed = jobs.try_recv()?;
        objects.submit(&db, &store, binding.clone());
        let mut reading = jobs.try_recv()?;
        drop(reading.open(&store)?);
        let modified = path.metadata()?.modified()?;
        std::fs::write(&path, b"forged")?;
        File::open(&path)?.set_modified(modified)?;
        assert!(changed.open(&store).is_err());
        results.send((reading, Some([98, 0, 0]))).unwrap();
        objects.receive(&db, &store, &cfg);
        assert_eq!(
            db.query_one(
                "SELECT person FROM kestrel_objects WHERE path=?1",
                [&binding.path],
                |r| r.get::<_, u8>(0)
            )?,
            91
        );
        Ok(())
    }

    #[test]
    fn legacy_scores_stay_unbound_until_a_verified_result_replaces_them() -> Result<()> {
        let (_temp, cfg, store, db, published) = fixture()?;
        db.execute_batch("DROP TABLE kestrel_objects;
            CREATE TABLE kestrel_objects(path TEXT PRIMARY KEY,camera,stamp,start_time,person,vehicle,animal);
            INSERT INTO kestrel_objects SELECT path,camera,modified,start_time,85,0,0 FROM motion_clips;")?;
        super::super::desk::schema(&db)?;
        super::super::desk::schema(&db)?;
        assert!(db
            .prepare("SELECT 1 FROM kestrel_objects WHERE person=85 AND end_time IS NULL")?
            .exists([])?);
        let mut objects = Objects::new(&db, &cfg);
        let (results, rx) = mpsc::sync_channel(1);
        let (tx, jobs) = mpsc::sync_channel(1);
        objects.queue = Some(Queue { tx, rx });
        objects.submit(&db, &store, published.clone());
        results.send((jobs.try_recv()?, Some([92, 0, 0]))).unwrap();
        objects.receive(&db, &store, &cfg);
        assert!(db
            .prepare(
                "SELECT 1 FROM kestrel_objects WHERE person=92 AND end_time=2
            AND bytes=4 AND inode=10 AND source=?1 AND trigger_ms=x'00000000'"
            )?
            .exists([&published.source])?);
        Ok(())
    }

    #[test]
    fn unreadable_publication_reports_only_while_current() -> Result<()> {
        let (_temp, cfg, store, db, published) = fixture()?;
        let mut objects = Objects::new(&db, &cfg);
        // The fixture's publication is current but the media is missing.
        objects.submit(&db, &store, published.clone());
        let status = || {
            db.query_one("SELECT status FROM kestrel_classifiers", [], |r| {
                r.get::<_, String>(0)
            })
        };
        let deadline = Instant::now() + Duration::from_secs(3);
        while status()? == "Waiting for motion" {
            objects.receive(&db, &store, &cfg);
            ensure!(
                Instant::now() < deadline,
                "Worker silently dropped an unreadable clip"
            );
            thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(status()?, "Cannot read recording");
        db.execute(
            "UPDATE kestrel_classifiers SET status='Waiting for motion'",
            [],
        )?;
        for stale in ["expired", "revoked"] {
            objects.submit(&db, &store, published.clone());
            let reply = objects
                .queue
                .as_ref()
                .unwrap()
                .rx
                .recv_timeout(Duration::from_secs(3))?;
            let (results, rx) = mpsc::sync_channel(1);
            let (tx, _jobs) = mpsc::sync_channel(1);
            objects.queue = Some(Queue { tx, rx });
            if stale == "expired" {
                db.execute("UPDATE motion_clips SET state=2", [])?;
            } else {
                objects.enabled.clear();
            }
            results.send(reply).unwrap();
            objects.receive(&db, &store, &cfg);
            assert_eq!(status()?, "Waiting for motion");
            assert!(!db.prepare("SELECT 1 FROM kestrel_objects")?.exists([])?);
            objects.queue = None;
            db.execute("UPDATE motion_clips SET state=1", [])?;
        }
        Ok(())
    }

    #[test]
    fn classifier_skips_a_binding_retimed_before_submission() -> Result<()> {
        let (_temp, cfg, store, db, published) = fixture()?;
        let mut objects = Objects::new(&db, &cfg);
        let (_results, rx) = mpsc::sync_channel(1);
        let (tx, jobs) = mpsc::sync_channel(1);
        objects.queue = Some(Queue { tx, rx });
        db.execute_batch("UPDATE recordings SET end_time=3; UPDATE motion_clips SET end_time=3")?;
        objects.submit(&db, &store, published.clone());
        assert!(jobs.try_recv().is_err());
        Ok(())
    }

    #[test]
    fn decoder_limit_precedes_ffmpeg_and_allows_a_4k_frame() -> Result<()> {
        let command = decoder();
        assert_eq!(command.get_program(), "/usr/bin/prlimit");
        assert_eq!(
            command.get_args().collect::<Vec<_>>(),
            ["--as=805306368", "--", "/usr/bin/ffmpeg"]
        );
        let temp = tempfile::tempdir()?;
        let path = temp.path().join("frame.mp4");
        let status = Command::new("/usr/bin/ffmpeg")
            .env_clear()
            .env("OPENBLAS_NUM_THREADS", "1")
            .args([
                "-nostdin",
                "-loglevel",
                "error",
                "-filter_threads",
                "1",
                "-f",
                "lavfi",
                "-i",
                "color=black:size=3840x2160:rate=1",
                "-frames:v",
                "1",
                "-c:v",
                "libx264",
                "-preset",
                "ultrafast",
                "-threads",
                "1",
            ])
            .arg(&path)
            .status()?;
        assert!(status.success());
        assert_eq!(
            frame(&File::open(path)?, 0, &Shutdown::default())?.len(),
            FRAME
        );
        Ok(())
    }

    #[test]
    fn a_stalled_result_queue_releases_the_worker_without_losing_a_reply() -> Result<()> {
        let shutdown = Shutdown::default();
        let mut command = Command::new("/usr/bin/python3");
        command
            .env_clear()
            .args(["-I", "-c", "import os;os.write(1,b'KOB1');os.read(0,1)"]);
        let mut worker = Some(Worker::start(command, &shutdown)?);
        let (tx, rx) = mpsc::sync_channel(1);
        assert!(deliver(&mut worker, &tx, 1));
        assert!(worker.is_some());
        let sender = thread::spawn(move || deliver(&mut worker, &tx, 2));
        let deadline = Instant::now() + Duration::from_secs(2);
        while !shutdown.children().processes.is_empty() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(5));
        }
        let unloaded = shutdown.children().processes.is_empty();
        assert_eq!(rx.recv_timeout(Duration::from_secs(1))?, 1);
        assert_eq!(rx.recv_timeout(Duration::from_secs(1))?, 2);
        assert!(sender.join().unwrap());
        assert!(unloaded, "the stalled writer pinned the idle worker");
        Ok(())
    }

    #[test]
    fn no_decodable_frame_keeps_a_healthy_worker() -> Result<()> {
        let (_temp, cfg, store, db, published) = fixture()?;
        let mut objects = Objects::new(&db, &cfg);
        let (_results, rx) = mpsc::sync_channel(1);
        let (tx, jobs) = mpsc::sync_channel(1);
        objects.queue = Some(Queue { tx, rx });
        objects.submit(&db, &store, published.clone());
        let job = jobs.try_recv()?;
        let mut command = Command::new("/usr/bin/python3");
        command.env_clear().args([
            "-I",
            "-c",
            "import os,sys
os.write(1,b'KOB1')
assert len(sys.stdin.buffer.read(320*320*3)) == 320*320*3
os.write(1,bytes([95,0,0]))",
        ]);
        let shutdown = Shutdown::default();
        let mut worker = Some(Worker::start(command, &shutdown)?);
        let idle = worker.as_ref().unwrap().idle_at;
        let file = tempfile::tempfile()?;
        assert!(job
            .analyze(&shutdown, &file, |_| panic!("Invalid frame submitted"))?
            .is_none());
        assert_eq!(
            Worker::remaining(&mut worker, idle - Duration::from_secs(60)),
            Duration::from_secs(60)
        );
        assert_eq!(
            Worker::infer(&mut worker, &vec![0; FRAME], || panic!(
                "Healthy worker restarted"
            ))?,
            [95, 0, 0]
        );
        let renewed = worker.as_ref().unwrap().idle_at;
        assert!(renewed > idle);
        assert!(job
            .analyze(&shutdown, &file, |_| panic!("Invalid frame submitted"))?
            .is_none());
        Worker::remaining(&mut worker, renewed);
        assert!(worker.is_none());
        assert!(shutdown.children().processes.is_empty());
        Ok(())
    }

    #[test]
    fn exited_worker_restarts_for_the_current_frame() -> Result<()> {
        let shutdown = Shutdown::default();
        let mut command = Command::new("/usr/bin/printf");
        command.env_clear().arg("KOB1");
        let mut worker = Some(Worker::start(command, &shutdown)?);
        let deadline = Instant::now() + Duration::from_secs(5);
        while worker.as_ref().unwrap().child.try_wait()?.is_none() {
            ensure!(Instant::now() < deadline, "Test worker did not exit");
            thread::sleep(Duration::from_millis(1));
        }
        let score = Worker::infer(&mut worker, &[80, 10, 0], || {
            let mut command = Command::new("/usr/bin/python3");
            command.env_clear().args([
                "-I",
                "-c",
                "import os; os.write(1,b'KOB1'); os.write(1,os.read(0,3))",
            ]);
            Worker::start(command, &shutdown)
        })?;
        assert_eq!(score, [80, 10, 0]);
        assert_eq!(shutdown.children().processes.len(), 1);
        Ok(())
    }

    #[test]
    fn skipped_clip_status_requires_the_current_policy_and_catalog() -> Result<()> {
        let (_temp, cfg, store, db, published) = fixture()?;
        db.query_row("PRAGMA journal_mode=WAL", [], |_| Ok(()))?;
        let mut objects = Objects::new(&db, &cfg);
        let mut published = published;
        published.bytes = MAX_CLIP_BYTES + 1;
        db.execute("UPDATE motion_clips SET bytes=?1", [published.bytes])?;
        db.execute("UPDATE recordings SET bytes=?1", [published.bytes])?;
        let mut skip = || -> Result<String> {
            objects.submit(&db, &store, published.clone());
            Ok(db.query_row("SELECT status FROM kestrel_classifiers", [], |r| r.get(0))?)
        };
        assert_eq!(skip()?, "Skipped a clip · busy or too large");
        db.execute_batch("UPDATE kestrel_classifiers SET status='Waiting',threshold=70;")?;
        let revoked = skip()?;
        db.execute_batch(
            "UPDATE kestrel_classifiers SET status='Waiting',threshold=50;
            CREATE TEMP TRIGGER change AFTER UPDATE OF status ON kestrel_classifiers BEGIN
                UPDATE motion_clips SET modified='other'; END;",
        )?;
        let altered = skip()?;
        db.execute_batch("DROP TRIGGER change; UPDATE kestrel_classifiers SET status='Waiting';UPDATE motion_clips SET modified='stamp';")?;
        let active = store.root.join("index.db");
        let moved = store.root.join("old.db");
        std::fs::rename(&active, &moved)?;
        std::fs::copy(&moved, &active)?;
        assert!(store.check_catalog(&db).is_err());
        let replaced = skip()?;
        assert_eq!([revoked, altered, replaced], ["Waiting"; 3]);
        Ok(())
    }

    #[test]
    fn classifier_verifies_label_scores_and_identity_after_publication() -> Result<()> {
        let (_temp, cfg, store, db, published) = fixture()?;
        let file = store.root.join("motion-clip.mp4");
        let path = file.to_str().unwrap();
        // Feed a synthetic reply through the writer without starting any GPU worker.
        let mut objects = Objects::new(&db, &cfg);
        let (results, rx) = mpsc::sync_channel(1);
        let (tx, jobs) = mpsc::sync_channel(1);
        objects.queue = Some(Queue { tx, rx });
        let mut classify = |change: &str| -> Result<String> {
            objects.submit(&db, &store, published.clone());
            let job = jobs.try_recv()?;
            db.execute_batch(change)?;
            results.send((job, Some([93, 0, 0]))).unwrap();
            objects.receive(&db, &store, &cfg);
            Ok(db.query_row("SELECT status FROM kestrel_classifiers", [], |r| r.get(0))?)
        };
        for change in [
            "UPDATE motion_clips SET modified='replacement'",
            "UPDATE motion_clips SET end_time=3; UPDATE recordings SET end_time=3",
            "UPDATE motion_clips SET bytes=5; UPDATE recordings SET bytes=5",
            "UPDATE motion_clips SET inode=11",
        ] {
            assert_eq!(classify(change)?, "Waiting for motion");
            assert_eq!(
                db.query_row("SELECT COUNT(*) FROM kestrel_objects", [], |r| r
                    .get::<_, usize>(0))?,
                0
            );
            db.execute_batch("UPDATE motion_clips SET modified='stamp',end_time=2,bytes=4,inode=10; UPDATE recordings SET end_time=2,bytes=4")?;
        }
        for trigger in [
            "AFTER UPDATE OF status ON kestrel_classifiers WHEN NEW.status='GPU active'
             BEGIN UPDATE motion_clips SET end_time=3; UPDATE recordings SET end_time=3; END",
            "AFTER UPDATE OF status ON kestrel_classifiers WHEN NEW.status='GPU active'
             BEGIN UPDATE motion_clips SET bytes=5; UPDATE recordings SET bytes=5; END",
            "AFTER UPDATE OF status ON kestrel_classifiers WHEN NEW.status='GPU active'
             BEGIN UPDATE motion_clips SET inode=20; END",
            "AFTER UPDATE OF status ON kestrel_classifiers WHEN NEW.status='GPU active'
             BEGIN UPDATE kestrel_classifiers SET status='Waiting for motion'; END",
            "AFTER UPDATE OF status ON kestrel_classifiers WHEN NEW.status='GPU active'
             BEGIN UPDATE kestrel_classifiers SET last_seen=NULL; END",
            "AFTER INSERT ON kestrel_objects BEGIN UPDATE kestrel_objects SET person=0,vehicle=87; END",
            "AFTER INSERT ON kestrel_objects BEGIN UPDATE kestrel_objects SET stamp='other'; END",
            "AFTER INSERT ON kestrel_objects BEGIN UPDATE motion_clips SET modified='other'; END",
            "BEFORE INSERT ON kestrel_objects BEGIN SELECT RAISE(IGNORE); END",
            "AFTER UPDATE OF status ON kestrel_classifiers WHEN NEW.status='GPU active'
             BEGIN UPDATE kestrel_objects SET animal=80; END",
        ] {
            db.execute_batch(&format!("CREATE TEMP TRIGGER alter_labels {trigger};"))?;
            assert_eq!(classify("")?, "Could not save labels");
            let intact: bool = db.query_row(
                "SELECT NOT EXISTS(SELECT 1 FROM kestrel_objects)
                 AND EXISTS(SELECT 1 FROM recordings JOIN motion_clips USING(path)
                            WHERE path=?1 AND modified='stamp' AND inode=10
                            AND motion_clips.end_time=2 AND recordings.end_time=2
                            AND motion_clips.bytes=4 AND recordings.bytes=4)",
                [path],
                |r| r.get(0),
            )?;
            assert!(intact);
            db.execute_batch("DROP TRIGGER alter_labels")?;
        }
        assert_eq!(classify("")?, "GPU active");
        assert_eq!(
            db.query_row(
                "SELECT person,vehicle,animal FROM kestrel_objects",
                [],
                |r| Ok([r.get::<_, u8>(0)?, r.get(1)?, r.get(2)?])
            )?,
            [93, 0, 0]
        );
        Ok(())
    }
    #[test]
    fn a_late_score_cannot_cross_between_revoked_and_active_jobs() -> Result<()> {
        let (client, mut late) = UnixStream::pair()?;
        client.set_nonblocking(true)?;
        let mut worker = Some(client);
        let read = |stream: &mut UnixStream| -> Result<[u8; 3]> {
            let mut score = [0; 3];
            stream.read_exact(&mut score)?;
            Ok(score)
        };
        assert!(exchange(&mut worker, read).is_err());
        assert!(worker.is_none());
        assert!(late.write_all(&[95, 0, 0]).is_err());
        let (next, mut active) = UnixStream::pair()?;
        worker = Some(next);
        active.write_all(&[0, 87, 0])?;
        assert_eq!(exchange(&mut worker, read)?, [0, 87, 0]);
        assert!(worker.is_some());
        Ok(())
    }
    #[test]
    fn choose_up_to_three_distinct_trigger_frames() {
        let bytes = |a: &[u32]| a.iter().flat_map(|v| v.to_le_bytes()).collect::<Vec<_>>();
        assert!(samples(&[]).is_empty());
        assert_eq!(samples(&bytes(&[15, 90, 93])), vec![15]);
        assert_eq!(
            samples(&bytes(&[1, 10, 1200, 2000, 4000])),
            vec![1, 1200, 4000]
        );
    }
}
