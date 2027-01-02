//! The recording writer remains the only owner of changes to the native index.
//! A hold covers recordings in a half-open range, including fragments still
//! waiting for the muxer when the bookmark was created.
use super::{objects::Objects, Config, Store};
use anyhow::{ensure, Context, Result};
use kestrel_wall::{
    activity::desk::{Action, Answer, Desk},
    model::stream_identity,
};
use rusqlite::{Connection, OptionalExtension, Transaction, TransactionBehavior};
use std::time::{Duration, Instant};

const RETRY: Duration = Duration::from_secs(4);

#[cfg(test)]
pub(super) fn tables(db: &Connection) -> Result<()> {
    schema(db)?;
    repair(db)
}

pub(super) fn schema(db: &Connection) -> Result<()> {
    db.execute_batch(
        "CREATE TABLE IF NOT EXISTS kestrel_bookmarks(
            id INTEGER PRIMARY KEY AUTOINCREMENT, camera TEXT NOT NULL, title TEXT NOT NULL,
            start_time REAL NOT NULL, end_time REAL NOT NULL, protected INTEGER NOT NULL);
         CREATE TABLE IF NOT EXISTS kestrel_notebook(
            id INTEGER PRIMARY KEY CHECK(id=1), generation BLOB NOT NULL CHECK(length(generation)=16));
         CREATE TABLE IF NOT EXISTS kestrel_hold_tokens(
            bookmark_id INTEGER PRIMARY KEY,
            activation BLOB NOT NULL CHECK(typeof(activation)='blob' AND length(activation)=16));
         CREATE TABLE IF NOT EXISTS kestrel_protected(
            path TEXT NOT NULL, bookmark_id INTEGER NOT NULL,
            PRIMARY KEY(path,bookmark_id)) WITHOUT ROWID;
         CREATE INDEX IF NOT EXISTS kestrel_by_bookmark ON kestrel_protected(bookmark_id);
         CREATE INDEX IF NOT EXISTS kestrel_active_holds
            ON kestrel_bookmarks(camera,end_time,start_time) WHERE protected=1;
         CREATE TABLE IF NOT EXISTS kestrel_classifiers(
            camera TEXT PRIMARY KEY, source TEXT NOT NULL, threshold INTEGER NOT NULL,
            status TEXT, last_seen REAL);
         CREATE TABLE IF NOT EXISTS kestrel_objects(
            path TEXT PRIMARY KEY REFERENCES recordings(path) ON DELETE CASCADE,
            camera TEXT NOT NULL, stamp TEXT NOT NULL, start_time REAL NOT NULL,
            person INTEGER NOT NULL, vehicle INTEGER NOT NULL, animal INTEGER NOT NULL,
            end_time REAL, bytes INTEGER, inode INTEGER, source TEXT, trigger_ms BLOB);
         CREATE INDEX IF NOT EXISTS kestrel_by_time ON kestrel_objects(camera,start_time);",
    )?;
    // Never infer a historical score's provenance from today's recording.
    // Unbound old rows stay on disk but do not match the playback query.
    for (column, kind) in [
        ("end_time", "REAL"),
        ("bytes", "INTEGER"),
        ("inode", "INTEGER"),
        ("source", "TEXT"),
        ("trigger_ms", "BLOB"),
    ] {
        if !db
            .prepare("SELECT 1 FROM pragma_table_info('kestrel_objects','main') WHERE name=?1")?
            .exists([column])?
        {
            db.execute(
                &format!("ALTER TABLE main.kestrel_objects ADD COLUMN {column} {kind}"),
                [],
            )?;
        }
    }
    Ok(())
}

pub(super) fn repair(db: &Connection) -> Result<()> {
    // Repair missed publications from previous versions before the first
    // retention pass. Lead with active holds, never a full scan of recordings
    // when the operator has no holds.
    let tx = Transaction::new_unchecked(db, TransactionBehavior::Immediate)?;
    // Rotate at recorder startup, even on a byte-for-byte restored index.
    // File identity or a persistent catalog ID alone would allow stale edits
    // after inode reuse or a backup restore under the same profile.
    let mut generation = [0u8; 16];
    getrandom::fill(&mut generation)
        .map_err(|_| anyhow::anyhow!("Cannot initialize bookmark generation"))?;
    let changed = tx.execute(
        "INSERT INTO main.kestrel_notebook(id,generation) VALUES(1,?1)
         ON CONFLICT(id) DO UPDATE SET generation=excluded.generation",
        [generation],
    )?;
    // Older recorders can release the pins without retiring the newer
    // activation. Until a fresh operator decision, protect the interval.
    let recovered = recover_legacy_releases(&tx)?;
    // Give pre-upgrade holds an activation without disturbing their pins.
    // A failed repair rolls back the generation, activations and pins together.
    tx.execute(
        "INSERT INTO main.kestrel_hold_tokens(bookmark_id,activation)
         SELECT b.id,randomblob(16) FROM main.kestrel_bookmarks b
         WHERE b.protected=1 AND NOT EXISTS(SELECT 1 FROM main.kestrel_hold_tokens h
                                            WHERE h.bookmark_id=b.id)",
        [],
    )?;
    protect(&tx, None)?;
    verify_activations(&tx)?;
    if recovered {
        // A trigger must not shrink the disputed interval, reassign it or
        // retire an activation while we reconstruct the pins.
        ensure!(
            !tx.prepare(
                "SELECT * FROM temp.kestrel_disputed_holds EXCEPT
                 SELECT b.id,b.camera,b.start_time,b.end_time,h.activation
                 FROM main.kestrel_bookmarks b JOIN main.kestrel_hold_tokens h
                 ON h.bookmark_id=b.id WHERE b.protected=1"
            )?
            .exists([])?,
            "Bookmark changed during recovery"
        );
        tx.execute("DROP TABLE temp.kestrel_disputed_holds", [])?;
    }
    ensure!(
        !tx.prepare(
            "SELECT 1 FROM main.kestrel_bookmarks b WHERE b.protected=1
        AND NOT EXISTS(SELECT 1 FROM main.kestrel_hold_tokens h WHERE h.bookmark_id=b.id)"
        )?
        .exists([])?,
        "Missing hold activation"
    );
    ensure!(
        changed == 1 && notebook_generation(&tx)? == generation,
        "Cannot refresh bookmark generation"
    );
    tx.commit()?;
    if recovered {
        eprintln!("Restored disputed bookmark protection. Review protected bookmarks before releasing any holds.");
    }
    Ok(())
}

fn recover_legacy_releases(tx: &Transaction<'_>) -> Result<bool> {
    if !tx
        .prepare(
            "SELECT 1 FROM main.kestrel_hold_tokens h JOIN main.kestrel_bookmarks b
         ON b.id=h.bookmark_id WHERE b.protected=0",
        )?
        .exists([])?
    {
        return Ok(false);
    }
    tx.execute(
        "CREATE TEMP TABLE kestrel_disputed_holds AS
         SELECT b.id,b.camera,b.start_time,b.end_time,h.activation
         FROM main.kestrel_hold_tokens h JOIN main.kestrel_bookmarks b ON b.id=h.bookmark_id",
        [],
    )?;
    // Only recover a complete, valid interval. verify_activations still
    // rejects any orphan, malformed token or unrecovered bookmark.
    tx.execute(
        "UPDATE main.kestrel_bookmarks SET protected=1
         WHERE protected=0 AND id IN (SELECT id FROM temp.kestrel_disputed_holds)
         AND typeof(camera)='text' AND length(camera)>0
         AND typeof(start_time) IN ('real','integer') AND typeof(end_time) IN ('real','integer')
         AND start_time>=0 AND end_time>start_time AND end_time-start_time<=86400",
        [],
    )?;
    Ok(true)
}

// If a token survives but its bookmark is missing, its interval cannot
// be reconstructed. Do not reclaim any files on an incomplete upgrade.
pub(super) fn verify_activations(db: &Connection) -> Result<()> {
    if db.table_exists(Some("main"), "kestrel_hold_tokens")? {
        ensure!(
            !db.prepare(
                "SELECT 1 FROM main.kestrel_hold_tokens h LEFT JOIN main.kestrel_bookmarks b
             ON b.id=h.bookmark_id WHERE b.protected IS NOT 1 OR
                typeof(h.activation)<>'blob' OR length(h.activation)<>16"
            )?
            .exists([])?,
            "Incomplete bookmark hold identity"
        );
    }
    Ok(())
}

fn activation(db: &Connection, id: i64) -> Result<Option<[u8; 16]>> {
    Ok(db
        .query_row(
            "SELECT activation FROM main.kestrel_hold_tokens WHERE bookmark_id=?1",
            [id],
            |row| row.get(0),
        )
        .optional()?)
}

fn activate(tx: &Transaction<'_>, id: i64) -> Result<()> {
    let mut token = [0u8; 16];
    getrandom::fill(&mut token).map_err(|_| anyhow::anyhow!("Cannot initialize bookmark hold"))?;
    let written = tx.execute(
        "INSERT INTO main.kestrel_hold_tokens(bookmark_id,activation) VALUES(?1,?2)
         ON CONFLICT(bookmark_id) DO UPDATE SET activation=excluded.activation",
        (id, token),
    )?;
    ensure!(
        written == 1 && activation(tx, id)? == Some(token),
        "Bookmark activation changed"
    );
    Ok(())
}

fn notebook_generation(db: &Connection) -> Result<[u8; 16]> {
    Ok(db.query_row(
        "SELECT generation FROM main.kestrel_notebook WHERE id=1",
        [],
        |row| row.get(0),
    )?)
}

// Pin repair observes the current catalog. Publication also has to defend
// the holds that existed before the very first write to recordings. Keep the
// snapshot in SQLite so a long list of overlapping holds stays off the heap.
pub(super) struct PublicationHolds(bool);

impl PublicationHolds {
    pub(super) fn capture(
        tx: &Transaction<'_>,
        camera: &str,
        start: f64,
        end: f64,
    ) -> Result<Self> {
        const SCOPE: &str = "FROM main.kestrel_bookmarks b
            WHERE protected=1 AND camera COLLATE BINARY=?1 AND typeof(camera)='text'
              AND start_time<?3 AND end_time>?2";
        let range = (camera, start, end);
        if !tx.table_exists(Some("main"), "kestrel_bookmarks")?
            || !tx
                .prepare_cached(&format!("SELECT 1 {SCOPE} LIMIT 1"))?
                .exists(range)?
        {
            return Ok(Self(false));
        }
        // Keep every matching bookmark even if its activation went missing.
        // A NULL token cannot satisfy the final equality check, so the clip
        // stays pending until repair instead of publishing without a hold.
        tx.execute(
            &format!(
                "CREATE TEMP TABLE kestrel_publication_holds AS
                 SELECT id,camera,start_time,end_time,
                   (SELECT t.activation FROM main.kestrel_hold_tokens t
                    WHERE t.bookmark_id=b.id AND typeof(t.activation)='blob'
                      AND length(t.activation)=16) AS activation {SCOPE}"
            ),
            range,
        )?;
        Ok(Self(true))
    }

    pub(super) fn pin(self, tx: &Transaction<'_>, path: &str) -> Result<()> {
        protect(tx, Some(path))?;
        if self.0 {
            let missing = tx
                .prepare(
                    "SELECT 1 FROM temp.kestrel_publication_holds h
                 WHERE NOT EXISTS(SELECT 1 FROM main.kestrel_bookmarks b
                     JOIN main.kestrel_protected p ON p.bookmark_id=b.id
                     JOIN main.kestrel_hold_tokens t ON t.bookmark_id=b.id
                     WHERE p.path=?1 AND b.id=h.id AND b.protected=1
                       AND t.activation=h.activation
                       AND b.camera COLLATE BINARY=h.camera AND b.start_time=h.start_time
                       AND b.end_time=h.end_time) LIMIT 1",
                )?
                .exists([path])?;
            ensure!(!missing, "Recording hold changed during publication");
            tx.execute_batch("DROP TABLE temp.kestrel_publication_holds")?;
        }
        Ok(())
    }
}

// Include every overlapping hold in the same transaction as publication.
// A failed pin must leave the fragment pending for recovery. A clip published
// after the operator released a hold has no matching active bookmark.
fn protect(tx: &Transaction<'_>, path: Option<&str>) -> Result<()> {
    // Journal recovery can precede creation of the desktop tables.
    if !tx.table_exists(Some("main"), "kestrel_bookmarks")? {
        return Ok(());
    }
    let scope = if path.is_some() {
        "FROM main.recordings r CROSS JOIN main.kestrel_bookmarks b WHERE r.path=?1"
    } else {
        "FROM main.kestrel_bookmarks b CROSS JOIN main.recordings r WHERE ?1 IS NULL"
    };
    // A restored index may use NOCASE even when two configured cameras
    // differ only in case. Never extend a bookmark to the other camera.
    let required = format!(
        "{scope} AND b.protected=1 AND r.camera COLLATE BINARY=b.camera
        AND typeof(r.camera)='text' AND typeof(b.camera)='text'
        AND r.end_time>b.start_time AND r.start_time<b.end_time"
    );
    let missing = format!(
        "SELECT 1 {required} AND NOT EXISTS(SELECT 1 FROM main.kestrel_protected p
                       WHERE p.path=r.path AND p.bookmark_id=b.id) LIMIT 1"
    );
    if !tx.prepare_cached(&missing)?.exists([path])? {
        return Ok(());
    }
    // Keep the pre-insert scope in SQLite, including already pinned siblings.
    // An INSERT trigger can change either the bookmark or an existing pin.
    tx.execute(
        &format!(
            "CREATE TEMP TABLE kestrel_required_holds AS
         SELECT r.path,b.id,b.camera,b.start_time,b.end_time {required}"
        ),
        [path],
    )?;
    tx.execute(
        "INSERT INTO main.kestrel_protected(path,bookmark_id)
         SELECT h.path,h.id FROM temp.kestrel_required_holds h
         WHERE NOT EXISTS(SELECT 1 FROM main.kestrel_protected p
                          WHERE p.path=h.path AND p.bookmark_id=h.id)",
        [],
    )?;
    let lost = tx
        .prepare(
            "SELECT 1 FROM temp.kestrel_required_holds h
         WHERE NOT EXISTS(SELECT 1 FROM main.kestrel_protected p
           JOIN main.kestrel_bookmarks b ON b.id=p.bookmark_id
           JOIN main.recordings r ON r.path=p.path AND r.camera COLLATE BINARY=b.camera
             AND typeof(r.camera)='text' AND typeof(b.camera)='text'
           WHERE p.path=h.path AND b.id=h.id AND b.protected=1 AND b.camera COLLATE BINARY=h.camera
             AND b.start_time=h.start_time AND b.end_time=h.end_time
             AND r.end_time>b.start_time AND r.start_time<b.end_time) LIMIT 1",
        )?
        .exists([])?;
    ensure!(
        !lost && !tx.prepare_cached(&missing)?.exists([path])?,
        "A protected recording is missing its hold"
    );
    tx.execute_batch("DROP TABLE temp.kestrel_required_holds")?;
    Ok(())
}

const RANGE: &str =
    " FROM main.recordings r JOIN main.kestrel_bookmarks b ON b.camera COLLATE BINARY=r.camera
               AND typeof(r.camera)='text' AND typeof(b.camera)='text'
               WHERE b.id=?1 AND r.end_time>b.start_time AND r.start_time<b.end_time";

// A restored pin can share an ID with an unrelated bookmark. Require
// evidence for each path before releasing any of them. Missing pins do
// not prevent release, and an in-range pin may outlive its flag.
fn verify_release(tx: &Transaction<'_>, id: i64) -> Result<()> {
    let unrelated = tx
        .prepare(&format!(
            "SELECT 1 FROM main.kestrel_protected p WHERE p.bookmark_id=?1
             AND NOT EXISTS(SELECT 1 {RANGE}
                 AND r.path COLLATE BINARY=p.path
                 AND typeof(r.path)='text' AND typeof(p.path)='text'
                 AND typeof(r.start_time) IN ('integer','real')
                 AND typeof(r.end_time) IN ('integer','real')
                 AND r.start_time<r.end_time AND b.start_time<b.end_time)
             LIMIT 1"
        ))?
        .exists([id])?;
    ensure!(!unrelated, "Cannot verify bookmark pin ownership");
    Ok(())
}

fn overlapping(tx: &Transaction<'_>, id: i64) -> Result<Vec<String>> {
    let paths = tx
        .prepare(&format!(
            "SELECT r.path {RANGE} ORDER BY r.path LIMIT 10001"
        ))?
        .query_map([id], |r| r.get::<_, String>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(paths)
}

fn clips(
    tx: &Transaction<'_>,
    store: &Store,
    id: i64,
    protect: bool,
) -> Result<Option<Vec<String>>> {
    let paths = overlapping(tx, id)?;
    if paths.is_empty() || paths.len() > 10000 {
        return Ok(None);
    }
    if !protect {
        return Ok(Some(Vec::new()));
    }
    for (table, allowed) in [("motion_clips", "1"), ("kestrel_continuous_clips", "1,2,3")] {
        if !tx.table_exists(Some("main"), table)? {
            continue;
        }
        let busy: bool = tx.query_row(
            &format!(
                "SELECT EXISTS(SELECT 1 {RANGE} AND EXISTS(
                    SELECT 1 FROM main.{table} m WHERE m.path=r.path
                    AND (m.state IS NULL OR m.state NOT IN ({allowed}))))"
            ),
            [id],
            |r| r.get(0),
        )?;
        if busy
            || (table == "kestrel_continuous_clips" && !super::continuous::restored(tx, store, id)?)
        {
            return Ok(None);
        }
    }
    tx.execute(
        &format!(
            "INSERT INTO main.kestrel_protected(path,bookmark_id)
                  SELECT r.path,b.id {RANGE} ON CONFLICT(path,bookmark_id) DO NOTHING"
        ),
        [id],
    )?;
    Ok(Some(paths))
}

// Capture required sibling pins before the bookmark INSERT, pin INSERT
// or flag UPDATE can fire a trigger. Use the same bounded overlap as clips.
fn siblings(
    tx: &Transaction<'_>,
    camera: &str,
    start: f64,
    end: f64,
    except: Option<i64>,
) -> Result<()> {
    tx.execute(
        "CREATE TEMP TABLE kestrel_sibling_holds AS
         SELECT r.path,b.id,b.camera,b.start_time,b.end_time FROM
            (SELECT path,camera,start_time,end_time FROM main.recordings
             WHERE camera COLLATE BINARY=?1 AND typeof(camera)='text'
               AND end_time>?2 AND start_time<?3 LIMIT 10001) r
         JOIN main.kestrel_bookmarks b ON b.camera COLLATE BINARY=r.camera
               AND typeof(r.camera)='text' AND typeof(b.camera)='text'
         WHERE b.id IS NOT ?4 AND b.protected=1
           AND r.end_time>b.start_time AND r.start_time<b.end_time",
        (camera, start, end, except),
    )?;
    Ok(())
}

fn verify_siblings(tx: &Transaction<'_>) -> Result<()> {
    let lost: bool = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM temp.kestrel_sibling_holds h
         WHERE NOT EXISTS(SELECT 1 FROM main.kestrel_protected p
           JOIN main.kestrel_bookmarks b ON b.id=p.bookmark_id
           JOIN main.recordings r ON r.path=p.path AND r.camera COLLATE BINARY=b.camera
             AND typeof(r.camera)='text' AND typeof(b.camera)='text'
           WHERE p.path=h.path AND p.bookmark_id=h.id AND b.protected=1
             AND b.camera COLLATE BINARY=h.camera AND b.start_time=h.start_time AND b.end_time=h.end_time
             AND r.end_time>b.start_time AND r.start_time<b.end_time))",
        [],
        |r| r.get(0),
    )?;
    ensure!(!lost, "Another bookmark lost its protection");
    tx.execute_batch("DROP TABLE temp.kestrel_sibling_holds")?;
    Ok(())
}

// Check exact coverage after the last write. A row count cannot detect a
// trigger replacing a pin with an unrelated path or reverting the flag.
fn verify_pins(
    tx: &Transaction<'_>,
    id: i64,
    protect: bool,
    scope: (&str, f64, f64, Option<&str>),
    paths: &[String],
) -> Result<()> {
    let matches: bool = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM main.kestrel_bookmarks WHERE id=?1 AND protected=?2
               AND typeof(camera)='text' AND camera COLLATE BINARY=?3
               AND start_time=?4 AND end_time=?5
               AND (?6 IS NULL OR (typeof(title)='text' AND title COLLATE BINARY=?6)))",
        (id, protect, scope.0, scope.1, scope.2, scope.3),
        |r| r.get(0),
    )?;
    ensure!(matches, "Bookmark changed during edit");
    ensure!(
        !protect || overlapping(tx, id)? == paths,
        "Bookmark coverage changed during edit"
    );
    let mut stmt =
        tx.prepare("SELECT path FROM main.kestrel_protected WHERE bookmark_id=?1 ORDER BY path")?;
    let mut rows = stmt.query([id])?;
    for path in paths {
        ensure!(
            rows.next()?
                .map(|row| row.get::<_, String>(0))
                .transpose()?
                .as_ref()
                == Some(path),
            "Incomplete bookmark protection"
        );
    }
    ensure!(rows.next()?.is_none(), "Unexpected bookmark protection");
    Ok(())
}

// A partial restore can leave pins whose bookmark no longer exists. Reusing
// their ID would let releasing the new bookmark delete an unrelated hold.
// Start above both live and previously issued IDs. Walk only the contiguous
// reserved IDs so a stray high pin cannot exhaust AUTOINCREMENT.
fn new_bookmark_id(tx: &Transaction<'_>) -> Result<i64> {
    let mut last: i64 = tx.query_one(
        "SELECT coalesce(max(id),0) FROM main.kestrel_bookmarks",
        [],
        |r| r.get(0),
    )?;
    if tx.table_exists(Some("main"), "sqlite_sequence")? {
        let issued: i64 = tx.query_one(
            "SELECT coalesce(max(seq),0) FROM main.sqlite_sequence
             WHERE name COLLATE NOCASE='kestrel_bookmarks'",
            [],
            |r| r.get(0),
        )?;
        last = last.max(issued);
    }
    let mut pins = tx.prepare("SELECT 1 FROM main.kestrel_protected WHERE bookmark_id=?1")?;
    let mut id = last.max(0);
    loop {
        id = id.checked_add(1).context("Bookmark IDs exhausted")?;
        if !pins.exists([id])? {
            return Ok(id);
        }
    }
}

fn edit(
    db: &Connection,
    cfg: &Config,
    store: &Store,
    action: Action,
    available: bool,
) -> Result<Answer> {
    let tx = Transaction::new_unchecked(db, TransactionBehavior::Immediate)?;
    store.verify_catalog(cfg, &tx)?;
    // The dialog can outlive the recorder. Compare the original selection
    // inside the same writer transaction that creates or releases the pins.
    if let Action::Bookmark { generation, .. }
    | Action::Protect { generation, .. }
    | Action::Release { generation, .. }
    | Action::Remove { generation, .. } = &action
    {
        if *generation != notebook_generation(&tx)? {
            return Ok(Answer::Changed);
        }
    }
    match action {
        // The in-memory switch is handled before opening a transaction.
        Action::SetMotion { .. } => return Ok(Answer::Invalid),
        Action::Bookmark {
            camera,
            start,
            end,
            title,
            protect,
            ..
        } => {
            let Some(cam) = cfg.camera.get(camera) else {
                return Ok(Answer::Invalid);
            };
            let title = title.trim();
            if title.is_empty()
                || title.chars().any(char::is_control)
                || title.chars().count() > 120
                || !start.is_finite()
                || !end.is_finite()
                || start < 0.
                || end <= start
                || end - start > 86400.
            {
                return Ok(Answer::Invalid);
            }
            if protect {
                siblings(&tx, &cam.id, start, end, None)?;
            }
            let id: i64 = tx.query_row(
                "INSERT INTO main.kestrel_bookmarks(id,camera,title,start_time,end_time,protected)
                 VALUES(?1,?2,?3,?4,?5,?6) RETURNING id",
                (new_bookmark_id(&tx)?, &cam.id, title, start, end, protect),
                |r| r.get(0),
            )?;
            let Some(paths) = clips(&tx, store, id, protect)? else {
                return Ok(Answer::Missing);
            };
            if protect {
                activate(&tx, id)?;
            }
            verify_pins(&tx, id, protect, (&cam.id, start, end, Some(title)), &paths)?;
            if protect {
                verify_siblings(&tx)?;
            }
        }
        Action::Protect { id, .. } | Action::Release { id, .. } => {
            let protect = matches!(action, Action::Protect { .. });
            let current: Option<(bool, String, f64, f64)> = tx
                .query_row(
                    "SELECT protected,camera,start_time,end_time FROM main.kestrel_bookmarks
                     WHERE id=?1",
                    [id],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
                )
                .optional()?;
            let Some((old, camera, start, end)) = current else {
                return Ok(Answer::Missing);
            };
            let paths = if let Action::Release { activation, .. } = action {
                verify_release(&tx, id)?;
                // Pin the other bookmarks' required coverage before DELETE
                // or UPDATE triggers can change the pins or the holds. Scope
                // this to the released paths, not the entire archive.
                tx.execute(
                    "CREATE TEMP TABLE kestrel_sibling_holds AS
                     SELECT r.path,b.id,b.camera,b.start_time,b.end_time FROM main.kestrel_protected p
                     JOIN main.recordings r ON r.path=p.path
                     JOIN main.kestrel_bookmarks b ON b.camera COLLATE BINARY=r.camera
                       AND typeof(r.camera)='text' AND typeof(b.camera)='text'
                     WHERE p.bookmark_id=?1 AND b.id<>?1 AND b.protected=1
                     AND r.end_time>b.start_time AND r.start_time<b.end_time",
                    [id],
                )?;
                // Consume only the activation the operator saw. A release
                // followed by Protect has the same ID and recorder generation
                // but a fresh token. Never refresh a stale request here.
                if tx.execute(
                    "DELETE FROM main.kestrel_hold_tokens WHERE bookmark_id=?1 AND activation=?2",
                    (id, activation),
                )? != 1
                {
                    return Ok(Answer::HoldChanged);
                }
                tx.execute(
                    "DELETE FROM main.kestrel_protected WHERE bookmark_id=?1",
                    [id],
                )?;
                Vec::new()
            } else {
                siblings(&tx, &camera, start, end, Some(id))?;
                let Some(paths) = clips(&tx, store, id, true)? else {
                    return Ok(Answer::Missing);
                };
                paths
            };
            if old != protect {
                ensure!(
                    tx.execute(
                        "UPDATE main.kestrel_bookmarks SET protected=?1 WHERE id=?2",
                        (protect, id),
                    )? == 1,
                    "Bookmark protection update suppressed"
                );
            }
            if protect {
                activate(&tx, id)?;
            } else {
                ensure!(activation(&tx, id)?.is_none(), "Bookmark release reversed");
            }
            verify_pins(&tx, id, protect, (&camera, start, end, None), &paths)?;
            verify_siblings(&tx)?;
        }
        Action::Remove { id, .. } => {
            // Protected footage must be explicitly released before deletion.
            if tx.execute(
                "DELETE FROM kestrel_bookmarks WHERE id=?1 AND protected=0
                AND NOT EXISTS(SELECT 1 FROM kestrel_protected WHERE bookmark_id=?1)
                AND NOT EXISTS(SELECT 1 FROM kestrel_hold_tokens WHERE bookmark_id=?1)",
                [id],
            )? != 1
            {
                return Ok(Answer::Missing);
            }
            let gone: bool = tx.query_row(
                "SELECT NOT EXISTS(SELECT 1 FROM main.kestrel_bookmarks WHERE id=?1)
                AND NOT EXISTS(SELECT 1 FROM main.kestrel_protected WHERE bookmark_id=?1)
                AND NOT EXISTS(SELECT 1 FROM main.kestrel_hold_tokens WHERE bookmark_id=?1)",
                [id],
                |r| r.get(0),
            )?;
            ensure!(gone, "Bookmark removal reversed");
        }
        Action::Classify { camera, threshold } => {
            let Some(cam) = cfg.camera.get(camera) else {
                return Ok(Answer::Invalid);
            };
            if let Some(value) = threshold {
                if !cfg.is_motion(&cam.id) {
                    return Ok(Answer::Invalid);
                }
                if !(10..=99).contains(&value) {
                    return Ok(Answer::Invalid);
                }
                if !kestrel_wall::model::Classifier::supports_samples(&tx) {
                    return Ok(Answer::NoMotionSamples);
                }
                if !available {
                    return Ok(Answer::Unavailable);
                }
                // An unchanged policy has no new waiting period. Leave the
                // latest result and its timestamp together on the same row.
                tx.execute(
                    "INSERT OR REPLACE INTO main.kestrel_classifiers(camera,source,threshold,status)
                     SELECT ?1,?2,?3,'Waiting for motion' WHERE NOT EXISTS(
                        SELECT 1 FROM main.kestrel_classifiers WHERE camera=?1 AND source=?2 AND threshold=?3
                     )", (&cam.id,stream_identity(cam),value))?;
            } else {
                tx.execute("DELETE FROM kestrel_classifiers WHERE camera=?1", [&cam.id])?;
            }
            let saved: Option<(String, u8)> = tx
                .query_row(
                    "SELECT source,threshold FROM main.kestrel_classifiers WHERE camera=?1",
                    [&cam.id],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .optional()?;
            ensure!(
                saved == threshold.map(|value| (stream_identity(cam), value)),
                "Classifier policy changed during edit"
            );
        }
    }
    // SQLite's writer lock cannot prevent an external catalog replacement.
    store.verify_catalog(cfg, &tx)?;
    tx.commit()?;
    Ok(Answer::Saved)
}

fn apply_edit(
    db: &Connection,
    cfg: &Config,
    store: &Store,
    action: Action,
    available: bool,
    objects: &mut Objects,
) -> Result<Answer> {
    let classifier = match action {
        Action::Classify { camera, threshold } => {
            cfg.camera.get(camera).map(|cam| (cam, threshold))
        }
        _ => None,
    };
    store.verify_catalog(cfg, db)?;
    let reply = edit(db, cfg, store, action, available)?;
    // edit verifies the exact stream and threshold in the transaction and
    // returns Saved only after commit. Install that value before replying,
    // without a second catalog read that could also affect other cameras.
    if let (Answer::Saved, Some((cam, threshold))) = (reply, classifier) {
        objects.committed(cam, threshold);
    }
    Ok(reply)
}

pub(super) struct Control {
    pub objects: Objects,
    pub motion: Option<super::pause::Switch>,
    desk: Option<Desk>,
    retry_at: Instant,
}
impl Control {
    pub fn new(db: &Connection, cfg: &Config) -> Self {
        let desk = Desk::listen(cfg).ok();
        if desk.is_none() {
            eprintln!("Desktop archive changes unavailable");
        }
        Self {
            objects: Objects::new(db, cfg),
            motion: cfg.any_motion().then(super::pause::Switch::new).flatten(),
            desk,
            retry_at: Instant::now() + RETRY,
        }
    }

    pub fn tick(&mut self, db: &Connection, store: &Store, cfg: &Config) -> bool {
        self.objects.receive(db, store, cfg);
        if self.desk.is_none() && Instant::now() >= self.retry_at {
            self.retry_at = Instant::now() + RETRY;
            self.desk = Desk::listen(cfg).ok();
        }
        let mut changed = false;
        if let Some(desk) = &mut self.desk {
            desk.next_edit(|action| {
                if let Action::SetMotion {
                    revision,
                    mode,
                    sent_us,
                } = action
                {
                    return self.motion.as_ref().map_or(Answer::Invalid, |switch| {
                        switch.request(revision, mode, sent_us)
                    });
                }
                let available = !matches!(
                    action,
                    Action::Classify {
                        threshold: Some(_),
                        ..
                    }
                ) || self.objects.available();
                let reply = apply_edit(db, cfg, store, action, available, &mut self.objects)
                    .unwrap_or(Answer::Failed);
                if reply == Answer::Saved {
                    changed = true;
                }
                reply
            });
        }
        changed
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn fixture() -> Result<(tempfile::TempDir, Store, Connection, Config)> {
        let mut cfg =
            Config::parse("[[camera]]\nid='a'\nname='a'\nurl='rtsp://127.0.0.1/1'\ncodec='h264'")?;
        let temp = tempfile::tempdir()?;
        cfg.store = Some(temp.path().join("recordings"));
        let store = Store::open(&cfg, false)?;
        let db = store.open_index()?;
        db.execute_batch("CREATE TABLE recordings(path TEXT PRIMARY KEY,camera,start_time,end_time,bytes);
          INSERT INTO recordings VALUES('a1','a',1,10,4),('a2','a',10,20,4),('a3','a',20,30,4),('other','b',1,9,4);
          CREATE TABLE motion_clips(path,state);")?;
        tables(&db)?;
        Ok((temp, store, db, cfg))
    }
    fn pin(db: &Connection) -> Action {
        Action::Bookmark {
            generation: notebook_generation(db).unwrap(),
            camera: 0,
            start: 7.,
            end: 20.,
            title: "Door".into(),
            protect: true,
        }
    }
    fn release(db: &Connection, id: i64) -> Result<Action> {
        Ok(Action::Release {
            id,
            generation: notebook_generation(db)?,
            activation: activation(db, id)?.unwrap(),
        })
    }

    #[test]
    fn pause_requires_the_latest_motion_report_and_leaves_the_catalog_alone() -> Result<()> {
        use kestrel_wall::activity::{desk::change, MotionMode};
        let (_temp, store, db, mut cfg) = fixture()?;
        cfg.motion_only = true;
        let mut control = Control::new(&db, &cfg);
        let switch = control.motion.clone().unwrap();
        let version = db.total_changes();
        let mut send = |revision, mode| -> Result<Answer> {
            let profile = cfg.clone();
            let action = Action::SetMotion {
                revision,
                mode,
                sent_us: glib::monotonic_time(),
            };
            let request = std::thread::spawn(move || change(&profile, &action));
            let deadline = Instant::now() + Duration::from_secs(3);
            while !request.is_finished() && Instant::now() < deadline {
                assert!(!control.tick(&db, &store, &cfg));
                std::thread::sleep(Duration::from_millis(2));
            }
            request.join().unwrap()
        };
        let initial = switch.status().unwrap();
        assert_eq!(
            send(initial.revision, MotionMode::Timed(900))?,
            Answer::Saved
        );
        let paused = switch.status().unwrap();
        assert!(matches!(paused.mode, MotionMode::Timed(1..=900)));
        assert_eq!(
            send(initial.revision, MotionMode::Running)?,
            Answer::Changed
        );
        assert_eq!(send(paused.revision, MotionMode::Running)?, Answer::Saved);
        assert_eq!(switch.status().unwrap().mode, MotionMode::Running);
        assert_eq!(db.total_changes(), version);
        Ok(())
    }

    #[test]
    fn legacy_release_recovers_protection_and_requires_a_fresh_decision() -> Result<()> {
        let (_temp, store, db, cfg) = fixture()?;
        assert_eq!(edit(&db, &cfg, &store, pin(&db), false)?, Answer::Saved);
        let stale = release(&db, 1)?;
        let generation = notebook_generation(&db)?;
        let before = activation(&db, 1)?;
        db.execute_batch(
            "UPDATE kestrel_bookmarks SET protected=0 WHERE id=1;
             DELETE FROM kestrel_protected WHERE bookmark_id=1;",
        )?;
        let pins = || -> Result<_> {
            Ok(db
                .prepare("SELECT path FROM kestrel_protected WHERE bookmark_id=1 ORDER BY path")?
                .query_map([], |r| r.get::<_, String>(0))?
                .collect::<rusqlite::Result<Vec<_>>>()?)
        };
        // A full disk must not turn an incomplete upgrade into permission to delete.
        assert!(verify_activations(&db).is_err());
        db.execute_batch(
            "CREATE TEMP TRIGGER interrupt AFTER UPDATE OF protected ON kestrel_bookmarks
             BEGIN UPDATE kestrel_bookmarks SET end_time=8 WHERE id=NEW.id; END;",
        )?;
        assert!(repair(&db).is_err());
        assert!(pins()?.is_empty());
        assert_eq!(notebook_generation(&db)?, generation);
        db.execute_batch("DROP TRIGGER interrupt")?;
        repair(&db)?;
        assert_eq!(pins()?, ["a1", "a2"]);
        assert_eq!(activation(&db, 1)?, before);
        verify_activations(&db)?;
        assert_eq!(edit(&db, &cfg, &store, stale, false)?, Answer::Changed);
        repair(&db)?;
        assert_eq!(pins()?, ["a1", "a2"]);
        assert_eq!(
            edit(&db, &cfg, &store, release(&db, 1)?, false)?,
            Answer::Saved
        );
        assert!(pins()?.is_empty());
        repair(&db)?;
        assert!(pins()?.is_empty());
        Ok(())
    }

    #[test]
    fn legacy_release_cannot_guess_a_lost_or_invalid_interval() -> Result<()> {
        let (_temp, store, db, cfg) = fixture()?;
        assert_eq!(edit(&db, &cfg, &store, pin(&db), false)?, Answer::Saved);
        let before = activation(&db, 1)?;
        db.execute_batch("UPDATE kestrel_bookmarks SET protected=0, end_time=start_time")?;
        assert!(repair(&db).is_err());
        db.execute_batch("DELETE FROM kestrel_bookmarks")?;
        assert!(repair(&db).is_err());
        assert_eq!(activation(&db, 1)?, before);
        Ok(())
    }

    #[test]
    fn stale_release_cannot_consume_another_viewers_new_hold() -> Result<()> {
        use kestrel_wall::{activity::desk::change, model::Archive};
        let (_temp, store, db, cfg) = fixture()?;
        let mut control = Control::new(&db, &cfg);
        let mut send = |action: Action| -> Result<Answer> {
            let profile = cfg.clone();
            let request = std::thread::spawn(move || change(&profile, &action));
            let deadline = Instant::now() + Duration::from_secs(3);
            while !request.is_finished() && Instant::now() < deadline {
                control.tick(&db, &store, &cfg);
                std::thread::sleep(Duration::from_millis(2));
            }
            request.join().unwrap()
        };
        let read = || -> Result<_> {
            Ok(Archive::motion_reader(&cfg)?
                .bookmarks(&cfg.camera)?
                .remove(0))
        };
        assert_eq!(send(pin(&db))?, Answer::Saved);
        let first = read()?;
        let release = |b: &kestrel_wall::model::Bookmark| Action::Release {
            id: b.id,
            generation: b.generation.unwrap(),
            activation: b.activation.unwrap(),
        };
        // Viewer A leaves the confirmation open. B releases the same
        // bookmark and then protects it again before A responds.
        let pending = release(&first);
        assert_eq!(send(release(&read()?))?, Answer::Saved);
        assert_eq!(
            send(Action::Protect {
                id: first.id,
                generation: first.generation.unwrap(),
            })?,
            Answer::Saved
        );
        let second = read()?;
        assert_eq!(first.id, second.id);
        assert_eq!(first.generation, second.generation);
        assert_ne!(first.activation, second.activation);
        assert_eq!(send(pending)?, Answer::HoldChanged);
        assert_eq!(read()?.activation, second.activation);
        assert!(read()?.protected);
        assert_eq!(read()?.pinned, 2);
        assert_eq!(send(release(&second))?, Answer::Saved);
        assert_eq!(read()?.pinned, 0);
        Ok(())
    }

    #[test]
    fn interrupted_activation_upgrade_preserves_legacy_pins_and_retries_atomically() -> Result<()> {
        let (_temp, store, db, cfg) = fixture()?;
        let original = notebook_generation(&db)?;
        db.execute_batch(
            "DROP TABLE kestrel_hold_tokens;
             INSERT INTO kestrel_bookmarks VALUES(1,'a','Legacy',7,20,1);
             INSERT INTO kestrel_protected VALUES('a1',1);",
        )?;
        schema(&db)?;
        db.execute_batch(
            "CREATE TEMP TRIGGER interrupt BEFORE INSERT ON kestrel_protected
                            BEGIN SELECT RAISE(ABORT,'test interruption'); END",
        )?;
        assert!(repair(&db).is_err());
        assert_eq!(notebook_generation(&db)?, original);
        assert!(activation(&db, 1)?.is_none());
        let count = || {
            db.query_row("SELECT COUNT(*) FROM kestrel_protected", [], |r| {
                r.get::<_, i64>(0)
            })
        };
        assert_eq!(count()?, 1);
        db.execute_batch("DROP TRIGGER interrupt")?;
        repair(&db)?;
        assert_ne!(notebook_generation(&db)?, original);
        assert_eq!(count()?, 2);
        let current = release(&db, 1)?;
        // Triggers must not silently resurrect a token after pin removal.
        db.execute_batch(
            "CREATE TEMP TRIGGER restore_token AFTER DELETE ON kestrel_hold_tokens
            BEGIN INSERT INTO kestrel_hold_tokens VALUES(OLD.bookmark_id,randomblob(16)); END",
        )?;
        assert!(edit(&db, &cfg, &store, current.clone(), false).is_err());
        assert_eq!(release(&db, 1)?, current);
        assert_eq!(count()?, 2);
        db.execute_batch("DROP TRIGGER restore_token")?;
        assert_eq!(edit(&db, &cfg, &store, current, false)?, Answer::Saved);
        assert_eq!(count()?, 0);
        Ok(())
    }

    #[test]
    fn confirmations_cannot_cross_a_catalog_replacement() -> Result<()> {
        use kestrel_wall::{activity::desk::change, model::Archive};
        let (_temp, store, db, cfg) = fixture()?;
        let create = pin(&db);
        let (generation, empty) = Archive::motion_reader(&cfg)?.bookmark_snapshot(&cfg.camera)?;
        assert!(empty.is_empty());
        assert_eq!(generation, Some(notebook_generation(&db)?));
        assert_eq!(edit(&db, &cfg, &store, pin(&db), false)?, Answer::Saved);
        let mut plain = pin(&db);
        if let Action::Bookmark { protect, .. } = &mut plain {
            *protect = false;
        }
        assert_eq!(edit(&db, &cfg, &store, plain, false)?, Answer::Saved);
        let read = || Archive::motion_reader(&cfg)?.bookmarks(&cfg.camera);
        let before = read()?;
        let release = Action::Release {
            id: before[1].id,
            generation: before[1].generation.unwrap(),
            activation: before[1].activation.unwrap(),
        };
        let protect = Action::Protect {
            id: before[0].id,
            generation: before[0].generation.unwrap(),
        };
        let remove = Action::Remove {
            id: before[0].id,
            generation: before[0].generation.unwrap(),
        };
        drop(db);
        // Copy the entire index, including every bookmark id, title, time and
        // saved stamp. Only the recorder startup distinguishes this copy.
        let index = store.media.join("index.db");
        let copy = store.media.join("copy.db");
        std::fs::copy(&index, &copy)?;
        std::fs::rename(copy, &index)?;
        let db = store.open_index()?;
        tables(&db)?;
        let mut control = Control::new(&db, &cfg);
        let mut send = |action: Action| -> Result<Answer> {
            let profile = cfg.clone();
            let request = std::thread::spawn(move || change(&profile, &action));
            let deadline = Instant::now() + Duration::from_secs(2);
            while !request.is_finished() && Instant::now() < deadline {
                control.tick(&db, &store, &cfg);
                std::thread::sleep(Duration::from_millis(2));
            }
            request.join().unwrap()
        };
        assert_eq!(send(create)?, Answer::Changed);
        assert_eq!(send(release)?, Answer::Changed);
        assert_eq!(send(protect)?, Answer::Changed);
        assert_eq!(send(remove)?, Answer::Changed);
        let current = read()?;
        assert_eq!(current.len(), 2);
        assert_ne!(current[1].generation, before[1].generation);
        assert!(current[1].protected);
        assert_eq!(current[1].pinned, 2);
        assert_eq!(
            send(Action::Release {
                id: current[1].id,
                generation: current[1].generation.unwrap(),
                activation: current[1].activation.unwrap(),
            })?,
            Answer::Saved
        );
        assert_eq!(
            send(Action::Remove {
                id: current[0].id,
                generation: current[0].generation.unwrap()
            })?,
            Answer::Saved
        );
        let remaining = read()?;
        assert_eq!(remaining.len(), 1);
        assert!(!remaining[0].protected);
        assert_eq!(remaining[0].pinned, 0);
        Ok(())
    }

    #[test]
    fn ranges_are_half_open_and_each_bookmark_holds_its_own_files() -> Result<()> {
        let (_temp, store, db, cfg) = fixture()?;
        for _ in 0..2 {
            assert_eq!(edit(&db, &cfg, &store, pin(&db), false)?, Answer::Saved);
        }
        let count = || {
            db.query_row("SELECT COUNT(*) FROM kestrel_protected", [], |r| {
                r.get::<_, u32>(0)
            })
        };
        assert_eq!(count()?, 4);
        assert_eq!(
            edit(
                &db,
                &cfg,
                &store,
                Action::Remove {
                    id: 1,
                    generation: notebook_generation(&db)?
                },
                false
            )?,
            Answer::Missing
        );
        assert_eq!(
            edit(&db, &cfg, &store, release(&db, 1)?, false)?,
            Answer::Saved
        );
        assert_eq!(
            edit(
                &db,
                &cfg,
                &store,
                Action::Remove {
                    id: 1,
                    generation: notebook_generation(&db)?
                },
                false
            )?,
            Answer::Saved
        );
        assert_eq!(count()?, 2);
        Ok(())
    }
    #[test]
    fn restored_case_folding_cannot_pin_a_different_camera() -> Result<()> {
        let (_temp, store, db, cfg) = fixture()?;
        assert_eq!(edit(&db, &cfg, &store, pin(&db), false)?, Answer::Saved);
        let token = activation(&db, 1)?.unwrap();
        db.execute_batch(
            "ALTER TABLE recordings RENAME TO original;
             CREATE TABLE recordings(path TEXT PRIMARY KEY, camera TEXT COLLATE NOCASE,
                start_time, end_time, bytes);
             INSERT INTO recordings SELECT * FROM original;
             DROP TABLE original;",
        )?;
        let pinned = |path: &str| -> Result<bool> {
            Ok(db
                .prepare("SELECT 1 FROM kestrel_protected WHERE path=?1")?
                .exists([path])?)
        };
        for (camera, path) in [("a", "same"), ("A", "different")] {
            let tx = db.unchecked_transaction()?;
            let holds = PublicationHolds::capture(&tx, camera, 8., 9.)?;
            tx.execute("INSERT INTO recordings VALUES(?1,?2,8,9,4)", (path, camera))?;
            holds.pin(&tx, path)?;
            tx.commit()?;
            assert_eq!(pinned(path)?, camera == "a", "publication of {path}");
        }
        db.execute("DELETE FROM kestrel_protected", [])?;
        repair(&db)?;
        assert!(pinned("same")?);
        assert!(!pinned("different")?);
        assert_eq!(activation(&db, 1)?, Some(token));
        Ok(())
    }

    #[test]
    fn ambiguous_protection_flags_block_expiry_without_authorizing_restore() -> Result<()> {
        let (_temp, store, db, _) = fixture()?;
        let stage = store.media.join("continuous-a-1-00000001.part");
        std::fs::write(&stage, b"clip")?;
        crate::continuous::Stage::open(&store, "a", &stage)?.publish(&db, &store, 8., 9.)?;
        let file = stage.with_extension("mp4");
        let indexed: String =
            db.query_one("SELECT path FROM kestrel_continuous_clips", [], |row| {
                row.get(0)
            })?;
        let path = indexed.as_str();
        db.execute_batch("INSERT INTO kestrel_bookmarks VALUES(1,'a','Door',7,20,2)")?;
        repair(&db)?;
        let expire = || crate::continuous::expire(&db, &store, "a", 100.);
        let visible: bool =
            db.query_one("SELECT protected FROM kestrel_bookmarks", [], |r| r.get(0))?;
        assert!(visible);
        assert_eq!(expire()?.removed_bytes, 0);
        assert_eq!(std::fs::read(&file)?, b"clip");
        let tx = db.unchecked_transaction()?;
        assert!(!crate::events::unheld(&tx, path)?);
        crate::events::index_retention_paths(&tx)?;
        assert!(!crate::events::unheld(&tx, path)?);
        tx.execute("INSERT INTO kestrel_protected VALUES(?1,1)", [path])?;
        assert!(!crate::events::active_hold(&tx, path)?);
        tx.execute("DELETE FROM kestrel_protected WHERE path=?1", [path])?;
        tx.execute("UPDATE kestrel_bookmarks SET protected=0", [])?;
        assert!(crate::events::unheld(&tx, path)?);
        tx.commit()?;
        assert_eq!(expire()?.removed_bytes, 4);
        assert!(!file.exists());
        Ok(())
    }

    #[test]
    fn releasing_a_bookmark_cannot_unpin_footage_outside_its_range() -> Result<()> {
        let (_temp, store, db, cfg) = fixture()?;
        assert_eq!(edit(&db, &cfg, &store, pin(&db), false)?, Answer::Saved);
        let stage = store.media.join("continuous-a-1-00000001.part");
        std::fs::write(&stage, b"clip")?;
        crate::continuous::Stage::open(&store, "a", &stage)?.publish(&db, &store, 20., 21.)?;
        let file = stage.with_extension("mp4");
        db.execute_batch(
            "INSERT INTO kestrel_protected SELECT path,1 FROM kestrel_continuous_clips;",
        )?;
        let expire = || crate::continuous::expire(&db, &store, "a", 100.);
        assert_eq!(expire()?.removed_bytes, 0);
        let release = release(&db, 1)?;
        let result = edit(&db, &cfg, &store, release, false);
        assert_eq!(expire()?.removed_bytes, 0, "release returned {result:?}");
        assert_eq!(std::fs::read(&file)?, b"clip");
        assert!(result.is_err());
        let repaired = db.execute(
            "DELETE FROM kestrel_protected WHERE path IN (SELECT path FROM kestrel_continuous_clips)",
            [],
        )?;
        assert_eq!(repaired, 1);
        assert_eq!(expire()?.removed_bytes, 4);
        assert!(!file.exists());
        Ok(())
    }

    #[test]
    fn releasing_a_bookmark_requires_exact_recording_ownership() -> Result<()> {
        let (_temp, store, db, cfg) = fixture()?;
        assert_eq!(edit(&db, &cfg, &store, pin(&db), false)?, Answer::Saved);
        db.execute_batch(
            "ALTER TABLE recordings RENAME TO original;
             CREATE TABLE recordings(path TEXT PRIMARY KEY COLLATE NOCASE, camera TEXT COLLATE NOCASE,
                start_time, end_time, bytes);
             INSERT INTO recordings SELECT * FROM original;
             INSERT INTO recordings VALUES('case','A',8,9,4),('early','a',6,7,4),
                ('empty','a',8,8,4),('invalid','a',8,'later',4);
             DROP TABLE original;",
        )?;
        let release_hold = || {
            let release = release(&db, 1)?;
            edit(&db, &cfg, &store, release, false)
        };
        for path in [
            "case", "other", "A1", "missing", "early", "empty", "invalid",
        ] {
            db.execute("INSERT INTO kestrel_protected VALUES(?1,1)", [path])?;
            assert!(release_hold().is_err(), "released {path}");
            assert!(db
                .prepare(
                    "SELECT 1 FROM kestrel_bookmarks WHERE id=1 AND protected=1
                     AND (SELECT COUNT(*) FROM kestrel_protected WHERE bookmark_id=1)=3",
                )?
                .exists([])?);
            assert_eq!(
                db.execute("DELETE FROM kestrel_protected WHERE path=?1", [path])?,
                1
            );
        }
        assert_eq!(release_hold()?, Answer::Saved);
        Ok(())
    }

    #[test]
    fn releasing_a_new_bookmark_preserves_a_standalone_pin() -> Result<()> {
        let (_temp, store, db, cfg) = fixture()?;
        let stage = store.media.join("continuous-a-1-00000001.part");
        std::fs::write(&stage, b"clip")?;
        crate::continuous::Stage::open(&store, "a", &stage)?.publish(&db, &store, 8., 9.)?;
        let file = stage.with_extension("mp4");
        db.execute_batch(
            "INSERT INTO kestrel_protected SELECT path,1 FROM kestrel_continuous_clips;",
        )?;
        let expire = || crate::continuous::expire(&db, &store, "a", 100.);
        assert_eq!(expire()?.removed_bytes, 0);
        assert_eq!(edit(&db, &cfg, &store, pin(&db), false)?, Answer::Saved);
        let id = db.query_one("SELECT id FROM kestrel_bookmarks", [], |r| r.get(0))?;
        let release = release(&db, id)?;
        assert_eq!(edit(&db, &cfg, &store, release, false)?, Answer::Saved);
        assert_eq!(expire()?.removed_bytes, 0);
        assert_eq!(std::fs::read(&file)?, b"clip");
        assert_eq!(
            db.execute("DELETE FROM kestrel_protected WHERE bookmark_id=1", [])?,
            1
        );
        assert_eq!(expire()?.removed_bytes, 4);
        assert!(!file.exists());
        Ok(())
    }

    #[test]
    fn standalone_pins_do_not_rewind_the_bookmark_sequence() -> Result<()> {
        let (_temp, store, db, cfg) = fixture()?;
        db.execute_batch(
            "INSERT INTO kestrel_bookmarks VALUES(10,'a','Old',1,9,0);
             DELETE FROM kestrel_bookmarks;
             INSERT INTO kestrel_protected VALUES('other',1),('far',9223372036854775807);",
        )?;
        assert_eq!(edit(&db, &cfg, &store, pin(&db), false)?, Answer::Saved);
        let id: i64 = db.query_one("SELECT id FROM kestrel_bookmarks", [], |r| r.get(0))?;
        assert_eq!(id, 11);
        Ok(())
    }

    #[test]
    fn restored_bookmark_collation_cannot_hide_a_changed_camera_or_title() -> Result<()> {
        let (_temp, store, db, cfg) = fixture()?;
        db.execute_batch(
            "DROP TABLE kestrel_bookmarks;
             CREATE TABLE kestrel_bookmarks(
                id INTEGER PRIMARY KEY AUTOINCREMENT, camera TEXT COLLATE NOCASE,
                title TEXT COLLATE NOCASE, start_time REAL, end_time REAL, protected INTEGER);
             INSERT INTO recordings VALUES('different','A',8,9,4);",
        )?;
        for change in ["title='DOOR'", "camera='A'"] {
            db.execute_batch(&format!(
                "CREATE TRIGGER rewrite AFTER INSERT ON kestrel_bookmarks BEGIN
                 UPDATE kestrel_bookmarks SET {change} WHERE id=NEW.id; END"
            ))?;
            let result = edit(&db, &cfg, &store, pin(&db), false);
            assert!(result.is_err(), "{change} returned {result:?}");
            assert!(!db.prepare("SELECT 1 FROM kestrel_bookmarks")?.exists([])?);
            assert!(!db.prepare("SELECT 1 FROM kestrel_protected")?.exists([])?);
            db.execute_batch("DROP TRIGGER rewrite")?;
        }
        assert_eq!(edit(&db, &cfg, &store, pin(&db), false)?, Answer::Saved);
        let paths = db
            .prepare("SELECT path FROM kestrel_protected ORDER BY path")?
            .query_map([], |r| r.get::<_, String>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        assert_eq!(paths, ["a1", "a2"]);
        Ok(())
    }

    #[test]
    fn repair_preserves_preexisting_holds_even_when_insert_triggers_change_the_flags() -> Result<()>
    {
        let (_temp, _store, db, _cfg) = fixture()?;
        db.execute_batch(
            "INSERT INTO kestrel_bookmarks VALUES(1,'a','First',1,10,1),(2,'a','Second',10,20,1);
            INSERT INTO kestrel_protected VALUES('a1',1);
            CREATE TEMP TRIGGER remove_holds AFTER INSERT ON kestrel_protected BEGIN
               DELETE FROM kestrel_protected;
               UPDATE kestrel_bookmarks SET protected=0;
            END",
        )?;
        assert!(repair(&db).is_err());
        assert_eq!(
            db.query_one("SELECT sum(protected) FROM kestrel_bookmarks", [], |r| {
                r.get::<_, usize>(0)
            })?,
            2
        );
        assert_eq!(
            db.query_one("SELECT path FROM kestrel_protected", [], |r| r
                .get::<_, String>(0))?,
            "a1"
        );
        db.execute_batch("DROP TRIGGER remove_holds")?;
        repair(&db)?;
        assert_eq!(
            db.query_one("SELECT count(*) FROM kestrel_protected", [], |r| r
                .get::<_, usize>(0))?,
            2
        );
        Ok(())
    }

    #[test]
    fn new_or_enabled_hold_cannot_displace_an_existing_sibling_pin() -> Result<()> {
        for enable in [false, true] {
            let (_temp, store, db, cfg) = fixture()?;
            let apply = |command| edit(&db, &cfg, &store, command, false);
            assert_eq!(apply(pin(&db))?, Answer::Saved);
            if enable {
                db.execute_batch("INSERT INTO kestrel_bookmarks VALUES(2,'a','Second',8,9,0)")?;
            }
            let generation = notebook_generation(&db)?;
            let add = || {
                if enable {
                    Action::Protect { id: 2, generation }
                } else {
                    pin(&db)
                }
            };
            db.execute_batch(
                "CREATE TEMP TRIGGER lose_pin AFTER INSERT ON kestrel_protected
                 WHEN NEW.bookmark_id=2 BEGIN DELETE FROM kestrel_protected
                 WHERE bookmark_id=1 AND path=NEW.path; END;",
            )?;
            assert!(apply(add()).is_err());
            assert_eq!(
                db.query_one(
                    "SELECT COUNT(*) FROM kestrel_protected WHERE bookmark_id=1",
                    [],
                    |r| r.get::<_, usize>(0)
                )?,
                2
            );
            assert_eq!(
                db.query_one(
                    "SELECT COUNT(*) FROM kestrel_bookmarks WHERE protected=1",
                    [],
                    |r| r.get::<_, usize>(0)
                )?,
                1
            );
            db.execute_batch("DROP TRIGGER lose_pin")?;
            assert_eq!(apply(add())?, Answer::Saved);
            assert_eq!(apply(release(&db, 2)?)?, Answer::Saved);
        }
        Ok(())
    }

    #[test]
    fn a_trigger_cannot_erase_or_replace_a_new_pin() -> Result<()> {
        for effect in [
            "DELETE FROM kestrel_protected WHERE path='a1'",
            "UPDATE kestrel_protected SET path='a3' WHERE path='a1'",
            "UPDATE kestrel_bookmarks SET protected=0",
            "UPDATE kestrel_bookmarks SET end_time=99",
            "UPDATE kestrel_bookmarks SET title='renamed'",
            "UPDATE recordings SET start_time=19 WHERE path='a3'",
        ] {
            let (_temp, store, db, cfg) = fixture()?;
            db.execute_batch(&format!(
                "CREATE TEMP TRIGGER disrupt AFTER INSERT ON kestrel_protected BEGIN {effect}; END"
            ))?;
            assert!(edit(&db, &cfg, &store, pin(&db), false).is_err());
            assert_eq!(
                db.query_row("SELECT COUNT(*) FROM kestrel_bookmarks", [], |r| r
                    .get::<_, usize>(0))?,
                0
            );
        }
        Ok(())
    }

    #[test]
    fn recreated_bookmark_is_not_a_successful_removal() -> Result<()> {
        let (_temp, store, db, cfg) = fixture()?;
        let apply = |command| edit(&db, &cfg, &store, command, false);
        assert_eq!(apply(pin(&db))?, Answer::Saved);
        assert_eq!(apply(release(&db, 1)?)?, Answer::Saved);
        db.execute_batch("CREATE TEMP TRIGGER restore AFTER DELETE ON kestrel_bookmarks
            BEGIN INSERT INTO kestrel_bookmarks VALUES (OLD.id,OLD.camera,OLD.title,OLD.start_time,OLD.end_time,OLD.protected); END;")?;
        assert!(apply(Action::Remove {
            id: 1,
            generation: notebook_generation(&db)?
        })
        .is_err());
        db.execute_batch("DROP TRIGGER restore")?;
        assert_eq!(
            apply(Action::Remove {
                id: 1,
                generation: notebook_generation(&db)?
            })?,
            Answer::Saved
        );
        assert_eq!(
            apply(Action::Remove {
                id: 1,
                generation: notebook_generation(&db)?
            })?,
            Answer::Missing
        );
        Ok(())
    }

    #[test]
    fn catalog_replacement_during_a_desk_edit_rolls_back_before_reply() -> Result<()> {
        let (_temp, store, mut db, mut cfg) = fixture()?;
        cfg.motion_only = true;
        db.execute_batch(kestrel_wall::model::MARKED_ORIGINS)?;
        let replacement = store.media.join("replacement.db");
        let index = store.media.join("index.db");
        Connection::open(&replacement)?.execute_batch("CREATE TABLE unrelated(value);")?;
        let before = std::fs::read(&replacement)?;
        store.verify_catalog(&cfg, &db)?;
        let (from, to) = (replacement.clone(), index.clone());
        db.update_hook(Some(move |_, _: &str, table: &str, _| {
            if table == "kestrel_classifiers" {
                let _ = std::fs::rename(&from, &to);
            }
        }))?;
        let apply = |camera| {
            edit(
                &db,
                &cfg,
                &store,
                Action::Classify {
                    camera,
                    threshold: Some(65),
                },
                true,
            )
        };
        let changed = apply(0);
        assert!(!replacement.exists());
        assert!(changed.is_err());
        assert!(apply(usize::MAX).is_err());
        assert_eq!(
            db.query_row("SELECT COUNT(*) FROM kestrel_classifiers", [], |r| r
                .get::<_, usize>(0))?,
            0
        );
        assert_eq!(std::fs::read(index)?, before);
        Ok(())
    }

    #[test]
    fn committed_classifier_takes_effect_before_reply_even_when_rereads_fail() -> Result<()> {
        use rusqlite::hooks::{AuthAction, AuthContext, Authorization};
        use std::sync::{
            atomic::{AtomicBool, Ordering},
            Arc,
        };
        let (_temp, store, mut db, mut cfg) = fixture()?;
        cfg.motion_only = true;
        let mut other = cfg.camera[0].clone();
        other.id = "b".into();
        cfg.camera.push(other);
        db.execute_batch(kestrel_wall::model::MARKED_ORIGINS)?;
        db.execute(
            "INSERT INTO kestrel_classifiers(camera,source,threshold) VALUES ('b',?1,49)",
            [stream_identity(&cfg.camera[1])],
        )?;
        let mut objects = Objects::new(&db, &cfg);
        let set = |db: &Connection, objects: &mut Objects, threshold| {
            apply_edit(
                db,
                &cfg,
                &store,
                Action::Classify {
                    camera: 0,
                    threshold,
                },
                true,
                objects,
            )
        };
        let committed = Arc::new(AtomicBool::new(false));
        let flag = committed.clone();
        db.commit_hook(Some(move || {
            flag.store(true, Ordering::SeqCst);
            false
        }))?;
        let flag = committed.clone();
        db.authorizer(Some(move |ctx: AuthContext<'_>| {
            if flag.load(Ordering::SeqCst)
                && matches!(
                    ctx.action,
                    AuthAction::Read {
                        table_name: "kestrel_classifiers",
                        ..
                    }
                )
            {
                Authorization::Deny
            } else {
                Authorization::Allow
            }
        }))?;
        assert_eq!(set(&db, &mut objects, Some(55))?, Answer::Saved);
        assert!(db
            .prepare("SELECT threshold FROM kestrel_classifiers")
            .is_err());
        assert_eq!(objects.threshold("a"), Some(55));
        assert_eq!(objects.threshold("b"), Some(49));

        committed.store(false, Ordering::SeqCst);
        db.commit_hook(Some(|| true))?;
        assert!(set(&db, &mut objects, Some(75)).is_err());
        assert_eq!(objects.threshold("a"), Some(55));
        assert_eq!(objects.threshold("b"), Some(49));
        db.commit_hook(Some(|| false))?;
        assert_eq!(set(&db, &mut objects, None)?, Answer::Saved);
        assert_eq!(objects.threshold("a"), None);
        assert_eq!(objects.threshold("b"), Some(49));
        Ok(())
    }

    #[test]
    fn classifier_saves_require_the_submitted_binding_and_threshold() -> Result<()> {
        let (_temp, store, db, mut cfg) = fixture()?;
        cfg.motion_only = true;
        db.execute_batch(kestrel_wall::model::MARKED_ORIGINS)?;
        let classify = |threshold| {
            edit(
                &db,
                &cfg,
                &store,
                Action::Classify {
                    camera: 0,
                    threshold,
                },
                true,
            )
        };
        for effect in ["BEFORE INSERT ON kestrel_classifiers BEGIN SELECT RAISE(IGNORE); END",
          "AFTER INSERT ON kestrel_classifiers BEGIN UPDATE kestrel_classifiers SET source='changed'; END",
          "AFTER INSERT ON kestrel_classifiers BEGIN UPDATE kestrel_classifiers SET threshold=90; END"] {
            db.execute_batch(&format!("CREATE TEMP TRIGGER alter_policy {effect};"))?;
            assert!(classify(Some(60)).is_err());
            db.execute_batch("DROP TRIGGER alter_policy;")?;
        }
        assert_eq!(classify(Some(60))?, Answer::Saved);
        db.execute_batch("UPDATE kestrel_classifiers SET status='Ready',last_seen=42;")?;
        let last = || {
            db.query_row(
                "SELECT status,last_seen FROM kestrel_classifiers",
                [],
                |row| Ok((row.get::<_, String>(0)?, row.get::<_, Option<f64>>(1)?)),
            )
        };
        assert_eq!(classify(Some(60))?, Answer::Saved);
        assert_eq!(last()?, ("Ready".to_owned(), Some(42.)));
        assert_eq!(classify(Some(61))?, Answer::Saved);
        assert_eq!(last()?, ("Waiting for motion".to_owned(), None));
        db.execute_batch("CREATE TEMP TRIGGER ignore_disable BEFORE DELETE ON kestrel_classifiers BEGIN SELECT RAISE(IGNORE); END;")?;
        assert!(classify(None).is_err());
        db.execute_batch("DROP TRIGGER ignore_disable")?;
        assert_eq!(classify(None)?, Answer::Saved);
        assert_eq!(classify(None)?, Answer::Saved);
        Ok(())
    }

    #[test]
    fn classifier_requires_motion_samples_but_an_old_policy_can_always_be_disabled() -> Result<()> {
        let (_temp, store, db, mut cfg) = fixture()?;
        cfg.motion_only = true;
        let configure = |threshold| {
            edit(
                &db,
                &cfg,
                &store,
                Action::Classify {
                    camera: 0,
                    threshold,
                },
                true,
            )
        };
        db.execute_batch(
            "CREATE TABLE motion_origins(
            path TEXT PRIMARY KEY, source TEXT NOT NULL);
             CREATE TABLE audit(path,source);
             CREATE TRIGGER binding AFTER INSERT ON motion_origins
             BEGIN INSERT INTO audit SELECT * FROM motion_origins; END;",
        )?;
        let reply = configure(Some(55))?;
        assert!(reply.message().contains("archive"), "{reply:?}");
        let read = || kestrel_wall::model::Archive::motion_reader(&cfg)?.classifier(&cfg.camera[0]);
        assert!(read()?.is_none());
        db.execute(
            "INSERT INTO kestrel_classifiers(camera,source,threshold,status,last_seen)
             VALUES('a',?1,60,'GPU active',123)",
            [stream_identity(&cfg.camera[0])],
        )?;
        let policy = read()?.unwrap();
        assert_eq!(policy.status, reply.message());
        assert_eq!(policy.last_seen, None);
        assert_eq!(configure(None)?, Answer::Saved);
        assert!(read()?.is_none());
        db.execute_batch("INSERT INTO motion_origins VALUES('clip','source')")?;
        assert_eq!(
            db.query_row("SELECT path FROM audit", [], |r| r.get::<_, String>(0))?,
            "clip"
        );
        db.execute_batch("ALTER TABLE motion_origins ADD COLUMN kestrel_trigger_ms TEXT")?;
        assert_eq!(configure(Some(55))?, reply);
        Ok(())
    }

    #[test]
    fn suppressed_protection_changes_roll_back_the_entire_edit() -> Result<()> {
        let cases = [
            (
                false,
                "AFTER DELETE ON kestrel_protected WHEN OLD.bookmark_id=1 BEGIN
                 DELETE FROM kestrel_protected WHERE bookmark_id=2 AND path=OLD.path; END",
            ),
            (
                false,
                "AFTER UPDATE ON kestrel_bookmarks WHEN NEW.id=1 BEGIN
                 UPDATE kestrel_protected SET path='other' WHERE bookmark_id=2 AND path='a1'; END",
            ),
            (
                false,
                "BEFORE DELETE ON kestrel_protected BEGIN SELECT RAISE(IGNORE); END",
            ),
            (
                false,
                "BEFORE UPDATE ON kestrel_bookmarks BEGIN SELECT RAISE(IGNORE); END",
            ),
            (
                true,
                "AFTER UPDATE ON kestrel_bookmarks BEGIN UPDATE recordings SET start_time=19 WHERE path='a3'; END",
            ),
            (
                true,
                "BEFORE UPDATE ON kestrel_bookmarks BEGIN SELECT RAISE(IGNORE); END",
            ),
            (
                true,
                "AFTER INSERT ON kestrel_protected BEGIN
                 DELETE FROM kestrel_protected WHERE path='a1' AND bookmark_id=1; END",
            ),
            (
                true,
                "AFTER UPDATE ON kestrel_bookmarks BEGIN
                 DELETE FROM kestrel_protected WHERE path='a1' AND bookmark_id=1; END",
            ),
        ];
        for (enable, trigger) in cases {
            let (_temp, store, db, cfg) = fixture()?;
            let toggle = |protect| {
                edit(
                    &db,
                    &cfg,
                    &store,
                    if protect {
                        Action::Protect {
                            id: 1,
                            generation: notebook_generation(&db)?,
                        }
                    } else {
                        release(&db, 1)?
                    },
                    false,
                )
            };
            let state = || {
                db.query_row(
                    "SELECT protected,
                (SELECT COUNT(*) FROM kestrel_protected WHERE bookmark_id=1),
                (SELECT COUNT(*) FROM kestrel_protected WHERE bookmark_id=2)
                FROM kestrel_bookmarks WHERE id=1",
                    [],
                    |r| {
                        Ok((
                            r.get::<_, bool>(0)?,
                            r.get::<_, usize>(1)?,
                            r.get::<_, usize>(2)?,
                        ))
                    },
                )
            };
            assert_eq!(edit(&db, &cfg, &store, pin(&db), false)?, Answer::Saved);
            assert_eq!(edit(&db, &cfg, &store, pin(&db), false)?, Answer::Saved);
            if enable {
                assert_eq!(toggle(false)?, Answer::Saved);
            }
            let initial = state()?;
            db.execute_batch(&format!("CREATE TEMP TRIGGER disrupt {trigger}"))?;
            assert!(toggle(enable).is_err());
            assert_eq!(state()?, initial);
            db.execute_batch("DROP TRIGGER disrupt")?;
            assert_eq!(toggle(enable)?, Answer::Saved);
            assert_eq!(state()?, (enable, if enable { 2 } else { 0 }, 2));
        }
        Ok(())
    }

    #[test]
    fn repeated_action_repairs_missing_or_lingering_pins() -> Result<()> {
        let (_temp, store, db, cfg) = fixture()?;
        let toggle = |protect| {
            edit(
                &db,
                &cfg,
                &store,
                if protect {
                    Action::Protect {
                        id: 1,
                        generation: notebook_generation(&db)?,
                    }
                } else {
                    release(&db, 1)?
                },
                false,
            )
        };
        assert_eq!(edit(&db, &cfg, &store, pin(&db), false)?, Answer::Saved);
        db.execute("DELETE FROM kestrel_protected WHERE path='a1'", [])?;
        assert_eq!(toggle(true)?, Answer::Saved);
        assert_eq!(
            db.query_row("SELECT COUNT(*) FROM kestrel_protected", [], |r| r
                .get::<_, usize>(0))?,
            2
        );
        db.execute("UPDATE kestrel_bookmarks SET protected=0", [])?;
        assert_eq!(toggle(false)?, Answer::Saved);
        assert_eq!(
            db.query_row("SELECT COUNT(*) FROM kestrel_protected", [], |r| r
                .get::<_, usize>(0))?,
            0
        );
        Ok(())
    }

    #[test]
    fn desktop_recovers_after_a_listener_collision() -> Result<()> {
        let (_temp, store, db, cfg) = fixture()?;
        let occupied = Desk::listen(&cfg)?;
        let mut control = Control::new(&db, &cfg);
        assert!(control.desk.is_none());
        control.tick(&db, &store, &cfg);
        assert!(control.desk.is_none());
        drop(occupied);
        control.retry_at = Instant::now();
        control.tick(&db, &store, &cfg);
        assert!(control.desk.is_some());
        Ok(())
    }

    #[test]
    fn a_restored_continuous_claim_expires_only_after_the_last_verified_hold() -> Result<()> {
        let (_temp, store, db, cfg) = fixture()?;
        let stage = store.media.join("continuous-a-1-00000001.part");
        std::fs::write(&stage, b"clip")?;
        crate::continuous::Stage::open(&store, "a", &stage)?.publish(&db, &store, 8., 9.)?;
        let file = stage.with_extension("mp4");
        let apply = |command| edit(&db, &cfg, &store, command, false);
        assert_eq!(apply(pin(&db))?, Answer::Saved);
        db.execute_batch(
            "UPDATE kestrel_continuous_clips SET state=2;
               INSERT INTO kestrel_bookmarks VALUES(2,'a','Observe',8,9,0)",
        )?;
        let generation = notebook_generation(&db)?;
        let protect = || Action::Protect { id: 2, generation };
        let held = stage.with_extension("moved");
        std::fs::rename(&file, &held)?;
        for disputed in [false, true] {
            if disputed {
                std::fs::write(&file, b"fake")?;
            }
            assert_eq!(apply(pin(&db))?, Answer::Missing);
            assert_eq!(apply(protect())?, Answer::Missing);
        }
        std::fs::remove_file(&file)?;
        std::fs::rename(&held, &file)?;
        assert_eq!(apply(protect())?, Answer::Saved);
        assert_eq!(apply(pin(&db))?, Answer::Saved);
        let mut sweep = crate::continuous::Sweep::default();
        for id in 1..=3 {
            assert_eq!(apply(release(&db, id)?)?, Answer::Saved);
            let removed = sweep.retry(&db, &store, |_| false)?.removed_bytes;
            if id != 3 {
                assert_eq!(removed, 0);
                assert_eq!(
                    db.query_one("SELECT state FROM kestrel_continuous_clips", [], |r| r
                        .get::<_, usize>(0))?,
                    2
                );
                assert_eq!(std::fs::read(&file)?, b"clip");
            } else {
                assert_eq!(removed, 4);
                assert!(!file.exists());
            }
        }
        Ok(())
    }

    #[test]
    fn only_restored_originals_can_be_protected_after_a_dispute() -> Result<()> {
        let (_temp, store, db, cfg) = fixture()?;
        let path = store.media.join("continuous-a-1-00000001.part");
        std::fs::write(&path, b"clip")?;
        crate::continuous::Stage::open(&store, "a", &path)?.publish(&db, &store, 8., 9.)?;
        let file = path.with_extension("mp4");
        let time = file.metadata()?.modified()?;
        db.execute("UPDATE kestrel_continuous_clips SET state=2", [])?;
        assert_eq!(edit(&db, &cfg, &store, pin(&db), false)?, Answer::Missing);
        db.execute("UPDATE kestrel_continuous_clips SET state=3", [])?;
        for (bytes, answer) in [(b"swap", Answer::Missing), (b"clip", Answer::Saved)] {
            std::fs::write(&file, bytes)?;
            std::fs::File::open(&file)?.set_modified(time)?;
            assert_eq!(edit(&db, &cfg, &store, pin(&db), false)?, answer);
        }
        assert_eq!(
            db.query_row("SELECT COUNT(*) FROM kestrel_protected", [], |r| r
                .get::<_, usize>(0))?,
            3
        );
        Ok(())
    }
    #[test]
    fn no_partial_hold_of_retiring_clips() -> Result<()> {
        let (_temp, store, db, cfg) = fixture()?;
        db.execute("INSERT INTO motion_clips VALUES('a1',2)", [])?;
        assert_eq!(edit(&db, &cfg, &store, pin(&db), false)?, Answer::Missing);
        assert_eq!(
            db.query_row("SELECT COUNT(*) FROM kestrel_bookmarks", [], |r| r
                .get::<_, i32>(0))?,
            0
        );
        Ok(())
    }
}
