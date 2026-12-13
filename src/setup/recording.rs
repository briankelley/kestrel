//! The recorder is managed separately. Changes here prepare a private
//! profile for the next launch and never touch the archive or the cameras.
use super::{
    input,
    profile::{
        recording::{Draft, Plan},
        Profile, Saved,
    },
    text,
};
use crate::{model::Config, widgets::*};
use anyhow::{ensure, Context, Result};
use gtk::{
    gdk, prelude::*, Button, CheckButton, ComboBoxText, Dialog, Entry, FileChooserAction,
    FileChooserDialog, ResponseType, Window,
};
use std::{cell::RefCell, path::PathBuf, rc::Rc, sync::Arc};

fn quit(dialog: &Dialog) {
    if let Some(settings) = dialog.transient_for() {
        glib::idle_add_local_once(move || {
            let parent = settings.transient_for();
            settings.close();
            if let Some(parent) = parent {
                parent.close();
            }
        });
    }
    dialog.response(ResponseType::Cancel);
}

fn browse(dialog: &Dialog, entry: &Entry, note: &gtk::Label) {
    let chooser = FileChooserDialog::with_buttons(
        Some("Choose a dedicated recording folder"),
        Some(dialog),
        FileChooserAction::SelectFolder,
        &[
            ("Cancel", ResponseType::Cancel),
            ("Choose folder", ResponseType::Accept),
        ],
    );
    chooser.set_local_only(true);
    chooser.set_modal(true);
    chooser.set_create_folders(false);
    chooser.set_destroy_with_parent(true);
    class(&chooser, "copy-dialog");
    for (action, style) in [
        (ResponseType::Cancel, "outline"),
        (ResponseType::Accept, "primary"),
    ] {
        if let Some(button) = chooser.widget_for_response(action) {
            class(&button, style);
        }
    }
    chooser.connect_key_press_event(|chooser, event| {
        use gdk::keys::constants as key;
        if event.state().contains(gdk::ModifierType::CONTROL_MASK)
            && matches!(event.keyval(), key::q | key::Q)
        {
            chooser.response(ResponseType::Close);
            return glib::Propagation::Stop;
        }
        glib::Propagation::Proceed
    });
    let response = chooser.run();
    if response == ResponseType::Accept {
        if let Some(path) = chooser
            .filename()
            .and_then(|p| p.into_os_string().into_string().ok())
        {
            entry.set_text(&path);
            entry.set_position(-1);
            note.set_text("");
        } else {
            entry.set_text("");
            note.set_text("Choose a local folder with a UTF-8 path.");
        }
    }
    chooser.hide();
    chooser.close();
    if response == ResponseType::Close {
        quit(dialog);
    }
}

struct Form {
    view: gtk::Box,
    path: Entry,
    mode: ComboBoxText,
    expiry: CheckButton,
    hours: Entry,
}

impl Form {
    fn new(dialog: &Dialog, running: &Config, note: &gtk::Label) -> Self {
        let initial = Draft::initial(running);
        let view = col(10);
        view.add(&text("Recording folder", "zone-camera"));
        let folder = row(8);
        let path = input("Recording folder", "Full path to a private folder");
        if let Some(name) = initial.path.to_str() {
            path.set_text(name);
            path.set_position(-1);
        }
        folder.pack_start(&path, true, true, 0);
        let choose = Button::with_label("Choose…");
        class(&choose, "outline");
        let weak = dialog.downgrade();
        let entry = path.clone();
        let note = note.clone();
        choose.connect_clicked(move |_| {
            if let Some(dialog) = weak.upgrade() {
                browse(&dialog, &entry, &note);
            }
        });
        folder.add(&choose);
        view.add(&folder);
        view.add(&text(
            "Use a folder you own with mode 700. A new location must already exist and be empty. Files stay where they are.",
            "dim",
        ));
        let line = row(14);
        line.add(&text("Capture", "zone-camera"));
        let mode = ComboBoxText::new();
        mode.append_text("Motion only");
        mode.append_text("Continuous");
        mode.set_active(Some(u32::from(!initial.motion)));
        if let Some(a) = mode.accessible() {
            a.set_name("Capture mode");
        }
        line.add(&mode);
        view.add(&line);
        let retention = row(8);
        let expiry = CheckButton::with_label("Delete motion clips older than");
        expiry.set_active(initial.hours.is_some());
        let hours = input("Motion retention in hours", "72");
        hours.set_width_chars(5);
        hours.set_input_purpose(gtk::InputPurpose::Digits);
        hours.set_text(&initial.hours.unwrap_or(72).to_string());
        hours.set_sensitive(expiry.is_active());
        let target = hours.clone();
        expiry.connect_toggled(move |toggle| target.set_sensitive(toggle.is_active()));
        retention.add(&expiry);
        retention.add(&hours);
        retention.add(&text("hours", "zone-copy"));
        retention.set_sensitive(initial.motion);
        view.add(&retention);
        mode.connect_changed(move |mode| retention.set_sensitive(mode.active() == Some(0)));
        view.add(&text("Only saved motion clips expire. The recorder stops at its storage limit. Its launch settings control that limit.", "dim"));
        Self {
            view,
            path,
            mode,
            expiry,
            hours,
        }
    }

    fn draft(&self) -> Result<Draft> {
        let motion = self.mode.active() == Some(0);
        let hours = if motion && self.expiry.is_active() {
            let value = self.hours.text();
            ensure!(
                value.bytes().all(|b| b.is_ascii_digit()),
                "Enter whole hours from 1 to 8760."
            );
            Some(value.parse().context("Enter whole hours from 1 to 8760.")?)
        } else {
            None
        };
        Ok(Draft {
            path: PathBuf::from(self.path.text().as_str()),
            motion,
            hours,
        })
    }
}

// Let GTK keep servicing the live wall, including the close button, while
// the storage device responds. Closing a check discards its result. Once
// confirmed, an atomic save may still finish if the dialog was dismissed.
fn work<T: Send + 'static>(
    dialog: &Dialog,
    run: impl FnOnce() -> Result<T> + Send + 'static,
) -> Option<Result<T>> {
    let (send, receive) = tokio::sync::oneshot::channel();
    if let Err(e) = std::thread::Builder::new()
        .name("recording-setup".into())
        .spawn(move || {
            let _ = send.send(run());
        })
    {
        return Some(Err(e.into()));
    }
    let output = Rc::new(RefCell::new(None));
    let slot = output.clone();
    let weak = dialog.downgrade();
    let wait = glib::MainContext::ref_thread_default().spawn_local(async move {
        let result = receive
            .await
            .context("Recording setup was interrupted.")
            .and_then(|r| r);
        if let Some(dialog) = weak.upgrade() {
            slot.replace(Some(result));
            dialog.response(ResponseType::Apply);
        }
    });
    if dialog.run() != ResponseType::Apply {
        wait.abort();
        return None;
    }
    output.take()
}

fn summary(page: &gtk::Box, draft: &Draft, plan: &Plan) -> CheckButton {
    for child in page.children() {
        page.remove(&child);
    }
    page.add(&text(&draft.policy(), "heading"));
    let path = draft.path.to_string_lossy();
    let place = text(&path, "zone-copy");
    place.set_line_wrap(false);
    place.set_ellipsize(gtk::pango::EllipsizeMode::Middle);
    place.set_tooltip_text(Some(&path));
    page.add(&place);
    let disk = if plan.guarded() {
        "Filesystem UUID verified"
    } else {
        "No filesystem UUID"
    };
    let free = plan.available as f64 / (1_u64 << 30) as f64;
    page.add(&text(
        &format!("{free:.1} GiB free  ·  10 GiB minimum  ·  {disk}"),
        if plan.guarded() {
            "healthy"
        } else {
            "zone-copy"
        },
    ));
    if plan.changed_folder {
        page.add(&text("Previous footage stays in its original folder. Check web access before using a different archive.", "zone-copy"));
    }
    if !plan.guarded() {
        page.add(&text("Without a disk ID, the recorder can write to the system disk if this drive is missing.", "zone-warning"));
    }
    if plan.new_expiry {
        page.add(&text("On its next start the recorder can permanently delete older motion clips for every camera in this folder.", "zone-warning"));
    }
    let unguarded = plan.changed_folder && !plan.guarded();
    let confirm = CheckButton::with_label(match (plan.new_expiry, unguarded) {
        (true, true) => "Allow permanent deletion and recording without a disk ID",
        (true, false) => "Allow permanent deletion of older motion clips",
        _ => "Allow recording without a disk ID",
    });
    if plan.requires_confirmation() {
        page.add(&confirm);
    } else {
        confirm.set_active(true);
    }
    page.show_all();
    confirm
}

pub(super) fn open(profile: Profile, parent: &Window, running: &Config) {
    let profile = Arc::new(profile);
    let dialog = Dialog::new();
    dialog.set_title("Kestrel · Recording setup");
    dialog.set_transient_for(Some(parent));
    dialog.set_position(gtk::WindowPosition::CenterOnParent);
    dialog.set_resizable(false);
    dialog.set_modal(true);
    dialog.set_decorated(false);
    dialog.set_destroy_with_parent(true);
    dialog.set_type_hint(gdk::WindowTypeHint::Dialog);
    class(&dialog, "sharing");
    class(&dialog, "setup");
    let body = col(13);
    body.set_border_width(20);
    body.set_width_request(520);
    dialog.content_area().add(&body);
    let heading = row(8);
    heading.add(&icon("save", 19));
    heading.add(&label("Recording setup", "heading"));
    spacer(&heading);
    let close = button("close", "Close  ·  Esc", "Close recording setup");
    close.set_can_focus(true);
    class(&close, "outline");
    heading.add(&close);
    body.add(&heading);
    body.add(&text(
        "Changes apply on the next launch. Start the recorder separately. A running recorder keeps its current settings.",
        "dim",
    ));
    let note = text("", "zone-warning");
    let form = Form::new(&dialog, running, &note);
    let pages = gtk::Stack::new();
    let check = col(10);
    pages.add_named(&form.view, "edit");
    pages.add_named(&check, "review");
    body.add(&pages);
    body.add(&note);
    let actions = row(10);
    let back = button("back", "Back", "Edit recording settings");
    let next = Button::with_label("Save for next launch");
    back.set_can_focus(true);
    class(&back, "outline");
    class(&next, "primary");
    // A double-click on Check must not also activate Save when the
    // folder checks finish between mouse releases.
    let check_button = Button::with_label("Check folder");
    class(&check_button, "primary");
    actions.add(&next);
    spacer(&actions);
    actions.add(&back);
    actions.add(&check_button);
    body.add(&actions);
    for (b, response) in [
        (&close, ResponseType::Cancel),
        (&back, ResponseType::Reject),
        (&next, ResponseType::Accept),
        (&check_button, ResponseType::Accept),
    ] {
        let weak = dialog.downgrade();
        b.connect_clicked(move |_| {
            if let Some(dialog) = weak.upgrade() {
                dialog.response(response);
            }
        });
    }
    dialog.connect_key_press_event(|dialog, event| {
        use gdk::keys::constants as key;
        let quitting = event.state().contains(gdk::ModifierType::CONTROL_MASK)
            && matches!(event.keyval(), key::q | key::Q);
        if quitting {
            quit(dialog);
            return glib::Propagation::Stop;
        }
        if event.keyval() == key::Escape {
            dialog.response(ResponseType::Cancel);
            return glib::Propagation::Stop;
        }
        glib::Propagation::Proceed
    });

    dialog.show_all();
    loop {
        pages.set_visible_child_name("edit");
        pages.set_sensitive(true);
        back.hide();
        next.hide();
        check_button.show();
        check_button.set_sensitive(true);
        if dialog.run() != ResponseType::Accept {
            break;
        }
        let draft = match form.draft() {
            Ok(value) => value,
            Err(error) => {
                note.set_text(&error.to_string());
                continue;
            }
        };
        note.set_text("Checking the folder and recording disk…");
        pages.set_sensitive(false);
        check_button.set_sensitive(false);
        let source = profile.clone();
        let input = draft.clone();
        let plan = match work(&dialog, move || Plan::prepare(source, input)) {
            None => break,
            Some(Err(error)) => {
                note.set_text(&error.to_string());
                continue;
            }
            Some(Ok(plan)) => plan,
        };
        let confirm = summary(&check, &draft, &plan);
        pages.set_visible_child_name("review");
        pages.set_sensitive(true);
        note.set_text(if plan.changed() {
            ""
        } else {
            "Folder checked. No changes to save."
        });
        check_button.hide();
        back.show();
        next.show();
        back.grab_focus();
        next.set_sensitive(plan.changed() && confirm.is_active());
        let save = next.clone();
        confirm.connect_toggled(move |confirm| save.set_sensitive(confirm.is_active()));
        match dialog.run() {
            ResponseType::Reject => {
                note.set_text("");
                continue;
            }
            ResponseType::Accept if plan.changed() => (),
            _ => break,
        }
        let approved = confirm.is_active();
        pages.set_sensitive(false);
        back.hide();
        next.set_sensitive(false);
        note.set_text("Saving. Closing this window won’t cancel the save.");
        match work(&dialog, move || plan.save(approved)) {
            None => break,
            Some(Err(error)) => note.set_text(&error.to_string()),
            Some(Ok(saved)) => {
                next.hide();
                close.grab_focus();
                note.set_text(if saved == Saved::NotSynced {
                    "Profile saved. The disk could not confirm the write. Check the file before restarting."
                } else {
                    class(&note, "healthy");
                    "Saved. Reopen the viewer to load the profile. The recorder and web companion read it when they next start."
                });
                dialog.run();
                break;
            }
        }
    }
    dialog.hide();
    dialog.close();
}
