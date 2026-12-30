//! One selection drives drawing, undo, preview scoring and the comparison
//! baseline. Switching periods is explicit so the clock cannot move an edit.
use super::{copy, Change, Draft, Editor, Settings, Slider};
use crate::widgets::*;
use gtk::{prelude::*, Button, CheckButton, Entry, Label};
use kestrel_wall::{
    hours,
    zones::{Night, Profile},
};
use std::{cell::Cell, rc::Rc};

pub(super) struct Period {
    enabled: bool,
    editing_night: bool,
    start: Option<u16>,
    end: Option<u16>,
    other: Option<Settings>,
    other_history: Vec<Change>,
}

impl Default for Period {
    fn default() -> Self {
        Self {
            enabled: false,
            editing_night: false,
            start: Some(18 * 60),
            end: Some(6 * 60),
            other: None,
            other_history: Vec::new(),
        }
    }
}

impl Draft {
    pub(super) fn from_profile(original: Profile, at: Option<u16>) -> Self {
        let night = original.night.as_ref();
        let period = night
            .map(|rule| Period {
                enabled: true,
                start: Some(rule.start),
                end: Some(rule.end),
                other: Some(rule.settings.clone()),
                ..Period::default()
            })
            .unwrap_or_default();
        let night = night.is_some_and(|n| at.is_some_and(|t| n.includes(t % hours::DAY)));
        let mut draft = Self {
            settings: original.day.clone(),
            original,
            period,
            ..Self::default()
        };
        draft.select_period(night);
        draft.load_weekly(at);
        draft
    }

    pub(super) fn baseline(&self) -> &Settings {
        if let Some(saved) = self.window_baseline() {
            return saved;
        }
        if self.period.editing_night {
            if let Some(rule) = &self.original.night {
                return &rule.settings;
            }
        }
        &self.original.day
    }

    fn enable_night(&mut self, enabled: bool) {
        if self.window_selected() {
            return;
        }
        self.period.enabled = enabled;
        if enabled && self.period.other.is_none() {
            self.period.other = Some(self.settings.clone());
        }
        self.select_period(enabled);
    }

    fn select_period(&mut self, night: bool) {
        if self.window_selected()
            || night == self.period.editing_night
            || (night && !self.period.enabled)
        {
            return;
        }
        if let Some(other) = self.period.other.as_mut() {
            std::mem::swap(&mut self.settings, other);
            std::mem::swap(&mut self.history, &mut self.period.other_history);
            self.slider = Slider::Idle;
            self.selected = None;
            self.drag = None;
            self.exclude = false;
            self.period.editing_night = night;
        }
    }

    pub(super) fn profile(&self) -> anyhow::Result<Profile> {
        let p = &self.period;
        let current = self.regular();
        let windows = self.windows()?;
        if !p.enabled {
            return Ok(Profile {
                day: current.clone(),
                night: None,
                windows,
            });
        }
        let (Some(start), Some(end), Some(other)) = (p.start, p.end, &p.other) else {
            anyhow::bail!("Enter both night times as HH:MM");
        };
        let (day, night) = if p.editing_night {
            (other, current)
        } else {
            (current, other)
        };
        Ok(Profile {
            windows,
            day: day.clone(),
            night: Some(Night {
                start,
                end,
                settings: night.clone(),
            }),
        })
    }

    pub(super) fn schedule_warning(&self) -> Option<&'static str> {
        if let Some(warning) = self.weekly_warning() {
            return Some(warning);
        }
        let p = &self.period;
        if !p.enabled {
            return None;
        }
        if p.start.is_none() || p.end.is_none() || p.start == p.end {
            return Some("Enter two different local times in HH:MM.");
        }
        if p.other.as_ref().is_none_or(|s| s.validate().is_err()) {
            return Some(if p.editing_night {
                "Check the watched area and filters in Day."
            } else {
                "Check the watched area and filters in Night."
            });
        }
        None
    }
}

pub(super) struct Controls {
    enabled: CheckButton,
    detail: gtk::Box,
    start: Entry,
    end: Entry,
    day: Button,
    night: Button,
    remove_notice: Label,
    restoring: Cell<bool>,
}

impl Controls {
    pub(super) fn new(body: &gtk::Box) -> Self {
        let enabled = CheckButton::with_label("Separate night settings");
        enabled.set_tooltip_text(Some("Use a second set of zones and sensitivity during local night hours. The recording schedule stays the same."));
        body.add(&enabled);
        let detail = col(7);
        let hours = row(6);
        hours.add(&label("Night", "zone-copy"));
        spacer(&hours);
        let start = crate::widgets::time_entry("Night begins");
        let end = crate::widgets::time_entry("Day begins");
        hours.add(&start);
        hours.add(&label("to", "zone-copy"));
        hours.add(&end);
        detail.add(&hours);
        let buttons = row(6);
        buttons.set_homogeneous(true);
        let day = Button::with_label("Day");
        let night = Button::with_label("Night");
        for button in [&day, &night] {
            class(button, "outline");
            button.set_can_focus(true);
            buttons.add(button);
        }
        day.set_tooltip_text(Some("Edit the daytime zones and sensitivity"));
        night.set_tooltip_text(Some("Edit the nighttime zones and sensitivity"));
        detail.add(&buttons);
        detail.show_all();
        detail.set_no_show_all(true);
        body.add(&detail);
        let remove_notice = copy(
            "Saving will remove the night rule from regular hours.",
            "zone-warning",
        );
        remove_notice.set_no_show_all(true);
        body.add(&remove_notice);
        Self {
            enabled,
            detail,
            start,
            end,
            day,
            night,
            remove_notice,
            restoring: Cell::new(false),
        }
    }

    pub(super) fn focus_controls(&self) -> [&gtk::Widget; 3] {
        [
            self.enabled.upcast_ref(),
            self.day.upcast_ref(),
            self.night.upcast_ref(),
        ]
    }

    pub(super) fn restore(&self, d: &Draft) {
        self.restoring.set(true);
        self.enabled.set_active(d.period.enabled);
        self.start
            .set_text(&hours::time(d.period.start.unwrap_or(18 * 60)));
        self.end
            .set_text(&hours::time(d.period.end.unwrap_or(6 * 60)));
        self.restoring.set(false);
    }

    pub(super) fn update(&self, d: &Draft) {
        let p = &d.period;
        self.enabled.set_visible(!d.window_selected());
        self.detail.set_visible(!d.window_selected() && p.enabled);
        self.enabled.set_sensitive(d.drag.is_none());
        self.detail.set_sensitive(d.drag.is_none());
        self.remove_notice
            .set_visible(!d.window_selected() && !p.enabled && d.original.night.is_some());
        active(&self.day, !p.editing_night);
        active(&self.night, p.editing_night);
    }
}

impl Editor {
    pub(super) fn show_period(&self) {
        let amount = {
            let d = self.draft.borrow();
            self.test.published(d.baseline());
            d.settings.sensitivity
        };
        self.sensitivity.set_value(f64::from(amount));
        self.refresh();
        self.surface.grab_focus();
    }

    pub(super) fn connect_period(self: &Rc<Self>) {
        let weak = Rc::downgrade(self);
        self.period.enabled.connect_toggled(move |button| {
            let Some(editor) = weak.upgrade() else { return };
            if editor.period.restoring.get() || editor.busy() {
                return;
            }
            editor.draft.borrow_mut().enable_night(button.is_active());
            editor.show_period();
        });
        for (button, night) in [(&self.period.day, false), (&self.period.night, true)] {
            let weak = Rc::downgrade(self);
            button.connect_clicked(move |_| {
                let Some(editor) = weak.upgrade() else { return };
                if !editor.busy() {
                    editor.draft.borrow_mut().select_period(night);
                    editor.show_period();
                }
            });
        }
        for entry in [&self.period.start, &self.period.end] {
            let weak = Rc::downgrade(self);
            entry.connect_changed(move |_| {
                let Some(editor) = weak.upgrade() else { return };
                let ui = &editor.period;
                if ui.restoring.get() || editor.busy() {
                    return;
                }
                {
                    let mut d = editor.draft.borrow_mut();
                    d.period.start = hours::minute(&ui.start.text());
                    d.period.end = hours::minute(&ui.end.text());
                }
                editor.refresh();
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_period_keeps_its_own_zones_threshold_and_undo_history() -> anyhow::Result<()> {
        let mut d = Draft::from_profile(Profile::default(), Some(12 * 60));
        assert!(d.add_centered());
        d.settings.sensitivity = 31;
        d.enable_night(true);
        assert_eq!(d.settings.sensitivity, 31);
        assert_eq!(d.settings.zones.len(), 1);
        d.remember();
        d.settings.zones.clear();
        d.settings.sensitivity = 84;
        d.select_period(false);
        assert_eq!(d.settings.sensitivity, 31);
        assert_eq!(d.settings.zones.len(), 1);
        d.undo();
        assert!(d.settings.zones.is_empty());
        d.select_period(true);
        assert!(d.settings.zones.is_empty());
        d.undo();
        let profile = d.profile()?;
        assert_eq!(profile.at(18 * 60).sensitivity, 84);
        assert_eq!(profile.at(6 * 60).sensitivity, 31);
        assert_eq!(profile.at(0).zones.len(), 1);
        assert!(profile.at(360).zones.is_empty());
        let mut night = Draft::from_profile(profile, Some(1));
        assert_eq!(night.baseline().sensitivity, 84);
        night.enable_night(false);
        assert!(night.profile()?.night.is_none());
        assert_eq!(night.settings.sensitivity, 31);
        night.enable_night(true);
        assert_eq!(night.settings.sensitivity, 84);
        Ok(())
    }

    #[test]
    fn practice_and_live_editors_start_with_the_same_valid_hours() -> anyhow::Result<()> {
        let mut practice = Draft::default();
        practice.enable_night(true);
        let mut live = Draft::from_profile(Profile::default(), Some(12 * 60));
        live.enable_night(true);
        assert_eq!(practice.profile()?, live.profile()?);
        practice.profile()?.validate()
    }

    #[test]
    fn invalid_times_and_inactive_masks_block_the_whole_save() {
        let mut d = Draft::from_profile(Profile::default(), None);
        d.enable_night(true);
        d.period.start = None;
        assert!(d.schedule_warning().is_some() && d.snapshot().is_err());
        d.period.start = d.period.end;
        assert!(d.schedule_warning().is_some() && d.snapshot().is_err());
        d.period.start = Some(1200);
        d.settings.zones.push(super::super::Zone {
            sensitivity: None,
            x: 0.,
            y: 0.,
            w: 1.,
            h: 1.,
            exclude: true,
        });
        d.select_period(false);
        assert!(d.schedule_warning().is_some() && d.snapshot().is_err());
        d.enable_night(false);
        assert!(d.schedule_warning().is_none() && d.snapshot().is_ok());
    }
}
