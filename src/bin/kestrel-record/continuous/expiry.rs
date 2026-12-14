//! Only files published with a sealed identity in this table can expire.
//! Older recording rows alone never grant authority to delete a file.
use super::{
    events, inspect, seal, target, Connection, Identity, Store, Transaction, TransactionBehavior,
};
use anyhow::{ensure, Result};
use rusqlite::OptionalExtension;
use std::{os::unix::fs::MetadataExt, path::Path};

const TABLE: &str = "CREATE TABLE kestrel_continuous_clips(
    path TEXT NOT NULL PRIMARY KEY, camera TEXT NOT NULL, start_time REAL NOT NULL,
    end_time REAL NOT NULL, bytes INTEGER NOT NULL, inode INTEGER NOT NULL,
    modified TEXT NOT NULL, directory_inode INTEGER NOT NULL,
    state INTEGER NOT NULL CHECK(state IN (1,2,3)))";

fn init(db: &Connection) -> Result<()> {
    let table = db
        .query_row(
            "SELECT sql FROM main.sqlite_schema WHERE name='kestrel_continuous_clips'
         COLLATE NOCASE AND type IN ('table','view')",
            [],
            |r| r.get::<_, String>(0),
        )
        .optional()?;
    match table {
        None => db.execute_batch(TABLE)?,
        Some(definition) => ensure!(
            definition == TABLE,
            "Unexpected continuous retention journal. Preserving recordings."
        ),
    }
    db.execute_batch(
        "CREATE INDEX IF NOT EXISTS kestrel_continuous_by_camera
        ON kestrel_continuous_clips(camera,state,end_time);",
    )?;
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
    let matches: bool = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM main.kestrel_continuous_clips
        WHERE path=?1 AND camera=?2 AND start_time=?3 AND end_time=?4 AND bytes=?5
        AND inode=?6 AND modified=?7 AND directory_inode=?8 AND state=1)",
        values,
        |r| r.get(0),
    )?;
    ensure!(
        inserted == 1 && matches,
        "Continuous retention journal changed during publication"
    );
    Ok(())
}

struct Claim {
    path: String,
    camera: String,
    start: f64,
    end: f64,
    identity: Identity,
}

impl Claim {
    fn read(row: &rusqlite::Row<'_>) -> rusqlite::Result<Self> {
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
        Ok(tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM main.kestrel_continuous_clips c
            JOIN main.recordings USING(path,camera,start_time,end_time,bytes)
            WHERE c.path=?1 AND c.camera=?2 AND c.start_time=?3 AND c.end_time=?4 AND c.bytes=?5
            AND c.inode=?6 AND c.modified=?7 AND c.directory_inode=?8 AND c.state=?9)
            AND NOT EXISTS(SELECT 1 FROM main.kestrel_protected WHERE path=?1)",
            (
                &self.path,
                &self.camera,
                self.start,
                self.end,
                self.identity.bytes,
                self.identity.inode,
                &self.identity.modified,
                self.identity.directory,
                state,
            ),
            |r| r.get(0),
        )?)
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

    fn finish(&self, db: &Connection, store: &Store) -> Result<bool> {
        use events::Identity::{Changed, Missing, Owned};
        let tx = Transaction::new_unchecked(db, TransactionBehavior::Immediate)?;
        let verify = || store.check_catalog(&tx);
        verify()?;
        let Some(file) = target(store, &self.path, &self.camera) else {
            return Ok(false);
        };
        if !self.intact(&tx, 2)? || !self.eligible(store)? {
            return Ok(false);
        }
        let parent = store.media.metadata()?;
        let identify = |p: &Path| {
            let Some(info) = inspect(p)? else {
                return Ok(Missing);
            };
            Ok(
                if self.identity.matches(&info, &parent)
                    && seal::verify(p, &info, &self.identity.modified)?
                {
                    Owned
                } else {
                    Changed
                },
            )
        };
        if !events::retire(&file, identify(&file)?, true, identify, verify)? {
            // Preserve both the disputed file and its ownership record.
            tx.execute(
                "UPDATE main.kestrel_continuous_clips SET state=3 WHERE path=?1 AND state=2",
                [&self.path],
            )?;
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
            "SELECT NOT EXISTS(SELECT 1 FROM main.recordings WHERE path=?1)
            AND NOT EXISTS(SELECT 1 FROM main.kestrel_continuous_clips WHERE path=?1)",
            [&self.path],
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

pub(crate) fn recover_expiry(db: &Connection, store: &Store) -> Result<()> {
    init(db)?;
    let claims = db
        .prepare(&format!(
            "SELECT {COLUMNS} FROM main.kestrel_continuous_clips c WHERE c.state=2"
        ))?
        .query_map([], Claim::read)?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    for claim in claims {
        if !claim.finish(db, store)? {
            eprintln!("Holding a continuous expiry conflict for inspection.");
        }
    }
    Ok(())
}

pub(crate) fn expire(
    db: &Connection,
    store: &Store,
    camera: &str,
    cutoff: f64,
) -> Result<events::Batch> {
    let mut batch = Vec::new();
    {
        let mut q = db.prepare_cached(&format!(
            "SELECT {COLUMNS} FROM main.kestrel_continuous_clips c
             JOIN main.recordings USING(path,camera,start_time,end_time,bytes)
             WHERE c.camera=?1 AND c.state=1 AND c.end_time<?2
             AND NOT EXISTS(SELECT 1 FROM main.kestrel_protected p WHERE p.path=c.path)
             ORDER BY c.end_time"
        ))?;
        let mut rows = q.query((camera, cutoff))?;
        while batch.len() < 32 {
            let Some(row) = rows.next()? else { break };
            let claim = Claim::read(row)?;
            if claim.eligible(store)? {
                batch.push(claim);
            }
        }
    }
    let mut processed = 0;
    let mut removed_bytes = 0_u64;
    for claim in batch {
        if claim.claim(db, store)? {
            processed += 1;
            if claim.finish(db, store)? {
                removed_bytes = removed_bytes
                    .checked_add(claim.identity.bytes)
                    .ok_or_else(|| anyhow::anyhow!("Invalid expiry total"))?;
            }
        }
    }
    Ok(events::Batch {
        processed,
        removed_bytes,
    })
}
