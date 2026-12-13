//! HTTP authentication and expiring sessions for the local web companion.
use anyhow::{ensure, Result};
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
    sync::Mutex,
    time::{Duration, Instant},
};
use subtle::ConstantTimeEq;

const TTL: Duration = Duration::from_secs(8 * 3600);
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
        let entries = accounts::list(cfg, &dir)?;
        ensure!(!entries.is_empty(), "No web accounts. Use --issue first");
        ensure!(
            entries.iter().all(|entry| entry.valid),
            "Web access profile or camera stream changed. Revoke and reissue web access"
        );
        let users = entries
            .into_iter()
            .map(|u| (u.username.clone(), u))
            .collect();
        Ok(Self {
            dir,
            users,
            active: Mutex::default(),
        })
    }

    // Fresh grants take effect only at startup. Deletions, replacements and
    // edits take effect immediately, including for already signed-in clients.
    fn current(&self, name: &str) -> Option<(&Profile, KeyDigest)> {
        let user = self.users.get(name)?;
        accounts::current(&self.dir, user).map(|key| (user, key))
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
        let dummy = KeyDigest::hash("");
        let expected = user.as_ref().map_or(&dummy, |(_, key)| key);
        let matches = bool::from(expected.ct_eq(&KeyDigest::hash(&input.key)));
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
        self.current(&name).map(|(profile, _)| profile)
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
    use anyhow::Context;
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
        let cookie = access
            .login(Credentials {
                username: "reader".into(),
                key: fs::read_to_string(root.path().join("key"))?.trim().into(),
            })
            .unwrap();
        let mut headers = HeaderMap::new();
        headers.insert(header::COOKIE, cookie.split(';').next().unwrap().parse()?);
        assert!(access.user(&headers).is_some());
        let selected = accounts::list(&cfg, &dir)?.remove(0);
        accounts::revoke_checked(&dir, &selected)?;
        assert!(access.user(&headers).is_none());
        assert!(Access::load(dir, &cfg).is_err());
        Ok(())
    }
}
