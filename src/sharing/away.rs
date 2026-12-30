//! Local instructions only. No SSH connections, command execution or key display.
use crate::widgets::{class, col, icon, label, row, spacer};
use gtk::{prelude::*, Button, CheckButton, Dialog, DialogFlags, ResponseType, Window};

fn instruction(text: &str, style: &str) -> gtk::Label {
    let widget = label(text, style);
    widget.set_xalign(0.);
    widget.set_line_wrap(true);
    widget.set_max_width_chars(72);
    widget
}

fn command(default_profile: bool, events: bool) -> String {
    let profile = if default_profile {
        ""
    } else {
        " /path/to/profile.toml"
    };
    let grant = if events {
        " --live '*' --events '*'"
    } else {
        ""
    };
    format!("kestrel-web{profile} --away{grant}")
}

pub(super) fn show(parent: &Window, default_profile: bool) {
    let dialog = Dialog::with_buttons(
        Some("Kestrel · Away from home"),
        Some(parent),
        DialogFlags::MODAL | DialogFlags::DESTROY_WITH_PARENT,
        &[],
    );
    dialog.set_decorated(false);
    dialog.set_resizable(false);
    dialog.set_position(gtk::WindowPosition::CenterOnParent);
    class(&dialog, "sharing");
    let content = col(12);
    content.set_border_width(20);
    dialog.content_area().add(&content);
    let top = row(10);
    top.add(&icon("globe", 20));
    top.add(&label("Away from home", "heading"));
    spacer(&top);
    let close = Button::with_label("Close");
    class(&close, "outline");
    let weak = dialog.downgrade();
    close.connect_clicked(move |_| {
        if let Some(dialog) = weak.upgrade() {
            dialog.response(ResponseType::Close);
        }
    });
    top.add(&close);
    content.add(&top);
    content.add(&instruction(
        "For your own SSH session. Leave Start local web off. This opens a separate, temporary viewer with no saved account.",
        "dim",
    ));
    content.add(&instruction("1    Forward one port in PuTTY", "evtitle"));
    content.add(&instruction(
        "Under Connection → SSH → Tunnels, select Local. Leave connections from other hosts off. Set both fields below, click Add and save the session.",
        "dim",
    ));
    let ports = row(21);
    for name in ["Source port", "Destination"] {
        let fields = col(2);
        fields.add(&instruction(name, "dim"));
        let value = instruction("127.0.0.1:8976", "footstrong");
        value.set_selectable(true);
        fields.add(&value);
        ports.pack_start(&fields, true, true, 0);
    }
    content.add(&ports);
    content.add(&instruction(
        "2    Connect and run in the SSH terminal",
        "evtitle",
    ));
    let events = CheckButton::with_label("Include event playback and downloads for all cameras");
    let line = instruction(&command(default_profile, false), "healthy");
    line.set_selectable(true);
    content.add(&instruction(
        "The default command shows all live cameras. Zone editing stays off.",
        "dim",
    ));
    content.add(&events);
    content.add(&line);
    events.connect_toggled(move |button| {
        line.set_text(&command(default_profile, button.is_active()))
    });
    if !default_profile {
        content.add(&instruction(
            "Replace /path/to/profile.toml with your camera file.",
            "signal",
        ));
    }
    content.add(&instruction(
        "3    Open in your browser on the other computer",
        "evtitle",
    ));
    let link = instruction("http://127.0.0.1:8976/", "healthy");
    link.set_selectable(true);
    content.add(&link);
    content.add(&instruction(
        "Sign in as away with the one-use key shown in the terminal. It expires in five minutes. Sign out or press Enter in the terminal to stop.",
        "dim",
    ));
    dialog.connect_response(|dialog, response| {
        if response != ResponseType::DeleteEvent {
            dialog.close();
        }
    });
    dialog.show_all();
    close.grab_focus();
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn temporary_command_never_interpolates_paths_or_enables_edits() {
        assert_eq!(command(true, false), "kestrel-web --away");
        assert_eq!(
            command(true, true),
            "kestrel-web --away --live '*' --events '*'"
        );
        assert_eq!(
            command(false, false),
            "kestrel-web /path/to/profile.toml --away"
        );
    }
}
