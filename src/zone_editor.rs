//! An editor on top of the existing wall feed. The camera continues to play at
//! its original framing and the recorder only sees a new mask after Save.
use crate::{
    desktop_io::{self, Outcome},
    widgets::*,
};
mod filters;
mod history;
mod interaction;
mod labels;
mod period;
mod preview;
mod trail;
mod weekly;
use gtk::{cairo, gdk, gdk::keys::constants as key, prelude::*, Button, Label};
use history::{Change, Slider};
use interaction::{Corner, Drag, Tool};
use kestrel_wall::activity::Probe;
use kestrel_wall::zones::{self, SaveOutcome, Settings, Zone};
use preview::{Layer, Preview};
use std::{
    borrow::Cow,
    cell::{Cell, RefCell},
    collections::HashMap,
    path::PathBuf,
    rc::Rc,
    sync::{Arc, Condvar, LazyLock, Mutex},
};

type Point = (f64, f64);
const EDIT_TIP: &str = "In Watch or Ignore, press Enter on the picture to add a centered zone.\nDrag a zone to move it or a corner to resize it.\nPage Up and Page Down select zones. Arrows move. Shift + arrows resize.\nDelete removes the selection. Esc cancels a drag or leaves Edit.";

/// Install before the window shortcuts. One Escape should cancel a drag or
/// clear the selection without auto-repeat also discarding the draft.
pub fn guard_escape(window: &gtk::Window, panel: &gtk::Box) {
    let held = Rc::new(Cell::new(false));
    let down = held.clone();
    let panel = panel.clone();
    window.connect_key_press_event(move |_, event| {
        if event.keyval() != key::Escape || (!down.get() && !panel.is_mapped()) {
            return glib::Propagation::Proceed;
        }
        down.replace(true).into()
    });
    let down = held.clone();
    window.connect_key_release_event(move |_, event| {
        if event.keyval() == key::Escape {
            down.set(false);
        }
        glib::Propagation::Proceed
    });
    window.connect_focus_out_event(move |_, _| {
        held.set(false);
        glib::Propagation::Proceed
    });
}

#[derive(Clone, Copy, PartialEq)]
pub(crate) struct Frame {
    pub(crate) left: f64,
    pub(crate) top: f64,
    pub(crate) w: f64,
    pub(crate) h: f64,
}

impl Frame {
    pub(crate) fn fit((w, h): (i32, i32), aspect: f64) -> Option<Self> {
        if w < 1 || h < 1 || !aspect.is_finite() || aspect <= 0. {
            return None;
        }
        let (w, h) = (f64::from(w), f64::from(h));
        let width = w.min(h * aspect);
        let height = h.min(w / aspect);
        Some(Self {
            left: (w - width) / 2.,
            top: (h - height) / 2.,
            w: width,
            h: height,
        })
    }

    pub(crate) fn point(&self, (x, y): Point, clamp: bool) -> Option<Point> {
        let x = (x - self.left) / self.w;
        let y = (y - self.top) / self.h;
        if !clamp && (!(0.0..=1.).contains(&x) || !(0.0..=1.).contains(&y)) {
            return None;
        }
        Some((x.clamp(0., 1.), y.clamp(0., 1.)))
    }
}

fn rect((x, y): Point, (u, v): Point, exclude: bool) -> Zone {
    Zone {
        x: x.min(u),
        y: y.min(v),
        w: (u - x).abs(),
        h: (v - y).abs(),
        exclude,
        sensitivity: None,
    }
}

fn usable(z: &Zone) -> bool {
    z.w >= 1. / zones::WIDTH as f64 && z.h >= 1. / zones::HEIGHT as f64
}

#[derive(Default)]
pub(crate) struct Draft {
    path: PathBuf,
    original: zones::Profile,
    period: period::Period,
    weekly: weekly::Weekly,
    settings: Settings,
    history: Vec<Change>,
    slider: Slider,
    drag: Option<Drag>,
    selected: Option<usize>,
    exclude: bool,
    invalid_file: bool,
    outcome: Option<SaveOutcome>,
    sync_retry: Option<Arc<zones::UnconfirmedSave>>,
    confirmation: Option<Arc<zones::UnconfirmedSave>>,
}

impl Draft {
    pub(crate) fn load(path: PathBuf) -> anyhow::Result<Self> {
        Self::load_at(path, kestrel_wall::hours::local_week_minute())
    }

    pub(crate) fn load_at(path: PathBuf, minute: Option<u16>) -> anyhow::Result<Self> {
        use std::time::{Duration, Instant};
        const LIMIT: Duration = Duration::from_secs(2);
        let start = Instant::now();
        // The save worker can outlive its editor. Wait here on the read
        // worker, before taking a baseline for either live or replay edits.
        let (pending, _) = PUBLISHED
            .wait_timeout_while(PUBLICATIONS.lock().unwrap(), LIMIT, |paths| {
                paths.get(&path).is_some_and(|entry| entry.writing)
            })
            .unwrap();
        if let Some(entry) = pending.get(&path) {
            anyhow::ensure!(
                !entry.writing,
                "Motion settings are busy. Try again shortly."
            );
            // Both live and replay must check the exact submitted file.
            // Reading the visible name here could adopt a successor instead.
            if let Some((submitted, receipt)) = &entry.unconfirmed {
                return Ok(Self {
                    path,
                    confirmation: Some(receipt.clone()),
                    ..Self::from_profile(submitted.clone(), minute)
                });
            }
        }
        drop(pending);
        // A different camera or another process may own the same directory
        // lock. Both live and replay load on workers. Bound the wait so the
        // caller can offer another attempt without installing a default.
        let loaded = loop {
            match zones::load_profile(&path) {
                Err(e) if zones::busy(&e) => {
                    if start.elapsed() >= LIMIT {
                        return Err(e);
                    }
                    std::thread::sleep(Duration::from_millis(40));
                }
                result => break result,
            }
        };
        Ok(Self {
            path,
            invalid_file: loaded.is_err(),
            ..Self::from_profile(loaded.unwrap_or_default(), minute)
        })
    }

    fn snapshot(&self) -> anyhow::Result<Publication> {
        anyhow::ensure!(!self.invalid_file, "Invalid motion settings file");
        anyhow::ensure!(self.drag.is_none(), "Finish drawing the zone first");
        let settings = self.profile()?;
        settings.validate()?;
        let mut paths = PUBLICATIONS.lock().unwrap();
        let entry = paths.entry(self.path.clone()).or_default();
        anyhow::ensure!(!entry.writing, "Another save is in progress.");
        if let Some((submitted, receipt)) = &entry.unconfirmed {
            let current = self.confirmation.as_ref().or(self.sync_retry.as_ref());
            anyhow::ensure!(
                current.is_some_and(|r| Arc::ptr_eq(r, receipt))
                    && (self.confirmation.is_none() || submitted == &settings),
                "Reopen Motion zones to check the last save."
            );
        }
        entry.writing = true;
        Ok(Publication {
            path: self.path.clone(),
            original: self.original.clone(),
            confirmation: self.confirmation.clone(),
            sync_retry: self
                .sync_retry
                .clone()
                .filter(|_| settings == self.original),
            settings,
        })
    }

    fn published(&mut self, outcome: SaveOutcome, receipt: Option<Arc<zones::UnconfirmedSave>>) {
        self.confirmation = None;
        self.outcome = Some(outcome);
        // A retry may stop at the directory lock before syncing anything.
        // A conflict with a receipt means the file was checked and changed.
        if outcome != SaveOutcome::Conflict || receipt.is_some() {
            self.sync_retry = receipt.filter(|_| outcome == SaveOutcome::VisibleNotSynced);
        }
        if outcome == SaveOutcome::VisibleNotSynced {
            // The rename already succeeded. A retry must compare against the
            // newly visible settings and still detect another writer.
            if let Ok(profile) = self.profile() {
                self.original = profile;
                self.weekly_saved();
            }
        }
    }

    fn needs_image(&self) -> bool {
        self.confirmation.is_none()
            && (self.sync_retry.is_none() || self.profile().ok().as_ref() != Some(&self.original))
    }
}

// Register before dispatch, not when the worker starts. Dropping an
// undispatched or failed publication must wake any waiting reader too.
#[derive(Default)]
struct PublicationState {
    writing: bool,
    unconfirmed: Option<(zones::Profile, Arc<zones::UnconfirmedSave>)>,
}

// At most one receipt per camera in this viewer. Only the save worker
// replaces it, before waking readers and before any GTK completion runs.
static PUBLICATIONS: LazyLock<Mutex<HashMap<PathBuf, PublicationState>>> =
    LazyLock::new(Mutex::default);
static PUBLISHED: Condvar = Condvar::new();

struct Publication {
    path: PathBuf,
    original: zones::Profile,
    settings: zones::Profile,
    confirmation: Option<Arc<zones::UnconfirmedSave>>,
    sync_retry: Option<Arc<zones::UnconfirmedSave>>,
}

type SaveResult = anyhow::Result<(SaveOutcome, Option<Arc<zones::UnconfirmedSave>>)>;

impl Drop for Publication {
    fn drop(&mut self) {
        let mut paths = PUBLICATIONS.lock().unwrap();
        if let Some(entry) = paths.get_mut(&self.path) {
            entry.writing = false;
            if entry.unconfirmed.is_none() {
                paths.remove(&self.path);
            }
        }
        PUBLISHED.notify_all();
    }
}

impl Publication {
    fn retain(&self, receipt: Option<Arc<zones::UnconfirmedSave>>) {
        let next = receipt.map(|receipt| (self.settings.clone(), receipt));
        // Never close a displaced receipt's descriptors under the lock.
        let previous = {
            let mut paths = PUBLICATIONS.lock().unwrap();
            let entry = paths.entry(self.path.clone()).or_default();
            std::mem::replace(&mut entry.unconfirmed, next)
        };
        drop(previous);
    }

    fn save_tracked(self) -> SaveResult {
        if let Some(previous) = self.confirmation.as_ref().or(self.sync_retry.as_ref()) {
            let outcome = match previous.recheck(&self.path, &self.settings) {
                Err(error) if self.confirmation.is_none() && zones::busy(&error) => {
                    // Contention says nothing about the published file.
                    return Ok((SaveOutcome::Conflict, None));
                }
                result => result?,
            };
            if outcome != SaveOutcome::VisibleNotSynced {
                self.retain(None);
            }
            return Ok((outcome, Some(previous.clone())));
        }
        self.complete(zones::save_tracked(
            &self.path,
            &self.original,
            &self.settings,
        ))
    }

    fn complete(
        &self,
        result: anyhow::Result<(SaveOutcome, Option<zones::UnconfirmedSave>)>,
    ) -> SaveResult {
        let (outcome, receipt) = match result {
            Err(error) => {
                let receipt = Arc::new(error.downcast::<zones::UnconfirmedSave>()?);
                self.retain(Some(receipt.clone()));
                return Err(anyhow::Error::new(receipt));
            }
            Ok(result) => result,
        };
        let receipt = receipt.map(Arc::new);
        if receipt.is_some() {
            self.retain(
                receipt
                    .clone()
                    .filter(|_| outcome == SaveOutcome::VisibleNotSynced),
            );
        }
        Ok((outcome, receipt))
    }

    #[cfg(test)]
    fn save(self) -> anyhow::Result<SaveOutcome> {
        self.save_tracked().map(|(outcome, _)| outcome)
    }
}

pub struct Editor {
    pub panel: gtk::Box,
    pub surface: gtk::EventBox,
    pub save: Button,
    pub cancel: Button,
    title: Label,
    watch: Button,
    ignore: Button,
    edit: Button,
    hint: Label,
    undo: Button,
    clear: Button,
    summary: Label,
    feedback: Label,
    description: Label,
    motion: Rc<Cell<bool>>,
    sensitivity: gtk::Scale,
    trigger: Label,
    period: period::Controls,
    weekly: weekly::Controls,
    filters: filters::Controls,
    controls: gtk::ScrolledWindow,
    test: Preview,
    draft: RefCell<Draft>,
    loading: RefCell<Option<glib::JoinHandle<()>>>,
    retry: Button,
    failed_load: RefCell<Option<(PathBuf, Option<Probe>)>>,
    queued_enter: Cell<bool>,
    saving: RefCell<Option<Rc<()>>>,
    cursor: Cell<Option<&'static str>>,
    aspect: Cell<Option<f64>>,
    sample: bool,
}

fn save_feedback(warning: &str, outcome: Option<SaveOutcome>, sync_pending: bool) -> String {
    let notice = match outcome {
        Some(SaveOutcome::VisibleNotSynced) =>
            "Changes are visible, but disk sync failed. A crash could lose them. Save again to retry.",
        Some(SaveOutcome::Conflict) if sync_pending =>
            "Disk sync is still unconfirmed. Retry Save after the other writer finishes, or reopen Motion zones to reload.",
        Some(SaveOutcome::Conflict) =>
            "Another save is in progress or the settings changed. Retry or reopen Motion zones to reload.",
        _ => return warning.to_owned(),
    };
    if warning.is_empty() {
        notice.to_owned()
    } else {
        format!("{notice}\n{warning}")
    }
}

fn copy(text: &str, style: &str) -> Label {
    let w = label(text, style);
    w.set_xalign(0.);
    w.set_line_wrap(true);
    w.set_max_width_chars(30);
    w
}

impl Editor {
    pub fn new(sample: bool, motion: bool) -> Rc<Self> {
        Self::build(sample, motion, None)
    }

    pub fn for_clip(practice: bool, motion: bool, next: &Button) -> Rc<Self> {
        Self::build(practice, motion, Some(next))
    }

    fn build(sample: bool, motion: bool, next: Option<&Button>) -> Rc<Self> {
        let surface = gtk::EventBox::new();
        surface.set_visible_window(false);
        surface.set_above_child(true);
        surface.set_hexpand(true);
        surface.set_vexpand(true);
        surface.set_no_show_all(true);
        surface.set_can_focus(true);
        if let Some(accessible) = surface.accessible() {
            accessible.set_description(EDIT_TIP);
        }
        surface.add_events(
            gdk::EventMask::BUTTON_PRESS_MASK
                | gdk::EventMask::BUTTON_RELEASE_MASK
                | gdk::EventMask::POINTER_MOTION_MASK
                | gdk::EventMask::SCROLL_MASK,
        );
        let panel = col(10);
        class(&panel, "zone-panel");
        let header = row(10);
        let title = copy("", "zone-camera");
        title.set_ellipsize(gtk::pango::EllipsizeMode::End);
        title.set_single_line_mode(true);
        let close = button("close", "", "Cancel and go back  (Esc)");
        header.add(&label("Motion zones", "heading"));
        spacer(&header);
        if next.is_none() {
            header.add(&close);
        }
        panel.add(&header);
        panel.add(&title);
        panel.add(&gtk::Separator::new(gtk::Orientation::Horizontal));
        // Keep actions and warnings reachable even at a short window height
        // or with large desktop fonts. Only the tools can scroll.
        let controls = gtk::ScrolledWindow::new(None::<&gtk::Adjustment>, None::<&gtk::Adjustment>);
        // Wrap changing hints and coverage in the available width. Propagating
        // their natural width can resize the picture and cancel an active drag.
        controls.set_policy(gtk::PolicyType::Never, gtk::PolicyType::Automatic);
        let body = col(10);
        controls.add(&body);
        panel.pack_start(&controls, true, true, 0);
        let weekly = weekly::Controls::new(&body);
        let period = period::Controls::new(&body);
        let hint = copy("", "zone-copy");
        body.add(&hint);
        let tools = row(6);
        tools.set_homogeneous(true);
        let watch = Button::with_label("Watch");
        watch.set_tooltip_text(Some(
            "Drag anywhere to add an area to watch, even over another zone.",
        ));
        let ignore = Button::with_label("Ignore");
        ignore.set_tooltip_text(Some(
            "Drag anywhere to exclude movement, even inside a watched area.",
        ));
        let edit = Button::with_label("Edit");
        edit.set_tooltip_text(Some(EDIT_TIP));
        for b in [&watch, &ignore, &edit] {
            class(b, "outline");
            tools.add(b);
        }
        class(&ignore, "ignore");
        body.add(&tools);
        let summary = copy("", "footstrong");
        body.add(&summary);
        let actions = row(8);
        let undo = button(
            "undo",
            "Undo",
            "Undo last zone, sensitivity or filter change  (Ctrl+Z)",
        );
        let clear = button("clear", "Clear all", "Restore full-frame detection");
        actions.add(&undo);
        spacer(&actions);
        actions.add(&clear);
        body.add(&actions);
        body.add(&gtk::Separator::new(gtk::Orientation::Horizontal));
        let line = row(8);
        line.add(&label("Default sensitivity", "evtitle"));
        spacer(&line);
        let sensitivity = gtk::Scale::with_range(gtk::Orientation::Horizontal, 1., 100., 1.);
        // Loading the minimum leaves the slider unchanged, so no value-changed signal fires.
        let value = label(&sensitivity.value().to_string(), "zone-camera");
        line.add(&value);
        body.add(&line);
        sensitivity.set_draw_value(false);
        sensitivity.set_can_focus(true);
        sensitivity.set_round_digits(0);
        body.add(&sensitivity);
        let trigger = copy("", "zone-copy");
        trigger.set_tooltip_text(Some("Number of watched pixels that must change in each of two consecutive comparisons of the 160 × 90 detection image."));
        body.add(&trigger);
        let explanation = copy("Higher values detect smaller changes.", "zone-copy");
        body.add(&explanation);
        sensitivity.set_tooltip_text(Some(
            "Higher values detect smaller changes. Use ← and → to adjust.",
        ));
        let filters = filters::Controls::new(&body);
        let test = Preview::new(next, sample);
        body.add(&test.panel);
        body.pack_start(&col(0), true, true, 0);
        let feedback = copy("", "zone-warning");

        let description = copy(
            if sample && next.is_some() {
                "Practice only. Changes are discarded when you close."
            } else if sample {
                "Sample preview starts with default zones. Live settings stay unchanged."
            } else if motion {
                "Saves take effect in a few seconds. Clips keep the full picture."
            } else {
                "Saved zones apply when motion recording is enabled."
            },
            "zone-copy",
        );
        body.add(&description);
        let live_description = description.clone();
        let live_motion = Rc::new(Cell::new(motion));
        let current_motion = live_motion.clone();
        panel.connect_size_allocate(move |panel, rect| {
            let small = rect.height() < 600;
            panel.set_spacing(if small { 6 } else { 10 });
            body.set_spacing(if small { 6 } else { 10 });
            explanation.set_visible(!small);
            description.set_visible(!small || sample || !current_motion.get());
            if small {
                class(panel, "compact")
            } else {
                panel.style_context().remove_class("compact")
            }
        });
        panel.add(&feedback);
        let buttons = row(6);
        let cancel = button(
            "back",
            if sample { "Back" } else { "Cancel" },
            "Close without saving  (Esc)",
        );
        let save = button("check", "Save zones", "Apply to this camera  (Ctrl+S)");
        for control in [
            &close, &watch, &ignore, &edit, &undo, &clear, &cancel, &save,
        ] {
            control.set_can_focus(true);
        }
        class(&save, "primary");
        buttons.add(&cancel);
        spacer(&buttons);
        let retry = Button::with_label("Retry load");
        retry.set_no_show_all(true);
        buttons.add(&retry);
        if !sample {
            buttons.add(&save);
        }
        panel.add(&buttons);
        panel.show_all();
        panel.hide();
        panel.set_no_show_all(true);
        let e = Rc::new(Self {
            panel,
            surface,
            save,
            cancel,
            title,
            watch,
            ignore,
            edit,
            hint,
            undo,
            clear,
            summary,
            feedback,
            description: live_description,
            motion: live_motion,
            sensitivity,
            trigger,
            period,
            weekly,
            filters,
            controls,
            test,
            draft: RefCell::new(Draft::default()),
            loading: RefCell::default(),
            retry,
            failed_load: RefCell::default(),
            queued_enter: Cell::new(false),
            saving: RefCell::default(),
            cursor: Cell::new(None),
            aspect: Cell::new(None),
            sample,
        });
        e.connect_period();
        e.connect_weekly();
        e.connect_filters();
        let cancel = e.cancel.clone();
        close.connect_clicked(move |_| cancel.emit_clicked());
        let weak = Rc::downgrade(&e);
        e.retry.connect_clicked(move |_| {
            let Some(editor) = weak.upgrade() else { return };
            if let Some((path, probe)) = editor.failed_load.take() {
                editor.open(&editor.title.text(), path, probe, editor.aspect.get());
            }
        });
        for (button, tool) in [
            (&e.watch, Tool::Watch),
            (&e.ignore, Tool::Ignore),
            (&e.edit, Tool::Edit),
        ] {
            let weak = Rc::downgrade(&e);
            button.connect_clicked(move |_| {
                if let Some(editor) = weak.upgrade() {
                    editor.draft.borrow_mut().choose(tool);
                    editor.refresh();
                    editor.surface.grab_focus();
                }
            });
        }
        e.connect_history(value);
        let weak = Rc::downgrade(&e);
        e.clear.connect_clicked(move |_| {
            if let Some(editor) = weak.upgrade() {
                {
                    let mut draft = editor.draft.borrow_mut();
                    draft.remember();
                    draft.selected = None;
                    draft.drag = None;
                    draft.settings.zones.clear();
                }
                editor.refresh();
            }
        });
        e.connect_keys();
        for (button, layer) in e
            .test
            .modes
            .iter()
            .zip([Layer::Off, Layer::Live, Layer::Trail])
        {
            let weak = Rc::downgrade(&e);
            button.connect_clicked(move |_| {
                if let Some(editor) = weak.upgrade() {
                    editor.test.choose(layer);
                    editor.update_test();
                    editor.surface.queue_draw();
                }
            });
        }
        let weak = Rc::downgrade(&e);
        e.test.hold.connect_clicked(move |_| {
            if let Some(editor) = weak.upgrade() {
                editor.test.toggle_hold();
                editor.update_test();
            }
        });
        let weak = Rc::downgrade(&e);
        e.surface.connect_size_allocate(move |_, _| {
            if let Some(editor) = weak.upgrade() {
                if editor.draft.borrow_mut().cancel_resized(editor.frame()) {
                    editor.refresh();
                }
            }
        });
        let weak = Rc::downgrade(&e);
        e.surface.connect_draw(move |_, cr| {
            if let Some(editor) = weak.upgrade() {
                if let Some(frame) = editor.frame() {
                    editor.draw(cr, frame);
                }
            }
            glib::Propagation::Proceed
        });
        let weak = Rc::downgrade(&e);
        e.surface.connect_button_press_event(move |_, event| {
            if let Some(editor) = weak.upgrade() {
                if event.event_type() == gdk::EventType::ButtonPress {
                    editor.press(event.position(), event.button());
                }
            }
            glib::Propagation::Stop
        });
        let weak = Rc::downgrade(&e);
        e.surface.connect_motion_notify_event(move |_, event| {
            if let Some(editor) = weak.upgrade() {
                if editor.draft.borrow().drag.is_some() {
                    editor.drag(event.position(), false);
                }
                let name = editor.frame().and_then(|frame| {
                    let point = frame.point(event.position(), false)?;
                    editor.draft.borrow().cursor(frame, point)
                });
                if editor.cursor.replace(name) != name {
                    if let Some(window) = event.window() {
                        let cursor =
                            name.and_then(|n| gdk::Cursor::from_name(&window.display(), n));
                        window.set_cursor(cursor.as_ref());
                    }
                }
            }
            glib::Propagation::Stop
        });
        let weak = Rc::downgrade(&e);
        e.surface.connect_button_release_event(move |_, event| {
            if let Some(editor) = weak.upgrade() {
                if event.button() == 1 {
                    editor.drag(event.position(), true);
                }
            }
            glib::Propagation::Stop
        });
        let weak = Rc::downgrade(&e);
        e.surface.connect_grab_broken_event(move |_, event| {
            // A menu or window switch can take the pointer grab. In that case
            // GTK may never deliver the matching release to this surface.
            if let Some(editor) = weak.upgrade() {
                if !event.is_keyboard() && editor.draft.borrow_mut().drag.take().is_some() {
                    editor.refresh();
                }
            }
            glib::Propagation::Proceed
        });
        e
    }

    pub fn live_mode(&self, motion: bool) {
        if !self.sample {
            self.motion.set(motion);
            self.description
                .set_visible(self.panel.allocated_height() >= 600 || !motion);
            self.description.set_text(if motion {
                "Saves take effect in a few seconds. Clips keep the full picture."
            } else {
                "Continuous recording. Saved zones apply in motion mode."
            });
        }
    }

    pub fn open(
        self: &Rc<Self>,
        name: &str,
        path: PathBuf,
        probe: Option<Probe>,
        aspect: Option<f64>,
    ) {
        self.title.set_text(name);
        self.aspect.set(aspect);
        self.controls.hide();
        self.retry.hide();
        self.failed_load.take();
        if self.sample {
            // Even a load can repair an interrupted live exchange. Practice
            // uses no sidecar or pending save, just like imported replay.
            self.test.stop();
            self.begin(name, Draft::default(), aspect);
            return;
        }
        self.cancel.set_label("Cancel");
        self.cancel
            .set_tooltip_text(Some("Close without saving  (Esc)"));
        self.feedback.set_text("Loading motion settings…");
        self.feedback.show();
        self.save.set_sensitive(false);
        self.panel.show();
        self.surface.show();
        self.surface.grab_focus();

        let name = name.to_owned();
        let weak = Rc::downgrade(self);
        let retry_path = path.clone();
        let task = desktop_io::read(
            move || Draft::load(path),
            move |result| {
                let Some(editor) = weak.upgrade() else { return };
                editor.loading.take();
                let mut draft = match result {
                    Ok(draft) => draft,
                    Err(error) => {
                        editor.failed_load.replace(Some((retry_path, probe)));
                        editor.queued_enter.set(false);
                        editor.feedback.set_text(&error.to_string());
                        editor.retry.show();
                        editor.retry.grab_focus();
                        return;
                    }
                };
                if editor.queued_enter.take()
                    && draft.confirmation.is_none()
                    && editor.aspect.get().is_some()
                {
                    draft.add_centered();
                }
                editor.test.start(probe, draft.baseline());
                // A reconnect or resize may have changed the aspect while loading.
                editor.begin(&name, draft, editor.aspect.get());
            },
        );
        self.loading.replace(Some(task));
    }

    pub fn recorded<'a>(
        &self,
        name: &str,
        draft: Draft,
        samples: impl Iterator<
            Item = (
                std::time::Duration,
                Option<&'a kestrel_wall::changes::Sample>,
            ),
        >,
    ) {
        self.test.recorded(samples, draft.baseline());
        self.begin(name, draft, None);
    }

    pub fn replay_frame(
        &self,
        index: usize,
        aspect: f64,
        sample: Option<kestrel_wall::changes::Sample>,
    ) {
        self.test.show_sample(index, sample);
        self.set_aspect(Some(aspect));
        self.update_test();
        self.surface.queue_draw();
    }

    pub fn next_hit(&self, index: usize) -> Option<usize> {
        self.test.next_hit(&self.draft.borrow().preview(), index)
    }

    pub fn paint_still(&self, cr: &cairo::Context, image: &gtk::gdk_pixbuf::Pixbuf) {
        let Some(frame) = self.frame() else { return };
        let _ = cr.save();
        cr.translate(frame.left, frame.top);
        cr.scale(
            frame.w / f64::from(image.width()),
            frame.h / f64::from(image.height()),
        );
        cr.set_source_pixbuf(image, 0., 0.);
        let _ = cr.paint();
        let _ = cr.restore();
    }

    fn begin(&self, name: &str, draft: Draft, aspect: Option<f64>) {
        self.weekly.restore(&draft);
        self.period.restore(&draft);
        let checking = draft.confirmation.is_some();
        let sensitivity = draft.settings.sensitivity;
        *self.draft.borrow_mut() = draft;
        self.title.set_text(name);
        if !self.sample {
            self.cancel.set_label("Cancel");
            self.cancel
                .set_tooltip_text(Some("Close without saving  (Esc)"));
        }
        self.sensitivity.set_value(sensitivity as f64);
        self.aspect.set(aspect);
        self.controls.show();
        self.controls.vadjustment().set_value(0.);
        self.panel.show();
        self.surface.show();
        self.cursor.set(None);
        self.refresh();
        if checking {
            self.checking_save(true);
            self.cancel.set_label("Close");
            self.cancel
                .set_tooltip_text(Some("Close this editor  (Esc)"));
            self.save.grab_focus();
        } else {
            self.surface.grab_focus();
        }
    }

    pub fn close(&self) {
        // Even a read that has already produced a reply cannot replace a
        // later camera's draft after the GTK task is aborted.
        if let Some(task) = self.loading.take() {
            task.abort();
        }
        self.queued_enter.set(false);
        self.failed_load.take();
        self.retry.hide();
        self.saving.take();
        self.checking_save(false);
        self.test.stop();
        self.panel.hide();
        self.surface.hide();
        self.aspect.set(None);
        *self.draft.borrow_mut() = Draft::default();
    }

    pub fn escape(&self) -> bool {
        if self.busy() {
            return false;
        }
        if self.cancel_slider() {
            return true;
        }
        let handled = self.draft.borrow_mut().cancel_interaction();
        if handled {
            self.refresh();
        }
        handled
    }

    fn busy(&self) -> bool {
        self.loading.borrow().is_some()
            || self.saving.borrow().is_some()
            || self.failed_load.borrow().is_some()
    }

    fn checking_save(&self, checking: bool) {
        // Keep the submitted draft frozen until the read-only check resolves.
        self.controls.set_sensitive(!checking);
        self.surface.set_sensitive(!checking);
        self.save
            .set_label(if checking { "Check save" } else { "Save zones" });
        self.save.set_tooltip_text(Some(if checking {
            "Check the last save without writing  (Ctrl+S)"
        } else {
            "Apply to this camera  (Ctrl+S)"
        }));
    }

    pub fn commit(self: &Rc<Self>, saved: impl FnOnce() + 'static) {
        self.commit_with(saved, Publication::save_tracked);
    }

    fn commit_with(
        self: &Rc<Self>,
        saved: impl FnOnce() + 'static,
        publish: impl FnOnce(Publication) -> SaveResult + Send + 'static,
    ) {
        if self.sample || self.busy() {
            return;
        }
        self.filters.commit_entry();
        if !self.save.is_sensitive()
            || (self.aspect.get().is_none() && self.draft.borrow().needs_image())
        {
            return;
        }
        if desktop_io::saving() {
            self.feedback
                .set_text("Another save is in progress. Try again shortly.");
            self.feedback.show();
            return;
        }
        let snapshot = match self.draft.borrow().snapshot() {
            Ok(snapshot) => snapshot,
            Err(error) => {
                self.feedback.set_text(&error.to_string());
                self.feedback.show();
                return;
            }
        };
        // Freeze only the draft, not the wall or the replay clock. A save
        // result belongs to this invocation, even if the editor is reused.
        let token = Rc::new(());
        let current = Rc::downgrade(&token);
        self.saving.replace(Some(token));
        self.controls.set_sensitive(false);
        self.surface.set_sensitive(false);
        self.save.set_sensitive(false);
        self.cancel.set_label("Close");
        self.cancel
            .set_tooltip_text(Some("Close and finish saving in the background  (Esc)"));
        self.feedback.set_text(
            if snapshot.confirmation.is_some() || snapshot.sync_retry.is_some() {
                "Checking the last save…"
            } else {
                "Saving… Closing won’t cancel this save."
            },
        );
        self.feedback.show();
        let weak = Rc::downgrade(self);
        desktop_io::save_for(
            desktop_io::Setting::Zones(snapshot.path.clone()),
            move || publish(snapshot),
            move |result| {
                let Some(editor) = weak.upgrade().filter(|_| current.upgrade().is_some()) else {
                    return if matches!(result, Ok((SaveOutcome::Saved, _))) {
                        Outcome::Saved
                    } else {
                        Outcome::WarningUnseen
                    };
                };
                editor.saving.take();
                editor.checking_save(false);
                editor.cancel.set_label("Cancel");
                editor
                    .cancel
                    .set_tooltip_text(Some("Close without saving  (Esc)"));
                match result {
                    Ok((SaveOutcome::Saved, _)) => {
                        saved();
                        return Outcome::Saved;
                    }
                    Ok((outcome, receipt)) => {
                        let verified_conflict =
                            outcome == SaveOutcome::Conflict && receipt.is_some();
                        editor.draft.borrow_mut().published(outcome, receipt);
                        if outcome == SaveOutcome::VisibleNotSynced {
                            editor.test.published(editor.draft.borrow().baseline());
                        }
                        if editor.draft.borrow().sync_retry.is_some() {
                            editor.cancel.set_label("Close");
                            editor
                                .cancel
                                .set_tooltip_text(Some("Close this editor  (Esc)"));
                        }
                        editor.refresh();
                        if verified_conflict {
                            return Outcome::ConflictShown;
                        }
                        if outcome == SaveOutcome::VisibleNotSynced {
                            return Outcome::CheckRequired;
                        }
                    }
                    Err(error) => {
                        let oversized = error.is::<zones::ProfileTooLarge>();
                        if let Ok(receipt) = error.downcast::<Arc<zones::UnconfirmedSave>>() {
                            editor.draft.borrow_mut().confirmation = Some(receipt);
                        }
                        if editor.draft.borrow().confirmation.is_some() {
                            editor.checking_save(true);
                            editor.cancel.set_label("Close");
                            editor
                                .cancel
                                .set_tooltip_text(Some("Close this editor  (Esc)"));
                            editor.refresh();
                            editor.save.grab_focus();
                            return Outcome::CheckRequired;
                        }
                        editor.refresh();
                        let d = editor.draft.borrow();
                        let message = if oversized {
                            "Motion profile too large. Reduce the number of zones or rules before saving."
                        } else {
                            "Could not save zones. Check the settings directory."
                        };
                        editor.feedback.set_text(&save_feedback(
                            message,
                            d.outcome,
                            d.sync_retry.is_some(),
                        ));
                        editor.feedback.show();
                    }
                }
                editor.surface.grab_focus();
                Outcome::WarningShown
            },
        );
    }

    pub fn set_aspect(&self, aspect: Option<f64>) {
        if self.aspect.replace(aspect) != aspect {
            if self.draft.borrow_mut().drag.take().is_some() {
                self.refresh();
            } else if !self.busy() {
                // A picture change does not change the selected rule or Watch.
                // Reloading its spin buttons would discard uncommitted text.
                self.refresh_picture(&self.draft.borrow());
            }
        }
        if self.test.poll() {
            self.update_test();
        }
    }

    fn update_test(&self) {
        self.test
            .score(&self.draft.borrow().preview(), self.aspect.get().is_some());
        if self.test.marking() {
            self.surface.queue_draw();
        }
    }

    fn frame(&self) -> Option<Frame> {
        Frame::fit(
            (
                self.surface.allocated_width(),
                self.surface.allocated_height(),
            ),
            self.aspect.get()?,
        )
    }

    fn connect_keys(self: &Rc<Self>) {
        // GTK can activate a held tool button before key-up. Track Enter
        // through the focus transfer so auto-repeat can't draw a new zone.
        let held = Rc::new(Cell::new(false));
        let picture = self.surface.upcast_ref::<gtk::Widget>();
        for widget in [
            picture,
            self.watch.upcast_ref(),
            self.ignore.upcast_ref(),
            self.edit.upcast_ref(),
            self.weekly.add.upcast_ref(),
            self.weekly.remove.upcast_ref(),
        ]
        .into_iter()
        .chain(self.period.focus_controls())
        {
            let weak = Rc::downgrade(self);
            let on_picture = widget == picture;
            let down = held.clone();
            widget.connect_key_press_event(move |_, event| {
                let repeat =
                    matches!(event.keyval(), key::Return | key::KP_Enter) && down.replace(true);
                (on_picture && (repeat || weak.upgrade().is_some_and(|editor| editor.key(event))))
                    .into()
            });
            let down = held.clone();
            widget.connect_key_release_event(move |_, event| {
                if matches!(event.keyval(), key::Return | key::KP_Enter) {
                    down.set(false);
                }
                glib::Propagation::Proceed
            });
        }
        self.surface.connect_focus_out_event(move |_, _| {
            held.set(false);
            glib::Propagation::Proceed
        });
    }

    fn key(&self, event: &gdk::EventKey) -> bool {
        if event
            .state()
            .intersects(gdk::ModifierType::CONTROL_MASK | gdk::ModifierType::MOD1_MASK)
        {
            return false;
        }
        let k = event.keyval();
        if self.loading.borrow().is_some() {
            // Z then Enter can arrive before either the read or the first
            // size allocation. Queue one action for this camera only.
            if matches!(k, key::Return | key::KP_Enter)
                && !event
                    .state()
                    .intersects(gtk::accelerator_get_default_mod_mask())
                && self.aspect.get().is_some()
            {
                self.queued_enter.set(true);
                return true;
            }
            return false;
        }
        if self.busy() {
            return false;
        }
        let mut d = self.draft.borrow_mut();
        match k {
            key::Return | key::KP_Enter => {
                if event
                    .state()
                    .intersects(gtk::accelerator_get_default_mod_mask())
                {
                    return false;
                }
                if self.aspect.get().is_none() || !d.add_centered() {
                    return true;
                }
            }
            key::Page_Up | key::Page_Down => d.cycle(k == key::Page_Down),
            _ if d.selected.is_none() => return false,
            key::Delete | key::KP_Delete => {
                if let Some(i) = d.selected {
                    d.remove(i);
                }
            }
            _ => {
                let (dx, dy) = match k {
                    key::Left => (-1, 0),
                    key::Right => (1, 0),
                    key::Up => (0, -1),
                    key::Down => (0, 1),
                    _ => return false,
                };
                d.nudge(
                    dx,
                    dy,
                    event.state().contains(gdk::ModifierType::SHIFT_MASK),
                );
            }
        }
        drop(d);
        self.refresh();
        true
    }

    fn refresh(&self) {
        if self.busy() {
            return;
        }
        let d = self.draft.borrow();
        let zones = &d.settings.zones;
        let tool = d.tool();
        active(&self.watch, tool == Tool::Watch);
        active(&self.ignore, tool == Tool::Ignore);
        active(&self.edit, tool == Tool::Edit);
        self.edit.set_sensitive(!zones.is_empty());
        self.hint.set_text(if d.drag.is_some() {
            "Release to finish. Press Esc to cancel this change."
        } else if tool == Tool::Edit {
            "Drag or use arrows to move. Pull a corner or use Shift + arrows to resize."
        } else {
            "Drag to draw or press Enter on the picture. Click to edit. Right-click to remove."
        });
        if let Some(accessible) = self.surface.accessible() {
            let name = if let Some(i) = d.selected {
                let kind = if zones[i].exclude { "Ignore" } else { "Watch" };
                format!("{kind} zone {} of {}", i + 1, zones.len())
            } else {
                format!("Motion zones, {} drawn", zones.len())
            };
            accessible.set_name(&name);
        }
        self.period.update(&d);
        self.weekly.update(&d);
        self.filters.update(&d);
        self.update_undo();
        self.clear
            .set_sensitive(d.drag.is_none() && !zones.is_empty());
        if d.confirmation.is_some() {
            self.feedback.set_text(
                "The changes may already be active. Choose Check save to verify them without writing again."
            );
            self.feedback.show();
            self.save.set_sensitive(!self.sample);
            self.update_test();
            self.surface.queue_draw();
            return;
        }
        self.refresh_picture(&d);
    }

    fn refresh_picture(&self, d: &Draft) {
        if d.confirmation.is_some() {
            // Keep Check save visible while updating only the image.
            self.surface.queue_draw();
            return;
        }
        let coverage = self.update_summary(&d.settings);
        let warning = if d.invalid_file {
            "The saved file is unreadable. It will be preserved."
        } else if self.aspect.get().is_none() && d.needs_image() {
            "Waiting for the camera image…"
        } else if let Some(problem) = d.schedule_warning() {
            problem
        } else if coverage == 0. {
            "Leave some of the picture active."
        } else if d.settings.filters.minimum_area > 0 && d.settings.validate().is_err() {
            "Reduce the size filter or watch a larger connected area."
        } else {
            ""
        };
        self.feedback
            .set_text(&save_feedback(warning, d.outcome, d.sync_retry.is_some()));
        self.feedback.set_visible(!self.feedback.text().is_empty());
        self.save
            .set_sensitive(!self.sample && d.drag.is_none() && warning.is_empty());
        self.update_test();
        self.surface.queue_draw();
    }

    fn update_summary(&self, settings: &Settings) -> f64 {
        let zones = &settings.zones;
        let included = zones.iter().filter(|z| !z.exclude).count();
        let mask = self.test.mask(settings);
        let watched = mask.watched_pixels();
        let selected = self
            .draft
            .borrow()
            .selected
            .filter(|&i| zones.get(i).is_some_and(|z| z.sensitivity.is_some()));
        let threshold = match mask.group_threshold(selected) {
            Some(pixels) => {
                let unit = if pixels == 1 { "pixel" } else { "pixels" };
                if selected.is_some() {
                    format!("This Watch · {pixels} {unit} · 2 checks")
                } else {
                    format!("{pixels} changed {unit} · 2 checks")
                }
            }
            None if selected.is_some() || watched == 0 => "No active pixels here.".to_owned(),
            None => "Select a Watch to see its threshold.".to_owned(),
        };
        if self.trigger.text().as_str() != threshold {
            self.trigger.set_text(&threshold);
        }
        let coverage = watched as f64 / (zones::WIDTH * zones::HEIGHT) as f64 * 100.;
        let desc = if zones.is_empty() {
            "Watching the full frame".to_string()
        } else {
            format!(
                "{included} watch · {} ignore · {coverage:.1}% active",
                zones.len() - included
            )
        };
        if self.summary.text().as_str() != desc {
            self.summary.set_text(&desc);
        }
        coverage
    }

    fn press(&self, pos: Point, button: u32) {
        if self.busy() {
            return;
        }
        let Some(f) = self.frame() else { return };
        let Some(point) = f.point(pos, false) else {
            return;
        };
        self.surface.grab_focus();
        self.draft.borrow_mut().press(f, point, button);
        self.refresh();
    }

    fn drag(&self, pos: Point, finish: bool) {
        if self.busy() {
            return;
        }
        let Some(f) = self.frame() else { return };
        let Some(point) = f.point(pos, true) else {
            return;
        };
        self.draft.borrow_mut().drag_to(f, point, finish);
        if finish {
            self.refresh();
        } else {
            let d = self.draft.borrow();
            let draft = d.preview();
            self.update_summary(&draft);
            self.test.score(&draft, true);
            self.surface.queue_draw();
        }
    }

    fn draw(&self, cr: &cairo::Context, f: Frame) {
        let d = self.draft.borrow();
        let _ = cr.save();
        cr.translate(f.left, f.top);
        cr.rectangle(0., 0., f.w, f.h);
        cr.clip();
        let draft = d.preview();
        self.test.draw(cr, f, &draft);
        for z in &draft.zones {
            let (r, g, b) = labels::color(z);
            let (x, y, w, h) = (f.w * z.x, f.h * z.y, f.w * z.w, f.h * z.h);
            cr.rectangle(x, y, w, h);
            cr.set_source_rgba(r, g, b, 0.18);
            let _ = cr.fill_preserve();
            cr.set_source_rgba(0., 0., 0., 0.55);
            cr.set_line_width(4.);
            let _ = cr.stroke_preserve();
            if z.exclude {
                cr.set_dash(&[7., 4.], 0.);
            }
            cr.set_source_rgb(r, g, b);
            cr.set_line_width(2.);
            let _ = cr.stroke();
            cr.set_dash(&[], 0.);
        }
        labels::draw(cr, f, &draft.zones, d.selected);
        if let Some(i) = d.selected {
            let zone = &draft.zones[i];
            for corner in Corner::ALL {
                let (x, y, half) = corner.handle(zone, f);
                cr.rectangle(x - half, y - half, half * 2., half * 2.);
                cr.set_source_rgb(0.98, 1., 1.);
                let _ = cr.fill_preserve();
                cr.set_source_rgba(0.03, 0.06, 0.08, 0.96);
                cr.set_line_width(1.5);
                let _ = cr.stroke();
            }
        }
        let _ = cr.restore();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[ignore = "requires a disposable GTK display"]
    fn mixed_wall_compact_editor_uses_selected_recording_mode() {
        gtk::init().unwrap();
        let editor = Editor::new(false, false);
        editor.panel.show();
        let allocate = |height| {
            editor
                .panel
                .size_allocate(&gtk::Allocation::new(0, 0, 370, height))
        };
        allocate(550);
        assert!(editor.description.is_visible());
        editor.live_mode(true);
        assert!(!editor.description.is_visible());
        allocate(650);
        assert!(editor.description.is_visible());
        allocate(550);
        assert!(!editor.description.is_visible());
        editor.live_mode(false);
        assert!(editor.description.is_visible());
    }

    #[test]
    #[ignore = "requires a private GTK display"]
    fn picture_changes_preserve_the_unconfirmed_save_notice() -> anyhow::Result<()> {
        use std::os::unix::fs::MetadataExt;
        gtk::init()?;
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("gate.toml");
        let mut draft = Draft::load(path.clone())?;
        draft.settings.sensitivity = 77;
        let (saved, receipt) = draft.snapshot()?.save_tracked()?;
        assert_eq!(saved, SaveOutcome::Saved);
        let published = path.metadata()?.ino();
        // Keep the same receipt the editor gets on a failed final read.
        // The picture may disappear or reconnect before Check save.
        draft.confirmation = receipt;
        let editor = Editor::new(false, true);
        editor.begin("Gate", draft, Some(16. / 9.));
        editor.checking_save(true);
        let notice = editor.feedback.text();
        assert!(notice.contains("Check save"));
        for aspect in [None, Some(4. / 3.), Some(16. / 9.), None] {
            editor.set_aspect(aspect);
            assert!(editor.feedback.is_visible());
            assert_eq!(editor.feedback.text(), notice);
            assert_eq!(editor.save.label().as_deref(), Some("Check save"));
            assert!(editor.save.is_sensitive() && !editor.controls.is_sensitive());
        }
        assert_eq!(
            editor.draft.borrow().snapshot()?.save()?,
            SaveOutcome::Saved
        );
        assert_eq!(path.metadata()?.ino(), published);
        editor.close();
        Ok(())
    }

    #[test]
    #[ignore = "requires a private GTK display"]
    fn sample_editor_never_reads_or_recovers_live_settings() -> anyhow::Result<()> {
        use sha2::{Digest, Sha256};
        use std::{fs, os::unix::fs::MetadataExt};
        gtk::init()?;
        let root = tempfile::tempdir()?;
        let path = root.path().join("live.toml");
        let mut live = Draft::load(path.clone())?;
        live.settings.sensitivity = 83;
        assert_eq!(live.snapshot()?.save()?, SaveOutcome::Saved);
        let editor = Editor::new(true, true);
        let practice = || {
            editor.open("Practice", path.clone(), None, Some(16. / 9.));
            assert!(!editor.busy());
            let draft = editor.draft.borrow();
            assert_eq!(draft.settings, Settings::default());
            assert!(draft.path.as_os_str().is_empty() && !draft.invalid_file);
            assert!(!editor.save.is_sensitive());
            drop(draft);
            editor.close();
        };
        practice();
        // Reproduce the on-disk state of an interrupted exchange, including
        // both inode and content proofs. A normal load must recover it.
        let key = Sha256::digest(path.file_name().unwrap().as_encoded_bytes());
        let previous = root.path().join(format!(".kestrel-{key:x}-test.previous"));
        fs::rename(&path, &previous)?;
        assert_eq!(
            Draft::load(path.clone())?.snapshot()?.save()?,
            SaveOutcome::Saved
        );
        let proof = Sha256::new()
            .chain_update(previous.file_name().unwrap().as_encoded_bytes())
            .chain_update(previous.metadata()?.ino().to_be_bytes())
            .chain_update(Sha256::digest(fs::read(&previous)?))
            .chain_update(path.metadata()?.ino().to_be_bytes())
            .chain_update(fs::read(&path)?)
            .finalize();
        let pending = previous.with_extension(format!("{proof:x}.pending"));
        fs::hard_link(&path, &pending)?;
        practice();
        assert!(previous.exists() && pending.exists());
        assert_eq!(path.metadata()?.nlink(), 2);
        assert_eq!(Draft::load(path)?.settings.sensitivity, 83);
        assert!(!previous.exists() && !pending.exists());
        Ok(())
    }

    fn scheduled() -> zones::Profile {
        zones::Profile {
            windows: Vec::new(),
            day: Settings::default(),
            night: Some(zones::Night {
                start: 20 * 60 + 30,
                end: 5 * 60 + 15,
                settings: Settings {
                    filters: Default::default(),
                    sensitivity: 27,
                    zones: vec![rect((0., 0.), (0.5, 1.), false)],
                },
            }),
        }
    }

    #[test]
    fn checking_a_night_save_rejects_an_unsubmitted_day_change() -> anyhow::Result<()> {
        let root = tempfile::tempdir()?;
        let path = root.path().join("pair.toml");
        assert_eq!(
            zones::save_profile_checked(&path, &zones::Profile::default(), &scheduled())?,
            SaveOutcome::Saved
        );
        let mut night = Draft::load_at(path.clone(), Some(0))?;
        night.settings.sensitivity = 41;
        let request = night.snapshot()?;
        let (_, receipt) = zones::save_tracked(&path, &request.original, &request.settings)?;
        let (visible, pending) = request.complete(Ok((SaveOutcome::VisibleNotSynced, receipt)))?;
        assert_eq!(visible, SaveOutcome::VisibleNotSynced);
        assert!(pending.is_some());
        drop(request);
        let check = Draft::load_at(path.clone(), Some(0))?;
        let mut altered = check.profile()?;
        altered.day.sensitivity = 68;
        let stale = Draft {
            path: path.clone(),
            confirmation: check.confirmation.clone(),
            ..Draft::from_profile(altered, Some(0))
        };
        assert_eq!(stale.settings, check.settings);
        assert!(stale.snapshot().is_err());
        let day = Draft::load_at(path, Some(12 * 60))?;
        assert_eq!(day.profile()?, night.profile()?);
        assert_eq!(day.snapshot()?.save()?, SaveOutcome::Saved);
        Ok(())
    }

    #[test]
    #[ignore = "requires a private GTK display"]
    fn replay_checks_a_dismissed_wall_save_without_rewriting_or_requiring_an_image(
    ) -> anyhow::Result<()> {
        use std::{fs, os::unix::fs::MetadataExt};
        gtk::init()?;
        let root = tempfile::tempdir()?;
        let wait = || {
            let context = glib::MainContext::default();
            while desktop_io::saving() {
                context.iteration(true);
            }
        };
        for (early, paired) in [(true, false), (false, false), (true, true), (false, true)] {
            let path = root.path().join(format!("gate-{early}-{paired}.toml"));
            if paired {
                assert_eq!(
                    zones::save_profile_checked(&path, &zones::Profile::default(), &scheduled())?,
                    SaveOutcome::Saved
                );
            }
            let live = Editor::new(false, true);
            live.begin(
                "Gate",
                Draft::load_at(path.clone(), Some(12 * 60))?,
                Some(16. / 9.),
            );
            live.sensitivity.set_value(82.);
            let submitted = live.draft.borrow().profile()?;
            live.commit_with(
                || {},
                move |request| {
                    let (_, receipt) =
                        zones::save_tracked(&request.path, &request.original, &request.settings)?;
                    let result = if early {
                        Err(anyhow::Error::new(receipt.unwrap()))
                    } else {
                        Ok((SaveOutcome::VisibleNotSynced, receipt))
                    };
                    request.complete(result)
                },
            );
            assert!(desktop_io::saving());
            if early {
                live.close();
            }
            wait();
            if !early {
                live.close();
            }
            assert!(desktop_io::unconfirmed());
            let pinned = fs::File::open(&path)?;
            let replay = Editor::for_clip(false, true, &Button::new());
            // Replay can reopen at a different period from the live wall.
            replay.recorded(
                "Gate",
                Draft::load_at(path.clone(), Some(0))?,
                std::iter::empty(),
            );
            assert_eq!(replay.draft.borrow().profile()?, submitted);
            assert_eq!(replay.save.label().as_deref(), Some("Check save"));
            assert!(replay.save.is_sensitive() && !replay.surface.is_sensitive());
            assert_eq!(replay.sensitivity.value(), if paired { 27. } else { 82. });
            let done = Rc::new(Cell::new(false));
            let confirmed = done.clone();
            replay.commit(move || confirmed.set(true));
            wait();
            assert!(done.get() && !desktop_io::unconfirmed());
            assert_eq!(path.metadata()?.ino(), pinned.metadata()?.ino());
            assert_eq!(zones::load_profile(&path)?, submitted);
            replay.close();
        }
        Ok(())
    }

    #[test]
    #[ignore = "requires a private GTK display"]
    fn offline_retry_cannot_publish_a_new_sensitivity() -> anyhow::Result<()> {
        gtk::init()?;
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("gate.toml");
        let mut draft = Draft::load(path.clone())?;
        draft.settings.sensitivity = 77;
        let (saved, receipt) = draft.snapshot()?.save_tracked()?;
        assert_eq!(saved, SaveOutcome::Saved);
        draft.published(SaveOutcome::VisibleNotSynced, receipt);
        let editor = Editor::new(false, true);
        editor.begin("Gate", draft, Some(16. / 9.));
        editor.set_aspect(None);
        assert!(editor.save.is_sensitive());
        editor.sensitivity.set_value(88.);
        assert!(!editor.save.is_sensitive());
        // Simulate a stale accelerator or a button not refreshed on time.
        editor.save.set_sensitive(true);
        editor.commit(|| {});
        assert!(!editor.busy());
        assert_eq!(zones::load(&path)?.sensitivity, 77);
        editor.sensitivity.set_value(77.);
        assert!(editor.save.is_sensitive());
        editor.close();
        Ok(())
    }

    #[test]
    #[ignore = "requires an isolated GTK display"]
    fn oversized_downgrade_explains_what_to_reduce() -> anyhow::Result<()> {
        use std::time::{Duration, Instant};
        gtk::init().unwrap();
        let tmp = tempfile::tempdir()?;
        let path = tmp.path().join("motion.toml");
        let mut profile = zones::Profile::default();
        profile.day.zones = vec![rect((0., 0.), (0.5, 1.), false); 1200];
        profile.day.filters.minimum_ms = 100;
        assert_eq!(
            zones::save_profile_checked(&path, &zones::Profile::default(), &profile)?,
            SaveOutcome::Saved
        );
        let mut draft = Draft::load(path.clone())?;
        draft.settings.filters.minimum_ms = 0;
        let editor = Editor::new(false, true);
        editor.begin("Test", draft, Some(1.));
        editor.commit(|| ());
        let start = Instant::now();
        while editor.busy() && start.elapsed() < Duration::from_secs(5) {
            glib::MainContext::default().iteration(false);
            std::thread::sleep(Duration::from_millis(5));
        }
        let feedback = editor.feedback.text();
        assert!(
            feedback.contains("too large") && feedback.contains("zones"),
            "{feedback}"
        );
        assert_eq!(zones::load_profile(&path)?, profile);
        Ok(())
    }

    #[test]
    fn losing_video_cannot_hide_an_uncertain_save() {
        let waiting = "Waiting for the camera image…";
        let notice = save_feedback(waiting, Some(SaveOutcome::VisibleNotSynced), true);
        assert!(notice.contains("disk sync failed") && notice.contains(waiting));
        assert!(save_feedback(waiting, Some(SaveOutcome::Conflict), false).contains("reload"));
        assert_eq!(save_feedback(waiting, None, false), waiting);
    }

    #[test]
    fn a_drag_can_be_scored_without_committing_the_zone() {
        let mut draft = Draft::default();
        let f = Frame::fit((800, 450), 16. / 9.).unwrap();
        draft.press(f, (0., 0.), 1);
        draft.drag_to(f, (0.5, 1.), false);
        let mut sample = kestrel_wall::changes::Sample::default();
        sample.current[..10].fill(255);
        sample.previous = sample.current;
        assert!(sample.score(&draft.preview()).triggered);
        draft.choose(Tool::Ignore);
        draft.press(f, (0., 0.), 1);
        draft.drag_to(f, (0.5, 1.), false);
        assert!(!sample.score(&draft.preview()).triggered);
        assert!(draft.settings.zones.is_empty());
        draft.drag_to(f, (0.0001, 0.0001), false);
        assert!(draft.preview().zones.is_empty());
    }
    #[test]
    fn delayed_save_yields_to_ui_and_publishes_only_the_submitted_snapshot() -> anyhow::Result<()> {
        use std::{sync::mpsc::sync_channel, time::Duration};
        let temp = tempfile::tempdir()?;
        let path = temp.path().join("zones/test.toml");
        let context = glib::MainContext::new();
        context.with_thread_default(|| -> anyhow::Result<()> {
            let mut draft = Draft::load(path.clone())?;
            draft.settings.sensitivity = 77;
            let snapshot = draft.snapshot()?;
            let (start, started) = sync_channel(1);
            let (release, wait) = sync_channel(1);
            let (done, result) = tokio::sync::oneshot::channel();
            desktop_io::save(
                move || {
                    start.send(())?;
                    wait.recv_timeout(Duration::from_secs(3))?;
                    snapshot.save()
                },
                move |saved| {
                    let _ = done.send(saved);
                    Outcome::Saved
                },
            );
            context.iteration(false);
            started.recv_timeout(Duration::from_secs(2))?;
            draft.settings.sensitivity = 10;
            let (send, reopened) = sync_channel(1);
            let same_camera = path.clone();
            let reader = std::thread::spawn(move || {
                let _ = send.send(Draft::load(same_camera));
            });
            assert!(reopened.recv_timeout(Duration::from_millis(100)).is_err());
            assert!(!Draft::load(temp.path().join("other.toml"))?.invalid_file);
            context.spawn_local(async move {
                let _ = release.send(());
            });
            assert_eq!(context.block_on(result)??, SaveOutcome::Saved);
            let reopened = reopened.recv_timeout(Duration::from_secs(2))??;
            reader.join().unwrap();
            assert_eq!(reopened.settings.sensitivity, 77);
            assert_eq!(reopened.snapshot()?.save()?, SaveOutcome::Saved);
            assert_eq!(zones::load(&path)?.sensitivity, 77);
            assert_eq!(draft.snapshot()?.save()?, SaveOutcome::Conflict);
            Ok(())
        })?
    }

    #[test]
    fn reopening_after_an_unconfirmed_exchange_retries_only_the_published_inode(
    ) -> anyhow::Result<()> {
        use std::{fs, os::unix::fs::MetadataExt};
        let root = tempfile::tempdir()?;
        let path = root.path().join("live.toml");
        let mut draft = Draft::load(path.clone())?;
        draft.settings.sensitivity = 83;
        let snapshot = draft.snapshot()?;
        let (_, receipt) = zones::save_tracked(&path, &snapshot.original, &snapshot.settings)?;
        let (outcome, receipt) = snapshot.complete(Ok((SaveOutcome::VisibleNotSynced, receipt)))?;
        drop(snapshot);
        draft.published(outcome, receipt);
        let published = fs::File::open(&path)?;
        drop(draft);
        let retry = Draft::load(path.clone())?;
        assert!(!retry.needs_image());
        assert_eq!(retry.settings.sensitivity, 83);
        let lock = fs::File::open(root.path())?;
        lock.lock()?;
        assert!(zones::busy(&retry.snapshot()?.save().unwrap_err()));
        drop(lock);
        let retry = Draft::load(path.clone())?;
        assert!(!retry.needs_image());
        assert_eq!(retry.snapshot()?.save()?, SaveOutcome::Saved);
        assert_eq!(published.metadata()?.ino(), path.metadata()?.ino());
        assert!(Draft::load(path)?.needs_image());
        Ok(())
    }

    #[test]
    fn closed_before_confirmation_preserves_the_receipt_and_rejects_a_successor(
    ) -> anyhow::Result<()> {
        use std::{fs, os::unix::fs::MetadataExt};
        let root = tempfile::tempdir()?;
        let path = root.path().join("live.toml");
        let mut stale = Draft::load(path.clone())?;
        let mut draft = Draft::load(path.clone())?;
        draft.settings.sensitivity = 65;
        let snapshot = draft.snapshot()?;
        drop(draft);
        let (_, receipt) = zones::save_tracked(&path, &snapshot.original, &snapshot.settings)?;
        let error = anyhow::Error::new(receipt.unwrap());
        assert!(snapshot
            .complete(Err(error))
            .unwrap_err()
            .is::<Arc<zones::UnconfirmedSave>>());
        drop(snapshot);
        stale.settings.sensitivity = 84;
        assert!(stale.snapshot().is_err());
        assert!(Draft::load(root.path().join("other.toml"))?.needs_image());
        let replacement = root.path().join("replacement");
        fs::copy(&path, &replacement)?;
        let successor = replacement.metadata()?.ino();
        fs::rename(&replacement, &path)?;
        let retry = Draft::load(path.clone())?;
        assert!(!retry.needs_image());
        assert_eq!(retry.snapshot()?.save()?, SaveOutcome::Conflict);
        assert_eq!(path.metadata()?.ino(), successor);
        assert!(Draft::load(path)?.needs_image());
        Ok(())
    }

    #[test]
    fn unchanged_sync_retry_never_republishes_or_confirms_a_replacement() -> anyhow::Result<()> {
        use std::{
            fs,
            os::unix::fs::{MetadataExt, PermissionsExt},
        };
        let temp = tempfile::tempdir()?;
        let path = temp.path().join("zones/test.toml");
        let parent = path.parent().unwrap();
        let mut draft = Draft::load(path.clone())?;
        draft.settings.sensitivity = 87;
        let (saved, receipt) = draft.snapshot()?.save_tracked()?;
        assert_eq!(saved, SaveOutcome::Saved);
        draft.published(SaveOutcome::VisibleNotSynced, receipt);
        let original = fs::File::open(&path)?;
        fs::set_permissions(parent, fs::Permissions::from_mode(0o500))?;
        let retry = draft.snapshot()?.save();
        fs::set_permissions(parent, fs::Permissions::from_mode(0o700))?;
        assert_eq!(retry?, SaveOutcome::Saved);
        assert_eq!(path.metadata()?.ino(), original.metadata()?.ino());
        let replacement = parent.join("replacement");
        fs::copy(&path, &replacement)?;
        fs::rename(replacement, &path)?;
        assert_eq!(draft.snapshot()?.save()?, SaveOutcome::Conflict);
        draft.settings.sensitivity = 51;
        assert!(draft.needs_image());
        assert_eq!(draft.snapshot()?.save()?, SaveOutcome::Saved);
        assert_eq!(zones::load(&path)?.sensitivity, 51);
        Ok(())
    }

    #[test]
    fn visible_unsynced_publication_rebases_only_its_retry() -> anyhow::Result<()> {
        let temp = tempfile::tempdir()?;
        let path = temp.path().join("zones/test.toml");
        let mut draft = Draft::load(path.clone())?;
        draft.settings.sensitivity = 87;
        let (saved, receipt) = draft.snapshot()?.save_tracked()?;
        assert_eq!(saved, SaveOutcome::Saved);
        draft.published(SaveOutcome::VisibleNotSynced, receipt);
        assert!(!draft.needs_image());
        let lock = std::fs::File::open(path.parent().unwrap())?;
        lock.lock()?;
        let conflict = draft.snapshot()?.save()?;
        assert_eq!(conflict, SaveOutcome::Conflict);
        draft.published(conflict, None);
        assert!(save_feedback("", draft.outcome, draft.sync_retry.is_some()).contains("Disk sync"));
        assert!(!draft.needs_image());
        drop(lock);
        draft.settings.sensitivity -= 1;
        assert!(draft.needs_image());
        draft.settings.sensitivity += 1;
        assert_eq!(draft.snapshot()?.save()?, SaveOutcome::Saved);
        let mut newer = Draft::load(path)?;
        newer.settings.sensitivity = 54;
        assert_eq!(newer.snapshot()?.save()?, SaveOutcome::Saved);
        assert_eq!(draft.snapshot()?.save()?, SaveOutcome::Conflict);
        Ok(())
    }

    #[test]
    fn busy_sibling_save_retries_without_installing_defaults() -> anyhow::Result<()> {
        use std::{sync::mpsc::sync_channel, time::Duration};
        let tmp = tempfile::tempdir()?;
        let path = tmp.path().join("other.toml");
        let mut profile = zones::Profile::default();
        profile.day.sensitivity = 76;
        profile.night = Some(zones::Night {
            start: 1080,
            end: 360,
            settings: Settings {
                sensitivity: 32,
                ..Settings::default()
            },
        });
        assert_eq!(
            zones::save_profile_checked(&path, &zones::Profile::default(), &profile)?,
            SaveOutcome::Saved
        );
        let lock = std::fs::File::open(tmp.path())?;
        lock.lock()?;
        let (send, result) = sync_channel(1);
        let other = path.clone();
        let reader = std::thread::spawn(move || send.send(Draft::load_at(other, Some(0))).unwrap());
        assert!(result.recv_timeout(Duration::from_millis(100)).is_err());
        drop(lock);
        let loaded = result.recv_timeout(Duration::from_secs(3))??;
        reader.join().unwrap();
        assert_eq!(loaded.original, profile);
        assert_eq!(loaded.settings.sensitivity, 32);
        assert_eq!(loaded.snapshot()?.settings, profile);
        assert_eq!(
            Draft::load_at(path.clone(), Some(720))?
                .settings
                .sensitivity,
            76
        );
        std::fs::write(&path, "invalid")?;
        assert!(Draft::load(path)?.snapshot().is_err());
        Ok(())
    }

    #[test]
    fn a_busy_save_preserves_the_draft_and_can_be_retried() -> anyhow::Result<()> {
        let tmp = tempfile::tempdir()?;
        let path = tmp.path().join("zones/gate.toml");
        let mut draft = Draft::load(path.clone())?;
        assert_eq!(draft.snapshot()?.save()?, SaveOutcome::Saved);
        draft.settings.sensitivity = 79;
        draft.press(Frame::fit((800, 450), 16. / 9.).unwrap(), (0., 0.), 1);
        assert!(draft.snapshot().is_err());
        draft.drag = None;
        let lock = std::fs::File::open(path.parent().unwrap())?;
        lock.lock()?;
        assert_eq!(draft.snapshot()?.save()?, SaveOutcome::Conflict);
        assert!(zones::load(&path).is_err());
        drop(lock);
        assert_eq!(zones::load_profile(&path)?, draft.original);
        assert_eq!(draft.snapshot()?.save()?, SaveOutcome::Saved);
        assert_eq!(zones::load(&path)?.sensitivity, 79);
        Ok(())
    }

    #[test]
    fn old_drafts_cannot_replace_changes_from_another_editor() -> anyhow::Result<()> {
        let tmp = tempfile::tempdir()?;
        let path = tmp.path().join("zones/gate.toml");
        let mut first = Draft::load(path.clone())?;
        let mut other = Draft::load(path.clone())?;
        first.settings.sensitivity = 24;
        other.settings.sensitivity = 75;
        assert_eq!(other.snapshot()?.save()?, SaveOutcome::Saved);
        assert_eq!(first.snapshot()?.save()?, SaveOutcome::Conflict);
        assert_eq!(zones::load(&path)?, other.settings);
        let mut reopened = Draft::load(path.clone())?;
        assert_eq!(reopened.original.day, other.settings);
        reopened.settings.sensitivity = 60;
        assert_eq!(reopened.snapshot()?.save()?, SaveOutcome::Saved);
        assert_eq!(first.snapshot()?.save()?, SaveOutcome::Conflict);
        assert_eq!(zones::load(&path)?, reopened.settings);
        Ok(())
    }

    #[test]
    fn bars_are_outside_the_editor_and_drags_clamp_to_the_picture() {
        let f = Frame::fit((1000, 800), 2.).unwrap();
        assert!(f.point((500., 149.), false).is_none());
        assert_eq!(f.point((250., 150.), false), Some((0.25, 0.)));
        assert_eq!(f.point((1100., 751.), true), Some((1., 1.)));
        let f = Frame::fit((1000, 500), 1.).unwrap();
        assert!(f.point((249., 300.), false).is_none());
        assert_eq!(f.point((250., 250.), false), Some((0., 0.5)));
        let z = rect((0.75, 1.), (0., 0.5), true);
        assert_eq!((z.x, z.y, z.w, z.h), (0., 0.5, 0.75, 0.5));
        assert!(z.exclude);
    }
}
