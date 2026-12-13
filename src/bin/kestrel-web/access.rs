//! HTTP authentication and expiring sessions for the local web companion.
use anyhow::{ensure, Context, Result};
use axum::http::{header, HeaderMap, StatusCode};
pub use kestrel_wall::accounts::{directory, issue, revoke, Account as Profile};
use kestrel_wall::{
    accounts::{self, KeyDigest},
    model::Config,
};
use serde::Deserialize;
use std::{
    collections::HashMap,
    path::PathBuf,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use subtle::ConstantTimeEq;

const TTL: Duration = Duration::from_secs(8 * 3600);
const SESSION_LIMIT: usize = 128;
const PER_ACCOUNT_LIMIT: usize = 8;
const FAILURE_LIMIT: usize = 24;
const FAILURE_WINDOW: Duration = Duration::from_secs(60);
pub const DELETE_COOKIE: &str = "kestrel_session=; HttpOnly; SameSite=Strict; Path=/api; Max-Age=0";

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

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Credentials {
    username: String,
    key: String,
}

struct Session {
    catalog: Arc<super::media::Catalog>,
    username: String,
    issued: Instant,
}

struct Grant {
    profile: Profile,
    proof: KeyDigest,
}

#[derive(Default)]
struct Active {
    sessions: HashMap<String, Session>,
    failures: Vec<Instant>,
    last_checked: String,
}

impl Active {
    fn failed_login(&mut self) -> StatusCode {
        // One bounded window even when every submitted name is different.
        let now = Instant::now();
        self.failures
            .retain(|t| now.duration_since(*t) < FAILURE_WINDOW);
        if self.failures.len() >= FAILURE_LIMIT {
            return StatusCode::TOO_MANY_REQUESTS;
        }
        self.failures.push(now);
        StatusCode::UNAUTHORIZED
    }

    fn admit(&mut self, id: String, username: String, accounts: usize) -> Option<String> {
        let issued = Instant::now();
        self.sessions
            .retain(|_, s| issued.duration_since(s.issued) < TTL);
        // A lost cookie must not lock out its owner for eight hours. Only
        // replace a session belonging to the account signing in.
        // Startup grants are fixed and capped at 64, so every account has
        // room for at least two clients without competing for the last slot.
        let limit = PER_ACCOUNT_LIMIT.min(SESSION_LIMIT / accounts);
        let own = self.sessions.iter().filter(|(_, s)| s.username == username);
        if own.clone().count() >= limit {
            if let Some((oldest, _)) = own.min_by_key(|(_, s)| s.issued) {
                self.sessions.remove(&oldest.clone());
            }
        }
        // Sweep one other active account per sign-in, cycling through names.
        // The caller checks its profile after releasing the session lock.
        let other = self
            .sessions
            .values()
            .map(|s| s.username.as_str())
            .filter(|name| *name != username)
            .min_by_key(|name| (*name <= self.last_checked.as_str(), *name))
            .map(str::to_owned);
        if let Some(name) = &other {
            self.last_checked.clone_from(name);
        }
        self.sessions.insert(
            id,
            Session {
                username,
                issued,
                catalog: Arc::default(),
            },
        );
        other
    }
}

pub struct Access {
    dir: PathBuf,
    users: HashMap<String, Grant>,
    dummy: KeyDigest,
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
        let entries = accounts::list(cfg, &dir)?;
        ensure!(!entries.is_empty(), "No web accounts. Use --issue first");
        ensure!(
            entries.iter().all(|entry| entry.valid),
            "Web access profile or camera stream changed. Revoke and reissue web access"
        );
        let mut users = HashMap::new();
        for profile in entries {
            let proof =
                accounts::current(&dir, &profile).context("Web access changed during startup")?;
            users.insert(profile.username.clone(), Grant { profile, proof });
        }
        Ok(Self {
            dir,
            users,
            dummy: KeyDigest::hash(""),
            active: Mutex::default(),
        })
    }

    pub(super) fn account_names(&self) -> impl ExactSizeIterator<Item = &String> {
        self.users.keys()
    }

    // Fresh grants take effect only at startup. Deletions, replacements and
    // edits take effect immediately, including for already signed-in clients.
    fn current(&self, name: &str) -> Option<&Profile> {
        let user = &self.users.get(name)?.profile;
        if accounts::current(&self.dir, user).is_none() {
            self.active
                .lock()
                .ok()?
                .sessions
                .retain(|_, s| s.username != name);
            return None;
        }
        Some(user)
    }

    pub fn login(&self, input: Credentials) -> Result<String, StatusCode> {
        // Check the startup proof in memory before any filesystem access.
        // Bad keys and unknown names take the same failure path. Only an
        // exact match can proceed to the mandatory live revocation check.
        let expected = self
            .users
            .get(&input.username)
            .map_or(&self.dummy, |u| &u.proof);
        let matches =
            input.key.len() == 64 && bool::from(expected.ct_eq(&KeyDigest::hash(&input.key)));
        if !matches || self.current(&input.username).is_none() {
            let mut active = self
                .active
                .lock()
                .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
            return Err(active.failed_login());
        }
        let id = token().map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
        let other = self
            .active
            .lock()
            .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?
            .admit(id.clone(), input.username, self.users.len());
        if let Some(name) = other {
            self.current(&name);
        }
        Ok(format!(
            "kestrel_session={id}; HttpOnly; SameSite=Strict; Path=/api; Max-Age={}",
            TTL.as_secs()
        ))
    }

    pub fn user(&self, headers: &HeaderMap) -> Option<(&Profile, Arc<super::media::Catalog>)> {
        let id = session(headers)?;
        let (name, catalog) = {
            let mut active = self.active.lock().ok()?;
            let record = active.sessions.get(id)?;
            if record.issued.elapsed() >= TTL {
                active.sessions.remove(id);
                return None;
            }
            (record.username.clone(), record.catalog.clone())
        };
        Some((self.current(&name)?, catalog))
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
    use std::{fs, os::unix::fs::symlink, path::Path};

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

    fn two_accounts(root: &Path) -> Result<(Access, String, String)> {
        let (cfg, dir) = issue_test_account(root)?;
        let other = root.join("operator.key");
        issue(
            &cfg,
            &dir,
            "operator",
            &other,
            &["b".into(), "".into(), "".into()],
        )?;
        Ok((
            Access::load(dir, &cfg)?,
            fs::read_to_string(root.join("key"))?.trim().into(),
            fs::read_to_string(other)?.trim().into(),
        ))
    }

    fn credentials(username: &str, key: &str) -> Credentials {
        Credentials {
            username: username.into(),
            key: key.into(),
        }
    }

    fn sign_in(access: &Access, username: &str, key: &str) -> HeaderMap {
        let cookie = access.login(credentials(username, key)).unwrap();
        let mut headers = HeaderMap::new();
        headers.insert(
            header::COOKIE,
            cookie.split(';').next().unwrap().parse().unwrap(),
        );
        headers
    }

    #[test]
    fn invalid_names_share_a_bounded_limit_without_locking_out_valid_keys() -> Result<()> {
        let root = tempfile::tempdir()?;
        let (access, reader, operator) = two_accounts(root.path())?;
        let wrong = "!".repeat(64);
        let invalid = |name: &str| access.login(credentials(name, &wrong)).unwrap_err();
        assert_eq!(invalid("reader"), StatusCode::UNAUTHORIZED);
        for i in 1..FAILURE_LIMIT {
            assert_eq!(invalid(&format!("missing-{i}")), StatusCode::UNAUTHORIZED);
        }
        for name in ["unknown", "reader", "operator"] {
            assert_eq!(invalid(name), StatusCode::TOO_MANY_REQUESTS);
        }
        let cookie = sign_in(&access, "operator", &operator);
        assert_eq!(access.user(&cookie).unwrap().0.username, "operator");
        assert_eq!(invalid("missing"), StatusCode::TOO_MANY_REQUESTS);
        revoke(&access.dir, "reader")?;
        assert_eq!(
            access.login(credentials("reader", &reader)),
            Err(StatusCode::TOO_MANY_REQUESTS)
        );
        {
            let mut active = access.active.lock().unwrap();
            assert_eq!(active.failures.len(), FAILURE_LIMIT);
            active.failures[0] -= FAILURE_WINDOW;
        }
        assert_eq!(invalid("operator"), StatusCode::UNAUTHORIZED);
        assert_eq!(invalid("new"), StatusCode::TOO_MANY_REQUESTS);
        Ok(())
    }

    #[test]
    fn repeated_sign_ins_only_displace_the_owners_oldest_cookie() -> Result<()> {
        let root = tempfile::tempdir()?;
        let (access, reader, operator) = two_accounts(root.path())?;
        let existing = sign_in(&access, "operator", &operator);
        let first = sign_in(&access, "reader", &reader);
        std::thread::scope(|scope| {
            for _ in 0..4 {
                scope.spawn(|| {
                    for _ in 0..SESSION_LIMIT / 4 {
                        sign_in(&access, "reader", &reader);
                    }
                });
            }
        });
        let latest = sign_in(&access, "reader", &reader);
        assert!(access.user(&first).is_none());
        assert!(access.user(&latest).is_some());
        assert!(access.user(&existing).is_some());
        let extra = sign_in(&access, "operator", &operator);
        assert!(access.user(&extra).is_some());
        let active = access.active.lock().unwrap();
        assert_eq!(active.sessions.len(), PER_ACCOUNT_LIMIT + 2);
        Ok(())
    }

    #[test]
    fn every_account_has_capacity_at_the_global_limit() {
        let mut active = Active::default();
        for owner in 0..64 {
            for client in 0..3 {
                active.admit(format!("{owner}-{client}"), owner.to_string(), 64);
            }
        }
        assert_eq!(active.sessions.len(), SESSION_LIMIT);
        for i in 0..64 {
            let owner = i.to_string();
            let own = active.sessions.values().filter(|s| s.username == owner);
            assert_eq!(own.count(), 2);
        }
    }

    #[test]
    fn expiry_and_revocation_retire_idle_sessions() -> Result<()> {
        let root = tempfile::tempdir()?;
        let (access, reader, operator) = two_accounts(root.path())?;
        let expired = sign_in(&access, "reader", &reader);
        sign_in(&access, "operator", &operator);
        for record in access.active.lock().unwrap().sessions.values_mut() {
            record.issued -= TTL;
        }
        assert!(access.user(&expired).is_none());
        assert_eq!(access.active.lock().unwrap().sessions.len(), 1);
        let stale = sign_in(&access, "reader", &reader);
        assert_eq!(access.active.lock().unwrap().sessions.len(), 1);
        sign_in(&access, "reader", &reader);
        revoke(&access.dir, "reader")?;
        let retained = sign_in(&access, "operator", &operator);
        assert_eq!(access.active.lock().unwrap().sessions.len(), 1);
        assert!(access.user(&stale).is_none());
        assert!(access.user(&retained).is_some());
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
        let key = fs::read_to_string(root.path().join("key"))?;
        let headers = sign_in(&access, "reader", key.trim());
        assert!(access.user(&headers).is_some());
        let path = dir.join("reader.toml");
        let original: toml::Value = toml::from_str(&fs::read_to_string(&path)?)?;
        let mut edited = original.clone();
        edited["events"] = toml::Value::try_from(["b", "a"])?;
        // Same URL as a, different ID.
        let mut swapped = original.clone();
        swapped["live"] = toml::Value::try_from(["c"])?;
        swapped["zones"] = toml::Value::try_from(["c"])?;
        let mut invalid = original.clone();
        invalid["binding_sha256"] = toml::Value::String("0".repeat(64));
        for profile in [edited, swapped, invalid] {
            fs::write(&path, toml::to_string(&profile)?)?;
            assert!(access.user(&headers).is_none());
            assert_eq!(
                access.login(credentials("reader", key.trim())),
                Err(StatusCode::UNAUTHORIZED)
            );
            assert!(Access::load(dir.clone(), &cfg).is_err());
        }
        let mut legacy = original;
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

    #[test]
    fn checked_revocation_retires_a_signed_in_session() -> Result<()> {
        let root = tempfile::tempdir()?;
        let (cfg, dir) = issue_test_account(root.path())?;
        let access = Access::load(dir.clone(), &cfg)?;
        let key = fs::read_to_string(root.path().join("key"))?;
        let headers = sign_in(&access, "reader", key.trim());
        sign_in(&access, "reader", key.trim());
        assert!(access.user(&headers).is_some());
        let selected = accounts::list(&cfg, &dir)?.remove(0);
        accounts::revoke_checked(&dir, &selected)?;
        assert!(access.user(&headers).is_none());
        assert!(access.active.lock().unwrap().sessions.is_empty());
        assert!(Access::load(dir, &cfg).is_err());
        Ok(())
    }
}
