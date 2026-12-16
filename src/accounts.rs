//! Local web accounts are separate from camera credentials. Management
//! callers receive only the grants and a revision, never the stored key proof.
use crate::model::Config;
use anyhow::{ensure, Context, Result};
use nix::{fcntl::OFlag, unistd::Uid};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    cell::Cell,
    collections::HashSet,
    fs::{self, File, TryLockError},
    io::{ErrorKind, Read, Write},
    os::{
        fd::AsRawFd,
        unix::fs::{FileExt, MetadataExt, OpenOptionsExt, PermissionsExt},
    },
    path::{Path, PathBuf},
    sync::mpsc,
    time::{Duration, Instant},
};
use subtle::{Choice, ConstantTimeEq};
use tokio::sync::Semaphore;

const MAX_USERS: usize = 64;
const MAX_BYTES: usize = 64 * 1024;

/// Publication or removal already happened in every case. In particular,
/// a directory sync failure is not grounds to retry or delete a new key.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Change {
    Durable,
    VisibleNotSynced,
    CleanupPending,
    CleanupAndSyncPending,
}

impl Change {
    pub fn sync_failed(self) -> bool {
        matches!(self, Self::VisibleNotSynced | Self::CleanupAndSyncPending)
    }

    pub fn cleanup_pending(self) -> bool {
        matches!(self, Self::CleanupPending | Self::CleanupAndSyncPending)
    }
}

fn finish_change(
    locked: DirectoryLock,
    clean: bool,
    sync: impl FnOnce() -> std::io::Result<()>,
) -> Change {
    // The selected revision and its displaced file are settled. A stalled
    // sync must not keep another account from being revoked.
    drop(locked);
    match (clean, sync()) {
        (true, result) => outcome(result),
        (false, Ok(())) => Change::CleanupPending,
        (false, Err(_)) => Change::CleanupAndSyncPending,
    }
}

fn outcome(sync: std::io::Result<()>) -> Change {
    match sync {
        Ok(()) => Change::Durable,
        Err(_) => Change::VisibleNotSynced,
    }
}

#[derive(Clone, PartialEq, Eq)]
pub struct Account {
    pub username: String,
    pub live: Vec<String>,
    pub events: Vec<String>,
    pub zones: Vec<String>,
    /// False for legacy grants or grants which no longer match the streams.
    pub valid: bool,
    revision: [u8; 32],
}

/// Tie a desktop launch to the exact streams, storage and grants the
/// operator saw. This stamp goes only through the private child pipe.
pub fn viewer_revision<'a>(
    cfg: &Config,
    users: impl IntoIterator<Item = &'a Account>,
) -> Result<[u8; 32]> {
    let mut grants: Vec<_> = users.into_iter().map(|u| u.revision).collect();
    grants.sort_unstable();
    let mut hash = Sha256::new();
    hash.update(b"kestrel-viewer-session-v2\0");
    serde_json::to_writer(
        &mut hash,
        &(
            &cfg.store,
            &cfg.store_uuid,
            &cfg.store_identity,
            &cfg.archive_db,
            &cfg.recordings,
            &cfg.thumbnails,
            cfg.motion_only,
            cfg.retention_hours,
            &cfg.recording,
            cfg.allow_insecure_rtsp,
            &cfg.username,
            &cfg.password,
            grants,
        ),
    )?;
    for c in &cfg.camera {
        serde_json::to_writer(
            &mut hash,
            &(&c.id, &c.name, &c.url, &c.codec, c.force_square_pixels),
        )?;
    }
    Ok(hash.finalize().into())
}

/// Opaque comparison value for the web companion. Neither this value nor
/// its underlying digest belongs in a desktop account or a log message.
#[derive(Clone, PartialEq, Eq, Hash)]
pub struct KeyDigest(String);

impl KeyDigest {
    pub fn hash(value: &str) -> Self {
        Self(format!("{:x}", Sha256::digest(value.as_bytes())))
    }
}

impl ConstantTimeEq for KeyDigest {
    fn ct_eq(&self, other: &Self) -> Choice {
        self.0.as_bytes().ct_eq(other.0.as_bytes())
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Profile {
    username: String,
    key_sha256: String,
    live: Vec<String>,
    events: Vec<String>,
    zones: Vec<String>,
    binding_sha256: Option<String>,
}

impl Profile {
    fn validate(&self) -> Result<()> {
        ensure!(
            valid_name(&self.username)
                && valid_digest(&self.key_sha256)
                && self.binding_sha256.as_deref().is_none_or(valid_digest),
            "Invalid access profile"
        );
        for ids in [&self.live, &self.events, &self.zones] {
            let mut seen = HashSet::new();
            ensure!(
                ids.len() <= 36 && ids.iter().all(|id| valid_id(id) && seen.insert(id)),
                "Invalid or duplicate camera grant"
            );
        }
        ensure!(
            !self.live.is_empty() || !self.events.is_empty(),
            "Choose at least one camera permission"
        );
        ensure!(
            self.zones.iter().all(|id| self.live.contains(id)),
            "Editing motion zones also requires live viewing"
        );
        Ok(())
    }

    fn binding(&self, cfg: &Config) -> Result<String> {
        // Bind each ordered grant to the exact ID and a fixed-size URL digest.
        // Config order, display names and ungranted cameras are immaterial.
        // This catches configuration drift and edits. The file owner is trusted.
        let mut hash = Sha256::new();
        hash.update(b"kestrel-web-access-v1\0");
        hash.update(serde_json::to_vec(&(
            &self.username,
            &self.key_sha256,
            &self.live,
            &self.events,
            &self.zones,
        ))?);
        for id in self.live.iter().chain(&self.events).chain(&self.zones) {
            let cam = cfg
                .camera
                .iter()
                .find(|cam| &cam.id == id)
                .context("Granted camera missing. Revoke and reissue web access")?;
            hash.update(Sha256::digest(cam.url.as_bytes()));
        }
        Ok(format!("{:x}", hash.finalize()))
    }
}

fn valid_id(s: &str) -> bool {
    !s.is_empty()
        && s.bytes()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'-'))
}

fn valid_name(s: &str) -> bool {
    s.len() <= 48 && valid_id(s)
}

fn valid_digest(s: &str) -> bool {
    s.len() == 64
        && s.bytes()
            .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase())
}

fn token() -> Result<String> {
    let mut data = [0u8; 32];
    getrandom::fill(&mut data).map_err(|_| anyhow::anyhow!("Cannot generate random key"))?;
    use std::fmt::Write;
    let mut result = String::with_capacity(64);
    for b in data {
        write!(result, "{b:02x}")?;
    }
    Ok(result)
}

pub fn directory(config: &Path) -> PathBuf {
    resolved_directory(&config.canonicalize().unwrap_or_else(|_| config.to_owned()))
}

/// Append to a previously validated startup path. Never follow a new link
/// here, even if the replacement file has identical camera settings.
pub fn resolved_directory(config: &Path) -> PathBuf {
    let mut dir = config.as_os_str().to_os_string();
    dir.push(".web-access");
    dir.into()
}

/// Load the concrete file through a pinned descriptor. An alias can be
/// resolved at startup, but replacing that target with a link must fail.
pub fn load_resolved(config: &Path) -> Result<Config> {
    load_resolved_versioned(config).map(|(cfg, _)| cfg)
}

/// Keep the exact file version that supplied temporary viewing permissions.
/// Two lookups by name can agree even if a different parent was in place
/// for the read between them.
pub fn load_resolved_versioned(config: &Path) -> Result<(Config, fs::Metadata)> {
    read_resolved(config, Config::read_config)
}

fn read_resolved(
    config: &Path,
    parse: impl FnOnce(&File) -> Result<Config>,
) -> Result<(Config, fs::Metadata)> {
    let file = File::options()
        .read(true)
        .custom_flags((OFlag::O_NOFOLLOW | OFlag::O_NONBLOCK).bits())
        .open(config)
        .context("Cannot open the camera configuration")?;
    let version = file.metadata()?;
    ensure!(version.is_file(), "Choose a configuration file");
    let cfg = parse(&file)?;
    ensure!(
        crate::seal::unchanged(&version, &file.metadata()?)
            && crate::seal::unchanged(&version, &config.symlink_metadata()?),
        "Camera configuration changed during loading"
    );
    Ok((cfg, version))
}

fn private(info: &fs::Metadata) -> bool {
    info.uid() == Uid::effective().as_raw() && info.mode() & 0o077 == 0
}

// Pin the private directory for all lookups and publication. A path
// replacement cannot move a checked operation to a different directory.
fn pinned(dir: &File) -> PathBuf {
    PathBuf::from(format!("/proc/self/fd/{}", dir.as_raw_fd()))
}

fn open_directory(dir: &Path) -> Result<Option<File>> {
    let file = match File::options()
        .read(true)
        .custom_flags((OFlag::O_NOFOLLOW | OFlag::O_DIRECTORY).bits())
        .open(dir)
    {
        Ok(file) => file,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    ensure!(
        private(&file.metadata()?),
        "Use a private web access directory owned by this account"
    );
    Ok(Some(file))
}

/// Create a private sibling of the configuration. Sync its entry even on
/// retries after a failed first sync, before committing any account change.
pub fn prepare_sidecar(dir: &Path) -> Result<File> {
    let parent = dir.parent().context("Missing web access parent")?;
    prepare_sidecar_in(dir, parent)
}

fn prepare_sidecar_in(dir: &Path, parent: &Path) -> Result<File> {
    if !dir.try_exists()? {
        let parent = File::options()
            .read(true)
            .custom_flags((OFlag::O_PATH | OFlag::O_DIRECTORY).bits())
            .open(if parent.as_os_str().is_empty() {
                Path::new(".")
            } else {
                parent
            })?;
        create_sidecar(dir, &parent, |path| {
            File::options()
                .read(true)
                .custom_flags((OFlag::O_PATH | OFlag::O_DIRECTORY | OFlag::O_NOFOLLOW).bits())
                .open(path)
        })?;
    }
    let folder = open_directory(dir)?.context("Missing web access directory")?;
    File::open(pinned(&folder).join(".."))?.sync_all()?;
    verify_directory(dir, &folder)?;
    Ok(folder)
}

fn create_sidecar(
    dir: &Path,
    parent: &File,
    pin: impl FnOnce(&Path) -> std::io::Result<File>,
) -> Result<()> {
    // Disarm recursive cleanup. Even if opening the pin fails, only
    // remove the original directory, and only while it is empty.
    let staging = tempfile::Builder::new()
        .permissions(fs::Permissions::from_mode(0o700))
        .tempdir_in(pinned(parent))?
        .keep();
    let initial = staging.symlink_metadata()?;
    let same = |info: &fs::Metadata| {
        info.is_dir() && (info.dev(), info.ino()) == (initial.dev(), initial.ino())
    };
    let publish = || -> Result<()> {
        let pin = pin(&staging)?;
        ensure!(
            same(&pin.metadata()?),
            "Web access staging directory changed"
        );
        // Restore owner access even if umask removed it. Never chmod
        // an existing destination or a replacement of the temporary path.
        fs::set_permissions(pinned(&pin), fs::Permissions::from_mode(0o700))?;
        verify_directory(&staging, &pin)?;
        move_new(&staging, dir)
    };
    if let Err(error) = publish() {
        if staging.symlink_metadata().is_ok_and(|info| same(&info)) {
            fs::remove_dir(&staging)?;
        }
        if error.downcast_ref::<nix::errno::Errno>() != Some(&nix::errno::Errno::EEXIST) {
            return Err(error);
        }
    }
    Ok(())
}

// A concurrently spawned process can briefly inherit the open file
// description before close-on-exec. Closing our own descriptor alone can
// then leave the lock held past the end of the account operation.
struct DirectoryLock(File);

impl std::ops::Deref for DirectoryLock {
    type Target = File;

    fn deref(&self) -> &File {
        &self.0
    }
}

impl Drop for DirectoryLock {
    fn drop(&mut self) {
        let _ = self.0.unlock();
    }
}

// In particular a writer can already have staged a private key. Give it a
// chance to roll back instead of holding the desktop open indefinitely.
fn acquire(dir: &Path, file: File, shared: bool) -> Result<DirectoryLock> {
    let deadline = Instant::now() + Duration::from_secs(1);
    loop {
        let attempt = if shared {
            file.try_lock_shared()
        } else {
            file.try_lock()
        };
        match attempt {
            Ok(()) => {
                let lock = DirectoryLock(file);
                verify_directory(dir, &lock)?;
                return Ok(lock);
            }
            Err(TryLockError::WouldBlock) => (),
            Err(TryLockError::Error(e)) if e.kind() == ErrorKind::Interrupted => (),
            Err(TryLockError::Error(e)) => return Err(e.into()),
        }
        ensure!(
            Instant::now() < deadline,
            "Web access is busy. Try again later"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn lock_directory(dir: &Path) -> Result<DirectoryLock> {
    let file = open_directory(dir)?.context("Missing web access directory")?;
    acquire(dir, file, false)
}

fn verify_directory(dir: &Path, file: &File) -> Result<()> {
    let pinned = file.metadata()?;
    let current = dir.symlink_metadata()?;
    ensure!(
        current.is_dir()
            && private(&current)
            && (current.dev(), current.ino()) == (pinned.dev(), pinned.ino()),
        "Web access directory changed"
    );
    Ok(())
}

fn grants(cfg: &Config, ids: &str) -> Result<Vec<String>> {
    if ids.is_empty() {
        return Ok(vec![]);
    }
    if ids == "*" {
        return Ok(cfg.camera.iter().map(|c| c.id.clone()).collect());
    }
    let mut result = Vec::new();
    for id in ids.split(',') {
        ensure!(cfg.camera.iter().any(|c| c.id == id), "Unknown camera ID");
        ensure!(!result.iter().any(|v| v == id), "Duplicate camera ID");
        result.push(id.to_owned());
    }
    Ok(result)
}

/// One interactive viewer. Its random proof never enters a saved profile.
/// Reuse the same ID limits, duplicate checks and stream binding as disk grants.
pub fn temporary_viewer(
    cfg: &Config,
    live: &str,
    events: &str,
    proof: &KeyDigest,
) -> Result<Account> {
    let profile = Profile {
        username: "away".into(),
        live: grants(cfg, live)?,
        events: grants(cfg, events)?,
        zones: Vec::new(),
        key_sha256: proof.0.clone(),
        binding_sha256: None,
    };
    profile.validate()?;
    let revision = Sha256::digest(profile.binding(cfg)?.as_bytes()).into();
    Ok(Account {
        username: profile.username,
        live: profile.live,
        events: profile.events,
        zones: profile.zones,
        valid: true,
        revision,
    })
}

fn profile_body(
    cfg: &Config,
    name: &str,
    key_sha256: String,
    rights: &[String; 3],
) -> Result<(String, Profile)> {
    let mut user = Profile {
        username: name.into(),
        key_sha256,
        live: grants(cfg, &rights[0])?,
        events: grants(cfg, &rights[1])?,
        zones: grants(cfg, &rights[2])?,
        binding_sha256: None,
    };
    user.validate()?;
    user.binding_sha256 = Some(user.binding(cfg)?);
    let body = toml::to_string(&user)?;
    ensure!(body.len() <= MAX_BYTES, "Access profile too large");
    Ok((body, user))
}

impl Profile {
    fn into_account(self, revision: [u8; 32], valid: bool) -> (Account, KeyDigest) {
        (
            Account {
                username: self.username,
                live: self.live,
                events: self.events,
                zones: self.zones,
                valid,
                revision,
            },
            KeyDigest(self.key_sha256),
        )
    }

    // Rename changes ctime. Pin the revision of our own file after publication,
    // never a replacement read by name. If stat fails the key is still issued,
    // but we cannot offer checked revocation until a fresh listing succeeds.
    fn published(self, file: &File, text: &str) -> Option<Account> {
        let info = file.metadata().ok()?;
        Some(self.into_account(profile_revision(&info, text), false).0)
    }
}

const RECOVERY: &str = ".account-recovery";

// The exchange leaves the old revision where the staged file lived.
// Keep that bounded set of private files out of the public account scan.
fn account_stage(profiles: &File, body: &str) -> Result<(File, StagedProfile)> {
    // Bootstrap recovery from outside the bounded profile scan too.
    let root = pinned(profiles);
    let recovery = prepare_sidecar_in(&root.join(RECOVERY), &root.join(".."))?;
    ensure!(
        profiles.metadata()?.dev() == recovery.metadata()?.dev(),
        "Invalid recovery volume"
    );
    let guard = acquire(
        &pinned(profiles).join(RECOVERY),
        recovery.try_clone()?,
        false,
    )?;
    for (n, entry) in pinned(&guard).read_dir()?.enumerate() {
        entry?;
        ensure!(
            n + 1 < MAX_USERS,
            "Account recovery directory full. Check preserved revisions."
        );
    }
    let profile = stage_profile(&recovery, body)?;
    // The temporary pathname must use a descriptor retained through exchange.
    drop(guard);
    Ok((recovery, profile))
}

// Keep the original revision across the key write and configuration check.
// An unlocked restore may replace even a private staging name. Never let
// automatic tempfile cleanup unlink the restored file on a failed check.
struct StagedProfile {
    fresh: Selected,
    path: PathBuf,
}

impl Drop for StagedProfile {
    fn drop(&mut self) {
        if self.fresh.current(&self.path).unwrap_or(false) {
            let _ = fs::remove_file(&self.path);
        }
    }
}

impl StagedProfile {
    fn install(&self, target: &Path) -> Result<()> {
        ensure!(
            self.fresh.current(&self.path)?,
            "Staged web account changed"
        );
        move_new(&self.path, target)?;
        // The grant may be live. Keep the key on any ambiguity.
        ensure!(
            self.fresh.matches(target).unwrap_or(false),
            UnconfirmedGrant
        );
        Ok(())
    }
}

fn stage_profile(profiles: &File, body: &str) -> Result<StagedProfile> {
    let mut profile = tempfile::NamedTempFile::new_in(pinned(profiles))?;
    profile
        .as_file()
        .set_permissions(fs::Permissions::from_mode(0o600))?;
    profile.write_all(body.as_bytes())?;
    profile.as_file().sync_all()?;
    let (file, path) = profile.keep()?;
    let info = file.metadata()?;
    let fresh = Selected {
        revision: profile_revision(&info, body),
        file,
        info,
    };
    Ok(StagedProfile { fresh, path })
}

fn lock_current(dir: &Path, profiles: &File) -> Result<DirectoryLock> {
    let locked = lock_directory(dir)?;
    let original = profiles.metadata()?;
    let current = locked.metadata()?;
    ensure!(
        (current.dev(), current.ino()) == (original.dev(), original.ino()),
        "Web access directory changed"
    );
    Ok(locked)
}

pub fn issue(
    cfg: &Config,
    dir: &Path,
    name: &str,
    output: &Path,
    rights: &[String; 3],
) -> Result<Change> {
    issue_if_current(cfg, dir, name, output, rights, || true).map(|(change, _)| change)
}

pub fn issue_if_current(
    cfg: &Config,
    dir: &Path,
    name: &str,
    output: &Path,
    rights: &[String; 3],
    current: impl FnOnce() -> bool + Send + 'static,
) -> Result<(Change, Option<Account>)> {
    ensure!(
        valid_name(name),
        "Use a short alphanumeric account name with optional dashes or underscores"
    );
    let key = token()?;
    let (body, grant) = profile_body(cfg, name, KeyDigest::hash(&key).0, rights)?;
    let profiles = prepare_sidecar(dir)?;
    let target = pinned(&profiles).join(format!("{name}.toml"));
    let (recovery, profile) = account_stage(&profiles, &body)?;

    // Neither key output nor staging holds up account listing or revocation.
    // Serialize the capacity check, bounded key recheck and publication.
    let mut published = None;
    let change = install_key(&profiles, output, &key, current, |check_key| {
        let locked = lock_current(dir, &profiles)?;
        let accounts = read_profiles(&locked, true)?;
        ensure!(
            !accounts.iter().any(|(u, _)| u.username == name),
            "Account already exists. Choose a new name or revoke the old one"
        );
        ensure!(accounts.len() < MAX_USERS, "Too many web accounts");
        // Lock acquisition and the profile scan can both take time. Verify
        // the actual output path again immediately before publication.
        check_key()?;
        verify_directory(dir, &locked)?;
        verify_directory(&pinned(&locked).join(RECOVERY), &recovery)?;
        // The tempfile fallback may publish a second link that the reader
        // refuses. Use the same no-replace rename as the recording store.
        profile.install(&target)?;
        published = grant.published(&profile.fresh.file, &body);
        drop(locked);
        Ok(outcome(profiles.sync_all().and(recovery.sync_all())))
    })?;
    Ok((change, published))
}

/// Replace exactly the profile the owner reviewed. A different grant needs
/// a fresh key even if this user once had the same permissions. The server
/// rejects retired keys, including previously valid backups.
pub fn update_checked(
    cfg: &Config,
    dir: &Path,
    expected: &Account,
    output: &Path,
    rights: &[String; 3],
) -> Result<Change> {
    update_checked_if_current(cfg, dir, expected, output, rights, || true).map(|(change, _)| change)
}

pub fn update_checked_if_current(
    cfg: &Config,
    dir: &Path,
    expected: &Account,
    output: &Path,
    rights: &[String; 3],
    current: impl FnOnce() -> bool + Send + 'static,
) -> Result<(Change, Option<Account>)> {
    const STALE: &str = "Web account changed. Refresh and select it again";
    ensure!(expected.valid && valid_name(&expected.username), STALE);
    let profiles = open_directory(dir)?.context(STALE)?;
    let path = pinned(&profiles).join(format!("{}.toml", expected.username));
    let (user, revision) = read(&path)?;
    ensure!(revision == expected.revision, STALE);
    ensure!(user.binding_sha256 == Some(user.binding(cfg)?), STALE);
    let key = token()?;
    let (body, grant) = profile_body(cfg, &user.username, KeyDigest::hash(&key).0, rights)?;
    let (recovery, profile) = account_stage(&profiles, &body)?;

    // A failed key write must leave the old account usable. After staging,
    // take the publication lock and recheck both the directory and revision
    // so an intervening revoke or change always wins.
    let mut published = None;
    let change = install_key(&profiles, output, &key, current, |check_key| {
        let locked = lock_current(dir, &profiles)?;
        read_profiles(&locked, false)?;
        let (_, selected) = read_pinned(&path)?;
        ensure!(selected.revision == revision, STALE);
        check_key()?;
        verify_directory(dir, &locked)?;
        verify_directory(&pinned(&locked).join(RECOVERY), &recovery)?;
        selected.exchange(&path, &profile)?;
        let displaced = &profile.path;
        let clean =
            selected.matches(displaced).unwrap_or(false) && fs::remove_file(displaced).is_ok();
        published = grant.published(&profile.fresh.file, &body);
        Ok(finish_change(locked, clean, || {
            profiles.sync_all().and(recovery.sync_all())
        }))
    })?;
    Ok((change, published))
}

fn install_key(
    profiles: &File,
    output: &Path,
    key: &str,
    current: impl FnOnce() -> bool + Send + 'static,
    publish: impl FnOnce(&dyn Fn() -> Result<()>) -> Result<Change>,
) -> Result<Change> {
    static CHECKS: KeyChecks = KeyChecks {
        slots: Semaphore::const_new(16),
        timeout: Duration::from_secs(1),
    };
    install_key_with(profiles, output, key, publish, &CHECKS, move |path| {
        if !current() {
            return Err(std::io::Error::other(
                "Camera configuration or key folder changed",
            ));
        }
        path.symlink_metadata()
    })
}

#[derive(Debug)]
pub struct UnconfirmedKey;
impl std::fmt::Display for UnconfirmedKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Could not confirm key verification or cleanup. Account unchanged. Check the unused key file before retrying.")
    }
}
impl std::error::Error for UnconfirmedKey {}

#[derive(Debug)]
pub struct UnconfirmedGrant;
impl std::fmt::Display for UnconfirmedGrant {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Could not confirm the account change. Keep both keys and check the account.")
    }
}
impl std::error::Error for UnconfirmedGrant {}

struct KeyChecks {
    slots: Semaphore,
    timeout: Duration,
}

fn install_key_with(
    profiles: &File,
    output: &Path,
    key: &str,
    publish: impl FnOnce(&dyn Fn() -> Result<()>) -> Result<Change>,
    checks: &'static KeyChecks,
    reported: impl FnOnce(&Path) -> std::io::Result<fs::Metadata> + Send + 'static,
) -> Result<Change> {
    // Reserve before creating a key. A stalled read keeps its slot until it
    // actually returns, even if the profile operation has already timed out.
    let slot = checks
        .slots
        .try_acquire()
        .context("Key checks are busy. Try again later")?;
    let parent = output
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let key_dir = File::options()
        .read(true)
        .custom_flags(OFlag::O_DIRECTORY.bits())
        .open(parent)?;
    let dest_info = key_dir.metadata()?;
    let is_target =
        |info: &fs::Metadata| (info.dev(), info.ino()) == (dest_info.dev(), dest_info.ino());
    // Resolve symlinks and descendants through the pinned paths. Also
    // reject direct bind aliases of either directory by inode.
    ensure!(
        !is_target(&profiles.metadata()?)
            && !is_target(&pinned(profiles).join(RECOVERY).symlink_metadata()?)
            && !fs::read_link(pinned(&key_dir))?.starts_with(fs::read_link(pinned(profiles))?),
        "Choose a key file outside the access profiles"
    );
    let filename = output
        .file_name()
        .context("Choose a new file for the key")?;
    let path = pinned(&key_dir).join(filename);
    let mut staged = tempfile::NamedTempFile::new_in(pinned(&key_dir))?;
    staged
        .as_file()
        .set_permissions(fs::Permissions::from_mode(0o600))?;
    let expected = format!("{key}\n");
    staged.write_all(expected.as_bytes())?;
    staged.as_file().sync_all()?;
    let original = staged.as_file().metadata()?;
    let dest = staged
        .persist_noclobber(&path)
        .map_err(|e| e.error)
        .context("Choose a new file for the key")?;
    // Keep the file and directory pinned. Never remove a replacement, link
    // or edited destination when rolling back a failed profile publication.
    let verify_metadata = |current: &fs::Metadata, original: &fs::Metadata| -> Result<()> {
        ensure!(
            current.is_file()
                && current.nlink() == 1
                && private(current)
                && current.mode() & 0o777 == 0o600
                && current.dev() == original.dev()
                && current.ino() == original.ino()
                && current.len() == original.len()
                && current.modified()? == original.modified()?,
            "Key destination changed during creation"
        );
        Ok(())
    };
    // Compare only the expected token and newline, never an amount
    // derived from an edited destination. Recheck identity after the read.
    let verify_key =
        move |path: &Path, original: &fs::Metadata, file: &File, expected: &[u8]| -> Result<()> {
            let before = path.symlink_metadata()?;
            verify_metadata(&before, original)?;
            let mut bytes = vec![0; expected.len()];
            file.read_exact_at(&mut bytes, 0)?;
            ensure!(
                bool::from(bytes.ct_eq(expected))
                    && crate::seal::unchanged(&before, &path.symlink_metadata()?),
                "Key destination changed during creation"
            );
            Ok(())
        };
    let uncertain = Cell::new(false);
    let install = || -> Result<Change> {
        key_dir.sync_all()?;
        verify_metadata(&path.symlink_metadata()?, &original)?;
        let pending = Cell::new(Some((slot, reported)));
        publish(&|| {
            let (slot, reported) = pending.take().context("Key already checked")?;
            // Only read-only checks may outlive the wait. The worker never
            // owns the profile lock, the staged profile or a cleanup action.
            let dir = key_dir.try_clone()?;
            let file = dest.try_clone()?;
            let pinned_path = pinned(&dir).join(filename);
            let original = original.clone();
            let output = output.to_owned();
            let expected = expected.clone();
            let verify = move || -> Result<()> {
                let _pin = dir;
                verify_metadata(&pinned_path.symlink_metadata()?, &original)?;
                verify_metadata(&reported(&output)?, &original)?;
                verify_key(&pinned_path, &original, &file, expected.as_bytes())
            };
            let (send, recv) = mpsc::channel();
            std::thread::Builder::new()
                .name("key-check".into())
                .spawn(move || {
                    let _slot = slot;
                    let _ = send.send(verify());
                })?;
            recv.recv_timeout(checks.timeout).map_err(|_| {
                uncertain.set(true);
                UnconfirmedKey
            })?
        })
    };
    install().map_err(|error| {
        if uncertain.get() || error.is::<UnconfirmedGrant>() {
            // The grant may already require this key, or a metadata
            // read may still be blocked. Never retry it synchronously
            // or unlink an unverified destination on a timeout.
            return error;
        }
        if verify_key(&path, &original, &dest, expected.as_bytes()).is_err()
            || fs::remove_file(&path).is_err()
            || key_dir.sync_all().is_err()
        {
            return error.context(UnconfirmedKey);
        }
        error
    })
}

fn read(path: &Path) -> Result<(Profile, [u8; 32])> {
    let (user, pin) = read_pinned(path)?;
    Ok((user, pin.revision))
}

fn read_pinned(path: &Path) -> Result<(Profile, Selected)> {
    let f = File::options()
        .read(true)
        .custom_flags((OFlag::O_NOFOLLOW | OFlag::O_NONBLOCK).bits())
        .open(path)?;
    let info = f.metadata()?;
    ensure!(
        info.is_file() && private(&info) && info.nlink() == 1,
        "Use a private web access file"
    );
    let mut text = String::new();
    (&f).take(MAX_BYTES as u64 + 1).read_to_string(&mut text)?;
    ensure!(text.len() <= MAX_BYTES, "Web access file too large");
    let user: Profile =
        toml::from_str(&text).map_err(|_| anyhow::anyhow!("Invalid web access profile"))?;
    user.validate()?;
    ensure!(
        path.file_stem() == Some(user.username.as_ref()),
        "Invalid account filename"
    );
    let now = path.symlink_metadata()?;
    ensure!(
        now.dev() == info.dev()
            && now.ino() == info.ino()
            && now.ctime() == info.ctime()
            && now.ctime_nsec() == info.ctime_nsec(),
        "Web access profile changed while reading"
    );
    Ok((
        user,
        Selected {
            revision: profile_revision(&info, &text),
            file: f,
            info,
        },
    ))
}

struct Selected {
    revision: [u8; 32],
    file: File,
    info: fs::Metadata,
}

fn move_new(from: &Path, to: &Path) -> Result<()> {
    use nix::fcntl::{renameat2, RenameFlags, AT_FDCWD};
    renameat2(AT_FDCWD, from, AT_FDCWD, to, RenameFlags::RENAME_NOREPLACE)?;
    Ok(())
}

impl Selected {
    // Require the original ctime until the rename itself changes it.
    fn current(&self, path: &Path) -> Result<bool> {
        Ok(self.matches(path)? && crate::seal::unchanged(&self.info, &path.symlink_metadata()?))
    }

    // Pin the inode through the move. Rename updates ctime, so check the
    // bytes against the original revision and the original metadata.
    fn matches(&self, path: &Path) -> Result<bool> {
        let info = path.symlink_metadata()?;
        if !info.is_file()
            || info.len() > MAX_BYTES as u64
            || info.nlink() != 1
            || !private(&info)
            || info.mode() != self.info.mode()
            || (info.dev(), info.ino(), info.len(), info.modified()?)
                != (
                    self.info.dev(),
                    self.info.ino(),
                    self.info.len(),
                    self.info.modified()?,
                )
        {
            return Ok(false);
        }
        let mut bytes = vec![0; self.info.len() as usize];
        self.file.read_exact_at(&mut bytes, 0)?;
        Ok(
            profile_revision(&self.info, std::str::from_utf8(&bytes)?) == self.revision
                && crate::seal::unchanged(&info, &path.symlink_metadata()?),
        )
    }

    // At every crash point the public name exists. The displaced file
    // stays private until its exact original revision has been verified.
    fn exchange(&self, path: &Path, profile: &StagedProfile) -> Result<()> {
        use nix::fcntl::{renameat2, RenameFlags, AT_FDCWD};
        let fresh = &profile.fresh;
        let stage = &profile.path;
        ensure!(
            fresh.current(stage)? && self.current(path)?,
            "Web account changed during publication"
        );
        let swap = || {
            renameat2(
                AT_FDCWD,
                stage,
                AT_FDCWD,
                path,
                RenameFlags::RENAME_EXCHANGE,
            )
        };
        swap()?;
        if !self.matches(stage).unwrap_or(false) {
            // An unlocked restore raced the exchange. Keep both files
            // if another replacement now occupies the public name.
            if fresh.matches(path).unwrap_or(false)
                && swap().is_ok()
                && fresh.matches(stage).unwrap_or(false)
            {
                let _ = fs::remove_file(stage);
                anyhow::bail!("Web account changed during publication. Check the restored profile");
            }
            // The new grant might be public. Never discard its key
            // unless the rollback positively identified the displaced grant.
            return Err(UnconfirmedGrant.into());
        }
        ensure!(fresh.matches(path).unwrap_or(false), UnconfirmedGrant);
        Ok(())
    }

    // Readers share the directory lock. An unlocked restore may still
    // intervene. Keep its data under a private, non-authorizing name if
    // the public name is already occupied again when we roll back.
    fn retire(&self, path: &Path) -> Result<bool> {
        let mut nonce = [0u8; 16];
        getrandom::fill(&mut nonce)?;
        let hidden = path.with_file_name(format!(".retired-{:032x}", u128::from_le_bytes(nonce)));
        ensure!(
            self.current(path)?,
            "Web account changed during publication"
        );
        move_new(path, &hidden)?;
        let apply = || -> Result<()> {
            ensure!(
                self.matches(&hidden)?,
                "Web account changed during publication"
            );
            Ok(())
        };
        if let Err(error) = apply() {
            move_new(&hidden, path).context(
                "Account changed again. Check the retained .retired- profile before retrying",
            )?;
            return Err(error);
        }
        Ok(self.matches(&hidden).unwrap_or(false) && fs::remove_file(&hidden).is_ok())
    }
}

fn profile_revision(info: &fs::Metadata, text: &str) -> [u8; 32] {
    // Bind the management selection to the exact file, including replacements
    // containing the same bytes. A plain username is not a safe revoke handle.
    let mut revision = Sha256::new();
    revision.update(info.dev().to_be_bytes());
    revision.update(info.ino().to_be_bytes());
    revision.update(info.ctime().to_be_bytes());
    revision.update(info.ctime_nsec().to_be_bytes());
    revision.update(text.as_bytes());
    revision.finalize().into()
}

fn read_profiles(profiles: &File, reserve_profile: bool) -> Result<Vec<(Profile, [u8; 32])>> {
    let mut entries = Vec::new();
    // Issue reserves its final public name under the publication lock.
    let mut count = usize::from(reserve_profile);
    for entry in pinned(profiles).read_dir()? {
        let path = entry?.path();
        // The bounded private staging and recovery folder is excluded.
        if path.file_name().is_some_and(|name| name == RECOVERY)
            && path.symlink_metadata()?.is_dir()
        {
            continue;
        }
        count += 1;
        ensure!(
            count <= MAX_USERS * 8,
            "Too many web access directory entries"
        );
        if !path.extension().is_some_and(|ext| ext == "toml") {
            continue;
        }
        ensure!(entries.len() < MAX_USERS, "Too many web accounts");
        entries.push(read(&path)?);
    }
    Ok(entries)
}

/// A missing account directory means no accounts have been issued yet.
/// Malformed profiles fail the whole listing instead of silently hiding users.
pub fn list(cfg: &Config, dir: &Path) -> Result<Vec<Account>> {
    let mut accounts = credentials(cfg, dir)?
        .into_iter()
        .map(|(account, _)| account)
        .collect::<Vec<_>>();
    accounts.sort_unstable_by(|a, b| a.username.cmp(&b.username));
    Ok(accounts)
}

/// An advisory desktop listing must not hold the publication lock through
/// a stalled read. The desktop rechecks revisions on every change. Never
/// use this snapshot to admit requests or return credentials to the UI.
pub fn desktop_list(cfg: &Config, dir: &Path) -> Result<Vec<Account>> {
    let Some(profiles) = open_directory(dir)? else {
        return Ok(Vec::new());
    };
    let before = profiles.metadata()?;
    let mut users = Vec::new();
    for (profile, revision) in read_profiles(&profiles, false)? {
        let valid = profile.binding_sha256.as_ref().is_some_and(|binding| {
            profile
                .binding(cfg)
                .is_ok_and(|current| &current == binding)
        });
        users.push(profile.into_account(revision, valid).0);
    }
    verify_directory(dir, &profiles)?;
    ensure!(
        crate::seal::unchanged(&before, &profiles.metadata()?),
        "Accounts changed while reading"
    );
    users.sort_unstable_by(|a, b| a.username.cmp(&b.username));
    Ok(users)
}

/// Read one complete generation under the publication lock. Each proof
/// and grant comes from the same checked file and revision.
pub fn credentials(cfg: &Config, dir: &Path) -> Result<Vec<(Account, KeyDigest)>> {
    let Some(profiles) = open_directory(dir)? else {
        return Ok(Vec::new());
    };
    let profiles = acquire(dir, profiles, true)?;
    let mut accounts = Vec::new();
    for (profile, revision) in read_profiles(&profiles, false)? {
        let valid = profile.binding_sha256.as_ref().is_some_and(|binding| {
            profile
                .binding(cfg)
                .is_ok_and(|current| &current == binding)
        });
        accounts.push(profile.into_account(revision, valid));
    }
    verify_directory(dir, &profiles)?;
    Ok(accounts)
}

/// Recheck the exact admitted profile on every web request. A deleted,
/// modified or replaced account cannot inherit an existing session. Return
/// an error for a failed I/O check so an unavailable proof is never accepted
/// and other clients' sessions survive a temporary storage failure.
pub fn current(dir: &Path, expected: &Account) -> Result<Option<KeyDigest>> {
    if !expected.valid || !valid_name(&expected.username) {
        return Ok(None);
    }
    let check = || -> Result<Option<KeyDigest>> {
        let Some(profiles) = open_directory(dir)? else {
            return Ok(None);
        };
        let path = pinned(&profiles).join(format!("{}.toml", expected.username));
        let (user, revision) = read(&path)?;
        verify_directory(dir, &profiles)?;
        Ok((revision == expected.revision).then_some(KeyDigest(user.key_sha256)))
    };
    match check() {
        Ok(proof) => Ok(proof),
        Err(error) => match error.downcast_ref::<std::io::Error>().map(|io| io.kind()) {
            // A missing, malformed or unsafe profile is a definite denial.
            None | Some(ErrorKind::NotFound | ErrorKind::InvalidData) => Ok(None),
            Some(_) => Err(error),
        },
    }
}

fn remove(
    dir: &Path,
    name: &str,
    expected: Option<&Account>,
    active: impl Fn() -> Result<()>,
) -> Result<Change> {
    ensure!(valid_name(name), "Invalid account name");
    let profiles = lock_directory(dir)?;
    // Listing and granting need the full directory. Revocation only needs
    // this exact, private, uniquely linked profile at its verified filename.
    let path = pinned(&profiles).join(format!("{name}.toml"));
    let (_, selected) = read_pinned(&path)?;
    if let Some(expected) = expected {
        ensure!(
            selected.revision == expected.revision,
            "Web account changed. Refresh and select it again"
        );
    }
    active()?;
    verify_directory(dir, &profiles)?;
    let pin = profiles.try_clone()?;
    let clean = selected.retire(&path)?;
    Ok(finish_change(profiles, clean, || pin.sync_all()))
}

/// The CLI can revoke a named profile without a readable camera config.
pub fn revoke(dir: &Path, name: &str) -> Result<Change> {
    remove(dir, name, None, || Ok(()))
}

/// The command line accepts the original concrete config name even if the
/// file was removed. Pin its parent before checking the final component.
pub fn revoke_config(config: &Path, name: &str) -> Result<Change> {
    remove_config(config, name, None)
}

/// Revoke only the desktop selection from the original concrete location.
/// An unreadable or missing configuration cannot grant new access.
pub fn revoke_config_checked(config: &Path, expected: &Account) -> Result<Change> {
    remove_config(config, &expected.username, Some(expected))
}

fn remove_config(config: &Path, name: &str, expected: Option<&Account>) -> Result<Change> {
    const CONCRETE: &str =
        "To revoke access, pass the concrete configuration path used at startup, without symlinks or '..'";
    let absolute = std::path::absolute(config)?;
    let parent = absolute.parent().context(CONCRETE)?;
    let directory = File::options()
        .read(true)
        .custom_flags(OFlag::O_DIRECTORY.bits())
        .open(parent)?;
    let base = pinned(&directory);
    let target = base.join(absolute.file_name().context(CONCRETE)?);
    let active = || {
        // Checking the leaf through /proc only proves it is still in the
        // pinned parent. A restore may have retired that entire directory.
        ensure!(fs::read_link(&base)? == parent, CONCRETE);
        let pinned = directory.metadata()?;
        let live = parent.symlink_metadata()?;
        ensure!(
            (live.dev(), live.ino()) == (pinned.dev(), pinned.ino()),
            CONCRETE
        );
        match target.symlink_metadata() {
            Ok(meta) => ensure!(meta.is_file(), CONCRETE),
            Err(e) if e.kind() == ErrorKind::NotFound => (),
            Err(e) => return Err(e.into()),
        }
        Ok(())
    };
    active()?;
    remove(&resolved_directory(&target), name, expected, active)
}

/// Remove the selected account only if it is unchanged since listing.
pub fn revoke_checked(dir: &Path, expected: &Account) -> Result<Change> {
    remove(dir, &expected.username, Some(expected), || Ok(()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::{symlink, PermissionsExt};

    fn issue_test_account(root: &Path) -> Result<(Config, PathBuf)> {
        let path = root.join("test.toml");
        fs::write(
            &path,
            r#"
camera = [
  { id = "a", name = "A", codec = "h264", url = "rtsps://127.0.0.1/a" },
  { id = "b", name = "B", codec = "h265", url = "rtsps://127.0.0.1/b" },
]
"#,
        )?;
        let cfg = Config::load(&path)?;
        let dir = directory(&path);
        assert!(list(&cfg, &dir)?.is_empty());
        issue(
            &cfg,
            &dir,
            "reader",
            &root.join("key"),
            &["a".into(), "b".into(), "a".into()],
        )?;
        Ok((cfg, dir))
    }

    #[test]
    fn launch_stamp_binds_the_directory_even_on_the_same_volume() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let (mut cfg, _) = issue_test_account(tmp.path())?;
        cfg.store = Some(tmp.path().to_owned());
        cfg.store_identity = Some("a".repeat(64));
        let before = viewer_revision(&cfg, [])?;
        assert_eq!(before, viewer_revision(&cfg, [])?);
        cfg.store_identity = Some("b".repeat(64));
        assert_ne!(before, viewer_revision(&cfg, [])?);
        Ok(())
    }

    #[test]
    fn blocked_configuration_check_cannot_pin_a_grant() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let (cfg, dir) = issue_test_account(tmp.path())?;
        let account = list(&cfg, &dir)?.remove(0);
        let key = tmp.path().join("changed");
        let (send, wait) = mpsc::channel();
        let result = update_checked_if_current(
            &cfg,
            &dir,
            &account,
            &key,
            &["a".into(), "".into(), "".into()],
            move || wait.recv_timeout(Duration::from_secs(3)).is_ok(),
        );
        assert!(result.is_err_and(|error| error.is::<UnconfirmedKey>()));
        revoke_checked(&dir, &account)?;
        let _ = send.send(());
        assert!(list(&cfg, &dir)?.is_empty());
        Ok(())
    }

    #[test]
    fn restrictive_umask_preserves_readable_private_files() -> Result<()> {
        // umask is process-wide. Isolate this check from parallel tests.
        const CHILD: &str = "KESTREL_TEST_PRIVATE_UMASK";
        if std::env::var_os(CHILD).is_none() {
            let result = std::process::Command::new(std::env::current_exe()?)
                .arg("--exact")
                .arg("accounts::tests::restrictive_umask_preserves_readable_private_files")
                .env(CHILD, "yes")
                .output()?;
            assert!(
                result.status.success(),
                "{}",
                String::from_utf8_lossy(&result.stdout)
            );
            return Ok(());
        }
        let tmp = tempfile::tempdir()?;
        let (cfg, dir) = issue_test_account(tmp.path())?;
        let key = tmp.path().join("other.key");
        nix::sys::stat::umask(nix::sys::stat::Mode::S_IRWXU);
        let fresh = tmp.path().join("fresh");
        let keys = tmp.path().join("keys");
        let key_dir = prepare_sidecar(&keys)?;
        assert_eq!(key_dir.metadata()?.mode() & 0o777, 0o700);
        issue(
            &cfg,
            &fresh,
            "first",
            &keys.join("first"),
            &["a".into(), "".into(), "".into()],
        )?;
        assert_eq!(list(&cfg, &fresh)?.len(), 1);
        issue(
            &cfg,
            &dir,
            "other",
            &key,
            &["a".into(), "".into(), "".into()],
        )?;
        for path in [key, dir.join("other.toml")] {
            assert_eq!(path.metadata()?.mode() & 0o777, 0o600);
            assert!(File::open(path)?.metadata()?.len() > 0);
        }
        assert_eq!(list(&cfg, &dir)?.len(), 2);
        Ok(())
    }

    #[test]
    fn failed_rollback_never_removes_a_possibly_active_key() -> Result<()> {
        let root = tempfile::tempdir()?;
        let (cfg, dir) = issue_test_account(root.path())?;
        let folder = open_directory(&dir)?.unwrap();
        let path = dir.join("reader.toml");
        let key = root.path().join("rotation");
        let (_, old) = read_pinned(&path)?;
        let (body, _) = profile_body(
            &cfg,
            "reader",
            KeyDigest::hash("new").0,
            &["b".into(), "".into(), "".into()],
        )?;
        let replacement = stage_profile(&folder, &body)?;
        let result = install_key(
            &folder,
            &key,
            "new",
            || true,
            |check| {
                check()?;
                old.exchange(&path, &replacement)?;
                // Fail after publication without proof of a reverse exchange.
                Err(UnconfirmedGrant.into())
            },
        );
        assert!(result.is_err_and(|e| e.is::<UnconfirmedGrant>()));
        let key = fs::read_to_string(key)?;
        assert!(credentials(&cfg, &dir)?[0].1 == KeyDigest::hash(key.trim_end()));
        Ok(())
    }

    #[test]
    fn interrupted_exchange_keeps_the_new_grant_and_the_displaced_original() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let (cfg, dir) = issue_test_account(tmp.path())?;
        let folder = open_directory(&dir)?.unwrap();
        let path = dir.join("reader.toml");
        let (_, old) = read_pinned(&path)?;
        let (body, _) = profile_body(
            &cfg,
            "reader",
            KeyDigest::hash("test").0,
            &["b".into(), "".into(), "".into()],
        )?;
        for i in 1..MAX_USERS * 8 {
            fs::write(dir.join(format!("other-{i}")), "")?;
        }
        let (recovery, profile) = account_stage(&folder, &body)?;
        old.exchange(&path, &profile)?;
        assert!(old.matches(&profile.path)?);
        drop(profile);
        drop(recovery);
        drop(folder);
        // Simulate a restart before cleanup using a fresh directory descriptor.
        let users = credentials(&cfg, &dir)?;
        assert_eq!(users.len(), 1);
        assert_eq!(users[0].0.live, ["b"]);
        assert!(users[0].1 == KeyDigest::hash("test"));
        Ok(())
    }

    #[test]
    fn a_restore_during_the_final_check_is_never_overwritten_or_revoked() -> Result<()> {
        for update in [true, false] {
            let tmp = tempfile::tempdir()?;
            let (cfg, dir) = issue_test_account(tmp.path())?;
            let selected = list(&cfg, &dir)?.remove(0);
            let path = dir.join("reader.toml");
            let replacement = tmp.path().join("replacement");
            fs::copy(&path, &replacement)?;
            let other = File::open(&replacement)?;
            let restore = || fs::rename(&replacement, &path);
            let output = tmp.path().join("new.key");
            let failed = if update {
                update_checked_if_current(
                    &cfg,
                    &dir,
                    &selected,
                    &output,
                    &["b".into(), "".into(), "".into()],
                    {
                        let (source, target) = (replacement.clone(), path.clone());
                        move || fs::rename(source, target).is_ok()
                    },
                )
                .is_err()
            } else {
                remove(&dir, "reader", Some(&selected), || Ok(restore()?)).is_err()
            };
            assert!(failed && !output.exists());
            assert_eq!(path.metadata()?.ino(), other.metadata()?.ino());
            assert_eq!(list(&cfg, &dir)?.len(), 1);
        }
        Ok(())
    }

    #[test]
    fn descriptor_failure_cleans_only_our_empty_staging_directory() -> Result<()> {
        for replaced in [false, true] {
            let root = tempfile::tempdir()?;
            let folder = File::open(root.path())?;
            let target = root.path().join("access");
            let mut stage = PathBuf::new();
            let result = create_sidecar(&target, &folder, |path| {
                stage = path.to_owned();
                if replaced {
                    fs::rename(path, root.path().join("retired"))?;
                    fs::create_dir(path)?;
                }
                Err(std::io::Error::from_raw_os_error(nix::libc::EMFILE))
            });
            assert!(result.is_err() && !target.exists());
            assert_eq!(stage.is_dir(), replaced);
            assert_eq!(
                root.path().read_dir()?.count(),
                if replaced { 2 } else { 0 }
            );
        }
        Ok(())
    }

    #[test]
    fn issue_at_capacity_does_not_break_concurrent_refresh() -> Result<()> {
        let root = tempfile::tempdir()?;
        let (cfg, dir) = issue_test_account(root.path())?;
        if dir.join(RECOVERY).exists() {
            fs::remove_dir(dir.join(RECOVERY))?;
        }
        for i in 1..MAX_USERS * 8 {
            fs::write(dir.join(format!("other-{i}")), "")?;
        }
        let output = root.path().join("extra.key");
        let rights = ["a".into(), "".into(), "".into()];
        let locked = acquire(&dir, open_directory(&dir)?.unwrap(), true)?;
        std::thread::scope(|scope| -> Result<()> {
            let worker = scope.spawn(|| issue(&cfg, &dir, "extra", &output, &rights));
            let deadline = Instant::now() + Duration::from_secs(3);
            while !output.exists() && Instant::now() < deadline && !worker.is_finished() {
                std::thread::sleep(Duration::from_millis(5));
            }
            let staged = output.exists();
            let refresh = credentials(&cfg, &dir);
            drop(locked);
            assert!(worker.join().unwrap().is_err());
            assert!(staged && !output.exists());
            assert_eq!(refresh?.len(), 1);
            Ok(())
        })?;
        fs::remove_file(dir.join("other-1"))?;
        issue(&cfg, &dir, "extra", &output, &rights)?;
        assert_eq!(credentials(&cfg, &dir)?.len(), 2);
        Ok(())
    }

    #[test]
    fn account_store_and_its_aliases_cannot_receive_keys() -> Result<()> {
        let root = tempfile::tempdir()?;
        let (cfg, dir) = issue_test_account(root.path())?;
        let rights = ["a".into(), "".into(), "".into()];
        let recovery = dir.join(RECOVERY);
        if recovery.exists() {
            fs::remove_dir(&recovery)?;
        }
        assert!(issue(&cfg, &dir, "extra", &recovery, &rights).is_err());
        prepare_sidecar(&recovery)?;
        for (name, folder) in [("profiles", &dir), ("private", &recovery)] {
            let alias = root.path().join(name);
            std::os::unix::fs::symlink(folder, &alias)?;
            let output = alias.join("key");
            assert!(issue(&cfg, &dir, "extra", &output, &rights).is_err());
            assert!(!output.exists());
        }
        let selected = list(&cfg, &dir)?.remove(0);
        let nested = dir.join("nested");
        fs::create_dir(&nested)?;
        assert!(update_checked(&cfg, &dir, &selected, &nested.join("key"), &rights).is_err());
        assert!(!nested.join("key").exists());
        update_checked(
            &cfg,
            &dir,
            &selected,
            &root.path().join("external.toml"),
            &rights,
        )?;
        Ok(())
    }

    fn rewrite_preserving_mtime(path: &Path) -> std::io::Result<()> {
        let file = File::options().write(true).open(path)?;
        let original = file.metadata()?;
        fs::write(path, vec![b'x'; original.len() as usize])?;
        file.set_modified(original.modified()?)
    }

    #[test]
    fn staged_grants_reject_rewrites_and_preserve_restored_files() -> Result<()> {
        for update in [false, true] {
            for (replace, proceed) in [(false, true), (true, true), (true, false)] {
                let root = tempfile::tempdir()?;
                let (cfg, dir) = issue_test_account(root.path())?;
                let selected = list(&cfg, &dir)?.remove(0);
                let output = root.path().join("new.key");
                let rights = ["b".into(), "".into(), "".into()];
                let recovery = dir.join(RECOVERY);
                let (sent, changed) = mpsc::channel();
                let restore = move || {
                    let stage = recovery.read_dir().unwrap().next().unwrap().unwrap().path();
                    if replace {
                        let other = recovery.join("other");
                        fs::write(&other, "restored").unwrap();
                        fs::rename(other, &stage).unwrap();
                    } else {
                        rewrite_preserving_mtime(&stage).unwrap();
                    }
                    let bytes = fs::read(&stage).unwrap();
                    sent.send((stage, bytes)).unwrap();
                    proceed
                };
                let result = if update {
                    update_checked_if_current(&cfg, &dir, &selected, &output, &rights, restore)
                } else {
                    issue_if_current(&cfg, &dir, "extra", &output, &rights, restore)
                };
                let (stage, expected) = changed.try_recv()?;
                assert!(result.is_err() && !output.exists());
                assert!(fs::read(stage)? == expected);
                assert!(!dir.join("extra.toml").exists());
                assert!(current(&dir, &selected)?.is_some());
            }
        }
        Ok(())
    }

    #[test]
    fn oversized_profile_is_never_a_matching_revision() -> Result<()> {
        let root = tempfile::tempdir()?;
        let text = "x".repeat(MAX_BYTES + 1);
        let folder = File::open(root.path())?;
        let stage = stage_profile(&folder, &text)?;
        assert!(!stage.fresh.matches(&stage.path)?);
        Ok(())
    }

    #[test]
    fn in_place_key_rewrites_block_publication_and_survive_rollback() -> Result<()> {
        let root = tempfile::tempdir()?;
        let (cfg, dir) = issue_test_account(root.path())?;
        let selected = list(&cfg, &dir)?.remove(0);
        let rights = ["b".into(), "".into(), "".into()];
        for action in ["issue", "update", "rollback"] {
            let output = root.path().join(action);
            let key = output.clone();
            let tamper = move || rewrite_preserving_mtime(&key).is_ok();
            let change = match action {
                "issue" => {
                    issue_if_current(&cfg, &dir, "extra", &output, &rights, tamper).map(|p| p.0)
                }
                "update" => {
                    update_checked_if_current(&cfg, &dir, &selected, &output, &rights, tamper)
                        .map(|p| p.0)
                }
                _ => install_key(
                    &open_directory(&dir)?.unwrap(),
                    &output,
                    &token()?,
                    || true,
                    |check| {
                        check()?;
                        rewrite_preserving_mtime(&output)?;
                        anyhow::bail!("Publication failed")
                    },
                ),
            };
            assert!(change.is_err_and(|e| e.is::<UnconfirmedKey>()));
            assert!(fs::read(&output)? == [b'x'; 65]);
            assert_eq!(list(&cfg, &dir)?.len(), 1);
            assert!(current(&dir, &selected)?.is_some());
        }
        Ok(())
    }

    #[test]
    fn a_private_mode_edit_invalidates_update_and_revoke_before_the_move() -> Result<()> {
        for update in [true, false] {
            let root = tempfile::tempdir()?;
            let (cfg, dir) = issue_test_account(root.path())?;
            let selected = list(&cfg, &dir)?.remove(0);
            let path = dir.join("reader.toml");
            let original = fs::read(&path)?;
            let output = root.path().join("new.key");
            let target = path.clone();
            let edit = move || fs::set_permissions(&target, fs::Permissions::from_mode(0o400));
            let failed = if update {
                update_checked_if_current(
                    &cfg,
                    &dir,
                    &selected,
                    &output,
                    &["b".into(), "".into(), "".into()],
                    move || edit().is_ok(),
                )
                .is_err()
            } else {
                remove(&dir, "reader", Some(&selected), || Ok(edit()?)).is_err()
            };
            assert!(failed && !output.exists());
            assert!(fs::read(&path)? == original);
            assert_eq!(path.metadata()?.mode() & 0o777, 0o400);
        }
        Ok(())
    }

    #[test]
    fn a_full_recovery_directory_blocks_updates_but_keeps_accounts_readable() -> Result<()> {
        let root = tempfile::tempdir()?;
        let (cfg, dir) = issue_test_account(root.path())?;
        let folder = open_directory(&dir)?.unwrap();
        let recovery = prepare_sidecar(&dir.join(RECOVERY))?;
        for i in 0..MAX_USERS {
            fs::write(pinned(&recovery).join(i.to_string()), "preserved")?;
        }
        assert!(account_stage(&folder, "x").is_err());
        let lock = lock_directory(&dir)?;
        let first = desktop_list(&cfg, &dir)?.remove(0);
        drop(lock);
        revoke_checked(&dir, &first)?;
        assert!(list(&cfg, &dir)?.is_empty());
        Ok(())
    }

    #[test]
    fn updating_at_the_directory_limit_excludes_its_private_stage() -> Result<()> {
        let root = tempfile::tempdir()?;
        let (cfg, dir) = issue_test_account(root.path())?;
        for i in 1..MAX_USERS * 8 {
            fs::write(dir.join(format!("other-{i}")), "")?;
        }
        let selected = list(&cfg, &dir)?.remove(0);
        let key = root.path().join("changed");
        let rights = ["b".into(), String::new(), String::new()];
        update_checked(&cfg, &dir, &selected, &key, &rights)?;
        assert_eq!(list(&cfg, &dir)?[0].live, ["b"]);
        assert!(issue(&cfg, &dir, "another", &root.path().join("extra"), &rights).is_err());
        fs::write(dir.join("over"), "")?;
        assert!(list(&cfg, &dir).is_err());
        Ok(())
    }

    #[test]
    fn a_configuration_edit_during_parsing_invalidates_the_loaded_version() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let path = tmp.path().join("config.toml");
        let sample = include_str!("../cameras.example.toml");
        fs::write(&path, sample)?;
        let result = read_resolved(&path, |file| {
            let cfg = Config::read_config(file)?;
            fs::write(&path, format!("{sample}\n# changed"))?;
            Ok(cfg)
        });
        assert!(result.is_err());
        let (_, version) = load_resolved_versioned(&path)?;
        assert!(crate::seal::unchanged(&version, &path.metadata()?));
        Ok(())
    }

    #[test]
    fn startup_and_desktop_reject_an_oversized_configuration() -> Result<()> {
        let root = tempfile::tempdir()?;
        let path = root.path().join("config.toml");
        let sample = include_str!("../cameras.example.toml");
        fs::write(&path, format!("{sample}\n#{}", "x".repeat(1024 * 1024)))?;
        assert!(Config::load(&path).is_err());
        assert!(load_resolved(&path).is_err());
        Ok(())
    }

    #[test]
    fn retired_configuration_parent_blocks_an_in_flight_revoke() -> Result<()> {
        let root = tempfile::tempdir()?;
        let parent = root.path().join("config");
        let retired = root.path().join("retired");
        fs::create_dir(&parent)?;
        let (cfg, dir) = issue_test_account(&parent)?;
        let selected = list(&cfg, &dir)?.remove(0);
        let pinned_parent = File::open(&parent)?;
        let base = pinned(&pinned_parent);
        let target = base.join(dir.file_name().unwrap());
        fs::rename(&parent, &retired)?;
        fs::create_dir(&parent)?;
        issue_test_account(&parent)?;
        assert!(remove(&target, "reader", Some(&selected), || {
            ensure!(fs::read_link(&base)? == parent, "retired");
            Ok(())
        })
        .is_err());
        assert_eq!(list(&cfg, &target)?.len(), 1);
        assert_eq!(list(&cfg, &dir)?.len(), 1);
        Ok(())
    }

    #[test]
    fn lock_timeout_rolls_back_new_keys_and_leaves_grants_usable() -> Result<()> {
        let root = tempfile::tempdir()?;
        let (cfg, dir) = issue_test_account(root.path())?;
        let reader = list(&cfg, &dir)?.remove(0);
        let key = root.path().join("replacement");
        let locked = lock_directory(&dir)?;
        let rights = ["b".into(), "".into(), "".into()];
        std::thread::scope(|scope| {
            let refresh = scope.spawn(|| list(&cfg, &dir));
            assert!(update_checked(&cfg, &dir, &reader, &key, &rights)
                .unwrap_err()
                .to_string()
                .contains("busy"));
            assert!(refresh.join().unwrap().is_err());
        });
        drop(locked);
        assert!(!key.exists());
        assert!(current(&dir, &reader)?.is_some());
        assert_eq!(dir.read_dir()?.count(), 2);
        assert!(dir.join("reader.toml").is_file());
        assert_eq!(dir.join(RECOVERY).read_dir()?.count(), 0);
        Ok(())
    }

    #[test]
    fn retired_directory_is_rejected_after_reader_lock_or_key_check() -> Result<()> {
        let root = tempfile::tempdir()?;
        let (cfg, dir) = issue_test_account(root.path())?;
        let folder = open_directory(&dir)?.unwrap();
        let key = root.path().join("pending");
        let retired = root.path().join("retired");
        let result = install_key(
            &folder,
            &key,
            "test",
            || true,
            |check| {
                let locked = lock_current(&dir, &folder)?;
                fs::rename(&dir, &retired)?;
                prepare_sidecar(&dir)?;
                check()?;
                verify_directory(&dir, &locked)?;
                Ok(Change::Durable)
            },
        );
        assert!(result.is_err() && !key.exists());
        assert!(acquire(&dir, folder, true).is_err());
        assert!(list(&cfg, &dir)?.is_empty());
        assert_eq!(list(&cfg, &retired)?.len(), 1);
        Ok(())
    }

    #[test]
    fn updating_permissions_rotates_the_key_and_rejects_stale_selections() -> Result<()> {
        let root = tempfile::tempdir()?;
        let (cfg, dir) = issue_test_account(root.path())?;
        let original = list(&cfg, &dir)?.remove(0);
        let proof = current(&dir, &original)?.unwrap();
        let old = root.path().join("key");
        let key = fs::read(&old)?;
        let rights = ["b".into(), "".into(), "b".into()];
        assert!(update_checked(&cfg, &dir, &original, &old, &rights).is_err());
        assert!(current(&dir, &original)?.as_ref() == Some(&proof));
        let output = root.path().join("replacement");
        update_checked(&cfg, &dir, &original, &output, &rights)?;
        let edited = list(&cfg, &dir)?.remove(0);
        assert!(
            edited.valid
                && edited.live == ["b"]
                && edited.events.is_empty()
                && edited.zones == ["b"]
        );
        assert!(current(&dir, &original)?.is_none());
        let new = KeyDigest::hash(fs::read_to_string(&output)?.trim());
        assert!(proof != new && current(&dir, &edited)?.as_ref() == Some(&new));
        assert_eq!(output.metadata()?.mode() & 0o777, 0o600);
        let extra = root.path().join("extra");
        assert!(update_checked(&cfg, &dir, &original, &extra, &rights).is_err());
        assert!(!extra.exists());
        assert!(revoke_checked(&dir, &original).is_err());
        assert_eq!(fs::read(old)?, key);
        assert_eq!(dir.read_dir()?.count(), 2);
        assert!(dir.join("reader.toml").is_file());
        assert_eq!(dir.join(RECOVERY).read_dir()?.count(), 0);
        Ok(())
    }

    #[test]
    fn invalid_edits_do_not_rebind_changed_streams_or_revive_a_removed_account() -> Result<()> {
        let root = tempfile::tempdir()?;
        let (mut cfg, dir) = issue_test_account(root.path())?;
        let current_user = list(&cfg, &dir)?.remove(0);
        let output = root.path().join("new");
        for rights in [
            ["", "", ""],
            ["unknown", "", ""],
            ["a", "b", "b"],
            ["a,a", "", ""],
        ] {
            assert!(update_checked(
                &cfg,
                &dir,
                &current_user,
                &output,
                &rights.map(String::from)
            )
            .is_err());
        }
        cfg.camera[0].url.push_str("-edited");
        let edited = ["b".into(), "".into(), "".into()];
        assert!(update_checked(&cfg, &dir, &current_user, &output, &edited).is_err());
        let stale = list(&cfg, &dir)?.remove(0);
        assert!(!stale.valid);
        assert!(update_checked(&cfg, &dir, &stale, &output, &edited).is_err());
        assert!(current(&dir, &current_user)?.is_some());
        revoke_checked(&dir, &current_user)?;
        assert!(update_checked(&cfg, &dir, &current_user, &output, &edited).is_err());
        assert!(list(&cfg, &dir)?.is_empty());
        assert!(!output.exists());
        Ok(())
    }

    #[test]
    fn account_removed_during_a_permission_update_cannot_be_resurrected() -> Result<()> {
        use std::time::{Duration, Instant};
        let root = tempfile::tempdir()?;
        let (cfg, dir) = issue_test_account(root.path())?;
        let original = list(&cfg, &dir)?.remove(0);
        let output = root.path().join("new.key");
        let rights = ["b".into(), "".into(), "".into()];
        let locked = lock_directory(&dir)?;
        std::thread::scope(|scope| -> Result<()> {
            let worker = scope.spawn(|| update_checked(&cfg, &dir, &original, &output, &rights));
            let deadline = Instant::now() + Duration::from_secs(3);
            while !output.exists() && Instant::now() < deadline && !worker.is_finished() {
                std::thread::sleep(Duration::from_millis(5));
            }
            let staged = output.exists();
            let removed = fs::remove_file(dir.join("reader.toml"));
            drop(locked);
            let update = worker.join().unwrap();
            removed?;
            assert!(staged && update.is_err());
            assert!(!output.exists() && list(&cfg, &dir)?.is_empty());
            Ok(())
        })
    }

    #[test]
    fn key_output_precedes_the_publication_lock() -> Result<()> {
        use std::time::{Duration, Instant};
        let root = tempfile::tempdir()?;
        let (cfg, dir) = issue_test_account(root.path())?;
        let output = root.path().join("new.key");
        let rights = ["a".into(), "".into(), "".into()];
        let locked = lock_directory(&dir)?;
        std::thread::scope(|scope| -> Result<()> {
            let worker = scope.spawn(|| issue(&cfg, &dir, "next", &output, &rights));
            let deadline = Instant::now() + Duration::from_secs(3);
            while !output.exists() && Instant::now() < deadline && !worker.is_finished() {
                std::thread::sleep(Duration::from_millis(5));
            }
            let ready = output.exists() && !dir.join("next.toml").exists();
            drop(locked);
            assert_eq!(worker.join().unwrap()?, Change::Durable);
            assert!(ready);
            Ok(())
        })
    }

    #[test]
    fn final_account_sync_is_unlocked_and_reports_cleanup_separately() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let path = temp.path().join("access");
        let pin = prepare_sidecar(&path)?;
        for clean in [false, true] {
            for durable in [false, true] {
                let lock = lock_current(&path, &pin)?;
                let sync_pin = lock.try_clone()?;
                let change = finish_change(lock, clean, || {
                    let other = File::open(&path)?;
                    other
                        .try_lock()
                        .expect("revocation must be able to proceed during sync");
                    if durable {
                        sync_pin.sync_all()
                    } else {
                        Err(std::io::Error::other("sync"))
                    }
                });
                assert_eq!(change.sync_failed(), !durable);
                assert_eq!(change.cleanup_pending(), !clean);
            }
        }
        Ok(())
    }

    #[test]
    fn publication_unlock_is_not_delayed_by_a_duplicate_directory_descriptor() -> Result<()> {
        let root = tempfile::tempdir()?;
        let (_, dir) = issue_test_account(root.path())?;
        for shared in [false, true] {
            let locked = acquire(&dir, open_directory(&dir)?.unwrap(), shared)?;
            // Model a concurrent child between fork and close-on-exec. The
            // duplicate shares the same open file description as the parent.
            let inherited = locked.try_clone()?;
            let other = open_directory(&dir)?.unwrap();
            assert!(matches!(other.try_lock(), Err(TryLockError::WouldBlock)));
            drop(locked);
            other.try_lock()?;
            drop(inherited);
            other.unlock()?;
        }
        Ok(())
    }

    #[test]
    fn stalled_key_probe_releases_the_profile_lock_without_late_publication() -> Result<()> {
        static CHECKS: KeyChecks = KeyChecks {
            slots: Semaphore::const_new(1),
            timeout: Duration::from_millis(150),
        };
        let root = tempfile::tempdir()?;
        let (cfg, dir) = issue_test_account(root.path())?;
        let profiles = open_directory(&dir)?.unwrap();
        let output = root.path().join("unconfirmed.key");
        let target = dir.join("next.toml");
        let profile = stage_profile(&profiles, "never publish")?;
        let (entered, started) = mpsc::channel();
        let (release, blocked) = mpsc::channel();
        let (complete, result) = mpsc::channel();
        std::thread::scope(|scope| -> Result<()> {
            scope.spawn(|| {
                let attempt = install_key_with(
                    &profiles,
                    &output,
                    "unused",
                    |check| {
                        let _lock = lock_current(&dir, &profiles)?;
                        check()?;
                        profile.install(&target)?;
                        Ok(Change::Durable)
                    },
                    &CHECKS,
                    move |path| {
                        entered.send(()).unwrap();
                        blocked.recv_timeout(Duration::from_secs(5)).unwrap();
                        path.symlink_metadata()
                    },
                );
                let _ = complete.send(attempt);
            });
            started.recv_timeout(Duration::from_secs(2))?;
            let failure = result.recv_timeout(Duration::from_secs(2))?.unwrap_err();
            assert!(failure.is::<UnconfirmedKey>() && failure.to_string().contains("unused key"));
            // The probe is deliberately still blocked. Another file handle
            // can already acquire the same lock used by revocation.
            let unlocked = open_directory(&dir)?.unwrap();
            unlocked.try_lock()?;
            drop(unlocked);
            assert_eq!(CHECKS.slots.available_permits(), 0);
            let another = root.path().join("busy.key");
            assert!(install_key_with(
                &profiles,
                &another,
                "busy",
                |_| panic!("must reject before publication"),
                &CHECKS,
                Path::symlink_metadata,
            )
            .is_err());
            assert!(!another.exists() && !target.exists());
            assert_eq!(fs::read_to_string(&output)?, "unused\n");
            release.send(())?;
            Ok(())
        })?;
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        while CHECKS.slots.available_permits() == 0 {
            assert!(std::time::Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(fs::read_to_string(&output)?, "unused\n");
        assert!(!target.exists());
        assert_eq!(list(&cfg, &dir)?.len(), 1);
        Ok(())
    }

    #[test]
    fn locked_directory_and_final_key_metadata_must_still_match() -> Result<()> {
        let root = tempfile::tempdir()?;
        let (_, dir) = issue_test_account(root.path())?;
        let pinned = lock_directory(&dir)?;
        fs::rename(&dir, root.path().join("retired"))?;
        fs::create_dir(&dir)?;
        fs::set_permissions(&dir, std::os::unix::fs::PermissionsExt::from_mode(0o700))?;
        assert!(verify_directory(&dir, &pinned).is_err());
        static CHECKS: KeyChecks = KeyChecks {
            slots: Semaphore::const_new(1),
            timeout: Duration::from_secs(2),
        };
        let key = root.path().join("truncated.key");
        let result = install_key_with(
            &pinned,
            &key,
            "unpublished",
            |check| {
                check()?;
                Ok(Change::Durable)
            },
            &CHECKS,
            |p| {
                fs::write(p, b"")?;
                p.symlink_metadata()
            },
        );
        assert!(result.is_err_and(|e| e.is::<UnconfirmedKey>()));
        assert_eq!(key.metadata()?.len(), 0);
        Ok(())
    }

    #[test]
    fn publication_rechecks_key_and_parent_after_waiting_for_lock() -> Result<()> {
        use std::time::{Duration, Instant};
        for move_folder in [false, true] {
            let root = tempfile::tempdir()?;
            let (cfg, dir) = issue_test_account(root.path())?;
            let folder = root.path().join("out");
            fs::create_dir(&folder)?;
            let output = folder.join("new.key");
            let rights = ["a".into(), "".into(), "".into()];
            std::thread::scope(|scope| -> Result<()> {
                let locked = lock_directory(&dir)?;
                let worker = scope.spawn(|| issue(&cfg, &dir, "next", &output, &rights));
                let deadline = Instant::now() + Duration::from_secs(3);
                while !output.exists() && Instant::now() < deadline && !worker.is_finished() {
                    std::thread::sleep(Duration::from_millis(5));
                }
                assert!(output.is_file());
                if move_folder {
                    fs::rename(&folder, root.path().join("moved"))?;
                    fs::create_dir(&folder)?;
                } else {
                    fs::remove_file(&output)?;
                }
                fs::write(&output, "replacement")?;
                drop(locked);
                assert!(worker.join().unwrap().is_err());
                assert!(!dir.join("next.toml").exists());
                assert_eq!(fs::read(&output)?, b"replacement");
                Ok(())
            })?;
        }
        Ok(())
    }

    #[test]
    fn revocation_rejects_aliases_but_allows_a_removed_config() -> Result<()> {
        let root = tempfile::tempdir()?;
        let (cfg, dir) = issue_test_account(root.path())?;
        let original = root.path().join("test.toml");
        let moved = root.path().join("other.toml");
        fs::rename(&original, &moved)?;
        symlink(&moved, &original)?;
        assert!(load_resolved(&original).is_err());
        assert_eq!(resolved_directory(&original), dir);
        assert_ne!(directory(&original), dir);
        assert!(revoke_config(&original, "reader").is_err());
        fs::remove_file(&original)?;
        let alias = root.path().join("alias");
        symlink(root.path(), &alias)?;
        assert!(revoke_config(&alias.join("test.toml"), "reader").is_err());
        assert!(revoke_config(&dir.join("../test.toml"), "reader").is_err());
        assert_eq!(list(&cfg, &dir)?.len(), 1);
        revoke_config(&original, "reader")?;
        assert!(list(&cfg, &dir)?.is_empty());
        Ok(())
    }

    #[test]
    fn failed_publication_allows_retry_without_removing_a_replacement() -> Result<()> {
        let root = tempfile::tempdir()?;
        let (cfg, dir) = issue_test_account(root.path())?;
        let output = root.path().join("new.key");
        let rights = ["a".into(), "".into(), "".into()];
        assert!(issue(&cfg, &dir, "reader", &output, &rights).is_err());
        assert!(!output.exists());
        issue(&cfg, &dir, "new", &output, &rights)?;
        let other = root.path().join("other.key");
        let profiles = open_directory(&dir)?.unwrap();
        let result = install_key(
            &profiles,
            &other,
            "temporary",
            || true,
            |_| {
                fs::rename(&other, root.path().join("moved"))?;
                fs::write(&other, b"preserve")?;
                anyhow::bail!("Simulated publication failure")
            },
        );
        assert!(result.is_err());
        assert_eq!(fs::read(&other)?, b"preserve");
        Ok(())
    }

    #[test]
    fn visible_change_keeps_the_key_even_if_directory_sync_fails() -> Result<()> {
        let root = tempfile::tempdir()?;
        let (_, dir) = issue_test_account(root.path())?;
        let output = root.path().join("keep.key");
        let profiles = open_directory(&dir)?.unwrap();
        let result = install_key(
            &profiles,
            &output,
            "temporary",
            || true,
            |_| {
                Ok(outcome(Err(std::io::Error::other(
                    "Simulated sync failure",
                ))))
            },
        )?;
        assert_eq!(result, Change::VisibleNotSynced);
        assert_eq!(fs::read_to_string(output)?, "temporary\n");
        Ok(())
    }

    #[test]
    fn concurrent_issuance_cannot_exceed_the_startup_limit_or_leave_an_extra_key() -> Result<()> {
        let root = tempfile::tempdir()?;
        let (cfg, dir) = issue_test_account(root.path())?;
        let rights = ["a".into(), "".into(), "".into()];
        let key = |i| root.path().join(format!("{i}.key"));
        let grant = |i| issue(&cfg, &dir, &format!("user-{i}"), &key(i), &rights);
        for i in 1..MAX_USERS - 1 {
            grant(i)?;
        }
        let barrier = std::sync::Barrier::new(2);
        let race = |i| {
            barrier.wait();
            grant(i).is_ok()
        };
        let (a, b) = std::thread::scope(|scope| {
            let a = scope.spawn(|| race(MAX_USERS - 1));
            let b = scope.spawn(|| race(MAX_USERS));
            (a.join().unwrap(), b.join().unwrap())
        });
        assert_ne!(a, b);
        assert_eq!(key(MAX_USERS - 1).exists(), a);
        assert_eq!(key(MAX_USERS).exists(), b);
        assert_eq!(list(&cfg, &dir)?.len(), MAX_USERS);
        Ok(())
    }

    #[test]
    fn listing_reports_stale_and_legacy_grants_for_removal() -> Result<()> {
        let root = tempfile::tempdir()?;
        let (mut cfg, dir) = issue_test_account(root.path())?;
        issue(
            &cfg,
            &dir,
            "another",
            &root.path().join("another.key"),
            &["".into(), "a".into(), "".into()],
        )?;
        let entries = list(&cfg, &dir)?;
        assert_eq!(entries[0].username, "another");
        assert_eq!(entries[1].username, "reader");
        assert_eq!(entries[1].live, ["a"]);
        assert_eq!(entries[1].events, ["b"]);
        assert_eq!(entries[1].zones, ["a"]);
        assert!(entries.iter().all(|u| u.valid));
        cfg.camera[1].url.push_str("-changed");
        assert!(!list(&cfg, &dir)?[1].valid);
        cfg.camera.pop();
        let entries = list(&cfg, &dir)?;
        assert!(entries[0].valid && !entries[1].valid);
        revoke_checked(&dir, &entries[1])?;
        let file = dir.join("another.toml");
        let (mut profile, _) = read(&file)?;
        profile.binding_sha256 = None;
        fs::write(&file, toml::to_string(&profile)?)?;
        let old = list(&cfg, &dir)?.remove(0);
        assert!(!old.valid);
        revoke_checked(&dir, &old)?;
        assert!(list(&cfg, &dir)?.is_empty());
        Ok(())
    }

    #[test]
    fn checked_revoke_does_not_remove_a_replacement_or_edited_profile() -> Result<()> {
        let root = tempfile::tempdir()?;
        let (cfg, dir) = issue_test_account(root.path())?;
        let old = list(&cfg, &dir)?.remove(0);
        let file = dir.join("reader.toml");
        revoke_checked(&dir, &old)?;
        issue(
            &cfg,
            &dir,
            "reader",
            &root.path().join("new.key"),
            &["a".into(), "b".into(), "a".into()],
        )?;
        assert!(current(&dir, &old)?.is_none());
        assert!(revoke_checked(&dir, &old).is_err());
        let replacement = list(&cfg, &dir)?.remove(0);
        let other = dir.join("copy");
        fs::copy(&file, &other)?;
        fs::rename(other, &file)?;
        assert!(current(&dir, &replacement)?.is_none());
        assert!(revoke_checked(&dir, &replacement).is_err());
        let original = list(&cfg, &dir)?.remove(0);
        fs::write(&file, format!("{}\n", fs::read_to_string(&file)?))?;
        assert!(revoke_checked(&dir, &original).is_err());
        assert!(file.is_file());
        revoke_checked(&dir, &list(&cfg, &dir)?.remove(0))?;
        Ok(())
    }

    #[test]
    fn revoke_checks_only_the_selected_revision_when_listing_is_broken() -> Result<()> {
        let root = tempfile::tempdir()?;
        let (cfg, dir) = issue_test_account(root.path())?;
        let account = list(&cfg, &dir)?.remove(0);
        let other = dir.join("other.toml");
        fs::write(&other, "")?;
        assert!(list(&cfg, &dir).is_err());
        revoke_checked(&dir, &account)?;
        assert!(!dir.join("reader.toml").exists() && other.exists());
        Ok(())
    }

    #[test]
    fn unsafe_or_ambiguous_profiles_fail_closed() -> Result<()> {
        let root = tempfile::tempdir()?;
        let (cfg, dir) = issue_test_account(root.path())?;
        let account = list(&cfg, &dir)?.remove(0);
        let path = dir.join("reader.toml");
        let alias = root.path().join("alias");
        symlink(&dir, &alias)?;
        assert!(list(&cfg, &alias).is_err());
        assert!(revoke_checked(&alias, &account).is_err());
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o750))?;
        assert!(list(&cfg, &dir).is_err());
        assert!(current(&dir, &account)?.is_none());
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o700))?;
        let other = dir.join("other.toml");
        fs::copy(&path, &other)?;
        assert!(list(&cfg, &dir).is_err());
        assert!(revoke(&dir, "other").is_err());
        assert!(current(&dir, &account)?.is_some());
        fs::remove_file(&other)?;
        fs::hard_link(&path, &other)?;
        assert!(list(&cfg, &dir).is_err());
        assert!(revoke_checked(&dir, &account).is_err());
        fs::remove_file(&other)?;
        fs::rename(&path, root.path().join("real"))?;
        symlink(root.path().join("real"), &path)?;
        assert!(list(&cfg, &dir).is_err());
        assert!(revoke(&dir, "reader").is_err());
        fs::remove_file(&path)?;
        fs::rename(root.path().join("real"), &path)?;
        fs::set_permissions(&path, fs::Permissions::from_mode(0o640))?;
        assert!(list(&cfg, &dir).is_err());
        assert!(revoke(&dir, "reader").is_err());
        assert!(path.is_file());
        Ok(())
    }

    #[test]
    fn malformed_profiles_are_not_legacy_grants_and_errors_hide_contents() -> Result<()> {
        let root = tempfile::tempdir()?;
        let (cfg, dir) = issue_test_account(root.path())?;
        let file = dir.join("reader.toml");
        let (mut profile, _) = read(&file)?;
        profile.live.push("a".into());
        fs::write(&file, toml::to_string(&profile)?)?;
        assert!(list(&cfg, &dir).is_err());
        assert!(revoke(&dir, "reader").is_err());
        profile.live.pop();
        profile.binding_sha256 = Some("private".into());
        fs::write(&file, toml::to_string(&profile)?)?;
        assert!(list(&cfg, &dir).is_err());
        fs::write(&file, "private contents")?;
        let error = list(&cfg, &dir).err().context("corrupt profile listed")?;
        assert!(!format!("{error:#}").contains("private contents"));
        assert!(revoke(&dir, "reader").is_err());
        let key = root.path().join("unexpected.key");
        assert!(issue(&cfg, &dir, "new", &key, &["a".into(), "".into(), "".into()]).is_err());
        assert!(!key.exists());
        Ok(())
    }
}
