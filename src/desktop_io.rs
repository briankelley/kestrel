//! Filesystem jobs for the viewer. Cancelling a read drops its reply, but
//! a blocked syscall keeps its slot. Confirmed writes stay tracked until
//! their GTK callback has either shown the result or handed it to shutdown.
use anyhow::{Context, Result};
use gtk::{prelude::*, Dialog, Window};
use std::{
    cell::Cell,
    rc::Rc,
    sync::mpsc::{Receiver, TryRecvError},
    time::{Duration, Instant},
};
use tokio::sync::Semaphore;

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

#[derive(Clone, Copy, Default)]
struct Saves {
    pending: usize,
    unseen: bool,
    closing: bool,
}

thread_local! {
    static SAVES: Cell<Saves> = Cell::default();
}

pub enum Outcome {
    Saved,
    WarningShown,
    WarningUnseen,
}

impl Saves {
    fn complete(&mut self, result: Outcome) {
        self.pending -= 1;
        self.unseen |= match result {
            Outcome::Saved => false,
            Outcome::WarningShown => self.closing,
            Outcome::WarningUnseen => true,
        };
    }
}

pub fn save<T: Send + 'static>(
    work: impl FnOnce() -> Result<T> + Send + 'static,
    done: impl FnOnce(Result<T>) -> Outcome + 'static,
) {
    // Register before dispatch so Ctrl+Q in the very next event sees it.
    let mut state = SAVES.get();
    let busy = state.pending != 0 || state.closing;
    state.pending += 1;
    SAVES.set(state);
    glib::MainContext::ref_thread_default().spawn_local(async move {
        let result = if busy {
            Err(anyhow::anyhow!(
                "Another save is in progress. Try again shortly."
            ))
        } else {
            run(&WRITES, work).await
        };
        let outcome = done(result);
        let mut state = SAVES.get();
        state.complete(outcome);
        SAVES.set(state);
    });
}

pub fn saving() -> bool {
    SAVES.get().pending != 0
}

pub fn unconfirmed() -> bool {
    SAVES.get().unseen
}

pub fn closing() -> bool {
    SAVES.get().closing
}

// Keep the wall visible and its heartbeat running. A blocked preference
// lock is safe to abandon only on an explicit request. The viewer must
// first receive the result of every confirmed setup or motion change.
pub fn finish(parent: &Window, preferences: Option<Receiver<bool>>, quit: impl Fn() + 'static) {
    let mut state = SAVES.get();
    state.closing = true;
    SAVES.set(state);
    if preferences.is_none() && state.pending == 0 && !state.unseen {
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
    body.add(&status);
    let exit = gtk::Button::with_label("Exit without saving");
    exit.set_halign(gtk::Align::End);
    crate::widgets::class(&exit, "outline");
    body.add(&exit);
    body.show_all();
    exit.hide();
    let requested = Rc::new(Cell::new(false));
    let chosen = requested.clone();
    exit.connect_clicked(move |_| chosen.set(true));
    dialog.connect_delete_event(|_, _| glib::Propagation::Stop);
    parent.set_sensitive(false);
    let started = Instant::now();
    let mut saved = preferences.is_none().then_some(true);
    glib::timeout_add_local(Duration::from_millis(40), move || {
        if saved.is_none() {
            saved = preferences
                .as_ref()
                .and_then(|result| match result.try_recv() {
                    Ok(success) => Some(success),
                    Err(TryRecvError::Disconnected) => Some(false),
                    Err(TryRecvError::Empty) => None,
                });
        }
        let state = SAVES.get();
        if state.pending == 0 {
            if requested.get() || (saved == Some(true) && !state.unseen) {
                dialog.hide();
                dialog.close();
                quit();
                return glib::ControlFlow::Break;
            }
            status.set_text(match (saved, state.unseen) {
                (None, false) => "Saving the wall layout and alert preferences…",
                (None, true) => {
                    "A settings change was not confirmed. Still saving wall preferences…"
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
        }
        glib::ControlFlow::Continue
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc::sync_channel;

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
            assert_eq!(SAVES.get().pending, 1);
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
            let mut state = SAVES.get();
            state.closing = true;
            SAVES.set(state);
            release.send(())?;
            context.block_on(finished)?;
            assert_eq!(SAVES.get().pending, 0);
            assert!(SAVES.get().unseen);
            SAVES.set(Saves::default());
            Ok(())
        })?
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
