//! Read-only recorder health. No camera connections, media scans, popup alerts
//! or external notification service. The wall remains usable without a recorder.
use crate::{wall::Wall, widgets::*};
use gtk::{prelude::*, Align, Button, CheckButton, Label, Popover};
use kestrel_wall::{
    activity::{Address, CameraStatus, Snapshot, State},
    model::Config,
    zones,
};
use std::{
    path::Path,
    sync::mpsc::{self, Receiver},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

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
    summary: Label,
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

fn recent(status: Option<&CameraStatus>, now: u64) -> bool {
    let Some(s) = status else { return false };
    s.state == State::Watching
        && s.last_motion
            .and_then(|t| now.checked_sub(t))
            .is_some_and(|age| age < 8)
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

impl Monitor {
    pub fn new(path: &Path, cfg: &Config) -> Self {
        let button = button("bell", "", "Recorder status and motion alerts  (A)");
        let panel = Popover::new(Some(&button));
        class(&panel, "activity");
        panel.set_position(gtk::PositionType::Bottom);
        let content = col(12);
        content.set_border_width(18);
        panel.add(&content);
        let heading = row(10);
        heading.add(&label("Recorder", "heading"));
        spacer(&heading);
        let close = button_close();
        heading.add(&close);
        content.add(&heading);
        let summary = label("Checking recorder…", "dim");
        summary.set_xalign(0.);
        content.add(&summary);
        let columns = row(12);
        columns.add(&field("Camera", 17));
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
        scroll.set_max_content_height(390);
        scroll.add(&list);
        content.pack_start(&scroll, true, true, 0);
        let mut rows = Vec::new();
        for cam in &cfg.camera {
            let line = row(12);
            class(&line, "status-row");
            let name = field(&cam.name, 17);
            name.set_tooltip_text(Some(&cam.name));
            line.add(&name);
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
        if cfg.motion_only {
            let footer = label(
                "Alerts highlight camera labels for 8 seconds on this wall.",
                "dim",
            );
            footer.set_xalign(0.);
            content.add(&footer);
        }
        content.show_all();
        let weak = panel.downgrade();
        button.connect_clicked(move |_| {
            if let Some(p) = weak.upgrade() {
                p.popup()
            }
        });
        let weak = panel.downgrade();
        close.connect_clicked(move |_| {
            if let Some(p) = weak.upgrade() {
                p.popdown()
            }
        });

        let (send, changes) = mpsc::sync_channel(1);
        if let Ok(addr) = Address::new(path, cfg) {
            let _ = std::thread::Builder::new()
                .name("wall-status".into())
                .spawn(move || loop {
                    let observation = addr.snapshot().ok();
                    if send.send(observation).is_err() {
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(900));
                });
        }
        Self {
            button,
            panel,
            summary,
            rows,
            changes,
            snapshot: None,
            last_update: std::time::Instant::now(),
        }
    }

    pub fn visible(&self) -> bool {
        self.panel.is_visible()
    }
    pub fn close(&self) {
        self.panel.popdown();
    }
    pub fn connect_history(&self, open: impl Fn(usize) + 'static) {
        let open = std::rc::Rc::new(open);
        for (i, row) in self.rows.iter().enumerate() {
            let panel = self.panel.downgrade();
            let open = open.clone();
            row.history.connect_clicked(move |_| {
                if let Some(panel) = panel.upgrade() {
                    panel.popdown();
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
    pub fn restore(&self, keys: &[String]) {
        for r in &self.rows {
            r.alert.set_active(keys.contains(&r.key));
        }
    }
    pub fn tick(&mut self, wall: &Wall) {
        if let Ok(snapshot) = self.changes.try_recv() {
            self.snapshot = snapshot;
            self.last_update = std::time::Instant::now();
        } else if self.last_update.elapsed() > Duration::from_secs(3) {
            self.snapshot = None;
        } else {
            return;
        }
        let snapshot = self.snapshot.as_ref();
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        let mut active = 0;
        let mut flagged = false;
        for (i, row) in self.rows.iter().enumerate() {
            let status = snapshot.and_then(|s| s.cameras.get(i));
            let healthy = status.is_some_and(|s| {
                matches!(s.state, State::Watching | State::Recording) && !s.invalid_zones
            });
            active += usize::from(healthy);
            let lit = recent(status, now) && row.alert.is_active();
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
        style(&self.button, "signal", flagged);
        style(&self.button, "attention", active < total && !flagged);
        self.button
            .set_tooltip_text(Some(&format!("Recorder and alerts  (A)\n{detail}")));
    }
}

fn button_close() -> Button {
    let b = button("close", "", "Close recorder status  (Esc)");
    b.set_can_focus(true);
    b
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn stale_future_or_disconnected_hits_never_light_the_wall() {
        let mut status = CameraStatus {
            state: State::Watching,
            last_motion: Some(50),
            invalid_zones: false,
        };
        assert!(!recent(None, 50));
        assert!(!recent(Some(&status), 49));
        assert!(recent(Some(&status), 57));
        assert!(!recent(Some(&status), 58));
        status.state = State::Retry;
        assert!(!recent(Some(&status), 50));
    }
}
