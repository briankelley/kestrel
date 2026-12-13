//! Viewer-only preferences stay independent of camera and recording setup.
mod startup;
use crate::setup::Section;

use crate::{wall::Wall, widgets::*};
use gtk::{gdk, prelude::*, Button, CheckButton, Window};
use startup::Login;
use std::rc::Rc;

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

fn startup(section: &gtk::Box, profile: Profile) {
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
    let Ok(login) = Login::installed() else {
        return status.set_text("Use the installed viewer to set up automatic launch.");
    };
    let Ok(enabled) = login.enabled() else {
        return status.set_text("Manage this item in your desktop’s Startup Applications.");
    };
    enable.set_active(enabled);
    enable.set_sensitive(true);
    status.set_text("Opens the grid on this desktop. Recording runs separately.");
    enable.connect_toggled(move |check| {
        if !check.is_sensitive() {
            return;
        }
        let enabled = check.is_active();
        if login.set(enabled).is_ok() {
            status.set_text(if enabled {
                "The wall will open after your next desktop sign-in."
            } else {
                "Open Kestrel from the desktop menu when you need it."
            });
        } else {
            check.set_sensitive(false);
            check.set_active(login.enabled().unwrap_or(!enabled));
            class(&status, "zone-warning");
            status.set_text("Couldn’t confirm the change. Check Startup Applications.");
        }
    });
}

fn layout(section: &gtk::Box, wall: &Rc<Wall>) {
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

fn show(parent: &Window, wall: &Rc<Wall>, profile: Profile, edit: Editor) {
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
    layout(&look, wall);
    let labels = CheckButton::with_label("Show camera names and live indicators");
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
    startup(&login, profile);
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
            window.hide();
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
    edit: impl Fn(&Window, Section) + 'static,
) -> Button {
    let edit = Rc::new(edit);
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
            show(&parent, &wall, profile, edit.clone());
        }
    });
    settings
}
