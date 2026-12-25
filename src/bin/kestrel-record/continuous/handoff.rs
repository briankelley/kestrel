//! Persist completed continuous clips before the shared poller can defer them.
//! Files are private receipts for a specific sealed stage and timeline, never
//! an instruction to index an arbitrary file discovered in the media directory.
use super::{events, seal, target, Identity, Stage, Store};
use crate::{Fragment, InputActivity, Session};
use anyhow::{ensure, Context, Result};
use gst::prelude::*;
use nix::{fcntl::OFlag, unistd::Uid};
use rusqlite::{Connection, Transaction, TransactionBehavior};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::HashMap,
    fs::{self, File, Metadata},
    io::{self, Read},
    os::{
        fd::AsRawFd,
        unix::fs::{MetadataExt, OpenOptionsExt},
    },
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc, Mutex,
    },
};

const PREFIX: &str = ".kestrel-close-v1-";
// Leave space for an unusually long camera ID and escaped store path.
const MAX_BYTES: u64 = 1024 * 1024 + 32768;

fn marker(store: &Store, path: &str) -> PathBuf {
    store
        .media
        .join(format!("{PREFIX}{:x}", Sha256::digest(path.as_bytes())))
}

#[derive(Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
struct Record {
    path: String,
    camera: String,
    start: u64,
    end: u64,
    identity: Identity,
}

impl Record {
    fn new(stage: &Stage, start: f64, end: f64) -> Self {
        Self {
            path: stage.path.clone(),
            camera: stage.camera.clone(),
            start: start.to_bits(),
            end: end.to_bits(),
            identity: Identity {
                modified: stage
                    .identity
                    .pending_stamp(&stage.path, &stage.camera, start, end),
                ..stage.identity
            },
        }
    }

    fn read(path: &Path, info: &Metadata) -> Result<Self> {
        ensure!(
            info.is_file()
                && info.uid() == Uid::effective().as_raw()
                && info.mode() & 0o077 == 0
                && info.nlink() == 1
                && info.len() <= MAX_BYTES,
            "Invalid continuous receipt"
        );
        let file = File::options()
            .read(true)
            .custom_flags((OFlag::O_NOFOLLOW | OFlag::O_NONBLOCK).bits())
            .open(path)?;
        ensure!(
            seal::unchanged(info, &file.metadata()?),
            "Replaced continuous receipt"
        );
        let mut bytes = Vec::new();
        (&file).take(MAX_BYTES + 1).read_to_end(&mut bytes)?;
        ensure!(
            bytes.len() as u64 <= MAX_BYTES && seal::unchanged(info, &file.metadata()?),
            "Changed continuous receipt"
        );
        Ok(serde_json::from_slice(&bytes)?)
    }
}

enum Replay {
    Staged(Receipt),
    Finished(Receipt),
}

pub(crate) struct Receipt {
    stage: Stage,
    start: f64,
    end: f64,
    written: Metadata,
}

impl Receipt {
    pub(crate) fn persist(stage: Stage, store: &Store, start: f64, end: f64) -> Result<Self> {
        let record = Record::new(&stage, start, end);
        let mut temp = tempfile::NamedTempFile::new_in(&store.media)?;
        serde_json::to_writer(&mut temp, &record)?;
        ensure!(
            temp.as_file().metadata()?.len() <= MAX_BYTES,
            "Oversized continuous receipt"
        );
        stage.file.sync_all()?;
        temp.as_file().sync_all()?;
        let written = temp
            .persist_noclobber(marker(store, &stage.path))?
            .metadata()?;
        File::open(&store.media)?.sync_all()?;
        Ok(Self {
            stage,
            start,
            end,
            written,
        })
    }

    // Only the single SQLite writer or startup recovery can consume a receipt.
    // A crash during retirement leaves a committed, independently replayable row.
    fn transfer(&self, db: &Connection, store: &Store, create: bool) -> Result<bool> {
        if !self.stage.claim(db, store, self.start, self.end, create)? {
            return Ok(false);
        }
        self.retire(db, store)
    }

    // A conflicting receipt name can outlive publication. In this case
    // only remove the matching receipt. Never recreate a pending entry.
    fn retire_finished(&self, db: &Connection, store: &Store) -> Result<bool> {
        let tx = Transaction::new_unchecked(db, TransactionBehavior::Immediate)?;
        store.check_catalog(&tx)?;
        let stage = &self.stage;
        let path = target(store, &stage.path, &stage.camera).context("Nonlocal receipt path")?;
        if !matches!(super::journal(&tx)?, super::Journal::Present)
            || super::inspect(&path.with_extension("part"))?.is_some()
            || super::has_pending(&tx, &stage.path)?
            || events::recording_alias(&tx, &stage.path)?
            || crate::store::indexed(
                &tx,
                &stage.path,
                &stage.camera,
                self.start,
                self.end,
                stage.identity.bytes,
            )? != Some(true)
            || !stage.identity.verify(&path, &store.media.metadata()?)?
        {
            return Ok(false);
        }
        self.retire_locked(&tx, store)
    }

    fn retire(&self, db: &Connection, store: &Store) -> Result<bool> {
        // The claim must commit before unlink. A catalog edit can win
        // the gap after that commit, so pin the exact intent through removal.
        let tx = Transaction::new_unchecked(db, TransactionBehavior::Immediate)?;
        store.check_catalog(&tx)?;
        let stage = &self.stage;
        if !matches!(super::journal(&tx)?, super::Journal::Present)
            || super::pending_key(&tx, &stage.path)? != super::PathKey::Exact
            || !stage.intact(&tx, self.start, self.end)?
            || !super::recording_vacant(&tx, &stage.path)?
        {
            return Ok(false);
        }
        self.retire_locked(&tx, store)
    }

    fn retire_locked(&self, db: &Transaction<'_>, store: &Store) -> Result<bool> {
        let record = Record::new(&self.stage, self.start, self.end);
        let name = marker(store, &record.path);
        let identify = |path: &Path| -> Result<events::Identity> {
            let info = match fs::symlink_metadata(path) {
                Err(e) if e.kind() == io::ErrorKind::NotFound => {
                    return Ok(events::Identity::Missing)
                }
                other => other?,
            };
            let owned = info.ino() == self.written.ino()
                && info.dev() == self.written.dev()
                && Record::read(path, &info).is_ok_and(|current| current == record);
            Ok(if owned {
                events::Identity::Owned
            } else {
                events::Identity::Changed
            })
        };
        events::retire(&name, identify(&name)?, true, identify, || {
            store.check_catalog(db)
        })
    }

    pub(crate) fn publish(self, camera: &str, db: &Connection, store: &Store) -> Result<u64> {
        ensure!(
            self.stage.camera == camera,
            "Continuous receipt camera changed"
        );
        ensure!(
            self.transfer(db, store, true)?,
            "Continuous receipt or claim changed during publication"
        );
        self.stage.complete(db, store, self.start, self.end)
    }

    fn replay(path: &Path, store: &Store) -> Result<Replay> {
        let written = fs::symlink_metadata(path)?;
        let record = Record::read(path, &written)?;
        ensure!(
            written.dev() == store.media.metadata()?.dev()
                && marker(store, &record.path).file_name() == path.file_name(),
            "Nonlocal receipt"
        );
        let start = f64::from_bits(record.start);
        let end = f64::from_bits(record.end);
        ensure!(
            start >= 0. && end > start && end - start <= 3600.,
            "Invalid receipt span"
        );
        let target =
            target(store, &record.path, &record.camera).context("Nonlocal receipt path")?;
        let part = target.with_extension("part");
        let original = record
            .identity
            .unpack(&record.path, &record.camera, start, end, false)
            .context("Changed receipt")?;
        let staged = super::inspect(&part)?;
        let (name, info) = if let Some(info) = staged.as_ref() {
            (&part, info)
        } else {
            (&target, &fs::symlink_metadata(&target)?)
        };
        ensure!(
            seal::present(&original.modified) && original.matches(info, &store.media.metadata()?),
            "Changed receipt stage"
        );
        // Pin the recorded inode. Both paths verify its digest under
        // the writer transaction before authorizing receipt retirement.
        let file = File::options()
            .read(true)
            .custom_flags((OFlag::O_NOFOLLOW | OFlag::O_NONBLOCK).bits())
            .open(name)?;
        ensure!(
            seal::unchanged(info, &file.metadata()?),
            "Replaced receipt stage"
        );
        let receipt = Self {
            stage: Stage {
                file,
                path: record.path,
                camera: record.camera,
                identity: original,
            },
            start,
            end,
            written,
        };
        Ok(if staged.is_some() {
            Replay::Staged(receipt)
        } else {
            Replay::Finished(receipt)
        })
    }
}

pub(super) fn recover(db: &Connection, store: &Store) -> Result<()> {
    let mut held = replay_directory(db, store, &store.media, true)?;
    if let Some(private) = events::retiring_directory(&store.media)? {
        let path = PathBuf::from(format!("/proc/self/fd/{}", private.as_raw_fd()));
        held += replay_directory(db, store, &path, false)?;
    }
    if held != 0 {
        eprintln!("Holding {held} unconfirmed continuous close receipt(s). Files preserved.");
    }
    Ok(())
}

fn replay_directory(db: &Connection, store: &Store, root: &Path, create: bool) -> Result<usize> {
    // Finish enumerating before retiring entries from this directory.
    let mut names = Vec::new();
    for entry in root.read_dir()? {
        let entry = entry?;
        let name = entry.file_name();
        let Some(suffix) = name.to_str().and_then(|s| s.strip_prefix(PREFIX)) else {
            continue;
        };
        if suffix.len() != 64 || !suffix.bytes().all(|b| b.is_ascii_hexdigit()) {
            continue;
        }
        names.push(entry.path());
    }
    let mut held = 0;
    for path in names {
        store.check_catalog(db)?;
        let receipt = match Receipt::replay(&path, store) {
            Ok(receipt) => receipt,
            Err(error)
                if error.downcast_ref::<io::Error>().is_some_and(|e| {
                    e.kind() != io::ErrorKind::NotFound
                        && !matches!(
                            e.raw_os_error(),
                            Some(nix::libc::ELOOP | nix::libc::ENAMETOOLONG)
                        )
                }) =>
            {
                return Err(error.context("Cannot read a continuous receipt or staged clip"))
            }
            Err(_) => {
                held += 1;
                continue;
            }
        };
        // A verified receipt must reach a durable journal. A busy, full or
        // damaged catalog is an operational failure, not an identity conflict.
        let retired = match receipt {
            Replay::Staged(receipt) => receipt.transfer(db, store, create),
            Replay::Finished(receipt) => receipt.retire_finished(db, store),
        };
        if !retired.context("Cannot recover continuous close receipt")? {
            held += 1;
        }
    }
    Ok(held)
}

// A drain deadline ends the pipeline, not the writer's responsibility
// for timed closes. Retain the refused close and any later mux callbacks
// for this input. Retry one at a time, never walking the live store.
pub(crate) struct Deferred {
    closes: Arc<Handoffs>,
    waiting: Option<crate::Closed>,
    reply: Option<std::sync::mpsc::Receiver<crate::Finalized>>,
}

impl Deferred {
    pub(crate) fn new(closes: Arc<Handoffs>, waiting: Option<crate::Closed>) -> Self {
        Self {
            closes,
            waiting,
            reply: None,
        }
    }

    // Empty is definitive only once the old session has also been reaped.
    pub(crate) fn flush(&mut self, output: &crate::Output, camera: &str) -> Result<bool> {
        if let Some(reply) = &self.reply {
            match reply.try_recv() {
                Ok(_) => self.reply = None,
                Err(std::sync::mpsc::TryRecvError::Empty) => return Ok(false),
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    anyhow::bail!("Continuous finalization failed")
                }
            }
        }
        if self.waiting.is_none() {
            let mut pending = self
                .closes
                .0
                .lock()
                .map_err(|_| anyhow::anyhow!("Continuous handoff unavailable"))?;
            let Some(path) = pending.keys().next().cloned() else {
                return Ok(true);
            };
            self.waiting = Some(
                pending
                    .remove(&path)
                    .context("Missing continuous close")?
                    .result?,
            );
        }
        let closed = self.waiting.take().context("Missing deferred close")?;
        if closed.receipt.is_some() {
            match output.close(camera, closed)? {
                crate::Admission::Queued(reply) => self.reply = Some(reply),
                crate::Admission::Busy(closed) => self.waiting = Some(closed),
            }
        }
        Ok(false)
    }
}

// The muxer's own posting thread, never the poller, syncs the receipt before
// the close is visible on the bus. No mutex spans a filesystem operation.
#[derive(Default)]
pub(crate) struct Handoffs(Mutex<HashMap<PathBuf, Completed>>);

struct Completed {
    // Keep even a failed or untimed close's location unique until consumed.
    _pin: File,
    result: Result<crate::Closed>,
}

struct Part {
    file: File,
    path: PathBuf,
}

impl Part {
    fn reserve(path: PathBuf) -> Result<Self> {
        let file = File::options()
            .read(true)
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&path)?;
        Ok(Self { file, path })
    }

    fn seal(&self, store: &Store, camera: &str) -> Result<Stage> {
        Stage::from_file(store, camera, &self.path, self.file.try_clone()?)
    }
}

impl Handoffs {
    pub(crate) fn attach(
        pipe: &gst::Pipeline,
        writer: &gst::Element,
        camera: String,
        stamp: u128,
        session: Arc<Session>,
        input: Arc<InputActivity>,
        frame: Arc<AtomicU64>,
    ) -> Result<Arc<Self>> {
        let ready = Arc::new(Self::default());
        let output = ready.clone();
        // Have filesink open the reserved inode, never an existing file or
        // a link at the public stage name. Keep the pin until the bus closes it.
        const INVALID: &str = "/dev/null/missing-continuous-fragment";
        let parts = Arc::new(Mutex::new(HashMap::new()));
        let active = parts.clone();
        let lease = session.clone();
        let stem = format!("continuous-{}-{stamp}", super::file_id(&camera));
        writer.set_property("location", INVALID);
        writer.connect("format-location", false, move |args| {
            let reserve = || {
                let index = args.get(1)?.get::<u32>().ok()?;
                let part = Part::reserve(lease.store.media.join(format!("{stem}-{index:08}.part")))
                    .ok()?;
                let location = format!("/proc/self/fd/{}", part.file.as_raw_fd());
                active.lock().ok()?.insert(PathBuf::from(&location), part);
                Some(location)
            };
            Some(reserve().unwrap_or_else(|| INVALID.into()).to_value())
        });
        let writer = writer.downgrade();
        let timeline = Mutex::new((None, HashMap::new()));
        pipe.bus()
            .context("Missing continuous bus")?
            .set_sync_handler(move |_, message| {
                let pass = gst::BusSyncReply::Pass;
                if message.type_() != gst::MessageType::Element
                    || !writer
                        .upgrade()
                        .is_some_and(|w| message.src() == Some(w.upcast_ref::<gst::Object>()))
                {
                    return pass;
                }
                let Some(s) = message.structure() else {
                    return pass;
                };
                let opened = s.name() == "splitmuxsink-fragment-opened";
                if !opened && s.name() != "splitmuxsink-fragment-closed" {
                    return pass;
                }
                let Ok(name) = s.get::<String>("location") else {
                    return pass;
                };
                let path = PathBuf::from(name);
                let stamp = crate::running_time(s);
                let Ok(mut clock) = timeline.lock() else {
                    return pass;
                };
                if opened {
                    let fragment = Fragment::open(stamp, &mut clock.0, &input);
                    clock.1.insert(path, fragment);
                    return pass;
                }
                // splitmuxsink can repeat the same close at EOS. The poller still
                // validates the source, sink and time before accepting a duplicate.
                let Some(fragment) = clock.1.remove(&path) else {
                    return pass;
                };
                drop(clock);
                let Some(part) = parts
                    .lock()
                    .ok()
                    .and_then(|mut active| active.remove(&path))
                else {
                    return pass;
                };
                let closed = crate::Closed::from_stage(
                    &session.store,
                    &camera,
                    part.seal(&session.store, &camera),
                    fragment,
                    stamp,
                    frame.load(Ordering::Relaxed),
                );
                if let Ok(mut pending) = output.0.lock() {
                    pending.insert(
                        path,
                        Completed {
                            _pin: part.file,
                            result: closed,
                        },
                    );
                }
                pass
            });
        Ok(ready)
    }

    pub(crate) fn take(&self, path: &Path) -> Result<crate::Closed> {
        self.0
            .lock()
            .map_err(|_| anyhow::anyhow!("Continuous handoff unavailable"))?
            .remove(path)
            .context("Missing continuous close receipt")?
            .result
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reserving_a_continuous_stage_never_truncates_a_file_or_link() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("existing.part");
        let link = dir.path().join("linked.part");
        fs::write(&path, b"preserve")?;
        std::os::unix::fs::symlink(&path, &link)?;
        assert!(Part::reserve(path.clone()).is_err());
        assert!(Part::reserve(link.clone()).is_err());
        assert!(link.is_symlink());
        assert_eq!(fs::read(path)?, b"preserve");
        Ok(())
    }

    fn receipt(store: &Store, n: u32) -> Result<(PathBuf, Receipt)> {
        let part = store.media.join(format!("continuous-sample-1-{n:08}.part"));
        fs::write(&part, b"clip")?;
        let stage = Stage::open(store, "sample", &part)?;
        let start = 16777216.1234567 + f64::from(n);
        Ok((part, Receipt::persist(stage, store, start, start + 1.)?))
    }

    fn replace_bytes(path: &Path, bytes: &[u8]) -> Result<()> {
        let time = path.metadata()?.modified()?;
        fs::write(path, bytes)?;
        File::open(path)?.set_modified(time)?;
        Ok(())
    }

    #[test]
    fn retirement_requires_the_committed_claim_to_still_match() -> Result<()> {
        for change in [
            "DELETE FROM kestrel_continuous_pending",
            "UPDATE kestrel_continuous_pending SET end_time=end_time+1",
            "INSERT INTO recordings VALUES('other','continuous-sample-1-00000000.mp4',1,2,4)",
        ] {
            let (_dir, _cfg, store, db) = super::super::tests::setup()?;
            let (part, receipt) = receipt(&store, 0)?;
            let path = marker(&store, &receipt.stage.path);
            receipt
                .stage
                .journal(&db, &store, receipt.start, receipt.end)?;
            // Simulate a catalog edit between the durable commit and unlink.
            store.open_index()?.execute_batch(change)?;
            assert!(!receipt.retire(&db, &store)?, "{change}");
            assert!(path.exists());
            assert_eq!(fs::read(&part)?, b"clip");
            db.execute_batch("DELETE FROM recordings; DELETE FROM kestrel_continuous_pending")?;
            drop(db);
            let db = store.open_index()?;
            for _ in 0..2 {
                super::super::recover(&db, &store)?;
                assert!(!path.exists() && !part.exists());
                assert_eq!(fs::read(part.with_extension("mp4"))?, b"clip");
                assert_eq!(
                    db.query_one(
                        "SELECT camera,start_time,end_time FROM recordings",
                        [],
                        |r| Ok((
                            r.get::<_, String>(0)?,
                            r.get::<_, f64>(1)?,
                            r.get::<_, f64>(2)?
                        ))
                    )?,
                    ("sample".into(), receipt.start, receipt.end)
                );
            }
        }
        Ok(())
    }

    #[test]
    fn restored_mtime_cannot_transfer_a_changed_stage_to_a_new_or_existing_claim() -> Result<()> {
        for committed in [false, true] {
            let (_dir, _cfg, store, db) = super::super::tests::setup()?;
            db.execute_batch(super::super::SCHEMA)?;
            let (part, receipt) = receipt(&store, 0)?;
            if committed {
                receipt
                    .stage
                    .journal(&db, &store, receipt.start, receipt.end)?;
            }
            let path = marker(&store, &receipt.stage.path);
            replace_bytes(&part, b"edit")?;
            assert!(!receipt.transfer(&db, &store, true)?);
            assert!(path.exists());
            assert_eq!(
                db.query_one("SELECT count(*) FROM kestrel_continuous_pending", [], |r| r
                    .get::<_, usize>(0))?,
                usize::from(committed)
            );
            replace_bytes(&part, b"clip")?;
            super::super::recover(&db, &store)?;
            assert!(!path.exists());
            assert_eq!(fs::read(part.with_extension("mp4"))?, b"clip");
        }
        Ok(())
    }

    #[test]
    fn moved_stage_cannot_retire_a_receipt_or_commit_a_claim() -> Result<()> {
        let (_dir, _cfg, store, db) = super::super::tests::setup()?;
        db.execute_batch(super::super::SCHEMA)?;
        let (part, receipt) = receipt(&store, 0)?;
        let path = marker(&store, &receipt.stage.path);
        let original = part.with_extension("held");
        fs::rename(&part, &original)?;
        fs::write(&part, b"swap")?;
        assert!(!receipt.transfer(&db, &store, true)?);
        assert!(path.exists());
        assert_eq!(fs::read(&part)?, b"swap");
        assert_eq!(fs::read(&original)?, b"clip");
        assert_eq!(
            db.query_one("SELECT count(*) FROM kestrel_continuous_pending", [], |r| r
                .get::<_, usize>(0))?,
            0
        );
        fs::rename(&part, part.with_extension("other"))?;
        fs::rename(&original, &part)?;
        super::super::recover(&db, &store)?;
        assert_eq!(fs::read(part.with_extension("mp4"))?, b"clip");
        assert!(!path.exists());
        Ok(())
    }

    #[test]
    fn receipt_and_stage_read_failures_remain_recoverable() -> Result<()> {
        use std::os::unix::fs::PermissionsExt;
        if Uid::effective().is_root() {
            return Ok(()); // Permission mode cannot deny root.
        }
        let (_dir, _cfg, store, db) = super::super::tests::setup()?;
        let (part, pending) = receipt(&store, 0)?;
        let path = marker(&store, &pending.stage.path);
        drop(pending);
        for file in [&path, &part] {
            let original = file.metadata()?.permissions();
            fs::set_permissions(file, fs::Permissions::from_mode(0o200))?;
            let result = super::super::recover(&db, &store);
            fs::set_permissions(file, original)?;
            assert_eq!(
                result
                    .unwrap_err()
                    .downcast_ref::<io::Error>()
                    .unwrap()
                    .kind(),
                io::ErrorKind::PermissionDenied
            );
            assert!(path.exists() && part.exists());
        }
        super::super::recover(&db, &store)?;
        assert!(!path.exists() && !part.exists());
        assert_eq!(fs::read(part.with_extension("mp4"))?, b"clip");
        Ok(())
    }

    #[test]
    fn replay_surfaces_a_busy_catalog_without_losing_the_receipt() -> Result<()> {
        let (_dir, _cfg, store, db) = super::super::tests::setup()?;
        let (part, pending) = receipt(&store, 0)?;
        let path = marker(&store, &pending.stage.path);
        let blocker = store.open_index()?;
        blocker.execute_batch("BEGIN IMMEDIATE")?;
        db.busy_timeout(std::time::Duration::ZERO)?;
        assert!(super::super::recover(&db, &store).is_err());
        assert!(path.exists() && part.exists());
        blocker.execute_batch("ROLLBACK")?;
        super::super::recover(&db, &store)?;
        assert!(!path.exists() && part.with_extension("mp4").exists());
        Ok(())
    }

    #[test]
    fn replay_retires_a_blocked_receipt_only_for_the_exact_finished_recording() -> Result<()> {
        use std::os::unix::fs::DirBuilderExt;
        let (_dir, _cfg, store, db) = super::super::tests::setup()?;
        db.execute_batch(
            "DROP TABLE recordings;
             CREATE TABLE recordings(camera TEXT COLLATE NOCASE,path TEXT COLLATE NOCASE PRIMARY KEY,start_time,end_time,bytes);"
        )?;
        let private = store.media.join(".kestrel-expiring");
        fs::DirBuilder::new().mode(0o700).create(&private)?;
        let (part, pending) = receipt(&store, 0)?;
        pending
            .stage
            .journal(&db, &store, pending.start, pending.end)?;
        let path = marker(&store, &pending.stage.path);
        let held = private.join(path.file_name().unwrap());
        fs::rename(&path, &held)?;
        fs::write(&path, b"unrelated")?;
        super::super::recover(&db, &store)?;
        let final_name = part.with_extension("mp4");
        assert!(final_name.exists() && !part.exists() && held.exists());
        assert_eq!(fs::read(&path)?, b"unrelated");
        fs::remove_file(&path)?;
        db.execute_batch("CREATE TEMP TRIGGER forbid BEFORE INSERT ON kestrel_continuous_pending BEGIN SELECT RAISE(ABORT,'new claim'); END;
            UPDATE recordings SET camera='other';")?;
        super::super::recover(&db, &store)?;
        assert!(held.exists());
        db.execute_batch("UPDATE recordings SET camera='SAMPLE'")?;
        super::super::recover(&db, &store)?;
        assert!(held.exists());
        db.execute_batch("UPDATE recordings SET camera='sample'")?;
        replace_bytes(&final_name, b"edit")?;
        super::super::recover(&db, &store)?;
        assert!(held.exists());
        replace_bytes(&final_name, b"clip")?;
        db.execute(
            "INSERT INTO recordings VALUES('other',?1,1,2,4)",
            [final_name.file_name().unwrap().to_str().unwrap()],
        )?;
        super::super::recover(&db, &store)?;
        assert!(held.exists());
        db.execute_batch("DELETE FROM recordings WHERE camera='other'")?;
        super::super::recover(&db, &store)?;
        assert!(!held.exists());
        assert_eq!(fs::read(&final_name)?, b"clip");
        Ok(())
    }

    #[test]
    fn replay_retires_only_the_moved_receipt_bound_to_the_committed_claim() -> Result<()> {
        use std::os::unix::fs::DirBuilderExt;
        let (_dir, _cfg, store, db) = super::super::tests::setup()?;
        let private = store.media.join(".kestrel-expiring");
        fs::DirBuilder::new().mode(0o700).create(&private)?;
        let (part, pending) = receipt(&store, 0)?;
        pending
            .stage
            .journal(&db, &store, pending.start, pending.end)?;
        let moved = |r: &Receipt| -> Result<PathBuf> {
            let path = marker(&store, &r.stage.path);
            let held = private.join(path.file_name().unwrap());
            fs::rename(path, &held)?;
            Ok(held)
        };
        let held = moved(&pending)?;
        let (orphan, unknown) = receipt(&store, 1)?;
        let unclaimed = moved(&unknown)?;
        let (_, altered) = receipt(&store, 2)?;
        altered
            .stage
            .journal(&db, &store, altered.start, altered.end)?;
        let changed = moved(&altered)?;
        fs::write(&changed, b"changed")?;
        for _ in 0..2 {
            super::super::recover(&db, &store)?;
            assert!(part.with_extension("mp4").exists() && !held.exists());
            assert!(unclaimed.exists() && orphan.exists());
            assert_eq!(fs::read(&changed)?, b"changed");
        }
        Ok(())
    }

    #[test]
    fn replay_is_exact_before_and_after_sqlite_handoff_and_skips_untrusted_receipts() -> Result<()>
    {
        let (_dir, _cfg, store, db) = super::super::tests::setup()?;
        let (part, pending) = receipt(&store, 0)?;
        let start = pending.start;
        let record = marker(&store, &pending.stage.path);
        drop(pending);
        let (journaled, second) = receipt(&store, 1)?;
        second
            .stage
            .journal(&db, &store, second.start, second.end)?;
        let other = marker(&store, &second.stage.path);
        drop(second);
        let (altered, third) = receipt(&store, 2)?;
        let mtime = altered.metadata()?.modified()?;
        fs::write(&altered, b"edit")?;
        File::open(&altered)?.set_modified(mtime)?;
        let third_path = marker(&store, &third.stage.path);
        drop(third);
        let (retimed, fourth) = receipt(&store, 3)?;
        let fourth_path = marker(&store, &fourth.stage.path);
        let mut bad = Record::new(&fourth.stage, fourth.start, fourth.end);
        bad.start = 1f64.to_bits();
        bad.end = 2f64.to_bits();
        fs::write(&fourth_path, serde_json::to_vec(&bad)?)?;
        drop(fourth);
        let (aliased, fifth) = receipt(&store, 4)?;
        let fifth_path = marker(&store, &fifth.stage.path);
        let unrelated = store.root.join("other");
        fs::rename(&fifth_path, &unrelated)?;
        std::os::unix::fs::symlink(&unrelated, &fifth_path)?;
        drop(fifth);
        drop(db);
        let db = store.open_index()?;
        for _ in 0..2 {
            super::super::recover(&db, &store)?;
            let rows = db
                .prepare("SELECT camera,start_time,end_time FROM recordings ORDER BY start_time")?
                .query_map([], |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, f64>(1)?,
                        r.get::<_, f64>(2)?,
                    ))
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            assert_eq!(
                rows,
                [
                    ("sample".into(), start, start + 1.),
                    ("sample".into(), start + 1., start + 2.)
                ]
            );
            assert_eq!(
                db.query_one("SELECT COUNT(*) FROM kestrel_continuous_pending", [], |r| r
                    .get::<_, usize>(0))?,
                0
            );
            assert!(!record.exists() && !other.exists());
            for file in [&part, &journaled] {
                assert!(!file.exists());
                assert_eq!(fs::read(file.with_extension("mp4"))?, b"clip");
            }
            assert_eq!(fs::read(&altered)?, b"edit");
            assert_eq!(fs::read(&retimed)?, b"clip");
            assert_eq!(fs::read(&aliased)?, b"clip");
            assert!(
                third_path.exists()
                    && fourth_path.exists()
                    && fifth_path.is_symlink()
                    && unrelated.exists()
            );
        }
        Ok(())
    }
}
