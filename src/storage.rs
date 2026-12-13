//! Read-only checks shared by recording setup and the recorder. Pin the
//! directory itself so a path replacement cannot redirect later checks.
use crate::{model::Config, RECORDING_RESERVE_BYTES};
use anyhow::{ensure, Context, Result};
use nix::{
    fcntl::OFlag,
    sys::statvfs::{fstatvfs, FsFlags},
    unistd::Uid,
};
use std::{
    fs::{self, File},
    io,
    os::{
        fd::AsRawFd,
        unix::fs::{FileTypeExt, MetadataExt, OpenOptionsExt},
    },
    path::{Path, PathBuf},
};

pub struct Location {
    directory: File,
    root: PathBuf,
    uuid: Option<String>,
}

impl Location {
    /// Inspect only an existing, directly named setup folder. Keep this pin
    /// until save, then call recheck with the configuration to be written.
    pub fn inspect(cfg: &Config) -> Result<Self> {
        let location = Self::for_recorder(cfg)?;
        location.direct(cfg)?;
        Ok(location)
    }

    /// Legacy recorder configurations without a UUID may use a symlink.
    /// Creation, locking and catalog access remain exclusive to the recorder.
    pub fn for_recorder(cfg: &Config) -> Result<Self> {
        let path = cfg.store.as_deref().context("Set store before recording")?;
        ensure!(path.is_absolute(), "Use an absolute store path");
        let root = path
            .canonicalize()
            .context("Recording directory is missing. Check the mount")?;
        if cfg.store_uuid.is_some() {
            ensure!(path == root, "Use a direct store path without symlinks");
        }
        let directory = File::options()
            .read(true)
            .custom_flags((OFlag::O_DIRECTORY | OFlag::O_NOFOLLOW).bits())
            .open(&root)
            .context("Cannot open the recording directory")?;
        let location = Self {
            directory,
            root,
            uuid: cfg.store_uuid.clone(),
        };
        location.verify(cfg)?;
        Ok(location)
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn media(&self) -> PathBuf {
        PathBuf::from(format!("/proc/self/fd/{}", self.directory.as_raw_fd()))
    }

    pub fn sync_all(&self) -> io::Result<()> {
        self.directory.sync_all()
    }

    fn direct(&self, cfg: &Config) -> Result<()> {
        let path = cfg.store.as_deref().context("Set store before recording")?;
        ensure!(
            path.as_os_str() == self.root.as_os_str()
                && path.canonicalize()?.as_os_str() == self.root.as_os_str(),
            "Use a direct store path without symlinks"
        );
        self.check_directory()?;
        Ok(())
    }

    fn check_current(&self, info: &fs::Metadata) -> Result<()> {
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

    pub fn check_directory(&self) -> Result<fs::Metadata> {
        let info = self.directory.metadata()?;
        self.check_current(&info)?;
        Ok(info)
    }

    /// The capture poller checks only mount identity. Leave filesystem
    /// statistics and SQLite work to the storage worker.
    pub fn check_mount(&self, cfg: &Config) -> Result<fs::Metadata> {
        let info = self.directory.metadata()?;
        if let Some(uuid) = &cfg.store_uuid {
            ensure!(valid_uuid(uuid), "Invalid recording filesystem UUID");
        }
        cfg.check_store_device(info.dev())?;
        self.check_current(&info)?;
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

    /// Startup checks this separately, after journal recovery and expiry.
    pub fn check_space(&self) -> Result<u64> {
        check_reserve(
            fs2::available_space(self.media()).context("Cannot read recording disk free space")?,
        )
    }

    pub fn recheck(&self, cfg: &Config) -> Result<u64> {
        ensure!(
            self.uuid.is_none() || self.uuid == cfg.store_uuid,
            "Recording filesystem UUID changed. Check the folder again"
        );
        self.verify(cfg)?;
        let available = self.check_space()?;
        self.direct(cfg)?;
        Ok(available)
    }

    /// Check at most one directory entry, including hidden names.
    pub fn empty(&self) -> Result<bool> {
        let empty = self.media().read_dir()?.next().transpose()?.is_none();
        self.check_directory()?;
        Ok(empty)
    }

    /// Only suggest an unambiguous udev link to this exact block device.
    /// Never open the device or infer an identifier from a mount name.
    pub fn detect_uuid(&self) -> Option<String> {
        let device = self.check_directory().ok()?.dev();
        unique_uuid(Path::new("/dev/disk/by-uuid"), |link| {
            let info = link.metadata()?;
            Ok(info.file_type().is_block_device() && info.rdev() == device)
        })
    }
}

fn check_reserve(available: u64) -> Result<u64> {
    ensure!(
        available >= RECORDING_RESERVE_BYTES,
        "Recording disk is below the free-space reserve"
    );
    Ok(available)
}

fn valid_uuid(name: &str) -> bool {
    !name.is_empty() && name.bytes().all(|b| b.is_ascii_hexdigit() || b == b'-')
}

fn unique_uuid(dir: &Path, matches: impl Fn(&Path) -> io::Result<bool>) -> Option<String> {
    let mut found = None;
    for (i, entry) in dir.read_dir().ok()?.enumerate() {
        if i >= 256 {
            return None;
        }
        let entry = entry.ok()?;
        let name = entry.file_name().into_string().ok()?;
        if valid_uuid(&name)
            && entry.file_type().ok()?.is_symlink()
            && matches(&entry.path()).ok()?
        {
            if found.is_some() {
                return None;
            }
            found = Some(name);
        }
    }
    found
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::{symlink, DirBuilderExt, PermissionsExt};

    fn profile(path: &Path) -> Result<Config> {
        let mut cfg = Config::load(Path::new("cameras.example.toml"))?;
        cfg.store = Some(path.to_owned());
        Ok(cfg)
    }

    fn create(path: &Path) -> io::Result<()> {
        fs::DirBuilder::new().mode(0o700).create(path)
    }

    #[test]
    fn inspect_never_creates_files_or_changes_permissions() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("store");
        let cfg = profile(&path)?;
        assert!(Location::inspect(&cfg).is_err());
        assert!(!path.exists());
        create(&path)?;
        let folder = Location::inspect(&cfg)?;
        assert!(folder.empty()?);
        let available = fs2::available_space(&path)?;
        if available >= RECORDING_RESERVE_BYTES {
            assert!(folder.recheck(&cfg)? >= RECORDING_RESERVE_BYTES);
        } else {
            assert!(folder.recheck(&cfg).is_err());
        }
        assert!(folder.empty()?);
        let hidden = path.join(".keep");
        symlink("absent", &hidden)?;
        assert!(!folder.empty()?);
        assert!(hidden.is_symlink());
        fs::set_permissions(&path, fs::Permissions::from_mode(0o750))?;
        assert!(folder.recheck(&cfg).is_err());
        assert!(Location::inspect(&cfg).is_err());
        assert_eq!(path.metadata()?.mode() & 0o777, 0o750);
        Ok(())
    }

    #[test]
    fn setup_requires_a_direct_existing_path_and_detects_changed_ancestors() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let parent = dir.path().join("direct");
        let path = parent.join("store");
        create(&parent)?;
        create(&path)?;
        let cfg = profile(&path)?;
        let folder = Location::inspect(&cfg)?;
        let link = dir.path().join("alias");
        symlink(&path, &link)?;
        for indirect in [link, path.join("."), parent.join("../direct/store")] {
            let changed = profile(&indirect)?;
            assert!(Location::inspect(&changed).is_err());
            assert!(folder.recheck(&changed).is_err());
        }
        let moved = dir.path().join("moved");
        fs::rename(&parent, &moved)?;
        symlink(&moved, &parent)?;
        // The directory identity alone is unchanged through the new link.
        assert!(folder.check_directory().is_ok());
        assert!(folder.recheck(&cfg).is_err());
        assert!(Location::inspect(&cfg).is_err());
        Ok(())
    }

    #[test]
    fn save_rejects_a_replacement_or_weakened_filesystem_guard() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("store");
        create(&path)?;
        let mut cfg = profile(&path)?;
        let mut folder = Location::inspect(&cfg)?;
        cfg.store_uuid = Some("../invalid".into());
        assert!(folder.recheck(&cfg).is_err());
        folder.uuid = Some("abcd".into());
        cfg.store_uuid = Some("ef01".into());
        assert!(folder.recheck(&cfg).is_err());
        cfg.store_uuid = None;
        assert!(folder.recheck(&cfg).is_err());
        folder.uuid = None;
        fs::rename(&path, dir.path().join("previous"))?;
        create(&path)?;
        assert!(folder.empty().is_err());
        assert!(folder.recheck(&cfg).is_err());
        assert!(Location::inspect(&cfg)?.empty()?);
        Ok(())
    }

    #[test]
    fn uuid_suggestions_require_one_valid_matching_link() -> Result<()> {
        let links = tempfile::tempdir()?;
        let dir = links.path();
        let detect = || unique_uuid(dir, |link| Ok(link.read_link()? == Path::new("target")));
        fs::write(dir.join("aa"), b"regular")?;
        symlink("target", dir.join("bad-name"))?;
        symlink("another", dir.join("01ab"))?;
        assert!(detect().is_none());
        symlink("target", dir.join("c0-ffee"))?;
        assert_eq!(detect().as_deref(), Some("c0-ffee"));
        symlink("target", dir.join("de-ad"))?;
        assert!(detect().is_none());
        Ok(())
    }

    #[test]
    fn the_reserve_itself_is_allowed() {
        assert!(check_reserve(RECORDING_RESERVE_BYTES - 1).is_err());
        assert_eq!(
            check_reserve(RECORDING_RESERVE_BYTES).unwrap(),
            RECORDING_RESERVE_BYTES
        );
    }
}
