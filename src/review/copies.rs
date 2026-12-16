//! One explicit, local copy job shared by both archive views. The progress
//! strip lives outside the video so returning to the wall never hides a job.
mod range;
use super::export::{Bundle, Job, Selection, Status};
use crate::{
    model::{Clip, Config},
    widgets::*,
};
use gtk::{
    prelude::*, Button, FileChooserAction, FileChooserDialog, Label, ProgressBar, ResponseType,
    Window,
};
use std::{cell::RefCell, path::PathBuf, rc::Rc, sync::Arc, time::Duration};

#[derive(Clone, Copy)]
pub(super) struct Point {
    pub index: usize,
    pub offset: f64,
    pub exact: bool,
}

pub struct Copies {
    pub strip: gtk::Box,
    message: Label,
    progress: ProgressBar,
    action: Button,
    open: Button,
    parent: glib::WeakRef<Window>,
    config: PathBuf,
    job: RefCell<Option<Job>>,
    saved: RefCell<Option<Bundle>>,
    verifying: std::cell::Cell<bool>,
}

fn description(count: usize, bytes: u64) -> String {
    let unit = if count == 1 { "clip" } else { "clips" };
    let mib = bytes as f64 / (1 << 20) as f64;
    let size = if mib >= 1024. {
        format!("{:.1} GiB", mib / 1024.)
    } else if mib < 1. {
        "under 1 MiB".into()
    } else {
        format!("{mib:.0} MiB")
    };
    format!("{count} original {unit}  ·  {size}")
}

fn cleanup_message(location: Option<PathBuf>) -> String {
    match location {
        Some(path) => format!(
            "Incomplete copy. Check the hidden folder at {}",
            path.display()
        ),
        None => {
            "Incomplete copy. Check the destination for a hidden .kestrel-…partial folder.".into()
        }
    }
}

fn unsynced(path: &std::path::Path) -> String {
    format!(
        "Saved in {}, but disk sync failed. Check this copy.",
        path.display()
    )
}

fn unlocated(synced: bool) -> &'static str {
    if synced {
        "Copy saved. The folder location could not be verified."
    } else {
        "Copy saved, but disk sync failed and the folder location could not be verified."
    }
}

fn exit_warning(status: Status) -> Option<(&'static str, String)> {
    match status {
        Status::CleanupFailed(location) => Some((
            "Some copied footage may remain on disk.",
            cleanup_message(location),
        )),
        Status::SavedUnsynced(path) => Some(("Check the saved copy.", unsynced(&path))),
        Status::SavedUnlocated { synced } => {
            Some(("Check the saved copy.", unlocated(synced).into()))
        }
        _ => None,
    }
}

pub(super) fn warn_on_exit(status: Status) {
    if let Some((title, message)) = exit_warning(status) {
        let warning = gtk::MessageDialog::builder()
            .title("Kestrel · Save a copy")
            .message_type(gtk::MessageType::Warning)
            .buttons(gtk::ButtonsType::Close)
            .text(title)
            .secondary_text(message)
            .build();
        if let Some(close) = warning.widget_for_response(ResponseType::Close) {
            class(&close, "primary");
        }
        warning.run();
        warning.hide();
    }
}

fn frame_time(start: f64, end: f64, offset: f64) -> Option<f64> {
    // Even an exact stepped cursor can outlive a shortened catalog entry.
    // Never clamp it to a different frame.
    // Only the nearby range choices need an absolute timestamp. Keep
    // their rounded value inside the clip without changing the JPEG PTS.
    (0.0..end - start)
        .contains(&offset)
        .then(|| (start + offset).min(end.next_down()))
}

fn location_text(path: &std::path::Path) -> String {
    match path.to_str() {
        Some(text) => text.to_owned(),
        None => gtk::gio::File::for_path(path).uri().to_string(),
    }
}

// A file-manager URI is resolved again by a different process. Keep
// the checked path selectable, without opening a possible replacement.
pub(super) fn show_location(parent: &Window, path: &std::path::Path) {
    let dialog = gtk::Dialog::with_buttons(
        Some("Kestrel · Saved location"),
        Some(parent),
        gtk::DialogFlags::MODAL | gtk::DialogFlags::DESTROY_WITH_PARENT,
        &[("Close", ResponseType::Close)],
    );
    let body = dialog.content_area();
    body.set_spacing(12);
    body.set_border_width(18);
    body.add(&label(
        "Copy the path into your file manager. Check the folder before sharing.",
        "dim",
    ));
    let location = gtk::Entry::new();
    location.set_editable(false);
    location.set_width_chars(54);
    location.set_text(&location_text(path));
    if let Some(accessible) = location.accessible() {
        accessible.set_name("Saved folder path");
    }
    body.add(&location);
    dialog.set_default_response(ResponseType::Close);
    dialog.connect_response(|dialog, response| {
        if response != ResponseType::DeleteEvent {
            dialog.close();
        }
    });
    dialog.show_all();
    location.grab_focus();
    location.select_region(0, -1);
}

impl Copies {
    pub fn new(parent: &Window, config: PathBuf) -> Rc<Self> {
        let strip = row(12);
        class(&strip, "copy-strip");
        strip.add(&icon("save", 18));
        let message = label("", "footstrong");
        message.set_ellipsize(gtk::pango::EllipsizeMode::Middle);
        message.set_xalign(0.);
        strip.pack_start(&message, true, true, 0);
        let progress = ProgressBar::new();
        progress.set_width_request(170);
        strip.add(&progress);
        let open = Button::with_label("Show location");
        open.set_tooltip_text(Some("Check and copy the saved folder path"));
        class(&open, "outline");
        strip.add(&open);
        let action = Button::with_label("Cancel");
        strip.add(&action);
        strip.show_all();
        strip.hide();
        strip.set_no_show_all(true);
        let copies = Rc::new(Self {
            strip,
            message,
            progress,
            action,
            open,
            parent: parent.downgrade(),
            config,
            job: RefCell::new(None),
            saved: RefCell::new(None),
            verifying: std::cell::Cell::new(false),
        });
        let weak = Rc::downgrade(&copies);
        copies.action.connect_clicked(move |_| {
            if let Some(copies) = weak.upgrade() {
                if let Some(job) = copies.job.borrow().as_ref() {
                    job.cancel();
                    copies.action.set_sensitive(false);
                    copies.message.set_text("Cancelling copy…");
                } else {
                    copies.saved.take();
                    copies.strip.hide();
                }
            }
        });
        let weak = Rc::downgrade(&copies);
        copies.open.connect_clicked(move |_| {
            let Some(copies) = weak.upgrade() else { return };
            let Some(bundle) = copies.saved.borrow().clone() else {
                return;
            };
            if !copies.open.is_sensitive() || copies.verifying.replace(true) {
                return;
            }
            copies.open.set_sensitive(false);
            let weak = weak.clone();
            glib::MainContext::ref_thread_default().spawn_local(async move {
                let checked = bundle.verify_location(|| {
                    if let Some(copies) = weak.upgrade() {
                        if copies.saved.borrow().as_ref() == Some(&bundle) {
                            copies.message.set_text("The folder check is taking longer than expected. Check the destination.");
                        }
                    }
                }).await;
                let Some(copies) = weak.upgrade() else {
                    return;
                };
                copies.verifying.set(false);
                copies.open.set_sensitive(true);
                if copies.saved.borrow().as_ref() != Some(&bundle) {
                    return;
                }
                let Some(parent) = copies.parent.upgrade() else {
                    return;
                };
                if let Err(message) = checked {
                    copies.message.set_text(message);
                    return;
                }
                if parent.is_visible(){
                    show_location(&parent,&bundle);
                }
            });
        });
        copies
    }
    pub fn busy(&self) -> bool {
        self.job.borrow().is_some()
    }

    pub(super) fn choose(
        self: &Rc<Self>,
        cfg: Rc<Config>,
        native: bool,
        camera: usize,
        clips: Arc<Vec<Clip>>,
        point: Option<Point>,
    ) {
        if clips.is_empty() || self.busy() {
            return;
        }
        let Some(parent) = self.parent.upgrade() else {
            return;
        };
        let prompt = FileChooserDialog::with_buttons(
            Some("Choose where to save the recording"),
            Some(&parent),
            FileChooserAction::SelectFolder,
            &[
                ("Cancel", ResponseType::Cancel),
                ("Save a copy", ResponseType::Accept),
            ],
        );
        class(&prompt, "copy-dialog");
        prompt.set_local_only(true);
        prompt.set_modal(true);
        prompt.set_destroy_with_parent(true);
        prompt.set_default_response(ResponseType::Accept);
        for (response, style) in [
            (ResponseType::Cancel, "outline"),
            (ResponseType::Accept, "primary"),
        ] {
            if let Some(button) = prompt.widget_for_response(response) {
                class(&button, style);
            }
        }
        let at = point.and_then(|p| {
            let clip = clips.get(p.index)?;
            frame_time(clip.start, clip.end, p.offset)
        });
        let range = range::attach(&prompt, &cfg.camera[camera].name, &clips, at);
        let weak = Rc::downgrade(self);
        let selection = RefCell::new(Some(clips));
        prompt.connect_response(move |prompt, response| {
            // Closing may issue a second response. Consume the selection once.
            let Some(clips) = selection.take() else {
                return;
            };
            let destination = prompt.filename();
            let chosen = range.get();
            prompt.close();
            if response != ResponseType::Accept {
                return;
            }
            if let (Some(copies), Some(destination)) = (weak.upgrade(), destination) {
                copies.saved.take();
                copies.strip.show();
                copies.message.set_tooltip_text(None);
                copies.open.hide();
                copies.progress.set_fraction(0.);
                let export = if chosen.still {
                    let Some(point) = point else { return };
                    Selection {
                        clips: vec![clips[point.index].clone()],
                        frame: Some((point.offset, point.exact)),
                    }
                } else {
                    Selection {
                        clips: chosen.clips(&clips),
                        frame: None,
                    }
                };
                let job = Job::start(&cfg, &copies.config, native, camera, export, destination);
                match job {
                    Ok(job) => {
                        copies.job.replace(Some(job));
                        copies.progress.show();
                        copies.action.set_sensitive(true);
                        copies.action.set_label("Cancel");
                        copies.message.set_text(if chosen.still {
                            "Saving JPEG frame…"
                        } else {
                            "Saving original clips…"
                        });
                    }
                    Err(reason) => copies.finish(reason),
                }
            }
        });
        prompt.show();
    }

    fn finish(&self, message: &str) {
        self.job.take();
        self.message.set_text(message);
        self.message.set_tooltip_text(Some(message));
        self.progress.hide();
        self.open.set_sensitive(!self.verifying.get());
        self.open.set_visible(self.saved.borrow().is_some());
        self.action.set_sensitive(true);
        self.action.set_label("Dismiss");
    }

    pub fn tick(&self) {
        // The closing dialog obscures the status strip. Leave the result
        // for shutdown, or the next heartbeat if closing is cancelled.
        if crate::desktop_io::closing() {
            return;
        }
        let Some((status, still)) = self.job.borrow().as_ref().map(|j| (j.status(), j.still))
        else {
            return;
        };
        match status {
            Status::Copying { copied, total } => {
                if !self.action.is_sensitive() {
                    return;
                }
                if still {
                    self.progress.pulse();
                    return;
                }
                let fraction = (copied as f64 / total.max(1) as f64).clamp(0., 1.);
                self.progress.set_fraction(fraction);
                self.message
                    .set_text(&format!("Saving original clips    {:.0}%", fraction * 100.));
            }
            Status::Complete(path) => {
                let message = format!("Saved a copy in {}", path.display());
                self.saved.replace(Some(path));
                self.finish(&message);
            }
            Status::SavedUnsynced(path) => {
                let message = unsynced(&path);
                self.saved.replace(Some(path));
                self.finish(&message);
            }
            Status::SavedUnlocated { synced } => self.finish(unlocated(synced)),
            Status::CleanupFailed(path) => self.finish(&cleanup_message(path)),
            Status::Failed(reason) => self.finish(reason),
            Status::Cancelled => self.finish("Copy cancelled"),
        }
    }

    pub fn cancel(&self) {
        if let Some(job) = self.job.borrow().as_ref() {
            job.cancel();
        }
    }

    pub fn shutdown(&self) {
        let Some(job) = self.job.take() else { return };
        job.cancel();
        let status = job.status();
        if !matches!(status, Status::Copying { .. }) {
            warn_on_exit(status);
            return;
        }
        let final_status = Rc::new(job);
        let job = final_status.clone();
        Self::wait_for_cleanup(move || matches!(job.status(), Status::Copying { .. }));
        warn_on_exit(final_status.status());
    }

    pub(super) fn wait_for_cleanup(active: impl Fn() -> bool + 'static) {
        // A blocking read or sync cannot be interrupted by the cancellation
        // flag. Keep the worker alive until it has cleaned up its own stage.
        // The viewer has released its feeds and its main timer at this point.
        let cleanup = Window::new(gtk::WindowType::Toplevel);
        cleanup.set_title("Kestrel · Cancelling copy");
        cleanup.set_position(gtk::WindowPosition::Center);
        cleanup.set_resizable(false);
        let body = col(12);
        body.set_border_width(20);
        let heading = row(10);
        let spinner = gtk::Spinner::new();
        spinner.start();
        heading.add(&spinner);
        heading.add(&label("Cancelling the recording copy…", "heading"));
        body.add(&heading);
        body.add(&label("Cleanup will finish once the disk responds.", "dim"));
        let hide = Button::with_label("Minimize and finish in background");
        let weak = cleanup.downgrade();
        hide.connect_clicked(move |_| {
            if let Some(window) = weak.upgrade() {
                window.iconify();
            }
        });
        body.add(&hide);
        let exit = Button::with_label("Exit now");
        let leave = Rc::new(std::cell::Cell::new(false));
        let requested = leave.clone();
        exit.connect_clicked(move |_| requested.set(true));
        body.add(&label(
            "Exiting now may leave an incomplete copy in the destination folder.",
            "dim",
        ));
        body.add(&exit);
        cleanup.add(&body);
        cleanup.connect_delete_event(|window, _| {
            window.iconify();
            glib::Propagation::Stop
        });
        cleanup.connect_key_press_event(|window, event| {
            use gtk::gdk::{keys::constants as key, ModifierType};
            if event.keyval() == key::Escape
                || (event.state().contains(ModifierType::CONTROL_MASK)
                    && matches!(event.keyval(), key::q | key::Q))
            {
                window.iconify();
                return glib::Propagation::Stop;
            }
            glib::Propagation::Proceed
        });
        let wait = glib::MainLoop::new(None, false);
        let done = wait.clone();
        let start = std::time::Instant::now();
        let mut announced = false;
        glib::timeout_add_local(Duration::from_millis(75), move || {
            if leave.get() || !active() {
                cleanup.hide();
                done.quit();
                return glib::ControlFlow::Break;
            }
            if !announced && start.elapsed() >= Duration::from_millis(300) {
                announced = true;
                cleanup.show_all();
            }
            glib::ControlFlow::Continue
        });
        wait.run();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn copyable_location_keeps_non_utf8_bytes() {
        use std::{ffi::OsStr, os::unix::ffi::OsStrExt, path::Path};
        let path = Path::new(OsStr::from_bytes(b"/sample/bad \xff%20"));
        let text = location_text(path);
        assert!(text.starts_with("file:///"));
        assert_eq!(gtk::gio::File::for_uri(&text).path().as_deref(), Some(path));
        assert_eq!(location_text(Path::new("/a folder")), "/a folder");
    }

    #[test]
    #[ignore = "requires a private GTK display"]
    fn saved_location_is_selectable_without_launching_a_path() {
        gtk::init().unwrap();
        let window = Window::new(gtk::WindowType::Toplevel);
        window.show_all();
        let path = std::path::Path::new("/sample/saved folder");
        show_location(&window, path);
        let dialog = Window::list_toplevels()
            .into_iter()
            .filter_map(|w| w.downcast::<gtk::Dialog>().ok())
            .find(|w| w.transient_for().as_ref() == Some(&window))
            .unwrap();
        let field = dialog
            .content_area()
            .children()
            .into_iter()
            .find_map(|w| w.downcast::<gtk::Entry>().ok())
            .unwrap();
        assert_eq!(field.text().as_str(), path.to_str().unwrap());
        assert_eq!(field.selection_bounds(), Some((0, 20)));
        dialog.response(ResponseType::Close);
    }

    #[test]
    #[ignore = "requires a private GTK display"]
    fn gtk_stalled_copy_exit_does_not_wait_for_the_worker() {
        gtk::init().unwrap();
        let clicked = Rc::new(std::cell::Cell::new(false));
        let found = clicked.clone();
        let start = std::time::Instant::now();
        glib::timeout_add_local(Duration::from_millis(50), move || {
            for window in Window::list_toplevels()
                .into_iter()
                .filter(|w| w.is_visible())
            {
                let Ok(window) = window.downcast::<Window>() else {
                    continue;
                };
                if let Some(body) = window
                    .child()
                    .and_then(|child| child.downcast::<gtk::Box>().ok())
                {
                    for child in body.children() {
                        if let Ok(button) = child.downcast::<Button>() {
                            if button.label().as_deref() == Some("Exit now") {
                                found.set(true);
                                button.emit_clicked();
                                return glib::ControlFlow::Break;
                            }
                        }
                    }
                }
            }
            glib::ControlFlow::Continue
        });
        Copies::wait_for_cleanup(move || start.elapsed() < Duration::from_secs(5));
        assert!(clicked.get() && start.elapsed() < Duration::from_secs(4));
    }

    #[test]
    fn published_sync_errors_are_reported_even_during_exit() {
        let path = Bundle::fixture(PathBuf::from("/test/saved"));
        let (_, text) = exit_warning(Status::SavedUnsynced(path.clone())).unwrap();
        assert_eq!(text, unsynced(&path));
        assert!(text.contains("/test/saved") && text.contains("sync failed"));
        assert!(exit_warning(Status::Complete(path)).is_none());
    }

    #[test]
    fn a_shortened_clip_does_not_move_the_frame_cursor() {
        let epoch = 1_700_000_000.;
        assert!(frame_time(epoch, epoch + 1., 0.999_999_9).is_some());
        assert!(frame_time(epoch, epoch + 1., 1.).is_none());
        assert_eq!(frame_time(0., 2., 1.8), Some(1.8));
        for invalid in [1.8, 2., -0.1, f64::NAN] {
            assert_eq!(frame_time(0., 1.8, invalid), None);
        }
    }

    #[test]
    fn copy_summary_handles_small_and_large_selections() {
        assert_eq!(description(1, 100), "1 original clip  ·  under 1 MiB");
        assert_eq!(description(3, 6 << 20), "3 original clips  ·  6 MiB");
        assert_eq!(description(400, 3 << 30), "400 original clips  ·  3.0 GiB");
    }
}
