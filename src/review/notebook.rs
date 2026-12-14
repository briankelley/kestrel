//! A snapshot of playback at the moment the user opened Bookmarks.
//! Recorder edits bind IDs to the catalog that supplied the list. Reopening a bookmark rechecks the archive.
use super::*;
use crate::desktop_io::{self, Outcome};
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
    entries: RefCell<Vec<Bookmark>>,
    chosen: ComboBoxText,
    detail: Label,
    play: Button,
    protect: Button,
    remove: Button,
    export: Button,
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
    fn current(&self) -> Option<Bookmark> {
        self.entries
            .borrow()
            .get(self.chosen.active()? as usize)
            .cloned()
    }

    fn show_mark(&self) {
        let selection = self.current();
        let configured = selection.as_ref().filter(|b| b.camera.is_some());
        let available = configured.is_some_and(|b| b.clips > 0);
        self.play.set_sensitive(available);
        // Other cameras can still cover this interval after local expiry.
        self.export.set_sensitive(configured.is_some());
        let protected = selection.as_ref().is_some_and(|b| b.protected);
        self.protect
            .set_label(if protected { "Release…" } else { "Protect" });
        self.protect.set_sensitive(protected || available);
        self.remove.set_sensitive(selection.is_some() && !protected);
        let text = match selection {
            None => "No saved bookmarks".to_string(),
            Some(b) => {
                let state = if b.camera.is_none() {
                    "Camera removed".to_owned()
                } else if b.clips == 0 {
                    "No clips left".to_owned()
                } else if b.protected {
                    format!("Protected · {} of {} clips held", b.pinned, b.clips)
                } else {
                    format!("{} clips · Normal retention", b.clips)
                };
                format!("{}    ·    {state}", interval(b.start, b.end))
            }
        };
        self.detail.set_text(&text);
        self.detail.set_tooltip_text(Some(&text));
    }

    fn refresh(self: &Rc<Self>, keep: Option<i64>, message: &'static str) {
        self.body.set_sensitive(false);
        let cfg = self.cfg.clone();
        let weak = Rc::downgrade(self);
        desktop_io::read(
            move || Archive::motion_reader(&cfg)?.bookmarks(&cfg.camera),
            move |res| {
                let Some(ui) = weak.upgrade() else { return };
                ui.chosen.remove_all();
                ui.entries.borrow_mut().clear();
                let mut index = 0;
                match res {
                    Ok(items) => {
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
                ui.body.set_sensitive(true);
                ui.show_mark();
            },
        );
    }

    fn change(self: &Rc<Self>, action: Action) {
        let (keep, success) = match action {
            Action::Bookmark { protect: true, .. } => (
                None,
                "Bookmark saved. Its clips are protected from automatic cleanup.",
            ),
            Action::Bookmark { .. } => (None, "Bookmark saved. Normal retention still applies."),
            Action::Protect {
                id, protect: true, ..
            } => (Some(id), "Protection is on."),
            Action::Protect {
                id, protect: false, ..
            } => (Some(id), "Protection released for this bookmark."),
            Action::Remove { .. } => (None, "Bookmark removed. Footage was left in place."),
            _ => return,
        };
        let cfg = self.cfg.clone();
        self.status.set_text("Saving…");
        self.status.set_tooltip_text(None);
        self.body.set_sensitive(false);
        let weak = Rc::downgrade(self);
        desktop_io::save(
            move || desk::change(&cfg, &action),
            move |result| {
                let saved = matches!(result, Ok(Reply::Saved));
                let keep = if matches!(result, Ok(Reply::Changed)) {
                    None
                } else {
                    keep
                };
                let ui = weak.upgrade();
                let message = if saved {
                    success
                } else {
                    result
                        .map(Reply::message)
                        .unwrap_or("Recorder did not confirm. Check the list before trying again.")
                };
                let outcome = show_result(ui.as_ref().map(|window| &window.status), message, saved);
                if let Some(window) = ui {
                    window.refresh(keep, message);
                }
                outcome
            },
        );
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
            (
                "Release protection?",
                "Overdue clips may be deleted immediately by automatic cleanup.",
                "Release protection",
                Action::Protect {
                    id: mark.id,
                    generation,
                    protect: false,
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

    fn incident(&self, native: bool, span: Span) {
        if let Some(parent) = self.window.upgrade() {
            super::incident_ui::show(
                &parent,
                self.cfg.clone(),
                self.profile.clone(),
                native,
                span.camera,
                span.start,
                span.end,
            );
        }
    }

    fn selection(self: &Rc<Self>, native: bool, choices: Vec<(&'static str, Span)>) {
        let group = col(10);
        class(&group, "device-card");
        self.body.add(&group);
        let Some((_, first)) = choices.first() else {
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
        let protect = CheckButton::with_label("Protect clips from cleanup");
        if native {
            group.add(&title);
            buttons.add(&protect);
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
                ui.incident(native, s);
            }
        });
        if native {
            let save = control("bookmark", "Add bookmark", "Save the selected interval");
            class(&save, "primary");
            let weak = Rc::downgrade(self);
            save.connect_clicked(move |_| {
                if let (Some(ui), Some(s)) = (weak.upgrade(), selected()) {
                    if title.text().trim().is_empty() {
                        ui.status.set_text("Enter a bookmark name.");
                        title.grab_focus();
                        return;
                    }
                    ui.change(Action::Bookmark {
                        camera: s.camera,
                        start: s.start,
                        end: s.end,
                        title: title.text().to_string(),
                        protect: protect.is_active(),
                    });
                }
            });
            buttons.add(&save);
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
        let ui = Rc::new(Notebook {
            cfg: Arc::new((*self.cfg).clone()),
            profile,
            window: dialog.downgrade(),
            body: col(14),
            status: caption("Loading bookmarks…", "dim"),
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
        });
        layout.pack_start(&ui.body, true, true, 0);
        layout.add(&ui.status);
        dialog.add(&layout);
        let native = self.source.active_id().as_deref() == Some("native");
        ui.selection(native, self.snapshot());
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
            ui.chosen
                .connect_changed(glib::clone!(@weak ui => move |_|ui.show_mark()));
            ui.play.connect_clicked(glib::clone!(@weak ui => move |_| {
                if let Some(Bookmark{camera:Some(i),start,end,..})=ui.current(){
                    if let Some(w)=ui.window.upgrade(){w.close();}
                    jump(i,Target::Bookmark{start,end});
                }
            }));
            ui.export.connect_clicked(glib::clone!(@weak ui => move |_|{
                if let Some(Bookmark{camera:Some(camera),start,end,..})=ui.current(){
                    ui.incident(true,Span{camera,start,end});
                }
            }));
            ui.protect
                .connect_clicked(glib::clone!(@weak ui => move |_| {
                    if let Some(b)=ui.current(){
                        if b.protected {ui.confirm(&b,false);}
                        else if let Some(generation)=b.generation {
                            ui.change(Action::Protect{id:b.id,generation,protect:true});
                        } else {
                            ui.refresh(None,"Update the recorder to edit existing bookmarks.");
                        }
                    }
                }));
            ui.remove.connect_clicked(glib::clone!(@weak ui => move |_|{
                if let Some(b)=ui.current(){ui.confirm(&b,true);}
            }));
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
