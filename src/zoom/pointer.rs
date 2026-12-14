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
                    if let (Some(mut drag), Some((widget, revision))) = (press.take(), current()) {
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
