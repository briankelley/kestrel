//! An on-demand reference, separate from the video and timeline.
use crate::widgets::*;
use gtk::{gdk, prelude::*, Align, Button, CssProvider, Grid, Window};
use std::rc::Rc;

type Section = (
    &'static str,
    &'static str,
    &'static [(&'static str, &'static str)],
);

const SECTIONS: [Section; 6] = [
    (
        "wall",
        "Camera wall",
        &[
            ("Live view", "L"),
            ("Full screen or grid", "Click tile"),
            ("Focus camera 1–10", "1–9, 0"),
            ("Change camera", "←  →"),
            ("Zoom / pan", "Scroll / drag"),
            ("Zoom focused camera", "+  /  −"),
            ("Pan in focus", "Shift + arrows"),
            ("Reset zoom", "Backspace"),
            ("Toggle labels", "H"),
            ("10-camera layout", "G"),
            ("Edit a tile’s zones", "Right-click"),
        ],
    ),
    (
        "zones",
        "Motion zones",
        &[
            ("Edit live or test clip", "Z"),
            ("Add a centered zone", "Enter"),
            ("Select a zone", "PgUp / PgDn"),
            ("Move selection", "Arrows"),
            ("Resize selection", "Shift + arrows"),
            ("Remove selection", "Delete"),
            ("Undo an edit", "Ctrl + Z"),
            ("Save zones", "Ctrl + S"),
            ("Cancel drag or go back", "Esc"),
        ],
    ),
    (
        "events",
        "Playback",
        &[
            ("Browse recordings", "R"),
            ("Review events", "E"),
            ("Play or pause", "Click / Space"),
            ("Seek 10 seconds", "←  →"),
            ("Step one frame", ",   ."),
            ("Skip to movement", "Shift + ←  →"),
            ("Compare", "C then 1–9, 0"),
            ("Day / jump to time", "D / T"),
            ("Slower / faster", "[   ]"),
            ("Normal speed", "Backspace"),
            ("Zoom / pan", "Scroll / drag"),
            ("Scrub the timeline", "Drag"),
            ("Refresh results", "F5"),
            ("Bookmarks and incidents", "B"),
            ("Save a copy", "Ctrl + S"),
        ],
    ),
    (
        "swap",
        "Arrange tiles",
        &[
            ("Start on the grid", "M"),
            ("Move between tiles", "← / →"),
            ("Swap two cameras", "Click each or Space"),
            ("Undo a swap", "Ctrl + Z"),
            ("Keep or discard", "Enter / Esc"),
        ],
    ),
    (
        "bell",
        "Status and access",
        &[
            ("Recorder and alerts", "A"),
            ("Camera details", "I"),
            ("Web access", "W"),
            ("Close panel", "Esc"),
        ],
    ),
    (
        "expand",
        "Viewer",
        &[
            ("Toggle full screen", "F11"),
            ("Exit full screen / back", "Esc"),
            ("Settings", "Ctrl + ,"),
            ("Keyboard shortcuts", "F1 / ?"),
            ("Quit Kestrel", "Ctrl + Q"),
        ],
    ),
];

fn section((symbol, title, entries): Section, style: &CssProvider) -> gtk::Box {
    let group = col(4);
    let heading = row(8);
    heading.add(&icon(symbol, 17));
    heading.add(&label(title, "zone-camera"));
    group.add(&heading);
    let table = Grid::new();
    table.set_row_spacing(2);
    table.set_column_spacing(10);
    for (i, &(action, keys)) in entries.iter().enumerate() {
        let text = label(action, "zone-copy");
        text.set_xalign(0.);
        text.set_hexpand(true);
        let key = label(keys, "shortcut-key");
        key.style_context()
            .add_provider(style, gtk::STYLE_PROVIDER_PRIORITY_APPLICATION);
        key.set_halign(Align::End);
        if keys == "←  →" {
            if let Some(accessible) = key.accessible() {
                accessible.set_name("Left or right arrow");
            }
        }
        table.attach(&text, 0, i as i32, 1, 1);
        table.attach(&key, 1, i as i32, 1, 1);
    }
    group.add(&table);
    group
}

pub struct Shortcuts {
    pub button: Button,
    window: Window,
}

impl Shortcuts {
    pub fn new(parent: &Window) -> Rc<Self> {
        let style = CssProvider::new();
        let _ = style.load_from_data(
            b"
            label.shortcut-key { background:#212933; color:#e3ecf6; border:1px solid #3a4654;
                border-radius:4px; font-size:13px; font-weight:500;
                min-width:12px; min-height:18px; padding:0 6px; }
            button { min-width:22px; min-height:22px; padding:0;
                border:1px solid #465464; border-radius:12px; }
            button:hover, button:focus { border-color:#81ebc1; color:#81ebc1; }
        ",
        );
        let help = Button::with_label("?");
        help.set_valign(Align::Center);
        help.set_focus_on_click(false);
        help.set_tooltip_text(Some("Keyboard shortcuts  (F1 or ?)"));
        help.style_context()
            .add_provider(&style, gtk::STYLE_PROVIDER_PRIORITY_APPLICATION);
        if let Some(accessible) = help.accessible() {
            accessible.set_name("Keyboard shortcuts");
        }
        let window = Window::new(gtk::WindowType::Toplevel);
        window.set_title("Kestrel · Keyboard shortcuts");
        window.set_transient_for(Some(parent));
        window.set_destroy_with_parent(true);
        window.set_modal(true);
        window.set_decorated(false);
        window.set_type_hint(gdk::WindowTypeHint::Dialog);
        window.set_position(gtk::WindowPosition::CenterOnParent);
        class(&window, "sharing");
        let root = col(14);
        root.set_border_width(18);
        let header = row(10);
        header.add(&icon("logo", 23));
        header.add(&label("Keyboard shortcuts", "heading"));
        spacer(&header);
        let close = button("close", "Close  ·  Esc", "Close keyboard shortcuts");
        close.set_can_focus(true);
        class(&close, "outline");
        header.add(&close);
        root.add(&header);
        root.add(&gtk::Separator::new(gtk::Orientation::Horizontal));
        let grid = Grid::new();
        grid.set_column_spacing(20);
        // Pack each pair separately so adding a playback shortcut doesn't
        // push the bottom groups out of reach in all three columns.
        for (column, (first, second)) in [(0, 3), (1, 5), (2, 4)].into_iter().enumerate() {
            let pair = col(12);
            pair.add(&section(SECTIONS[first], &style));
            pair.add(&section(SECTIONS[second], &style));
            grid.attach(&pair, column as i32, 0, 1, 1);
        }
        // Fit the entire guide at 1024×600. Let larger font settings scroll.
        let scroll = gtk::ScrolledWindow::new(gtk::Adjustment::NONE, gtk::Adjustment::NONE);
        scroll.set_max_content_width(924);
        scroll.set_max_content_height(466);
        scroll.set_overlay_scrolling(false);
        scroll.set_propagate_natural_width(true);
        scroll.set_propagate_natural_height(true);
        scroll.add(&grid);
        root.pack_start(&scroll, true, true, 0);
        window.add(&root);
        root.show_all();
        let weak = window.downgrade();
        close.connect_clicked(move |_| {
            if let Some(window) = weak.upgrade() {
                window.hide();
            }
        });
        window.connect_delete_event(|window, _| {
            window.hide();
            glib::Propagation::Stop
        });
        let parent = parent.downgrade();
        window.connect_key_press_event(move |window, e| {
            use gdk::keys::constants as key;
            match e.keyval() {
                key::Escape | key::F1 | key::question => window.hide(),
                key::q | key::Q if e.state().contains(gdk::ModifierType::CONTROL_MASK) => {
                    // GTK ignores the parent’s delete event while a modal
                    // child still owns the input grab.
                    window.hide();
                    if let Some(parent) = parent.upgrade() {
                        parent.close();
                    }
                }
                _ => return glib::Propagation::Proceed,
            }
            glib::Propagation::Stop
        });
        let guide = Rc::new(Self {
            button: help,
            window,
        });
        let weak = Rc::downgrade(&guide);
        guide.button.connect_clicked(move |_| {
            if let Some(guide) = weak.upgrade() {
                guide.show();
            }
        });
        guide
    }

    pub fn show(&self) {
        self.window.present();
    }
}
