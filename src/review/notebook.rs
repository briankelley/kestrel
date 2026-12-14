//! A snapshot of playback at the moment the user opened Bookmarks.
//! Recorder edits bind IDs to the catalog that supplied the list. Reopening a bookmark rechecks the archive.
use super::*;
use crate::desktop_io::{self, Outcome, Setting};
use gtk::{CheckButton, Entry, Window};
use kestrel_wall::activity::desk::{self, Action, Answer as Reply};
use std::path::PathBuf;

#[derive(Clone, Copy)]
struct Span {
    camera: usize,
    start: f64,
    end: f64,
}

fn interval(start: f64, end: f64) -> String {
    let a = local(start.floor() as i64, "%b %-d, %Y   %H:%M:%S");
    let b = local(
        end.ceil() as i64,
        if local(start as i64, "%F") == local(end.ceil() as i64, "%F") {
            "%H:%M:%S"
        } else {
            "%b %-d   %H:%M:%S"
        },
    );
    format!("{a} – {b}")
}

fn caption(text: &str, style: &str) -> Label {
    let label = label(text, style);
    label.set_xalign(0.);
    label.set_ellipsize(gtk::pango::EllipsizeMode::End);
    label
}

fn control(icon: &str, text: &str, tip: &str) -> Button {
    let b = button(icon, text, tip);
    b.set_can_focus(true);
    b
}

struct Notebook {
    cfg: Arc<Config>,
    profile: PathBuf,
    window: glib::WeakRef<Window>,
    body: BoxUi,
    status: Label,
    playback: Option<BookmarkSource>,
    listed: Cell<Option<BookmarkSource>>,
    add: Button,
    stale: Label,
    pin: CheckButton,
    entries: RefCell<Vec<Bookmark>>,
    chosen: ComboBoxText,
    detail: Label,
    play: Button,
    protect: Button,
    remove: Button,
    export: Button,
}

const WAITING: &str = "Waiting for the recorder to finish the bookmark change…";
const UPDATE: &str = "Update the recorder to add or edit bookmarks.";
const UNCONFIRMED: &str =
    "Read only. Reopen Bookmarks when the recorder responds. Check that both versions match.";

// The request belongs to the viewer. Closing a dialog drops its widgets,
// but a new dialog must wait for the same writer before reading the list.
thread_local! {
    static EDIT: RefCell<Option<Weak<Notebook>>> = const { RefCell::new(None) };
}

// A queued archive refresh may outlive the dialog. Set the actual
// result before deciding whether shutdown still owes a warning.
fn show_result(status: Option<&Label>, message: &str, saved: bool) -> Outcome {
    if let Some(label) = status {
        label.set_text(message);
        label.set_tooltip_text(Some(message));
    }
    if saved {
        Outcome::Saved
    } else if status.is_some_and(|label| label.is_mapped()) {
        Outcome::WarningShown
    } else {
        Outcome::WarningUnseen
    }
}

impl Notebook {
    fn new(
        cfg: Arc<Config>,
        profile: PathBuf,
        dialog: &Window,
        playback: Option<BookmarkSource>,
    ) -> Rc<Self> {
        Rc::new(Self {
            cfg,
            profile,
            window: dialog.downgrade(),
            body: col(14),
            status: caption("Loading bookmarks…", "dim"),
            playback,
            listed: Cell::new(None),
            add: control("bookmark", "Add bookmark", "Save the selected interval"),
            stale: caption(
                "Archive changed. Refresh playback before adding a bookmark.",
                "zone-warning",
            ),
            pin: CheckButton::with_label("Protect clips from cleanup"),
            entries: RefCell::new(Vec::new()),
            chosen: ComboBoxText::new(),
            detail: caption("", "dim"),
            play: control(
                "play",
                "Review",
                "Open the first available recording in this bookmark",
            ),
            protect: control(
                "bookmark",
                "Protect",
                "Keep these recordings through cleanup",
            ),
            remove: control("clear", "Remove…", "Remove an unprotected bookmark"),
            export: control(
                "save",
                "Export incident…",
                "Compile this interval across cameras",
            ),
        })
    }

    fn current(&self) -> Option<Bookmark> {
        self.entries
            .borrow()
            .get(self.chosen.active()? as usize)
            .cloned()
    }

    // A list refresh can follow an archive replacement or a recorder
    // restart. It authorizes edits to those rows, never to stale playback.
    fn creation_generation(&self) -> Option<[u8; 16]> {
        self.playback
            .filter(|&p| Some(p) == self.listed.get())?
            .generation()
    }

    fn show_mark(&self) {
        let selection = self.current();
        let configured = selection.as_ref().filter(|b| b.camera.is_some());
        let indexed = configured.is_some_and(|b| b.clips > 0);
        self.play.set_sensitive(indexed);
        // Other cameras can still cover this interval after local expiry.
        self.export.set_sensitive(selection.is_some());
        let protected = selection.as_ref().is_some_and(|b| b.protected);
        self.protect
            .set_label(if protected { "Release…" } else { "Protect" });
        let editable = self.listed.get().is_some();
        let releasable = selection.as_ref().is_some_and(|b| b.activation.is_some());
        self.protect
            .set_sensitive(editable && if protected { releasable } else { indexed });
        self.remove
            .set_sensitive(editable && selection.is_some() && !protected);
        let text = match selection {
            None => "No saved bookmarks".to_string(),
            Some(b) => {
                let camera = if b.camera.is_none() {
                    "Camera removed · "
                } else {
                    ""
                };
                let state = if b.protected && !releasable {
                    "Protected · Update the recorder to release".to_owned()
                } else if b.protected {
                    format!(
                        "Protected · {} pin{}",
                        b.pinned,
                        if b.pinned == 1 { "" } else { "s" }
                    )
                } else {
                    "Normal retention".to_owned()
                };
                let plural = if b.clips == 1 { "" } else { "s" };
                format!(
                    "{}    ·    {camera}{} indexed overlap{plural} · {state}",
                    interval(b.start, b.end),
                    b.clips
                )
            }
        };
        self.detail.set_text(&text);
        self.detail.set_tooltip_text(Some(&text));
    }

    fn refresh(self: &Rc<Self>, keep: Option<i64>, message: &'static str) {
        self.body.set_sensitive(false);
        if EDIT.with_borrow_mut(|edit| {
            if edit.is_none() {
                return false;
            }
            *edit = Some(Rc::downgrade(self));
            true
        }) {
            self.status.set_text(WAITING);
            self.status.set_tooltip_text(Some(WAITING));
            return;
        }
        let cfg = self.cfg.clone();
        let weak = Rc::downgrade(self);
        desktop_io::read(
            move || {
                // A new viewer cannot use the previous viewer's EDIT token.
                // Only a list read after a recorder reply can enable edits.
                let settled = desk::bookmarks_settled(&cfg);
                let snapshot = Archive::motion_reader(&cfg)?.bound_bookmarks(&cfg.camera)?;
                Ok((settled, snapshot))
            },
            move |res| {
                let Some(ui) = weak.upgrade() else { return };
                ui.chosen.remove_all();
                ui.entries.borrow_mut().clear();
                ui.listed.set(None);
                let mut index = 0;
                match res {
                    Ok((settled, (source, items))) => {
                        if settled && source.generation().is_some() {
                            ui.listed.set(Some(source));
                        }
                        for (i, mark) in items.iter().enumerate() {
                            let name = mark
                                .camera
                                .map(|n| cfg_name(&ui.cfg, n))
                                .unwrap_or_else(|| mark.camera_id.clone());
                            let title = format!(
                                "{}  ·  {}  ·  {}",
                                mark.title,
                                name,
                                local(mark.start as i64, "%b %-d %H:%M:%S")
                            );
                            ui.chosen.append_text(&title);
                            if keep == Some(mark.id) {
                                index = i;
                            }
                        }
                        ui.entries.replace(items);
                        let message = if source.generation().is_none() {
                            UPDATE
                        } else if !settled {
                            UNCONFIRMED
                        } else {
                            message
                        };
                        ui.status.set_text(message);
                        ui.status.set_tooltip_text(Some(message));
                    }
                    Err(_) => {
                        let text=format!("{message} Bookmarks need a connected Kestrel archive and a compatible recorder.");
                        ui.status.set_text(&text);
                        ui.status.set_tooltip_text(Some(&text));
                    }
                }
                if !ui.entries.borrow().is_empty() {
                    ui.chosen.set_active(Some(index as u32));
                }
                let can_add = ui.creation_generation().is_some();
                ui.add.set_sensitive(can_add);
                ui.pin.set_sensitive(can_add);
                ui.stale.set_visible(ui.listed.get().is_some() && !can_add);
                ui.body.set_sensitive(true);
                ui.show_mark();
            },
        );
    }

    fn change(self: &Rc<Self>, action: Action) {
        if !self.body.is_sensitive()
            || self.listed.get().is_none()
            || EDIT.with_borrow(Option::is_some)
        {
            return;
        }
        let (keep, success) = match action {
            Action::Bookmark { protect: true, .. } => (
                None,
                "Bookmark saved. Its clips are protected from automatic cleanup.",
            ),
            Action::Bookmark { .. } => (None, "Bookmark saved. Normal retention still applies."),
            Action::Protect { id, .. } => (Some(id), "Protection is on."),
            Action::Release { id, .. } => (Some(id), "Protection released for this bookmark."),
            Action::Remove { .. } => (None, "Bookmark removed. Footage was left in place."),
            _ => return,
        };
        let cfg = self.cfg.clone();
        self.status.set_text("Saving…");
        self.status.set_tooltip_text(None);
        self.body.set_sensitive(false);
        EDIT.set(Some(Rc::downgrade(self)));
        desktop_io::save_for(
            Setting::Bookmarks,
            move || desk::confirm(&cfg, &action),
            move |result| match result {
                Ok(desk::Confirmation::Pending(request)) => {
                    // A timeout leaves the transaction outstanding. Poll the
                    // same socket without blocking GTK or retrying the edit.
                    glib::timeout_add_local(std::time::Duration::from_millis(200), move || {
                        let Some(reply) = request.poll() else {
                            return glib::ControlFlow::Continue;
                        };
                        desktop_io::bookmark_reply(
                            reply.is_ok(),
                            Self::complete(reply, keep, success),
                        );
                        glib::ControlFlow::Break
                    });
                    let ui = EDIT.with_borrow(|edit| edit.as_ref().and_then(Weak::upgrade));
                    show_result(ui.as_ref().map(|ui| &ui.status), WAITING, false);
                    // A visible progress message is not a terminal warning.
                    // Keep shutdown informed until the actual reply settles.
                    Outcome::WarningUnseen
                }
                Ok(desk::Confirmation::Done(reply)) => Self::complete(Ok(reply), keep, success),
                Err(error) => Self::complete(Err(error), keep, success),
            },
        );
    }

    fn complete(
        result: anyhow::Result<Reply>,
        keep: Option<i64>,
        success: &'static str,
    ) -> Outcome {
        let ui = EDIT.take().and_then(|weak| weak.upgrade());
        let saved = matches!(result, Ok(Reply::Saved));
        let keep = if matches!(result, Ok(Reply::Changed)) {
            None
        } else {
            keep
        };
        let message = match result {
            Ok(Reply::Saved) => success,
            Ok(Reply::Invalid) => "Check the bookmark and make sure the recorder is up to date.",
            Ok(answer) => answer.message(),
            Err(_) => "Recorder did not confirm. Check the list before trying again.",
        };
        let outcome = show_result(ui.as_ref().map(|window| &window.status), message, saved);
        if let Some(window) = ui {
            window.refresh(keep, message);
        }
        outcome
    }

    fn confirm(self: &Rc<Self>, mark: &Bookmark, remove: bool) {
        let Some(parent) = self.window.upgrade() else {
            return;
        };
        let Some(generation) = mark.generation else {
            self.refresh(None, "Update the recorder to edit existing bookmarks.");
            return;
        };
        let (title, description, verb, action) = if remove {
            (
                "Remove this bookmark?",
                "The recording files will remain on disk.",
                "Remove bookmark",
                Action::Remove {
                    id: mark.id,
                    generation,
                },
            )
        } else {
            let Some(activation) = mark.activation.filter(|_| mark.protected) else {
                self.refresh(Some(mark.id), UPDATE);
                return;
            };
            (
                "Release protection?",
                "Overdue clips may be deleted immediately by automatic cleanup.",
                "Release protection",
                Action::Release {
                    id: mark.id,
                    generation,
                    activation,
                },
            )
        };
        let prompt = gtk::MessageDialog::new(
            Some(&parent),
            gtk::DialogFlags::MODAL | gtk::DialogFlags::DESTROY_WITH_PARENT,
            gtk::MessageType::Warning,
            gtk::ButtonsType::None,
            title,
        );
        prompt.set_secondary_text(Some(&format!("{}\n{}", mark.title, description)));
        prompt.add_button("Cancel", gtk::ResponseType::Cancel);
        prompt.add_button(verb, gtk::ResponseType::Accept);
        prompt.set_default_response(gtk::ResponseType::Cancel);
        let weak = Rc::downgrade(self);
        prompt.connect_response(move |dialog, response| {
            if response != gtk::ResponseType::DeleteEvent {
                dialog.close();
            }
            if let (gtk::ResponseType::Accept, Some(ui)) = (response, weak.upgrade()) {
                ui.change(action.clone());
            }
        });
        prompt.present();
    }

    fn incident(&self, source: incident::Source, camera: Option<usize>, start: f64, end: f64) {
        if let Some(parent) = self.window.upgrade() {
            super::incident_ui::show(
                &parent,
                self.cfg.clone(),
                self.profile.clone(),
                source,
                camera,
                start,
                end,
            );
        }
    }

    fn selection(
        self: &Rc<Self>,
        identity: Option<ArchiveIdentity>,
        choices: Vec<(&'static str, Span)>,
    ) {
        let group = col(10);
        class(&group, "device-card");
        self.body.add(&group);
        let (Some(identity), Some((_, first))) = (identity, choices.first()) else {
            group.add(&caption(
                "Open an event or recording to bookmark or export it.",
                "dim",
            ));
            return;
        };
        group.add(&caption(
            &format!("In playback    ·    {}", cfg_name(&self.cfg, first.camera)),
            "device-title",
        ));
        let ranges = ComboBoxText::new();
        for (name, span) in &choices {
            ranges.append_text(&format!(
                "{}    ·    {}",
                name,
                interval(span.start, span.end)
            ));
        }
        ranges.set_active(Some(0));
        group.add(&ranges);
        let title = Entry::new();
        title.set_max_length(120);
        title.set_placeholder_text(Some("Bookmark name"));
        title.set_text(&format!(
            "{} · {}",
            cfg_name(&self.cfg, first.camera),
            local(first.start as i64, "%b %-d %H:%M:%S")
        ));
        let buttons = row(10);
        let native = identity.is_native();
        if native {
            group.add(&title);
            self.stale.set_no_show_all(true);
            group.add(&self.stale);
            buttons.add(&self.pin);
        } else {
            group.add(&caption(
                "Bookmarks and protection are available for Kestrel recordings.",
                "dim",
            ));
        }
        spacer(&buttons);
        let export = control("save", "Export incident…", "Compile footage across cameras");
        buttons.add(&export);
        let selected = Rc::new(move || choices.get(ranges.active()? as usize).map(|(_, s)| *s));
        let weak = Rc::downgrade(self);
        let range = selected.clone();
        export.connect_clicked(move |_| {
            if let (Some(ui), Some(s)) = (weak.upgrade(), range()) {
                ui.incident(
                    incident::Source::Current(identity),
                    Some(s.camera),
                    s.start,
                    s.end,
                );
            }
        });
        if native {
            class(&self.add, "primary");
            let weak = Rc::downgrade(self);
            self.add.connect_clicked(move |_| {
                if let (Some(ui), Some(s)) = (weak.upgrade(), selected()) {
                    let Some(generation) = ui.creation_generation() else {
                        return;
                    };
                    if title.text().trim().is_empty() {
                        ui.status.set_text("Enter a bookmark name.");
                        title.grab_focus();
                        return;
                    }
                    ui.change(Action::Bookmark {
                        generation,
                        camera: s.camera,
                        start: s.start,
                        end: s.end,
                        title: title.text().to_string(),
                        protect: ui.pin.is_active(),
                    });
                }
            });
            buttons.add(&self.add);
        }
        group.add(&buttons);
    }
}

fn cfg_name(cfg: &Config, i: usize) -> String {
    camera_title(cfg, &cfg.camera[i])
}

impl Review {
    fn snapshot(&self) -> Vec<(&'static str, Span)> {
        if self.clip_list.get() != ClipList::Ready || self.compare.switching() {
            return vec![];
        }
        let p = self.player.borrow();
        let Some(clip) = p.clips.get(p.active) else {
            return vec![];
        };
        let mut choices = Vec::new();
        if !self.comparing() {
            if let Some(e) = self.selected().filter(|e| {
                e.camera == p.camera
                    && e.exact_end > e.exact_start
                    && e.exact_end - e.exact_start <= 86400.
            }) {
                choices.push((
                    if self.footage {
                        "Recording window"
                    } else {
                        "Event"
                    },
                    Span {
                        camera: p.camera,
                        start: e.exact_start,
                        end: e.exact_end,
                    },
                ));
            }
        }
        choices.push((
            "Playing clip",
            Span {
                camera: p.camera,
                start: clip.start,
                end: clip.end,
            },
        ));
        choices
    }

    pub fn notebook(
        &self,
        parent: &Window,
        profile: PathBuf,
        jump: impl Fn(usize, Target) + 'static,
    ) {
        let dialog = Window::new(gtk::WindowType::Toplevel);
        dialog.set_title("Kestrel · Bookmarks");
        dialog.set_transient_for(Some(parent));
        dialog.set_modal(true);
        dialog.set_destroy_with_parent(true);
        dialog.set_decorated(false);
        dialog.set_position(gtk::WindowPosition::CenterOnParent);
        dialog.set_default_size(705, 425);
        class(&dialog, "sharing");
        class(&dialog, "wall-settings");
        let layout = col(13);
        layout.set_border_width(16);
        let head = row(10);
        head.add(&icon("bookmark", 19));
        head.add(&label("Bookmarks & incidents", "heading"));
        spacer(&head);
        let close = control("close", "Close  ·  Esc", "Return to playback");
        head.add(&close);
        layout.add(&head);
        let weak = dialog.downgrade();
        close.connect_clicked(move |_| {
            if let Some(d) = weak.upgrade() {
                d.close();
            }
        });
        dialog.connect_key_press_event(|w, event| {
            if event.keyval() == gdk::keys::constants::Escape {
                w.close();
                glib::Propagation::Stop
            } else {
                glib::Propagation::Proceed
            }
        });
        let archive = self.archive.borrow();
        let ui = Notebook::new(
            Arc::new((*self.cfg).clone()),
            profile,
            &dialog,
            archive.as_ref().and_then(|a| a.bookmark),
        );
        layout.pack_start(&ui.body, true, true, 0);
        layout.add(&ui.status);
        dialog.add(&layout);
        ui.selection(archive.as_ref().map(|a| a.identity), self.snapshot());
        drop(archive);
        if self.cfg.store.is_some() {
            let group = col(10);
            class(&group, "device-card");
            group.add(&caption("Saved bookmarks", "device-title"));
            limit_choice_names(&ui.chosen, 48);
            group.add(&ui.chosen);
            group.add(&ui.detail);
            let actions = row(8);
            actions.add(&ui.remove);
            spacer(&actions);
            for b in [&ui.protect, &ui.export, &ui.play] {
                actions.add(b);
            }
            group.add(&actions);
            ui.body.add(&group);
            ui.chosen.connect_changed(glib::clone!(
                #[weak]
                ui,
                move |_| ui.show_mark()
            ));
            ui.play.connect_clicked(glib::clone!(
                #[weak]
                ui,
                move |_| {
                    if let Some(
                        mark @ Bookmark {
                            camera: Some(i),
                            start,
                            end,
                            ..
                        },
                    ) = ui.current()
                    {
                        if let Some(w) = ui.window.upgrade() {
                            w.close();
                        }
                        jump(
                            i,
                            Target::Bookmark {
                                start,
                                end,
                                source: mark.source(),
                            },
                        );
                    }
                }
            ));
            ui.export.connect_clicked(glib::clone!(
                #[weak]
                ui,
                move |_| {
                    if let Some(mark) = ui.current() {
                        ui.incident(
                            incident::Source::Bookmark(mark.source()),
                            mark.camera,
                            mark.start,
                            mark.end,
                        );
                    }
                }
            ));
            ui.protect.connect_clicked(glib::clone!(
                #[weak]
                ui,
                move |_| {
                    if let Some(b) = ui.current() {
                        if b.protected {
                            ui.confirm(&b, false);
                        } else if let Some(generation) = b.generation {
                            ui.change(Action::Protect {
                                id: b.id,
                                generation,
                            });
                        } else {
                            ui.refresh(None, "Update the recorder to edit existing bookmarks.");
                        }
                    }
                }
            ));
            ui.remove.connect_clicked(glib::clone!(
                #[weak]
                ui,
                move |_| {
                    if let Some(b) = ui.current() {
                        ui.confirm(&b, true);
                    }
                }
            ));
            ui.refresh(
                None,
                "Protecting a bookmark keeps the full clips that overlap it.",
            );
        } else {
            ui.status
                .set_text("Connect a Kestrel recording store to save bookmarks.");
        }
        dialog.connect_destroy(move |_| ui.body.set_sensitive(false));
        dialog.show_all();
        dialog.present();
    }
}

#[test]
#[ignore = "requires a disposable GTK display"]
fn gtk_reopening_bookmarks_waits_for_the_original_recorder_reply() -> anyhow::Result<()> {
    use std::time::{Duration, Instant};
    gtk::init().unwrap();
    use std::os::unix::fs::PermissionsExt;
    let temp = tempfile::Builder::new()
        .permissions(std::fs::Permissions::from_mode(0o700))
        .tempdir()?;
    let mut cfg = Config::parse(
        "[[camera]]\nid='gate'\nname='Gate'\nurl='rtsp://127.0.0.1/1'\ncodec='h264'",
    )?;
    cfg.store = Some(temp.path().to_owned());
    let cfg = Arc::new(cfg);
    let db = rusqlite::Connection::open(temp.path().join("index.db"))?;
    db.execute_batch(
        "CREATE TABLE recordings(camera,start_time,end_time,path);
         INSERT INTO recordings VALUES('gate',1,2,'clip');
         CREATE TABLE kestrel_protected(path,bookmark_id);
         CREATE TABLE kestrel_bookmarks(id,camera,title,start_time,end_time,protected);
         CREATE TABLE kestrel_hold_tokens(bookmark_id INTEGER PRIMARY KEY,activation BLOB);
         CREATE TABLE kestrel_notebook(id,generation);
         INSERT INTO kestrel_notebook VALUES(1,zeroblob(16));",
    )?;
    let mut desk = desk::Desk::listen(&cfg)?;
    let spin = |done: &mut dyn FnMut() -> bool| {
        let end = Instant::now() + Duration::from_secs(8);
        while !done() {
            assert!(Instant::now() < end);
            glib::MainContext::default().iteration(false);
            std::thread::sleep(Duration::from_millis(5));
        }
    };
    let load = |desk: &mut desk::Desk, ui: &Notebook| {
        spin(&mut || {
            desk.next_edit(|_| panic!("Unexpected edit while loading"));
            ui.body.is_sensitive()
        });
    };
    let playback = Index::new(Archive::motion_reader(&cfg)?);
    let open = || {
        let dialog = Window::new(gtk::WindowType::Toplevel);
        let ui = Notebook::new(cfg.clone(), PathBuf::new(), &dialog, playback.bookmark);
        ui.selection(
            Some(playback.identity),
            vec![(
                "Clip",
                Span {
                    camera: 0,
                    start: 1.,
                    end: 2.,
                },
            )],
        );
        let layout = col(10);
        layout.add(&ui.body);
        layout.add(&ui.status);
        dialog.add(&layout);
        dialog.show_all();
        ui.refresh(None, "Loaded");
        (dialog, ui)
    };
    let (dialog, ui) = open();
    load(&mut desk, &ui);
    assert!(ui.add.is_sensitive());
    ui.pin.set_active(true);
    ui.add.emit_clicked();
    // Leave the request on the socket until the client has timed out.
    spin(&mut || !desktop_io::saving());
    assert!(ui.status.text().contains("Waiting"), "{}", ui.status.text());
    assert!(desktop_io::unconfirmed());
    assert!(!ui.body.is_sensitive());
    dialog.close();
    drop(ui);
    let (dialog, ui) = open();
    assert!(ui.status.text().contains("Waiting"));
    assert!(!ui.body.is_sensitive());
    ui.add.emit_clicked();
    assert!(!desktop_io::saving());
    desk.next_edit(|request| {
        assert!(
            matches!(request,Action::Bookmark{generation,protect:true,..} if generation == [0;16])
        );
        db.execute_batch(
            "INSERT INTO kestrel_bookmarks VALUES(1,'gate','Gate',1,2,1);
                          INSERT INTO kestrel_protected VALUES('clip',1);
                          INSERT INTO kestrel_hold_tokens VALUES(1,zeroblob(16));",
        )
        .unwrap();
        Reply::Saved
    });
    load(&mut desk, &ui);
    assert_eq!(ui.entries.borrow().len(), 1);
    assert_eq!(ui.current().unwrap().pinned, 1);
    assert!(ui.status.text().contains("Bookmark saved"));
    assert!(ui.detail.text().contains("1 indexed overlap"));
    assert!(ui.detail.text().contains("1 pin"));
    assert!(!desktop_io::unconfirmed());
    desk.next_edit(|_| panic!("Duplicate edit"));
    // A second viewer renews protection while the prompt is open. Send
    // the displayed activation once, then wait for fresh confirmation.
    let displayed = ui.current().unwrap();
    ui.confirm(&displayed, false);
    let prompt = Window::list_toplevels()
        .into_iter()
        .filter_map(|w| w.downcast::<gtk::MessageDialog>().ok())
        .find(|d| d.transient_for().as_ref() == Some(&dialog))
        .unwrap();
    db.execute("UPDATE kestrel_hold_tokens SET activation=?1", [[1_u8; 16]])?;
    prompt.response(gtk::ResponseType::Accept);
    let mut releases = 0;
    spin(&mut || {
        desk.next_edit(|request| {
            assert_eq!(
                request,
                Action::Release {
                    id: displayed.id,
                    generation: displayed.generation.unwrap(),
                    activation: displayed.activation.unwrap(),
                }
            );
            releases += 1;
            Reply::HoldChanged
        });
        ui.body.is_sensitive()
    });
    assert_eq!(releases, 1);
    assert_eq!(ui.current().unwrap().activation, Some([1; 16]));
    assert!(ui.protect.is_sensitive());
    assert!(ui.status.text().contains(Reply::HoldChanged.message()));
    desk.next_edit(|_| panic!("No automatic release of a newer hold"));

    // A timed-out edit has a pending warning until the recorder replies.
    // The visible terminal rejection should clear only that warning.
    ui.add.emit_clicked();
    spin(&mut || !desktop_io::saving());
    assert!(desktop_io::unconfirmed());
    desk.next_edit(|_| Reply::Changed);
    load(&mut desk, &ui);
    assert!(ui.status.text().contains(Reply::Changed.message()));
    assert!(!desktop_io::unconfirmed());
    // The recorder restarted after playback opened. The new list is
    // editable, but the old playback cannot authorize another hold.
    db.execute_batch("UPDATE kestrel_notebook SET generation=randomblob(16)")?;
    ui.refresh(None, "Loaded");
    load(&mut desk, &ui);
    assert!(ui.stale.is_visible());
    assert!(!ui.add.is_sensitive() && !ui.pin.is_sensitive());
    assert!(ui.protect.is_sensitive());
    ui.add.emit_clicked();
    assert!(!desktop_io::saving());
    // Even copying the same generation and index rows to a new catalog
    // must not enable the old selection.
    db.execute_batch("UPDATE kestrel_notebook SET generation=zeroblob(16)")?;
    let index = temp.path().join("index.db");
    let old = temp.path().join("old.db");
    std::fs::rename(&index, &old)?;
    std::fs::copy(old, &index)?;
    let db = rusqlite::Connection::open(index)?;
    db.execute_batch("INSERT INTO kestrel_bookmarks VALUES(2,'old','Retired',1,2,0)")?;
    ui.refresh(None, "Loaded");
    load(&mut desk, &ui);
    assert!(!ui.add.is_sensitive() && !ui.pin.is_sensitive());
    assert!(ui.stale.is_visible());
    assert_eq!(ui.current().unwrap().camera, None);
    assert!(ui.remove.is_sensitive() && ui.export.is_sensitive());
    assert!(!ui.play.is_sensitive() && !ui.protect.is_sensitive());
    ui.add.emit_clicked();
    assert!(!desktop_io::saving());
    desk.next_edit(|_| panic!("Unexpected edit from stale playback"));
    drop(desk);
    ui.refresh(Some(1), "Loaded");
    spin(&mut || ui.body.is_sensitive());
    assert_eq!(ui.status.text(), UNCONFIRMED);
    assert!(!ui.add.is_sensitive() && !ui.protect.is_sensitive() && !ui.remove.is_sensitive());
    assert!(ui.play.is_sensitive() && ui.export.is_sensitive());
    db.execute_batch("DROP TABLE kestrel_notebook")?;
    ui.refresh(Some(1), "Loaded");
    spin(&mut || ui.body.is_sensitive());
    assert_eq!(ui.status.text(), UPDATE);
    assert!(!ui.add.is_sensitive() && !ui.pin.is_sensitive());
    assert!(!ui.protect.is_sensitive() && !ui.remove.is_sensitive());
    assert!(ui.play.is_sensitive() && ui.export.is_sensitive());
    dialog.close();
    Ok(())
}
