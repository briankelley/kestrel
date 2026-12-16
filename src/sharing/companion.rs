//! A viewer can start its own local companion. Never probe, adopt or stop a
//! listener it didn't start, even if the configured port is already busy.
use super::{Mode, Sharing};
use crate::widgets::{class, label};
use gtk::{gio, prelude::*, Button, Label};
use kestrel_wall::accounts;
use std::{
    cell::{Cell, RefCell},
    os::unix::fs::MetadataExt,
    path::Path,
    rc::Rc,
    sync::mpsc,
    time::{Duration, Instant},
};
use tokio::sync::{oneshot, Semaphore};

#[derive(Clone, Copy, PartialEq)]
enum State {
    Off,
    Starting,
    Running,
    Stopping,
}

pub(super) struct Companion {
    pub toggle: Button,
    status: Label,
    shutdown: RefCell<Option<oneshot::Sender<()>>>,
    stopped: Cell<Option<mpsc::Receiver<()>>>,
    quitting: Cell<bool>,
    state: Cell<State>,
    pub(super) installed: Cell<bool>,
}

impl Companion {
    pub fn new(header: &gtk::Box) -> Self {
        let toggle = Button::with_label("Start local web");
        toggle.set_sensitive(false);
        toggle.set_width_request(136);
        class(&toggle, "outline");
        let status = label("", "dim");
        header.add(&status);
        header.add(&toggle);
        Self {
            toggle,
            status,
            shutdown: RefCell::default(),
            stopped: Cell::default(),
            quitting: Cell::default(),
            state: Cell::new(State::Off),
            installed: Cell::new(false),
        }
    }

    fn stop(&self) {
        // The worker owns both the process and all its I/O.
        self.shutdown.take();
    }
}

impl Drop for Companion {
    fn drop(&mut self) {
        self.stop();
    }
}

pub(super) fn program() -> Option<std::path::PathBuf> {
    let program = std::env::current_exe().ok()?.with_file_name("kestrel-web");
    checked_program(program)
}

fn checked_program(program: std::path::PathBuf) -> Option<std::path::PathBuf> {
    crate::settings::check_program_folder(&program).ok()?;
    let file = program.symlink_metadata().ok()?;
    if file.mode() & 0o111 == 0
        || !file.is_file()
        || file.mode() & 0o6022 != 0
        || (file.uid() != 0 && file.uid() != nix::unistd::Uid::effective().as_raw())
    {
        return None;
    }
    Some(program)
}

fn launch(path: &Path) -> Option<gio::Subprocess> {
    let program = program()?;
    gio::Subprocess::newv(
        &[
            program.as_os_str(),
            path.as_os_str(),
            "--viewer-session".as_ref(),
        ],
        gio::SubprocessFlags::STDIN_PIPE
            | gio::SubprocessFlags::STDOUT_PIPE
            | gio::SubprocessFlags::STDERR_SILENCE,
    )
    .ok()
}

async fn start(child: &gio::Subprocess, stamp: [u8; 32]) -> Option<Vec<u8>> {
    let (_, n, error) = child
        .stdin_pipe()?
        .write_all_future(stamp, glib::Priority::DEFAULT)
        .await
        .ok()?;
    if error.is_some() || n != stamp.len() {
        return None;
    }
    response(&child.stdout_pipe()?).await
}

const READY: &[u8] = b"Kestrel web companion on http://127.0.0.1:8976/";

async fn response(stream: &gio::InputStream) -> Option<Vec<u8>> {
    let limit = READY.len() + 1;
    let mut line = Vec::with_capacity(limit);
    while line.len() < limit {
        let bytes = stream
            .read_bytes_future(limit - line.len(), glib::Priority::DEFAULT)
            .await
            .ok()?;
        if bytes.is_empty() {
            return None;
        }
        if let Some(end) = bytes.iter().position(|&c| c == b'\n') {
            line.extend_from_slice(&bytes[..end]);
            return Some(line);
        }
        line.extend_from_slice(&bytes);
    }
    None
}

const START_LIMIT: Duration = Duration::from_secs(8);
const STOP_LIMIT: Duration = Duration::from_secs(3);
type Started = Result<(), &'static str>;

struct Startup {
    stop: oneshot::Sender<()>,
    ready: oneshot::Receiver<Started>,
    exited: oneshot::Receiver<()>,
    stopped: mpsc::Receiver<()>,
}

// The GTK exit receiver may be gone or unable to run during viewer
// shutdown. Keep an independent completion signal until the worker reaps
// the owned child. Time spent shutting down other work counts toward quit.
pub(crate) struct WebShutdown {
    stopped: mpsc::Receiver<()>,
    deadline: Instant,
}

impl WebShutdown {
    fn new(stopped: mpsc::Receiver<()>) -> Self {
        Self {
            stopped,
            deadline: Instant::now() + STOP_LIMIT + Duration::from_secs(1),
        }
    }

    pub(crate) fn wait(self) -> bool {
        self.stopped
            .recv_timeout(self.deadline.saturating_duration_since(Instant::now()))
            .is_ok()
    }
}

// GSubprocess and its pipes stay on a private GLib context. A timeout
// during executable lookup or spawn must never start a late session.
fn begin(
    spawn: impl FnOnce() -> Option<gio::Subprocess> + Send + 'static,
    stamp: [u8; 32],
) -> Option<Startup> {
    static SLOT: Semaphore = Semaphore::const_new(1);
    let slot = SLOT.try_acquire().ok()?;
    let (stop, mut shutdown) = oneshot::channel();
    let (report, ready) = oneshot::channel();
    let (done, exited) = oneshot::channel();
    let (finished, stopped) = mpsc::channel();
    let deadline = Instant::now() + START_LIMIT;
    std::thread::Builder::new()
        .name("web-launch".into())
        .spawn(move || {
            let context = glib::MainContext::new();
            let _ = context.with_thread_default(|| {
                let Some(child) = spawn() else {
                    let _ = report.send(Err("Install kestrel-web beside the viewer"));
                    return;
                };
                let remaining = deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero()
                    || report.is_closed()
                    || !matches!(
                        shutdown.try_recv(),
                        Err(oneshot::error::TryRecvError::Empty)
                    )
                {
                    child.force_exit();
                } else {
                    let running = child.clone();
                    context.spawn_local(async move {
                        let _ = shutdown.await;
                        // EOF requests graceful drain, including on viewer exit.
                        if running
                            .stdin_pipe()
                            .is_none_or(|stream| stream.close(gio::Cancellable::NONE).is_err())
                        {
                            running.force_exit();
                            return;
                        }
                        // This private context runs until wait_future reaps the
                        // owned process. Give EOF a bounded grace period.
                        glib::timeout_future(STOP_LIMIT).await;
                        running.force_exit();
                    });
                    let reply = context
                        .block_on(glib::future_with_timeout(remaining, start(&child, stamp)));
                    let result = match reply.as_ref().ok().and_then(|s| s.as_deref()) {
                        Some(READY) => Ok(()),
                        Some(b"PORT_BUSY") => Err("Port 8976 already in use"),
                        Some(b"PROFILE_CHANGED") => Err("Refresh accounts or reopen the viewer."),
                        _ => Err("Start failed. Check accounts and setup."),
                    };
                    if report.send(result).is_err() || result.is_err() {
                        child.force_exit();
                    }
                }
                let _ = context.block_on(child.wait_future());
            });
            drop(slot);
            let _ = done.send(());
            let _ = finished.send(());
        })
        .ok()?;
    Some(Startup {
        stop,
        ready,
        exited,
        stopped,
    })
}

impl Sharing {
    pub(crate) fn stop_web(&self) -> Option<WebShutdown> {
        self.web.quitting.set(true);
        self.web.stop();
        self.web.stopped.take().map(WebShutdown::new)
    }

    pub(super) fn sync_web(&self) {
        let server = &self.web;
        let (caption, enabled, hint) = match server.state.get() {
            State::Off => {
                let users = self.users.borrow();
                let ready = !self.stale.get()
                    && server.installed.get()
                    && !users.is_empty()
                    && users.iter().all(|a| a.valid);
                if !server.status.style_context().has_class("signal") && !self.changing.get() {
                    server.status.set_text(if !server.installed.get() {
                        "Install kestrel-web beside the viewer"
                    } else if self.stale.get() {
                        "Refresh accounts to start"
                    } else if users.is_empty() {
                        "Create an account first"
                    } else if ready {
                        "Available until you quit the viewer"
                    } else {
                        "Resolve out-of-date accounts first"
                    });
                }
                let hint = if !server.installed.get() {
                    "The optional browser companion is unavailable."
                } else if ready {
                    "Start on this computer only. Stops when you quit the viewer."
                } else {
                    "Create an account and resolve any out-of-date permissions first."
                };
                (
                    "Start local web",
                    ready && !self.changing.get() && self.mode.get() == Mode::View,
                    hint,
                )
            }
            State::Starting => ("Starting…", false, "Checking camera and account settings"),
            State::Running => (
                "Stop local web",
                true,
                "Stop this session and sign out its browser users",
            ),
            State::Stopping => ("Stopping…", false, "Closing browser sessions"),
        };
        server.toggle.set_label(caption);
        server.toggle.set_sensitive(enabled);
        server.toggle.set_tooltip_text(Some(hint));
    }

    fn web_state(&self, state: State, message: &str) {
        self.web.state.set(state);
        self.web.status.set_text(message);
        self.web.status.set_selectable(state == State::Running);
        let style = self.web.status.style_context();
        if state == State::Running {
            style.add_class("healthy");
        } else {
            style.remove_class("healthy");
        }
        let warning = state == State::Off && !message.is_empty();
        if warning {
            class(&self.web.status, "signal");
        } else {
            style.remove_class("signal");
        }
        self.sync_web();
    }

    pub(super) fn refresh_web(&self) {
        if self.web.state.get() == State::Off {
            self.web_state(State::Off, "");
        }
    }

    pub(super) fn toggle_web(self: &Rc<Self>) {
        if self.web.quitting.get() || !self.web.toggle.is_sensitive() {
            return;
        }
        if self.web.state.get() == State::Running {
            self.web_state(State::Stopping, "");
            self.web.stop();
            return;
        }
        let Ok(stamp) = accounts::viewer_revision(&self.cfg, self.users.borrow().iter()) else {
            self.web_state(State::Off, "Check camera settings");
            return;
        };
        self.web_state(State::Starting, "");
        let path = self.path.clone();
        let Some(Startup {
            stop,
            ready,
            exited,
            stopped,
        }) = begin(move || launch(&path), stamp)
        else {
            self.web_state(State::Off, "Previous start still finishing. Try again.");
            return;
        };
        self.web.shutdown.replace(Some(stop));
        self.web.stopped.set(Some(stopped));
        let weak = Rc::downgrade(self);
        glib::MainContext::default().spawn_local(async move {
            let result = glib::future_with_timeout(START_LIMIT, ready).await;
            if let Some(panel) = weak.upgrade() {
                if panel.web.shutdown.borrow().is_none() {
                    return;
                }
                match result {
                    Ok(Ok(Ok(()))) => panel.web_state(State::Running, "http://127.0.0.1:8976/"),
                    other => {
                        let message = match other {
                            Ok(Ok(Err(message))) => message,
                            Err(_) => "Start timed out. Try again.",
                            _ => "Could not start the browser companion.",
                        };
                        panel.web.stop();
                        panel.web_state(State::Off, message);
                        return;
                    }
                }
            }
            let _ = exited.await;
            if let Some(panel) = weak.upgrade() {
                panel.web.stop();
                let stopped = panel.web.state.get() == State::Stopping;
                panel.web_state(State::Off, if stopped { "" } else { "Companion exited" });
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_private_companion_in_a_shared_writable_folder_is_not_launchable() {
        use std::os::unix::fs::PermissionsExt;
        let root = tempfile::tempdir().unwrap();
        let program = root.path().join("kestrel-web");
        std::fs::write(&program, []).unwrap();
        std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o700)).unwrap();
        std::fs::set_permissions(root.path(), std::fs::Permissions::from_mode(0o770)).unwrap();
        assert!(checked_program(program).is_none());
    }

    #[test]
    fn stalled_launch_keeps_the_ui_free_and_a_single_worker() {
        let (release, wait) = std::sync::mpsc::channel();
        let startup = begin(
            move || {
                wait.recv_timeout(Duration::from_secs(3)).unwrap();
                None
            },
            [0; 32],
        )
        .unwrap();
        let context = glib::MainContext::new();
        context.block_on(glib::timeout_future(Duration::from_millis(5)));
        assert!(begin(|| None, [0; 32]).is_none());
        drop(startup.ready);
        release.send(()).unwrap();
        context.block_on(startup.exited).unwrap();
        // Quit may start a nested export cleanup loop before spawn
        // returns. The still-live UI receiver must not start a session.
        let (release, wait) = std::sync::mpsc::channel();
        let canceled = begin(
            move || {
                wait.recv_timeout(Duration::from_secs(3)).unwrap();
                gio::Subprocess::newv(
                    &["/usr/bin/cat".as_ref()],
                    gio::SubprocessFlags::STDIN_PIPE | gio::SubprocessFlags::STDOUT_PIPE,
                )
                .ok()
            },
            [b'x'; 32],
        )
        .unwrap();
        drop(canceled.stop);
        release.send(()).unwrap();
        context.block_on(canceled.exited).unwrap();
        assert!(context.block_on(canceled.ready).is_err());
        // Verify a real local child is reaped after a failed handshake.
        let failed = begin(
            || {
                gio::Subprocess::newv(
                    &["/usr/bin/false".as_ref()],
                    gio::SubprocessFlags::STDIN_PIPE | gio::SubprocessFlags::STDOUT_PIPE,
                )
                .ok()
            },
            [0; 32],
        )
        .unwrap();
        assert!(context.block_on(failed.ready).unwrap().is_err());
        context.block_on(failed.exited).unwrap();
        // This private child acknowledges startup, then ignores stdin EOF.
        let stalled = begin(
            || gio::Subprocess::newv(
                &["/bin/sh".as_ref(), "-c".as_ref(),
                  "head -c 32 >/dev/null; echo 'Kestrel web companion on http://127.0.0.1:8976/'; exec sleep 15".as_ref()],
                gio::SubprocessFlags::STDIN_PIPE | gio::SubprocessFlags::STDOUT_PIPE,
            ).ok(),
            [1; 32],
        ).unwrap();
        context.block_on(stalled.ready).unwrap().unwrap();
        let start = Instant::now();
        drop(stalled.exited); // The GTK receiver cannot run after quit.
        drop(stalled.stop);
        assert!(WebShutdown::new(stalled.stopped).wait());
        assert!(start.elapsed() < STOP_LIMIT + Duration::from_secs(2));
        let (_blocked, stopped) = mpsc::channel();
        assert!(!WebShutdown {
            stopped,
            deadline: Instant::now()
        }
        .wait());
        let next = begin(|| None, [0; 32]).unwrap();
        context.block_on(next.exited).unwrap();
    }

    #[test]
    fn companion_requires_a_delimiter_within_the_response_limit() {
        let context = glib::MainContext::new();
        let read = |bytes: &[u8]| {
            let stream = gio::MemoryInputStream::from_bytes(&glib::Bytes::from(bytes));
            let result = context.block_on(response(stream.upcast_ref()));
            assert!(stream.tell() <= (READY.len() + 1) as i64);
            result
        };
        assert_eq!(read(&[READY, b"\n"].concat()).as_deref(), Some(READY));
        assert_eq!(read(b"PORT_BUSY\n").unwrap(), b"PORT_BUSY");
        assert_eq!(read(b"PROFILE_CHANGED\n").unwrap(), b"PROFILE_CHANGED");
        assert_eq!(read(READY), None);
        assert_eq!(read(&vec![b'x'; 65536]), None);
        assert_eq!(read(&[READY, b"X\n"].concat()), None);
    }
}
