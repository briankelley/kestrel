//! Read-only recorder health. No camera connections, media scans, popup alerts
//! or external notification service. The wall remains usable without a recorder.
use crate::{wall::Wall, widgets::*};
use gtk::{prelude::*, Align, Button, CheckButton, Label, Popover};
use kestrel_wall::{
    activity::{Address, CameraStatus, Snapshot, State, Storage},
    model::Config,
    zones,
};
use std::{
    path::Path,
    sync::mpsc::{self, Receiver},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

mod schedule;
mod streams;
pub(crate) use schedule::AlertHours;

struct Row {
    key: String,
    status: Label,
    last: Label,
    alert: CheckButton,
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
    schedule: Option<schedule::Controls>,
    quiet: bool,
    rows: Vec<Row>,
    changes: Receiver<Option<Snapshot>>,
    snapshot: Option<Snapshot>,
    last_update: std::time::Instant,
}

fn field(text: &str, width: i32) -> Label {
    let label = label(text, "status-field");
    label.set_xalign(0.);
    label.set_width_chars(width);
    label.set_max_width_chars(width);
    label.set_ellipsize(gtk::pango::EllipsizeMode::End);
    label
}

fn style(widget: &impl IsA<gtk::Widget>, name: &str, on: bool) {
    let c = widget.style_context();
    if on {
        c.add_class(name)
    } else {
        c.remove_class(name)
    }
}

fn description(status: Option<&CameraStatus>) -> &'static str {
    match status.map(|s| s.state) {
        Some(State::Denied) => "Login failed",
        Some(State::Stalled) => "No frames",
        Some(State::Retry) => "Reconnecting",
        Some(State::Connecting) => "Connecting",
        Some(_) if status.is_some_and(|s| s.invalid_zones) => "Check zones",
        Some(State::Watching) => "Watching",
        Some(State::Recording) => "Recording",
        None => "Unknown",
    }
}

fn recent(status: Option<&CameraStatus>, now: u64, hours: AlertHours) -> bool {
    let Some(s) = status else { return false };
    s.state == State::Watching
        && s.last_motion.is_some_and(|t| {
            // When alerts resume, don't replay motion from quiet hours.
            now.checked_sub(t).is_some_and(|age| age < 8) && hours.allows(t)
        })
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
fn storage_text(storage: Option<Storage>) -> String {
    match storage {
        None => "No disk usage report from the recorder".into(),
        Some(s) if s.stale => "Waiting for current storage figures…".into(),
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
        let streams = streams::Streams::new(cfg, samples);
        if recording {
            stack.add_named(&content, "recorder");
            for (name, icon, text, tip) in [
                ("recorder", "bell", "Recorder", "Recorder and alerts  (A)"),
                ("streams", "camera", "Cameras", "Live stream details  (I)"),
            ] {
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
        let web = crate::widgets::button("globe", "Web access", "Manage local web accounts  (W)");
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
        content.add(&summary);
        let capacity = label("Checking storage…", "dim");
        capacity.set_xalign(0.);
        capacity.set_tooltip_text(Some(
            "Indexed recordings against the configured limit and free space on the recording disk.",
        ));
        content.add(&capacity);
        let columns = row(12);
        columns.pack_start(&field("Camera", 17), true, true, 0);
        columns.add(&field("Status", 14));
        if cfg.motion_only {
            columns.add(&field("Last motion", 12));
            columns.add(&field("Alert", 5));
        }
        columns.add(&field("Clips", 5));
        class(&columns, "status-head");
        content.add(&columns);
        let list = col(0);
        let scroll = gtk::ScrolledWindow::new(None::<&gtk::Adjustment>, None::<&gtk::Adjustment>);
        scroll.set_policy(gtk::PolicyType::Never, gtk::PolicyType::Automatic);
        scroll.set_propagate_natural_height(true);
        scroll.set_max_content_height(if cfg.motion_only { 320 } else { 390 });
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
            if cfg.motion_only {
                line.add(&last);
                alert.set_tooltip_text(Some(&format!("Highlight motion on {}", cam.name)));
                alert.set_halign(Align::Center);
                let cell = col(0);
                cell.set_width_request(42);
                cell.add(&alert);
                line.add(&cell);
            }
            let history = crate::widgets::button("events", "", &format!("Review {}", cam.name));
            history.set_can_focus(true);
            class(&history, "history-link");
            line.add(&history);
            list.add(&line);
            let file = zones::camera_path(path, cam);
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
                history,
            });
        }
        let schedule = (recording && cfg.motion_only).then(|| schedule::Controls::new(&content));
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
        if let Some(addr) = recording.then(|| Address::new(path, cfg).ok()).flatten() {
            let _ = std::thread::Builder::new()
                .name("wall-status".into())
                .spawn(move || loop {
                    let observation = addr.desktop_snapshot().ok();
                    if send.send(observation).is_err() {
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(900));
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
            quiet: false,
            rows,
            changes,
            snapshot: None,
            last_update: std::time::Instant::now(),
        }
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
    pub fn connect_history(&self, open: impl Fn(usize) + 'static) {
        let open = std::rc::Rc::new(open);
        for (i, row) in self.rows.iter().enumerate() {
            let panel = self.panel.downgrade();
            let open = open.clone();
            row.history.connect_clicked(move |_| {
                if let Some(panel) = panel.upgrade() {
                    panel.hide();
                    open(i);
                }
            });
        }
    }
    pub fn enabled(&self) -> Vec<String> {
        self.rows
            .iter()
            .filter(|r| r.alert.is_active())
            .map(|r| r.key.clone())
            .collect()
    }
    pub fn alert_hours(&self) -> Option<AlertHours> {
        self.schedule.as_ref().map(schedule::Controls::hours)
    }
    pub fn restore(&self, keys: &[String], hours: AlertHours) {
        for r in &self.rows {
            r.alert.set_active(keys.contains(&r.key));
        }
        if let Some(controls) = &self.schedule {
            controls.restore(hours);
        }
    }
    pub fn tick(&mut self, wall: &Wall) {
        self.streams.tick(wall);
        if !self.recording {
            return;
        }
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        let hours = self.alert_hours().unwrap_or_default();
        let quiet = !hours.allows(now);
        if let Some(controls) = &self.schedule {
            if self.panel.is_visible() {
                controls.update(hours, quiet);
            }
        }
        // A boundary can fall between recorder snapshots.
        let crossed = self.quiet != quiet;
        self.quiet = quiet;
        if let Ok(snapshot) = self.changes.try_recv() {
            self.snapshot = snapshot;
            self.last_update = std::time::Instant::now();
        } else if self.last_update.elapsed() > Duration::from_secs(3) {
            self.snapshot = None;
        } else if !crossed {
            return;
        }
        let snapshot = self.snapshot.as_ref();
        let mut active = 0;
        let mut flagged = false;
        for (i, row) in self.rows.iter().enumerate() {
            let status = snapshot.and_then(|s| s.cameras.get(i));
            let healthy = status.is_some_and(|s| {
                matches!(s.state, State::Watching | State::Recording) && !s.invalid_zones
            });
            active += usize::from(healthy);
            let lit = !quiet && row.alert.is_active() && recent(status, now, hours);
            flagged |= lit;
            wall.highlight(i, lit);
            row.status.set_text(description(status));
            row.last.set_text(&timestamp(status, now));
            style(&row.last, "signal", lit);
            style(&row.status, "signal", !healthy && status.is_some());
            style(&row.status, "healthy", healthy);
        }
        let total = self.rows.len();
        let detail = if let Some(s) = snapshot {
            let mut text = format!("{active} of {total} ready");
            if s.pending == 1 {
                text.push_str("   /   Saving 1 clip");
            } else if s.pending > 0 {
                text.push_str(&format!("   /   Saving {} clips", s.pending));
            }
            text
        } else {
            "Recorder unavailable. Live video works independently.".into()
        };
        self.summary.set_text(&detail);
        self.capacity
            .set_text(&storage_text(snapshot.and_then(|s| s.storage)));
        style(&self.button, "signal", flagged);
        style(&self.button, "attention", active < total && !flagged);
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
        let hours = AlertHours::default();
        assert!(!recent(None, 50, hours));
        assert!(!recent(Some(&status), 49, hours));
        assert!(recent(Some(&status), 57, hours));
        assert!(!recent(Some(&status), 58, hours));
        status.state = State::Retry;
        assert!(!recent(Some(&status), 50, hours));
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
        assert!(!hours.allows(start - 1));
        assert!(hours.allows(start));
        assert!(!recent(Some(&status), start, hours));
        status.last_motion = Some(start);
        assert!(recent(Some(&status), start + 7, hours));
        assert!(hours.allows(end - 1));
        assert!(!hours.allows(end));
    }
}
