//! The live view and the recorder are independent. Never turn a healthy
//! decoder into an assertion that the camera is recording.
use super::*;
use std::{
    cell::{Cell, RefCell},
    rc::{Rc, Weak},
};

#[derive(Clone, Copy)]
struct Motion {
    camera: usize,
    at: i64,
    received: Instant,
}

pub struct Footer {
    recorder: Button,
    recorder_title: Label,
    latest: Button,
    latest_title: Label,
    space: Label,
    fill: gtk::ProgressBar,
    monitor: Weak<RefCell<Monitor>>,
    target: Rc<Cell<Option<Motion>>>,
    cameras: Vec<String>,
    samples: bool,
}

fn age(seconds: u64) -> String {
    match seconds {
        0..=2 => "now".into(),
        3..=59 => format!("{seconds}s ago"),
        60..=3599 => format!("{}m ago", seconds / 60),
        3600..=86399 => format!("{}h ago", seconds / 3600),
        _ => format!("{}d ago", seconds / 86400),
    }
}

fn status(s: &Snapshot, motion_paused: bool) -> (String, bool) {
    let mut watching = 0;
    let mut continuous = 0;
    for camera in &s.cameras {
        if health::Problem::camera(camera).is_some() {
            continue;
        }
        match camera.state {
            State::Watching => watching += 1,
            State::Recording => continuous += 1,
            _ => {}
        }
    }
    let missing = s.cameras.len() - watching - continuous;
    use kestrel_wall::activity::Pause;
    let (mut title, warning) = if s.paused == Some(Pause::Buffer) {
        ("Capture paused · free motion buffer space".to_owned(), true)
    } else if s.paused == Some(Pause::Archive) {
        let reason = storage_warning(s.storage).unwrap_or("check recording storage");
        (format!("Capture paused · {reason}"), true)
    } else if let Some(message) = storage_warning(s.storage) {
        (message.to_owned(), true)
    } else if missing > 0 {
        (format!("Recorder · {missing} need attention"), true)
    } else if motion_paused {
        let mut text = "Motion paused".to_owned();
        if continuous > 0 {
            text.push_str(&format!(" · {continuous} continuous"));
        }
        (text, true)
    } else {
        let text = match (watching, continuous) {
            (0, c) => format!("{c} recording"),
            (m, 0) => format!("{m} watching"),
            (m, c) => format!("{m} motion · {c} continuous"),
        };
        (text, false)
    };
    if s.pending > 0 {
        title.push_str(&format!(" · {} pending", s.pending));
    }
    (title, warning)
}

// GtkButton rebuilds its image/label hierarchy on set_label. Own the
// caption directly so it can still shrink after each status change.
fn strip_button(symbol: &str, title: &str, tip: &str) -> (Button, Label) {
    let button = Button::new();
    button.set_valign(Align::Center);
    button.set_tooltip_text(Some(tip));
    let contents = row(6);
    contents.add(&icon(symbol, 17));
    let text = Label::new(None);
    set_caption(&button, &text, title);
    text.set_ellipsize(gtk::pango::EllipsizeMode::End);
    contents.pack_start(&text, true, true, 0);
    button.add(&contents);
    (button, text)
}

fn set_caption(button: &Button, label: &Label, caption: &str) {
    label.set_text(caption);
    if let Some(accessible) = button.accessible() {
        accessible.set_name(caption);
    }
}

impl Footer {
    pub fn attach(
        bar: &gtk::Box,
        cfg: &Config,
        samples: bool,
        monitor: &Rc<RefCell<Monitor>>,
    ) -> Self {
        let (recorder, recorder_title) = strip_button(
            "pulse",
            "Checking recorder",
            "Recorder status and alerts  (A)",
        );
        let open = Rc::downgrade(monitor);
        recorder.connect_clicked(move |_| {
            if let Some(m) = open.upgrade() {
                m.borrow().show(false)
            }
        });
        let (latest, latest_title) = strip_button("events", "Last motion", "Review last movement");
        for button in [&recorder, &latest] {
            // The header action is disabled during both wall arrangement
            // and motion-zone editing. A status refresh must not bypass it.
            monitor
                .borrow()
                .button
                .bind_property("sensitive", button, "sensitive")
                .sync_create()
                .build();
            class(button, "strip-action");
            button.set_can_focus(true);
        }
        let fill = gtk::ProgressBar::new();
        class(&fill, "capacity");
        fill.set_valign(Align::Center);
        fill.set_size_request(84, -1);
        let space = label("", "foot");
        bar.add(&recorder);
        bar.add(&latest);
        spacer(bar);
        bar.add(&fill);
        bar.add(&space);
        let cameras = cfg
            .camera
            .iter()
            .map(|c| crate::widgets::camera_title(cfg, c))
            .collect();
        Self {
            recorder,
            recorder_title,
            latest,
            latest_title,
            space,
            fill,
            monitor: Rc::downgrade(monitor),
            target: Rc::new(Cell::new(None)),
            cameras,
            samples,
        }
    }
    pub fn connect(&self, review: impl Fn(usize, i64) + 'static) {
        let target = self.target.clone();
        let monitor = self.monitor.clone();
        self.latest.connect_clicked(move |button| {
            let Some(displayed) = target.get() else {
                return;
            };
            // The monitor ticks faster than the footer. Do not substitute
            // a newer detection or act on a report that has since expired.
            if displayed.received.elapsed() < REPORT_LIFETIME
                && monitor.upgrade().is_some_and(|m| {
                    m.try_borrow()
                        .is_ok_and(|m| m.recording && m.report.snapshot.is_some())
                })
            {
                review(displayed.camera, displayed.at);
            } else {
                target.set(None);
                button.hide();
            }
        });
    }
    pub fn refresh(&self, monitor: &Monitor, width: i32) {
        let snapshot = monitor
            .report
            .snapshot
            .as_ref()
            .filter(|_| monitor.recording);
        let (title, warning) = match snapshot {
            Some(s) => status(s, monitor.report.motion_paused()),
            None if self.samples => ("Sample archive".to_owned(), false),
            None if !monitor.recording => ("Live view only".to_owned(), false),
            None => ("Recorder unavailable".to_owned(), true),
        };
        if self.recorder_title.text().as_str() != title {
            set_caption(&self.recorder, &self.recorder_title, &title);
        }
        style(&self.recorder, "signal", warning);
        style(
            &self.recorder,
            "strip-ready",
            snapshot.is_some() && !warning,
        );
        let now = now();
        let latest = snapshot.and_then(|s| {
            s.cameras
                .iter()
                .enumerate()
                .filter_map(|(i, c)| {
                    let t = c.last_motion?;
                    (t <= now).then_some((i, t))
                })
                .max_by_key(|&(_, t)| t)
        });
        self.target.set(latest.map(|(camera, time)| Motion {
            camera,
            at: time as i64,
            received: monitor.report.received,
        }));
        self.latest.set_visible(width >= 1150 && latest.is_some());
        if let Some((i, time)) = latest {
            if let Some(camera) = self.cameras.get(i) {
                let mut name = camera.chars().take(16).collect::<String>();
                if name.len() < camera.len() {
                    name.push('…');
                }
                let age = age(now - time);
                let detail = format!("{name} · {age}");
                if self.latest_title.text().as_str() != detail {
                    self.latest_title.set_text(&detail);
                }
                if let Some(accessible) = self.latest.accessible() {
                    let full = format!("Last motion · {camera} · {age}");
                    if accessible.name().as_deref() != Some(full.as_str()) {
                        accessible.set_name(&full);
                    }
                }
                let tip = format!("Last detection · {camera}\nCheck Events for a recording. The clip may still be saving or unavailable.");
                if self.latest.tooltip_text().as_deref() != Some(tip.as_str()) {
                    self.latest.set_tooltip_text(Some(&tip));
                }
            }
        }
        let disk = snapshot.and_then(|s| s.storage).filter(|s| !s.stale);
        self.fill
            .set_visible(width >= 1350 && disk.is_some_and(|s| s.budget_bytes > 0));
        self.space.set_visible(width >= 980 && disk.is_some());
        if let Some(s) = disk {
            let ratio = (s.used_bytes as f64 / s.budget_bytes.max(1) as f64).min(1.);
            let free = amount(s.available_bytes);
            let text = if width < 1420 {
                format!("{free} free")
            } else {
                format!("{} used  ·  {free} free", amount(s.used_bytes))
            };
            if self.space.text() != text {
                self.space.set_text(&text);
            }
            if self.fill.fraction() != ratio {
                self.fill.set_fraction(ratio);
            }
            let tip = storage_text(Some(s));
            if self.fill.tooltip_text().as_deref() != Some(tip.as_str()) {
                self.fill.set_tooltip_text(Some(&tip));
            }
            if self.space.tooltip_text().as_deref() != Some(tip.as_str()) {
                self.space.set_tooltip_text(Some(&tip));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    #[ignore = "requires a disposable GTK display"]
    fn last_motion_uses_the_displayed_report_until_it_expires() {
        gtk::init().unwrap();
        let mut cfg = Config::parse(include_str!("../../cameras.example.toml")).unwrap();
        cfg.camera.truncate(2);
        cfg.camera[0].name = "Warehouse Camera A".into();
        cfg.camera[1].name = "Warehouse Camera B".into();
        let tmp = tempfile::tempdir().unwrap();
        // Sample mode suppresses the status thread. Drive reports by hand.
        let monitor = Rc::new(RefCell::new(Monitor::new(tmp.path(), &cfg, true)));
        monitor.borrow_mut().recording = true;
        let footer = Footer::attach(&row(0), &cfg, false, &monitor);
        let selected = Rc::new(Cell::new(None));
        let clicked = selected.clone();
        footer.connect(move |camera, time| clicked.set(Some((camera, time))));
        let report = |active| Report {
            received: Instant::now(),
            ticks: vec![],
            motion: None,
            snapshot: Some(Snapshot {
                cameras: (0..2)
                    .map(|i| CameraStatus {
                        state: State::Watching,
                        invalid_zones: false,
                        last_motion: (active == i).then(now),
                    })
                    .collect(),
                pending: 0,
                storage: None,
                paused: None,
            }),
        };
        monitor.borrow_mut().report = report(0);
        footer.refresh(&monitor.borrow(), 1600);
        let caption = footer.latest_title.text();
        let name = || footer.latest.accessible().unwrap().name().unwrap();
        assert_eq!(name(), "Last motion · Warehouse Camera A · now");
        let at = footer.target.get().unwrap().at;
        monitor.borrow_mut().report = report(1);
        footer.latest.emit_clicked();
        assert_eq!(selected.take(), Some((0, at)));
        footer.refresh(&monitor.borrow(), 1600);
        assert_eq!(footer.latest_title.text(), caption);
        assert_eq!(name(), "Last motion · Warehouse Camera B · now");
        let expiry = monitor.borrow().report.received + REPORT_LIFETIME;
        monitor.borrow_mut().report.refresh(None, expiry);
        footer.latest.emit_clicked();
        assert_eq!(selected.take(), None);
        assert!(footer.target.get().is_none());
        assert!(!footer.latest.is_visible());
        let mut stale = report(1);
        stale.received -= REPORT_LIFETIME;
        monitor.borrow_mut().report = stale;
        footer.refresh(&monitor.borrow(), 1600);
        footer.latest.emit_clicked();
        assert_eq!(selected.take(), None);
    }

    #[test]
    #[ignore = "requires a disposable GTK display"]
    fn compact_status_caption_still_shrinks_after_refresh() {
        gtk::init().unwrap();
        let (button, caption) = strip_button("pulse", "Checking", "Open status");
        button.show_all();
        for message in [
            "Capture paused · free motion buffer space",
            "Recorder unavailable · 50 pending",
        ] {
            set_caption(&button, &caption, message);
            assert_eq!(
                button.accessible().unwrap().name().as_deref(),
                Some(message)
            );
            let (minimum, natural) = button.preferred_width();
            assert!(minimum > 0 && minimum < natural, "{minimum} vs {natural}");
            assert!(caption.is_ancestor(&button));
        }
    }

    #[test]
    fn split_recorder_mode_and_alerts_ignore_failing_streams() {
        let camera = |state| CameraStatus {
            state,
            last_motion: None,
            invalid_zones: false,
        };
        let mut snapshot = Snapshot {
            cameras: vec![camera(State::Watching), camera(State::Recording)],
            pending: 2,
            storage: None,
            paused: None,
        };
        let (text, warning) = status(&snapshot, false);
        assert_eq!(
            status(&snapshot, true).0,
            "Motion paused · 1 continuous · 2 pending"
        );
        assert!(
            !warning && text.contains("1 motion · 1 continuous") && text.ends_with("2 pending")
        );
        snapshot.cameras.push(camera(State::Retry));
        assert!(status(&snapshot, false).1);
        snapshot.paused = Some(kestrel_wall::activity::Pause::Buffer);
        assert!(status(&snapshot, true).0.contains("motion buffer"));
        assert!(status(&snapshot, false).0.contains("motion buffer"));
        snapshot.paused = Some(kestrel_wall::activity::Pause::Archive);
        assert!(status(&snapshot, false)
            .0
            .contains("check recording storage"));
        snapshot.storage = Some(Storage {
            used_bytes: 40,
            budget_bytes: 40,
            available_bytes: RECORDING_RESERVE_BYTES,
            stale: false,
        });
        let paused = status(&snapshot, false).0;
        assert!(paused.contains("Capture paused") && paused.contains("budget reached"));
        snapshot.paused = None;
        assert!(!status(&snapshot, false).0.contains("Capture paused"));
        assert_eq!(age(65), "1m ago");
    }
}
