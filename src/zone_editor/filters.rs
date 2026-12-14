//! Region sensitivity follows the selected rectangle. Other filters belong
//! to the active rule, including when the picture is an archived frame.
use super::{copy, Draft, Editor};
use crate::widgets::*;
use gtk::{prelude::*, CheckButton, Expander, SpinButton};
use kestrel_wall::zones::{Filters, HEIGHT, MAX_CUSTOM, MAX_HOLD_MS, WIDTH};
use std::{cell::Cell, rc::Rc};

impl Draft {
    fn watch_index(&self) -> Option<usize> {
        self.selected
            .filter(|&i| self.settings.zones.get(i).is_some_and(|z| !z.exclude))
    }

    fn set_override(&mut self, sensitivity: Option<u8>) {
        let Some(i) = self.watch_index() else { return };
        if self.settings.zones[i].sensitivity != sensitivity {
            self.remember();
            self.settings.zones[i].sensitivity = sensitivity;
        }
    }
}

fn number(name: &str, min: f64, max: f64, increment: f64) -> SpinButton {
    let spin = SpinButton::with_range(min, max, increment);
    spin.set_numeric(true);
    spin.set_width_chars(5);
    if let Some(accessible) = spin.accessible() {
        accessible.set_name(name);
    }
    spin
}

pub(super) struct Controls {
    selected: gtk::Box,
    own: CheckButton,
    amount: SpinButton,
    filters: Expander,
    duration: SpinButton,
    area: SpinButton,
    flashes: CheckButton,
    restoring: Cell<bool>,
}

impl Controls {
    pub(super) fn commit_entry(&self) {
        // Ctrl+S can arrive before a typed number loses focus.
        for input in [&self.amount, &self.duration, &self.area] {
            if input.has_focus() {
                input.update();
            }
        }
    }

    pub(super) fn new(body: &gtk::Box) -> Self {
        let selected = row(4);
        let own = CheckButton::with_label("Own sensitivity");
        own.set_tooltip_text(Some("Test this Watch area separately. Uncheck to combine with other areas using the main sensitivity."));
        let amount = number("Selected Watch sensitivity", 1., 100., 1.);
        selected.add(&own);
        spacer(&selected);
        selected.add(&amount);
        selected.show_all();
        selected.set_no_show_all(true);
        body.add(&selected);
        let filters = Expander::new(Some("Motion filters"));
        let detail = col(6);
        let duration = number(
            "Minimum movement in seconds",
            0.,
            f64::from(MAX_HOLD_MS) / 1000.,
            0.1,
        );
        let area = number("Minimum connected pixels", 0., (WIDTH * HEIGHT) as f64, 1.);
        for (title, input) in [("Hold · seconds", &duration), ("Size · pixels", &area)] {
            let line = row(4);
            line.add(&label(title, "zone-copy"));
            spacer(&line);
            line.add(input);
            detail.add(&line);
        }
        detail.add(&copy("After two checks, require ongoing motion. Size counts touching pixels in the 160 × 90 image. Zero turns each filter off.", "dim"));
        let flashes = CheckButton::with_label("Ignore lighting changes");
        flashes.set_tooltip_text(Some("Skip a pair when at least 75% of the full picture changed at once, even outside Watch zones."));
        detail.add(&flashes);
        filters.add(&detail);
        body.add(&filters);
        Self {
            selected,
            own,
            amount,
            filters,
            duration,
            area,
            flashes,
            restoring: Cell::new(false),
        }
    }

    pub(super) fn update(&self, d: &Draft) {
        self.restoring.set(true);
        self.selected.set_visible(d.watch_index().is_some());
        self.selected.set_sensitive(d.drag.is_none());
        self.filters.set_sensitive(d.drag.is_none());
        if let Some(i) = d.watch_index() {
            let zones = &d.settings.zones;
            let own = zones[i].sensitivity;
            self.own.set_active(own.is_some());
            self.own.set_sensitive(
                own.is_some()
                    || zones.iter().filter(|z| z.sensitivity.is_some()).count() < MAX_CUSTOM,
            );
            self.amount.set_sensitive(own.is_some());
            self.amount
                .set_value(f64::from(own.unwrap_or(d.settings.sensitivity)));
        }
        let rules = d.settings.filters;
        let title = if rules == Filters::default() {
            "Motion filters"
        } else {
            "Motion filters · on"
        };
        if self.filters.label().as_deref() != Some(title) {
            self.filters.set_label(Some(title));
        }
        self.duration
            .set_digits(if rules.minimum_ms.is_multiple_of(100) {
                1
            } else {
                3
            });
        self.duration.set_value(f64::from(rules.minimum_ms) / 1000.);
        self.area.set_value(f64::from(rules.minimum_area));
        self.flashes.set_active(rules.suppress_flashes);
        self.restoring.set(false);
    }
}

impl Editor {
    fn change_filter(&self, change: impl FnOnce(&mut Draft)) {
        if self.filters.restoring.get() || self.busy() {
            return;
        }
        {
            let mut d = self.draft.borrow_mut();
            if d.drag.is_some() {
                return;
            }
            change(&mut d);
        }
        self.refresh();
    }

    pub(super) fn connect_filters(self: &Rc<Self>) {
        let ui = &self.filters;
        ui.own.connect_toggled(glib::clone!(
            #[weak(rename_to = editor)]
            self,
            move |b| {
                editor.change_filter(|d| {
                    d.set_override(b.is_active().then_some(d.settings.sensitivity))
                });
            }
        ));
        ui.amount.connect_value_changed(glib::clone!(
            #[weak(rename_to = editor)]
            self,
            move |b| {
                editor.change_filter(|d| d.set_override(Some(b.value_as_int() as u8)));
            }
        ));
        ui.duration.connect_value_changed(glib::clone!(
            #[weak(rename_to = editor)]
            self,
            move |b| {
                editor.change_filter(|d| {
                    d.set_filters(Filters {
                        minimum_ms: (b.value() * 1000.).round() as u16,
                        ..d.settings.filters
                    })
                });
            }
        ));
        ui.area.connect_value_changed(glib::clone!(
            #[weak(rename_to = editor)]
            self,
            move |b| {
                editor.change_filter(|d| {
                    d.set_filters(Filters {
                        minimum_area: b.value_as_int() as u16,
                        ..d.settings.filters
                    })
                });
            }
        ));
        ui.flashes.connect_toggled(glib::clone!(
            #[weak(rename_to = editor)]
            self,
            move |b| {
                editor.change_filter(|d| {
                    d.set_filters(Filters {
                        suppress_flashes: b.is_active(),
                        ..d.settings.filters
                    })
                });
            }
        ));
    }
}

#[test]
fn sensitivity_follows_watch_geometry_and_is_undoable() {
    let mut d = Draft::default();
    assert!(d.add_centered());
    d.set_override(Some(67));
    let rect = d.settings.zones[0].clone();
    d.nudge(1, 0, false);
    assert_ne!(d.settings.zones[0].x, rect.x);
    assert_eq!(d.settings.zones[0].sensitivity, Some(67));
    d.undo();
    assert_eq!(d.settings.zones[0], rect);
    d.undo();
    assert!(d.settings.zones[0].sensitivity.is_none());
    d.settings.zones[0].exclude = true;
    d.set_override(Some(85));
    assert!(d.settings.zones[0].sensitivity.is_none());
}

#[test]
#[ignore = "requires an isolated GTK display"]
fn picture_changes_preserve_uncommitted_filter_text() {
    use std::time::{Duration, Instant};
    gtk::init().unwrap();
    let window = gtk::Window::new(gtk::WindowType::Toplevel);
    let editor = Editor::new(false, true);
    window.add(&editor.panel);
    editor.begin("Test", Draft::default(), Some(1.));
    let ui = &editor.filters;
    ui.filters.set_expanded(true);
    window.show_all();
    window.present();
    ui.duration.grab_focus();
    let start = Instant::now();
    while !ui.duration.has_focus() && start.elapsed() < Duration::from_secs(2) {
        glib::MainContext::default().iteration(false);
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(ui.duration.has_focus());
    ui.duration.set_text("1.5");
    editor.set_aspect(None);
    editor.set_aspect(Some(16. / 9.));
    ui.commit_entry();
    assert_eq!(editor.draft.borrow().settings.filters.minimum_ms, 1500);
    editor.draft.borrow_mut().settings.filters.minimum_ms = 200;
    editor.refresh();
    assert_eq!(ui.duration.value(), 0.2);
    window.close();
}
