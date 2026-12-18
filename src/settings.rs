//! Viewer-only preferences stay independent of camera and recording setup.
mod startup;
use crate::{
    desktop_io::{self, Outcome},
    setup::Section,
    wall::Wall,
    widgets::*,
};
use gtk::{gdk, prelude::*, Button, CheckButton, Window};
pub(crate) use startup::check_program_folder;
use startup::Login;
use std::{cell::Cell, rc::Rc, sync::Arc};

#[derive(Clone, Copy)]
pub enum Profile {
    Default,
    Custom,
    Samples,
}

fn line(text: &str, style: &str) -> gtk::Label {
    let value = label(text, style);
    value.set_xalign(0.);
    value.set_line_wrap(true);
    value.set_max_width_chars(58);
    value
}

fn startup(section: &gtk::Box, profile: Profile, saving: Rc<Cell<bool>>) {
    let enable = CheckButton::with_label("Open the wall when I sign in");
    enable.set_sensitive(false);
    section.add(&enable);
    let status = line("", "dim");
    section.add(&status);
    match profile {
        Profile::Samples => {
            return status.set_text("Sign-in settings are available on the live wall.")
        }
        Profile::Custom => {
            return status.set_text("Open the default camera file to set up automatic launch.")
        }
        Profile::Default => (),
    }
    if saving.get() {
        return status
            .set_text("Finishing the previous sign-in change. Reopen settings to check it.");
    }
    status.set_text("Checking the desktop sign-in item…");
    let retry = Button::new();
    retry.set_halign(gtk::Align::Start);
    retry.set_no_show_all(true);
    section.add(&retry);
    let control = enable.downgrade();
    desktop_io::read(
        || {
            let login = Login::installed()?;
            let enabled = login.enabled();
            Ok((login, enabled))
        },
        move |result| {
            let Some(check) = control.upgrade() else {
                return;
            };
            let Ok((login, enabled)) = result else {
                return status.set_text("Use the installed viewer to set up automatic launch.");
            };
            let Ok(enabled) = enabled else {
                return status.set_text("Manage this item in your desktop’s Startup Applications.");
            };
            check.set_active(enabled);
            check.set_sensitive(true);
            status.set_text("Opens the grid on this desktop. Recording runs separately.");
            bind_login(&check, &retry, status, saving, move |enabled| {
                let confirmed = login.set(enabled).is_ok();
                let actual = if confirmed {
                    Some(enabled)
                } else {
                    login.enabled().ok()
                };
                (confirmed, actual)
            });
        },
    );
}

fn bind_login(
    check: &CheckButton,
    retry: &Button,
    status: gtk::Label,
    saving: Rc<Cell<bool>>,
    apply: impl Fn(bool) -> (bool, Option<bool>) + Send + Sync + 'static,
) {
    let apply = Arc::new(apply);
    let requested = Rc::new(Cell::new(check.is_active()));
    let observed = Rc::new(Cell::new(check.is_active()));
    let submit = {
        let control = check.downgrade();
        let button = retry.downgrade();
        let requested = requested.clone();
        move |enabled| {
            let (Some(check), Some(retry)) = (control.upgrade(), button.upgrade()) else {
                return;
            };
            if !check.is_sensitive() || saving.replace(true) {
                return;
            }
            // The observed state can already match a change whose directory
            // flush failed. Retry that same request, independent of the toggle.
            requested.set(enabled);
            check.set_sensitive(false);
            retry.hide();
            status.set_text("Saving the sign-in setting…");
            let control = control.clone();
            let button = button.clone();
            let status = status.clone();
            let apply = apply.clone();
            let observed = observed.clone();
            let saving = saving.clone();
            desktop_io::save_for(
                desktop_io::Setting::Login,
                move || Ok(apply(enabled)),
                move |result| {
                    saving.set(false);
                    let (confirmed, actual) = result.unwrap_or((false, None));
                    if let Some(state) = actual {
                        observed.set(state);
                    }
                    let (Some(check), Some(retry)) = (control.upgrade(), button.upgrade()) else {
                        return if confirmed {
                            Outcome::Saved
                        } else {
                            Outcome::WarningUnseen
                        };
                    };
                    check.set_active(observed.get());
                    check.set_sensitive(true);
                    if confirmed {
                        status.style_context().remove_class("zone-warning");
                        status.set_text(if enabled {
                            "The wall will open after your next desktop sign-in."
                        } else {
                            "Open Kestrel from the desktop menu when you need it."
                        });
                        Outcome::Saved
                    } else {
                        class(&status, "zone-warning");
                        status.set_text(
                            "Couldn’t confirm the change. Retry or check Startup Applications.",
                        );
                        retry.set_label(if enabled {
                            "Retry enabling automatic launch"
                        } else {
                            "Retry disabling automatic launch"
                        });
                        retry.show();
                        if status.is_mapped() {
                            Outcome::WarningShown
                        } else {
                            Outcome::WarningUnseen
                        }
                    }
                },
            );
        }
    };
    let toggle = submit.clone();
    check.connect_toggled(move |check| toggle(check.is_active()));
    retry.connect_clicked(move |_| submit(requested.get()));
}

#[cfg(test)]
pub(super) fn check_login_retry() {
    let check = CheckButton::new();
    check.set_active(true);
    let retry = Button::new();
    let saving = Rc::new(Cell::new(false));
    let calls = Arc::new(std::sync::Mutex::new(Vec::new()));
    let requests = calls.clone();
    bind_login(
        &check,
        &retry,
        line("", "dim"),
        saving.clone(),
        move |enabled| {
            let mut requests = requests.lock().unwrap();
            requests.push(enabled);
            (requests.len() == 2, Some(false))
        },
    );
    let wait = || {
        let start = std::time::Instant::now();
        while saving.get() {
            assert!(start.elapsed() < std::time::Duration::from_secs(5));
            glib::MainContext::default().iteration(false);
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
    };
    check.set_active(false);
    wait();
    assert!(!check.is_active() && retry.is_visible());
    assert!(
        desktop_io::unconfirmed(),
        "hidden warning must reach the wall"
    );
    desktop_io::save(|| Ok(()), |_| Outcome::Saved);
    retry.emit_clicked();
    wait();
    assert!(!check.is_active() && retry.is_visible());
    assert_eq!(*calls.lock().unwrap(), [false]);
    while desktop_io::saving() {
        glib::MainContext::default().iteration(true);
    }
    retry.emit_clicked();
    wait();
    assert!(!check.is_active() && !retry.is_visible());
    assert_eq!(*calls.lock().unwrap(), [false, false]);
    assert!(!desktop_io::unconfirmed());
}

#[derive(Default)]
pub struct Appearance {
    labels: glib::WeakRef<CheckButton>,
    large: glib::WeakRef<Button>,
    rows: glib::WeakRef<Button>,
}

impl Appearance {
    pub fn refresh(&self, wall: &Wall) {
        if let Some(check) = self.labels.upgrade() {
            // The toggled handler compares against the already restored wall.
            check.set_active(wall.labels_visible());
        }
        if let (Some(large), Some(rows), Some(balanced)) = (
            self.large.upgrade(),
            self.rows.upgrade(),
            wall.layout_choice(),
        ) {
            active(&large, !balanced);
            active(&rows, balanced);
        }
    }
}

fn layout(section: &gtk::Box, wall: &Rc<Wall>, appearance: &Appearance) {
    let Some(balanced) = wall.layout_choice() else {
        return;
    };
    let options = row(8);
    let large = button(
        "tiles",
        "Two large tiles",
        "Two large tiles and eight small tiles",
    );
    let rows = button(
        "rows",
        "Three rows",
        "Three cameras in each top row and four below",
    );
    appearance.large.set(Some(&large));
    appearance.rows.set(Some(&rows));
    for (button, selected) in [(&large, !balanced), (&rows, balanced)] {
        button.set_can_focus(true);
        active(button, selected);
        options.pack_start(button, true, true, 0);
    }
    for (button, other, target) in [(&large, &rows, false), (&rows, &large, true)] {
        let wall = wall.clone();
        let other = other.downgrade();
        button.connect_clicked(move |this| {
            if let Some(other) = other.upgrade() {
                wall.set_layout(target);
                active(this, true);
                active(&other, false);
            }
        });
    }
    section.add(&options);
}

type Editor = Rc<dyn Fn(&Window, Section)>;

fn show(
    parent: &Window,
    wall: &Rc<Wall>,
    profile: Profile,
    edit: Editor,
    saving: Rc<Cell<bool>>,
    appearance: &Appearance,
) {
    if wall.arranging() || wall.editing() {
        return;
    }
    let window = Window::new(gtk::WindowType::Toplevel);
    window.set_title("Kestrel · Wall settings");
    window.set_transient_for(Some(parent));
    window.set_destroy_with_parent(true);
    window.set_modal(true);
    window.set_decorated(false);
    window.set_resizable(false);
    window.set_type_hint(gdk::WindowTypeHint::Dialog);
    window.set_position(gtk::WindowPosition::CenterOnParent);
    class(&window, "sharing");
    class(&window, "wall-settings");
    let body = col(16);
    body.set_border_width(20);
    body.set_size_request(445, -1);
    let header = row(10);
    header.add(&icon("settings", 21));
    header.add(&label("Wall settings", "heading"));
    spacer(&header);
    let close = button("close", "Close  ·  Esc", "Close settings");
    close.set_can_focus(true);
    class(&close, "outline");
    header.add(&close);
    body.add(&header);
    body.add(&gtk::Separator::new(gtk::Orientation::Horizontal));

    let look = col(10);
    look.add(&line("Camera grid", "zone-camera"));
    layout(&look, wall, appearance);
    let labels = CheckButton::with_label("Show camera names and live indicators");
    appearance.labels.set(Some(&labels));
    labels.set_active(wall.labels_visible());
    let wall = wall.clone();
    labels.connect_toggled(move |control| {
        if control.is_active() != wall.labels_visible() {
            wall.toggle_labels();
        }
    });
    look.add(&labels);
    if !matches!(profile, Profile::Default) {
        look.add(&line("Grid changes last for this session.", "dim"));
    }
    body.add(&look);
    body.add(&gtk::Separator::new(gtk::Orientation::Horizontal));
    let login = col(7);
    login.add(&line("Desktop sign-in", "zone-camera"));
    startup(&login, profile, saving);
    body.add(&login);
    if !matches!(profile, Profile::Samples) {
        body.add(&gtk::Separator::new(gtk::Orientation::Horizontal));
        let controls = row(8);
        controls.set_homogeneous(true);
        for (icon, title, tip, section) in [
            (
                "camera",
                "Camera setup",
                "Edit the camera list or add a stream",
                Section::Cameras,
            ),
            (
                "save",
                "Recording setup",
                "Check storage or edit the recording policy",
                Section::Recording,
            ),
        ] {
            let setup = button(icon, title, tip);
            setup.set_can_focus(true);
            class(&setup, "outline");
            let weak = window.downgrade();
            let edit = edit.clone();
            setup.connect_clicked(move |_| {
                if let Some(window) = weak.upgrade() {
                    edit(&window, section);
                }
            });
            controls.add(&setup);
        }
        body.add(&controls);
    }

    window.add(&body);
    let weak = window.downgrade();
    close.connect_clicked(move |_| {
        if let Some(window) = weak.upgrade() {
            window.close();
        }
    });
    let parent = parent.downgrade();
    window.connect_key_press_event(move |window, event| {
        use gdk::keys::constants as key;
        let ctrl = event.state().contains(gdk::ModifierType::CONTROL_MASK);
        if ctrl && matches!(event.keyval(), key::q | key::Q) {
            window.close();
            if let Some(parent) = parent.upgrade() {
                parent.close();
            }
            return glib::Propagation::Stop;
        }
        if event.keyval() == key::Escape || (ctrl && event.keyval() == key::comma) {
            window.close();
            glib::Propagation::Stop
        } else {
            glib::Propagation::Proceed
        }
    });
    window.show_all();
    window.present();
}

pub fn control(
    parent: &Window,
    wall: &Rc<Wall>,
    profile: Profile,
    appearance: Rc<Appearance>,
    edit: impl Fn(&Window, Section) + 'static,
) -> Button {
    let edit = Rc::new(edit);
    let saving = Rc::new(Cell::new(false));
    let settings = button("settings", "Settings", "Wall settings  (Ctrl+,)");
    class(&settings, "preferences");
    settings.set_can_focus(true);
    if let Some(accessible) = settings.accessible() {
        accessible.set_name("Wall settings");
    }
    let parent = parent.downgrade();
    let wall = Rc::downgrade(wall);
    settings.connect_clicked(move |_| {
        if let (Some(parent), Some(wall)) = (parent.upgrade(), wall.upgrade()) {
            show(
                &parent,
                &wall,
                profile,
                edit.clone(),
                saving.clone(),
                &appearance,
            );
        }
    });
    settings
}
