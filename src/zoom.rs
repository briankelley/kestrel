//! Digital zoom in displayed video coordinates, independent of tile size.
pub use pointer::connect;

#[derive(Clone, Copy)]
pub enum Adjustment {
    Scroll(f64, (f64, f64)),
    Pan(f64, f64),
}

// Keyboard movement is relative to the fitted image. Looking to the right
// moves the picture to the left, just as a leftward drag would.
pub fn focused_key(
    key: gtk::gdk::keys::Key,
    shift: bool,
    size: (i32, i32),
    aspect: f64,
) -> Option<Adjustment> {
    use gtk::gdk::keys::constants as k;
    let (w, h) = fitted(size, aspect);
    let center = (f64::from(size.0) / 2., f64::from(size.1) / 2.);
    Some(match key {
        k::plus | k::equal | k::KP_Add => Adjustment::Scroll(1., center),
        k::minus | k::KP_Subtract => Adjustment::Scroll(-1., center),
        k::BackSpace if !shift => Adjustment::Scroll(-12., center),
        k::Left if shift => Adjustment::Pan(w * 0.15, 0.),
        k::Right if shift => Adjustment::Pan(-w * 0.15, 0.),
        k::Up if shift => Adjustment::Pan(0., h * 0.15),
        k::Down if shift => Adjustment::Pan(0., -h * 0.15),
        _ => return None,
    })
}

#[derive(Default, Debug, Clone, Copy, PartialEq)]
pub struct Zoom {
    steps: f64,
    // Distance from the enlarged image's origin to the viewport, in viewport units.
    left: f64,
    top: f64,
}

impl Zoom {
    pub fn scale(&self) -> f64 {
        (self.steps / 4.0).exp2()
    }

    pub fn adjust(&mut self, change: Adjustment, size: (i32, i32), aspect: f64) -> bool {
        match change {
            Adjustment::Scroll(steps, pointer) => self.scroll(steps, anchor(pointer, size, aspect)),
            Adjustment::Pan(dx, dy) => {
                let (width, height) = fitted(size, aspect);
                if !dx.is_finite() || !dy.is_finite() || width <= 0. || height <= 0. {
                    return false;
                }
                // Move the picture with the pointer. Distances are relative to
                // the visible video, excluding any letterbox or pillarbox bars.
                let limit = self.scale() - 1.;
                let previous = *self;
                self.left = (self.left - dx / width).clamp(0., limit);
                self.top = (self.top - dy / height).clamp(0., limit);
                *self != previous
            }
        }
    }

    pub fn scroll(&mut self, steps: f64, (x, y): (f64, f64)) -> bool {
        if !steps.is_finite() || !x.is_finite() || !y.is_finite() {
            return false;
        }
        let next = (self.steps + steps).clamp(0.0, 12.0);
        if next == self.steps {
            return false;
        }
        let old = self.scale();
        self.steps = next;
        let scale = self.scale();
        // Keep the same source point under the cursor until we hit an edge.
        let shift = |offset: f64, anchor: f64| {
            ((offset + anchor) * scale / old - anchor).clamp(0.0, scale - 1.0)
        };
        self.left = shift(self.left, x);
        self.top = shift(self.top, y);
        true
    }

    // gltransformation scales around the center, then moves the picture.
    pub fn translation(&self) -> (f32, f32) {
        let center = (self.scale() - 1.0) / 2.0;
        ((center - self.left) as f32, (center - self.top) as f32)
    }

    pub fn crop(&self, width: i32, height: i32) -> [i32; 4] {
        let edges = |size: i32, offset: f64| {
            let span = (size as f64 / self.scale()).round().max(1.0) as i32;
            let start = (offset * size as f64 / self.scale()).round() as i32;
            let start = start.min(size - span);
            (start, size - span - start)
        };
        let (left, right) = edges(width, self.left);
        let (top, bottom) = edges(height, self.top);
        [left, right, top, bottom]
    }
}

fn fitted((w, h): (i32, i32), aspect: f64) -> (f64, f64) {
    let (w, h) = (w as f64, h as f64);
    (w.min(h * aspect), h.min(w / aspect))
}

/// Map a point in the tile to a point in its fitted video. A wheel event
/// in a black bar targets the nearest edge of the picture.
pub fn anchor((x, y): (f64, f64), (w, h): (i32, i32), aspect: f64) -> (f64, f64) {
    let (width, height) = fitted((w, h), aspect);
    let (w, h) = (w as f64, h as f64);
    (
        ((x - w / 2.0) / width + 0.5).clamp(0.0, 1.0),
        ((y - h / 2.0) / height + 0.5).clamp(0.0, 1.0),
    )
}

mod pointer {
    //! Single clicks stay immediate on the unzoomed wall. While magnified,
    //! wait for release so panning cannot also change views or toggle playback.
    use super::Adjustment;
    use gtk::{gdk, prelude::*};
    use std::{cell::Cell, rc::Rc};

    struct Press {
        picture: glib::WeakRef<gtk::Widget>,
        revision: u64,
        last: (f64, f64),
        dragging: bool,
    }

    pub fn connect(
        surface: &gtk::EventBox,
        pan_target: impl Fn() -> Option<(gtk::Widget, u64)> + 'static,
        click: impl Fn(u32) + 'static,
        adjust: impl Fn(Adjustment) -> bool + 'static,
    ) {
        use gdk::EventMask as Mask;
        use glib::Propagation::Stop;
        surface.add_events(
            Mask::BUTTON_PRESS_MASK
                | Mask::BUTTON_RELEASE_MASK
                | Mask::BUTTON1_MOTION_MASK
                | Mask::SCROLL_MASK
                | Mask::SMOOTH_SCROLL_MASK,
        );
        let pending = Rc::new(Cell::new(None::<Press>));
        let current = Rc::new(pan_target);
        let target = current.clone();
        let click = Rc::new(click);
        let adjust = Rc::new(adjust);
        let press = pending.clone();
        let immediate = click.clone();
        surface.connect_button_press_event(move |_, event| {
            // GDK also emits a double or triple event after a regular press.
            if event.event_type() == gdk::EventType::ButtonPress {
                let picture = if event.button() == 1 { target() } else { None };
                if let Some((picture, revision)) = picture {
                    press.set(Some(Press {
                        picture: picture.downgrade(),
                        revision,
                        last: event.position(),
                        dragging: false,
                    }));
                } else {
                    if matches!(event.button(), 1 | 3) {
                        press.set(None);
                    }
                    immediate(event.button());
                }
            }
            Stop
        });

        // Motion events can be coalesced. Also account for the final distance
        // on release, including when the drag ended outside the original tile.
        let press = pending.clone();
        let pan = adjust.clone();
        let update = Rc::new(
            move |tile: &gtk::EventBox, (x, y): (f64, f64), released: bool| {
                let Some(p) = press.take() else { return };
                // The same widget can show a new keyboard viewport. Never
                // interpret a release from the old one as a click or a pan.
                let Some(picture) = p.picture.upgrade() else {
                    return;
                };
                if current() != Some((picture, p.revision)) {
                    return;
                }
                let (a, b) = p.last;
                if p.dragging || tile.drag_check_threshold(a as i32, b as i32, x as i32, y as i32) {
                    if !released {
                        press.set(Some(Press {
                            last: (x, y),
                            dragging: true,
                            ..p
                        }));
                    }
                    if pan(Adjustment::Pan(x - a, y - b)) && !released {
                        // Continue only the gesture's own successful movement.
                        // A resize or unmap during the callback may cancel it.
                        if let (Some(mut drag), Some((widget, revision))) =
                            (press.take(), current())
                        {
                            if drag.picture.upgrade() == Some(widget) {
                                drag.revision = revision;
                                press.set(Some(drag));
                            }
                        }
                    }
                } else if released {
                    click(1);
                } else {
                    press.set(Some(p));
                }
            },
        );
        let motion = update.clone();
        surface.connect_motion_notify_event(move |tile, event| {
            motion(tile, event.position(), false);
            Stop
        });
        surface.connect_button_release_event(move |tile, event| {
            if event.button() == 1 {
                update(tile, event.position(), true);
            }
            Stop
        });
        let press = pending.clone();
        surface.connect_scroll_event(move |_, event| {
            let steps = match event.direction() {
                gdk::ScrollDirection::Up => 1.,
                gdk::ScrollDirection::Down => -1.,
                gdk::ScrollDirection::Smooth => -event.delta().1,
                _ => 0.,
            };
            scroll(&press, steps, event.position(), &*adjust);
            Stop
        });
        let press = pending.clone();
        surface.connect_grab_broken_event(move |_, _| {
            press.set(None);
            glib::Propagation::Proceed
        });
        let press = pending.clone();
        surface.connect_unmap(move |_| press.set(None));
        let size = Cell::new(None);
        surface.connect_size_allocate(move |_, rect| {
            if size.replace(Some(*rect)) != Some(*rect) {
                pending.set(None);
            }
        });
    }

    fn scroll<T>(
        press: &Cell<Option<T>>,
        steps: f64,
        position: (f64, f64),
        adjust: impl FnOnce(Adjustment) -> bool,
    ) {
        if steps != 0. && adjust(Adjustment::Scroll(steps, position)) {
            press.set(None);
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn a_scroll_at_the_zoom_limit_keeps_the_pan() {
            let mut zoom = crate::zoom::Zoom::default();
            let press = Cell::new(Some(()));
            zoom.scroll(12., (0.5, 0.5));
            for steps in [1., 0., -1.] {
                scroll(&press, steps, (50., 50.), |change| {
                    zoom.adjust(change, (100, 100), 1.)
                });
                assert_eq!(press.get().is_some(), steps >= 0.);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn focused_keys_leave_camera_selection_alone_and_travel_the_same_distance_with_bars() {
        use gtk::gdk::keys::constants as k;
        for size in [(800, 600), (1200, 400)] {
            let key = |k, shift| focused_key(k, shift, size, 2.);
            assert!(key(k::Right, false).is_none());
            assert!(key(k::_0, false).is_none());
            let mut z = Zoom::default();
            let mut press = |k, shift| {
                z.adjust(key(k, shift).unwrap(), size, 2.);
                z.crop(800, 400)
            };
            for _ in 0..3 {
                press(k::plus, true);
            }
            assert_eq!(press(k::KP_Add, false), [200, 200, 100, 100]);
            assert_eq!(press(k::Right, true), [260, 140, 100, 100]);
            assert_eq!(press(k::Up, true), [260, 140, 70, 130]);
            assert_eq!(press(k::BackSpace, false), [0; 4]);
        }
    }

    #[test]
    fn anchors_follow_the_picture_including_letterbox_and_pillarbox() {
        assert_eq!(anchor((200., 175.), (800, 600), 2.), (0.25, 0.1875));
        assert_eq!(anchor((200., 10.), (800, 600), 2.), (0.25, 0.));
        assert_eq!(anchor((700., 300.), (800, 400), 1.), (1., 0.75));
        assert_eq!(anchor((300., 300.), (800, 400), 1.), (0.25, 0.75));
    }

    #[test]
    fn both_renderers_hold_the_cursor_point_across_wheel_steps() {
        let mut z = Zoom::default();
        for _ in 0..8 {
            z.scroll(0.5, (0.25, 0.75));
        }
        assert_eq!(z.scale(), 2.0);
        assert_eq!(z.translation(), (0.25, -0.25));
        assert_eq!(z.crop(1920, 1080), [240, 720, 405, 135]);
        z.scroll(4., (0.5, 0.5));
        assert_eq!(z.crop(1920, 1080), [480, 960, 540, 270]);
        z.scroll(-4., (0.5, 0.5));
        assert_eq!(z.crop(1920, 1080), [240, 720, 405, 135]);
    }

    #[test]
    fn pan_tracks_pointer_inside_bars_and_clamps_without_losing_scale() {
        for (size, aspect) in [((800, 600), 2.), ((1200, 400), 2.)] {
            let mut z = Zoom::default();
            let pan = Adjustment::Pan(200., -100.);
            assert!(!z.adjust(pan, size, aspect));
            z.scroll(4., (0.5, 0.5));
            assert!(z.adjust(pan, size, aspect));
            assert_eq!(z.translation(), (0.25, -0.25));
            assert_eq!(z.crop(1600, 800), [200, 600, 300, 100]);
            assert!(z.adjust(Adjustment::Pan(4000., -4000.), size, aspect));
            assert_eq!(z.translation(), (0.5, -0.5));
            assert!(!z.adjust(pan, size, aspect));
            assert!(z.adjust(Adjustment::Pan(-200., 100.), size, aspect));
            assert_eq!(z.translation(), (0.25, -0.25));
            assert_eq!(z.scale(), 2.);
            assert!(!z.adjust(Adjustment::Pan(f64::NAN, 2.), size, aspect));
            assert!(!z.adjust(pan, (0, 0), aspect));
            z.scroll(-4., (1., 0.));
            assert_eq!(z, Zoom::default());
        }
    }

    #[test]
    fn clamps_at_edges_and_resets_to_the_entire_frame() {
        let mut z = Zoom::default();
        assert!(!z.scroll(-1., (1., 0.)));
        z.scroll(100., (1., 0.));
        assert_eq!(z.scale(), 8.);
        assert!(!z.scroll(1., (0., 0.)));
        assert_eq!(z.crop(9, 7), [8, 0, 0, 6]);
        z.scroll(-8., (0., 1.));
        assert_eq!(z.translation(), (-0.5, 0.5));
        z.scroll(-100., (0.7, 0.5));
        assert_eq!(z.scale(), 1.);
        assert_eq!(z.crop(641, 361), [0; 4]);
        assert_eq!(z.translation(), (0., 0.));
    }
}
