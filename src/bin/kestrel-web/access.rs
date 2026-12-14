//! HTTP authentication and expiring sessions for the local web companion.
#[path = "access/watch.rs"]
mod watch;

use super::media::{Lease, Quota};
use anyhow::{ensure, Result};
use axum::http::{header, HeaderMap, StatusCode};
pub use kestrel_wall::accounts::Account as Profile;
use kestrel_wall::{
    accounts::{self, KeyDigest},
    model::Config,
};
use serde::Deserialize;
use std::{
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
    sync::{mpsc, Arc, Mutex, Weak},
    time::{Duration, Instant, SystemTime},
};
use subtle::ConstantTimeEq;

const TTL: Duration = Duration::from_secs(8 * 3600);
const SESSION_LIMIT: usize = 128;
const PER_ACCOUNT_LIMIT: usize = 8;
const FAILURE_LIMIT: usize = 24;
const FAILURE_WINDOW: Duration = Duration::from_secs(60);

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

pub(super) struct CheckedLogin {
    profile: Profile,
    id: String,
}

struct Session {
    catalog: Arc<super::media::Catalog>,
    username: String,
    issued: Instant,
}

type Grants = HashMap<String, Grant>;

struct Grant {
    profile: Profile,
    proof: KeyDigest,
}

#[derive(Default)]
struct Active {
    users: Grants,
    issued: HashSet<KeyDigest>,
    readers: Quota,
    downloads: Quota,
    sessions: HashMap<String, Session>,
    failures: Vec<Instant>,
    last_checked: String,
    terminal: TerminalState,
    started: Option<TerminalStart>,
}

#[derive(Default, PartialEq)]
enum TerminalState {
    #[default]
    Waiting,
    Paired,
    Closed,
}

impl Active {
    // Keep the first observation of expiry under the same lock as key
    // redemption. Clock corrections cannot reopen an expired grant or an
    // in-flight response, even before the shutdown task gets its next turn.
    fn terminal_open(&mut self) -> bool {
        let Some(started) = self.started else {
            return false;
        };
        self.terminal_open_after(started.elapsed())
    }

    fn terminal_open_after(&mut self, elapsed: Duration) -> bool {
        let open = match self.terminal {
            TerminalState::Waiting => elapsed < PAIR_WINDOW,
            TerminalState::Paired => !self.sessions.is_empty() && elapsed < TTL,
            TerminalState::Closed => false,
        };
        if !open {
            self.terminal = TerminalState::Closed;
        }
        open
    }

    // Publish grants, session retirements and quota changes as one operation.
    // Never let a replacement account inherit cookies or old playback handles.
    fn publish(&mut self, mut users: Grants) -> Result<Vec<Session>> {
        // An unchanged account can keep its original key. A reappearing
        // proof retires only that account. Never revive its sessions or
        // block an unrelated new grant from this scan.
        users.retain(|name, user| {
            !self.issued.contains(&user.proof)
                || self
                    .users
                    .get(name)
                    .is_some_and(|old| old.profile == user.profile && old.proof == user.proof)
        });
        let mut fresh = HashSet::new();
        let unchanged = |name: &String| {
            self.users
                .get(name)
                .zip(users.get(name))
                .is_some_and(|(old, new)| old.profile == new.profile)
        };
        for (name, user) in &users {
            if !unchanged(name) {
                ensure!(
                    !self.issued.contains(&user.proof) && fresh.insert(user.proof.clone()),
                    "Reused web key"
                );
            }
        }
        // Keep retired keys until shutdown. A backup restored byte-for-byte
        // cannot revive an old grant. Bound this history even under churn.
        ensure!(
            self.issued.len() + fresh.len() <= 4096,
            "Restart to accept more keys"
        );
        self.issued.extend(fresh);
        let mut retired = self
            .sessions
            .extract_if(|_, s| !unchanged(&s.username) || s.issued.elapsed() >= TTL)
            .map(|(_, session)| session)
            .collect::<Vec<_>>();
        let limit = PER_ACCOUNT_LIMIT.min(SESSION_LIMIT / users.len().max(1));
        if limit < PER_ACCOUNT_LIMIT {
            for name in users.keys() {
                let mut own = self
                    .sessions
                    .iter()
                    .filter(|(_, s)| &s.username == name)
                    .map(|(id, s)| (s.issued, id.clone()))
                    .collect::<Vec<_>>();
                own.sort_unstable();
                let excess = own.len().saturating_sub(limit);
                for (_, id) in own.into_iter().take(excess) {
                    retired.extend(self.sessions.remove(&id));
                }
            }
        }
        self.users = users;
        self.update_quotas();
        Ok(retired)
    }

    // Return ownership so anonymous cursor files close outside the lock.
    fn expired(&mut self) -> Vec<Session> {
        self.sessions
            .extract_if(|_, s| s.issued.elapsed() >= TTL)
            .map(|(_, session)| session)
            .collect()
    }

    fn update_quotas(&mut self) {
        self.readers.update(self.users.keys());
        self.downloads.update(self.users.keys());
    }

    fn limited(&mut self) -> bool {
        // One bounded window even when every submitted name is different.
        let now = Instant::now();
        self.failures
            .retain(|t| now.duration_since(*t) < FAILURE_WINDOW);
        self.failures.len() >= FAILURE_LIMIT
    }

    fn failed_login(&mut self) -> StatusCode {
        if self.limited() {
            return StatusCode::TOO_MANY_REQUESTS;
        }
        self.failures.push(Instant::now());
        StatusCode::UNAUTHORIZED
    }

    fn admit(
        &mut self,
        id: String,
        username: String,
        accounts: usize,
    ) -> (Option<String>, Vec<Session>) {
        let issued = Instant::now();
        let mut retired = self.expired();
        // A lost cookie must not lock out its owner for eight hours. Only
        // replace a session belonging to the account signing in.
        // Grants are capped at 64, so every account has
        // room for at least two clients without competing for the last slot.
        let limit = PER_ACCOUNT_LIMIT.min(SESSION_LIMIT / accounts);
        let own = self.sessions.iter().filter(|(_, s)| s.username == username);
        if own.clone().count() >= limit {
            if let Some((oldest, _)) = own.min_by_key(|(_, s)| s.issued) {
                retired.extend(self.sessions.remove(&oldest.clone()));
            }
        }
        // Sweep one other active account per sign-in, cycling through names.
        // The caller queues its profile after releasing the session lock.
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
        (other, retired)
    }
}

pub struct Access {
    source: Source,
    dummy: KeyDigest,
    active: Arc<Mutex<Active>>,
}

struct Saved {
    dir: PathBuf,
    sweep: mpsc::SyncSender<watch::Work>,
}

enum Source {
    Saved(Saved),
    Terminal,
}

// CLOCK_BOOTTIME counts suspend independently of wall-clock corrections.
// Retain the existing earlier expiry on a forward wall-clock adjustment.
#[derive(Clone, Copy)]
struct TerminalStart {
    boot: Duration,
    wall: SystemTime,
}

impl TerminalStart {
    fn now() -> Result<Self> {
        Ok(Self {
            boot: nix::time::ClockId::CLOCK_BOOTTIME.now()?.into(),
            wall: SystemTime::now(),
        })
    }

    fn elapsed(self) -> Duration {
        Self::now().map_or(Duration::MAX, |now| self.elapsed_at(now))
    }

    fn elapsed_at(self, now: Self) -> Duration {
        now.boot
            .checked_sub(self.boot)
            .unwrap_or(Duration::MAX)
            .max(now.wall.duration_since(self.wall).unwrap_or_default())
    }
}

const PAIR_WINDOW: Duration = Duration::from_secs(300);

// A terminal can redeem exactly one key and never replaces the session.
// Pending requests and slow readers must not keep that session alive.
#[derive(Clone)]
pub(crate) struct TerminalGrant {
    active: Weak<Mutex<Active>>,
}

impl TerminalGrant {
    // Latch under the admission lock, leaving all catalog and session
    // cleanup to the shutdown task after the input thread signals it.
    pub(super) fn revoke(&self) {
        if let Some(active) = self.active.upgrade() {
            if let Ok(mut state) = active.lock() {
                state.terminal = TerminalState::Closed;
            }
        }
    }

    pub(crate) fn current(&self) -> bool {
        self.active.upgrade().is_some_and(|active| {
            active.lock().is_ok_and(|mut state| {
                state.terminal_open() && state.terminal == TerminalState::Paired
            })
        })
    }
}

fn confirm(dir: &Path, active: &Mutex<Active>, profile: &Profile) -> Result<bool, StatusCode> {
    if accounts::current(dir, profile)
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?
        .is_some()
    {
        return Ok(true);
    }
    let mut active = active.lock().map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    // A late check of an old profile must never evict its replacement.
    if active
        .users
        .get(&profile.username)
        .is_some_and(|u| &u.profile == profile)
    {
        let retired = active
            .sessions
            .extract_if(|_, session| session.username == profile.username)
            .collect::<Vec<_>>();
        // Stop treating a retired key as a valid in-memory proof, even if
        // damage to some other profile prevents publishing a full scan.
        active.users.remove(&profile.username);
        active.update_quotas();
        drop(active);
        drop(retired);
    }
    Ok(false)
}

fn session(headers: &HeaderMap) -> Option<&str> {
    let value = headers.get(header::COOKIE)?.to_str().ok()?;
    value
        .split(';')
        .find_map(|c| c.trim().strip_prefix("kestrel_session="))
}

impl Access {
    pub fn load(config: &Path, cfg: &Config) -> Result<Self> {
        let (watch, users) = watch::Watch::open(config, cfg)?;
        ensure!(!users.is_empty(), "No web accounts. Use --issue first");
        let mut state = Active::default();
        state.publish(users)?;
        let active = Arc::new(Mutex::new(state));
        let sweep = watch.start(active.clone())?;
        Ok(Self {
            source: Source::Saved(Saved {
                dir: accounts::resolved_directory(config),
                sweep,
            }),
            dummy: KeyDigest::hash(""),
            active,
        })
    }

    /// Only the local CLI can request this source. It does not load or watch
    /// saved accounts. In particular a saved user called "away" is unrelated.
    pub fn prepare_terminal(cfg: &Config, live: &str, events: &str) -> Result<(Self, String)> {
        let key = token()?;
        let proof = KeyDigest::hash(&key);
        let profile = accounts::temporary_viewer(cfg, live, events, &proof)?;
        let mut state = Active::default();
        state.publish(HashMap::from([(
            profile.username.clone(),
            Grant { profile, proof },
        )]))?;
        Ok((
            Self {
                source: Source::Terminal,
                dummy: KeyDigest::hash(""),
                active: Arc::new(Mutex::new(state)),
            },
            key,
        ))
    }

    // Arm exactly once after all startup I/O and the final profile check.
    // Enter or EOF racing startup must never reopen a closed grant.
    pub fn begin_pairing(&self) -> Result<()> {
        let mut state = self
            .lock()
            .map_err(|_| anyhow::anyhow!("Cannot start pairing"))?;
        ensure!(
            matches!(self.source, Source::Terminal)
                && state.terminal == TerminalState::Waiting
                && state.started.is_none(),
            "Pairing is unavailable"
        );
        state.started = Some(TerminalStart::now()?);
        Ok(())
    }

    #[cfg(test)]
    pub fn terminal(cfg: &Config, live: &str, events: &str) -> Result<(Self, String)> {
        let (access, key) = Self::prepare_terminal(cfg, live, events)?;
        access.begin_pairing()?;
        Ok((access, key))
    }

    pub fn terminal_done(&self) -> bool {
        match self.source {
            Source::Saved(_) => false,
            Source::Terminal => !self.lock().is_ok_and(|mut state| state.terminal_open()),
        }
    }

    pub fn terminal_grant(&self) -> Option<TerminalGrant> {
        match self.source {
            Source::Terminal => Some(TerminalGrant {
                active: Arc::downgrade(&self.active),
            }),
            Source::Saved(_) => None,
        }
    }

    pub fn stop_terminal(&self) {
        if matches!(self.source, Source::Terminal) {
            if let Ok(mut state) = self.lock() {
                // Stop redemption too, including a login in flight at EOF.
                state.terminal = TerminalState::Closed;
                let retired = std::mem::take(&mut state.sessions);
                drop(state);
                drop(retired);
            }
        }
    }

    fn current(&self, profile: &Profile) -> Result<bool, StatusCode> {
        match &self.source {
            Source::Saved(saved) => confirm(&saved.dir, &self.active, profile),
            Source::Terminal => Ok(self.lock()?.terminal_open()),
        }
    }

    fn lock(&self) -> Result<std::sync::MutexGuard<'_, Active>, StatusCode> {
        self.active
            .lock()
            .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)
    }

    pub fn matches_viewer(&self, cfg: &Config, expected: [u8; 32]) -> bool {
        self.lock().is_ok_and(|active| {
            let users = active.users.values().map(|u| &u.profile);
            accounts::viewer_revision(cfg, users).is_ok_and(|stamp| stamp == expected)
        })
    }

    fn media(&self, profile: &Profile, download: bool) -> Result<Lease, StatusCode> {
        let mut state = self.lock()?;
        if let Source::Terminal = self.source {
            if !state.terminal_open() || state.terminal != TerminalState::Paired {
                return Err(StatusCode::UNAUTHORIZED);
            }
        }
        if state
            .users
            .get(&profile.username)
            .is_none_or(|u| &u.profile != profile)
        {
            return Err(StatusCode::UNAUTHORIZED);
        }
        let quota = if download {
            &state.downloads
        } else {
            &state.readers
        };
        quota.acquire(&profile.username)
    }

    pub fn reader(&self, profile: &Profile) -> Result<Lease, StatusCode> {
        self.media(profile, false)
    }

    pub fn download(&self, profile: &Profile) -> Result<Lease, StatusCode> {
        let mut lease = self.media(profile, true)?;
        lease.terminal = self.terminal_grant();
        Ok(lease)
    }

    #[cfg(test)]
    fn login(&self, input: Credentials) -> Result<String, StatusCode> {
        let checked = self.check_login(input)?;
        self.admit_login(checked, Instant::now() + super::ACCOUNT_TIMEOUT)
    }

    pub(super) fn check_login(&self, input: Credentials) -> Result<CheckedLogin, StatusCode> {
        // Only an in-memory proof match permits a named disk lookup. An
        // unrecognized key can ask the single watcher for an early poll.
        let proof = KeyDigest::hash(&input.key);
        let matches = |state: &Active| {
            let grant = state.users.get(&input.username);
            let expected = grant.map_or(&self.dummy, |g| &g.proof);
            if input.key.len() == 64 && bool::from(expected.ct_eq(&proof)) {
                grant.map(|g| g.profile.clone())
            } else {
                None
            }
        };
        let mut profile = matches(&*self.lock()?);
        if profile.is_none()
            && input.key.len() == 64
            && input.key.bytes().all(|b| b.is_ascii_hexdigit())
            && !self.lock()?.limited()
        {
            if let Source::Saved(saved) = &self.source {
                watch::poll(&saved.sweep);
                profile = matches(&*self.lock()?);
            }
        }
        let Some(profile) = profile else {
            return Err(self.lock()?.failed_login());
        };
        if !self.current(&profile)? {
            return Err(self.lock()?.failed_login());
        }
        let id = token().map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
        Ok(CheckedLogin { profile, id })
    }

    // Only the waiting HTTP handler may admit a session. A detached
    // account check can finish later without evicting an existing cookie.
    pub(super) fn admit_login(
        &self,
        checked: CheckedLogin,
        deadline: Instant,
    ) -> Result<String, StatusCode> {
        let CheckedLogin { profile, id } = checked;
        let (other, retired) = {
            let mut active = self.lock()?;
            if Instant::now() >= deadline {
                return Err(StatusCode::GATEWAY_TIMEOUT);
            }
            if active
                .users
                .get(&profile.username)
                .is_none_or(|grant| grant.profile != profile)
            {
                return Err(active.failed_login());
            }
            // Serialize redemption with admission. A concurrent second login
            // and a replay after sign-out must both fail.
            if let Source::Terminal = self.source {
                if !active.terminal_open() || active.terminal != TerminalState::Waiting {
                    return Err(active.failed_login());
                }
                active.terminal = TerminalState::Paired;
            }
            let count = active.users.len();
            let (other, retired) = active.admit(id.clone(), profile.username, count);
            (
                other.map(|name| active.users[&name].profile.clone()),
                retired,
            )
        };
        drop(retired);
        if let (Some(profile), Source::Saved(saved)) = (other, &self.source) {
            let _ = saved.sweep.try_send(watch::Work::Check(profile));
        }
        Ok(format!(
            "kestrel_session={id}; HttpOnly; SameSite=Strict; Path=/api; Max-Age={}",
            TTL.as_secs()
        ))
    }

    pub fn user(
        &self,
        headers: &HeaderMap,
    ) -> Result<(Profile, Arc<super::media::Catalog>), StatusCode> {
        let id = session(headers).ok_or(StatusCode::UNAUTHORIZED)?;
        let (profile, catalog) = {
            let mut active = self.lock()?;
            let record = active.sessions.get(id).ok_or(StatusCode::UNAUTHORIZED)?;
            if record.issued.elapsed() >= TTL {
                let expired = active.sessions.remove(id);
                drop(active);
                drop(expired);
                return Err(StatusCode::UNAUTHORIZED);
            }
            let grant = active
                .users
                .get(&record.username)
                .ok_or(StatusCode::UNAUTHORIZED)?;
            (grant.profile.clone(), record.catalog.clone())
        };
        if !self.current(&profile)? {
            return Err(StatusCode::UNAUTHORIZED);
        }
        let active = self.lock()?;
        if active.terminal == TerminalState::Closed
            || active
                .sessions
                .get(id)
                .is_none_or(|s| s.issued.elapsed() >= TTL || !Arc::ptr_eq(&s.catalog, &catalog))
        {
            return Err(StatusCode::UNAUTHORIZED);
        }
        Ok((profile, catalog))
    }

    pub fn logout(&self, headers: &HeaderMap) -> Result<(), StatusCode> {
        let id = session(headers).ok_or(StatusCode::UNAUTHORIZED)?;
        let retired = self.lock()?.sessions.remove(id);
        drop(retired);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use anyhow::Context;
    use kestrel_wall::accounts::{directory, issue, revoke};
    use std::{fs, os::unix::fs::symlink};

    impl Access {
        fn saved(&self) -> &Saved {
            match &self.source {
                Source::Saved(saved) => saved,
                Source::Terminal => panic!("Expected saved access"),
            }
        }
    }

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
            Access::load(&root.join("cameras.toml"), &cfg)?,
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
    fn one_terminal_sign_in_does_not_load_or_create_saved_grants() -> Result<()> {
        let root = tempfile::tempdir()?;
        let (cfg, dir) = issue_test_account(root.path())?;
        let before = accounts::list(&cfg, &dir)?;
        let (access, key) = Access::terminal(&cfg, "a", "b")?;
        assert!(!access.terminal_done());
        let saved = fs::read_to_string(root.path().join("key"))?;
        assert!(access.login(credentials("reader", saved.trim())).is_err());
        assert!(access.login(credentials("other", &key)).is_err());
        let first = sign_in(&access, "away", &key);
        let account = access.user(&first).unwrap().0;
        let grant = access.terminal_grant().unwrap();
        assert!(grant.current());
        assert_eq!(account.live, ["a"]);
        assert_eq!(account.events, ["b"]);
        assert!(account.zones.is_empty());
        assert!(!access.terminal_done());
        assert!(access.login(credentials("away", &key)).is_err());
        access.logout(&first).unwrap();
        assert!(!grant.current());
        assert!(access.terminal_done());
        assert!(access.login(credentials("away", &key)).is_err());
        assert!(access.user(&first).is_err());
        assert!(before == accounts::list(&cfg, &dir)?);
        Ok(())
    }

    #[tokio::test]
    async fn terminal_profile_change_drops_late_previews_and_download_chunks() -> Result<()> {
        use axum::{body::to_bytes, response::IntoResponse};
        use futures_util::StreamExt;
        use std::io;

        struct Paused {
            entered: Option<tokio::sync::oneshot::Sender<()>>,
            release: mpsc::Receiver<()>,
        }
        impl io::Read for Paused {
            fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
                self.entered.take().unwrap().send(()).unwrap();
                self.release.recv_timeout(Duration::from_secs(5)).unwrap();
                out.fill(1);
                Ok(out.len())
            }
        }

        let root = tempfile::tempdir()?;
        let (cfg, _) = issue_test_account(root.path())?;
        let (access, key) = Access::terminal(&cfg, "a", "b")?;
        let path = root.path().join("cameras.toml").canonicalize()?;
        let location = crate::Location {
            launch: path.clone(),
            resolved: path.clone(),
            terminal_file: Some(path.symlink_metadata()?),
            changed: Default::default(),
        };
        assert!(location.check(&access).is_ok());
        let cookie = sign_in(&access, "away", &key);
        let profile = access.user(&cookie).unwrap().0;
        let grant = access.terminal_grant().unwrap();
        let preview = || {
            (
                [(header::CONTENT_TYPE, "image/jpeg")],
                b"private frame".as_slice(),
            )
                .into_response()
        };
        let pending = crate::terminal_response(grant.clone(), preview()).unwrap();
        let lease = || access.download(&profile).unwrap();
        let mut partial =
            crate::media::download_body(io::repeat(1), 180_000, lease()).into_data_stream();
        assert_eq!(partial.next().await.unwrap()?.len(), 64 * 1024);
        let (entered, started) = tokio::sync::oneshot::channel();
        let (release, block) = mpsc::channel();
        let body = crate::media::download_body(
            Paused {
                entered: Some(entered),
                release: block,
            },
            128,
            lease(),
        );
        let client = tokio::spawn(to_bytes(body, 128));
        tokio::time::timeout(Duration::from_secs(3), started).await??;
        let replacement = root.path().join("new.toml");
        fs::copy(&path, &replacement)?;
        fs::rename(replacement, path)?;
        assert_eq!(location.check(&access), Err(StatusCode::UNAUTHORIZED));
        release.send(())?;
        assert!(client.await?.is_err());
        assert!(partial.next().await.unwrap().is_err());
        assert!(to_bytes(pending.into_body(), 128).await.is_err());
        assert_eq!(
            crate::terminal_response(grant, preview()).unwrap_err(),
            StatusCode::UNAUTHORIZED
        );
        let (stopped, key) = Access::terminal(&cfg, "a", "")?;
        stopped.stop_terminal();
        assert!(stopped.login(credentials("away", &key)).is_err());
        Ok(())
    }

    #[test]
    fn input_closes_checked_logins_and_live_grants_before_async_cleanup() -> Result<()> {
        let root = tempfile::tempdir()?;
        let (cfg, _) = issue_test_account(root.path())?;
        for input in [b"\n".as_slice(), b"".as_slice()] {
            for paired in [false, true] {
                let (access, key) = Access::terminal(&cfg, "a", "")?;
                let checked = access.check_login(credentials("away", &key)).unwrap();
                let cookie = paired.then(|| sign_in(&access, "away", &key));
                let grant = access.terminal_grant().unwrap();
                let (stop, stopped) = tokio::sync::oneshot::channel();
                std::thread::scope(|scope| {
                    scope.spawn(|| crate::signal_input_stop(input, Some(grant.clone()), stop));
                    stopped.blocking_recv().unwrap();
                    // Deliberately do not call stop_terminal. The async task
                    // has not taken ownership of session cleanup yet.
                    assert!(access.terminal_done());
                    assert!(!grant.current());
                    assert!(matches!(
                        access.admit_login(checked, Instant::now() + Duration::from_secs(3)),
                        Err(StatusCode::UNAUTHORIZED)
                    ));
                    if let Some(cookie) = cookie {
                        assert_eq!(access.lock().unwrap().sessions.len(), 1);
                        assert!(matches!(
                            access.user(&cookie),
                            Err(StatusCode::UNAUTHORIZED)
                        ));
                    }
                });
                access.stop_terminal();
                assert!(access.lock().unwrap().sessions.is_empty());
            }
        }
        Ok(())
    }

    #[test]
    fn pairing_waits_for_key_flush_and_cannot_reopen_after_input() -> Result<()> {
        struct Output<'a> {
            access: &'a Access,
            stop: bool,
            flushed: bool,
        }
        impl std::io::Write for Output<'_> {
            fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
                assert!(self.access.lock().unwrap().started.is_none());
                Ok(bytes.len())
            }

            fn flush(&mut self) -> std::io::Result<()> {
                assert!(self.access.lock().unwrap().started.is_none());
                self.flushed = true;
                if self.stop {
                    self.access.terminal_grant().unwrap().revoke();
                }
                Ok(())
            }
        }
        let root = tempfile::tempdir()?;
        let (cfg, _) = issue_test_account(root.path())?;
        for stop in [false, true] {
            let (access, key) = Access::prepare_terminal(&cfg, "a", "")?;
            let mut output = Output {
                access: &access,
                stop,
                flushed: false,
            };
            assert_eq!(
                crate::display_key(&access, &key, &mut output).is_ok(),
                !stop
            );
            assert!(output.flushed);
            assert_eq!(access.login(credentials("away", &key)).is_ok(), !stop);
        }
        Ok(())
    }

    #[test]
    fn delayed_setup_cannot_consume_or_restart_the_pairing_window() -> Result<()> {
        let root = tempfile::tempdir()?;
        let (cfg, _) = issue_test_account(root.path())?;
        let (access, key) = Access::prepare_terminal(&cfg, "a", "")?;
        // No time is charged during potentially slow setup. No one can
        // redeem the key before the profile is rechecked for display.
        assert!(access.lock().unwrap().started.is_none());
        assert!(access.login(credentials("away", &key)).is_err());
        let before = TerminalStart::now()?;
        access.begin_pairing()?;
        assert!(access.lock().unwrap().started.unwrap().boot >= before.boot);
        assert!(access.begin_pairing().is_err());
        assert!(access.login(credentials("away", &key)).is_ok());
        assert!(access.begin_pairing().is_err());

        let (stopped, _) = Access::prepare_terminal(&cfg, "a", "")?;
        stopped.terminal_grant().unwrap().revoke();
        assert!(stopped.begin_pairing().is_err());
        Ok(())
    }

    #[test]
    fn suspend_counts_even_if_the_wall_clock_was_corrected_before_the_first_check() -> Result<()> {
        let root = tempfile::tempdir()?;
        let (cfg, _) = issue_test_account(root.path())?;
        for limit in [PAIR_WINDOW, TTL] {
            let (access, key) = Access::terminal(&cfg, "a", "")?;
            if limit == TTL {
                sign_in(&access, "away", &key);
            }
            let mut state = access.lock().unwrap();
            let start = state.started.unwrap();
            let elapsed = |delta| {
                start.elapsed_at(TerminalStart {
                    boot: start.boot + delta,
                    wall: start.wall - Duration::from_secs(60),
                })
            };
            assert!(state.terminal_open_after(elapsed(limit - Duration::from_millis(1))));
            assert!(!state.terminal_open_after(elapsed(limit)));
            drop(state);
            assert!(access.terminal_done());
            assert!(!access.terminal_grant().unwrap().current());
            assert!(access.login(credentials("away", &key)).is_err());
        }
        Ok(())
    }

    #[test]
    fn terminal_expiry_observed_by_any_reader_survives_clock_correction() -> Result<()> {
        let root = tempfile::tempdir()?;
        let (cfg, _) = issue_test_account(root.path())?;
        for check in ["user", "body", "shutdown"] {
            let (access, key) = Access::terminal(&cfg, "a", "")?;
            let cookie = sign_in(&access, "away", &key);
            let profile = access.user(&cookie).unwrap().0;
            let pending = access.terminal_grant().unwrap();
            let start = TerminalStart::now()?;
            access.lock().unwrap().started = Some(TerminalStart {
                wall: start.wall - TTL,
                ..start
            });
            match check {
                "user" => assert!(matches!(
                    access.user(&cookie),
                    Err(StatusCode::UNAUTHORIZED)
                )),
                "body" => assert!(!access.terminal_grant().unwrap().current()),
                _ => assert!(access.terminal_done()),
            }
            access.lock().unwrap().started = Some(start);
            assert!(!pending.current(), "{check} expiry was reversed");
            assert!(access.terminal_done());
            assert!(matches!(
                access.user(&cookie),
                Err(StatusCode::UNAUTHORIZED)
            ));
            assert!(matches!(
                access.download(&profile),
                Err(StatusCode::UNAUTHORIZED)
            ));
        }
        Ok(())
    }

    #[test]
    fn a_key_expired_during_admission_cannot_be_redeemed_after_clock_correction() -> Result<()> {
        let root = tempfile::tempdir()?;
        let (cfg, _) = issue_test_account(root.path())?;
        for check in ["check", "admit", "shutdown", "before", "rollback"] {
            let (access, key) = Access::terminal(&cfg, "a", "")?;
            let input = || credentials("away", &key);
            let checked = access.check_login(input()).unwrap();
            let start = TerminalStart::now()?;
            let wall = match check {
                "before" => start.wall - (PAIR_WINDOW - Duration::from_secs(20)),
                "rollback" => start.wall + Duration::from_secs(20),
                _ => start.wall - PAIR_WINDOW,
            };
            access.lock().unwrap().started = Some(TerminalStart { wall, ..start });
            match check {
                "check" => assert!(matches!(
                    access.check_login(input()),
                    Err(StatusCode::UNAUTHORIZED)
                )),
                "admit" => assert!(matches!(
                    access.admit_login(checked, Instant::now() + Duration::from_secs(5)),
                    Err(StatusCode::UNAUTHORIZED)
                )),
                "before" | "rollback" => assert!(!access.terminal_done()),
                _ => assert!(access.terminal_done()),
            }
            access.lock().unwrap().started = Some(start);
            let valid = matches!(check, "before" | "rollback");
            assert_eq!(access.login(input()).is_ok(), valid, "{check}");
            assert_eq!(access.terminal_done(), !valid);
        }
        Ok(())
    }

    #[test]
    fn sleeping_through_the_limit_ends_existing_browser_access() -> Result<()> {
        let root = tempfile::tempdir()?;
        let (cfg, _) = issue_test_account(root.path())?;
        let (access, key) = Access::terminal(&cfg, "a", "")?;
        let cookie = sign_in(&access, "away", &key);
        access.lock().unwrap().started = Some(TerminalStart {
            wall: SystemTime::now() - TTL,
            ..TerminalStart::now()?
        });
        assert!(access.terminal_done());
        assert!(!access.terminal_grant().unwrap().current());
        assert!(matches!(
            access.user(&cookie),
            Err(StatusCode::UNAUTHORIZED)
        ));
        Ok(())
    }

    #[test]
    fn terminal_key_has_a_short_window_and_one_winner() -> Result<()> {
        let root = tempfile::tempdir()?;
        let (cfg, _) = issue_test_account(root.path())?;
        assert!(Access::terminal(&cfg, "unknown", "").is_err());
        assert!(Access::terminal(&cfg, "b,b", "").is_err());
        let (access, key) = Access::terminal(&cfg, "*", "")?;
        let attempts = std::thread::scope(|s| {
            let try_key = || access.login(credentials("away", &key)).is_ok();
            let first = s.spawn(try_key);
            let second = s.spawn(try_key);
            [first.join().unwrap(), second.join().unwrap()]
        });
        assert_ne!(attempts[0], attempts[1]);
        assert!(!access.lock().unwrap().terminal_open_after(TTL));
        assert!(access.terminal_done());

        let (access, key) = Access::terminal(&cfg, "*", "")?;
        access.lock().unwrap().started = Some(TerminalStart {
            wall: SystemTime::now() - PAIR_WINDOW,
            ..TerminalStart::now()?
        });
        assert!(access.terminal_done());
        assert!(access.login(credentials("away", &key)).is_err());
        Ok(())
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
        revoke(&access.saved().dir, "reader")?;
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
        assert!(matches!(access.user(&first), Err(StatusCode::UNAUTHORIZED)));
        assert!(access.user(&latest).is_ok());
        assert!(access.user(&existing).is_ok());
        let extra = sign_in(&access, "operator", &operator);
        assert!(access.user(&extra).is_ok());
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

    #[tokio::test]
    async fn an_unfinished_browser_login_cannot_retire_the_oldest_cookie() -> Result<()> {
        let root = tempfile::tempdir()?;
        let (access, reader, _) = two_accounts(root.path())?;
        let access = Arc::new(access);
        let first = sign_in(&access, "reader", &reader);
        for _ in 1..PER_ACCOUNT_LIMIT {
            sign_in(&access, "reader", &reader);
        }
        // Stall Location::check after successfully checking the account.
        static POOL: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(1);
        let (release, wait) = mpsc::sync_channel(1);
        let work = access.clone();
        let valid = credentials("reader", &reader);
        let (started, deadline) = super::super::WorkerDeadline::after_step();
        let result = super::super::account_before(&POOL, deadline, move || {
            let checked = work.check_login(valid)?;
            started.send(()).unwrap();
            wait.recv_timeout(Duration::from_secs(5)).unwrap();
            Ok(checked)
        })
        .await;
        assert!(matches!(result, Err(StatusCode::GATEWAY_TIMEOUT)));
        let expired = Instant::now();
        assert_eq!(POOL.available_permits(), 0);
        let until = Instant::now() + Duration::from_secs(2);
        assert_eq!(
            super::super::account_before(&POOL, until, || Ok(())).await,
            Err(StatusCode::SERVICE_UNAVAILABLE)
        );
        release.send(())?;
        let _permit = tokio::time::timeout_at(until.into(), POOL.acquire()).await??;
        let late = access.check_login(credentials("reader", &reader)).unwrap();
        assert_eq!(
            access.admit_login(late, expired),
            Err(StatusCode::GATEWAY_TIMEOUT)
        );
        assert!(access.user(&first).is_ok());
        Ok(())
    }

    #[tokio::test]
    async fn a_timed_out_session_check_never_reuses_the_earlier_grant() -> Result<()> {
        let root = tempfile::tempdir()?;
        let (access, reader, _) = two_accounts(root.path())?;
        let access = Arc::new(access);
        let headers = sign_in(&access, "reader", &reader);
        let work = access.clone();
        let proof = headers.clone();
        static POOL: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(1);
        let (release, wait) = mpsc::sync_channel(1);
        let (started, deadline) = super::super::WorkerDeadline::after_step();
        let result = super::super::account_before(&POOL, deadline, move || {
            let grant = work.user(&proof)?;
            started.send(()).unwrap();
            wait.recv_timeout(Duration::from_secs(5)).unwrap();
            Ok(grant)
        })
        .await;
        assert!(matches!(result, Err(StatusCode::GATEWAY_TIMEOUT)));
        assert_eq!(POOL.available_permits(), 0);
        access.logout(&headers).unwrap();
        release.send(())?;
        let _permit = tokio::time::timeout(Duration::from_secs(2), POOL.acquire()).await??;
        assert!(matches!(
            access.user(&headers),
            Err(StatusCode::UNAUTHORIZED)
        ));
        Ok(())
    }

    #[test]
    fn expiry_releases_catalogs_even_when_the_account_watcher_stalls() -> Result<()> {
        let root = tempfile::tempdir()?;
        let (access, reader, operator) = two_accounts(root.path())?;
        let old = sign_in(&access, "reader", &reader);
        let current = sign_in(&access, "operator", &operator);
        let (ready, blocked) = mpsc::channel();
        let (release, resume) = mpsc::channel();
        access
            .saved()
            .sweep
            .send(watch::Work::Pause(ready, resume))
            .unwrap();
        blocked.recv_timeout(Duration::from_secs(2))?;
        let stale = {
            let mut active = access.lock().unwrap();
            let record = active.sessions.get_mut(session(&old).unwrap()).unwrap();
            record.issued -= TTL;
            Arc::downgrade(&record.catalog)
        };
        let until = Instant::now() + Duration::from_secs(3);
        while stale.upgrade().is_some() && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(stale.upgrade().is_none());
        assert_eq!(access.lock().unwrap().sessions.len(), 1);
        assert!(access.user(&current).is_ok());
        release.send(())?;
        Ok(())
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
        assert!(matches!(
            access.user(&expired),
            Err(StatusCode::UNAUTHORIZED)
        ));
        // Periodic maintenance can already have removed the other stale session.
        assert!(access.active.lock().unwrap().sessions.len() <= 1);
        let stale = sign_in(&access, "reader", &reader);
        assert_eq!(access.active.lock().unwrap().sessions.len(), 1);
        sign_in(&access, "reader", &reader);
        revoke(&access.saved().dir, "reader")?;
        let retained = sign_in(&access, "operator", &operator);
        let deadline = Instant::now() + Duration::from_secs(2);
        while access.active.lock().unwrap().sessions.len() > 1 && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(access.active.lock().unwrap().sessions.len(), 1);
        assert!(matches!(access.user(&stale), Err(StatusCode::UNAUTHORIZED)));
        assert!(access.user(&retained).is_ok());
        Ok(())
    }

    #[test]
    fn unavailable_proof_fails_closed_without_retiring_active_cookies() -> Result<()> {
        let root = tempfile::tempdir()?;
        let (access, reader, _) = two_accounts(root.path())?;
        let first = sign_in(&access, "reader", &reader);
        let other = sign_in(&access, "reader", &reader);
        // Block directory access without modifying the profiles themselves.
        let backup = root.path().join("saved");
        fs::rename(&access.saved().dir, &backup)?;
        fs::write(&access.saved().dir, b"unavailable")?;
        assert!(matches!(
            access.user(&first),
            Err(StatusCode::SERVICE_UNAVAILABLE)
        ));
        assert_eq!(
            access.login(credentials("reader", &reader)),
            Err(StatusCode::SERVICE_UNAVAILABLE)
        );
        assert_eq!(access.active.lock().unwrap().sessions.len(), 2);
        fs::remove_file(&access.saved().dir)?;
        fs::rename(backup, &access.saved().dir)?;
        assert!(access.user(&other).is_ok() && access.user(&first).is_ok());
        revoke(&access.saved().dir, "reader")?;
        assert!(matches!(access.user(&first), Err(StatusCode::UNAUTHORIZED)));
        assert!(access.active.lock().unwrap().sessions.is_empty());
        Ok(())
    }

    #[test]
    fn a_full_cleanup_queue_does_not_block_another_account() -> Result<()> {
        let root = tempfile::tempdir()?;
        let (mut access, reader, operator) = two_accounts(root.path())?;
        let (tx, rx) = mpsc::sync_channel(1);
        let Source::Saved(saved) = &mut access.source else {
            anyhow::bail!("Expected saved access")
        };
        saved.sweep = tx;
        let existing = sign_in(&access, "reader", &reader);
        sign_in(&access, "operator", &operator);
        let (send, receive) = mpsc::channel();
        std::thread::scope(|scope| {
            scope.spawn(|| send.send(sign_in(&access, "operator", &operator)));
            let fresh = receive.recv_timeout(Duration::from_secs(2));
            let watch::Work::Check(pending) = rx.try_recv().unwrap() else {
                panic!("Unexpected refresh")
            };
            drop(rx);
            assert_eq!(pending.username, "reader");
            assert!(access.user(&fresh.unwrap()).is_ok());
        });
        assert!(access.user(&existing).is_ok());
        Ok(())
    }

    #[test]
    fn a_key_cannot_be_mistaken_for_an_access_profile() -> Result<()> {
        let root = tempfile::tempdir()?;
        let (cfg, dir) = issue_test_account(root.path())?;
        let config = root.path().join("cameras.toml");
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
        assert_eq!(Access::load(&config, &cfg)?.lock().unwrap().users.len(), 1);
        Ok(())
    }

    #[test]
    fn only_granted_ids_and_exact_stream_urls_matter() -> Result<()> {
        let root = tempfile::tempdir()?;
        let (cfg, dir) = issue_test_account(root.path())?;
        let config = root.path().join("cameras.toml");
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
        Access::load(&config, &reordered)?;
        for i in [0, 1] {
            let mut replaced = cfg.clone();
            replaced.camera[i].url.push_str("?new-private");
            let err = Access::load(&config, &replaced)
                .err()
                .context("Accepted replacement stream")?;
            let message = format!("{err:#}");
            assert!(message.contains("Revoke and reissue"));
            assert!(!message.contains("rtsps:") && !message.contains("private"));
            replaced.camera.remove(i);
            assert!(Access::load(&config, &replaced).is_err());
        }
        Ok(())
    }

    #[test]
    fn edited_or_unbound_profiles_fail_during_session_and_on_restart() -> Result<()> {
        let root = tempfile::tempdir()?;
        let (cfg, dir) = issue_test_account(root.path())?;
        let config = root.path().join("cameras.toml");
        let access = Access::load(&config, &cfg)?;
        let key = fs::read_to_string(root.path().join("key"))?;
        let headers = sign_in(&access, "reader", key.trim());
        assert!(access.user(&headers).is_ok());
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
            assert!(matches!(
                access.user(&headers),
                Err(StatusCode::UNAUTHORIZED)
            ));
            assert_eq!(
                access.login(credentials("reader", key.trim())),
                Err(StatusCode::UNAUTHORIZED)
            );
            assert!(Access::load(&config, &cfg).is_err());
        }
        let mut legacy = original;
        legacy.as_table_mut().unwrap().remove("binding_sha256");
        fs::write(&path, toml::to_string(&legacy)?)?;
        assert!(matches!(
            access.user(&headers),
            Err(StatusCode::UNAUTHORIZED)
        ));
        assert!(Access::load(&config, &cfg).is_err());
        revoke(&dir, "reader")?;
        assert!(!path.exists());
        Ok(())
    }

    #[test]
    fn revocation_through_config_alias_reaches_the_running_account() -> Result<()> {
        let root = tempfile::tempdir()?;
        let (cfg, dir) = issue_test_account(root.path())?;
        let config = root.path().join("cameras.toml");
        let alias = root.path().join("alias.toml");
        symlink("cameras.toml", &alias)?;
        assert_eq!(directory(&alias), dir);
        let access = Access::load(&config, &cfg)?;
        let current = access.lock().unwrap().users["reader"].profile.clone();
        assert!(confirm(&dir, &access.active, &current).unwrap());
        revoke(&directory(&alias), "reader")?;
        assert!(!confirm(&dir, &access.active, &current).unwrap());
        Ok(())
    }

    #[test]
    fn checked_revocation_retires_a_signed_in_session() -> Result<()> {
        let root = tempfile::tempdir()?;
        let (cfg, dir) = issue_test_account(root.path())?;
        let config = root.path().join("cameras.toml");
        let access = Access::load(&config, &cfg)?;
        let key = fs::read_to_string(root.path().join("key"))?;
        let headers = sign_in(&access, "reader", key.trim());
        sign_in(&access, "reader", key.trim());
        assert!(access.user(&headers).is_ok());
        let selected = accounts::list(&cfg, &dir)?.remove(0);
        accounts::revoke_checked(&dir, &selected)?;
        assert!(matches!(
            access.user(&headers),
            Err(StatusCode::UNAUTHORIZED)
        ));
        assert!(access.active.lock().unwrap().sessions.is_empty());
        assert!(Access::load(&config, &cfg).is_err());
        Ok(())
    }

    #[test]
    fn adding_accounts_rebalances_oldest_sessions_without_resetting_limits() -> Result<()> {
        let root = tempfile::tempdir()?;
        let (cfg, dir) = issue_test_account(root.path())?;
        let profile = accounts::list(&cfg, &dir)?.remove(0);
        let batch = |count: usize| -> Grants {
            (0..count)
                .map(|n| {
                    let mut profile = profile.clone();
                    profile.username = n.to_string();
                    let proof = KeyDigest::hash(&profile.username);
                    (profile.username.clone(), Grant { profile, proof })
                })
                .collect()
        };
        let mut active = Active::default();
        active.publish(batch(16))?;
        for owner in 0..16 {
            for client in 0..8 {
                active.admit(format!("{owner}-{client}"), owner.to_string(), 16);
            }
        }
        assert_eq!(active.sessions.len(), SESSION_LIMIT);
        active.publish(batch(64))?;
        assert_eq!(active.sessions.len(), 32);
        for owner in 0..16 {
            assert!(active.sessions.contains_key(&format!("{owner}-7")));
            assert!(active.sessions.contains_key(&format!("{owner}-6")));
        }
        for owner in 16..64 {
            for client in 0..3 {
                active.admit(format!("{owner}-{client}"), owner.to_string(), 64);
            }
        }
        assert_eq!(active.sessions.len(), SESSION_LIMIT);
        active.publish(batch(1))?;
        assert_eq!(active.sessions.len(), 2);
        let mut with_retired = batch(2);
        let mut guest = with_retired["1"].profile.clone();
        guest.username = "guest".into();
        with_retired.insert(
            guest.username.clone(),
            Grant {
                profile: guest,
                proof: KeyDigest::hash("fresh"),
            },
        );
        active.publish(with_retired)?;
        assert!(active.users.contains_key("guest") && !active.users.contains_key("1"));
        active.publish(batch(2))?;
        assert_eq!(active.users.len(), 1);
        assert_eq!(active.sessions.len(), 2);
        Ok(())
    }

    #[test]
    fn late_revocation_check_cannot_retire_a_new_session_with_the_same_name() -> Result<()> {
        let root = tempfile::tempdir()?;
        let (cfg, dir) = issue_test_account(root.path())?;
        let access = Access::load(&root.path().join("cameras.toml"), &cfg)?;
        let old = access.lock().unwrap().users["reader"].profile.clone();
        revoke(&dir, "reader")?;
        let output = root.path().join("rotated");
        issue(
            &cfg,
            &dir,
            "reader",
            &output,
            &["b".into(), "".into(), "".into()],
        )?;
        let deadline = Instant::now() + Duration::from_secs(5);
        while access
            .lock()
            .unwrap()
            .users
            .get("reader")
            .is_none_or(|g| g.profile == old)
        {
            ensure!(Instant::now() < deadline, "New grant was not published");
            std::thread::sleep(Duration::from_millis(20));
        }
        let cookie = sign_in(&access, "reader", fs::read_to_string(output)?.trim());
        assert!(!confirm(&dir, &access.active, &old).unwrap());
        assert!(matches!(access.reader(&old), Err(StatusCode::UNAUTHORIZED)));
        let fresh = access.user(&cookie).unwrap().0;
        assert_eq!(fresh.live, ["b"]);
        assert!(access.reader(&fresh).is_ok() && access.download(&fresh).is_ok());
        Ok(())
    }

    #[test]
    fn polling_discovers_new_proofs_even_at_the_failed_login_limit() -> Result<()> {
        let root = tempfile::tempdir()?;
        let (cfg, dir) = issue_test_account(root.path())?;
        let access = Access::load(&root.path().join("cameras.toml"), &cfg)?;
        let bad = credentials("unknown", &"a".repeat(64));
        access.lock().unwrap().failures = vec![Instant::now(); FAILURE_LIMIT];
        let output = root.path().join("new");
        issue(
            &cfg,
            &dir,
            "next",
            &output,
            &["b".into(), "".into(), "".into()],
        )?;
        assert_eq!(access.login(bad), Err(StatusCode::TOO_MANY_REQUESTS));
        let deadline = Instant::now() + Duration::from_secs(4);
        while !access.lock().unwrap().users.contains_key("next") && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
        let cookie = sign_in(&access, "next", fs::read_to_string(output)?.trim());
        assert_eq!(access.user(&cookie).unwrap().0.live, ["b"]);
        assert_eq!(access.lock().unwrap().failures.len(), FAILURE_LIMIT);
        Ok(())
    }

    #[test]
    fn a_stalled_publication_never_holds_up_existing_sessions_or_logins() -> Result<()> {
        let root = tempfile::tempdir()?;
        let (access, reader, operator) = two_accounts(root.path())?;
        let existing = sign_in(&access, "reader", &reader);
        let lock = fs::File::open(&access.saved().dir)?;
        lock.lock()?;
        fs::write(access.saved().dir.join("staging"), [])?;
        let (done, result) = mpsc::channel();
        std::thread::scope(|scope| {
            scope.spawn(|| {
                // The metadata changed but the watcher cannot scan profiles.
                let failed = access.login(credentials("missing", &"0".repeat(64)));
                let valid = access.login(credentials("operator", &operator));
                let current = access.user(&existing).is_ok();
                let _ = done.send((failed, valid.is_ok(), current));
            });
            let reply = result.recv_timeout(Duration::from_secs(3));
            lock.unlock().unwrap();
            let (failed, valid, current) = reply.unwrap();
            assert_eq!(failed, Err(StatusCode::UNAUTHORIZED));
            assert!(valid && current);
        });
        Ok(())
    }

    #[test]
    fn replacing_a_profile_byte_for_byte_retires_its_key_until_restart() -> Result<()> {
        let root = tempfile::tempdir()?;
        let (access, reader, operator) = two_accounts(root.path())?;
        let cookie = sign_in(&access, "reader", &reader);
        let other = sign_in(&access, "operator", &operator);
        let file = access.saved().dir.join("reader.toml");
        let copy = root.path().join("restore");
        fs::copy(&file, &copy)?;
        fs::rename(&copy, &file)?;
        watch::poll(&access.saved().sweep);
        assert!(matches!(
            access.user(&cookie),
            Err(StatusCode::UNAUTHORIZED)
        ));
        assert_eq!(
            access.login(credentials("reader", &reader)),
            Err(StatusCode::UNAUTHORIZED)
        );
        assert!(access.user(&other).is_ok());
        Ok(())
    }
}
