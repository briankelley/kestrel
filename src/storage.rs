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
    identity: Option<String>,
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
            identity: cfg.store_identity.clone(),
        };
        location.verify(cfg)?;
        Ok(location)
    }

    pub fn identity(&self) -> Result<String> {
        directory_identity(&self.directory)
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Compare pinned filesystem identities. On Btrfs the per-subvolume
    /// device numbers can differ within one shared pool of free space.
    pub fn shares_volume(&self, directory: &File) -> Result<bool> {
        Ok(Volume::from_directory(&self.directory)? == Volume::from_directory(directory)?)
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
            path == self.root && path.canonicalize()? == self.root,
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
        verify_uuid(&self.directory, cfg)?;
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
            self.identity.is_none() || self.identity == cfg.store_identity,
            "Recording folder identity changed. Check the folder again"
        );
        let same_uuid = match (&self.uuid, &cfg.store_uuid) {
            (None, _) => true,
            (Some(_), None) => false,
            (Some(pin), Some(new)) => {
                pin == new
                    || (pin.eq_ignore_ascii_case(new)
                        && matches!(Volume::from_directory(&self.directory)?, Volume::Btrfs(_)))
            }
        };
        ensure!(
            same_uuid,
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
        self.check_directory().ok()?;
        let identity = Volume::from_directory(&self.directory).ok()?;
        unique_uuid(Path::new("/dev/disk/by-uuid"), |link| {
            // Verification can use the Btrfs FSID alone, but a suggested
            // udev link must still point to a block device.
            if matches!(identity, Volume::Btrfs(_))
                && !link.metadata()?.file_type().is_block_device()
            {
                return Ok(false);
            }
            identity.matches(link)
        })
    }
}

// Linux btrfs subvolumes have an anonymous st_dev. Read only the mounted
// filesystem's ID from the pinned directory, never the underlying raw disk.
#[derive(PartialEq, Eq)]
enum Volume {
    Device(u64),
    Btrfs(String),
}

// linux/btrfs.h, BTRFS_IOC_FS_INFO. The full 1024 byte buffer includes
// reserved fields. Two u64s precede the 16-byte FSID.
#[repr(C)]
struct BtrfsInfo {
    counters: [u64; 2],
    fsid: [u8; 16],
    remaining: [u8; 992],
}
const _: () = assert!(std::mem::size_of::<BtrfsInfo>() == 1024);
nix::ioctl_read!(btrfs_info, 0x94, 31, BtrfsInfo);

// linux/btrfs.h, BTRFS_IOC_GET_SUBVOL_INFO starts with the current
// subvolume's persistent tree ID. The kernel fills the entire structure.
#[repr(C)]
struct BtrfsSubvolume {
    tree_id: u64,
    remaining: [u8; 496],
}
const _: () = assert!(std::mem::size_of::<BtrfsSubvolume>() == 504);
nix::ioctl_read!(btrfs_subvolume, 0x94, 60, BtrfsSubvolume);

fn format_fsid(bytes: [u8; 16]) -> String {
    let n = u128::from_be_bytes(bytes);
    format!(
        "{:08x}-{:04x}-{:04x}-{:04x}-{:012x}",
        n >> 96,
        (n >> 80) as u16,
        (n >> 64) as u16,
        (n >> 48) as u16,
        n & 0xffff_ffff_ffff
    )
}

impl Volume {
    fn from_directory(directory: &File) -> Result<Self> {
        let device = directory.metadata()?.dev();
        if nix::sys::stat::major(device) != 0
            || nix::sys::statfs::fstatfs(directory)?.filesystem_type()
                != nix::sys::statfs::BTRFS_SUPER_MAGIC
        {
            return Ok(Self::Device(device));
        }
        let mut info = BtrfsInfo {
            counters: [0; 2],
            fsid: [0; 16],
            remaining: [0; 992],
        };
        // SAFETY: a live btrfs directory and a writable, fully zeroed C
        // structure of the ioctl's exact size. No pointers are retained.
        unsafe { btrfs_info(directory.as_raw_fd(), &mut info) }?;
        Ok(Self::Btrfs(format_fsid(info.fsid)))
    }

    fn matches(&self, link: &Path) -> io::Result<bool> {
        match self {
            Self::Device(device) => {
                let info = link.metadata()?;
                Ok(info.file_type().is_block_device() && info.rdev() == *device)
            }
            // The pinned directory already supplied the FSID. Its spelling
            // in the profile need not match the case of a udev filename.
            Self::Btrfs(id) => Ok(link
                .file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| id.eq_ignore_ascii_case(name))),
        }
    }
}

// Unlike ctime, creation time is unchanged by writing the catalog or
// moving a directory. Device numbers can be reassigned across restarts.
fn directory_identity(directory: &File) -> Result<String> {
    let info = directory.metadata()?;
    let created = info
        .created()
        .context("Cannot verify creation time on this recording disk")?
        .duration_since(std::time::UNIX_EPOCH)?;
    // Snapshots copy both inode numbers and birth times. Include the tree
    // within its own filesystem and fail closed if we can't identify it.
    let volume = Volume::from_directory(directory)?;
    let subvolume = if let Volume::Btrfs(fsid) = &volume {
        let mut sub = BtrfsSubvolume {
            tree_id: 0,
            remaining: [0; 496],
        };
        // SAFETY: the pinned directory is live, the full output buffer is
        // writable and zeroed, and the ioctl retains no pointers.
        unsafe { btrfs_subvolume(directory.as_raw_fd(), &mut sub) }
            .context("Cannot verify the recording folder's Btrfs subvolume")?;
        ensure!(sub.tree_id != 0, "Unknown recording subvolume");
        Some((fsid.as_str(), sub.tree_id))
    } else {
        None
    };
    Ok(directory_digest(info.ino(), created.as_nanos(), subvolume))
}

fn directory_digest(inode: u64, created: u128, subvolume: Option<(&str, u64)>) -> String {
    use sha2::{Digest, Sha256};
    let mut hash = Sha256::new()
        .chain_update(inode.to_be_bytes())
        .chain_update(created.to_be_bytes());
    if let Some((fsid, tree_id)) = subvolume {
        hash.update(fsid.as_bytes());
        hash.update(tree_id.to_be_bytes());
    }
    format!("{:x}", hash.finalize())
}

pub(crate) fn verify_uuid(directory: &File, cfg: &Config) -> Result<()> {
    if let Some(expected) = &cfg.store_identity {
        ensure!(&directory_identity(directory)?==expected,
            "Recording folder was replaced. Restore the checked folder or choose a new one in Recording setup");
    }
    if let Some(uuid) = &cfg.store_uuid {
        ensure!(valid_uuid(uuid), "Invalid recording filesystem UUID");
        let link = Path::new("/dev/disk/by-uuid").join(uuid);
        ensure!(
            Volume::from_directory(directory)?
                .matches(&link)
                .context("Recording disk is missing. Check store_uuid and the mount")?,
            "Store is on the wrong filesystem. Check store_uuid and the mount"
        );
    }
    Ok(())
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
        if !valid_uuid(&name) || !entry.file_type().ok()?.is_symlink() {
            continue;
        }
        match matches(&entry.path()) {
            Ok(false) => continue,
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(_) => return None,
            Ok(true) => {
                if found.is_some() {
                    return None;
                }
                found = Some(name);
            }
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
    fn uppercase_folder_digest_verifies_only_the_selected_directory() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("store");
        create(&path)?;
        let identity = Location::inspect(&profile(&path)?)?.identity()?;
        let parse = |id: &str| {
            Config::parse(&format!(
                "store='{}'\nstore_identity='{id}'\n{}",
                path.display(),
                include_str!("../cameras.example.toml")
            ))
        };
        assert!(parse(&"Z".repeat(64)).is_err());
        let cfg = parse(&identity.to_ascii_uppercase())?;
        Location::for_recorder(&cfg)?;
        fs::rename(&path, dir.path().join("old"))?;
        create(&path)?;
        assert!(Location::for_recorder(&cfg).is_err());
        Ok(())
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
        for direct in [path.join("."), path.join("")] {
            let changed = profile(&direct)?;
            Location::for_recorder(&changed)?;
            Location::inspect(&changed)?;
            folder.direct(&changed)?;
        }
        for indirect in [link, parent.join("../direct/store")] {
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
    fn recheck_retains_a_checked_folder_identity_without_a_uuid() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("store");
        create(&path)?;
        let mut cfg = profile(&path)?;
        cfg.store_identity = Some(Location::inspect(&cfg)?.identity()?);
        let folder = Location::inspect(&cfg)?;
        for guard in [None, Some("a".repeat(64))] {
            cfg.store_identity = guard;
            let error = folder.recheck(&cfg).unwrap_err();
            assert!(error.to_string().contains("folder identity changed"));
        }
        Ok(())
    }

    #[test]
    fn btrfs_verification_uses_the_pinned_fsid_without_a_udev_link() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let id = "00010203-0405-0607-0809-0a0b0c0d0e0f";
        let volume = Volume::Btrfs(id.into());
        assert!(volume.matches(&dir.path().join(id.to_ascii_uppercase()))?);
        assert!(volume.matches(&dir.path().join(id))?);
        assert!(!volume.matches(&dir.path().join("00010203-0405-0607-0809-0a0b0c0d0e0e"))?);
        let device = Volume::Device(0);
        fs::write(dir.path().join(id), [])?;
        assert!(!device.matches(&dir.path().join(id))?);
        assert_eq!(
            device
                .matches(&dir.path().join(id.to_ascii_uppercase()))
                .unwrap_err()
                .kind(),
            io::ErrorKind::NotFound
        );
        Ok(())
    }

    #[test]
    fn btrfs_snapshots_with_copied_inode_and_birth_time_are_distinct() {
        let legacy = directory_digest(256, 1000, None);
        assert_eq!(
            legacy,
            "b1c888dc792f2bc22068910987f93961f3c33034807292545526d1d362eaac8b"
        );
        let digest = |volume, tree| directory_digest(256, 1000, Some((volume, tree)));
        let original = digest("pool", 300);
        assert_ne!(original, legacy);
        assert_ne!(original, digest("pool", 301));
        assert_ne!(original, digest("other", 300));
    }

    #[test]
    fn btrfs_id_keeps_byte_order_and_zeroes() {
        let bytes = [0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15];
        assert_eq!(format_fsid(bytes), "00010203-0405-0607-0809-0a0b0c0d0e0f");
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
    fn discovery_skips_dangling_links_but_not_other_errors() -> Result<()> {
        let dir = tempfile::tempdir()?;
        fs::write(dir.path().join("target"), b"")?;
        symlink("target", dir.path().join("abcd"))?;
        symlink("missing", dir.path().join("dcba"))?;
        let detect = || unique_uuid(dir.path(), |p| Ok(p.metadata()?.is_file()));
        assert_eq!(detect().as_deref(), Some("abcd"));
        symlink("aabb", dir.path().join("aabb"))?;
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
