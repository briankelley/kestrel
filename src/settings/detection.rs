use super::*;
use gtk::{ComboBoxText, Label, SpinButton};
use kestrel_wall::{
    activity::desk::{self, Action, Answer},
    model::{Archive, Config},
};

use std::{cell::RefCell, rc::Weak};

// The write belongs to the viewer, not a particular mapping of the page.
// Reopening Settings while the recorder replies must keep Apply locked.
#[derive(Default)]
pub(super) struct Session {
    applying: Cell<bool>,
    generation: Cell<u64>,
    current: RefCell<Weak<Panel>>,
}

impl Session {
    fn begin_read(&self) -> Option<u64> {
        if self.applying.get() {
            return None;
        }
        let next = self.generation.get().wrapping_add(1);
        self.generation.set(next);
        Some(next)
    }

    fn accepts(&self, generation: u64) -> bool {
        !self.applying.get() && self.generation.get() == generation
    }

    fn complete(&self, active: u32, reply: anyhow::Result<Answer>) -> Outcome {
        self.applying.set(false);
        let warning = match reply {
            Ok(Answer::Saved) => None,
            Ok(answer) => Some(answer.message()),
            Err(_) => Some("Recorder did not confirm the change."),
        };
        let panel = self.current.borrow().upgrade();
        if let Some(panel) = &panel {
            // Read only after a reply or after the recorder has closed this
            // particular request. Reopening the panel cannot bypass the fence.
            panel.load(warning.filter(|_| panel.camera.active() == Some(active)));
        }
        if warning.is_none() {
            Outcome::Saved
        } else if panel.is_some_and(|p| p.message.is_mapped() && p.camera.active() == Some(active))
        {
            Outcome::WarningShown
        } else {
            Outcome::WarningUnseen
        }
    }

    fn waiting(self: Rc<Self>, pending: desk::Pending, active: u32) -> Outcome {
        let visible = self.current.borrow().upgrade().is_some_and(|p| {
            p.message
                .set_text("Waiting for the recorder to finish this change…");
            p.message.is_mapped() && p.camera.active() == Some(active)
        });
        // Keep the uncertain change visible and disable reapplication, but
        // never block the GTK loop or force a hung recorder to delay exit.
        glib::timeout_add_local(std::time::Duration::from_millis(200), move || {
            let Some(reply) = pending.poll() else {
                return glib::ControlFlow::Continue;
            };
            desktop_io::settled(
                desktop_io::Setting::Detection(active),
                self.complete(active, reply),
            );
            glib::ControlFlow::Break
        });
        if visible {
            Outcome::WarningShown
        } else {
            Outcome::WarningUnseen
        }
    }
}

pub(super) struct Panel {
    camera: ComboBoxText,
    enabled: CheckButton,
    threshold: SpinButton,
    save: Button,
    message: Label,
    session: Rc<Session>,
    config: Rc<Config>,
}
impl Panel {
    pub fn new(body: &gtk::Box, cfg: Rc<Config>, selected: usize, session: Rc<Session>) -> Self {
        body.add(&line("Label people, vehicles and animals on the local NVIDIA GPU. Labels appear in Events after the clip is saved. Recording continues even if analysis misses an object.", "dim"));
        let camera = picker(body, &cfg, selected);
        let enabled = CheckButton::with_label("Classify motion on this camera");
        body.add(&enabled);
        let limits = row(10);
        let threshold = SpinButton::with_range(10., 99., 1.);
        threshold.set_numeric(true);
        threshold.set_value(45.);
        limits.add(&label("Minimum confidence", "footstrong"));
        spacer(&limits);
        limits.add(&threshold);
        limits.add(&label("%", "dim"));
        body.add(&limits);
        let message = line("", "dim");
        let save = button("check", "Apply", "Apply immediately on this recorder");
        save.set_can_focus(true);
        class(&save, "primary");
        let bar = row(12);
        bar.pack_start(&message, true, true, 0);
        bar.add(&save);
        body.add(&bar);
        body.add(&line("Up to three frames per triggered clip. Scores show what was visible. A parked car can appear in a motion event.", "dim"));
        Self {
            camera,
            enabled,
            threshold,
            save,
            message,
            session,
            config: cfg,
        }
    }
    fn editable(&self, allow: bool) {
        self.enabled.set_sensitive(allow);
        self.threshold
            .set_sensitive(allow && self.enabled.is_active());
        self.save.set_sensitive(allow);
    }
    fn load(self: &Rc<Self>, warning: Option<&'static str>) {
        self.editable(false);
        let Some(generation) = self.session.begin_read() else {
            self.camera.set_sensitive(false);
            self.message.set_text("Applying…");
            return;
        };
        self.camera.set_sensitive(true);
        let Some(i) = self.camera.active().map(|i| i as usize) else {
            return;
        };
        self.enabled.set_active(false);
        self.threshold.set_value(45.);
        if !self.config.is_motion(&self.config.camera[i].id) {
            self.message
                .set_text("Choose motion recording for this camera first.");
            return;
        }
        self.message
            .set_text(warning.unwrap_or("Checking recorder…"));
        let cfg = (*self.config).clone();
        let ui = Rc::downgrade(self);
        desktop_io::read(
            move || Archive::motion_reader(&cfg)?.classifier(&cfg.camera[i]),
            move |result| {
                let Some(ui) = ui.upgrade() else {
                    return;
                };
                if !ui.session.accepts(generation) {
                    return;
                }
                let message = match result {
                    Ok(settings) => {
                        let status = if let Some(s) = settings {
                            ui.enabled.set_active(true);
                            ui.threshold.set_value(s.threshold.into());
                            let time = s
                                .last_seen
                                .and_then(|t| glib::DateTime::from_unix_local(t).ok())
                                .and_then(|t| t.format("%b %-d, %H:%M").ok());
                            if let Some(t) = time {
                                format!("{} · {t}", s.status)
                            } else {
                                s.status
                            }
                        } else {
                            "Off · No frames are sent outside this computer.".to_owned()
                        };
                        ui.editable(true);
                        status
                    }
                    Err(_) => {
                        "Cannot verify settings. Check the recorder and reopen Object labels."
                            .to_owned()
                    }
                };
                let message = match warning {
                    Some(note) => format!("{note}  {message}"),
                    None => message,
                };
                ui.message.set_text(&message);
            },
        );
    }
    pub fn connect(self, page: &gtk::Box) {
        let ui = Rc::new(self);
        ui.session.current.replace(Rc::downgrade(&ui));
        let weak = Rc::downgrade(&ui);
        ui.camera.connect_changed(move |_| {
            if let Some(p) = weak.upgrade() {
                p.load(None);
            }
        });
        let weak = Rc::downgrade(&ui);
        ui.enabled.connect_toggled(move |b| {
            if let Some(p) = weak.upgrade() {
                p.threshold.set_sensitive(b.is_active() && b.is_sensitive());
            }
        });
        let weak = Rc::downgrade(&ui);
        ui.save.connect_clicked(move |_| {
            let Some(p) = weak.upgrade() else { return };
            let Some(active) = p.camera.active() else {
                return;
            };
            if !p.save.is_sensitive() || p.session.applying.get() {
                return;
            }
            if desktop_io::saving() {
                p.message
                    .set_text("Another change is being saved. Try again shortly.");
                return;
            }
            p.threshold.update();
            let cfg = (*p.config).clone();
            let cmd = Action::Classify {
                camera: active as usize,
                threshold: p
                    .enabled
                    .is_active()
                    .then(|| p.threshold.value_as_int() as u8),
            };
            let session = p.session.clone();
            session.applying.set(true);
            p.load(None);
            desktop_io::save_for(
                desktop_io::Setting::Detection(active),
                move || desk::confirm(&cfg, &cmd),
                move |reply| match reply {
                    Ok(desk::Confirmation::Pending(request)) => session.waiting(request, active),
                    Ok(desk::Confirmation::Done(answer)) => session.complete(active, Ok(answer)),
                    Err(error) => session.complete(active, Err(error)),
                },
            );
        });
        page.connect_map(move |_| ui.load(None));
    }
}

#[test]
fn remapping_cannot_race_the_apply_or_its_followup_read() {
    let session = Session::default();
    let old = session.begin_read().unwrap();
    session.applying.set(true);
    assert!(session.begin_read().is_none());
    assert!(!session.accepts(old));
    session.applying.set(false);
    let current = session.begin_read().unwrap();
    assert!(!session.accepts(old));
    assert!(session.accepts(current));
    let switched = session.begin_read().unwrap();
    assert!(!session.accepts(current));
    assert!(session.accepts(switched));
}
