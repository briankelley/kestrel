//! Local web accounts are separate from camera credentials. Management
//! callers receive only the grants and a revision, never the stored key proof.
use crate::model::Config;
use anyhow::{ensure, Context, Result};
use nix::{fcntl::OFlag, unistd::Uid};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::HashSet,
    fs::{self, File},
    io::{ErrorKind, Read, Write},
    os::{
        fd::AsRawFd,
        unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt},
    },
    path::{Path, PathBuf},
};
use subtle::{Choice, ConstantTimeEq};

const MAX_USERS: usize = 64;
const MAX_BYTES: usize = 64 * 1024;

/// Publication or removal already happened in either case. In particular,
/// a directory sync failure is not grounds to retry or delete a new key.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Change {
    Durable,
    VisibleNotSynced,
}

fn outcome(sync: std::io::Result<()>) -> Change {
    match sync {
        Ok(()) => Change::Durable,
        Err(_) => Change::VisibleNotSynced,
    }
}

#[derive(Clone)]
pub struct Account {
    pub username: String,
    pub live: Vec<String>,
    pub events: Vec<String>,
    pub zones: Vec<String>,
    /// False for legacy grants or grants which no longer match the streams.
    pub valid: bool,
    revision: [u8; 32],
}

/// Opaque comparison value for the web companion. Neither this value nor
/// its underlying digest belongs in a desktop account or a log message.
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
                ids.iter().all(|id| valid_id(id) && seen.insert(id)),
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
    let mut dir = config
        .canonicalize()
        .unwrap_or_else(|_| config.to_owned())
        .into_os_string();
    dir.push(".web-access");
    dir.into()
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

fn lock_directory(dir: &Path) -> Result<File> {
    let file = open_directory(dir)?.context("Missing web access directory")?;
    file.lock()?;
    Ok(file)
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

pub fn issue(
    cfg: &Config,
    dir: &Path,
    name: &str,
    output: &Path,
    rights: &[String; 3],
) -> Result<Change> {
    ensure!(
        valid_name(name),
        "Use a short alphanumeric account name with optional dashes or underscores"
    );
    let key = token()?;
    let mut user = Profile {
        username: name.into(),
        key_sha256: KeyDigest::hash(&key).0,
        live: grants(cfg, &rights[0])?,
        events: grants(cfg, &rights[1])?,
        zones: grants(cfg, &rights[2])?,
        binding_sha256: None,
    };
    user.validate()?;
    user.binding_sha256 = Some(user.binding(cfg)?);
    let body = toml::to_string(&user)?;
    ensure!(body.len() <= MAX_BYTES, "Access profile too large");
    fs::DirBuilder::new()
        .mode(0o700)
        .recursive(true)
        .create(dir)?;
    let profiles = open_directory(dir)?.context("Missing web access directory")?;
    let target = pinned(&profiles).join(format!("{name}.toml"));
    let mut profile = tempfile::NamedTempFile::new_in(pinned(&profiles))?;
    profile.write_all(body.as_bytes())?;
    profile.as_file().sync_all()?;

    // Neither key output nor staging holds up account listing or revocation.
    // Only the final capacity check and publication must be serialized.
    install_key(&profiles, output, &key, || {
        let locked = lock_directory(dir)?;
        let original = profiles.metadata()?;
        let current = locked.metadata()?;
        ensure!(
            (current.dev(), current.ino()) == (original.dev(), original.ino()),
            "Web access directory changed during creation"
        );
        let accounts = read_profiles(&locked)?;
        ensure!(
            !accounts.iter().any(|(u, _)| u.username == name),
            "Account already exists. Choose a new name or revoke the old one"
        );
        ensure!(accounts.len() < MAX_USERS, "Too many web accounts");
        profile.persist_noclobber(&target)?;
        drop(locked);
        Ok(outcome(profiles.sync_all()))
    })
}

fn install_key(
    profiles: &File,
    output: &Path,
    key: &str,
    publish: impl FnOnce() -> Result<Change>,
) -> Result<Change> {
    let parent = output
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let key_dir = File::options()
        .read(true)
        .custom_flags(OFlag::O_DIRECTORY.bits())
        .open(parent)?;
    if output.extension().is_some_and(|e| e == "toml") {
        let a = profiles.metadata()?;
        let b = key_dir.metadata()?;
        ensure!(
            a.dev() != b.dev() || a.ino() != b.ino(),
            "Choose a key file outside the access profiles"
        );
    }
    let filename = output
        .file_name()
        .context("Choose a new file for the key")?;
    let path = pinned(&key_dir).join(filename);
    let mut staged = tempfile::NamedTempFile::new_in(pinned(&key_dir))?;
    writeln!(staged, "{key}")?;
    staged.as_file().sync_all()?;
    let original = staged.as_file().metadata()?;
    let _dest = staged
        .persist_noclobber(&path)
        .map_err(|e| e.error)
        .context("Choose a new file for the key")?;
    // Keep the file and directory pinned. Never remove a replacement, link
    // or edited destination when rolling back a failed profile publication.
    let unchanged = || -> Result<()> {
        let current = path.symlink_metadata()?;
        ensure!(
            current.is_file()
                && current.nlink() == 1
                && private(&current)
                && current.dev() == original.dev()
                && current.ino() == original.ino()
                && current.len() == original.len()
                && current.modified()? == original.modified()?,
            "Key destination changed during creation"
        );
        Ok(())
    };
    let install = || -> Result<Change> {
        key_dir.sync_all()?;
        unchanged()?;
        publish()
    };
    install().map_err(|error| {
        if unchanged().is_err() || fs::remove_file(&path).is_err() || key_dir.sync_all().is_err() {
            return error
                .context("Could not confirm key cleanup. Check the destination before retrying");
        }
        error
    })
}

fn read(path: &Path) -> Result<(Profile, [u8; 32])> {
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
    // Bind the management selection to the exact file, including replacements
    // containing the same bytes. A plain username is not a safe revoke handle.
    let mut revision = Sha256::new();
    revision.update(info.dev().to_be_bytes());
    revision.update(info.ino().to_be_bytes());
    revision.update(info.ctime().to_be_bytes());
    revision.update(info.ctime_nsec().to_be_bytes());
    revision.update(text.as_bytes());
    Ok((user, revision.finalize().into()))
}

fn read_profiles(profiles: &File) -> Result<Vec<(Profile, [u8; 32])>> {
    let mut entries = Vec::new();
    for entry in pinned(profiles).read_dir()? {
        let path = entry?.path();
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
    let Some(profiles) = open_directory(dir)? else {
        return Ok(Vec::new());
    };
    profiles.lock_shared()?;
    let mut accounts = Vec::new();
    for (profile, revision) in read_profiles(&profiles)? {
        let valid = profile.binding_sha256.as_ref().is_some_and(|binding| {
            profile
                .binding(cfg)
                .is_ok_and(|current| &current == binding)
        });
        accounts.push(Account {
            username: profile.username,
            live: profile.live,
            events: profile.events,
            zones: profile.zones,
            valid,
            revision,
        });
    }
    accounts.sort_unstable_by(|a, b| a.username.cmp(&b.username));
    Ok(accounts)
}

/// Recheck the exact startup profile on every web request. A deleted,
/// modified or replaced account cannot inherit an existing session.
pub fn current(dir: &Path, expected: &Account) -> Option<KeyDigest> {
    if !expected.valid || !valid_name(&expected.username) {
        return None;
    }
    let profiles = open_directory(dir).ok()??;
    let path = pinned(&profiles).join(format!("{}.toml", expected.username));
    let (user, revision) = read(&path).ok()?;
    (revision == expected.revision).then_some(KeyDigest(user.key_sha256))
}

fn remove(dir: &Path, name: &str, expected: Option<&Account>) -> Result<Change> {
    ensure!(valid_name(name), "Invalid account name");
    let profiles = lock_directory(dir)?;
    if expected.is_some() {
        // The desktop started from a verified listing. Refuse an ambiguous
        // directory if a duplicate or malformed profile appeared since then.
        read_profiles(&profiles)?;
    }
    let path = pinned(&profiles).join(format!("{name}.toml"));
    let (_, revision) = read(&path)?;
    if let Some(expected) = expected {
        ensure!(
            revision == expected.revision,
            "Web account changed. Refresh and select it again"
        );
    }
    fs::remove_file(path)?;
    Ok(outcome(profiles.sync_all()))
}

/// The CLI can revoke a named profile without a readable camera config.
pub fn revoke(dir: &Path, name: &str) -> Result<Change> {
    remove(dir, name, None)
}

/// Remove the selected account only if it is unchanged since listing.
pub fn revoke_checked(dir: &Path, expected: &Account) -> Result<Change> {
    remove(dir, &expected.username, Some(expected))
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
        let result = install_key(&profiles, &other, "temporary", || {
            fs::rename(&other, root.path().join("moved"))?;
            fs::write(&other, b"preserve")?;
            anyhow::bail!("Simulated publication failure")
        });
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
        let result = install_key(&profiles, &output, "temporary", || {
            Ok(outcome(Err(std::io::Error::other(
                "Simulated sync failure",
            ))))
        })?;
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
        assert!(current(&dir, &old).is_none());
        assert!(revoke_checked(&dir, &old).is_err());
        let replacement = list(&cfg, &dir)?.remove(0);
        let other = dir.join("copy");
        fs::copy(&file, &other)?;
        fs::rename(other, &file)?;
        assert!(current(&dir, &replacement).is_none());
        assert!(revoke_checked(&dir, &replacement).is_err());
        let original = list(&cfg, &dir)?.remove(0);
        fs::write(&file, format!("{}\n", fs::read_to_string(&file)?))?;
        assert!(revoke_checked(&dir, &original).is_err());
        assert!(file.is_file());
        revoke_checked(&dir, &list(&cfg, &dir)?.remove(0))?;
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
        assert!(current(&dir, &account).is_none());
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o700))?;
        let other = dir.join("other.toml");
        fs::copy(&path, &other)?;
        assert!(list(&cfg, &dir).is_err());
        assert!(revoke_checked(&dir, &account).is_err());
        assert!(revoke(&dir, "other").is_err());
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
