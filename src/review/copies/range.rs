//! Offer shorter copies only when they omit clips. Both the summary and the
//! worker's input use the same half-open window fixed when the chooser opened.
use super::description;
use crate::{
    model::Clip,
    review::{in_zone, timeline::timestamp},
    widgets::*,
};
use gtk::{prelude::*, FileChooserDialog, Label, RadioButton};
use std::{cell::Cell, rc::Rc};

fn offset_at(when: f64, format: &str, zone: &glib::TimeZone) -> String {
    // A displayed millisecond can round across a UTC offset transition.
    in_zone(
        ((when * 1000.).round() as i64).div_euclid(1000),
        format,
        zone,
    )
}

#[derive(Clone, Copy)]
pub(super) struct Choice {
    pub still: bool,
    label: &'static str,
    window: Option<(f64, f64)>,
    count: usize,
    bytes: u64,
    start: f64,
    end: f64,
    gaps: bool,
}

impl Choice {
    fn new(label: &'static str, window: Option<(f64, f64)>) -> Self {
        Self {
            still: false,
            label,
            window,
            count: 0,
            bytes: 0,
            start: f64::INFINITY,
            end: f64::NEG_INFINITY,
            gaps: false,
        }
    }

    fn includes(&self, start: f64, end: f64) -> bool {
        self.window
            .is_none_or(|(from, to)| start < to && end > from)
    }

    pub(super) fn clips(&self, source: &[Clip]) -> Vec<Clip> {
        let mut chosen = Vec::with_capacity(self.count);
        chosen.extend(
            source
                .iter()
                .filter(|c| self.includes(c.start, c.end))
                .cloned(),
        );
        chosen
    }

    fn add(&mut self, start: f64, end: f64, bytes: u64) {
        if !self.includes(start, end) {
            return;
        }
        self.gaps |= self.count > 0 && start >= self.end + 0.001;
        self.start = self.start.min(start);
        self.end = self.end.max(end);
        self.count += 1;
        self.bytes = self.bytes.saturating_add(bytes);
    }

    fn span(&self, zone: &glib::TimeZone) -> String {
        let mut from = timestamp(self.start, zone);
        let mut to = timestamp(self.end, zone);
        if from.is_empty() || to.is_empty() {
            return "Recording times unavailable".into();
        }
        let offset = |t: f64| offset_at(t, " %:z", zone);
        let a = offset(self.start);
        let b = offset(self.end);
        if a != b {
            from.push_str(&a);
        }
        // One UTC offset still distinguishes ranges wholly inside either
        // occurrence of a repeated local hour.
        to.push_str(&b);
        let gaps = if self.gaps { "  ·  Includes gaps" } else { "" };
        format!("{from}  –  {to}{gaps}")
    }

    fn describe(&self, size: &Label, span: &Label, zone: &glib::TimeZone) {
        size.set_text(&description(self.count, self.bytes));
        size.set_tooltip_text(Some(&format!("{} bytes", self.bytes)));
        span.set_text(&self.span(zone));
    }
}

fn choices(rows: impl Iterator<Item = (f64, f64, u64)>, at: Option<f64>) -> Vec<Choice> {
    let mut all = Choice::new("_Whole selection", None);
    let mut near = Choice::new("±_30 s", at.map(|t| (t - 30., t + 30.)));
    let mut wider = Choice::new("±_2 min", at.map(|t| (t - 120., t + 120.)));
    let mut covered = false;
    for (start, end, size) in rows {
        all.add(start, end, size);
        if let Some(at) = at {
            covered |= start <= at && at < end;
            near.add(start, end, size);
            wider.add(start, end, size);
        }
    }
    let mut options = vec![all];
    if covered && near.count < all.count {
        options.push(near);
        // The windows are nested. Equal counts mean identical original MP4s.
        if wider.count > near.count && wider.count < all.count {
            options.push(wider);
        }
    }
    options
}

pub(super) fn attach(
    prompt: &FileChooserDialog,
    camera: &str,
    clips: &[Clip],
    at: Option<f64>,
) -> Rc<Cell<Choice>> {
    let mut options = choices(
        clips.iter().map(|c| (c.start, c.end, c.metadata().len())),
        at,
    );
    if at.is_some() {
        let mut still = Choice::new("_Frame", None);
        still.still = true;
        options.push(still);
    }
    let current = Rc::new(Cell::new(options[0]));
    let panel = row(12);
    panel.set_hexpand(true);
    class(&panel, "pager");
    let summary = col(2);
    let head = row(12);
    let name = label(camera, "zone-camera");
    name.set_xalign(0.);
    name.set_max_width_chars(1);
    name.set_ellipsize(gtk::pango::EllipsizeMode::End);
    name.set_single_line_mode(true);
    name.set_tooltip_text(Some(camera));
    head.pack_start(&name, true, true, 0);
    let zone = glib::TimeZone::local();
    let size = label("", "footstrong");
    let span = label("", "zone-copy");
    options[0].describe(&size, &span, &zone);
    let details = row(12);
    details.add(&span);
    let hint = label("New folder with full MP4s and an index", "dim");
    hint.set_xalign(1.);
    hint.set_max_width_chars(1);
    hint.set_ellipsize(gtk::pango::EllipsizeMode::End);
    details.pack_start(&hint, true, true, 0);
    if options.len() > 1 {
        let group = row(3);
        panel.add(&group);
        panel.add(&divider());
        if let Some(at) = at {
            let point = label(&format!("Playhead  {}", timestamp(at, &zone)), "dim");
            let offset = offset_at(at, "%Z  UTC%:z", &zone);
            point.set_tooltip_text(Some(&format!("When you opened Save a copy  ·  {offset}")));
            head.add(&point);
        }
        let first = RadioButton::with_mnemonic(options[0].label);
        for (i, choice) in options.into_iter().enumerate() {
            let button = if i == 0 {
                first.clone()
            } else {
                RadioButton::with_mnemonic_from_widget(&first, choice.label)
            };
            button.set_mode(false);
            active(button.upcast_ref(), button.is_active());
            button.set_tooltip_text(Some(match i {
                _ if choice.still => {
                    "One JPEG of the whole picture at the playhead, without zoom or controls"
                }
                0 => "All loaded clips on the playback timeline",
                1 => "Whole clips overlapping the 30 seconds before and after the playhead",
                _ => "Whole clips overlapping the two minutes before and after the playhead",
            }));
            let selected = current.clone();
            let size = size.clone();
            let span = span.clone();
            let zone = zone.clone();
            let hint = hint.clone();
            button.connect_toggled(move |button| {
                active(button.upcast_ref(), button.is_active());
                if button.is_active() {
                    selected.set(choice);
                    if choice.still {
                        size.set_text("1 JPEG");
                        size.set_tooltip_text(None);
                        span.set_text("Full picture without zoom or controls");
                        hint.set_text("New folder with a JPEG and an index");
                    } else {
                        choice.describe(&size, &span, &zone);
                        hint.set_text("New folder with full MP4s and an index");
                    }
                }
            });
            group.add(&button);
        }
    }
    head.add(&size);
    summary.add(&head);
    summary.add(&details);
    panel.pack_start(&summary, true, true, 0);
    prompt.set_extra_widget(&panel);
    panel.show_all();
    current
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn original_bounds_count_and_size_follow_half_open_windows() {
        // A clip ending exactly at the left edge or starting at the right
        // edge is excluded. A one-millisecond overlap keeps the entire file.
        let rows = [
            (0., 10.125, 1),
            (10.125, 100.125, 3),
            (90., 100.126, 5),
            (112., 190., 7),
            (130.125, 130.25, 11),
            (160.125, 250.125, 13),
            (250.125, 270., 17),
        ];
        let options = choices(rows.into_iter(), Some(130.125));
        assert_eq!(options.len(), 3);
        let [all, near, wider] = [options[0], options[1], options[2]];
        assert_eq!(
            (all.count, all.bytes, all.start, all.end),
            (7, 57, 0., 270.)
        );
        assert_eq!(
            (near.count, near.bytes, near.start, near.end),
            (3, 23, 90., 190.)
        );
        assert!(near.gaps);
        assert_eq!(
            (wider.count, wider.bytes, wider.start, wider.end),
            (5, 39, 10.125, 250.125)
        );
        assert_eq!(
            rows.iter()
                .filter(|&&(s, e, _)| near.includes(s, e))
                .map(|r| r.2)
                .collect::<Vec<_>>(),
            [5, 7, 11]
        );
    }

    #[test]
    fn no_duplicate_options_or_guessed_position_in_a_gap() {
        let rows = [(0., 1., 100), (1., 10., 500), (500., 510., 1000)];
        for at in [None, Some(f64::NAN), Some(10.), Some(499.)] {
            assert_eq!(choices(rows.into_iter(), at).len(), 1);
        }
        let options = choices(rows.into_iter(), Some(0.));
        assert_eq!(options.len(), 2);
        assert!(options[0].window.is_none());
        assert!(options[0].gaps);
        assert_eq!(options[1].count, 2);
        assert!(!options[1].gaps);
        assert_eq!(choices(rows[..2].iter().copied(), Some(5.)).len(), 1);
    }

    #[test]
    fn local_copy_summary_disambiguates_midnight_and_a_repeated_hour() {
        let span = choices([(-0.125, 0.25, 1)].into_iter(), None)[0].span(&glib::TimeZone::utc());
        assert_eq!(
            span,
            "1969-12-31  23:59:59.875  –  1970-01-01  00:00:00.250 +00:00"
        );
        let before = glib::DateTime::from_utc(2025, 11, 2, 5, 59, 58.)
            .unwrap()
            .to_unix() as f64;
        let zone = glib::TimeZone::new(Some("America/New_York"));
        let just_before = before + 1.9999;
        assert_eq!(timestamp(just_before, &zone), "2025-11-02  01:00:00.000");
        assert_eq!(offset_at(just_before, "%:z", &zone), "-05:00");
        let fall = choices([(before, before + 4., 1)].into_iter(), None)[0]
            .span(&glib::TimeZone::new(Some("America/New_York")));
        assert!(fall.contains("01:59:58.000 -04:00"));
        assert!(fall.contains("01:00:02.000 -05:00"));
        let repeated = |from| {
            choices([(from, from + 600., 1)].into_iter(), None)[0]
                .span(&glib::TimeZone::new(Some("America/New_York")))
        };
        assert!(repeated(before - 2998.).contains("01:20:00.000 -04:00"));
        assert!(repeated(before + 602.).contains("01:20:00.000 -05:00"));
    }
}
