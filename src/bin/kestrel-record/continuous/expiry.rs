//! Only files published with a sealed identity in this table can expire.
//! Older recording rows alone never grant authority to delete a file.
use super::{events, seal, target, Connection, Identity, Store, Transaction, TransactionBehavior};
use anyhow::{ensure, Context, Result};
use rusqlite::OptionalExtension;
use std::{cell::Cell, os::unix::fs::MetadataExt, path::Path};

const TABLE: &str = "CREATE TABLE kestrel_continuous_clips(
    path TEXT NOT NULL PRIMARY KEY, camera TEXT NOT NULL, start_time REAL NOT NULL,
    end_time REAL NOT NULL, bytes INTEGER NOT NULL, inode INTEGER NOT NULL,
    modified TEXT NOT NULL, directory_inode INTEGER NOT NULL,
    state INTEGER NOT NULL CHECK(state IN (1,2,3)))";

// Strip the continuous filename alphabet, stopping at the last slash.
// Index both parent path and inode. A directory can move without changing
// its inode or be rebuilt under the same absolute name.
// This is a scan optimization only. target() still validates the full path.
const PARENT: &str =
    "rtrim(path,'._-~0123456789abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ')";

fn existing(db: &Connection) -> Result<bool> {
    let table = db
        .query_row(
            "SELECT sql FROM main.sqlite_schema WHERE name='kestrel_continuous_clips'
         COLLATE NOCASE AND type IN ('table','view')",
            [],
            |r| r.get::<_, String>(0),
        )
        .optional()?;
    let Some(definition) = table else {
        return Ok(false);
    };
    ensure!(
        definition == TABLE,
        "Unexpected continuous retention journal. Preserving recordings."
    );
    Ok(true)
}

pub(crate) fn init(db: &Connection) -> Result<()> {
    if !existing(db)? {
        db.execute_batch(TABLE)?;
    }
    db.execute_batch(&format!(
        "CREATE INDEX IF NOT EXISTS kestrel_continuous_store_expiry
        ON kestrel_continuous_clips(camera,state,directory_inode,{PARENT},end_time);
         CREATE INDEX IF NOT EXISTS kestrel_continuous_retiring
        ON kestrel_continuous_clips(state) WHERE state=2;"
    ))?;
    Ok(())
}

// Include the verified identity in the transaction that publishes the index
// row, even when automatic deletion is currently disabled.
pub(super) fn register(
    tx: &Transaction<'_>,
    path: &str,
    camera: &str,
    start: f64,
    end: f64,
    identity: &Identity,
) -> Result<()> {
    init(tx)?;
    let values = (
        path,
        camera,
        start,
        end,
        identity.bytes,
        identity.inode,
        &identity.modified,
        identity.directory,
    );
    let inserted = tx.execute(
        "INSERT INTO main.kestrel_continuous_clips
        (path,camera,start_time,end_time,bytes,inode,modified,directory_inode,state)
        VALUES(?1,?2,?3,?4,?5,?6,?7,?8,1)",
        values,
    )?;
    ensure!(
        inserted == 1 && matches(tx, path, camera, start, end, identity, 1)?,
        "Continuous retention journal changed during publication"
    );
    Ok(())
}

// Find conflicts under the catalog's own path collation, including a
// binary key with the same bytes. Neither duplicate rows nor SQLite's
// numeric affinity may turn a different owner into authority to unlink.
pub(super) fn matches(
    tx: &Transaction<'_>,
    path: &str,
    camera: &str,
    start: f64,
    end: f64,
    identity: &Identity,
    state: u8,
) -> rusqlite::Result<bool> {
    tx.query_row(
        "SELECT (SELECT COUNT(*)=1 AND COUNT(*) FILTER (
                WHERE typeof(path)='text' AND path COLLATE BINARY=?1
                  AND typeof(camera)='text' AND camera COLLATE BINARY=?2
                  AND typeof(start_time) IN ('integer','real') AND start_time=?3
                  AND typeof(end_time) IN ('integer','real') AND end_time=?4
                  AND typeof(bytes)='integer' AND bytes=?5)=1
            FROM main.recordings WHERE path IN (?1,?10,CAST(?1 AS BLOB)))
        AND (SELECT COUNT(*)=1 AND COUNT(*) FILTER (
                WHERE path=?1 AND camera=?2 AND start_time=?3 AND end_time=?4 AND bytes=?5
                  AND inode=?6 AND modified=?7 AND directory_inode=?8 AND state=?9)=1
            FROM main.kestrel_continuous_clips WHERE path IN (?1,?10,CAST(?1 AS BLOB)))",
        (
            path,
            camera,
            start,
            end,
            identity.bytes,
            identity.inode,
            &identity.modified,
            identity.directory,
            state,
            path.as_bytes(),
        ),
        |row| row.get(0),
    )
}

#[derive(Debug)]
struct Stopped;

impl std::fmt::Display for Stopped {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Continuous expiry deferred for shutdown")
    }
}

struct Claim {
    path: String,
    camera: String,
    start: f64,
    end: f64,
    identity: Identity,
}

impl Claim {
    fn read(row: &rusqlite::Row<'_>) -> rusqlite::Result<Option<Self>> {
        use rusqlite::Error;
        // This non-STRICT journal may contain malformed values. Hold only
        // row-local conversion failures. Never swallow SQLite or I/O errors.
        match Self::decode(row) {
            Ok(claim) => Ok(Some(claim)),
            Err(
                Error::InvalidColumnType(..)
                | Error::IntegralValueOutOfRange(..)
                | Error::Utf8Error(..)
                | Error::FromSqlConversionFailure(..),
            ) => Ok(None),
            Err(error) => Err(error),
        }
    }

    fn decode(row: &rusqlite::Row<'_>) -> rusqlite::Result<Self> {
        Ok(Self {
            path: row.get(0)?,
            camera: row.get(1)?,
            start: row.get(2)?,
            end: row.get(3)?,
            identity: Identity {
                bytes: row.get(4)?,
                inode: row.get(5)?,
                modified: row.get(6)?,
                directory: row.get(7)?,
            },
        })
    }

    fn eligible(&self, store: &Store) -> Result<bool> {
        Ok(self.start.is_finite()
            && self.start >= 0.
            && self.end.is_finite()
            && self.end > self.start
            && self.end - self.start <= 3600.
            && self.identity.bytes > 0
            && seal::present(&self.identity.modified)
            && self.identity.directory == store.media.metadata()?.ino()
            && target(store, &self.path, &self.camera).is_some())
    }

    // Recheck the complete ownership record under the writer lock. Neither
    // a stale scan, a newly protected clip nor an SQL trigger may grant
    // deletion of a different file.
    fn intact(&self, tx: &Transaction<'_>, state: u8) -> Result<bool> {
        Ok(self.matches(tx, state)? && !events::protected(tx, &self.path)?)
    }

    fn matches(&self, tx: &Transaction<'_>, state: u8) -> Result<bool> {
        // A replacement view could manufacture a match and fail on DELETE
        // only after unlink. Verify both tables under this writer lock.
        ensure!(
            existing(tx)? && events::has_table(tx, "recordings")?,
            "Missing continuous retention tables"
        );
        Ok(matches(
            tx,
            &self.path,
            &self.camera,
            self.start,
            self.end,
            &self.identity,
            state,
        )? && !events::competing_path(tx, "recordings", &self.path)?
            && !events::competing_path(tx, "kestrel_continuous_clips", &self.path)?)
    }

    fn claim(&self, db: &Connection, store: &Store) -> Result<bool> {
        let tx = Transaction::new_unchecked(db, TransactionBehavior::Immediate)?;
        store.check_catalog(&tx)?;
        if !self.intact(&tx, 1)? {
            return Ok(false);
        }
        let changed = tx.execute(
            "UPDATE main.kestrel_continuous_clips SET state=2 WHERE path=?1 AND state=1",
            [&self.path],
        )?;
        ensure!(
            changed == 1 && self.intact(&tx, 2)?,
            "Continuous expiry claim changed"
        );
        tx.commit()?;
        Ok(true)
    }

    // None means a shutdown interrupted the durable claim. Never turn
    // cancellation into a failed checksum or a disputed recording.
    fn finish(
        &self,
        db: &Connection,
        store: &Store,
        phase: Phase,
        stopped: impl Fn() -> bool,
    ) -> Result<Option<bool>> {
        let result = self.finish_with(
            db,
            store,
            phase,
            &stopped,
            |p| std::fs::symlink_metadata(p),
            |path, info, stamp| seal::verify_while(path, info, stamp, || !stopped()),
        );
        match result {
            Err(error) if error.is::<Stopped>() => Ok(None),
            other => other.map(Some),
        }
    }

    fn finish_with(
        &self,
        db: &Connection,
        store: &Store,
        phase: Phase,
        stopped: impl Fn() -> bool,
        metadata: impl Fn(&Path) -> std::io::Result<std::fs::Metadata>,
        checksum: impl Fn(&Path, &std::fs::Metadata, &str) -> Result<bool>,
    ) -> Result<bool> {
        use events::Identity::{Changed, Missing, Owned};
        let tx = Transaction::new_unchecked(db, TransactionBehavior::Immediate)?;
        let running = || (!stopped()).then_some(()).context(Stopped);
        // retire checks this callback again immediately before unlink.
        let verify = || {
            store.check_catalog(&tx)?;
            running()
        };
        verify()?;
        let Some(file) = target(store, &self.path, &self.camera) else {
            return Ok(false);
        };
        if !self.matches(&tx, 2)? || !self.eligible(store)? {
            return Ok(false);
        }
        if phase == Phase::Reclaim && !events::unheld(&tx, &self.path)? {
            return Ok(false);
        }
        let protected = events::protected(&tx, &self.path)?;
        let inspect = |p: &Path| events::clip_info(metadata(p), store, &tx);
        // A crash after restoring the public name may have interrupted
        // either directory sync. Recheck it at startup, not on every
        // periodic retry while the recording remains protected.
        if protected
            && (!events::active_hold(&tx, &self.path)?
                || (phase != Phase::Startup
                    && !matches!(inspect(&file)?, events::ClipInfo::Missing)))
        {
            return Ok(false);
        }
        let parent = store.media.metadata()?;
        let inaccessible = Cell::new(false);
        let identify = |p: &Path| {
            let info = match inspect(p)? {
                events::ClipInfo::Present(info) => info,
                events::ClipInfo::Missing => return Ok(Missing),
                events::ClipInfo::Unreadable => {
                    inaccessible.set(true);
                    return Ok(Changed);
                }
            };
            if !self.identity.matches(&info, &parent) {
                return Ok(Changed);
            }
            let result = checksum(p, &info, &self.identity.modified);
            running()?;
            match result {
                Ok(true) => Ok(Owned),
                Ok(false) => Ok(Changed),
                Err(error) if events::unreadable_clip(&error, store, &tx)? => {
                    // Let retire restore a file it just moved, but leave the
                    // intent replayable. Never mask directory or sync errors.
                    inaccessible.set(true);
                    Ok(Changed)
                }
                Err(error) => Err(error),
            }
        };
        if protected {
            // Continuous playback uses the existing recording row. Keep
            // the interrupted claim available for retry after release.
            events::restore_held(&file, identify, verify, std::fs::File::sync_all)?;
            return Ok(false);
        }
        if !events::retire(&file, identify(&file)?, true, identify, verify)? {
            running()?;
            if inaccessible.get() {
                return Ok(false);
            }
            // Preserve both the disputed file and its ownership record.
            let changed = tx.execute(
                "UPDATE main.kestrel_continuous_clips SET state=3 WHERE path=?1 AND state=2",
                [&self.path],
            )?;
            ensure!(
                changed == 1 && self.intact(&tx, 3)?,
                "Continuous dispute changed"
            );
            tx.commit()?;
            eprintln!("Continuous recording changed during expiry. Preserving it for inspection.");
            return Ok(false);
        }
        verify()?;
        let removed = tx.execute("DELETE FROM main.recordings WHERE path=?1 AND camera=?2 AND start_time=?3 AND end_time=?4 AND bytes=?5",
            (&self.path,&self.camera,self.start,self.end,self.identity.bytes))?;
        let cleared = tx.execute(
            "DELETE FROM main.kestrel_continuous_clips WHERE path=?1 AND state=2",
            [&self.path],
        )?;
        let gone: bool = tx.query_row(
            "SELECT NOT EXISTS(SELECT 1 FROM main.recordings WHERE path IN (?1,?2,CAST(?1 AS BLOB)))
            AND NOT EXISTS(SELECT 1 FROM main.kestrel_continuous_clips WHERE path IN (?1,?2,CAST(?1 AS BLOB)))",
            (&self.path, self.path.as_bytes()),
            |r| r.get(0),
        )?;
        ensure!(
            removed == 1 && cleared == 1 && gone,
            "Continuous expiry suppression"
        );
        tx.commit()?;
        Ok(true)
    }
}

const COLUMNS: &str =
    "c.path,c.camera,c.start_time,c.end_time,c.bytes,c.inode,c.modified,c.directory_inode";

const PAGE: usize = 32;

#[derive(Copy, Clone, Default, PartialEq, Eq)]
enum Phase {
    #[default]
    Runtime,
    Startup,
    Reclaim,
}

// Interrupted operations have already passed their own policy check. Retry
// them independently of later camera deletions or policy changes. The partial
// index seeks only claims, including when the file has already been moved.
#[derive(Default)]
pub(crate) struct Sweep {
    pending: Option<i64>,
    phase: Phase,
    cameras: std::collections::HashMap<String, (f64, i64)>,
}

impl Sweep {
    pub fn reclaim(db: &Connection, store: &Store) -> Result<()> {
        // No schema or index builds while pin repair is out of space.
        let schema = db
            .query_row(
                "SELECT sql FROM main.sqlite_schema WHERE type='table'
             AND name='kestrel_continuous_clips' COLLATE NOCASE",
                [],
                |r| r.get::<_, String>(0),
            )
            .optional()?;
        if schema.as_deref() != Some(TABLE) {
            return Ok(());
        }
        let mut sweep = Self {
            phase: Phase::Reclaim,
            ..Self::default()
        };
        loop {
            sweep.retry(db, store, |_| false)?;
            if sweep.pending.is_none() {
                return Ok(());
            }
        }
    }

    pub fn revisit_holds(&mut self) {
        // An explicit release can make a previously scanned row eligible.
        // Leave interrupted work moving forward independently.
        self.cameras.clear();
    }

    pub fn retrying(&self) -> bool {
        self.pending.is_some()
    }

    pub fn scanning(&self, camera: Option<&str>) -> bool {
        match camera {
            Some(id) => self.cameras.contains_key(id),
            None => !self.cameras.is_empty(),
        }
    }

    pub fn unfinished(&self, db: &Connection) -> Result<bool> {
        Ok(!self.cameras.is_empty()
            || self.pending.is_some()
            || (db.table_exists(Some("main"), "kestrel_continuous_clips")?
                && db.query_row(
                    "SELECT EXISTS(SELECT 1 FROM main.kestrel_continuous_clips WHERE state=2)",
                    [],
                    |r| r.get::<_, bool>(0),
                )?))
    }

    pub fn retry(
        &mut self,
        db: &Connection,
        store: &Store,
        stopped: impl Fn(usize) -> bool,
    ) -> Result<events::Batch> {
        let mut batch = events::Batch::default();
        if !db.table_exists(Some("main"), "kestrel_continuous_clips")? {
            return Ok(batch);
        }
        let claims = db
            .prepare_cached(&format!(
                "SELECT {COLUMNS},c.rowid FROM main.kestrel_continuous_clips c
             WHERE state=2 AND rowid>=?1 ORDER BY rowid LIMIT ?2"
            ))?
            .query_map((self.pending.unwrap_or(i64::MIN), PAGE), |r| {
                Ok((r.get::<_, i64>(8)?, Claim::read(r)?))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        self.pending = None;
        for (index, (rowid, claim)) in claims.into_iter().enumerate() {
            if stopped(batch.processed) {
                self.pending = Some(rowid);
                break;
            }
            if index + 1 == PAGE {
                self.pending = rowid.checked_add(1);
            }
            if let Some(claim) = claim {
                // Pass zero inside a claim. Queue pressure yields between
                // clips, while shutdown can interrupt a checksum block.
                let Some(removed) = claim.finish(db, store, self.phase, || stopped(0))? else {
                    self.pending = Some(rowid);
                    break;
                };
                if removed {
                    batch.processed += 1;
                    batch.removed_bytes = batch
                        .removed_bytes
                        .checked_add(claim.identity.bytes)
                        .context("Invalid expiry total")?;
                }
            }
        }
        Ok(batch)
    }

    pub fn expire(
        &mut self,
        db: &Connection,
        store: &Store,
        camera: &str,
        cutoff: f64,
        stopped: impl Fn(usize) -> bool,
    ) -> Result<events::Batch> {
        let parent = store.root.join("");
        let parent = parent.to_str().context("Invalid continuous path")?;
        let inode = store.media.metadata()?.ino();
        let (end, id) = self.cameras.remove(camera).unwrap_or_default();
        let mut claims = Vec::new();
        let mut visited = 0;
        // Two seeks handle arbitrarily many ties without re-reading a prefix
        // at the same timestamp. Count raw rows *before* decoding, joining
        // recordings or inspecting pins. Claim::claim still verifies both
        // tables under an immediate transaction before touching any file.
        for seek in ["c.end_time=?5 AND c.rowid>?6", "c.end_time>?5"] {
            let mut q = db.prepare_cached(&format!(
                "SELECT {COLUMNS},c.rowid FROM main.kestrel_continuous_clips c
                  INDEXED BY kestrel_continuous_store_expiry
                  WHERE c.camera=?1 AND c.state=1 AND c.end_time<?2
                  AND c.directory_inode=?3 AND {PARENT}=?4 AND {seek}
                  ORDER BY c.end_time,c.rowid LIMIT ?7"
            ))?;
            let mut rows = q.query((camera, cutoff, inode, parent, end, id, PAGE - visited))?;
            while let Some(row) = rows.next()? {
                visited += 1;
                if visited == PAGE {
                    self.cameras
                        .insert(camera.to_owned(), (row.get(3)?, row.get(8)?));
                }
                if let Some(claim) = Claim::read(row)? {
                    if claim.eligible(store)? {
                        claims.push((row.get::<_, i64>(8)?, claim));
                    }
                }
            }
            if visited == PAGE {
                break;
            }
        }
        let mut batch = events::Batch::default();
        let mut cursor = (end, id);
        for (rowid, claim) in claims {
            if stopped(batch.processed) {
                // The query may already have visited the end of this page.
                // Resume after the last claim actually attempted.
                self.cameras.insert(camera.to_owned(), cursor);
                break;
            }
            cursor = (claim.end, rowid);
            if claim.claim(db, store)? {
                let Some(removed) = claim.finish(db, store, Phase::Runtime, || stopped(0))? else {
                    self.cameras.insert(camera.to_owned(), cursor);
                    break;
                };
                batch.processed += 1;
                if removed {
                    batch.removed_bytes = batch
                        .removed_bytes
                        .checked_add(claim.identity.bytes)
                        .context("Invalid expiry total")?;
                }
            }
        }
        Ok(batch)
    }
}

pub(crate) fn recover_expiry(
    db: &Connection,
    store: &Store,
    stopped: impl Fn() -> bool,
    mut service: impl FnMut() -> Result<()>,
) -> Result<()> {
    // Replay needs only a recognized journal. Creating even a missing
    // index here could consume the last page before motion claims run.
    if !existing(db)? {
        return Ok(());
    }
    let mut sweep = Sweep {
        phase: Phase::Startup,
        ..Sweep::default()
    };
    loop {
        if stopped() {
            return Ok(());
        }
        service()?;
        sweep.retry(db, store, |_| stopped())?;
        if sweep.pending.is_none() {
            break;
        }
    }
    if sweep.unfinished(db)? {
        eprintln!("Holding continuous expiry claims for inspection.");
    }
    Ok(())
}

#[cfg(test)]
pub(crate) fn expire(
    db: &Connection,
    store: &Store,
    camera: &str,
    cutoff: f64,
) -> Result<events::Batch> {
    Sweep::default().expire(db, store, camera, cutoff, |_| false)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{fs, io};

    #[test]
    fn startup_retries_interrupted_sync_of_public_protected_continuous_clip() -> Result<()> {
        use std::os::unix::fs::DirBuilderExt;

        let (_temp, cfg, store, db) = super::super::tests::setup()?;
        events::prepare(&db, &cfg, &store, 100)?;
        let stage = store.media.join("continuous-gate-1-00000000.part");
        fs::write(&stage, b"video")?;
        super::super::Stage::open(&store, "gate", &stage)?.publish(&db, &store, 1., 2.)?;
        let file = stage.with_extension("mp4");
        let private = store.media.join(".kestrel-expiring");
        fs::DirBuilder::new().mode(0o700).create(&private)?;
        let held = private.join(file.file_name().unwrap());
        let claim = db.query_one(
            &format!("SELECT {COLUMNS} FROM kestrel_continuous_clips c"),
            [],
            Claim::decode,
        )?;
        assert!(claim.claim(&db, &store)?);
        db.execute_batch(
            "INSERT INTO kestrel_bookmarks VALUES(1,'gate','Hold',1,2,1);
            INSERT INTO kestrel_protected SELECT path,1 FROM kestrel_continuous_clips;",
        )?;

        for fail_at in [0, 1] {
            fs::rename(&file, &held)?;
            let mut syncs = 0;
            let failed = events::restore_held(
                &file,
                |p| {
                    Ok(if p.exists() {
                        events::Identity::Owned
                    } else {
                        events::Identity::Missing
                    })
                },
                || Ok(()),
                |dir| {
                    syncs += 1;
                    if syncs == fail_at + 1 {
                        Err(io::Error::other("interrupted directory sync"))
                    } else {
                        dir.sync_all()
                    }
                },
            );
            assert!(failed.is_err());
            assert_eq!(syncs, fail_at + 1);
            assert!(file.exists() && !held.exists());

            // A second public identity check happens only after both syncs.
            let checks = Cell::new(0);
            assert!(!claim.finish_with(
                &db,
                &store,
                Phase::Startup,
                || false,
                |p| fs::symlink_metadata(p),
                |p, info, stamp| {
                    checks.set(checks.get() + 1);
                    seal::verify(p, info, stamp)
                },
            )?);
            assert_eq!(checks.get(), 2);
            assert!(!claim.finish_with(
                &db,
                &store,
                Phase::Runtime,
                || false,
                |p| fs::symlink_metadata(p),
                |_, _, _| panic!("periodic retry rehashed a restored clip"),
            )?);
            assert_eq!(fs::read(&file)?, b"video");
            let tx = db.unchecked_transaction()?;
            assert!(claim.matches(&tx, 2)?);
            assert!(events::active_hold(&tx, &claim.path)?);
        }
        fs::rename(&file, &held)?;
        fs::write(&file, b"replacement")?;
        recover_expiry(&db, &store, || false, || Ok(()))?;
        assert_eq!(fs::read(&file)?, b"replacement");
        assert_eq!(fs::read(&held)?, b"video");
        Ok(())
    }

    #[test]
    fn stopping_inside_a_continuous_hash_preserves_the_claim_for_retry() -> Result<()> {
        for retry in [false, true] {
            for moved in [false, true] {
                let (_temp, cfg, store, db) = super::super::tests::setup()?;
                events::prepare(&db, &cfg, &store, 100)?;
                let stage = store.media.join("continuous-gate-1-00000000.part");
                let bytes = vec![0x42; 5 * 65536];
                fs::write(&stage, &bytes)?;
                super::super::Stage::open(&store, "gate", &stage)?.publish(&db, &store, 1., 2.)?;
                let file = stage.with_extension("mp4");
                let held = store
                    .media
                    .join(".kestrel-expiring")
                    .join(file.file_name().unwrap());
                let mut sweep = Sweep::default();
                let checks = Cell::new(0);
                let stopped = |processed| {
                    assert_eq!(processed, 0);
                    // Stop on the second checksum block, first in public,
                    // then after the move into the private directory.
                    if !db.is_autocommit() && held.exists() == moved {
                        checks.set(checks.get() + 1);
                    }
                    checks.get() >= if moved { 2 } else { 3 }
                };
                let batch = if retry {
                    let claim = db.query_one(
                        &format!("SELECT {COLUMNS} FROM kestrel_continuous_clips c"),
                        [],
                        Claim::decode,
                    )?;
                    assert!(claim.claim(&db, &store)?);
                    sweep.retry(&db, &store, stopped)?
                } else {
                    sweep.expire(&db, &store, "gate", 10., stopped)?
                };
                assert_eq!((batch.processed, batch.removed_bytes), (0, 0));
                assert_eq!((file.exists(), held.exists()), (!moved, moved));
                assert_eq!(fs::read(if moved { &held } else { &file })?, bytes);
                assert_eq!(
                    db.query_one(
                        "SELECT state FROM kestrel_continuous_clips JOIN recordings USING(path)",
                        [],
                        |row| row.get::<_, u8>(0)
                    )?,
                    2
                );
                let resumed = sweep.retry(&db, &store, |_| false)?;
                assert_eq!(
                    (resumed.processed, resumed.removed_bytes),
                    (1, bytes.len() as u64)
                );
                assert!(!file.exists() && !held.exists());
                assert!(!db.prepare("SELECT 1 FROM recordings")?.exists([])?);
                assert!(!db
                    .prepare("SELECT 1 FROM kestrel_continuous_clips")?
                    .exists([])?);
            }
        }
        Ok(())
    }

    #[test]
    fn isolated_clip_read_failure_keeps_its_claim_and_detects_mount_loss() -> Result<()> {
        let (temp, cfg, store, db) = super::super::tests::setup()?;
        events::prepare(&db, &cfg, &store, 100)?;
        let publish = |index| -> Result<_> {
            let stage = store
                .media
                .join(format!("continuous-gate-1-{index:08}.part"));
            fs::write(&stage, b"video")?;
            super::super::Stage::open(&store, "gate", &stage)?.publish(&db, &store, 1., 2.)?;
            Ok(stage.with_extension("mp4"))
        };
        let original = publish(0)?;
        let claim = db.query_one(
            &format!("SELECT {COLUMNS} FROM kestrel_continuous_clips c"),
            [],
            Claim::decode,
        )?;
        assert!(claim.claim(&db, &store)?);
        let failed =
            || -> Result<bool> { Err(io::Error::from_raw_os_error(nix::libc::EIO).into()) };
        for fail_at in [0, 1] {
            let calls = Cell::new(0);
            let removed = claim.finish_with(
                &db,
                &store,
                Phase::Runtime,
                || false,
                |p| fs::symlink_metadata(p),
                |path, info, stamp| {
                    let step = calls.replace(calls.get() + 1);
                    if step == fail_at {
                        failed()
                    } else {
                        seal::verify(path, info, stamp)
                    }
                },
            )?;
            assert!(!removed);
            assert_eq!(fs::read(&original)?, b"video");
            assert_eq!(
                db.query_one("SELECT state FROM kestrel_continuous_clips", [], |r| r
                    .get::<_, u8>(0))?,
                2
            );
        }
        for fail_at in 0..=2 {
            let calls = Cell::new(0);
            assert!(!claim.finish_with(
                &db,
                &store,
                Phase::Runtime,
                || false,
                |path| {
                    if calls.replace(calls.get() + 1) == fail_at {
                        Err(io::Error::from_raw_os_error(nix::libc::EIO))
                    } else {
                        fs::symlink_metadata(path)
                    }
                },
                seal::verify,
            )?);
            assert_eq!(fs::read(&original)?, b"video");
            assert_eq!(
                db.query_one(
                    "SELECT state FROM kestrel_continuous_clips JOIN recordings USING(path)",
                    [],
                    |r| r.get::<_, u8>(0)
                )?,
                2
            );
        }
        let neighbor = publish(1)?;
        assert_eq!(expire(&db, &store, "gate", 10.)?.removed_bytes, 5);
        assert!(!neighbor.exists() && original.exists());
        assert!(claim
            .finish_with(
                &db,
                &store,
                Phase::Runtime,
                || false,
                |p| fs::symlink_metadata(p),
                |_, _, _| {
                    fs::rename(&store.root, temp.path().join("previous"))?;
                    failed()
                }
            )
            .is_err());
        assert_eq!(fs::read(original)?, b"video");
        fs::rename(temp.path().join("previous"), &store.root)?;
        assert_eq!(
            claim.finish(&db, &store, Phase::Runtime, || false)?,
            Some(true)
        );
        Ok(())
    }
}
