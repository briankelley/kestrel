//! Opening Cameras loads local snapshots. Refresh and controls contact a device.
use crate::{model::Config, widgets::*};
use gtk::{prelude::*, Button, Label, Stack};
use kestrel_wall::inventory::{
    self,
    isapi::{self, SaveState},
    Motion, Survey,
};
use std::{
    cell::{Cell, RefCell},
    path::Path,
    rc::Rc,
};

pub(super) fn codec(value: &str) -> &'static str {
    // Both Config and Survey validate these values.
    if value == "h265" {
        "H.265"
    } else {
        "H.264"
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct Format {
    size: (i32, i32),
    codec: &'static str,
}

impl Format {
    fn description(self) -> String {
        format!("{} × {}    /    {}", self.size.0, self.size.1, self.codec)
    }

    fn comparison(self, live: Option<Self>) -> String {
        let Some(live) = live else {
            return "Live format unavailable".into();
        };
        let difference = match (live.size != self.size, live.codec != self.codec) {
            (false, false) => return "Live frame size and codec match the survey".into(),
            (true, false) => "Frame size differs",
            (false, true) => "Codec differs",
            (true, true) => "Frame size and codec differ",
        };
        format!("Live    {}    ·    {difference}", live.description())
    }
}

fn image_control(name: &str) -> &str {
    match name {
        "WhiteBalance" => "White balance",
        "IrcutFilter" => "IR cut filter",
        "WDR" => "Wide dynamic range",
        "BLC" => "Backlight compensation",
        "HLC" => "Highlight compensation",
        "NoiseReduce" => "Noise reduction",
        "ImageFlip" => "Image flip",
        "DigitalZoom" => "Digital zoom",
        "LensDistortionCorrection" => "Lens correction",
        "PowerLineFrequency" => "Power frequency",
        _ => name,
    }
}

fn motion_description(motion: Option<&Motion>) -> String {
    let Some(m) = motion else {
        return "Not reported".into();
    };
    let state = if m.enabled { "On" } else { "Off" };
    let mut text = format!("{state}    /    {} × {} grid", m.columns, m.rows);
    if let Some(level) = m.sensitivity {
        text.push_str(&format!("    /    Sensitivity {level}"));
    }
    text
}

fn text(parent: &gtk::Box, style: &str) -> Label {
    let widget = label("", style);
    widget.set_xalign(0.);
    widget.set_line_wrap(true);
    widget.set_line_wrap_mode(gtk::pango::WrapMode::WordChar);
    widget.set_max_width_chars(65);
    parent.add(&widget);
    widget
}

fn group(parent: &gtk::Box, title: &str) -> gtk::Box {
    let panel = col(6);
    class(&panel, "device-card");
    let heading = label(title, "device-title");
    heading.set_xalign(0.);
    panel.add(&heading);
    parent.add(&panel);
    panel
}

pub(super) struct Card {
    name: Label,
    date: Label,
    model: Label,
    stream: Label,
    live: Label,
    selected: Cell<Option<usize>>,
    compared: Cell<Option<Format>>,
    reading: Cell<Option<usize>>,
    status: Label,
    page_error: Label,
    page_request: Cell<u64>,
    levels: Label,
    formats: Vec<Cell<Option<Format>>>,
    motion: Label,
    image: Label,
}

impl Card {
    pub(super) fn observe(&self, i: usize, codec: &'static str, size: Option<(i32, i32)>) {
        let live = size.map(|size| Format { size, codec });
        if self.formats[i].replace(live) != live {
            if let Some(survey) = self
                .compared
                .get()
                .filter(|_| self.selected.get() == Some(i))
            {
                self.compare(survey, live);
            }
        }
    }

    fn compare(&self, survey: Format, live: Option<Format>) {
        self.live.set_text(&survey.comparison(live));
        super::style(&self.live, "healthy", live == Some(survey));
        super::style(&self.live, "signal", live.is_some_and(|f| f != survey));
    }

    fn select(&self, i: usize, camera: &crate::model::Camera, survey: Option<&Survey>) {
        self.selected.set(Some(i));
        self.name.set_text(&camera.name);
        self.name.set_tooltip_text(Some(&camera.name));
        self.levels.hide();
        self.message(
            match self.reading.get() {
                Some(index) if index == i => "Reading details from this camera…",
                Some(_) => "A survey is running on another camera.",
                None if !isapi::supported(camera) => {
                    "Live refresh requires an ISAPI stream on a private IPv4 address."
                }
                None => "Surveys use verified HTTPS. Camera controls start with HTTPS.",
            },
            false,
        );
        if let Some(survey) = survey {
            self.update(survey);
        } else {
            self.compared.set(None);
            self.date.set_text("No saved survey");
            self.model.set_text("No device details yet");
            self.stream.set_text(if isapi::supported(camera) {
                "Refresh to read settings from an ISAPI camera."
            } else {
                "Import a survey or visit the camera page."
            });
            self.live.set_text("");
            super::style(&self.live, "healthy", false);
            super::style(&self.live, "signal", false);
            self.motion.set_text("Not reported");
            self.image.set_text("Not reported");
        }
    }

    fn message(&self, text: &str, warning: bool) {
        self.status.set_text(text);
        super::style(&self.status, "signal", warning);
    }

    // A retry or leaving the card invalidates earlier browser callbacks,
    // even if the user opens the same camera again before they finish.
    fn reset_page(&self) -> u64 {
        let request = self.page_request.get().wrapping_add(1);
        self.page_request.set(request);
        self.page_error.hide();
        request
    }

    fn update(&self, survey: &Survey) {
        let Some(i) = self.selected.get() else { return };
        let date = glib::DateTime::from_unix_local(survey.observed_at)
            .and_then(|date| date.format("%b %d, %Y   %H:%M"))
            .map(|date| format!("Surveyed {date}"))
            .unwrap_or_else(|_| "Survey date unavailable".into());
        self.date.set_text(&date);
        self.model.set_text(&format!(
            "{}    /    Firmware {}",
            survey.model, survey.firmware
        ));
        let saved = Format {
            size: (i32::from(survey.width), i32::from(survey.height)),
            codec: codec(&survey.codec),
        };
        self.stream
            .set_text(&format!("Survey    {}", saved.description()));
        self.compared.set(Some(saved));
        self.compare(saved, self.formats[i].get());
        self.motion
            .set_text(&motion_description(survey.motion.as_ref()));
        let items: Vec<_> = survey
            .image
            .iter()
            .map(|item| image_control(item).replace(' ', "\u{a0}"))
            .collect();
        if items.is_empty() {
            self.image.set_text("Not reported");
        } else {
            self.image.set_text(&items.join(",  "));
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Refresh {
    Idle,
    Reading,
    Queued,
}

impl Refresh {
    // A burst of map events while a worker is reading needs one more
    // complete pass. Never display the superseded batch in between.
    fn request(state: &Cell<Self>) -> bool {
        if state.get() == Self::Idle {
            state.set(Self::Reading);
            true
        } else {
            state.set(Self::Queued);
            false
        }
    }

    fn repeat(state: &Cell<Self>) -> bool {
        let again = state.get() == Self::Queued;
        state.set(if again { Self::Reading } else { Self::Idle });
        again
    }
}

type Saved = Rc<RefCell<Vec<Option<Survey>>>>;

// A new panel visit can load a more recent disk snapshot while a read is in flight.
fn remember(entry: &mut Option<Survey>, reading: &isapi::Reading) -> bool {
    if entry
        .as_ref()
        .is_some_and(|old| old.observed_at > reading.survey.observed_at)
    {
        return false;
    }
    match &reading.state {
        SaveState::Saved => *entry = Some(reading.survey.clone()),
        SaveState::Unconfirmed(active) => entry.clone_from(active),
        SaveState::Partial | SaveState::NotSaved => {}
    }
    true
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Operation {
    Survey,
    Controls,
}

fn login_prompt(camera: &crate::model::Camera, operation: Operation) -> Option<String> {
    let origin = isapi::survey_origin(camera)?;
    let purpose = match operation {
        Operation::Survey => "a read-only survey",
        Operation::Controls => "camera controls",
    };
    Some(format!(
        "Use the stream login at {}:443 for {purpose}? Only continue if this web service belongs to the same camera.",
        origin.trim_end_matches('/')
    ))
}

pub(super) fn controls_prompt(camera: &crate::model::Camera) -> Option<String> {
    login_prompt(camera, Operation::Controls)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Permission {
    Required,
    Asking(usize),
    Granted(usize),
}

// The camera list, stream URLs and login are immutable for this panel. A
// grant covers just the selected entry and expires when its card is hidden.
fn confirm_login(
    operation: Operation,
    footer: &Stack,
    read: &Button,
    cameras: &[crate::model::Camera],
    selected: impl Fn() -> Option<usize> + 'static,
    start: impl Fn(&Button, usize) + 'static,
) {
    let prompts = cameras
        .iter()
        .map(|camera| login_prompt(camera, operation))
        .collect::<Vec<_>>();
    let question = row(10);
    let message = text(&question, "status-field");
    message.set_max_width_chars(46);
    let cancel = Button::with_label("Cancel");
    let (name, title) = match operation {
        Operation::Survey => ("confirm", "Use login and refresh"),
        Operation::Controls => ("confirm-controls", "Use login for controls"),
    };
    let allow = Button::with_label(title);
    class(&cancel, "outline");
    class(&allow, "primary");
    for choice in [&cancel, &allow] {
        choice.set_valign(gtk::Align::Center);
        question.add(choice);
    }
    footer.add_named(&question, name);
    let permission = Rc::new(Cell::new(Permission::Required));
    let reset = permission.clone();
    footer.connect_unmap(move |footer| {
        reset.set(Permission::Required);
        footer.set_visible_child_name("actions");
    });
    let selected = Rc::new(selected);
    let start = Rc::new(start);
    for (button, accept) in [(&cancel, false), (&allow, true)] {
        let permission = permission.clone();
        let footer = footer.downgrade();
        let read = read.downgrade();
        let selected = selected.clone();
        let start = start.clone();
        button.connect_clicked(move |button| {
            let (Some(footer), Some(read)) = (footer.upgrade(), read.upgrade()) else {
                return;
            };
            if !button.is_mapped() {
                return;
            }
            let Permission::Asking(i) = permission.replace(Permission::Required) else {
                return;
            };
            footer.set_visible_child_name("actions");
            read.grab_focus();
            if accept && selected() == Some(i) && read.is_mapped() && read.is_sensitive() {
                permission.set(Permission::Granted(i));
                start(&read, i);
            }
        });
    }
    let footer = footer.downgrade();
    read.connect_clicked(move |button| {
        let (Some(footer), Some(i)) = (footer.upgrade(), selected()) else {
            return;
        };
        let Some(Some(prompt)) = prompts.get(i) else {
            return;
        };
        if !button.is_mapped() || !button.is_sensitive() {
            return;
        }
        if permission.get() == Permission::Granted(i) {
            start(button, i);
            return;
        }
        permission.set(Permission::Asking(i));
        message.set_text(prompt);
        footer.set_visible_child_name(name);
        cancel.grab_focus();
    });
}

fn connect_actions(
    path: &Path,
    cfg: &Config,
    card: &Rc<Card>,
    saved: &Saved,
    (read, open, footer): (&Button, &Button, &Stack),
    pending: Rc<Cell<Refresh>>,
) {
    let cameras = Rc::new(cfg.camera.clone());
    let selected = card.clone();
    let devices = cameras.clone();
    open.connect_clicked(move |_| {
        let Some(i) = selected.selected.get() else {
            return;
        };
        let Some(url) = isapi::portal(&devices[i]) else {
            return;
        };
        let request = selected.reset_page();
        let view = selected.clone();
        gtk::gio::AppInfo::launch_default_for_uri_async(
            &url,
            None::<&gtk::gio::AppLaunchContext>,
            None::<&gtk::gio::Cancellable>,
            move |result| {
                if result.is_err()
                    && view.selected.get() == Some(i)
                    && view.page_request.get() == request
                {
                    view.page_error.show();
                }
            },
        );
    });
    let path = path.to_owned();
    let (user, password) = (cfg.username.clone(), cfg.password.clone());
    let display = card.clone();
    let saved = saved.clone();
    let start = move |button: &Button, i: usize| {
        display.reading.set(Some(i));
        button.set_sensitive(false);
        display.message("Reading details from this camera…", false);
        let button = button.downgrade();
        let view = display.clone();
        let saved = saved.clone();
        let camera = cameras[i].clone();
        let path = path.clone();
        let (user, password) = (user.clone(), password.clone());
        let devices = cameras.clone();
        let pending = pending.clone();
        glib::MainContext::ref_thread_default().spawn_local(async move {
            let result =
                gtk::gio::spawn_blocking(move || isapi::refresh(&path, &camera, &user, &password))
                    .await
                    .unwrap_or(Err("Could not finish the survey."));
            view.reading.set(None);
            let Some(button) = button.upgrade() else {
                return;
            };
            button.set_sensitive(true);
            let result = result.and_then(|reading| {
                // A disk batch started before publication must not restore stale data.
                if matches!(reading.state, SaveState::Saved | SaveState::Unconfirmed(_))
                    && pending.get() != Refresh::Idle
                {
                    pending.set(Refresh::Queued);
                }
                if remember(&mut saved.borrow_mut()[i], &reading) {
                    Ok(reading)
                } else {
                    Err("A newer survey was loaded.")
                }
            });
            let Some(current) = view.selected.get() else {
                return;
            };
            if current != i {
                view.select(current, &devices[current], saved.borrow()[current].as_ref());
                return;
            }
            match result {
                Ok(reading) => {
                    view.update(&reading.survey);
                    let levels = reading
                        .levels
                        .into_iter()
                        .map(|(name, n)| format!("{name} {n}"))
                        .collect::<Vec<_>>()
                        .join("    /    ");
                    view.levels.set_text(&levels);
                    view.levels.set_visible(!levels.is_empty());
                    match reading.state {
                        SaveState::Partial => {
                            view.message("Partial survey. No saved details were replaced.", true)
                        }
                        SaveState::NotSaved => {
                            view.message("Survey read. The local snapshot was not replaced.", true)
                        }
                        SaveState::Unconfirmed(_) => {
                            view.message("Survey read. Could not confirm the local save.", true)
                        }
                        SaveState::Saved if levels.is_empty() => {
                            view.message("Survey saved.", false)
                        }
                        SaveState::Saved => view.message(
                            "Survey saved. Picture levels are shown for this visit only.",
                            false,
                        ),
                    }
                }
                Err(message) => view.message(message, true),
            }
        });
    };
    let card = card.clone();
    confirm_login(
        Operation::Survey,
        footer,
        read,
        &cfg.camera,
        move || card.selected.get().filter(|_| card.reading.get().is_none()),
        start,
    );
}

/// Only the video format can be checked against the active stream.
pub(super) fn attach(
    path: &Path,
    cfg: &Config,
    panel: &gtk::Popover,
    stack: &Stack,
    buttons: Vec<Button>,
) -> Rc<Card> {
    let detail = col(12);
    let title = row(10);
    let back = button("back", "Streams", "Return to live stream details");
    back.set_can_focus(true);
    class(&back, "outline");
    title.add(&back);
    let name = label("", "heading");
    name.set_xalign(0.);
    name.set_single_line_mode(true);
    name.set_ellipsize(gtk::pango::EllipsizeMode::End);
    name.set_max_width_chars(26);
    title.pack_start(&name, true, true, 0);
    let date = label("", "dim");
    title.add(&date);
    detail.add(&title);
    let scroll = super::panel_scroll(panel, 340);
    let body = col(10);
    let device = group(&body, "Device");
    let model = text(&device, "evtitle");
    let stream = text(&device, "dim");
    let live = text(&device, "status-field");
    let detection = group(&body, "Camera motion detection");
    let motion = text(&detection, "status-field");
    text(&detection, "dim").set_text(
        "Kestrel detects motion separately. Right-click this camera on the wall to edit its zones.",
    );
    let controls = group(&body, "Image controls reported by the camera");
    let levels = text(&controls, "evtitle");
    levels.set_no_show_all(true);
    let image = text(&controls, "status-field");
    scroll.add(&body);
    detail.pack_start(&scroll, true, true, 0);
    let actions = row(8);
    let read = button(
        "pulse",
        "Refresh details",
        "Read this device over ISAPI and save a complete survey locally",
    );
    let open = button(
        "globe",
        "Camera page",
        "Open this camera in the default browser without sending a login",
    );
    let controls = button(
        "settings",
        "Camera controls",
        "Edit picture, stream and motion settings on this device",
    );
    class(&controls, "primary");
    class(&read, "outline");
    class(&open, "outline");
    for action in [&controls, &read, &open] {
        action.set_can_focus(true);
        action.set_no_show_all(true);
        actions.add(action);
    }
    let messages = col(2);
    messages.set_valign(gtk::Align::Center);
    let status = text(&messages, "dim");
    status.set_max_width_chars(40);
    let page_error = text(&messages, "dim");
    class(&page_error, "signal");
    page_error.set_no_show_all(true);
    page_error.set_max_width_chars(40);
    page_error.set_text("Could not open the camera page in a browser.");
    if let Some(accessible) = page_error.accessible() {
        accessible.set_role(gtk::atk::Role::Alert);
    }
    let command_group = col(2);
    command_group.add(&actions);
    command_group.add(&messages);
    let footer = Stack::new();
    footer.add_named(&command_group, "actions");
    detail.add(&footer);
    stack.add_named(&detail, "device");
    let display = Rc::new(Card {
        name,
        date,
        model,
        stream,
        live,
        selected: Cell::new(None),
        compared: Cell::new(None),
        reading: Cell::new(None),
        status,
        page_error,
        page_request: Cell::new(0),
        levels,
        formats: vec![Cell::new(None); cfg.camera.len()],
        motion,
        image,
    });
    {
        let card = display.clone();
        let panel = panel.downgrade();
        let path = path.to_owned();
        let config = cfg.clone();
        confirm_login(
            Operation::Controls,
            &footer,
            &controls,
            &cfg.camera,
            move || card.selected.get(),
            move |_, i| {
                let Some(panel) = panel.upgrade() else {
                    return;
                };
                let Some(parent) = panel
                    .toplevel()
                    .and_then(|w| w.downcast::<gtk::Window>().ok())
                else {
                    return;
                };
                panel.popdown();
                super::camera_controls::show_confirmed(&parent, &path, &config, i);
            },
        );
    }
    let card = display.clone();
    detail.connect_unmap(move |_| {
        card.reset_page();
    });
    let surveys = Rc::new(RefCell::new(Vec::<Option<Survey>>::new()));
    let pending = Rc::new(Cell::new(Refresh::Idle));
    connect_actions(
        path,
        cfg,
        &display,
        &surveys,
        (&read, &open, &footer),
        pending.clone(),
    );
    for (i, link) in buttons.iter().enumerate() {
        let target = stack.downgrade();
        let display = display.clone();
        let camera = cfg.camera[i].clone();
        let read = read.clone();
        let open = open.clone();
        let controls = controls.clone();
        let surveys = surveys.clone();
        let back = back.downgrade();
        let adjustment = scroll.vadjustment();
        link.connect_clicked(move |_| {
            let Some(stack) = target.upgrade() else {
                return;
            };
            if let Some(data) = surveys.borrow().get(i) {
                controls.set_visible(isapi::supported(&camera));
                read.set_visible(isapi::supported(&camera));
                open.set_visible(isapi::portal(&camera).is_some());
                display.select(i, &camera, data.as_ref());
                stack.set_visible_child_name("device");
                adjustment.set_value(0.);
                if let Some(button) = back.upgrade() {
                    button.grab_focus();
                }
            }
        });
    }
    let links = Rc::new(buttons);
    let target = stack.downgrade();
    let restore = links.iter().map(|b| b.downgrade()).collect::<Vec<_>>();
    let card = display.clone();
    back.connect_clicked(move |_| {
        if let Some(stack) = target.upgrade() {
            stack.set_visible_child_name("streams");
            if let Some(i) = card.selected.take() {
                if let Some(link) = restore[i].upgrade() {
                    link.grab_focus();
                }
            }
        }
    });
    let card = display.clone();
    stack.connect_unmap(move |stack| {
        card.selected.set(None);
        for format in &card.formats {
            format.set(None);
        }
        stack.set_visible_child_name("streams");
    });
    // No concurrent refreshes or unbounded work on repeated open/close.
    let path = path.to_owned();
    let cameras = cfg.camera.clone();
    stack.connect_map(move |_| {
        if !Refresh::request(&pending) {
            return;
        }
        let path = path.clone();
        let cameras = cameras.clone();
        let pending = pending.clone();
        let links = links.clone();
        let surveys = surveys.clone();
        for link in links.iter() {
            link.hide();
        }
        glib::MainContext::ref_thread_default().spawn_local(async move {
            let result = loop {
                let cameras = cameras.clone();
                let path = path.clone();
                let batch = gtk::gio::spawn_blocking(move || {
                    cameras
                        .iter()
                        .map(|cam| inventory::load(&path, cam).ok().flatten())
                        .collect::<Vec<_>>()
                })
                .await;
                if !Refresh::repeat(&pending) {
                    break batch;
                }
            };
            if let Ok(data) = result {
                for ((link, entry), camera) in links.iter().zip(&data).zip(&cameras) {
                    link.set_visible(entry.is_some() || isapi::portal(camera).is_some());
                }
                surveys.replace(data);
            }
        });
    });
    display
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cameras() -> Vec<crate::model::Camera> {
        let mut cameras = Config::parse(include_str!("../../cameras.example.toml"))
            .unwrap()
            .camera;
        cameras[0].url = "rtsp://192.168.1.2:8554/Streaming/Channels/101?token=hidden".into();
        cameras[1].url = "rtsps://192.168.1.2:322/Streaming/Channels/102".into();
        cameras
    }

    #[test]
    fn consent_shows_only_the_validated_web_service() {
        let cameras = cameras();
        for camera in cameras.iter().take(2) {
            for operation in [Operation::Survey, Operation::Controls] {
                let text = login_prompt(camera, operation).unwrap();
                assert!(text.contains("https://192.168.1.2:443"));
                assert!(
                    !text.contains("hidden")
                        && !text.contains("8554")
                        && !text.contains("Channels")
                );
                assert!(!text.contains("http://"));
            }
        }
        let mut unsupported = cameras[0].clone();
        unsupported.url = "rtsp://192.168.1.2/stream".into();
        assert!(login_prompt(&unsupported, Operation::Survey).is_none());
    }

    #[test]
    #[ignore = "requires an isolated GTK display"]
    fn survey_waits_for_device_specific_consent() {
        use std::net::{TcpListener, TcpStream};
        gtk::init().unwrap();
        let window = gtk::Window::new(gtk::WindowType::Toplevel);
        let footer = Stack::new();
        let read = Button::with_label("Refresh details");
        footer.add_named(&read, "actions");
        window.add(&footer);
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        listener.set_nonblocking(true).unwrap();
        let address = listener.local_addr().unwrap();
        let selected = Rc::new(Cell::new(Some(0)));
        let device = selected.clone();
        // Substitute loopback for the worker. No connection may reach this
        // socket on cancel, stale selection, or a hidden confirmation.
        confirm_login(
            Operation::Survey,
            &footer,
            &read,
            &cameras(),
            move || device.get(),
            move |_, _| {
                let _ = TcpStream::connect(address).unwrap();
            },
        );
        window.show_all();
        let page = footer
            .child_by_name("confirm")
            .unwrap()
            .downcast::<gtk::Box>()
            .unwrap();
        let buttons = page
            .children()
            .into_iter()
            .filter_map(|w| w.downcast::<Button>().ok())
            .collect::<Vec<_>>();
        let (cancel, allow) = (&buttons[0], &buttons[1]);
        let quiet = || {
            assert_eq!(
                listener.accept().unwrap_err().kind(),
                std::io::ErrorKind::WouldBlock
            )
        };

        read.emit_clicked();
        assert!(cancel.is_mapped() && cancel.is_focus());
        quiet();
        cancel.emit_clicked();
        allow.emit_clicked();
        quiet();
        read.emit_clicked();
        selected.set(Some(1));
        allow.emit_clicked();
        quiet();
        read.emit_clicked();
        quiet();
        allow.emit_clicked();
        listener.accept().unwrap();
        read.emit_clicked();
        listener.accept().unwrap();
        selected.set(Some(0));
        read.emit_clicked();
        quiet();
        allow.emit_clicked();
        listener.accept().unwrap();
        footer.hide();
        footer.show();
        read.emit_clicked();
        quiet();
        footer.hide();
        allow.emit_clicked();
        quiet();
        footer.show();
        assert!(read.is_mapped() && !allow.is_mapped());
        read.emit_clicked();
        assert!(!read.is_mapped() && allow.is_mapped());
        quiet();
        allow.emit_clicked();
        listener.accept().unwrap();
        quiet();
        window.close();
    }

    #[test]
    fn rapid_reopens_coalesce_without_losing_the_last_refresh() {
        let state = Cell::new(Refresh::Idle);
        assert!(Refresh::request(&state));
        for _ in 0..10 {
            assert!(!Refresh::request(&state));
        }
        assert!(Refresh::repeat(&state));
        assert!(!Refresh::request(&state));
        assert!(Refresh::repeat(&state));
        assert!(!Refresh::repeat(&state));
        assert!(Refresh::request(&state));
    }

    #[test]
    fn unavailable_video_never_confirms_or_contradicts_a_survey() {
        let survey = Format {
            size: (360, 288),
            codec: codec("h264"),
        };
        assert_eq!(survey.comparison(None), "Live format unavailable");
        assert_eq!(
            survey.comparison(Some(survey)),
            "Live frame size and codec match the survey"
        );
    }

    #[test]
    fn format_changes_name_only_the_fields_that_differ() {
        let survey = Format {
            size: (1920, 1080),
            codec: codec("h264"),
        };
        for (size, encoding, reason) in [
            ((1920, 1080), "h265", "Codec differs"),
            ((1440, 1080), "h264", "Frame size differs"),
            ((1920, 960), "h264", "Frame size differs"),
            ((640, 360), "h265", "Frame size and codec differ"),
        ] {
            let live = Format {
                size,
                codec: codec(encoding),
            };
            let text = survey.comparison(Some(live));
            assert!(text.contains(&live.description()));
            assert!(text.ends_with(reason), "{text}");
        }
    }

    #[test]
    fn preview_only_and_superseded_readings_keep_the_saved_card() {
        let mut reading = isapi::Reading {
            survey: Survey {
                observed_at: 100,
                model: "TEST".to_owned(),
                firmware: "V1".to_owned(),
                width: 1280,
                height: 720,
                codec: "h265".to_owned(),
                motion: None,
                image: vec![],
            },
            levels: vec![],
            state: SaveState::Saved,
        };
        let mut entry = None;
        assert!(remember(&mut entry, &reading));
        reading.survey.observed_at = 99;
        assert!(!remember(&mut entry, &reading));
        reading.survey.observed_at = 101;
        for state in [SaveState::Partial, SaveState::NotSaved] {
            reading.state = state;
            assert!(remember(&mut entry, &reading));
        }
        assert_eq!(entry.as_ref().unwrap().observed_at, 100);
        reading.state = SaveState::Unconfirmed(Some(reading.survey.clone()));
        assert!(remember(&mut entry, &reading));
        assert_eq!(entry.as_ref().unwrap().observed_at, 101);
        reading.state = SaveState::Unconfirmed(None);
        assert!(remember(&mut entry, &reading));
        assert!(entry.is_none());
    }

    #[test]
    fn disabled_unknown_and_zero_are_distinct() {
        assert_eq!(motion_description(None), "Not reported");
        let mut motion = Motion {
            enabled: false,
            columns: 8,
            rows: 6,
            sensitivity: Some(0),
        };
        assert_eq!(
            motion_description(Some(&motion)),
            "Off    /    8 × 6 grid    /    Sensitivity 0"
        );
        motion.enabled = true;
        motion.sensitivity = None;
        assert_eq!(motion_description(Some(&motion)), "On    /    8 × 6 grid");
    }
}
