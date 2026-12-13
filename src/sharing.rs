//! The desktop owner's view of the loopback companion's per-camera grants.
//! Existing accounts are read-only here, with explicit, revision-checked removal.
mod operations;
use crate::{model::Config, widgets::*};
use gtk::{gdk, prelude::*, Align, Button, CheckButton, Entry, Label, Window};
use kestrel_wall::accounts::Account;
use operations::{Action, Outcome, Receipt};
use std::{
    cell::{Cell, RefCell},
    path::PathBuf,
    rc::Rc,
    sync::mpsc,
    time::Duration,
};

type BoxUi = gtk::Box;

struct Grant {
    id: String,
    live: CheckButton,
    events: CheckButton,
    zones: CheckButton,
}

fn text(value: &str, style: &str) -> Label {
    let w = label(value, style);
    w.set_xalign(0.);
    w.set_ellipsize(gtk::pango::EllipsizeMode::End);
    w
}

fn scroll(child: &impl IsA<gtk::Widget>) -> gtk::ScrolledWindow {
    let area = gtk::ScrolledWindow::new(gtk::Adjustment::NONE, gtk::Adjustment::NONE);
    area.set_policy(gtk::PolicyType::Never, gtk::PolicyType::Automatic);
    area.add(child);
    area
}

fn centered(slot: &BoxUi, w: &impl IsA<gtk::Widget>) {
    let column = col(0);
    column.set_width_request(75);
    w.set_halign(Align::Center);
    w.set_valign(Align::Center);
    column.pack_start(w, true, true, 0);
    slot.add(&column);
}

impl Grant {
    fn new(table: &BoxUi, cam: &crate::model::Camera) -> Self {
        let line = row(3);
        class(&line, "grant-row");
        let name = text(&cam.name, "status-field");
        name.set_tooltip_text(Some(&format!("{}   ·   {}", cam.name, cam.id)));
        line.pack_start(&name, true, true, 0);
        let check = |what: &str| {
            let w = CheckButton::new();
            w.set_tooltip_text(Some(&format!("{}   ·   {what}", cam.name)));
            centered(&line, &w);
            w
        };
        let live = check("Live preview and activity");
        let events = check("View and download event recordings");
        let zones = check("Edit motion zones and sensitivity. Requires live access.");
        zones.set_sensitive(false);
        let z = zones.clone();
        live.connect_toggled(move |l| {
            if !l.is_active() {
                z.set_active(false)
            }
            z.set_sensitive(l.is_active());
        });
        table.add(&line);
        Self {
            id: cam.id.clone(),
            live,
            events,
            zones,
        }
    }

    fn show(&self, account: Option<&Account>) {
        self.live
            .set_active(account.is_some_and(|a| a.live.contains(&self.id)));
        self.events
            .set_active(account.is_some_and(|a| a.events.contains(&self.id)));
        self.zones
            .set_active(account.is_some_and(|a| a.zones.contains(&self.id)));
    }
}

pub struct Sharing {
    window: Window,
    body: BoxUi,
    list: BoxUi,
    form: BoxUi,
    name: Entry,
    title: Label,
    hint: Label,
    grants: Vec<Grant>,
    apply: Button,
    cancel: Button,
    notice: Label,
    saved: Label,
    open: Button,
    users: RefCell<Vec<Account>>,
    key_path: RefCell<Option<PathBuf>>,
    selected: Cell<Option<usize>>,
    confirming: Cell<bool>,
    busy: Cell<bool>,
    unseen_change: Cell<bool>,
    cfg: Rc<Config>,
    path: PathBuf,
}

impl Sharing {
    pub fn new(parent: &Window, path: PathBuf, cfg: Rc<Config>) -> Rc<Self> {
        let window = Window::new(gtk::WindowType::Toplevel);
        window.set_title("Kestrel · Web access");
        window.set_icon(icon("logo", 64).pixbuf().as_ref());
        window.set_transient_for(Some(parent));
        window.set_destroy_with_parent(true);
        window.set_modal(true);
        window.set_decorated(false);
        window.set_type_hint(gdk::WindowTypeHint::Dialog);
        window.set_position(gtk::WindowPosition::CenterOnParent);
        window.set_default_size(844, 574);
        class(&window, "sharing");
        let root = col(12);
        root.set_border_width(17);
        window.add(&root);
        let header = row(10);
        header.add(&icon("globe", 20));
        header.add(&label("Web access", "heading"));
        spacer(&header);
        let close = button("close", "Close", "Return to the viewer  (Esc)");
        close.set_can_focus(true);
        class(&close, "outline");
        header.add(&close);
        root.add(&header);
        let body = row(16);
        root.pack_start(&body, true, true, 0);
        let side = col(8);
        side.set_width_request(218);
        let actions = row(4);
        let create = button("plus", "New account", "Choose cameras for a new account");
        create.set_can_focus(true);
        class(&create, "outline");
        let refresh = button("undo", "", "Reload accounts and discard unsaved changes");
        refresh.set_can_focus(true);
        actions.pack_start(&create, true, true, 0);
        actions.add(&refresh);
        side.add(&actions);
        let list = col(3);
        side.pack_start(&scroll(&list), true, true, 0);
        body.add(&side);
        body.add(&gtk::Separator::new(gtk::Orientation::Vertical));

        let form = col(8);
        body.pack_start(&form, true, true, 0);
        let title = text("Camera permissions", "evtitle");
        let name = Entry::new();
        name.set_max_length(48);
        name.set_placeholder_text(Some("Account name"));
        name.set_tooltip_text(Some(
            "Letters, numbers, dashes and underscores. Up to 48 characters.",
        ));
        form.add(&title);
        form.add(&name);
        let columns = row(3);
        columns.pack_start(&text("Camera", "dim"), true, true, 0);
        for heading in ["Live", "Events", "Zones"] {
            centered(&columns, &label(heading, "dim"));
        }
        form.add(&columns);
        let table = col(0);
        let grants = cfg.camera.iter().map(|c| Grant::new(&table, c)).collect();
        form.pack_start(&scroll(&table), true, true, 0);
        let hint = text("", "dim");
        form.add(&hint);
        let buttons = row(6);
        let cancel = Button::with_label("Cancel");
        let apply = Button::with_label("Create account");
        spacer(&buttons);
        // Confirmation appears to the left. A second click in the original
        // Revoke position cancels instead of approving a double-click.
        cancel.set_width_request(96);
        buttons.add(&apply);
        buttons.add(&cancel);
        form.add(&buttons);
        let notice = text("", "footstrong");
        notice.set_tooltip_text(Some(
            "Accounts allow local browser access only. The companion starts separately.",
        ));
        root.add(&notice);
        let saved = row(7);
        let path_label = text("", "dim");
        path_label.set_ellipsize(gtk::pango::EllipsizeMode::Middle);
        path_label.set_selectable(true);
        saved.pack_start(&path_label, true, true, 0);
        let open = Button::with_label("Open key folder");
        class(&open, "outline");
        saved.add(&open);
        root.add(&saved);
        root.show_all();
        saved.hide();

        let panel = Rc::new(Self {
            window,
            body,
            list,
            form,
            name,
            title,
            hint,
            grants,
            apply,
            cancel,
            notice,
            saved: path_label,
            open,
            users: RefCell::default(),
            key_path: RefCell::default(),
            selected: Cell::default(),
            confirming: Cell::default(),
            busy: Cell::default(),
            unseen_change: Cell::default(),
            cfg,
            path,
        });
        let weak = Rc::downgrade(&panel);
        close.connect_clicked(move |_| {
            if let Some(p) = weak.upgrade() {
                p.window.hide();
            }
        });
        let weak = Rc::downgrade(&panel);
        refresh.connect_clicked(move |_| {
            if let Some(p) = weak.upgrade() {
                p.run(Action::Refresh)
            }
        });
        let weak = Rc::downgrade(&panel);
        create.connect_clicked(move |_| {
            if let Some(p) = weak.upgrade() {
                p.select(None);
            }
        });
        let weak = Rc::downgrade(&panel);
        panel.cancel.connect_clicked(move |_| {
            if let Some(p) = weak.upgrade() {
                p.select(p.selected.get());
            }
        });
        let weak = Rc::downgrade(&panel);
        panel.apply.connect_clicked(move |_| {
            if let Some(p) = weak.upgrade() {
                p.apply()
            }
        });
        let weak = Rc::downgrade(&panel);
        panel.name.connect_changed(move |_| {
            if let Some(p) = weak.upgrade() {
                p.validate()
            }
        });
        for grant in &panel.grants {
            for choice in [&grant.live, &grant.events, &grant.zones] {
                let weak = Rc::downgrade(&panel);
                choice.connect_toggled(move |_| {
                    if let Some(p) = weak.upgrade() {
                        p.validate()
                    }
                });
            }
        }
        let weak = Rc::downgrade(&panel);
        panel.open.connect_clicked(move |_| {
            let Some(p) = weak.upgrade() else { return };
            let path = p.key_path.borrow();
            if let Some(folder) = path.as_deref().and_then(|v| v.parent()) {
                let uri = gtk::gio::File::for_path(folder).uri();
                if gtk::show_uri_on_window(Some(&p.window), &uri, gtk::current_event_time())
                    .is_err()
                {
                    p.message("Could not open the folder. Use the path below.", true);
                }
            }
        });
        panel.window.connect_delete_event(|w, _| {
            w.hide();
            glib::Propagation::Stop
        });
        let weak = Rc::downgrade(&panel);
        let parent = parent.downgrade();
        panel.window.connect_key_press_event(move |w, e| {
            use gdk::keys::constants as key;
            match e.keyval() {
                key::Escape => {
                    if let Some(p) = weak
                        .upgrade()
                        .filter(|p| p.confirming.get() && !p.busy.get())
                    {
                        p.select(p.selected.get());
                    } else {
                        w.hide();
                    }
                }
                key::q | key::Q if e.state().contains(gdk::ModifierType::CONTROL_MASK) => {
                    w.hide();
                    if let Some(parent) = parent.upgrade() {
                        parent.close();
                    }
                }
                _ => return glib::Propagation::Proceed,
            }
            glib::Propagation::Stop
        });
        panel
    }

    pub fn show(self: &Rc<Self>) {
        self.window.present();
        // A mutation may have finished while the panel was closed. Let the
        // operator see the result before an automatic refresh replaces it.
        if !self.busy.get() && !self.unseen_change.replace(false) {
            self.run(Action::Refresh);
        }
    }

    fn message(&self, message: &str, warn: bool) {
        self.notice.set_text(message);
        self.notice.set_tooltip_text(Some(message));
        if warn {
            class(&self.notice, "signal");
        } else {
            self.notice.style_context().remove_class("signal");
        }
    }

    fn select(&self, index: Option<usize>) {
        let users = self.users.borrow();
        let selected = index.and_then(|i| users.get(i));
        self.selected.set(index);
        self.confirming.set(false);
        self.cancel.hide();
        self.saved.parent().unwrap().hide();
        self.key_path.take();
        for (i, row) in self.list.children().iter().enumerate() {
            if let Ok(b) = row.clone().downcast::<Button>() {
                active(&b, Some(i) == index);
            }
        }
        self.title.set_text(if selected.is_some() {
            "Camera permissions"
        } else {
            "New account name"
        });
        self.name.set_editable(selected.is_none());
        self.name
            .set_text(selected.map_or("", |a| a.username.as_str()));
        self.form.set_sensitive(true);
        for grant in &self.grants {
            grant.show(selected);
            grant.live.set_sensitive(selected.is_none());
            grant.events.set_sensitive(selected.is_none());
            grant
                .zones
                .set_sensitive(selected.is_none() && grant.live.is_active());
        }
        let style = self.apply.style_context();
        style.remove_class("primary");
        style.remove_class("danger");
        if let Some(account) = selected {
            self.apply.set_label("Revoke…");
            self.apply.set_sensitive(true);
            class(&self.apply, "outline");
            self.hint
                .set_text("To change permissions, revoke access and create a new key.");
            if account.valid {
                self.message(
                    "The web companion runs separately. New accounts need a companion restart.",
                    false,
                );
            } else {
                self.message("A camera or grant changed. This account is out of date. Revoke and replace it.",true);
            }
        } else {
            self.apply.set_label("Create account");
            style.remove_class("outline");
            class(&self.apply, "primary");
            self.hint
                .set_text("Event access includes downloads. Editing zones requires Live.");
            self.message("Choose only the cameras this person needs. The key will be saved beside the camera file.",false);
            self.validate();
            self.name.grab_focus();
        }
    }

    fn validate(&self) {
        if self.selected.get().is_some() {
            return;
        }
        let eligible = self
            .grants
            .iter()
            .any(|g| g.live.is_active() || g.events.is_active());
        let name = self.name.text();
        let valid = operations::valid(&name);
        self.apply.set_sensitive(valid && eligible);
        self.hint.set_text(if !valid && !name.is_empty() {
            "Use letters, digits, dashes or underscores only."
        } else {
            "Event access includes downloads. Editing zones requires Live."
        });
    }

    fn apply(self: &Rc<Self>) {
        if self.busy.get() {
            return;
        }
        if let Some(i) = self.selected.get() {
            if !self.confirming.replace(true) {
                self.cancel.show();
                self.cancel.grab_focus();
                self.apply.set_label("Revoke access");
                self.apply.style_context().remove_class("outline");
                class(&self.apply, "danger");
                self.message("Stop future requests from this account? Previously saved or buffered video remains accessible.",true);
                return;
            }
            let Some(user) = self.users.borrow().get(i).cloned() else {
                return;
            };
            self.run(Action::Revoke(user));
        } else {
            let name = self.name.text().to_string();
            if !self.apply.is_sensitive() {
                return;
            }
            let mut grants: [Vec<String>; 3] = Default::default();
            for g in &self.grants {
                for (group, button) in grants.iter_mut().zip([&g.live, &g.events, &g.zones]) {
                    if button.is_active() {
                        group.push(g.id.clone())
                    }
                }
            }
            self.run(Action::Issue {
                name,
                rights: grants.map(|set| set.join(",")),
            });
        }
    }

    fn run(self: &Rc<Self>, action: Action) {
        if self.busy.replace(true) {
            return;
        }
        let requested = match &action {
            Action::Issue { name, .. } => Some(name.clone()),
            Action::Refresh => self
                .selected
                .get()
                .and_then(|i| self.users.borrow().get(i).map(|a| a.username.clone())),
            Action::Revoke(_) => None,
        };
        let refresh = matches!(action, Action::Refresh);
        self.message("Checking local web access…", false);
        if refresh {
            self.form.set_sensitive(false);
        }
        self.body.set_sensitive(false);
        self.saved.parent().unwrap().hide();
        let mut cfg = (*self.cfg).clone();
        cfg.username.clear();
        cfg.password.clear();
        let path = self.path.clone();
        let (tx, rx) = mpsc::sync_channel(1);
        let _ = std::thread::Builder::new()
            .name("web-profiles".into())
            .spawn(move || {
                let _ = tx.send(operations::run(&path, &cfg, action));
            });
        let weak = Rc::downgrade(self);
        glib::timeout_add_local(Duration::from_millis(25), move || {
            let Some(panel) = weak.upgrade() else {
                return glib::ControlFlow::Break;
            };
            let result = match rx.try_recv() {
                Ok(v) => v,
                Err(mpsc::TryRecvError::Empty) => return glib::ControlFlow::Continue,
                Err(_) => Err("Unable to load local accounts. Try again."),
            };
            panel.busy.set(false);
            panel.body.set_sensitive(true);
            match result {
                Ok(out) => panel.receive(out, requested.as_deref()),
                Err(message) => {
                    if panel.confirming.get() {
                        panel.select(panel.selected.get());
                    }
                    if refresh {
                        panel.unavailable();
                    }
                    panel.message(message, true);
                }
            }
            glib::ControlFlow::Break
        });
    }

    fn unavailable(&self) {
        // An old list is not evidence of current permissions.
        self.users.borrow_mut().clear();
        for row in self.list.children() {
            self.list.remove(&row);
        }
        self.select(None);
        self.form.set_sensitive(false);
    }

    fn receive(self: &Rc<Self>, out: Outcome, requested: Option<&str>) {
        let notice = out.notice();
        match out.users {
            Ok(users) => self.populate(users, requested),
            Err(message) => {
                self.unavailable();
                self.message(message, true);
            }
        }
        if let Some((message, warn)) = notice {
            self.message(&message, warn);
            self.unseen_change.set(!self.window.is_visible());
        }
        if let Some(Receipt::Created(key, _)) = out.receipt {
            self.saved.set_text(&key.to_string_lossy());
            self.saved.set_tooltip_text(Some(&key.to_string_lossy()));
            self.key_path.replace(Some(key));
            self.saved.parent().unwrap().show();
        }
    }

    fn populate(self: &Rc<Self>, users: Vec<Account>, requested: Option<&str>) {
        for child in self.list.children() {
            self.list.remove(&child);
        }
        let mut selected = None;
        for (i, user) in users.iter().enumerate() {
            let row = Button::new();
            let column = col(4);
            let name = text(&user.username, "evtitle");
            name.set_tooltip_text(Some(&user.username));
            column.add(&name);
            let summary = if user.valid {
                format!(
                    "Live {}   ·   Events {}   ·   Zones {}",
                    user.live.len(),
                    user.events.len(),
                    user.zones.len()
                )
            } else {
                "Access out of date".to_owned()
            };
            column.add(&text(&summary, if user.valid { "dim" } else { "signal" }));
            row.add(&column);
            let weak = Rc::downgrade(self);
            row.connect_clicked(move |_| {
                if let Some(panel) = weak.upgrade() {
                    panel.select(Some(i));
                }
            });
            self.list.add(&row);
            if requested == Some(user.username.as_str()) {
                selected = Some(i);
            }
        }
        if users.is_empty() {
            let empty = label("No web accounts", "dim");
            empty.set_margin_top(16);
            self.list.add(&empty);
        } else if selected.is_none() {
            selected = Some(0);
        }
        self.users.replace(users);
        self.list.show_all();
        self.select(selected);
    }
}
