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
    process::{Child, Command, Stdio},
    sync::{
        mpsc::{self, Receiver, SyncSender},
        Arc, Weak,
    },
    thread,
    time::{Duration, Instant},
};

const FRAME: usize = 320 * 320 * 3;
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
    fn start(&self) -> Result<Worker> {
        ensure!(self.installed(), "GPU worker unavailable");
        let (input, output) = UnixStream::pair()?;
        input.set_read_timeout(Some(Duration::from_secs(12)))?;
        input.set_write_timeout(Some(Duration::from_secs(4)))?;
        let child = Command::new(&self.program)
            .env_clear()
            .env("LD_LIBRARY_PATH", &self.assets)
            .env("CUDA_CACHE_DISABLE", "1")
            .arg(&self.assets)
            .stdin(Stdio::from(OwnedFd::from(output.try_clone()?)))
            .stdout(Stdio::from(OwnedFd::from(output)))
            .stderr(Stdio::null())
            .spawn()?;
        let mut worker = Worker { child, pipe: input };
        let mut ready = [0; 4];
        worker.pipe.read_exact(&mut ready)?;
        ensure!(ready == *b"KOB1", "Unrecognized object worker");
        Ok(worker)
    }
}
struct Worker {
    child: Child,
    pipe: UnixStream,
}
impl Drop for Worker {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn frame(clip: &File, ms: u32) -> Result<Vec<u8>> {
    // Keep the raw frame in anonymous memory even on systems with a disk-backed /tmp.
    let mut rgb = File::from(memfd_create("kestrel-rgb", MFdFlags::MFD_CLOEXEC)?);
    let mut child=Command::new("/usr/bin/ffmpeg")
        .env_clear().args(["-nostdin","-loglevel","error","-threads","1","-filter_threads","1",
        "-protocol_whitelist","file","-ss",&format!("{:.3}",f64::from(ms)/1000.),"-f","mp4",
        "-i","/proc/self/fd/0","-an","-sn","-frames:v","1","-vf",
        "scale=320:320:force_original_aspect_ratio=decrease,pad=320:320:(ow-iw)/2:(oh-ih)/2:color=0x727272",
        "-pix_fmt","rgb24","-threads","1","-f","rawvideo","pipe:1"])
        .stdin(Stdio::from(clip.try_clone()?)).stdout(Stdio::from(rgb.try_clone()?))
        .stderr(Stdio::null()).spawn()?;
    let deadline = Instant::now() + Duration::from_secs(4);
    loop {
        if let Some(result) = child.try_wait()? {
            ensure!(result.success(), "Video frame unavailable");
            break;
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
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

struct Job {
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
    fn save_labels(
        &self,
        db: &Connection,
        policy: &Policy,
        [person, vehicle, animal]: [u8; 3],
    ) -> Result<()> {
        let tx = Transaction::new_unchecked(db, TransactionBehavior::Immediate)?;
        let current = || {
            tx.query_row(
                "SELECT m.start_time FROM main.motion_clips m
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
                |r| r.get::<_, f64>(0),
            )
            .optional()
        };
        let Some(start) = current()? else {
            // Expiry or a policy change can legitimately win this race.
            return Ok(());
        };
        let expected = (
            &self.path,
            &self.camera,
            &self.stamp,
            start,
            person,
            vehicle,
            animal,
        );
        let inserted = tx.execute(
            "INSERT OR REPLACE INTO main.kestrel_objects
             (path,camera,stamp,start_time,person,vehicle,animal) VALUES(?1,?2,?3,?4,?5,?6,?7)",
            expected,
        )?;
        ensure!(inserted == 1, "Classifier insert suppressed");
        let updated = tx.execute(
            "UPDATE main.kestrel_classifiers SET status='GPU active',last_seen=?2 WHERE camera=?1",
            (&self.camera, super::now()),
        )?;
        ensure!(updated == 1, "Classifier status update suppressed");
        let verified: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM main.kestrel_objects
             WHERE path=?1 AND camera=?2 AND stamp=?3 AND start_time=?4
               AND person=?5 AND vehicle=?6 AND animal=?7)",
            expected,
            |r| r.get(0),
        )?;
        ensure!(
            verified && current()? == Some(start),
            "Object labels changed during save"
        );
        tx.commit()?;
        Ok(())
    }

    fn analyze(&self, worker: &mut Worker) -> Result<[u8; 3]> {
        let mut best = [0; 3];
        let mut sampled = false;
        for &ms in &self.frames {
            ensure!(self.active(), "Analysis cancelled");
            // A container may end just before its reported final mark.
            let Ok(rgb) = frame(&self.clip, ms) else {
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
    fn start() -> Result<Self> {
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
                        worker = service.start().ok();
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
    enabled: HashMap<String, Arc<Policy>>,
    queue: Option<Queue>,
}

impl Objects {
    pub fn new(db: &Connection, cfg: &Config) -> Self {
        let mut s = Self {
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
        let mut previous = std::mem::take(&mut self.enabled);
        if !Classifier::supports_samples(db) {
            self.queue = None;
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
        drop(previous);
        if self.enabled.is_empty() {
            self.queue = None;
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
        if !Classifier::supports_samples(db) {
            return;
        }
        let send = || -> Result<()> {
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
            let sample: Option<(String, Vec<u8>)> = db
                .query_row(
                    "SELECT m.modified,o.kestrel_trigger_ms
                     FROM main.motion_clips m JOIN main.motion_origins o USING(path)
                     WHERE m.path=?1 AND m.camera=?2 AND o.source=?3
                       AND m.state=1 AND length(o.kestrel_trigger_ms) BETWEEN 4 AND 8192",
                    (&path, &camera.id, &policy.source),
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .optional()?;
            let Some((stamp, packed)) = sample else {
                return Ok(());
            };
            // Bound the amount of temporary video retained after publication.
            ensure!(
                file.metadata()?.len() <= 32 * 1024 * 1024,
                "Fragment too large"
            );
            if self.queue.is_none() {
                self.queue = Some(Queue::start()?);
            }
            let queue = self.queue.as_ref().context("No GPU queue")?;
            queue
                .tx
                .try_send(Job {
                    path,
                    stamp,
                    frames: samples(&packed),
                    clip: file,
                    camera: camera.id.clone(),
                    threshold: policy.threshold,
                    policy: Arc::downgrade(policy),
                })
                .map_err(|_| anyhow::anyhow!("GPU queue full"))?;
            Ok(())
        };
        if send().is_err() {
            let _=db.execute("UPDATE kestrel_classifiers SET status='Skipped a clip · busy or too large' WHERE camera=?1",[&camera.id]);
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
                if job.save_labels(db, &policy, scores).is_ok() {
                    continue;
                }
                "Could not save labels"
            } else {
                "Check GPU, model and decoder"
            };
            let _ = db.execute(
                "UPDATE main.kestrel_classifiers SET status=?2,last_seen=?3
                 WHERE camera=?1 AND source=?4 AND threshold=?5",
                (
                    &job.camera,
                    status,
                    super::now(),
                    &policy.source,
                    job.threshold,
                ),
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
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

    #[test]
    fn classifier_verifies_label_scores_and_identity_after_publication() -> Result<()> {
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
        db.execute_batch(
            "CREATE TABLE recordings(path TEXT PRIMARY KEY,camera,start_time,end_time,bytes);
             INSERT INTO recordings VALUES('clip','a',1,2,4);",
        )?;
        super::super::events::init(&db)?;
        super::super::desk::tables(&db)?;
        let source = stream_identity(&cfg.camera[0]);
        db.execute(
            "INSERT INTO motion_origins(path,source) VALUES ('clip',?1)",
            [&source],
        )?;
        db.execute_batch("INSERT INTO motion_clips VALUES('clip','a',1,2,4,10,'stamp',1)")?;
        db.execute(
            "INSERT INTO kestrel_classifiers(camera,source,threshold,status)
             VALUES('a',?1,50,'Waiting for motion')",
            [&source],
        )?;
        // Feed a synthetic reply through the writer without starting any GPU worker.
        let mut objects = Objects::new(&db, &cfg);
        let policy = Arc::downgrade(&objects.enabled["a"]);
        let (results, rx) = mpsc::sync_channel(1);
        objects.queue = Some(Queue {
            tx: mpsc::sync_channel(1).0,
            rx,
        });
        let mut classify = || -> Result<String> {
            let job = Job {
                camera: "a".into(),
                path: "clip".into(),
                stamp: "stamp".into(),
                frames: vec![0],
                clip: tempfile::tempfile()?,
                threshold: 50,
                policy: policy.clone(),
            };
            results.send((job, Some([93, 0, 0]))).unwrap();
            objects.receive(&db, &store, &cfg);
            Ok(db.query_row("SELECT status FROM kestrel_classifiers", [], |r| r.get(0))?)
        };
        db.execute_batch("UPDATE motion_clips SET modified='replacement'")?;
        assert_eq!(classify()?, "Waiting for motion");
        db.execute_batch("UPDATE motion_clips SET modified='stamp'")?;
        for trigger in [
            "AFTER INSERT ON kestrel_objects BEGIN UPDATE kestrel_objects SET person=0,vehicle=87; END",
            "AFTER INSERT ON kestrel_objects BEGIN UPDATE kestrel_objects SET stamp='other'; END",
            "AFTER INSERT ON kestrel_objects BEGIN UPDATE motion_clips SET modified='other'; END",
            "BEFORE INSERT ON kestrel_objects BEGIN SELECT RAISE(IGNORE); END",
            "AFTER UPDATE OF status ON kestrel_classifiers WHEN NEW.status='GPU active'
             BEGIN UPDATE kestrel_objects SET animal=80; END",
        ] {
            db.execute_batch(&format!("CREATE TEMP TRIGGER alter_labels {trigger};"))?;
            assert_eq!(classify()?, "Could not save labels");
            let intact: bool = db.query_row(
                "SELECT NOT EXISTS(SELECT 1 FROM kestrel_objects)
                 AND EXISTS(SELECT 1 FROM recordings JOIN motion_clips USING(path)
                            WHERE path='clip' AND modified='stamp')",
                [],
                |r| r.get(0),
            )?;
            assert!(intact);
            db.execute_batch("DROP TRIGGER alter_labels")?;
        }
        assert_eq!(classify()?, "GPU active");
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
