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
    time::Duration,
};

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
    child: RefCell<Option<gio::Subprocess>>,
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
            child: RefCell::default(),
            state: Cell::new(State::Off),
            installed: Cell::new(false),
        }
    }

    fn stop(&self) {
        let child = self.child.borrow();
        if let Some(child) = child.as_ref() {
            // EOF asks the server to drain. The OS also closes this end
            // automatically if the desktop process is killed.
            if child
                .stdin_pipe()
                .is_none_or(|stream| stream.close(gio::Cancellable::NONE).is_err())
            {
                child.force_exit();
            }
        }
    }
}

impl Drop for Companion {
    fn drop(&mut self) {
        self.stop();
    }
}

pub(super) fn program() -> Option<std::path::PathBuf> {
    let program = std::env::current_exe().ok()?.with_file_name("kestrel-web");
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

impl Sharing {
    pub(super) fn sync_web(&self) {
        let server = &self.web;
        let (caption, enabled, hint) = match server.state.get() {
            State::Off => {
                let users = self.users.borrow();
                let ready =
                    server.installed.get() && !users.is_empty() && users.iter().all(|a| a.valid);
                if !server.status.style_context().has_class("signal") && !self.busy.get() {
                    server.status.set_text(if !server.installed.get() {
                        "Install kestrel-web beside the viewer"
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
                    ready && !self.busy.get() && self.mode.get() == Mode::View,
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
        if !self.web.toggle.is_sensitive() {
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
        let Some(child) = launch(&self.path) else {
            self.web_state(State::Off, "Install kestrel-web beside the viewer");
            return;
        };
        self.web.child.replace(Some(child.clone()));
        self.web_state(State::Starting, "");
        let weak = Rc::downgrade(self);
        glib::MainContext::default().spawn_local(async move {
            let result =
                glib::future_with_timeout(Duration::from_secs(8), start(&child, stamp)).await;
            let problem = match result.as_ref().ok().and_then(|s| s.as_deref()) {
                Some(READY) => {
                    if let Some(panel) = weak.upgrade() {
                        panel.web_state(State::Running, "http://127.0.0.1:8976/");
                    }
                    None
                }
                Some(b"PORT_BUSY") => Some("Port 8976 already in use"),
                Some(b"PROFILE_CHANGED") => Some("Refresh accounts or reopen the viewer."),
                _ => Some("Start failed. Check accounts and setup."),
            };
            if problem.is_some() {
                child.force_exit();
            }
            let _ = child.wait_future().await;
            if let Some(panel) = weak.upgrade() {
                panel.web.child.take();
                let stopped = panel.web.state.get() == State::Stopping;
                panel.web_state(
                    State::Off,
                    problem.unwrap_or(if stopped { "" } else { "Companion exited" }),
                );
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
