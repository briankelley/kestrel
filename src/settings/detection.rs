use super::*;
use gtk::{ComboBoxText, Label, SpinButton};
use kestrel_wall::{
    activity::desk::{self, Action, Answer},
    model::{Archive, Config},
};

use std::{cell::RefCell, collections::HashMap, rc::Weak};

// The write belongs to the viewer, not a particular mapping of the page.
// Reopening Settings while the recorder replies must keep Apply locked.
#[derive(Default)]
pub(super) struct Session {
    applying: Cell<bool>,
    generation: Cell<u64>,
    current: RefCell<Weak<Panel>>,
    // Rejections have no row in the catalog. Preserve them across page
    // remaps until this camera's next Apply succeeds or replaces the result.
    warnings: RefCell<HashMap<u32, Warning>>,
}

struct Warning {
    message: String,
    // A rejection or failed connection settles only that attempt. A
    // previous write with a lost reply still needs a confirmed retry.
    uncertain: bool,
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
        let previous = self
            .warnings
            .borrow()
            .get(&active)
            .is_some_and(|w| w.uncertain);
        let rejected = matches!(&reply, Ok(answer) if *answer != Answer::Saved);
        let not_sent = matches!(&reply, Err(error) if error.is::<desk::NotSent>());
        let uncertain = previous || (reply.is_err() && !not_sent);
        let warning = match reply {
            Ok(Answer::Saved) => None,
            Ok(answer) => Some(answer.message().to_owned()),
            Err(_) if not_sent => Some(desk::NotSent.to_string()),
            Err(_) => Some("Recorder did not confirm the change.".to_owned()),
        };
        let saved = warning.is_none();
        if let Some(mut message) = warning {
            if previous && (rejected || not_sent) {
                message.push_str(" An earlier change is still unconfirmed.");
            }
            self.warnings
                .borrow_mut()
                .insert(active, Warning { message, uncertain });
        } else {
            self.warnings.borrow_mut().remove(&active);
        }
        let panel = self.current.borrow().upgrade();
        if let Some(panel) = &panel {
            // Read only after a reply or after the recorder has closed this
            // particular request. Reopening the panel cannot bypass the fence.
            panel.load();
        }
        if saved {
            Outcome::Saved
        } else if !uncertain
            && panel.is_some_and(|p| p.message.is_mapped() && p.camera.active() == Some(active))
        {
            Outcome::WarningShown
        } else {
            Outcome::WarningUnseen
        }
    }

    fn waiting(self: Rc<Self>, pending: desk::Pending, active: u32) -> Outcome {
        if let Some(p) = self.current.borrow().upgrade() {
            p.message
                .set_text("Waiting for the recorder to finish this change…");
        }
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
        // Seeing "Waiting" does not confirm a save. Keep Quit's explicit
        // exit choice available until the recorder settles this exact edit.
        Outcome::WarningUnseen
    }
}

// Keep text as well as the last numeric value. A spin button can contain
// an in-progress edit that GTK has not committed to its adjustment yet.
#[derive(Clone)]
struct Draft {
    enabled: bool,
    threshold: f64,
    text: String,
}

pub(super) struct Panel {
    camera: ComboBoxText,
    drafts: RefCell<HashMap<u32, Draft>>,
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
        let name = label("Minimum confidence", "footstrong");
        name.set_mnemonic_widget(Some(&threshold));
        limits.add(&name);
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
            drafts: RefCell::default(),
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
    fn acknowledge(&self) {
        if let Some(active) = self.camera.active() {
            if self.message.is_mapped()
                && !self.session.applying.get()
                && self
                    .session
                    .warnings
                    .borrow()
                    .get(&active)
                    .is_some_and(|w| !w.uncertain && self.message.text().starts_with(&w.message))
            {
                desktop_io::saw_detection_failure(active);
            }
        }
    }

    fn remember(&self) {
        // load disables Apply before any programmatic widget updates.
        if !self.save.is_sensitive() {
            return;
        }
        if let Some(active) = self.camera.active() {
            self.drafts.borrow_mut().insert(
                active,
                Draft {
                    enabled: self.enabled.is_active(),
                    threshold: self.threshold.value(),
                    text: self.threshold.text().to_string(),
                },
            );
        }
    }

    fn load(self: &Rc<Self>) {
        self.editable(false);
        let Some(generation) = self.session.begin_read() else {
            self.camera.set_sensitive(false);
            self.message.set_text("Applying…");
            return;
        };
        self.camera.set_sensitive(true);
        let Some(active) = self.camera.active() else {
            return;
        };
        let warning = self
            .session
            .warnings
            .borrow()
            .get(&active)
            .map(|w| w.message.clone());
        let i = active as usize;
        self.enabled.set_active(false);
        self.threshold.set_value(45.);
        if !self.config.is_motion(&self.config.camera[i].id) {
            self.message
                .set_text("Choose motion recording for this camera first.");
            return;
        }
        let draft = self.drafts.borrow().get(&active).cloned();
        if let Some(draft) = draft {
            self.enabled.set_active(draft.enabled);
            self.threshold.set_value(draft.threshold);
            self.threshold.set_text(&draft.text);
            let message = match warning {
                Some(note) => format!("{note}  Unapplied changes."),
                None => "Unapplied changes.".to_owned(),
            };
            self.message.set_text(&message);
            self.acknowledge();
            self.editable(true);
            return;
        }
        self.message
            .set_text(warning.as_deref().unwrap_or("Checking recorder…"));
        self.acknowledge();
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
                    Err(e) if e.is::<tokio::sync::TryAcquireError>() => {
                        // Retain only the current selection. Old reads can
                        // finish out of order and still own their worker.
                        let weak = Rc::downgrade(&ui);
                        glib::timeout_add_local_once(
                            std::time::Duration::from_millis(250),
                            move || {
                                if let Some(panel) = weak.upgrade() {
                                    if panel.session.accepts(generation)
                                        && panel.camera.active() == Some(active)
                                    {
                                        panel.load();
                                    }
                                }
                            },
                        );
                        return;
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
        ui.message.connect_map(move |_| {
            if let Some(p) = weak.upgrade() {
                p.acknowledge();
            }
        });
        let weak = Rc::downgrade(&ui);
        ui.camera.connect_changed(move |_| {
            if let Some(p) = weak.upgrade() {
                p.load();
            }
        });
        let weak = Rc::downgrade(&ui);
        ui.enabled.connect_toggled(move |b| {
            if let Some(p) = weak.upgrade() {
                p.remember();
                p.threshold.set_sensitive(b.is_active() && b.is_sensitive());
            }
        });
        let weak = Rc::downgrade(&ui);
        ui.threshold.connect_changed(move |_| {
            if let Some(p) = weak.upgrade() {
                p.remember();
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
            // The settled reply must reload this camera from the recorder.
            p.drafts.borrow_mut().remove(&active);
            let session = p.session.clone();
            session.applying.set(true);
            p.load();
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
        page.connect_map(move |_| ui.load());
    }
}

#[test]
fn rejected_apply_is_retained_per_camera_until_a_confirmed_retry() {
    let session = Session::default();
    let message = |camera| {
        session
            .warnings
            .borrow()
            .get(&camera)
            .map(|w| w.message.clone())
    };
    session.complete(0, Ok(Answer::Unavailable));
    session.complete(1, Ok(Answer::Failed));
    assert_eq!(message(0).as_deref(), Some(Answer::Unavailable.message()));
    session.complete(0, Ok(Answer::Invalid));
    assert_eq!(message(0).as_deref(), Some(Answer::Invalid.message()));
    session.complete(0, Ok(Answer::Saved));
    assert_eq!(message(0), None);
    assert_eq!(message(1).as_deref(), Some(Answer::Failed.message()));
}

#[test]
fn hidden_connection_failure_must_be_seen_before_exit() {
    let session = Session::default();
    let failure = || Err(anyhow::anyhow!("test connection").context(desk::NotSent));
    assert!(matches!(
        session.complete(0, failure()),
        Outcome::WarningUnseen
    ));
    session.complete(0, Err(anyhow::anyhow!("lost reply")));
    assert!(matches!(
        session.complete(0, failure()),
        Outcome::WarningUnseen
    ));
    assert!(session.warnings.borrow()[&0].uncertain);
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

#[test]
#[ignore = "requires a disposable GTK display and a delayed local recorder reply"]
fn gtk_delayed_classifier_reply_stays_visible_across_quit_and_reopen() -> anyhow::Result<()> {
    use std::{
        os::unix::fs::DirBuilderExt,
        time::{Duration, Instant},
    };
    gtk::init()?;
    let temp = tempfile::tempdir()?;
    let mut cfg = Config::parse(
        "[[camera]]\nid='gate'\nname='Gate'\nurl='rtsp://127.0.0.1/1'\ncodec='h264'\n\
         [[camera]]\nid='door'\nname='Door'\nurl='rtsp://127.0.0.1/2'\ncodec='h264'",
    )?;
    let store = temp.path().join("store");
    std::fs::DirBuilder::new().mode(0o700).create(&store)?;
    cfg.store = Some(store.clone());
    cfg.motion_only = true;
    let cfg = Rc::new(cfg);
    let db = rusqlite::Connection::open(store.join("index.db"))?;
    db.execute_batch(
        "CREATE TABLE recordings(camera,start_time,end_time,path);
         CREATE TABLE kestrel_classifiers(camera,source,threshold,status,last_seen);",
    )?;
    let mut desk = desk::Desk::listen(&cfg)?;
    let session = Rc::new(Session::default());
    let spin = |done: &mut dyn FnMut() -> bool| {
        let end = Instant::now() + Duration::from_secs(8);
        while !done() {
            assert!(Instant::now() < end);
            glib::MainContext::default().iteration(false);
            std::thread::sleep(Duration::from_millis(5));
        }
    };
    let open = || {
        let dialog = Window::new(gtk::WindowType::Toplevel);
        let body = col(8);
        Panel::new(&body, cfg.clone(), 0, session.clone()).connect(&body);
        dialog.add(&body);
        dialog.show_all();
        let ui = session.current.borrow().upgrade().unwrap();
        spin(&mut || ui.save.is_sensitive());
        (dialog, ui)
    };
    let (dialog, ui) = open();
    let (started, pending) = std::sync::mpsc::channel();
    let mut release = Vec::new();
    for _ in 0..4 {
        let (finish, wait) = std::sync::mpsc::channel();
        release.push(finish);
        let started = started.clone();
        desktop_io::read(
            move || {
                started.send(())?;
                wait.recv_timeout(Duration::from_secs(5))?;
                Ok(())
            },
            |_| {},
        );
    }
    let mut count = 0;
    spin(&mut || {
        count += pending.try_iter().count();
        count == 4
    });
    ui.camera.set_active(Some(1));
    glib::MainContext::default().iteration(false);
    ui.camera.set_active(Some(0));
    let since = Instant::now();
    spin(&mut || since.elapsed() > Duration::from_millis(100));
    assert!(!ui.save.is_sensitive());
    for waiter in release {
        waiter.send(())?;
    }
    spin(&mut || ui.save.is_sensitive());
    assert_eq!(ui.camera.active(), Some(0));
    ui.enabled.set_active(true);
    ui.threshold.set_value(55.);
    ui.camera.set_active(Some(1));
    spin(&mut || ui.save.is_sensitive());
    assert!(!ui.enabled.is_active());
    ui.enabled.set_active(true);
    ui.threshold.set_text("78");
    ui.camera.set_active(Some(0));
    spin(&mut || ui.save.is_sensitive());
    assert!(ui.enabled.is_active(), "Gate draft was discarded");
    assert_eq!(ui.threshold.value_as_int(), 55);
    assert!(ui.threshold.list_mnemonic_labels().iter().any(|widget| {
        widget
            .downcast_ref::<Label>()
            .is_some_and(|name| name.text() == "Minimum confidence")
    }));
    let body = dialog.child().unwrap();
    body.hide();
    body.show();
    spin(&mut || ui.save.is_sensitive() && ui.message.is_mapped());
    assert!(ui.enabled.is_active());
    assert_eq!(ui.threshold.value_as_int(), 55);
    ui.save.emit_clicked();
    spin(&mut || !desktop_io::saving());
    assert!(ui.message.is_mapped() && ui.message.text().contains("Waiting"));
    let pending_warning = desktop_io::unconfirmed();
    desk.next_edit(|_| Answer::Unavailable);
    spin(&mut || ui.save.is_sensitive());
    assert!(ui.message.text().contains(Answer::Unavailable.message()));
    assert!(!ui.enabled.is_active());
    ui.camera.set_active(Some(1));
    spin(&mut || ui.save.is_sensitive());
    assert!(ui.enabled.is_active());
    assert_eq!(ui.threshold.text().as_str(), "78");
    ui.camera.set_active(Some(0));
    spin(&mut || ui.save.is_sensitive());
    assert!(
        !ui.enabled.is_active(),
        "Settled Gate settings must replace its draft"
    );
    assert!(
        !desktop_io::unconfirmed(),
        "A visible, definite rejection has been acknowledged"
    );
    dialog.close();
    drop(ui);
    let (dialog, ui) = open();
    let message = ui.message.text();
    assert!(
        pending_warning
            && message.contains(Answer::Unavailable.message())
            && message.contains("Off"),
        "Quit warned = {pending_warning}, reopened message = {message}"
    );
    ui.camera.set_active(Some(1));
    spin(&mut || ui.save.is_sensitive());
    assert!(!ui.message.text().contains(Answer::Unavailable.message()));
    ui.camera.set_active(Some(0));
    spin(&mut || ui.save.is_sensitive());
    assert!(ui.message.text().contains(Answer::Unavailable.message()));
    ui.save.emit_clicked();
    spin(&mut || {
        desk.next_edit(|_| Answer::Saved);
        ui.save.is_sensitive()
    });
    assert!(!desktop_io::unconfirmed());
    assert!(!ui.message.text().contains(Answer::Unavailable.message()));

    // A committed edit's reply is lost. A second, rejected threshold
    // must not acknowledge the first edit even when its panel is mapped.
    ui.enabled.set_active(true);
    ui.threshold.set_value(55.);
    ui.save.emit_clicked();
    spin(&mut || !desktop_io::saving());
    assert!(!ui.save.is_sensitive() && desktop_io::unconfirmed());
    db.execute(
        "INSERT INTO kestrel_classifiers VALUES ('gate',?1,55,'Ready',NULL)",
        [kestrel_wall::model::stream_identity(&cfg.camera[0])],
    )?;
    drop(desk);
    spin(&mut || ui.save.is_sensitive());
    assert_eq!(ui.threshold.value_as_int(), 55);
    assert!(ui.message.text().contains("did not confirm"));
    assert!(desktop_io::unconfirmed());
    ui.save.emit_clicked();
    spin(&mut || !desktop_io::saving() && ui.save.is_sensitive());
    assert!(ui.message.text().contains("not sent"));
    assert!(ui.message.text().contains("earlier change"));
    assert!(desktop_io::unconfirmed());
    let mut desk = desk::Desk::listen(&cfg)?;
    ui.threshold.set_value(65.);
    ui.save.emit_clicked();
    spin(&mut || {
        desk.next_edit(|action| {
            assert_eq!(
                action,
                Action::Classify {
                    camera: 0,
                    threshold: Some(65)
                }
            );
            Answer::Unavailable
        });
        ui.save.is_sensitive()
    });
    assert!(ui.message.text().contains(Answer::Unavailable.message()));
    assert!(ui.message.text().contains("earlier change"));
    assert!(desktop_io::unconfirmed());
    dialog.close();
    drop(ui);
    let (dialog, ui) = open();
    assert!(desktop_io::unconfirmed());
    ui.save.emit_clicked();
    spin(&mut || {
        desk.next_edit(|_| Answer::Saved);
        ui.save.is_sensitive()
    });
    assert!(!desktop_io::unconfirmed());

    // Archive reads still work with no recorder. The attempted Apply
    // cannot reach a writer. A visible error should not delay Quit.
    drop(desk);
    ui.save.emit_clicked();
    spin(&mut || !desktop_io::saving() && ui.save.is_sensitive());
    assert!(ui.message.text().contains("not sent"));
    assert!(!desktop_io::unconfirmed());
    ui.save.emit_clicked();
    dialog.hide();
    spin(&mut || !desktop_io::saving());
    assert!(
        desktop_io::unconfirmed(),
        "A hidden connection error was lost"
    );
    dialog.show_all();
    spin(&mut || ui.save.is_sensitive() && ui.message.is_mapped());
    assert!(ui.message.text().contains("not sent"));
    assert!(!desktop_io::unconfirmed());
    dialog.close();
    Ok(())
}
