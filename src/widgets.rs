use gtk::prelude::*;
use gtk::{gdk, Align, Box as BoxUi, Button, Entry, Image, Label, Orientation};
use kestrel_wall::hours::{minute, time, DAY};
use kestrel_wall::model::{Camera, Config};

pub(crate) fn camera_title(cfg: &Config, camera: &Camera) -> String {
    // IDs cannot contain the separator. Qualify a name that could
    // itself be mistaken for another camera's generated title.
    if camera.name.contains(" · ")
        || cfg
            .camera
            .iter()
            .any(|other| other.id != camera.id && other.name == camera.name)
    {
        format!("{} · {}", camera.id, camera.name)
    } else {
        camera.name.clone()
    }
}

#[test]
fn titles_distinguish_duplicate_names_and_generated_titles() {
    let cfg = Config::parse(
        r#"
        [[camera]]
        id = "east"
        name = "Gate"
        url = "rtsp://127.0.0.1/e"
        codec = "h264"
        [[camera]]
        id = "west"
        name = "Gate"
        url = "rtsp://127.0.0.1/w"
        codec = "h264"
        [[camera]]
        id = "third"
        name = "east · Gate"
        url = "rtsp://127.0.0.1/t"
        codec = "h264"
        [[camera]]
        id = "back"
        name = "Yard"
        url = "rtsp://127.0.0.1/b"
        codec = "h264"
    "#,
    )
    .unwrap();
    let titles = cfg
        .camera
        .iter()
        .map(|c| camera_title(&cfg, c))
        .collect::<Vec<_>>();
    assert_eq!(
        titles,
        ["east · Gate", "west · Gate", "third · east · Gate", "Yard"]
    );
}
pub fn class(w: &impl IsA<gtk::Widget>, s: &str) {
    w.style_context().add_class(s);
}
pub fn active(b: &Button, on: bool) {
    if on {
        class(b, "active")
    } else {
        b.style_context().remove_class("active");
    }
}
pub fn row(gap: i32) -> BoxUi {
    BoxUi::new(Orientation::Horizontal, gap)
}
pub fn col(gap: i32) -> BoxUi {
    BoxUi::new(Orientation::Vertical, gap)
}
pub fn label(s: &str, style: &str) -> Label {
    let l = Label::new(Some(s));
    class(&l, style);
    l
}
pub fn spacer(b: &BoxUi) {
    b.pack_start(&row(0), true, true, 0);
}
pub fn divider() -> gtk::Separator {
    let w = gtk::Separator::new(Orientation::Vertical);
    w.set_size_request(1, 20);
    w.set_valign(Align::Center);
    w
}
pub fn icon(name: &str, size: i32) -> Image {
    let d = match name {
        "settings" => "M4 6h6M14 6h6M4 12h10M18 12h2M4 18h2M10 18h10M10 4v4M14 10v4M10 16v4",
        "wall" => "M3 3h7v7H3z M14 3h7v7h-7z M3 14h7v7H3z M14 14h7v7h-7z",
        "bell" => "M6 10a6 6 0 0 1 12 0v4l2 3H4l2-3v-4M10 20a2.5 2.5 0 0 0 4 0M12 2v2",
        "pulse" => "M2 12h5l3-9 4 18 3-9h5",
        "chart" => "M3 20H21M5 16V11M10 16V4M15 16V8M20 16V13",
        "events" => "M3 12a9 9 0 1 0 2.2-6M3 3v5h5M12 7v5l3 2",
        "expand" => "M4 9V4h5M15 4h5v5M20 15v5h-5M9 20H4v-5",
        "shrink" => "M9 4v5H4M20 9h-5V4M15 20v-5h5M4 15h5v5",
        "tiles" => "M2 4h20v16H2zM2 12h20M12 4v16M7 12v8M17 12v8",
        "rows" => "M2 3h20v18H2zM2 9h20M2 15h20M9 3v18M15 3v18",
        "zones" => "M3 9V3h6M15 3h6v6M21 15v6h-6M9 21H3v-6M8 8h8v8H8Z",
        "minus" => "M3 3h18v18H3zM7 12h10",
        "undo" => "M9 4L3 10l6 6M3 10h10a7 7 0 0 1 7 7v2",
        "globe" => {
            "M2 12a10 10 0 1 0 20 0 10 10 0 1 0-20 0M2 12h20M12 2a16 16 0 0 1 0 20 16 16 0 0 1 0-20"
        }
        "swap" => "M3 7h17m-5-5 5 5-5 5M21 17H4m5-5-5 5 5 5",
        "bookmark" => "M6 3h12v18l-6-4-6 4z",
        "save" => "M12 3v12m-5-5 5 5 5-5M4 15v5h16v-5",
        "clear" => "M3 6h18M6 6l1 15h10l1-15M9 6V3h6v3M10 10v7M14 10v7",
        "check" => "M4 12l5 5L20 6",
        "close" => "M6 6l12 12M6 18L18 6",
        "min" => "M5 12h14",
        "left" => "M15 5l-7 7 7 7",
        "right" => "M9 5l7 7-7 7",
        "back" => "M20 12H4m7-7-7 7 7 7",
        "play" => "M7 4l12 8-12 8Z",
        "pause" => "M8 5v14M16 5v14",
        "camera" => "M2 6h13v12H2zM15 10l7-4v12l-7-4",
        _ => "M12 4v16M4 12h16",
    };
    let body = if name == "logo" {
        r##"<path d="M1 4L23 1L14 9L8 9Z" fill="#8cf2cb"/><path d="M8 11L20 9L6 23L10 15Z" fill="#4bd4a1"/><path d="M16 11L22 10L20 14Z" fill="#c4ffe6"/>"##.to_owned()
    } else {
        format!(
            r##"<path fill="none" stroke="#cad3de" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round" d="{d}"/>"##
        )
    };
    let svg = format!(
        r#"<svg xmlns="http://www.w3.org/2000/svg" width="{size}" height="{size}" viewBox="0 0 24 24">{body}</svg>"#
    );
    if let Ok(loader) = gtk::gdk_pixbuf::PixbufLoader::with_type("svg") {
        let read = loader.write(svg.as_bytes());
        if loader.close().is_ok() && read.is_ok() {
            if let Some(pixbuf) = loader.pixbuf() {
                return Image::from_pixbuf(Some(&pixbuf));
            }
        }
    }
    // Minimal desktops may omit the SVG loader. Retain the native controls
    // and fall back to the desktop's standard icon theme.
    let symbol = match name {
        "settings" => "preferences-system",
        "close" => "window-close",
        "min" => "window-minimize",
        "pause" => "media-playback-pause",
        "play" => "media-playback-start",
        "camera" => "camera-video",
        "bell" => "dialog-information",
        "expand" => "view-fullscreen",
        "shrink" => "view-restore",
        "left" | "back" => "go-previous",
        "right" => "go-next",
        "undo" => "edit-undo",
        "clear" => "edit-delete",
        "bookmark" => "bookmark-new",
        "save" => "document-save",
        "minus" => "list-remove",
        "plus" => "list-add",
        _ => "applications-multimedia",
    };
    let image = Image::from_icon_name(Some(symbol), gtk::IconSize::Button);
    image.set_pixel_size(size);
    image
}
pub fn button(name: &str, text: &str, tip: &str) -> Button {
    let b = Button::new();
    b.set_valign(Align::Center);
    b.set_tooltip_text(Some(tip));
    b.set_can_focus(false);
    if !text.is_empty() {
        b.set_label(text);
    } else {
        class(&b, "square");
    }
    b.set_always_show_image(true);
    b.set_image(Some(&icon(name, 17)));
    b
}
pub fn placeholder(heading: &str, detail: &str) -> BoxUi {
    let b = col(9);
    class(&b, "blank");
    b.set_halign(Align::Center);
    b.set_valign(Align::Center);
    b.add(&icon("camera", 30));
    b.add(&label(heading, "heading"));
    b.add(&label(detail, "dim"));
    b
}

pub(crate) fn step_time(entry: &Entry, delta: i32) {
    if let Some(current) = minute(&entry.text()) {
        entry.set_text(&time(shift_minutes(current, delta)));
        entry.select_region(0, -1);
    }
}

pub(crate) fn shift_minutes(minute: u16, delta: i32) -> u16 {
    (i32::from(minute) + delta).rem_euclid(i32::from(DAY)) as u16
}

pub(crate) fn time_entry(name: &str) -> Entry {
    let entry = Entry::new();
    entry.set_width_chars(5);
    entry.set_max_width_chars(5);
    // Keep an extra character so a malformed paste cannot be silently
    // truncated into a valid five-character time.
    entry.set_max_length(6);
    entry.set_tooltip_text(Some(&format!(
        "{name} in local time (HH:MM). Up and Down adjust by 15 minutes."
    )));
    if let Some(accessible) = entry.accessible() {
        accessible.set_name(name);
    }
    let style = gtk::CssProvider::new();
    let _ = style.load_from_data(
        b"
        entry { background:#1e242c; color:#ecf0f6; border:1px solid #394250;
                border-radius:5px; padding:2px 7px; min-height:22px; }
        entry:focus { border-color:#81ebc1; }
    ",
    );
    entry
        .style_context()
        .add_provider(&style, gtk::STYLE_PROVIDER_PRIORITY_APPLICATION);
    entry.connect_key_press_event(|entry, e| {
        use gdk::keys::constants as key;
        match e.keyval() {
            key::Up => step_time(entry, 15),
            key::Down => step_time(entry, -15),
            _ => return glib::Propagation::Proceed,
        }
        glib::Propagation::Stop
    });
    entry
}
