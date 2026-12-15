//! Camera settings are staged locally until the operator confirms one page.
//! The recorder and Kestrel's own motion settings have independent lifetimes.
use crate::{
    desktop_io::{self, Outcome},
    model::Config,
    video::{Feed, Health},
    widgets::*,
};
use gtk::{gdk, prelude::*, Button, Label, ResponseType, Window};
use kestrel_wall::inventory::isapi::controls::{
    Draft, Field, Limits, Page, Readback, Section, Target, BUSY, MISSING_LOGIN, UNCONFIRMED,
};
use std::{
    cell::{Cell, RefCell},
    path::Path,
    rc::Rc,
    time::Duration,
};

mod mask;

const LEGACY_WARNING: &str = "HTTP cannot verify this camera. Someone on the network could read or change settings in transit and fake a successful save. Use HTTP only on an isolated camera network. Closing Camera controls restores HTTPS.";

fn copy(text: &str, style: &str) -> Label {
    let value = label(text, style);
    value.set_xalign(0.);
    value.set_line_wrap(true);
    value.set_max_width_chars(40);
    value
}

fn action(icon: &str, text: &str, tip: &str) -> Button {
    let result = button(icon, text, tip);
    result.set_can_focus(true);
    result
}

// A scale or spin button would silently clamp a reported outlier. Leave
// this field empty until an operator chooses a replacement explicitly.
fn replacement_entry(
    current: &str,
    min: u32,
    max: u32,
    step: u32,
    changed: impl Fn(String) + 'static,
) -> gtk::Entry {
    let entry = gtk::Entry::new();
    entry.set_input_purpose(gtk::InputPurpose::Digits);
    entry.set_width_chars(12);
    let hint = if step == 1 {
        format!("{min}–{max} frames")
    } else {
        format!("{min}–{max} · step {step}")
    };
    entry.set_placeholder_text(Some(&hint));
    entry.set_tooltip_text(Some(&hint));
    if let Some(a) = entry.accessible() {
        a.set_name("Replacement keyframe interval");
    }
    let unchanged = current.to_owned();
    entry.connect_changed(move |entry| {
        let text = entry.text();
        changed(if text.is_empty() {
            unchanged.clone()
        } else {
            text.to_string()
        });
    });
    entry
}

// Keep values in the device's units until a widget renders them, and
// reconstruct whole advertised steps from the lower endpoint on input.
fn add_range(
    line: &gtk::Box,
    name: &str,
    (min, max, step): (u32, u32, u32),
    current: u32,
    fps: bool,
    changed: impl Fn(u32) + 'static,
) {
    let ticks = (max - min) / step;
    let raw = move |index: f64| min + (index.round() as u32).min(ticks) * step;
    if max > 600 {
        let unit = if fps { 100. } else { 1. };
        let lo = f64::from(min) / unit;
        let by = f64::from(step) / unit;
        let spin = gtk::SpinButton::with_range(lo, f64::from(max) / unit, by);
        spin.set_numeric(true);
        spin.set_snap_to_ticks(true);
        spin.set_digits(if fps { 2 } else { 0 });
        spin.set_value(f64::from(current) / unit);
        if let Some(a) = spin.accessible() {
            a.set_name(name);
        }
        spin.connect_value_changed(move |spin| changed(raw((spin.value() - lo) / by)));
        line.pack_start(&spin, true, true, 0);
        if fps {
            line.add(&label("fps", "dim"));
        }
    } else {
        // Index the advertised steps so dragging never creates intermediate
        // values that the camera rejects.
        let scale = gtk::Scale::with_range(gtk::Orientation::Horizontal, 0., f64::from(ticks), 1.);
        scale.set_digits(0);
        scale.set_draw_value(false);
        scale.set_round_digits(0);
        scale.set_value(f64::from((current - min) / step));
        scale.set_size_request(95, 32);
        if let Some(a) = scale.accessible() {
            a.set_name(name);
        }
        let render = move |n: u32| {
            if fps {
                format!("{} fps", f64::from(n) / 100.)
            } else {
                n.to_string()
            }
        };
        let count = label(&render(current), "footstrong");
        count.set_width_chars(if fps { 8 } else { 3 });
        line.pack_start(&scale, true, true, 0);
        line.add(&count);
        scale.connect_value_changed(move |scale| {
            let n = raw(scale.value());
            count.set_text(&render(n));
            changed(n);
        });
    }
}

struct Edits {
    page: Page,
    values: Vec<String>,
}

// A successful Image or Motion read cannot clear a Video mismatch.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Encoding {
    #[default]
    Ready,
    CheckVideo,
    Unsupported,
    Restart,
}

impl Encoding {
    // Firmware can change the codec as a side effect of a timing edit.
    fn after_failed_write(self, section: Section, dispatched: bool) -> Self {
        if section == Section::Video && dispatched {
            Self::CheckVideo
        } else {
            self
        }
    }
    fn reported(self, profile: &str, codec: Option<&str>) -> Self {
        match codec {
            None => self,
            Some(actual) if actual == profile => Self::Ready,
            Some("h264" | "h265") => Self::Restart,
            Some(_) => Self::Unsupported,
        }
    }
}

// A closed panel cannot show the preview's restart or unknown-encoding
// warning. Only Video pages have an expected profile codec.
fn closed_save_outcome(
    codec_edited: bool,
    profile_codec: Option<&str>,
    reported_codec: Option<&str>,
    readback: kestrel_wall::inventory::isapi::controls::Confirmation,
) -> Outcome {
    if !codec_edited && readback.verified() && reported_codec == profile_codec {
        Outcome::Saved
    } else {
        Outcome::WarningUnseen
    }
}

struct Panel {
    window: glib::WeakRef<Window>,
    target: RefCell<Result<Target, &'static str>>,
    legacy: Label,
    config: Config,
    index: usize,
    section: Cell<Section>,
    busy: Cell<bool>,
    saving: Cell<bool>,
    encoding: Cell<Encoding>,
    tabs: Vec<(Section, Button)>,
    status: Label,
    hint: Label,
    reload: Button,
    reset: Button,
    apply: Button,
    scroll: gtk::ScrolledWindow,
    form: gtk::Box,
    edit: RefCell<Option<Edits>>,
    preview: gtk::Overlay,
    notice: gtk::Box,
    feed: RefCell<Option<Feed>>,
    health: Label,
    mask: mask::Mask,
}

impl Panel {
    fn draft(&self) -> Option<Draft> {
        let edit = self.edit.borrow();
        let edit = edit.as_ref()?;
        Some(Draft {
            values: edit.values.clone(),
            grid: self.mask.grid.borrow().clone(),
        })
    }

    fn dirty(&self) -> bool {
        self.draft().is_some_and(|d| {
            self.edit
                .borrow()
                .as_ref()
                .is_some_and(|edit| d != edit.page.draft())
        })
    }

    fn changed(&self) {
        let dirty = self.dirty();
        self.reset.set_sensitive(dirty && !self.busy.get());
        self.apply.set_sensitive(dirty && !self.busy.get());
        if self.busy.get() {
            return;
        }
        if let Some(edit) = self.edit.borrow().as_ref() {
            if edit
                .page
                .fields()
                .iter()
                .zip(&edit.values)
                .any(|(field, value)| field.current() != value && !field.limits.accepts(value))
            {
                self.apply.set_sensitive(false);
                self.message(
                    "Choose a keyframe interval in the advertised range and step.",
                    true,
                );
                return;
            }
            let warning = edit.page.timing_warning();
            let read_only = edit.page.fields().is_empty() && self.mask.grid.borrow().is_none();
            match (dirty, warning) {
                (true, Some(text)) => {
                    self.message(&format!("Unsaved changes on this page.\n{text}"), true)
                }
                (_, Some(text)) => self.message(text, true),
                (true, _) => self.message("Unsaved changes on this page", false),
                _ if read_only => {
                    self.message("Read only. Reload to check for editable controls.", false)
                }
                _ => self.message("Settings match the camera.", false),
            }
        }
    }

    fn message(&self, text: &str, warning: bool) {
        self.status.set_text(text);
        super::style(&self.status, "signal", warning);
    }

    fn busy(&self, busy: bool) {
        self.busy.set(busy);
        for (section, tab) in &self.tabs {
            active(tab, *section == self.section.get());
            tab.set_sensitive(!busy);
        }
        self.reload.set_sensitive(!busy);
        self.form.set_sensitive(!busy);
        self.mask.surface.set_sensitive(!busy);
        self.changed();
    }

    fn load(self: &Rc<Self>, section: Section) {
        if self.busy.get() {
            return;
        }
        self.section.set(section);
        self.edit.take();
        self.mask.load(None);
        for child in self.form.children() {
            self.form.remove(&child);
        }
        self.hint.set_text(match section {
            Section::Image => "Adjust picture and lighting. Apply changes to see them in the live preview.",
            Section::Video => "Stream changes can interrupt live video and recording for all viewers.",
            Section::Motion => "The camera uses this grid for its motion events. Kestrel’s recording zones stay separate.",
        });
        self.busy(true);
        if self.feed.borrow().is_none() {
            self.preview_status("Waiting for camera settings…", false);
        }
        self.message("Reading camera settings…", false);
        let target = self.target.borrow().clone();
        let weak = Rc::downgrade(self);
        desktop_io::read(
            move || Ok(target.and_then(|t| t.read(section))),
            move |result| {
                let Some(panel) = weak.upgrade() else { return };
                panel.busy(false);
                match result.unwrap_or(Err("Camera settings are busy. Try again shortly.")) {
                    Ok(page) => {
                        panel.start_preview(&page);
                        panel.display(page);
                    }
                    Err(message) => {
                        if panel.feed.borrow().is_none() {
                            panel.preview_status("No preview available on this page.", false);
                        }
                        panel.hint.set_text("Controls unavailable");
                        panel.form.add(&copy(message, "signal"));
                        if panel
                            .target
                            .borrow()
                            .as_ref()
                            .is_ok_and(|t| t.offer_legacy_http(message))
                        {
                            panel.offer_http();
                        } else if panel
                            .target
                            .borrow()
                            .as_ref()
                            .is_ok_and(|t| t.https_failed(message))
                        {
                            panel.form.add(&copy("Check the camera’s HTTPS service and trust its certificate on this desktop before reloading.", "zone-copy"));
                        }
                        panel.form.show_all();
                        panel.message(
                            "Choose another page or reload after checking camera access.",
                            false,
                        );
                    }
                }
            },
        );
    }

    fn offer_http(self: &Rc<Self>) {
        self.form.add(&copy(
            "Check HTTPS support and certificate trust first. For older cameras without HTTPS, you can allow HTTP for this editor only.",
            "zone-copy",
        ));
        let button = Button::with_label("Use legacy HTTP…");
        class(&button, "outline");
        let weak = Rc::downgrade(self);
        button.connect_clicked(move |_| {
            let Some(panel) = weak.upgrade() else { return };
            panel.confirm(
                "Use unverified HTTP?",
                LEGACY_WARNING,
                "Allow HTTP for this editor",
                |p| {
                    if p.busy.get() || p.edit.borrow().is_some() {
                        return;
                    }
                    let enabled = p
                        .target
                        .borrow_mut()
                        .as_mut()
                        .is_ok_and(|t| t.enable_legacy_http().is_ok());
                    if enabled {
                        p.legacy.show();
                        p.load(p.section.get());
                    }
                },
            );
        });
        self.form.add(&button);
    }

    fn preview_status(&self, text: &str, live: bool) {
        self.health.set_text(match self.encoding.get() {
            Encoding::Ready => text,
            Encoding::Unsupported => "Unsupported encoding. Choose H.264 or H.265 on the camera.",
            Encoding::Restart => "Encoding differs from Camera setup. Update the profile and restart the viewer and recorder.",
            Encoding::CheckVideo => "Encoding unconfirmed. Reload Video to check it before reconnecting.",
        });
        self.notice.set_visible(!live);
        super::style(&self.health, "healthy", live);
    }

    fn stop_preview(&self) {
        // A disconnected preview can leave an old aspect ratio and a final
        // frame behind. Neither is a valid reference for a new grid.
        self.mask.preview(None);
        if let Some(feed) = self.feed.take() {
            self.preview.remove(&feed.widget);
        }
    }

    fn start_preview(&self, page: &Page) {
        let profile = &self.config.camera[self.index].codec;
        self.encoding
            .set(self.encoding.get().reported(profile, page.codec()));
        if self.encoding.get() != Encoding::Ready {
            self.stop_preview();
            self.preview_status("", false);
            return;
        }
        if self
            .feed
            .borrow_mut()
            .as_mut()
            .is_some_and(|f| matches!(f.check(), Health::Waiting | Health::Running))
        {
            return;
        }
        self.stop_preview();
        self.preview_status("Connecting to camera…", false);
        match Feed::preview(&self.config, &self.config.camera[self.index]) {
            Ok(mut feed) => {
                self.preview.add(&feed.widget);
                feed.widget.show_all();
                feed.start();
                self.feed.replace(Some(feed));
            }
            Err(_) => self.preview_status("Preview unavailable. Reload to reconnect.", false),
        }
    }

    // The streaming thread can invalidate the painted geometry between
    // timer ticks. Never start or commit a gesture against a stale overlay.
    fn grid_ready(&self) -> bool {
        if self.busy.get() {
            self.mask.cancel_drag();
            return false;
        }
        let aspect = self.feed.try_borrow_mut().ok().and_then(|mut feed| {
            let feed = feed.as_mut()?;
            feed.check();
            feed.editing_aspect()
        });
        self.mask.accept_preview(aspect)
    }

    fn tick(&self) {
        let mut feed = self.feed.borrow_mut();
        let Some(feed) = feed.as_mut() else { return };
        let state = feed.check();
        self.mask.preview(feed.editing_aspect());
        let text = match state {
            Health::Running => "●   Live preview",
            Health::Waiting => "Connecting to camera…",
            Health::Unauthorized => "Preview login failed",
            _ => "Preview unavailable. Reload to reconnect.",
        };
        if self.health.text().as_str() != text {
            self.preview_status(text, state == Health::Running);
        }
    }

    fn display(self: &Rc<Self>, page: Page) {
        for child in self.form.children() {
            self.form.remove(&child);
        }
        let draft = page.draft();
        self.mask.load(draft.grid);
        for (i, field) in page.fields().iter().enumerate() {
            self.add_field(i, field);
        }
        for (label, value) in page.readings() {
            self.form
                .add(&copy(&format!("{label}  ·  {value}"), "zone-copy"));
        }
        if page.fields().is_empty() && self.mask.grid.borrow().is_none() {
            self.form.add(&copy(
                "Read only. Editable controls are unavailable. Reload to check again.",
                "signal",
            ));
        }
        if self.section.get() == Section::Motion {
            if let Some(grid) = page.reported_grid() {
                self.form
                    .add(&gtk::Separator::new(gtk::Orientation::Horizontal));
                self.form.add(&self.mask.tools);
                self.form.add(&self.mask.reported(grid));
            } else {
                self.form.add(&copy(
                    "This camera did not report a supported motion grid.",
                    "signal",
                ));
            }
        }
        self.edit.replace(Some(Edits {
            page,
            values: draft.values,
        }));
        self.form.show_all();
        self.scroll.vadjustment().set_value(0.);
        self.changed();
    }

    fn set(&self, i: usize, text: String) {
        if let Some(value) = self
            .edit
            .borrow_mut()
            .as_mut()
            .and_then(|edit| edit.values.get_mut(i))
        {
            *value = text;
        }
        self.changed();
    }

    fn add_field(self: &Rc<Self>, i: usize, field: &Field) {
        let line = row(10);
        let name = copy(field.label, "zone-copy");
        name.set_width_chars(15);
        name.set_max_width_chars(16);
        if field.replacement_only() {
            name.set_text(&format!("{}\nCamera · {}", field.label, field.current()));
            name.set_line_wrap_mode(gtk::pango::WrapMode::WordChar);
        }
        line.add(&name);
        let weak = Rc::downgrade(self);
        match &field.limits {
            Limits::Options(options) => {
                let combo = gtk::ComboBoxText::new();
                let mut selected = None;
                for (index, text) in options.iter().enumerate() {
                    combo.append(Some(text), &field.display(text));
                    if text == field.current() {
                        selected = Some(index as u32);
                    }
                }
                combo.set_active(selected);
                combo.set_sensitive(options.len() > 1 || field.replacement_only());
                if let Some(a) = combo.accessible() {
                    a.set_name(field.label);
                }
                combo.connect_changed(move |combo| {
                    if let (Some(panel), Some(id)) = (weak.upgrade(), combo.active_id()) {
                        panel.set(i, id.to_string());
                    }
                });
                line.pack_start(&combo, true, true, 0);
            }
            Limits::Range { min, max, step } if field.replacement_only() => {
                let entry = replacement_entry(field.current(), *min, *max, *step, move |value| {
                    if let Some(panel) = weak.upgrade() {
                        panel.set(i, value);
                    }
                });
                line.pack_start(&entry, true, true, 0);
            }
            Limits::Range { min, max, step } => {
                let Ok(current) = field.current().parse::<u32>() else {
                    return;
                };
                add_range(
                    &line,
                    field.label,
                    (*min, *max, *step),
                    current,
                    field.frame_rate(),
                    move |n| {
                        if let Some(panel) = weak.upgrade() {
                            panel.set(i, n.to_string());
                        }
                    },
                );
            }
        }
        self.form.add(&line);
    }

    fn discard(self: &Rc<Self>, proceed: impl Fn(&Rc<Self>) + 'static) {
        if self.dirty() {
            self.confirm(
                "Discard your changes?",
                "Your edits have not been sent to the camera.",
                "Discard",
                proceed,
            )
        } else {
            proceed(self)
        }
    }

    fn confirm(
        self: &Rc<Self>,
        title: &str,
        text: &str,
        verb: &str,
        proceed: impl Fn(&Rc<Self>) + 'static,
    ) {
        let Some(parent) = self.window.upgrade() else {
            return;
        };
        let weak = Rc::downgrade(self);
        Self::question(&parent, title, text, verb, move |_| {
            if let Some(panel) = weak.upgrade() {
                proceed(&panel);
            }
        });
    }

    fn question(
        parent: &Window,
        title: &str,
        text: &str,
        verb: &str,
        proceed: impl FnOnce(&Window) + 'static,
    ) {
        let dialog = gtk::Dialog::new();
        dialog.set_modal(true);
        dialog.set_transient_for(Some(parent));
        dialog.set_destroy_with_parent(true);
        dialog.set_position(gtk::WindowPosition::CenterOnParent);
        dialog.set_decorated(false);
        class(&dialog, "sharing");
        let body = dialog.content_area();
        body.set_border_width(18);
        body.set_spacing(12);
        let heading = copy(title, "heading");
        heading.set_line_wrap_mode(gtk::pango::WrapMode::WordChar);
        heading.set_lines(3);
        heading.set_ellipsize(gtk::pango::EllipsizeMode::End);
        body.add(&heading);
        let scroll = gtk::ScrolledWindow::new(gtk::Adjustment::NONE, gtk::Adjustment::NONE);
        scroll.set_policy(gtk::PolicyType::Never, gtk::PolicyType::Automatic);
        scroll.set_max_content_height(320);
        scroll.set_propagate_natural_height(true);
        let details = copy(text, "zone-copy");
        details.set_max_width_chars(56);
        details.set_width_chars(48);
        scroll.add(&details);
        body.add(&scroll);
        let cancel = dialog.add_button("Cancel", ResponseType::Cancel);
        class(&cancel, "outline");
        class(&dialog.add_button(verb, ResponseType::Accept), "primary");
        dialog.set_default_response(ResponseType::Cancel);
        let proceed = RefCell::new(Some(proceed));
        dialog.connect_response(move |d, response| {
            let Some(proceed) = proceed.take() else {
                return;
            };
            let parent = d.transient_for();
            let accepted = response == ResponseType::Accept && d.is_mapped();
            if response != ResponseType::DeleteEvent {
                d.close();
            }
            if let Some(parent) = parent.filter(|p| accepted && p.is_mapped()) {
                proceed(&parent);
            }
        });
        dialog.show_all();
        cancel.grab_focus();
    }

    fn review(self: &Rc<Self>) {
        if self.busy.get() || !self.dirty() {
            return;
        }
        let Some(draft) = self.draft() else { return };
        let edit = self.edit.borrow();
        let Some(edit) = edit.as_ref() else { return };
        let mut changes=vec!["Apply only if you are the sole editor and this address will stay with this camera. A swap or another edit during the save could change the wrong device or overwrite work.".to_owned()];
        let legacy = self.target.borrow().as_ref().is_ok_and(Target::legacy_http);
        if legacy {
            changes.insert(0, LEGACY_WARNING.to_owned());
        }
        match edit.page.review(&draft) {
            Err(message) => {
                self.message(message, true);
                return;
            }
            Ok(Some(warning)) => changes.push(warning.to_owned()),
            Ok(None) => {}
        }
        changes.push(String::new());
        let mut codec = false;
        for (field, new) in edit.page.fields().iter().zip(&draft.values) {
            if field.current() != new {
                codec |= field.codec();
                changes.push(format!(
                    "{}    {} → {}",
                    field.label,
                    field.display(field.current()),
                    field.display(new)
                ));
            }
        }
        let previous = edit.page.draft();
        if let (Some(old), Some(new)) = (previous.grid, draft.grid.as_ref()) {
            if &old != new {
                changes.push(format!(
                    "Grid changed    {} → {} cells watched",
                    old.count(),
                    new.count()
                ));
                if new.count() == 0 {
                    changes.push("An empty grid may stop camera motion events.".into());
                }
            }
        }
        if self.section.get() == Section::Video {
            changes.push("\nThe stream may restart and interrupt recording.".into());
            if codec {
                changes.push("Update Camera setup. Restart the viewer, recorder and any web companion. Pair Away again. Verify live video and a new clip.".into());
            }
        }
        let name = &self.config.camera[self.index].name;
        let title = format!("Apply changes to {name}?");
        self.confirm(
            &title,
            &changes.join("\n"),
            if legacy {
                "Apply over HTTP"
            } else {
                "Apply to camera"
            },
            move |panel| panel.save(draft.clone(), codec),
        );
    }

    fn save(self: &Rc<Self>, draft: Draft, codec: bool) {
        // Only send the exact draft the operator just reviewed.
        if self.busy.get() || self.draft().as_ref() != Some(&draft) {
            return;
        }
        if desktop_io::saving() || desktop_io::closing() {
            self.message(BUSY, true);
            return;
        }
        let Some(edit) = self.edit.take() else { return };
        let target = self.target.borrow().clone();
        self.saving.set(true);
        self.busy(true);
        self.message("Applying changes… Wait here for confirmation. Close returns to the wall while the save continues. Ctrl+Q quits Kestrel.", false);
        let weak = Rc::downgrade(self);
        let profile_codec = (self.section.get() == Section::Video)
            .then(|| self.config.camera[self.index].codec.clone());
        desktop_io::save_camera(
            self.config.camera[self.index].id.clone(),
            self.section.get(),
            move |allowed| {
                let answer = target.and_then(|t| t.apply_if(&edit.page, &draft, allowed));
                Ok((answer, edit))
            },
            move |result| {
                let (answer, prior) = match result {
                    Ok((answer, edit)) => (answer, Some(edit)),
                    Err(_) => (Err(UNCONFIRMED), None),
                };
                let Some(panel) = weak.upgrade() else {
                    return answer.map_or(Outcome::WarningUnseen, |(page, readback)| {
                        closed_save_outcome(codec, profile_codec.as_deref(), page.codec(), readback)
                    });
                };
                panel.saving.set(false);
                panel.busy(false);
                match answer {
                    Ok((page, readback)) => {
                        if panel.section.get() == Section::Video {
                            panel.stop_preview();
                            if page.codec().is_none() {
                                panel.encoding.set(Encoding::CheckVideo);
                            }
                            panel.start_preview(&page);
                        }
                        panel.display(page);
                        let legacy = panel
                            .target
                            .borrow()
                            .as_ref()
                            .is_ok_and(Target::legacy_http);
                        let codec = codec && panel.encoding.get() == Encoding::Restart;
                        let text = match (readback.status, codec) {
                            (Readback::Unconfirmed, true) => "The camera may have changed. Check the refreshed encoding and Camera setup before restarting the viewer and recorder.",
                            (Readback::Unconfirmed, false) => "The save is unconfirmed. The camera may have changed. Check these refreshed settings before trying again.",
                            (Readback::Mismatch, _) => "The requested values did not match. Check the reported settings.",
                            (Readback::Verified | Readback::Adjusted, true) if legacy => "HTTP reported the new encoding. Update Camera setup, restart viewers and recorder, then pair Away again.",
                            (Readback::Verified, false) if legacy => "HTTP readback matches. Camera identity is unverified.",
                            (Readback::GridChanged, _) => "Edits applied. The camera also changed or stopped reporting its grid. Check the motion area.",
                            (Readback::Adjusted, true) => "Encoding verified. Other values changed too. Update Camera setup, restart viewers and recorder, then pair Away again.",
                            (Readback::Adjusted, false) => "Edits applied. The camera adjusted other settings. Review the refreshed values.",
                            (Readback::Verified, true) => "Encoding verified. Update Camera setup and restart the viewer, recorder and any web companion. Pair Away again.",
                            (Readback::Verified, false) if readback.timing_warning.is_some() => "The edited values match the camera.",
                            (Readback::Verified, false) => "Applied and verified on the camera.",
                        };
                        let adjusted = !readback.verified();
                        if let Some(warning) = readback.timing_warning {
                            panel.message(&format!("{text}\n{warning}"), true);
                        } else {
                            panel.message(text, codec || adjusted || legacy);
                        }
                        if adjusted {
                            Outcome::WarningShown
                        } else {
                            Outcome::Saved
                        }
                    }
                    Err(BUSY) => {
                        // No settings were sent. The visible form,
                        // grid and preview are still valid. Retry goes through
                        // confirmation and every identity/freshness check.
                        panel.edit.replace(prior);
                        panel.changed();
                        panel.message(BUSY, true);
                        Outcome::WarningShown
                    }
                    Err(message) => {
                        // A failed readback may still follow a successful write.
                        // Never let an old draft be submitted a second time.
                        let next = panel
                            .encoding
                            .get()
                            .after_failed_write(panel.section.get(), message == UNCONFIRMED);
                        if panel.encoding.replace(next) != next {
                            panel.stop_preview();
                            panel.preview_status("", false);
                        }
                        for child in panel.form.children() {
                            panel.form.remove(&child);
                        }
                        panel.mask.load(None);
                        panel.message(message, true);
                        Outcome::WarningShown
                    }
                }
            },
        );
    }
}

/// Settings has no Devices card, so it must obtain its own one-use grant.
pub(crate) fn request(parent: &Window, config_path: &Path, cfg: &Rc<Config>, index: usize) {
    let path = config_path.to_owned();
    ask_login(parent, cfg.clone(), index, move |window, cfg, i| {
        open_editor(window, cfg, i, Target::for_settings(&path, cfg, i));
    });
}

fn ask_login(
    parent: &Window,
    cfg: Rc<Config>,
    index: usize,
    open: impl FnOnce(&Window, &Config, usize) + 'static,
) {
    let Some(prompt) = cfg
        .camera
        .get(index)
        .and_then(super::devices::controls_prompt)
    else {
        return;
    };
    if cfg.username.is_empty() || cfg.password.is_empty() {
        let dialog = gtk::MessageDialog::new(
            Some(parent),
            gtk::DialogFlags::MODAL | gtk::DialogFlags::DESTROY_WITH_PARENT,
            gtk::MessageType::Info,
            gtk::ButtonsType::Close,
            MISSING_LOGIN,
        );
        dialog.set_title("Kestrel · Camera login needed");
        dialog.connect_response(|dialog, _| dialog.close());
        dialog.show_all();
        return;
    }
    // Bind the approval to the immutable profile and camera that supplied
    // the visible HTTPS origin. Reopening controls asks again.
    Panel::question(
        parent,
        "Camera controls",
        &prompt,
        "Use login for controls",
        move |window| {
            open(window, &cfg, index);
        },
    );
}

// The Devices card already obtained consent in its inline confirmation.
pub(super) fn show_confirmed(parent: &Window, config_path: &Path, cfg: &Config, index: usize) {
    open_editor(parent, cfg, index, Target::new(config_path, cfg, index));
}

fn open_editor(parent: &Window, cfg: &Config, index: usize, target: Result<Target, &'static str>) {
    let Some(camera) = cfg.camera.get(index) else {
        return;
    };
    let window = Window::new(gtk::WindowType::Toplevel);
    window.set_title("Kestrel · Camera controls");
    window.set_transient_for(Some(parent));
    window.set_destroy_with_parent(true);
    window.set_modal(true);
    window.set_decorated(false);
    window.set_type_hint(gdk::WindowTypeHint::Dialog);
    window.set_position(gtk::WindowPosition::CenterOnParent);
    let width = (parent.allocated_width() - 48).clamp(850, 1240);
    let height = (parent.allocated_height() - 56).clamp(475, 760);
    window.set_default_size(width, height);
    class(&window, "sharing");
    class(&window, "camera-control");
    let body = col(14);
    body.set_border_width(18);
    let header = row(10);
    header.add(&icon("settings", 22));
    header.add(&label("Camera controls", "heading"));
    header.add(&divider());
    let name = label(&camera.name, "zone-camera");
    name.set_tooltip_text(Some(&camera.name));
    name.set_single_line_mode(true);
    name.set_ellipsize(gtk::pango::EllipsizeMode::End);
    name.set_max_width_chars(24);
    header.add(&name);
    spacer(&header);
    let tabs = vec![
        (
            Section::Image,
            action(
                "camera",
                "Image",
                "Picture, exposure and day or night settings",
            ),
        ),
        (
            Section::Video,
            action("pulse", "Video", "Stream encoding and resolution"),
        ),
        (
            Section::Motion,
            action("zones", "Motion", "Set the camera’s detection grid"),
        ),
    ];
    for (_, button) in &tabs {
        header.add(button);
    }
    header.add(&divider());
    let close = action("close", "Close  ·  Esc", "Return to Kestrel");
    class(&close, "outline");
    header.add(&close);
    body.add(&header);
    let legacy = copy("Unverified HTTP · Settings can be read or altered in transit. Close this editor to restore HTTPS.", "signal");
    legacy.set_max_width_chars(96);
    legacy.set_no_show_all(true);
    body.add(&legacy);
    body.add(&gtk::Separator::new(gtk::Orientation::Horizontal));
    let work = row(18);
    let left = col(10);
    let preview = gtk::Overlay::new();
    class(&preview, "tile");
    let mask = mask::Mask::new();
    preview.add_overlay(&mask.surface);
    let notice = placeholder("Camera preview", "Grid editing needs a live picture");
    class(&notice, "pill");
    preview.add_overlay(&notice);
    preview.set_overlay_pass_through(&notice, true);
    left.pack_start(&preview, true, true, 0);
    let health = copy("Waiting for camera settings…", "dim");
    left.add(&health);
    work.pack_start(&left, true, true, 0);
    let right = col(12);
    right.set_size_request(366, -1);
    let hint = copy("", "zone-copy");
    right.add(&hint);
    let scroll = gtk::ScrolledWindow::new(gtk::Adjustment::NONE, gtk::Adjustment::NONE);
    scroll.set_policy(gtk::PolicyType::Never, gtk::PolicyType::Automatic);
    let form = col(10);
    form.set_margin_end(12);
    scroll.add(&form);
    right.pack_start(&scroll, true, true, 0);
    work.add(&right);
    body.pack_start(&work, true, true, 0);
    body.add(&gtk::Separator::new(gtk::Orientation::Horizontal));
    let footer = row(10);
    let status = copy("", "dim");
    status.set_max_width_chars(64);
    footer.pack_start(&status, true, true, 0);
    let reload = action(
        "pulse",
        "Reload",
        "Read the current values from this camera",
    );
    let reset = action("undo", "Reset edits", "Restore this page’s original values");
    let apply = action("check", "Apply…", "Review the changes before sending them");
    class(&reload, "outline");
    class(&reset, "outline");
    class(&apply, "primary");
    for button in [&reload, &reset, &apply] {
        footer.add(button);
    }
    body.add(&footer);
    window.add(&body);
    let panel = Rc::new(Panel {
        window: window.downgrade(),
        target: RefCell::new(target),
        legacy,
        config: cfg.clone(),
        index,
        section: Cell::new(Section::Image),
        busy: Cell::default(),
        saving: Cell::default(),
        encoding: Cell::default(),
        tabs,
        status,
        hint,
        reset,
        reload,
        apply,
        form,
        scroll,
        edit: RefCell::default(),
        preview,
        notice,
        feed: RefCell::default(),
        health,
        mask,
    });
    mask::Mask::connect(&panel);
    for &(section, ref tab) in &panel.tabs {
        let weak = Rc::downgrade(&panel);
        tab.connect_clicked(move |_| {
            if let Some(p) = weak.upgrade() {
                if p.section.get() != section {
                    p.discard(move |p| p.load(section));
                }
            }
        });
    }
    let weak = Rc::downgrade(&panel);
    panel.reset.connect_clicked(move |_| {
        if let Some(p) = weak.upgrade() {
            if let Some(edit) = p.edit.take() {
                p.display(edit.page);
            }
        }
    });
    let weak = Rc::downgrade(&panel);
    panel.reload.connect_clicked(move |_| {
        if let Some(p) = weak.upgrade() {
            p.discard(|p| p.load(p.section.get()));
        }
    });
    let weak = Rc::downgrade(&panel);
    panel.apply.connect_clicked(move |_| {
        if let Some(p) = weak.upgrade() {
            p.review();
        }
    });
    let weak = window.downgrade();
    close.connect_clicked(move |_| {
        if let Some(w) = weak.upgrade() {
            w.close();
        }
    });
    let parent = parent.downgrade();
    let weak = Rc::downgrade(&panel);
    window.connect_key_press_event(move |window, e| {
        use gdk::keys::constants as key;
        if e.keyval() == key::Escape {
            if !weak.upgrade().is_some_and(|panel| panel.mask.cancel_drag()) {
                window.close();
            }
        } else if e.state().contains(gdk::ModifierType::CONTROL_MASK)
            && matches!(e.keyval(), key::q | key::Q)
        {
            if let Some(panel) = weak.upgrade() {
                let parent = parent.clone();
                if panel.saving.get() {
                    window.close();
                }
                panel.discard(move |_| {
                    if let Some(parent) = parent.upgrade() {
                        parent.close();
                    }
                });
            }
        } else {
            return glib::Propagation::Proceed;
        }
        glib::Propagation::Stop
    });
    let weak = Rc::downgrade(&panel);
    glib::timeout_add_local(Duration::from_millis(240), move || {
        let Some(panel) = weak.upgrade() else {
            return glib::ControlFlow::Break;
        };
        panel.tick();
        glib::ControlFlow::Continue
    });
    window.show_all();
    window.present();
    panel.load(Section::Image);
    window.connect_delete_event(move |_, _| {
        // Ownership of an accepted Apply lives in desktop_io, independent
        // of this dialog. Closing the controls never starts another write.
        if panel.dirty() {
            panel.discard(|p| {
                p.edit.take();
                if let Some(w) = p.window.upgrade() {
                    w.close();
                }
            });
            return glib::Propagation::Stop;
        }
        glib::Propagation::Proceed
    });
}

#[cfg(test)]
mod tests {
    use super::{Encoding, Section};

    fn settings_fixture() -> super::Config {
        let mut cfg = super::Config::parse(include_str!("../../cameras.example.toml")).unwrap();
        cfg.camera[0].url = "rtsp://192.168.1.2:8554/Streaming/Channels/101?token=hidden".into();
        cfg.camera[1].url = "rtsp://192.168.1.3/unrecognized".into();
        cfg
    }

    #[test]
    fn settings_do_not_suggest_certificate_changes_after_an_https_response() {
        use super::*;
        let mut cfg = settings_fixture();
        cfg.username = "viewer".into();
        cfg.password = "fixture".into();
        let target = Target::for_settings(Path::new("demo"), &cfg, 0).unwrap();
        assert!(!target.https_failed("Access denied. Check the camera login and Digest support."));
        assert!(!target.https_failed("This camera did not report editable controls for this page."));
        assert!(!target.https_failed(BUSY));
    }

    #[test]
    #[ignore = "requires a disposable GTK display"]
    fn settings_controls_wait_for_one_explicit_target_specific_approval() -> anyhow::Result<()> {
        use super::*;
        use std::net::{TcpListener, TcpStream};

        gtk::init()?;
        let parent = Window::new(gtk::WindowType::Toplevel);
        parent.show_all();
        let mut cfg = settings_fixture();
        cfg.username.clear();
        cfg.password.clear();
        ask_login(&parent, Rc::new(cfg.clone()), 0, |_, _, _| {
            panic!("Missing login authorized")
        });
        let notice = Window::list_toplevels()
            .into_iter()
            .filter_map(|w| w.downcast::<gtk::MessageDialog>().ok())
            .find(|d| d.is_mapped() && d.transient_for().as_ref() == Some(&parent))
            .unwrap();
        assert!(notice.widget_for_response(ResponseType::Accept).is_none());
        notice.response(ResponseType::Close);
        while gtk::events_pending() {
            gtk::main_iteration_do(false);
        }
        cfg.username = "viewer".into();
        cfg.password = "fixture".into();
        let cfg = Rc::new(cfg);
        let listener = TcpListener::bind(("127.0.0.1", 0))?;
        listener.set_nonblocking(true)?;
        let address = listener.local_addr()?;
        // Replace opening the editor with a loopback connection. The same
        // immutable profile and index must reach the callback exactly once.
        let opened = Rc::new(Cell::new(None));
        let ask = |i| {
            let seen = opened.clone();
            let original = cfg.clone();
            ask_login(&parent, cfg.clone(), i, move |_, profile, index| {
                seen.set(Some((std::ptr::eq(profile, &*original), index)));
                let _ = TcpStream::connect(address);
            });
            Window::list_toplevels()
                .into_iter()
                .filter_map(|w| w.downcast::<gtk::Dialog>().ok())
                .find(|d| d.is_mapped() && d.transient_for().as_ref() == Some(&parent))
        };
        assert!(ask(1).is_none());
        assert!(ask(usize::MAX).is_none());
        let first = ask(0).unwrap();
        let cancel = first.widget_for_response(ResponseType::Cancel).unwrap();
        assert!(cancel.is_focus() && cancel.has_default());
        first.response(ResponseType::Cancel);
        first.response(ResponseType::Accept);
        while gtk::events_pending() {
            gtk::main_iteration_do(false);
        }
        let hidden = ask(0).unwrap();
        hidden.hide();
        hidden.response(ResponseType::Accept);
        let second = ask(0).unwrap();
        assert_eq!(opened.get(), None);
        assert_eq!(
            listener.accept().unwrap_err().kind(),
            std::io::ErrorKind::WouldBlock
        );
        second.response(ResponseType::Accept);
        second.response(ResponseType::Accept);
        listener.accept()?;
        assert_eq!(opened.get(), Some((true, 0)));
        assert_eq!(
            listener.accept().unwrap_err().kind(),
            std::io::ErrorKind::WouldBlock
        );
        parent.close();
        Ok(())
    }

    #[test]
    #[ignore = "requires a disposable GTK display"]
    fn a_reported_keyframe_outlier_never_stages_a_clamped_value() -> anyhow::Result<()> {
        use gtk::prelude::*;
        use std::{cell::RefCell, rc::Rc};
        gtk::init()?;
        let value = Rc::new(RefCell::new("5000".to_owned()));
        let draft = value.clone();
        let entry = super::replacement_entry("5000", 1, 4096, 1, move |v| {
            draft.replace(v);
        });
        assert!(entry.text().is_empty());
        assert_eq!(value.borrow().as_str(), "5000");
        entry.set_text("30");
        assert_eq!(value.borrow().as_str(), "30");
        entry.set_text("");
        assert_eq!(value.borrow().as_str(), "5000");
        Ok(())
    }

    #[test]
    #[ignore = "requires a disposable GTK display"]
    fn fps_widgets_show_fps_and_commit_only_advertised_hundredths() -> anyhow::Result<()> {
        use gtk::prelude::*;
        use std::{cell::Cell, rc::Rc};
        gtk::init()?;
        let range = |limits, current, fps| {
            let line = super::row(10);
            let value = Rc::new(Cell::new(current));
            let draft = value.clone();
            super::add_range(&line, "Test", limits, current, fps, move |v| draft.set(v));
            let window = gtk::Window::new(gtk::WindowType::Toplevel);
            window.add(&line);
            window.show_all();
            (window, line.children(), value)
        };
        for (limits, current, text, typed, written) in [
            ((500, 2000, 100), 1000, "10.00", "12.35", 1200),
            ((537, 2037, 25), 1012, "10.12", "11.14", 1112),
        ] {
            let (_window, widgets, draft) = range(limits, current, true);
            let spin = widgets[0].downcast_ref::<gtk::SpinButton>().unwrap();
            assert_eq!(spin.text().as_str(), text);
            assert_eq!(
                widgets[1].downcast_ref::<gtk::Label>().unwrap().text(),
                "fps"
            );
            spin.set_text(typed);
            spin.update();
            assert_eq!(draft.get(), written);
        }
        let (_window, widgets, draft) = range((100, 600, 25), 275, true);
        let value = widgets[1].downcast_ref::<gtk::Label>().unwrap();
        assert_eq!(value.text(), "2.75 fps");
        widgets[0]
            .downcast_ref::<gtk::Scale>()
            .unwrap()
            .set_value(9.);
        assert_eq!(value.text(), "3.25 fps");
        assert_eq!(draft.get(), 325);
        let (_window, widgets, draft) = range((0, 100, 5), 30, false);
        widgets[0]
            .downcast_ref::<gtk::Scale>()
            .unwrap()
            .set_value(9.);
        assert_eq!(
            widgets[1].downcast_ref::<gtk::Label>().unwrap().text(),
            "45"
        );
        assert_eq!(draft.get(), 45);
        Ok(())
    }

    #[test]
    fn frame_rate_changes_can_change_encoding_even_without_a_codec_edit() {
        let pending = Encoding::Ready.after_failed_write(Section::Video, true);
        assert_eq!(pending, Encoding::CheckVideo);
        assert_eq!(pending.reported("h265", None), Encoding::CheckVideo);
        assert_eq!(pending.reported("h265", Some("h264")), Encoding::Restart);
        assert_eq!(pending.reported("h265", Some("h265")), Encoding::Ready);
        for section in [Section::Image, Section::Motion] {
            assert_eq!(
                Encoding::Ready.after_failed_write(section, true),
                Encoding::Ready
            );
        }
        assert_eq!(
            Encoding::Ready.after_failed_write(Section::Video, false),
            Encoding::Ready
        );
    }

    #[test]
    fn reload_and_other_pages_preserve_the_restart_notice_until_the_codec_matches() {
        for (launch, changed) in [("h264", "h265"), ("h265", "h264")] {
            assert_eq!(
                Encoding::Ready.reported(launch, Some("unsupported")),
                Encoding::Unsupported
            );
            let mismatch = Encoding::Ready.reported(launch, Some(changed));
            assert_eq!(mismatch, Encoding::Restart);
            assert_eq!(mismatch.reported(launch, Some(changed)), mismatch);
            assert_eq!(mismatch.reported(launch, None), mismatch);
            assert_eq!(mismatch.reported(launch, Some(launch)), Encoding::Ready);
            assert_eq!(
                Encoding::CheckVideo.reported(launch, None),
                Encoding::CheckVideo
            );
            assert_eq!(
                Encoding::CheckVideo.reported(launch, Some(changed)),
                mismatch
            );
        }
    }

    #[test]
    fn closed_video_controls_warn_unless_the_profile_codec_is_confirmed() {
        use super::{closed_save_outcome, Outcome, Readback};
        use kestrel_wall::inventory::isapi::controls::Confirmation;
        let matched = Confirmation {
            status: Readback::Verified,
            timing_warning: None,
        };
        let profile = Some("h264");
        for reported in [Some("h265"), Some("unsupported"), None] {
            assert!(matches!(
                closed_save_outcome(false, profile, reported, matched),
                Outcome::WarningUnseen
            ));
        }
        assert!(matches!(
            closed_save_outcome(false, profile, profile, matched),
            Outcome::Saved
        ));
        assert!(matches!(
            closed_save_outcome(true, profile, profile, matched),
            Outcome::WarningUnseen
        ));
        assert!(matches!(
            closed_save_outcome(
                false,
                profile,
                profile,
                Confirmation {
                    status: Readback::Unconfirmed,
                    ..matched
                }
            ),
            Outcome::WarningUnseen
        ));
        // Image and Motion have no codec to check.
        assert!(matches!(
            closed_save_outcome(false, None, None, matched),
            Outcome::Saved
        ));
    }
}
