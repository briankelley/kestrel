//! A selected weekly window lends its rule to the same drawing surface,
//! undo stack and playback test used for the regular day and night.
use super::{copy, Change, Draft, Editor, Settings, Slider};
use crate::widgets::*;
use gtk::{prelude::*, Button, ComboBoxText, Entry, ToggleButton};
use kestrel_wall::{
    hours,
    zones::{self, Window, MAX_WINDOWS},
};
use std::{cell::Cell, rc::Rc};

struct EntryDraft {
    days: u8,
    start: String,
    end: String,
    settings: Settings,
    saved: Settings,
    history: Vec<Change>,
}

impl EntryDraft {
    fn from_window(window: &Window) -> Self {
        Self {
            days: window.days,
            start: hours::time(window.start),
            end: hours::time(window.end),
            settings: window.settings.clone(),
            saved: window.settings.clone(),
            history: Vec::new(),
        }
    }

    fn times(&self) -> Option<(u8, u16, u16)> {
        Some((
            self.days,
            hours::minute(&self.start)?,
            hours::minute(&self.end)?,
        ))
    }

    fn title(&self, index: usize) -> String {
        let days = match self.days {
            0 => "No days".to_owned(),
            31 => "Weekdays".to_owned(),
            96 => "Weekend".to_owned(),
            127 => "Daily".to_owned(),
            _ => "MTWTFSS"
                .chars()
                .enumerate()
                .map(|(i, day)| if self.days & (1 << i) == 0 { '·' } else { day })
                .collect(),
        };
        let start = if hours::minute(&self.start).is_some() {
            &self.start
        } else {
            "--:--"
        };
        format!("{} · {days} {start}", index + 1)
    }
}

#[derive(Default)]
pub(super) struct Weekly {
    entries: Vec<EntryDraft>,
    // While selected, that slot holds the regular rule and undo history.
    selected: Option<usize>,
}

impl Draft {
    pub(super) fn load_weekly(&mut self, at: Option<u16>) {
        self.weekly.entries = self
            .original
            .windows
            .iter()
            .map(EntryDraft::from_window)
            .collect();
        self.choose_window(
            self.original
                .windows
                .iter()
                .position(|w| at.is_some_and(|t| w.includes(t))),
        );
    }

    pub(super) fn weekly_saved(&mut self) {
        for (entry, saved) in self.weekly.entries.iter_mut().zip(&self.original.windows) {
            entry.saved.clone_from(&saved.settings);
        }
    }

    pub(super) fn window_selected(&self) -> bool {
        self.weekly.selected.is_some()
    }

    pub(super) fn window_baseline(&self) -> Option<&Settings> {
        Some(&self.weekly.entries.get(self.weekly.selected?)?.saved)
    }

    pub(super) fn regular(&self) -> &Settings {
        self.weekly
            .selected
            .map_or(&self.settings, |i| &self.weekly.entries[i].settings)
    }

    fn window_settings(&self, i: usize) -> &Settings {
        if Some(i) == self.weekly.selected {
            &self.settings
        } else {
            &self.weekly.entries[i].settings
        }
    }

    pub(super) fn windows(&self) -> anyhow::Result<Vec<Window>> {
        self.weekly
            .entries
            .iter()
            .enumerate()
            .map(|(i, entry)| {
                let Some((days, start, end)) = entry.times() else {
                    anyhow::bail!("Enter both times for each weekly window");
                };
                Ok(Window {
                    days,
                    start,
                    end,
                    settings: self.window_settings(i).clone(),
                })
            })
            .collect()
    }

    pub(super) fn weekly_warning(&self) -> Option<&'static str> {
        if self.weekly.entries.is_empty() {
            return None;
        }
        let Some(times) = self
            .weekly
            .entries
            .iter()
            .map(EntryDraft::times)
            .collect::<Option<Vec<_>>>()
        else {
            return Some("Enter both times in HH:MM for every window.");
        };
        for &(days, start, end) in &times {
            if days == 0 {
                return Some("Select a day for each window.");
            }
            if start != 0 && start == end {
                return Some("Use different times or 00:00 to 00:00 for a full day.");
            }
        }
        if zones::check_windows(times).is_err() {
            return Some("Weekly windows overlap. Check the selected days and times.");
        }
        if self.window_selected() && self.regular().validate().is_err() {
            return Some("Check the watched area and filters in Regular hours.");
        }
        if (0..self.weekly.entries.len())
            .any(|i| self.weekly.selected != Some(i) && self.window_settings(i).validate().is_err())
        {
            return Some("Check the watched area and filters in each time window.");
        }
        None
    }

    fn swap_window(&mut self, i: usize) {
        let slot = &mut self.weekly.entries[i];
        std::mem::swap(&mut self.settings, &mut slot.settings);
        std::mem::swap(&mut self.history, &mut slot.history);
    }

    fn choose_window(&mut self, selected: Option<usize>) {
        if self.drag.is_some()
            || self.weekly.selected == selected
            || selected.is_some_and(|i| i >= self.weekly.entries.len())
        {
            return;
        }
        if let Some(i) = self.weekly.selected {
            self.swap_window(i);
        }
        if let Some(i) = selected {
            self.swap_window(i);
        }
        self.weekly.selected = selected;
        self.selected = None;
        self.exclude = false;
        self.slider = Slider::Idle;
    }

    fn add_window(&mut self) {
        let index = self.weekly.entries.len();
        if self.drag.is_some() || index >= MAX_WINDOWS {
            return;
        }
        self.weekly.entries.push(EntryDraft::from_window(&Window {
            days: if index == 0 { 0b001_1111 } else { 0b110_0000 },
            start: 9 * 60,
            end: 17 * 60,
            settings: self.settings.clone(),
        }));
        self.choose_window(Some(index));
    }

    fn remove_window(&mut self) {
        if self.drag.is_some() {
            return;
        }
        if let Some(i) = self.weekly.selected {
            self.choose_window(None);
            self.weekly.entries.remove(i);
        }
    }
}

pub(super) struct Controls {
    choose: ComboBoxText,
    pub(super) add: Button,
    pub(super) remove: Button,
    detail: gtk::Box,
    start: Entry,
    end: Entry,
    days: [ToggleButton; 7],
    restoring: Cell<bool>,
}

impl Controls {
    pub(super) fn new(body: &gtk::Box) -> Self {
        let line = row(6);
        let choose = ComboBoxText::new();
        choose.set_tooltip_text(Some(
            "Edit regular hours or a weekly override. Each rule has its own zones and filters.",
        ));
        line.pack_start(&choose, true, true, 0);
        let add = Button::with_label("+ Time");
        add.set_tooltip_text(Some(
            "Add a weekly time window using a copy of the current rule.",
        ));
        class(&add, "outline");
        line.add(&add);
        body.add(&line);
        let detail = col(6);
        let days_row = row(3);
        class(&days_row, "zone-days");
        days_row.set_homogeneous(true);
        let days = [
            "Monday",
            "Tuesday",
            "Wednesday",
            "Thursday",
            "Friday",
            "Saturday",
            "Sunday",
        ]
        .map(|name| {
            let b = ToggleButton::with_label(&name[..2]);
            b.set_tooltip_text(Some(name));
            if let Some(a) = b.accessible() {
                a.set_name(name);
            }
            class(&b, "outline");
            days_row.add(&b);
            b
        });
        detail.add(&days_row);
        let times = row(5);
        let start = time_entry("Window begins");
        let end = time_entry("Window ends");
        let remove = Button::with_label("Remove");
        class(&remove, "outline");
        remove.set_tooltip_text(Some(
            "Remove this window from the draft. Cancel to keep the saved windows.",
        ));
        times.add(&start);
        times.add(&label("to", "zone-copy"));
        times.add(&end);
        spacer(&times);
        times.add(&remove);
        detail.add(&times);
        detail.add(&copy("Overrides regular hours. Select start days for overnight windows. Use 00:00 to 00:00 for a full day.","dim"));
        detail.show_all();
        detail.set_no_show_all(true);
        body.add(&detail);
        Self {
            choose,
            add,
            remove,
            detail,
            days,
            start,
            end,
            restoring: Cell::new(false),
        }
    }

    fn list_windows(&self, weekly: &Weekly) {
        self.restoring.set(true);
        self.choose.remove_all();
        self.choose.append_text("Regular hours");
        for (i, entry) in weekly.entries.iter().enumerate() {
            self.choose.append_text(&entry.title(i));
        }
        self.choose
            .set_active(Some(weekly.selected.map_or(0, |i| (i + 1) as u32)));
        self.restoring.set(false);
    }

    pub(super) fn restore(&self, draft: &Draft) {
        let weekly = &draft.weekly;
        self.list_windows(weekly);
        self.restoring.set(true);
        if let Some(i) = weekly.selected {
            let entry = &weekly.entries[i];
            self.start.set_text(&entry.start);
            self.end.set_text(&entry.end);
            for (i, b) in self.days.iter().enumerate() {
                b.set_active(entry.days & (1 << i) != 0);
            }
        }
        self.restoring.set(false);
    }

    pub(super) fn update(&self, d: &Draft) {
        self.choose.set_sensitive(d.drag.is_none());
        self.add
            .set_sensitive(d.drag.is_none() && d.weekly.entries.len() < MAX_WINDOWS);
        self.detail.set_sensitive(d.drag.is_none());
        self.detail.set_visible(d.window_selected());
    }
}

impl Editor {
    fn weekly_change(&self, change: impl FnOnce(&mut Draft)) {
        if self.weekly.restoring.get() || self.busy() {
            return;
        }
        change(&mut self.draft.borrow_mut());
        self.weekly.restore(&self.draft.borrow());
        self.show_period();
    }

    fn weekly_times(&self) {
        let ui = &self.weekly;
        if ui.restoring.get() || self.busy() {
            return;
        }
        {
            let mut d = self.draft.borrow_mut();
            let Some(i) = d.weekly.selected else { return };
            let entry = &mut d.weekly.entries[i];
            entry.days = ui
                .days
                .iter()
                .enumerate()
                .fold(0, |mask, (i, b)| mask | (u8::from(b.is_active()) << i));
            entry.start = ui.start.text().to_string();
            entry.end = ui.end.text().to_string();
        }
        ui.list_windows(&self.draft.borrow().weekly);
        self.refresh();
    }

    pub(super) fn connect_weekly(self: &Rc<Self>) {
        self.weekly.choose.connect_changed(glib::clone!(
            #[weak(rename_to = editor)]
            self,
            move |b| {
                if let Some(i) = b.active() {
                    editor.weekly_change(|d| d.choose_window((i as usize).checked_sub(1)));
                }
            }
        ));
        self.weekly.add.connect_clicked(glib::clone!(
            #[weak(rename_to = editor)]
            self,
            move |_| editor.weekly_change(Draft::add_window)
        ));
        self.weekly.remove.connect_clicked(glib::clone!(
            #[weak(rename_to = editor)]
            self,
            move |_| editor.weekly_change(Draft::remove_window)
        ));
        for b in &self.weekly.days {
            b.connect_toggled(glib::clone!(
                #[weak(rename_to = editor)]
                self,
                move |_| editor.weekly_times()
            ));
        }
        for e in [&self.weekly.start, &self.weekly.end] {
            e.connect_changed(glib::clone!(
                #[weak(rename_to = editor)]
                self,
                move |_| editor.weekly_times()
            ));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use kestrel_wall::zones::{Filters, Night, Profile};

    #[test]
    fn selected_window_and_underlying_night_keep_separate_masks_and_histories() -> anyhow::Result<()>
    {
        let night = Night {
            start: 18 * 60,
            end: 6 * 60,
            settings: Settings {
                sensitivity: 19,
                ..Default::default()
            },
        };
        let base = Profile {
            night: Some(night),
            ..Default::default()
        };
        let monday = 19 * 60;
        let mut draft = Draft::from_profile(base.clone(), Some(monday));
        draft.add_centered();
        draft.add_window();
        draft.weekly.entries[0].start = "18:00".into();
        draft.weekly.entries[0].end = "23:59".into();
        draft.set_filters(Filters {
            minimum_ms: 600,
            ..Default::default()
        });
        draft.add_centered();
        let edited = draft.profile()?;
        assert_eq!(edited.at(monday).filters.minimum_ms, 600);
        assert_eq!(edited.at(monday).zones.len(), 2);
        assert_eq!(edited.at(6 * hours::DAY + monday).zones.len(), 1);
        assert!(draft.schedule_warning().is_none());
        draft.choose_window(None);
        assert_eq!(draft.settings.sensitivity, 19);
        assert_eq!(draft.settings.zones.len(), 1);
        draft.undo();
        assert!(draft.settings.zones.is_empty());
        draft.choose_window(Some(0));
        draft.undo();
        assert_eq!(draft.settings.zones.len(), 1);
        draft.undo();
        assert_eq!(draft.settings.filters, Filters::default());
        draft.remove_window();
        assert_eq!(draft.profile()?, base);

        let loaded = Draft::from_profile(edited.clone(), Some(monday + 2 * hours::DAY));
        assert!(loaded.window_selected());
        assert_eq!(loaded.baseline(), edited.at(monday));
        assert_eq!(loaded.profile()?, edited);
        Ok(())
    }

    #[test]
    fn a_conflict_in_an_inactive_window_blocks_publication_until_fixed() {
        let mut d = Draft::default();
        d.add_window();
        d.add_window();
        assert!(d.snapshot().is_ok());
        d.weekly.entries[0].days = 127;
        d.choose_window(None);
        assert!(d.schedule_warning().unwrap().contains("overlap"));
        assert!(d.snapshot().is_err());
        d.weekly.entries[0].days = 31;
        d.weekly.entries[1].start = "99:00".into();
        assert!(d.schedule_warning().unwrap().contains("HH:MM"));
        assert!(d.snapshot().is_err());
        d.choose_window(Some(1));
        d.remove_window();
        assert!(d.snapshot().is_ok());
    }
}
