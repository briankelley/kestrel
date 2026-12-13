//! Keep media writes on the directory opened at startup, even across a lazy unmount.
use anyhow::{ensure, Context, Result};
use kestrel_wall::model::Config;
use nix::{
    fcntl::OFlag,
    sys::statvfs::{fstatvfs, FsFlags},
    unistd::Uid,
};
use rusqlite::{Connection, FileControl, OpenFlags, MAIN_DB};
use std::{
    fs::{self, File},
    io,
    os::unix::{
        fs::{DirBuilderExt, MetadataExt, OpenOptionsExt},
        io::AsRawFd,
    },
    path::PathBuf,
};

pub(super) struct Store {
    directory: File,
    pub root: PathBuf,
    pub media: PathBuf,
}

pub(super) struct StoreLock {
    _directory: File,
    _legacy: File,
}

impl Store {
    pub fn open(cfg: &Config, check_only: bool) -> Result<Self> {
        let path = cfg.store.as_deref().context("Set store before recording")?;
        ensure!(path.is_absolute(), "Use an absolute store path");
        // Never create the requested directory on an unmounted disk's parent.
        if cfg.store_uuid.is_none() && !check_only {
            fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(path)?;
        }
        let root = path
            .canonicalize()
            .context("Recording directory is missing. Check the mount")?;
        if cfg.store_uuid.is_some() {
            ensure!(path == root, "Use a direct store path without symlinks");
        }
        let directory = File::options()
            .read(true)
            .custom_flags((OFlag::O_DIRECTORY | OFlag::O_NOFOLLOW).bits())
            .open(&root)?;
        let media = PathBuf::from(format!("/proc/self/fd/{}", directory.as_raw_fd()));
        let store = Self {
            directory,
            root,
            media,
        };
        store.verify(cfg)?;
        Ok(store)
    }

    // The capture loop must be able to notice a detached mount even if
    // the writer is stuck. Leave filesystem statistics and SQLite to it.
    pub fn check_mount(&self, cfg: &Config) -> Result<fs::Metadata> {
        let info = self.directory.metadata()?;
        cfg.check_store_device(info.dev())?;
        self.check_directory(&info)?;
        Ok(info)
    }

    pub fn verify(&self, cfg: &Config) -> Result<()> {
        let info = self.check_mount(cfg)?;
        ensure!(
            info.uid() == Uid::effective().as_raw() && info.mode() & 0o777 == 0o700,
            "Use a dedicated store owned by the recorder user with mode 700"
        );
        ensure!(
            !fstatvfs(&self.directory)?
                .flags()
                .contains(FsFlags::ST_RDONLY),
            "Recording filesystem is read-only"
        );
        Ok(())
    }

    fn check_directory(&self, info: &fs::Metadata) -> Result<()> {
        let current = self
            .root
            .symlink_metadata()
            .context("Recording directory disappeared")?;
        ensure!(
            (current.dev(), current.ino()) == (info.dev(), info.ino()),
            "Recording directory or mount changed"
        );
        Ok(())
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
        let parent = self.directory.metadata()?;
        self.check_directory(&parent)?;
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
        let parent = self.directory.metadata()?;
        self.check_directory(&parent)?;
        let index = self.media.join("index.db");
        // SQLite canonicalizes /proc/self/fd paths. Create an empty index only
        // through the pinned directory and never grant SQLite CREATE itself.
        match File::options()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&index)
        {
            Ok(_) => self.directory.sync_all()?,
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
            self.check_directory(&parent)?;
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
        Ok(db)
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
        let current = path.symlink_metadata()?;
        ensure!(
            (current.dev(), current.ino()) == (info.dev(), info.ino()),
            "Recorder lock changed"
        );
        Ok(StoreLock {
            _directory: directory,
            _legacy: lock,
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
    fn directory_lock_survives_replaced_legacy_lock_and_excludes_old_recorders() -> Result<()> {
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
        assert!(File::open(&path)?.try_lock().is_err());
        fs::remove_file(&path)?;
        fs::write(&path, b"replacement")?;
        assert!(other.lock().is_err());
        drop(active);
        let _next = other.lock()?;
        assert_eq!(fs::read(&path)?, b"replacement");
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
