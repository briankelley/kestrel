//! Viewer-only preferences stay independent of camera and recording setup.
mod detection;
mod startup;
use crate::model::Config;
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

#[derive(Clone, Copy)]
pub enum Route {
    Setup(Section),
    Devices(usize),
    Streams,
    Zones(usize),
    Alerts,
    Web,
    Shortcuts,
}
type Editor = Rc<dyn Fn(&Window, Route)>;

fn picker(parent: &gtk::Box, cfg: &Config, selected: usize) -> gtk::ComboBoxText {
    let line = row(10);
    line.add(&label("Camera", "footstrong"));
    let choose = gtk::ComboBoxText::new();
    if let Some(a) = choose.accessible() {
        a.set_name("Camera");
    }
    for camera in &cfg.camera {
        choose.append_text(&camera_title(cfg, camera));
    }
    choose.connect_changed(|choose| choose.set_tooltip_text(choose.active_text().as_deref()));
    choose.set_active(Some(selected as u32));
    if let Some(cell) = choose
        .cells()
        .first()
        .and_then(|c| c.downcast_ref::<gtk::CellRendererText>())
    {
        cell.set_ellipsize(gtk::pango::EllipsizeMode::End);
        cell.set_max_width_chars(30);
    }
    line.pack_start(&choose, true, true, 0);
    parent.add(&line);
    choose
}

struct Pages {
    window: Window,
    nav: gtk::Box,
    stack: gtk::Stack,
    route: Editor,
}
impl Pages {
    fn page(&self, id: &'static str, symbol: &str, title: &str) -> gtk::Box {
        let button = button(symbol, title, title);
        class(&button, "side-tab");
        if let Some(content) = button.child() {
            content.set_halign(gtk::Align::Start);
        }
        button.set_can_focus(true);
        let content = col(15);
        content.set_border_width(21);
        content.add(&line(title, "heading"));
        let viewport = gtk::ScrolledWindow::new(None::<&gtk::Adjustment>, None::<&gtk::Adjustment>);
        viewport.set_policy(gtk::PolicyType::Never, gtk::PolicyType::Automatic);
        viewport.add(&content);
        self.stack.add_named(&viewport, id);
        let stack = self.stack.downgrade();
        button.connect_clicked(move |_| {
            if let Some(stack) = stack.upgrade() {
                stack.set_visible_child_name(id)
            }
        });
        let weak = button.downgrade();
        self.stack.connect_visible_child_name_notify(move |s| {
            if let Some(btn) = weak.upgrade() {
                active(&btn, s.visible_child_name().as_deref() == Some(id));
            }
        });
        self.nav.add(&button);
        active(&button, id == "wall");
        content
    }
    fn action(
        &self,
        page: &gtk::Box,
        title: &str,
        detail: &str,
        route: impl Fn() -> Route + 'static,
    ) -> Button {
        let button = Button::new();
        button.set_can_focus(true);
        class(&button, "setup-link");
        let group = row(12);
        let names = col(5);
        names.add(&line(title, "evtitle"));
        names.add(&line(detail, "dim"));
        group.pack_start(&names, true, true, 0);
        group.add(&icon("right", 15));
        button.add(&group);
        if let Some(a) = button.accessible() {
            a.set_name(title);
        }
        let owner = self.window.downgrade();
        let edit = self.route.clone();
        button.connect_clicked(move |_| {
            let Some(window) = owner.upgrade() else {
                return;
            };
            let action = route();
            let Some(parent) = window.transient_for() else {
                return;
            };
            window.close();
            edit(&parent, action);
        });
        page.add(&button);
        button
    }
}

struct DialogState {
    saving: Rc<Cell<bool>>,
    classifier: Rc<detection::Session>,
    appearance: Rc<Appearance>,
}

fn show(
    parent: &Window,
    wall: &Rc<Wall>,
    profile: Profile,
    cfg: Rc<Config>,
    edit: Editor,
    state: &DialogState,
) {
    let saving = state.saving.clone();
    let classifier = state.classifier.clone();
    if wall.arranging() || wall.editing() {
        return;
    }
    let window = Window::new(gtk::WindowType::Toplevel);
    window.set_title("Kestrel · Settings");
    window.set_transient_for(Some(parent));
    window.set_destroy_with_parent(true);
    window.set_modal(true);
    window.set_decorated(false);
    window.set_default_size(785, 490);
    window.set_type_hint(gdk::WindowTypeHint::Dialog);
    window.set_position(gtk::WindowPosition::CenterOnParent);
    class(&window, "sharing");
    class(&window, "wall-settings");
    let body = col(0);
    let header = row(10);
    header.set_border_width(12);
    header.add(&icon("settings", 21));
    header.add(&label("Settings", "heading"));
    spacer(&header);
    let close = button("close", "Close  ·  Esc", "Close settings");
    close.set_can_focus(true);
    class(&close, "outline");
    header.add(&close);
    body.add(&header);
    body.add(&gtk::Separator::new(gtk::Orientation::Horizontal));
    let content = row(0);
    body.pack_start(&content, true, true, 0);
    let stack = gtk::Stack::new();
    stack.set_size_request(490, 360);
    let nav = col(5);
    nav.set_border_width(12);
    nav.set_width_request(178);
    content.add(&nav);
    content.add(&gtk::Separator::new(gtk::Orientation::Vertical));
    content.pack_start(&stack, true, true, 0);
    let pages = Pages {
        window: window.clone(),
        stack,
        nav,
        route: edit,
    };
    let look = pages.page("wall", "wall", "Camera wall");
    let appearance = col(10);
    class(&appearance, "device-card");
    appearance.add(&line("Layout and labels", "device-title"));
    layout(&appearance, wall, &state.appearance);
    let labels = CheckButton::with_label("Show camera names and live indicators");
    state.appearance.labels.set(Some(&labels));
    labels.set_active(wall.labels_visible());
    let selected = wall.focus.get().unwrap_or(0);
    let wall = wall.clone();
    labels.connect_toggled(move |control| {
        if control.is_active() != wall.labels_visible() {
            wall.toggle_labels();
        }
    });
    appearance.add(&labels);
    if !matches!(profile, Profile::Default) {
        appearance.add(&line("Grid changes last for this session.", "dim"));
    }
    look.add(&appearance);
    let login = col(5);
    class(&login, "device-card");
    login.add(&line("Desktop sign-in", "device-title"));
    startup(&login, profile, saving);
    look.add(&login);
    pages.action(
        &look,
        "Mouse and keyboard",
        "Shortcuts for the wall, playback and zones",
        || Route::Shortcuts,
    );
    if !matches!(profile, Profile::Samples) {
        let devices = pages.page("devices", "camera", "Cameras");
        let which = picker(&devices, &cfg, selected);
        let target = which.clone();
        let controls = pages.action(
            &devices,
            "Camera controls",
            "Image, exposure, day/night, encoding and motion grid",
            move || Route::Devices(target.active().unwrap_or(0) as usize),
        );
        let cameras = cfg.clone();
        let update = move |combo: &gtk::ComboBoxText| {
            let ok = combo.active().is_some_and(|i| {
                kestrel_wall::inventory::isapi::supported(&cameras.camera[i as usize])
            });
            controls.set_sensitive(ok);
            controls
                .set_tooltip_text((!ok).then_some("This camera needs a supported ISAPI address."));
        };
        update(&which);
        which.connect_changed(update);
        pages.action(
            &devices,
            "Stream details",
            "See live decoding, resolution, health and device surveys",
            || Route::Streams,
        );
        pages.action(
            &devices,
            "Camera setup",
            "Add cameras or edit names, video formats and pixel shape",
            || Route::Setup(Section::Cameras),
        );
        let capture = pages.page("recording", "save", "Recording");
        pages
            .action(
                &capture,
                "Per-camera recording",
                "Motion or continuous capture, retention and trigger buffers",
                || Route::Setup(Section::PerCamera),
            )
            .set_sensitive(cfg.store.is_some());
        pages.action(
            &capture,
            "Storage and defaults",
            "Set the recording location and default policy",
            || Route::Setup(Section::Recording),
        );
        capture.add(&line(
            "To keep footage independently of automatic cleanup, use Save a copy in Events or Recordings and choose a folder outside the recording store.",
            "dim",
        ));
        let motion = pages.page("motion", "zones", "Motion zones");
        let which = picker(&motion, &cfg, selected);
        motion.add(&line("Draw over full-frame video. Choose independent Watch and Ignore regions, sensitivity and detection rules for each schedule.","dim"));
        pages.action(
            &motion,
            "Edit on live video",
            "Open the selected camera’s zone editor",
            move || Route::Zones(which.active().unwrap_or(0) as usize),
        );
        motion.add(&line(
            "To try a rule on a saved clip, open Events and press Z during playback.",
            "dim",
        ));
        let detection = pages.page("objects", "pulse", "Object labels");
        if cfg.store.is_some() && cfg.any_motion() {
            detection::Panel::new(&detection, cfg.clone(), selected, classifier)
                .connect(&detection);
        } else {
            detection.add(&line(
                "Enable motion recording on a camera to classify events.",
                "dim",
            ));
        }
        let notices = pages.page("alerts", "bell", "Alerts & access");
        let (title, details) = if cfg.any_motion() {
            (
                "Recorder and alerts",
                "Choose cameras, quiet hours, desktop notices and sound",
            )
        } else {
            ("Recorder status", "Check continuous recording and storage")
        };
        pages
            .action(&notices, title, details, || Route::Alerts)
            .set_sensitive(cfg.store.is_some());
        pages.action(
            &notices,
            "Web access",
            "Manage existing viewing permissions and temporary access",
            || Route::Web,
        );
    }
    pages.stack.set_visible_child_name("wall");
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
    cfg: Rc<Config>,
    appearance: Rc<Appearance>,
    edit: impl Fn(&Window, Route) + 'static,
) -> Button {
    let edit = Rc::new(edit);
    let state = DialogState {
        saving: Rc::new(Cell::new(false)),
        classifier: Rc::new(detection::Session::default()),
        appearance,
    };
    let settings = button("settings", "Settings", "Settings  (Ctrl+,)");
    class(&settings, "preferences");
    settings.set_can_focus(true);
    if let Some(accessible) = settings.accessible() {
        accessible.set_name("Settings");
    }
    let parent = parent.downgrade();
    let wall = Rc::downgrade(wall);
    settings.connect_clicked(move |_| {
        if let (Some(parent), Some(wall)) = (parent.upgrade(), wall.upgrade()) {
            show(&parent, &wall, profile, cfg.clone(), edit.clone(), &state);
        }
    });
    settings
}
