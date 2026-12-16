//! The desktop owner's view of the loopback companion's per-camera grants.
//! Changes and revocation check the exact account the operator reviewed.
mod away;
mod companion;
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

#[derive(Default, Clone, Copy, PartialEq, Eq)]
enum Mode {
    #[default]
    View,
    Edit,
    Revoke,
}

struct Replies {
    receipt: mpsc::SyncSender<Receipt>,
    result: mpsc::SyncSender<Result<Outcome, String>>,
}

pub struct Sharing {
    window: Window,
    web: companion::Companion,
    body: BoxUi,
    list: BoxUi,
    create: Button,
    refresh: Button,
    form: BoxUi,
    name: Entry,
    title: Label,
    hint: Label,
    grants: Vec<Grant>,
    edit: Button,
    apply: Button,
    cancel: Button,
    notice: Label,
    saved: Label,
    open: Button,
    users: RefCell<Vec<Account>>,
    key_path: RefCell<Option<PathBuf>>,
    selected: Cell<Option<usize>>,
    mode: Cell<Mode>,
    refreshing: Cell<bool>,
    generation: Cell<u64>,
    checking_program: Cell<bool>,
    reload: std::sync::Arc<tokio::sync::Semaphore>,
    changing: Cell<bool>,
    pending_since: Cell<Option<std::time::Instant>>,
    quit_warned: Cell<bool>,
    stale: Cell<bool>,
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
        let web = companion::Companion::new(&header);
        let away = Button::with_label("Away…");
        class(&away, "outline");
        away.set_tooltip_text(Some("View cameras through your own SSH session"));
        header.add(&away);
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
        let edit = Button::with_label("Edit permissions");
        class(&edit, "outline");
        let cancel = Button::with_label("Cancel");
        let apply = Button::with_label("Create account");
        spacer(&buttons);
        // Confirmation appears to the left. A second click in the original
        // Revoke position cancels instead of approving a double-click.
        cancel.set_width_request(96);
        buttons.add(&edit);
        buttons.add(&apply);
        buttons.add(&cancel);
        form.add(&buttons);
        let notice = text("", "footstrong");
        notice.set_tooltip_text(Some(
            "Browser access is local to this computer. Starting the companion is optional.",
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
            web,
            body,
            list,
            create,
            refresh,
            form,
            name,
            title,
            hint,
            grants,
            edit,
            apply,
            cancel,
            notice,
            saved: path_label,
            open,
            users: RefCell::default(),
            key_path: RefCell::default(),
            selected: Cell::default(),
            mode: Cell::default(),
            refreshing: Cell::default(),
            generation: Cell::default(),
            checking_program: Cell::default(),
            reload: std::sync::Arc::new(tokio::sync::Semaphore::new(1)),
            changing: Cell::default(),
            pending_since: Cell::default(),
            quit_warned: Cell::default(),
            stale: Cell::default(),
            unseen_change: Cell::default(),
            cfg,
            path,
        });
        let weak = Rc::downgrade(&panel);
        away.connect_clicked(move |_| {
            if let Some(panel) = weak.upgrade() {
                let default = glib::user_config_dir().join("kestrel/cameras.toml");
                away::show(&panel.window, panel.path == default);
            }
        });
        let weak = Rc::downgrade(&panel);
        panel.web.toggle.connect_clicked(move |_| {
            if let Some(p) = weak.upgrade() {
                p.toggle_web();
            }
        });
        let weak = Rc::downgrade(&panel);
        close.connect_clicked(move |_| {
            if let Some(p) = weak.upgrade() {
                p.window.hide();
            }
        });
        let weak = Rc::downgrade(&panel);
        panel.refresh.connect_clicked(move |_| {
            if let Some(p) = weak.upgrade() {
                p.run(Action::Refresh)
            }
        });
        let weak = Rc::downgrade(&panel);
        panel.create.connect_clicked(move |_| {
            if let Some(p) = weak.upgrade() {
                p.select(None);
            }
        });
        let weak = Rc::downgrade(&panel);
        panel.edit.connect_clicked(move |_| {
            if let Some(p) = weak.upgrade() {
                p.edit_permissions();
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
                        .filter(|p| p.mode.get() != Mode::View && !p.changing.get())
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

    /// A background refresh may be discarded. A mutation can already have
    /// created a key, so keep the main loop alive to show its receipt first.
    pub fn hold_quit(&self) -> bool {
        if self.changing.get() {
            self.window.present();
            if self
                .pending_since
                .get()
                .is_some_and(|at| at.elapsed() >= Duration::from_secs(5))
            {
                if self.quit_warned.replace(true) {
                    return false;
                }
                self.message("The account change is still pending. Quit again to exit without confirmation. Check access and the key folder before retrying.", true);
            } else {
                self.message(
                    "Finishing an account change. Review the result before quitting.",
                    true,
                );
            }
            return true;
        }
        if self.unseen_change.replace(false) {
            self.window.present();
            return true;
        }
        false
    }

    pub fn show(self: &Rc<Self>) {
        self.window.present();
        // A mutation may have finished while the panel was closed. Let the
        // operator see the result before an automatic refresh replaces it.
        if !self.changing.get() && !self.unseen_change.replace(false) && !self.refreshing.get() {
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
        self.mode.set(Mode::View);
        self.sync_web();
        self.create.set_sensitive(!self.stale.get());
        self.edit
            .set_visible(!self.stale.get() && selected.is_some_and(|a| a.valid));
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
        self.form
            .set_sensitive(!self.stale.get() || selected.is_some());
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
                .set_text("Event access includes downloads. Editing zones requires Live.");
            if self.stale.get() {
                self.message("Cached account. You can still revoke this exact revision. Refresh before granting access.", true);
            } else if account.valid {
                self.message(
                    "Editing permissions replaces the key. Revoke access to remove this account.",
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

    fn edit_permissions(&self) {
        if self.changing.get() || self.stale.get() || self.mode.get() != Mode::View {
            return;
        }
        let Some(i) = self.selected.get() else { return };
        if !self.users.borrow().get(i).is_some_and(|a| a.valid) {
            return;
        }
        self.mode.set(Mode::Edit);
        self.sync_web();
        self.edit.hide();
        self.cancel.show();
        self.title.set_text("Edit permissions");
        self.saved.parent().unwrap().hide();
        self.apply.set_label("Save with new key");
        self.apply.style_context().remove_class("outline");
        class(&self.apply, "primary");
        for g in &self.grants {
            g.live.set_sensitive(true);
            g.events.set_sensitive(true);
            g.zones.set_sensitive(g.live.is_active());
        }
        self.message(
            "Saving signs this account out and replaces its key. Share the new key privately.",
            false,
        );
        self.validate();
        self.cancel.grab_focus();
    }

    fn validate(&self) {
        let changed = if let Some(i) = self.selected.get() {
            if self.mode.get() != Mode::Edit {
                return;
            }
            let users = self.users.borrow();
            let Some(account) = users.get(i) else { return };
            self.grants.iter().any(|g| {
                g.live.is_active() != account.live.contains(&g.id)
                    || g.events.is_active() != account.events.contains(&g.id)
                    || g.zones.is_active() != account.zones.contains(&g.id)
            })
        } else {
            true
        };
        let eligible = self
            .grants
            .iter()
            .any(|g| g.live.is_active() || g.events.is_active());
        let name = self.name.text();
        let valid = operations::valid(&name);
        self.apply
            .set_sensitive(!self.stale.get() && valid && eligible && changed);
        self.hint.set_text(if !valid && !name.is_empty() {
            "Use letters, digits, dashes or underscores only."
        } else if self.mode.get() == Mode::Edit && !eligible {
            "Keep at least one permission, or cancel and choose Revoke."
        } else {
            "Event access includes downloads. Editing zones requires Live."
        });
    }

    fn rights(&self) -> [String; 3] {
        let mut grants: [Vec<String>; 3] = Default::default();
        for g in &self.grants {
            for (group, button) in grants.iter_mut().zip([&g.live, &g.events, &g.zones]) {
                if button.is_active() {
                    group.push(g.id.clone())
                }
            }
        }
        grants.map(|set| set.join(","))
    }

    fn apply(self: &Rc<Self>) {
        if self.changing.get() || !self.apply.is_sensitive() {
            return;
        }
        let Some(i) = self.selected.get() else {
            return self.run(Action::Issue {
                name: self.name.text().to_string(),
                rights: self.rights(),
            });
        };
        let Some(account) = self.users.borrow().get(i).cloned() else {
            return;
        };
        match self.mode.get() {
            Mode::Edit => self.run(Action::Update {
                account,
                rights: self.rights(),
            }),
            Mode::Revoke => self.run(Action::Revoke(account)),
            Mode::View => {
                self.mode.set(Mode::Revoke);
                self.sync_web();
                self.edit.hide();
                self.cancel.show();
                self.cancel.grab_focus();
                self.apply.set_label("Revoke access");
                self.apply.style_context().remove_class("outline");
                class(&self.apply, "danger");
                self.message("Stop future requests from this account? Previously saved or buffered video remains accessible.",true);
            }
        }
    }

    // The optional executable can live on a stalled filesystem. Only
    // Start needs this check. Launch rechecks the program independently.
    fn check_program(self: &Rc<Self>) {
        if self.checking_program.replace(true) {
            return;
        }
        let weak = Rc::downgrade(self);
        glib::MainContext::ref_thread_default().spawn_local(async move {
            let installed = gtk::gio::spawn_blocking(|| companion::program().is_some())
                .await
                .unwrap_or(false);
            if let Some(panel) = weak.upgrade() {
                panel.checking_program.set(false);
                panel.web.installed.set(installed);
                panel.sync_web();
            }
        });
    }

    fn run(self: &Rc<Self>, action: Action) {
        let Some(replies) = self.begin(&action) else {
            return;
        };
        let reload = self.reload.clone();
        // Bind edits to the same streams and archive as the open viewer.
        // Send only a comparison value to the worker, never a login.
        let scope = operations::scope(&self.cfg);
        let path = self.path.clone();
        let _ = std::thread::Builder::new()
            .name("web-profiles".into())
            .spawn(move || {
                let result = operations::perform(&path, scope, action, &reload, |receipt| {
                    let _ = replies.receipt.send(receipt.clone());
                });
                let _ = replies.result.send(result);
            });
    }

    fn begin(self: &Rc<Self>, action: &Action) -> Option<Replies> {
        // The previous mutation already delivered its receipt, but its
        // reload may still own the sole reader. Preserve that generation.
        let refresh = matches!(action, Action::Refresh);
        if refresh && self.refreshing.get() {
            return None;
        }
        if refresh && self.reload.available_permits() == 0 {
            self.message(
                "A previous read is still pending. You can revoke a listed account.",
                true,
            );
            return None;
        }
        if (self.stale.get() && !matches!(action, Action::Refresh | Action::Revoke(_)))
            || self.changing.get()
        {
            return None;
        }
        let requested = match action {
            Action::Issue { name, .. } => Some(name.clone()),
            Action::Update { account, .. } => Some(account.username.clone()),
            Action::Refresh => self
                .selected
                .get()
                .and_then(|i| self.users.borrow().get(i).map(|a| a.username.clone())),
            Action::Revoke(_) => None,
        };
        let generation = self.generation.get().wrapping_add(1);
        self.generation.set(generation);
        self.changing.set(!refresh);
        self.quit_warned.set(false);
        self.pending_since
            .set((!refresh).then(std::time::Instant::now));
        self.refreshing.set(refresh);
        self.refresh.set_sensitive(!refresh);
        if refresh {
            // A slow configuration read must not trap a cached revision.
            // Only checked revocation can proceed until a fresh list arrives.
            self.stale.set(true);
            self.select(self.selected.get());
            self.check_program();
        }
        self.sync_web();
        self.message("Checking local web access…", false);
        self.body.set_sensitive(refresh);
        self.saved.parent().unwrap().hide();
        let (tx, rx) = mpsc::sync_channel(1);
        let (done, receipts) = mpsc::sync_channel(1);
        let weak = Rc::downgrade(self);
        glib::timeout_add_local(Duration::from_millis(25), move || {
            let Some(panel) = weak.upgrade() else {
                return glib::ControlFlow::Break;
            };
            // A stale reload cannot restore a revoked account or change
            // which exact revision the user is about to revoke.
            if generation != panel.generation.get() {
                return glib::ControlFlow::Break;
            }
            if !panel.changing.get() && panel.mode.get() == Mode::Revoke {
                // Cancel can still use this result. Confirmation starts a
                // new generation and invalidates it before moving the file.
                return glib::ControlFlow::Continue;
            }
            if let Ok(receipt) = receipts.try_recv() {
                panel.changing.set(false);
                panel.refreshing.set(true);
                panel.refresh.set_sensitive(false);
                panel.body.set_sensitive(true);
                panel.unavailable(Some(&receipt), requested.as_deref());
                panel.unseen_change.set(!panel.window.is_visible());
                let completed = Outcome {
                    users: Ok(Vec::new()),
                    receipt: Some(receipt),
                };
                if let Some((message, warn)) = completed.notice() {
                    panel.message(&format!("{message} Refreshing accounts…"), warn);
                }
                panel.show_key(completed.receipt);
            }
            let result = match rx.try_recv() {
                Ok(v) => v,
                Err(mpsc::TryRecvError::Empty) => return glib::ControlFlow::Continue,
                Err(_) => Err("Unable to load local accounts. Try again.".to_owned()),
            };
            panel.refreshing.set(false);
            panel.refresh.set_sensitive(true);
            panel.changing.set(false);
            panel.sync_web();
            panel.body.set_sensitive(true);
            match result {
                Ok(out) => panel.receive(out, requested.as_deref()),
                Err(message) => {
                    if panel.mode.get() == Mode::Revoke {
                        panel.select(panel.selected.get());
                    }
                    if refresh {
                        panel.unavailable(None, requested.as_deref());
                    } else {
                        panel.unseen_change.set(!panel.window.is_visible());
                    }
                    panel.message(&message, true);
                }
            }
            glib::ControlFlow::Break
        });
        Some(Replies {
            receipt: done,
            result: tx,
        })
    }

    fn unavailable(self: &Rc<Self>, receipt: Option<&Receipt>, requested: Option<&str>) {
        // Keep the exact revisions for checked revocation only. Never
        // use the cached list to start the server or grant new access.
        self.stale.set(true);
        let mut cached = self.users.take();
        if let Some(receipt) = receipt {
            receipt.reconcile(&mut cached, requested);
        }
        for account in &mut cached {
            account.valid = false;
        }
        self.populate(cached, requested);
    }

    fn receive(self: &Rc<Self>, out: Outcome, requested: Option<&str>) {
        self.refresh_web();
        let notice = out.notice();
        match out.users {
            Ok(users) => {
                self.stale.set(false);
                self.populate(users, requested)
            }
            Err(message) => {
                self.unavailable(out.receipt.as_ref(), requested);
                self.message(message, true);
            }
        }
        if let Some((message, warn)) = notice {
            self.message(&message, warn);
            self.unseen_change.set(!self.window.is_visible());
        }
        self.show_key(out.receipt);
    }

    fn show_key(&self, receipt: Option<Receipt>) {
        if let Some(Receipt::Created(Some(key), ..) | Receipt::Updated(Some(key), ..)) = receipt {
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

#[cfg(test)]
pub(crate) fn check_refresh() {
    use kestrel_wall::accounts;
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("example.toml");
    std::fs::write(
        &path,
        "[[camera]]\nid='door'\nname='Test'\ncodec='h264'\nurl='rtsp://127.0.0.1:1/test'\n",
    )
    .unwrap();
    let cfg = Rc::new(Config::load(&path).unwrap());
    let dir = accounts::directory(&path);
    for name in ["first", "second"] {
        accounts::issue(
            &cfg,
            &dir,
            name,
            &temp.path().join(name),
            &["door".into(), String::new(), String::new()],
        )
        .unwrap();
    }
    let users = accounts::list(&cfg, &dir).unwrap();
    let window = Window::new(gtk::WindowType::Toplevel);
    let panel = Sharing::new(&window, path, cfg);
    panel.window.show();
    panel.checking_program.set(true);
    panel.web.installed.set(true);
    panel.populate(users.clone(), None);
    let tick =
        || glib::MainContext::default().block_on(glib::timeout_future(Duration::from_millis(85)));
    let refresh = panel.begin(&Action::Refresh).unwrap();
    assert!(
        panel.apply.is_sensitive() && !panel.edit.is_visible() && !panel.web.toggle.is_sensitive()
    );
    assert!(!panel.create.is_sensitive());
    panel.edit_permissions();
    assert!(panel.mode.get() == Mode::View);
    panel.apply();
    assert!(panel.mode.get() == Mode::Revoke);
    let revoke = panel.begin(&Action::Revoke(users[0].clone())).unwrap();
    let _ = refresh.result.send(Ok(Outcome {
        users: Ok(users.clone()),
        receipt: None,
    }));
    tick();
    assert!(panel.changing.get());
    let change = accounts::revoke_checked(&dir, &users[0]).unwrap();
    let receipt = Receipt::Revoked(change, users[0].clone());
    revoke.receipt.send(receipt.clone()).unwrap();
    tick();
    assert_eq!(panel.users.borrow().len(), 1);
    panel.apply();
    assert!(panel.mode.get() == Mode::Revoke);
    revoke
        .result
        .send(Ok(Outcome {
            users: Ok(users[1..].to_vec()),
            receipt: Some(receipt),
        }))
        .unwrap();
    tick();
    assert!(panel.mode.get() == Mode::Revoke && panel.stale.get());
    panel.cancel.emit_clicked();
    tick();
    assert!(!panel.stale.get());
    assert!(panel.edit.is_visible());
    assert!(panel.web.toggle.is_sensitive());
    let old = panel.begin(&Action::Refresh).unwrap();
    panel.apply();
    panel.apply();
    let _ = old.result.send(Ok(Outcome {
        users: Ok(users),
        receipt: None,
    }));
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while (panel.changing.get() || panel.refreshing.get()) && std::time::Instant::now() < deadline {
        tick();
    }
    assert!(!panel.changing.get());
    assert!(!dir.join("second.toml").exists() && panel.users.borrow().is_empty());
}
