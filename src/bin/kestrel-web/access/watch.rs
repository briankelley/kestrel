//! Discover locally issued accounts. The worker accepts no client names,
//! keys or paths. A quiet account directory needs no disk reads.
use super::{confirm, Active, Grant, Grants, Profile};
use anyhow::{bail, ensure, Context, Result};
use kestrel_wall::{accounts, model::Config};
use nix::{
    errno::Errno,
    sys::inotify::{AddWatchFlags as Event, InitFlags, Inotify},
};
use std::{
    fs::{File, Metadata},
    os::fd::AsRawFd,
    os::unix::fs::{MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
    sync::{mpsc, Arc, Mutex},
    time::{Duration, Instant},
};

const TICK: Duration = Duration::from_secs(1);

fn subscribe(dir: &File) -> Result<Inotify> {
    let monitor = Inotify::init(InitFlags::IN_CLOEXEC | InitFlags::IN_NONBLOCK)?;
    // Follow the process's descriptor link, never a second lookup of the
    // mutable account path. The original open already rejected symlinks.
    let pinned = format!("/proc/self/fd/{}", dir.as_raw_fd());
    monitor.add_watch(
        pinned.as_str(),
        Event::IN_ONLYDIR
            | Event::IN_MOVE
            | Event::IN_CREATE
            | Event::IN_DELETE
            | Event::IN_CLOSE_WRITE
            | Event::IN_ATTRIB
            | Event::IN_MOVE_SELF
            | Event::IN_DELETE_SELF,
    )?;
    Ok(monitor)
}

// Directory timestamps alone can miss publication and removal in one tick.
// Coalesce a bounded burst. The queue contains local changes, never requests.
fn changed(monitor: &Inotify) -> Result<bool> {
    let mut changed = false;
    for _ in 0..16 {
        let events = match monitor.read_events() {
            Err(Errno::EAGAIN) => break,
            result => result?,
        };
        let lost = Event::IN_IGNORED
            | Event::IN_UNMOUNT
            | Event::IN_Q_OVERFLOW
            | Event::IN_MOVE_SELF
            | Event::IN_DELETE_SELF;
        ensure!(
            !events.iter().any(|event| event.mask.intersects(lost)),
            "Account watch lost"
        );
        changed = true;
    }
    Ok(changed)
}

pub(super) enum Work {
    #[cfg(test)]
    Pause(mpsc::Sender<()>, mpsc::Receiver<()>),
    Check(Profile),
    Poll(mpsc::Sender<()>),
}

// The periodic poll continues even when the login failure limit is full.
// A full queue or slow disk must not leave unbounded login work waiting.
pub(super) fn poll(queue: &mpsc::SyncSender<Work>) {
    let (done, reply) = mpsc::channel();
    if queue.try_send(Work::Poll(done)).is_ok() {
        let _ = reply.recv_timeout(Duration::from_millis(200));
    }
}

#[derive(Clone, Copy, Eq, PartialEq)]
struct Stamp {
    dev: u64,
    ino: u64,
    change: (i64, i64),
}

impl Stamp {
    fn new(info: Metadata) -> Self {
        Self {
            dev: info.dev(),
            ino: info.ino(),
            change: (info.ctime(), info.ctime_nsec()),
        }
    }
}

pub(super) struct Watch {
    config: PathBuf,
    running: Config,
    dir: PathBuf,
    // Keep the original directory inode alive across rename or removal.
    _original: File,
    changes: Option<Inotify>,
    last: Stamp,
    retry_at: Option<Instant>,
}

impl Watch {
    pub(super) fn open(config: &Path, cfg: &Config) -> Result<(Self, Grants)> {
        let dir = accounts::resolved_directory(config);
        let original = File::options()
            .read(true)
            .custom_flags(nix::libc::O_DIRECTORY | nix::libc::O_NOFOLLOW)
            .open(&dir)
            .context("No readable web access directory. Use --issue first")?;
        let start = Self {
            config: config.to_owned(),
            running: cfg.clone(),
            changes: subscribe(&original).ok(),
            dir,
            last: Stamp::new(original.metadata()?),
            retry_at: None,
            _original: original,
        };
        let grants = start.read()?;
        Ok((start, grants))
    }

    fn read(&self) -> Result<Grants> {
        let mut grants = Grants::new();
        for (profile, proof) in accounts::credentials(&self.running, &self.dir)? {
            ensure!(
                profile.valid,
                "Web access profile or camera stream changed. Revoke and reissue web access"
            );
            let name = profile.username.clone();
            ensure!(
                grants.insert(name, Grant { profile, proof }).is_none(),
                "Duplicate web account"
            );
        }
        ensure!(
            Stamp::new(self.dir.symlink_metadata()?) == self.last,
            "Web access changed during scan"
        );
        Ok(grants)
    }

    fn refresh(&mut self, active: &Mutex<Active>) -> Result<()> {
        let Some(monitor) = &self.changes else {
            return Ok(());
        };
        match changed(monitor) {
            Ok(false) if self.retry_at.is_none_or(|due| Instant::now() < due) => return Ok(()),
            Err(e) => {
                self.changes = None;
                return Err(e);
            }
            Ok(_) => (),
        }
        // Reading inotify consumes the event even when a publisher still
        // holds the directory lock. Unlocking sends no new notification.
        // Retry at most once per tick until a complete snapshot publishes.
        let result = self.scan(active);
        self.retry_at = result.is_err().then(|| Instant::now() + TICK);
        result
    }

    fn scan(&mut self, active: &Mutex<Active>) -> Result<()> {
        let now = Stamp::new(self.dir.symlink_metadata()?);
        if (now.dev, now.ino) != (self.last.dev, self.last.ino) {
            self.changes = None;
            bail!("Account directory moved");
        }
        self.last = now;
        let before = Stamp::new(self.config.symlink_metadata()?);
        ensure!(
            Config::resolve(&self.config)? == self.config
                && accounts::load_resolved(&self.config)? == self.running,
            "Camera configuration changed"
        );
        let grants = self.read()?;
        ensure!(
            Stamp::new(self.config.symlink_metadata()?) == before,
            "Camera configuration changed during scan"
        );
        let retired = active
            .lock()
            .ok()
            .context("Cannot update web accounts")?
            .publish(grants)?;
        drop(retired);
        Ok(())
    }

    pub(super) fn start(mut self, state: Arc<Mutex<Active>>) -> Result<mpsc::SyncSender<Work>> {
        if self.changes.is_none() {
            eprintln!(
                "Web account notifications unavailable. Restart the companion to load new keys."
            );
        }
        // A stalled account read must not pin anonymous cursor files.
        // Keep expiry independent even when notifications are unavailable.
        let registry = Arc::downgrade(&state);
        std::thread::Builder::new()
            .name("web-session-expiry".into())
            .spawn(move || loop {
                std::thread::sleep(TICK);
                let Some(active) = registry.upgrade() else {
                    break;
                };
                let Ok(mut active) = active.lock() else { break };
                let retired = active.expired();
                drop(active);
                drop(retired);
            })?;
        let (sender, queue) = mpsc::sync_channel(1);
        std::thread::Builder::new()
            .name("web-account-watch".into())
            .spawn(move || {
                let mut next = Instant::now() + TICK;
                let mut warned = false;
                loop {
                    let work = match queue.recv_timeout(next.saturating_duration_since(Instant::now())) {
                        Ok(work) => Some(work),
                        Err(mpsc::RecvTimeoutError::Timeout) => None,
                        Err(mpsc::RecvTimeoutError::Disconnected) => break,
                    };
                    if Instant::now() >= next || matches!(work, Some(Work::Poll(_))) {
                        if self.refresh(&state).is_err() {
                            if !warned {
                                eprintln!("Could not load new web accounts. Check the camera file and access profiles, then restart the companion.");
                                warned = true;
                            }
                        } else {
                            warned = self.retry_at.is_some() && warned;
                        }
                        next = Instant::now() + TICK;
                    }
                    match work {
                        #[cfg(test)]
                        Some(Work::Pause(ready, release)) => {
                            let _ = ready.send(());
                            let _ = release.recv_timeout(Duration::from_secs(6));
                        }
                        Some(Work::Check(profile)) => { let _ = confirm(&self.dir, &state, &profile); }
                        Some(Work::Poll(done)) => { let _ = done.send(()); }
                        None => (),
                    }
                }
            })?;
        Ok(sender)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn subscription_follows_the_open_directory_during_a_parent_swap() -> Result<()> {
        let root = tempfile::tempdir()?;
        let parent = root.path().join("profile");
        let dir = parent.join("accounts");
        fs::create_dir_all(&dir)?;
        let opened = File::open(&dir)?;
        let original = root.path().join("original");
        fs::rename(&parent, &original)?;
        fs::create_dir_all(&dir)?;
        let monitor = subscribe(&opened)?;
        let replacement = root.path().join("replacement");
        fs::rename(&parent, &replacement)?;
        fs::rename(&original, &parent)?;
        assert!(Stamp::new(opened.metadata()?) == Stamp::new(dir.symlink_metadata()?));
        fs::write(dir.join("first"), "dummy")?;
        assert!(changed(&monitor)?);
        fs::write(replacement.join("accounts/other"), "dummy")?;
        assert!(!changed(&monitor)?);
        Ok(())
    }

    #[test]
    fn unchanged_directories_skip_scans_and_failed_snapshots_never_publish() -> Result<()> {
        let root = tempfile::tempdir()?;
        let file = root.path().join("cameras.toml");
        let source = "[[camera]]\nid='a'\nname='A'\ncodec='h264'\nurl='rtsps://127.0.0.1/a'\n";
        fs::write(&file, source)?;
        let cfg = Config::load(&file)?;
        let dir = accounts::resolved_directory(&file);
        let add = |name: &str| {
            accounts::issue(
                &cfg,
                &dir,
                name,
                &root.path().join(name),
                &["a".into(), "".into(), "".into()],
            )
        };
        add("first")?;
        let (mut watch, grants) = Watch::open(&file, &cfg)?;
        let active = Mutex::new(Active::default());
        active.lock().unwrap().publish(grants)?;
        fs::write(&file, "corrupt")?;
        // No changed account directory means no camera-file read.
        watch.refresh(&active)?;
        add("next")?;
        assert!(watch.refresh(&active).is_err());
        watch.refresh(&active)?;
        assert_eq!(active.lock().unwrap().users.len(), 1);
        fs::write(&file, source)?;
        let bad = dir.join("invalid.toml");
        fs::copy(dir.join("first.toml"), &bad)?;
        assert!(watch.refresh(&active).is_err());
        // Immediate polls during backoff do not rescan a damaged generation.
        watch.refresh(&active)?;
        assert_eq!(active.lock().unwrap().users.len(), 1);
        watch.retry_at = Some(Instant::now());
        assert!(watch.refresh(&active).is_err());
        assert_eq!(active.lock().unwrap().users.len(), 1);
        fs::remove_file(bad)?;
        watch.refresh(&active)?;
        assert_eq!(active.lock().unwrap().users.len(), 2);
        add("released")?;
        let lock = File::open(&dir)?;
        lock.lock()?;
        assert!(watch.refresh(&active).is_err());
        lock.unlock()?;
        assert!(!changed(watch.changes.as_ref().unwrap())?);
        watch.refresh(&active)?;
        assert_eq!(active.lock().unwrap().users.len(), 2);
        watch.retry_at = Some(Instant::now());
        watch.refresh(&active)?;
        assert_eq!(active.lock().unwrap().users.len(), 3);
        assert!(watch.retry_at.is_none());
        // Watch exhaustion retains the startup policy. No new grants and
        // every existing profile still has its independent revocation check.
        watch.changes = None;
        add("third")?;
        watch.refresh(&active)?;
        let first = active.lock().unwrap().users["first"].profile.clone();
        assert_eq!(active.lock().unwrap().users.len(), 3);
        accounts::revoke(&dir, "first")?;
        assert!(!confirm(&dir, &active, &first).unwrap());
        assert_eq!(active.lock().unwrap().users.len(), 2);
        Ok(())
    }
}
