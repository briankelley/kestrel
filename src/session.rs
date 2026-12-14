//! Reopening the installed wall should raise the existing window instead of
//! duplicating ten live network sessions. Custom profiles stay independent.
use gtk::{gio, prelude::*};
use sha2::{Digest, Sha256};
use std::path::Path;

fn name(config: &Path, display: &str) -> String {
    let display = display
        .strip_prefix("unix")
        .filter(|s| s.starts_with(':'))
        .unwrap_or(display);
    // X11's omitted screen and explicit screen zero name the same desktop.
    let display = display
        .strip_suffix(".0")
        .filter(|d| {
            d.rsplit_once(':').is_some_and(|(_, number)| {
                !number.is_empty() && number.bytes().all(|b| b.is_ascii_digit())
            })
        })
        .unwrap_or(display);
    display_id(config, display.as_bytes())
}

fn display_id(config: &Path, display: &[u8]) -> String {
    let mut digest = Sha256::new();
    digest.update(config.as_os_str().as_encoded_bytes());
    digest.update([0]);
    digest.update(display);
    format!("org.kestrel.Wall.d{:x}", digest.finalize())
}

fn wayland_name(config: &Path, socket: &str, runtime: &Path) -> String {
    // Relative Wayland names are resolved under XDG_RUNTIME_DIR. Joining
    // an absolute socket name preserves its own runtime directory.
    let full = runtime.join(socket);
    display_id(config, full.as_os_str().as_encoded_bytes())
}

// Registration happens before the first-run dialog. During its nested GTK
// loop there may be no wall yet. Later, an active modal must stay on top.
fn present() {
    let windows = gtk::Window::list_toplevels()
        .into_iter()
        .filter_map(|w| w.downcast::<gtk::Window>().ok())
        .filter(|w| w.is_visible() && w.window_type() == gtk::WindowType::Toplevel)
        .collect::<Vec<_>>();
    let modal = windows.iter().find(|w| {
        w.is_modal()
            && !windows
                .iter()
                .any(|child| child.transient_for().as_ref() == Some(*w))
    });
    if let Some(window) = modal.or_else(|| windows.first()) {
        window.deiconify();
        window.present();
    }
}

pub(crate) enum Launch {
    Existing,
    Primary(gio::Application),
    Independent,
}

impl Launch {
    pub fn acquire(config: &Path, default_live: bool) -> Self {
        if !default_live {
            return Self::Independent;
        }
        let Some(display) = gtk::gdk::Display::default() else {
            return Self::Independent;
        };
        let id = if display.type_().name() == "GdkWaylandDisplay" {
            wayland_name(config, &display.name(), &glib::user_runtime_dir())
        } else {
            name(config, &display.name())
        };
        let app = gio::Application::new(Some(&id), gio::ApplicationFlags::empty());
        if app.register(gio::Cancellable::NONE).is_err() {
            // Without a working session bus, keep direct launches available.
            return Self::Independent;
        }
        if app.is_remote() {
            // GApplication forwards just Activate and flushes it on exit.
            // Never pass the original arguments to an existing viewer.
            app.run_with_args(&["kestrel"]);
            return Self::Existing;
        }
        app.connect_activate(|_| present());
        Self::Primary(app)
    }

    pub fn run(&self) {
        if let Self::Primary(app) = self {
            let _hold = app.hold();
            app.run_with_args(&["kestrel"]);
        } else {
            gtk::main();
        }
    }

    pub fn quit(&self) {
        if let Self::Primary(app) = self {
            app.quit();
        } else {
            gtk::main_quit();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn application_name_is_scoped_to_profile_and_display() {
        let path = Path::new("private-profile");
        let runtime = Path::new("/run/user/42");
        assert_eq!(
            wayland_name(path, "wayland-0", runtime),
            wayland_name(path, "/run/user/42/wayland-0", runtime)
        );
        assert_ne!(
            wayland_name(path, "wayland-0", runtime),
            wayland_name(path, "wayland-1", runtime)
        );
        assert_ne!(
            wayland_name(path, "wayland:1", runtime),
            wayland_name(path, "wayland:1.0", runtime)
        );
        let id = name(path, ":0");
        assert_eq!(id, name(path, "unix:0"));
        assert_eq!(id, name(path, "unix:0.0"));
        assert_ne!(id, name(path, "unix:0.1"));
        assert!(gio::Application::id_is_valid(&id));
        assert!(!id.contains("private-profile"));
        assert_ne!(id, name(Path::new("different-profile"), ":0"));
        assert_ne!(id, name(path, ":1"));
        assert_eq!(id, name(path, ":0"));
        assert_eq!(id, name(path, ":0.0"));
        assert_ne!(id, name(path, ":0.1"));
        assert_eq!(name(path, "host:11"), name(path, "host:11.0"));
        assert_ne!(name(path, "wayland-0"), name(path, "wayland-0.0"));
    }
}
