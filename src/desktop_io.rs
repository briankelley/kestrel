//! Filesystem jobs for the viewer. Cancelling a read drops its reply, but
//! a blocked syscall keeps its slot. Confirmed writes stay tracked until
//! their GTK callback has either shown the result or handed it to shutdown.
use anyhow::{Context, Result};
use gtk::{prelude::*, Dialog, Window};
use std::{
    cell::{Cell, RefCell},
    collections::HashSet,
    rc::Rc,
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc::{self, Receiver, RecvTimeoutError, TryRecvError},
        Arc,
    },
    time::{Duration, Instant},
};
use tokio::sync::Semaphore;

/// Release the advisory lock on every return, even if a helper forked
/// during the write still holds the same file description until exec.
pub(crate) struct DirectoryLock<'a>(&'a std::fs::File);

impl<'a> DirectoryLock<'a> {
    pub(crate) fn try_acquire(dir: &'a std::fs::File) -> std::io::Result<Self> {
        fs2::FileExt::try_lock_exclusive(dir)?;
        Ok(Self(dir))
    }

    pub(crate) fn acquire(dir: &'a std::fs::File) -> std::io::Result<Self> {
        fs2::FileExt::lock_exclusive(dir)?;
        Ok(Self(dir))
    }
}

impl Drop for DirectoryLock<'_> {
    fn drop(&mut self) {
        let _ = fs2::FileExt::unlock(self.0);
    }
}

static READS: Semaphore = Semaphore::const_new(4);
static WRITES: Semaphore = Semaphore::const_new(2);

async fn run<T: Send + 'static>(
    slots: &'static Semaphore,
    work: impl FnOnce() -> Result<T> + Send + 'static,
) -> Result<T> {
    let slot = slots
        .try_acquire()
        .context("Settings are busy. Try again shortly.")?;
    let (send, result) = tokio::sync::oneshot::channel();
    std::thread::Builder::new()
        .name("desktop-settings".into())
        .spawn(move || {
            let value = work();
            drop(slot);
            let _ = send.send(value);
        })?;
    result
        .await
        .context("Settings operation was interrupted.")?
}

pub fn read<T: Send + 'static>(
    work: impl FnOnce() -> Result<T> + Send + 'static,
    done: impl FnOnce(Result<T>) + 'static,
) -> glib::JoinHandle<()> {
    glib::MainContext::ref_thread_default().spawn_local(async move {
        done(run(&READS, work).await);
    })
}

#[derive(Hash, Eq, PartialEq, Debug)]
pub enum Setting {
    Profile,
    Camera(String, kestrel_wall::inventory::isapi::controls::Section),
    Recording,
    Detection(u32),
    MotionPause,
    Bookmarks,
    Login,
    Zones(std::path::PathBuf),
}

#[derive(Default)]
struct Saves {
    pending: usize,
    unseen: HashSet<Setting>,
    profile_revision: u64,
    closing: bool,
    camera: Option<CameraSave>,
}

// One PUT and four readback calls each have a four-second transfer
// timeout. Leave some margin for process startup and local checks, but a
// stalled filesystem or transport must not hold the viewer indefinitely.
const CAMERA_GRACE: Duration = Duration::from_secs(24);

struct CameraSave {
    available: Arc<AtomicBool>,
    finished: Receiver<()>,
    deadline: Option<Instant>,
}

impl CameraSave {
    fn exit(&mut self, now: Instant) {
        // Exactly one side wins. Once dispatch wins, the worker owns the
        // per-device reservation through transport and readback.
        if !self.available.swap(false, Ordering::AcqRel) {
            self.deadline = Some(now + CAMERA_GRACE);
        }
    }

    fn drain(self) -> bool {
        let Some(until) = self.deadline else {
            return true;
        };
        !matches!(
            self.finished
                .recv_timeout(until.saturating_duration_since(Instant::now())),
            Err(RecvTimeoutError::Timeout)
        )
    }
}

// Called after the wall, browser session and any cleanup UI have closed.
// The worker signals directly, without requiring another GTK callback.
pub fn finish_camera() {
    let camera = SAVES.with_borrow_mut(|state| state.camera.take());
    if camera.is_some_and(|pending| !pending.drain()) {
        eprintln!("Camera save still unconfirmed. Wait for the camera to settle and verify its settings before editing again.");
    }
}

thread_local! {
    static SAVES: RefCell<Saves> = RefCell::default();
}

pub enum Outcome {
    Saved,
    // The editor verified that another file replaced the publication.
    ConflictShown,
    // Seeing a sync failure does not settle it. Keep warning at shutdown.
    CheckRequired,
    WarningShown,
    WarningUnseen,
}

impl Saves {
    fn complete(&mut self, setting: Setting, result: Outcome) {
        self.pending -= 1;
        self.record(setting, result);
    }

    fn record(&mut self, setting: Setting, result: Outcome) {
        if matches!(setting, Setting::Profile | Setting::Recording) {
            self.profile_revision = self.profile_revision.wrapping_add(1);
        }
        match result {
            Outcome::Saved => {
                self.unseen.remove(&setting);
            }
            Outcome::ConflictShown if !self.closing => {
                self.unseen.remove(&setting);
            }
            Outcome::WarningShown if !self.closing => {}
            _ => {
                self.unseen.insert(setting);
            }
        }
    }
}

pub fn save<T: Send + 'static>(
    work: impl FnOnce() -> Result<T> + Send + 'static,
    done: impl FnOnce(Result<T>) -> Outcome + 'static,
) {
    save_for(Setting::Profile, work, done);
}

pub fn save_for<T: Send + 'static>(
    setting: Setting,
    work: impl FnOnce() -> Result<T> + Send + 'static,
    done: impl FnOnce(Result<T>) -> Outcome + 'static,
) {
    save_job(setting, None, work, done);
}

pub fn save_camera<T: Send + 'static>(
    camera: String,
    section: kestrel_wall::inventory::isapi::controls::Section,
    work: impl FnOnce(&dyn Fn() -> bool) -> Result<T> + Send + 'static,
    done: impl FnOnce(Result<T>) -> Outcome + 'static,
) {
    let available = Arc::new(AtomicBool::new(true));
    let permit = available.clone();
    let (finish, finished) = mpsc::channel();
    save_job(
        Setting::Camera(camera, section),
        Some(CameraSave {
            available,
            finished,
            deadline: None,
        }),
        move || {
            let result = work(&|| permit.swap(false, Ordering::AcqRel));
            let _ = finish.send(());
            result
        },
        done,
    );
}

fn save_job<T: Send + 'static>(
    setting: Setting,
    camera: Option<CameraSave>,
    work: impl FnOnce() -> Result<T> + Send + 'static,
    done: impl FnOnce(Result<T>) -> Outcome + 'static,
) {
    // Register before dispatch so Ctrl+Q in the very next event sees it.
    let busy = SAVES.with_borrow_mut(|state| {
        let busy = state.pending != 0 || state.closing;
        if !busy {
            state.camera = camera;
        }
        state.pending += 1;
        busy
    });
    glib::MainContext::ref_thread_default().spawn_local(async move {
        let result = if busy {
            Err(anyhow::anyhow!(
                "Another save is in progress. Try again shortly."
            ))
        } else {
            run(&WRITES, work).await
        };
        let outcome = done(result);
        SAVES.with_borrow_mut(|state| {
            if !busy {
                state.camera = None;
            }
            state.complete(setting, outcome);
        });
    });
}

// A delayed recorder reply settles an already dispatched save. Updating
// its warning must not finish another setting's active write.
pub fn settled(setting: Setting, outcome: Outcome) {
    SAVES.with_borrow_mut(|state| state.record(setting, outcome));
}

// Only a visible terminal recorder reply can retire the timeout warning.
// A connection error leaves the edit's outcome unknown even when shown.
pub fn bookmark_reply(received: bool, outcome: Outcome) {
    SAVES.with_borrow_mut(|state| {
        if received && matches!(outcome, Outcome::WarningShown) && !state.closing {
            state.unseen.remove(&Setting::Bookmarks);
        } else {
            state.record(Setting::Bookmarks, outcome);
        }
    });
}

// A definitive rejection or connection failure can arrive while Settings
// is hidden. Acknowledge only this camera when its message is visible.
pub fn saw_detection_failure(camera: u32) {
    SAVES.with_borrow_mut(|state| {
        if !state.closing {
            state.unseen.remove(&Setting::Detection(camera));
        }
    });
}

pub fn saving() -> bool {
    SAVES.with_borrow(|state| state.pending != 0)
}

pub fn unconfirmed() -> bool {
    SAVES.with_borrow(|state| !state.unseen.is_empty())
}

// A camera or recording profile can change even when its directory sync failed.
// Acknowledge a specific warning after a read-only review, never a new
// result that arrived while opening the profile or showing the dialog.
pub fn profile_warning(setting: &Setting) -> Option<u64> {
    SAVES.with_borrow(|state| {
        state
            .unseen
            .contains(setting)
            .then_some(state.profile_revision)
    })
}

pub fn acknowledge_profile(setting: &Setting, revision: u64) {
    SAVES.with_borrow_mut(|state| {
        if state.profile_revision == revision && !state.closing {
            state.unseen.remove(setting);
        }
    });
}

pub fn closing() -> bool {
    SAVES.with_borrow(|state| state.closing)
}

// Keep the wall visible and its heartbeat running. A blocked preference
// lock or confirmed save is abandoned only on an explicit request.
pub fn finish(parent: &Window, preferences: Option<Receiver<bool>>, quit: impl Fn() + 'static) {
    SAVES.with_borrow_mut(|state| state.closing = true);
    if preferences.is_none() && !saving() && !unconfirmed() {
        return quit();
    }

    let dialog = Dialog::new();
    dialog.set_title("Kestrel · Closing");
    dialog.set_modal(true);
    dialog.set_transient_for(Some(parent));
    dialog.set_position(gtk::WindowPosition::CenterOnParent);
    dialog.set_decorated(false);
    dialog.set_resizable(false);
    crate::widgets::class(&dialog, "sharing");
    let body = dialog.content_area();
    body.set_border_width(20);
    body.set_spacing(14);
    let status = crate::widgets::label("Saving settings…", "zone-copy");
    status.set_line_wrap(true);
    status.set_max_width_chars(54);
    body.add(&status);
    let actions = crate::widgets::row(10);
    let back = gtk::Button::with_label("Return to wall");
    actions.add(&back);
    crate::widgets::spacer(&actions);
    let exit = gtk::Button::with_label("Exit anyway");
    exit.set_halign(gtk::Align::End);
    crate::widgets::class(&exit, "outline");
    actions.add(&exit);
    body.add(&actions);
    body.show_all();
    exit.hide();
    let requested = Rc::new(Cell::new(false));
    let chosen = requested.clone();
    exit.connect_clicked(move |_| {
        if !chosen.replace(true) {
            SAVES.with_borrow_mut(|state| {
                if let Some(camera) = &mut state.camera {
                    camera.exit(Instant::now());
                }
            });
        }
    });
    let cancelled = Rc::new(Cell::new(false));
    let cancel = cancelled.clone();
    back.connect_clicked(move |_| cancel.set(true));
    let cancel = cancelled.clone();
    dialog.connect_delete_event(move |_, _| {
        cancel.set(true);
        glib::Propagation::Proceed
    });
    let cancel = cancelled.clone();
    dialog.connect_key_press_event(move |_, event| {
        if event.keyval() == gtk::gdk::keys::constants::Escape {
            cancel.set(true);
            return glib::Propagation::Stop;
        }
        glib::Propagation::Proceed
    });
    let parent = parent.clone();
    parent.set_sensitive(false);
    let started = Instant::now();
    let mut saved = preferences.is_none().then_some(true);
    glib::timeout_add_local(Duration::from_millis(40), move || {
        if cancelled.get() && !requested.get() {
            SAVES.with_borrow_mut(|state| state.closing = false);
            dialog.hide();
            dialog.close();
            parent.set_sensitive(true);
            parent.present();
            return glib::ControlFlow::Break;
        }
        if saved.is_none() {
            saved = preferences
                .as_ref()
                .and_then(|result| match result.try_recv() {
                    Ok(success) => Some(success),
                    Err(TryRecvError::Disconnected) => Some(false),
                    Err(TryRecvError::Empty) => None,
                });
        }
        let unseen = unconfirmed();
        if requested.get() || (!saving() && saved == Some(true) && !unseen) {
            dialog.hide();
            dialog.close();
            quit();
            return glib::ControlFlow::Break;
        }
        if saving() {
            if started.elapsed() >= Duration::from_secs(5) {
                if SAVES.with_borrow(|state| state.camera.is_some()) {
                    status.set_text("Exiting cancels a camera change if it hasn’t started. An active request can finish in the background for up to 24 seconds. The camera may still change later. Wait and verify its settings before editing again.");
                    exit.set_label("Exit viewer");
                } else {
                    status.set_text("Still saving settings. Changes may already be on disk. Exiting now stops waiting for confirmation.");
                    exit.set_label("Exit anyway");
                }
                exit.show();
            }
        } else {
            status.set_text(match (saved, unseen) {
                (None, false) => "Saving wall preferences. Changes may already be on disk.",
                (None, true) => {
                    "A settings change was not confirmed. Wall preferences may already be on disk."
                }
                (Some(false), false) => {
                    "Couldn’t save wall preferences. Check the file before reopening."
                }
                _ => "Some settings could not be confirmed. Check them before restarting.",
            });
            if saved.is_some() {
                exit.set_label("Exit viewer");
            }
            exit.show();
        }
        if !dialog.is_visible() && started.elapsed() >= Duration::from_millis(250) {
            dialog.present();
            back.grab_focus();
        }
        glib::ControlFlow::Continue
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc::sync_channel;

    #[test]
    #[ignore = "requires a private GTK display"]
    fn exiting_while_preferences_are_pending_does_not_promise_cancellation() -> Result<()> {
        gtk::init()?;
        let parent = Window::new(gtk::WindowType::Toplevel);
        let (pending, receiver) = sync_channel(1);
        finish(&parent, Some(receiver), || {});
        let context = glib::MainContext::default();
        let start = Instant::now();
        let dialog = loop {
            assert!(start.elapsed() < Duration::from_secs(5));
            context.iteration(true);
            if let Some(dialog) = Window::list_toplevels()
                .into_iter()
                .filter_map(|w| w.downcast::<Dialog>().ok())
                .find(|d| d.is_visible() && d.title().as_deref() == Some("Kestrel · Closing"))
            {
                break dialog;
            }
        };
        let controls = dialog.content_area().children();
        let actions = controls[1].downcast_ref::<gtk::Box>().unwrap().children();
        let exit = actions
            .last()
            .unwrap()
            .downcast_ref::<gtk::Button>()
            .unwrap();
        assert_eq!(exit.label().as_deref(), Some("Exit anyway"));
        assert!(controls[0]
            .downcast_ref::<gtk::Label>()
            .unwrap()
            .text()
            .contains("already"));
        exit.emit_clicked();
        while dialog.is_visible() {
            context.iteration(true);
        }
        drop(pending);
        Ok(())
    }

    #[test]
    fn dismissed_save_is_still_pending_at_quit_and_failure_must_be_seen() -> Result<()> {
        let context = glib::MainContext::new();
        context.with_thread_default(|| -> Result<()> {
            SAVES.set(Saves::default());
            let (release, wait) = sync_channel(1);
            let (finish, finished) = tokio::sync::oneshot::channel();
            save(
                move || {
                    wait.recv_timeout(Duration::from_secs(2))?;
                    anyhow::bail!("simulated disk failure")
                },
                move |result: Result<()>| {
                    assert!(result.is_err());
                    let _ = finish.send(());
                    Outcome::WarningUnseen
                },
            );
            assert!(saving());
            context.iteration(false);
            let (reply, second) = tokio::sync::oneshot::channel();
            save(
                || Ok(()),
                move |result| {
                    let _ = reply.send(result);
                    Outcome::WarningShown
                },
            );
            assert!(context.block_on(second)?.is_err());
            assert!(saving());
            assert!(!unconfirmed());
            SAVES.with_borrow_mut(|state| state.closing = true);
            release.send(())?;
            context.block_on(finished)?;
            assert!(!saving());
            assert!(unconfirmed());
            SAVES.set(Saves::default());
            Ok(())
        })?
    }

    #[test]
    fn a_delayed_bookmark_rejection_only_clears_a_visible_terminal_warning() {
        SAVES.set(Saves::default());
        settled(Setting::Bookmarks, Outcome::WarningUnseen);
        bookmark_reply(false, Outcome::WarningShown);
        assert!(unconfirmed(), "a lost reply cannot confirm the result");
        bookmark_reply(true, Outcome::WarningUnseen);
        assert!(unconfirmed());
        SAVES.with_borrow_mut(|state| state.closing = true);
        bookmark_reply(true, Outcome::WarningShown);
        assert!(unconfirmed());
        SAVES.with_borrow_mut(|state| state.closing = false);
        settled(Setting::Detection(1), Outcome::WarningUnseen);
        bookmark_reply(true, Outcome::WarningShown);
        assert!(unconfirmed(), "other settings retain their warnings");
        settled(Setting::Detection(1), Outcome::Saved);
        assert!(!unconfirmed());
        SAVES.set(Saves::default());
    }

    #[test]
    fn delayed_detection_reply_updates_only_its_own_warning() {
        SAVES.set(Saves {
            pending: 2,
            ..Saves::default()
        });
        SAVES.with_borrow_mut(|state| state.complete(Setting::Detection(1), Outcome::WarningShown));
        assert!(!unconfirmed());
        settled(Setting::Detection(1), Outcome::WarningUnseen);
        settled(Setting::Detection(1), Outcome::WarningShown);
        assert!(unconfirmed());
        settled(Setting::Detection(0), Outcome::Saved);
        assert!(unconfirmed());
        settled(Setting::Detection(1), Outcome::Saved);
        assert!(!unconfirmed());
        assert!(saving());
        SAVES.with_borrow_mut(|state| {
            state.closing = true;
            state.complete(Setting::Detection(2), Outcome::WarningUnseen);
        });
        assert!(!saving());
        assert!(unconfirmed());
        settled(Setting::Detection(2), Outcome::WarningShown);
        assert!(unconfirmed());
        settled(Setting::Detection(2), Outcome::Saved);
        assert!(!unconfirmed());
        settled(Setting::Detection(2), Outcome::WarningShown);
        assert!(unconfirmed());
        SAVES.set(Saves::default());
    }

    #[test]
    fn explicit_exit_cancels_a_check_or_drains_the_reserved_camera_write() -> Result<()> {
        use kestrel_wall::inventory::isapi::controls::Section;
        use std::os::{
            linux::net::SocketAddrExt,
            unix::net::{SocketAddr, UnixDatagram},
        };

        let context = glib::MainContext::new();
        context.with_thread_default(|| -> Result<()> {
            for dispatched in [false, true] {
                SAVES.set(Saves::default());
                let name = format!("kestrel-test-handoff-{}", std::process::id());
                let address = SocketAddr::from_abstract_name(name.as_bytes())?;
                let reserve = address.clone();
                let (started, ready) = sync_channel(1);
                let (release, blocked) = sync_channel(1);
                let (done, result) = tokio::sync::oneshot::channel();
                save_camera(
                    "gate".into(),
                    Section::Video,
                    move |allowed| {
                        let _reservation = UnixDatagram::bind_addr(&reserve)?;
                        if dispatched {
                            assert!(allowed());
                        }
                        started.send(())?;
                        blocked.recv_timeout(Duration::from_secs(3))?;
                        // A slow final check must not start a PUT after exit.
                        // A sent operation must never get a second permit.
                        Ok(allowed())
                    },
                    move |outcome| {
                        let _ = done.send(outcome);
                        Outcome::Saved
                    },
                );
                context.iteration(false);
                ready.recv_timeout(Duration::from_secs(3))?;
                // A rejected second job must not lose the active reservation.
                let (other, rejected) = tokio::sync::oneshot::channel();
                save(
                    || Ok(()),
                    move |answer| {
                        let _ = other.send(answer.is_err());
                        Outcome::WarningShown
                    },
                );
                assert!(context.block_on(rejected)?);
                let mut camera = SAVES.with_borrow_mut(|s| s.camera.take()).unwrap();
                camera.exit(Instant::now());
                assert_eq!(camera.deadline.is_some(), dispatched);
                if dispatched {
                    let (send, status) = sync_channel(1);
                    let drain = std::thread::spawn(move || send.send(camera.drain()));
                    assert!(matches!(
                        status.recv_timeout(Duration::from_millis(50)),
                        Err(RecvTimeoutError::Timeout)
                    ));
                    assert!(UnixDatagram::bind_addr(&address).is_err());
                    release.send(())?;
                    // No GTK iteration is needed for the worker handoff.
                    assert!(status.recv_timeout(Duration::from_secs(3))?);
                    drain.join().unwrap()?;
                } else {
                    assert!(camera.drain());
                    release.send(())?;
                }
                assert!(!context.block_on(result)??);
                assert!(!saving());
                assert!(UnixDatagram::bind_addr(&address).is_ok());
            }
            SAVES.set(Saves::default());
            Ok(())
        })?
    }

    #[test]
    fn blocked_camera_uses_only_the_remaining_exit_budget() {
        let (_blocked, finished) = mpsc::channel();
        let mut camera = CameraSave {
            available: Arc::new(AtomicBool::new(false)),
            finished,
            deadline: None,
        };
        let now = Instant::now();
        camera.exit(now);
        assert_eq!(camera.deadline, Some(now + CAMERA_GRACE));
        // Simulate the rest of viewer cleanup using the entire budget.
        camera.deadline = Some(now);
        assert!(!camera.drain());
    }

    #[test]
    fn recording_acknowledgement_is_limited_to_the_reviewed_warning() {
        SAVES.set(Saves {
            pending: 3,
            ..Saves::default()
        });
        let report =
            |setting| SAVES.with_borrow_mut(|s| s.complete(setting, Outcome::WarningUnseen));
        report(Setting::Login);
        report(Setting::Recording);
        let first = profile_warning(&Setting::Recording).unwrap();
        report(Setting::Recording);
        acknowledge_profile(&Setting::Recording, first);
        assert!(profile_warning(&Setting::Recording).is_some());
        acknowledge_profile(
            &Setting::Recording,
            profile_warning(&Setting::Recording).unwrap(),
        );
        assert!(profile_warning(&Setting::Recording).is_none());
        assert!(unconfirmed());
        SAVES.set(Saves::default());
    }

    #[test]
    fn a_confirmed_retry_clears_only_the_corresponding_warning() {
        let mut state = Saves {
            pending: 5,
            ..Saves::default()
        };
        let gate = || Setting::Zones("gate.toml".into());
        state.complete(gate(), Outcome::WarningUnseen);
        state.complete(Setting::Login, Outcome::WarningUnseen);
        state.complete(Setting::Zones("other.toml".into()), Outcome::Saved);
        assert_eq!(state.unseen.len(), 2);
        state.complete(gate(), Outcome::Saved);
        assert_eq!(state.unseen, HashSet::from([Setting::Login]));
        state.complete(Setting::Login, Outcome::Saved);
        assert!(state.unseen.is_empty());
    }

    #[test]
    fn camera_and_profile_warnings_are_independent_even_across_pages() {
        use kestrel_wall::inventory::isapi::controls::Section::{Image, Video};
        let mut state = Saves {
            pending: 6,
            ..Saves::default()
        };
        let page = || Setting::Camera("gate".into(), Image);
        state.complete(page(), Outcome::WarningUnseen);
        state.complete(Setting::Profile, Outcome::Saved);
        state.complete(Setting::Camera("garage".into(), Image), Outcome::Saved);
        state.complete(Setting::Camera("gate".into(), Video), Outcome::Saved);
        assert_eq!(state.unseen, HashSet::from([page()]));
        state.complete(Setting::Profile, Outcome::WarningUnseen);
        state.complete(page(), Outcome::Saved);
        assert_eq!(state.unseen, HashSet::from([Setting::Profile]));
        assert_eq!(state.pending, 0);
    }

    #[test]
    fn delayed_read_can_be_cancelled_while_gtk_dispatches_other_work() -> Result<()> {
        let context = glib::MainContext::new();
        context.with_thread_default(|| -> Result<()> {
            // The read may still release its GLib waker after cancellation
            // or delivery. Keep this private context alive through both
            // worker exits, including the send after the work closure returns.
            thread_local! {
                static WORKER: Cell<Option<mpsc::Sender<()>>> = const { Cell::new(None) };
            }
            let (worker, exited) = mpsc::channel();
            let blocked = worker.clone();
            let (release, wait) = sync_channel(1);
            let (start, started) = sync_channel(1);
            let task = read(
                move || {
                    WORKER.set(Some(blocked));
                    start.send(())?;
                    wait.recv_timeout(Duration::from_secs(2))?;
                    Ok(())
                },
                |_| panic!("obsolete result"),
            );
            context.iteration(false);
            started.recv_timeout(Duration::from_secs(2))?;
            task.abort();
            drop(task);
            let (send, result) = tokio::sync::oneshot::channel();
            read(
                move || {
                    WORKER.set(Some(worker));
                    Ok(8)
                },
                move |value| {
                    let _ = send.send(value);
                },
            );
            assert_eq!(context.block_on(result)??, 8);
            release.send(())?;
            assert_eq!(
                exited.recv_timeout(Duration::from_secs(2)),
                Err(RecvTimeoutError::Disconnected)
            );
            Ok(())
        })?
    }
}
