//! Display order is separate from camera indices. A swap only changes grid
//! coordinates so the decoder, zoom, recorder status and shortcuts stay put.
use super::*;
use std::collections::VecDeque;

#[derive(Default)]
struct Draft {
    selected: Option<usize>,
    undo: VecDeque<Vec<usize>>,
}

struct Order {
    slots: Vec<usize>,
    original: Vec<usize>,
    editing: Option<Draft>,
}

impl Order {
    fn new(count: usize) -> Self {
        let slots: Vec<_> = (0..count).collect();
        Self {
            original: slots.clone(),
            slots,
            editing: None,
        }
    }

    fn restore(&mut self, ids: &[String], saved: &[String]) {
        let mut slots = Vec::with_capacity(ids.len());
        // Ignore missing or repeated IDs. Newly configured cameras follow
        // the saved cameras in the order they appear in the camera file.
        for id in saved.iter().chain(ids) {
            if let Some(i) = ids.iter().position(|key| key == id) {
                if !slots.contains(&i) {
                    slots.push(i);
                }
            }
        }
        if slots.len() == ids.len() {
            self.original.clone_from(&slots);
            // A load can finish during Arrange. Cancel restores the saved
            // baseline while Done still commits exactly the visible draft.
            if self.editing.is_none() {
                self.slots = slots;
            }
        }
    }

    fn remember(&mut self) {
        if let Some(draft) = &mut self.editing {
            if draft.undo.len() >= 64 {
                draft.undo.pop_front();
            }
            draft.undo.push_back(self.slots.clone());
        }
    }

    fn pick(&mut self, index: usize) {
        if index >= self.slots.len() {
            return;
        }
        let Some(draft) = &mut self.editing else {
            return;
        };
        let Some(first) = draft.selected.take() else {
            draft.selected = Some(index);
            return;
        };
        if first != index {
            self.remember();
            let from = self.slots.iter().position(|&i| i == first).unwrap();
            let to = self.slots.iter().position(|&i| i == index).unwrap();
            self.slots.swap(from, to);
        }
    }

    fn undo(&mut self) {
        if let Some(draft) = &mut self.editing {
            draft.selected = None;
            if let Some(previous) = draft.undo.pop_back() {
                self.slots = previous;
            }
        }
    }

    fn reset(&mut self) {
        if self.editing.is_none() || self.default_order() {
            return;
        }
        self.remember();
        self.slots = (0..self.slots.len()).collect();
        self.editing.as_mut().unwrap().selected = None;
    }

    fn default_order(&self) -> bool {
        self.slots.iter().copied().eq(0..self.slots.len())
    }

    fn finish(&mut self, apply: bool) {
        if self.editing.take().is_some() {
            if apply {
                self.original.clone_from(&self.slots);
            } else {
                self.slots.clone_from(&self.original);
            }
        }
    }

    fn neighbor(&self, current: Option<usize>, delta: i32) -> usize {
        let i = self
            .slots
            .iter()
            .position(|&index| Some(index) == current)
            .map(|n| n as i32)
            .unwrap_or(if delta > 0 { -1 } else { 0 });
        self.slots[(i + delta).rem_euclid(self.slots.len() as i32) as usize]
    }
}

pub struct Arrange {
    pub button: Button,
    pub bar: BoxUi,
    hint: Label,
    reset: Button,
    undo: Button,
    cancel: Button,
    done: Button,
    order: RefCell<Order>,
}

impl Arrange {
    pub fn new(count: usize) -> Self {
        let toggle = button("swap", "Arrange", "Move cameras on the wall  (M)");
        toggle.set_can_focus(true);
        let bar = row(10);
        class(&bar, "arrange");
        let hint = label("", "evtitle");
        hint.set_ellipsize(gtk::pango::EllipsizeMode::Middle);
        hint.set_xalign(0.);
        bar.add(&icon("swap", 18));
        bar.pack_start(&hint, true, true, 0);
        let reset = Button::with_label("Restore order");
        reset.set_tooltip_text(Some("Return all cameras to configuration order"));
        let undo = button("undo", "Undo", "Undo the last change  (Ctrl+Z)");
        let cancel = Button::with_label("Cancel");
        class(&cancel, "outline");
        cancel.set_tooltip_text(Some("Discard all changes  (Esc)"));
        let done = button("check", "Done", "Keep the new order  (Enter)");
        class(&done, "primary");
        for action in [&undo, &reset, &cancel, &done] {
            action.set_can_focus(true);
            bar.add(action);
        }
        bar.show_all();
        bar.set_no_show_all(true);
        bar.hide();
        Self {
            button: toggle,
            bar,
            hint,
            reset,
            undo,
            cancel,
            done,
            order: RefCell::new(Order::new(count)),
        }
    }

    pub fn connect(&self, wall: &Rc<Wall>) {
        type Change = fn(&Wall);
        for (button, change) in [
            (&self.button, Wall::begin_arrange as Change),
            (&self.undo, Wall::undo_arrange),
            (&self.reset, Wall::reset_arrange),
            (&self.cancel, |w: &Wall| w.finish_arrange(false)),
            (&self.done, |w: &Wall| w.finish_arrange(true)),
        ] {
            let weak = Rc::downgrade(wall);
            button.connect_clicked(move |_| {
                if let Some(w) = weak.upgrade() {
                    change(&w);
                }
            });
        }
    }
}

impl Wall {
    pub fn arranging(&self) -> bool {
        self.arrange.bar.is_visible()
    }

    pub fn begin_arrange(&self) {
        if self.editing()
            || self.arranging()
            || self.focus.get().is_some()
            || self.cfg.camera.len() < 2
        {
            return;
        }
        self.arrange.order.borrow_mut().editing = Some(Draft::default());
        self.arrange.bar.show();
        self.arrange.button.hide();
        self.layout_button.hide();
        self.redraw_order();
        let tiles = self.tiles.borrow();
        for tile in &*tiles {
            tile.shell.set_can_focus(true);
        }
        tiles[self.arrange.order.borrow().slots[0]]
            .shell
            .grab_focus();
    }

    pub fn arrange_key(&self, key: gtk::gdk::keys::Key) -> bool {
        use gtk::gdk::keys::constants as k;
        let focused = self
            .tiles
            .borrow()
            .iter()
            .position(|tile| tile.shell.has_focus());
        match key {
            k::Left | k::Right => {
                let direction = if key == k::Left { -1 } else { 1 };
                let next = self.arrange.order.borrow().neighbor(focused, direction);
                self.tiles.borrow()[next].shell.grab_focus();
            }
            k::space if focused.is_some() => self.pick_tile(focused.unwrap()),
            k::Return | k::KP_Enter => {
                let bar = &self.arrange;
                for button in [&bar.undo, &bar.reset, &bar.cancel, &bar.done] {
                    if button.has_focus() {
                        button.emit_clicked();
                        return true;
                    }
                }
                return false;
            }
            _ => return false,
        }
        true
    }

    pub fn pick_tile(&self, index: usize) {
        self.arrange.order.borrow_mut().pick(index);
        self.redraw_order();
    }

    pub fn undo_arrange(&self) {
        self.arrange.order.borrow_mut().undo();
        self.redraw_order();
    }

    fn reset_arrange(&self) {
        self.arrange.order.borrow_mut().reset();
        self.redraw_order();
    }

    pub fn finish_arrange(&self, apply: bool) {
        if !self.arranging() {
            return;
        }
        if apply {
            self.edited
                .update(|e| super::preferences::WallEdits { order: true, ..e });
        }
        self.arrange.order.borrow_mut().finish(apply);
        self.arrange.bar.hide();
        for tile in &*self.tiles.borrow() {
            tile.shell.set_can_focus(false);
        }
        self.select(None);
        self.redraw_order();
        self.arrange.button.grab_focus();
    }

    pub(super) fn saved_order(&self) -> Vec<String> {
        let order = self.arrange.order.borrow();
        if order.original.iter().copied().eq(0..order.original.len()) {
            return Vec::new();
        }
        order
            .original
            .iter()
            .map(|&i| self.cfg.camera[i].id.clone())
            .collect()
    }

    pub(super) fn restore_order(&self, saved: &[String]) {
        let ids: Vec<_> = self.cfg.camera.iter().map(|cam| cam.id.clone()).collect();
        self.arrange.order.borrow_mut().restore(&ids, saved);
        self.redraw_order();
    }

    pub fn step(&self, delta: i32) {
        let next = self
            .arrange
            .order
            .borrow()
            .neighbor(self.focus.get(), delta);
        self.select(Some(next));
    }

    pub(super) fn redraw_order(&self) {
        let order = self.arrange.order.borrow();
        let draft = order.editing.as_ref();
        let selected = draft.and_then(|d| d.selected);
        if let Some(d) = draft {
            let hint = match selected {
                Some(i) => format!(
                    "{}   ·   Choose a camera to swap with",
                    self.cfg.camera[i].name
                ),
                None => "Choose two cameras to swap places".to_owned(),
            };
            self.arrange.hint.set_text(&hint);
            self.arrange.undo.set_sensitive(!d.undo.is_empty());
            self.arrange.reset.set_sensitive(!order.default_order());
        }
        let tiles = self.tiles.borrow();
        let positions = layout(self.cfg.camera.len(), self.balanced.get());
        for (&index, (x, y, w, h)) in order.slots.iter().zip(positions) {
            let t = &tiles[index];
            t.selection.set_visible(selected == Some(index));
            t.badge
                .set_visible((self.labels.get() || draft.is_some()) && !t.waiting.is_visible());
            for (key, value) in [
                ("left-attach", x),
                ("top-attach", y),
                ("width", w),
                ("height", h),
            ] {
                if self.grid.child_property::<i32>(&t.shell, key) != value {
                    self.grid.child_set_property(&t.shell, key, &value);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn restored_cameras_form_a_permutation_even_after_removal_and_addition() {
        let mut order = Order::new(4);
        let ids = ["barn", "gate", "east", "west"].map(String::from);
        order.restore(&ids, &["west", "old", "west", "gate"].map(String::from));
        assert_eq!(order.slots, [3, 1, 0, 2]);
        assert_eq!(order.neighbor(None, 1), 3);
        assert_eq!(order.neighbor(None, -1), 2);
        assert_eq!(order.neighbor(Some(2), 1), 3);
        assert_eq!(order.neighbor(Some(1), -1), 3);
    }

    #[test]
    fn late_restore_changes_the_cancel_baseline_without_touching_the_draft() {
        for apply in [false, true] {
            let mut order = Order::new(3);
            order.editing = Some(Draft::default());
            order.pick(0);
            order.pick(1);
            order.restore(&["a", "b", "c"].map(String::from), &["c"].map(String::from));
            assert_eq!(order.slots, [1, 0, 2]);
            assert_eq!(order.original, [2, 0, 1]);
            order.finish(apply);
            assert_eq!(order.slots, if apply { [1, 0, 2] } else { [2, 0, 1] });
            assert_eq!(order.original, order.slots);
        }
    }

    #[test]
    fn only_confirmed_swaps_survive_and_reset_is_undoable() {
        let mut order = Order::new(4);
        order.editing = Some(Draft::default());
        for i in [2, 2, 1, 3] {
            order.pick(i);
        }
        assert_eq!(order.slots, [0, 3, 2, 1]);
        assert_eq!(order.original, [0, 1, 2, 3]);
        order.reset();
        assert!(order.default_order());
        order.undo();
        order.finish(true);
        assert_eq!(order.original, [0, 3, 2, 1]);
        order.editing = Some(Draft::default());
        order.pick(0);
        order.pick(3);
        order.finish(false);
        assert_eq!(order.slots, [0, 3, 2, 1]);
        order.reset();
        assert_eq!(order.slots, [0, 3, 2, 1]);
    }
}
