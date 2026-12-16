//! The desktop camera list never opens a stream while a user is editing.
//! It is also the first-run screen for an empty default profile.
mod profile;
mod recording;

use crate::{
    desktop_io::{self, Outcome},
    model::Config,
    session::Launch,
    widgets::*,
};
use gtk::{
    gdk, prelude::*, Button, CheckButton, ComboBoxText, Dialog, Entry, Label, ListBox,
    ResponseType, Stack, Window,
};
use profile::{Login, Row};
pub(crate) use profile::{Profile, Saved};
use std::{
    cell::RefCell,
    path::{Path, PathBuf},
    rc::Rc,
    sync::Arc,
};

pub(crate) fn text(value: &str, style: &str) -> Label {
    let l = label(value, style);
    l.set_xalign(0.);
    l.set_line_wrap(true);
    l.set_max_width_chars(56);
    l
}

pub(crate) fn input(title: &str, placeholder: &str) -> Entry {
    let e = Entry::new();
    e.set_placeholder_text(Some(placeholder));
    e.set_width_chars(12);
    e.set_hexpand(true);
    e.set_tooltip_text(Some(title));
    if let Some(accessible) = e.accessible() {
        accessible.set_name(title);
    }
    e
}

struct Card {
    panel: gtk::Box,
    title: Label,
    name: Entry,
    address: Option<Entry>,
    codec: ComboBoxText,
    square: CheckButton,
}

impl Card {
    fn new(row: &Row, consent: &CheckButton) -> Self {
        let title = label("", "evtitle");
        title.set_xalign(0.);
        title.set_width_chars(15);
        title.set_max_width_chars(19);
        title.set_ellipsize(gtk::pango::EllipsizeMode::End);
        let panel = col(7);
        let name = input("Camera name", "Front door");
        let caption = title.clone();
        name.connect_changed(move |e| {
            let value = e.text();
            let trimmed = value.trim();
            caption.set_text(if trimmed.is_empty() {
                "New camera"
            } else {
                trimmed
            });
        });
        title.set_text("New camera");
        name.set_text(&row.name);
        let line = crate::widgets::row(14);
        let left = col(6);
        left.add(&text("Camera name", "zone-copy"));
        left.add(&name);
        line.pack_start(&left, true, true, 0);
        let format = col(6);
        format.add(&text("Video format", "zone-copy"));
        let codec = ComboBoxText::new();
        codec.append_text("H.264");
        codec.append_text("H.265");
        codec.set_active(Some(u32::from(row.h265)));
        if let Some(accessible) = codec.accessible() {
            accessible.set_name("Video format");
        }
        format.add(&codec);
        line.add(&format);
        panel.add(&line);
        let address = row.url.as_ref().map(|url| {
            let address = input("Stream address", "rtsps://camera/stream");
            address.set_text(url);
            address.set_input_purpose(gtk::InputPurpose::Url);
            let check = consent.downgrade();
            address.connect_changed(move |_| {
                if let Some(check) = check.upgrade() {
                    check.set_active(false);
                }
            });
            panel.add(&text("Stream address", "zone-copy"));
            panel.add(&address);
            panel.add(&text(
                "Use rtsp:// or rtsps:// without a username or password.",
                "dim",
            ));
            address
        });
        if address.is_none() {
            panel.add(&text("The stream address and camera ID stay unchanged. Match the video format to the camera.","dim"));
        }
        let square = CheckButton::with_label("Use square pixels for a stretched picture");
        square.set_active(row.square);
        panel.add(&square);
        Self {
            panel,
            title,
            name,
            address,
            codec,
            square,
        }
    }
    fn collect(&self) -> Row {
        Row {
            name: self.name.text().into(),
            url: self.address.as_ref().map(|e| e.text().into()),
            h265: self.codec.active() == Some(1),
            square: self.square.is_active(),
        }
    }
}

struct Forms {
    cards: RefCell<Vec<Card>>,
    list: ListBox,
    pages: Stack,
    add: Button,
    discard: Button,
    consent: CheckButton,
    shared_login: bool,
    initial_count: usize,
}

impl Forms {
    fn new(profile: &Profile) -> Rc<Self> {
        let list = ListBox::new();
        list.set_selection_mode(gtk::SelectionMode::Browse);
        let pages = Stack::new();
        pages.set_homogeneous(false);
        let add = button("plus", "Add camera", "Add another camera to this profile");
        let discard = button("minus", "Discard", "Remove this unsaved camera");
        class(&discard, "history-link");
        discard.set_no_show_all(true);
        for b in [&add, &discard] {
            b.set_can_focus(true);
        }
        class(&add, "outline");
        let consent = CheckButton::with_label("Share the saved login with the new cameras");
        consent.set_no_show_all(true);
        let rows = profile.rows();
        let forms = Rc::new(Self {
            cards: RefCell::new(Vec::new()),
            list,
            pages,
            add,
            discard,
            consent,
            shared_login: profile.uses_login(),
            initial_count: if profile.is_new() { 0 } else { rows.len() },
        });
        for r in &rows {
            forms.push(r);
        }
        let weak = Rc::downgrade(&forms);
        forms.list.connect_row_selected(move |_, row| {
            if let (Some(row), Some(forms)) = (row, weak.upgrade()) {
                forms.choose(row.index() as usize);
            }
        });
        let weak = Rc::downgrade(&forms);
        forms.add.connect_clicked(move |_| {
            let Some(forms) = weak.upgrade() else { return };
            let i = forms.cards.borrow().len();
            if i < 36 {
                forms.push(&Row::default());
                forms.consent.set_active(false);
                forms.select(i);
            }
        });
        let weak = Rc::downgrade(&forms);
        forms.discard.connect_clicked(move |_| {
            let Some(forms) = weak.upgrade() else { return };
            let Some(row) = forms.list.selected_row() else {
                return;
            };
            let i = row.index() as usize;
            let len = forms.cards.borrow().len();
            if i >= forms.initial_count && i < len && len > 1 {
                let card = forms.cards.borrow_mut().remove(i);
                forms.pages.remove(&card.panel);
                forms.list.remove(&row);
                forms.consent.set_active(false);
                forms.select(i.min(len - 2));
            }
        });
        forms
    }

    fn push(&self, row: &Row) {
        let card = Card::new(row, &self.consent);
        card.panel.show_all();
        self.pages.add(&card.panel);
        self.list.add(&card.title);
        self.cards.borrow_mut().push(card);
        self.list.show_all();
    }
    fn choose(&self, i: usize) {
        let cards = self.cards.borrow();
        if let Some(card) = cards.get(i) {
            self.pages.set_visible_child(&card.panel);
            self.add.set_sensitive(cards.len() < 36);
            self.discard
                .set_visible(i >= self.initial_count && cards.len() > 1);
            self.consent
                .set_visible(self.shared_login && cards.len() > self.initial_count);
        }
    }
    fn select(&self, i: usize) {
        if let Some(row) = self.list.row_at_index(i as i32) {
            self.list.select_row(Some(&row));
            row.grab_focus();
            self.choose(i);
            if let Some(card) = self.cards.borrow().get(i) {
                card.name.grab_focus();
            }
        }
    }
}

struct Credentials {
    user: Entry,
    password: Entry,
    plain: CheckButton,
}
impl Credentials {
    fn new(form: &gtk::Box) -> Self {
        form.add(&text("Shared login   ·   Optional", "zone-camera"));
        let fields = row(12);
        let user = input("Shared username", "Username");
        let password = input("Shared password", "Password");
        password.set_visibility(false);
        password.set_input_purpose(gtk::InputPurpose::Password);
        fields.pack_start(&user, true, true, 0);
        fields.pack_start(&password, true, true, 0);
        form.add(&fields);
        let plain = CheckButton::with_label("Allow an unencrypted login on a trusted network");
        plain.set_sensitive(false);
        let check = plain.downgrade();
        user.connect_changed(move |entry| {
            if let Some(check) = check.upgrade() {
                check.set_sensitive(!entry.text().trim().is_empty());
                if !check.is_sensitive() {
                    check.set_active(false);
                }
            }
        });
        form.add(&plain);
        form.add(&text(
            "All cameras use this login. Prefer rtsps:// to keep it private.",
            "dim",
        ));
        Self {
            user,
            password,
            plain,
        }
    }
    fn input(&self) -> Login {
        Login {
            user: self.user.text().into(),
            password: self.password.text().into(),
            allow_plain: self.plain.is_active(),
            share_existing: false,
        }
    }
}

fn heading(dialog: &Dialog, body: &gtk::Box, new: bool) -> Button {
    let top = row(10);
    top.add(&icon("logo", 27));
    let group = col(2);
    group.add(&text(
        if new {
            "Set up your camera wall"
        } else {
            "Camera setup"
        },
        "heading",
    ));
    group.add(&text(
        if new {
            "Start with one camera. Add others whenever you like."
        } else {
            "Your changes take effect the next time each program starts."
        },
        "dim",
    ));
    top.add(&group);
    spacer(&top);
    let cancel = button("close", "Cancel  ·  Esc", "Discard changes and close setup");
    cancel.set_can_focus(true);
    let weak = dialog.downgrade();
    cancel.connect_clicked(move |_| {
        if let Some(dialog) = weak.upgrade() {
            dialog.response(ResponseType::Cancel);
        }
    });
    top.add(&cancel);
    body.add(&top);
    cancel
}

pub(crate) fn quit(dialog: &Dialog) {
    if let Some(settings) = dialog.transient_for() {
        glib::idle_add_local_once(move || {
            let parent = settings.transient_for();
            settings.close();
            if let Some(parent) = parent {
                parent.close();
            }
        });
    }
    dialog.response(ResponseType::Close);
}

// The nested GTK loop continues dispatching redraws, Escape and Ctrl+Q.
// Read-only checks can drop their reply immediately. They retain their
// worker slot until the syscall returns, even after cancellation.
pub(crate) fn check<T: Send + 'static>(
    dialog: &Dialog,
    work: impl FnOnce() -> anyhow::Result<T> + Send + 'static,
) -> Option<anyhow::Result<T>> {
    let output = Rc::new(RefCell::new(None));
    let slot = output.clone();
    let weak = dialog.downgrade();
    let task = desktop_io::read(work, move |result| {
        if let Some(dialog) = weak.upgrade() {
            slot.replace(Some(result));
            dialog.response(ResponseType::Apply);
        }
    });
    if dialog.run() != ResponseType::Apply {
        task.abort();
        return None;
    }
    output.take()
}

pub(crate) fn save(
    dialog: &Dialog,
    section: Section,
    dismissible: bool,
    work: impl FnOnce() -> anyhow::Result<Saved> + Send + 'static,
) -> Option<anyhow::Result<Saved>> {
    let output = Rc::new(RefCell::new(None));
    let slot = Rc::downgrade(&output);
    let weak = dialog.downgrade();
    let complete = move |result| {
        let saved = matches!(result, Ok(Saved::Done | Saved::Unchanged));
        let shown = if let (Some(dialog), Some(slot)) = (weak.upgrade(), slot.upgrade()) {
            slot.replace(Some(result));
            dialog.response(ResponseType::Apply);
            true
        } else {
            false
        };
        match (saved, shown) {
            (true, _) => Outcome::Saved,
            (false, true) => Outcome::WarningShown,
            _ => Outcome::WarningUnseen,
        }
    };
    match section {
        Section::Cameras => desktop_io::save(work, complete),
        Section::Recording | Section::PerCamera => {
            desktop_io::save_for(desktop_io::Setting::Recording, work, complete)
        }
    }
    let mut quitting = false;
    loop {
        let response = dialog.run();
        let quit_requested = matches!(
            response,
            ResponseType::Close | ResponseType::Cancel | ResponseType::DeleteEvent
        );
        if let Some(result) = output.take() {
            if quitting || quit_requested {
                if !matches!(result, Ok(Saved::Done | Saved::Unchanged)) {
                    note(None, "Couldn’t confirm the camera profile save. Check the file before reopening.");
                }
                return None;
            }
            return Some(result);
        }
        if dismissible && response != ResponseType::Accept {
            return None;
        }
        // During first run there is no outer viewer to keep the save alive.
        // Wait for ordinary writes. A stalled sync should never trap the user.
        if quitting && response == ResponseType::Reject {
            return None;
        }
        if !quitting && quit_requested {
            quitting = true;
            let pending = Rc::downgrade(&output);
            let weak = dialog.downgrade();
            glib::timeout_add_local_once(std::time::Duration::from_secs(5), move || {
                let (Some(dialog), Some(_)) = (weak.upgrade(), pending.upgrade()) else {
                    return;
                };
                let warning = text(
                    "Still saving. Exiting now may leave your camera profile incomplete.",
                    "zone-warning",
                );
                dialog.content_area().add(&warning);
                warning.show();
                let exit = dialog.add_button("Exit anyway", ResponseType::Reject);
                class(&exit, "quit");
                exit.show();
            });
        }
    }
}

#[cfg(test)]
pub(super) fn check_stalled_exit() {
    use std::time::{Duration, Instant};
    recording::check_recovery().unwrap();
    let dialog = Dialog::new();
    dialog.show_all();
    let request = dialog.clone();
    glib::idle_add_local_once(move || quit(&request));
    let (finish, stalled) = std::sync::mpsc::channel();
    let observed = Rc::new(std::cell::Cell::new(None));
    let clicked = observed.clone();
    let pending = dialog.downgrade();
    let started = Instant::now();
    glib::timeout_add_local(Duration::from_millis(40), move || {
        let Some(dialog) = pending.upgrade() else {
            return glib::ControlFlow::Break;
        };
        let Some(exit) = dialog
            .widget_for_response(ResponseType::Reject)
            .and_then(|w| w.downcast::<Button>().ok())
            .filter(|w| w.is_mapped())
        else {
            return glib::ControlFlow::Continue;
        };
        clicked.set(Some(started.elapsed()));
        exit.emit_clicked();
        glib::ControlFlow::Break
    });
    let result = save(&dialog, Section::Cameras, false, move || {
        let _ = stalled.recv_timeout(Duration::from_secs(10));
        Ok(Saved::Done)
    });
    dialog.close();
    assert!(result.is_none());
    assert!(observed
        .get()
        .is_some_and(|delay| delay >= Duration::from_secs(5)));
    finish.send(()).unwrap();
}

fn editor(profile: Arc<Profile>, parent: Option<&Window>) -> Option<Saved> {
    let dialog = Dialog::new();
    dialog.set_title("Kestrel · Camera setup");
    dialog.set_transient_for(parent);
    dialog.set_position(if parent.is_some() {
        gtk::WindowPosition::CenterOnParent
    } else {
        gtk::WindowPosition::Center
    });
    dialog.set_resizable(false);
    dialog.set_modal(true);
    dialog.set_decorated(false);
    dialog.set_type_hint(gdk::WindowTypeHint::Dialog);
    dialog.set_icon(icon("logo", 64).pixbuf().as_ref());
    class(&dialog, "sharing");
    class(&dialog, "setup");
    let body = col(14);
    body.set_border_width(20);
    dialog.content_area().add(&body);
    let cancel = heading(&dialog, &body, profile.is_new());
    body.add(&gtk::Separator::new(gtk::Orientation::Horizontal));

    let forms = Forms::new(&profile);
    let columns = row(20);
    let left = col(8);
    let list_head = row(3);
    list_head.set_height_request(26);
    list_head.add(&text("Cameras", "zone-camera"));
    spacer(&list_head);
    list_head.add(&forms.discard);
    left.add(&list_head);
    let scroll = gtk::ScrolledWindow::new(gtk::Adjustment::NONE, gtk::Adjustment::NONE);
    scroll.set_policy(gtk::PolicyType::Never, gtk::PolicyType::Automatic);
    scroll.set_min_content_height((forms.initial_count.min(10) as i32 * 30).max(140));
    scroll.add(&forms.list);
    left.pack_start(&scroll, true, true, 0);
    left.add(&forms.add);
    columns.add(&left);
    columns.add(&gtk::Separator::new(gtk::Orientation::Vertical));
    let right = col(8);
    right.set_width_request(430);
    right.add(&forms.pages);
    right.add(&gtk::Separator::new(gtk::Orientation::Horizontal));
    let login = profile.is_new().then(|| Credentials::new(&right));
    if !profile.is_new() {
        right.add(&text("Existing profile", "zone-camera"));
        right.add(&text(
            if profile.uses_login() {
                "Uses the saved shared login. Add only trusted camera addresses."
            } else {
                "Uses streams without a shared login."
            },
            "dim",
        ));
        right.add(&forms.consent);
    }
    columns.add(&right);
    body.add(&columns);
    body.add(&gtk::Separator::new(gtk::Orientation::Horizontal));
    let bottom = row(12);
    let message = text(
        if profile.is_new() {
            "Saves a private camera file and opens the live viewer."
        } else {
            "The recorder and camera devices stay unchanged."
        },
        "dim",
    );
    message.set_max_width_chars(52);
    bottom.pack_start(&message, true, true, 0);
    let save = button(
        "check",
        if profile.is_new() {
            "Save and open"
        } else {
            "Save changes"
        },
        "Save camera profile  (Ctrl+S)",
    );
    class(&save, "primary");
    save.set_can_focus(true);
    let weak = dialog.downgrade();
    save.connect_clicked(move |_| {
        if let Some(dialog) = weak.upgrade() {
            dialog.response(ResponseType::Accept);
        }
    });
    bottom.add(&save);
    body.add(&bottom);

    dialog.connect_key_press_event(|dialog, event| {
        use gdk::keys::constants as key;
        let ctrl = event.state().contains(gdk::ModifierType::CONTROL_MASK);
        match event.keyval() {
            key::Escape => dialog.response(ResponseType::Cancel),
            key::q | key::Q if ctrl => quit(dialog),
            key::s | key::S if ctrl => dialog.response(ResponseType::Accept),
            _ => return glib::Propagation::Proceed,
        }
        glib::Propagation::Stop
    });
    dialog.show_all();
    forms.select(0);
    let result = loop {
        if dialog.run() != ResponseType::Accept {
            break None;
        }
        let login = login
            .as_ref()
            .map(Credentials::input)
            .unwrap_or_else(|| Login {
                share_existing: forms.consent.is_active(),
                ..Default::default()
            });
        let rows = forms
            .cards
            .borrow()
            .iter()
            .map(Card::collect)
            .collect::<Vec<_>>();
        let source = profile.clone();
        columns.set_sensitive(false);
        save.set_sensitive(false);
        cancel.set_label("Close  ·  Esc");
        cancel.set_tooltip_text(Some("Closing does not cancel this save"));
        message.set_text(if parent.is_some() {
            "Saving camera profile… Closing setup will not cancel the save."
        } else {
            "Saving camera profile… Closing waits for the save."
        });
        let result = self::save(&dialog, Section::Cameras, parent.is_some(), move || {
            source.save(&rows, &login)
        });
        cancel.set_label("Cancel  ·  Esc");
        cancel.set_tooltip_text(Some("Discard changes and close setup"));
        columns.set_sensitive(true);
        save.set_sensitive(true);
        match result {
            None => break None,
            Some(Ok(saved)) => break Some(saved),
            Some(Err(error)) => {
                class(&message, "zone-warning");
                message.set_text(&error.to_string());
            }
        }
    };
    dialog.hide();
    dialog.close();
    result
}

pub(crate) fn note(parent: Option<&Window>, message: &str) {
    let dialog = Dialog::new();
    dialog.set_title("Kestrel · Camera setup");
    dialog.set_transient_for(parent);
    dialog.set_position(if parent.is_some() {
        gtk::WindowPosition::CenterOnParent
    } else {
        gtk::WindowPosition::Center
    });
    dialog.set_resizable(false);
    dialog.set_modal(true);
    dialog.set_decorated(false);
    class(&dialog, "sharing");
    let body = col(14);
    body.set_border_width(20);
    let top = row(10);
    top.add(&icon("camera", 20));
    top.add(&text("Camera setup", "heading"));
    body.add(&top);
    let copy = text(message, "zone-copy");
    copy.set_max_width_chars(48);
    body.add(&copy);
    let close = button("check", "Close  ·  Esc", "Close message");
    close.set_halign(gtk::Align::End);
    close.set_can_focus(true);
    class(&close, "primary");
    let weak = dialog.downgrade();
    close.connect_clicked(move |_| {
        if let Some(dialog) = weak.upgrade() {
            dialog.response(ResponseType::Close);
        }
    });
    dialog.connect_key_press_event(|dialog, event| {
        use gdk::keys::constants as key;
        if matches!(event.keyval(), key::Escape | key::Return | key::KP_Enter) {
            dialog.response(ResponseType::Close);
            glib::Propagation::Stop
        } else {
            glib::Propagation::Proceed
        }
    });
    body.add(&close);
    dialog.content_area().add(&body);
    dialog.show_all();
    dialog.run();
    dialog.close();
}

// An explicit filename can be usable even when the default profile is
// unreachable. Limit only the alias probe, never the requested file read.
pub(super) fn check_alias(
    limit: std::time::Duration,
    compare: impl FnOnce() -> anyhow::Result<bool> + Send + 'static,
) -> Option<bool> {
    let dialog = Dialog::new();
    dialog.set_title("Kestrel · Opening profile");
    dialog.content_area().set_border_width(16);
    dialog.content_area().add(&text(
        "Checking for an existing wall… If the check fails or times out, launch will stop.",
        "zone-copy",
    ));
    dialog.add_button("Cancel  ·  Esc", ResponseType::Cancel);
    dialog.add_button("Open independently", ResponseType::No);
    let weak = dialog.downgrade();
    let task = desktop_io::read(compare, move |result| {
        if let Some(dialog) = weak.upgrade() {
            dialog.response(match result {
                Ok(true) => ResponseType::Yes,
                Ok(false) => ResponseType::No,
                Err(_) => ResponseType::Cancel,
            });
        }
    });
    let weak = dialog.downgrade();
    let timer = glib::MainContext::ref_thread_default().spawn_local(async move {
        glib::timeout_future(limit).await;
        if let Some(dialog) = weak.upgrade() {
            dialog.response(ResponseType::Cancel);
        }
    });
    dialog.show_all();
    let response = dialog.run();
    task.abort();
    timer.abort();
    dialog.hide();
    dialog.close();
    match response {
        ResponseType::Yes => Some(true),
        ResponseType::No => Some(false),
        _ => None,
    }
}

fn opening<T: Send + 'static>(
    parent: Option<&Window>,
    work: impl FnOnce() -> anyhow::Result<T> + Send + 'static,
) -> Option<anyhow::Result<T>> {
    let dialog = Dialog::new();
    dialog.set_title("Kestrel · Opening profile");
    dialog.set_transient_for(parent);
    dialog.set_modal(true);
    dialog.set_resizable(false);
    dialog.set_position(if parent.is_some() {
        gtk::WindowPosition::CenterOnParent
    } else {
        gtk::WindowPosition::Center
    });
    class(&dialog, "sharing");
    let body = dialog.content_area();
    body.set_border_width(16);
    body.add(&text("Opening camera profile…", "zone-copy"));
    dialog.add_button("Cancel  ·  Esc", ResponseType::Cancel);
    dialog.connect_key_press_event(|dialog, event| {
        use gdk::keys::constants as key;
        if event.state().contains(gdk::ModifierType::CONTROL_MASK)
            && matches!(event.keyval(), key::q | key::Q)
        {
            quit(dialog);
            return glib::Propagation::Stop;
        }
        glib::Propagation::Proceed
    });
    dialog.show_all();
    let result = check(&dialog, work);
    dialog.hide();
    dialog.close();
    result
}

fn inspect(
    path: &Path,
    parent: Option<&Window>,
    loaded: Option<&Path>,
) -> Option<anyhow::Result<Profile>> {
    let path = path.to_owned();
    let loaded = loaded.map(Path::to_owned);
    opening(parent, move || {
        let profile = Profile::read(&path)?;
        if let Some(loaded) = loaded {
            anyhow::ensure!(
                Config::resolve(&path).ok() == Some(loaded),
                "The saved profile has changed. Close and reopen Kestrel before editing it."
            );
        }
        Ok(profile)
    })
}

fn read(path: &Path, parent: Option<&Window>, loaded: Option<&Path>) -> Option<Profile> {
    match inspect(path, parent, loaded)? {
        Ok(profile) => Some(profile),
        Err(error) => {
            note(parent, &format!("Couldn’t edit this camera file. {error}"));
            None
        }
    }
}

#[derive(Clone, Copy)]
pub enum Section {
    Cameras,
    Recording,
    PerCamera,
}

pub fn open(path: &Path, parent: &Window, loaded: &Path, running: &Config, section: Section) {
    let setting = match section {
        Section::Recording | Section::PerCamera => desktop_io::Setting::Recording,
        Section::Cameras => desktop_io::Setting::Profile,
    };
    if let Some(revision) = desktop_io::profile_warning(&setting) {
        if let Some(result) = inspect(path, Some(parent), Some(loaded)) {
            recording::review_warning(parent, result.as_ref().ok(), setting, revision);
        }
        return;
    }
    let Some(profile) = read(path, Some(parent), Some(loaded)) else {
        return;
    };
    // The per-camera editor checks recording_config so it can reopen
    // pending policies. All editors require the same direct launch path.
    if !matches!(section, Section::PerCamera) && !profile.matches(running) {
        note(
            Some(parent),
            "The saved profile has changed. Close and reopen Kestrel before editing it.",
        );
        return;
    }
    match section {
        Section::Cameras => {
            edit(profile, Some(parent));
        }
        Section::Recording => recording::open(profile, parent, running),
        Section::PerCamera => crate::recording_settings::present(parent, profile, running),
    }
}

fn edit(profile: Profile, parent: Option<&Window>) -> Option<Arc<Profile>> {
    let new = profile.is_new();
    let profile = Arc::new(profile);
    match editor(profile.clone(), parent) {
        Some(Saved::Done) if new => Some(profile),
        Some(Saved::Done) => {
            note(parent,"Profile saved. Close and reopen the viewer to see the changes. The recorder and web companion will use them on their next start.");
            None
        }
        Some(Saved::NotSynced) => {
            note(parent,"The profile was saved, but the disk couldn’t confirm the write. Check your camera file before opening it.");
            None
        }
        _ => None,
    }
}

/// Only an explicit edit of an existing file bypasses the desktop session.
/// The ordinary launcher claims the wall before inspecting the default file,
/// even when that file was moved or damaged while the wall was running.
pub fn start(
    path: &Path,
    edit_path: Option<&Path>,
    session_key: Option<&Path>,
) -> anyhow::Result<Option<(Launch, PathBuf, Config)>> {
    let mut new = None;
    if let Some(edit_path) = edit_path {
        // The wall's session key may name a symlink. Respect the direct
        // filename the user supplied to the editor and its no-link checks.
        let Some(profile) = read(edit_path, None, None) else {
            return Ok(None);
        };
        if !profile.is_new() {
            edit(profile, None);
            return Ok(None);
        }
        new = Some(profile);
    }
    // An alias selects the shared session. A later symlink change must
    // never redirect an explicitly named file to a different profile.
    let launch = Launch::acquire(session_key.unwrap_or(path), session_key.is_some());
    if matches!(launch, Launch::Existing) {
        return Ok(None);
    }
    let open = |saved: Option<Arc<Profile>>| {
        let path = path.to_owned();
        opening(None, move || {
            if let Some(profile) = saved {
                return profile.confirmed_live(&path).map(Some);
            }
            if path
                .symlink_metadata()
                .is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound)
            {
                return Ok(None);
            }
            profile::load_live(&path).map(Some)
        })
    };
    let explain = |error: &anyhow::Error| {
        let title = if session_key == Some(path) {
            "Couldn’t open the default camera file (kestrel/cameras.toml)."
        } else {
            "Couldn’t open the camera file."
        };
        note(None, &format!("{title}\n\n{error}"));
    };
    let profile = if let Some(profile) = new {
        profile
    } else {
        let Some(result) = open(None) else {
            return Ok(None);
        };
        if let Some((path, cfg)) = result.inspect_err(explain)? {
            return Ok(Some((launch, path, cfg)));
        }
        let Some(profile) = read(path, None, None) else {
            return Ok(None);
        };
        if !profile.is_new() {
            note(None, "A profile appeared during setup. Reopen the viewer.");
            return Ok(None);
        }
        profile
    };
    let Some(saved) = edit(profile, None) else {
        return Ok(None);
    };
    let Some(result) = open(Some(saved)) else {
        return Ok(None);
    };
    Ok(result
        .inspect_err(explain)?
        .map(|(path, cfg)| (launch, path, cfg)))
}
