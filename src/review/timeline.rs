//! Annotations for the native scrubber. The scale still owns input, the
//! thumb and elapsed playback time. Hovering only reads the clip intervals.
mod motion;
use crate::model::Clip;
use gtk::{cairo, gdk, prelude::*, Overlay, Scale};
use std::{
    cell::{Cell, RefCell},
    rc::Rc,
    time::Duration,
};

struct Track {
    start: f64,
    span: f64,
    event: Option<f64>,
    pinned: bool,
    motion: Vec<motion::Run>,
    gaps: Vec<(f64, f64)>,
}

impl Track {
    // Archive queries order by start time. Carry the furthest covered end
    // across overlaps, including an entire clip nested in an earlier one.
    fn new(mut clips: impl Iterator<Item = (f64, f64)>, event: Option<f64>) -> Option<Self> {
        let (start, mut end) = clips.next()?;
        let mut gaps = Vec::new();
        for (from, to) in clips {
            // The MP4 timescale and recorder clock can round the same
            // boundary differently. Ignore seams below one clock tick.
            if from >= end + 0.001 {
                gaps.push((end - start, from - start));
            }
            end = end.max(to);
        }
        let span = end - start;
        (span.is_finite() && span > 0.).then_some(Self {
            start,
            span,
            event: event.map(|t| t - start),
            pinned: false,
            motion: Vec::new(),
            gaps,
        })
    }

    fn in_gap(&self, elapsed: f64) -> bool {
        let i = self.gaps.partition_point(|&(_, end)| end <= elapsed);
        self.gaps.get(i).is_some_and(|&(from, _)| from <= elapsed)
    }
}

pub(super) fn timestamp(when: f64, zone: &glib::TimeZone) -> String {
    format_timestamp(when, "%Y-%m-%d  %H:%M:%S", zone)
}

pub(super) fn format_timestamp(when: f64, format: &str, zone: &glib::TimeZone) -> String {
    let (seconds, millis) = timestamp_parts(when);
    let stamp = super::in_zone(seconds, format, zone);
    if stamp.is_empty() {
        return String::new();
    }
    format!("{stamp}.{millis:03}")
}

pub(super) fn timestamp_parts(when: f64) -> (i64, i64) {
    let ms = (when * 1000.).round() as i64;
    (ms.div_euclid(1000), ms.rem_euclid(1000))
}

#[derive(Default, Clone, Copy, PartialEq)]
struct Pointer {
    x: Option<f64>,
    dragging: bool,
    seek: Option<f64>,
}

impl Pointer {
    fn interrupt(&mut self) {
        // Keep tracking the held button until release, but hide both the
        // abandoned thumb target and its raw-pointer fallback.
        self.seek = None;
        self.x = None;
    }

    fn update(&mut self, event: &gdk::Event, scale: &Scale) {
        use gdk::EventType::*;
        match event.event_type() {
            ButtonPress if event.button() == Some(1) => self.dragging = true,
            ButtonRelease if event.button() == Some(1) => {
                self.dragging = false;
                self.seek = None;
            }
            LeaveNotify if !self.dragging => *self = Self::default(),
            GrabBroken => *self = Self::default(),
            MotionNotify | EnterNotify => (),
            _ => return,
        }
        if !matches!(event.event_type(), LeaveNotify | GrabBroken) {
            self.x = event.coords().and_then(|(x, y)| {
                (self.dragging
                    || ((0.0..f64::from(scale.allocated_width())).contains(&x)
                        && (0.0..f64::from(scale.allocated_height())).contains(&y)))
                .then_some(x)
            });
        }
    }
}

// Scrubbing across a long event can otherwise open a different file on
// every pointer sample. Retain just the newest target for each preview.
// Releasing the button commits the last position without waiting for a tick.
#[derive(Default)]
struct DragSeek {
    // Preserve the actual position while a speculative drag moves the thumb.
    before_preview: Cell<Option<f64>>,
    pending: Cell<Option<(f64, glib::SourceId)>>,
    interrupted: Cell<bool>,
}

impl DragSeek {
    fn discard(&self, scale: &Scale) {
        if let Some(position) = self.before_preview.take() {
            scale.set_value(position);
        }
        self.take();
    }

    fn take(&self) -> Option<f64> {
        self.before_preview.take();
        let (target, timer) = self.pending.take()?;
        timer.remove();
        Some(target)
    }

    fn preview(self: &Rc<Self>, target: f64, apply: &Rc<dyn Fn(f64)>) {
        let timer = if let Some((_, timer)) = self.pending.take() {
            timer
        } else {
            let weak = Rc::downgrade(self);
            let apply = apply.clone();
            glib::timeout_add_local_once(Duration::from_millis(120), move || {
                if let Some(seek) = weak.upgrade() {
                    if let Some((value, _)) = seek.pending.take() {
                        seek.before_preview.take();
                        apply(value);
                    }
                }
            })
        };
        self.pending.set(Some((target, timer)));
    }
}

/// Long motion runs retain an event-wide navigator above the precise
/// clip timeline. Its thumb never implies coverage in unloaded intervals.
pub(super) struct EventBar {
    pub widget: gtk::Box,
    pub scale: Scale,
    time: gtk::Label,
    event: RefCell<Option<crate::model::Event>>,
    pending: Cell<Option<glib::SourceId>>,
}

impl EventBar {
    pub fn new() -> Self {
        let widget = crate::widgets::row(8);
        let scale = Scale::with_range(gtk::Orientation::Horizontal, 0., 1., 1.);
        scale.set_draw_value(false);
        scale.set_tooltip_text(Some("Seek anywhere in this event. The timeline below shows the loaded clips for playback and saving."));
        if let Some(label) = scale.accessible() {
            label.set_name("Full motion event");
        }
        let time = crate::widgets::label("", "clock");
        widget.add(&crate::widgets::label("Full event", "footstrong"));
        widget.pack_start(&scale, true, true, 0);
        widget.add(&time);
        widget.show_all();
        widget.hide();
        widget.set_no_show_all(true);
        Self {
            widget,
            scale,
            time,
            event: RefCell::default(),
            pending: Cell::default(),
        }
    }

    pub fn cancel_seek(&self) {
        if let Some(timer) = self.pending.take() {
            timer.remove();
        }
    }

    pub fn clear(&self) {
        self.cancel_seek();
        self.event.take();
        self.widget.hide();
    }

    pub fn show(&self, event: &crate::model::Event, at: f64) {
        self.clear();
        self.scale.set_sensitive(true);
        self.scale
            .set_range(0., event.exact_end - event.exact_start);
        self.event.replace(Some(event.clone()));
        self.position(at);
        self.widget.show();
    }

    pub fn current(&self) -> Option<crate::model::Event> {
        self.event.borrow().clone()
    }

    pub fn seeking(&self) -> bool {
        let timer = self.pending.take();
        let seeking = timer.is_some();
        self.pending.set(timer);
        seeking
    }

    pub fn position(&self, at: f64) {
        if self.seeking() {
            return;
        }
        if let Some(event) = self.event.borrow().as_ref() {
            self.scale.set_value(at - event.exact_start);
            let text = format!(
                "{}  /  {}",
                super::stamp(self.scale.value()),
                super::stamp(event.exact_end - event.exact_start)
            );
            if self.time.text() != text {
                self.time.set_text(&text);
            }
        }
    }

    pub fn connect(&self, weak: std::rc::Weak<super::Review>) {
        self.scale.connect_change_value(move |scale, _, value| {
            let Some(review) = weak.upgrade() else {
                return glib::Propagation::Stop;
            };
            let bar = &review.event_bar;
            if review.scanning.borrow().is_some()
                || review.clip_list.get() == super::ClipList::Refreshing
            {
                return glib::Propagation::Stop;
            }
            let Some(event) = bar.current() else {
                return glib::Propagation::Stop;
            };
            review.timeline.cancel_seek();
            bar.cancel_seek();
            let value = value.clamp(0., event.exact_end - event.exact_start);
            let at = event.exact_start + value;
            bar.position(at);
            let weak = weak.clone();
            bar.pending.set(Some(glib::timeout_add_local_once(
                Duration::from_millis(120),
                move || {
                    let Some(review) = weak.upgrade() else { return };
                    review.event_bar.pending.take();
                    review.shift_window(event, at, false, false);
                },
            )));
            scale.set_value(value);
            glib::Propagation::Stop
        });
    }
}

pub(super) struct Timeline {
    pub widget: Overlay,
    pub motion: gtk::Button,
    scale: Scale,
    annotations: gtk::Box,
    track: Rc<RefCell<Option<Track>>>,
    pointer: Rc<Cell<Pointer>>,
    seek: Rc<DragSeek>,
}

impl Timeline {
    pub fn new(scale: &Scale) -> Self {
        let widget = Overlay::new();
        // GTK maps a click to the trough's *inner* width, which differs by
        // theme. Give this scale a borderless track and a centered 16 px
        // thumb so the hover clock and actual seek use the same endpoints.
        let geometry = gtk::CssProvider::new();
        geometry
            .load_from_data(b"
                scale { padding-left: 12px; padding-right: 12px; }
                scale trough { margin: 0; padding: 0; border-width: 0; }
                scale slider { padding: 0; min-width: 14px; min-height: 14px; border-width: 1px; margin: -8px; }
            ")
            .expect("Built-in timeline CSS");
        scale
            .style_context()
            .add_provider(&geometry, gtk::STYLE_PROVIDER_PRIORITY_APPLICATION + 1);
        // Use the old scale mark's space above the trough for the clock.
        scale.set_margin_top(11);
        scale.set_height_request(28);
        widget.add(scale);
        // Use a windowless widget. GtkOverlay makes its own layer pass
        // through, but a DrawingArea adds another GDK window that intercepts
        // pointer events before they ever reach the native scrubber.
        let annotations = gtk::Box::new(gtk::Orientation::Horizontal, 0);
        widget.add_overlay(&annotations);
        widget.set_overlay_pass_through(&annotations, true);
        let track = Rc::new(RefCell::new(None::<Track>));
        let pointer = Rc::new(Cell::new(Pointer::default()));
        let seek = Rc::new(DragSeek::default());
        let drag = seek.clone();
        let data = track.clone();
        let hover = pointer.clone();
        let slider = scale.clone();
        let zone = glib::TimeZone::local();
        annotations.connect_draw(move |_, cr| {
            if let Some(track) = data.borrow().as_ref() {
                draw(cr, &slider, track, hover.get(), &zone);
            }
            glib::Propagation::Proceed
        });
        scale.add_events(
            gdk::EventMask::POINTER_MOTION_MASK
                | gdk::EventMask::ENTER_NOTIFY_MASK
                | gdk::EventMask::LEAVE_NOTIFY_MASK,
        );
        let hover = pointer.clone();
        let layer = annotations.downgrade();
        scale.connect_event(move |scale, event| {
            let mut next = hover.get();
            next.update(event, scale);
            if next.dragging && drag.interrupted.get() {
                next.interrupt();
            }
            if hover.replace(next) != next {
                if let Some(layer) = layer.upgrade() {
                    layer.queue_draw();
                }
            }
            glib::Propagation::Proceed
        });
        // Dragging a thumb off-center and GTK's fine adjustment mode both
        // shift the requested seek away from the raw pointer coordinate.
        let hover = pointer.clone();
        let layer = annotations.downgrade();
        let drag = seek.clone();
        scale.connect_change_value(move |_, _, value| {
            let mut p = hover.get();
            if p.dragging && !drag.interrupted.get() {
                p.seek = Some(value);
                hover.set(p);
                if let Some(layer) = layer.upgrade() {
                    layer.queue_draw();
                }
            }
            glib::Propagation::Proceed
        });
        let layer = annotations.downgrade();
        scale.connect_value_changed(move |_| {
            if let Some(layer) = layer.upgrade() {
                layer.queue_draw();
            }
        });
        let hover = pointer.clone();
        scale.connect_unmap(move |_| hover.set(Pointer::default()));
        let motion = crate::widgets::button(
            "pulse",
            "Next motion",
            "Jump between blue motion marks  (Shift + ← or →)",
        );
        crate::widgets::class(&motion, "motion-link");
        motion.show_all();
        motion.hide();
        motion.set_no_show_all(true);
        Self {
            widget,
            motion,
            scale: scale.clone(),
            annotations,
            track,
            pointer,
            seek,
        }
    }

    pub fn connect_seek(&self, apply: impl Fn(f64) + 'static) {
        let apply: Rc<dyn Fn(f64)> = Rc::new(apply);
        let seek = self.seek.clone();
        let commit = apply.clone();
        self.scale.connect_event(move |scale, event| {
            use gdk::EventType::*;
            match event.event_type() {
                ButtonPress if event.button() == Some(1) => seek.interrupted.set(false),
                ButtonRelease if event.button() == Some(1) => {
                    if let Some(value) = seek.take() {
                        commit(value);
                    }
                }
                GrabBroken => {
                    seek.discard(scale);
                }
                _ => {}
            }
            glib::Propagation::Proceed
        });
        let seek = self.seek.clone();
        self.scale.connect_unmap(move |scale| {
            seek.discard(scale);
        });
        let seek = self.seek.clone();
        let pointer = self.pointer.clone();
        self.scale.connect_change_value(move |scale, _, value| {
            if !pointer.get().dragging {
                apply(value);
            } else if !seek.interrupted.get() {
                if seek.before_preview.get().is_none() {
                    seek.before_preview.set(Some(scale.value()));
                }
                scale.set_value(value);
                seek.preview(scale.value(), &apply);
            }
            glib::Propagation::Stop
        });
    }

    pub fn dragging(&self) -> bool {
        let pointer = self.pointer.get();
        pointer.dragging && pointer.seek.is_some() && !self.seek.interrupted.get()
    }

    pub fn cancel_seek(&self) {
        self.seek.discard(&self.scale);
        let mut pointer = self.pointer.get();
        if pointer.dragging {
            // A different keyboard command or a new set of clips superseded
            // this drag. Its release must never operate on the new camera.
            self.seek.interrupted.set(true);
            pointer.interrupt();
            self.pointer.set(pointer);
            self.annotations.queue_draw();
        }
    }

    pub fn set(&self, clips: &[Clip], event: Option<f64>) {
        self.cancel_seek();
        let Some(mut track) = Track::new(clips.iter().map(|c| (c.start, c.end)), event) else {
            return self.clear();
        };
        track.motion = motion::runs(clips, track.start, &track.gaps);
        self.motion.set_visible(!track.motion.is_empty());
        self.motion.set_label(if track.motion.len() == 1 {
            "Motion"
        } else {
            "Next motion"
        });
        self.scale.set_range(0., track.span);
        self.track.replace(Some(track));
        self.annotations.queue_draw();
    }

    pub fn pin(&self, clips: &[Clip], when: f64) {
        self.set(clips, Some(when));
        if let Some(track) = self.track.borrow_mut().as_mut() {
            track.pinned = true;
        }
    }

    pub fn clear(&self) {
        self.cancel_seek();
        if !self.pointer.get().dragging {
            self.pointer.set(Pointer::default());
        }
        self.track.take();
        self.motion.hide();
        self.scale.set_range(0., 1.);
        self.scale.set_value(0.);
        self.annotations.queue_draw();
    }

    pub fn retained_marker(&self, clip: usize, offset: f64) -> Option<f64> {
        self.track
            .borrow()
            .as_ref()?
            .motion
            .iter()
            .find(|run| run.clip == clip && (run.offset - offset).abs() < 0.000_001)
            .map(|run| run.start)
    }

    pub fn motion_target(&self, back: bool, marker: Option<f64>) -> Option<(usize, f64)> {
        let track = self.track.borrow();
        let track = track.as_ref()?;
        motion::target(&track.motion, &track.gaps, self.scale.value(), back, marker)
    }

    pub fn duration(&self) -> f64 {
        self.track.borrow().as_ref().map_or(0., |t| t.span)
    }
}

// The scale's trough is centered within its symmetric theme padding.
struct Axis {
    origin: f64,
    length: f64,
    span: f64,
}

impl Axis {
    fn new(width: f64, trough: f64, span: f64, reversed: bool) -> Self {
        let left = (width - trough) / 2.;
        let (origin, length) = if reversed {
            (left + trough, -trough)
        } else {
            (left, trough)
        };
        Self {
            origin,
            length,
            span,
        }
    }

    fn x(&self, elapsed: f64) -> f64 {
        self.origin + self.length * (elapsed / self.span).clamp(0., 1.)
    }

    fn elapsed(&self, x: f64) -> f64 {
        self.span * ((x - self.origin) / self.length).clamp(0., 1.)
    }
}

const MINT: (f64, f64, f64) = (0.49, 0.94, 0.77);
const BLUE: (f64, f64, f64) = (0.43, 0.76, 1.);
const AMBER: (f64, f64, f64) = (1., 0.71, 0.44);

fn caption(cr: &cairo::Context, text: &str, x: f64, width: f64) {
    let Ok(size) = cr.text_extents(text) else {
        return;
    };
    let left = (x - size.width() / 2.)
        .min(width - size.width() - 2.)
        .max(2.);
    cr.move_to(left.round(), 12.);
    let _ = cr.show_text(text);
}

fn draw(
    cr: &cairo::Context,
    scale: &Scale,
    track: &Track,
    pointer: Pointer,
    zone: &glib::TimeZone,
) {
    let width = f64::from(scale.allocated_width());
    let trough = f64::from(scale.range_rect().width());
    if trough <= 0. || width <= 0. {
        return;
    }
    let reversed = scale.is_inverted()
        ^ (scale.is_flippable() && scale.direction() == gtk::TextDirection::Rtl);
    let axis = Axis::new(width, trough, track.span, reversed);
    let center = f64::from(scale.margin_top()) + f64::from(scale.allocated_height()) / 2.;
    let _ = cr.save();
    cr.select_font_face("Sans", cairo::FontSlant::Normal, cairo::FontWeight::Normal);
    cr.set_font_size(12.);
    cr.set_source_rgb(BLUE.0, BLUE.1, BLUE.2);
    for run in &track.motion {
        let (a, b) = (axis.x(run.start), axis.x(run.end));
        cr.rectangle(a.min(b) - 1., center.round() + 9., (a - b).abs() + 2., 3.);
    }
    let _ = cr.fill();
    cr.set_source_rgb(AMBER.0, AMBER.1, AMBER.2);
    for &(from, to) in &track.gaps {
        let (a, b) = (axis.x(from), axis.x(to));
        cr.rectangle(a.min(b), center.round() + 9., (a - b).abs(), 3.);
    }
    let _ = cr.fill();
    if !track.gaps.is_empty() && pointer.x.is_none() && width >= 240. {
        let text = match track.gaps.len() {
            1 => "1 gap".into(),
            n => format!("{n} gaps"),
        };
        let x = if track.event.is_some_and(|t| axis.x(t) > width / 2.) {
            0.
        } else {
            width
        };
        caption(cr, &text, x, width);
    }
    let clock = pointer.x.is_none() && width >= 440.;
    if clock {
        let at = (track.start + scale.value()).floor() as i64;
        let text = super::in_zone(at, "%b %-d, %Y   %H:%M:%S", zone);
        cr.set_source_rgb(0.84, 0.88, 0.94);
        caption(cr, &text, width / 2., width);
    }
    if let Some(start) = track.event {
        let x = axis.x(start);
        cr.set_source_rgb(MINT.0, MINT.1, MINT.2);
        cr.move_to(x - 4., 15.);
        cr.line_to(x + 4., 15.);
        cr.line_to(x, 21.);
        cr.close_path();
        let _ = cr.fill();
        // Always keep the triangle, but avoid drawing its caption over
        // the playhead clock on a short clip with a long lead-in.
        if pointer.x.is_none() && (!clock || (x - width / 2.).abs() >= 160.) {
            let label = if track.pinned {
                "Pinned time"
            } else if start <= -1. {
                "Event before clip"
            } else if start > track.span {
                "Event after clip"
            } else {
                "Event start"
            };
            caption(cr, label, x, width);
        }
    }
    if let Some(x) = pointer.x {
        let elapsed = pointer
            .seek
            .unwrap_or_else(|| axis.elapsed(x))
            .clamp(0., track.span);
        let x = axis.x(elapsed);
        let mut text = timestamp(track.start + elapsed, zone);
        let tolerance = (2. * axis.span / axis.length.abs()).clamp(0.05, 0.5);
        let after = track
            .motion
            .partition_point(|run| run.end + tolerance < elapsed);
        if track.in_gap(elapsed) {
            text.push_str("   ·   No recording");
            cr.set_source_rgb(AMBER.0, AMBER.1, AMBER.2);
        } else if track
            .motion
            .get(after)
            .is_some_and(|run| run.start <= elapsed + tolerance)
        {
            text.push_str("   ·   Motion");
            cr.set_source_rgb(BLUE.0, BLUE.1, BLUE.2);
        } else {
            cr.set_source_rgb(0.91, 0.94, 0.98);
        }
        caption(cr, &text, x, width);
        cr.rectangle(x.floor(), 15., 1., center - 11.);
        let _ = cr.fill();
    }
    let _ = cr.restore();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn interrupted_drag_hides_the_stale_hover_until_release() {
        let mut pointer = Pointer {
            x: Some(30.),
            dragging: true,
            seek: Some(20.),
        };
        pointer.interrupt();
        assert!(pointer.dragging && pointer.x.is_none() && pointer.seek.is_none());
    }

    #[test]
    fn coverage_merges_overlapping_nested_and_touching_intervals() {
        let clips = [
            (100.25, 140.25),
            (102., 104.),
            (125., 161.),
            (161., 190.),
            (192.5, 400.25),
            (200., 300.),
        ];
        let t = Track::new(clips.into_iter(), Some(105.)).unwrap();
        assert_eq!(t.span, 300.);
        assert_eq!(t.event, Some(4.75));
        assert_eq!(t.gaps, [(89.75, 92.25)]);
        for elapsed in [0., 4., 61., 89.749, 92.25, 150., 300.] {
            assert!(!t.in_gap(elapsed));
        }
        for elapsed in [89.75, 90., 92.249] {
            assert!(t.in_gap(elapsed));
        }
    }

    #[test]
    fn segment_clock_rounding_does_not_create_spurious_gaps() {
        let base = 1_700_000_000.;
        let clips = [
            (base, base + 10.),
            (base + 10.000_4, base + 20.),
            (base + 20.125, base + 30.),
        ];
        let track = Track::new(clips.into_iter(), None).unwrap();
        assert_eq!(track.gaps, [(20., 20.125)]);
    }

    #[test]
    fn short_clips_and_long_recordings_keep_their_exact_wall_time() {
        assert!(Track::new(std::iter::empty(), None).is_none());
        let t = Track::new([(5., 5.125)].into_iter(), None).unwrap();
        assert_eq!(t.span, 0.125);
        assert!(t.event.is_none() && t.gaps.is_empty());
        let clips = [(0., 10.), (100., 200.), (3600., 7300.), (86_390., 86_410.)];
        let t = Track::new(clips.into_iter(), Some(3600.)).unwrap();
        assert_eq!(t.span, 86_410.);
        assert_eq!(t.event, Some(3600.));
        assert_eq!(t.gaps.len(), 3);
        assert!(t.in_gap(10.) && t.in_gap(2599.) && t.in_gap(86_389.));
        assert!(!t.in_gap(100.) && !t.in_gap(3600.) && !t.in_gap(86_390.));
    }

    #[test]
    fn pointer_and_marks_use_the_same_padded_axis_in_either_direction() {
        for reversed in [false, true] {
            let axis = Axis::new(624., 600., 300., reversed);
            assert_eq!(axis.x(0.), if reversed { 612. } else { 12. });
            assert_eq!(axis.x(150.), 312.);
            for t in [0., 0.5, 5., 60., 123.25, 300.] {
                assert!((axis.elapsed(axis.x(t)) - t).abs() < 1e-9);
            }
            assert_eq!(axis.elapsed(-20.), if reversed { 300. } else { 0. });
            assert_eq!(axis.elapsed(700.), if reversed { 0. } else { 300. });
        }
    }

    #[test]
    fn hover_time_uses_the_local_date_including_millisecond_rollover() {
        let zone = glib::TimeZone::new(Some("-07:00"));
        assert_eq!(timestamp(25_199.123, &zone), "1969-12-31  23:59:59.123");
        assert_eq!(timestamp(25_199.999_9, &zone), "1970-01-01  00:00:00.000");
        assert_eq!(
            timestamp(-0.25, &glib::TimeZone::utc()),
            "1969-12-31  23:59:59.750"
        );
    }
}
