//! Keep observations in the viewer only. Never infer ten separate camera
//! failures from a missing recorder report, or infer gaps in the archive.
use super::field;
use crate::widgets::*;
use gtk::{prelude::*, Align};
use kestrel_wall::{
    activity::{CameraStatus, Snapshot, State},
    model::Config,
};
use std::{cell::RefCell, collections::VecDeque, rc::Rc, time::Instant};

const LIMIT: usize = 60;
const SERVICES: [&str; 4] = ["Recorder", "Storage", "Storage", "Storage"];

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum Problem {
    Unavailable,
    Connecting,
    Retry,
    Report(&'static str),
}

impl Problem {
    pub fn camera(status: &CameraStatus) -> Option<Self> {
        Some(match status.state {
            State::Connecting => Self::Connecting,
            State::Retry => Self::Retry,
            State::Denied => Self::Report("Login failed"),
            State::Stalled => Self::Report("No frames"),
            _ if status.invalid_zones => Self::Report("Check zones"),
            State::Watching | State::Recording => return None,
        })
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Unavailable => "Status unavailable",
            Self::Connecting => "Connecting",
            Self::Retry => "Reconnecting",
            Self::Report(text) => text,
        }
    }

    fn grace(self) -> u64 {
        match self {
            Self::Unavailable => 3,
            Self::Connecting => 5,
            _ => 0,
        }
    }
}

#[derive(Clone, Copy)]
struct Issue {
    source: usize,
    reason: Problem,
    when: u64,
    started: Instant,
    visible: bool,
}

struct Log {
    active: Vec<Option<Issue>>,
    cleared: VecDeque<(Issue, u64)>,
}

impl Log {
    fn new(cameras: usize) -> Self {
        // Track delayed checks separately from confirmed disk faults.
        Self {
            active: vec![None; cameras + SERVICES.len()],
            cleared: VecDeque::new(),
        }
    }

    fn update(&mut self, slot: usize, reason: Option<Problem>, now: u64, clock: Instant) {
        let Some(reason) = reason else {
            if let Some(issue) = self.active[slot].take().filter(|i| i.visible) {
                self.cleared.push_front((issue, now));
                self.cleared.truncate(LIMIT);
            }
            return;
        };
        let issue = self.active[slot].get_or_insert(Issue {
            source: slot,
            reason,
            when: now,
            started: clock,
            visible: false,
        });
        // A reconnect attempt is part of the current incident. Keep the
        // concrete error while the camera is trying to connect again.
        if issue.reason != reason
            && (matches!(reason, Problem::Report(_)) || issue.reason == Problem::Connecting)
        {
            issue.reason = reason;
            issue.when = now;
        }
        issue.visible |=
            clock.saturating_duration_since(issue.started).as_secs() >= issue.reason.grace();
    }

    fn observe(&mut self, snapshot: Option<&Snapshot>, now: u64, clock: Instant) {
        let recorder = self.active.len() - SERVICES.len();
        self.update(
            recorder,
            snapshot.is_none().then_some(Problem::Unavailable),
            now,
            clock,
        );
        let Some(report) = snapshot else {
            // An outage is not evidence that a camera kept connecting.
            // Leave already confirmed incidents open until a healthy report.
            for issue in &mut self.active[..recorder] {
                if issue.is_some_and(|i| !i.visible && i.reason == Problem::Connecting) {
                    *issue = None;
                }
            }
            return;
        };
        for (i, camera) in report.cameras.iter().enumerate().take(recorder) {
            self.update(i, Problem::camera(camera), now, clock);
        }
        // An older recorder may not send disk statistics at all.
        if let Some(disk) = report.storage {
            self.update(
                recorder + 2,
                disk.stale.then_some(Problem::Report("Check delayed")),
                now,
                clock,
            );
            if disk.stale {
                return;
            }
            self.update(
                recorder + 1,
                (disk.used_bytes >= disk.budget_bytes).then_some(Problem::Report("Budget reached")),
                now,
                clock,
            );
            self.update(
                recorder + 3,
                (disk.available_bytes < kestrel_wall::RECORDING_RESERVE_BYTES)
                    .then_some(Problem::Report("Low disk space")),
                now,
                clock,
            );
        }
    }
}

fn clock(when: u64, format: &str) -> String {
    glib::DateTime::from_unix_local(when as i64)
        .and_then(|d| d.format(format))
        .map(|s| s.to_string())
        .unwrap_or_default()
}

pub(super) struct Health {
    view: gtk::Box,
    title: gtk::Label,
    names: Vec<String>,
    log: RefCell<Log>,
    list: gtk::Box,
}

impl Health {
    pub fn new(cfg: &Config, stack: &gtk::Stack, summary: &gtk::Box) -> Rc<Self> {
        let open = button(
            "events",
            "Health history",
            "Check recent problems and when they cleared",
        );
        open.set_valign(Align::Center);
        open.set_can_focus(true);
        class(&open, "outline");
        summary.add(&open);
        let view = col(9);
        let bar = row(6);
        let title = label("Health history", "footstrong");
        bar.add(&title);
        spacer(&bar);
        let refresh = button("undo", "Refresh", "Show the most recent status changes");
        let back = button("back", "Back", "Back to current recorder status");
        for b in [&refresh, &back] {
            b.set_can_focus(true);
            class(b, "outline");
            bar.add(b);
        }
        view.add(&bar);
        let columns = row(8);
        class(&columns, "status-head");
        columns.pack_start(&field("Source", 13), true, true, 0);
        columns.add(&field("Problem", 18));
        columns.add(&field("First seen", 16));
        columns.add(&field("Cleared", 10));
        view.add(&columns);
        let list = col(0);
        let scroll = gtk::ScrolledWindow::new(gtk::Adjustment::NONE, gtk::Adjustment::NONE);
        scroll.set_policy(gtk::PolicyType::Never, gtk::PolicyType::Automatic);
        scroll.set_min_content_height(140);
        scroll.add(&list);
        view.pack_start(&scroll, true, true, 0);
        for note in [
            "Cleared shows the next healthy report during this viewer session.",
            "Check recordings to confirm whether any footage is missing.",
        ] {
            let text = label(note, "dim");
            text.set_xalign(0.);
            view.add(&text);
        }
        stack.add_named(&view, "health");
        for (button, name) in [(&open, "health"), (&back, "recorder")] {
            let pages = stack.downgrade();
            button.connect_clicked(move |_| {
                if let Some(pages) = pages.upgrade() {
                    pages.set_visible_child_name(name);
                }
            });
        }
        let mut names: Vec<_> = cfg.camera.iter().map(|c| c.name.clone()).collect();
        names.extend(SERVICES.map(String::from));
        let history = Rc::new(Self {
            view,
            title,
            names,
            list,
            log: RefCell::new(Log::new(cfg.camera.len())),
        });
        let weak = Rc::downgrade(&history);
        let render = move || {
            if let Some(h) = weak.upgrade() {
                h.render();
                scroll.vadjustment().set_value(0.);
            }
        };
        let show = render.clone();
        history.view.connect_map(move |_| show());
        refresh.connect_clicked(move |_| render());
        history
    }

    pub fn observe(&self, snapshot: Option<&Snapshot>, now: u64) {
        self.log.borrow_mut().observe(snapshot, now, Instant::now());
    }

    // As in Alerts, hold this snapshot still until the operator refreshes.
    fn render(&self) {
        for w in self.list.children() {
            self.list.remove(&w);
        }
        self.title.set_text(&format!(
            "Health history   ·   {}",
            clock(super::now(), "%T")
        ));
        let log = self.log.borrow();
        let mut open: Vec<_> = log.active.iter().flatten().filter(|i| i.visible).collect();
        open.sort_by_key(|i| std::cmp::Reverse(i.started));
        if open.is_empty() && log.cleared.is_empty() {
            let empty = label("No problems observed in this session", "dim");
            empty.set_margin_top(20);
            self.list.add(&empty);
        }
        let items = open
            .into_iter()
            .map(|i| (i, None))
            .chain(log.cleared.iter().map(|(i, t)| (i, Some(*t))));
        for (issue, end) in items.take(LIMIT) {
            let line = row(8);
            class(&line, "status-row");

            let name = &self.names[issue.source];
            let source = field(name, 13);
            source.set_single_line_mode(true);
            source.set_tooltip_text(Some(name));
            line.pack_start(&source, true, true, 0);
            let reason = field(issue.reason.label(), 18);
            line.add(&reason);
            let first = field(&clock(issue.when, "%b %-d  %T"), 16);
            first.set_tooltip_text(Some(&clock(issue.when, "%F %T %Z")));
            line.add(&first);
            let next = field(
                &end.map_or_else(|| "Pending".into(), |t| clock(t, "%T")),
                10,
            );
            if let Some(t) = end {
                next.set_tooltip_text(Some(&clock(t, "%F %T %Z")));
                class(&next, "healthy");
            } else {
                class(&next, "signal");
            }
            line.add(&next);
            self.list.add(&line);
        }
        self.list.show_all();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use kestrel_wall::activity::Storage;
    use std::time::Duration;

    fn report(state: State) -> Snapshot {
        Snapshot {
            cameras: vec![CameraStatus {
                state,
                last_motion: None,
                invalid_zones: false,
            }],
            pending: 0,
            storage: None,
            paused: None,
        }
    }

    #[test]
    fn first_seen_follows_the_displayed_diagnosis_across_retries() {
        let start = Instant::now();
        let mut log = Log::new(1);
        for (n, state) in [
            (0, State::Connecting),
            (6, State::Stalled),
            (7, State::Retry),
            (9, State::Stalled),
            (10, State::Watching),
        ] {
            log.observe(Some(&report(state)), n, start + Duration::from_secs(n));
        }
        let (issue, end) = log.cleared[0];
        assert_eq!(
            (issue.reason, issue.when, end),
            (Problem::Report("No frames"), 6, 10)
        );
    }

    #[test]
    fn brief_startup_and_a_single_missed_poll_leave_no_history() {
        let mut log = Log::new(1);
        let start = Instant::now();
        let ready = report(State::Watching);
        log.observe(Some(&report(State::Connecting)), 1, start);
        log.observe(Some(&ready), 3, start + Duration::from_secs(2));
        log.observe(None, 4, start + Duration::from_secs(3));
        log.observe(Some(&ready), 5, start + Duration::from_secs(4));
        assert!(log.cleared.is_empty() && log.active.iter().all(Option::is_none));
    }

    #[test]
    fn missing_recorder_status_does_not_invent_camera_failures_or_recovery() {
        let mut log = Log::new(1);
        let start = Instant::now();
        let tick = |s| start + Duration::from_secs(s);
        log.observe(Some(&report(State::Denied)), 8, tick(0));
        log.observe(Some(&report(State::Retry)), 9, tick(1));
        log.observe(None, 10, tick(2));
        log.observe(None, 13, tick(5));
        assert!(log.cleared.is_empty());
        assert_eq!(log.active.iter().flatten().filter(|i| i.visible).count(), 2);
        log.observe(Some(&report(State::Connecting)), 14, tick(6));
        assert_eq!(log.cleared.len(), 1);
        assert_eq!(log.cleared[0].0.reason, Problem::Unavailable);
        log.observe(Some(&report(State::Recording)), 16, tick(8));
        assert_eq!(log.cleared.len(), 2);
        let (issue, clear) = log.cleared[0];
        assert_eq!(
            (issue.reason, issue.when, clear),
            (Problem::Report("Login failed"), 8, 16)
        );
    }

    #[test]
    fn recorder_outage_resets_only_unconfirmed_connection_grace() {
        let mut log = Log::new(1);
        let start = Instant::now();
        let connecting = report(State::Connecting);
        for (sec, report) in [(0, Some(&connecting)), (1, None), (11, Some(&connecting))] {
            log.observe(report, sec, start + Duration::from_secs(sec));
        }
        assert!(!log.active[0].unwrap().visible);
        log.observe(Some(&connecting), 16, start + Duration::from_secs(16));
        log.observe(None, 17, start + Duration::from_secs(17));
        assert!(log.active[0].unwrap().visible);
    }

    #[test]
    fn both_storage_warnings_survive_recovery() {
        let mut log = Log::new(1);
        let mut health = report(State::Watching);
        health.storage = Some(Storage {
            used_bytes: 100,
            budget_bytes: 100,
            available_bytes: 0,
            stale: false,
        });
        let start = Instant::now();
        log.observe(Some(&health), 0, start);
        let disk = health.storage.as_mut().unwrap();
        disk.stale = true;
        disk.available_bytes = u64::MAX;
        disk.used_bytes = 0;
        log.observe(Some(&health), 1, start + Duration::from_secs(1));
        assert_eq!(log.active[2].unwrap().reason.label(), "Budget reached");
        assert_eq!(log.active[3].unwrap().reason.label(), "Check delayed");
        assert_eq!(log.active[4].unwrap().reason.label(), "Low disk space");
        assert!(log.cleared.is_empty());
        let disk = health.storage.as_mut().unwrap();
        disk.stale = false;
        disk.used_bytes = 100;
        log.observe(Some(&health), 2, start + Duration::from_secs(2));
        assert_eq!(log.active[2].unwrap().when, 0);
        assert!(log.active[3].is_none() && log.active[4].is_none());
        health.storage.as_mut().unwrap().used_bytes = 0;
        log.observe(Some(&health), 5, start + Duration::from_secs(5));
        assert_eq!(
            log.cleared
                .iter()
                .map(|(issue, end)| (issue.reason.label(), issue.when, *end))
                .collect::<Vec<_>>(),
            [
                ("Budget reached", 0, 5),
                ("Low disk space", 0, 2),
                ("Check delayed", 1, 2)
            ]
        );
    }

    #[test]
    fn retain_current_problems_during_churn_and_wait_for_actual_disk_reports() {
        let mut log = Log::new(1);
        let start = Instant::now();
        let mut health = report(State::Watching);
        let mut disk = Storage {
            used_bytes: 10,
            budget_bytes: 10,
            available_bytes: u64::MAX,
            stale: false,
        };
        health.storage = Some(disk);
        log.observe(Some(&health), 0, start);
        health.storage = None;
        for i in 1..=200 {
            health.cameras[0].invalid_zones = i % 2 == 1;
            log.observe(Some(&health), i, start + Duration::from_secs(i));
        }
        assert_eq!(log.cleared.len(), LIMIT);
        assert_eq!(log.cleared[0].0.reason.label(), "Check zones");
        assert!(log.active[2].unwrap().visible);
        disk.budget_bytes = 20;
        health.storage = Some(disk);
        log.observe(Some(&health), 201, start + Duration::from_secs(201));
        assert_eq!(log.cleared.len(), LIMIT);
        assert_eq!(log.cleared[0].0.reason.label(), "Budget reached");
    }
}
