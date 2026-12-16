//! Select a local time range and cameras before handing an immutable
//! snapshot to the incident worker. All archive and media work stays there.
use super::{
    copies,
    export::Bundle,
    incident::{Job, Source, Status},
};
use crate::widgets::{class, col, label, row, spacer};
use glib::{DateTime, TimeType, TimeZone};
use gtk::{
    gdk, prelude::*, Button, CheckButton, ComboBoxText, Entry, FileChooserAction,
    FileChooserDialog, Label, ProgressBar, ResponseType, Window,
};
use kestrel_wall::model::Config;
use std::{
    cell::{Cell, RefCell},
    ops::Range,
    path::PathBuf,
    rc::Rc,
    sync::Arc,
    time::Duration,
};

const FORMAT: &str = "%Y-%m-%d %H:%M:%S";
const INVALID: &str = "Use local dates and times in YYYY-MM-DD HH:MM:SS format.";

fn local(at: f64, zone: &TimeZone) -> String {
    if !at.is_finite() {
        return String::new();
    }
    let mut text = super::in_zone(at.floor() as i64, FORMAT, zone);
    let micros = ((at - at.floor()) * 1e6).round().min(999999.) as u32;
    if micros > 0 && !text.is_empty() {
        text.push_str(format!(".{micros:06}").trim_end_matches('0'));
    }
    text
}

// Like the archive time search, check actual UTC intervals on either side
// of the local coordinate. Here each end may also contain a clip fraction.
fn candidates(text: &str, zone: &TimeZone) -> Result<Vec<f64>, &'static str> {
    let (stamp, fraction) = match text.trim().split_once('.') {
        Some((stamp, digits))
            if !digits.is_empty()
                && digits.len() <= 6
                && digits.bytes().all(|b| b.is_ascii_digit()) =>
        {
            (
                stamp,
                format!("0.{digits}").parse::<f64>().map_err(|_| INVALID)?,
            )
        }
        Some(_) => return Err(INVALID),
        None => (text.trim(), 0.),
    };
    if stamp.len() != 19 || !stamp.is_ascii() {
        return Err(INVALID);
    }
    let wall = DateTime::from_iso8601(&format!("{}Z", stamp.replace(' ', "T")), None)
        .map_err(|_| INVALID)?;
    if wall.format(FORMAT).map_err(|_| INVALID)?.as_str() != stamp {
        return Err(INVALID);
    }
    let wall = wall.to_unix();
    let interval = |t| zone.find_interval(TimeType::Universal, t);
    let mut times = Vec::new();
    for i in interval(wall - 86_400)..=interval(wall + 86_400) {
        let at = wall - i64::from(zone.offset(i));
        if interval(at) == i {
            times.push(at as f64 + fraction);
        }
    }
    if times.is_empty() {
        return Err("This time was skipped by a clock change. Choose another time.");
    }
    Ok(times)
}

fn same_endpoint(selected: f64, exact: f64, zone: &TimeZone) -> bool {
    // The displayed fraction may round the recording's actual boundary.
    // Compare instants after parsing, keeping the chosen UTC occurrence.
    selected.floor() == exact.floor()
        && candidates(&local(exact, zone), zone).is_ok_and(|times| times.contains(&selected))
}

struct Endpoint {
    entry: Entry,
    occurrence: ComboBoxText,
    zone: TimeZone,
    exact: Cell<f64>,
    options: RefCell<Vec<f64>>,
}

impl Endpoint {
    fn new(zone: &TimeZone, title: &str, parent: &gtk::Box) -> Self {
        let stack = col(5);
        stack.add(&text(title, "footstrong"));
        let entry = Entry::new();
        entry.set_width_chars(24);
        entry.set_hexpand(true);
        entry.set_tooltip_text(Some(
            "Local YYYY-MM-DD HH:MM:SS with optional fractional seconds",
        ));
        entry.set_placeholder_text(Some("YYYY-MM-DD HH:MM:SS"));
        if let Some(a) = entry.accessible() {
            a.set_name(title);
        }
        stack.add(&entry);
        let occurrence = ComboBoxText::new();
        if let Some(a) = occurrence.accessible() {
            a.set_name(&format!("{title} clock occurrence"));
        }
        occurrence.set_no_show_all(true);
        stack.add(&occurrence);
        parent.pack_start(&stack, true, true, 0);
        Self {
            entry,
            occurrence,
            zone: zone.clone(),
            exact: Cell::new(f64::NAN),
            options: RefCell::default(),
        }
    }

    fn set(&self, at: f64) {
        self.options.borrow_mut().clear();
        self.exact.set(at);
        self.entry.set_text(&local(at, &self.zone));
        self.update_occurrences();
    }

    fn update_occurrences(&self) {
        let input = self.entry.text();
        let options = candidates(&input, &self.zone).unwrap_or_default();
        // Whitespace and equivalent fractions leave the same instants.
        // Rebuilding the combo would silently revert an explicit selection.
        if !options.is_empty() && *self.options.borrow() == options {
            return;
        }
        self.options.replace(options.clone());
        self.occurrence.remove_all();
        self.occurrence.set_visible(options.len() > 1);
        if options.len() > 1 {
            self.occurrence.append_text("Choose which occurrence");
            let mut selected = 0;
            let exact = self.exact.get();
            for (i, at) in options.iter().enumerate() {
                let offset = super::in_zone(at.floor() as i64, "%:z", &self.zone);
                let number = if i == 0 { "First" } else { "Second" };
                self.occurrence
                    .append_text(&format!("{number} · UTC{offset}"));
                if same_endpoint(*at, exact, &self.zone) {
                    selected = i as u32 + 1;
                }
            }
            self.occurrence.set_active(Some(selected));
        }
    }

    fn read(&self) -> Result<f64, &'static str> {
        let input = self.entry.text();
        let times = candidates(&input, &self.zone)?;
        let at = if times.len() == 1 {
            times[0]
        } else {
            let Some(i) = self.occurrence.active().and_then(|i| i.checked_sub(1)) else {
                return Err("The clock repeated this time. Choose the first or second occurrence.");
            };
            *times
                .get(i as usize)
                .ok_or("Choose the clock occurrence.")?
        };
        // Preserve sub-microsecond endpoints supplied by the recording.
        // Rounding one outward could pull in an adjacent full clip.
        let exact = self.exact.get();
        Ok(if same_endpoint(at, exact, &self.zone) {
            exact
        } else {
            at
        })
    }
}

fn window(start: f64, end: f64) -> Result<Range<f64>, &'static str> {
    if !start.is_finite() || !end.is_finite() || start >= end {
        Err("The end must be later than the start.")
    } else if end - start > 86_400. {
        Err("Choose a range of up to 24 hours.")
    } else {
        Ok(start..end)
    }
}

fn elapsed(seconds: f64) -> String {
    let millis = (seconds * 1000.).round() as u64;
    let clock = super::stamp(millis as f64 / 1000.);
    match millis % 1000 {
        _ if millis == 0 => "Under 1 ms".to_owned(),
        0 => clock,
        fraction => format!("{clock}.{fraction:03}")
            .trim_end_matches('0')
            .to_owned(),
    }
}

fn text(value: &str, style: &str) -> Label {
    let l = label(value, style);
    l.set_xalign(0.);
    l.set_max_width_chars(68);
    l.set_line_wrap(true);
    l.set_line_wrap_mode(gtk::pango::WrapMode::WordChar);
    l
}

fn button(name: &str, style: &str) -> Button {
    let b = Button::with_label(name);
    class(&b, style);
    b
}

// The archive and bookmark windows may close while the disk is stalled.
// Only one incident worker can hold the shared copy permit at a time.
thread_local! {
    static ACTIVE: RefCell<Option<Rc<Dialog>>> = const { RefCell::new(None) };
}

pub(crate) fn shutdown() {
    let Some(ui) = ACTIVE.take() else { return };
    let Some(job) = ui.job.take() else { return };
    if let Some(dialog) = ui.window.upgrade() {
        dialog.hide();
    }
    job.cancel();
    let job = Rc::new(job);
    if job.running() {
        let pending = job.clone();
        super::Copies::wait_for_cleanup(move || pending.running());
    }
    use super::export::Status as Copy;
    super::copies::warn_on_exit(match job.status() {
        Status::CleanupFailed(path) => Copy::CleanupFailed(path),
        Status::SavedUnsynced(path) => Copy::SavedUnsynced(path),
        Status::SavedUnlocated { synced } => Copy::SavedUnlocated { synced },
        _ => return,
    });
}

pub(crate) struct Dialog {
    window: glib::WeakRef<Window>,
    config: Arc<Config>,
    path: PathBuf,
    source: Source,
    form: gtk::Box,
    start: Endpoint,
    end: Endpoint,
    cameras: Vec<CheckButton>,
    count: Label,
    status: Label,
    location_error: Label,
    progress: ProgressBar,
    choose: Button,
    close: Button,
    hide: Button,
    open: Button,
    job: RefCell<Option<Job>>,
    cancelling: Cell<bool>,
    saved: RefCell<Option<Bundle>>,
}

pub(crate) fn show(
    parent: &Window,
    cfg: Arc<Config>,
    config_path: PathBuf,
    source: Source,
    camera: Option<usize>,
    start: f64,
    end: f64,
) -> Rc<Dialog> {
    if let Some(ui) = ACTIVE.with_borrow(Clone::clone) {
        if let Some(dialog) = ui.window.upgrade() {
            dialog.set_transient_for(Some(parent));
            dialog.set_modal(true);
            dialog.present();
        }
        return ui;
    }
    let dialog = Window::new(gtk::WindowType::Toplevel);
    dialog.set_title("Kestrel · Export incident");
    dialog.set_transient_for(Some(parent));
    dialog.set_modal(true);
    dialog.set_destroy_with_parent(true);
    dialog.set_position(gtk::WindowPosition::CenterOnParent);
    let rows = cfg.camera.len().div_ceil(2).clamp(2, 6);
    dialog.set_default_size(620, 410 + 28 * rows as i32);
    class(&dialog, "sharing");
    let body = col(12);
    body.set_border_width(20);
    dialog.add(&body);
    body.add(&text("Export incident", "heading"));
    body.add(&text(
        "Save original clips and an offline index. When supported, Kestrel also creates a labeled MP4 in chronological order.",
        "zone-copy",
    ));
    let form = col(10);
    body.pack_start(&form, true, true, 0);
    let zone = TimeZone::local();
    let times = row(12);
    times.set_homogeneous(true);
    let from = Endpoint::new(&zone, "Start · local time", &times);
    let to = Endpoint::new(&zone, "End · local time", &times);
    from.set(start);
    to.set(end);
    form.add(&times);
    let limits = row(8);
    let extend = button("+30 s each side", "outline");
    let reset = button("Reset range", "outline");
    limits.add(&extend);
    limits.add(&reset);
    spacer(&limits);
    limits.add(&label("Up to 24 hours", "dim"));
    form.add(&limits);
    form.add(&text(
        "Original clips can include footage before and after the selected range.",
        "zone-warning",
    ));
    let header = row(8);
    let count = label("", "evtitle");
    header.add(&count);
    spacer(&header);
    let all = button("All", "outline");
    let current = button("Current only", "outline");
    let none = button("None", "outline");
    current.set_sensitive(camera.is_some());
    for b in [&all, &current, &none] {
        header.add(b);
    }
    form.add(&header);
    let list = gtk::Grid::new();
    list.set_column_homogeneous(true);
    list.set_column_spacing(12);
    list.set_row_spacing(4);
    list.set_margin_end(12);
    let cameras = cfg
        .camera
        .iter()
        .enumerate()
        .map(|(i, c)| {
            let name = crate::widgets::camera_title(&cfg, c);
            let check = CheckButton::with_label(&name);
            check.set_tooltip_text(Some(&name));
            check.set_active(camera == Some(i));
            check.set_hexpand(true);
            if let Some(caption) = check.child().and_then(|w| w.downcast::<Label>().ok()) {
                caption.set_single_line_mode(true);
                caption.set_ellipsize(gtk::pango::EllipsizeMode::End);
                caption.set_max_width_chars(25);
            }
            // Keep the current camera visible even for a long list. The
            // selection itself always uses the original profile indices.
            let position = match camera {
                Some(c) if i < c && c < cfg.camera.len() => i + 1,
                Some(c) if i == c => 0,
                _ => i,
            };
            list.attach(&check, (position % 2) as i32, (position / 2) as i32, 1, 1);
            check
        })
        .collect();
    let scroller = gtk::ScrolledWindow::new(None::<&gtk::Adjustment>, None::<&gtk::Adjustment>);
    scroller.set_policy(gtk::PolicyType::Never, gtk::PolicyType::Automatic);
    scroller.set_min_content_height(70);
    scroller.add(&list);
    form.pack_start(&scroller, true, true, 0);
    let progress = ProgressBar::new();
    body.add(&progress);
    let status = text("", "zone-copy");
    status.set_lines(3);
    status.set_ellipsize(gtk::pango::EllipsizeMode::End);
    status.set_selectable(true);
    body.add(&status);
    let location_error = text("", "zone-warning");
    location_error.set_no_show_all(true);
    body.add(&location_error);
    let actions = row(8);
    let close = button("Close", "outline");
    let hide = button("Hide and finish in background", "outline");
    let open = button("Show location", "primary");
    let choose = button("Choose folder…", "primary");
    actions.add(&close);
    actions.add(&hide);
    spacer(&actions);
    actions.add(&open);
    actions.add(&choose);
    body.add(&actions);
    let ui = Rc::new(Dialog {
        window: dialog.downgrade(),
        config: cfg,
        path: config_path,
        source,
        form,
        start: from,
        end: to,
        cameras,
        count,
        status,
        location_error,
        progress,
        choose,
        close,
        hide,
        open,
        job: RefCell::new(None),
        cancelling: Cell::new(false),
        saved: RefCell::new(None),
    });
    for (b, select, only_current) in [
        (all, true, false),
        (current, true, true),
        (none, false, false),
    ] {
        b.connect_clicked(glib::clone!(
            #[weak]
            ui,
            move |_| {
                for (i, c) in ui.cameras.iter().enumerate() {
                    c.set_active(select && (!only_current || Some(i) == camera));
                }
            }
        ));
    }
    reset.connect_clicked(glib::clone!(
        #[weak]
        ui,
        move |_| {
            ui.start.set(start);
            ui.end.set(end);
            ui.refresh();
        }
    ));
    extend.connect_clicked(glib::clone!(
        #[weak]
        ui,
        move |_| {
            if let Ok(span) = ui.range() {
                match window(span.start - 30., span.end + 30.) {
                    Ok(expanded) => {
                        ui.start.set(expanded.start);
                        ui.end.set(expanded.end);
                        ui.refresh();
                    }
                    Err(problem) => ui.message(problem, true),
                }
            }
        }
    ));
    ui.connect(&dialog);
    body.show_all();
    ui.progress.hide();
    ui.open.hide();
    ui.hide.hide();
    ui.refresh();
    let owner = ui.clone();
    dialog.connect_destroy(move |_| {
        if let Some(job) = owner.job.borrow().as_ref() {
            job.cancel();
        }
    });
    dialog.present();
    ui
}

impl Dialog {
    fn connect(self: &Rc<Self>, dialog: &Window) {
        for (start, endpoint) in [(true, &self.start), (false, &self.end)] {
            endpoint.entry.connect_changed(glib::clone!(
                #[weak(rename_to = ui)]
                self,
                move |_| {
                    let endpoint = if start { &ui.start } else { &ui.end };
                    endpoint.update_occurrences();
                    ui.refresh();
                }
            ));
            endpoint.occurrence.connect_changed(glib::clone!(
                #[weak(rename_to = ui)]
                self,
                move |_| ui.refresh()
            ));
        }
        for camera in &self.cameras {
            camera.connect_toggled(glib::clone!(
                #[weak(rename_to = ui)]
                self,
                move |_| ui.refresh()
            ));
        }
        self.choose.connect_clicked(glib::clone!(
            #[weak(rename_to = ui)]
            self,
            move |_| ui.destination()
        ));
        self.close.connect_clicked(glib::clone!(
            #[weak(rename_to = ui)]
            self,
            #[weak]
            dialog,
            move |_| {
                if !ui.cancel() {
                    dialog.close();
                }
            }
        ));
        self.hide.connect_clicked(glib::clone!(
            #[weak(rename_to = ui)]
            self,
            move |_| ui.background()
        ));
        self.open.connect_clicked(glib::clone!(
            #[weak(rename_to = ui)]
            self,
            move |_| ui.reveal()
        ));
        dialog.connect_key_press_event(|dialog, event| {
            if event.keyval() == gdk::keys::constants::Escape {
                dialog.close();
                glib::Propagation::Stop
            } else {
                glib::Propagation::Proceed
            }
        });
        dialog.connect_delete_event(glib::clone!(
            #[weak(rename_to = ui)]
            self,
            #[upgrade_or]
            glib::Propagation::Proceed,
            move |_, _| {
                if ui.job.borrow().is_some() {
                    ui.background();
                    glib::Propagation::Stop
                } else {
                    glib::Propagation::Proceed
                }
            }
        ));
    }

    fn background(&self) {
        if let Some(dialog) = self.window.upgrade() {
            dialog.set_modal(false);
            dialog.hide();
        }
    }

    fn cancel(&self) -> bool {
        let job = self.job.borrow();
        let Some(job) = job.as_ref() else {
            return false;
        };
        job.cancel();
        self.cancelling.set(true);
        self.close.set_sensitive(false);
        self.message("Cancelling export…", false);
        true
    }

    fn range(&self) -> Result<Range<f64>, &'static str> {
        window(self.start.read()?, self.end.read()?)
    }

    fn selected(&self) -> Vec<usize> {
        self.cameras
            .iter()
            .enumerate()
            .filter_map(|(i, b)| b.is_active().then_some(i))
            .collect()
    }

    fn message(&self, value: &str, warning: bool) {
        self.status.set_text(value);
        self.status
            .set_tooltip_text((value.len() > 150).then_some(value));
        if warning {
            class(&self.status, "zone-warning");
        } else {
            self.status.style_context().remove_class("zone-warning");
        }
    }

    fn refresh(&self) {
        if !self.form.is_sensitive() {
            return;
        }
        let n = self.selected().len();
        self.count
            .set_text(&format!("Cameras   {n} of {}", self.cameras.len()));
        let range = self.range();
        self.choose.set_sensitive(n > 0 && range.is_ok());
        match range {
            Err(problem) => self.message(problem, true),
            Ok(_) if n == 0 => self.message("Choose at least one camera.", true),
            Ok(span) => {
                let duration = elapsed(span.end - span.start);
                self.message(
                    &format!("{duration}  ·  Only available recordings will be included."),
                    false,
                );
            }
        }
    }

    fn destination(self: &Rc<Self>) {
        let (Some(parent), Ok(span)) = (self.window.upgrade(), self.range()) else {
            return;
        };
        let selected = self.selected();
        if selected.is_empty() || !self.form.is_sensitive() {
            return;
        }
        let prompt = FileChooserDialog::with_buttons(
            Some("Choose where to save the incident"),
            Some(&parent),
            FileChooserAction::SelectFolder,
            &[
                ("Cancel", ResponseType::Cancel),
                ("Export incident", ResponseType::Accept),
            ],
        );
        class(&prompt, "copy-dialog");
        prompt.set_modal(true);
        prompt.set_destroy_with_parent(true);
        prompt.set_local_only(true);
        prompt.set_default_response(ResponseType::Accept);
        if let Some(save) = prompt.widget_for_response(ResponseType::Accept) {
            class(&save, "primary");
        }
        let selection = RefCell::new(Some((selected, span)));
        let weak = Rc::downgrade(self);
        prompt.connect_response(move |prompt, response| {
            let Some((selected, span)) = selection.take() else {
                return;
            };
            let destination = prompt.filename();
            prompt.close();
            if response == ResponseType::Accept {
                if let (Some(ui), Some(path)) = (weak.upgrade(), destination) {
                    ui.begin(selected, span, path);
                }
            }
        });
        prompt.show();
    }

    fn begin(self: &Rc<Self>, selected: Vec<usize>, span: Range<f64>, path: PathBuf) {
        match Job::start(&self.config, &self.path, self.source, selected, span, path) {
            Err(reason) => self.message(reason, true),
            Ok(job) => self.track(job),
        }
    }

    fn track(self: &Rc<Self>, job: Job) {
        // Bookmarks can close before the export finishes, even while the
        // modal progress window is visible. Keep the window and its final
        // result alive independently from the moment the job starts.
        if let Some(dialog) = self.window.upgrade() {
            dialog.set_destroy_with_parent(false);
        }
        self.job.replace(Some(job));
        ACTIVE.set(Some(self.clone()));
        self.cancelling.set(false);
        self.form.set_sensitive(false);
        self.choose.hide();
        self.hide.show();
        self.progress.set_fraction(0.);
        self.progress.show();
        self.close.set_label("Cancel export");
        self.message("Finding recordings…", false);
        let weak = Rc::downgrade(self);
        glib::timeout_add_local(Duration::from_millis(120), move || {
            let Some(ui) = weak.upgrade() else {
                return glib::ControlFlow::Break;
            };
            let status = ui.job.borrow().as_ref().map(Job::status);
            if status.is_some_and(|status| ui.poll(status)) {
                glib::ControlFlow::Continue
            } else {
                glib::ControlFlow::Break
            }
        });
    }

    fn poll(self: &Rc<Self>, status: Status) -> bool {
        match status {
            Status::Scanning => self.progress.pulse(),
            Status::Copying { copied, total } => {
                self.progress.set_fraction(fraction(copied, total));
                if !self.cancelling.get() {
                    let copied = glib::format_size(copied);
                    let total = glib::format_size(total);
                    self.message(
                        &format!("Copying original clips  ·  {copied} of {total}"),
                        false,
                    );
                }
            }
            Status::Compiling { done, total } => {
                self.progress
                    .set_fraction(fraction(done as u64, total as u64));
                if !self.cancelling.get() {
                    self.message(
                        &format!("Building chronological MP4  ·  {done} of {total} clips"),
                        false,
                    );
                }
            }
            finished => {
                let Some(result) = outcome(finished) else {
                    return true;
                };
                self.job.take();
                // The worker releases its permit before this poll runs.
                // Another dialog may already own the shutdown slot.
                ACTIVE.with_borrow_mut(|slot| {
                    slot.take_if(|active| Rc::ptr_eq(active, self));
                });
                self.progress.hide();
                self.hide.hide();
                self.close.set_sensitive(true);
                self.close.set_label("Close");
                self.message(&result.message, result.warning);
                self.form.set_sensitive(result.retry);
                self.choose.set_visible(result.retry);
                self.open.set_visible(result.folder.is_some());
                self.saved.replace(result.folder);
                // Restore a hidden result without making it modal again.
                // In particular a late publication warning must be visible.
                if let Some(dialog) = self.window.upgrade() {
                    if !dialog.is_visible() {
                        dialog.set_urgency_hint(result.warning);
                        dialog.show();
                    }
                }
                return false;
            }
        }
        true
    }

    fn location_problem(&self, message: &str) {
        self.location_error.set_text(message);
        self.location_error.set_visible(!message.is_empty());
    }

    fn reveal(self: &Rc<Self>) {
        let Some(bundle) = self.saved.borrow().clone() else {
            return;
        };
        if !self.open.is_sensitive() {
            return;
        }
        self.open.set_sensitive(false);
        let weak = Rc::downgrade(self);
        glib::MainContext::ref_thread_default().spawn_local(async move {
            let checked = bundle.verify_location(|| {
                if let Some(ui) = weak.upgrade() {
                    if ui.saved.borrow().as_ref() == Some(&bundle) {
                        ui.location_problem("The folder check is taking longer than expected. Check the destination.");
                    }
                }
            }).await;
            let Some(dialog) = weak.upgrade() else { return };
            if dialog.saved.borrow().as_ref() != Some(&bundle) {
                return;
            }
            dialog.open.set_sensitive(true);
            dialog.location_problem(checked.err().unwrap_or_default());
            if checked.is_err() {
                return;
            }
            if let Some(parent) = dialog.window.upgrade().filter(|window| window.is_visible()) {
                copies::show_location(&parent, &bundle);
            }
        });
    }
}

fn fraction(done: u64, total: u64) -> f64 {
    done.min(total) as f64 / total.max(1) as f64
}

struct Outcome {
    message: String,
    warning: bool,
    retry: bool,
    folder: Option<Bundle>,
}

fn outcome(status: Status) -> Option<Outcome> {
    let retry = matches!(status, Status::Cancelled | Status::Failed(_));
    let warning = !matches!(status, Status::Complete(_) | Status::Cancelled);
    let mut folder = None;
    let message = match status {
        Status::Complete(path) | Status::SavedUnsynced(path) => {
            let note = if warning {
                "Saved, but disk sync failed. Check the files in"
            } else {
                "Incident saved in"
            };
            let message = format!("{note} {}", path.display());
            folder = Some(path);
            message
        }
        Status::SavedUnlocated { synced: true } => {
            "Saved, but the folder location could not be verified. Check the destination.".into()
        }
        Status::SavedUnlocated { synced: false } => {
            "Saved, but disk sync failed and the folder location could not be verified. Check the destination.".into()
        }
        Status::CleanupFailed(Some(path)) => {
            format!("Some footage may remain in the hidden folder at {}", path.display())
        }
        Status::CleanupFailed(None) => {
            "Some footage may remain in a hidden partial folder at the destination.".into()
        }
        Status::Cancelled => "Export cancelled.".into(),
        Status::Failed(reason) => reason.into(),
        Status::Scanning | Status::Copying { .. } | Status::Compiling { .. } => return None,
    };
    Some(Outcome {
        message,
        warning,
        retry,
        folder,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validate_dates_fractional_ranges_and_half_open_bounds() {
        let zone = TimeZone::utc();
        for invalid in [
            "",
            "2026-02-29 10:30:15",
            "2026-01-01 10:30:60",
            "2026-01-01 10:30:15.1234567",
            "2026-01-01 10:30:15.",
            "2026-01-01 10:30:15Z",
        ] {
            assert!(candidates(invalid, &zone).is_err());
        }
        for at in [0., 1_800_000_000.125, 1_800_000_007.625] {
            assert_eq!(candidates(&local(at, &zone), &zone).unwrap(), [at]);
        }
        assert_eq!(elapsed(7.5), "00:07.5");
        assert_eq!(elapsed(3600.001), "1:00:00.001");
        assert_eq!(elapsed(0.0001), "Under 1 ms");
        assert!(window(0., 86_400.).is_ok());
        assert!(window(0., 86_400.001).is_err());
        assert!(window(1., 1.).is_err());
        assert!(window(1., 0.).is_err());
        assert!(window(f64::NAN, 1.).is_err());
    }

    #[test]
    fn equivalent_fractions_preserve_exact_endpoints_but_clock_changes_do_not() {
        let zone = TimeZone::new(Some("America/New_York"));
        let input = " 2025-11-02 01:30:00.125  ";
        let options = candidates(input, &zone).unwrap();
        let exact = options[0] + 0.000_000_24;
        assert_ne!(options[0], exact);
        assert!(same_endpoint(options[0], exact, &zone));
        for suffix in ["0", "00", "000"] {
            let equivalent = format!("{}{suffix}", input.trim());
            let times = candidates(&equivalent, &zone).unwrap();
            assert!(same_endpoint(times[0], exact, &zone));
            assert!(!same_endpoint(times[1], exact, &zone));
        }
        assert!(!same_endpoint(options[1], exact, &zone));
        let changed = candidates("2025-11-02 01:30:00.126", &zone).unwrap();
        assert!(!same_endpoint(changed[0], exact, &zone));
    }

    #[test]
    fn clock_changes_never_silently_select_a_different_hour() {
        let zone = TimeZone::new(Some("America/New_York"));
        assert!(candidates("2025-03-09 02:30:00", &zone).is_err());
        let stamp = "2025-11-02 01:30:00.125";
        let options = candidates(stamp, &zone).unwrap();
        assert_eq!(options.len(), 2);
        assert_eq!(options[1] - options[0], 3600.);
        for at in options {
            assert_eq!(local(at, &zone), stamp);
        }
        let zone = TimeZone::new(Some("Australia/Lord_Howe"));
        let options = candidates("2025-04-06 01:45:00", &zone).unwrap();
        assert_eq!(options[1] - options[0], 1800.);
    }

    #[test]
    fn reveal_only_verified_folders_and_do_not_retry_uncertain_publications() {
        let path = Bundle::fixture(PathBuf::from("/sample/incident"));
        let complete = outcome(Status::Complete(path.clone())).unwrap();
        assert!(!complete.warning && !complete.retry);
        assert_eq!(complete.folder, Some(path.clone()));
        let warning = outcome(Status::SavedUnsynced(path.clone())).unwrap();
        assert!(warning.warning && !warning.retry && warning.folder.is_some());
        for status in [
            Status::SavedUnlocated { synced: true },
            Status::SavedUnlocated { synced: false },
            Status::CleanupFailed(None),
            Status::CleanupFailed(Some(path.to_path_buf())),
        ] {
            let warning = outcome(status).unwrap();
            assert!(warning.warning && !warning.retry && warning.folder.is_none());
        }
        assert!(outcome(Status::Cancelled).unwrap().retry);
        assert!(outcome(Status::Failed("failed")).unwrap().retry);
        assert!(outcome(Status::Scanning).is_none());
        assert_eq!(fraction(5, 10), 0.5);
        assert_eq!(fraction(10, 0), 0.);
        assert_eq!(fraction(20, 10), 1.);
    }

    fn fixture() -> (tempfile::TempDir, Arc<Config>, Source) {
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = Config::parse(include_str!("../../cameras.example.toml")).unwrap();
        cfg.store = Some(dir.path().to_owned());
        rusqlite::Connection::open(dir.path().join("index.db")).unwrap();
        let db = crate::model::Archive::motion_reader(&cfg).unwrap();
        (dir, Arc::new(cfg), Source::Current(db.identity()))
    }

    #[test]
    #[ignore = "requires a disposable GTK display"]
    fn gtk_location_retry_preserves_the_disk_sync_warning() {
        gtk::init().unwrap();
        let (dir, cfg, source) = fixture();
        let parent = Window::new(gtk::WindowType::Toplevel);
        parent.show();
        let ui = show(&parent, cfg, PathBuf::new(), source, Some(0), 100., 120.);
        let path = dir.path().join("saved");
        let moved = dir.path().join("moved");
        std::fs::create_dir(&path).unwrap();
        let bundle = Bundle::pinned_fixture(path.clone());
        assert!(!ui.poll(Status::SavedUnsynced(bundle)));
        let warning = ui.status.text();
        assert!(warning.contains("disk sync failed"));
        let check = || {
            ui.open.emit_clicked();
            let deadline = std::time::Instant::now() + Duration::from_secs(3);
            while !ui.open.is_sensitive() {
                assert!(std::time::Instant::now() < deadline);
                glib::MainContext::default().iteration(false);
                std::thread::sleep(Duration::from_millis(5));
            }
            assert_eq!(ui.status.text(), warning);
            assert!(ui.status.style_context().has_class("zone-warning"));
        };
        std::fs::rename(&path, &moved).unwrap();
        check();
        assert!(ui.location_error.is_visible());
        assert!(ui.location_error.text().contains("Could not verify"));
        std::fs::rename(&moved, &path).unwrap();
        check();
        assert!(!ui.location_error.is_visible());
        assert!(ui.location_error.text().is_empty());
        let dialog = ui.window.upgrade().unwrap();
        assert!(Window::list_toplevels()
            .into_iter()
            .filter_map(|w| w.downcast::<gtk::Dialog>().ok())
            .any(|w| w.is_visible() && w.transient_for().as_ref() == Some(&dialog)));
        dialog.close();
        parent.close();
    }

    #[test]
    #[ignore = "requires a disposable GTK display"]
    fn gtk_retired_bookmark_opens_with_no_camera_selected() {
        gtk::init().unwrap();
        let (_dir, cfg, _) = fixture();
        let parent = Window::new(gtk::WindowType::Toplevel);
        let db = crate::model::Archive::motion_reader(&cfg).unwrap();
        let source = Source::Bookmark(db.bookmark_source().unwrap());
        let ui = show(&parent, cfg, PathBuf::new(), source, None, 100.25, 120.5);
        assert_eq!(ui.range().unwrap(), 100.25..120.5);
        assert!(ui.selected().is_empty() && !ui.choose.is_sensitive());
        ui.cameras[1].set_active(true);
        assert_eq!(ui.selected(), vec![1]);
        assert!(ui.choose.is_sensitive());
        ui.window.upgrade().unwrap().close();
    }

    #[test]
    #[ignore = "requires a disposable GTK display"]
    fn gtk_visible_incident_survives_bookmarks_close_and_delivers_cleanup_warning() {
        gtk::init().unwrap();
        let (_dir, cfg, source) = fixture();
        let wall = Window::new(gtk::WindowType::Toplevel);
        wall.show();
        let parent = Window::new(gtk::WindowType::Toplevel);
        parent.set_transient_for(Some(&wall));
        parent.set_modal(true);
        parent.show();
        let ui = show(
            &parent,
            cfg.clone(),
            PathBuf::new(),
            source,
            Some(0),
            100.,
            120.,
        );
        let (job, release) = Job::delayed(Status::CleanupFailed(None)).unwrap();
        ui.track(job);
        let destroyed = Rc::new(Cell::new(false));
        let flag = destroyed.clone();
        parent.connect_destroy(move |_| flag.set(true));
        // Deliver the parent's close request even on a display that
        // normally blocks it while a transient window has the input grab.
        ui.window.upgrade().unwrap().grab_remove();
        parent.close();
        let end = std::time::Instant::now() + Duration::from_secs(3);
        while !destroyed.get() {
            assert!(std::time::Instant::now() < end);
            glib::MainContext::default().iteration(false);
            std::thread::sleep(Duration::from_millis(5));
        }
        let dialog = ui.window.upgrade().expect("lost the active export");
        assert!(dialog.is_visible());
        let recalled = show(&wall, cfg, PathBuf::new(), source, Some(0), 100., 120.);
        assert!(Rc::ptr_eq(&ui, &recalled));
        assert!(dialog.is_visible() && dialog.is_modal());
        assert_eq!(dialog.transient_for().as_ref(), Some(&wall));
        release.send(()).unwrap();
        while ui.job.borrow().is_some() {
            assert!(std::time::Instant::now() < end);
            glib::MainContext::default().iteration(false);
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(dialog.is_visible());
        assert!(ui.status.text().contains("hidden partial folder"));
        assert!(ACTIVE.with_borrow(Option::is_none));
        dialog.close();
        wall.close();
    }

    #[test]
    #[ignore = "requires a disposable GTK display"]
    fn gtk_hidden_incident_preserves_the_job_and_shows_a_late_warning() {
        gtk::init().unwrap();
        let (_dir, cfg, source) = fixture();
        let parent = Window::new(gtk::WindowType::Toplevel);
        parent.show();
        let ui = show(
            &parent,
            cfg.clone(),
            PathBuf::new(),
            source,
            Some(0),
            100.,
            120.,
        );
        let dialog = ui.window.upgrade().unwrap();
        let (job, release) = Job::delayed(Status::CleanupFailed(None)).unwrap();
        ui.track(job);
        ui.hide.emit_clicked();
        assert!(!dialog.is_visible() && !dialog.is_modal());
        assert!(!ui.cancelling.get());
        assert!(Job::delayed(Status::Cancelled).is_err());
        let recalled = show(&parent, cfg, PathBuf::new(), source, Some(0), 100., 120.);
        assert!(Rc::ptr_eq(&ui, &recalled));
        assert!(dialog.is_visible() && dialog.is_modal());
        ui.close.emit_clicked();
        assert!(ui.cancelling.get());
        assert!(ui.hide.is_sensitive());
        ui.hide.emit_clicked();
        parent.close();
        assert!(ui.job.borrow().as_ref().is_some_and(Job::running));
        release.send(()).unwrap();
        let end = std::time::Instant::now() + Duration::from_secs(3);
        while ui.job.borrow().is_some() {
            assert!(std::time::Instant::now() < end);
            glib::MainContext::default().iteration(false);
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(dialog.is_visible() && !dialog.is_modal());
        assert!(ui.status.text().contains("hidden partial folder"));
        assert!(ACTIVE.with_borrow(Option::is_none));
        assert!(!ui.hide.is_visible());
        assert!(ui.close.is_sensitive());
        dialog.close();

        // Quitting the viewer must still wait for disk cleanup after Hide.
        let parent = Window::new(gtk::WindowType::Toplevel);
        let hidden = show(
            &parent,
            ui.config.clone(),
            PathBuf::new(),
            source,
            Some(0),
            100.,
            120.,
        );
        let (job, release) = Job::delayed(Status::Cancelled).unwrap();
        hidden.track(job);
        hidden.hide.emit_clicked();
        let responded = Rc::new(Cell::new(false));
        let finished = responded.clone();
        glib::timeout_add_local_once(Duration::from_millis(40), move || {
            finished.set(true);
            release.send(()).unwrap();
        });
        shutdown();
        assert!(responded.get());
        assert!(hidden.job.borrow().is_none());
        assert!(ACTIVE.with_borrow(Option::is_none));
    }

    #[test]
    #[ignore = "requires a disposable GTK display"]
    fn gtk_late_incident_poll_does_not_clear_a_new_retry() {
        gtk::init().unwrap();
        let (_dir, cfg, source) = fixture();
        let parent = Window::new(gtk::WindowType::Toplevel);
        parent.show();
        let retry = show(
            &parent,
            cfg.clone(),
            PathBuf::new(),
            source,
            Some(0),
            100.,
            120.,
        );
        let old = show(&parent, cfg, PathBuf::new(), source, Some(0), 100., 120.);
        let (job, release) = Job::delayed(Status::Cancelled).unwrap();
        old.track(job);
        old.hide.emit_clicked();
        release.send(()).unwrap();
        // Leave completion queued while the other dialog starts a job.
        let end = std::time::Instant::now() + Duration::from_secs(3);
        while old.job.borrow().as_ref().is_some_and(Job::running) {
            assert!(std::time::Instant::now() < end);
            std::thread::sleep(Duration::from_millis(1));
        }
        let (job, release) = Job::delayed(Status::Cancelled).unwrap();
        retry.track(job);
        let status = old.job.borrow().as_ref().unwrap().status();
        assert!(!old.poll(status));
        assert!(ACTIVE.with_borrow(|slot| slot.as_ref().is_some_and(|ui| Rc::ptr_eq(ui, &retry))));
        glib::timeout_add_local_once(Duration::from_millis(40), move || {
            release.send(()).unwrap();
        });
        shutdown();
        assert!(retry.job.borrow().is_none());
        assert!(ACTIVE.with_borrow(Option::is_none));
    }

    #[test]
    #[ignore = "requires a disposable GTK display"]
    fn gtk_occurrence_keeps_explicit_offset_on_trimming() {
        gtk::init().unwrap();
        let zone = TimeZone::new(Some("America/New_York"));
        let parent = col(2);
        let entry = Endpoint::new(&zone, "From", &parent);
        let stamp = "2025-11-02 01:30:00";
        let times = candidates(stamp, &zone).unwrap();
        entry.set(times[0]);
        assert_eq!(entry.read(), Ok(times[0]));
        entry.occurrence.set_active(Some(2));
        assert_eq!(entry.read(), Ok(times[1]));
        entry.entry.set_text(&format!("{stamp} "));
        entry.update_occurrences();
        assert_eq!(entry.read(), Ok(times[1]));
        entry.entry.set_text("2025-11-02 01:30:01");
        entry.update_occurrences();
        assert!(entry.read().is_err());
        entry.set(times[1]);
        assert_eq!(entry.read(), Ok(times[1]));
        entry.set(times[0]);
        assert_eq!(entry.read(), Ok(times[0]));
        let exact = times[0] + 0.125_000_24;
        entry.set(exact);
        entry.entry.set_text(&format!("{stamp}.1250"));
        entry.update_occurrences();
        assert_eq!(entry.read(), Ok(exact));
        entry.occurrence.set_active(Some(2));
        assert_eq!(entry.read(), Ok(times[1] + 0.125));
    }
}
