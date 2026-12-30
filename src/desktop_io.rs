//! Filesystem jobs for the viewer. Cancelling a read drops its reply, but
//! a blocked syscall keeps its slot. Confirmed writes stay tracked until
//! their GTK callback has either shown the result or handed it to shutdown.
use anyhow::{Context, Result};
use gtk::{prelude::*, Dialog, Window};
use std::{
    cell::{Cell, RefCell},
    collections::HashSet,
    rc::Rc,
    sync::mpsc::{Receiver, TryRecvError},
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
    Recording,
    Login,
    Zones(std::path::PathBuf),
}

#[derive(Default)]
struct Saves {
    pending: usize,
    unseen: HashSet<Setting>,
    profile_revision: u64,
    closing: bool,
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
    // Register before dispatch so Ctrl+Q in the very next event sees it.
    let busy = SAVES.with_borrow_mut(|state| {
        let busy = state.pending != 0 || state.closing;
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
        SAVES.with_borrow_mut(|state| state.complete(setting, outcome));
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
    exit.connect_clicked(move |_| chosen.set(true));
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
        if cancelled.get() {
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
                status.set_text("Still saving settings. Changes may already be on disk. Exiting now stops waiting for confirmation.");
                exit.set_label("Exit anyway");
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
    fn delayed_read_can_be_cancelled_while_gtk_dispatches_other_work() -> Result<()> {
        let context = glib::MainContext::new();
        context.with_thread_default(|| -> Result<()> {
            let (release, wait) = sync_channel(1);
            let (start, started) = sync_channel(1);
            let task = read(
                move || {
                    start.send(())?;
                    wait.recv_timeout(Duration::from_secs(2))?;
                    Ok(())
                },
                |_| panic!("obsolete result"),
            );
            context.iteration(false);
            started.recv_timeout(Duration::from_secs(2))?;
            task.abort();
            let (send, result) = tokio::sync::oneshot::channel();
            read(
                || Ok(8),
                move |value| {
                    let _ = send.send(value);
                },
            );
            assert_eq!(context.block_on(result)??, 8);
            release.send(())?;
            Ok(())
        })?
    }
}
