//! The recorder's current report is authoritative, including across viewer
//! restarts. A successful edit reply alone does not switch the button.
use super::{style, REPORT_LIFETIME};
use crate::{
    desktop_io::{self, Outcome, Setting},
    widgets::*,
};
use gtk::{prelude::*, Align, Button, MenuButton, Popover};
use kestrel_wall::{
    activity::{
        desk::{self, Action, Answer},
        MotionMode, MotionStatus,
    },
    model::Config,
};
use std::{
    cell::{Cell, RefCell},
    rc::Rc,
    time::{Duration, Instant},
};

const PAUSE: &str = "Pause new motion triggers on all cameras until you resume or the recorder restarts.\nLive video, current clips and continuous recording continue.";
const RESUME: &str = "Resume motion recording using each camera’s current settings. Cameras with triggers off stay off.";

#[derive(Clone, Copy)]
struct Request {
    revision: [u8; 16],
    since: Instant,
    mode: MotionMode,
    failed: bool,
}

pub(super) struct Controls {
    pub bar: gtk::Box,
    action: RefCell<Button>,
    cfg: Config,
    report: Cell<Option<(MotionStatus, Instant)>>,
    pending: Cell<Option<Request>>,
}

impl Controls {
    pub fn new(cfg: &Config) -> Rc<Self> {
        let bar = row(0);
        bar.set_valign(Align::Center);
        class(&bar, "motion-control");
        let action = button("pause", "Pause all", PAUSE);
        bar.add(&action);
        let ui = Rc::new(Self {
            bar,
            action: RefCell::new(action),
            cfg: cfg.clone(),
            report: Cell::default(),
            pending: Cell::default(),
        });
        ui.render();
        ui
    }

    // GTK delivers clicked on release. Never turn a held Resume button
    // into a fresh Pause command if the timer expires under the pointer.
    // Keep the same widgets throughout countdown ticks for a given revision.
    fn bind(self: &Rc<Self>, status: Option<MotionStatus>) {
        let focused = self.action.borrow().has_focus();
        for child in self.bar.children() {
            self.bar.remove(&child);
        }
        let action = button("pause", "Pause all", PAUSE);
        action.set_can_focus(true);
        self.bar.add(&action);
        if let Some(MotionStatus { revision, mode }) = status {
            let running = mode == MotionMode::Running;
            let target = if running {
                MotionMode::Paused
            } else {
                MotionMode::Running
            };
            let weak = Rc::downgrade(self);
            action.connect_clicked(move |_| {
                if let Some(ui) = weak.upgrade() {
                    ui.request(revision, target);
                }
            });
            if running {
                self.bar.add(&self.timer(revision));
            }
        }
        self.action.replace(action);
        self.render();
        for child in self.bar.children() {
            child.show_all();
        }
        if focused {
            self.action.borrow().grab_focus();
        }
    }

    fn timer(self: &Rc<Self>, revision: [u8; 16]) -> MenuButton {
        let timer = MenuButton::new();
        let tip = "Pause all motion triggers for a set time";
        timer.set_tooltip_text(Some(tip));
        timer.set_can_focus(true);
        if let Some(accessible) = timer.accessible() {
            accessible.set_name(tip);
        }
        let menu = Popover::new(Some(&timer));
        class(&menu, "activity");
        let items = col(3);
        items.set_border_width(10);
        items.add(&label("Pause motion for", "dim"));
        menu.add(&items);
        timer.set_popover(Some(&menu));
        for (label, seconds) in [("15 minutes", 900), ("1 hour", 3600), ("4 hours", 14400)] {
            let choice = Button::with_label(label);
            let weak = Rc::downgrade(self);
            let popover = menu.downgrade();
            choice.connect_clicked(move |_| {
                if let Some(menu) = popover.upgrade() {
                    menu.hide();
                }
                if let Some(ui) = weak.upgrade() {
                    ui.request(revision, MotionMode::Timed(seconds));
                }
            });
            items.add(&choice);
        }
        items.show_all();
        timer
    }

    fn request(self: &Rc<Self>, revision: [u8; 16], mode: MotionMode) {
        let Some((status, received)) = self.report.get() else {
            return;
        };
        if revision != status.revision
            || !self.action.borrow().is_sensitive()
            || received.elapsed() >= REPORT_LIFETIME
            || desktop_io::closing()
        {
            return;
        }
        let since = Instant::now();
        self.pending.set(Some(Request {
            revision,
            since,
            mode,
            failed: false,
        }));
        self.render();
        let cfg = self.cfg.clone();
        let cmd = Action::SetMotion {
            revision,
            mode,
            sent_us: glib::monotonic_time(),
        };
        let ui = self.clone();
        desktop_io::save_for(
            Setting::MotionPause,
            move || desk::change(&cfg, &cmd),
            move |reply| {
                // A newer report can confirm the change before this callback.
                // A lost reply can still be superseded by the next report.
                if !matches!(reply, Ok(Answer::Saved)) {
                    if let Some(mut request) = ui.pending.get().filter(|r| r.since == since) {
                        request.failed = true;
                        ui.pending.set(Some(request));
                        ui.render();
                        return Outcome::WarningShown;
                    }
                }
                Outcome::Saved
            },
        );
    }

    pub fn observe(self: &Rc<Self>, status: Option<MotionStatus>, received: Instant) {
        let previous = self.report.replace(status.map(|s| (s, received)));
        if let Some(mut pending) = self.pending.get() {
            if status.is_some_and(|s| s.revision != pending.revision) {
                self.pending.set(None);
            } else if pending.since.elapsed() >= Duration::from_secs(6) {
                pending.failed = true;
                self.pending.set(Some(pending));
            }
        }
        if previous.map(|(s, _)| s.revision) != status.map(|s| s.revision) {
            self.bind(status);
        } else {
            self.render();
        }
    }

    fn render(&self) {
        let mode = self.report.get().map(|(s, _)| s.mode);
        let pending = self.pending.get();
        let waiting = pending.is_some_and(|p| !p.failed);
        let paused = mode.is_some_and(|m| m != MotionMode::Running);
        let mut title = match (mode, pending.filter(|_| waiting)) {
            (_, Some(p)) if p.mode == MotionMode::Running => "Resuming…".into(),
            (_, Some(_)) => "Pausing…".into(),
            (Some(MotionMode::Timed(n)), _) if n < 60 => format!("Resume · {n}s"),
            (Some(MotionMode::Timed(n)), _) => format!("Resume · {}m", n.div_ceil(60)),
            (Some(MotionMode::Paused), _) => "Resume".into(),
            _ if self.cfg.any_continuous() => "Pause motion".into(),
            _ => "Pause all".into(),
        };
        let mut tip = match mode {
            None => "Waiting for a compatible motion recorder. Pause state unknown.",
            Some(MotionMode::Running) => PAUSE,
            _ => RESUME,
        }
        .to_owned();
        if pending.is_some_and(|p| p.failed) {
            title.push_str(" !");
            tip.insert_str(
                0,
                "Change unconfirmed. Check recorder status and try again.\n",
            );
        }
        let action = self.action.borrow();
        if action.label().as_deref() != Some(&title) {
            action.set_label(&title);
            action.set_image(Some(&icon(if paused { "play" } else { "pause" }, 17)));
        }
        action.set_tooltip_text(Some(&tip));
        for child in self.bar.children() {
            child.set_sensitive(mode.is_some() && !waiting);
        }
        style(&self.bar, "paused", paused);
    }
}

#[test]
#[ignore = "requires a disposable GTK display"]
fn stale_release_cannot_pause_again_after_the_timer_expires() {
    gtk::init().unwrap();
    let mut cfg = Config::parse(include_str!("../../cameras.example.toml")).unwrap();
    cfg.motion_only = true;
    cfg.recording.clear();
    let ui = Controls::new(&cfg);
    assert!(!ui.action.borrow().is_sensitive());
    let observed = |id, mode| {
        Some(MotionStatus {
            revision: [id; 16],
            mode,
        })
    };
    let now = Instant::now();
    ui.observe(observed(1, MotionMode::Timed(2)), now);
    let held = ui.action.borrow().clone();
    ui.observe(observed(1, MotionMode::Timed(1)), now);
    assert_eq!(held, *ui.action.borrow());
    assert_eq!(held.label().as_deref(), Some("Resume · 1s"));
    ui.observe(observed(2, MotionMode::Running), now);
    assert_ne!(held, *ui.action.borrow());
    held.emit_clicked();
    assert!(ui.pending.get().is_none());
    assert_eq!(ui.action.borrow().label().as_deref(), Some("Pause all"));

    // A stale menu or button must not apply to a replacement recorder.
    let old = ui.action.borrow().clone();
    ui.observe(observed(3, MotionMode::Running), now);
    old.emit_clicked();
    ui.request([2; 16], MotionMode::Timed(900));
    assert!(ui.pending.get().is_none());
    ui.observe(None, now);
    assert!(!ui.action.borrow().is_sensitive());
}
