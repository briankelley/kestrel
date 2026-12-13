//! Keep media writes on the directory opened at startup, even across a lazy unmount.
use anyhow::{ensure, Context, Result};
use kestrel_wall::model::Config;
use nix::{
    fcntl::OFlag,
    sys::statvfs::{fstatvfs, FsFlags},
    unistd::Uid,
};
use std::{
    fs::{self, File},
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

    pub fn verify(&self, cfg: &Config) -> Result<()> {
        let info = self.directory.metadata()?;
        cfg.check_store_device(info.dev())?;
        let current = self
            .root
            .metadata()
            .context("Recording directory disappeared")?;
        ensure!(
            (current.dev(), current.ino()) == (info.dev(), info.ino()),
            "Recording directory or mount changed"
        );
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

    pub fn lock(&self) -> Result<File> {
        let lock = File::options()
            .write(true)
            .create(true)
            .truncate(false)
            .custom_flags(OFlag::O_NOFOLLOW.bits())
            .open(self.media.join("recorder.lock"))?;
        lock.try_lock()
            .context("A recorder is already active in this directory")?;
        Ok(lock)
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
        fs::write(store.media.join("test.part"), b"data")?;
        assert!(pinned.join("test.part").exists());
        assert_eq!(path.read_dir()?.count(), 0);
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
