use super::{field, history::History, notifications::Desktop, now, style};
use crate::widgets::*;
use gtk::{prelude::*, Button, Label};
use kestrel_wall::model::Config;
use std::{
    cell::{Cell, OnceCell, RefCell},
    rc::Rc,
    time::Instant,
};

pub(super) struct Alerts {
    pub view: gtk::Box,
    pub desktop: Rc<Desktop>,
    history: RefCell<History>,
    names: Vec<String>,
    list: gtk::Box,
    summary: Label,
    refresh: Button,
    clear: Button,
    pause: Button,
    shown: Cell<u64>,
    open: OnceCell<Box<dyn Fn(usize, i64)>>,
}

fn clock(at: u64, format: &str) -> String {
    glib::DateTime::from_unix_local(at as i64)
        .and_then(|d| d.format(format))
        .map(|s| s.to_string())
        .unwrap_or_default()
}

impl Alerts {
    pub fn new(cfg: &Config) -> Rc<Self> {
        let view = col(9);
        let actions = row(8);
        let summary = label("Motion alerts", "footstrong");
        actions.add(&summary);
        spacer(&actions);
        let refresh = button("events", "Refresh", "Show the latest alerts");
        let pause = button(
            "pause",
            "Quiet for 15 min",
            "Pause highlights and new alerts on this wall",
        );
        let clear = button(
            "clear",
            "Clear list",
            "Clear the wall history and keep all recordings",
        );
        for item in [&refresh, &pause, &clear] {
            item.set_can_focus(true);
            class(item, "outline");
            actions.add(item);
        }
        view.add(&actions);
        let list = col(0);
        let scroll = gtk::ScrolledWindow::new(None::<&gtk::Adjustment>, None::<&gtk::Adjustment>);
        scroll.set_policy(gtk::PolicyType::Never, gtk::PolicyType::Automatic);
        scroll.set_min_content_height(165);
        scroll.add(&list);
        view.pack_start(&scroll, true, true, 0);
        for text in [
            "Up to 60 highlights from this session. Nearby hits are grouped.",
            "Review checks the first alert time. New clips may still be saving.",
        ] {
            let note = label(text, "dim");
            note.set_xalign(0.);
            view.add(&note);
        }
        let desktop = Desktop::new(&view, cfg.camera.len());
        let alerts = Rc::new(Self {
            desktop,
            history: RefCell::new(History::new(cfg.camera.len())),
            names: cfg.camera.iter().map(|cam| cam.name.clone()).collect(),
            view,
            list,
            summary,
            refresh,
            clear,
            pause,
            shown: Cell::new(0),
            open: OnceCell::new(),
        });
        let weak = Rc::downgrade(&alerts);
        alerts.view.connect_map(move |_| {
            if let Some(a) = weak.upgrade() {
                a.render();
            }
        });
        for (button, clear) in [(&alerts.clear, true), (&alerts.refresh, false)] {
            let weak = Rc::downgrade(&alerts);
            let adjustment = scroll.vadjustment();
            button.connect_clicked(move |_| {
                if let Some(a) = weak.upgrade() {
                    if clear {
                        a.history.borrow_mut().entries.clear();
                    }
                    a.render();
                    adjustment.set_value(0.);
                }
            });
        }
        let weak = Rc::downgrade(&alerts);
        alerts.pause.connect_clicked(move |_| {
            if let Some(a) = weak.upgrade() {
                let wall = super::wall_time();
                a.history
                    .borrow_mut()
                    .toggle(Instant::now(), wall.as_secs());
                if a.tick(wall) {
                    a.desktop.tick(wall.as_secs(), true);
                }
            }
        });
        alerts
    }

    pub(super) fn alert_changed(&self, camera: usize) {
        self.history.borrow_mut().alert_changed(camera, now());
    }

    pub fn observe(
        self: &Rc<Self>,
        camera: usize,
        at: Option<u64>,
        now: u64,
        enabled: bool,
        selected: &gtk::CheckButton,
        timing: (Option<u64>, std::time::Instant),
    ) -> bool {
        let mut history = self.history.borrow_mut();
        let before = history.generation;
        let lit = history.observe_report(camera, at, now, enabled, timing.0, timing.1);
        if history.generation != before {
            let hit = history.entries[0];
            let weak = Rc::downgrade(self);
            self.desktop.motion(
                camera,
                hit.last,
                timing.0.filter(|&t| t != 0),
                selected,
                move || {
                    if let Some(alerts) = weak.upgrade() {
                        if let Some(open) = alerts.open.get() {
                            open(camera, hit.last as i64);
                        }
                    }
                },
            );
        }
        lit
    }

    pub fn connect(&self, open: impl Fn(usize, i64) + 'static) {
        let _ = self.open.set(Box::new(open));
    }

    // Hold the displayed rows still under the pointer. New alerts are
    // available when the user refreshes the list or comes back to the tab.
    fn render(self: &Rc<Self>) {
        for widget in self.list.children() {
            self.list.remove(&widget);
        }
        let history = self.history.borrow();
        self.shown.set(history.generation);
        let count = history.entries.len();
        self.summary.set_text(&format!("Alerts  ·  {count}"));
        self.clear.set_sensitive(count > 0);
        style(&self.refresh, "attention", false);
        if count == 0 {
            let empty = col(8);
            empty.set_margin_top(38);
            empty.add(&icon("bell", 22));
            empty.add(&label("No alerts yet", "heading"));
            empty.add(&label("Select Alert beside a camera in Recorder.", "dim"));
            self.list.add(&empty);
        }
        for &entry in &history.entries {
            let line = row(10);
            class(&line, "status-row");
            let name = &self.names[entry.camera];
            let camera = field(name, 15);
            camera.set_tooltip_text(Some(name));
            camera.set_single_line_mode(true);
            line.pack_start(&camera, true, true, 0);
            let date = field(&clock(entry.start, "%b %-d"), 7);
            class(&date, "dim");
            line.add(&date);
            let mut range = clock(entry.start, "%H:%M:%S");
            if entry.last > entry.start {
                range.push_str(&clock(entry.last, " – %H:%M:%S"));
            }
            let when = field(&range, 20);
            when.set_tooltip_text(Some(&format!(
                "{} – {}",
                clock(entry.start, "%F %T %Z"),
                clock(entry.last, "%F %T %Z")
            )));
            line.add(&when);
            let review = button(
                "play",
                "Review",
                &format!("Check recordings for {name} at {range}"),
            );
            review.set_can_focus(true);
            class(&review, "history-link");
            let weak = Rc::downgrade(self);
            review.connect_clicked(move |_| {
                if let Some(alerts) = weak.upgrade() {
                    if let Some(open) = alerts.open.get() {
                        open(entry.camera, entry.start as i64);
                    }
                }
            });
            line.add(&review);
            self.list.add(&line);
        }
        self.list.show_all();
    }

    pub(super) fn schedule_changed(
        &self,
        previous: super::AlertHours,
        current: super::AlertHours,
        now: u64,
    ) {
        self.history
            .borrow_mut()
            .schedule_changed(previous, current, now);
    }

    pub fn tick(self: &Rc<Self>, now: std::time::Duration) -> bool {
        let remaining = self.history.borrow_mut().remaining_at(Instant::now(), now);
        let paused = !remaining.is_zero();
        if self.view.is_mapped() {
            let text = if paused {
                format!("Resume  ·  {} min", (remaining.as_secs() / 60 + 1).min(15))
            } else {
                "Quiet for 15 min".to_owned()
            };
            if self.pause.label().as_deref() != Some(&text) {
                self.pause.set_label(&text);
                self.pause
                    .set_image(Some(&icon(if paused { "play" } else { "pause" }, 17)));
                self.pause.set_tooltip_text(Some(if paused {
                    "Resume highlights and alerts during active hours"
                } else {
                    "Pause highlights and new alerts on this wall"
                }));
                active(&self.pause, paused);
            }
            if self.shown.get() != self.history.borrow().generation {
                if self.clear.is_sensitive() {
                    style(&self.refresh, "attention", true);
                } else {
                    self.render();
                }
            }
        }
        paused
    }
}
