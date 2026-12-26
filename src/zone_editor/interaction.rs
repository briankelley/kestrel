//! Gesture state lives in the draft. Moving the pointer never modifies the
//! committed rectangles, so cancelling is immediate and one drag is one undo.
use super::{rect, usable, zones, Cow, Draft, Frame, Point, Settings, Zone};

fn contains(z: &Zone, (x, y): Point) -> bool {
    x >= z.x && x <= z.x + z.w && y >= z.y && y <= z.y + z.h
}

#[derive(Clone, Copy, PartialEq)]
pub(super) enum Tool {
    Watch,
    Ignore,
    Edit,
}

#[derive(Clone, Copy, PartialEq, Debug)]
pub(super) enum Corner {
    TopLeft,
    TopRight,
    BottomLeft,
    BottomRight,
}

impl Corner {
    pub const ALL: [Self; 4] = [
        Self::TopLeft,
        Self::TopRight,
        Self::BottomLeft,
        Self::BottomRight,
    ];

    fn left(self) -> bool {
        matches!(self, Self::TopLeft | Self::BottomLeft)
    }

    fn top(self) -> bool {
        matches!(self, Self::TopLeft | Self::TopRight)
    }

    fn position(self, z: &Zone) -> Point {
        (
            if self.left() { z.x } else { z.x + z.w },
            if self.top() { z.y } else { z.y + z.h },
        )
    }

    // The hit area and the visible grip share a center, even on a frame edge.
    pub fn handle(self, z: &Zone, f: Frame) -> (f64, f64, f64) {
        let half = (0.2 * (z.w * f.w).min(z.h * f.h)).clamp(1.5, 4.);
        // Fit the pair together. At an edge a tiny zone may have no room
        // between its move target and the frame, so shift both grips inward.
        let axis = |start: f64, size: f64, length: f64, first: bool| {
            let margin = (half + 1.).min(length / 6.);
            let start = start * length;
            let width = size * length;
            let mut lo = start.max(margin);
            let mut hi = (start + width).min(length - margin);
            if lo >= start + width * 0.25 {
                lo = (start + width + margin).min(length - 3. * margin);
                hi = lo + margin * 2.;
            } else if hi <= start + width * 0.75 {
                hi = (start - margin).max(3. * margin);
                lo = hi - margin * 2.;
            } else if hi - lo < margin * 2. {
                let min = (lo + hi) / 2. - margin;
                lo = min.max(margin).min(length - margin * 3.);
                hi = lo + margin * 2.;
            }
            if first {
                lo
            } else {
                hi
            }
        };
        (
            axis(z.x, z.w, f.w, self.left()),
            axis(z.y, z.h, f.h, self.top()),
            half,
        )
    }

    fn hit(z: &Zone, f: Frame, (x, y): Point) -> Option<Self> {
        // Reserve the center for moving even the smallest zones.
        if (0.25..=0.75).contains(&((x - z.x) / z.w)) && (0.25..=0.75).contains(&((y - z.y) / z.h))
        {
            return None;
        }
        Self::ALL
            .into_iter()
            .filter_map(|corner| {
                let (cx, cy, _) = corner.handle(z, f);
                let distance = (x * f.w - cx).hypot(y * f.h - cy);
                (distance <= 10.).then_some((corner, distance))
            })
            .min_by(|a, b| a.1.total_cmp(&b.1))
            .map(|(corner, _)| corner)
    }
}

#[derive(Clone, Copy)]
enum Action {
    Draw,
    Move(usize),
    Resize(Corner),
}

#[derive(Clone, Copy)]
pub(super) struct Drag {
    frame: Frame,
    action: Action,
    start: Point,
    end: Point,
    moved: bool,
}

const STEP_X: f64 = 1. / zones::WIDTH as f64;
const STEP_Y: f64 = 1. / zones::HEIGHT as f64;

// Keep the opposite corner fixed. An imported rectangle smaller than one
// sample must still be movable without growing on the unedited axis.
fn adjust(start: f64, size: f64, delta: f64, near: Option<bool>, step: f64) -> (f64, f64) {
    if delta == 0. {
        return (start, size);
    }
    let min = step.min(size);
    match near {
        None => ((start + delta).clamp(0., 1. - size), size),
        Some(true) => {
            let far = start + size;
            let edge = (start + delta).clamp(0., far - min);
            if edge < far {
                (edge, far - edge)
            } else {
                // The original span can be smaller than one ULP at start.
                (start, size)
            }
        }
        Some(false) => (start, (size + delta).clamp(min, (1. - start).max(min))),
    }
}

fn transform(z: &Zone, (dx, dy): Point, corner: Option<Corner>) -> Zone {
    let (x, w) = adjust(z.x, z.w, dx, corner.map(Corner::left), STEP_X);
    let (y, h) = adjust(z.y, z.h, dy, corner.map(Corner::top), STEP_Y);
    Zone {
        x,
        y,
        w,
        h,
        exclude: z.exclude,
        sensitivity: z.sensitivity,
    }
}

impl Draft {
    pub(super) fn tool(&self) -> Tool {
        if self.selected.is_some() {
            Tool::Edit
        } else if self.exclude {
            Tool::Ignore
        } else {
            Tool::Watch
        }
    }

    pub(super) fn choose(&mut self, tool: Tool) {
        self.drag = None;
        if tool == Tool::Edit {
            self.selected = self
                .selected
                .or_else(|| self.settings.zones.len().checked_sub(1));
        } else {
            self.selected = None;
            self.exclude = tool == Tool::Ignore;
        }
    }

    pub(super) fn add_centered(&mut self) -> bool {
        if self.selected.is_some()
            || self.drag.is_some()
            || !matches!(self.slider, super::Slider::Idle)
        {
            return false;
        }
        self.remember();
        self.selected = Some(self.settings.zones.len());
        self.settings
            .zones
            .push(rect((0.375, 0.375), (0.625, 0.625), self.exclude));
        true
    }

    pub(super) fn cycle(&mut self, next: bool) {
        let n = self.settings.zones.len();
        if n > 0 {
            self.drag = None;
            self.selected = Some(if next {
                self.selected.map_or(0, |i| (i + 1) % n)
            } else {
                (self.selected.unwrap_or(0) + n - 1) % n
            });
        }
    }

    pub(super) fn cancel_interaction(&mut self) -> bool {
        self.drag.take().is_some() || self.selected.take().is_some()
    }

    pub(super) fn cancel_resized(&mut self, frame: Option<Frame>) -> bool {
        // The pointer positions must be measured against the same picture,
        // including its letterbox offsets, for the entire gesture.
        if self.drag.is_some_and(|d| Some(d.frame) != frame) {
            self.drag = None;
            return true;
        }
        false
    }

    pub(super) fn remove(&mut self, index: usize) {
        if self.drag.is_none() && index < self.settings.zones.len() {
            self.remember();
            self.settings.zones.remove(index);
            self.selected = None;
        }
    }

    pub(super) fn nudge(&mut self, x: i32, y: i32, resize: bool) {
        let Some(i) = self.selected else { return };
        if self.drag.is_some() {
            return;
        }
        let zone = &self.settings.zones[i];
        let adjusted = transform(
            zone,
            (f64::from(x) * STEP_X, f64::from(y) * STEP_Y),
            resize.then_some(Corner::BottomRight),
        );
        if &adjusted != zone {
            self.remember();
            self.settings.zones[i] = adjusted;
        }
    }

    fn hit(&self, point: Point) -> Option<usize> {
        self.settings.zones.iter().rposition(|z| contains(z, point))
    }

    fn action(&self, f: Frame, point: Point) -> Option<Action> {
        let Some(i) = self.selected else {
            return Some(Action::Draw);
        };
        let selected = &self.settings.zones[i];
        if let Some(corner) = Corner::hit(selected, f, point) {
            return Some(Action::Resize(corner));
        }
        // Page Up/Down can select a rectangle obscured by a later one.
        if contains(selected, point) {
            return Some(Action::Move(i));
        }
        self.hit(point).map(Action::Move)
    }

    pub(super) fn cursor(&self, f: Frame, point: Point) -> Option<&'static str> {
        let action = self
            .drag
            .map(|d| d.action)
            .or_else(|| self.action(f, point));
        Some(match action? {
            Action::Draw => "crosshair",
            Action::Move(_) => "move",
            Action::Resize(Corner::TopLeft | Corner::BottomRight) => "nwse-resize",
            Action::Resize(_) => "nesw-resize",
        })
    }

    pub(super) fn press(&mut self, f: Frame, point: Point, button: u32) {
        if self.drag.is_some() {
            return;
        }
        if button == 3 {
            if let Some(index) = self.hit(point) {
                self.remove(index);
            }
        } else if button == 1 {
            let Some(action) = self.action(f, point) else {
                self.selected = None;
                return;
            };
            if let Action::Move(index) = action {
                self.selected = Some(index);
            }
            self.drag = Some(Drag {
                frame: f,
                action,
                start: point,
                end: point,
                moved: false,
            });
        }
    }

    pub(super) fn drag_to(&mut self, f: Frame, point: Point, finish: bool) {
        let Some(drag) = &mut self.drag else { return };
        drag.end = point;
        let dx = (point.0 - drag.start.0) * f.w;
        let dy = (point.1 - drag.start.1) * f.h;
        drag.moved |= dx.abs().max(dy.abs()) >= 3.;
        if !finish {
            return;
        }
        if !drag.moved && matches!(drag.action, Action::Draw) {
            // Selecting takes a click. A drag in Watch or Ignore always draws
            // a new zone even if its first point is inside another rectangle.
            let start = drag.start;
            self.selected = self.hit(start);
        } else if let Cow::Owned(settings) = self.preview() {
            self.remember();
            self.settings = settings;
        }
        self.drag = None;
    }

    pub(super) fn preview(&self) -> Cow<'_, Settings> {
        let mut settings = Cow::Borrowed(&self.settings);
        let Some(drag) = self.drag.filter(|d| d.moved) else {
            return settings;
        };
        if let Some(i) = self.selected {
            let corner = match drag.action {
                Action::Resize(corner) => Some(corner),
                _ => None,
            };
            // A grip can be displaced from a tiny rectangle. Map the
            // remaining pointer travel to the edge's remaining travel,
            // preserving the original rectangle at the press point.
            let delta = if let Some(corner) = corner {
                let (x, y) = corner.position(&settings.zones[i]);
                let travel = |from: f64, to: f64, edge: f64| {
                    if to < from {
                        (to - from) / from * edge
                    } else if to > from {
                        (to - from) / (1. - from) * (1. - edge)
                    } else {
                        0.
                    }
                };
                (
                    travel(drag.start.0, drag.end.0, x),
                    travel(drag.start.1, drag.end.1, y),
                )
            } else {
                (drag.end.0 - drag.start.0, drag.end.1 - drag.start.1)
            };
            let zone = transform(&settings.zones[i], delta, corner);
            if zone != settings.zones[i] {
                settings.to_mut().zones[i] = zone;
            }
        } else {
            let zone = rect(drag.start, drag.end, self.exclude);
            if usable(&zone) {
                settings.to_mut().zones.push(zone);
            }
        }
        settings
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use kestrel_wall::changes::Sample;

    const F: Frame = Frame {
        left: 0.,
        top: 0.,
        w: 640.,
        h: 360.,
    };

    fn with_zone() -> Draft {
        let mut d = Draft::default();
        d.settings.zones.push(rect((0., 0.), (0.5, 0.5), false));
        d
    }

    #[test]
    fn resized_or_reletterboxed_picture_cancels_drawing_moving_and_resizing() {
        for changed in [
            Frame::fit((800, 360), 16. / 9.),
            Frame::fit((720, 480), 4. / 3.),
            None,
        ] {
            for (tool, start) in [
                (Tool::Watch, (0.25, 0.25)),
                (Tool::Edit, (0.25, 0.25)),
                (Tool::Edit, (0.5, 0.5)),
            ] {
                let mut d = with_zone();
                d.choose(tool);
                d.press(F, start, 1);
                assert!(!d.cancel_resized(Some(F)));
                d.drag_to(F, (0.75, 0.75), false);
                assert_ne!(*d.preview(), d.settings);
                assert!(d.cancel_resized(changed));
                d.drag_to(F, (0.75, 0.75), true);
                assert_eq!(d.settings, with_zone().settings);
                assert!(d.history.is_empty());
            }
        }
    }

    #[test]
    fn cycling_during_a_drag_never_applies_the_change_to_another_zone() {
        let mut d = with_zone();
        d.settings.zones.push(rect((0.6, 0.6), (0.8, 0.8), true));
        d.cycle(true);
        let initial = d.settings.clone();
        d.press(F, (0.25, 0.25), 1);
        d.drag_to(F, (0.45, 0.45), false);
        d.cycle(true);
        assert_eq!(d.selected, Some(1));
        d.drag_to(F, (0.45, 0.45), true);
        assert_eq!(d.settings, initial);
        assert!(d.history.is_empty());
    }

    #[test]
    fn every_rendered_corner_resizes_and_the_center_moves_tiny_edge_zones() {
        for w in [STEP_X, 0.0035, 0.012, 0.02] {
            for h in [STEP_Y, 0.0035, 0.022, 0.25] {
                for x in [0., 0.5, 1. - w] {
                    for y in [0., 0.5, 1. - h] {
                        let z = Zone {
                            x,
                            y,
                            w,
                            h,
                            exclude: false,
                            sensitivity: None,
                        };
                        assert!(Corner::hit(&z, F, (x + w / 2., y + h / 2.)).is_none());
                        for corner in Corner::ALL {
                            let (a, b, _) = corner.handle(&z, F);
                            assert_eq!(
                                Corner::hit(&z, F, (a / F.w, b / F.h)),
                                Some(corner),
                                "{z:?} at {a},{b}"
                            );
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn dragging_the_near_edge_keeps_a_subpixel_import_valid() {
        let mut d = Draft::default();
        let mut tiny = rect((0.5, 0.5), (0.6, 0.8), true);
        tiny.w = 1e-17;
        d.settings.zones.push(tiny.clone());
        d.settings.validate().unwrap();
        d.choose(Tool::Edit);
        let (x, y, _) = Corner::TopLeft.handle(&tiny, F);
        d.press(F, (x / F.w, y / F.h), 1);
        d.drag_to(F, (0.8, y / F.h), true);
        assert_eq!(d.settings.zones, [tiny]);
        d.settings.validate().unwrap();
    }

    #[test]
    fn displaced_resize_handles_reach_both_edges_without_jumping() {
        for corner in Corner::ALL {
            let mut d = Draft::default();
            let x = if corner.left() { 1. - STEP_X } else { 0. };
            let y = if corner.top() { 1. - STEP_Y } else { 0. };
            let z = rect((x, y), (x + STEP_X, y + STEP_Y), false);
            let (a, b, _) = corner.handle(&z, F);
            let start = (a / F.w, b / F.h);
            d.settings.zones.push(z.clone());
            d.choose(Tool::Edit);
            d.press(F, start, 1);
            d.drag_to(F, (0.5, 0.5), false);
            d.drag_to(F, start, false);
            assert_eq!(d.preview().zones, [z]);
            d.drag_to(
                F,
                (f64::from(!corner.left()), f64::from(!corner.top())),
                true,
            );
            let result = &d.settings.zones[0];
            for (actual, expected) in [
                (result.x, 0.),
                (result.y, 0.),
                (result.w, 1.),
                (result.h, 1.),
            ] {
                assert!((actual - expected).abs() < 1e-12, "{result:?}");
            }
            assert_eq!(d.history.len(), 1);
        }
    }

    #[test]
    fn small_zones_can_be_moved_between_their_corner_handles() {
        let mut d = Draft::default();
        d.settings
            .zones
            .push(rect((0., 0.), (STEP_X, STEP_Y), true));
        d.choose(Tool::Edit);
        let middle = (STEP_X / 2., STEP_Y / 2.);
        assert_eq!(d.cursor(F, middle), Some("move"));
        d.press(F, middle, 1);
        d.drag_to(F, (1., 1.), true);
        let zone = &d.settings.zones[0];
        assert_eq!((zone.x, zone.y), (1. - STEP_X, 1. - STEP_Y));
        assert_eq!((zone.w, zone.h), (STEP_X, STEP_Y));
        assert!(d.settings.validate().is_ok());
    }

    #[test]
    fn drawing_over_an_existing_zone_never_moves_it() {
        for tool in [Tool::Watch, Tool::Ignore] {
            let mut d = with_zone();
            d.choose(tool);
            let original = d.settings.zones[0].clone();
            d.press(F, (0.25, 0.25), 1);
            d.drag_to(F, (0.75, 0.75), true);
            assert!(d.tool() == tool);
            assert_eq!(d.settings.zones[0], original);
            assert_eq!(
                d.settings.zones[1],
                rect((0.25, 0.25), (0.75, 0.75), tool == Tool::Ignore)
            );
            // Small pointer jitter only selects the topmost zone.
            d.press(F, (0.4, 0.4), 1);
            d.drag_to(F, (0.401, 0.401), true);
            assert_eq!(d.selected, Some(1));
            assert_eq!(d.history.len(), 1);
            d.press(F, (0.4, 0.4), 3);
            assert_eq!(d.settings.zones, [original]);
            d.undo();
            assert_eq!(d.selected, Some(1));
            assert_eq!(d.settings.zones.len(), 2);
            assert!(d.cancel_interaction());
            assert!(d.tool() == tool);
        }
    }

    #[test]
    fn a_move_replaces_the_scored_rectangle_without_changing_the_original_until_release() {
        let mut d = with_zone();
        let original = d.settings.clone();
        let mut sample = Sample::default();
        sample.current[..10].fill(255);
        sample.previous = sample.current;
        assert!(sample.score(&original).triggered);
        d.choose(Tool::Edit);
        d.press(F, (0.25, 0.25), 1);
        for point in [(0.5, 0.5), (0.7, 0.55), (1., 1.)] {
            d.drag_to(F, point, false);
            assert!(!sample.score(&d.preview()).triggered);
            assert_eq!(d.settings, original);
            assert!(d.history.is_empty());
        }
        assert_eq!(d.preview().zones, [rect((0.5, 0.5), (1., 1.), false)]);
        d.drag_to(F, (1., 1.), true);
        assert_eq!(d.history.len(), 1);
        assert!(!sample.score(&d.settings).triggered);
        d.undo();
        assert_eq!(d.settings, original);
        assert_eq!(d.selected, Some(0));
    }

    #[test]
    fn all_corners_resize_without_flipping_the_zone_or_changing_its_kind() {
        for corner in Corner::ALL {
            let mut d = Draft::default();
            let initial = rect((0.25, 0.25), (0.75, 0.75), true);
            let (x, y) = corner.position(&initial);
            let fixed = (1. - x, 1. - y);
            d.settings.zones.push(initial.clone());
            d.choose(Tool::Edit);
            d.press(F, (x, y), 1);
            d.drag_to(F, (0.5, 0.5), false);
            let expected = rect(fixed, (0.5, 0.5), true);
            assert_eq!(d.preview().zones, std::slice::from_ref(&expected));
            assert_eq!(d.settings.zones, std::slice::from_ref(&initial));
            d.drag_to(F, (0.5, 0.5), true);
            assert_eq!(d.settings.zones, [expected]);
            d.undo();
            assert_eq!(d.settings.zones, [initial]);

            d.press(F, (x, y), 1);
            d.drag_to(F, fixed, true);
            let z = &d.settings.zones[0];
            assert!((z.w - STEP_X).abs() < 1e-10);
            assert!((z.h - STEP_Y).abs() < 1e-10);
            assert!(d.settings.validate().is_ok());
        }
    }

    #[test]
    fn escape_and_undo_during_a_drag_do_not_consume_history_or_commit_on_release() {
        let mut d = with_zone();
        d.choose(Tool::Edit);
        d.nudge(1, 0, false);
        let expected = d.settings.clone();
        for escape in [true, false] {
            d.press(F, (0.25, 0.25), 1);
            d.drag_to(F, (0.6, 0.7), false);
            assert_ne!(*d.preview(), expected);
            if escape {
                assert!(d.cancel_interaction());
            } else {
                d.undo();
            }
            d.drag_to(F, (0.6, 0.7), true);
            assert_eq!(d.settings, expected);
            assert_eq!(d.selected, Some(0));
            assert_eq!(d.history.len(), 1);
        }
        assert!(d.cancel_interaction());
        assert!(!d.cancel_interaction());
    }

    #[test]
    fn moving_a_selected_zone_under_another_keeps_the_selected_layer() {
        let mut draft = with_zone();
        let outer = rect((0., 0.), (0.875, 0.875), false);
        draft.settings.zones.push(outer.clone());
        draft.choose(Tool::Edit);
        draft.cycle(false);
        draft.press(F, (0.25, 0.25), 1);
        draft.drag_to(F, (0.375, 0.375), true);
        assert_eq!(draft.selected, Some(0));
        assert_eq!(
            draft.settings.zones[0],
            rect((0.125, 0.125), (0.625, 0.625), false)
        );
        assert_eq!(draft.settings.zones[1], outer);
        draft.undo();
        assert_eq!(draft.selected, Some(0));
        draft.press(F, (0.75, 0.75), 1);
        draft.drag_to(F, (0.75, 0.75), true);
        assert_eq!(draft.selected, Some(1));
        draft.cycle(true);
        draft.press(F, (0.25, 0.25), 3);
        assert_eq!(draft.settings.zones, with_zone().settings.zones);
    }

    #[test]
    fn enter_starts_one_editable_zone_with_the_chosen_tool() {
        for tool in [Tool::Watch, Tool::Ignore] {
            let mut d = Draft::default();
            d.choose(tool);
            assert!(d.add_centered());
            assert!(!d.add_centered());
            assert_eq!(d.settings.zones.len(), 1);
            assert_eq!(d.selected, Some(0));
            let zone = &d.settings.zones[0];
            assert_eq!((zone.x, zone.y, zone.w, zone.h), (0.375, 0.375, 0.25, 0.25));
            assert_eq!(zone.exclude, tool == Tool::Ignore);
            d.nudge(1, 0, false);
            d.nudge(0, -1, true);
            assert_eq!(d.settings.zones[0].x, 0.375 + STEP_X);
            assert_eq!(d.settings.zones[0].h, 0.25 - STEP_Y);
            d.settings.validate().unwrap();
            d.undo();
            d.undo();
            assert_eq!(d.selected, Some(0));
            d.undo();
            assert!(d.settings.zones.is_empty());
            assert!(d.tool() == tool);
            assert!(d.history.is_empty());
        }
    }

    #[test]
    fn adding_from_the_keyboard_never_interrupts_a_drag() {
        let mut d = with_zone();
        d.press(F, (0.5, 0.5), 1);
        assert!(!d.add_centered());
        assert!(d.selected.is_none());
        assert!(d.history.is_empty());
        d.drag_to(F, (1., 1.), true);
        assert_eq!(d.settings.zones.len(), 2);
        assert_eq!(d.settings.zones[1], rect((0.5, 0.5), (1., 1.), false));
    }

    #[test]
    fn keyboard_cycles_overlaps_and_uses_one_detector_cell_per_step() {
        let mut d = with_zone();
        let other = rect((0., 0.), (0.8, 0.8), true);
        d.settings.zones.push(other.clone());
        d.choose(Tool::Edit);
        assert_eq!(d.selected, Some(1));
        d.cycle(true);
        assert_eq!(d.selected, Some(0));
        d.nudge(-1, -1, false);
        assert!(d.history.is_empty());
        d.nudge(1, 1, false);
        d.nudge(-1, -1, true);
        let z = &d.settings.zones[0];
        assert_eq!(
            (z.x, z.y, z.w, z.h),
            (STEP_X, STEP_Y, 0.5 - STEP_X, 0.5 - STEP_Y)
        );
        assert_eq!(d.settings.zones[1], other);
        d.cycle(false);
        assert_eq!(d.selected, Some(1));
    }
}
