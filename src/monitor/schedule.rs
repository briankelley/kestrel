//! Local wall highlights only. The recorder and camera settings never see this.
use crate::widgets::*;
use gtk::{prelude::*, ComboBoxText, Entry, Label};
use std::cell::Cell;

#[cfg(test)]
use kestrel_wall::hours::DAY;
use kestrel_wall::hours::{includes, minute, time};
const INITIAL: AlertHours = AlertHours(Some((22 * 60, 7 * 60)));

fn window(start: u16, end: u16, quiet: bool) -> String {
    let state = if quiet { "Quiet" } else { "Active" };
    format!(
        "{state} now · Scheduled {}–{} local. Recording is unaffected.",
        time(start),
        time(end)
    )
}

#[derive(Clone, Copy, Default, Debug, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
#[serde(from = "toml::Value", into = "String")]
pub(crate) struct AlertHours(Option<(u16, u16)>);

impl AlertHours {
    fn parse(start: &str, end: &str) -> Option<Self> {
        let (a, b) = (minute(start)?, minute(end)?);
        (a != b).then_some(Self(Some((a, b))))
    }

    pub(crate) fn always(&self) -> bool {
        self.0.is_none()
    }

    fn includes(self, minute: u16) -> bool {
        match self.0 {
            None => true,
            Some((a, b)) => includes(a, b, minute),
        }
    }

    pub(super) fn allows(self, timestamp: u64) -> bool {
        // Evaluate local wall time at each instant, including clock changes.
        self.always()
            || i64::try_from(timestamp)
                .ok()
                .and_then(|t| glib::DateTime::from_unix_local(t).ok())
                .is_some_and(|t| self.includes((t.hour() * 60 + t.minute()) as u16))
    }
}

impl From<toml::Value> for AlertHours {
    fn from(value: toml::Value) -> Self {
        // A malformed optional field must not discard layout or camera choices.
        value
            .as_str()
            .and_then(|s| s.split_once('-'))
            .and_then(|(a, b)| Self::parse(a, b))
            .unwrap_or_default()
    }
}

impl From<AlertHours> for String {
    fn from(value: AlertHours) -> Self {
        value.0.map_or_else(
            || "always".into(),
            |(a, b)| format!("{}-{}", time(a), time(b)),
        )
    }
}

fn clock(line: &gtk::Box, name: &str) -> Entry {
    let group = row(2);
    let previous = button("left", "", &format!("{name} 15 minutes earlier"));
    let next = button("right", "", &format!("{name} 15 minutes later"));
    let entry = time_entry(name);
    for (button, delta) in [(&previous, -15), (&next, 15)] {
        class(button, "history-link");
        let input = entry.clone();
        button.connect_clicked(move |_| step_time(&input, delta));
    }
    group.add(&previous);
    group.add(&entry);
    group.add(&next);
    line.add(&group);
    entry
}

pub(super) struct Controls {
    mode: ComboBoxText,
    start: Entry,
    end: Entry,
    valid: Cell<AlertHours>,
    edited: std::rc::Rc<Cell<bool>>,
    note: Label,
}

impl Controls {
    pub fn new(content: &gtk::Box) -> Self {
        let footer = col(4);
        let line = row(8);
        line.add(&label("Wall alerts", "footstrong"));
        let mode = ComboBoxText::new();
        mode.append_text("Always");
        mode.append_text("Scheduled");
        mode.set_active(Some(0));
        mode.set_tooltip_text(Some("When to highlight motion on the selected cameras"));
        line.add(&mode);
        let times = row(5);
        let start = clock(&times, "Alert start");
        times.add(&label("to", "dim"));
        let end = clock(&times, "Alert end");
        times.add(&label("local", "dim"));
        times.show_all();
        times.hide();
        times.set_no_show_all(true);
        line.add(&times);
        mode.connect_changed(move |mode| times.set_visible(mode.active() == Some(1)));
        footer.add(&line);
        let note = label("", "dim");
        note.set_xalign(0.);
        footer.add(&note);
        content.add(&footer);
        let controls = Self {
            mode,
            start,
            end,
            valid: Cell::new(INITIAL),
            edited: Default::default(),
            note,
        };
        controls.restore(AlertHours::default());
        let edited = controls.edited.clone();
        controls.mode.connect_changed(move |_| edited.set(true));
        for field in [&controls.start, &controls.end] {
            let edited = controls.edited.clone();
            field.connect_changed(move |_| edited.set(true));
        }
        controls
    }

    pub fn take_edit(&self) -> bool {
        self.edited.take()
    }

    pub fn restore(&self, hours: AlertHours) {
        self.mode.set_active(Some(u32::from(!hours.always())));
        if !hours.always() {
            self.valid.set(hours);
        }
        if let Some((a, b)) = self.valid.get().0 {
            self.start.set_text(&time(a));
            self.end.set_text(&time(b));
        }
    }

    pub fn hours(&self) -> AlertHours {
        if self.mode.active() != Some(1) {
            return AlertHours::default();
        }
        if let Some(valid) = AlertHours::parse(&self.start.text(), &self.end.text()) {
            self.valid.set(valid);
        }
        self.valid.get()
    }

    pub fn update(&self, hours: AlertHours, quiet: bool, paused: bool) {
        let text = match hours.0 {
            _ if paused => "Paused on this wall. Resume in Alerts. Recording continues.".into(),
            None => "Highlights last 8 seconds. Recording is unaffected.".into(),
            Some((a, b)) if AlertHours::parse(&self.start.text(), &self.end.text()).is_none() => {
                format!(
                    "Enter different HH:MM times. Using {}–{}. Recording is unaffected.",
                    time(a),
                    time(b)
                )
            }
            Some((a, b)) => window(a, b, quiet),
        };
        if self.note.text() != text {
            self.note.set_text(&text);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fall_back_reports_current_state_and_the_entire_window() {
        // Local 01:59 can be followed by another 01:00.
        let hours = AlertHours::parse("01:30", "02:30").unwrap();
        assert_eq!(
            window(90, 150, !hours.includes(119)),
            "Active now · Scheduled 01:30–02:30 local. Recording is unaffected."
        );
        assert_eq!(
            window(90, 150, !hours.includes(60)),
            "Quiet now · Scheduled 01:30–02:30 local. Recording is unaffected."
        );
    }

    #[test]
    fn daytime_and_overnight_windows_include_start_and_exclude_end() {
        let day = AlertHours::parse("07:15", "22:05").unwrap();
        let overnight = AlertHours::parse("22:05", "07:15").unwrap();
        for m in 0..DAY {
            assert!(AlertHours::default().includes(m));
            assert_eq!(day.includes(m), (435..1325).contains(&m));
            assert_eq!(overnight.includes(m), !day.includes(m));
        }
        let last_minute = AlertHours::parse("23:59", "00:00").unwrap();
        assert!(!last_minute.includes(0));
        assert!(last_minute.includes(1439));
        assert_eq!(time(shift_minutes(1439, 15)), "00:14");
        assert_eq!(time(shift_minutes(0, -15)), "23:45");
    }

    #[test]
    fn partial_or_invalid_input_is_never_a_new_schedule() {
        for input in [
            "", "7:00", "00:0", "24:00", "23:60", "+1:00", "99:99", "18.30", "06:30",
        ] {
            assert_eq!(AlertHours::parse(input, "06:30"), None);
            assert_eq!(AlertHours::parse("06:30", input), None);
        }
        for m in 0..DAY {
            assert_eq!(minute(&time(m)), Some(m));
        }
    }
}
