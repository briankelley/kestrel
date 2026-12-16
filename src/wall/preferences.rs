//! Save committed wall preferences on change. A scheduled reboot can end a
//! desktop session without ever delivering the window's normal close event.
use super::Wall;
use crate::monitor::{AlertHours, Monitor, NotificationEdits, Notifications};
use anyhow::{ensure, Context, Result};
use std::{
    cell::RefCell,
    fs::{File, OpenOptions},
    io::{ErrorKind, Read, Write},
    os::unix::fs::{MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
    rc::Rc,
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc::{self, Receiver, SyncSender},
        Arc, Mutex, Weak,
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
    #[serde(default, skip_serializing_if = "Notifications::unchanged")]
    notifications: Notifications,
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
        let _guard = crate::desktop_io::DirectoryLock::acquire(&dir)?;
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

#[derive(Clone, Copy, Default, PartialEq)]
pub(super) struct WallEdits {
    pub labels: bool,
    pub layout: bool,
    pub order: bool,
}

#[derive(Default, PartialEq)]
struct Edits {
    wall: WallEdits,
    alerts: Vec<String>,
    hours: bool,
    notifications: NotificationEdits,
}

impl Edits {
    fn take(wall: &Wall, monitor: Option<&Monitor>) -> Self {
        let (alerts, hours) = monitor.map(Monitor::take_edits).unwrap_or_default();
        Self {
            wall: wall.edited.take(),
            alerts,
            hours,
            notifications: monitor
                .map(Monitor::take_notification_edits)
                .unwrap_or_default(),
        }
    }
}

impl ViewSettings {
    // A click made during the read wins over the corresponding saved
    // value. Other settings can still be restored independently.
    fn preserve_changes(&mut self, before: &Self, now: &Self, edits: &Edits) {
        if edits.wall.labels || before.labels != now.labels {
            self.labels = now.labels;
        }
        if edits.wall.layout || before.balanced != now.balanced {
            self.balanced = now.balanced;
        }
        if !edits.alerts.is_empty() || before.alerts != now.alerts {
            self.alerts.retain(|key| {
                now.alerts.contains(key)
                    || (!before.alerts.contains(key) && !edits.alerts.contains(key))
            });
            for key in &now.alerts {
                if (!before.alerts.contains(key) || edits.alerts.contains(key))
                    && !self.alerts.contains(key)
                {
                    self.alerts.push(key.clone());
                }
            }
        }
        if edits.hours || before.alert_hours != now.alert_hours {
            self.alert_hours = now.alert_hours;
        }
        self.notifications.preserve_changes(
            before.notifications,
            now.notifications,
            edits.notifications,
        );
        if edits.wall.order || before.order != now.order {
            self.order.clone_from(&now.order);
        }
    }

    fn apply(&self, wall: &Wall, monitor: Option<&Monitor>, edits: &Edits) {
        wall.restore_order(&self.order);
        if let Some(m) = monitor {
            m.restore(
                &self.alerts,
                (!edits.hours).then_some(self.alert_hours),
                self.notifications,
            );
        }
        wall.restore_layout(self.balanced);
        if wall.labels.get() != self.labels {
            wall.toggle_labels();
        }
    }

    fn capture(wall: &Wall, monitor: Option<&Monitor>, previous: Option<&Self>) -> Self {
        // The grid omits absent cameras and only ten-camera walls expose the
        // layout choice. Keep the stored values across unrelated edits until
        // the operator explicitly commits a replacement.
        Self {
            balanced: wall
                .layout_choice()
                .unwrap_or_else(|| previous.is_some_and(|p| p.balanced)),
            labels: wall.labels.get(),
            order: match previous {
                Some(p) if !wall.edited.get().order => p.order.clone(),
                _ => wall.saved_order(),
            },
            alerts: {
                let saved = previous.map_or(&[][..], |p| p.alerts.as_slice());
                monitor.map_or_else(|| saved.to_vec(), |m| m.enabled(saved))
            },
            notifications: monitor
                .and_then(Monitor::notifications)
                .or_else(|| previous.map(|p| p.notifications))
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
    latest: Weak<Mutex<Pending>>,
    unsaved: Arc<AtomicBool>,
}

#[derive(Default)]
struct Pending {
    view: Option<ViewSettings>,
    flush: Option<mpsc::Sender<bool>>,
}

fn write_pending(
    pending: Receiver<()>,
    latest: &Mutex<Pending>,
    unsaved: &AtomicBool,
    mut write: impl FnMut(&ViewSettings) -> Result<()>,
) -> bool {
    let mut retry = None;
    let mut waiting = None;
    loop {
        let closing = if retry.is_some() {
            matches!(
                pending.recv_timeout(Duration::from_secs(3)),
                Err(mpsc::RecvTimeoutError::Disconnected)
            )
        } else {
            pending.recv().is_err()
        };
        // A newer edit supersedes a failed snapshot. Never hold the lock
        // while touching the filesystem or waiting for another viewer.
        let Pending { view, flush } = std::mem::take(&mut *latest.lock().unwrap());
        // A retryable error leaves the current close request pending. A
        // new request can replace one the operator already cancelled.
        waiting = flush.or(waiting);
        let next = view.or(retry.take());
        if let Some(view) = next {
            let result = write(&view);
            unsaved.store(result.is_err(), Ordering::Relaxed);
            if let Err(err) = result {
                // Conflicts and invalid data require reopening the profile.
                // A retry must use the same Store, retaining its prior value.
                if closing || !(err.is::<std::io::Error>() || err.is::<tempfile::PersistError>()) {
                    if let Some(reply) = waiting {
                        let _ = reply.send(false);
                    }
                    return false;
                }
                retry = Some(view);
                continue;
            }
        }
        if let Some(reply) = waiting.take() {
            let _ = reply.send(true);
        }
        if closing {
            return true;
        }
    }
}

impl Preferences {
    pub fn restore(
        path: PathBuf,
        wall: Rc<Wall>,
        monitor: Option<Rc<RefCell<Monitor>>>,
        samples: bool,
        done: impl FnOnce(Result<Option<Self>>) + 'static,
    ) {
        Edits::take(&wall, monitor.as_ref().map(|m| m.borrow()).as_deref());
        let before =
            ViewSettings::capture(&wall, monitor.as_ref().map(|m| m.borrow()).as_deref(), None);
        glib::MainContext::ref_thread_default().spawn_local(async move {
            let task = gtk::gio::spawn_blocking(move || Store::open(path));
            let opened = glib::future_with_timeout(Duration::from_secs(5), task).await;
            let apply = || -> Result<Option<Self>> {
                let (store, previous) = opened
                    .context("View settings timed out")?
                    .map_err(|_| anyhow::anyhow!("Cannot open view settings"))??;
                let status = monitor.as_ref().map(|m| m.borrow());
                let now = ViewSettings::capture(&wall, status.as_deref(), None);
                let edits = Edits::take(&wall, status.as_deref());
                // Keep an early Arrange commit visible to the first autosave.
                wall.edited.set(edits.wall);
                if let Some(mut view) = previous.clone() {
                    view.preserve_changes(&before, &now, &edits);
                    view.apply(&wall, status.as_deref(), &edits);
                }
                if samples {
                    return Ok(None);
                }
                let last = previous.unwrap_or(before);
                Ok(Some(Self::writer(store, last)?))
            };
            done(apply());
        });
    }

    fn writer(mut store: Store, last: ViewSettings) -> Result<Self> {
        // Only the worker owns the queue. A failed worker disconnects
        // outstanding flush receivers even if the wall stays open.
        let current = Arc::new(Mutex::new(Pending::default()));
        let latest = Arc::downgrade(&current);
        let (changes, pending) = mpsc::sync_channel(1);
        let unsaved = Arc::new(AtomicBool::new(false));
        let failed = unsaved.clone();
        std::thread::Builder::new()
            .name("wall-preferences".into())
            .spawn(move || {
                write_pending(pending, &current, &failed, |view| store.write(view));
            })?;
        Ok(Self {
            last,
            changes,
            latest,
            unsaved,
        })
    }

    pub fn update(&mut self, wall: &Wall, monitor: Option<&Monitor>) -> bool {
        self.submit(ViewSettings::capture(wall, monitor, Some(&self.last)))
    }

    fn submit(&mut self, view: ViewSettings) -> bool {
        let Some(latest) = self.latest.upgrade() else {
            return false;
        };
        if view != self.last {
            latest.lock().unwrap().view = Some(view.clone());
            self.last = view;
            // A queued wakeup always reads the latest snapshot.
            if matches!(
                self.changes.try_send(()),
                Err(mpsc::TrySendError::Disconnected(_))
            ) {
                return false;
            }
        }
        !self.unsaved.load(Ordering::Relaxed)
    }

    pub fn finish(&mut self, wall: &Wall, monitor: Option<&Monitor>, send: mpsc::Sender<bool>) {
        self.update(wall, monitor);
        self.flush_to(send);
    }

    // Wake any delayed retry immediately. Cancelling a close drops only
    // the response, preserving the writer's conflict checks and next edits.
    fn flush_to(&self, send: mpsc::Sender<bool>) {
        if let Some(latest) = self.latest.upgrade() {
            latest.lock().unwrap().flush = Some(send);
            let _ = self.changes.try_send(());
        }
    }

    #[cfg(test)]
    fn flush(&self) -> Receiver<bool> {
        let (send, receive) = mpsc::channel();
        self.flush_to(send);
        receive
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

    #[test]
    fn desktop_alerts_are_opt_in_and_malformed_values_do_not_break_existing_preferences() {
        let base = "balanced=true\nlabels=false\nalerts=['gate']\n";
        for extra in [
            "",
            "notifications=true",
            "[notifications]\nenabled=true",
            "[notifications]\nenabled=true\nsound=true\nrepeat_seconds=0",
        ] {
            let view: ViewSettings = toml::from_str(&format!("{base}{extra}")).unwrap();
            assert!(view.notifications.unchanged());
            assert!(view.balanced && !view.labels);
            assert_eq!(view.alerts, ["gate"]);
            assert!(!toml::to_string(&view).unwrap().contains("notifications"));
        }
        for seconds in [30, 60, 300, 900] {
            let extra =
                format!("[notifications]\nenabled=true\nsound=false\nrepeat_seconds={seconds}");
            let view: ViewSettings = toml::from_str(&format!("{base}{extra}")).unwrap();
            assert!(!view.notifications.unchanged());
            let saved = toml::to_string(&view).unwrap();
            assert!(saved.contains("enabled = true"));
            assert!(saved.contains(&format!("repeat_seconds = {seconds}")));
            assert!(view == toml::from_str::<ViewSettings>(&saved).unwrap());
        }
    }

    #[test]
    fn removing_only_the_notification_table_restores_legacy_alert_settings() -> Result<()> {
        let base = "balanced=true\nlabels=false\nalerts=['gate']\nalert_hours='22:30-07:15'\n";
        let previous: ViewSettings = toml::from_str(base)?;
        let current: ViewSettings = toml::from_str(&format!(
            "{base}[notifications]\nenabled=true\nsound=true\nrepeat_seconds=30"
        ))?;
        let saved = toml::to_string(&current)?;
        let (legacy, _) = saved
            .split_once("[notifications]")
            .context("Missing notification table")?;
        assert!(toml::from_str::<ViewSettings>(legacy)? == previous);
        Ok(())
    }

    fn settings() -> ViewSettings {
        toml::from_str("balanced = true\nlabels = false\norder = ['side','porch']").unwrap()
    }

    #[test]
    #[ignore = "requires a disposable GTK display"]
    fn label_saves_keep_hidden_cameras_and_layout_until_an_explicit_arrangement() -> Result<()> {
        use crate::{model::Config, widgets::row, Screen, ScreenMode};
        use gtk::prelude::*;
        gtk::init()?;
        for early_swap in [false, true] {
            let dir = tempfile::tempdir()?;
            let path = dir.path().join("view.toml");
            let mut original = settings();
            original.order = ["missing", "gate", "garage"].map(String::from).into();
            let mut cfg = Config::parse(include_str!("../../cameras.example.toml"))?;
            cfg.motion_only = true;
            let profile = dir.path().join("test.toml");
            let key = kestrel_wall::zones::camera_path_resolved(&profile, &cfg.camera[0]);
            original.alerts = vec![
                "missing".into(),
                key.file_stem().unwrap().to_string_lossy().into_owned(),
            ];
            Store::open(path.clone())?.0.write(&original)?;
            let monitor = Rc::new(RefCell::new(Monitor::new(&profile, &cfg, true)));
            let screen = Rc::new(Screen {
                window: gtk::Window::new(gtk::WindowType::Toplevel),
                top: row(0),
                bottom: row(0),
                button: gtk::Button::new(),
                mode: std::cell::Cell::new(ScreenMode::Window),
            });
            let window = screen.window.clone();
            let wall = Wall::new(
                Rc::new(cfg),
                vec![None, None],
                screen,
                dir.path().join("test.toml"),
            );
            window.add(&wall.view);
            window.show_all();
            let swap = |apply| {
                wall.begin_arrange();
                assert!(wall.arranging());
                wall.pick_tile(0);
                wall.pick_tile(1);
                wall.finish_arrange(apply);
            };
            let (send, restored) = tokio::sync::oneshot::channel();
            Preferences::restore(
                path.clone(),
                wall.clone(),
                Some(monitor.clone()),
                false,
                move |settings| {
                    let _ = send.send(settings);
                },
            );
            if early_swap {
                swap(true);
            }
            let mut writer = glib::MainContext::default().block_on(restored)??.unwrap();
            let mut save = || -> Result<ViewSettings> {
                assert!(writer.update(&wall, Some(&monitor.borrow())));
                assert!(writer.flush().recv_timeout(Duration::from_secs(3))?);
                Ok(Store::open(path.clone())?.1.unwrap())
            };
            assert_eq!(save()?.alerts, original.alerts);
            // Clearing a visible alert must not clear a temporarily absent one.
            monitor
                .borrow()
                .restore(&[], None, Notifications::default());
            assert_eq!(save()?.alerts, ["missing"]);
            if !early_swap {
                swap(false);
                wall.toggle_labels();
                let saved = save()?;
                assert!(saved.labels);
                assert_eq!(saved.order, original.order);
                assert_eq!(saved.alerts, ["missing"]);
                assert!(saved.balanced);
                swap(true);
            }
            let saved = save()?;
            assert_eq!(saved.order, ["garage", "gate"]);
            assert!(saved.balanced);
            swap(true);
            assert!(save()?.order.is_empty());
        }
        Ok(())
    }

    #[test]
    fn delayed_view_read_preserves_new_choices_and_restores_untouched_fields() {
        let before = settings();
        let mut now = before.clone();
        now.labels = !before.labels;
        now.order.reverse();
        let mut saved = before.clone();
        saved.balanced = !before.balanced;
        saved.preserve_changes(&before, &now, &Edits::default());
        assert_eq!(saved.labels, now.labels);
        assert_eq!(saved.order, now.order);
        assert_ne!(saved.balanced, before.balanced);

        let options = |enabled: bool, sound: bool, seconds: u64| {
            toml::from_str::<Notifications>(&format!(
                "enabled={enabled}\nsound={sound}\nrepeat_seconds={seconds}"
            ))
            .unwrap()
        };
        for (current, stored, expected) in [
            (
                options(true, false, 60),
                options(false, true, 300),
                options(true, true, 300),
            ),
            (
                options(false, true, 60),
                options(true, false, 300),
                options(true, true, 300),
            ),
            (
                options(false, false, 900),
                options(true, true, 30),
                options(true, true, 900),
            ),
            (
                before.notifications,
                options(true, true, 30),
                options(true, true, 30),
            ),
        ] {
            now.notifications = current;
            saved.notifications = stored;
            saved.preserve_changes(&before, &now, &Edits::default());
            assert_eq!(saved.notifications, expected);
        }
    }

    #[test]
    fn explicit_notification_opt_out_survives_a_delayed_startup_read() {
        let before = settings();
        let choices = |enabled: bool, sound: bool, seconds: u64| {
            toml::from_str::<Notifications>(&format!(
                "enabled={enabled}\nsound={sound}\nrepeat_seconds={seconds}"
            ))
            .unwrap()
        };
        // Every edited option was changed and then returned to its initial
        // value. Restore unrelated saved choices independently.
        for (enabled, sound, repeat) in [
            (true, false, false),
            (false, true, true),
            (true, true, true),
        ] {
            let edits = Edits {
                notifications: NotificationEdits {
                    enabled,
                    sound,
                    repeat,
                },
                ..Edits::default()
            };
            let mut saved = before.clone();
            saved.notifications = choices(true, true, 900);
            saved.preserve_changes(&before, &before, &edits);
            assert_eq!(
                saved.notifications,
                choices(!enabled, !sound, if repeat { 60 } else { 900 })
            );
        }
    }

    #[test]
    fn explicit_choices_can_return_to_their_starting_value_during_restore() {
        let before = settings();
        let mut saved = before.clone();
        saved.labels = !before.labels;
        saved.balanced = !before.balanced;
        saved.order.reverse();
        saved.alerts = vec!["barn".into(), "porch".into()];
        saved.alert_hours = AlertHours::from(toml::Value::String("22:00-07:00".into()));
        let edits = Edits {
            wall: WallEdits {
                layout: true,
                labels: true,
                order: true,
            },
            alerts: vec!["barn".into()],
            hours: true,
            notifications: NotificationEdits::default(),
        };
        saved.preserve_changes(&before, &before, &edits);
        assert_eq!(saved.alerts, ["porch"]);
        assert_eq!(saved.labels, before.labels);
        assert_eq!(saved.balanced, before.balanced);
        assert_eq!(saved.order, before.order);
        assert!(saved.alert_hours.always());
    }

    #[test]
    fn edits_during_restore_merge_alerts_per_camera() {
        let mut before = settings();
        before.alerts = vec!["porch".into()];
        let mut now = before.clone();
        now.alerts = vec!["gate".into()];
        let mut saved = before.clone();
        saved.alerts.push("barn".into());
        saved.preserve_changes(&before, &now, &Edits::default());
        assert_eq!(saved.alerts, ["barn", "gate"]);
        saved.preserve_changes(&before, &now, &Edits::default());
        assert_eq!(saved.alerts, ["barn", "gate"]);
    }

    #[test]
    fn close_stays_pending_while_another_viewer_holds_the_directory_lock() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let path = temp.path().join("view.toml");
        let lock = File::open(temp.path())?;
        let guard = crate::desktop_io::DirectoryLock::acquire(&lock)?;
        let _inherited = lock.try_clone()?;
        let (store, _) = Store::open(path.clone())?;
        let mut prefs = Preferences::writer(store, settings())?;
        let mut view = settings();
        view.labels = !view.labels;
        assert!(prefs.submit(view.clone()));
        let finished = prefs.flush();
        assert!(matches!(
            finished.try_recv(),
            Err(mpsc::TryRecvError::Empty)
        ));
        assert!(!path.exists());
        drop(guard);
        drop(lock);
        assert!(finished.recv_timeout(Duration::from_secs(3))?);
        assert!(Store::open(path.clone())?.1 == Some(view.clone()));
        view.balanced = !view.balanced;
        assert!(prefs.submit(view.clone()));
        assert!(prefs.flush().recv_timeout(Duration::from_secs(3))?);
        assert!(Store::open(path)?.1 == Some(view));
        Ok(())
    }

    #[test]
    fn closing_retries_the_latest_snapshot_without_overwriting_another_viewer() -> Result<()> {
        for (replace, conflict) in [(false, false), (true, false), (true, true)] {
            let temp = tempfile::tempdir()?;
            let path = temp.path().join("view.toml");
            let (mut store, _) = Store::open(path.clone())?;
            let mut newer = settings();
            newer.labels = replace;
            let (reply, finished) = mpsc::channel();
            let latest = Mutex::new(Pending {
                view: Some(settings()),
                flush: Some(reply),
            });
            let failed = AtomicBool::new(false);
            let (changes, pending) = mpsc::sync_channel(1);
            changes.send(())?;
            drop(changes);
            let mut attempts = 0;
            let success = write_pending(pending, &latest, &failed, |view| {
                attempts += 1;
                if attempts == 1 {
                    if replace {
                        latest.lock().unwrap().view = Some(newer.clone());
                    }
                    if conflict {
                        std::fs::write(&path, "external")?;
                    }
                    return Err(std::io::Error::other("temporary failure").into());
                }
                assert!(matches!(
                    finished.try_recv(),
                    Err(mpsc::TryRecvError::Empty)
                ));
                assert!(failed.load(Ordering::Relaxed));
                store.write(view)
            });
            assert_eq!(attempts, 2);
            assert_eq!(success, !conflict);
            assert_eq!(finished.recv()?, !conflict);
            assert_eq!(failed.load(Ordering::Relaxed), conflict);
            if conflict {
                assert_eq!(std::fs::read_to_string(path)?, "external");
            } else {
                assert!(Store::open(path)?.1 == Some(newer));
            }
        }
        Ok(())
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
