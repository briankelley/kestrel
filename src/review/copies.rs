//! One explicit, local copy job shared by both archive views. The progress
//! strip lives outside the video so returning to the wall never hides a job.
use super::export::{Job, Status};
use crate::{
    model::{Clip, Config},
    widgets::*,
};
use gtk::{
    prelude::*, Button, FileChooserAction, FileChooserDialog, Label, ProgressBar, ResponseType,
    Window,
};
use std::{cell::RefCell, path::PathBuf, rc::Rc, time::Duration};

pub struct Copies {
    pub strip: gtk::Box,
    message: Label,
    progress: ProgressBar,
    action: Button,
    open: Button,
    parent: glib::WeakRef<Window>,
    config: PathBuf,
    job: RefCell<Option<Job>>,
    saved: RefCell<Option<PathBuf>>,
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
        let open = Button::with_label("Open folder");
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
            let Some(parent) = copies.parent.upgrade() else {
                return;
            };
            if let Some(path) = copies.saved.borrow().as_ref() {
                let uri = gtk::gio::File::for_path(path).uri();
                if gtk::show_uri_on_window(Some(&parent), &uri, gtk::current_event_time()).is_err()
                {
                    copies
                        .message
                        .set_text(&format!("Open this folder manually   {}", path.display()));
                }
            };
        });
        copies
    }
    pub fn busy(&self) -> bool {
        self.job.borrow().is_some()
    }

    pub fn choose(self: &Rc<Self>, cfg: Rc<Config>, native: bool, camera: usize, clips: Vec<Clip>) {
        if clips.is_empty() || self.busy() {
            return;
        }
        let Some(parent) = self.parent.upgrade() else {
            return;
        };
        let bytes = clips
            .iter()
            .fold(0_u64, |sum, c| sum.saturating_add(c.metadata().len()));
        let prompt = FileChooserDialog::with_buttons(
            Some("Choose where to save the recording"),
            Some(&parent),
            FileChooserAction::SelectFolder,
            &[
                ("Cancel", ResponseType::Cancel),
                ("Save a copy", ResponseType::Accept),
            ],
        );
        prompt.set_local_only(true);
        prompt.set_modal(true);
        prompt.set_destroy_with_parent(true);
        prompt.set_default_response(ResponseType::Accept);
        let summary = label(&format!("{}    /    {}\nKestrel will create a new folder here with the full frames and a clip index.",
            cfg.camera[camera].name,description(clips.len(),bytes)), "copy-info");
        summary.set_ellipsize(gtk::pango::EllipsizeMode::End);
        summary.set_xalign(0.);
        prompt.set_extra_widget(&summary);
        summary.show();
        let weak = Rc::downgrade(self);
        let selection = RefCell::new(Some(clips));
        prompt.connect_response(move |prompt, response| {
            let destination = prompt.filename();
            let selected = selection.take();
            // Closing may issue a second response. Consume the selection once.
            if selected.is_none() {
                return;
            }
            prompt.close();
            if response != ResponseType::Accept {
                return;
            }
            if let (Some(copies), Some(clips), Some(destination)) =
                (weak.upgrade(), selected, destination)
            {
                copies.saved.take();
                copies.strip.show();
                copies.message.set_tooltip_text(None);
                copies.open.hide();
                copies.progress.set_fraction(0.);
                let job = Job::start(&cfg, &copies.config, native, camera, clips, destination);
                match job {
                    Ok(job) => {
                        copies.job.replace(Some(job));
                        copies.progress.show();
                        copies.action.set_sensitive(true);
                        copies.action.set_label("Cancel");
                        copies.message.set_text("Saving original clips…");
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
        self.open.set_visible(self.saved.borrow().is_some());
        self.action.set_sensitive(true);
        self.action.set_label("Dismiss");
    }

    pub fn tick(&self) {
        let Some(status) = self.job.borrow().as_ref().map(Job::status) else {
            return;
        };
        match status {
            Status::Copying { copied, total } => {
                if !self.action.is_sensitive() {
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
                let message = format!(
                    "Saved in {}, but disk sync failed. Check this copy.",
                    path.display()
                );
                self.saved.replace(Some(path));
                self.finish(&message);
            }
            Status::Failed(reason) => self.finish(reason),
            Status::Cancelled => self.finish("Copy cancelled"),
        }
    }

    pub fn shutdown(&self) {
        let Some(job) = self.job.take() else { return };
        job.cancel();
        // The window and its video feeds have closed. Give normal cancellation
        // a chance to remove the private staging directory, even on a large copy.
        for _ in 0..75 {
            if !matches!(job.status(), Status::Copying { .. }) {
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn copy_summary_handles_small_and_large_selections() {
        assert_eq!(description(1, 100), "1 original clip  ·  under 1 MiB");
        assert_eq!(description(3, 6 << 20), "3 original clips  ·  6 MiB");
        assert_eq!(description(400, 3 << 30), "400 original clips  ·  3.0 GiB");
    }
}
