//! Seal closed continuous fragments on the muxer thread, then publish on
//! the storage worker. Only a synced intent authorizes recovery on restart.
//! Unknown .part and .mp4 files are never discovered by scanning filenames.
#[path = "continuous/expiry.rs"]
mod expiry;
#[path = "continuous/handoff.rs"]
pub(crate) mod handoff;
use super::{events, seal, store::PathKey, Store};
use anyhow::{ensure, Context, Result};
#[cfg(test)]
pub(super) use expiry::expire;
pub(super) use expiry::{init as init_expiry, recover_expiry, Sweep};
use kestrel_wall::mp4;
use nix::unistd::Uid;
use rusqlite::{Connection, OptionalExtension, Transaction, TransactionBehavior};
use sha2::{Digest, Sha256};
use std::{
    borrow::Cow,
    fs::{self, File, Metadata},
    io,
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    time::Duration,
};

const SCHEMA: &str = "CREATE TABLE kestrel_continuous_pending(
    path TEXT NOT NULL PRIMARY KEY, camera TEXT NOT NULL, start_time REAL NOT NULL,
    end_time REAL NOT NULL, bytes INTEGER NOT NULL, inode INTEGER NOT NULL,
    modified TEXT NOT NULL, directory_inode INTEGER NOT NULL)";

enum Journal {
    Absent,
    Present,
    Unrecognized,
}

fn journal(db: &Connection) -> Result<Journal> {
    let definition: Option<String> = db
        .query_row(
            "SELECT sql FROM main.sqlite_schema
         WHERE name='kestrel_continuous_pending' COLLATE NOCASE AND type IN ('table','view')",
            [],
            |row| row.get(0),
        )
        .optional()?;
    Ok(match definition.as_deref() {
        Some(SCHEMA) => Journal::Present,
        None => Journal::Absent,
        Some(_) => Journal::Unrecognized,
    })
}

// Reserve both separators, all 39 digits of a u128 nanosecond timestamp,
// and up to 10 digits for the fragment index. '~' cannot occur in a camera ID.
pub(super) fn file_id(camera: &str) -> Cow<'_, str> {
    const MAX_ID: usize = 255 - "continuous-".len() - 2 - 39 - 10 - ".part".len();
    if camera.len() <= MAX_ID {
        Cow::Borrowed(camera)
    } else {
        Cow::Owned(format!("~{:x}", Sha256::digest(camera.as_bytes())))
    }
}

// Compare the exact absolute path before constructing any local path.
// Path equality alone also accepts duplicate separators and . components.
fn target(store: &Store, path: &str, camera: &str) -> Option<PathBuf> {
    let name = Path::new(path).file_name()?.to_str()?;
    let stem = name.strip_suffix(".mp4")?;
    let rest = stem.strip_prefix("continuous-")?;
    let (rest, index) = rest.rsplit_once('-')?;
    let (id, stamp) = rest.rsplit_once('-')?;
    (store.root.join(name).as_os_str() == path
        // Even after a rename, replay must inspect the longer staging name.
        && stem.len() + ".part".len() <= 255
        // Existing journals can contain a longer literal ID if the
        // timestamp and sequence number happened to leave enough room.
        && (id == camera || id == file_id(camera))
        && !camera.is_empty()
        && camera
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
        && stamp.bytes().all(|b| b.is_ascii_digit())
        && stamp.parse::<u128>().is_ok()
        && (8..=10).contains(&index.len())
        && index.bytes().all(|b| b.is_ascii_digit())
        && index.parse::<u32>().is_ok())
    .then(|| store.media.join(name))
}

#[derive(PartialEq, serde::Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
struct Identity {
    bytes: u64,
    inode: u64,
    modified: String,
    directory: u64,
}

impl Identity {
    // A content checksum alone cannot detect a retimed or reassigned
    // pending publication after a restart. Bind the original claim in
    // the pending stamp only. The published file keeps its ordinary seal.
    fn pending_stamp(&self, path: &str, camera: &str, start: f64, end: f64) -> String {
        seal::pending_stamp(
            &self.modified,
            &[path, camera],
            &[
                start.to_bits(),
                end.to_bits(),
                self.bytes,
                self.inode,
                self.directory,
            ],
        )
    }

    fn unpack(
        mut self,
        path: &str,
        camera: &str,
        start: f64,
        end: f64,
        legacy: bool,
    ) -> Option<Self> {
        let Some(content) = seal::pending_content(&self.modified) else {
            // A sealed claim written by the previous release has no
            // independent timing evidence. Never accept this for a live job.
            return legacy.then_some(self);
        };
        let content = content.to_owned();
        let pending = std::mem::replace(&mut self.modified, content);
        (pending == self.pending_stamp(path, camera, start, end)).then_some(self)
    }

    fn verify(&self, path: &Path, parent: &Metadata) -> Result<bool> {
        let Some(info) = inspect(path)? else {
            return Ok(false);
        };
        Ok(self.matches(&info, parent) && seal::verify(path, &info, &self.modified)?)
    }

    fn matches(&self, file: &Metadata, parent: &Metadata) -> bool {
        file.is_file()
            && file.uid() == Uid::effective().as_raw()
            && file.nlink() == 1
            && file.dev() == parent.dev()
            && parent.ino() == self.directory
            && file.ino() == self.inode
            && file.len() == self.bytes
            && self.bytes != 0
            && seal::same_time(file, &self.modified)
    }
}

pub(super) struct Stage {
    file: File,
    path: String,
    camera: String,
    identity: Identity,
}

impl Stage {
    #[cfg(test)]
    pub fn open(store: &Store, camera: &str, part: &Path) -> Result<Self> {
        use nix::fcntl::OFlag;
        use std::os::unix::fs::OpenOptionsExt;
        let file = File::options()
            .read(true)
            .custom_flags((OFlag::O_NOFOLLOW | OFlag::O_NONBLOCK).bits())
            .open(part)?;
        Self::from_file(store, camera, part, file)
    }

    fn from_file(store: &Store, camera: &str, part: &Path, file: File) -> Result<Self> {
        let path = store
            .root
            .join(part.file_name().context("Missing continuous filename")?)
            .with_extension("mp4");
        let path = path.to_str().context("Invalid continuous path")?;
        ensure!(
            target(store, path, camera)
                .is_some_and(|p| p.with_extension("part").as_os_str() == part.as_os_str()),
            "Unexpected continuous fragment path"
        );
        let info = file.metadata()?;
        let named = fs::symlink_metadata(part)?;
        ensure!(
            named.dev() == info.dev() && named.ino() == info.ino(),
            "Continuous fragment replaced during capture"
        );
        let parent = store.media.metadata()?;
        ensure!(
            info.is_file()
                && info.uid() == Uid::effective().as_raw()
                && info.nlink() == 1
                && info.dev() == parent.dev(),
            "Invalid continuous fragment"
        );
        let identity = Identity {
            bytes: info.len(),
            inode: info.ino(),
            modified: seal::create(&file, &info)?,
            directory: parent.ino(),
        };
        ensure!(
            identity.matches(&info, &parent),
            "Invalid continuous fragment"
        );
        Ok(Self {
            file,
            path: path.to_owned(),
            camera: camera.to_owned(),
            identity,
        })
    }

    pub fn duration(&self) -> Result<Option<Duration>> {
        Ok(mp4::duration(&self.file)?)
    }

    #[cfg(test)]
    fn journal(&self, db: &Connection, store: &Store, start: f64, end: f64) -> Result<()> {
        ensure!(
            self.claim(db, store, start, end, true)?,
            "Continuous journal conflict"
        );
        Ok(())
    }

    fn intent(&self, start: f64, end: f64) -> impl rusqlite::Params + '_ {
        (
            &self.path,
            &self.camera,
            start,
            end,
            self.identity.bytes,
            self.identity.inode,
            self.identity
                .pending_stamp(&self.path, &self.camera, start, end),
            self.identity.directory,
        )
    }

    fn intact(&self, db: &Connection, start: f64, end: f64) -> rusqlite::Result<bool> {
        db.query_row(
            "SELECT EXISTS(SELECT 1 FROM main.kestrel_continuous_pending
             WHERE path=?1 AND camera=?2 AND start_time=?3 AND end_time=?4
               AND bytes=?5 AND inode=?6 AND modified=?7 AND directory_inode=?8)",
            self.intent(start, end),
            |row| row.get(0),
        )
    }

    // A private receipt may retire an existing claim but can never create
    // one. Preserve conflicting rows for inspection and surface write errors.
    fn claim(
        &self,
        db: &Connection,
        store: &Store,
        start: f64,
        end: f64,
        create: bool,
    ) -> Result<bool> {
        // A power loss after this commit must leave a durable, fully closed
        // .part, or a durable renamed target. Keep the inspected file open.
        self.file.sync_all()?;
        let dir = File::open(&store.media)?;
        dir.sync_all()?;
        let tx = Transaction::new_unchecked(db, TransactionBehavior::Immediate)?;
        store.check_catalog(&tx)?;
        let parent = dir.metadata()?;
        let still_named = || -> Result<bool> {
            let part = target(store, &self.path, &self.camera)
                .context("Unexpected continuous fragment path")?
                .with_extension("part");
            self.identity.verify(&part, &parent)
        };
        ensure!(
            self.identity.matches(&self.file.metadata()?, &parent),
            "Continuous fragment changed while reading its header"
        );
        match journal(&tx)? {
            Journal::Absent if !create => return Ok(false),
            Journal::Absent => tx.execute_batch(SCHEMA)?,
            Journal::Present => (),
            Journal::Unrecognized => {
                anyhow::bail!("Unrecognized continuous journal. Preserving the existing catalog")
            }
        }
        // A receipt can outlive a committed claim. Neither a conflicting
        // recording nor a second binary key may authorize its retirement.
        if !recording_vacant(&tx, &self.path)? {
            return Ok(false);
        }
        match pending_key(&tx, &self.path)? {
            PathKey::Exact if self.intact(&tx, start, end)? => return still_named(),
            PathKey::Vacant if create => (),
            _ => return Ok(false),
        }
        let inserted = tx.execute(
            "INSERT INTO main.kestrel_continuous_pending
                (path,camera,start_time,end_time,bytes,inode,modified,directory_inode)
             VALUES (?1,?2,?3,?4,?5,?6,?7,?8)",
            self.intent(start, end),
        )?;
        // SQLite's change count excludes AFTER triggers. A different row
        // could claim this file with a different time or identity on replay.
        ensure!(
            inserted == 1
                && self.intact(&tx, start, end)?
                && pending_key(&tx, &self.path)? == PathKey::Exact
                && recording_vacant(&tx, &self.path)?,
            "Continuous journal insert suppressed, changed or path occupied"
        );
        // Keeping the descriptor open pins the inode, not the directory entry.
        // Never retire a receipt on the strength of an already displaced file.
        if !still_named()? {
            return Ok(false);
        }
        tx.commit()?;
        Ok(true)
    }

    #[cfg(test)]
    pub fn publish(self, db: &Connection, store: &Store, start: f64, end: f64) -> Result<u64> {
        self.journal(db, store, start, end)?;
        self.complete(db, store, start, end)
    }

    fn complete(self, db: &Connection, store: &Store, start: f64, end: f64) -> Result<u64> {
        ensure!(
            finish(db, store, &self.path, Some((&self, start, end)))?,
            "Continuous publication conflict. Preserving files and journal"
        );
        Ok(self.identity.bytes)
    }
}

// State 3 is a terminal dispute, not an in-flight retirement. A user may
// protect a restored original without granting permission to expire it.
// In state 2 a second hold may join a verified, already protected public
// original. Leave its retirement pending until the final release.
pub(super) fn restored(tx: &Transaction<'_>, store: &Store, id: i64) -> Result<bool> {
    let mut stmt = tx.prepare(
        "SELECT c.path,c.camera,c.bytes,c.inode,c.modified,c.directory_inode,
       c.camera=r.camera AND c.start_time=r.start_time AND c.end_time=r.end_time AND c.bytes=r.bytes,
       c.state
       FROM main.recordings r JOIN main.kestrel_bookmarks b ON b.camera=r.camera
       JOIN main.kestrel_continuous_clips c ON c.path=r.path
       WHERE b.id=?1 AND c.state IN (2,3) AND r.end_time>b.start_time AND r.start_time<b.end_time",
    )?;
    let mut rows = stmt.query([id])?;
    while let Some(row) = rows.next()? {
        let path = row.get::<_, String>(0)?;
        if !row.get::<_, bool>(6)?
            || (row.get::<_, u8>(7)? == 2 && !events::active_hold(tx, &path)?)
        {
            return Ok(false);
        }
        let Some(file) = target(store, &path, &row.get::<_, String>(1)?) else {
            return Ok(false);
        };
        let identity = Identity {
            bytes: row.get(2)?,
            inode: row.get(3)?,
            modified: row.get(4)?,
            directory: row.get(5)?,
        };
        store.check_catalog(tx)?;
        let Some(info) = inspect(&file)? else {
            return Ok(false);
        };
        if !identity.matches(&info, &store.media.metadata()?)
            || !seal::present(&identity.modified)
            || !seal::verify(&file, &info, &identity.modified)?
        {
            return Ok(false);
        }
        store.check_catalog(tx)?;
    }
    Ok(true)
}

fn inspect(path: &Path) -> io::Result<Option<Metadata>> {
    match fs::symlink_metadata(path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        result => result.map(Some),
    }
}

// A conflict is held in the pending table for inspection. Do not silently
// promote a replacement, remove its predecessor, or block other replays.
fn finish(
    db: &Connection,
    store: &Store,
    path: &str,
    live: Option<(&Stage, f64, f64)>,
) -> Result<bool> {
    let tx = Transaction::new_unchecked(db, TransactionBehavior::Immediate)?;
    store.check_catalog(&tx)?;
    if pending_key(&tx, path)? != PathKey::Exact || !recording_vacant(&tx, path)? {
        return Ok(false);
    }
    let pending = tx
        .query_row(
            "SELECT camera,bytes,inode,modified,directory_inode,start_time,end_time
         FROM main.kestrel_continuous_pending
         WHERE path=?1 AND typeof(start_time)='real' AND typeof(end_time)='real'
           AND typeof(bytes)='integer' AND bytes>0
           AND typeof(inode)='integer' AND inode>=0
           AND typeof(directory_inode)='integer' AND directory_inode>=0
           AND start_time>=0 AND end_time>start_time AND end_time-start_time<=3600",
            [path],
            |row| {
                // Non-STRICT SQLite columns can also contain blobs or invalid UTF-8.
                let (Ok(camera), Ok(modified)) =
                    (row.get_ref(0)?.as_str(), row.get_ref(3)?.as_str())
                else {
                    return Ok(None);
                };
                let identity = Identity {
                    bytes: row.get(1)?,
                    inode: row.get(2)?,
                    modified: modified.to_owned(),
                    directory: row.get(4)?,
                };
                Ok(Some((
                    camera.to_owned(),
                    identity,
                    row.get::<_, f64>(5)?,
                    row.get::<_, f64>(6)?,
                )))
            },
        )
        .optional()?
        .flatten();
    let Some((camera, identity, start, end)) = pending else {
        return Ok(false);
    };
    let Some(target) = target(store, path, &camera) else {
        return Ok(false);
    };
    let Some(identity) = identity.unpack(path, &camera, start, end, live.is_none()) else {
        return Ok(false);
    };
    if !seal::present(&identity.modified)
        || live.is_some_and(|(stage, from, to)| {
            stage.identity != identity || stage.camera != camera || from != start || to != end
        })
    {
        return Ok(false);
    }
    let stage = target.with_extension("part");
    let directory = File::open(&store.media)?;
    let parent = directory.metadata()?;
    match (inspect(&stage)?, inspect(&target)?) {
        (Some(file), None) if identity.matches(&file, &parent) => {
            // A stage can change in place after sealing, even before a live rename.
            // File systems may coalesce ctime updates in a single tick.
            if !seal::verify(&stage, &file, &identity.modified)? {
                return Ok(false);
            }
            store.check_catalog(&tx)?;
            if !events::move_exclusive(&stage, &target)? {
                return Ok(false);
            }
        }
        (None, Some(file)) if identity.matches(&file, &parent) => (), // interrupted rename
        _ => return Ok(false),
    }
    directory.sync_all()?;
    store.check_catalog(&tx)?;
    let Some(file) = inspect(&target)? else {
        return Ok(false);
    };
    if inspect(&stage)?.is_some()
        || !identity.matches(&file, &parent)
        || !seal::verify(&target, &file, &identity.modified)?
    {
        return Ok(false);
    }
    store.check_catalog(&tx)?;
    let holds = super::desk::PublicationHolds::capture(&tx, &camera, start, end)?;
    let inserted = tx.execute(
        "INSERT OR ABORT INTO main.recordings(camera,path,start_time,end_time,bytes)
         SELECT camera,path,start_time,end_time,bytes FROM main.kestrel_continuous_pending
         WHERE path=?1",
        [path],
    )?;
    ensure!(inserted == 1, "Continuous recording insert suppressed");
    let deleted = tx.execute(
        "DELETE FROM main.kestrel_continuous_pending WHERE path=?1",
        [path],
    )?;
    ensure!(deleted == 1, "Continuous journal deletion suppressed");
    expiry::register(&tx, path, &camera, start, end, &identity)?;
    holds.pin(&tx, path)?;
    // A trigger can silently change the row after a successful INSERT.
    ensure!(
        !has_pending(&tx, path)?
            && !events::recording_alias(&tx, path)?
            && expiry::matches(&tx, path, &camera, start, end, &identity, 1)?,
        "Continuous index changed during publication"
    );
    tx.commit()?;
    Ok(true)
}

// Playback can resolve a relative or imported path to the final name.
// Keep the stage private if another recording already claims that file.
fn recording_vacant(db: &Connection, path: &str) -> rusqlite::Result<bool> {
    Ok(PathKey::lookup(db, "recordings", path)? == PathKey::Vacant
        && !events::recording_alias(db, path)?)
}

fn pending_key(db: &Connection, path: &str) -> rusqlite::Result<PathKey> {
    PathKey::lookup(db, "kestrel_continuous_pending", path)
}

fn has_pending(db: &Connection, path: &str) -> rusqlite::Result<bool> {
    Ok(pending_key(db, path)? != PathKey::Vacant)
}

#[cfg(test)]
pub(super) fn recover(db: &Connection, store: &Store) -> Result<()> {
    recover_for(db, store, true)
}

pub(super) fn recover_for(db: &Connection, store: &Store, continuous: bool) -> Result<()> {
    if matches!(journal(db)?, Journal::Unrecognized) {
        ensure!(
            !continuous,
            "Incompatible continuous journal. Preserving the existing catalog"
        );
        eprintln!("Unrecognized continuous journal. Skipping continuous recovery and preserving existing files.");
        return Ok(());
    }
    handoff::recover(db, store)?;
    if matches!(journal(db)?, Journal::Absent) {
        return Ok(());
    }
    let paths = db
        .prepare("SELECT path FROM main.kestrel_continuous_pending")?
        .query_map([], |row| {
            Ok(row.get_ref(0)?.as_str().ok().map(str::to_owned))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let mut held = 0;
    for path in paths {
        let Some(path) = path else {
            held += 1;
            continue;
        };
        if !finish(db, store, &path, None)? {
            held += 1;
        }
    }
    if held != 0 {
        eprintln!("Holding {held} continuous publication conflict(s). Inspect kestrel_continuous_pending before moving or replacing files.");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Config;
    use std::{os::unix::fs::symlink, time::SystemTime};

    const CAMERA: &str = "motion-gate_2";

    pub(super) fn setup() -> Result<(tempfile::TempDir, Config, Store, Connection)> {
        let tmp = tempfile::tempdir()?;
        let mut cfg = Config::load(Path::new("cameras.example.toml"))?;
        cfg.store = Some(tmp.path().join("store"));
        let store = Store::open(&cfg, false)?;
        let db = store.open_index()?;
        db.execute_batch(
            "CREATE TABLE recordings(camera,path PRIMARY KEY,start_time,end_time,bytes);",
        )?;
        Ok((tmp, cfg, store, db))
    }

    fn part(store: &Store, index: u32) -> PathBuf {
        store
            .media
            .join(format!("continuous-{CAMERA}-1-{index:08}.part"))
    }

    fn claim(db: &Connection, store: &Store, index: u32) -> Result<(PathBuf, PathBuf)> {
        let file = part(store, index);
        fs::write(&file, b"clip")?;
        let stage = Stage::open(store, CAMERA, &file)?;
        let start = 10.25 + f64::from(index) * 10.0;
        stage.journal(db, store, start, start + 8.25)?;
        Ok((file.clone(), file.with_extension("mp4")))
    }

    fn counts(db: &Connection) -> Result<(u64, u64)> {
        Ok(db.query_row(
            "SELECT (SELECT COUNT(*) FROM recordings),(SELECT COUNT(*) FROM kestrel_continuous_pending)",
            [], |row| Ok((row.get(0)?, row.get(1)?)),
        )?)
    }

    #[test]
    fn registration_cannot_leave_a_protected_clip_without_a_pin() -> Result<()> {
        let (_temp, cfg, store, db) = setup()?;
        events::prepare(&db, &cfg, &store, 100)?;
        crate::desk::tables(&db)?;
        db.execute(
            "INSERT INTO kestrel_bookmarks VALUES(1,?1,'Hold',10,30,1)",
            [CAMERA],
        )?;
        let (_, file) = claim(&db, &store, 0)?;
        // The hold must not vanish from the snapshot when upgrading a
        // bookmark that has no activation yet. Leave the claim for repair.
        assert!(recover(&db, &store).is_err());
        assert_eq!(counts(&db)?, (0, 1));
        assert_eq!(fs::read(&file)?, b"clip");
        crate::desk::repair(&db)?;
        db.execute_batch(
            "CREATE TEMP TRIGGER unpin AFTER INSERT ON kestrel_continuous_clips
            BEGIN DELETE FROM kestrel_protected WHERE path=NEW.path; END",
        )?;
        recover(&db, &store)?;
        assert_eq!(counts(&db)?, (1, 0));
        assert_eq!(
            db.query_row("SELECT COUNT(*) FROM kestrel_protected", [], |r| r
                .get::<_, usize>(0))?,
            1
        );
        assert_eq!(expire(&db, &store, CAMERA, 100.)?.processed, 0);
        assert_eq!(fs::read(file)?, b"clip");
        Ok(())
    }

    #[test]
    fn missing_protection_is_repaired_before_crash_replay() -> Result<()> {
        let (_temp, cfg, store, db) = setup()?;
        events::prepare(&db, &cfg, &store, 100)?;
        crate::desk::tables(&db)?;
        let (_, held) = claim(&db, &store, 0)?;
        let (_, free) = claim(&db, &store, 1)?;
        recover(&db, &store)?;
        db.execute(
            "INSERT INTO kestrel_bookmarks VALUES(1,?1,'Hold',10,20,1)",
            [CAMERA],
        )?;
        db.execute("UPDATE kestrel_continuous_clips SET state=2", [])?;
        drop(db);
        let db = store.open_index()?;
        events::prepare(&db, &cfg, &store, 100)?;
        assert_eq!(fs::read(held)?, b"clip");
        assert!(!free.exists());
        assert_eq!(counts(&db)?, (1, 0));
        assert_eq!(
            db.query_one("SELECT count(*) FROM kestrel_protected", [], |r| r
                .get::<_, u32>(0))?,
            1
        );
        Ok(())
    }

    #[test]
    fn a_dispute_requires_unchanged_identity_in_state_three() -> Result<()> {
        for trigger in [
            "BEFORE UPDATE OF state ON kestrel_continuous_clips WHEN NEW.state=3 BEGIN SELECT RAISE(IGNORE); END",
            "AFTER UPDATE OF state ON kestrel_continuous_clips WHEN NEW.state=3 BEGIN UPDATE kestrel_continuous_clips SET end_time=30; END"] {
            let (_temp,cfg,store,db)=setup()?;
            events::prepare(&db,&cfg,&store,100)?;
            let (_,file)=claim(&db,&store,0)?;
            recover(&db,&store)?;
            fs::write(&file,b"bad")?;
            db.execute_batch(&format!("CREATE TEMP TRIGGER suppress {trigger};"))?;
            assert!(expire(&db,&store,CAMERA,100.).is_err());
            assert_eq!(db.query_one("SELECT state FROM kestrel_continuous_clips",[],|r| r.get::<_,u8>(0))?,2);
            db.execute_batch("DROP TRIGGER suppress")?;
            events::prepare(&db,&cfg,&store,100)?;
            assert_eq!(db.query_one("SELECT state FROM kestrel_continuous_clips",[],|r| r.get::<_,u8>(0))?,3);
            assert_eq!(fs::read(file)?,b"bad");
        }
        Ok(())
    }

    #[test]
    fn continuous_insert_cannot_release_an_existing_hold() -> Result<()> {
        let (_temp, cfg, store, db) = setup()?;
        events::prepare(&db, &cfg, &store, 100)?;
        crate::desk::tables(&db)?;
        db.execute(
            "INSERT INTO kestrel_bookmarks VALUES(1,?1,'Hold',10,30,1)",
            [CAMERA],
        )?;
        crate::desk::repair(&db)?;
        db.execute_batch(
            "CREATE TEMP TRIGGER release AFTER INSERT ON recordings
                          BEGIN UPDATE kestrel_bookmarks SET protected=0; END",
        )?;
        let (_, file) = claim(&db, &store, 0)?;
        assert!(recover(&db, &store).is_err());
        assert_eq!(counts(&db)?, (0, 1));
        assert_eq!(fs::read(&file)?, b"clip");
        db.execute_batch("DROP TRIGGER release")?;
        recover(&db, &store)?;
        assert_eq!(counts(&db)?, (1, 0));
        assert_eq!(
            db.query_one("SELECT bookmark_id FROM kestrel_protected", [], |r| r
                .get::<_, i64>(0))?,
            1
        );
        Ok(())
    }

    #[test]
    fn pin_trigger_cannot_damage_the_retention_claim() -> Result<()> {
        let (_temp, cfg, store, db) = setup()?;
        events::prepare(&db, &cfg, &store, 100)?;
        crate::desk::tables(&db)?;
        db.execute(
            "INSERT INTO kestrel_bookmarks VALUES(1,?1,'Hold',10,30,1)",
            [CAMERA],
        )?;
        crate::desk::repair(&db)?;
        db.execute_batch(
            "CREATE TEMP TRIGGER damage AFTER INSERT ON kestrel_protected
             BEGIN UPDATE kestrel_continuous_clips SET inode=0 WHERE path=NEW.path; END",
        )?;
        let (_, file) = claim(&db, &store, 0)?;
        assert!(recover(&db, &store).is_err());
        assert_eq!(counts(&db)?, (0, 1));
        assert_eq!(fs::read(&file)?, b"clip");
        db.execute_batch("DROP TRIGGER damage")?;
        recover(&db, &store)?;
        assert_eq!(counts(&db)?, (1, 0));
        assert_eq!(expire(&db, &store, CAMERA, 100.)?.processed, 0);
        assert_eq!(fs::read(file)?, b"clip");
        Ok(())
    }

    #[test]
    fn restored_conflicts_hold_only_the_affected_continuous_claims() -> Result<()> {
        let (_tmp, _cfg, store, db) = setup()?;
        claim(&db, &store, 0)?;
        claim(&db, &store, 1)?;
        claim(&db, &store, 2)?;
        db.execute_batch(
            "INSERT INTO recordings SELECT camera,CAST(path AS BLOB),start_time,end_time,bytes
             FROM kestrel_continuous_pending WHERE start_time<20;
             INSERT INTO kestrel_continuous_pending
             SELECT CAST(path AS BLOB),camera,start_time,end_time,bytes,inode,modified,directory_inode
             FROM kestrel_continuous_pending WHERE start_time BETWEEN 20 AND 30;",
        )?;
        drop(db);
        let db = store.open_index()?;
        for _ in 0..2 {
            recover(&db, &store)?;
            for i in 0..2 {
                assert_eq!(fs::read(part(&store, i))?, b"clip");
                assert!(!part(&store, i).with_extension("mp4").exists());
            }
            assert_eq!(fs::read(part(&store, 2).with_extension("mp4"))?, b"clip");
            assert_eq!(counts(&db)?, (2, 3));
        }
        db.execute_batch("DELETE FROM kestrel_continuous_pending WHERE typeof(path)='text'")?;
        for i in 0..2 {
            let stage = Stage::open(&store, CAMERA, &part(&store, i))?;
            assert!(!stage.claim(&db, &store, 40., 45., true)?);
        }
        assert_eq!(counts(&db)?, (2, 1));
        Ok(())
    }

    #[test]
    fn interrupted_continuous_publication_replays_in_either_mode_without_claiming_legacy_files(
    ) -> Result<()> {
        for motion_only in [false, true] {
            let (_temp, mut cfg, store, db) = setup()?;
            db.execute_batch("INSERT INTO recordings VALUES('old','legacy.mp4',1.,2.,6)")?;
            fs::write(store.media.join("legacy.mp4"), b"legacy")?;
            // Even plausible names are not evidence of a finished mux.
            fs::write(part(&store, 2), b"unknown")?;
            fs::write(part(&store, 3).with_extension("mp4"), b"unknown")?;
            events::prepare(&db, &cfg, &store, 100)?;
            assert!(matches!(journal(&db)?, Journal::Absent));
            claim(&db, &store, 0)?;
            let (stage, target) = claim(&db, &store, 1)?;
            fs::rename(stage, target)?;
            assert_eq!(counts(&db)?, (1, 2));
            drop(db);
            drop(store);
            cfg.motion_only = motion_only;
            for _ in 0..2 {
                let reopened = Store::open(&cfg, false)?;
                let _lock = reopened.lock()?;
                let db = reopened.open_index()?;
                assert_eq!(events::prepare(&db, &cfg, &reopened, 100)?, 100);
                assert_eq!(counts(&db)?, (3, 0));
                for index in 0..2 {
                    let path = part(&reopened, index);
                    let target = path.with_extension("mp4");
                    assert!(!path.exists());
                    assert_eq!(fs::read(&target)?, b"clip");
                    let start = 10.25 + f64::from(index) * 10.;
                    let published: bool = db.query_row(
                        "SELECT EXISTS(SELECT 1 FROM recordings WHERE camera=?1 AND path=?2
                         AND start_time=?3 AND end_time=?4 AND bytes=4)",
                        (
                            CAMERA,
                            target.canonicalize()?.to_str().unwrap(),
                            start,
                            start + 8.25,
                        ),
                        |r| r.get(0),
                    )?;
                    assert!(published);
                }
                assert_eq!(fs::read(reopened.media.join("legacy.mp4"))?, b"legacy");
                assert_eq!(fs::read(part(&reopened, 2))?, b"unknown");
                assert_eq!(
                    fs::read(part(&reopened, 3).with_extension("mp4"))?,
                    b"unknown"
                );
                if motion_only {
                    assert_eq!(
                        db.query_row("SELECT COUNT(*) FROM motion_clips", [], |r| r
                            .get::<_, u64>(0))?,
                        0
                    );
                }
            }
        }
        Ok(())
    }

    #[test]
    fn malformed_expiry_claims_do_not_hide_independent_clips() -> Result<()> {
        for state in [1, 2] {
            let (_temp, cfg, store, db) = setup()?;
            events::prepare(&db, &cfg, &store, 100)?;
            let (_, blob) = claim(&db, &store, 0)?;
            let (_, invalid_text) = claim(&db, &store, 1)?;
            let (_, invalid_inode) = claim(&db, &store, 2)?;
            let (_, valid) = claim(&db, &store, 3)?;
            recover(&db, &store)?;
            db.execute("UPDATE kestrel_continuous_clips SET state=?1", [state])?;
            db.execute_batch(
                "UPDATE kestrel_continuous_clips SET modified=x'00' WHERE start_time<20;
                 UPDATE kestrel_continuous_clips SET modified=CAST(x'ff' AS TEXT) WHERE start_time BETWEEN 20 AND 30;
                 UPDATE kestrel_continuous_clips SET inode=-1 WHERE start_time BETWEEN 30 AND 40;")?;
            if state == 1 {
                let batch = expire(&db, &store, CAMERA, 100.)?;
                assert_eq!((batch.processed, batch.removed_bytes), (1, 4));
            } else {
                events::prepare(&db, &cfg, &store, 100)?;
            }
            assert!(!valid.exists());
            for file in [blob, invalid_text, invalid_inode] {
                assert_eq!(fs::read(file)?, b"clip");
            }
            assert_eq!(counts(&db)?, (3, 0));
            assert_eq!(
                db.query_row(
                    "SELECT COUNT(*) FROM kestrel_continuous_clips WHERE state=?1",
                    [state],
                    |r| r.get::<_, usize>(0)
                )?,
                3
            );
        }
        Ok(())
    }

    #[test]
    fn inaccessible_expiry_claim_is_held_before_and_after_the_move() -> Result<()> {
        use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
        // A process with DAC override can still read mode 000 files.
        if Uid::effective().is_root() {
            return Ok(());
        }
        for moved in [false, true] {
            let (_temp, cfg, store, db) = setup()?;
            events::prepare(&db, &cfg, &store, 100)?;
            let (_, first) = claim(&db, &store, 0)?;
            let (_, second) = claim(&db, &store, 1)?;
            recover(&db, &store)?;
            db.execute("UPDATE kestrel_continuous_clips SET state=2", [])?;
            let unreadable = if moved {
                let retired = store.media.join(".kestrel-expiring");
                fs::DirBuilder::new().mode(0o700).create(&retired)?;
                let held = retired.join(first.file_name().unwrap());
                fs::rename(&first, &held)?;
                held
            } else {
                first
            };
            fs::set_permissions(&unreadable, fs::Permissions::from_mode(0o000))?;
            assert_eq!(
                File::open(&unreadable).unwrap_err().kind(),
                io::ErrorKind::PermissionDenied
            );
            events::prepare(&db, &cfg, &store, 100)?;
            assert!(!second.exists());
            assert_eq!(counts(&db)?, (1, 0));
            assert_eq!(
                db.query_row("SELECT state FROM kestrel_continuous_clips", [], |r| r
                    .get::<_, u8>(0))?,
                2
            );
            fs::set_permissions(&unreadable, fs::Permissions::from_mode(0o600))?;
            assert_eq!(fs::read(&unreadable)?, b"clip");
            events::prepare(&db, &cfg, &store, 100)?;
            assert!(!unreadable.exists());
            assert_eq!(counts(&db)?, (0, 0));
        }
        Ok(())
    }

    #[test]
    fn expiry_does_not_hide_database_or_directory_failures() -> Result<()> {
        let (_temp, cfg, store, db) = setup()?;
        events::prepare(&db, &cfg, &store, 100)?;
        let (_, file) = claim(&db, &store, 0)?;
        recover(&db, &store)?;
        db.execute_batch(
            "CREATE TEMP TRIGGER block BEFORE UPDATE OF state ON kestrel_continuous_clips
             BEGIN SELECT RAISE(ABORT, 'blocked claim'); END;",
        )?;
        assert!(expire(&db, &store, CAMERA, 60.).is_err());
        db.execute_batch("DROP TRIGGER temp.block; UPDATE kestrel_continuous_clips SET state=2;")?;
        fs::write(store.media.join(".kestrel-expiring"), b"not a directory")?;
        assert!(events::prepare(&db, &cfg, &store, 100).is_err());
        assert_eq!(fs::read(file)?, b"clip");
        assert_eq!(counts(&db)?, (1, 0));
        Ok(())
    }

    #[test]
    fn expiry_skips_a_former_store_without_scanning_its_backlog() -> Result<()> {
        use std::sync::{
            atomic::{AtomicUsize, Ordering},
            Arc,
        };
        let (_temp, cfg, store, mut db) = setup()?;
        events::prepare(&db, &cfg, &store, 100)?;
        let (_, current) = claim(&db, &store, 0)?;
        recover(&db, &store)?;
        // Include moved directories with the original inode, as well as a
        // rebuilt directory at the current path with another inode.
        db.execute(
            "WITH RECURSIVE ids(n) AS (SELECT 1 UNION ALL SELECT n+1 FROM ids WHERE n<8192)
             INSERT INTO kestrel_continuous_clips
             SELECT printf('%s/continuous-%s-0-%08d.mp4',CASE n%2 WHEN 0 THEN '/former' ELSE ?1 END,camera,n),
                camera,1.,2.,bytes,inode,modified,directory_inode+n%2,1
             FROM ids CROSS JOIN kestrel_continuous_clips WHERE start_time>10",
            [store.root.to_str().unwrap()])?;
        db.execute("INSERT INTO recordings SELECT camera,path,start_time,end_time,bytes FROM kestrel_continuous_clips WHERE start_time=1",[])?;
        crate::store::prepare_camera_time(&db, u64::MAX)?;
        // Existing stores can retain the older, unscoped expiry index.
        db.execute_batch(
            "CREATE INDEX IF NOT EXISTS kestrel_continuous_by_camera
             ON kestrel_continuous_clips(camera,state,end_time);
             ANALYZE;",
        )?;
        let count = Arc::new(AtomicUsize::new(0));
        let work = count.clone();
        db.progress_handler(
            1,
            Some(move || {
                work.fetch_add(1, Ordering::Relaxed);
                false
            }),
        )?;
        let batch = expire(&db, &store, CAMERA, 100.)?;
        assert_eq!((batch.processed, batch.removed_bytes), (1, 4));
        assert_eq!(expire(&db, &store, CAMERA, 100.)?.processed, 0);
        db.progress_handler(0, None::<fn() -> bool>)?;
        let calls = count.load(Ordering::Relaxed);
        assert!(calls < 10_000, "two sweeps took {calls} SQLite steps");
        assert!(!current.exists());
        assert_eq!(counts(&db)?, (8192, 0));
        Ok(())
    }

    #[test]
    fn continuous_retention_replays_only_claimed_files_even_after_a_mode_change() -> Result<()> {
        use std::os::unix::fs::DirBuilderExt;
        let (_temp, mut cfg, store, db) = setup()?;
        events::prepare(&db, &cfg, &store, 100)?;
        let (_, first) = claim(&db, &store, 0)?;
        let (_, second) = claim(&db, &store, 1)?;
        recover(&db, &store)?;
        let retired = store.media.join(".kestrel-expiring");
        fs::DirBuilder::new().mode(0o700).create(&retired)?;
        let held = retired.join(first.file_name().unwrap());
        db.execute(
            "UPDATE kestrel_continuous_clips SET state=2 WHERE start_time <20",
            [],
        )?;
        fs::rename(&first, &held)?;
        cfg.motion_only = true;
        events::prepare(&db, &cfg, &store, 100)?;
        assert!(!held.exists() && !first.exists());
        assert_eq!(fs::read(second)?, b"clip");
        assert_eq!(counts(&db)?, (1, 0));
        Ok(())
    }

    #[test]
    fn recovery_preserves_retimed_pending_files_and_accepts_legacy_seals() -> Result<()> {
        let (_temp, _cfg, store, db) = setup()?;
        let (staged, first) = claim(&db, &store, 0)?;
        let (second, renamed) = claim(&db, &store, 1)?;
        fs::rename(second, &renamed)?;
        // The previous release stored only the mtime and content digest.
        let (old, legacy) = claim(&db, &store, 2)?;
        let seal = seal::create(&File::open(&old)?, &old.metadata()?)?;
        db.execute(
            "UPDATE kestrel_continuous_pending SET modified=?1 WHERE start_time>30",
            [seal],
        )?;
        let (_, good) = claim(&db, &store, 3)?;
        db.execute("UPDATE kestrel_continuous_pending SET start_time=start_time+100,end_time=end_time+100 WHERE start_time<30",[])?;
        drop(db);
        let db = store.open_index()?;
        for _ in 0..2 {
            recover(&db, &store)?;
            assert_eq!(counts(&db)?, (2, 2));
            assert_eq!(fs::read(&staged)?, b"clip");
            assert!(!first.exists());
            assert_eq!(fs::read(&renamed)?, b"clip");
            assert_eq!(fs::read(&legacy)?, b"clip");
            assert_eq!(fs::read(&good)?, b"clip");
        }
        Ok(())
    }

    #[test]
    fn altered_live_stage_never_takes_the_final_name() -> Result<()> {
        let (_temp, _cfg, store, db) = setup()?;
        let file = part(&store, 0);
        fs::write(&file, b"clip")?;
        let stage = Stage::open(&store, CAMERA, &file)?;
        stage.journal(&db, &store, 1., 2.)?;
        let modified = file.metadata()?.modified()?;
        fs::write(&file, b"edit")?;
        File::open(&file)?.set_modified(modified)?;
        assert!(stage.complete(&db, &store, 1., 2.).is_err());
        assert_eq!(counts(&db)?, (0, 1));
        assert_eq!(fs::read(&file)?, b"edit");
        assert!(!file.with_extension("mp4").exists());
        fs::write(&file, b"clip")?;
        File::open(&file)?.set_modified(modified)?;
        Stage::open(&store, CAMERA, &file)?.publish(&db, &store, 1., 2.)?;
        assert_eq!(counts(&db)?, (1, 0));
        Ok(())
    }

    #[test]
    fn live_publication_requires_the_original_span_after_commit() -> Result<()> {
        let (_temp, _cfg, store, db) = setup()?;
        let file = part(&store, 0);
        fs::write(&file, b"clip")?;
        let stage = Stage::open(&store, CAMERA, &file)?;
        stage.journal(&db, &store, 100., 101.)?;
        let other = Connection::open(store.root.join("index.db"))?;
        other.execute(
            "UPDATE kestrel_continuous_pending SET start_time=200,end_time=201",
            [],
        )?;
        assert!(!finish(
            &db,
            &store,
            &stage.path,
            Some((&stage, 100., 101.))
        )?);
        recover(&db, &store)?;
        assert_eq!(counts(&db)?, (0, 1));
        assert_eq!(fs::read(file)?, b"clip");
        other.execute(
            "UPDATE kestrel_continuous_pending SET start_time=100,end_time=101",
            [],
        )?;
        assert!(finish(
            &db,
            &store,
            &stage.path,
            Some((&stage, 100., 101.))
        )?);
        assert_eq!(counts(&db)?, (1, 0));
        Ok(())
    }

    #[test]
    fn continuous_retention_preserves_replacements_and_unregistered_media() -> Result<()> {
        let (_temp, cfg, store, db) = setup()?;
        events::prepare(&db, &cfg, &store, 100)?;
        let (_, first) = claim(&db, &store, 0)?;
        recover(&db, &store)?;
        let mtime = first.metadata()?.modified()?;
        fs::write(&first, b"swap")?;
        File::open(&first)?.set_modified(mtime)?;
        let legacy = part(&store, 4).with_extension("mp4");
        fs::write(&legacy, b"keep")?;
        db.execute(
            "INSERT INTO recordings VALUES(?1,?2,1.,3.,4)",
            (CAMERA, legacy.canonicalize()?.to_str().unwrap()),
        )?;
        let result = expire(&db, &store, CAMERA, 60.)?;
        assert_eq!((result.processed, result.removed_bytes), (1, 0));
        assert_eq!(expire(&db, &store, CAMERA, 60.)?.processed, 0);
        assert_eq!(fs::read(&first)?, b"swap");
        assert_eq!(fs::read(legacy)?, b"keep");
        assert_eq!(counts(&db)?, (2, 0));
        Ok(())
    }

    fn expiry_files(db: &Connection, store: &Store, moved: bool) -> Result<Vec<PathBuf>> {
        use std::os::unix::fs::DirBuilderExt;
        let mut files = Vec::new();
        for i in 0..6 {
            files.push(claim(db, store, i)?.1);
        }
        recover(db, store)?;
        if moved {
            let private = store.media.join(".kestrel-expiring");
            fs::DirBuilder::new().mode(0o700).create(&private)?;
            db.execute_batch("UPDATE kestrel_continuous_clips SET state=2")?;
            for file in &mut files {
                let held = private.join(file.file_name().unwrap());
                fs::rename(&*file, &held)?;
                *file = held;
            }
        }
        Ok(files)
    }

    #[test]
    fn expiry_holds_competing_names_and_retries_after_repair() -> Result<()> {
        for moved in [true, false] {
            let (_temp, cfg, store, db) = setup()?;
            events::prepare(&db, &cfg, &store, 100)?;
            if !moved {
                crate::store::prepare_camera_time(&db, u64::MAX)?;
            }
            let files = expiry_files(&db, &store, moved)?;
            let name = |i: usize| files[i].file_name().unwrap().to_str().unwrap();
            db.execute(
                "INSERT INTO recordings VALUES('other',?1,1,2,4),('other',?2,1,2,4)",
                (
                    format!("./{}", name(0)),
                    format!("/media/frigate/recordings/.kestrel-expiring/{}", name(1)).as_bytes(),
                ),
            )?;
            db.execute(
                "INSERT INTO kestrel_protected VALUES(?1,1),(CAST(?2 AS BLOB),2)",
                (
                    format!("sub/../{}", name(2)),
                    store
                        .root
                        .join(".kestrel-expiring")
                        .join(name(3))
                        .to_str()
                        .unwrap(),
                ),
            )?;
            db.execute(
                "INSERT INTO kestrel_continuous_clips SELECT ?1,camera,start_time,end_time,bytes,
                 inode,modified,directory_inode,3 FROM kestrel_continuous_clips WHERE start_time=50.25",
                [format!("{}//{}", store.root.display(), name(4))],
            )?;
            let sweep = || -> Result<()> {
                if moved {
                    recover_expiry(&db, &store, || false, || Ok(()))
                } else {
                    expire(&db, &store, CAMERA, 100.).map(|_| ())
                }
            };
            sweep()?;
            assert!(!files[5].exists());
            for file in &files[..5] {
                assert_eq!(
                    fs::read(file).ok().as_deref(),
                    Some(b"clip".as_slice()),
                    "{file:?}"
                );
            }
            assert_eq!(counts(&db)?, (7, 0));
            db.execute_batch(
                "DELETE FROM recordings WHERE camera='other';
                 DELETE FROM kestrel_protected;
                 DELETE FROM kestrel_continuous_clips WHERE state=3;",
            )?;
            sweep()?;
            assert!(files.iter().all(|f| !f.exists()));
            assert_eq!(counts(&db)?, (0, 0));
        }
        Ok(())
    }

    #[test]
    fn continuous_expiry_holds_other_journals_until_repair() -> Result<()> {
        for moved in [true, false] {
            let (_temp, cfg, store, db) = setup()?;
            events::prepare(&db, &cfg, &store, 100)?;
            events::init(&db)?;
            let files = expiry_files(&db, &store, moved)?;
            if !moved {
                crate::store::prepare_camera_time(&db, u64::MAX)?;
            }
            let path = |i: usize| {
                let relative = files[i].strip_prefix(&store.media).unwrap();
                store.root.join(relative).to_str().unwrap().to_owned()
            };
            db.execute(
                "INSERT INTO motion_disputes VALUES(?1,'other',1,2,4,1,'old',1)",
                [path(0)],
            )?;
            db.execute(
                "INSERT INTO motion_clips VALUES(?1,'other',1,2,4,1,'old',1)",
                [path(1).as_bytes()],
            )?;
            db.execute(
                "INSERT INTO motion_origins(path,source) VALUES(?1,'other')",
                [path(2).replace("/continuous-", "/./continuous-")],
            )?;
            db.execute(
                "INSERT INTO kestrel_motion_expiry VALUES(?1,'other',1,2,4,1,'old',2,3)",
                [path(3)],
            )?;
            db.execute(
                "INSERT INTO kestrel_continuous_pending VALUES(?1,'other',1,2,4,1,'old',1)",
                [path(4)],
            )?;
            let sweep = || -> Result<()> {
                if moved {
                    recover_expiry(&db, &store, || false, || Ok(()))
                } else {
                    expire(&db, &store, CAMERA, 100.).map(|_| ())
                }
            };
            sweep()?;
            assert!(!files[5].exists());
            for file in &files[..5] {
                assert_eq!(
                    fs::read(file).ok().as_deref(),
                    Some(b"clip".as_slice()),
                    "{file:?}"
                );
            }
            assert_eq!(counts(&db)?, (5, 1));
            db.execute_batch(
                "DELETE FROM motion_disputes; DELETE FROM motion_clips;
                DELETE FROM motion_origins; DELETE FROM kestrel_motion_expiry;
                DELETE FROM kestrel_continuous_pending;",
            )?;
            sweep()?;
            assert!(files.iter().all(|p| !p.exists()));
            assert_eq!(counts(&db)?, (0, 0));
        }
        Ok(())
    }

    #[test]
    fn continuous_replay_rejects_a_recordings_view_before_unlink() -> Result<()> {
        let (_temp, cfg, store, db) = setup()?;
        events::prepare(&db, &cfg, &store, 100)?;
        let (_, file) = claim(&db, &store, 0)?;
        recover(&db, &store)?;
        db.execute_batch(
            "UPDATE kestrel_continuous_clips SET state=2;
             ALTER TABLE recordings RENAME TO saved;
             CREATE VIEW recordings AS SELECT * FROM saved;",
        )?;
        assert!(recover_expiry(&db, &store, || false, || Ok(())).is_err());
        assert_eq!(fs::read(&file)?, b"clip");
        assert_eq!(counts(&db)?, (1, 0));
        Ok(())
    }

    #[test]
    fn continuous_expiry_preserves_ambiguous_ownership_before_and_after_claim() -> Result<()> {
        for replay in [false, true] {
            for conflict in [
                "INSERT INTO kestrel_protected SELECT CAST(path AS BLOB),1 FROM recordings",
                "INSERT INTO kestrel_continuous_clips SELECT CAST(path AS BLOB),camera,
                 start_time,end_time,bytes,inode,modified,directory_inode,3 FROM kestrel_continuous_clips",
                "INSERT INTO recordings SELECT camera,CAST(path AS BLOB),start_time,end_time,bytes FROM recordings",
                "INSERT INTO recordings SELECT 'other',path,start_time,end_time,bytes FROM recordings",
                "ALTER TABLE recordings RENAME TO old_recordings;
                 CREATE TABLE recordings(camera NUMERIC,path TEXT PRIMARY KEY,start_time,end_time,bytes);
                 INSERT INTO recordings SELECT * FROM old_recordings",
                "UPDATE recordings SET path=upper(path)",
            ] {
                let (_temp, cfg, store, db) = setup()?;
                events::prepare(&db, &cfg, &store, 100)?;
                db.execute_batch("DROP TABLE kestrel_objects; DROP TABLE recordings;
                    CREATE TABLE recordings(camera, path TEXT COLLATE NOCASE, start_time,end_time,bytes);")?;
                let stage = store.media.join("continuous-01-1-00000000.part");
                fs::write(&stage, b"clip")?;
                Stage::open(&store, "01", &stage)?.publish(&db, &store, 1., 2.)?;
                if replay {
                    db.execute_batch("UPDATE kestrel_continuous_clips SET state=2")?;
                }
                db.execute_batch(conflict)?;
                let before = counts(&db)?;
                if replay {
                    recover_expiry(&db, &store, || false, || Ok(()))?;
                } else {
                    assert_eq!(expire(&db, &store, "01", 60.)?.processed, 0, "{conflict}");
                }
                assert_eq!(fs::read(stage.with_extension("mp4"))?, b"clip");
                assert_eq!(counts(&db)?, before);
                let state: u8 = db.query_one(
                    "SELECT state FROM kestrel_continuous_clips WHERE typeof(path)='text'", [], |r| r.get(0))?;
                assert_eq!(state, if replay { 2 } else { 1 });
            }
        }
        Ok(())
    }

    #[test]
    fn continuous_publication_requires_one_exact_recording_and_journal_entry() -> Result<()> {
        let (_temp, cfg, store, db) = setup()?;
        events::prepare(&db, &cfg, &store, 100)?;
        db.execute_batch(
            "DROP TABLE kestrel_objects; DROP TABLE recordings;
            CREATE TABLE recordings(camera TEXT COLLATE NOCASE,path,start_time,end_time,bytes);",
        )?;
        let (_, file) = claim(&db, &store, 0)?;
        for conflict in [
            "UPDATE recordings SET camera=upper(camera)",
            "INSERT INTO recordings SELECT 'other',path,start_time,end_time,bytes FROM recordings",
            "INSERT INTO kestrel_continuous_clips SELECT CAST(path AS BLOB),camera,
                start_time,end_time,bytes,inode,modified,directory_inode,3 FROM kestrel_continuous_clips",
        ] {
            db.execute_batch(&format!("CREATE TEMP TRIGGER change AFTER INSERT ON kestrel_continuous_clips
                WHEN typeof(NEW.path)='text' BEGIN {conflict}; END"))?;
            assert!(recover(&db, &store).is_err(), "{conflict}");
            assert_eq!(counts(&db)?, (0, 1));
            assert_eq!(fs::read(&file)?, b"clip");
            db.execute_batch("DROP TRIGGER change")?;
        }
        recover(&db, &store)?;
        assert_eq!(counts(&db)?, (1, 0));
        assert_eq!(expire(&db, &store, CAMERA, 60.)?.removed_bytes, 4);
        Ok(())
    }

    #[test]
    fn continuous_claim_rechecks_camera_and_protection_after_sql_triggers() -> Result<()> {
        let (_temp, cfg, store, db) = setup()?;
        events::prepare(&db, &cfg, &store, 100)?;
        let (_, first) = claim(&db, &store, 0)?;
        recover(&db, &store)?;
        for sql in [
            "INSERT INTO kestrel_protected VALUES(NEW.path,1)",
            "INSERT INTO kestrel_protected VALUES(replace(NEW.path,'/continuous-','/./continuous-'),1)",
            "INSERT INTO recordings VALUES('other',replace(NEW.path,'/continuous-','//continuous-'),1,2,4)",
            "UPDATE kestrel_continuous_clips SET camera='different'",
        ] {
            db.execute_batch(&format!("CREATE TEMP TRIGGER change AFTER UPDATE OF state ON kestrel_continuous_clips BEGIN {sql}; END;"))?;
            assert!(expire(&db, &store, CAMERA, 60.).is_err());
            db.execute_batch("DROP TRIGGER temp.change")?;
            assert_eq!(fs::read(&first)?, b"clip");
            assert_eq!(counts(&db)?, (1, 0));
        }
        Ok(())
    }

    #[test]
    fn changed_journal_insert_never_claims_a_continuous_file() -> Result<()> {
        let (_temp, _cfg, store, db) = setup()?;
        db.execute_batch(SCHEMA)?;
        for action in [
            "DELETE FROM kestrel_continuous_pending",
            "UPDATE kestrel_continuous_pending SET start_time = start_time + 1",
            "UPDATE kestrel_continuous_pending SET inode = inode + 1",
        ] {
            db.execute_batch(&format!(
                "CREATE TEMP TRIGGER change AFTER INSERT ON kestrel_continuous_pending
                 BEGIN {action}; END;"
            ))?;
            assert!(claim(&db, &store, 1).is_err());
            assert_eq!(counts(&db)?, (0, 0));
            assert_eq!(fs::read(part(&store, 1))?, b"clip");
            db.execute_batch("DROP TRIGGER temp.change")?;
        }
        Ok(())
    }

    #[test]
    fn malformed_claims_do_not_block_other_continuous_replays() -> Result<()> {
        let (_temp, _cfg, store, db) = setup()?;
        let bad = [
            "path=x'01'",
            "path=cast(x'ff' as text)",
            "bytes=x'01'",
            "camera=cast(x'ff' as text)",
            "modified=x'01'",
            "inode=-1",
            "directory_inode=1.5",
            "end_time='later'",
        ];
        for (i, assignment) in bad.iter().enumerate() {
            claim(&db, &store, i as u32)?;
            db.execute_batch(&format!(
                "UPDATE kestrel_continuous_pending SET {assignment}
                 WHERE rowid=(SELECT max(rowid) FROM kestrel_continuous_pending)"
            ))?;
        }
        let (_, ready) = claim(&db, &store, 100)?;
        recover(&db, &store)?;
        assert_eq!(counts(&db)?, (1, bad.len() as u64));
        assert_eq!(fs::read(ready)?, b"clip");
        for i in 0..bad.len() {
            assert_eq!(fs::read(part(&store, i as u32))?, b"clip");
        }
        Ok(())
    }

    #[test]
    fn recovery_holds_same_metadata_edits_and_unsigned_continuous_intents() -> Result<()> {
        let (_tmp, _cfg, store, db) = setup()?;
        let (stage, missing) = claim(&db, &store, 0)?;
        let (part, target) = claim(&db, &store, 1)?;
        fs::rename(part, &target)?;
        for path in [&stage, &target] {
            let timestamp = path.metadata()?.modified()?;
            fs::write(path, b"edit")?;
            File::open(path)?.set_modified(timestamp)?;
        }
        let (old, _) = claim(&db, &store, 2)?;
        db.execute(
            "UPDATE kestrel_continuous_pending
                    SET modified=substr(modified,1,instr(modified,':')-1) WHERE start_time=30.25",
            [],
        )?;
        let (_, good) = claim(&db, &store, 3)?;
        for _ in 0..2 {
            recover(&db, &store)?;
            assert_eq!(counts(&db)?, (1, 3));
            assert_eq!(fs::read(&stage)?, b"edit");
            assert!(!missing.exists());
            assert_eq!(fs::read(&target)?, b"edit");
            assert_eq!(fs::read(&old)?, b"clip");
            assert_eq!(fs::read(&good)?, b"clip");
        }
        Ok(())
    }

    #[test]
    fn divergent_files_are_held_without_blocking_valid_continuous_clips() -> Result<()> {
        let (tmp, _cfg, store, db) = setup()?;
        let (changed, _) = claim(&db, &store, 0)?;
        fs::write(&changed, b"edit")?; // same inode and length
        File::open(&changed)?.set_modified(SystemTime::UNIX_EPOCH)?;
        let (replaced, renamed) = claim(&db, &store, 1)?;
        let timestamp = replaced.metadata()?.modified()?;
        fs::rename(&replaced, tmp.path().join("original"))?;
        fs::write(&renamed, b"fake")?; // same length and timestamp, different inode
        File::open(&renamed)?.set_modified(timestamp)?;
        let (contested, occupied) = claim(&db, &store, 2)?;
        fs::write(&occupied, b"unrelated")?;
        let (link, _) = claim(&db, &store, 3)?;
        let other = tmp.path().join("outside");
        fs::rename(&link, &other)?;
        symlink(&other, &link)?;
        let (aliased, _) = claim(&db, &store, 4)?;
        fs::hard_link(&aliased, tmp.path().join("other-link"))?;
        let (missing, _) = claim(&db, &store, 5)?;
        fs::remove_file(missing)?;
        let (_, good) = claim(&db, &store, 6)?;
        for _ in 0..2 {
            recover(&db, &store)?;
            assert_eq!(counts(&db)?, (1, 6));
            assert_eq!(fs::read(&changed)?, b"edit");
            assert_eq!(fs::read(&renamed)?, b"fake");
            assert_eq!(fs::read(&contested)?, b"clip");
            assert_eq!(fs::read(&occupied)?, b"unrelated");
            assert!(link.is_symlink());
            assert_eq!(fs::read(&other)?, b"clip");
            assert_eq!(fs::read(&aliased)?, b"clip");
            assert_eq!(fs::read(&good)?, b"clip");
        }
        assert!(Stage::open(&store, CAMERA, &link).is_err());
        assert!(Stage::open(&store, CAMERA, &aliased).is_err());
        Ok(())
    }

    #[test]
    fn oversized_legacy_stage_does_not_block_other_continuous_replays() -> Result<()> {
        let (_temp, _cfg, store, db) = setup()?;
        let (stage, _) = claim(&db, &store, 0)?;
        let seal = seal::create(&File::open(&stage)?, &stage.metadata()?)?;
        // A restored final name fits, but the corresponding .part does not.
        let camera = "x".repeat(255 - "continuous--1-00000000.mp4".len());
        let name = format!("continuous-{camera}-1-00000000.mp4");
        let final_path = store.root.join(name);
        fs::rename(&stage, &final_path)?;
        db.execute(
            "UPDATE kestrel_continuous_pending SET camera=?1,path=?2,modified=?3",
            (&camera, final_path.to_str().unwrap(), seal),
        )?;
        let (_, ready) = claim(&db, &store, 1)?;
        drop(db);
        for _ in 0..2 {
            let db = store.open_index()?;
            recover(&db, &store)?;
            assert_eq!(counts(&db)?, (1, 1));
            assert_eq!(fs::read(&final_path)?, b"clip");
            assert_eq!(fs::read(&ready)?, b"clip");
            assert!(has_pending(&db, final_path.to_str().unwrap())?);
        }
        Ok(())
    }

    #[test]
    fn long_ids_survive_continuous_publication_and_recovery() -> Result<()> {
        let (_temp, _cfg, store, db) = setup()?;
        let camera = "x".repeat(254 - "continuous--1-00000000.mp4".len());
        let label = file_id(&camera);
        let name = format!("continuous-{label}-{}-{}.part", u128::MAX, u32::MAX);
        assert!(name.len() <= 255);
        let file = store.media.join(name);
        fs::write(&file, b"clip")?;
        assert!(Stage::open(&store, &format!("{camera}a"), &file).is_err());
        assert!(Stage::open(&store, &label, &file).is_err());
        Stage::open(&store, &camera, &file)?.journal(&db, &store, 1., 2.)?;
        recover(&db, &store)?;
        assert_eq!(counts(&db)?, (1, 0));
        let recorded: String = db.query_row("SELECT camera FROM recordings", [], |r| r.get(0))?;
        assert_eq!(recorded, camera);
        let legacy = store
            .root
            .join(format!("continuous-{camera}-1-00000000.mp4"));
        assert!(target(&store, legacy.to_str().unwrap(), &camera).is_some());
        Ok(())
    }

    #[test]
    fn malformed_continuous_paths_are_never_rebased_or_renamed() -> Result<()> {
        let (_temp, _cfg, store, db) = setup()?;
        let (stage, target) = claim(&db, &store, 0)?;
        let parent = store.root.to_str().unwrap();
        let name = target.file_name().unwrap().to_str().unwrap();
        for path in [
            name.to_owned(),
            format!("{parent}/./{name}"),
            format!("{parent}//{name}"),
            format!("{parent}/../store/{name}"),
            format!("{parent}/{name}/"),
            format!("{parent}/{name}\0"),
            format!("{parent}/motion-{CAMERA}-1-00000000.mp4"),
            format!("{parent}/continuous-{CAMERA}-a-00000000.mp4"),
            format!("{parent}/continuous-{CAMERA}-1-0000000.mp4"),
            format!("{parent}/continuous-another-1-00000000.mp4"),
            format!("/former/{name}"),
        ] {
            assert!(super::target(&store, &path, CAMERA).is_none());
            db.execute("UPDATE kestrel_continuous_pending SET path=?1", [&path])?;
            recover(&db, &store)?;
            assert_eq!(counts(&db)?, (0, 1));
            assert_eq!(fs::read(&stage)?, b"clip");
            assert!(!target.exists());
        }
        db.execute(
            "UPDATE kestrel_continuous_pending SET path=?1",
            [format!("{parent}/{name}")],
        )?;
        recover(&db, &store)?;
        assert_eq!(counts(&db)?, (1, 0));
        Ok(())
    }

    #[test]
    fn replaced_parent_does_not_inherit_a_continuous_claim_even_with_the_same_file_and_index(
    ) -> Result<()> {
        let (tmp, cfg, store, db) = setup()?;
        let (stage, _) = claim(&db, &store, 0)?;
        let old = tmp.path().join("old");
        fs::rename(&store.root, &old)?;
        let replacement = Store::open(&cfg, false)?;
        assert!(recover(&db, &store).is_err());
        drop(db);
        for name in ["index.db", "index.db-wal", "index.db-shm"] {
            let previous = old.join(name);
            if previous.try_exists()? {
                fs::rename(previous, replacement.media.join(name))?;
            }
        }
        let relocated = part(&replacement, 0);
        fs::rename(&stage, &relocated)?;
        let db = replacement.open_index()?;
        recover(&db, &replacement)?;
        assert_eq!(counts(&db)?, (0, 1));
        assert_eq!(fs::read(relocated)?, b"clip");
        Ok(())
    }

    #[test]
    fn continuous_claim_and_replay_hold_recording_aliases() -> Result<()> {
        let (_temp, _cfg, store, db) = setup()?;
        let (stage, target) = claim(&db, &store, 0)?;
        let name = target.file_name().unwrap().to_str().unwrap();
        claim(&db, &store, 1)?;
        for alias in [
            format!("./{name}"),
            format!("/media/frigate/recordings/{name}"),
        ] {
            db.execute("INSERT INTO recordings VALUES('other',?1,1,2,4)", [&alias])?;
            recover(&db, &store)?;
            assert_eq!(counts(&db)?, (2, 1));
            assert_eq!(fs::read(&stage)?, b"clip");
            assert!(!target.exists());
            assert!(!Stage::open(&store, CAMERA, &stage)?.claim(&db, &store, 10.25, 18.5, true)?);
            db.execute_batch("UPDATE recordings SET path=CAST(path AS BLOB) WHERE camera='other'")?;
            crate::store::prepare_camera_time(&db, u64::MAX)?;
            recover(&db, &store)?;
            assert_eq!(counts(&db)?, (2, 1));
            assert_eq!(fs::read(&stage)?, b"clip");
            db.execute_batch("DELETE FROM recordings WHERE camera='other'")?;
        }
        recover(&db, &store)?;
        assert_eq!(counts(&db)?, (2, 0));
        assert_eq!(fs::read(target)?, b"clip");
        Ok(())
    }

    #[test]
    fn continuous_replay_requires_the_writer_lock_and_an_unclaimed_index_row() -> Result<()> {
        let (_temp, _cfg, store, db) = setup()?;
        let (stage, target) = claim(&db, &store, 0)?;
        db.busy_timeout(Duration::from_millis(10))?;
        let competing = Connection::open(store.root.join("index.db"))?;
        competing.execute_batch("BEGIN IMMEDIATE")?;
        assert!(recover(&db, &store).is_err());
        assert!(!target.exists());
        let path = store.root.join(target.file_name().unwrap());
        competing.execute(
            "INSERT INTO recordings VALUES('other',?1,1,2,44)",
            [path.to_str().unwrap()],
        )?;
        competing.execute_batch("COMMIT")?;
        recover(&db, &store)?;
        assert_eq!(counts(&db)?, (1, 1));
        assert_eq!(fs::read(stage)?, b"clip");
        assert!(!target.exists());
        assert_eq!(
            db.query_row(
                "SELECT bytes FROM recordings WHERE camera='other'",
                [],
                |r| r.get::<_, u64>(0)
            )?,
            44
        );
        Ok(())
    }

    #[test]
    fn suppressed_continuous_index_writes_leave_a_recoverable_intent() -> Result<()> {
        let (_temp, _cfg, store, db) = setup()?;
        db.execute_batch(
            "DROP TABLE recordings;
             CREATE TABLE recordings(camera TEXT COLLATE NOCASE,path TEXT COLLATE NOCASE PRIMARY KEY,start_time,end_time,bytes);"
        )?;
        let (_, target) = claim(&db, &store, 0)?;
        for sql in [
            "BEFORE INSERT ON recordings BEGIN SELECT RAISE(IGNORE); END;",
            "BEFORE DELETE ON kestrel_continuous_pending BEGIN SELECT RAISE(IGNORE); END;",
            "AFTER DELETE ON kestrel_continuous_pending BEGIN
             INSERT INTO recordings VALUES('other',replace(OLD.path,'/','//'),1,2,4); END;",
            "AFTER INSERT ON recordings BEGIN UPDATE recordings SET bytes=0; END;",
            "AFTER INSERT ON recordings BEGIN UPDATE recordings SET camera=upper(camera); END;",
            "AFTER INSERT ON recordings BEGIN UPDATE recordings SET path=upper(path); END;",
        ] {
            db.execute_batch(&format!("CREATE TEMP TRIGGER skip {sql}"))?;
            assert!(recover(&db, &store).is_err());
            assert_eq!(counts(&db)?, (0, 1));
            assert_eq!(fs::read(&target)?, b"clip");
            db.execute_batch("DROP TRIGGER temp.skip")?;
        }
        recover(&db, &store)?;
        assert_eq!(counts(&db)?, (1, 0));
        Ok(())
    }

    #[test]
    fn unrelated_continuous_table_is_left_alone_in_motion_mode() -> Result<()> {
        let (_temp, mut cfg, store, db) = setup()?;
        db.execute_batch(
            "CREATE TABLE kestrel_continuous_pending(path);
             INSERT INTO kestrel_continuous_pending VALUES('legacy')",
        )?;
        assert!(events::prepare(&db, &cfg, &store, 100).is_err());
        cfg.motion_only = true;
        events::prepare(&db, &cfg, &store, 100)?;
        assert!(claim(&db, &store, 0).is_err());
        assert_eq!(
            db.query_row("SELECT path FROM kestrel_continuous_pending", [], |r| {
                r.get::<_, String>(0)
            })?,
            "legacy"
        );
        Ok(())
    }
}
