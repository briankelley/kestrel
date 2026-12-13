//! Local access profiles are independent of the camera login. Keys are random
//! 256-bit values. The server keeps only their digests in the access directory.
use anyhow::{bail, ensure, Context, Result};
use axum::http::{header, HeaderMap, StatusCode};
use kestrel_wall::model::Config;
use nix::{fcntl::OFlag, unistd::Uid};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::HashMap,
    fs::{self, File},
    io::{Read, Write},
    os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
    sync::Mutex,
    time::{Duration, Instant},
};
use subtle::ConstantTimeEq;

const TTL: Duration = Duration::from_secs(8 * 3600);
const MAX_USERS: usize = 64;
const MAX_BYTES: usize = 64 * 1024;
pub const DELETE_COOKIE: &str = "kestrel_session=; HttpOnly; SameSite=Strict; Path=/api; Max-Age=0";

#[derive(Serialize, Deserialize, Clone, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Profile {
    pub username: String,
    key_sha256: String,
    pub live: Vec<String>,
    pub events: Vec<String>,
    pub zones: Vec<String>,
    // Legacy profiles can still be revoked, but cannot pass startup validation.
    #[serde(default)]
    binding_sha256: String,
}

impl Profile {
    fn binding(&self, cfg: &Config) -> Result<String> {
        ensure!(
            !self.live.is_empty() || !self.events.is_empty(),
            "Choose at least one camera permission"
        );
        ensure!(
            self.zones.iter().all(|id| self.live.contains(id)),
            "Editing motion zones also requires live viewing"
        );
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

fn valid_name(s: &str) -> bool {
    (1..=48).contains(&s.len())
        && s.bytes()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'-'))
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
fn digest(key: &str) -> String {
    format!("{:x}", Sha256::digest(key.as_bytes()))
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

fn check_directory(dir: &Path) -> Result<()> {
    let info = dir
        .symlink_metadata()
        .context("Missing web access directory. Use --issue first")?;
    ensure!(
        info.is_dir() && private(&info),
        "Use a private web access directory owned by this account"
    );
    Ok(())
}

fn lock_directory(dir: &Path) -> Result<File> {
    let file = File::options()
        .read(true)
        .custom_flags((OFlag::O_NOFOLLOW | OFlag::O_DIRECTORY).bits())
        .open(dir)?;
    ensure!(
        private(&file.metadata()?),
        "Use a private web access directory owned by this account"
    );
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
) -> Result<()> {
    ensure!(
        valid_name(name),
        "Use a short alphanumeric account name with optional dashes or underscores"
    );
    let key = token()?;
    let mut user = Profile {
        username: name.into(),
        key_sha256: digest(&key),
        live: grants(cfg, &rights[0])?,
        events: grants(cfg, &rights[1])?,
        zones: grants(cfg, &rights[2])?,
        binding_sha256: String::new(),
    };
    user.binding_sha256 = user.binding(cfg)?;
    let body = toml::to_string(&user)?;
    ensure!(body.len() <= MAX_BYTES, "Access profile too large");
    fs::DirBuilder::new()
        .mode(0o700)
        .recursive(true)
        .create(dir)?;
    // Serialize the capacity check and publication across CLI processes.
    let profiles = lock_directory(dir)?;
    let target = dir.join(format!("{name}.toml"));
    ensure!(
        !target.try_exists()?,
        "Account already exists. Choose a new name or revoke the old one"
    );
    let mut count = 0;
    for entry in dir.read_dir()? {
        if entry?.path().extension().is_some_and(|e| e == "toml") {
            count += 1;
            ensure!(count < MAX_USERS, "Too many web accounts");
        }
    }
    // Create the secret first. A failed write here must not enable the account.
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
    let mut dest = File::options()
        .write(true)
        .mode(0o600)
        .create_new(true)
        .open(output)
        .context("Choose a new file for the key")?;
    writeln!(dest, "{key}")?;
    dest.sync_all()?;
    key_dir.sync_all()?;
    let mut profile = tempfile::NamedTempFile::new_in(dir)?;
    profile.write_all(body.as_bytes())?;
    profile.as_file().sync_all()?;
    profile.persist_noclobber(&target)?;
    profiles.sync_all()?;
    Ok(())
}

fn read(path: &Path) -> Result<Profile> {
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
    f.take(MAX_BYTES as u64 + 1).read_to_string(&mut text)?;
    ensure!(text.len() <= MAX_BYTES, "Web access file too large");
    let user: Profile =
        toml::from_str(&text).map_err(|_| anyhow::anyhow!("Invalid web access profile"))?;
    ensure!(
        valid_name(&user.username)
            && user.key_sha256.len() == 64
            && user.key_sha256.bytes().all(|c| c.is_ascii_hexdigit()),
        "Invalid account or key digest"
    );
    Ok(user)
}

pub fn revoke(dir: &Path, name: &str) -> Result<()> {
    ensure!(valid_name(name), "Invalid account name");
    let profiles = lock_directory(dir)?;
    let path = dir.join(format!("{name}.toml"));
    ensure!(read(&path)?.username == name, "Mismatched account");
    fs::remove_file(path)?;
    profiles.sync_all()?;
    Ok(())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Credentials {
    username: String,
    key: String,
}

struct Session {
    username: String,
    issued: Instant,
}

#[derive(Default)]
struct Active {
    sessions: HashMap<String, Session>,
    failures: Vec<Instant>,
}

pub struct Access {
    dir: PathBuf,
    users: HashMap<String, Profile>,
    active: Mutex<Active>,
}

fn session(headers: &HeaderMap) -> Option<&str> {
    let value = headers.get(header::COOKIE)?.to_str().ok()?;
    value
        .split(';')
        .find_map(|c| c.trim().strip_prefix("kestrel_session="))
}

impl Access {
    pub fn load(dir: PathBuf, cfg: &Config) -> Result<Self> {
        check_directory(&dir)?;
        let mut users = HashMap::new();
        for entry in dir.read_dir()? {
            let path = entry?.path();
            if !path.extension().is_some_and(|v| v == "toml") {
                continue;
            }
            let profile = read(&path)?;
            ensure!(
                path.file_stem() == Some(profile.username.as_ref()),
                "Invalid account filename"
            );
            ensure!(
                profile.binding_sha256 == profile.binding(cfg)?,
                "Web access profile or camera stream changed. Revoke and reissue web access"
            );
            users.insert(profile.username.clone(), profile);
            ensure!(users.len() <= MAX_USERS, "Too many web accounts");
        }
        if users.is_empty() {
            bail!("No web accounts. Use --issue first");
        }
        Ok(Self {
            dir,
            users,
            active: Mutex::default(),
        })
    }

    // A deleted or edited grant revokes active access. Fresh or changed grants
    // are picked up at startup, never silently expanded by a running worker.
    fn current(&self, name: &str) -> Option<&Profile> {
        let user = self.users.get(name)?;
        check_directory(&self.dir).ok()?;
        let disk = read(&self.dir.join(format!("{name}.toml"))).ok()?;
        (disk == *user).then_some(user)
    }

    pub fn login(&self, input: Credentials) -> Result<String, StatusCode> {
        let mut active = self
            .active
            .lock()
            .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
        active
            .failures
            .retain(|t| t.elapsed() < Duration::from_secs(60));
        if active.failures.len() >= 24 {
            return Err(StatusCode::TOO_MANY_REQUESTS);
        }
        let user = self.current(&input.username);
        let expected = user.map_or(
            "0000000000000000000000000000000000000000000000000000000000000000",
            |u| &u.key_sha256,
        );
        let matches = bool::from(expected.as_bytes().ct_eq(digest(&input.key).as_bytes()));
        if !matches || input.key.len() != 64 || user.is_none() {
            active.failures.push(Instant::now());
            return Err(StatusCode::UNAUTHORIZED);
        }
        active.sessions.retain(|_, s| s.issued.elapsed() < TTL);
        if active.sessions.len() >= 128 {
            return Err(StatusCode::TOO_MANY_REQUESTS);
        }
        let id = token().map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
        active.sessions.insert(
            id.clone(),
            Session {
                username: input.username,
                issued: Instant::now(),
            },
        );
        Ok(format!(
            "kestrel_session={id}; HttpOnly; SameSite=Strict; Path=/api; Max-Age={}",
            TTL.as_secs()
        ))
    }

    pub fn user(&self, headers: &HeaderMap) -> Option<&Profile> {
        let name = {
            let active = self.active.lock().ok()?;
            let record = active.sessions.get(session(headers)?)?;
            if record.issued.elapsed() >= TTL {
                return None;
            }
            record.username.clone()
        };
        self.current(&name)
    }

    pub fn logout(&self, headers: &HeaderMap) {
        if let (Some(id), Ok(mut active)) = (session(headers), self.active.lock()) {
            active.sessions.remove(id);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    fn issue_test_account(root: &Path) -> Result<(Config, PathBuf)> {
        let path = root.join("cameras.toml");
        fs::write(
            &path,
            r#"
username = "device-login"
password = "device-password"
camera = [
  { id = "a", name = "A", codec = "h264", url = "rtsps://127.0.0.1/a?query-private" },
  { id = "b", name = "B", codec = "h265", url = "rtsps://127.0.0.1/b" },
  { id = "c", name = "C", codec = "h264", url = "rtsps://127.0.0.1/a?query-private" },
]
"#,
        )?;
        let cfg = Config::load(&path)?;
        let dir = directory(&path);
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
        assert_eq!(Access::load(dir, &cfg)?.users.len(), MAX_USERS);
        Ok(())
    }

    #[test]
    fn a_key_cannot_be_mistaken_for_an_access_profile() -> Result<()> {
        let root = tempfile::tempdir()?;
        let (cfg, dir) = issue_test_account(root.path())?;
        let alias = root.path().join("alias");
        symlink(&dir, &alias)?;
        let output = alias.join("key.toml");
        assert!(issue(
            &cfg,
            &dir,
            "new",
            &output,
            &["a".into(), "".into(), "".into()]
        )
        .is_err());
        assert!(!output.exists());
        assert_eq!(Access::load(dir, &cfg)?.users.len(), 1);
        Ok(())
    }

    #[test]
    fn only_granted_ids_and_exact_stream_urls_matter() -> Result<()> {
        let root = tempfile::tempdir()?;
        let (cfg, dir) = issue_test_account(root.path())?;
        let profile = fs::read_to_string(dir.join("reader.toml"))?;
        let key = fs::read_to_string(root.path().join("key"))?;
        for secret in [
            "rtsps:",
            "query-private",
            "device-login",
            "device-password",
            key.trim(),
        ] {
            assert!(!profile.contains(secret));
        }
        let mut reordered = cfg.clone();
        reordered.camera[2].url.push_str("-changed");
        reordered.camera[1].name.push_str(" renamed");
        reordered.camera.reverse();
        Access::load(dir.clone(), &reordered)?;
        for i in [0, 1] {
            let mut replaced = cfg.clone();
            replaced.camera[i].url.push_str("?new-private");
            let err = Access::load(dir.clone(), &replaced)
                .err()
                .context("Accepted replacement stream")?;
            let message = format!("{err:#}");
            assert!(message.contains("Revoke and reissue"));
            assert!(!message.contains("rtsps:") && !message.contains("private"));
            replaced.camera.remove(i);
            assert!(Access::load(dir.clone(), &replaced).is_err());
        }
        Ok(())
    }

    #[test]
    fn edited_or_unbound_profiles_fail_during_session_and_on_restart() -> Result<()> {
        let root = tempfile::tempdir()?;
        let (cfg, dir) = issue_test_account(root.path())?;
        let access = Access::load(dir.clone(), &cfg)?;
        let cookie = access
            .login(Credentials {
                username: "reader".into(),
                key: fs::read_to_string(root.path().join("key"))?.trim().into(),
            })
            .unwrap();
        let mut headers = HeaderMap::new();
        headers.insert(header::COOKIE, cookie.split(';').next().unwrap().parse()?);
        assert!(access.user(&headers).is_some());
        let path = dir.join("reader.toml");
        let original = read(&path)?;
        let mut edited = original.clone();
        edited.events.push("a".into());
        // Same URL as a, different ID.
        let mut swapped = original.clone();
        swapped.live = vec!["c".into()];
        swapped.zones = vec!["c".into()];
        let mut invalid = original.clone();
        invalid.binding_sha256 = "0".repeat(64);
        for profile in [edited, swapped, invalid] {
            fs::write(&path, toml::to_string(&profile)?)?;
            assert!(access.user(&headers).is_none());
            assert!(Access::load(dir.clone(), &cfg).is_err());
        }
        let mut legacy = toml::Value::try_from(original)?;
        legacy.as_table_mut().unwrap().remove("binding_sha256");
        fs::write(&path, toml::to_string(&legacy)?)?;
        assert!(access.user(&headers).is_none());
        assert!(Access::load(dir.clone(), &cfg).is_err());
        revoke(&dir, "reader")?;
        assert!(!path.exists());
        Ok(())
    }

    #[test]
    fn revocation_through_config_alias_reaches_the_running_account() -> Result<()> {
        let root = tempfile::tempdir()?;
        let (cfg, dir) = issue_test_account(root.path())?;
        let alias = root.path().join("alias.toml");
        symlink("cameras.toml", &alias)?;
        assert_eq!(directory(&alias), dir);
        let access = Access::load(dir, &cfg)?;
        assert!(access.current("reader").is_some());
        revoke(&directory(&alias), "reader")?;
        assert!(access.current("reader").is_none());
        Ok(())
    }
}
