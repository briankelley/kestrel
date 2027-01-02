//! Recorder health, temporary motion control and opt-in desktop alerts. Stream details are
//! passive. Device refresh and camera controls contact the selected camera.
use crate::{wall::Wall, widgets::*};
use gtk::{prelude::*, Align, Button, CheckButton, Label, Popover};
use kestrel_wall::activity::{MotionMode, MotionStatus};
use kestrel_wall::{
    activity::{Address, CameraStatus, Snapshot, State, Storage},
    model::Config,
    zones, RECORDING_RESERVE_BYTES,
};
use std::{
    path::Path,
    sync::mpsc::{self, Receiver},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

mod alerts;
pub(crate) mod camera_controls;
mod devices;
pub mod footer;
mod health;
mod history;
mod notifications;
mod pause;
mod schedule;
mod streams;
pub(crate) use notifications::{NotificationEdits, Notifications};
pub(crate) use schedule::AlertHours;

struct Row {
    key: String,
    status: Label,
    last: Label,
    alert: CheckButton,
    edited: std::rc::Rc<std::cell::Cell<bool>>,
    history: Button,
}

pub struct Monitor {
    pub button: Button,
    panel: Popover,
    web: Button,
    summary: Label,
    capacity: Label,
    stack: gtk::Stack,
    streams: streams::Streams,
    recording: bool,
    schedule: Option<std::rc::Rc<schedule::Controls>>,
    health: Option<std::rc::Rc<health::Health>>,
    alerts: Option<std::rc::Rc<alerts::Alerts>>,
    quiet: bool,
    hours: AlertHours,
    rows: Vec<Row>,
    pause: Option<std::rc::Rc<pause::Controls>>,
    changes: Receiver<Report>,
    report: Report,
}

const REPORT_LIFETIME: Duration = Duration::from_secs(3);

struct Report {
    received: Instant,
    snapshot: Option<Snapshot>,
    ticks: Vec<u64>,
    motion: Option<MotionStatus>,
}

impl Report {
    fn motion_paused(&self) -> bool {
        self.motion.is_some_and(|s| s.mode != MotionMode::Running)
    }

    fn refresh(&mut self, incoming: Option<Self>, now: Instant) -> bool {
        let changed = incoming.is_some();
        if let Some(next) = incoming {
            *self = next;
        }
        // A pending send can wait behind a full queue while GTK is busy.
        // Never restart the freshness period when the UI eventually reads it.
        if now.saturating_duration_since(self.received) >= REPORT_LIFETIME {
            self.snapshot = None;
            self.motion = None;
            return true;
        }
        changed
    }
}

fn field(text: &str, width: i32) -> Label {
    let label = label(text, "status-field");
    label.set_xalign(0.);
    label.set_width_chars(width);
    label.set_max_width_chars(width);
    label.set_ellipsize(gtk::pango::EllipsizeMode::End);
    label
}

fn panel_scroll(panel: &Popover, limit: i32) -> gtk::ScrolledWindow {
    let scroll = gtk::ScrolledWindow::new(gtk::Adjustment::NONE, gtk::Adjustment::NONE);
    scroll.set_policy(gtk::PolicyType::Never, gtk::PolicyType::Automatic);
    scroll.set_propagate_natural_height(true);
    scroll.set_max_content_height(limit);
    // GTK sizes the whole popover to its tallest page. Below the usual
    // 600 px, leave space for the arrow as well so the popover stays
    // under its button instead of moving partly off the left edge.
    let area = scroll.downgrade();
    panel.connect_map(move |panel| {
        if let (Some(area), Some(window)) = (area.upgrade(), panel.toplevel()) {
            let height = window.allocated_height();
            let cap = if height < 600 {
                (limit - (600 - height) - 16).max(160)
            } else {
                limit
            };
            area.set_max_content_height(cap);
        }
    });
    scroll
}

fn style(widget: &impl IsA<gtk::Widget>, name: &str, on: bool) {
    let c = widget.style_context();
    if on {
        c.add_class(name)
    } else {
        c.remove_class(name)
    }
}

fn now() -> u64 {
    wall_time().as_secs()
}

fn wall_time() -> Duration {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
}

fn detection(status: Option<&CameraStatus>) -> Option<u64> {
    status.filter(|s| s.state == State::Watching)?.last_motion
}

fn timestamp(status: Option<&CameraStatus>, now: u64) -> String {
    status
        .and_then(|s| s.last_motion)
        .filter(|&t| t <= now)
        .and_then(|t| glib::DateTime::from_unix_local(i64::try_from(t).ok()?).ok())
        .and_then(|local| {
            let today = glib::DateTime::now_local().ok()?;
            let same_day =
                today.year() == local.year() && today.day_of_year() == local.day_of_year();
            local
                .format(if same_day { "%H:%M:%S" } else { "%b %d" })
                .ok()
                .map(|s| s.to_string())
        })
        .unwrap_or_else(|| "—".to_owned())
}

fn amount(bytes: u64) -> String {
    let mib = bytes as f64 / 1_048_576.;
    if mib >= 1_048_576. {
        format!("{:.1} TiB", mib / 1_048_576.)
    } else if mib >= 1024. {
        format!("{:.1} GiB", mib / 1024.)
    } else if bytes == 0 {
        "0 MiB".into()
    } else if mib < 1. {
        "<1 MiB".into()
    } else {
        format!("{mib:.0} MiB")
    }
}

fn storage_warning(storage: Option<Storage>) -> Option<&'static str> {
    let s = storage?;
    if s.stale {
        return Some("Storage check delayed");
    }
    match (
        s.used_bytes >= s.budget_bytes,
        s.available_bytes < RECORDING_RESERVE_BYTES,
    ) {
        (true, true) => Some("Budget reached and disk space low"),
        (true, false) => Some("Recording budget reached"),
        (false, true) => Some("Disk space below the recording reserve"),
        (false, false) => None,
    }
}

fn storage_text(storage: Option<Storage>) -> String {
    match storage {
        None => "No disk usage report from the recorder".into(),
        Some(s) if s.stale => "Check the recording disk. Clip saving may be delayed.".into(),
        Some(s) => format!(
            "{} of {} used    /    {} free on disk",
            amount(s.used_bytes),
            amount(s.budget_bytes),
            amount(s.available_bytes)
        ),
    }
}

impl Monitor {
    pub fn new(path: &Path, cfg: &Config, samples: bool) -> Self {
        let recording = !samples && cfg.store.is_some();
        let has_motion = cfg.any_motion();
        let button = if recording {
            button("bell", "", "Recorder and alerts  (A)    /    Cameras  (I)")
        } else {
            button("camera", "", "Camera details  (I)")
        };
        let panel = Popover::new(Some(&button));
        // GtkPopover can consume Escape before the main window sees it.
        // Release the input grab now, before the next camera shortcut.
        panel.connect_key_press_event(|panel, event| {
            if event.keyval() == gtk::gdk::keys::constants::Escape {
                panel.hide();
                glib::Propagation::Stop
            } else {
                glib::Propagation::Proceed
            }
        });
        class(&panel, "activity");
        panel.set_position(gtk::PositionType::Bottom);
        let body = col(10);
        body.set_border_width(16);
        panel.add(&body);
        let heading = row(6);
        let stack = gtk::Stack::new();
        let content = col(9);
        let streams = streams::Streams::new(path, cfg, samples, &panel);
        let alerts = (recording && has_motion).then(|| alerts::Alerts::new(cfg));
        if recording {
            stack.add_named(&content, "recorder");
            if let Some(a) = &alerts {
                stack.add_named(&a.view, "alerts");
            }
            for (name, icon, text, tip) in [
                ("recorder", "bell", "Recorder", "Recorder and alerts  (A)"),
                (
                    "alerts",
                    "pulse",
                    "Alerts",
                    "Recent highlights on this wall",
                ),
                ("streams", "camera", "Cameras", "Live stream details  (I)"),
            ] {
                if name == "alerts" && alerts.is_none() {
                    continue;
                }
                let tab = crate::widgets::button(icon, text, tip);
                tab.set_can_focus(true);
                heading.add(&tab);
                let weak = stack.downgrade();
                tab.connect_clicked(move |_| {
                    if let Some(stack) = weak.upgrade() {
                        stack.set_visible_child_name(name);
                    }
                });
                active(&tab, name == "recorder");
                stack.connect_visible_child_name_notify(move |stack| {
                    active(&tab, stack.visible_child_name().as_deref() == Some(name));
                });
            }
        } else {
            heading.add(&label(
                if samples {
                    "Sample playback"
                } else {
                    "Cameras"
                },
                "heading",
            ));
        }
        stack.add_named(&streams.view, "streams");
        spacer(&heading);
        let web = crate::widgets::button(
            "globe",
            "Web access",
            "Manage accounts and start local browser access  (W)",
        );
        web.set_can_focus(true);
        if !samples {
            heading.add(&web);
        }
        let close = button_close();
        heading.add(&close);
        body.add(&heading);
        body.pack_start(&stack, true, true, 0);
        let summary = label("Checking recorder…", "dim");
        summary.set_xalign(0.);
        let overview = row(6);
        let details = col(9);
        details.add(&summary);
        let capacity = label("Checking storage…", "dim");
        capacity.set_xalign(0.);
        capacity.set_tooltip_text(Some(
            "Indexed recordings against the configured limit and free space on the recording disk.",
        ));
        details.add(&capacity);
        overview.pack_start(&details, true, true, 0);
        let health = recording.then(|| health::Health::new(cfg, &stack, &overview));
        content.add(&overview);
        let columns = row(12);
        columns.pack_start(&field("Camera", 17), true, true, 0);
        columns.add(&field("Status", 14));
        if has_motion {
            columns.add(&field("Last motion", 12));
            columns.add(&field("Alert", 5));
        }
        columns.add(&field("Clips", 5));
        class(&columns, "status-head");
        content.add(&columns);
        let list = col(0);
        let scroll = panel_scroll(&panel, if has_motion { 320 } else { 390 });
        scroll.add(&list);
        content.pack_start(&scroll, true, true, 0);
        let mut rows = Vec::new();
        for cam in &cfg.camera {
            let line = row(12);
            class(&line, "status-row");
            let name = field(&cam.name, 17);
            name.set_tooltip_text(Some(&cam.name));
            line.pack_start(&name, true, true, 0);
            let status = field("—", 14);
            line.add(&status);
            let last = field("—", 12);
            let alert = CheckButton::new();
            let edited = std::rc::Rc::new(std::cell::Cell::new(false));
            if let Some(alerts) = &alerts {
                let index = rows.len();
                let weak = std::rc::Rc::downgrade(alerts);
                let touched = edited.clone();
                alert.connect_toggled(move |_| {
                    touched.set(true);
                    if let Some(alerts) = weak.upgrade() {
                        alerts.alert_changed(index);
                    }
                });
            }
            if has_motion {
                line.add(&last);
                alert.set_tooltip_text(Some(&format!("Highlight motion on {}", cam.name)));
                alert.set_halign(Align::Center);
                let cell = col(0);
                cell.set_width_request(42);
                if cfg.is_motion(&cam.id) {
                    cell.add(&alert);
                } else {
                    // Keep the hidden preference so switching back to motion
                    // restores the operator's previous alert selection.
                    let inactive = label("—", "dim");
                    inactive.set_tooltip_text(Some("Continuous recording has no motion alerts."));
                    cell.add(&inactive);
                }
                line.add(&cell);
            }
            let history = crate::widgets::button("events", "", &format!("Review {}", cam.name));
            history.set_can_focus(true);
            class(&history, "history-link");
            line.add(&history);
            list.add(&line);
            let file = zones::camera_path_resolved(path, cam);
            let key = file
                .file_stem()
                .unwrap_or_default()
                .to_string_lossy()
                .into_owned();
            rows.push(Row {
                key,
                status,
                last,
                alert,
                edited,
                history,
            });
        }
        let schedule = alerts.as_ref().map(|a| {
            let controls = std::rc::Rc::new(schedule::Controls::new(&content));
            a.desktop.bind_schedule(&controls);
            controls
        });
        body.show_all();
        let weak = panel.downgrade();
        let tabs = stack.downgrade();
        button.connect_clicked(move |_| {
            if let Some(p) = weak.upgrade() {
                if let Some(tabs) = tabs.upgrade() {
                    tabs.set_visible_child_name(if recording { "recorder" } else { "streams" });
                }
                p.popup()
            }
        });
        let weak = panel.downgrade();
        close.connect_clicked(move |_| {
            if let Some(p) = weak.upgrade() {
                p.hide()
            }
        });

        let (send, changes) = mpsc::sync_channel(1);
        if recording {
            let path = path.to_owned();
            let config = cfg.clone();
            let _ = std::thread::Builder::new()
                .name("wall-status".into())
                .spawn(move || {
                    let Ok(addr) = Address::from_resolved(&path, &config) else {
                        return;
                    };
                    loop {
                        let (snapshot, ticks, motion) = addr
                            .wall_observation()
                            .map(|report| (Some(report.snapshot), report.ticks, report.motion))
                            .unwrap_or_default();
                        let report = Report {
                            received: Instant::now(),
                            snapshot,
                            ticks,
                            motion,
                        };
                        if send.send(report).is_err() {
                            break;
                        }
                        std::thread::sleep(Duration::from_millis(900));
                    }
                });
        }
        Self {
            button,
            panel,
            web,
            summary,
            capacity,
            stack,
            streams,
            recording,
            schedule,
            alerts,
            health,
            quiet: false,
            hours: AlertHours::default(),
            rows,
            pause: (recording && has_motion).then(|| pause::Controls::new(cfg)),
            changes,
            report: Report {
                received: Instant::now(),
                snapshot: None,
                ticks: Vec::new(),
                motion: None,
            },
        }
    }

    pub fn pause_bar(&self) -> Option<gtk::Box> {
        self.pause.as_ref().map(|ui| ui.bar.clone())
    }

    pub fn connect_web(&self, open: impl Fn() + 'static) {
        let panel = self.panel.downgrade();
        self.web.connect_clicked(move |_| {
            if let Some(panel) = panel.upgrade() {
                panel.hide();
            }
            open();
        });
    }

    pub fn connect_view(&self, open: impl Fn(usize) + 'static) {
        self.streams.connect_view(&self.panel, open);
    }
    pub fn show(&self, cameras: bool) {
        if cameras || !self.recording {
            self.streams.view.set_visible_child_name("streams");
        }
        self.stack
            .set_visible_child_name(if cameras || !self.recording {
                "streams"
            } else {
                "recorder"
            });
        self.panel.popup();
    }
    pub fn visible(&self) -> bool {
        self.panel.is_visible()
    }
    pub fn close(&self) {
        // Release the grab immediately. During a popdown animation the next
        // camera shortcut can otherwise be swallowed for several frames.
        self.panel.hide();
    }
    pub fn connect_history(&self, open: impl Fn(usize, Option<i64>) + 'static) {
        let open = std::rc::Rc::new(open);
        if let Some(alerts) = &self.alerts {
            let panel = self.panel.downgrade();
            let open = open.clone();
            let button = self.button.downgrade();
            alerts.connect(move |i, at| {
                // A desktop click may arrive while a modal dialog or an
                // editor owns the wall. Never displace an unfinished edit.
                let Some(button) = button.upgrade() else {
                    return;
                };
                if !button.is_sensitive()
                    || crate::desktop_io::closing()
                    || gtk::Window::list_toplevels().iter().any(|w| {
                        w.is_visible()
                            && w.downcast_ref::<gtk::Window>()
                                .is_some_and(|w| w.is_modal())
                    })
                {
                    return;
                }
                if let Some(window) = button
                    .toplevel()
                    .and_then(|w| w.downcast::<gtk::Window>().ok())
                {
                    window.deiconify();
                    window.present();
                }
                if let Some(panel) = panel.upgrade() {
                    panel.hide();
                    open(i, Some(at));
                }
            });
        }
        for (i, row) in self.rows.iter().enumerate() {
            let panel = self.panel.downgrade();
            let open = open.clone();
            row.history.connect_clicked(move |_| {
                if let Some(panel) = panel.upgrade() {
                    panel.hide();
                    open(i, None);
                }
            });
        }
    }
    // Only displayed streams can be deselected. Keep absent keys in their
    // original positions so opening a shorter profile does not cause a write.
    pub fn enabled(&self, previous: &[String]) -> Vec<String> {
        let mut keys = previous.to_vec();
        for row in &self.rows {
            if !row.alert.is_active() {
                keys.retain(|key| key != &row.key);
            } else if !keys.contains(&row.key) {
                keys.push(row.key.clone());
            }
        }
        keys
    }
    pub fn alert_hours(&self) -> Option<AlertHours> {
        self.schedule.as_deref().map(schedule::Controls::hours)
    }
    pub fn take_edits(&self) -> (Vec<String>, bool) {
        let alerts = self
            .rows
            .iter()
            .filter(|r| r.edited.take())
            .map(|r| r.key.clone())
            .collect();
        (
            alerts,
            self.schedule
                .as_deref()
                .is_some_and(schedule::Controls::take_edit),
        )
    }
    pub fn take_notification_edits(&self) -> NotificationEdits {
        self.alerts
            .as_ref()
            .map(|a| a.desktop.take_edits())
            .unwrap_or_default()
    }
    pub fn notifications(&self) -> Option<Notifications> {
        self.alerts.as_ref().map(|a| a.desktop.options())
    }
    pub fn restore(
        &self,
        keys: &[String],
        hours: Option<AlertHours>,
        notifications: Notifications,
    ) {
        if let Some(a) = &self.alerts {
            a.desktop.restore(notifications);
        }
        for r in &self.rows {
            r.alert.set_active(keys.contains(&r.key));
        }
        if let (Some(controls), Some(hours)) = (&self.schedule, hours) {
            controls.restore(hours);
        }
    }
    pub fn tick(&mut self, wall: &Wall) {
        self.streams.tick(wall);
        if !self.recording {
            return;
        }
        let wall_clock = wall_time();
        let now = wall_clock.as_secs();
        let hours = self.alert_hours().unwrap_or_default();
        let paused = self.alerts.as_ref().is_some_and(|a| a.tick(wall_clock));
        let quiet = paused || !hours.allows(now);
        if let Some(a) = &self.alerts {
            a.desktop.tick(now, quiet);
        }
        if let Some(controls) = &self.schedule {
            if self.panel.is_visible() {
                controls.update(hours, quiet, paused);
            }
        }
        // A boundary can fall between recorder snapshots.
        let crossed = self.quiet != quiet;
        if let Some(alerts) = &self.alerts {
            alerts.schedule_changed(self.hours, hours, now);
        }
        self.hours = hours;
        self.quiet = quiet;
        let clock = Instant::now();
        let refresh = self.report.refresh(self.changes.try_recv().ok(), clock) || crossed;
        let snapshot = self.report.snapshot.as_ref();
        if refresh {
            if let Some(ui) = &self.pause {
                ui.observe(self.report.motion, self.report.received);
            }
            if let Some(health) = &self.health {
                health.observe(snapshot, now);
            }
        }
        let mut active = 0;
        let mut flagged = false;
        for (i, row) in self.rows.iter().enumerate() {
            let status = snapshot.and_then(|s| s.cameras.get(i));
            let problem = status.and_then(health::Problem::camera);
            let healthy = status.is_some() && problem.is_none();
            active += usize::from(healthy);
            let lit = self.alerts.as_ref().is_some_and(|a| {
                let at = detection(status);
                let enabled = !quiet && row.alert.is_active();
                a.observe(
                    i,
                    at,
                    now,
                    enabled,
                    &row.alert,
                    (self.report.ticks.get(i).copied(), clock),
                )
            });
            flagged |= lit;
            wall.highlight(i, lit);
            style(&row.last, "signal", lit);
            if !refresh {
                continue;
            }
            row.status.set_text(match (problem, status) {
                (Some(problem), _) => problem.label(),
                (_, Some(s)) if s.state == State::Watching && self.report.motion_paused() => {
                    "Paused"
                }
                (_, Some(s)) if s.state == State::Watching => "Watching",
                (_, Some(_)) => "Recording",
                (_, None) => "Unknown",
            });
            row.last.set_text(&timestamp(status, now));
            style(&row.status, "signal", !healthy && status.is_some());
            style(&row.status, "healthy", healthy);
        }
        let total = self.rows.len();
        let storage = snapshot.and_then(|s| s.storage);
        let warning = storage_warning(storage);
        // Checkbox changes and the eight-second expiry take effect on
        // this heartbeat, without reformatting unchanged recorder details.
        style(&self.button, "signal", flagged);
        style(
            &self.button,
            "attention",
            (active < total || warning.is_some()) && !flagged,
        );
        if !refresh {
            return;
        }
        let detail = if let Some(s) = snapshot {
            let mut text =
                warning.map_or_else(|| format!("{active} of {total} ready"), str::to_owned);
            if self.report.motion_paused() {
                text.push_str("   /   Motion paused");
            }
            if s.pending > 0 {
                let unit = if s.pending == 1 { "clip" } else { "clips" };
                text.push_str(&format!("   /   {} {unit} pending", s.pending));
            }
            text
        } else {
            "Recorder unavailable. Live video works independently.".into()
        };
        self.summary.set_text(&detail);
        style(&self.summary, "signal", warning.is_some());
        self.capacity.set_text(&storage_text(storage));
        let mute = if quiet {
            "\nWall alerts quiet. Recording is unaffected."
        } else {
            ""
        };
        self.button.set_tooltip_text(Some(&format!(
            "Recorder and alerts  (A)    /    Cameras  (I)\n{detail}{mute}"
        )));
    }
}

fn button_close() -> Button {
    let b = button("close", "", "Close status  (Esc)");
    b.set_can_focus(true);
    b
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn time_in_the_queue_counts_towards_recorder_expiry() {
        let start = Instant::now();
        let report = |received| Report {
            received,
            ticks: Vec::new(),
            motion: Some(MotionStatus {
                revision: [1; 16],
                mode: MotionMode::Paused,
            }),
            snapshot: Some(Snapshot {
                cameras: Vec::new(),
                pending: 1,
                storage: None,
                paused: None,
            }),
        };
        let mut cached = report(start);
        let late = start + Duration::from_secs(4);
        assert!(cached.refresh(Some(report(start)), late));
        assert!(cached.snapshot.is_none());
        assert!(cached.motion.is_none());
        assert!(cached.refresh(Some(report(late)), late));
        assert!(!cached.refresh(None, late + Duration::from_secs(2)));
        assert!(cached.snapshot.is_some());
        assert!(cached.motion_paused());
        assert!(cached.refresh(None, late + Duration::from_secs(3)));
        assert!(cached.snapshot.is_none());
        assert!(cached.motion.is_none());
    }

    #[test]
    fn storage_warnings_distinguish_limits_and_stale_reports() {
        let mut s = Storage {
            used_bytes: 39,
            budget_bytes: 40,
            available_bytes: RECORDING_RESERVE_BYTES,
            stale: false,
        };
        assert_eq!(storage_warning(None), None);
        assert_eq!(storage_warning(Some(s)), None);
        s.used_bytes += 1;
        assert_eq!(storage_warning(Some(s)), Some("Recording budget reached"));
        s.available_bytes -= 1;
        assert_eq!(
            storage_warning(Some(s)),
            Some("Budget reached and disk space low")
        );
        s.used_bytes = 0;
        assert!(storage_warning(Some(s)).unwrap().contains("reserve"));
        s.stale = true;
        assert_eq!(storage_warning(Some(s)), Some("Storage check delayed"));
        assert!(storage_text(Some(s)).contains("Check the recording disk"));
    }

    #[test]
    fn storage_distinguishes_zero_stale_and_unavailable() {
        let mut s = Storage {
            used_bytes: 0,
            budget_bytes: 30 << 30,
            available_bytes: 2 << 40,
            stale: false,
        };
        assert_eq!(
            storage_text(Some(s)),
            "0 MiB of 30.0 GiB used    /    2.0 TiB free on disk"
        );
        s.stale = true;
        assert!(!storage_text(Some(s)).contains("GiB"));
        assert_ne!(storage_text(None), storage_text(Some(s)));
        assert_eq!(amount(1024), "<1 MiB");
    }

    #[test]
    fn stale_future_or_disconnected_hits_never_light_the_wall() {
        let mut status = CameraStatus {
            state: State::Watching,
            last_motion: Some(50),
            invalid_zones: false,
        };
        let mut history = history::History::new(1);
        let mut recent = |status, now| {
            history.observe_report(0, detection(status), now, true, None, Instant::now())
        };
        assert!(!recent(None, 50));
        assert!(!recent(Some(&status), 49));
        assert!(recent(Some(&status), 57));
        assert!(!recent(Some(&status), 58));
        status.state = State::Retry;
        assert_eq!(detection(Some(&status)), None);
    }

    #[test]
    fn starting_a_local_alert_period_does_not_replay_quiet_motion() {
        let hours = AlertHours::from(toml::Value::String("22:00-07:00".into()));
        let start = glib::DateTime::from_local(2025, 1, 14, 22, 0, 0.)
            .unwrap()
            .to_unix() as u64;
        let end = glib::DateTime::from_local(2025, 1, 15, 7, 0, 0.)
            .unwrap()
            .to_unix() as u64;
        let mut status = CameraStatus {
            state: State::Watching,
            last_motion: Some(start - 1),
            invalid_zones: false,
        };
        let mut manual = history::History::new(1);
        let edit = start - 10;
        manual.schedule_changed(hours, AlertHours::default(), edit);
        assert!(!manual.observe_report(0, Some(edit - 1), edit, true, None, Instant::now()));
        assert!(!manual.observe_report(0, Some(edit), edit + 1, true, None, Instant::now()));
        assert!(manual.entries.is_empty());
        assert!(manual.observe_report(0, Some(edit + 1), edit + 1, true, None, Instant::now()));
        let mut delayed = history::History::new(1);
        delayed.schedule_changed(hours, AlertHours::default(), start + 1);
        assert!(!delayed.observe_report(0, Some(start - 1), start + 2, true, None, Instant::now()));
        assert!(delayed.observe_report(0, Some(start), start + 2, true, None, Instant::now()));
        let mut automatic = history::History::new(1);
        automatic.schedule_changed(hours, hours, start);
        assert!(automatic.observe_report(0, Some(start), start, true, None, Instant::now()));
        assert!(!hours.allows(start - 1));
        assert!(hours.allows(start));
        assert!(!automatic.observe_report(
            0,
            detection(Some(&status)),
            start,
            true,
            None,
            Instant::now()
        ));
        status.last_motion = Some(start);
        assert!(automatic.observe_report(
            0,
            detection(Some(&status)),
            start + 7,
            true,
            None,
            Instant::now()
        ));
        assert!(hours.allows(end - 1));
        assert!(!hours.allows(end));
    }
}
