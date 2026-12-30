//! Journal motion clips separately. Retention can only touch files this writer
//! published and whose names, sizes, filesystem identities and contents still match.
use super::{motion::Segment, seal, store::PathKey, Camera, Config, Store};
use anyhow::{ensure, Context, Result};
use kestrel_wall::model::{stream_identity, MAX_MARKS, POSSIBLE_ALIAS};
use nix::{
    errno::Errno,
    fcntl::{renameat2, OFlag, RenameFlags, AT_FDCWD},
    unistd::Uid,
};
use rusqlite::{Connection, OptionalExtension, Transaction, TransactionBehavior};
use std::{
    cell::Cell,
    fs,
    io::{self, Seek},
    os::{
        fd::AsRawFd,
        unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt},
    },
    path::Path,
};

#[cfg(test)]
pub(super) fn prepare(db: &Connection, cfg: &Config, store: &Store, limit: u64) -> Result<u64> {
    prepare_index(db, cfg, store)?;
    Ok(limit.saturating_sub(replay(db, store, || false, || Ok(()))?))
}

// SQLite resolves table names without regard to ASCII case. A restore can
// change the spelling, but a view cannot prove that a journal or hold exists.
pub(super) fn has_table(db: &Connection, name: &str) -> Result<bool> {
    let table: Option<bool> = db
        .prepare_cached(
            "SELECT type='table' FROM main.sqlite_schema
             WHERE name COLLATE NOCASE=?1 AND type IN ('table','view')",
        )?
        .query_row([name], |r| r.get(0))
        .optional()?;
    ensure!(
        table != Some(false),
        "Invalid recording table. Preserving files"
    );
    Ok(table.is_some())
}

pub(super) fn prepare_index(db: &Connection, cfg: &Config, store: &Store) -> Result<()> {
    store.verify_catalog(cfg, db)?;
    let prepare = || -> Result<()> {
        // Leave no partial protection schema if an upgrade runs out of
        // pages. Reclaiming a legacy claim requires proving the old layout.
        let tx = Transaction::new_unchecked(db, TransactionBehavior::Immediate)?;
        super::desk::schema(&tx)?;
        tx.commit()?;
        super::desk::repair(db)?;
        // Completing a pending continuous publication can itself create
        // the retention journal and indexes. Include that work in the
        // disk-full retry, even when the desk schema already fits.
        super::continuous::recover_for(db, store, cfg.any_continuous())?;
        if cfg.any_motion() || has_table(db, "motion_clips")? {
            init(db)?;
        }
        Ok(())
    };
    if let Err(error) = prepare() {
        if !db.is_autocommit()
            || error
                .downcast_ref::<rusqlite::Error>()
                .and_then(rusqlite::Error::sqlite_error_code)
                != Some(rusqlite::ErrorCode::DiskFull)
        {
            return Err(error);
        }
        // Missing pins are not permission to expire anything. Only retry
        // existing claims with neither a pin nor a matching bookmark, with
        // both checked under the same writer lock as the actual removal.
        store.verify_catalog(cfg, db)?;
        super::desk::verify_activations(db)?;
        super::continuous::Sweep::reclaim(db, store)?;
        let mut claims = Interrupted {
            repairing: true,
            ..Interrupted::default()
        };
        loop {
            claims.retry(db, store, |_| false)?;
            if claims.next.is_none() {
                break;
            }
        }
        store.verify_catalog(cfg, db)?;
        prepare()?;
    }
    Ok(())
}

/// The journal belongs to the store, independent of the current recording
/// mode. Replay claims before the first budget check, yielding for desk
/// commands only between pages with no statement or writer lock held.
pub(super) fn replay(
    db: &Connection,
    store: &Store,
    stopped: impl Fn() -> bool,
    mut service: impl FnMut() -> Result<()>,
) -> Result<u64> {
    super::continuous::recover_expiry(db, store, &stopped, &mut service)?;
    if stopped() {
        return Ok(0);
    }
    let reserved = if has_table(db, "motion_clips")? {
        recover_serviced(db, store, &stopped, service)?
    } else {
        // A rebuilt index can lack the old journal. Leave a clean continuous
        // archive free of motion tables and still account for unknown copies.
        reserve_partials(store, None)?
    };
    if !stopped() {
        store.check_catalog(db)?;
        super::continuous::init_expiry(db)?;
    }
    if reserved != 0 {
        eprintln!("Preserved unindexed motion files. Reserving {reserved} bytes in the recording budget until the files are moved.");
    }
    Ok(reserved)
}

// Exact sqlite_schema definitions from the original journal and the later
// shared query. Preserve even the trailing space left by its empty filter.
const LEGACY_MOTION_VIEWS: [&str; 2] = [
    "CREATE VIEW motion_events AS
         WITH cuts AS (
            SELECT *, CASE WHEN start_time <= LAG(end_time) OVER
                (PARTITION BY camera ORDER BY start_time) + 1.0 THEN 0 ELSE 1 END AS new_event
            FROM motion_clips WHERE state=1
         ), numbered AS (
            SELECT *, SUM(new_event) OVER (PARTITION BY camera ORDER BY start_time) AS batch FROM cuts
         )
         SELECT camera, MIN(start_time) AS start_time, MAX(end_time) AS end_time
         FROM numbered GROUP BY camera,batch",
    "CREATE VIEW motion_events AS WITH cuts AS (
            SELECT camera,start_time,end_time, CASE WHEN start_time <= LAG(end_time) OVER
                (PARTITION BY camera ORDER BY start_time) + 1.0 THEN 0 ELSE 1 END AS new_event
            FROM motion_clips m WHERE state=1\x20
         ), numbered AS (
            SELECT *, SUM(new_event) OVER (PARTITION BY camera ORDER BY start_time) AS batch FROM cuts
         )
         SELECT camera, MIN(start_time) AS start_time, MAX(end_time) AS end_time
         FROM numbered GROUP BY camera,batch",
];

// SQLite omits IF NOT EXISTS from sqlite_schema. Adding the nullable
// column to our original table yields the exact same SQL as a new store.
const LEGACY_ORIGINS: &str = "CREATE TABLE motion_origins(
            path TEXT PRIMARY KEY, source TEXT NOT NULL)";
const ORIGINS: &str = kestrel_wall::model::MARKED_ORIGINS;

fn origins_schema(db: &Connection) -> rusqlite::Result<Option<String>> {
    db.prepare_cached(
        "SELECT sql FROM main.sqlite_schema
         WHERE name='motion_origins' COLLATE NOCASE AND type IN ('table','view')",
    )?
    .query_row([], |r| r.get(0))
    .optional()
}

fn init_protection(db: &Connection) -> Result<()> {
    db.execute_batch(
        "CREATE TABLE IF NOT EXISTS kestrel_protected(
        path TEXT NOT NULL, bookmark_id INTEGER NOT NULL,
        PRIMARY KEY(path,bookmark_id)) WITHOUT ROWID;",
    )?;
    Ok(())
}

// A pin can be lost independently of its bookmark, for example when
// publishing another clip in the same interval. Check the active range
// under the writer lock before either recorder can retire the original.
// The viewer reads any nonzero integer as protected. An ambiguous flag
// can veto expiry or low-space reclaim, but only 1 can authorize restore.
pub(super) fn protected(db: &Connection, path: &str) -> Result<bool> {
    if pinned(db, path)? {
        return Ok(true);
    }
    if !has_table(db, "kestrel_bookmarks")? {
        return Ok(false);
    }
    Ok(db
        .prepare_cached(
            "SELECT 1 FROM main.recordings r JOIN main.kestrel_bookmarks b
             ON b.camera=r.camera AND b.start_time<r.end_time AND b.end_time>r.start_time
             WHERE r.path=?1 AND b.protected IS NOT 0 LIMIT 1",
        )?
        .exists([path])?)
}

// Ordinary absolute paths have exact indexed lookups. Use the same sparse
// predicate for the optional index and for pre-upgrade or low-space stores.
const RETENTION_ALIAS: &str = "typeof(path)='blob' OR substr(path,1,1)<>'/'
    OR instr(path||'/','//') OR instr(path||'/','/./') OR instr(path||'/','/../')
    OR instr(path,'/media/frigate/recordings/')=1";

const MOTION_TABLES: [&str; 4] = [
    "motion_clips",
    "motion_origins",
    "kestrel_motion_expiry",
    "motion_disputes",
];
const CONTINUOUS_TABLES: [&str; 2] = ["kestrel_continuous_clips", "kestrel_continuous_pending"];

pub(super) fn index_retention_paths(tx: &Transaction<'_>) -> rusqlite::Result<()> {
    if tx.table_exists(Some("main"), "kestrel_bookmarks")? {
        tx.execute_batch(
            "CREATE INDEX IF NOT EXISTS main.kestrel_retention_holds
             ON kestrel_bookmarks(camera,end_time,start_time) WHERE protected IS NOT 0",
        )?;
    }
    for table in ["recordings", "kestrel_protected"]
        .into_iter()
        .chain(MOTION_TABLES)
        .chain(CONTINUOUS_TABLES)
    {
        if tx.table_exists(Some("main"), table)? {
            tx.execute_batch(&format!(
                "CREATE INDEX IF NOT EXISTS main.kestrel_aliases_{table}
                 ON {table}(path) WHERE {RETENTION_ALIAS}"
            ))?;
        }
    }
    Ok(())
}

// A restored path can veto retirement, never authorize it. Check both
// the writer's literal spelling and the mapping accepted by playback.
// Native media lookups forbid symlinks and traversal above the store.
fn names_clip(root: &Path, name: &Path, candidate: &Path) -> bool {
    use std::path::{Component, PathBuf};
    let matches = |relative: &Path| {
        let mut key = PathBuf::new();
        for part in relative.components() {
            match part {
                Component::Normal(component) => key.push(component),
                Component::CurDir => (),
                Component::ParentDir if key.pop() => (),
                _ => return false,
            }
        }
        key == name || key.strip_prefix(RETIRING) == Ok(name)
    };
    if candidate.is_relative() {
        return matches(candidate);
    }
    candidate.strip_prefix(root).is_ok_and(matches)
        || candidate
            .strip_prefix("/media/frigate/recordings")
            .is_ok_and(matches)
}

// The caller checks the exact public key. A competing row for the
// private name also matters: it may be the only copy after a crash.
fn competing_path(db: &Connection, table: &str, path: &str) -> Result<bool> {
    let Some((root, name)) = path.rsplit_once('/') else {
        return Ok(false);
    };
    let private = format!("{root}/{RETIRING}/{name}");
    if PathKey::lookup(db, table, &private)? != PathKey::Vacant {
        return Ok(true);
    }
    let root = Path::new(path)
        .parent()
        .context("Missing recording directory")?;
    let mut query = db.prepare_cached(&format!(
        "SELECT path,CASE WHEN typeof(path)='blob' THEN CAST(path AS TEXT) END
         FROM main.{table} WHERE ({RETENTION_ALIAS})
         AND path COLLATE BINARY NOT IN (?1,?2,CAST(?1 AS BLOB))"
    ))?;
    // Leave exact binary collisions to the caller's ownership checks.
    // Motion expiry records those in motion_disputes for inspection.
    let mut rows = query.query((path, path.as_bytes()))?;
    while let Some(row) = rows.next()? {
        // BLOBs may use filesystem UTF-8 or SQLite's database encoding.
        for column in 0..2 {
            let Ok(raw) = row.get_ref(column)?.as_bytes() else {
                continue;
            };
            if std::str::from_utf8(raw)
                .is_ok_and(|value| names_clip(root, Path::new(name), Path::new(value)))
            {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

// A restored journal from another recording mode, or a pending publication,
// can claim either name. Its presence can veto expiry even when the original
// recorder's own exact catalog row, journal and content seal still match.
fn claimed_elsewhere(db: &Connection, table: &str, path: &str) -> Result<bool> {
    Ok(has_table(db, table)?
        && (PathKey::lookup(db, table, path)? != PathKey::Vacant
            || competing_path(db, table, path)?))
}

pub(super) fn continuous_conflict(db: &Connection, path: &str) -> Result<bool> {
    for table in MOTION_TABLES {
        if claimed_elsewhere(db, table, path)? {
            return Ok(true);
        }
    }
    Ok(claimed_elsewhere(db, "kestrel_continuous_pending", path)?
        || competing_path(db, "recordings", path)?
        || competing_path(db, "kestrel_continuous_clips", path)?)
}

fn pinned(db: &Connection, path: &str) -> Result<bool> {
    ensure!(
        has_table(db, "kestrel_protected")?,
        "Missing clip protection table"
    );
    Ok(db
        .prepare_cached(
            "SELECT EXISTS(SELECT 1 FROM main.kestrel_protected
             WHERE path IN (?1,?2,CAST(?1 AS BLOB)))",
        )?
        .query_row((path, path.as_bytes()), |r| r.get::<_, bool>(0))?
        || competing_path(db, "kestrel_protected", path)?)
}

// During a failed repair, require an indexed candidate and check the
// bookmarks themselves. A standalone pin always prevents deletion too.
pub(super) fn unheld(tx: &Transaction<'_>, path: &str) -> Result<bool> {
    if !has_table(tx, "kestrel_protected")? || !has_table(tx, "kestrel_bookmarks")? {
        // A pre-desk motion journal had neither table. A partial schema,
        // a replacement view or any later desk table cannot prove absence
        // of a hold. Only the exact indexed claim is eligible below.
        return Ok(tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM main.recordings WHERE path=?1)
              AND NOT EXISTS(SELECT 1 FROM main.sqlite_schema
                 WHERE lower(name) IN ('kestrel_protected','kestrel_bookmarks',
                   'kestrel_notebook','kestrel_hold_tokens','kestrel_objects','kestrel_classifiers',
                   'kestrel_continuous_clips'))",
            [path],
            |row| row.get(0),
        )?);
    }
    Ok(!pinned(tx, path)?
        && tx
            .prepare_cached(
                "SELECT EXISTS(SELECT 1 FROM main.recordings r WHERE r.path=?1
          AND NOT EXISTS(SELECT 1 FROM main.kestrel_bookmarks b WHERE b.protected IS NOT 0
            AND b.camera=r.camera AND b.start_time<r.end_time AND b.end_time>r.start_time))",
            )?
            .query_row([path], |row| row.get(0))?)
}

// CREATE TABLE IF NOT EXISTS accepts an existing view. A view can synthesize
// a matching claim from the journal itself and fail on DELETE only after the
// unlink. Check all participating tables in the transaction that uses them.
fn require_motion_tables(tx: &Transaction<'_>) -> Result<()> {
    let valid: bool = tx
        .prepare_cached(
            "SELECT count(*)=5 FROM main.sqlite_schema WHERE type='table'
             AND name COLLATE NOCASE IN ('recordings','motion_clips','motion_origins',
                                          'motion_disputes','kestrel_motion_expiry')",
        )?
        .query_row([], |row| row.get(0))?;
    ensure!(valid, "Invalid motion journal tables. Preserving files");
    Ok(())
}

pub(super) fn init(db: &Connection) -> Result<()> {
    init_protection(db)?;
    let tx = Transaction::new_unchecked(db, TransactionBehavior::Immediate)?;
    tx.execute_batch(
        "CREATE TABLE IF NOT EXISTS motion_clips(
            path TEXT PRIMARY KEY, camera TEXT NOT NULL, start_time REAL NOT NULL,
            end_time REAL NOT NULL, bytes INTEGER NOT NULL, inode INTEGER NOT NULL,
            modified TEXT NOT NULL, state INTEGER NOT NULL CHECK(state IN (0,1,2)));
         CREATE INDEX IF NOT EXISTS motion_expiry ON motion_clips(state,end_time);
         CREATE TABLE IF NOT EXISTS kestrel_motion_expiry(
            path TEXT PRIMARY KEY, camera TEXT NOT NULL, start_time REAL NOT NULL,
            end_time REAL NOT NULL, bytes INTEGER NOT NULL, inode INTEGER NOT NULL,
            modified TEXT NOT NULL, state INTEGER NOT NULL CHECK(state=2), cutoff REAL NOT NULL);
         CREATE TABLE IF NOT EXISTS motion_disputes(
            path TEXT PRIMARY KEY, camera TEXT NOT NULL, start_time REAL NOT NULL,
            end_time REAL NOT NULL, bytes INTEGER NOT NULL, inode INTEGER NOT NULL,
            modified TEXT NOT NULL, state INTEGER NOT NULL);",
    )?;
    match origins_schema(&tx)?.as_deref() {
        None => tx.execute_batch(ORIGINS)?,
        Some(LEGACY_ORIGINS) => {
            // Custom triggers or views can depend on a two-column row.
            let custom: bool = tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM main.sqlite_schema
                    WHERE type IN ('trigger','view') AND instr(lower(sql),'motion_origins'))
                 OR EXISTS(SELECT 1 FROM temp.sqlite_schema
                    WHERE type IN ('trigger','view') AND instr(lower(sql),'motion_origins'))",
                [],
                |r| r.get(0),
            )?;
            if !custom {
                tx.execute_batch(
                    "ALTER TABLE main.motion_origins ADD COLUMN kestrel_trigger_ms BLOB",
                )?;
            }
        }
        _ => (),
    }
    // DROP VIEW also drops attached triggers. Upgrade only a known Kestrel
    // definition, without custom triggers, under the same write lock.
    let upgrade: bool = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM main.sqlite_schema
             WHERE type='view' AND name='motion_events' AND sql IN (?1,?2))
         AND NOT EXISTS(SELECT 1 FROM main.sqlite_schema
             WHERE type='trigger' AND tbl_name='motion_events' COLLATE NOCASE)
         AND NOT EXISTS(SELECT 1 FROM temp.sqlite_schema
             WHERE type='trigger' AND tbl_name='motion_events' COLLATE NOCASE)",
        LEGACY_MOTION_VIEWS,
        |row| row.get(0),
    )?;
    if upgrade {
        tx.execute_batch("DROP VIEW main.motion_events;")?;
    }
    tx.execute_batch(&format!(
        "CREATE VIEW IF NOT EXISTS main.motion_events AS {};",
        kestrel_wall::model::motion_events_sql(false)
    ))?;
    tx.commit()?;
    Ok(())
}

#[cfg(test)]
pub(super) fn save(db: &Connection, store: &Store, cam: &Camera, seg: &Segment) -> Result<()> {
    save_from(db, store, cam, seg, fs::File::open(&seg.path)?).map(|_| ())
}

// Retry only while the source and private temporary output are the whole
// operation. Once a named stage exists, recovery must follow the journal.
fn copy_source(
    output: &Path,
    src: &mut (impl io::Read + Seek),
    size: u64,
) -> Result<(tempfile::NamedTempFile, String)> {
    ensure!(size > 0, "Empty motion clip");
    let mut attempt = || -> Result<_> {
        src.rewind()?;
        let out = tempfile::Builder::new()
            .prefix("motion-")
            .suffix(".part")
            .tempfile_in(output)?;
        let stamp = seal::copy(src, out.as_file(), size)?;
        out.as_file().sync_all()?;
        Ok((out, stamp))
    };
    for delay in [20, 40] {
        if let Ok(out) = attempt() {
            return Ok(out);
        }
        std::thread::sleep(std::time::Duration::from_millis(delay));
    }
    attempt().context("Motion copy failed after three attempts")
}

// Use the same bounded filesystem label as continuous capture. Camera
// identity and stream binding always use the original, full ID.
pub(super) fn motion_stem(camera: &Camera, stamp: u128) -> String {
    format!("{}-{stamp}", super::continuous::file_id(&camera.id))
}

// Carry the verified publication, never a live capture descriptor or a
// fresh guess at the interval from a later catalog query.
#[derive(Clone, Default)]
pub(super) struct Publication {
    pub path: String,
    pub camera: String,
    pub source: String,
    pub start: f64,
    pub end: f64,
    pub bytes: u64,
    pub inode: u64,
    pub stamp: String,
    pub marks: Option<Vec<u8>>,
}

/// The source may already be unlinked when the writer handles it.
/// Only use the fragment path to construct the final filename.
/// Return the verified binding only after the commit succeeds.
pub(super) fn save_from(
    db: &Connection,
    store: &Store,
    camera: &Camera,
    seg: &Segment,
    mut src: fs::File,
) -> Result<Publication> {
    let output = &store.media;
    let stem = seg
        .path
        .file_stem()
        .and_then(|s| s.to_str())
        .context("Invalid fragment name")?;
    let name = format!("motion-{stem}.mp4");
    let destination = store.root.join(&name);
    let stage = output.join(&name).with_extension("part");
    // A failed copy drops its private temporary file. A crash can still
    // leave a .part file, which recover() counts against the next budget.
    let size = src.metadata()?.len();
    let (out, stamp) = copy_source(output, &mut src, size)?;
    let m = out.as_file().metadata()?;
    store.check_catalog(db)?;
    ensure!(size == src.metadata()?.len(), "Motion source size changed");
    // Once copied and synced, no catalog work or deferred analysis needs
    // to hold the tmpfs reservation.
    drop(src);
    out.persist_noclobber(stage)?;
    // The journal must never promise a staged file before its directory
    // entry is durable. Syncing the contents alone is not sufficient.
    fs::File::open(output)?.sync_all()?;
    let path = destination.to_str().context("Invalid store path")?;
    // Old clips have no origin. Never infer their identity from whatever
    // stream happens to be configured when the recorder is upgraded.
    // Take the writer lock before reading the journal. Upgrading a read
    // transaction can return SQLITE_BUSY without waiting for the other writer.
    let tx = Transaction::new_unchecked(db, TransactionBehavior::Immediate)?;
    store.check_catalog(&tx)?;
    require_motion_tables(&tx)?;
    ensure!(!Version::blocked(&tx, path)?, "Disputed motion path");
    ensure!(
        origin(&tx, path)? == PathKey::Vacant,
        "Motion stream binding already exists"
    );
    let source = stream_identity(camera);
    let mut intent = Intent {
        camera: camera.id.clone(),
        start: seg.start,
        end: seg.end,
        source: Some(source.clone()),
        marks: None,
        damaged_marks: false,
        bytes: size,
        inode: m.ino(),
        stamp,
    };
    intent.stamp = intent.bind(path, &source);
    // Override any ON CONFLICT REPLACE in a restored schema. Even an
    // insert at a fresh path must never erase a different clip's evidence.
    let inserted = tx.execute(
        "INSERT OR ABORT INTO motion_clips(path,camera,start_time,end_time,bytes,inode,modified,state)
         VALUES(?1,?2,?3,?4,?5,?6,?7,0)",
        (
            path,
            &camera.id,
            seg.start,
            seg.end,
            size,
            m.ino(),
            &intent.stamp,
        ),
    )?;
    ensure!(inserted == 1, "Motion journal insert suppressed");
    // Recheck under the journal write lock. An unrelated table can use
    // the same column name with different semantics. Keep the old binding
    // insert on such stores, and never retry a rejected insert.
    let bound = if origins_schema(&tx)?.as_deref() == Some(ORIGINS) {
        intent.marks = seg.triggers.as_ref().and_then(|window| window.packed());
        tx.execute(
            "INSERT OR ABORT INTO main.motion_origins(path,source,kestrel_trigger_ms) VALUES(?1,?2,?3)",
            (path, &source, &intent.marks),
        )?
    } else {
        tx.execute(
            "INSERT OR ABORT INTO main.motion_origins(path,source) VALUES(?1,?2)",
            (path, &source),
        )?
    };
    ensure!(bound == 1, "Motion stream binding insert suppressed");
    ensure!(
        origin(&tx, path)? == PathKey::Exact && Intent::read(&tx, path, 0)? == intent,
        "Motion intent changed during staging"
    );
    tx.commit()?;
    // From here an interruption leaves a recoverable entry. A disputed
    // publication is still a failure even if recovery can safely skip it.
    match finish(db, store, path, Completion::Publish(&intent))? {
        Outcome::Published(bytes) => Ok(Publication {
            path: path.to_owned(),
            camera: intent.camera,
            source,
            start: intent.start,
            end: intent.end,
            bytes,
            inode: intent.inode,
            stamp: content_stamp(0, &intent.stamp).to_owned(),
            marks: intent.marks,
        }),
        _ => {
            anyhow::bail!("Could not publish motion clip. Inspect staged files and motion_disputes")
        }
    }
}

enum Outcome {
    Published(u64),
    Expired { removed: u64, reserved: u64 },
    Disputed(u64),
    Held,
}

#[derive(PartialEq)]
pub(super) enum Identity {
    Missing,
    Owned,
    Changed,
}

const RETIRING: &str = ".kestrel-expiring";

pub(super) fn move_exclusive(from: &Path, to: &Path) -> Result<bool> {
    match renameat2(AT_FDCWD, from, AT_FDCWD, to, RenameFlags::RENAME_NOREPLACE) {
        Ok(()) => Ok(true),
        Err(Errno::EEXIST | Errno::ENOENT) => Ok(false),
        Err(error) => Err(error.into()),
    }
}

// Keep the private directory pinned while scanning or retiring a receipt.
// Never follow a replacement symlink or look inside a foreign directory.
pub(super) fn retiring_directory(parent: &Path) -> Result<Option<fs::File>> {
    let dir = match fs::File::options()
        .read(true)
        .custom_flags((OFlag::O_DIRECTORY | OFlag::O_NOFOLLOW).bits())
        .open(parent.join(RETIRING))
    {
        Ok(dir) => dir,
        Err(e)
            if matches!(
                e.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
            ) || e.raw_os_error() == Some(nix::libc::ELOOP) =>
        {
            return Ok(None)
        }
        Err(e) => return Err(e.into()),
    };
    let m = dir.metadata()?;
    Ok((m.uid() == Uid::effective().as_raw()
        && m.mode() & 0o777 == 0o700
        && m.dev() == parent.metadata()?.dev())
    .then_some(dir))
}

// A failed stat is distinct from an absent clip. In particular it cannot
// authorize clearing two apparently missing names after a private move.
pub(super) enum ClipInfo {
    Present(fs::Metadata),
    Missing,
    Unreadable,
}

pub(super) fn clip_info(
    metadata: io::Result<fs::Metadata>,
    store: &Store,
    tx: &Transaction<'_>,
) -> Result<ClipInfo> {
    match metadata {
        Ok(info) => Ok(ClipInfo::Present(info)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(ClipInfo::Missing),
        Err(e) if e.raw_os_error() == Some(nix::libc::EIO) => {
            let error = e.into();
            if unreadable_clip(&error, store, tx)? {
                return Ok(ClipInfo::Unreadable);
            }
            Err(error)
        }
        Err(e) => Err(e.into()),
    }
}

// Only per-clip metadata and checksum reads can be deferred. Never
// downgrade catalog, directory, sync or write failures.
pub(super) fn unreadable_clip(
    error: &anyhow::Error,
    store: &Store,
    tx: &Transaction<'_>,
) -> Result<bool> {
    use nix::sys::statvfs::{fstatvfs, FsFlags};
    let Some(error) = error.downcast_ref::<io::Error>() else {
        return Ok(false);
    };
    if error.kind() == io::ErrorKind::PermissionDenied {
        return Ok(true);
    }
    if error.raw_os_error() != Some(nix::libc::EIO) {
        return Ok(false);
    }
    // A bad block can make a single clip unreadable. Confirm that the
    // pinned directory still supports reads and sync before deferring it.
    store.check_catalog(tx)?;
    let dir = fs::File::open(&store.media)?;
    ensure!(
        !fstatvfs(&dir)?.flags().contains(FsFlags::ST_RDONLY),
        "Recording filesystem is read-only"
    );
    fs::read_dir(&store.media)?.next().transpose()?;
    dir.sync_all()?;
    store.check_catalog(tx)?;
    static WARNING: std::sync::Once = std::sync::Once::new();
    WARNING.call_once(|| eprintln!("Recording read failed during expiry. Holding unreadable clips for retry. Check the recording disk."));
    Ok(true)
}

// A standalone pin prevents deletion but cannot authorize a restoration.
// Check the actual protected bookmark against the indexed recording.
pub(super) fn active_hold(tx: &Transaction<'_>, path: &str) -> Result<bool> {
    Ok(has_table(tx, "kestrel_bookmarks")? && tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM main.kestrel_protected p
           JOIN main.kestrel_bookmarks b ON b.id=p.bookmark_id
           JOIN main.recordings r ON r.path=p.path AND r.camera COLLATE BINARY=b.camera
             AND typeof(r.camera)='text' AND typeof(b.camera)='text'
           WHERE p.path=?1 AND b.protected=1 AND b.start_time<b.end_time
             AND typeof(b.start_time) IN ('integer','real') AND typeof(b.end_time) IN ('integer','real')
             AND b.start_time<r.end_time AND b.end_time>r.start_time)",
           [path], |r| r.get(0))?)
}

// Restore only a proven original and never overwrite an occupied name.
// A crash between rename and journal commit leaves the public copy intact.
pub(super) fn restore_held(
    path: &Path,
    identify: impl Fn(&Path) -> Result<Identity>,
    verify: impl Fn() -> Result<()>,
    mut sync: impl FnMut(&fs::File) -> io::Result<()>,
) -> Result<bool> {
    let parent = path.parent().context("Missing recording directory")?;
    let public = identify(path)?;
    let Some(dir) = retiring_directory(parent)? else {
        return Ok(public == Identity::Owned
            && fs::symlink_metadata(parent.join(RETIRING))
                .is_err_and(|e| e.kind() == io::ErrorKind::NotFound));
    };
    let held = Path::new(&format!("/proc/self/fd/{}", dir.as_raw_fd()))
        .join(path.file_name().context("Missing recording filename")?);
    match (public, identify(&held)?) {
        (Identity::Missing, Identity::Owned) => {
            verify()?;
            if !move_exclusive(&held, path)? {
                return Ok(false);
            }
        }
        (Identity::Owned, Identity::Missing) => (),
        _ => return Ok(false),
    }
    sync(&dir)?;
    sync(&fs::File::open(parent)?)?;
    verify()?;
    Ok(identify(path)? == Identity::Owned)
}

/// Move a candidate out of the public store namespace before the decisive
/// identity check. On restart the journal and basename identify either side
/// of the move. Never unlink a path in the public directory.
pub(super) fn retire(
    path: &Path,
    observed: Identity,
    authorized: bool,
    identify: impl Fn(&Path) -> Result<Identity>,
    verify: impl Fn() -> Result<()>,
) -> Result<bool> {
    retire_with_sync(
        path,
        observed,
        authorized,
        identify,
        verify,
        fs::File::sync_all,
    )
}

fn retire_with_sync(
    path: &Path,
    observed: Identity,
    authorized: bool,
    identify: impl Fn(&Path) -> Result<Identity>,
    verify: impl Fn() -> Result<()>,
    sync: impl Fn(&fs::File) -> io::Result<()>,
) -> Result<bool> {
    let parent = path.parent().context("Missing motion directory")?;
    let root = fs::File::open(parent)?;
    let private = parent.join(RETIRING);
    match fs::DirBuilder::new().mode(0o700).create(&private) {
        Ok(()) => sync(&root)?,
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => (),
        Err(e) => return Err(e.into()),
    }
    let dir = retiring_directory(parent)?.context("Invalid private motion expiry directory")?;
    let held = Path::new(&format!("/proc/self/fd/{}", dir.as_raw_fd()))
        .join(path.file_name().context("Missing motion filename")?);
    let moved = match (observed, identify(&held)?) {
        (Identity::Missing, Identity::Missing) => {
            // The previous writer may have unlinked the retired entry but
            // stopped before persisting that change. Keep the journal on error.
            sync(&dir)?;
            sync(&root)?;
            return Ok(true);
        }
        (Identity::Missing, Identity::Owned) if authorized => false, // interrupted move
        (Identity::Owned, Identity::Missing) if authorized => {
            verify()?;
            if !move_exclusive(path, &held)? {
                return Ok(false);
            }
            true
        }
        _ => return Ok(false),
    };
    let owned = identify(&held)? == Identity::Owned;
    let remove = owned && identify(path)? == Identity::Missing;
    if remove {
        // A renamed WAL database may continue to accept writes. Revalidate
        // its binding after the move, immediately before the only unlink.
        if let Err(error) = verify() {
            if moved {
                move_exclusive(&held, path)?;
                sync(&dir)?;
                sync(&root)?;
            }
            return Err(error.context("Catalog changed during motion expiry. Preserving file"));
        }
        fs::remove_file(&held)?;
    } else if moved && !owned {
        // Someone replaced the entry before our move. Restore it only if
        // the original name remains free. Otherwise preserve both for review.
        move_exclusive(&held, path)?;
    }
    sync(&dir)?;
    sync(&root)?;
    Ok(remove)
}

// A missing clip can still have an indexed size. A dispute can leave an
// unrelated recording untouched. Count the row removed, never the file size.
fn remove_indexed(tx: &Transaction<'_>, path: &str) -> Result<u64> {
    let version = Version::load(tx, "motion_clips", path)?.context("Missing motion intent")?;
    if version.state != 2 || version.indexed(tx, path)? != Some(true) {
        return Ok(0);
    }
    // The writer transaction still holds the unique, exact match checked above.
    let removed = tx
        .query_row(
            "DELETE FROM main.recordings WHERE path=?1 RETURNING bytes",
            [path],
            |row| row.get(0),
        )
        .optional()?;
    ensure!(
        removed == Some(version.bytes) && version.indexed(tx, path)? != Some(true),
        "Motion recording deletion suppressed"
    );
    Ok(version.bytes)
}

const CLAIM_TABLES: [&str; 4] = [
    "recordings",
    "motion_clips",
    "motion_origins",
    "kestrel_motion_expiry",
];

// Build sparse indexes with the optional camera index after recovery.
// Only built-in functions appear in the schema so older writers still work.
// Low-space and pre-upgrade stores run the same checks without the indexes.
pub(super) fn index_aliases(tx: &Transaction<'_>) -> rusqlite::Result<()> {
    let motion: bool = tx.query_row(
        "SELECT count(*)=4 FROM main.sqlite_schema WHERE type='table'
         AND name COLLATE NOCASE IN ('recordings','motion_clips','motion_origins','kestrel_motion_expiry')",
        [],
        |r| r.get(0),
    )?;
    for table in CLAIM_TABLES {
        if motion || table == "recordings" {
            tx.execute_batch(&format!(
                "CREATE INDEX IF NOT EXISTS main.kestrel_aliases_{table}
                 ON {table}(path) WHERE {POSSIBLE_ALIAS}"
            ))?;
        }
    }
    Ok(())
}

// Existing exact checks handle the literal key in both encodings, including
// conflicting BLOBs and the original column collation. Additional spellings
// can only hold a file. Never use a normalized name to act on it.
fn alias_claim(db: &Connection, path: &str) -> rusqlite::Result<bool> {
    for table in CLAIM_TABLES {
        if table_alias(db, table, path)? {
            return Ok(true);
        }
    }
    Ok(false)
}

pub(super) fn recording_alias(db: &Connection, path: &str) -> rusqlite::Result<bool> {
    table_alias(db, "recordings", path)
}

fn table_alias(db: &Connection, table: &str, path: &str) -> rusqlite::Result<bool> {
    let mut query = db.prepare_cached(&format!(
        "SELECT EXISTS(SELECT 1 FROM main.{table} WHERE ({POSSIBLE_ALIAS})
         AND path COLLATE BINARY NOT IN (?1,?2,CAST(?1 AS BLOB))
         AND (kestrel_dispute_key(?1,1) IN
                (kestrel_dispute_key(path,0),kestrel_dispute_key(path,1))
              OR (typeof(path)='blob' AND kestrel_dispute_key(?1,1) IN
                (kestrel_dispute_key(CAST(path AS TEXT),0),
                 kestrel_dispute_key(CAST(path AS TEXT),1)))))"
    ))?;
    query.query_row((path, path.as_bytes()), |r| r.get(0))
}

fn origin(db: &Connection, path: &str) -> rusqlite::Result<PathKey> {
    PathKey::lookup(db, "motion_origins", path)
}

fn clear_journal(tx: &Transaction<'_>, path: &str) -> Result<()> {
    // An older writer may have created a clip without an origin row.
    tx.execute(
        "DELETE FROM main.kestrel_motion_expiry WHERE path=?1",
        [path],
    )?;
    tx.execute(
        "DELETE FROM main.motion_origins WHERE path COLLATE BINARY=?1",
        [path],
    )?;
    let cleared = tx.execute(
        "DELETE FROM motion_clips WHERE path=?1
         AND NOT EXISTS(SELECT 1 FROM motion_origins WHERE path=?1)",
        [path],
    )?;
    // The affected-row count excludes any rows recreated by AFTER triggers.
    ensure!(
        cleared == 1
            && PathKey::lookup(tx, "motion_clips", path)? == PathKey::Vacant
            && !Version::pending(tx, path)?
            && origin(tx, path)? == PathKey::Vacant,
        "Motion journal deletion suppressed or reversed"
    );
    Ok(())
}

// A state transition alone is not durable permission to unlink a file.
// Keep the exact identity and time span in the claim. A corrected journal
// and matching recording row must not acquire the previous version's right.
#[derive(PartialEq)]
struct Version {
    camera: String,
    start: f64,
    end: f64,
    bytes: u64,
    inode: u64,
    stamp: String,
    state: u8,
}

fn content_stamp(state: u8, stamp: &str) -> &str {
    if state == 0 {
        seal::pending_content(stamp).unwrap_or(stamp)
    } else {
        stamp
    }
}

impl Version {
    // SQLite affinity does not enforce the declared storage classes.
    // Distinguish a bad row from an I/O failure stepping the statement.
    fn read(row: &rusqlite::Row<'_>) -> Option<Self> {
        let version = Self {
            camera: row.get(0).ok()?,
            start: row.get(1).ok()?,
            end: row.get(2).ok()?,
            bytes: row.get(3).ok()?,
            inode: row.get(4).ok()?,
            stamp: row.get(5).ok()?,
            state: row.get(6).ok()?,
        };
        (!version.camera.is_empty()
            && version.start >= 0.
            && version.end > version.start
            && version.end.is_finite()
            && version.bytes > 0
            && version.state <= 2
            && seal::present(content_stamp(version.state, &version.stamp)))
        .then_some(version)
    }

    // Keep conflicting spellings in the lookup. A restored table can
    // change collation or lose its primary key, including on replay. Probe
    // BLOB aliases as in store::indexed, but never accept one as a key.
    fn unique(mut rows: rusqlite::Rows<'_>, path: &str) -> rusqlite::Result<Option<Self>> {
        let Some(row) = rows.next()? else {
            return Ok(None);
        };
        if row.get_ref(7)?.as_str().ok() != Some(path) {
            return Ok(None);
        }
        let version = Self::read(row);
        Ok(if rows.next()?.is_none() {
            version
        } else {
            None
        })
    }

    fn load(db: &Connection, table: &str, path: &str) -> rusqlite::Result<Option<Self>> {
        let mut stmt = db.prepare_cached(&format!(
            "SELECT camera,start_time,end_time,bytes,inode,modified,state,path
             FROM main.{table} WHERE path IN (?1,?2,CAST(?1 AS BLOB)) LIMIT 2"
        ))?;
        let rows = stmt.query((path, path.as_bytes()))?;
        Self::unique(rows, path)
    }

    fn indexed(&self, db: &Connection, path: &str) -> rusqlite::Result<Option<bool>> {
        crate::store::indexed(db, path, &self.camera, self.start, self.end, self.bytes)
    }

    fn pending(db: &Connection, path: &str) -> rusqlite::Result<bool> {
        db.prepare_cached(
            "SELECT EXISTS(SELECT 1 FROM main.kestrel_motion_expiry
                           WHERE path IN (?1,?2,CAST(?1 AS BLOB)))",
        )?
        .query_row((path, path.as_bytes()), |row| row.get(0))
    }

    // Restoring a journal or a claim must never override an unresolved
    // dispute, including when its path was restored as binary data.
    fn blocked(db: &Connection, path: &str) -> rusqlite::Result<bool> {
        // The writer always addresses the literal absolute store path.
        // Restored disputes may use any spelling accepted by playback.
        Ok(kestrel_wall::model::motion_disputed(db, path, true)? || alias_claim(db, path)?)
    }

    // The public key authorizes the original operation only. After a crash
    // the private name can be the sole remaining copy. No journal, binding
    // or recording should claim that name, even with the exact spelling.
    fn expiry_blocked(db: &Connection, path: &str) -> Result<bool> {
        for table in CONTINUOUS_TABLES {
            if claimed_elsewhere(db, table, path)? {
                return Ok(true);
            }
        }
        let (parent, name) = path.rsplit_once('/').context("Missing motion directory")?;
        let private = format!("{parent}/{RETIRING}/{name}");
        if Self::blocked(db, path)? || Self::blocked(db, &private)? {
            return Ok(true);
        }
        for table in CLAIM_TABLES {
            if PathKey::lookup(db, table, &private)? != PathKey::Vacant {
                return Ok(true);
            }
        }
        Ok(false)
    }

    fn claimed(&self, tx: &Transaction<'_>, path: &str) -> Result<bool> {
        let mut stmt = tx.prepare_cached(
            "SELECT camera,start_time,end_time,bytes,inode,modified,state,
                    CASE WHEN typeof(cutoff)='real' AND end_time<cutoff AND cutoff<=?3 THEN path END
             FROM main.kestrel_motion_expiry WHERE path IN (?1,?2,CAST(?1 AS BLOB)) LIMIT 2",
        )?;
        let claim = Self::unique(stmt.query((path, path.as_bytes(), f64::MAX))?, path)?;
        Ok(claim.as_ref() == Some(self))
    }

    fn claim(&mut self, tx: &Transaction<'_>, path: &str, cutoff: f64) -> Result<()> {
        ensure!(
            self.state == 1 && self.end < cutoff && cutoff.is_finite(),
            "Invalid motion expiry claim"
        );
        self.state = 2;
        let inserted = tx.execute(
            "INSERT OR ABORT INTO main.kestrel_motion_expiry
             (path,camera,start_time,end_time,bytes,inode,modified,state,cutoff)
             VALUES(?1,?2,?3,?4,?5,?6,?7,2,?8)",
            (
                path,
                &self.camera,
                self.start,
                self.end,
                self.bytes,
                self.inode,
                &self.stamp,
                cutoff,
            ),
        )?;
        ensure!(inserted == 1, "Motion expiry claim suppressed");
        Ok(())
    }
}

// The match classification alone cannot detect the loss of one of several
// conflicting rows. Stream the typed fields in a stable order so duplicate
// keys need no in-memory copy and even malformed TEXT can be preserved.
// This detects changes only. Removal still requires an exact unique match.
fn recording_snapshot(db: &Connection, path: &str) -> rusqlite::Result<Option<[u8; 32]>> {
    use rusqlite::types::ValueRef;
    use sha2::{Digest, Sha256};

    let mut stmt = db.prepare_cached(
        "SELECT path,camera,start_time,end_time,bytes FROM main.recordings
         WHERE path IN (?1,?2,CAST(?1 AS BLOB))
         ORDER BY path COLLATE BINARY,camera COLLATE BINARY,start_time,end_time,bytes",
    )?;
    let mut rows = stmt.query((path, path.as_bytes()))?;
    let mut snapshot = None;
    while let Some(row) = rows.next()? {
        let hash = snapshot.get_or_insert_with(Sha256::new);
        for column in 0..5 {
            let value = row.get_ref(column)?;
            hash.update([value.data_type() as u8]);
            match value {
                ValueRef::Null => (),
                ValueRef::Integer(n) => hash.update(n.to_le_bytes()),
                ValueRef::Real(n) => hash.update(n.to_le_bytes()),
                ValueRef::Text(bytes) | ValueRef::Blob(bytes) => {
                    hash.update(bytes.len().to_le_bytes());
                    hash.update(bytes);
                }
            }
        }
    }
    Ok(snapshot.map(|hash| hash.finalize().into()))
}

/// Keep a disputed file in place without presenting it as a verified clip
/// or allowing the same pending operation to block every future startup.
fn dispute(tx: Transaction<'_>, path: &str) -> Result<Outcome> {
    let original =
        Version::load(&tx, "motion_clips", path)?.context("Missing motion dispute intent")?;
    // A dispute trigger can rewrite either side of a conflict to make
    // an unrelated recording look eligible for removal.
    let indexed = recording_snapshot(&tx, path)?;
    // A restored unique index can conflict on a different clip. Never
    // replace its dispute. Keep our original journal for a later replay.
    let preserved = tx.execute(
        "INSERT INTO motion_disputes(path,camera,start_time,end_time,bytes,inode,modified,state)
         SELECT path,camera,start_time,end_time,bytes,inode,modified,state FROM motion_clips WHERE path=?1
         ON CONFLICT DO NOTHING",
        [path],
    )?;
    if preserved == 0 {
        return Ok(Outcome::Held);
    }
    ensure!(
        preserved == 1
            && Version::load(&tx, "motion_clips", path)?.as_ref() == Some(&original)
            && recording_snapshot(&tx, path)? == indexed,
        "Motion dispute changed the journal or recording"
    );
    let removed = remove_indexed(&tx, path)?;
    clear_journal(&tx, path)?;
    let expected = if removed == 0 { indexed } else { None };
    ensure!(
        recording_snapshot(&tx, path)? == expected
            && Version::load(&tx, "motion_disputes", path)? == Some(original),
        "Motion dispute changed during publication"
    );
    tx.commit()?;
    eprintln!("Motion file or index conflict. Preserving remaining files. Inspect the {RETIRING} directory and the motion_disputes table.");
    Ok(Outcome::Disputed(removed))
}

/// A catalog moved together with its files can still name the old directory.
/// Never follow an indexed path or infer ownership by rebasing its basename.
/// Only clean absolute names can be held. A malformed journal is still an error.
fn local_name<'a>(root: &Path, path: &'a str) -> Result<Option<&'a str>> {
    let file = Path::new(path);
    let name = file
        .file_name()
        .and_then(|s| s.to_str())
        .context("Invalid event file")?;
    ensure!(
        file.is_absolute()
            && !path.contains('\0')
            && !path
                .split('/')
                .skip(1)
                .any(|part| matches!(part, "" | "." | ".."))
            && name.starts_with("motion-")
            && name.ends_with(".mp4")
            && name.len() <= 255
            && name.len() > "motion-.mp4".len(),
        "Invalid motion journal path"
    );
    Ok((file.parent() == Some(root)).then_some(name))
}

#[derive(PartialEq)]
struct Intent {
    camera: String,
    start: f64,
    end: f64,
    // Legacy clips legitimately have no binding. Never assign one on replay.
    source: Option<String>,
    // NULL (unmarked) differs from an empty BLOB (known post-roll).
    marks: Option<Vec<u8>>,
    damaged_marks: bool,
    bytes: u64,
    inode: u64,
    stamp: String,
}

impl Intent {
    // Trigger annotations are optional on recovery. Only a live save
    // requires those exact bytes. The stream and time range are mandatory
    // for every newly bound publication, even after a restart.
    fn bind(&self, path: &str, source: &str) -> String {
        seal::pending_stamp(
            &self.stamp,
            &[path, &self.camera, source],
            &[
                self.start.to_bits(),
                self.end.to_bits(),
                self.bytes,
                self.inode,
            ],
        )
    }

    fn unpack(mut self, path: &str, legacy: bool) -> Option<Self> {
        let Some(content) = seal::pending_content(&self.stamp) else {
            return legacy.then_some(self);
        };
        let content = content.to_owned();
        let pending = std::mem::replace(&mut self.stamp, content);
        (pending == self.bind(path, self.source.as_deref()?)).then_some(self)
    }

    // A restored journal can use NOCASE even when origins use BINARY.
    // Check both paths against the requested spelling, including after triggers.
    fn read(tx: &Transaction<'_>, path: &str, state: u8) -> rusqlite::Result<Self> {
        let marks = if origins_schema(tx)?.as_deref() == Some(ORIGINS) {
            "o.kestrel_trigger_ms"
        } else {
            "NULL"
        };
        tx.query_one(
            &format!(
                "SELECT m.camera,m.start_time,m.end_time,o.source,
               CASE WHEN typeof({marks})='blob' AND length({marks})<=?3 THEN {marks} END,
               m.bytes,m.inode,m.modified,{marks} IS NOT NULL
             FROM motion_clips m LEFT JOIN main.motion_origins o ON m.path=o.path COLLATE BINARY
             WHERE m.path=?1 AND m.path=?1 COLLATE BINARY AND m.state=?2"
            ),
            (path, state, 4 * MAX_MARKS),
            |r| {
                Ok(Self {
                    camera: r.get(0)?,
                    start: r.get(1)?,
                    end: r.get(2)?,
                    source: r.get(3)?,
                    // Damaged optional marks are unavailable on replay.
                    // A live intent still requires its exact original bytes.
                    damaged_marks: r.get::<_, bool>(8)?
                        && matches!(r.get_ref(4)?, rusqlite::types::ValueRef::Null),
                    marks: r.get(4)?,
                    bytes: r.get(5)?,
                    inode: r.get(6)?,
                    stamp: r.get(7)?,
                })
            },
        )
    }
}

enum Completion<'a> {
    Publish(&'a Intent),
    Recovery,
    Retry,
    Reclaim,
    Expiry,
}

fn finish(db: &Connection, store: &Store, path: &str, job: Completion<'_>) -> Result<Outcome> {
    finish_while(db, store, path, job, || false)
}

#[derive(Debug)]
struct ExpiryStopped;

impl std::fmt::Display for ExpiryStopped {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Motion expiry deferred for shutdown")
    }
}

fn finish_while(
    db: &Connection,
    store: &Store,
    path: &str,
    job: Completion<'_>,
    stopped: impl Fn() -> bool,
) -> Result<Outcome> {
    finish_with_metadata(db, store, path, job, stopped, |p| fs::symlink_metadata(p))
}

fn finish_with_metadata(
    db: &Connection,
    store: &Store,
    path: &str,
    job: Completion<'_>,
    stopped: impl Fn() -> bool,
    metadata: impl Fn(&Path) -> io::Result<fs::Metadata>,
) -> Result<Outcome> {
    let output = &store.media;
    let name = local_name(&store.root, path)?
        .context("Refusing to modify a file outside this event store")?;
    // Hold the SQLite writer lock from the ownership check through the
    // filesystem operation. A restored index may disagree with the journal.
    let tx = Transaction::new_unchecked(db, TransactionBehavior::Immediate)?;
    let running = || (!stopped()).then_some(()).context(ExpiryStopped);
    let verify = || {
        store.check_catalog(&tx)?;
        running()
    };
    verify()?;
    require_motion_tables(&tx)?;
    let Some(version) = Version::load(&tx, "motion_clips", path)? else {
        return Ok(Outcome::Held);
    };
    let live = match job {
        Completion::Publish(intent) => Some(intent),
        Completion::Expiry if version.state != 2 || protected(&tx, path)? => {
            return Ok(Outcome::Held)
        }
        Completion::Reclaim if version.state != 2 || !unheld(&tx, path)? => {
            return Ok(Outcome::Held)
        }
        Completion::Retry if version.state != 2 => return Ok(Outcome::Held),
        Completion::Recovery | Completion::Retry | Completion::Reclaim | Completion::Expiry => None,
    };
    if version.state == 1
        || origin(&tx, path)? == PathKey::Ambiguous
        || (version.state == 2
            && (Version::expiry_blocked(&tx, path)? || !version.claimed(&tx, path)?))
        || (version.state == 0 && (Version::blocked(&tx, path)? || Version::pending(&tx, path)?))
    {
        return Ok(Outcome::Held);
    }
    let publication = if version.state == 0 {
        let intent = match Intent::read(&tx, path, 0) {
            // Custom origin tables can lack a uniqueness constraint. Never
            // choose between bindings, or block unrelated startup replays.
            Err(rusqlite::Error::QueryReturnedMoreThanOneRow) if live.is_none() => {
                return Ok(Outcome::Held);
            }
            Err(
                rusqlite::Error::InvalidColumnType(..)
                | rusqlite::Error::FromSqlConversionFailure(..)
                | rusqlite::Error::Utf8Error(..),
            ) => return Ok(Outcome::Held),
            result => result?,
        };
        ensure!(
            live.is_none_or(|expected| expected == &intent),
            "Motion intent changed before publication"
        );
        let Some(unpacked) = intent.unpack(path, live.is_none()) else {
            return Ok(Outcome::Held);
        };
        Some(unpacked)
    } else {
        None
    };
    let indexed = version.indexed(&tx, path)?;
    let Version {
        state,
        bytes,
        inode,
        ref stamp,
        ..
    } = version;
    let stamp = content_stamp(state, stamp);
    ensure!(
        live.is_none() || state == 0,
        "Unexpected motion publication state"
    );
    // Reclaim already checked both protections (or the pre-desk layout)
    // in this same writer transaction. It never restores a held claim.
    let restoring = state == 2 && !matches!(job, Completion::Reclaim) && protected(&tx, path)?;
    if restoring && (indexed != Some(true) || !active_hold(&tx, path)?) {
        return Ok(Outcome::Held);
    }
    let target = output.join(name);
    let inaccessible = Cell::new(false);
    let identify = |p: &Path| -> Result<Identity> {
        let lookup = metadata(p);
        // The final basename can fit when its .part name is one byte too long.
        if live.is_none()
            && lookup
                .as_ref()
                .is_err_and(|e| e.raw_os_error() == Some(nix::libc::ENAMETOOLONG))
        {
            inaccessible.set(true);
            return Ok(Identity::Changed);
        }
        let m = if state == 2 {
            match clip_info(lookup, store, &tx)? {
                ClipInfo::Present(m) => m,
                ClipInfo::Missing => return Ok(Identity::Missing),
                ClipInfo::Unreadable => {
                    inaccessible.set(true);
                    return Ok(Identity::Changed);
                }
            }
        } else {
            match lookup {
                Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Identity::Missing),
                result => result?,
            }
        };
        if !m.is_file()
            || m.len() != bytes
            || m.ino() != inode
            || !seal::same_time(&m, stamp)
            || (restoring
                && (m.nlink() != 1
                    || m.uid() != Uid::effective().as_raw()
                    || m.dev() != output.metadata()?.dev()))
        {
            return Ok(Identity::Changed);
        }
        let verified = seal::verify_while(p, &m, stamp, || !stopped());
        running()?;
        match verified {
            Ok(true) => Ok(Identity::Owned),
            Ok(false) => Ok(Identity::Changed),
            Err(error) if state == 2 && unreadable_clip(&error, store, &tx)? => {
                // Restore a file already moved by retire. Keep the claim for
                // retry. Directory, catalog and durability errors stay fatal.
                inaccessible.set(true);
                Ok(Identity::Changed)
            }
            Err(error) => Err(error),
        }
    };
    if restoring {
        if !restore_held(&target, identify, verify, fs::File::sync_all)? {
            return Ok(Outcome::Held);
        }
        // Motion playback requires state 1. Cancel only this exact, still
        // protected retirement. A future release follows current retention.
        verify()?;
        let changed = tx.execute(
            "UPDATE OR ABORT motion_clips SET state=1 WHERE path=?1 AND state=2",
            [path],
        )?;
        let removed = tx.execute(
            "DELETE FROM main.kestrel_motion_expiry WHERE path=?1",
            [path],
        )?;
        ensure!(
            changed == 1
                && removed == 1
                && version.indexed(&tx, path)? == Some(true)
                && !Version::expiry_blocked(&tx, path)?
                && origin(&tx, path)? != PathKey::Ambiguous
                && active_hold(&tx, path)?
                && !Version::pending(&tx, path)?
                && Version::load(&tx, "motion_clips", path)?
                    == Some(Version {
                        state: 1,
                        ..version
                    }),
            "Protected motion recording changed during recovery"
        );
        verify()?;
        tx.commit()?;
        return Ok(Outcome::Published(0));
    }
    let identity = identify(&target)?;
    if inaccessible.get() {
        return Ok(Outcome::Held);
    }
    // Publication atomically inserts the index row and sets state 1. Any
    // existing row in state 0 belongs to a different operation. To expire a
    // file, require a matching row. If both are gone, just clear the journal.
    let consistent = if state == 0 {
        indexed.is_none()
    } else {
        indexed.unwrap_or(identity == Identity::Missing)
    };
    if !consistent || identity == Identity::Changed {
        return dispute(tx, path);
    }
    if state == 0 {
        let stage = target.with_extension("part");
        if identity == Identity::Missing {
            let staged = identify(&stage)?;
            if inaccessible.get() {
                return Ok(Outcome::Held);
            }
            if staged != Identity::Owned
                || !move_exclusive(&stage, &target)?
                || identify(&target)? != Identity::Owned
            {
                return dispute(tx, path);
            }
        } else {
            // The final was verified. Cleaning up a legacy duplicate link
            // is optional and a replacement is never ours to remove.
            let clean = match identify(&stage) {
                Ok(Identity::Missing) => true,
                Ok(Identity::Owned) => {
                    retire(&stage, Identity::Owned, true, identify, verify).unwrap_or(false)
                }
                _ => false,
            };
            if !clean {
                eprintln!("Could not confirm duplicate motion stage cleanup. Inspect remaining .part files and {RETIRING}.");
                verify()?;
                if identify(&target)? != Identity::Owned {
                    return dispute(tx, path);
                }
            }
        }
    } else if !retire(&target, identity, indexed == Some(true), identify, verify)? {
        if inaccessible.get() {
            return Ok(Outcome::Held);
        }
        return dispute(tx, path);
    }
    fs::File::open(output)?.sync_all()?;
    verify()?;
    let outcome = if let Some(intent) = publication {
        // A trigger can rewrite both rows to agree on the wrong time range,
        // or remove the stream binding. Compare to the original intent.
        let holds =
            super::desk::PublicationHolds::capture(&tx, &intent.camera, intent.start, intent.end)?;
        let inserted = tx.execute(
            "INSERT OR ABORT INTO recordings(camera,path,start_time,end_time,bytes)
             SELECT camera,path,start_time,end_time,bytes FROM motion_clips WHERE path=?1",
            [path],
        )?;
        ensure!(inserted == 1, "Motion recording insert suppressed");
        let published = tx.execute(
            "UPDATE OR ABORT motion_clips SET state=1,modified=?2 WHERE path=?1 AND state=0",
            (path, stamp),
        )?;
        ensure!(published == 1, "Motion publication suppressed");
        holds.pin(&tx, path)?;
        // RETURNING cannot see trigger effects. Both rows must still agree
        // after the last write, or roll back to the replayable intent.
        ensure!(
            crate::store::indexed(&tx, path, &intent.camera, intent.start, intent.end, bytes)?
                == Some(true)
                && PathKey::lookup(&tx, "motion_clips", path)? == PathKey::Exact
                && !Version::pending(&tx, path)?
                && origin(&tx, path)? != PathKey::Ambiguous
                && !Version::blocked(&tx, path)?
                && Intent::read(&tx, path, 1)? == intent,
            "Motion recording changed during publication"
        );
        Outcome::Published(bytes)
    } else {
        let removed = remove_indexed(&tx, path)?;
        clear_journal(&tx, path)?;
        ensure!(
            PathKey::lookup(&tx, "recordings", path)? == PathKey::Vacant,
            "Motion recording recreated during expiry"
        );
        // Obstructed cleanup can leave a second link to the original.
        // Its bytes were covered by the index until this retirement.
        let reserved = if removed == 0 {
            0
        } else {
            let stage = target.with_extension("part");
            match fs::symlink_metadata(stage) {
                Ok(m) if m.is_file() && m.ino() == inode && m.dev() == output.metadata()?.dev() => {
                    m.len()
                }
                Ok(_) => 0,
                Err(e)
                    if e.kind() == io::ErrorKind::NotFound
                        || e.raw_os_error() == Some(nix::libc::ENAMETOOLONG) =>
                {
                    0
                }
                Err(e) => return Err(e.into()),
            }
        };
        Outcome::Expired { removed, reserved }
    };
    tx.commit()?;
    Ok(outcome)
}

#[cfg(test)]
pub(super) fn recover(db: &Connection, store: &Store) -> Result<u64> {
    recover_serviced(db, store, || false, || Ok(()))
}

fn recover_serviced(
    db: &Connection,
    store: &Store,
    stopped: impl Fn() -> bool,
    mut service: impl FnMut() -> Result<()>,
) -> Result<u64> {
    // Check every path once on startup, even when retention is off. Count
    // protected and malformed rows toward the same page limit as claims.
    const PAGE: usize = 32;
    let mut held = 0usize;
    let mut unverified = 0usize;
    let mut invalid = 0usize;
    let mut attempted = 0usize;
    let mut next = Some(i64::MIN);
    while let Some(first) = next.take() {
        if stopped() {
            return Ok(0);
        }
        service()?;
        let mut paths = Vec::new();
        {
            let mut query = db.prepare_cached(
                "SELECT path,state,modified,rowid
                 FROM motion_clips WHERE rowid>=?1 ORDER BY rowid LIMIT ?2",
            )?;
            let mut rows = query.query((first, PAGE))?;
            let mut visited = 0;
            while let Some(row) = rows.next()? {
                visited += 1;
                if visited == PAGE {
                    next = row.get::<_, i64>(3)?.checked_add(1);
                }
                let Ok(state) = row.get::<_, u8>(1) else {
                    unverified += 1;
                    continue;
                };
                let Ok(path) = row.get_ref(0)?.as_str() else {
                    unverified += 1;
                    continue;
                };
                if !matches!(local_name(&store.root, path), Ok(Some(_))) {
                    held += 1;
                } else if !row
                    .get_ref(2)?
                    .as_str()
                    .is_ok_and(|stamp| seal::present(content_stamp(state, stamp)))
                {
                    unverified += 1;
                } else if matches!(state, 0 | 2) {
                    paths.push(path.to_owned());
                }
            }
        }
        attempted += paths.len();
        for path in paths {
            if stopped() {
                return Ok(0);
            }
            match finish_while(db, store, &path, Completion::Recovery, &stopped) {
                Err(e) if e.is::<ExpiryStopped>() => return Ok(0),
                Err(e) => return Err(e),
                Ok(Outcome::Held) => invalid += 1,
                Ok(_) => (),
            }
        }
    }
    if held != 0 {
        eprintln!("Holding {held} motion entries with malformed or nonlocal paths. Their files and index entries are unchanged. Restore the original store path to resume recovery and retention for them.");
    }
    if unverified != 0 {
        eprintln!("Holding {unverified} motion entries without a content digest. Automatic recovery and expiry skip them. Indexed clips still count toward the recording budget.");
    }
    if attempted > 0 {
        eprintln!("Retried {attempted} interrupted motion journal operation(s).");
    }
    if invalid > 0 {
        eprintln!("Holding {invalid} malformed motion entries or unconfirmed journal claims. Files were preserved.");
    }
    reserve_partials(store, Some(db))
}

pub(super) fn refresh_reserve(store: &Store, db: &Connection) -> Result<u64> {
    reserve_partials(store, has_table(db, "motion_clips")?.then_some(db))
}

// A dispute retains the journal identity even after the index is cleared.
// Check both sides of a private move, but never follow an unrelated name.
fn preserved(store: &Store, name: &str, inode: u64) -> Result<Option<fs::Metadata>> {
    let inspect = |path: &Path| -> Result<Option<fs::Metadata>> {
        match fs::symlink_metadata(path) {
            Ok(m) if m.is_file() && m.ino() == inode => Ok(Some(m)),
            Ok(_) => Ok(None),
            Err(e)
                if e.kind() == io::ErrorKind::NotFound
                    || e.raw_os_error() == Some(nix::libc::ENAMETOOLONG) =>
            {
                Ok(None)
            }
            Err(e) => Err(e.into()),
        }
    };
    if let Some(file) = inspect(&store.media.join(name))? {
        return Ok(Some(file));
    }
    let Some(dir) = retiring_directory(&store.media)? else {
        return Ok(None);
    };
    inspect(&Path::new(&format!("/proc/self/fd/{}", dir.as_raw_fd())).join(name))
}

fn reserve_dispute(store: &Store, db: &Connection, path: &str) -> Result<u64> {
    let name = local_name(&store.root, path)?.context("Nonlocal motion dispute")?;
    let (inode, indexed) = db.query_one(
        "SELECT d.inode,COALESCE((SELECT MAX(bytes) FROM recordings
                WHERE path COLLATE BINARY=d.path AND typeof(bytes)='integer' AND bytes>0),0)
           FROM motion_disputes d WHERE d.path=?1 AND d.state=2",
        [path],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    Ok(preserved(store, name, inode)?.map_or(0, |m| m.len().saturating_sub(indexed)))
}

fn reserve_partials(store: &Store, db: Option<&Connection>) -> Result<u64> {
    let mut reserved = 0u64;
    let mut linked = std::collections::HashSet::new();
    let mut reserve = |m: &fs::Metadata, indexed: u64| {
        if m.nlink() == 1 || linked.insert((m.dev(), m.ino())) {
            // A conflicting row can already charge part of this file.
            // Mark the inode seen even when the index covers all its bytes.
            let extra = m.len().saturating_sub(indexed);
            reserved = reserved.saturating_add(extra);
        }
    };
    if let Some(db) = db {
        let mut query = db.prepare(
            "SELECT held.path,held.inode,
                    COALESCE((SELECT MAX(bytes) FROM recordings
                        WHERE path COLLATE BINARY=held.path AND typeof(bytes)='integer' AND bytes>0),0)
             FROM (
                SELECT path,inode FROM motion_clips WHERE state=0
                UNION SELECT path,inode FROM motion_disputes WHERE state IN (0,2)
             ) held",
        )?;
        let mut rows = query.query([])?;
        while let Some(row) = rows.next()? {
            if let (Ok(path), Ok(ino)) = (row.get_ref(0)?.as_str(), row.get::<_, u64>(1)) {
                if let Ok(Some(name)) = local_name(&store.root, path) {
                    if let Some(m) = preserved(store, name, ino)? {
                        reserve(&m, row.get(2)?);
                    }
                }
            }
        }
    }
    for entry in store.media.read_dir()? {
        let entry = entry?;
        let name = entry.file_name();
        let raw = name.as_encoded_bytes();
        if raw.starts_with(b"motion-") && raw.ends_with(b".part") {
            let m = match fs::symlink_metadata(entry.path()) {
                Ok(m) if m.is_file() => m,
                Ok(_) => continue,
                Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
                Err(e) => return Err(e.into()),
            };
            // A verified final can be indexed even when retiring the
            // duplicate stage link failed. Do not charge both names.
            let mut indexed = 0;
            if let Some(db) = db.filter(|_| m.nlink() > 1) {
                let target = entry.path().with_extension("mp4");
                let final_name = store.root.join(&name).with_extension("mp4");
                if let Some(path) = final_name.to_str().filter(|_| {
                    fs::symlink_metadata(target)
                        .is_ok_and(|f| f.is_file() && m.ino() == f.ino() && m.dev() == f.dev())
                }) {
                    indexed = db
                        .query_row(
                            "SELECT bytes FROM recordings
                             WHERE path COLLATE BINARY=?1 AND typeof(bytes)='integer' AND bytes>0",
                            [path],
                            |r| r.get(0),
                        )
                        .optional()?
                        .unwrap_or(0);
                }
            }
            reserve(&m, indexed);
        }
    }
    Ok(reserved)
}

#[derive(Default)]
pub(super) struct Retention {
    // A moved archive can have thousands of old entries ahead of any
    // local one. Never rescan that prefix every tick. The bound is local
    // to this writer, and only useful until another connection commits.
    skipped: Option<Watermark>,
}

struct Watermark {
    version: i64,
    end: f64,
    // Present only while paging. Cuts inside a timestamp resume by rowid.
    after: Option<i64>,
}

#[derive(Default)]
pub(super) struct Batch {
    pub processed: usize,
    pub removed_bytes: u64,
    pub reserved_bytes: u64,
}

impl Batch {
    // Return false only when shutdown interrupts a durable claim. Never
    // convert cancellation into an identity conflict or clear the journal.
    fn complete(
        &mut self,
        db: &Connection,
        store: &Store,
        path: &str,
        stopped: impl Fn() -> bool,
    ) -> Result<bool> {
        let removed = match finish_while(db, store, path, Completion::Expiry, stopped) {
            Err(error) if error.is::<ExpiryStopped>() => return Ok(false),
            Err(error) => return Err(error),
            Ok(Outcome::Expired { removed, reserved }) => {
                self.reserved_bytes = self.reserved_bytes.saturating_add(reserved);
                removed
            }
            Ok(Outcome::Disputed(bytes)) => {
                self.reserved_bytes = self
                    .reserved_bytes
                    .saturating_add(reserve_dispute(store, db, path)?);
                bytes
            }
            Ok(Outcome::Published(_)) => anyhow::bail!("Unexpected publication during retention"),
            Ok(Outcome::Held) => return Ok(true),
        };
        self.processed += 1;
        self.removed_bytes = self
            .removed_bytes
            .checked_add(removed)
            .context("Invalid expiry byte count")?;
        Ok(true)
    }
}

// A reconstructed hold can defer recovery until well after startup. Walk
// the small claim table in bounded pages, including held and malformed rows
// in the limit so an unreadable prefix cannot starve later releases.
#[derive(Default)]
pub(super) struct Interrupted {
    next: Option<i64>,
    restored: bool,
    repairing: bool,
}

impl Interrupted {
    pub fn scanning(&self) -> bool {
        self.next.is_some()
    }

    pub fn take_restored(&mut self) -> bool {
        std::mem::take(&mut self.restored)
    }

    pub fn unfinished(db: &Connection) -> Result<bool> {
        Ok(has_table(db, "kestrel_motion_expiry")?
            && db.query_row(
                "SELECT EXISTS(SELECT 1 FROM main.kestrel_motion_expiry)",
                [],
                |r| r.get::<_, bool>(0),
            )?)
    }

    pub fn retry(
        &mut self,
        db: &Connection,
        store: &Store,
        stopped: impl Fn(usize) -> bool,
    ) -> Result<Batch> {
        const PAGE: usize = 16;
        let mut batch = Batch::default();
        if !has_table(db, "kestrel_motion_expiry")? || stopped(0) {
            return Ok(batch);
        }
        let mut paths = Vec::new();
        let mut count = 0;
        {
            let mut query = db.prepare_cached(
                "SELECT rowid,path FROM main.kestrel_motion_expiry WHERE rowid>=?1 ORDER BY rowid LIMIT ?2"
            )?;
            let mut rows = query.query((self.next.unwrap_or(i64::MIN), PAGE))?;
            while let Some(row) = rows.next()? {
                count += 1;
                let rowid = row.get::<_, i64>(0)?;
                self.next = rowid.checked_add(1);
                if let Ok(path) = row.get_ref(1)?.as_str() {
                    if matches!(local_name(&store.root, path), Ok(Some(_))) {
                        paths.push((rowid, path.to_owned()));
                    }
                }
            }
        }
        if count < PAGE {
            self.next = None;
        }
        for (rowid, path) in paths {
            if stopped(batch.processed) {
                self.next = Some(rowid);
                break;
            }
            // Re-read the full claim, publication and all pins under the
            // writer lock before attempting any filesystem operation.
            let mode = if self.repairing {
                Completion::Reclaim
            } else {
                Completion::Retry
            };
            let outcome = match finish_while(db, store, &path, mode, || stopped(0)) {
                Err(error) if error.is::<ExpiryStopped>() => {
                    self.next = Some(rowid);
                    break;
                }
                result => result?,
            };
            let removed = match outcome {
                Outcome::Expired { removed, reserved } => {
                    batch.reserved_bytes = batch.reserved_bytes.saturating_add(reserved);
                    removed
                }
                Outcome::Disputed(bytes) => {
                    batch.reserved_bytes = batch
                        .reserved_bytes
                        .saturating_add(reserve_dispute(store, db, &path)?);
                    bytes
                }
                Outcome::Held => continue,
                // Retry only accepts state 2. A verified active hold was
                // restored to state 1, with its bytes still fully indexed.
                Outcome::Published(_) => {
                    self.restored = true;
                    0
                }
            };
            batch.processed += 1;
            batch.removed_bytes = batch
                .removed_bytes
                .checked_add(removed)
                .context("Invalid expiry byte count")?;
        }
        Ok(batch)
    }
}

impl Retention {
    pub fn published(&mut self, end: f64) {
        // A clock correction or delayed publication can insert an older clip.
        if let Some(cursor) = &mut self.skipped {
            if end <= cursor.end {
                cursor.end = end;
                cursor.after = None;
            }
        }
    }

    pub fn scanning(&self) -> bool {
        self.skipped
            .as_ref()
            .is_some_and(|cursor| cursor.after.is_some())
    }

    /// Count only processed entries, including disputes and missing files.
    /// Held rows are never progress towards the free-space requirement.
    #[cfg(test)]
    pub fn expire(&mut self, db: &Connection, store: &Store, cutoff: f64) -> Result<Batch> {
        self.expire_until(db, store, cutoff, None, |_| false)
    }

    pub fn expire_until(
        &mut self,
        db: &Connection,
        store: &Store,
        cutoff: f64,
        camera: Option<&str>,
        stopped: impl Fn(usize) -> bool,
    ) -> Result<Batch> {
        // The candidate limit alone cannot bound a scan past a long prefix
        // of protected, nonlocal or malformed rows. Limit raw index visits
        // too and yield to the desk even if this page reclaimed no bytes.
        const BATCH: usize = 32;
        const PAGE: usize = 96;
        let version = db.query_row("PRAGMA main.data_version", [], |r| r.get::<_, i64>(0))?;
        let (from, after) = self
            .skipped
            .as_ref()
            .filter(|cursor| cursor.version == version)
            .map_or((f64::NEG_INFINITY, None), |cursor| {
                (cursor.end, cursor.after)
            });
        let mut batch = Vec::new();
        let mut held = false;
        let mut visited = 0;
        let mut resume = None;
        // A full disk can defer the optional per-camera index. Keep
        // paging raw entries through the original index in that case.
        let indexed = camera.is_some()
            && db.query_row(
                "SELECT EXISTS(SELECT 1 FROM main.sqlite_schema WHERE type='index'
             AND sql='CREATE INDEX motion_camera_expiry ON motion_clips(camera,state,end_time)')",
                [],
                |r| r.get::<_, bool>(0),
            )?;
        let (index, condition) = if indexed {
            ("motion_camera_expiry", "camera=?3")
        } else {
            ("motion_expiry", "?3 IS NULL")
        };
        // The fallback also visits other cameras' entries. Keep the total
        // work bounded when multiple policies scan the same older index.
        let page = if !indexed && camera.is_some() {
            PAGE / 2
        } else {
            PAGE
        };
        // Separate seeks keep both sides of a timestamp tie indexed.
        let tie = if after.is_some() {
            "end_time=?1 AND rowid>?4"
        } else {
            "end_time=?1 AND rowid>=?4"
        };
        for seek in [tie, "end_time>?1"] {
            let mut query = db.prepare_cached(&format!(
                "SELECT camera,start_time,end_time,bytes,inode,modified,state,path,rowid,
                        EXISTS(SELECT 1 FROM main.kestrel_protected p WHERE p.path=m.path)
                        OR EXISTS(SELECT 1 FROM main.kestrel_motion_expiry claim WHERE claim.path=m.path)
                 FROM main.motion_clips m INDEXED BY {index}
                 WHERE state=1 AND {condition} AND {seek} AND end_time<?2
                 ORDER BY end_time,rowid LIMIT ?5",
            ))?;
            let mut rows = query.query((
                from,
                cutoff,
                camera.filter(|_| indexed),
                after.unwrap_or(i64::MIN),
                page - visited,
            ))?;
            while batch.len() < BATCH {
                let Some(row) = rows.next()? else { break };
                if stopped(0) {
                    return Ok(Batch::default());
                }
                visited += 1;
                resume = Some(Watermark {
                    version,
                    end: row.get(2)?,
                    after: Some(row.get(8)?),
                });
                // A restored journal can use NOCASE even with the expected
                // index. Only the exact camera ID can authorize its deadline.
                if camera
                    .is_some_and(|id| row.get_ref(0).ok().and_then(|v| v.as_str().ok()) != Some(id))
                {
                    continue;
                }
                if row.get::<_, bool>(9)? {
                    held = true;
                    continue;
                }
                let (Ok(path), Some(version)) = (row.get_ref(7)?.as_str(), Version::read(row))
                else {
                    held = true;
                    continue;
                };
                // Pending or ambiguous paths must not fill the batch ahead
                // of eligible clips. Recheck both under the writer lock.
                if !matches!(local_name(&store.root, path), Ok(Some(_)))
                    || protected(db, path)?
                    || Version::pending(db, path)?
                    || Version::expiry_blocked(db, path)?
                    || origin(db, path)? == PathKey::Ambiguous
                    || Version::load(db, "motion_clips", path)?.as_ref() != Some(&version)
                {
                    held = true;
                    continue;
                }
                batch.push((path.to_owned(), version));
            }
            if visited == page || batch.len() == BATCH {
                break;
            }
        }
        let mut result = Batch::default();
        for (path, expected) in &batch {
            if stopped(result.processed) {
                return Ok(result);
            }
            // The claim must be durable for crash recovery, but a trigger
            // can make both rows agree on a newer, ineligible clip. Check
            // eligibility after the update, before committing any authority.
            let tx = Transaction::new_unchecked(db, TransactionBehavior::Immediate)?;
            store.check_catalog(&tx)?;
            require_motion_tables(&tx)?;
            if protected(&tx, path)? {
                continue;
            }
            let Some(mut original) = Version::load(&tx, "motion_clips", path)? else {
                continue;
            };
            if &original != expected
                || Version::pending(&tx, path)?
                || Version::expiry_blocked(&tx, path)?
                || origin(&tx, path)? == PathKey::Ambiguous
            {
                held = true;
                continue;
            }
            let (end, stamp, owner) = (expected.end, &expected.stamp, &expected.camera);
            // A trigger on either claim write could make a missing or
            // conflicting recording match the journal before replay.
            let indexed = recording_snapshot(&tx, path)?;
            original.claim(&tx, path, cutoff)?;
            let changed = tx.execute(
                "UPDATE OR ABORT motion_clips SET state=2 WHERE path=?1 AND state=1 AND end_time=?2 AND modified=?3 AND camera=?4",
                (path, end, stamp, owner),
            )?;
            let eligible: bool = tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM motion_clips
                    WHERE path=?1 AND state=2 AND end_time=?2 AND end_time<?3 AND modified=?4 AND camera=?5)",
                (path, end, cutoff, stamp, owner),
                |row| row.get(0),
            )?;
            ensure!(
                changed == 1
                    && eligible
                    && !protected(&tx, path)?
                    && origin(&tx, path)? != PathKey::Ambiguous
                    && !Version::expiry_blocked(&tx, path)?
                    && original.claimed(&tx, path)?
                    && recording_snapshot(&tx, path)? == indexed
                    && Version::load(&tx, "motion_clips", path)?.as_ref() == Some(&original),
                "Motion journal changed during expiry"
            );
            tx.commit()?;
            if !result.complete(db, store, path, || stopped(0))? {
                return Ok(result);
            }
        }
        if visited == page || batch.len() == BATCH {
            self.skipped = resume;
        } else if held || self.skipped.is_some() {
            self.skipped = Some(Watermark {
                version,
                end: cutoff,
                after: None,
            });
        }
        Ok(result)
    }
}

#[cfg(test)]
mod tests {
    use super::super::motion::TriggerWindow;
    use super::*;
    use kestrel_wall::model::Config;
    use std::os::unix::fs::symlink;

    fn expire(db: &Connection, store: &Store, cutoff: f64) -> Result<usize> {
        Ok(Retention::default().expire(db, store, cutoff)?.processed)
    }

    fn persist_claims(db: &Connection) -> Result<()> {
        db.execute_batch(
            "INSERT INTO kestrel_motion_expiry
            SELECT path,camera,start_time,end_time,bytes,inode,modified,state,end_time+1
            FROM motion_clips WHERE state=2;",
        )?;
        Ok(())
    }

    fn blank() -> Result<(tempfile::TempDir, Config, Store)> {
        let temp = tempfile::tempdir()?;
        let mut cfg = Config::load(Path::new("cameras.example.toml"))?;
        cfg.store = Some(temp.path().join("store"));
        let store = Store::open(&cfg, false)?;
        Ok((temp, cfg, store))
    }

    fn setup() -> Result<(tempfile::TempDir, Config, Store, Connection)> {
        let (temp, cfg, store) = blank()?;
        let db = store.open_index()?;
        tables(&db)?;
        Ok((temp, cfg, store, db))
    }

    fn tables(db: &Connection) -> Result<()> {
        db.execute_batch(
            "CREATE TABLE recordings(camera,path PRIMARY KEY,start_time,end_time,bytes)",
        )?;
        init(db)
    }

    #[test]
    fn startup_upgrades_both_legacy_motion_views_once() -> Result<()> {
        for view in LEGACY_MOTION_VIEWS {
            let db = Connection::open_in_memory()?;
            db.execute_batch(
                "CREATE TABLE motion_clips(camera,start_time REAL,end_time REAL,state);
                 INSERT INTO motion_clips VALUES
                   ('gate',0,20,1),('gate',1,2,1),('gate',4,5,1),('gate',21,22,1);",
            )?;
            db.execute_batch(view)?;
            let count = || {
                db.query_row("SELECT count(*) FROM motion_events", [], |r| {
                    r.get::<_, i64>(0)
                })
            };
            assert_eq!(count()?, 3);
            init(&db)?;
            assert_eq!(count()?, 1);
            let sql: String = db.query_row(
                "SELECT sql FROM main.sqlite_schema WHERE name='motion_events'",
                [],
                |r| r.get(0),
            )?;
            assert_eq!(
                sql,
                format!(
                    "CREATE VIEW motion_events AS {}",
                    kestrel_wall::model::motion_events_sql(false)
                )
            );
            let version = || db.query_row("PRAGMA schema_version", [], |r| r.get::<_, i64>(0));
            let before = version()?;
            init(&db)?;
            assert_eq!(version()?, before);
        }
        Ok(())
    }

    #[test]
    fn startup_preserves_custom_motion_views_tables_and_attached_triggers() -> Result<()> {
        for custom in [
            "CREATE TABLE motion_events(value); INSERT INTO motion_events VALUES(42);",
            "CREATE VIEW motion_events AS SELECT 42 AS value;",
        ] {
            let db = Connection::open_in_memory()?;
            db.execute_batch(custom)?;
            init(&db)?;
            let value: i64 = db.query_row("SELECT value FROM motion_events", [], |r| r.get(0))?;
            assert_eq!(value, 42);
        }
        for kind in ["", "TEMP"] {
            let db = Connection::open_in_memory()?;
            db.execute_batch(LEGACY_MOTION_VIEWS[1])?;
            db.execute_batch(&format!(
                "CREATE TABLE audit(camera);
                 CREATE {kind} TRIGGER custom INSTEAD OF INSERT ON main.Motion_events
                 BEGIN INSERT INTO audit VALUES(NEW.camera); END;"
            ))?;
            init(&db)?;
            db.execute_batch("INSERT INTO motion_events(camera) VALUES('gate')")?;
            assert_eq!(
                db.query_row("SELECT camera FROM audit", [], |r| r.get::<_, String>(0))?,
                "gate"
            );
        }
        Ok(())
    }

    fn source(dir: &Path, i: u32) -> Result<Segment> {
        let path = dir.join(format!("clip-{i}.part"));
        fs::write(&path, b"motion")?;
        Ok(Segment {
            path,
            start: f64::from(i),
            end: f64::from(i + 1),
            triggers: Some(TriggerWindow::fixture()),
        })
    }

    #[test]
    fn motion_expiry_keeps_case_distinct_cameras_with_or_without_the_camera_index() -> Result<()> {
        for indexed in [false, true] {
            let (temp, mut cfg, store) = blank()?;
            let db = store.open_index()?;
            db.execute_batch(
                "CREATE TABLE motion_clips(
                    path TEXT PRIMARY KEY, camera TEXT COLLATE NOCASE NOT NULL,
                    start_time REAL NOT NULL, end_time REAL NOT NULL, bytes INTEGER NOT NULL,
                    inode INTEGER NOT NULL, modified TEXT NOT NULL, state INTEGER NOT NULL);",
            )?;
            tables(&db)?;
            if indexed {
                db.execute_batch(
                    "CREATE INDEX motion_camera_expiry ON motion_clips(camera,state,end_time)",
                )?;
            }
            let camera = &mut cfg.camera[0];
            camera.id = "Gate".into();
            save(&db, &store, camera, &source(temp.path(), 1)?)?;
            camera.id = "gate".into();
            save(&db, &store, camera, &source(temp.path(), 2)?)?;

            let batch =
                Retention::default().expire_until(&db, &store, 10., Some("gate"), |_| false)?;
            assert_eq!(batch.processed, 1, "indexed={indexed}");
            assert_eq!(fs::read(store.media.join("motion-clip-1.mp4"))?, b"motion");
            assert!(!store.media.join("motion-clip-2.mp4").exists());
            let owner: String = db.query_one("SELECT camera FROM recordings", [], |r| r.get(0))?;
            assert_eq!(owner, "Gate");
        }
        Ok(())
    }

    #[test]
    fn published_motion_is_playable_and_a_same_metadata_edit_is_rejected() -> Result<()> {
        use kestrel_wall::model::Archive;
        let (temp, cfg, store, db) = setup()?;
        let camera = &cfg.camera[0];
        save(&db, &store, camera, &source(temp.path(), 1)?)?;
        let desktop = Archive::motion(&cfg)?;
        let event = &desktop.events[0];
        let clips = desktop.event_tail(camera, event, 3600)?;
        assert_eq!(clips.len(), 1);
        let clip = &clips[0];
        assert_eq!(clip.motion_times().collect::<Vec<_>>(), [1.5]);
        assert_eq!(io::read_to_string(desktop.open_clip(clip)?)?, "motion");
        assert!(desktop.open_for_replay(clip, camera)?.1);
        assert_eq!(
            io::read_to_string(desktop.preview(camera, event)?)?,
            "motion"
        );
        let web = Archive::stream_reader(&cfg, 0)?;
        let scoped = web.clip_at(camera, 1.5, || true)?.unwrap();
        assert_eq!(io::read_to_string(web.open_clip(&scoped)?)?, "motion");
        assert!(web.open_clip(clip).is_err());
        let stamp: String = db.query_one("SELECT modified FROM motion_clips", [], |r| r.get(0))?;
        let (legacy, _) = stamp.split_once(":sha256:").unwrap();
        // A downgrade cannot rescue an already pinned clip. Fresh lookups
        // retain compatibility only for the complete old stamp.
        db.execute("UPDATE motion_clips SET modified=?1", [legacy])?;
        assert!(web.open_clip(&scoped).is_err());
        assert!(desktop.open_clip(clip).is_err());
        let old = desktop.clip_at(camera, 1.5, || true)?.unwrap();
        assert_eq!(io::read_to_string(desktop.open_clip(&old)?)?, "motion");
        db.execute(
            "UPDATE motion_clips SET modified=?1",
            [format!("{legacy}:sha256:")],
        )?;
        assert!(desktop.clip_at(camera, 1.5, || true)?.is_none());
        assert!(web.clip_at(camera, 1.5, || true)?.is_none());
        db.execute("UPDATE motion_clips SET modified=?1", [&stamp])?;
        assert!(desktop.open_clip(&old).is_err());
        // Same inode, length and restored mtime, including after a successful
        // read. Neither a cached clip nor a fresh lookup can serve it.
        let original = clip.metadata().modified()?;
        fs::write(&clip.path, "edited")?;
        fs::File::open(&clip.path)?.set_modified(original)?;
        assert!(desktop.open_clip(clip).is_err());
        assert!(desktop.open_for_replay(clip, camera).is_err());
        assert!(desktop.preview(camera, event).is_err());
        assert!(web.open_clip(&scoped).is_err());
        let fresh = Archive::motion_reader(&cfg)?;
        let candidate = fresh.clip_at(camera, 1.5, || true)?.unwrap();
        assert!(fresh.open_clip(&candidate).is_err());
        Ok(())
    }

    #[test]
    fn long_ids_keep_their_full_motion_binding_without_exceeding_name_max() -> Result<()> {
        let (temp, mut cfg, store, db) = setup()?;
        let camera = &mut cfg.camera[0];
        camera.id = "x".repeat(215);
        let stem = motion_stem(camera, u128::MAX);
        let name = format!("{stem}-{}.part", u32::MAX);
        assert!("motion-".len() + name.len() <= 255);
        let mut segment = source(temp.path(), 0)?;
        let path = temp.path().join(name);
        fs::rename(&segment.path, &path)?;
        segment.path = path;
        save(&db, &store, camera, &segment)?;
        let (id, source, path): (String, String, String) = db.query_one(
            "SELECT camera,source,path FROM recordings JOIN motion_origins USING(path)",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )?;
        assert_eq!(id, camera.id);
        assert_eq!(source, stream_identity(camera));
        assert_eq!(fs::read(path)?, b"motion");
        Ok(())
    }

    #[test]
    fn old_and_new_motion_writers_can_alternate_without_fabricating_history() -> Result<()> {
        let (temp, cfg, store) = blank()?;
        let db = store.open_index()?;
        db.execute_batch(LEGACY_ORIGINS)?;
        db.execute_batch("INSERT INTO motion_origins VALUES ('old','before')")?;
        tables(&db)?;
        assert_eq!(origins_schema(&db)?.as_deref(), Some(ORIGINS));
        let version = || db.query_row("PRAGMA schema_version", [], |r| r.get::<_, i64>(0));
        let before = version()?;
        save(&db, &store, &cfg.camera[0], &source(temp.path(), 1)?)?;
        // The earlier recorder explicitly named the original two columns.
        db.execute_batch("INSERT INTO motion_origins(path,source) VALUES('legacy','after')")?;
        init(&db)?;
        assert_eq!(version()?, before);
        assert_eq!(
            db.query_row(
                "SELECT COUNT(*) FROM motion_origins WHERE kestrel_trigger_ms IS NULL
                 AND (path,source) IN (('old','before'),('legacy','after'))",
                [],
                |r| r.get::<_, u32>(0)
            )?,
            2
        );
        assert_eq!(
            db.query_row(
                "SELECT kestrel_trigger_ms FROM recordings JOIN motion_origins USING(path)",
                [],
                |r| r.get::<_, Vec<u8>>(0)
            )?,
            500u32.to_le_bytes()
        );
        Ok(())
    }

    #[test]
    fn custom_origins_and_two_column_triggers_keep_the_old_binding_insert() -> Result<()> {
        let (temp, cfg, store) = blank()?;
        let db = store.open_index()?;
        let custom = "CREATE TABLE motion_origins(path TEXT PRIMARY KEY,source TEXT NOT NULL,
                      kestrel_trigger_ms TEXT NOT NULL DEFAULT 'custom')";
        db.execute_batch(custom)?;
        tables(&db)?;
        save(&db, &store, &cfg.camera[0], &source(temp.path(), 0)?)?;
        assert_eq!(origins_schema(&db)?.as_deref(), Some(custom));
        assert_eq!(
            db.query_row("SELECT kestrel_trigger_ms FROM motion_origins", [], |r| {
                r.get::<_, String>(0)
            })?,
            "custom"
        );
        for kind in ["", "TEMP"] {
            let (temp, cfg, store) = blank()?;
            let db = store.open_index()?;
            db.execute_batch(LEGACY_ORIGINS)?;
            db.execute_batch(&format!(
                "CREATE TABLE audit(path,source);
                 CREATE {kind} TRIGGER custom AFTER INSERT ON main.Motion_origins
                 BEGIN INSERT INTO audit SELECT * FROM motion_origins; END;"
            ))?;
            tables(&db)?;
            save(&db, &store, &cfg.camera[0], &source(temp.path(), 0)?)?;
            assert_eq!(origins_schema(&db)?.as_deref(), Some(LEGACY_ORIGINS));
            assert_eq!(
                db.query_row("SELECT source FROM audit", [], |r| r.get::<_, String>(0))?,
                stream_identity(&cfg.camera[0])
            );
        }
        Ok(())
    }

    #[test]
    fn continuous_startup_replays_pending_work_without_new_expiry() -> Result<()> {
        continuous_replay(false)
    }

    #[test]
    fn continuous_startup_replays_a_mixed_case_motion_journal() -> Result<()> {
        continuous_replay(true)
    }

    fn continuous_replay(restored: bool) -> Result<()> {
        use super::super::Output;
        use std::sync::{atomic::AtomicBool, Arc};

        let (temp, mut cfg, store, db) = setup()?;
        cfg.motion_only = true;
        cfg.retention_hours = Some(1);
        assert_eq!(prepare(&db, &cfg, &store, 25)?, 25);
        for i in 0..4 {
            save(&db, &store, &cfg.camera[0], &source(temp.path(), i)?)?;
        }
        // Two interrupted publications, before and after rename. The second
        // clip was already claimed by expiry and moved to private storage.
        // The third remains published, even though it is very old.
        let clip = |n| store.root.join(format!("motion-clip-{n}.mp4"));
        fs::rename(clip(0), clip(0).with_extension("part"))?;
        let private = store.root.join(RETIRING);
        fs::DirBuilder::new().mode(0o700).create(&private)?;
        let held = private.join("motion-clip-1.mp4");
        fs::rename(clip(1), &held)?;
        db.execute_batch(
            "DELETE FROM recordings WHERE start_time IN (0,3);
             UPDATE motion_clips SET state=0 WHERE start_time IN (0,3);
             UPDATE motion_clips SET state=2 WHERE start_time=1;",
        )?;
        persist_claims(&db)?;
        let orphan = store.root.join("motion-orphan.part");
        fs::write(&orphan, b"partial")?;
        if restored {
            db.execute_batch(
                "ALTER TABLE motion_clips RENAME TO restored;
                 ALTER TABLE restored RENAME TO Motion_Clips;",
            )?;
        }
        drop(db);

        cfg.motion_only = false;
        cfg.retention_hours = None;
        for _ in 0..2 {
            let active = Arc::new(Store::open(&cfg, false)?);
            let lock = Arc::new(active.lock()?);
            let db = active.open_index()?;
            let budget = prepare(&db, &cfg, &active, 25)?;
            assert_eq!(budget, 18);
            assert_eq!(fs::read(&orphan)?, b"partial");
            assert!(!held.exists() && !clip(1).exists());
            for n in [0, 2, 3] {
                assert_eq!(fs::read(clip(n))?, b"motion");
            }
            assert_eq!(
                db.query_row(
                    "SELECT COUNT(*) FROM motion_clips JOIN recordings USING(path)
                     JOIN motion_origins USING(path) WHERE state=1 AND source=?1",
                    [stream_identity(&cfg.camera[0])],
                    |r| r.get::<_, u32>(0)
                )?,
                3
            );
            // Both modes now perform the initial budget check before admitting work.
            let stopped = Output::new(
                db,
                &cfg,
                active.clone(),
                lock.clone(),
                budget,
                Arc::new(AtomicBool::new(false)),
            )
            .err()
            .context("Continuous recorder ignored the startup budget")?;
            assert!(stopped.to_string().contains("Recording budget"));
            assert_eq!(fs::read(clip(2))?, b"motion");
        }
        Ok(())
    }

    #[test]
    fn continuous_store_reserves_motion_partials_without_creating_a_journal() -> Result<()> {
        let (_temp, cfg, store) = blank()?;
        assert!(!cfg.motion_only);
        let db = store.open_index()?;
        db.execute_batch(
            "CREATE TABLE recordings(camera,path PRIMARY KEY,start_time,end_time,bytes)",
        )?;
        assert_eq!(prepare(&db, &cfg, &store, 20)?, 20);
        fs::write(store.media.join("motion-unknown.part"), b"copy")?;
        fs::write(store.media.join("other.part"), b"other")?;
        symlink("other.part", store.media.join("motion-link.part"))?;
        assert_eq!(prepare(&db, &cfg, &store, 20)?, 16);
        assert_eq!(prepare(&db, &cfg, &store, 2)?, 0);
        assert_eq!(
            db.query_row(
                "SELECT COUNT(*) FROM main.sqlite_schema WHERE name GLOB 'motion_*'",
                [],
                |r| r.get::<_, u32>(0)
            )?,
            0
        );
        assert_eq!(fs::read(store.media.join("motion-unknown.part"))?, b"copy");
        assert_eq!(fs::read(store.media.join("other.part"))?, b"other");
        Ok(())
    }

    #[test]
    fn moving_a_store_holds_old_entries_until_the_original_path_returns() -> Result<()> {
        let (temp, mut cfg, store, db) = setup()?;
        for i in 1..=3 {
            save(&db, &store, &cfg.camera[0], &source(temp.path(), i)?)?;
        }
        let original = store.root.clone();
        let moved = temp.path().join("stor"); // strict prefix of the old name
        let staged = "motion-clip-1.part";
        let retired = "motion-clip-2.mp4";
        let published = "motion-clip-3.mp4";
        fs::rename(original.join("motion-clip-1.mp4"), original.join(staged))?;
        fs::DirBuilder::new()
            .mode(0o700)
            .create(original.join(RETIRING))?;
        fs::rename(
            original.join(retired),
            original.join(RETIRING).join(retired),
        )?;
        db.execute_batch(
            "DELETE FROM recordings WHERE start_time=1;
             UPDATE motion_clips SET state=0 WHERE start_time=1;
             UPDATE motion_clips SET state=2 WHERE start_time=2;",
        )?;
        persist_claims(&db)?;
        let catalog = |db: &Connection| -> Result<Vec<String>> {
            let mut query = db.prepare(
                "SELECT json_array(m.path,m.state,m.camera,m.start_time,m.end_time,m.bytes,m.inode,m.modified,
                    o.source,r.camera,r.start_time,r.end_time,r.bytes)
                 FROM motion_clips m LEFT JOIN motion_origins o USING(path)
                 LEFT JOIN recordings r USING(path) ORDER BY m.path"
            )?;
            let rows = query.query_map([], |r| r.get(0))?;
            Ok(rows.collect::<rusqlite::Result<_>>()?)
        };
        let expected = catalog(&db)?;
        drop(db);
        drop(store);
        fs::rename(&original, &moved)?;
        fs::create_dir(&original)?;
        for name in [staged, retired, published] {
            fs::write(original.join(name), b"other")?;
        }
        cfg.store = Some(moved.clone());
        for _ in 0..2 {
            let store = Store::open(&cfg, false)?;
            let db = store.open_index()?;
            store.verify_catalog(&cfg, &db)?;
            assert_eq!(recover(&db, &store)?, 6);
            save(&db, &store, &cfg.camera[0], &source(temp.path(), 4)?)?;
            assert_eq!(expire(&db, &store, 100.)?, 1);
            assert_eq!(expire(&db, &store, 100.)?, 0);
            assert_eq!(catalog(&db)?, expected);
            assert_eq!(fs::read(moved.join(staged))?, b"motion");
            assert_eq!(fs::read(moved.join(RETIRING).join(retired))?, b"motion");
            assert_eq!(fs::read(moved.join(published))?, b"motion");
            for name in [staged, retired, published] {
                assert_eq!(fs::read(original.join(name))?, b"other");
            }
            assert!(!moved.join("motion-clip-4.mp4").exists());
        }
        fs::rename(&original, temp.path().join("unrelated"))?;
        fs::rename(&moved, &original)?;
        cfg.store = Some(original.clone());
        let store = Store::open(&cfg, false)?;
        let db = store.open_index()?;
        store.verify_catalog(&cfg, &db)?;
        assert_eq!(recover(&db, &store)?, 0);
        assert_eq!(fs::read(original.join("motion-clip-1.mp4"))?, b"motion");
        assert!(!original.join(RETIRING).join(retired).exists());
        assert_eq!(fs::read(original.join(published))?, b"motion");
        assert_eq!(catalog(&db)?.len(), 2);
        Ok(())
    }

    #[test]
    fn outstanding_claims_cannot_fill_the_retention_batch() -> Result<()> {
        let (temp, cfg, store, db) = setup()?;
        for i in 0..128 {
            let path = store.root.join(format!("motion-held-{i}.mp4"));
            db.execute(
                "INSERT INTO motion_clips VALUES(?1,'sim',0,1,1,1,'0-0:sha256:'||lower(hex(zeroblob(32))),1)",
                [path.to_str().unwrap()],
            )?;
        }
        // Full batches of pending text keys, pending BLOB keys, duplicate
        // journals and disputes must leave the next eligible clip reachable.
        db.execute_batch(
            "INSERT INTO kestrel_motion_expiry
             SELECT path,camera,start_time,end_time,bytes,inode,modified,2,20
             FROM motion_clips WHERE rowid<=64;
             UPDATE kestrel_motion_expiry SET path=CAST(path AS BLOB) WHERE rowid>32;
             INSERT INTO motion_disputes SELECT * FROM motion_clips WHERE rowid>96;
             INSERT INTO motion_clips
             SELECT CAST(path AS BLOB),camera,start_time,end_time,bytes,inode,modified,state
             FROM motion_clips WHERE rowid BETWEEN 65 AND 96;",
        )?;
        save(&db, &store, &cfg.camera[0], &source(temp.path(), 5)?)?;
        // The raw scan yields after 96 entries, including held clips.
        let mut sweep = Retention::default();
        assert_eq!(sweep.expire(&db, &store, 20.)?.processed, 0);
        assert!(sweep.scanning());
        assert_eq!(sweep.expire(&db, &store, 20.)?.processed, 1);
        assert!(!sweep.scanning());
        assert_eq!(
            db.query_one("SELECT count(*) FROM kestrel_motion_expiry", [], |r| r
                .get::<_, u32>(0))?,
            64
        );
        assert_eq!(
            db.query_one("SELECT count(*) FROM motion_clips", [], |r| r
                .get::<_, u32>(0))?,
            160
        );
        Ok(())
    }

    #[test]
    fn held_prefix_cannot_hide_an_older_commit_or_count_as_expiry_progress() -> Result<()> {
        let (temp, cfg, store, db) = setup()?;
        let add = |db: &Connection, path: &Path, end: i32| -> Result<()> {
            db.execute(
                "INSERT INTO motion_clips VALUES(?1,'sim',0,?2,1,1,'0-0:sha256:'||lower(hex(zeroblob(32))),1)",
                (path.to_str().unwrap(), end),
            )?;
            Ok(())
        };
        for i in 0..36 {
            add(
                &db,
                &Path::new("/former").join(format!("motion-{i}.mp4")),
                1,
            )?;
            add(&db, &store.root.join(format!("motion-{i}.mp4")), 5)?;
        }
        let mut sweep = Retention::default();
        assert_eq!(sweep.expire(&db, &store, 20.)?.processed, 32);
        assert_eq!(sweep.expire(&db, &store, 20.)?.processed, 4);
        assert_eq!(sweep.expire(&db, &store, 20.)?.processed, 0);
        let late = source(temp.path(), 2)?;
        save(&db, &store, &cfg.camera[0], &late)?;
        sweep.published(late.end);
        let expired = sweep.expire(&db, &store, 20.)?;
        assert_eq!((expired.processed, expired.removed_bytes), (1, 6));
        let external = Connection::open(store.root.join("index.db"))?;
        add(&external, &store.root.join("motion-external.mp4"), 2)?;
        assert_eq!(sweep.expire(&db, &store, 20.)?.processed, 1);
        assert_eq!(
            db.query_row("SELECT count(*) FROM motion_clips WHERE state=1", [], |r| r
                .get::<_, i32>(0))?,
            36
        );
        Ok(())
    }

    #[test]
    fn malformed_paths_are_held_without_claiming_the_entry_or_guessing_the_file() -> Result<()> {
        let (_temp, _cfg, store, db) = setup()?;
        let clip = store.root.join("motion-x.mp4");
        fs::write(&clip, b"untouched")?;
        for suffix in [
            "../motion-x.mp4",
            "./motion-x.mp4",
            "motion-x.mp4/",
            "/motion-x.mp4",
            "note.mp4",
        ] {
            let path = format!("{}/{suffix}", store.root.display());
            db.execute(
                "INSERT INTO motion_clips VALUES(?1,'sim',0,1,1,1,'test',1)",
                [&path],
            )?;
            assert_eq!(recover(&db, &store)?, 0);
            assert_eq!(expire(&db, &store, 10.)?, 0);
            assert_eq!(db.execute("DELETE FROM motion_clips WHERE state=1", [])?, 1);
            assert_eq!(fs::read(&clip)?, b"untouched");
        }
        Ok(())
    }

    #[test]
    fn interrupted_copy_rewinds_the_same_source_and_bounds_failures() -> Result<()> {
        struct Flaky {
            data: io::Cursor<Vec<u8>>,
            failures: usize,
        }
        impl Seek for Flaky {
            fn seek(&mut self, pos: io::SeekFrom) -> io::Result<u64> {
                self.data.seek(pos)
            }
        }
        impl io::Read for Flaky {
            fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
                if self.data.position() > 0 && self.failures != 0 {
                    self.failures -= 1;
                    return Err(io::Error::other("simulated I/O failure"));
                }
                let count = buf.len().min(2);
                self.data.read(&mut buf[..count])
            }
        }
        let dir = tempfile::tempdir()?;
        let mut source = Flaky {
            data: io::Cursor::new(b"motion".to_vec()),
            failures: 2,
        };
        let (copy, stamp) = copy_source(dir.path(), &mut source, 6)?;
        assert_eq!(fs::read(copy.path())?, b"motion");
        assert!(seal::verify(
            copy.path(),
            &copy.as_file().metadata()?,
            &stamp
        )?);
        drop(copy);
        source.failures = 20;
        assert!(copy_source(dir.path(), &mut source, 6).is_err());
        assert_eq!(source.failures, 17);
        assert_eq!(source.data.into_inner(), b"motion");
        assert_eq!(dir.path().read_dir()?.count(), 0);
        Ok(())
    }

    #[test]
    fn publication_uses_the_anonymous_source_even_if_the_old_path_is_reused() -> Result<()> {
        use std::io::Write;

        let (temp, cfg, store, db) = setup()?;
        let seg = Segment {
            path: temp.path().join("clip.part"),
            start: 1.,
            end: 2.,
            triggers: None,
        };
        let mut src = tempfile::tempfile_in(temp.path())?;
        src.write_all(b"queued motion")?;
        fs::write(&seg.path, b"different segment")?;
        save_from(&db, &store, &cfg.camera[0], &seg, src)?;
        assert_eq!(
            fs::read(store.media.join("motion-clip.mp4"))?,
            b"queued motion"
        );
        assert_eq!(fs::read(&seg.path)?, b"different segment");
        assert_eq!(
            db.query_row("SELECT source FROM motion_origins", [], |r| r
                .get::<_, String>(0))?,
            stream_identity(&cfg.camera[0])
        );
        assert_eq!(expire(&db, &store, 3.)?, 1);
        assert_eq!(
            db.query_row("SELECT COUNT(*) FROM motion_origins", [], |r| r
                .get::<_, u64>(0))?,
            0
        );
        Ok(())
    }

    #[test]
    fn disputed_live_save_fails_without_overwriting_either_file() -> Result<()> {
        let (temp, cfg, store, db) = setup()?;
        let seg = Segment {
            path: temp.path().join("clip.part"),
            start: 1.,
            end: 2.,
            triggers: None,
        };
        let target = store.media.join("motion-clip.mp4");
        let stage = store.media.join("motion-clip.part");
        fs::write(&seg.path, b"motion")?;
        fs::write(&target, b"other recording")?;
        let publish = || save(&db, &store, &cfg.camera[0], &seg);
        let err = publish().expect_err("An unindexed clip must not count as a save");
        assert!(err.to_string().contains("Could not publish"));
        assert_eq!(fs::read(&seg.path)?, b"motion");
        fs::write(&seg.path, b"retry")?;
        assert!(publish().is_err());

        // Replay the pending journal entry as if the interruption had come
        // before the original publication attempt. Startup should proceed.
        assert_eq!(
            db.execute("INSERT INTO motion_clips SELECT * FROM motion_disputes", [])?,
            1
        );
        // A real interrupted publication still has its original stream binding.
        db.execute(
            "INSERT INTO main.motion_origins(path,source) SELECT path,?1 FROM motion_disputes",
            [stream_identity(&cfg.camera[0])],
        )?;
        db.execute("DELETE FROM motion_disputes", [])?;
        assert_eq!(recover(&db, &store)?, 6);
        assert_eq!(expire(&db, &store, 100.)?, 0);
        assert_eq!(fs::read(&stage)?, b"motion");
        assert_eq!(fs::read(&target)?, b"other recording");
        let counts: (i32, i32, i32) = db.query_row(
            "SELECT (SELECT COUNT(*) FROM recordings), (SELECT COUNT(*) FROM motion_clips),
                    (SELECT COUNT(*) FROM motion_disputes)",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )?;
        assert_eq!(counts, (0, 0, 1));
        Ok(())
    }

    #[test]
    fn retrying_an_unlinked_clip_requires_both_directory_syncs() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("clip.mp4");
        let private = dir.path().join(RETIRING);
        fs::DirBuilder::new().mode(0o700).create(&private)?;
        for failed in [dir.path(), private.as_path()] {
            let inode = failed.metadata()?.ino();
            let result = retire_with_sync(
                &path,
                Identity::Missing,
                true,
                |_| Ok(Identity::Missing),
                || Ok(()),
                |directory| {
                    if directory.metadata()?.ino() == inode {
                        Err(io::Error::from_raw_os_error(nix::libc::EIO))
                    } else {
                        directory.sync_all()
                    }
                },
            );
            assert!(result.is_err());
        }
        assert!(retire(
            &path,
            Identity::Missing,
            true,
            |_| Ok(Identity::Missing),
            || Ok(())
        )?);
        Ok(())
    }

    #[test]
    fn a_missing_file_does_not_free_a_path_claimed_by_another_recording() -> Result<()> {
        let (temp, cfg, store, db) = setup()?;
        let target = store.root.join("motion-clip-0.mp4");
        db.execute(
            "INSERT INTO recordings VALUES('other',?1,1,2,100)",
            [target.to_str().unwrap()],
        )?;
        let seg = source(temp.path(), 0)?;
        assert!(save(&db, &store, &cfg.camera[0], &seg).is_err());
        assert_eq!(recover(&db, &store)?, 6);
        assert!(!target.exists());
        assert_eq!(fs::read(target.with_extension("part"))?, b"motion");
        assert_eq!(
            db.query_row("SELECT camera FROM recordings", [], |r| r
                .get::<_, String>(0))?,
            "other"
        );
        assert_eq!(
            db.query_row("SELECT state FROM motion_disputes", [], |r| r
                .get::<_, i32>(0))?,
            0
        );
        Ok(())
    }

    #[test]
    fn replaced_catalog_authorizes_neither_new_nor_interrupted_expiry() -> Result<()> {
        for state in [1, 2] {
            let (temp, cfg, store, db) = setup()?;
            save(&db, &store, &cfg.camera[0], &source(temp.path(), 1)?)?;
            let clip = store.media.join("motion-clip-1.mp4");
            if state == 2 {
                db.execute("UPDATE motion_clips SET state=2", [])?;
                persist_claims(&db)?;
            }
            store.verify_catalog(&cfg, &db)?;
            let replacement = temp.path().join("other.db");
            Connection::open(&replacement)?.execute_batch("CREATE TABLE unrelated(value);")?;
            let pristine = fs::read(&replacement)?;
            fs::rename(replacement, store.media.join("index.db"))?;
            let error = if state == 1 {
                expire(&db, &store, 10.).unwrap_err()
            } else {
                recover(&db, &store).unwrap_err()
            };
            assert!(error.to_string().contains("index changed"));
            assert_eq!(fs::read(clip)?, b"motion");
            assert_eq!(fs::read(store.media.join("index.db"))?, pristine);
            assert_eq!(
                db.query_row("SELECT state FROM motion_clips", [], |r| r.get::<_, i32>(0))?,
                state
            );
        }
        Ok(())
    }

    #[test]
    fn catalog_replacement_after_private_move_preserves_the_original() -> Result<()> {
        let (temp, cfg, store, db) = setup()?;
        save(&db, &store, &cfg.camera[0], &source(temp.path(), 1)?)?;
        let target = store.media.join("motion-clip-1.mp4");
        let original = target.metadata()?.ino();
        let identify = |p: &Path| -> Result<Identity> {
            if !p.try_exists()? {
                return Ok(Identity::Missing);
            }
            assert_eq!(p.metadata()?.ino(), original);
            // Simulate replacing the catalog between the private identity
            // check and unlink, while the old writer transaction is open.
            fs::rename(store.media.join("index.db"), temp.path().join("old.db"))?;
            fs::write(store.media.join("index.db"), b"unrelated")?;
            Ok(Identity::Owned)
        };
        let tx = Transaction::new_unchecked(&db, TransactionBehavior::Immediate)?;
        let result = retire(&target, Identity::Owned, true, identify, || {
            store.check_catalog(&tx)
        });
        assert!(result.unwrap_err().to_string().contains("Catalog changed"));
        assert_eq!(fs::read(target)?, b"motion");
        assert_eq!(fs::read(store.media.join("index.db"))?, b"unrelated");
        Ok(())
    }

    #[test]
    fn expiry_preserves_ambiguous_or_coerced_index_entries() -> Result<()> {
        for (camera, schema, change, rows) in [
            (
                "gate",
                "TEXT COLLATE NOCASE",
                "UPDATE recordings SET camera='GATE'",
                1,
            ),
            ("gate", "TEXT", "UPDATE recordings SET path=upper(path)", 1),
            ("01", "NUMERIC", "SELECT 1", 1),
            (
                "gate",
                "TEXT",
                "INSERT INTO recordings SELECT * FROM recordings",
                2,
            ),
            (
                "gate",
                "TEXT",
                "INSERT INTO recordings SELECT camera,CAST(path AS BLOB),start_time,end_time,bytes FROM recordings",
                2,
            ),
        ] {
            let (temp, mut cfg, store, db) = setup()?;
            cfg.camera[0].id = camera.into();
            save(&db, &store, &cfg.camera[0], &source(temp.path(), 1)?)?;
            db.execute_batch(&format!(
                "ALTER TABLE recordings RENAME TO original;
                 CREATE TABLE recordings(camera {schema},path TEXT COLLATE NOCASE,start_time,end_time,bytes);
                 INSERT INTO recordings SELECT * FROM original;
                 {change};"
            ))?;
            let result = expire(&db, &store, 10.);
            let clip = store.media.join("motion-clip-1.mp4");
            assert!(
                clip.exists(),
                "lost footage for {schema}, {change}: {result:?}"
            );
            assert_eq!(fs::read(&clip)?, b"motion");
            assert_eq!(result?, 1);
            assert_eq!(
                db.query_one("SELECT count(*) FROM recordings", [], |r| r
                    .get::<_, i32>(0))?,
                rows
            );
            assert_eq!(
                db.query_one("SELECT state FROM motion_disputes", [], |r| r
                    .get::<_, i32>(0))?,
                2
            );
            recover(&db, &store)?;
            assert_eq!(fs::read(&clip)?, b"motion");
        }
        Ok(())
    }

    #[test]
    fn retention_requires_the_index_and_journal_to_agree_before_unlinking() -> Result<()> {
        let (temp, cfg, store, db) = setup()?;
        for i in 0..4 {
            save(&db, &store, &cfg.camera[0], &source(temp.path(), i)?)?;
        }
        // A partial index restore may leave a valid file with conflicting
        // metadata, a missing index row, or a different row at an absent file.
        db.execute_batch(
            "UPDATE recordings SET camera='other' WHERE start_time=0;
             DELETE FROM recordings WHERE start_time=1;
             UPDATE recordings SET bytes=100 WHERE start_time=2;
             UPDATE motion_clips SET state=2 WHERE start_time=2;",
        )?;
        persist_claims(&db)?;
        let clip = |i| store.media.join(format!("motion-clip-{i}.mp4"));
        fs::remove_file(clip(2))?;
        recover(&db, &store)?;
        assert_eq!(expire(&db, &store, 10.)?, 3);
        assert_eq!(fs::read(clip(0))?, b"motion");
        assert_eq!(fs::read(clip(1))?, b"motion");
        assert!(!clip(3).exists());
        let counts: (u32, u32, u32) = db.query_row(
            "SELECT (SELECT COUNT(*) FROM recordings WHERE camera='other' OR bytes=100),
                    (SELECT COUNT(*) FROM motion_disputes),
                    (SELECT COUNT(*) FROM motion_origins)",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )?;
        assert_eq!(counts, (2, 3, 0));
        Ok(())
    }

    #[test]
    fn ignored_motion_inserts_never_create_unbound_publications() -> Result<()> {
        for table in ["motion_clips", "motion_origins"] {
            let (temp, cfg, store, db) = setup()?;
            db.execute_batch(&format!(
                "CREATE TEMP TRIGGER skip BEFORE INSERT ON {table}
                 BEGIN SELECT RAISE(IGNORE); END;"
            ))?;
            assert!(save(&db, &store, &cfg.camera[0], &source(temp.path(), 0)?).is_err());
            assert_eq!(recover(&db, &store)?, 6);
            assert_eq!(fs::read(store.media.join("motion-clip-0.part"))?, b"motion");
            assert!(!store.media.join("motion-clip-0.mp4").exists());
            for table in ["recordings", "motion_clips", "motion_origins"] {
                assert_eq!(
                    db.query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |r| r
                        .get::<_, u64>(0))?,
                    0
                );
            }
        }
        Ok(())
    }

    #[test]
    fn losing_the_legacy_lock_prevents_new_publications_and_expiry() -> Result<()> {
        let (temp, cfg, store, db) = setup()?;
        let _lock = store.lock()?;
        save(&db, &store, &cfg.camera[0], &source(temp.path(), 0)?)?;
        let path = store.root.join("recorder.lock");
        fs::remove_file(&path)?;
        let legacy = fs::File::create(&path)?;
        legacy.try_lock()?;
        assert!(save(&db, &store, &cfg.camera[0], &source(temp.path(), 1)?).is_err());
        assert!(expire(&db, &store, 10.).is_err());
        assert_eq!(fs::read(store.media.join("motion-clip-0.mp4"))?, b"motion");
        assert!(!store.media.join("motion-clip-1.part").exists());
        assert_eq!(
            db.query_row("SELECT count(*) FROM motion_clips", [], |r| r
                .get::<_, u32>(0))?,
            1
        );
        Ok(())
    }

    #[test]
    fn recovery_publishes_only_content_seals_for_current_and_legacy_pending_clips() -> Result<()> {
        use kestrel_wall::model::Archive;
        for legacy in [false, true] {
            let (temp, cfg, store, db) = setup()?;
            db.execute_batch("CREATE TEMP TRIGGER stop_after_move BEFORE INSERT ON recordings BEGIN SELECT RAISE(ABORT,'interruption'); END")?;
            let cam = &cfg.camera[0];
            assert!(save(&db, &store, cam, &source(temp.path(), 1)?).is_err());
            let pending: String =
                db.query_one("SELECT modified FROM motion_clips WHERE state=0", [], |r| {
                    r.get(0)
                })?;
            let content = seal::pending_content(&pending).context("Missing pending seal")?;
            if legacy {
                db.execute("UPDATE motion_clips SET modified=?1", [content])?;
                db.execute("DELETE FROM motion_origins", [])?;
            } else {
                db.execute("UPDATE motion_origins SET source='changed'", [])?;
            }
            drop(db);
            let db = store.open_index()?;
            if !legacy {
                prepare(&db, &cfg, &store, 100)?;
                assert_eq!(
                    db.query_one("SELECT count(*) FROM recordings", [], |r| r
                        .get::<_, usize>(0))?,
                    0
                );
                db.execute(
                    "UPDATE motion_origins SET source=?1",
                    [stream_identity(cam)],
                )?;
            }
            prepare(&db, &cfg, &store, 100)?;
            let published: String =
                db.query_one("SELECT modified FROM motion_clips WHERE state=1", [], |r| {
                    r.get(0)
                })?;
            assert_eq!(published, content);
            assert!(seal::present(&published) && seal::pending_content(&published).is_none());
            let archive = Archive::motion(&cfg)?;
            let clip = archive
                .clip_at(cam, 1.5, || true)?
                .context("Missing clip")?;
            assert_eq!(io::read_to_string(archive.open_clip(&clip)?)?, "motion");
            assert_eq!(archive.open_for_replay(&clip, cam)?.1, !legacy);
        }
        Ok(())
    }

    #[test]
    fn altered_live_motion_stage_never_takes_the_final_name() -> Result<()> {
        let (temp, cfg, store, db) = setup()?;
        db.execute_batch("CREATE TEMP TRIGGER stop BEFORE INSERT ON recordings BEGIN SELECT RAISE(ABORT,'stop'); END")?;
        assert!(save(&db, &store, &cfg.camera[0], &source(temp.path(), 1)?).is_err());
        db.execute_batch("DROP TRIGGER stop")?;
        let file = store.media.join("motion-clip-1.mp4");
        let stage = file.with_extension("part");
        fs::rename(&file, &stage)?;
        let path = store.root.join("motion-clip-1.mp4");
        let path = path.to_str().unwrap();
        let tx = Transaction::new_unchecked(&db, TransactionBehavior::Deferred)?;
        let intent = Intent::read(&tx, path, 0)?;
        drop(tx);
        let modified = stage.metadata()?.modified()?;
        fs::write(&stage, b"edited")?;
        fs::File::open(&stage)?.set_modified(modified)?;
        assert!(matches!(
            finish(&db, &store, path, Completion::Publish(&intent))?,
            Outcome::Disputed(_)
        ));
        assert_eq!(fs::read(stage)?, b"edited");
        assert!(!file.exists());
        Ok(())
    }

    #[test]
    fn a_retimed_publication_cannot_expire_fresh_motion_on_replay() -> Result<()> {
        let (temp, cfg, store, db) = setup()?;
        db.execute_batch("CREATE TEMP TRIGGER stop_after_move BEFORE INSERT ON recordings BEGIN SELECT RAISE(ABORT,'crash'); END")?;
        let recent = source(temp.path(), 100)?;
        assert!(save(&db, &store, &cfg.camera[0], &recent).is_err());
        drop(db);
        let file = store.media.join("motion-clip-100.mp4");
        assert_eq!(fs::read(&file)?, b"motion");
        let db = store.open_index()?;
        db.execute("UPDATE motion_clips SET start_time=1,end_time=2", [])?;
        assert_eq!(prepare(&db, &cfg, &store, 100)?, 94);
        fs::hard_link(&file, file.with_extension("part"))?;
        assert_eq!(prepare(&db, &cfg, &store, 100)?, 94);
        assert_eq!(expire(&db, &store, 50.)?, 0);
        assert_eq!(fs::read(&file)?, b"motion");
        assert_eq!(
            db.query_one("SELECT count(*) FROM recordings", [], |r| r
                .get::<_, usize>(0))?,
            0
        );
        db.execute("UPDATE motion_clips SET start_time=100,end_time=101", [])?;
        assert_eq!(prepare(&db, &cfg, &store, 100)?, 100);
        assert_eq!(
            db.query_one("SELECT count(*) FROM recordings", [], |r| r
                .get::<_, usize>(0))?,
            1
        );
        Ok(())
    }

    #[test]
    fn motion_insert_cannot_release_an_existing_hold() -> Result<()> {
        let (temp, cfg, store, db) = setup()?;
        crate::desk::tables(&db)?;
        let cam = &cfg.camera[0];
        db.execute(
            "INSERT INTO kestrel_bookmarks VALUES(1,?1,'Hold',1,10,1)",
            [&cam.id],
        )?;
        crate::desk::repair(&db)?;
        db.execute_batch(
            "CREATE TEMP TRIGGER release AFTER INSERT ON recordings
                          BEGIN UPDATE kestrel_bookmarks SET protected=0; END",
        )?;
        assert!(save(&db, &store, cam, &source(temp.path(), 2)?).is_err());
        assert_eq!(
            db.query_one("SELECT state FROM motion_clips", [], |r| r.get::<_, i64>(0))?,
            0
        );
        assert_eq!(
            db.query_one("SELECT count(*) FROM recordings", [], |r| r
                .get::<_, i64>(0))?,
            0
        );
        db.execute_batch("DROP TRIGGER release")?;
        recover(&db, &store)?;
        assert_eq!(
            db.query_one("SELECT bookmark_id FROM kestrel_protected", [], |r| r
                .get::<_, i64>(0))?,
            1
        );
        Ok(())
    }

    #[test]
    fn changed_motion_index_writes_leave_a_replayable_intent() -> Result<()> {
        for trigger in [
            "AFTER INSERT ON recordings BEGIN DELETE FROM recordings; END",
            "AFTER UPDATE OF state ON motion_clips BEGIN
                INSERT INTO motion_clips SELECT CAST(path AS BLOB),camera,start_time,end_time,
                    bytes,inode,modified,state FROM motion_clips; END",
            "AFTER INSERT ON recordings BEGIN
                INSERT INTO motion_clips SELECT './motion-clip-0.mp4',camera,start_time,end_time,
                    bytes,inode,modified,0 FROM motion_clips; END",
            "AFTER INSERT ON recordings BEGIN UPDATE recordings SET end_time=0; END",
            "AFTER UPDATE ON motion_clips BEGIN UPDATE recordings SET bytes=0; END",
            "AFTER UPDATE OF state ON motion_clips BEGIN
                UPDATE recordings SET start_time=10, end_time=11;
                UPDATE motion_clips SET start_time=10, end_time=11; END",
            "AFTER INSERT ON recordings BEGIN
                UPDATE recordings SET camera='other';
                UPDATE motion_clips SET camera='other'; END",
            "AFTER UPDATE OF state ON motion_clips BEGIN DELETE FROM motion_origins; END",
            "AFTER UPDATE OF state ON motion_clips BEGIN UPDATE motion_clips SET modified=OLD.modified; END",
            "AFTER UPDATE OF state ON motion_clips BEGIN UPDATE motion_origins SET kestrel_trigger_ms=NULL; END",
            "AFTER INSERT ON recordings BEGIN UPDATE motion_origins SET kestrel_trigger_ms=X'00000000'; END",
            "AFTER UPDATE OF state ON motion_clips BEGIN UPDATE motion_origins SET source='other'; END",
        ] {
            let (temp, cfg, store, db) = setup()?;
            db.execute_batch(&format!("CREATE TEMP TRIGGER change {trigger};"))?;
            assert!(save(&db, &store, &cfg.camera[0], &source(temp.path(), 0)?).is_err());
            let counts = || {
                db.query_row(
                    "SELECT state, (SELECT count(*) FROM recordings) FROM motion_clips",
                    [],
                    |r| Ok((r.get::<_, i32>(0)?, r.get::<_, usize>(1)?)),
                )
            };
            assert_eq!(counts()?, (0, 0));
            assert!(recover(&db, &store).is_err());
            assert_eq!(counts()?, (0, 0));
            db.execute_batch("DROP TRIGGER temp.change")?;
            assert_eq!(recover(&db, &store)?, 0);
            assert_eq!(counts()?, (1, 1));
            let marks: Vec<u8> = db.query_one(
                "SELECT kestrel_trigger_ms FROM motion_origins", [], |r| r.get(0),
            )?;
            assert_eq!(marks, 500u32.to_le_bytes());
        }
        Ok(())
    }

    #[test]
    fn malformed_camera_text_does_not_block_a_dispute() -> Result<()> {
        let (temp, cfg, store, db) = setup()?;
        save(&db, &store, &cfg.camera[0], &source(temp.path(), 0)?)?;
        db.execute_batch("UPDATE recordings SET camera=CAST(x'ff' AS TEXT)")?;
        assert_eq!(expire(&db, &store, 10.)?, 1);
        assert_eq!(fs::read(store.media.join("motion-clip-0.mp4"))?, b"motion");
        assert!(db.query_one(
            "SELECT CAST(camera AS BLOB)=x'ff' FROM recordings",
            [],
            |r| r.get::<_, bool>(0)
        )?);
        Ok(())
    }

    #[test]
    fn dispute_preserves_each_conflicting_recording() -> Result<()> {
        for change in [
            "AFTER INSERT ON motion_disputes BEGIN
             DELETE FROM recordings WHERE camera='second'; END",
            "AFTER DELETE ON motion_clips BEGIN
             UPDATE recordings SET bytes=99 WHERE camera='second'; END",
        ] {
            let (temp, cfg, store, db) = setup()?;
            save(&db, &store, &cfg.camera[0], &source(temp.path(), 0)?)?;
            db.execute_batch(&format!(
                "ALTER TABLE recordings RENAME TO original;
                 CREATE TABLE recordings AS SELECT * FROM original;
                 UPDATE recordings SET camera='first';
                 INSERT INTO recordings SELECT 'second',path,start_time,end_time,bytes FROM original;
                 CREATE TEMP TRIGGER change_recording {change};"
            ))?;
            let check = || -> Result<()> {
                assert_eq!(fs::read(store.media.join("motion-clip-0.mp4"))?, b"motion");
                let rows = db
                    .prepare("SELECT camera,bytes FROM recordings ORDER BY camera")?
                    .query_map([], |row| {
                        Ok((row.get::<_, String>(0)?, row.get::<_, u64>(1)?))
                    })?
                    .collect::<rusqlite::Result<Vec<_>>>()?;
                assert_eq!(
                    rows,
                    [("first".into(), 6), ("second".into(), 6)],
                    "{change}"
                );
                Ok(())
            };
            let result = expire(&db, &store, 10.);
            check()?;
            assert!(result.is_err());
            assert!(recover(&db, &store).is_err());
            check()?;
            db.execute_batch("DROP TRIGGER change_recording")?;
            recover(&db, &store)?;
            check()?;
            assert_eq!(
                db.query_one("SELECT state FROM motion_disputes", [], |r| r
                    .get::<_, u8>(0))?,
                2
            );
        }
        Ok(())
    }

    #[test]
    fn dispute_cannot_create_its_own_recording_match() -> Result<()> {
        for change in [
            "AFTER INSERT ON motion_disputes BEGIN
             UPDATE motion_clips SET camera='other' WHERE path=NEW.path; END",
            "AFTER INSERT ON motion_disputes BEGIN
             UPDATE recordings SET camera=NEW.camera WHERE path=NEW.path; END",
            "AFTER DELETE ON motion_clips BEGIN
             DELETE FROM recordings WHERE path=OLD.path; END",
        ] {
            let (temp, cfg, store, db) = setup()?;
            save(&db, &store, &cfg.camera[0], &source(temp.path(), 0)?)?;
            db.execute_batch(&format!(
                "UPDATE recordings SET camera='other';
                 CREATE TEMP TRIGGER rewrite {change};"
            ))?;
            let result = expire(&db, &store, 10.);
            let file = store.media.join("motion-clip-0.mp4");
            let check = || -> Result<()> {
                assert_eq!(fs::read(&file)?, b"motion");
                assert_eq!(
                    db.query_one(
                        "SELECT count(*) FROM recordings WHERE camera='other'",
                        [],
                        |r| r.get::<_, i64>(0)
                    )?,
                    1,
                    "{change}"
                );
                Ok(())
            };
            check()?;
            assert!(result.is_err());
            assert!(recover(&db, &store).is_err());
            check()?;
            assert_eq!(
                db.query_one("SELECT state FROM motion_clips", [], |r| r.get::<_, u8>(0))?,
                2
            );
            db.execute_batch("DROP TRIGGER rewrite")?;
            recover(&db, &store)?;
            check()?;
            assert_eq!(
                db.query_one("SELECT camera FROM motion_disputes", [], |r| r
                    .get::<_, String>(0))?,
                cfg.camera[0].id
            );
        }
        Ok(())
    }

    #[test]
    fn overwritten_dispute_rolls_back_the_journal() -> Result<()> {
        for change in [
            "DELETE FROM motion_disputes",
            "UPDATE motion_disputes SET end_time=99",
        ] {
            let (temp, cfg, store, db) = setup()?;
            save(&db, &store, &cfg.camera[0], &source(temp.path(), 0)?)?;
            let file = store.media.join("motion-clip-0.mp4");
            fs::write(&file, b"other")?;
            db.execute_batch(&format!(
                "CREATE TEMP TRIGGER sabotage AFTER INSERT ON motion_disputes BEGIN {change}; END;"
            ))?;
            assert!(expire(&db, &store, 10.).is_err());
            assert_eq!(
                db.query_one("SELECT state FROM motion_clips", [], |r| r.get::<_, u8>(0))?,
                2
            );
            db.execute_batch("DROP TRIGGER sabotage")?;
            recover(&db, &store)?;
            assert_eq!(
                db.query_one("SELECT end_time FROM motion_disputes", [], |r| r
                    .get::<_, f64>(0))?,
                1.
            );
            assert_eq!(fs::read(&file)?, b"other");
        }
        Ok(())
    }

    #[test]
    fn a_conflicting_row_reserves_only_the_unaccounted_motion_bytes() -> Result<()> {
        let (temp, cfg, store, db) = setup()?;
        db.execute_batch("CREATE TEMP TRIGGER stop BEFORE INSERT ON recordings BEGIN SELECT RAISE(ABORT,'stop'); END")?;
        assert!(save(&db, &store, &cfg.camera[0], &source(temp.path(), 0)?).is_err());
        db.execute_batch(
            "DROP TRIGGER stop;
            INSERT INTO recordings SELECT 'other',path,1,2,1 FROM motion_clips",
        )?;
        let file = store.media.join("motion-clip-0.mp4");
        assert_eq!(recover(&db, &store)?, 5);
        fs::hard_link(&file, file.with_extension("part"))?;
        for (indexed, reserved) in [(1, 5), (4, 2), (6, 0), (9, 0)] {
            db.execute("UPDATE recordings SET bytes=?1", [indexed])?;
            assert_eq!(recover(&db, &store)?, reserved);
            assert_eq!(fs::read(&file)?, b"motion");
            assert_eq!(
                db.query_one("SELECT camera FROM recordings", [], |r| r
                    .get::<_, String>(0))?,
                "other"
            );
        }
        Ok(())
    }

    #[test]
    fn oversized_optional_marks_do_not_block_replay() -> Result<()> {
        let (temp, cfg, store, db) = setup()?;
        db.execute_batch("CREATE TEMP TRIGGER stop BEFORE INSERT ON recordings BEGIN SELECT RAISE(ABORT,'stop'); END")?;
        assert!(save(&db, &store, &cfg.camera[0], &source(temp.path(), 0)?).is_err());
        let pending: String =
            db.query_one("SELECT modified FROM motion_clips WHERE state=0", [], |r| {
                r.get(0)
            })?;
        assert!(seal::pending_content(&pending).is_some());
        db.execute_batch(
            "DROP TRIGGER stop;UPDATE motion_origins SET kestrel_trigger_ms=zeroblob(8193);",
        )?;
        assert_eq!(recover(&db, &store)?, 0);
        let tx = Transaction::new_unchecked(&db, TransactionBehavior::Deferred)?;
        let path: String = tx.query_one("SELECT path FROM recordings", [], |r| r.get(0))?;
        let intent = Intent::read(&tx, &path, 1)?;
        assert!(intent.damaged_marks && intent.marks.is_none());
        drop(tx);
        assert_eq!(
            db.query_one("SELECT state FROM motion_clips", [], |r| r.get::<_, u8>(0))?,
            1
        );
        Ok(())
    }

    #[test]
    fn unusable_motion_names_hold_only_the_affected_entries() -> Result<()> {
        let (temp, cfg, store, db) = setup()?;
        for i in 0..4 {
            save(&db, &store, &cfg.camera[0], &source(temp.path(), i)?)?;
        }
        // Legacy pending claims, including a valid final name whose
        // corresponding .part basename would still exceed NAME_MAX.
        db.execute_batch(
            "DELETE FROM recordings WHERE start_time<2;
                          UPDATE motion_clips SET state=0 WHERE start_time<2",
        )?;
        for (n, len) in [255, 256, 257].into_iter().enumerate() {
            let path = store.root.join(format!(
                "motion-{}.mp4",
                "a".repeat(len - "motion-.mp4".len())
            ));
            db.execute(
                "UPDATE motion_clips SET path=?1 WHERE start_time=?2",
                (path.to_str().unwrap(), n),
            )?;
            db.execute(
                "UPDATE recordings SET path=?1 WHERE start_time=?2",
                (path.to_str().unwrap(), n),
            )?;
        }
        prepare(&db, &cfg, &store, 100)?;
        assert_eq!(expire(&db, &store, 100.)?, 1);
        assert_eq!(
            db.query_one("SELECT count(*) FROM motion_clips", [], |r| r
                .get::<_, usize>(0))?,
            3
        );
        for i in 0..3 {
            assert_eq!(
                fs::read(store.media.join(format!("motion-clip-{i}.mp4")))?,
                b"motion"
            );
        }
        Ok(())
    }

    #[test]
    fn duplicate_custom_origins_hold_only_the_ambiguous_replay() -> Result<()> {
        let (temp, cfg, store) = blank()?;
        let db = store.open_index()?;
        db.execute_batch("CREATE TABLE motion_origins(path TEXT, source TEXT NOT NULL)")?;
        tables(&db)?;
        db.execute_batch("CREATE TEMP TRIGGER fail BEFORE INSERT ON recordings BEGIN SELECT RAISE(ABORT,'interrupted'); END;")?;
        for i in 0..2 {
            assert!(save(&db, &store, &cfg.camera[0], &source(temp.path(), i)?).is_err());
        }
        db.execute_batch(
            "DROP TRIGGER fail;
            INSERT INTO motion_origins SELECT path,'other' FROM motion_clips WHERE start_time=0;",
        )?;
        for _ in 0..2 {
            assert_eq!(prepare(&db, &cfg, &store, 100)?, 94);
            assert_eq!(
                db.query_one("SELECT start_time FROM recordings", [], |r| r
                    .get::<_, f64>(0))?,
                1.
            );
            assert_eq!(
                db.query_one(
                    "SELECT start_time FROM motion_clips WHERE state=0",
                    [],
                    |r| r.get::<_, f64>(0)
                )?,
                0.
            );
            assert_eq!(fs::read(store.media.join("motion-clip-0.mp4"))?, b"motion");
        }
        Ok(())
    }

    #[test]
    fn malformed_required_fields_are_held_without_blocking_neighbors() -> Result<()> {
        let (temp, cfg, store, db) = setup()?;
        for i in 0..6 {
            save(&db, &store, &cfg.camera[0], &source(temp.path(), i)?)?;
        }
        db.execute_batch(
            "DELETE FROM recordings WHERE start_time IN (0,3,4);
            UPDATE motion_clips SET state=0 WHERE start_time IN (0,3,4);
            UPDATE motion_clips SET state=2 WHERE start_time=2;
            UPDATE motion_clips SET bytes=X'01' WHERE start_time<3;
            UPDATE motion_clips SET camera=X'FF' WHERE start_time=3;",
        )?;
        prepare(&db, &cfg, &store, 100)?;
        assert_eq!(expire(&db, &store, 100.)?, 2);
        assert_eq!(
            db.query_one("SELECT count(*) FROM motion_clips", [], |r| r
                .get::<_, usize>(0))?,
            4
        );
        for i in 0..4 {
            assert_eq!(
                fs::read(store.media.join(format!("motion-clip-{i}.mp4")))?,
                b"motion"
            );
        }
        Ok(())
    }

    #[test]
    fn metadata_io_failure_keeps_a_motion_claim_until_replay() -> Result<()> {
        let (temp, cfg, store, db) = setup()?;
        for i in 0..2 {
            save(&db, &store, &cfg.camera[0], &source(temp.path(), i)?)?;
        }
        db.execute("UPDATE motion_clips SET state=2", [])?;
        persist_claims(&db)?;
        let path = store.root.join("motion-clip-0.mp4");
        let name = path.to_str().unwrap();
        let failed = || io::Error::from_raw_os_error(nix::libc::EIO);
        for step in [0, 1, 2] {
            let calls = Cell::new(0);
            let result = finish_with_metadata(
                &db,
                &store,
                name,
                Completion::Recovery,
                || false,
                |p| {
                    if calls.replace(calls.get() + 1) == step {
                        Err(failed())
                    } else {
                        fs::symlink_metadata(p)
                    }
                },
            )?;
            assert!(matches!(result, Outcome::Held));
            assert_eq!(fs::read(&path)?, b"motion");
            assert_eq!(
                db.query_one(
                    "SELECT count(*) FROM kestrel_motion_expiry JOIN recordings USING(path)",
                    [],
                    |r| r.get::<_, usize>(0)
                )?,
                2
            );
        }
        let next = store.root.join("motion-clip-1.mp4");
        finish(&db, &store, next.to_str().unwrap(), Completion::Recovery)?;
        assert!(!next.exists());
        let moved = temp.path().join("moved");
        assert!(finish_with_metadata(
            &db,
            &store,
            name,
            Completion::Recovery,
            || false,
            |_| {
                fs::rename(&store.root, &moved)?;
                Err(failed())
            }
        )
        .is_err());
        fs::rename(moved, &store.root)?;
        recover(&db, &store)?;
        assert!(!path.exists());
        Ok(())
    }

    #[test]
    fn startup_shutdown_defers_the_current_hash_and_the_rest_of_each_claim_page() -> Result<()> {
        for continuous in [false, true] {
            for moved in [false, true] {
                let (temp, cfg, store, db) = setup()?;
                let mut files = Vec::new();
                let bytes = vec![0x4d; 5 * 65536];
                for i in 0..2 {
                    if continuous {
                        let stage = store.media.join(format!("continuous-gate-1-{i:08}.part"));
                        fs::write(&stage, &bytes)?;
                        crate::continuous::Stage::open(&store, "gate", &stage)?
                            .publish(&db, &store, 1., 2.)?;
                        files.push(stage.with_extension("mp4"));
                    } else {
                        let segment = source(temp.path(), i)?;
                        fs::write(&segment.path, &bytes)?;
                        save(&db, &store, &cfg.camera[0], &segment)?;
                        files.push(store.media.join(format!("motion-clip-{i}.mp4")));
                    }
                }
                let table = if continuous {
                    "kestrel_continuous_clips"
                } else {
                    "motion_clips"
                };
                db.execute(&format!("UPDATE {table} SET state=2"), [])?;
                persist_claims(&db)?;
                let held = store
                    .media
                    .join(RETIRING)
                    .join(files[0].file_name().unwrap());
                let checks = Cell::new(0);
                let stopped = || {
                    if !db.is_autocommit() && held.exists() == moved {
                        checks.set(checks.get() + 1);
                    }
                    checks.get() >= if moved { 2 } else { 3 }
                };
                replay(&db, &store, stopped, || {
                    assert!(db.is_autocommit() && !stopped());
                    Ok(())
                })?;
                assert!(stopped());
                assert_eq!((files[0].exists(), held.exists()), (!moved, moved));
                assert_eq!(fs::read(if moved { &held } else { &files[0] })?, bytes);
                assert_eq!(fs::read(&files[1])?, bytes);
                assert_eq!(db.query_one(&format!("SELECT count(*) FROM {table} JOIN recordings USING(path) WHERE state=2"),[],|r|r.get::<_,usize>(0))?,2);
                replay(&db, &store, || false, || Ok(()))?;
                assert!(!held.exists() && !files.iter().any(|p| p.exists()));
                assert!(!db.prepare("SELECT 1 FROM recordings")?.exists([])?);
            }
        }
        Ok(())
    }

    #[test]
    fn shutdown_during_expiry_hash_keeps_the_claim_replayable() -> Result<()> {
        use std::cell::Cell;
        for moved in [false, true] {
            let (temp, cfg, store, db) = setup()?;
            let seg = source(temp.path(), 0)?;
            fs::write(&seg.path, vec![0x62; 5 * 65536])?;
            save(&db, &store, &cfg.camera[0], &seg)?;
            let file = store.media.join("motion-clip-0.mp4");
            let held = store.media.join(RETIRING).join("motion-clip-0.mp4");
            let checks = Cell::new(0);
            let batch = Retention::default().expire_until(&db, &store, 10., None, |_| {
                // Check for shutdown during the second hash block of
                // the active transaction, before or after the rename.
                if !db.is_autocommit() && held.exists() == moved {
                    checks.set(checks.get() + 1);
                }
                checks.get() >= if moved { 2 } else { 3 }
            })?;
            assert_eq!((batch.processed, batch.removed_bytes), (0, 0));
            assert_eq!((file.exists(), held.exists()), (!moved, moved));
            let retained: usize = db.query_one(
                "SELECT count(*) FROM main.kestrel_motion_expiry
                 JOIN motion_clips USING(path,state) JOIN recordings USING(path)",
                [],
                |r| r.get(0),
            )?;
            assert_eq!(retained, 1);
            assert_eq!(
                db.query_one("SELECT count(*) FROM motion_disputes", [], |r| r
                    .get::<_, usize>(0))?,
                0
            );
            recover(&db, &store)?;
            assert!(!file.exists() && !held.exists());
            assert_eq!(
                db.query_one("SELECT count(*) FROM recordings", [], |r| r
                    .get::<_, usize>(0))?,
                0
            );
        }
        Ok(())
    }

    #[test]
    fn shutdown_between_clips_stops_new_expiry_claims() -> Result<()> {
        let (temp, cfg, store, db) = setup()?;
        for i in 0..3 {
            save(&db, &store, &cfg.camera[0], &source(temp.path(), i)?)?;
        }
        let mut sweep = Retention::default();
        let batch = sweep.expire_until(&db, &store, 10., None, |processed| processed != 0)?;
        assert_eq!((batch.processed, batch.removed_bytes), (1, 6));
        assert_eq!(
            db.query_one("SELECT COUNT(*) FROM motion_clips WHERE state=1", [], |r| r
                .get::<_, usize>(0))?,
            2
        );
        assert_eq!(sweep.expire(&db, &store, 10.)?.processed, 2);
        Ok(())
    }

    #[test]
    fn legacy_and_inconsistent_claims_are_held_without_blocking_new_retirements() -> Result<()> {
        let (temp, cfg, store, db) = setup()?;
        for i in 0..3 {
            save(&db, &store, &cfg.camera[0], &source(temp.path(), i)?)?;
        }
        db.execute("UPDATE motion_clips SET state=2 WHERE start_time=0", [])?;
        persist_claims(&db)?;
        db.execute_batch(
            "UPDATE motion_clips SET state=1 WHERE start_time=0;
            UPDATE motion_clips SET state=2 WHERE start_time=1;",
        )?;
        recover(&db, &store)?;
        assert_eq!(expire(&db, &store, 10.)?, 1);
        for i in 0..2 {
            assert_eq!(
                fs::read(store.media.join(format!("motion-clip-{i}.mp4")))?,
                b"motion"
            );
        }
        Ok(())
    }

    #[test]
    fn staging_honors_the_busy_handler_before_reading_journal_state() -> Result<()> {
        use std::sync::atomic::{AtomicBool, Ordering};

        let (temp, cfg, store, mut db) = setup()?;
        let blocker = Connection::open(store.root.join("index.db"))?;
        blocker.execute_batch("BEGIN IMMEDIATE")?;
        // A read-to-write upgrade can skip the busy handler altogether.
        // Observe the first retry opportunity without relying on a timer.
        static BUSY: AtomicBool = AtomicBool::new(false);
        db.busy_handler(Some(|_| {
            BUSY.store(true, Ordering::Relaxed);
            false
        }))?;
        let error = save(&db, &store, &cfg.camera[0], &source(temp.path(), 0)?).unwrap_err();
        assert_eq!(
            error
                .downcast_ref::<rusqlite::Error>()
                .and_then(|e| e.sqlite_error_code()),
            Some(rusqlite::ErrorCode::DatabaseBusy)
        );
        assert!(BUSY.load(Ordering::Relaxed));
        assert_eq!(fs::read(store.media.join("motion-clip-0.part"))?, b"motion");
        blocker.execute_batch("ROLLBACK")?;
        Ok(())
    }

    #[test]
    fn restored_conflicts_cannot_displace_another_clips_dispute() -> Result<()> {
        let (temp, cfg, store, db) = setup()?;
        for i in 0..3 {
            save(&db, &store, &cfg.camera[0], &source(temp.path(), i)?)?;
        }
        db.execute_batch(
            "CREATE UNIQUE INDEX one_per_camera ON motion_disputes(camera);
             INSERT INTO motion_disputes SELECT * FROM motion_clips WHERE start_time=0;",
        )?;
        let changed = store.media.join("motion-clip-1.mp4");
        fs::write(&changed, b"replacement")?;
        expire(&db, &store, 10.)?;
        drop(db);
        let db = store.open_index()?;
        recover(&db, &store)?;
        expire(&db, &store, 10.)?;
        assert_eq!(fs::read(store.media.join("motion-clip-0.mp4"))?, b"motion");
        assert_eq!(fs::read(changed)?, b"replacement");
        assert!(!store.media.join("motion-clip-2.mp4").exists());
        assert_eq!(
            db.query_one("SELECT start_time FROM motion_disputes", [], |r| r
                .get::<_, f64>(0))?,
            0.
        );
        db.execute_batch("DROP INDEX one_per_camera")?;
        recover(&db, &store)?;
        assert_eq!(
            db.query_one("SELECT count(*) FROM motion_disputes", [], |r| r
                .get::<_, u32>(0))?,
            2
        );
        Ok(())
    }

    #[test]
    fn restored_journal_cannot_borrow_a_differently_spelled_origin() -> Result<()> {
        let (temp, cfg, store) = blank()?;
        let db = store.open_index()?;
        db.execute_batch(
            "CREATE TABLE motion_clips(path TEXT PRIMARY KEY COLLATE NOCASE, camera,
                 start_time, end_time, bytes, inode, modified, state);",
        )?;
        tables(&db)?;
        db.execute_batch(
            "CREATE TEMP TRIGGER move_binding AFTER INSERT ON recordings BEGIN
                 UPDATE motion_origins SET path=upper(path);
             END;",
        )?;
        // The write must roll back to a replayable, bound intent.
        assert!(save(&db, &store, &cfg.camera[0], &source(temp.path(), 0)?).is_err());
        db.execute_batch(
            "DROP TRIGGER move_binding;
             CREATE TEMP TRIGGER move_both AFTER INSERT ON recordings BEGIN
                 UPDATE motion_clips SET path=upper(path);
                 UPDATE motion_origins SET path=upper(path);
             END;",
        )?;
        assert!(recover(&db, &store).is_err());
        db.execute_batch(
            "DROP TRIGGER move_both;
             UPDATE motion_origins SET path=upper(path);",
        )?;
        drop(db);
        let path = store.root.join("motion-clip-0.mp4");
        for _ in 0..2 {
            let db = store.open_index()?;
            assert_eq!(prepare(&db, &cfg, &store, 100)?, 94);
            assert_eq!(
                db.query_one("SELECT count(*) FROM recordings", [], |r| r
                    .get::<_, u32>(0))?,
                0
            );
            assert_eq!(fs::read(&path)?, b"motion");
        }
        let db = store.open_index()?;
        db.execute(
            "UPDATE motion_origins SET path=?1",
            [path.to_str().unwrap()],
        )?;
        assert_eq!(prepare(&db, &cfg, &store, 100)?, 100);
        assert_eq!(
            db.query_one("SELECT path FROM recordings", [], |r| r.get::<_, String>(0))?,
            path.to_str().unwrap()
        );
        Ok(())
    }

    #[test]
    fn restored_conflicts_in_origins_hold_expiry_and_replay() -> Result<()> {
        let (temp, cfg, store) = blank()?;
        let db = store.open_index()?;
        db.execute_batch("CREATE TABLE motion_origins(path TEXT COLLATE NOCASE,source TEXT)")?;
        tables(&db)?;
        for i in 0..4 {
            save(&db, &store, &cfg.camera[0], &source(temp.path(), i)?)?;
        }
        db.execute_batch(
            "UPDATE motion_clips SET state=2 WHERE start_time=0;
             INSERT INTO motion_origins SELECT CAST(path AS BLOB),'other' FROM motion_clips WHERE start_time=0;
             INSERT INTO motion_origins SELECT upper(path),'sibling' FROM motion_clips WHERE start_time=1;
             DELETE FROM motion_origins WHERE path IN (SELECT path FROM motion_clips WHERE start_time=2);
             INSERT INTO motion_origins SELECT upper(path),'alias' FROM motion_clips WHERE start_time=2;",
        )?;
        persist_claims(&db)?;
        drop(db);
        let db = store.open_index()?;
        recover(&db, &store)?;
        assert_eq!(expire(&db, &store, 10.)?, 1);
        for i in 0..3 {
            assert_eq!(
                fs::read(store.media.join(format!("motion-clip-{i}.mp4")))?,
                b"motion"
            );
        }
        assert!(!store.media.join("motion-clip-3.mp4").exists());
        assert_eq!(
            db.query_one("SELECT count(*) FROM motion_origins", [], |r| r
                .get::<_, u32>(0))?,
            5
        );
        Ok(())
    }

    #[test]
    fn restored_conflicts_cannot_replace_a_different_stream_binding() -> Result<()> {
        let (temp, cfg, store) = blank()?;
        let db = store.open_index()?;
        db.execute_batch(
            "CREATE TABLE motion_origins(path TEXT PRIMARY KEY,
                 source TEXT UNIQUE ON CONFLICT REPLACE)",
        )?;
        tables(&db)?;
        save(&db, &store, &cfg.camera[0], &source(temp.path(), 0)?)?;
        assert!(save(&db, &store, &cfg.camera[0], &source(temp.path(), 1)?).is_err());
        let bound = db.query_one("SELECT path FROM motion_origins", [], |r| {
            r.get::<_, String>(0)
        })?;
        assert_eq!(Path::new(&bound), store.root.join("motion-clip-0.mp4"));
        assert_eq!(fs::read(bound)?, b"motion");
        assert_eq!(fs::read(store.media.join("motion-clip-1.part"))?, b"motion");
        Ok(())
    }

    #[test]
    fn restored_conflicts_prevent_staging_over_a_binary_binding() -> Result<()> {
        let (temp, cfg, store, db) = setup()?;
        let path = store.root.join("motion-clip-0.mp4");
        db.execute(
            "INSERT INTO motion_origins(path,source) VALUES(?1,'old')",
            [path.as_os_str().as_encoded_bytes()],
        )?;
        assert!(save(&db, &store, &cfg.camera[0], &source(temp.path(), 0)?).is_err());
        recover(&db, &store)?;
        assert!(!path.exists());
        assert_eq!(fs::read(path.with_extension("part"))?, b"motion");
        assert_eq!(
            db.query_one("SELECT source FROM motion_origins", [], |r| r
                .get::<_, String>(0))?,
            "old"
        );
        Ok(())
    }

    #[test]
    fn sparse_alias_indexes_track_changes_without_scanning_published_history() -> Result<()> {
        let (_temp, _cfg, store, mut db) = setup()?;
        let target = store.root.join("motion-example.mp4");
        let path = target.to_str().unwrap();
        db.execute_batch(
            "WITH RECURSIVE n(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM n WHERE i<5000)
             INSERT INTO recordings SELECT 'gate','/store/motion-'||i||'.mp4',i,i+1,6 FROM n;",
        )?;
        crate::store::prepare_camera_time(&db, u64::MAX)?;
        // A full scan of even one table exceeds this instruction budget.
        db.progress_handler(10000, Some(|| true))?;
        assert!(!alias_claim(&db, path)?);
        db.progress_handler(0, None::<fn() -> bool>)?;
        db.execute(
            "INSERT INTO recordings VALUES('other',?1,1,2,6)",
            [format!("{path}/.")],
        )?;
        assert!(alias_claim(&db, path)?);
        db.execute_batch("UPDATE recordings SET path='other.mp4' WHERE camera='other'")?;
        assert!(!alias_claim(&db, path)?);
        Ok(())
    }

    #[test]
    fn restored_claims_under_other_names_preserve_motion_files() -> Result<()> {
        let (temp, cfg, store, db) = setup()?;
        for i in 0..7 {
            save(&db, &store, &cfg.camera[0], &source(temp.path(), i)?)?;
        }
        db.execute_batch("UPDATE motion_clips SET state=2 WHERE start_time<3;")?;
        persist_claims(&db)?;
        db.execute_batch(
            "INSERT INTO recordings
               SELECT 'other','./motion-clip-0.mp4',100,101,bytes FROM recordings WHERE start_time=0;
             INSERT INTO motion_clips
               SELECT CAST('/media/frigate/recordings/motion-clip-1.mp4' AS BLOB),
                      camera,start_time,end_time,bytes,inode,modified,0 FROM motion_clips WHERE start_time=1;
             INSERT INTO kestrel_motion_expiry
               SELECT 'motion-clip-2.mp4',camera,start_time,end_time,bytes,inode,modified,state,cutoff
               FROM kestrel_motion_expiry WHERE start_time=2;
             INSERT INTO motion_origins VALUES('old/../motion-clip-3.mp4','other',NULL);
             INSERT INTO recordings
               SELECT 'other',replace(path,'/motion-','//motion-'),100,101,bytes
               FROM recordings WHERE start_time=4;
             INSERT INTO motion_clips
               SELECT 'motion-clip-5.mp4',camera,start_time,end_time,bytes,inode,modified,1
               FROM motion_clips WHERE start_time=5;
             INSERT INTO recordings VALUES('other','old/motion-clip-6.mp4',100,101,6);",
        )?;
        drop(db);
        let db = store.open_index()?;
        recover(&db, &store)?;
        crate::store::prepare_camera_time(&db, u64::MAX)?;
        let expired = expire(&db, &store, 10.)?;
        let file = |i| store.media.join(format!("motion-clip-{i}.mp4"));
        let kept: Vec<_> = (0..7).filter(|&i| file(i).exists()).collect();
        assert_eq!(kept, [0, 1, 2, 3, 4, 5]);
        assert_eq!(expired, 1);
        for i in kept {
            assert_eq!(fs::read(file(i))?, b"motion");
        }
        let rows: (u32, u32, u32, u32) = db.query_one(
            "SELECT (SELECT count(*) FROM recordings), (SELECT count(*) FROM motion_clips),
                    (SELECT count(*) FROM motion_origins), (SELECT count(*) FROM kestrel_motion_expiry)",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )?;
        assert_eq!(rows, (9, 8, 7, 4));
        Ok(())
    }

    #[test]
    fn restored_dispute_aliases_hold_replay_and_new_expiry() -> Result<()> {
        let (temp, cfg, store, db) = setup()?;
        for i in 0..5 {
            save(&db, &store, &cfg.camera[0], &source(temp.path(), i)?)?;
        }
        db.execute_batch(
            "UPDATE motion_clips SET state=2 WHERE start_time<2;
             INSERT INTO motion_disputes SELECT * FROM motion_clips;
             UPDATE motion_disputes SET path=CASE start_time
               WHEN 0 THEN './motion-clip-0.mp4'
               WHEN 1 THEN CAST('/media/frigate/recordings/motion-clip-1.mp4' AS BLOB)
               WHEN 2 THEN CAST('motion-clip-2.mp4' AS BLOB)
               WHEN 3 THEN replace(path,'/motion-','/./motion-')
               ELSE '/other/store/motion-clip-4.mp4' END;",
        )?;
        persist_claims(&db)?;
        drop(db);
        let db = store.open_index()?;
        recover(&db, &store)?;
        let expired = expire(&db, &store, 10.)?;
        let remaining: Vec<_> = (0..5)
            .filter(|i| store.media.join(format!("motion-clip-{i}.mp4")).exists())
            .collect();
        assert_eq!(remaining, [0, 1, 2, 3]);
        assert_eq!(expired, 1);
        for i in remaining {
            assert_eq!(
                fs::read(store.media.join(format!("motion-clip-{i}.mp4")))?,
                b"motion"
            );
        }
        let counts: (u32, u32, u32, u32) = db.query_one(
            "SELECT (SELECT count(*) FROM recordings), (SELECT count(*) FROM motion_clips),
                    (SELECT count(*) FROM kestrel_motion_expiry), (SELECT count(*) FROM motion_disputes)",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )?;
        assert_eq!(counts, (4, 4, 2, 5));
        Ok(())
    }

    #[test]
    fn existing_disputes_block_new_expiry_and_replay() -> Result<()> {
        let (temp, cfg, store, db) = setup()?;
        for i in 0..5 {
            save(&db, &store, &cfg.camera[0], &source(temp.path(), i)?)?;
        }
        db.execute_batch(
            "UPDATE motion_clips SET state=2 WHERE start_time<2;
             INSERT INTO motion_disputes
             SELECT path,camera,start_time,end_time,bytes,inode,modified,2
             FROM motion_clips WHERE start_time<4;
             UPDATE motion_disputes SET path=CAST(path AS BLOB) WHERE start_time IN (1,3);",
        )?;
        persist_claims(&db)?;
        drop(db);
        let db = store.open_index()?;
        recover(&db, &store)?;
        let expired = expire(&db, &store, 10.)?;
        for i in 0..4 {
            let file = store.media.join(format!("motion-clip-{i}.mp4"));
            assert!(file.exists(), "lost disputed clip {i}");
            assert_eq!(fs::read(file)?, b"motion");
        }
        assert_eq!(expired, 1);
        assert!(!store.media.join("motion-clip-4.mp4").exists());
        let counts: (u32, u32, u32, u32) = db.query_one(
            "SELECT (SELECT count(*) FROM recordings), (SELECT count(*) FROM motion_clips),
                    (SELECT count(*) FROM kestrel_motion_expiry), (SELECT count(*) FROM motion_disputes)",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )?;
        assert_eq!(counts, (4, 4, 2, 4));
        Ok(())
    }

    #[test]
    fn restored_views_cannot_authorize_expiry_replay() -> Result<()> {
        for table in [
            "kestrel_motion_expiry",
            "recordings",
            "motion_clips",
            "motion_disputes",
            "motion_origins",
            "kestrel_protected",
        ] {
            let (temp, cfg, store, db) = setup()?;
            save(&db, &store, &cfg.camera[0], &source(temp.path(), 0)?)?;
            db.execute_batch("UPDATE motion_clips SET state=2")?;
            if table == "kestrel_motion_expiry" {
                db.execute_batch(
                    "DROP TABLE kestrel_motion_expiry;
                     CREATE VIEW Kestrel_Motion_Expiry AS
                     SELECT *,end_time+1 AS cutoff FROM motion_clips WHERE state=2;",
                )?;
                init(&db)?;
            } else {
                persist_claims(&db)?;
                db.execute_batch(&format!(
                    "ALTER TABLE {table} RENAME TO original;
                     CREATE VIEW {table} AS SELECT * FROM original;"
                ))?;
            }
            let result = recover(&db, &store);
            let file = store.media.join("motion-clip-0.mp4");
            assert!(file.exists(), "lost footage with {table} view: {result:?}");
            assert_eq!(fs::read(file)?, b"motion");
            assert!(result.is_err());
        }
        Ok(())
    }

    #[test]
    fn replay_holds_blob_aliases_even_with_text_primary_keys() -> Result<()> {
        let (temp, cfg, store, db) = setup()?;
        for i in 0..3 {
            save(&db, &store, &cfg.camera[0], &source(temp.path(), i)?)?;
        }
        db.execute_batch("UPDATE motion_clips SET state=2")?;
        persist_claims(&db)?;
        db.execute_batch(
            "INSERT INTO motion_clips
             SELECT CAST(path AS BLOB),camera,start_time,end_time,bytes,inode,modified,state
             FROM motion_clips WHERE start_time=0;
             INSERT INTO kestrel_motion_expiry
             SELECT CAST(path AS BLOB),camera,start_time,end_time,bytes,inode,modified,state,cutoff
             FROM kestrel_motion_expiry WHERE start_time=1;",
        )?;
        assert_eq!(recover(&db, &store)?, 0);
        for i in 0..2 {
            assert_eq!(
                fs::read(store.media.join(format!("motion-clip-{i}.mp4")))?,
                b"motion"
            );
        }
        assert!(!store.media.join("motion-clip-2.mp4").exists());
        let counts: (u32, u32, u32) = db.query_one(
            "SELECT (SELECT count(*) FROM recordings), (SELECT count(*) FROM motion_clips),
                    (SELECT count(*) FROM kestrel_motion_expiry)",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )?;
        assert_eq!(counts, (2, 3, 3));
        Ok(())
    }

    #[test]
    fn replay_requires_one_exact_journal_row_and_claim_before_unlinking() -> Result<()> {
        for change in [
            "UPDATE kestrel_motion_expiry SET path=upper(path)",
            "INSERT INTO kestrel_motion_expiry SELECT * FROM kestrel_motion_expiry",
            "INSERT INTO motion_clips SELECT * FROM motion_clips",
        ] {
            let (temp, cfg, store, db) = setup()?;
            save(&db, &store, &cfg.camera[0], &source(temp.path(), 1)?)?;
            db.execute_batch(
                "DROP TABLE kestrel_motion_expiry;
                 CREATE TABLE kestrel_motion_expiry(path TEXT COLLATE NOCASE, camera, start_time,
                    end_time, bytes, inode, modified, state, cutoff REAL);
                 ALTER TABLE motion_clips RENAME TO original;
                 CREATE TABLE motion_clips AS SELECT * FROM original;
                 UPDATE motion_clips SET state=2;",
            )?;
            persist_claims(&db)?;
            db.execute_batch(change)?;
            let result = recover(&db, &store);
            let clip = store.media.join("motion-clip-1.mp4");
            assert!(clip.exists(), "lost footage after {change}: {result:?}");
            assert_eq!(result?, 0);
            assert_eq!(fs::read(&clip)?, b"motion");
            assert_eq!(
                db.query_one("SELECT count(*) FROM recordings", [], |r| r
                    .get::<_, i32>(0))?,
                1
            );
        }
        Ok(())
    }

    #[test]
    fn retention_paths_check_both_blob_encodings_without_holding_neighbors() -> Result<()> {
        let path = "/media/frigate/recordings/store/gate.mp4";
        for encoding in ["UTF-16le", "UTF-16be"] {
            let mut db = Connection::open_in_memory()?;
            db.execute_batch(&format!(
                "PRAGMA encoding='{encoding}';
                 CREATE TABLE recordings(path TEXT PRIMARY KEY);
                 INSERT INTO recordings VALUES('/old/gate.mp4'),('other/gate.mp4'),(x'ff');"
            ))?;
            db.execute("INSERT INTO recordings VALUES(?1)", [path])?;
            let tx = db.transaction()?;
            index_retention_paths(&tx)?;
            tx.commit()?;
            for alias in [
                "./gate.mp4",
                "/media/frigate/recordings/gate.mp4",
                "/media/frigate/recordings/store/.kestrel-expiring/gate.mp4",
            ] {
                for encoded in [false, true] {
                    let tx = db.transaction()?;
                    assert!(!competing_path(&tx, "recordings", path)?);
                    if encoded {
                        tx.execute("INSERT INTO recordings VALUES(CAST(?1 AS BLOB))", [alias])?;
                    } else {
                        tx.execute("INSERT INTO recordings VALUES(?1)", [alias.as_bytes()])?;
                    }
                    assert!(competing_path(&tx, "recordings", path)?);
                }
            }
        }
        Ok(())
    }

    #[test]
    fn motion_expiry_holds_other_journals_until_repair() -> Result<()> {
        let (temp, cfg, store, db) = setup()?;
        crate::continuous::init_expiry(&db)?;
        for i in 0..4 {
            save(&db, &store, &cfg.camera[0], &source(temp.path(), i)?)?;
        }
        db.execute_batch(
            "UPDATE motion_clips SET state=2 WHERE start_time=0;
             INSERT INTO kestrel_continuous_clips VALUES
                ('./.kestrel-expiring/motion-clip-0.mp4','other',1,2,4,1,'old',1,3);
             INSERT INTO kestrel_continuous_clips
                SELECT path,'other',1,2,4,1,'old',1,2 FROM motion_clips WHERE start_time=1;
             INSERT INTO recordings VALUES('other','./motion-clip-2.mp4',1,100,6);",
        )?;
        persist_claims(&db)?;
        let file = |i| store.media.join(format!("motion-clip-{i}.mp4"));
        recover(&db, &store)?;
        let processed = expire(&db, &store, 10.)?;
        assert!(!file(3).exists());
        for i in 0..3 {
            assert_eq!(
                fs::read(file(i)).ok().as_deref(),
                Some(b"motion".as_slice()),
                "clip {i}"
            );
        }
        assert_eq!(processed, 1);
        db.execute_batch(
            "DELETE FROM kestrel_continuous_clips; DELETE FROM recordings WHERE camera='other';",
        )?;
        recover(&db, &store)?;
        assert_eq!(expire(&db, &store, 10.)?, 2);
        assert!((0..3).all(|i| !file(i).exists()));
        Ok(())
    }

    #[test]
    fn standalone_pin_aliases_hold_motion_expiry_and_replay() -> Result<()> {
        let (temp, cfg, store, db) = setup()?;
        for i in 0..3 {
            save(&db, &store, &cfg.camera[0], &source(temp.path(), i)?)?;
        }
        db.execute_batch(
            "UPDATE motion_clips SET state=2 WHERE start_time=0;
             INSERT INTO kestrel_protected VALUES
               ('./.kestrel-expiring/motion-clip-0.mp4',1),
               (CAST('motion-clip-1.mp4' AS BLOB),2);",
        )?;
        persist_claims(&db)?;
        recover(&db, &store)?;
        assert_eq!(expire(&db, &store, 10.)?, 1);
        for i in 0..2 {
            assert_eq!(
                fs::read(store.media.join(format!("motion-clip-{i}.mp4")))?,
                b"motion"
            );
        }
        assert!(!store.media.join("motion-clip-2.mp4").exists());
        Ok(())
    }

    #[test]
    fn interrupted_retirement_cannot_consume_a_corrected_recording() -> Result<()> {
        let (temp, cfg, store, db) = setup()?;
        for i in 0..2 {
            save(&db, &store, &cfg.camera[0], &source(temp.path(), i)?)?;
        }
        // Stop after committing the claim but before moving the first file.
        let dir = store.media.join(RETIRING);
        fs::write(&dir, b"blocked")?;
        assert!(expire(&db, &store, 10.).is_err());
        fs::remove_file(&dir)?;
        assert_eq!(
            db.query_one(
                "SELECT state FROM motion_clips WHERE start_time=0",
                [],
                |r| r.get::<_, u8>(0)
            )?,
            2
        );
        drop(db);
        let db = store.open_index()?;
        db.execute_batch(
            "UPDATE motion_clips SET end_time=20 WHERE start_time=0;
             UPDATE recordings SET end_time=20 WHERE start_time=0;",
        )?;
        recover(&db, &store)?;
        assert_eq!(expire(&db, &store, 10.)?, 1);
        assert_eq!(fs::read(store.media.join("motion-clip-0.mp4"))?, b"motion");
        assert_eq!(
            db.query_one("SELECT end_time FROM recordings", [], |r| r
                .get::<_, f64>(0))?,
            20.
        );
        Ok(())
    }

    #[test]
    fn staging_requires_the_original_mark_bytes() -> Result<()> {
        let (temp, cfg, store, db) = setup()?;
        db.execute_batch(
            "CREATE TEMP TRIGGER erase AFTER INSERT ON motion_origins
             BEGIN UPDATE motion_origins SET kestrel_trigger_ms=NULL; END;",
        )?;
        assert!(save(&db, &store, &cfg.camera[0], &source(temp.path(), 0)?).is_err());
        assert_eq!(recover(&db, &store)?, 6);
        assert_eq!(fs::read(store.media.join("motion-clip-0.part"))?, b"motion");
        let entries: i64 = db.query_one(
            "SELECT (SELECT COUNT(*) FROM recordings) + (SELECT COUNT(*) FROM motion_clips)
              + (SELECT COUNT(*) FROM motion_origins)",
            [],
            |r| r.get(0),
        )?;
        assert_eq!(entries, 0);
        Ok(())
    }

    #[test]
    fn removed_live_binding_cannot_be_mistaken_for_a_legacy_intent() -> Result<()> {
        let (temp, cfg, store, db) = setup()?;
        db.execute_batch(
            "CREATE TEMP TRIGGER unbind AFTER INSERT ON motion_origins
             BEGIN DELETE FROM motion_origins; END;",
        )?;
        assert!(save(&db, &store, &cfg.camera[0], &source(temp.path(), 0)?).is_err());
        assert_eq!(recover(&db, &store)?, 6);
        assert_eq!(fs::read(store.media.join("motion-clip-0.part"))?, b"motion");
        db.execute_batch("DROP TRIGGER temp.unbind")?;
        save(&db, &store, &cfg.camera[0], &source(temp.path(), 1)?)?;
        db.execute_batch(
            "DELETE FROM recordings; DELETE FROM motion_origins; UPDATE motion_clips SET state=0;",
        )?;
        assert_eq!(recover(&db, &store)?, 6);
        let counts = db.query_one(
            "SELECT state,(SELECT count(*) FROM recordings),(SELECT count(*) FROM motion_origins)
             FROM motion_clips",
            [],
            |r| {
                Ok((
                    r.get::<_, i32>(0)?,
                    r.get::<_, i32>(1)?,
                    r.get::<_, i32>(2)?,
                ))
            },
        )?;
        assert_eq!(counts, (1, 1, 0));
        Ok(())
    }

    #[test]
    fn expiry_cannot_create_its_own_recording_match() -> Result<()> {
        for (initial, trigger, remaining) in [
            (
                "UPDATE recordings SET camera='other'",
                "AFTER UPDATE OF state ON motion_clips WHEN NEW.state=2
                 BEGIN UPDATE recordings SET camera=NEW.camera WHERE path=NEW.path; END",
                1,
            ),
            (
                "ALTER TABLE recordings RENAME TO original;
                 CREATE TABLE recordings AS SELECT * FROM original;
                 UPDATE recordings SET camera='other';
                 INSERT INTO recordings SELECT * FROM recordings",
                "AFTER INSERT ON kestrel_motion_expiry BEGIN
                 DELETE FROM recordings WHERE rowid=2; END",
                2,
            ),
            (
                "DELETE FROM recordings",
                "AFTER INSERT ON kestrel_motion_expiry BEGIN
                 INSERT INTO recordings VALUES(NEW.camera,NEW.path,NEW.start_time,NEW.end_time,NEW.bytes); END",
                0,
            ),
        ] {
            let (temp, cfg, store, db) = setup()?;
            save(&db, &store, &cfg.camera[0], &source(temp.path(), 0)?)?;
            db.execute_batch(&format!("{initial}; CREATE TRIGGER sync_index {trigger};"))?;
            let result = expire(&db, &store, 10.);
            let clip = store.media.join("motion-clip-0.mp4");
            assert!(clip.exists(), "lost footage for {initial}: {result:?}");
            assert!(result.is_err());
            assert_eq!(recover(&db, &store)?, 0);
            assert_eq!(fs::read(&clip)?, b"motion");
            let rows: (i64, i64, i64, i64) = db.query_one(
                "SELECT state,(SELECT count(*) FROM kestrel_motion_expiry),
                        (SELECT count(*) FROM recordings),
                        (SELECT count(*) FROM recordings WHERE camera='other') FROM motion_clips",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )?;
            assert_eq!(rows, (1, 0, remaining, remaining));
            db.execute_batch("DROP TRIGGER sync_index")?;
            assert_eq!(expire(&db, &store, 10.)?, 1);
            assert_eq!(fs::read(&clip)?, b"motion");
        }
        Ok(())
    }

    #[test]
    fn expiry_cannot_commit_a_changed_claim() -> Result<()> {
        for edit in [
            "UPDATE motion_clips SET end_time=20; UPDATE recordings SET end_time=20;",
            "UPDATE motion_clips SET state=1;",
            "INSERT INTO motion_disputes SELECT * FROM motion_clips;",
            "INSERT INTO recordings VALUES('other','./motion-clip-0.mp4',20,21,6);",
        ] {
            let (temp, cfg, store, db) = setup()?;
            save(&db, &store, &cfg.camera[0], &source(temp.path(), 0)?)?;
            db.execute_batch(&format!(
                "CREATE TEMP TRIGGER change AFTER UPDATE OF state ON motion_clips
                 WHEN NEW.state=2 BEGIN {edit} END;"
            ))?;
            assert!(expire(&db, &store, 10.).is_err());
            assert_eq!(recover(&db, &store)?, 0);
            assert_eq!(fs::read(store.media.join("motion-clip-0.mp4"))?, b"motion");
            let row: (i64, f64) = db.query_one(
                "SELECT state,end_time FROM motion_clips JOIN recordings USING(path,end_time)",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )?;
            assert_eq!(row, (1, 1.));
            db.execute_batch("DROP TRIGGER temp.change")?;
            assert_eq!(expire(&db, &store, 10.)?, 1);
        }
        Ok(())
    }

    #[test]
    fn recreated_journal_rows_roll_back_to_a_replayable_expiry() -> Result<()> {
        for restore in [
            "INSERT INTO motion_clips VALUES(OLD.path,OLD.camera,OLD.start_time,OLD.end_time,
                OLD.bytes,OLD.inode,OLD.modified,1);",
            "INSERT INTO motion_origins(path,source) VALUES(OLD.path,'replacement');",
            "INSERT INTO motion_clips VALUES(CAST(OLD.path AS BLOB),OLD.camera,OLD.start_time,
                OLD.end_time,OLD.bytes,OLD.inode,OLD.modified,1);",
            "INSERT INTO recordings VALUES(OLD.camera,CAST(OLD.path AS BLOB),OLD.start_time,
                OLD.end_time,OLD.bytes);",
            "INSERT INTO recordings VALUES(OLD.camera,OLD.path,OLD.start_time,OLD.end_time,OLD.bytes);",
        ] {
            let (temp, cfg, store, db) = setup()?;
            save(&db, &store, &cfg.camera[0], &source(temp.path(), 0)?)?;
            db.execute_batch(&format!(
                "CREATE TEMP TRIGGER restore AFTER DELETE ON motion_clips BEGIN {restore} END;"
            ))?;
            assert!(expire(&db, &store, 10.).is_err());
            assert!(!store.media.join("motion-clip-0.mp4").exists());
            let row: (i64, String) = db.query_one(
                "SELECT state,source FROM motion_clips JOIN recordings USING(path)
                    JOIN motion_origins USING(path)",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )?;
            assert_eq!(row, (2, stream_identity(&cfg.camera[0])));
            db.execute_batch("DROP TRIGGER temp.restore")?;
            assert_eq!(recover(&db, &store)?, 0);
            let entries: i64 = db.query_one(
                "SELECT (SELECT COUNT(*) FROM recordings) + (SELECT COUNT(*) FROM motion_clips)
                  + (SELECT COUNT(*) FROM motion_origins)",
                [],
                |r| r.get(0),
            )?;
            assert_eq!(entries, 0);
        }
        Ok(())
    }

    #[test]
    fn ignored_publication_and_expiry_retain_replayable_intents() -> Result<()> {
        let (temp, cfg, store, db) = setup()?;
        let path = store.media.join("motion-clip-0.mp4");
        let state = || {
            db.query_row(
                "SELECT state, (SELECT COUNT(*) FROM recordings)
             FROM motion_clips JOIN motion_origins USING(path)",
                [],
                |r| Ok((r.get::<_, i32>(0)?, r.get::<_, u64>(1)?)),
            )
        };
        db.execute_batch(
            "CREATE TEMP TRIGGER skip BEFORE UPDATE ON motion_clips
             WHEN NEW.state=1 BEGIN SELECT RAISE(IGNORE); END;",
        )?;
        assert!(save(&db, &store, &cfg.camera[0], &source(temp.path(), 0)?).is_err());
        assert_eq!(fs::read(&path)?, b"motion");
        assert_eq!(state()?, (0, 0));
        db.execute_batch("DROP TRIGGER temp.skip")?;
        assert_eq!(recover(&db, &store)?, 0);
        assert_eq!(state()?, (1, 1));

        for table in ["recordings", "motion_origins", "motion_clips"] {
            db.execute_batch(&format!(
                "CREATE TEMP TRIGGER skip BEFORE DELETE ON {table}
                 BEGIN SELECT RAISE(IGNORE); END;"
            ))?;
            if table == "recordings" {
                assert!(expire(&db, &store, 10.).is_err());
            } else {
                assert!(recover(&db, &store).is_err());
            }
            assert!(!path.exists());
            assert_eq!(state()?, (2, 1));
            db.execute_batch("DROP TRIGGER temp.skip")?;
        }
        assert_eq!(recover(&db, &store)?, 0);
        assert!(state().optional()?.is_none());
        assert_eq!(
            db.query_row("SELECT COUNT(*) FROM recordings", [], |r| r
                .get::<_, u64>(0))?,
            0
        );
        Ok(())
    }

    #[test]
    fn replay_indexes_verified_finals_even_when_stage_cleanup_is_obstructed() -> Result<()> {
        let (temp, cfg, store, db) = setup()?;
        db.execute_batch("CREATE TEMP TRIGGER fail BEFORE INSERT ON recordings BEGIN SELECT RAISE(ABORT,'interrupted'); END;")?;
        for i in 0..2 {
            assert!(save(&db, &store, &cfg.camera[0], &source(temp.path(), i)?).is_err());
        }
        drop(db);
        let final_path = store.media.join("motion-clip-1.mp4");
        let duplicate = final_path.with_extension("part");
        fs::hard_link(&final_path, &duplicate)?;
        let obstruction = store.media.join(RETIRING);
        fs::write(&obstruction, b"untouched")?;
        for _ in 0..2 {
            let db = store.open_index()?;
            assert_eq!(prepare(&db, &cfg, &store, 100)?, 100);
            assert_eq!(
                db.query_one("SELECT COUNT(*) FROM recordings", [], |r| r
                    .get::<_, u32>(0))?,
                2
            );
            assert_eq!(fs::read(&final_path)?, b"motion");
            assert_eq!(fs::read(&duplicate)?, b"motion");
            assert_eq!(fs::read(&obstruction)?, b"untouched");
        }
        fs::remove_file(obstruction)?;
        let db = store.open_index()?;
        let batch = Retention::default().expire(&db, &store, 100.)?;
        assert_eq!((batch.processed, batch.removed_bytes), (2, 12));
        assert_eq!(batch.reserved_bytes, 6);
        assert!(!final_path.exists());
        assert_eq!(fs::read(&duplicate)?, b"motion");
        assert_eq!(prepare(&db, &cfg, &store, 100)?, 94);
        Ok(())
    }

    #[test]
    fn failed_index_commits_after_link_and_unlink_recover_on_reopen() -> Result<()> {
        let (temp, cfg, store, db) = setup()?;
        db.execute_batch(
            "CREATE TEMP TRIGGER fail_publish AFTER UPDATE OF state ON motion_clips
             WHEN NEW.state=1 BEGIN SELECT RAISE(ABORT,'interrupted publish'); END;",
        )?;
        let clip = |i| store.media.join(format!("motion-clip-{i}.mp4"));
        for i in 0..2 {
            let seg = source(temp.path(), i)?;
            let err = save(&db, &store, &cfg.camera[0], &seg).unwrap_err();
            assert!(err.to_string().contains("interrupted publish"));
            assert_eq!(fs::read(clip(i))?, b"motion");
        }
        drop(db);
        // Both names may have survived a crash. Only the actual staging
        // link can be cleaned up. A replacement must remain untouched.
        let link = clip(0).with_extension("part");
        let other = clip(1).with_extension("part");
        fs::hard_link(clip(0), &link)?;
        fs::write(&other, b"other")?;
        let db = store.open_index()?;
        assert_eq!(recover(&db, &store)?, 5);
        assert_eq!(
            db.query_row(
                "SELECT COUNT(*) FROM motion_origins WHERE kestrel_trigger_ms=?1",
                [500u32.to_le_bytes()],
                |r| r.get::<_, u32>(0)
            )?,
            2
        );
        assert!(!link.exists());
        assert_eq!(fs::read(&other)?, b"other");
        db.execute_batch(
            "CREATE TEMP TRIGGER fail_expire AFTER DELETE ON motion_origins
             BEGIN SELECT RAISE(ABORT,'interrupted expiry'); END;",
        )?;
        let err = expire(&db, &store, 1.5).unwrap_err();
        assert!(err.to_string().contains("interrupted expiry"));
        assert!(!clip(0).exists());
        drop(db);

        let db = store.open_index()?;
        assert_eq!(recover(&db, &store)?, 5);
        assert_eq!(recover(&db, &store)?, 5);
        assert_eq!(fs::read(clip(1))?, b"motion");
        assert_eq!(fs::read(other)?, b"other");
        let counts: (u32, u32, u32, String) = db.query_row(
            "SELECT (SELECT COUNT(*) FROM recordings), (SELECT COUNT(*) FROM motion_clips),
                    (SELECT COUNT(*) FROM motion_origins), source
             FROM recordings JOIN motion_clips USING(path) JOIN motion_origins USING(path)
             WHERE state=1 AND recordings.start_time=1",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )?;
        assert_eq!(counts, (1, 1, 1, stream_identity(&cfg.camera[0])));
        let marks: Vec<u8> =
            db.query_row("SELECT kestrel_trigger_ms FROM motion_origins", [], |r| {
                r.get(0)
            })?;
        assert_eq!(marks, 500u32.to_le_bytes());
        Ok(())
    }

    #[test]
    fn expiry_reports_bounded_progress_until_the_cutoff() -> Result<()> {
        let (_temp, _cfg, store, db) = setup()?;
        // Already missing files are still progress through the journal.
        for end in 1..=35 {
            let path = store.root.join(format!("motion-{end}.mp4"));
            db.execute(
                "INSERT INTO motion_clips(path,camera,start_time,end_time,bytes,inode,modified,state)
                 VALUES(?1,'sample',0,?2,1,1,'0-0:sha256:'||lower(hex(zeroblob(32))),1)",
                (path.to_str().unwrap(), end),
            )?;
        }
        assert_eq!(expire(&db, &store, 35.)?, 32);
        assert_eq!(expire(&db, &store, 35.)?, 2);
        assert_eq!(expire(&db, &store, 35.)?, 0);
        assert_eq!(expire(&db, &store, 36.)?, 1);
        Ok(())
    }

    #[test]
    fn retention_only_removes_unchanged_owned_motion_clips() -> Result<()> {
        let (temp, cfg, store, db) = setup()?;
        fs::write(store.root.join("other.mp4"), b"unrelated")?;
        for i in 0..3 {
            let path = temp.path().join(format!("a{i}.part"));
            fs::write(&path, b"motion")?;
            let start = [10., 20., 55.][i];
            save(
                &db,
                &store,
                &cfg.camera[0],
                &Segment {
                    path,
                    start,
                    end: start + 10.,
                    triggers: None,
                },
            )?;
        }
        assert_eq!(
            db.query_row("SELECT COUNT(*) FROM motion_events", [], |r| r
                .get::<_, u32>(0))?,
            2
        );
        db.execute("UPDATE motion_clips SET state=2 WHERE start_time=10", [])?;
        persist_claims(&db)?;
        recover(&db, &store)?;
        assert!(!store.root.join("motion-a0.mp4").exists());
        assert_eq!(expire(&db, &store, 31.)?, 1);
        assert!(!store.root.join("motion-a1.mp4").exists());
        let recent = store.root.join("motion-a2.mp4");
        assert!(recent.is_file());
        fs::remove_file(&recent)?;
        symlink("other.mp4", &recent)?;
        assert_eq!(expire(&db, &store, 80.)?, 1);
        assert_eq!(recover(&db, &store)?, 0);
        assert!(recent.is_symlink());
        assert_eq!(fs::read(store.root.join("other.mp4"))?, b"unrelated");
        assert_eq!(
            db.query_row("SELECT COUNT(*) FROM motion_disputes", [], |r| r
                .get::<_, i32>(0))?,
            1
        );
        assert_eq!(
            db.query_row("SELECT COUNT(*) FROM recordings", [], |r| r
                .get::<_, i32>(0))?,
            0
        );
        Ok(())
    }

    #[test]
    fn replacement_between_initial_check_and_move_is_never_unlinked() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let target = dir.path().join("motion-test.mp4");
        let held = dir.path().join(RETIRING).join("motion-test.mp4");
        fs::write(&target, b"motion")?;
        let original = target.metadata()?.ino();
        let identify = |p: &Path| -> Result<Identity> {
            if !p.try_exists()? {
                return Ok(Identity::Missing);
            }
            Ok(if p.metadata()?.ino() == original {
                Identity::Owned
            } else {
                Identity::Changed
            })
        };
        let checked = identify(&target)?;
        fs::rename(&target, dir.path().join("original"))?;
        fs::write(&target, b"replacement")?;
        assert!(!retire(&target, checked, true, identify, || Ok(()))?);
        assert_eq!(fs::read(&target)?, b"replacement");
        assert!(!held.exists());

        // Another file arrives after the move. Restoring the first
        // replacement must not clobber the second one.
        let raced = |p: &Path| -> Result<Identity> {
            let state = identify(p)?;
            if state == Identity::Changed && !target.try_exists()? {
                fs::write(&target, b"second")?;
            }
            Ok(state)
        };
        assert!(!retire(&target, Identity::Owned, true, raced, || Ok(()))?);
        assert_eq!(fs::read(held)?, b"replacement");
        assert_eq!(fs::read(target)?, b"second");
        Ok(())
    }

    #[test]
    fn private_expiry_claims_hold_interrupted_moves_and_new_retirements() -> Result<()> {
        let (temp, cfg, store, db) = setup()?;
        let private = store.media.join(RETIRING);
        fs::DirBuilder::new().mode(0o700).create(&private)?;
        let clip = |i| store.media.join(format!("motion-clip-{i}.mp4"));
        let held = |i| private.join(format!("motion-clip-{i}.mp4"));
        for i in 0..5 {
            save(&db, &store, &cfg.camera[0], &source(temp.path(), i)?)?;
        }
        db.execute_batch("UPDATE motion_clips SET state=2 WHERE start_time<2")?;
        persist_claims(&db)?;
        fs::rename(clip(0), held(0))?;
        fs::rename(clip(1), held(1))?;
        db.execute_batch(
            "INSERT INTO motion_disputes
               SELECT '.kestrel-expiring/motion-clip-0.mp4',camera,start_time,end_time,bytes,inode,modified,state
               FROM motion_clips WHERE start_time=0;
             INSERT INTO recordings
               SELECT 'other',replace(path,'/motion-','/.kestrel-expiring/motion-'),100,101,bytes
               FROM recordings WHERE start_time=1;
             INSERT INTO motion_origins VALUES(CAST('./.kestrel-expiring/motion-clip-2.mp4' AS BLOB),'other',NULL);
             INSERT INTO motion_disputes
               SELECT CAST(replace(path,'/motion-','/.kestrel-expiring/motion-') AS BLOB),
                      camera,start_time,end_time,bytes,inode,modified,state
               FROM motion_clips WHERE start_time=3;",
        )?;
        drop(db);
        let db = store.open_index()?;
        recover(&db, &store)?;
        crate::store::prepare_camera_time(&db, u64::MAX)?;
        let expired = expire(&db, &store, 10.)?;
        recover(&db, &store)?;
        assert_eq!(
            (
                held(0).exists(),
                held(1).exists(),
                clip(2).exists(),
                clip(3).exists(),
                clip(4).exists()
            ),
            (true, true, true, true, false)
        );
        for file in [held(0), held(1), clip(2), clip(3)] {
            assert_eq!(fs::read(file)?, b"motion");
        }
        assert_eq!(expired, 1);
        let counts: (u32, u32, u32, u32) = db.query_one(
            "SELECT (SELECT count(*) FROM recordings), (SELECT count(*) FROM motion_clips),
                    (SELECT count(*) FROM kestrel_motion_expiry), (SELECT count(*) FROM motion_disputes)",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )?;
        assert_eq!(counts, (5, 4, 2, 2));
        Ok(())
    }

    #[test]
    fn interrupted_expiry_resumes_only_an_uncontested_private_move() -> Result<()> {
        let (temp, cfg, store, db) = setup()?;
        let private = store.media.join(RETIRING);
        fs::DirBuilder::new().mode(0o700).create(&private)?;
        let clip = |i| store.media.join(format!("motion-clip-{i}.mp4"));
        let held = |i| private.join(format!("motion-clip-{i}.mp4"));
        for i in 0..4 {
            save(&db, &store, &cfg.camera[0], &source(temp.path(), i)?)?;
        }
        db.execute("UPDATE motion_clips SET state=2", [])?;
        persist_claims(&db)?;
        fs::rename(clip(0), held(0))?;
        fs::write(held(1), b"already here")?;
        fs::rename(clip(2), held(2))?;
        fs::write(clip(2), b"replacement")?;
        fs::rename(clip(3), held(3))?;
        fs::write(held(3), b"changed")?;
        recover(&db, &store)?;
        recover(&db, &store)?;
        assert!(!held(0).exists());
        assert_eq!(fs::read(clip(1))?, b"motion");
        assert_eq!(fs::read(held(1))?, b"already here");
        assert_eq!(fs::read(clip(2))?, b"replacement");
        assert_eq!(fs::read(held(2))?, b"motion");
        assert_eq!(fs::read(held(3))?, b"changed");
        assert_eq!(
            db.query_row("SELECT COUNT(*) FROM motion_disputes", [], |r| r
                .get::<_, u32>(0))?,
            3
        );
        Ok(())
    }

    #[test]
    fn expiry_rejects_a_redirected_private_directory() -> Result<()> {
        let (temp, cfg, store, db) = setup()?;
        save(&db, &store, &cfg.camera[0], &source(temp.path(), 0)?)?;
        let other = tempfile::tempdir()?;
        symlink(other.path(), store.media.join(RETIRING))?;
        assert!(expire(&db, &store, 10.).is_err());
        assert!(recover(&db, &store).is_err());
        assert!(!cfg.motion_only);
        assert!(prepare(&db, &cfg, &store, 1024).is_err());
        assert_eq!(other.path().read_dir()?.count(), 0);
        assert_eq!(fs::read(store.media.join("motion-clip-0.mp4"))?, b"motion");
        Ok(())
    }

    #[test]
    fn expiry_preserves_same_metadata_edits_before_and_after_a_private_move() -> Result<()> {
        let (temp, cfg, store, db) = setup()?;
        for i in 0..3 {
            save(&db, &store, &cfg.camera[0], &source(temp.path(), i)?)?;
        }
        let public = store.media.join("motion-clip-0.mp4");
        let private = store.media.join(RETIRING);
        fs::DirBuilder::new().mode(0o700).create(&private)?;
        let moved = private.join("motion-clip-1.mp4");
        db.execute("UPDATE motion_clips SET state=2 WHERE start_time=1", [])?;
        persist_claims(&db)?;
        fs::rename(store.media.join("motion-clip-1.mp4"), &moved)?;
        for path in [&public, &moved] {
            let time = path.metadata()?.modified()?;
            fs::write(path, b"edited")?;
            fs::File::open(path)?.set_modified(time)?;
        }
        assert_eq!(recover(&db, &store)?, 6);
        assert_eq!(expire(&db, &store, 10.)?, 2);
        fs::hard_link(&public, private.join("motion-clip-0.mp4"))?;
        fs::hard_link(&public, public.with_extension("part"))?;
        assert_eq!(recover(&db, &store)?, 12);
        db.execute(
            "INSERT INTO recordings VALUES('other', ?1, 0, 1, 4)",
            [store.root.join("motion-clip-0.mp4").to_str().unwrap()],
        )?;
        assert_eq!(recover(&db, &store)?, 8);
        db.execute("DELETE FROM recordings WHERE camera='other'", [])?;
        assert_eq!(fs::read(public)?, b"edited");
        assert_eq!(fs::read(moved)?, b"edited");
        assert!(!store.media.join("motion-clip-2.mp4").exists());
        let counts: (i64, i64) = db.query_one(
            "SELECT COUNT(*), (SELECT COUNT(*) FROM recordings) FROM motion_disputes",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        assert_eq!(counts, (2, 0));
        Ok(())
    }

    #[test]
    fn legacy_journal_rows_stay_in_place_and_do_not_block_new_retention() -> Result<()> {
        let (temp, cfg, store, db) = setup()?;
        let clip = |i| store.media.join(format!("motion-clip-{i}.mp4"));
        for i in 0..3 {
            save(&db, &store, &cfg.camera[0], &source(temp.path(), i)?)?;
        }
        // Simulate the pre-digest writer at each possible interruption point.
        fs::rename(clip(0), clip(0).with_extension("part"))?;
        db.execute_batch(
            "DELETE FROM recordings WHERE start_time=0;
             UPDATE motion_clips SET state=CAST(start_time AS INTEGER),
                modified=substr(modified,1,instr(modified,':')-1);",
        )?;
        // More than a full batch of legacy rows must not hide a verified clip.
        for i in 3..40 {
            let path = clip(i);
            db.execute(
                "INSERT INTO motion_clips VALUES(?1,'legacy',0,5,1,1,'0-0',1)",
                [path.to_str().unwrap()],
            )?;
        }
        save(&db, &store, &cfg.camera[0], &source(temp.path(), 40)?)?;
        let mut sweep = Retention::default();
        for expected in [1, 0] {
            assert_eq!(prepare(&db, &cfg, &store, 100)?, 94);
            let batch = sweep.expire(&db, &store, 100.)?;
            assert_eq!(batch.processed, expected);
            assert_eq!(fs::read(clip(0).with_extension("part"))?, b"motion");
            assert_eq!(fs::read(clip(1))?, b"motion");
            assert_eq!(fs::read(clip(2))?, b"motion");
            assert!(!clip(40).exists());
            let counts: (i64, i64, i64) = db.query_one(
                "SELECT COUNT(*), (SELECT COUNT(*) FROM recordings),
                    (SELECT count(*) FROM motion_origins) FROM motion_clips",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )?;
            assert_eq!(counts, (40, 2, 3));
        }
        Ok(())
    }

    #[test]
    fn changed_pending_expiry_does_not_block_other_clips_or_restart() -> Result<()> {
        let (temp, cfg, store, db) = setup()?;
        for i in 0..3 {
            save(&db, &store, &cfg.camera[0], &source(temp.path(), i)?)?;
        }
        db.execute("UPDATE motion_clips SET state=2 WHERE start_time=0", [])?;
        persist_claims(&db)?;
        let pending = store.media.join("motion-clip-0.mp4");
        let modified = store.media.join("motion-clip-1.mp4");
        fs::write(&pending, b"manually edited")?;
        fs::write(&modified, b"other edit")?;
        recover(&db, &store)?;
        assert_eq!(expire(&db, &store, 100.)?, 2);
        assert_eq!(expire(&db, &store, 100.)?, 0);
        recover(&db, &store)?;
        assert_eq!(fs::read(pending)?, b"manually edited");
        assert_eq!(fs::read(modified)?, b"other edit");
        assert!(!store.media.join("motion-clip-2.mp4").exists());
        assert_eq!(
            db.query_row("SELECT COUNT(*) FROM motion_disputes", [], |r| r
                .get::<_, i32>(0))?,
            2
        );
        Ok(())
    }

    #[test]
    fn pre_journal_files_survive_recovery_and_count_against_budget() -> Result<()> {
        let (temp, cfg, store, db) = setup()?;
        let path = temp.path().join("clip.part");
        fs::write(&path, b"")?;
        let seg = Segment {
            path,
            start: 1.,
            end: 2.,
            triggers: None,
        };
        assert!(save(&db, &store, &cfg.camera[0], &seg).is_err());
        assert_eq!(reserve_partials(&store, None)?, 0);
        assert!(!store.media.join("motion-clip.part").try_exists()?);
        fs::write(&seg.path, b"motion")?;
        db.execute_batch(
            "CREATE TRIGGER fail BEFORE INSERT ON motion_clips
            BEGIN SELECT RAISE(ABORT,'simulated write error'); END;",
        )?;
        assert!(save(&db, &store, &cfg.camera[0], &seg).is_err());
        fs::write(store.media.join("motion-interrupted.part"), b"abc")?;
        fs::write(store.media.join("different.part"), b"unrelated")?;
        symlink("different.part", store.media.join("motion-link.part"))?;
        assert_eq!(recover(&db, &store)?, 9);
        assert_eq!(expire(&db, &store, 100.)?, 0);
        assert_eq!(fs::read(store.media.join("motion-clip.part"))?, b"motion");
        assert_eq!(
            fs::read(store.media.join("motion-interrupted.part"))?,
            b"abc"
        );
        assert_eq!(fs::read(store.media.join("different.part"))?, b"unrelated");
        assert!(store.media.join("motion-link.part").is_symlink());
        Ok(())
    }

    #[test]
    fn recovered_staging_is_indexed_once_and_excluded_from_partial_budget() -> Result<()> {
        let (temp, cfg, store, db) = setup()?;
        let path = temp.path().join("clip.part");
        fs::write(&path, b"motion")?;
        save(
            &db,
            &store,
            &cfg.camera[0],
            &Segment {
                path,
                start: 1.,
                end: 2.,
                triggers: None,
            },
        )?;
        let stage = store.media.join("motion-clip.part");
        let target = store.media.join("motion-clip.mp4");
        fs::rename(&target, &stage)?;
        db.execute_batch("DELETE FROM recordings; UPDATE motion_clips SET state=0;")?;
        assert_eq!(recover(&db, &store)?, 0);
        assert_eq!(recover(&db, &store)?, 0);
        assert!(!stage.exists());
        assert_eq!(fs::read(target)?, b"motion");
        assert_eq!(
            db.query_row("SELECT COUNT(*) FROM recordings", [], |r| r
                .get::<_, i32>(0))?,
            1
        );
        Ok(())
    }

    #[test]
    fn publication_cannot_expose_an_older_clip_if_a_sibling_pin_is_lost() -> Result<()> {
        let mut db = Connection::open_in_memory()?;
        db.execute_batch(
            "CREATE TABLE recordings(path TEXT PRIMARY KEY,camera,start_time,end_time);
             INSERT INTO recordings VALUES('first','a',1,10),('other','b',1,10),
                 ('before','a',0,1),('after','a',20,30);",
        )?;
        super::super::desk::schema(&db)?;
        db.execute_batch(
            "INSERT INTO kestrel_bookmarks VALUES(1,'a','First',1,20,1);
             INSERT INTO kestrel_protected VALUES('first',1);",
        )?;
        super::super::desk::repair(&db)?;
        db.execute_batch(
            "CREATE TEMP TRIGGER lose_old_pin AFTER INSERT ON kestrel_protected BEGIN
                 DELETE FROM kestrel_protected WHERE path='first';
             END;",
        )?;
        let tx = db.transaction()?;
        let holds = super::super::desk::PublicationHolds::capture(&tx, "a", 10., 20.)?;
        tx.execute("INSERT INTO recordings VALUES('second','a',10,20)", [])?;
        holds.pin(&tx, "second")?;
        tx.commit()?;
        assert!(protected(&db, "first")?);
        assert!(protected(&db, "second")?);
        for path in ["before", "after", "other"] {
            assert!(!protected(&db, path)?);
        }
        db.execute_batch("UPDATE kestrel_bookmarks SET protected=0")?;
        assert!(!protected(&db, "first")?);
        assert!(protected(&db, "second")?);
        Ok(())
    }
}
