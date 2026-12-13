//! Save committed wall preferences on change. A scheduled reboot can end a
//! desktop session without ever delivering the window's normal close event.
use super::Wall;
use crate::monitor::{AlertHours, Monitor};
use anyhow::{ensure, Context, Result};
use std::{
    fs::{File, OpenOptions},
    io::{ErrorKind, Read, Write},
    os::unix::fs::{MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
    sync::{
        mpsc::{self, Receiver, SyncSender},
        Arc, Mutex,
    },
    time::Duration,
};

const MAX_BYTES: u64 = 256 * 1024;

#[derive(serde::Deserialize, serde::Serialize, Clone, PartialEq)]
#[serde(deny_unknown_fields)]
struct ViewSettings {
    balanced: bool,
    labels: bool,
    #[serde(default)]
    alerts: Vec<String>,
    #[serde(default, skip_serializing_if = "AlertHours::always")]
    alert_hours: AlertHours,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    order: Vec<String>,
}

fn read(path: &Path) -> Result<Option<String>> {
    let file = match OpenOptions::new()
        .read(true)
        .custom_flags(nix::libc::O_NOFOLLOW | nix::libc::O_NONBLOCK)
        .open(path)
    {
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
        file => file?,
    };
    let info = file.metadata()?;
    ensure!(
        info.is_file()
            && info.uid() == nix::unistd::geteuid().as_raw()
            && info.nlink() == 1
            && info.len() <= MAX_BYTES,
        "Expected a private display preferences file"
    );
    let mut data = String::new();
    file.take(MAX_BYTES + 1).read_to_string(&mut data)?;
    ensure!(data.len() as u64 <= MAX_BYTES, "Oversized preferences");
    Ok(Some(data))
}

struct Store {
    path: PathBuf,
    previous: Option<String>,
}

impl Store {
    fn open(path: PathBuf) -> Result<(Self, Option<ViewSettings>)> {
        let previous = read(&path)?;
        let settings = previous.as_deref().map(toml::from_str).transpose()?;
        Ok((Self { path, previous }, settings))
    }

    fn write(&mut self, view: &ViewSettings) -> Result<()> {
        let data = toml::to_string(view)?;
        ensure!(data.len() as u64 <= MAX_BYTES, "Oversized preferences");
        let parent = self.path.parent().context("Missing preferences folder")?;
        let mut file = tempfile::NamedTempFile::new_in(parent)?;
        file.write_all(data.as_bytes())?;
        file.as_file().sync_all()?;
        // Lock the directory only for the comparison and rename. The file
        // itself changes inode on each save. Another viewer may also be open.
        let dir = File::open(parent)?;
        fs2::FileExt::lock_exclusive(&dir)?;
        ensure!(read(&self.path)? == self.previous, "Preferences changed");
        if self.previous.is_some() {
            file.persist(&self.path)?;
        } else {
            file.persist_noclobber(&self.path)?;
        }
        self.previous = Some(data);
        dir.sync_all()?;
        Ok(())
    }
}

impl ViewSettings {
    fn apply(&self, wall: &Wall, monitor: Option<&Monitor>) {
        wall.restore_order(&self.order);
        if let Some(m) = monitor {
            m.restore(&self.alerts, self.alert_hours);
        }
        if wall.balanced.get() != self.balanced {
            wall.toggle_layout();
        }
        if wall.labels.get() != self.labels {
            wall.toggle_labels();
        }
    }

    fn capture(wall: &Wall, monitor: Option<&Monitor>, previous: Option<&Self>) -> Self {
        Self {
            balanced: wall.balanced.get(),
            labels: wall.labels.get(),
            order: wall.saved_order(),
            alerts: monitor
                .map(Monitor::enabled)
                .or_else(|| previous.map(|p| p.alerts.clone()))
                .unwrap_or_default(),
            alert_hours: monitor
                .and_then(Monitor::alert_hours)
                .or_else(|| previous.map(|p| p.alert_hours))
                .unwrap_or_default(),
        }
    }
}

// One pending snapshot and a single serial writer. The GTK heartbeat never
// reads a file, waits for fsync or commits a tile arrangement being edited.
pub struct Preferences {
    last: ViewSettings,
    changes: SyncSender<()>,
    latest: Arc<Mutex<Option<ViewSettings>>>,
    finished: Receiver<bool>,
}

impl Preferences {
    pub fn restore(
        path: PathBuf,
        wall: &Wall,
        monitor: Option<&Monitor>,
        samples: bool,
    ) -> Result<Option<Self>> {
        let (mut store, previous) = Store::open(path)?;
        if let Some(view) = &previous {
            view.apply(wall, monitor);
        }
        if samples {
            return Ok(None);
        }
        let last = ViewSettings::capture(wall, monitor, previous.as_ref());
        let latest = Arc::new(Mutex::new(None));
        let current = latest.clone();
        let (changes, pending) = mpsc::sync_channel(1);
        let (done, finished) = mpsc::channel();
        std::thread::Builder::new()
            .name("wall-preferences".into())
            .spawn(move || {
                let ok = pending.into_iter().all(|()| {
                    let snapshot = current.lock().unwrap().take();
                    snapshot.is_none_or(|view| store.write(&view).is_ok())
                });
                let _ = done.send(ok);
            })?;
        Ok(Some(Self {
            last,
            changes,
            latest,
            finished,
        }))
    }

    pub fn update(&mut self, wall: &Wall, monitor: Option<&Monitor>) -> bool {
        if !matches!(self.finished.try_recv(), Err(mpsc::TryRecvError::Empty)) {
            return false;
        }
        let view = ViewSettings::capture(wall, monitor, Some(&self.last));
        if view != self.last {
            *self.latest.lock().unwrap() = Some(view.clone());
            self.last = view;
            // A queued wakeup always reads the latest snapshot.
            if matches!(
                self.changes.try_send(()),
                Err(mpsc::TrySendError::Disconnected(_))
            ) {
                return false;
            }
        }
        true
    }

    pub fn finish(mut self, wall: &Wall, monitor: Option<&Monitor>) -> bool {
        if !self.update(wall, monitor) {
            return false;
        }
        drop(self.changes);
        matches!(self.finished.recv_timeout(Duration::from_secs(1)), Ok(true))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn invalid_alert_hours_leave_the_existing_wall_settings_intact() {
        let base = "balanced=true\nlabels=false\nalerts=['gate']\norder=['b','a']\n";
        for extra in [
            "",
            "alert_hours = '00:00-00:00'",
            "alert_hours = '25:00-07:00'",
            "alert_hours = false",
            "alert_hours = [1, 2]",
        ] {
            let view: ViewSettings = toml::from_str(&format!("{base}{extra}")).unwrap();
            assert!(view.alert_hours.always());
            assert!(view.balanced && !view.labels);
            assert_eq!(view.alerts, ["gate"]);
            assert_eq!(view.order, ["b", "a"]);
            assert!(!toml::to_string(&view).unwrap().contains("alert_hours"));
        }
        let view: ViewSettings =
            toml::from_str(&format!("{base}alert_hours = '22:30-07:15'")).unwrap();
        let saved = toml::to_string(&view).unwrap();
        assert!(saved.contains("22:30-07:15"));
        assert!(view == toml::from_str::<ViewSettings>(&saved).unwrap());
    }

    fn settings() -> ViewSettings {
        toml::from_str("balanced = true\nlabels = false\norder = ['side','porch']").unwrap()
    }

    #[test]
    fn autosave_is_atomic_private_and_leaves_concurrent_changes_intact() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let path = temp.path().join("view.toml");
        let (mut first, _) = Store::open(path.clone())?;
        let (mut second, _) = Store::open(path.clone())?;
        let mut settings = settings();
        first.write(&settings)?;
        assert_eq!(path.metadata()?.mode() & 0o777, 0o600);
        assert!(Store::open(path.clone())?.1 == Some(settings.clone()));
        settings.labels = true;
        assert!(second.write(&settings).is_err());
        first.write(&settings)?;
        assert!(Store::open(path.clone())?.1 == Some(settings.clone()));
        std::fs::write(&path, "external")?;
        assert!(first.write(&settings).is_err());
        assert_eq!(std::fs::read_to_string(&path)?, "external");
        assert_eq!(std::fs::read_dir(temp.path())?.count(), 1);
        Ok(())
    }

    #[test]
    fn autosave_refuses_broken_future_oversized_or_linked_preferences() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let path = temp.path().join("view.toml");
        let valid = toml::to_string(&settings())?;
        for text in [
            "[".into(),
            format!("{valid}future = 42"),
            " ".repeat(MAX_BYTES as usize + 1),
        ] {
            std::fs::write(&path, text)?;
            assert!(Store::open(path.clone()).is_err());
        }
        std::fs::write(&path, valid)?;
        let link = temp.path().join("link");
        std::os::unix::fs::symlink(&path, &link)?;
        assert!(Store::open(link).is_err());
        std::fs::hard_link(&path, temp.path().join("alias"))?;
        assert!(Store::open(path).is_err());
        Ok(())
    }
    #[test]
    fn older_view_settings_remain_compatible() {
        let view: ViewSettings =
            toml::from_str("balanced=true\nlabels=false\nalerts=['gate']").unwrap();
        assert!(view.order.is_empty());
        assert_eq!(view.alerts, ["gate"]);
    }
}
