//! Sample published motion *after* the recording commit. GPU work never
//! gates retention, alerts, or publication. A later result must still match
//! the original sealed clip and the same camera's current classifier policy.
use super::{motion::Segment, Camera, Config, Store};
use anyhow::{ensure, Context, Result};
use kestrel_wall::model::{stream_identity, Classifier};
use nix::sys::memfd::{memfd_create, MFdFlags};
use rusqlite::{Connection, OptionalExtension, Transaction, TransactionBehavior};
use std::{
    collections::HashMap,
    fs::File,
    io::{Read, Seek, Write},
    os::{fd::OwnedFd, unix::net::UnixStream},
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
        let mut worker = Worker { child, pipe: input };
        let mut ready = [0; 4];
        worker.pipe.read_exact(&mut ready)?;
        ensure!(ready == *b"KOB1", "Unrecognized object worker");
        Ok(worker)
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

fn frame(clip: &File, ms: u32, shutdown: &Shutdown) -> Result<Vec<u8>> {
    // Keep the raw frame in anonymous memory even on systems with a disk-backed /tmp.
    let mut rgb = File::from(memfd_create("kestrel-rgb", MFdFlags::MFD_CLOEXEC)?);
    let child=shutdown.spawn(Command::new("/usr/bin/ffmpeg")
        .env_clear().args(["-nostdin","-loglevel","error","-threads","1","-filter_threads","1",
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

#[derive(Default, PartialEq)]
struct Binding {
    start: f64,
    end: f64,
    bytes: u64,
    inode: u64,
}
impl Binding {
    fn read(row: &rusqlite::Row<'_>) -> rusqlite::Result<Self> {
        Ok(Self {
            start: row.get(0)?,
            end: row.get(1)?,
            bytes: row.get(2)?,
            inode: row.get(3)?,
        })
    }
}

struct Job {
    binding: Binding,
    path: String,
    camera: String,
    stamp: String,
    frames: Vec<u32>,
    clip: File,
    threshold: u8,
    policy: Weak<Policy>,
}
impl Job {
    fn active(&self) -> bool {
        self.policy.strong_count() != 0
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
        let current = || {
            tx.query_row(
                "SELECT m.start_time,m.end_time,m.bytes,m.inode FROM main.motion_clips m
                 JOIN main.recordings r USING(path,camera,start_time,end_time,bytes)
                 JOIN main.motion_origins o ON o.path=m.path
                 JOIN main.kestrel_classifiers c ON c.camera=m.camera AND c.source=o.source
                 WHERE m.state=1 AND m.path=?1 AND m.camera=?2 AND m.modified=?3
                   AND o.source=?4 AND c.threshold=?5",
                (
                    &self.path,
                    &self.camera,
                    &self.stamp,
                    &policy.source,
                    self.threshold,
                ),
                Binding::read,
            )
            .optional()
        };
        if current()?.as_ref() != Some(&self.binding) {
            // Expiry or a policy change can legitimately win this race.
            return Ok(());
        }
        // Failure and skip statuses must not create evidence or alter
        // previously verified labels, even through catalog triggers.
        let labels = || {
            tx.query_row(
                "SELECT path,camera,stamp,start_time,person,vehicle,animal
                 FROM main.kestrel_objects WHERE path=?1",
                [&self.path],
                |r| {
                    Ok([
                        r.get::<_, rusqlite::types::Value>(0)?,
                        r.get(1)?,
                        r.get(2)?,
                        r.get(3)?,
                        r.get(4)?,
                        r.get(5)?,
                        r.get(6)?,
                    ])
                },
            )
            .optional()
        };
        let previous = if scores.is_err() { labels()? } else { None };
        let expected = scores.ok().map(|[person, vehicle, animal]| {
            (
                &self.path,
                &self.camera,
                &self.stamp,
                self.binding.start,
                person,
                vehicle,
                animal,
            )
        });
        if let Some(values) = expected {
            let inserted = tx.execute(
                "INSERT OR REPLACE INTO main.kestrel_objects
                 (path,camera,stamp,start_time,person,vehicle,animal) VALUES(?1,?2,?3,?4,?5,?6,?7)",
                values,
            )?;
            ensure!(inserted == 1, "Classifier insert suppressed");
        }
        let status = scores.err().unwrap_or("GPU active");
        let seen = super::now();
        let updated = tx.execute(
            "UPDATE main.kestrel_classifiers SET status=?2,last_seen=?3 WHERE camera=?1",
            (&self.camera, status, seen),
        )?;
        ensure!(updated == 1, "Classifier status update suppressed");
        let verified: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM main.kestrel_classifiers
             WHERE camera=?1 AND status=?2 AND last_seen=?3)",
            (&self.camera, status, seen),
            |r| r.get(0),
        )?;
        ensure!(
            verified && current()?.as_ref() == Some(&self.binding),
            "Classifier status or recording changed during save"
        );
        if let Some(values) = expected {
            let verified: bool = tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM main.kestrel_objects
                 WHERE path=?1 AND camera=?2 AND stamp=?3 AND start_time=?4
                   AND person=?5 AND vehicle=?6 AND animal=?7)",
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

    fn analyze(&self, worker: &mut Worker) -> Result<[u8; 3]> {
        let mut best = [0; 3];
        let mut sampled = false;
        for &ms in &self.frames {
            ensure!(self.active(), "Analysis cancelled");
            // A container may end just before its reported final mark.
            let Ok(rgb) = frame(&self.clip, ms, &worker.child.shutdown) else {
                continue;
            };
            ensure!(self.active(), "Analysis cancelled");
            worker.pipe.write_all(&rgb)?;
            let mut score = [0; 3];
            worker.pipe.read_exact(&mut score)?;
            for (seen, v) in best.iter_mut().zip(score) {
                ensure!(v <= 100, "Invalid score");
                if v >= self.threshold {
                    *seen = (*seen).max(v);
                }
            }
            sampled = true;
        }
        ensure!(sampled, "No frames");
        Ok(best)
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
) -> Option<[u8; 3]> {
    let scores = run(worker.as_mut()?).ok();
    if scores.is_none() {
        *worker = None;
    }
    scores
}

type Reply = (Job, Option<[u8; 3]>);
struct Queue {
    tx: SyncSender<Job>,
    rx: Receiver<Reply>,
}
impl Queue {
    fn start(shutdown: Shutdown) -> Result<Self> {
        let service = Service::local()?;
        let (tx, jobs) = mpsc::sync_channel::<Job>(3);
        let (results, rx) = mpsc::sync_channel(2);
        thread::Builder::new()
            .name("classify-motion".into())
            .spawn(move || {
                let mut worker = None;
                let mut retry = Instant::now();
                loop {
                    let job = match jobs.recv_timeout(Duration::from_secs(120)) {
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
                    if worker.is_none() && Instant::now() >= retry {
                        worker = service.start(&shutdown).ok();
                    }
                    let scores = exchange(&mut worker, |w| job.analyze(w));
                    if !job.active() {
                        // Finishing an in-flight frame for a revoked job is
                        // neither a label nor a reason to pause other cameras.
                        continue;
                    }
                    if scores.is_none() && Instant::now() >= retry {
                        retry = Instant::now() + Duration::from_secs(20);
                    }
                    if results.send((job, scores)).is_err() {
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

    pub fn available(&self) -> bool {
        Service::local().is_ok_and(|s| s.installed())
    }

    pub fn reload(&mut self, db: &Connection, cfg: &Config) {
        // Revoke policy tokens, not the worker. Disconnecting while a
        // frame is in flight would let a quick re-enable start a second
        // GPU session. The worker releases its model on idle timeout.
        let mut previous = std::mem::take(&mut self.enabled);
        if !Classifier::supports_samples(db) {
            return;
        }
        for cam in cfg.camera.iter().filter(|cam| cfg.is_motion(&cam.id)) {
            let source = stream_identity(cam);
            if let Ok(threshold) = db.query_row(
                "SELECT threshold FROM main.kestrel_classifiers
                 WHERE camera=?1 AND source=?2 AND threshold BETWEEN 10 AND 99",
                (&cam.id, &source),
                |r| r.get::<_, u8>(0),
            ) {
                let policy = previous
                    .remove(&cam.id)
                    .filter(|p| p.threshold == threshold && p.source == source)
                    .unwrap_or_else(|| Arc::new(Policy { source, threshold }));
                self.enabled.insert(cam.id.clone(), policy);
            }
        }
    }

    pub fn submit(
        &mut self,
        db: &Connection,
        store: &Store,
        camera: &Camera,
        segment: &Segment,
        file: File,
    ) {
        let Some(policy) = self.enabled.get(&camera.id) else {
            return;
        };
        if self.shutdown.children().stopping || !Classifier::supports_samples(db) {
            return;
        }
        let prepare = || -> Result<Option<Job>> {
            let stem = segment
                .path
                .file_stem()
                .and_then(|s| s.to_str())
                .context("Fragment name")?;
            let path = store
                .root
                .join(format!("motion-{stem}.mp4"))
                .to_str()
                .context("Path")?
                .to_owned();
            let sample: Option<(Binding, String, Vec<u8>)> = db
                .query_row(
                    "SELECT m.start_time,m.end_time,m.bytes,m.inode,m.modified,o.kestrel_trigger_ms
                     FROM main.motion_clips m JOIN main.motion_origins o USING(path)
                     JOIN main.recordings r USING(path,camera,start_time,end_time,bytes)
                     WHERE m.path=?1 AND m.camera=?2 AND o.source=?3
                       AND m.state=1 AND length(o.kestrel_trigger_ms) BETWEEN 4 AND 8192",
                    (&path, &camera.id, &policy.source),
                    |r| Ok((Binding::read(r)?, r.get(4)?, r.get(5)?)),
                )
                .optional()?;
            Ok(sample.map(|(binding, stamp, packed)| Job {
                binding,
                path,
                stamp,
                frames: samples(&packed),
                clip: file,
                camera: camera.id.clone(),
                threshold: policy.threshold,
                policy: Arc::downgrade(policy),
            }))
        };
        // No identity means there is no safe status update to make.
        let Ok(Some(job)) = prepare() else { return };
        let skipped = |job: Job| {
            let _ = job.save_result(db, store, policy, Err("Skipped a clip · busy or too large"));
        };
        // Bound the amount of temporary video retained after publication.
        if !job
            .clip
            .metadata()
            .is_ok_and(|m| m.len() <= 32 * 1024 * 1024)
        {
            return skipped(job);
        }
        if self.queue.is_none() {
            self.queue = Queue::start(self.shutdown.clone()).ok();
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
                "Check GPU, model and decoder"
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
                binding: Binding::default(),
                camera: id.to_owned(),
                path: String::new(),
                stamp: String::new(),
                clip: tempfile::tempfile()?,
                frames: vec![0],
                policy: Arc::downgrade(policy),
                threshold: policy.threshold,
            })
        };
        let first = queued("a")?;
        let second = queued("b")?;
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

    fn fixture() -> Result<(tempfile::TempDir, Config, Store, Connection, Segment)> {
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
        let segment = Segment {
            path: "clip.part".into(),
            start: 1.,
            end: 2.,
            triggers: None,
        };
        Ok((temp, cfg, store, db, segment))
    }

    #[test]
    fn turning_the_last_policy_off_and_back_on_reuses_one_queue() -> Result<()> {
        let (_temp, cfg, store, db, segment) = fixture()?;
        let mut objects = Objects::new(&db, &cfg);
        let (results, rx) = mpsc::sync_channel(1);
        let (tx, jobs) = mpsc::sync_channel(1);
        objects.queue = Some(Queue { tx, rx });
        let camera = &cfg.camera[0];
        objects.submit(&db, &store, camera, &segment, tempfile::tempfile()?);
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
        objects.submit(&db, &store, camera, &segment, tempfile::tempfile()?);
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
        let (_temp, cfg, store, db, segment) = fixture()?;
        let mut objects = Objects::new(&db, &cfg);
        let (results, rx) = mpsc::sync_channel(1);
        let (tx, jobs) = mpsc::sync_channel(1);
        objects.queue = Some(Queue { tx, rx });
        db.execute_batch("CREATE TEMP TRIGGER forge AFTER UPDATE OF status ON kestrel_classifiers
            WHEN NEW.status='Check GPU, model and decoder' BEGIN
            INSERT OR REPLACE INTO kestrel_objects SELECT path,camera,modified,start_time,93,0,0 FROM motion_clips; END;")?;
        for previous in [None, Some(51)] {
            if previous.is_some() {
                db.execute_batch("INSERT INTO kestrel_objects SELECT path,camera,modified,start_time,51,0,0 FROM motion_clips;")?;
            }
            objects.submit(&db, &store, &cfg.camera[0], &segment, tempfile::tempfile()?);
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
        objects.submit(&db, &store, &cfg.camera[0], &segment, tempfile::tempfile()?);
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
    fn skipped_clip_status_requires_the_current_policy_and_catalog() -> Result<()> {
        let (_temp, cfg, store, db, segment) = fixture()?;
        db.query_row("PRAGMA journal_mode=WAL", [], |_| Ok(()))?;
        let mut objects = Objects::new(&db, &cfg);
        let mut skip = || -> Result<String> {
            let file = tempfile::tempfile()?;
            file.set_len((32 << 20) + 1)?;
            objects.submit(&db, &store, &cfg.camera[0], &segment, file);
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
        let (_temp, cfg, store, db, segment) = fixture()?;
        let file = store.root.join("motion-clip.mp4");
        let path = file.to_str().unwrap();
        // Feed a synthetic reply through the writer without starting any GPU worker.
        let mut objects = Objects::new(&db, &cfg);
        let (results, rx) = mpsc::sync_channel(1);
        let (tx, jobs) = mpsc::sync_channel(1);
        objects.queue = Some(Queue { tx, rx });
        let mut classify = |change: &str| -> Result<String> {
            objects.submit(&db, &store, &cfg.camera[0], &segment, tempfile::tempfile()?);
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
        assert!(exchange(&mut worker, read).is_none());
        assert!(worker.is_none());
        assert!(late.write_all(&[95, 0, 0]).is_err());
        let (next, mut active) = UnixStream::pair()?;
        worker = Some(next);
        active.write_all(&[0, 87, 0])?;
        assert_eq!(exchange(&mut worker, read), Some([0, 87, 0]));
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
