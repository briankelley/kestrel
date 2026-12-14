//! Persist completed continuous clips before the shared poller can defer them.
//! Files are private receipts for a specific sealed stage and timeline, never
//! an instruction to index an arbitrary file discovered in the media directory.
use super::{events, seal, target, Identity, Stage, Store};
use crate::{Fragment, InputActivity, Session};
use anyhow::{ensure, Context, Result};
use gst::prelude::*;
use nix::{fcntl::OFlag, unistd::Uid};
use rusqlite::Connection;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::HashMap,
    fs::{self, File, Metadata},
    io::{self, Read},
    os::unix::fs::{MetadataExt, OpenOptionsExt},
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
    fn transfer(&self, db: &Connection, store: &Store) -> Result<()> {
        self.stage.journal(db, store, self.start, self.end)?;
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
        ensure!(
            events::retire(&name, identify(&name)?, true, identify, || store
                .check_catalog(db))?,
            "Continuous receipt replaced during publication"
        );
        Ok(())
    }

    pub(crate) fn publish(self, camera: &str, db: &Connection, store: &Store) -> Result<u64> {
        ensure!(
            self.stage.camera == camera,
            "Continuous receipt camera changed"
        );
        self.transfer(db, store)?;
        self.stage.complete(db, store, self.start, self.end)
    }

    fn replay(path: &Path, store: &Store) -> Result<Self> {
        let written = fs::symlink_metadata(path)?;
        let record = Record::read(path, &written)?;
        ensure!(
            written.dev() == store.media.metadata()?.dev() && marker(store, &record.path) == path,
            "Nonlocal receipt"
        );
        let start = f64::from_bits(record.start);
        let end = f64::from_bits(record.end);
        ensure!(
            start >= 0. && end > start && end - start <= 3600.,
            "Invalid receipt span"
        );
        let part = target(store, &record.path, &record.camera)
            .context("Nonlocal receipt path")?
            .with_extension("part");
        let original = record
            .identity
            .unpack(&record.path, &record.camera, start, end, false)
            .context("Changed receipt")?;
        ensure!(
            seal::present(&original.modified)
                && original.matches(&fs::symlink_metadata(&part)?, &store.media.metadata()?),
            "Changed receipt stage"
        );
        let stage = Stage::open(store, &record.camera, &part)?;
        ensure!(original == stage.identity, "Changed receipt contents");
        Ok(Self {
            stage,
            start,
            end,
            written,
        })
    }
}

pub(super) fn recover(db: &Connection, store: &Store) -> Result<()> {
    // Finish enumerating before retiring entries from this directory.
    let mut names = Vec::new();
    for entry in store.media.read_dir()? {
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
        if Receipt::replay(&path, store)
            .and_then(|receipt| receipt.transfer(db, store))
            .is_err()
        {
            held += 1;
        }
    }
    if held != 0 {
        eprintln!("Holding {held} unconfirmed continuous close receipt(s). Files preserved.");
    }
    Ok(())
}

// The muxer's own posting thread, never the poller, syncs the receipt before
// the close is visible on the bus. No mutex spans a filesystem operation.
#[derive(Default)]
pub(crate) struct Handoffs(Mutex<HashMap<PathBuf, Result<crate::Closed>>>);

impl Handoffs {
    pub(crate) fn attach(
        pipe: &gst::Pipeline,
        writer: &gst::Element,
        camera: String,
        session: Arc<Session>,
        input: Arc<InputActivity>,
        frame: Arc<AtomicU64>,
    ) -> Result<Arc<Self>> {
        let ready = Arc::new(Self::default());
        let output = ready.clone();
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
                let closed = crate::Closed::prepare(
                    &session.store,
                    &camera,
                    &path,
                    fragment,
                    stamp,
                    frame.load(Ordering::Relaxed),
                );
                if let Ok(mut pending) = output.0.lock() {
                    pending.insert(path, closed);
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
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn receipt(store: &Store, n: u32) -> Result<(PathBuf, Receipt)> {
        let part = store.media.join(format!("continuous-sample-1-{n:08}.part"));
        fs::write(&part, b"clip")?;
        let stage = Stage::open(store, "sample", &part)?;
        let start = 16777216.1234567 + f64::from(n);
        Ok((part, Receipt::persist(stage, store, start, start + 1.)?))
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
