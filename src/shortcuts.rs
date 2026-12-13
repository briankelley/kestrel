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
            ("Previous or next camera", "←  →"),
            ("Zoom at pointer", "Scroll"),
            ("Toggle labels", "H"),
            ("Switch 10-camera layout", "G"),
            ("Edit a tile’s zones", "Right-click"),
        ],
    ),
    (
        "zones",
        "Motion zones",
        &[
            ("Edit focused or first camera", "Z"),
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
            ("Zoom at pointer", "Scroll"),
            ("Scrub the timeline", "Drag"),
            ("Refresh results", "F5"),
            ("Save a copy", "Ctrl + S"),
        ],
    ),
    (
        "swap",
        "Arrange tiles",
        &[
            ("Start on the grid", "M"),
            ("Swap two cameras", "Click each"),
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
            ("Web accounts", "W"),
            ("Close panel", "Esc"),
        ],
    ),
    (
        "expand",
        "Viewer",
        &[
            ("Toggle full screen", "F11"),
            ("Exit full screen or go back", "Esc"),
            ("Keyboard shortcuts", "F1 / ?"),
            ("Quit Kestrel", "Ctrl + Q"),
        ],
    ),
];

fn section((symbol, title, entries): Section, style: &CssProvider) -> gtk::Box {
    let group = col(8);
    let heading = row(8);
    heading.add(&icon(symbol, 17));
    heading.add(&label(title, "zone-camera"));
    group.add(&heading);
    let table = Grid::new();
    table.set_row_spacing(5);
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
                min-width:12px; min-height:20px; padding:0 6px; }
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
        grid.set_column_spacing(34);
        grid.set_row_spacing(20);
        grid.set_column_homogeneous(true);
        for (i, group) in SECTIONS.into_iter().enumerate() {
            grid.attach(&section(group, &style), i as i32 % 3, i as i32 / 3, 1, 1);
        }
        // Fit the entire guide at 1024×600. Let larger font settings scroll.
        let scroll = gtk::ScrolledWindow::new(gtk::Adjustment::NONE, gtk::Adjustment::NONE);
        scroll.set_max_content_width(924);
        scroll.set_max_content_height(448);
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
