use super::*;
use gtk::{ComboBoxText, Label, SpinButton};
use kestrel_wall::{
    activity::desk::{self, Action, Answer},
    model::{Archive, Config},
};

#[derive(Clone)]
pub(super) struct Panel {
    camera: ComboBoxText,
    enabled: CheckButton,
    threshold: SpinButton,
    save: Button,
    message: Label,
    generation: Rc<Cell<u64>>,
    config: Rc<Config>,
}
impl Panel {
    pub fn new(body: &gtk::Box, cfg: Rc<Config>, selected: usize) -> Self {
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
        body.add(&line("Up to three frames per triggered clip. Scores describe what was visible, not which object moved.", "dim"));
        Self {
            camera,
            enabled,
            threshold,
            save,
            message,
            generation: Rc::new(Cell::new(0)),
            config: cfg,
        }
    }
    fn editable(&self, allow: bool) {
        self.enabled.set_sensitive(allow);
        self.threshold
            .set_sensitive(allow && self.enabled.is_active());
        self.save.set_sensitive(allow);
    }
    fn load(&self) {
        let Some(i) = self.camera.active().map(|i| i as usize) else {
            return;
        };
        let generation = self.generation.get().wrapping_add(1);
        self.generation.set(generation);
        self.enabled.set_active(false);
        self.threshold.set_value(45.);
        self.editable(false);
        if !self.config.is_motion(&self.config.camera[i].id) {
            self.message
                .set_text("Choose motion recording for this camera first.");
            return;
        }
        self.message.set_text("Checking recorder…");
        let cfg = (*self.config).clone();
        let ui = self.clone();
        desktop_io::read(
            move || Archive::motion_reader(&cfg)?.classifier(&cfg.camera[i]),
            move |result| {
                if generation != ui.generation.get() {
                    return;
                }
                match result {
                    Ok(settings) => {
                        if let Some(s) = settings {
                            ui.enabled.set_active(true);
                            ui.threshold.set_value(s.threshold.into());
                            let time = s
                                .last_seen
                                .and_then(|t| glib::DateTime::from_unix_local(t).ok())
                                .and_then(|t| t.format("%b %-d, %H:%M").ok());
                            let status = if let Some(t) = time {
                                format!("{} · {t}", s.status)
                            } else {
                                s.status
                            };
                            ui.message.set_text(&status);
                        } else {
                            ui.message
                                .set_text("Off · No frames are sent outside this computer.");
                        }
                        ui.editable(true);
                    }
                    Err(_) => ui
                        .message
                        .set_text("Start a compatible recorder to configure analysis."),
                }
            },
        );
    }
    pub fn connect(self) {
        let ui = Rc::new(self);
        let weak = Rc::downgrade(&ui);
        ui.camera.connect_changed(move |_| {
            if let Some(p) = weak.upgrade() {
                p.load();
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
            p.camera.set_sensitive(false);
            p.editable(false);
            p.message.set_text("Applying…");
            let cfg = (*p.config).clone();
            let cmd = Action::Classify {
                camera: active as usize,
                threshold: p
                    .enabled
                    .is_active()
                    .then(|| p.threshold.value_as_int() as u8),
            };
            desktop_io::save(
                move || desk::change(&cfg, &cmd),
                move |reply| {
                    p.camera.set_sensitive(true);
                    p.editable(true);
                    if matches!(reply, Ok(Answer::Saved)) {
                        p.load();
                        Outcome::Saved
                    } else {
                        p.message.set_text(
                            reply
                                .map(|r| r.message())
                                .unwrap_or("Recorder did not confirm. Reopen settings to check."),
                        );
                        if p.message.is_mapped() {
                            Outcome::WarningShown
                        } else {
                            Outcome::WarningUnseen
                        }
                    }
                },
            );
        });
        ui.load();
        // Keep controls alive for the lifetime of the page, with no signal
        // cycle from the individual controls back to it.
        if let Some(parent) = ui.camera.parent() {
            parent.connect_destroy(move |_| drop(ui.clone()));
        }
    }
}
