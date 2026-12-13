//! An editor on top of the existing wall feed. The camera continues to play at
//! its original framing and the recorder only sees a new mask after Save.
use crate::widgets::*;
mod preview;
use gtk::{cairo, gdk, prelude::*, Button, Label};
use kestrel_wall::activity::Probe;
use kestrel_wall::zones::{self, SaveOutcome, Settings, Zone};
use preview::Preview;
use std::{
    borrow::Cow,
    cell::{Cell, RefCell},
    path::PathBuf,
    rc::Rc,
};

type Point = (f64, f64);

#[derive(Clone, Copy)]
struct Frame {
    left: f64,
    top: f64,
    w: f64,
    h: f64,
}

impl Frame {
    fn fit((w, h): (i32, i32), aspect: f64) -> Option<Self> {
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

    fn point(&self, (x, y): Point, clamp: bool) -> Option<Point> {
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
    }
}

fn usable(z: &Zone) -> bool {
    z.w >= 1. / zones::WIDTH as f64 && z.h >= 1. / zones::HEIGHT as f64
}

#[derive(Default)]
struct Draft {
    path: PathBuf,
    original: Settings,
    settings: Settings,
    history: Vec<Vec<Zone>>,
    drag: Option<(Point, Point)>,
    invalid_file: bool,
    outcome: Option<SaveOutcome>,
}

impl Draft {
    fn load(path: PathBuf) -> Self {
        let loaded = zones::load(&path);
        let invalid_file = loaded.is_err();
        let settings = loaded.unwrap_or_default();
        Self {
            path,
            original: settings.clone(),
            settings,
            invalid_file,
            ..Self::default()
        }
    }

    fn save(&mut self) -> anyhow::Result<SaveOutcome> {
        anyhow::ensure!(!self.invalid_file, "Invalid motion settings file");
        anyhow::ensure!(self.drag.is_none(), "Finish drawing the zone first");
        let outcome = zones::save_checked(&self.path, &self.original, &self.settings)?;
        self.outcome = Some(outcome);
        if outcome == SaveOutcome::VisibleNotSynced {
            // The rename already succeeded. A retry must compare against the
            // newly visible settings and still detect another writer.
            self.original.clone_from(&self.settings);
        }
        Ok(outcome)
    }

    fn preview(&self, exclude: bool) -> Cow<'_, Settings> {
        let mut settings = Cow::Borrowed(&self.settings);
        if let Some((from, to)) = self.drag {
            let zone = rect(from, to, exclude);
            if usable(&zone) {
                settings.to_mut().zones.push(zone);
            }
        }
        settings
    }

    fn remember(&mut self) {
        if self.history.len() >= 64 {
            self.history.remove(0);
        }
        self.history.push(self.settings.zones.clone());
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
    undo: Button,
    clear: Button,
    summary: Label,
    feedback: Label,
    sensitivity: gtk::Scale,
    controls: gtk::ScrolledWindow,
    test: Preview,
    draft: RefCell<Draft>,
    exclude: Cell<bool>,
    aspect: Cell<Option<f64>>,
    sample: bool,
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
        let surface = gtk::EventBox::new();
        surface.set_visible_window(false);
        surface.set_above_child(true);
        surface.set_hexpand(true);
        surface.set_vexpand(true);
        surface.set_no_show_all(true);
        surface.add_events(
            gdk::EventMask::BUTTON_PRESS_MASK
                | gdk::EventMask::BUTTON_RELEASE_MASK
                | gdk::EventMask::BUTTON1_MOTION_MASK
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
        header.add(&close);
        panel.add(&header);
        panel.add(&title);
        panel.add(&gtk::Separator::new(gtk::Orientation::Horizontal));
        // Keep actions and warnings reachable even at a short window height
        // or with large desktop fonts. Only the tools can scroll.
        let controls = gtk::ScrolledWindow::new(None::<&gtk::Adjustment>, None::<&gtk::Adjustment>);
        controls.set_policy(gtk::PolicyType::Never, gtk::PolicyType::Automatic);
        controls.set_propagate_natural_width(true);
        let body = col(10);
        controls.add(&body);
        panel.pack_start(&controls, true, true, 0);
        body.add(&copy("Drag to draw. Right-click to remove.", "zone-copy"));
        let tools = row(6);
        tools.set_homogeneous(true);
        let watch = button("zones", "Watch", "Detect motion in this area");
        let ignore = button("minus", "Ignore", "Exclude an area from detection");
        for b in [&watch, &ignore] {
            class(b, "outline");
            tools.add(b);
        }
        class(&ignore, "ignore");
        body.add(&tools);
        let summary = copy("", "footstrong");
        body.add(&summary);
        let actions = row(8);
        let undo = button("undo", "Undo", "Undo last zone edit  (Ctrl+Z)");
        let clear = button("clear", "Clear all", "Restore full-frame detection");
        actions.add(&undo);
        spacer(&actions);
        actions.add(&clear);
        body.add(&actions);
        body.add(&gtk::Separator::new(gtk::Orientation::Horizontal));
        let line = row(8);
        line.add(&label("Sensitivity", "evtitle"));
        spacer(&line);
        let value = label("", "zone-camera");
        line.add(&value);
        body.add(&line);
        let sensitivity = gtk::Scale::with_range(gtk::Orientation::Horizontal, 1., 100., 1.);
        sensitivity.set_draw_value(false);
        sensitivity.set_can_focus(true);
        sensitivity.set_round_digits(0);
        body.add(&sensitivity);
        let explanation = copy("Higher values detect smaller changes.", "zone-copy");
        body.add(&explanation);
        sensitivity.set_tooltip_text(Some(
            "Higher values detect smaller changes. Use ← and → to adjust.",
        ));
        let test = Preview::new();
        body.add(&test.panel);
        body.pack_start(&col(0), true, true, 0);
        let feedback = copy("", "zone-warning");

        let description = copy(
            if sample {
                "Sample preview only. Live settings stay unchanged."
            } else if motion {
                "Saves take effect in a few seconds. Clips keep the full picture."
            } else {
                "Saved zones apply when motion recording is enabled."
            },
            "zone-copy",
        );
        body.add(&description);
        panel.connect_size_allocate(move |panel, rect| {
            let small = rect.height() < 600;
            panel.set_spacing(if small { 6 } else { 10 });
            body.set_spacing(if small { 6 } else { 10 });
            explanation.set_visible(!small);
            description.set_visible(!small || sample || !motion);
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
        for control in [&close, &watch, &ignore, &undo, &clear, &cancel, &save] {
            control.set_can_focus(true);
        }
        class(&save, "primary");
        buttons.add(&cancel);
        spacer(&buttons);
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
            undo,
            clear,
            summary,
            feedback,
            sensitivity,
            controls,
            test,
            draft: RefCell::new(Draft::default()),
            exclude: Cell::new(false),
            aspect: Cell::new(None),
            sample,
        });
        let cancel = e.cancel.clone();
        close.connect_clicked(move |_| cancel.emit_clicked());
        for (button, exclude) in [(&e.watch, false), (&e.ignore, true)] {
            let weak = Rc::downgrade(&e);
            button.connect_clicked(move |_| {
                if let Some(editor) = weak.upgrade() {
                    editor.tool(exclude);
                }
            });
        }
        let weak = Rc::downgrade(&e);
        e.undo.connect_clicked(move |_| {
            if let Some(editor) = weak.upgrade() {
                editor.undo();
            }
        });
        let weak = Rc::downgrade(&e);
        e.clear.connect_clicked(move |_| {
            if let Some(editor) = weak.upgrade() {
                {
                    let mut draft = editor.draft.borrow_mut();
                    draft.remember();
                    draft.settings.zones.clear();
                }
                editor.refresh();
            }
        });
        let weak = Rc::downgrade(&e);
        e.sensitivity.connect_value_changed(move |scale| {
            let amount = scale.value().round() as u8;
            value.set_text(&amount.to_string());
            if let Some(editor) = weak.upgrade() {
                editor.draft.borrow_mut().settings.sensitivity = amount;
                editor.update_test();
            }
        });
        let weak = Rc::downgrade(&e);
        e.test.mark.connect_toggled(move |_| {
            if let Some(e) = weak.upgrade() {
                e.surface.queue_draw();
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
                editor.drag(event.position(), false);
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
        e
    }

    pub fn open(&self, name: &str, path: PathBuf, probe: Option<Probe>) {
        self.test.start(probe);
        let draft = Draft::load(path);
        let sensitivity = draft.settings.sensitivity;
        *self.draft.borrow_mut() = draft;
        self.title.set_text(name);
        if !self.sample {
            self.cancel.set_label("Cancel");
            self.cancel
                .set_tooltip_text(Some("Close without saving  (Esc)"));
        }
        self.sensitivity.set_value(sensitivity as f64);
        self.aspect.set(None);
        self.controls.vadjustment().set_value(0.);
        self.panel.show();
        self.surface.show();
        self.tool(false);
        self.refresh();
        self.sensitivity.grab_focus();
    }

    pub fn close(&self) {
        self.test.stop();
        self.panel.hide();
        self.surface.hide();
        self.aspect.set(None);
        *self.draft.borrow_mut() = Draft::default();
    }

    pub fn commit(&self) -> bool {
        let mut d = self.draft.borrow_mut();
        if self.sample || d.invalid_file || d.drag.is_some() {
            return false;
        }
        if let Err(error) = d.settings.validate() {
            self.feedback.set_text(&error.to_string());
            self.feedback.show();
            return false;
        }
        let result = d.save();
        drop(d);
        match result {
            Ok(SaveOutcome::Saved) => true,
            Ok(outcome) => {
                if outcome == SaveOutcome::VisibleNotSynced {
                    self.cancel.set_label("Close");
                    self.cancel
                        .set_tooltip_text(Some("Close this editor  (Esc)"));
                }
                self.refresh();
                false
            }
            Err(_) => {
                self.feedback
                    .set_text("Could not save zones. Check the settings directory.");
                self.feedback.show();
                false
            }
        }
    }

    pub fn set_aspect(&self, aspect: Option<f64>) {
        if self.aspect.replace(aspect) != aspect {
            self.draft.borrow_mut().drag = None;
            self.refresh();
        }
        if self.test.poll() {
            self.update_test();
        }
    }

    fn update_test(&self) {
        self.test.score(
            &self.draft.borrow().preview(self.exclude.get()),
            self.aspect.get().is_some(),
        );
        if self.test.mark.is_active() {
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

    fn tool(&self, exclude: bool) {
        self.exclude.set(exclude);
        active(&self.watch, !exclude);
        active(&self.ignore, exclude);
    }

    fn refresh(&self) {
        let d = self.draft.borrow();
        let zones = &d.settings.zones;
        let included = zones.iter().filter(|z| !z.exclude).count();
        let coverage = d.settings.mask().into_iter().filter(|p| *p).count() as f64
            / (zones::WIDTH * zones::HEIGHT) as f64
            * 100.;
        let desc = if zones.is_empty() {
            "Watching the full frame".to_string()
        } else {
            format!(
                "{included} watch   ·   {} ignore   ·   {coverage:.1}% active",
                zones.len() - included
            )
        };
        self.summary.set_text(&desc);
        self.undo.set_sensitive(!d.history.is_empty());
        self.clear.set_sensitive(!zones.is_empty());
        let warning = if d.invalid_file {
            "The saved file is unreadable. It will be preserved."
        } else if self.aspect.get().is_none() {
            "Waiting for the camera image…"
        } else if coverage == 0. {
            "Leave some of the picture active."
        } else {
            ""
        };
        self.feedback.set_text(match (warning, d.outcome) {
            ("", Some(SaveOutcome::VisibleNotSynced)) =>
                "Changes are visible, but disk sync failed. A crash could lose them. Save again to retry.",
            ("", Some(SaveOutcome::Conflict)) =>
                "Another save is in progress or the settings changed. Try Save again. If this persists, reopen Motion zones to reload.",
            _ => warning
        });
        self.feedback.set_visible(!self.feedback.text().is_empty());
        self.save
            .set_sensitive(!self.sample && d.drag.is_none() && warning.is_empty());
        self.update_test();
        self.surface.queue_draw();
    }

    pub fn undo(&self) {
        {
            let mut d = self.draft.borrow_mut();
            if d.drag.take().is_none() {
                if let Some(zones) = d.history.pop() {
                    d.settings.zones = zones;
                }
            }
        }
        self.refresh();
    }

    fn press(&self, pos: Point, button: u32) {
        let Some(point) = self.frame().and_then(|f| f.point(pos, false)) else {
            return;
        };
        {
            let mut d = self.draft.borrow_mut();
            if button == 1 {
                d.drag = Some((point, point));
            } else if button == 3 {
                let (x, y) = point;
                if let Some(i) = d
                    .settings
                    .zones
                    .iter()
                    .rposition(|z| x >= z.x && x <= z.x + z.w && y >= z.y && y <= z.y + z.h)
                {
                    d.remember();
                    d.settings.zones.remove(i);
                }
            }
        }
        self.refresh();
    }

    fn drag(&self, pos: Point, finish: bool) {
        let Some(point) = self.frame().and_then(|f| f.point(pos, true)) else {
            return;
        };
        {
            let mut d = self.draft.borrow_mut();
            let Some((start, _)) = d.drag else { return };
            if !finish {
                d.drag = Some((start, point));
                drop(d);
                self.update_test();
                self.surface.queue_draw();
                return;
            }
            d.drag = None;
            let z = rect(start, point, self.exclude.get());
            if usable(&z) {
                d.remember();
                d.settings.zones.push(z);
            }
        }
        self.refresh();
    }

    fn draw(&self, cr: &cairo::Context, f: Frame) {
        let d = self.draft.borrow();
        let _ = cr.save();
        cr.translate(f.left, f.top);
        cr.rectangle(0., 0., f.w, f.h);
        cr.clip();
        self.test.draw(cr, f, &d.preview(self.exclude.get()));
        let draft = d.drag.map(|(a, b)| rect(a, b, self.exclude.get()));
        for z in d.settings.zones.iter().chain(draft.iter()) {
            let (r, g, b) = if z.exclude {
                (1., 0.47, 0.33)
            } else {
                (0.29, 0.96, 0.72)
            };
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
            let text = if z.exclude { "Ignore" } else { "Watch" };
            if w > 64. && h > 26. {
                cr.rectangle(x, y, 61., 22.);
                let _ = cr.fill();
                cr.set_source_rgb(0.04, 0.09, 0.09);
                cr.select_font_face("Sans", cairo::FontSlant::Normal, cairo::FontWeight::Bold);
                cr.set_font_size(12.);
                cr.move_to(x + 6., y + 15.);
                let _ = cr.show_text(text);
            }
        }
        let _ = cr.restore();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_drag_can_be_scored_without_committing_the_zone() {
        let mut draft = Draft {
            drag: Some(((0., 0.), (0.5, 1.))),
            ..Default::default()
        };
        let mut sample = kestrel_wall::changes::Sample::default();
        sample.current[..10].fill(255);
        sample.previous = sample.current;
        assert!(sample.score(&draft.preview(false)).triggered);
        assert!(!sample.score(&draft.preview(true)).triggered);
        assert!(draft.settings.zones.is_empty());
        draft.drag = Some(((0., 0.), (0.0001, 0.0001)));
        assert!(draft.preview(false).zones.is_empty());
    }
    #[test]
    fn a_busy_save_preserves_the_draft_and_can_be_retried() -> anyhow::Result<()> {
        let tmp = tempfile::tempdir()?;
        let path = tmp.path().join("zones/gate.toml");
        let mut draft = Draft::load(path.clone());
        assert_eq!(draft.save()?, SaveOutcome::Saved);
        draft.settings.sensitivity = 79;
        draft.drag = Some(((0., 0.), (0.7, 0.7)));
        assert!(draft.save().is_err());
        draft.drag = None;
        let lock = std::fs::File::open(path.parent().unwrap())?;
        lock.lock()?;
        assert_eq!(draft.save()?, SaveOutcome::Conflict);
        assert_eq!(zones::load(&path)?, draft.original);
        drop(lock);
        assert_eq!(draft.save()?, SaveOutcome::Saved);
        assert_eq!(zones::load(&path)?.sensitivity, 79);
        Ok(())
    }

    #[test]
    fn old_drafts_cannot_replace_changes_from_another_editor() -> anyhow::Result<()> {
        let tmp = tempfile::tempdir()?;
        let path = tmp.path().join("zones/gate.toml");
        let mut first = Draft::load(path.clone());
        let mut other = Draft::load(path.clone());
        first.settings.sensitivity = 24;
        other.settings.sensitivity = 75;
        assert_eq!(other.save()?, SaveOutcome::Saved);
        assert_eq!(first.save()?, SaveOutcome::Conflict);
        assert_eq!(zones::load(&path)?, other.settings);
        let mut reopened = Draft::load(path.clone());
        assert_eq!(reopened.original, other.settings);
        reopened.settings.sensitivity = 60;
        assert_eq!(reopened.save()?, SaveOutcome::Saved);
        assert_eq!(first.save()?, SaveOutcome::Conflict);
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
