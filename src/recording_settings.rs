//! A single private save for the whole camera list. The running recorder
//! owns the store until it shuts down. Expiry approval checks only the
//! recording directory, without opening its catalog or media.
use crate::{
    setup::{self, text, Saved},
    widgets::*,
};
use anyhow::{bail, Context, Result};
use gtk::{
    gdk, prelude::*, Button, CheckButton, ComboBoxText, Dialog, Entry, Grid, ResponseType, Window,
};
use kestrel_wall::model::{
    recording::{MAX_POST, MAX_PRE},
    Camera, Config, RecordingMode, RecordingPolicy,
};
use kestrel_wall::storage::Location;
use std::{collections::BTreeMap, sync::Arc};

fn number(camera: &Camera, title: &str, value: impl ToString) -> Entry {
    let entry = setup::input(&format!("{} · {title}", camera.name), "");
    entry.set_hexpand(false);
    entry.set_width_chars(5);
    entry.set_max_width_chars(5);
    entry.set_input_purpose(gtk::InputPurpose::Digits);
    entry.set_text(&value.to_string());
    entry
}

fn read(entry: &Entry, min: u32, max: u32, name: &str, units: &str) -> Result<u32> {
    let value = entry.text();
    if value.bytes().all(|c| c.is_ascii_digit()) {
        if let Ok(n) = value.parse::<u32>() {
            if (min..=max).contains(&n) {
                return Ok(n);
            }
        }
    }
    entry.grab_focus();
    entry.select_region(0, -1);
    bail!("{name} needs a whole number from {min} to {max} {units}.");
}

#[derive(Clone)]
struct Fields {
    before: Entry,
    after: Entry,
    expire: CheckButton,
    hours: Entry,
}

impl Fields {
    fn reset(&self, value: RecordingPolicy) {
        self.before.set_text(&value.pre_trigger_seconds.to_string());
        self.after.set_text(&value.post_trigger_seconds.to_string());
        self.hours
            .set_text(&value.retention_hours.unwrap_or(72).to_string());
        self.expire.set_active(value.retention_hours.is_some());
    }

    fn enable(&self, custom: bool, motion: bool) {
        for field in [&self.before, &self.after] {
            field.set_sensitive(custom && motion);
            field.set_opacity(if !motion {
                0.
            } else if custom {
                1.
            } else {
                0.55
            });
        }
        self.expire.set_sensitive(custom);
        self.hours.set_sensitive(custom && self.expire.is_active());
        self.hours.set_opacity(if !self.expire.is_active() {
            0.
        } else if custom {
            1.
        } else {
            0.55
        });
    }
}

struct Line {
    id: String,
    name: String,
    mode: ComboBoxText,
    initial: RecordingPolicy,
    fields: Fields,
}

impl Line {
    fn new(grid: &Grid, index: i32, cfg: &Config, camera: &Camera) -> Self {
        let initial = cfg.policy(&camera.id);
        let default = cfg.recording_default();
        let custom = cfg.recording.contains_key(&camera.id);
        let title = camera_title(cfg, camera);
        let name = label(&title, "evtitle");
        name.set_xalign(0.);
        name.set_width_chars(14);
        name.set_max_width_chars(18);
        name.set_ellipsize(gtk::pango::EllipsizeMode::End);
        name.set_tooltip_text(Some(&format!("{} · {}", camera.name, camera.id)));
        let mode = ComboBoxText::new();
        for title in ["Default", "Motion", "Continuous"] {
            mode.append_text(title);
        }
        mode.set_active(Some(if !custom {
            0
        } else if initial.motion() {
            1
        } else {
            2
        }));
        if let Some(a) = mode.accessible() {
            a.set_name(&format!("{} · Recording mode", camera.name));
        }
        let expire = CheckButton::new();
        expire.set_halign(gtk::Align::Center);
        expire.set_tooltip_text(Some(
            "Automatically delete eligible recordings after this many hours",
        ));
        if let Some(a) = expire.accessible() {
            a.set_name(&format!("{} · Automatic deletion", camera.name));
        }
        let fields = Fields {
            before: number(camera, "Seconds before motion", initial.pre_trigger_seconds),
            after: number(camera, "Seconds after motion", initial.post_trigger_seconds),
            expire,
            hours: number(
                camera,
                "Retention in hours",
                initial.retention_hours.unwrap_or(72),
            ),
        };
        fields.expire.set_active(initial.retention_hours.is_some());
        fields.enable(custom, initial.motion());
        grid.attach(&name, 0, index, 1, 1);
        grid.attach(&mode, 1, index, 1, 1);
        grid.attach(&fields.before, 2, index, 1, 1);
        grid.attach(&fields.after, 3, index, 1, 1);
        grid.attach(&fields.expire, 4, index, 1, 1);
        grid.attach(&fields.hours, 5, index, 1, 1);
        let hours = fields.hours.clone();
        fields.expire.connect_toggled(move |toggle| {
            hours.set_sensitive(toggle.is_active());
            hours.set_opacity(if toggle.is_active() { 1. } else { 0. });
        });
        let controls = fields.clone();
        let is_custom = std::cell::Cell::new(custom);
        mode.connect_changed(move |mode| {
            let choice = mode.active().unwrap_or_default();
            let motion = choice == 1 || (choice == 0 && default.motion());
            let was_custom = is_custom.replace(choice != 0);
            if choice == 0 {
                controls.reset(default);
            } else if !was_custom && initial.motion() == motion {
                controls.reset(initial);
            } else {
                // Changing capture type never carries over a deletion grant.
                controls.expire.set_active(false);
            }
            controls.enable(choice != 0, motion);
        });
        Self {
            id: camera.id.clone(),
            name: camera.name.clone(),
            mode,
            initial,
            fields,
        }
    }

    fn policy(&self) -> Result<Option<RecordingPolicy>> {
        let mode = match self.mode.active().context("Choose a recording mode.")? {
            0 => return Ok(None),
            1 => RecordingMode::Motion,
            _ => RecordingMode::Continuous,
        };
        let mut policy = RecordingPolicy {
            mode,
            ..self.initial
        };
        if policy.motion() {
            policy.pre_trigger_seconds = read(
                &self.fields.before,
                0,
                u32::from(MAX_PRE),
                &self.name,
                "seconds before motion",
            )? as u8;
            policy.post_trigger_seconds = read(
                &self.fields.after,
                0,
                u32::from(MAX_POST),
                &self.name,
                "seconds after motion",
            )? as u16;
        }
        policy.retention_hours = if self.fields.expire.is_active() {
            Some(read(&self.fields.hours, 1, 8760, &self.name, "hours")?)
        } else {
            None
        };
        policy.validate()?;
        Ok(Some(policy))
    }
}

fn table(body: &gtk::Box, cfg: &Config) -> (Grid, Vec<Line>) {
    let header = Grid::new();
    let grid = Grid::new();
    for part in [&header, &grid] {
        part.set_column_spacing(15);
        part.set_row_spacing(8);
    }
    let lines = cfg
        .camera
        .iter()
        .enumerate()
        .map(|(i, camera)| Line::new(&grid, i as i32, cfg, camera))
        .collect();
    for (column, title) in [
        "Camera",
        "Capture",
        "Before · s",
        "After · s",
        "Delete",
        "Hours",
    ]
    .iter()
    .enumerate()
    {
        let heading = label(title, "dim");
        if column < 2 {
            heading.set_xalign(0.);
        }
        let group = gtk::SizeGroup::new(gtk::SizeGroupMode::Horizontal);
        group.add_widget(&heading);
        for row in 0..cfg.camera.len() {
            if let Some(cell) = grid.child_at(column as i32, row as i32) {
                group.add_widget(&cell);
            }
        }
        header.attach(&heading, column as i32, 0, 1, 1);
    }
    body.add(&header);
    let scroll = gtk::ScrolledWindow::new(gtk::Adjustment::NONE, gtk::Adjustment::NONE);
    class(&scroll, "camera-policies");
    scroll.set_policy(gtk::PolicyType::Never, gtk::PolicyType::Automatic);
    scroll.set_overlay_scrolling(false);
    scroll.set_propagate_natural_height(true);
    scroll.set_max_content_height(295);
    scroll.set_min_content_height(65);
    scroll.add(&grid);
    body.pack_start(&scroll, true, true, 0);
    (grid, lines)
}

fn collect(lines: &[Line]) -> Result<BTreeMap<String, RecordingPolicy>> {
    let mut policies = BTreeMap::new();
    for line in lines {
        if let Some(value) = line.policy()? {
            policies.insert(line.id.clone(), value);
        }
    }
    Ok(policies)
}

fn copy(value: &str, style: &str) -> gtk::Label {
    let label = text(value, style);
    label.set_max_width_chars(74);
    label.set_line_wrap_mode(gtk::pango::WrapMode::WordChar);
    label
}

pub(crate) fn present(parent: &Window, profile: setup::Profile, cfg: &Config) {
    let profile = Arc::new(profile);
    let current = match profile.recording_config(cfg) {
        Ok(value) => value,
        Err(error) => {
            setup::note(Some(parent), &error.to_string());
            return;
        }
    };
    let dialog = Dialog::new();
    dialog.set_title("Kestrel · Camera recording");
    dialog.set_transient_for(Some(parent));
    dialog.set_position(gtk::WindowPosition::CenterOnParent);
    dialog.set_modal(true);
    dialog.set_decorated(false);
    dialog.set_destroy_with_parent(true);
    dialog.set_type_hint(gdk::WindowTypeHint::Dialog);
    class(&dialog, "sharing");
    class(&dialog, "setup");
    let body = col(10);
    body.set_border_width(18);
    dialog.content_area().add(&body);
    let heading = row(10);
    heading.add(&icon("save", 19));
    heading.add(&label("Camera recording", "heading"));
    heading.add(&label(&format!("·  {}", current.camera.len()), "dim"));
    spacer(&heading);
    let close = button("close", "Close  ·  Esc", "Close camera recording");
    close.set_can_focus(true);
    class(&close, "outline");
    heading.add(&close);
    body.add(&heading);
    let default = current.recording_default();
    let mode = if default.motion() {
        "motion"
    } else {
        "continuous"
    };
    let expiry = default.retention_hours.map_or_else(
        || "no automatic deletion".to_owned(),
        |h| format!("delete after {h} hours"),
    );
    body.add(&copy(
        &format!("Default  ·  {mode}  ·  {expiry}"),
        "zone-camera",
    ));
    body.add(&copy("Motion keeps whole clips around each trigger. Set 0–30 seconds before and 0–300 after. Check Delete to expire eligible clips after 1–8760 hours.", "dim"));
    let (grid, lines) = table(&body, current);
    let note = copy("", "zone-warning");
    let confirm =
        CheckButton::with_label("Allow permanent deletion under the new or shorter periods");
    let back = button("back", "Back", "Edit camera recording settings");
    back.set_can_focus(true);
    class(&back, "outline");
    let save = Button::with_label("Save for next start");
    class(&save, "primary");
    body.add(&note);
    body.add(&confirm);
    let actions = row(10);
    let start = copy("Restart the recorder separately to apply changes. Reopen the viewer and web companion to match.","dim");
    start.set_max_width_chars(48);
    actions.pack_start(&start, true, true, 0);
    actions.add(&back);
    actions.add(&save);
    body.add(&actions);
    for (b, response) in [
        (&close, ResponseType::Cancel),
        (&save, ResponseType::Accept),
        (&back, ResponseType::Reject),
    ] {
        let weak = dialog.downgrade();
        b.connect_clicked(move |_| {
            if let Some(dialog) = weak.upgrade() {
                dialog.response(response);
            }
        });
    }
    dialog.connect_key_press_event(|d, event| {
        use gdk::keys::constants as key;
        if event.state().contains(gdk::ModifierType::CONTROL_MASK)
            && matches!(event.keyval(), key::q | key::Q)
        {
            setup::quit(d);
            return glib::Propagation::Stop;
        }
        if event.keyval() == key::Escape {
            d.response(ResponseType::Cancel);
            return glib::Propagation::Stop;
        }
        glib::Propagation::Proceed
    });
    let action = save.clone();
    confirm.connect_toggled(move |button| action.set_sensitive(button.is_active()));
    dialog.show_all();
    if current.recording != cfg.recording {
        note.set_text("Showing saved settings. Reopen the viewer to load these changes.");
    }
    loop {
        back.hide();
        confirm.hide();
        confirm.set_active(false);
        save.set_sensitive(true);
        grid.set_sensitive(true);
        if dialog.run() != ResponseType::Accept {
            break;
        }
        let draft = match collect(&lines) {
            Ok(value) => value,
            Err(error) => {
                note.set_text(&error.to_string());
                continue;
            }
        };
        if draft == current.recording {
            note.set_text("No changes to save.");
            continue;
        }
        let needs_consent = match profile.needs_expiry_consent(&draft) {
            Ok(value) => value,
            Err(error) => {
                note.set_text(&error.to_string());
                continue;
            }
        };
        grid.set_sensitive(false);
        let approved = if needs_consent {
            save.set_sensitive(false);
            note.set_text("Checking the recording folder…");
            let config = current.clone();
            let location = match setup::check(&dialog, move || Location::for_recorder(&config)) {
                None => break,
                Some(Err(error)) => {
                    note.set_text(&error.to_string());
                    continue;
                }
                Some(Ok(location)) => location,
            };
            let warning = if draft.is_empty() {
                "The default can also delete older motion clips from cameras removed from this profile."
            } else {
                "The recorder can delete older clips as soon as it restarts. Review the hours above."
            };
            note.set_text(&format!("{}\n{warning}", location.root().display()));
            confirm.show();
            back.show();
            back.grab_focus();
            match dialog.run() {
                ResponseType::Accept if confirm.is_active() => Some(location),
                ResponseType::Reject => {
                    note.set_text("");
                    continue;
                }
                _ => break,
            }
        } else {
            None
        };
        let source = profile.clone();
        confirm.hide();
        back.hide();
        save.set_sensitive(false);
        note.set_text("Saving. Closing this window won’t cancel the save.");
        match setup::save(&dialog, setup::Section::PerCamera, true, move || {
            source.save_policies(draft, approved)
        }) {
            None => break,
            Some(Err(error)) => note.set_text(&error.to_string()),
            Some(Ok(saved)) => {
                save.hide();
                close.grab_focus();
                if saved == Saved::NotSynced {
                    note.set_text("Saved, but the disk could not confirm the write. Check your file before restarting.");
                } else {
                    class(&note, "healthy");
                    note.set_text(
                        "Saved for next start. The running recorder continues unchanged.",
                    );
                }
                dialog.run();
                break;
            }
        }
    }
    dialog.hide();
    dialog.close();
}

#[test]
#[ignore = "requires a disposable GTK display"]
fn per_camera_recording_requires_the_direct_launch_path() -> Result<()> {
    use std::{cell::RefCell, fs, os::unix::fs::symlink, path::Path, rc::Rc, time::Duration};

    gtk::init()?;
    let dir = tempfile::tempdir()?;
    let profile = tempfile::NamedTempFile::new_in(dir.path())?;
    let data = format!(
        "store='{}'\n{}",
        dir.path().join("store").display(),
        include_str!("../cameras.example.toml")
    );
    fs::write(profile.path(), &data)?;
    let alias = dir.path().join("alias.toml");
    symlink(profile.path(), &alias)?;
    let loaded = Config::resolve(&alias)?;
    let running = Config::load(&loaded)?;
    let visit = |requested: &Path| {
        let parent = Window::new(gtk::WindowType::Toplevel);
        parent.show_all();
        let owner = parent.clone();
        let seen = Rc::new(RefCell::new(String::new()));
        let title = seen.clone();
        glib::timeout_add_local(Duration::from_millis(10), move || {
            let Some(dialog) = Window::list_toplevels()
                .into_iter()
                .filter_map(|widget| widget.downcast::<Dialog>().ok())
                .find(|d| {
                    d.is_mapped()
                        && d.transient_for().as_ref() == Some(&owner)
                        && d.title().as_deref() != Some("Kestrel · Opening profile")
                })
            else {
                return glib::ControlFlow::Continue;
            };
            title.replace(dialog.title().unwrap_or_default().to_string());
            dialog.response(ResponseType::Cancel);
            glib::ControlFlow::Break
        });
        setup::open(
            requested,
            &parent,
            &loaded,
            &running,
            setup::Section::PerCamera,
        );
        parent.close();
        seen.take()
    };
    assert_eq!(visit(profile.path()), "Kestrel · Camera recording");
    assert_eq!(visit(&alias), "Kestrel · Camera setup");
    fs::remove_file(&alias)?;
    fs::write(&alias, &data)?;
    fs::set_permissions(&alias, profile.as_file().metadata()?.permissions())?;
    assert_eq!(visit(&alias), "Kestrel · Camera setup");
    assert_eq!(fs::read_to_string(&alias)?, data);
    assert_eq!(fs::read_to_string(&loaded)?, data);
    Ok(())
}
