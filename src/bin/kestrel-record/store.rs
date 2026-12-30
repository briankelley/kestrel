//! Keep media writes on the directory opened at startup, even across a lazy unmount.
use anyhow::{ensure, Context, Result};
use kestrel_wall::{model::Config, storage::Location};
use nix::{fcntl::OFlag, unistd::Uid};
use rusqlite::{Connection, FileControl, OpenFlags, MAIN_DB};
use std::{
    fs::{self, File},
    io,
    os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt},
    path::PathBuf,
    sync::Mutex,
};

pub(super) struct Store {
    location: Location,
    pub root: PathBuf,
    pub media: PathBuf,
    legacy_identity: Mutex<Option<(u64, u64)>>,
}

pub(super) struct StoreLock {
    _directory: File,
    _legacy: File,
    _profile: Option<std::os::unix::net::UnixDatagram>,
}

/// A legacy clip can lack a binding. A colliding key is never evidence
/// that the binding is absent, even when a TEXT comparison misses it.
#[derive(PartialEq)]
pub(super) enum PathKey {
    Vacant,
    Exact,
    Ambiguous,
}

impl PathKey {
    pub(super) fn lookup(db: &Connection, table: &str, path: &str) -> rusqlite::Result<Self> {
        // Use the column's collation to find collisions, then compare exact
        // text. Include both native and database-encoded binary path keys.
        let mut stmt = db.prepare_cached(&format!(
            "SELECT path FROM main.{table} WHERE path IN (?1,?2,CAST(?1 AS BLOB)) LIMIT 2"
        ))?;
        let mut rows = stmt.query((path, path.as_bytes()))?;
        let Some(row) = rows.next()? else {
            return Ok(Self::Vacant);
        };
        Ok(
            if row.get_ref(0)?.as_str().ok() == Some(path) && rows.next()?.is_none() {
                Self::Exact
            } else {
                Self::Ambiguous
            },
        )
    }
}

/// Use the catalog's own index to find conflicts, then compare the stored
/// values without SQLite collation or affinity conversions. A restored table
/// can also lack a unique path constraint. Only one exact row proves ownership.
/// Even a TEXT primary key allows a second copy as a BLOB. Probe both the
/// native path bytes and SQLite's encoding (which can be UTF-16), keeping
/// the indexed column bare. Only the TEXT key can authorize a match.
pub(super) fn indexed(
    db: &Connection,
    path: &str,
    camera: &str,
    start: f64,
    end: f64,
    bytes: u64,
) -> rusqlite::Result<Option<bool>> {
    let mut stmt = db.prepare_cached(
        "SELECT path,camera,start_time,end_time,bytes FROM main.recordings
         WHERE path IN (?1,?2,CAST(?1 AS BLOB)) LIMIT 2",
    )?;
    let mut rows = stmt.query((path, path.as_bytes()))?;
    let Some(row) = rows.next()? else {
        return Ok(None);
    };
    let matches = row.get_ref(0)?.as_str().ok() == Some(path)
        && row.get_ref(1)?.as_str().ok() == Some(camera)
        && row.get::<_, f64>(2).ok() == Some(start)
        && row.get::<_, f64>(3).ok() == Some(end)
        && row.get::<_, u64>(4).ok() == Some(bytes);
    Ok(Some(matches && rows.next()?.is_none()))
}

/// Keep the original index name and prefix so an older recorder can open
/// the same database. Reversing the scan matches playback's newest-first
/// order, including its ascending path tie breaker, without another sort.
pub(super) fn prepare_camera_time(db: &Connection, available: u64) -> rusqlite::Result<()> {
    use rusqlite::{ErrorCode, Transaction, TransactionBehavior};

    if db.is_readonly(MAIN_DB)? {
        return Ok(());
    }
    let tx = Transaction::new_unchecked(db, TransactionBehavior::Immediate)?;
    // SQLite removes IF NOT EXISTS from the saved CREATE statement.
    let legacy: bool = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM main.sqlite_schema
         WHERE type='index' AND name='camera_time' AND tbl_name='recordings'
           AND sql='CREATE INDEX camera_time ON recordings(camera,start_time)')",
        [],
        |row| row.get(0),
    )?;
    // A catalog can also be missing the index altogether. Leave enough
    // space for sorting, the new pages and their WAL in either case.
    let size: u64 = tx.query_row(
        "SELECT page_count * page_size FROM pragma_page_count, pragma_page_size",
        [],
        |row| row.get(0),
    )?;
    if available.saturating_sub(super::RESERVE) < size.saturating_mul(2) {
        return Ok(());
    }
    let install = || {
        if legacy {
            tx.execute_batch("DROP INDEX main.camera_time")?;
        }
        // The per-camera and path indexes are optional too. All index
        // builds run only after replay, under the same space and rollback guard.
        super::events::index_retention_paths(&tx)?;
        if tx.table_exists(Some("main"), "motion_clips")? {
            tx.execute_batch(
                "CREATE INDEX IF NOT EXISTS main.motion_camera_expiry ON motion_clips(camera,state,end_time)",
            )?;
        }
        tx.execute_batch(
            "CREATE INDEX IF NOT EXISTS main.camera_time
             ON recordings(camera,start_time,end_time,path DESC)",
        )?;
        super::events::index_aliases(&tx)?;
        tx.commit()
    };
    match install() {
        // Space can disappear mid-build. A rolled-back upgrade should
        // leave the recorder free to run recovery and retention.
        Err(e) if e.sqlite_error_code() == Some(ErrorCode::DiskFull) && db.is_autocommit() => {
            eprintln!("Recording index upgrade deferred for lack of space.");
            Ok(())
        }
        result => result,
    }
}

impl Store {
    pub fn open(cfg: &Config, check_only: bool) -> Result<Self> {
        let path = cfg.store.as_deref().context("Set store before recording")?;
        ensure!(path.is_absolute(), "Use an absolute store path");
        // Never create the requested directory on an unmounted disk's parent.
        if cfg.store_uuid.is_none() && cfg.store_identity.is_none() && !check_only {
            fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(path)?;
        }
        let location = Location::for_recorder(cfg)?;
        Ok(Self {
            root: location.root().to_owned(),
            media: location.media(),
            legacy_identity: Mutex::default(),
            location,
        })
    }

    // A legacy binary only locks the named inode. We cannot prevent it
    // starting on a replacement inode. Stop this writer if that lock changes
    // and refuse further publications or retirements against the catalog.
    fn check_legacy_lock(&self) -> Result<()> {
        let expected = *self
            .legacy_identity
            .lock()
            .map_err(|_| anyhow::anyhow!("Recorder lock unavailable"))?;
        if let Some(identity) = expected {
            let current = self.media.join("recorder.lock").symlink_metadata()?;
            ensure!(
                (current.dev(), current.ino()) == identity && current.nlink() == 1,
                "Recorder lock changed"
            );
        }
        Ok(())
    }

    pub fn check_directory(&self) -> Result<fs::Metadata> {
        self.check_legacy_lock()?;
        self.location.check_directory()
    }

    pub fn check_mount(&self, cfg: &Config) -> Result<fs::Metadata> {
        self.check_legacy_lock()?;
        self.location.check_mount(cfg)
    }

    pub fn verify(&self, cfg: &Config) -> Result<()> {
        self.check_legacy_lock()?;
        self.location.verify(cfg)
    }

    pub fn check_space(&self) -> Result<u64> {
        self.location.check_space()
    }

    // A different root in an old clip row is not evidence that the current
    // catalog is safe. Check the live handles separately before recovery and
    // retention, including a renamed index on an otherwise intact mount.
    pub fn verify_catalog(&self, cfg: &Config, db: &Connection) -> Result<()> {
        self.verify(cfg)?;
        self.check_catalog(db)
    }

    // A SQLite writer lock excludes competing transactions, not an external
    // rename of the database or its directory. Recheck at destructive steps.
    pub fn check_catalog(&self, db: &Connection) -> Result<()> {
        let parent = self.check_directory()?;
        let index = self.media.join("index.db").symlink_metadata()?;
        ensure!(
            index.is_file() && index.nlink() == 1 && index.dev() == parent.dev(),
            "Invalid recording index"
        );
        self.check_index(db, &index)
    }

    fn check_index(&self, db: &Connection, expected: &fs::Metadata) -> Result<()> {
        let resolved = db.path().context("Missing SQLite index path")?;
        let identity = |m: &fs::Metadata| (m.dev(), m.ino());
        ensure!(
            identity(&fs::symlink_metadata(resolved)?) == identity(expected)
                && identity(&self.media.join("index.db").symlink_metadata()?) == identity(expected),
            "Recording index changed"
        );
        let mut moved = 1;
        db.file_control(Some(MAIN_DB), FileControl::HasMoved(&mut moved))?;
        ensure!(moved == 0, "Recording index changed");
        Ok(())
    }

    pub fn open_index(&self) -> Result<Connection> {
        let parent = self.check_directory()?;
        let index = self.media.join("index.db");
        // SQLite canonicalizes /proc/self/fd paths. Create an empty index only
        // through the pinned directory and never grant SQLite CREATE itself.
        match File::options()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&index)
        {
            Ok(_) => self.location.sync_all()?,
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => (),
            Err(e) => return Err(e.into()),
        }
        let expected = index.symlink_metadata()?;
        ensure!(
            expected.is_file() && expected.nlink() == 1 && expected.dev() == parent.dev(),
            "Index must be a regular file on the recording disk"
        );
        for name in ["index.db-shm", "index.db-wal", "index.db-journal"] {
            match self.media.join(name).symlink_metadata() {
                Err(e) if e.kind() == io::ErrorKind::NotFound => (),
                result => {
                    let m = result?;
                    ensure!(
                        m.is_file() && m.nlink() == 1 && m.dev() == parent.dev(),
                        "Invalid SQLite sidecar file"
                    );
                }
            }
        }
        let db = Connection::open_with_flags(
            self.root.join("index.db"),
            OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NOFOLLOW,
        )?;
        let verify = || {
            self.check_directory()?;
            self.check_index(&db, &expected)
        };
        verify()?;
        ensure!(!db.is_readonly(MAIN_DB)?, "Recording index is read-only");
        // Open WAL and SHM before recovery. Preserve their names on close:
        // unlinking by pathname could target a replacement mount during drain.
        db.file_control(Some(MAIN_DB), FileControl::PersistWal(&mut 1))?;
        let journal: String = db.query_row("PRAGMA journal_mode=WAL", [], |row| row.get(0))?;
        ensure!(journal == "wal", "Recording index requires WAL support");
        db.execute_batch("PRAGMA synchronous=FULL; BEGIN IMMEDIATE; ROLLBACK;")?;
        verify()?;
        kestrel_wall::model::register_dispute_paths(&db, &self.root)?;
        Ok(db)
    }

    /// Config::resolve supplies a stable absolute path even when a settings
    /// save replaces the profile inode or selects another archive directory.
    pub fn open_profile(cfg: &Config, path: &std::path::Path) -> Result<(Self, StoreLock)> {
        use sha2::{Digest, Sha256};
        use std::os::{
            linux::net::SocketAddrExt,
            unix::net::{SocketAddr, UnixDatagram},
        };
        ensure!(path.is_absolute(), "Expected a resolved recorder profile");
        let key = format!(
            "kestrel-capture-{:x}",
            Sha256::digest(path.as_os_str().as_encoded_bytes())
        );
        let lease = UnixDatagram::bind_addr(&SocketAddr::from_abstract_name(key.as_bytes())?)
            .context("A recorder is already active for this profile")?;
        // Store::open may create missing parents. A competing launch must
        // fail before touching a new directory selected in the same profile.
        let store = Self::open(cfg, false)?;
        let mut guard = store.lock()?;
        guard._profile = Some(lease);
        Ok((store, guard))
    }

    pub fn lock(&self) -> Result<StoreLock> {
        // Reopening the pinned descriptor gives each lock attempt its own
        // open file description. Removing the legacy file cannot unlock it.
        let directory = File::open(&self.media)?;
        directory
            .try_lock()
            .context("A recorder is already active in this directory")?;
        // Older recorders only know about recorder.lock. Keep both locks.
        let path = self.media.join("recorder.lock");
        let lock = File::options()
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .custom_flags((OFlag::O_NOFOLLOW | OFlag::O_NONBLOCK).bits())
            .open(&path)?;
        let info = lock.metadata()?;
        ensure!(
            info.is_file()
                && info.nlink() == 1
                && info.uid() == Uid::effective().as_raw()
                && info.dev() == directory.metadata()?.dev(),
            "Invalid recorder lock file"
        );
        lock.try_lock()
            .context("A recorder is already active in this directory")?;
        *self
            .legacy_identity
            .lock()
            .map_err(|_| anyhow::anyhow!("Recorder lock unavailable"))? =
            Some((info.dev(), info.ino()));
        self.check_legacy_lock()?;
        Ok(StoreLock {
            _directory: directory,
            _legacy: lock,
            _profile: None,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        os::unix::fs::{symlink, PermissionsExt},
        path::Path,
    };

    const RECORDINGS: &str = "CREATE TABLE recordings(
        camera TEXT NOT NULL, path TEXT PRIMARY KEY, start_time REAL NOT NULL,
        end_time REAL NOT NULL, bytes INTEGER NOT NULL)";
    const OLD_INDEX: &str =
        "CREATE INDEX IF NOT EXISTS camera_time ON recordings(camera,start_time)";

    fn columns(db: &Connection) -> Result<String> {
        Ok(db.query_row(
            "SELECT group_concat(name,',') FROM pragma_index_info('camera_time')",
            [],
            |row| row.get(0),
        )?)
    }

    #[test]
    fn camera_time_survives_restart_and_downgrade_without_duplicate_indexes() -> Result<()> {
        for legacy in [false, true] {
            let db = Connection::open_in_memory()?;
            db.execute_batch(RECORDINGS)?;
            db.execute_batch(
                "INSERT INTO recordings VALUES
                ('a','b.mp4',10,20,1),('a','a.mp4',10,20,1),('a','c.mp4',10,14,1)",
            )?;
            if legacy {
                db.execute_batch(OLD_INDEX)?;
            }
            prepare_camera_time(&db, super::super::RESERVE)?;
            let before: u32 = db.query_row(
                "SELECT COUNT(*) FROM pragma_index_info('camera_time')",
                [],
                |r| r.get(0),
            )?;
            assert_eq!(before, if legacy { 2 } else { 0 });
            prepare_camera_time(&db, u64::MAX)?;
            assert_eq!(columns(&db)?, "camera,start_time,end_time,path");
            let version = || db.query_row("PRAGMA schema_version", [], |row| row.get::<_, i64>(0));
            let ready = version()?;
            db.execute_batch(OLD_INDEX)?;
            prepare_camera_time(&db, u64::MAX)?;
            assert_eq!(version()?, ready);
            let first: String = db.query_row(
                "SELECT path FROM recordings INDEXED BY camera_time WHERE camera='a'
                 ORDER BY start_time DESC,end_time DESC,path LIMIT 1",
                [],
                |row| row.get(0),
            )?;
            assert_eq!(first, "a.mp4");
        }
        Ok(())
    }

    #[test]
    fn camera_time_keeps_custom_and_read_only_indexes() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("index.db");
        let db = Connection::open(&path)?;
        db.execute_batch(RECORDINGS)?;
        db.execute_batch("CREATE INDEX camera_time ON recordings(camera,end_time)")?;
        prepare_camera_time(&db, u64::MAX)?;
        assert_eq!(columns(&db)?, "camera,end_time");
        db.execute_batch("DROP INDEX camera_time")?;
        db.execute_batch(OLD_INDEX)?;
        drop(db);
        let read = Connection::open_with_flags(&path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        prepare_camera_time(&read, u64::MAX)?;
        assert_eq!(columns(&read)?, "camera,start_time");
        Ok(())
    }

    #[test]
    fn camera_time_rolls_back_a_full_disk_and_can_retry() -> Result<()> {
        let db = Connection::open_in_memory()?;
        db.execute_batch(RECORDINGS)?;
        db.execute_batch(
            "WITH RECURSIVE n(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM n WHERE i<500)
            INSERT INTO recordings SELECT 'gate', printf('%0120d.mp4',i),i,i+1,10 FROM n",
        )?;
        db.execute_batch(OLD_INDEX)?;
        let pages: u64 = db.query_row("PRAGMA page_count", [], |row| row.get(0))?;
        db.execute_batch(&format!("PRAGMA max_page_count={pages}"))?;
        prepare_camera_time(&db, u64::MAX)?;
        assert_eq!(columns(&db)?, "camera,start_time");
        assert_eq!(
            db.query_row("SELECT count(*) FROM recordings", [], |r| r
                .get::<_, i64>(0))?,
            500
        );
        db.execute_batch("DROP INDEX camera_time")?;
        prepare_camera_time(&db, u64::MAX)?;
        assert!(db.is_autocommit());
        assert_eq!(
            db.query_row(
                "SELECT COUNT(*) FROM pragma_index_info('camera_time')",
                [],
                |r| r.get::<_, u32>(0)
            )?,
            0
        );
        db.execute_batch("PRAGMA max_page_count=10000")?;
        prepare_camera_time(&db, u64::MAX)?;
        assert_eq!(columns(&db)?, "camera,start_time,end_time,path");
        Ok(())
    }

    fn config() -> Result<Config> {
        Config::load(Path::new("cameras.example.toml"))
    }

    #[test]
    fn existing_store_must_be_private() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("media");
        let mut cfg = config()?;
        cfg.store = Some(path.clone());
        assert!(Store::open(&cfg, true).is_err());
        assert!(!path.exists());
        let store = Store::open(&cfg, false)?;
        assert_eq!(path.metadata()?.mode() & 0o777, 0o700);
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755))?;
        assert!(store.verify(&cfg).is_err());
        assert!(Store::open(&cfg, false).is_err());
        assert_eq!(path.metadata()?.mode() & 0o777, 0o755);
        Ok(())
    }

    #[test]
    fn unguarded_legacy_store_links_still_work_without_changing_the_folder() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let target = dir.path().join("target");
        fs::DirBuilder::new().mode(0o700).create(&target)?;
        let link = dir.path().join("link");
        symlink(&target, &link)?;
        let mut cfg = config()?;
        cfg.store = Some(link.clone());
        assert!(Location::inspect(&cfg).is_err());
        for check_only in [true, false] {
            assert_eq!(Store::open(&cfg, check_only)?.root, target);
        }
        assert!(link.is_symlink());
        assert_eq!(target.read_dir()?.count(), 0);
        Ok(())
    }

    #[test]
    fn missing_disk_creates_nothing_even_if_the_parent_is_writable() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("media");
        let mut cfg = config()?;
        cfg.store = Some(path.clone());
        cfg.store_uuid = Some("00000000-0000-0000-0000-000000000000".into());
        assert!(Store::open(&cfg, false).is_err());
        assert!(!path.exists());
        fs::DirBuilder::new().mode(0o700).create(&path)?;
        assert!(Store::open(&cfg, false).is_err());
        assert_eq!(path.read_dir()?.count(), 0);
        Ok(())
    }

    #[test]
    fn directory_replacement_cannot_redirect_fragments() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut cfg = config()?;
        let path = dir.path().join("media");
        cfg.store = Some(path.clone());
        let store = Store::open(&cfg, false)?;
        let pinned = dir.path().join("original");
        fs::rename(&path, &pinned)?;
        fs::DirBuilder::new().mode(0o700).create(&path)?;
        assert!(store.verify(&cfg).is_err());
        assert!(store.open_index().is_err());
        fs::write(store.media.join("test.part"), b"data")?;
        assert!(pinned.join("test.part").exists());
        assert_eq!(path.read_dir()?.count(), 0);
        Ok(())
    }

    #[test]
    fn index_rejects_linked_database_and_sidecars() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut cfg = config()?;
        cfg.store = Some(dir.path().join("store"));
        let store = Store::open(&cfg, false)?;
        let other = dir.path().join("other");
        fs::write(&other, b"keep")?;
        for name in [
            "index.db",
            "index.db-shm",
            "index.db-journal",
            "index.db-wal",
        ] {
            let path = store.root.join(name);
            symlink(&other, &path)?;
            assert!(store.open_index().is_err());
            fs::remove_file(&path)?;
            fs::hard_link(&other, &path)?;
            assert!(store.open_index().is_err());
            fs::remove_file(path)?;
        }
        assert_eq!(fs::read(other)?, b"keep");
        Ok(())
    }

    #[test]
    fn active_catalog_checks_reject_replaced_index_and_mount() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut cfg = config()?;
        cfg.store = Some(dir.path().join("store"));
        let store = Store::open(&cfg, false)?;
        let db = store.open_index()?;
        store.verify_catalog(&cfg, &db)?;
        let index = store.root.join("index.db");
        let old = store.root.join("old.db");
        fs::rename(&index, &old)?;
        assert!(store.verify_catalog(&cfg, &db).is_err());
        fs::write(&index, b"unrelated")?;
        assert!(store.verify_catalog(&cfg, &db).is_err());
        assert_eq!(fs::read(&index)?, b"unrelated");
        fs::rename(&old, &index)?;
        store.verify_catalog(&cfg, &db)?;
        fs::rename(&store.root, dir.path().join("detached"))?;
        assert!(store.verify_catalog(&cfg, &db).is_err());
        fs::DirBuilder::new().mode(0o700).create(&store.root)?;
        assert!(store.verify_catalog(&cfg, &db).is_err());
        Ok(())
    }

    #[test]
    fn replacing_the_store_leaves_foreign_journals_alone() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut cfg = config()?;
        cfg.store = Some(dir.path().join("store"));
        let store = Store::open(&cfg, false)?;
        let db = store.open_index()?;
        let pinned = dir.path().join("pinned");
        fs::rename(&store.root, &pinned)?;
        fs::DirBuilder::new().mode(0o700).create(&store.root)?;
        let names = ["index.db", "index.db-wal", "index.db-shm"];
        for name in names {
            fs::write(store.root.join(name), b"keep")?;
        }
        assert!(store.open_index().is_err());
        // Drain I/O to the original file descriptors after replacement.
        db.execute_batch("CREATE TABLE sentinel(id INTEGER); INSERT INTO sentinel VALUES(1)")?;
        drop(db);
        for name in names {
            assert_eq!(fs::read(store.root.join(name))?, b"keep");
        }
        let reader =
            Connection::open_with_flags(pinned.join("index.db"), OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        assert_eq!(
            reader.query_row("SELECT id FROM sentinel", [], |r| r.get::<_, i64>(0))?,
            1
        );
        Ok(())
    }

    #[test]
    fn directory_lock_survives_replacement_and_legacy_lock_loss_stops_publication() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut cfg = config()?;
        cfg.store = Some(dir.path().join("store"));
        let store = Store::open(&cfg, false)?;
        let other = Store::open(&cfg, false)?;
        let path = store.root.join("recorder.lock");
        let old = File::create(&path)?;
        old.try_lock()?;
        assert!(store.lock().is_err());
        drop(old);
        let active = store.lock()?;
        let db = store.open_index()?;
        store.check_catalog(&db)?;
        assert!(File::open(&path)?.try_lock().is_err());
        fs::remove_file(&path)?;
        fs::write(&path, b"replacement")?;
        assert!(other.lock().is_err());
        // This is the complete legacy lock protocol after a replacement.
        let old = File::open(&path)?;
        old.try_lock()?;
        assert!(store.check_mount(&cfg).is_err());
        assert!(store.check_catalog(&db).is_err());
        drop(old);
        drop(active);
        let _next = other.lock()?;
        assert_eq!(fs::read(&path)?, b"replacement");
        Ok(())
    }

    #[test]
    fn profile_lease_survives_store_change_until_capture_teardown() -> Result<()> {
        use std::sync::Arc;
        let dir = tempfile::tempdir()?;
        let mut cfg = config()?;
        let profile = dir.path().join("profile.toml");
        cfg.store = Some(dir.path().join("old"));
        let (_first, lock) = Store::open_profile(&cfg, &profile)?;
        let writer = Arc::new(lock);
        let capture = writer.clone();
        let other = dir.path().join("other.toml");
        assert!(Store::open_profile(&cfg, &other).is_err());
        let parent = dir.path().join("new");
        cfg.store = Some(parent.join("nested"));
        drop(writer);
        assert!(Store::open_profile(&cfg, &profile).is_err());
        assert!(!parent.exists());
        drop(Store::open_profile(&cfg, &other)?);
        drop(capture);
        drop(Store::open_profile(&cfg, &profile)?);
        Ok(())
    }

    #[test]
    fn lock_rejects_competing_writers_and_symlinks() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut cfg = config()?;
        cfg.store = Some(dir.path().join("store"));
        let store = Store::open(&cfg, false)?;
        let lock = store.lock()?;
        assert!(store.lock().is_err());
        drop(lock);
        let path = store.root.join("recorder.lock");
        fs::remove_file(&path)?;
        let outside = dir.path().join("unrelated");
        symlink(&outside, &path)?;
        assert!(store.lock().is_err());
        assert!(!outside.exists());
        Ok(())
    }
}
