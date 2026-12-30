//! Edit the camera's native cells over an uncropped preview. A pointer
//! gesture is one undo operation, even when dragged back over itself.
use super::{action, copy, Panel};
use crate::{widgets::*, zone_editor::Frame};
use gtk::{cairo, gdk, prelude::*, Button, EventBox};
use kestrel_wall::inventory::isapi::controls::Grid;
use std::{
    cell::{Cell, RefCell},
    rc::Rc,
};

type Point = (usize, usize);

// Show the immutable device report while the editable overlay is hidden.
// A preview outage must not turn an unsaved draft into the reported map.
fn fallback(surface: &EventBox, map: &gtk::DrawingArea, count: Option<&str>) -> gtk::Box {
    let report = col(6);
    if let Some(count) = count {
        report.add(&copy(count, "zone-camera"));
    }
    report.add(&copy(
        "Last reported grid · read only. Green cells are watched.",
        "dim",
    ));
    report.add(map);
    report.show_all();
    report.set_no_show_all(true);
    surface
        .bind_property("visible", &report, "visible")
        .invert_boolean()
        .sync_create()
        .build();
    report
}

fn cell_map(
    (cols, rows): Point,
    watched: impl Fn(usize, usize) -> bool + 'static,
) -> gtk::DrawingArea {
    let map = gtk::DrawingArea::new();
    // Even a 128 × 128 map has room for a cell and its border.
    map.set_size_request(256, (rows as i32 * 3).clamp(92, 320));
    if let Some(a) = map.accessible() {
        a.set_name("Camera motion grid, read only");
    }
    map.connect_draw(move |area, cr| {
        let width = area.allocated_width() as f64 / cols as f64;
        let height = area.allocated_height() as f64 / rows as f64;
        cr.set_source_rgb(0.05, 0.08, 0.10);
        let _ = cr.paint();
        for y in 0..rows {
            for x in 0..cols {
                if watched(x, y) {
                    cr.set_source_rgb(0.08, 0.84, 0.58);
                } else {
                    cr.set_source_rgb(0.19, 0.25, 0.28);
                }
                let left = (x as f64 * width).round();
                let top = (y as f64 * height).round();
                let right = ((x + 1) as f64 * width).round();
                let bottom = ((y + 1) as f64 * height).round();
                cr.rectangle(left, top, right - left - 1., bottom - top - 1.);
                let _ = cr.fill();
            }
        }
        glib::Propagation::Proceed
    });
    map
}

#[derive(Clone, Copy)]
struct Drag {
    button: u32,
    frame: Frame,
    start: Point,
    end: Point,
    watch: bool,
}

fn cell(frame: Frame, pos: (f64, f64), size: Point, clamp: bool) -> Option<Point> {
    let (x, y) = frame.point(pos, clamp)?;
    Some((
        ((x * size.0 as f64) as usize).min(size.0 - 1),
        ((y * size.1 as f64) as usize).min(size.1 - 1),
    ))
}

fn inside(x: usize, y: usize, drag: Drag) -> bool {
    let ((a, b), (c, d)) = (drag.start, drag.end);
    (a.min(c)..=a.max(c)).contains(&x) && (b.min(d)..=b.max(d)).contains(&y)
}

fn fill(grid: &mut Grid, start: Point, end: Point, watch: bool) {
    for y in start.1.min(end.1)..=start.1.max(end.1) {
        for x in start.0.min(end.0)..=start.0.max(end.0) {
            grid.set(x, y, watch);
        }
    }
}

pub(super) struct Mask {
    pub surface: EventBox,
    pub tools: gtk::Box,
    pub grid: RefCell<Option<Grid>>,
    aspect: Cell<Option<f64>>,
    drag: Cell<Option<Drag>>,
    cursor: Cell<Option<Point>>,
    watching: Cell<bool>,
    watch: Button,
    erase: Button,
    all: Button,
    none: Button,
    undo: Button,
    count: gtk::Label,
    history: RefCell<Vec<Grid>>,
}

impl Mask {
    pub fn new() -> Self {
        let surface = EventBox::new();
        surface.set_visible_window(false);
        surface.set_above_child(true);
        surface.set_can_focus(true);
        surface.set_hexpand(true);
        surface.set_vexpand(true);
        surface.set_no_show_all(true);
        surface.add_events(
            gdk::EventMask::BUTTON_PRESS_MASK
                | gdk::EventMask::BUTTON_RELEASE_MASK
                | gdk::EventMask::POINTER_MOTION_MASK,
        );
        if let Some(a) = surface.accessible() {
            a.set_name("Camera motion grid");
            a.set_description("Move with arrows and toggle cells with Space.");
        }
        let tools = col(9);
        let count = copy("", "zone-camera");
        tools.add(&count);
        let mode = row(6);
        mode.set_homogeneous(true);
        let watch = action("zones", "Watch", "Add cells to the camera detector");
        let erase = action("minus", "Erase", "Remove cells from the camera detector");
        mode.add(&watch);
        mode.add(&erase);
        tools.add(&mode);
        let changes = row(6);
        let all = action("tiles", "All", "Watch every cell");
        let none = action("clear", "Clear", "Erase the entire grid");
        let undo = action("undo", "Undo", "Undo the last grid edit");
        for control in [&all, &none, &undo] {
            class(control, "outline");
            changes.pack_start(control, true, true, 0);
        }
        tools.add(&changes);
        let tip = "Drag a rectangle on the picture. Right-drag to erase. Use arrows and Space for individual cells.";
        tools.add(&copy(tip, "dim"));
        tools.show_all();
        tools.set_no_show_all(true);
        Self {
            surface,
            tools,
            count,
            watching: Cell::new(true),
            watch,
            erase,
            all,
            none,
            undo,
            grid: RefCell::default(),
            aspect: Cell::default(),
            drag: Cell::default(),
            cursor: Cell::default(),
            history: RefCell::default(),
        }
    }

    fn summary(grid: &Grid) -> String {
        let (cols, rows) = grid.size();
        format!(
            "{cols} × {rows} grid    ·    {} cells watched",
            grid.count()
        )
    }

    pub fn reported(&self, grid: &Grid) -> gtk::Box {
        // Noneditable grids already include the device count in readings.
        let count = self.grid.borrow().is_some().then(|| Self::summary(grid));
        let grid = grid.clone();
        let map = cell_map(grid.size(), move |x, y| grid.watched(x, y));
        fallback(&self.surface, &map, count.as_deref())
    }

    pub fn load(&self, grid: Option<Grid>) {
        self.grid.replace(grid);
        self.history.borrow_mut().clear();
        self.drag.set(None);
        self.cursor.set(None);
        self.watching.set(true);
        active(&self.watch, true);
        active(&self.erase, false);
        self.refresh();
    }

    pub fn cancel_drag(&self) -> bool {
        if self.drag.take().is_none() {
            return false;
        }
        self.surface.queue_draw();
        true
    }

    pub fn preview(&self, aspect: Option<f64>) {
        if self.aspect.replace(aspect) != aspect {
            self.drag.set(None);
            self.refresh();
        }
    }

    pub fn accept_preview(&self, current: Option<f64>) -> bool {
        let unchanged = self.aspect.get() == current;
        self.preview(current);
        current.is_some() && unchanged
    }

    fn frame(&self) -> Option<Frame> {
        Frame::fit(
            (
                self.surface.allocated_width(),
                self.surface.allocated_height(),
            ),
            self.aspect.get()?,
        )
    }

    fn refresh(&self) {
        let grid = self.grid.borrow();
        let available = grid.is_some() && self.aspect.get().is_some();
        self.surface.set_visible(available);
        self.tools.set_visible(available);
        self.tools.set_sensitive(available);
        self.undo.set_sensitive(!self.history.borrow().is_empty());
        if let Some(grid) = grid.as_ref() {
            self.count.set_text(&Self::summary(grid));
        }
        self.surface.queue_draw();
    }

    fn edit(&self, change: impl FnOnce(&mut Grid)) {
        let mut current = self.grid.borrow_mut();
        let Some(grid) = current.as_mut() else { return };
        let before = grid.clone();
        change(grid);
        if before != *grid {
            let mut undo = self.history.borrow_mut();
            if undo.len() >= 64 {
                undo.remove(0);
            }
            undo.push(before);
        }
    }

    fn press(&self, frame: Frame, start: Point, button: u32) {
        if self.drag.get().is_some() {
            return;
        }
        self.cursor.set(None);
        self.drag.set(Some(Drag {
            button,
            frame,
            start,
            end: start,
            watch: button == 1 && self.watching.get(),
        }));
        self.surface.grab_focus();
        self.surface.queue_draw();
    }

    fn release(&self, button: u32, pos: (f64, f64)) -> bool {
        if self.drag.get().is_none_or(|drag| drag.button != button) {
            return false;
        }
        self.drag(pos, true);
        self.refresh();
        true
    }

    fn drag(&self, pos: (f64, f64), finish: bool) {
        let Some(mut drag) = self.drag.take() else {
            return;
        };
        if self.frame() != Some(drag.frame) {
            return;
        }
        let Some(size) = self.grid.borrow().as_ref().map(Grid::size) else {
            return;
        };
        let Some(point) = cell(drag.frame, pos, size, true) else {
            return;
        };
        drag.end = point;
        if finish {
            self.edit(|g| fill(g, drag.start, drag.end, drag.watch));
        } else {
            self.drag.set(Some(drag));
        }
        self.surface.queue_draw();
    }

    fn draw(&self, cr: &cairo::Context) {
        let data = self.grid.borrow();
        let (Some(grid), Some(f)) = (data.as_ref(), self.frame()) else {
            return;
        };
        let (cols, rows) = grid.size();
        let (w, h) = (f.w / cols as f64, f.h / rows as f64);
        let drag = self.drag.get().filter(|d| d.frame == f);
        let cursor = self.cursor.get().filter(|_| self.surface.has_focus());
        let _ = cr.save();
        cr.translate(f.left, f.top);
        for y in 0..rows {
            for x in 0..cols {
                let (left, top) = (x as f64 * w, y as f64 * h);
                if let Some(d) = drag.filter(|&d| inside(x, y, d)) {
                    if d.watch {
                        cr.set_source_rgba(0.15, 1., 0.7, 0.52);
                    } else {
                        cr.set_source_rgba(1., 0.37, 0.19, 0.56);
                    }
                } else if grid.watched(x, y) {
                    cr.set_source_rgba(0.08, 0.92, 0.64, 0.31);
                } else {
                    continue;
                }
                cr.rectangle(left, top, w, h);
                let _ = cr.fill();
            }
        }
        for i in 0..=cols {
            cr.move_to(i as f64 * w, 0.);
            cr.line_to(i as f64 * w, f.h);
        }
        for i in 0..=rows {
            cr.move_to(0., i as f64 * h);
            cr.line_to(f.w, i as f64 * h);
        }
        cr.set_source_rgba(0., 0., 0., 0.36);
        cr.set_line_width(2.);
        let _ = cr.stroke_preserve();
        cr.set_source_rgba(1., 1., 1., 0.67);
        cr.set_line_width(0.9);
        let _ = cr.stroke();
        if let Some((x, y)) = cursor {
            cr.set_line_width(2.5);
            cr.set_source_rgb(1., 0.82, 0.32);
            cr.rectangle(x as f64 * w, y as f64 * h, w, h);
            let _ = cr.stroke();
        }
        let _ = cr.restore();
    }

    pub fn connect(panel: &Rc<Panel>) {
        let m = &panel.mask;
        let area = &m.surface;
        for (btn, watch) in [(&m.watch, true), (&m.erase, false)] {
            let weak = Rc::downgrade(panel);
            btn.connect_clicked(move |_| {
                if let Some(p) = weak.upgrade() {
                    p.mask.watching.set(watch);
                    active(&p.mask.watch, watch);
                    active(&p.mask.erase, !watch);
                }
            });
        }
        for (btn, watch) in [(&m.all, true), (&m.none, false)] {
            let weak = Rc::downgrade(panel);
            btn.connect_clicked(move |_| {
                if let Some(p) = weak.upgrade().filter(|p| p.grid_ready()) {
                    p.mask.edit(|g| {
                        let (w, h) = g.size();
                        fill(g, (0, 0), (w - 1, h - 1), watch);
                    });
                    p.mask.refresh();
                    p.changed();
                }
            });
        }
        let weak = Rc::downgrade(panel);
        m.undo.connect_clicked(move |_| {
            if let Some(p) = weak.upgrade().filter(|p| p.grid_ready()) {
                if let Some(g) = p.mask.history.borrow_mut().pop() {
                    p.mask.grid.replace(Some(g));
                }
                p.mask.refresh();
                p.changed();
            }
        });
        let weak = Rc::downgrade(panel);
        area.connect_draw(move |_, cr| {
            if let Some(p) = weak.upgrade() {
                p.mask.draw(cr);
            }
            glib::Propagation::Proceed
        });
        let weak = Rc::downgrade(panel);
        area.connect_button_press_event(move |_, e| {
            if let Some(p) = weak.upgrade().filter(|p| p.grid_ready()) {
                let m = &p.mask;
                if matches!(e.button(), 1 | 3) && e.event_type() == gdk::EventType::ButtonPress {
                    if let (Some(frame), Some(grid)) = (m.frame(), m.grid.borrow().as_ref()) {
                        if let Some(start) = cell(frame, e.position(), grid.size(), false) {
                            m.press(frame, start, e.button());
                        }
                    }
                }
            }
            glib::Propagation::Stop
        });
        let weak = Rc::downgrade(panel);
        area.connect_motion_notify_event(move |_, e| {
            if let Some(p) = weak.upgrade() {
                p.mask.drag(e.position(), false);
            }
            glib::Propagation::Stop
        });
        let weak = Rc::downgrade(panel);
        area.connect_button_release_event(move |_, e| {
            if let Some(p) = weak.upgrade().filter(|p| p.grid_ready()) {
                if p.mask.release(e.button(), e.position()) {
                    p.changed();
                }
            }
            glib::Propagation::Stop
        });
        let weak = Rc::downgrade(panel);
        area.connect_grab_broken_event(move |area, _| {
            if let Some(p) = weak.upgrade() {
                p.mask.drag.take();
                area.queue_draw();
            }
            glib::Propagation::Proceed
        });
        let weak = Rc::downgrade(panel);
        area.connect_key_press_event(move |area, e| {
            use gdk::keys::constants as key;
            let Some(p) = weak.upgrade().filter(|p| p.grid_ready()) else {
                return glib::Propagation::Proceed;
            };
            let m = &p.mask;
            let Some((w, h)) = m.grid.borrow().as_ref().map(Grid::size) else {
                return glib::Propagation::Proceed;
            };
            let (x, y) = m.cursor.get().unwrap_or((0, 0));
            m.cursor.set(Some(match e.keyval() {
                key::Left => (x.saturating_sub(1), y),
                key::Right => ((x + 1).min(w - 1), y),
                key::Up => (x, y.saturating_sub(1)),
                key::Down => (x, (y + 1).min(h - 1)),
                key::space => {
                    m.edit(|grid| grid.set(x, y, !grid.watched(x, y)));
                    m.refresh();
                    p.changed();
                    (x, y)
                }
                _ => return glib::Propagation::Proceed,
            }));
            area.queue_draw();
            glib::Propagation::Stop
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    #[ignore = "requires a disposable GTK display"]
    fn read_only_grid_distinguishes_equal_cell_counts_without_a_preview() -> anyhow::Result<()> {
        gtk::init()?;
        let draw = |watched: usize| -> anyhow::Result<Vec<u8>> {
            let window = gtk::OffscreenWindow::new();
            let map = cell_map((10, 2), move |x, y| (x, y) == (watched, 0));
            assert!(!map.can_focus());
            window.add(&map);
            window.show_all();
            let mut image = cairo::ImageSurface::create(cairo::Format::ARgb32, 256, 92)?;
            map.draw(&cairo::Context::new(&image)?);
            let pixels = image.data()?.to_vec();
            window.close();
            Ok(pixels)
        };
        let left = draw(0)?;
        let right = draw(1)?;
        let cell = |buf: &[u8], x: usize| {
            let n = (20 * 256 + x) * 4;
            u32::from_ne_bytes(buf[n..n + 4].try_into().unwrap())
        };
        assert_ne!(cell(&left, 12), cell(&left, 38));
        assert_eq!(cell(&left, 12), cell(&right, 38));
        assert_eq!(cell(&left, 38), cell(&right, 12));
        Ok(())
    }

    #[test]
    #[ignore = "requires a disposable GTK display"]
    fn a_grid_drag_belongs_to_its_initiating_button() -> anyhow::Result<()> {
        gtk::init()?;
        let mask = Mask::new();
        let window = gtk::OffscreenWindow::new();
        window.add(&mask.surface);
        mask.surface.set_size_request(400, 400);
        mask.preview(Some(1.));
        window.show_all();
        for (button, other, watching) in [(1, 3, true), (3, 1, true), (1, 3, false)] {
            let watch = button == 1 && watching;
            // Every drag should change exactly the top-left four cells.
            let original =
                Grid::from_hex(4, 4, if watch { "00000000" } else { "F0F0F0F0" }).unwrap();
            mask.load(Some(original.clone()));
            mask.watching.set(watching);
            let frame = mask.frame().unwrap();
            let end = (frame.left + frame.w * 0.375, frame.top + frame.h * 0.375);
            mask.press(frame, (0, 0), button);
            assert!(!mask.release(2, end));
            mask.press(frame, (3, 3), other);
            assert!(!mask.release(other, end));
            assert!(mask.grid.borrow().as_ref() == Some(&original));
            assert!(mask.history.borrow().is_empty());
            assert!(mask.release(button, end));
            assert!(mask.drag.get().is_none());
            assert!(!mask.release(button, end));
            assert!(mask.history.borrow().as_slice() == [original]);
            let grid = mask.grid.borrow();
            let edited = grid.as_ref().unwrap();
            for y in 0..4 {
                for x in 0..4 {
                    assert_eq!(
                        edited.watched(x, y),
                        if x < 2 && y < 2 { watch } else { !watch }
                    );
                }
            }
        }
        window.close();
        Ok(())
    }

    #[test]
    #[ignore = "requires a disposable GTK display"]
    fn preview_changes_cancel_grid_input_before_the_next_timer_tick() -> anyhow::Result<()> {
        gtk::init()?;
        let mask = Mask::new();
        let old = 16. / 9.;
        let new = 4. / 3.;
        let start = (20., 100.);
        let size = (10, 12);
        let frame = Frame::fit((400, 400), old).unwrap();
        let first = cell(frame, start, size, false).unwrap();
        assert_eq!(first, (0, 0));
        assert_eq!(
            cell(Frame::fit((400, 400), new).unwrap(), start, size, false),
            Some((0, 2))
        );
        let drag = Drag {
            button: 1,
            frame,
            start: first,
            end: first,
            watch: true,
        };
        for current in [None, Some(new), Some(old)] {
            mask.preview(Some(old));
            mask.drag.set(Some(drag));
            let stable = current == Some(old);
            assert_eq!(mask.accept_preview(current), stable);
            assert_eq!(mask.drag.get().is_some(), stable);
        }
        assert!(!mask.accept_preview(None));
        assert!(!mask.accept_preview(None));

        let window = gtk::OffscreenWindow::new();
        let form = col(4);
        let map = cell_map(size, |x, y| (x, y) == (1, 1));
        let report = fallback(&mask.surface, &map, Some("1 cell watched"));
        form.add(&mask.tools);
        form.add(&report);
        window.add(&form);
        window.show_all();
        assert!(report.is_visible() && map.is_visible());
        assert!(!mask.tools.is_visible() && !mask.tools.is_sensitive());
        mask.surface.show();
        form.show_all();
        assert!(!report.is_visible());
        mask.surface.hide();
        assert!(report.is_visible());
        window.close();
        Ok(())
    }

    #[test]
    fn edges_hit_last_cell_and_letterbox_cannot_start_a_drag() {
        let frame = Frame::fit((1000, 800), 2.).unwrap();
        assert_eq!(cell(frame, (999., 149.), (22, 15), false), None);
        assert_eq!(cell(frame, (0., 150.), (22, 15), false), Some((0, 0)));
        assert_eq!(cell(frame, (1000., 650.), (22, 15), false), Some((21, 14)));
        assert_eq!(cell(frame, (1050., 850.), (22, 15), true), Some((21, 14)));
        assert_eq!(cell(frame, (500., 400.), (22, 15), false), Some((11, 7)));
    }
}
