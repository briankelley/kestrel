//! One bounded undo history shared by geometry and sensitivity. A slider
//! gesture updates the motion preview immediately, but takes one undo step.
use super::{Draft, Editor, Zone};
use gtk::{gdk, prelude::*, Label};
use kestrel_wall::zones::Filters;
use std::rc::Rc;

pub(super) enum Change {
    Zones(Vec<Zone>, Option<usize>),
    Sensitivity(u8),
    Filters(Filters),
}

#[derive(Default)]
pub(super) enum Slider {
    #[default]
    Idle,
    Dragging {
        start: u8,
        button: u32,
    },
    Cancelled(u32),
}

impl Draft {
    fn push(&mut self, change: Change) {
        if self.history.len() >= 64 {
            self.history.remove(0);
        }
        self.history.push(change);
    }

    pub(super) fn remember(&mut self) {
        self.push(Change::Zones(self.settings.zones.clone(), self.selected));
    }

    pub(super) fn set_filters(&mut self, filters: Filters) {
        if self.settings.filters != filters {
            self.push(Change::Filters(self.settings.filters));
            self.settings.filters = filters;
        }
    }

    // A slider drag can emit dozens of values. Save a single change on
    // release, while individual keyboard adjustments are immediately undoable.
    fn slider_button(&mut self, button: u32, pressed: bool) {
        match (&self.slider, pressed) {
            (Slider::Idle, true) if matches!(button, 1..=3) => {
                self.slider = Slider::Dragging {
                    start: self.settings.sensitivity,
                    button,
                };
            }
            (Slider::Dragging { button: owner, .. } | Slider::Cancelled(owner), false)
                if *owner == button =>
            {
                self.finish_sensitivity()
            }
            _ => {}
        }
    }

    fn set_sensitivity(&mut self, amount: u8) -> u8 {
        let before = self.settings.sensitivity;
        match self.slider {
            // GTK continues to deliver pointer motion after Ctrl+Z until
            // the button comes up. Don't turn it into fresh keyboard edits.
            Slider::Cancelled(_) => return before,
            Slider::Idle if before != amount => self.push(Change::Sensitivity(before)),
            _ => {}
        }
        self.settings.sensitivity = amount;
        amount
    }

    fn finish_sensitivity(&mut self) {
        if let Slider::Dragging { start: before, .. } = std::mem::take(&mut self.slider) {
            if before != self.settings.sensitivity {
                self.push(Change::Sensitivity(before));
            }
        }
    }

    pub(super) fn undo(&mut self) {
        if self.drag.take().is_some() {
            return;
        }
        match self.slider {
            Slider::Cancelled(_) => return,
            Slider::Dragging { start, button } => {
                self.settings.sensitivity = start;
                self.slider = Slider::Cancelled(button);
                return;
            }
            Slider::Idle => {}
        }
        match self.history.pop() {
            Some(Change::Zones(zones, selected)) => {
                self.settings.zones = zones;
                self.selected = selected;
            }
            Some(Change::Sensitivity(value)) => self.settings.sensitivity = value,
            Some(Change::Filters(filters)) => self.settings.filters = filters,
            None => {}
        }
    }
}

impl Editor {
    pub(super) fn connect_history(self: &Rc<Self>, value: Label) {
        let weak = Rc::downgrade(self);
        self.undo.connect_clicked(move |_| {
            if let Some(editor) = weak.upgrade() {
                editor.undo();
            }
        });
        let weak = Rc::downgrade(self);
        self.sensitivity
            .connect_button_press_event(move |_, event| {
                if let Some(editor) = weak.upgrade() {
                    editor
                        .draft
                        .borrow_mut()
                        .slider_button(event.button(), true);
                }
                glib::Propagation::Proceed
            });
        let weak = Rc::downgrade(self);
        self.sensitivity
            .connect_button_release_event(move |_, event| {
                if let Some(editor) = weak.upgrade() {
                    editor
                        .draft
                        .borrow_mut()
                        .slider_button(event.button(), false);
                    editor.update_undo();
                }
                glib::Propagation::Proceed
            });
        let weak = Rc::downgrade(self);
        self.sensitivity.connect_grab_broken_event(move |_, event| {
            if !event.is_keyboard() {
                if let Some(editor) = weak.upgrade() {
                    editor.finish_sensitivity();
                }
            }
            glib::Propagation::Proceed
        });
        let weak = Rc::downgrade(self);
        self.sensitivity.connect_key_press_event(move |_, event| {
            (event.keyval() == gdk::keys::constants::Escape
                && weak.upgrade().is_some_and(|editor| editor.cancel_slider()))
            .into()
        });
        let weak = Rc::downgrade(self);
        self.sensitivity.connect_value_changed(move |scale| {
            if let Some(editor) = weak.upgrade() {
                let amount = scale.value().round() as u8;
                let accepted = editor.draft.borrow_mut().set_sensitivity(amount);
                if accepted != amount {
                    scale.set_value(f64::from(accepted));
                    return;
                }
                value.set_text(&amount.to_string());
                // An offline sync retry is only valid for the exact draft
                // already on disk. Recompute the Save action after edits.
                editor.refresh();
            }
        });
    }

    pub(super) fn cancel_slider(&self) -> bool {
        if matches!(self.draft.borrow().slider, Slider::Idle) {
            return false;
        }
        self.undo();
        true
    }

    fn finish_sensitivity(&self) {
        self.draft.borrow_mut().finish_sensitivity();
        self.update_undo();
    }

    pub(super) fn update_undo(&self) {
        let d = self.draft.borrow();
        self.undo
            .set_sensitive(d.drag.is_some() || !d.history.is_empty());
    }

    pub fn undo(&self) {
        if self.busy() || self.draft.borrow().confirmation.is_some() {
            return;
        }
        let amount = {
            let mut d = self.draft.borrow_mut();
            d.undo();
            d.settings.sensitivity
        };
        self.sensitivity.set_value(f64::from(amount));
        self.refresh();
    }
}

#[cfg(test)]
mod tests {
    use super::Draft;
    use crate::zone_editor::{Frame, Settings};

    #[test]
    fn sensitivity_and_zones_undo_in_order_with_one_entry_per_slider_drag() {
        let mut d = Draft::default();
        let frame = Frame::fit((640, 360), 16. / 9.).unwrap();
        d.press(frame, (0., 0.), 1);
        d.drag_to(frame, (0.5, 0.5), true);
        let geometry = d.settings.clone();
        d.slider_button(1, true);
        for value in 51..=88 {
            d.set_sensitivity(value);
        }
        d.finish_sensitivity();
        d.set_sensitivity(89);
        d.remove(0);
        assert_eq!(d.history.len(), 4);
        d.undo();
        assert_eq!(d.settings.zones, geometry.zones);
        assert_eq!(d.settings.sensitivity, 89);
        d.undo();
        assert_eq!(d.settings.sensitivity, 88);
        d.undo();
        assert_eq!(d.settings, geometry);
        // Updating the slider after an undo must not create a new entry.
        d.set_sensitivity(50);
        d.undo();
        assert_eq!(d.settings, Settings::default());
        assert!(d.history.is_empty());
    }

    #[test]
    fn secondary_click_during_drag_does_not_split_the_undo_step() {
        for (owner, other) in [(1, 3), (2, 1), (1, 2), (2, 3), (3, 1), (3, 2)] {
            let mut d = Draft::default();
            d.slider_button(owner, true);
            d.set_sensitivity(60);
            d.slider_button(other, true);
            d.slider_button(other, false);
            d.set_sensitivity(75);
            d.slider_button(owner, false);
            assert_eq!(d.history.len(), 1);
            d.undo();
            assert_eq!(d.settings.sensitivity, 50);
            assert!(d.history.is_empty());
        }
    }

    #[test]
    fn canceled_or_unchanged_slider_gestures_leave_prior_edits_intact() {
        let mut d = Draft::default();
        d.set_sensitivity(72);
        for cancel in [false, true] {
            d.slider_button(1, true);
            d.set_sensitivity(10);
            if cancel {
                d.undo();
                assert_eq!(d.set_sensitivity(33), 72);
            } else {
                d.set_sensitivity(72);
            }
            d.finish_sensitivity();
            assert_eq!(d.settings.sensitivity, 72);
            assert_eq!(d.history.len(), 1);
        }
        d.undo();
        assert_eq!(d.settings, Settings::default());
    }
}
