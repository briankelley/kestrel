//! The dialog holds a single local-time query against the visible archive.
//! A gap offers explicit alternatives without moving the current playhead.
use super::*;
use glib::{DateTime, TimeType, TimeZone};
use gtk::{Calendar, Entry, Window};

fn local_times(
    (year, month, day): (u32, u32, u32),
    clock: &str,
    zone: &TimeZone,
) -> Result<Vec<i64>, &'static str> {
    let invalid = "Enter local time as HH:MM:SS.";
    let part = |s: &str| -> Result<i32, &'static str> {
        if s.len() != 2 || !s.bytes().all(|b| b.is_ascii_digit()) {
            return Err(invalid);
        }
        s.parse().map_err(|_| invalid)
    };
    let mut fields = clock.split(':');
    let h = part(fields.next().ok_or(invalid)?)?;
    let m = part(fields.next().ok_or(invalid)?)?;
    let s = part(fields.next().unwrap_or("00"))?;
    if fields.next().is_some() || h > 23 || m > 59 || s > 59 {
        return Err(invalid);
    }
    if !(1..=9999).contains(&year) || month >= 12 || !(1..=31).contains(&day) {
        return Err("Choose a valid date.");
    }
    // Calendar months are zero-based. Enumerate actual UTC intervals around
    // the wall-clock coordinate, including non-hour and non-DST transitions.
    let wall = DateTime::from_utc(year as i32, month as i32 + 1, day as i32, h, m, s.into())
        .map_err(|_| "Choose a valid date.")?
        .to_unix();
    let interval = |t| zone.find_interval(TimeType::Universal, t);
    let mut times = Vec::new();
    for i in interval(wall - 86400)..=interval(wall + 86400) {
        let utc = wall - i64::from(zone.offset(i));
        if interval(utc) == i {
            times.push(utc);
        }
    }
    if times.is_empty() {
        return Err("This time was skipped when the clock changed.");
    }
    times.retain(|&t| DateTime::from_unix_utc(t).is_ok());
    if times.is_empty() {
        return Err("Choose a date in the recording range.");
    }
    Ok(times)
}

#[derive(Clone)]
struct Nearby {
    clip: Clip,
    at: f64,
}

enum Answer {
    Open(Point, PlaybackFile),
    Gap(Vec<Option<Nearby>>),
}

fn find(
    db: &Archive,
    cam: &Camera,
    camera: usize,
    requested: i64,
    chosen: Option<Nearby>,
    active: &dyn Fn() -> bool,
) -> Result<Answer> {
    let at = requested as f64;
    let (at, clip) = if let Some(nearby) = chosen {
        (nearby.at, nearby.clip)
    } else if let Some(clip) = db.verified_clip_at(cam, at, active)? {
        (at, clip)
    } else {
        let mut choices = Vec::new();
        for earlier in [true, false] {
            choices.push(db.adjacent_clip(cam, at, earlier, active)?.map(|clip| {
                // Offer the last whole second before the gap, or the start
                // of a short final fragment. The clip's end is exclusive.
                let at = if earlier {
                    (clip.end.ceil() - 1.).max(clip.start)
                } else {
                    clip.start
                };
                Nearby { clip, at }
            }));
        }
        return Ok(Answer::Gap(choices));
    };
    let (point, file) = checked_moment(db, cam, camera, at, &clip, active)?;
    Ok(Answer::Open(point, file))
}

pub(super) fn checked_moment(
    db: &Archive,
    cam: &Camera,
    camera: usize,
    at: f64,
    clip: &Clip,
    active: &dyn Fn() -> bool,
) -> Result<(Point, PlaybackFile)> {
    let clips = db.comparison_clips_for(cam, at, clip, active)?;
    let point = Point::other(camera, at, clip, clips)?;
    ensure!(active(), "Time search canceled");
    let file = db.open_clip_active(&point.clips[point.index], active)?;
    Ok((point, PlaybackFile::inspect(file)))
}

pub(super) struct Search {
    window: Window,
    review: Weak<Review>,
    camera: ComboBoxText,
    date: Calendar,
    clock: Entry,
    offset: ComboBoxText,
    note: Label,
    go: Button,
    neighbors: [Button; 2],
    choices: RefCell<Vec<Option<Nearby>>>,
    reader: Reader,
    retry: Cell<Option<glib::SourceId>>,
    resume: Cell<bool>,
}

impl Search {
    fn new(review: &Review, parent: &Window) -> Rc<Self> {
        let window = Window::new(gtk::WindowType::Toplevel);
        window.set_title("Kestrel · Jump to time");
        window.set_transient_for(Some(parent));
        window.set_destroy_with_parent(true);
        window.set_modal(true);
        window.set_decorated(false);
        window.set_resizable(false);
        window.set_type_hint(gdk::WindowTypeHint::Dialog);
        window.set_position(gtk::WindowPosition::CenterOnParent);
        class(&window, "sharing");
        class(&window, "time-search");
        let root = col(14);
        root.set_border_width(17);
        let heading = row(8);
        heading.add(&icon("events", 18));
        heading.add(&label("Jump to time", "heading"));
        spacer(&heading);
        review.compare.add_fullscreen(&window, &heading);
        root.add(&heading);

        let body = row(20);
        let calendar = col(8);
        let date = Calendar::new();
        calendar.add(&date);
        let quick = row(6);
        quick.set_homogeneous(true);
        for (name, days) in [("Today", 0), ("Yesterday", -1)] {
            let select = Button::with_label(name);
            class(&select, "outline");
            let d = date.clone();
            select.connect_clicked(move |_| {
                if let Ok(t) = DateTime::now_local().and_then(|t| t.add_days(days)) {
                    select_day(&d, &t);
                }
            });
            quick.add(&select);
        }
        calendar.add(&quick);
        body.add(&calendar);

        let fields = col(8);
        fields.set_width_request(324);
        let camera = ComboBoxText::new();
        for cam in &review.cfg.camera {
            camera.append_text(&cam.name);
        }
        limit_choice_names(&camera, 28);
        if let Some(accessible) = camera.accessible() {
            accessible.set_name("Camera");
        }
        fields.add(&camera);
        let time = row(8);
        time.add(&label("Local time", "zone-copy"));
        let clock = Entry::new();
        clock.set_width_chars(10);
        clock.set_placeholder_text(Some("HH:MM:SS"));
        if let Some(accessible) = clock.accessible() {
            accessible.set_name("Local time in hours, minutes and seconds");
        }
        time.pack_start(&clock, true, true, 0);
        fields.add(&time);
        let offset = ComboBoxText::new();
        fields.add(&offset);
        let note = label("", "dim");
        note.set_xalign(0.);
        note.set_line_wrap(true);
        note.set_max_width_chars(42);
        fields.add(&note);
        let neighbors = [Button::new(), Button::new()];
        for button in &neighbors {
            class(button, "outline");
            fields.add(button);
        }
        body.add(&fields);
        root.add(&body);

        let actions = row(8);
        spacer(&actions);
        let cancel = Button::with_label("Cancel");
        class(&cancel, "outline");
        let go = Button::with_label("Find recording");
        class(&go, "primary");
        actions.add(&cancel);
        actions.add(&go);
        root.add(&actions);
        window.add(&root);
        root.show_all();

        let s = Rc::new(Self {
            window,
            review: review.weak.clone(),
            camera,
            date,
            clock,
            offset,
            note,
            go,
            neighbors,
            choices: RefCell::default(),
            reader: Reader::default(),
            retry: Cell::default(),
            resume: Cell::new(false),
        });
        s.date
            .connect_day_selected(glib::clone!(@weak s => move |_| s.changed()));
        s.date
            .connect_month_changed(glib::clone!(@weak s => move |_| s.changed()));
        s.clock
            .connect_changed(glib::clone!(@weak s => move |_| s.changed()));
        s.camera
            .connect_changed(glib::clone!(@weak s => move |_| s.changed()));
        s.offset
            .connect_changed(glib::clone!(@weak s => move |_| s.reset()));
        s.clock
            .connect_activate(glib::clone!(@weak s => move |_| s.submit(None, None)));
        s.go.connect_clicked(glib::clone!(@weak s => move |_| s.submit(None, None)));
        for (i, button) in s.neighbors.iter().enumerate() {
            button.connect_clicked(glib::clone!(@weak s => move |_| s.submit(Some(i), None)));
        }
        cancel.connect_clicked(glib::clone!(@weak s => move |_| s.cancel()));
        s.window.connect_delete_event(
            glib::clone!(@weak s => @default-return glib::Propagation::Stop, move |_, _| {
                s.cancel();
                glib::Propagation::Stop
            }),
        );
        s.window.connect_key_press_event(
            glib::clone!(@weak s => @default-return glib::Propagation::Proceed, move |w, event| {
                use gdk::keys::constants as key;
                match event.keyval() {
                    key::Escape => s.cancel(),
                    key::q | key::Q if event.state().contains(gdk::ModifierType::CONTROL_MASK) => {
                        s.hide();
                        if let Some(parent) = w.transient_for() { parent.close(); }
                    }
                    _ => return glib::Propagation::Proceed,
                }
                glib::Propagation::Stop
            }),
        );
        s
    }

    fn open(&self, review: &Review) {
        let player = review.player.borrow();
        let point = Point::capture(review);
        let resume = point.is_some() && !player.paused && !player.finished;
        drop(player);
        let filters = review.filters();
        let selected = review.selected();
        let camera = point
            .as_ref()
            .map(|p| p.camera)
            .or_else(|| selected.as_ref().map(|e| e.camera))
            .or(filters.camera)
            .unwrap_or(0);
        self.camera.set_active(Some(camera as u32));
        let at = point
            .as_ref()
            .map(|p| {
                let clip = &p.clips[p.index];
                // A fractional first frame may fall after the second shown
                // by the clock. Prefer an in-clip second when one exists.
                let second = p.at.floor().max(clip.start.ceil());
                if second < clip.end {
                    second as i64
                } else {
                    p.at.floor() as i64
                }
            })
            .or_else(|| review.selected_time());
        if let Some(at) = at {
            if let Ok(day) = DateTime::from_unix_local(at) {
                select_day(&self.date, &day);
            }
            self.clock.set_text(&local(at, "%H:%M:%S"));
        } else {
            let query = filters.query();
            if let Some(day) = query
                .day
                .and_then(|day| DateTime::from_iso8601(&format!("{day}T12:00:00Z"), None).ok())
                .or_else(|| DateTime::now_local().ok())
            {
                select_day(&self.date, &day);
            }
            self.clock
                .set_text(&format!("{:02}:00:00", query.hour.unwrap_or(0)));
        }
        self.resume.set(resume);
        if resume {
            review.toggle();
        }
        self.changed();
        // Restore only the known occurrence of a repeated wall-clock hour.
        // Subsequent manual edits still call changed() without a selection.
        if let Some(at) = at {
            self.offset.set_active_id(Some(&at.to_string()));
        }
        self.window.present();
        self.clock.grab_focus();
        self.clock.select_region(0, -1);
    }

    fn cancel_lookup(&self) {
        if let Some(id) = self.retry.take() {
            id.remove();
        }
        self.reader.cancel();
    }

    pub fn hide(&self) {
        self.cancel_lookup();
        self.choices.take();
        self.window.hide();
    }

    fn cancel(&self) {
        self.hide();
        if self.resume.replace(false) {
            if let Some(review) = self.review.upgrade() {
                review.resume_after_search();
            }
        }
    }

    fn target(&self) -> Option<i64> {
        self.offset.active_id()?.parse().ok()
    }

    fn reset(&self) {
        self.cancel_lookup();
        self.choices.take();
        for button in &self.neighbors {
            button.hide();
        }
        let target = self.target();
        self.go.set_sensitive(target.is_some());
        if let Some(t) = target {
            self.note.set_text(&format!(
                "{}\nAll recordings for this camera",
                local(t, "%b %-d, %Y   ·   UTC%:z")
            ));
        } else {
            self.note
                .set_text("Choose which occurrence of this time to open.");
        }
    }

    fn changed(&self) {
        self.offset.remove_all();
        self.offset.hide();
        self.reset();
        match local_times(self.date.date(), &self.clock.text(), &TimeZone::local()) {
            Ok(times) => {
                if times.len() > 1 {
                    self.offset.append_text("Choose a UTC offset");
                    self.offset.show();
                }
                for time in times {
                    self.offset
                        .append(Some(&time.to_string()), &local(time, "%Z    UTC%:z"));
                }
                self.offset.set_active(Some(0));
            }
            Err(msg) => self.note.set_text(msg),
        }
    }

    fn submit(self: &Rc<Self>, neighbor: Option<usize>, alert: Option<u8>) {
        if !self.go.is_sensitive() {
            return;
        }
        let Some(review) = self.review.upgrade() else {
            return;
        };
        let (Some(camera), Some(at)) = (self.camera.active(), self.target()) else {
            return;
        };
        let camera = camera as usize;
        let cam = lookup_camera(&review.cfg.camera[camera]);
        let db = review.archive.borrow();
        let Some(index) = db.as_ref() else { return };
        let chosen = if let Some(i) = neighbor {
            let Some(target) = self.choices.borrow().get(i).cloned().flatten() else {
                return;
            };
            Some(target)
        } else {
            None
        };
        self.reset();
        self.go.set_sensitive(false);
        self.note.set_text("Checking recordings…");
        let weak = Rc::downgrade(self);
        self.reader.request_private(
            index,
            &review.cfg,
            std::time::Duration::from_secs(10),
            move |db, active| find(db, &cam, camera, at, chosen, active),
            move |result| {
                if let Some(s) = weak.upgrade() {
                    s.complete(result, alert);
                }
            },
        );
    }

    fn complete(self: &Rc<Self>, result: Option<Answer>, alert: Option<u8>) {
        self.go.set_sensitive(true);
        match result {
            Some(Answer::Open(point, file)) => {
                self.hide();
                if let Some(review) = self.review.upgrade() {
                    review.open_moment(point, file);
                }
            }
            Some(Answer::Gap(choices)) => {
                if let (Some(at), Some(remaining)) = (self.target(), alert) {
                    // Recorder alerts have second precision. At startup the
                    // first frame can land later in that same second.
                    if choices
                        .get(1)
                        .and_then(Option::as_ref)
                        .is_some_and(|next| next.at.floor() == at as f64)
                    {
                        self.choices.replace(choices);
                        self.submit(Some(1), None);
                        return;
                    }
                    if remaining > 0 {
                        self.note.set_text("The recorder may still be saving this alert.\nChecking again in 3 seconds…");
                        let weak = Rc::downgrade(self);
                        self.retry.set(Some(glib::timeout_add_local_once(
                            std::time::Duration::from_secs(3),
                            move || {
                                if let Some(dialog) = weak.upgrade() {
                                    dialog.retry.take();
                                    dialog.submit(None, Some(remaining - 1));
                                }
                            },
                        )));
                        return;
                    }
                }
                let zone = TimeZone::local();
                let status = if choices.iter().any(Option::is_some) {
                    let target = self
                        .target()
                        .map(|t| local(t, "%b %-d, %Y   %H:%M:%S"))
                        .unwrap_or_default();
                    format!("No recording at {target}.\nOpen a nearby clip?")
                } else {
                    "No recordings found for this camera.".into()
                };
                self.note.set_text(&status);
                for (i, (button, choice)) in self.neighbors.iter().zip(&choices).enumerate() {
                    if let Some(choice) = choice {
                        let text = timeline::timestamp(choice.at, &zone);
                        let direction = if i == 0 { "Earlier" } else { "Later" };
                        button.set_label(&format!("{direction}    {text}"));
                        button
                            .set_tooltip_text(Some(&local(choice.at.floor() as i64, "%Z  UTC%:z")));
                        button.show();
                    }
                }
                self.choices.replace(choices);
            }
            None => self
                .note
                .set_text("The recording is unavailable. Try again."),
        }
    }
}

fn select_day(calendar: &Calendar, date: &DateTime) {
    calendar.select_month((date.month() - 1) as u32, date.year() as u32);
    calendar.select_day(date.day_of_month() as u32);
}

impl Review {
    pub(super) fn can_jump(&self) -> bool {
        let p = self.player.borrow();
        self.open.get()
            && self.scanning.borrow().is_none()
            && self.archive.borrow().is_some()
            && !self.compare.switching()
            && match self.clip_list.get() {
                ClipList::Ready => p.feed.is_some(),
                // A failed refresh can keep older clips on screen. A time
                // search must not make those clips exportable again.
                ClipList::Unavailable => p.clips.is_empty(),
                ClipList::Refreshing | ClipList::Opening => false,
            }
    }

    pub(in crate::review) fn resume_after_search(&self) {
        let player = self.player.borrow();
        if player.paused && !player.finished && player.feed.is_some() {
            drop(player);
            self.toggle();
        }
    }

    pub(in crate::review) fn jump_to_alert(&self, camera: usize, at: i64) {
        let Some(dialog) = self.time_search() else {
            return;
        };
        let Ok(date) = DateTime::from_unix_local(at) else {
            return;
        };
        dialog.resume.set(false);
        dialog.camera.set_active(Some(camera as u32));
        select_day(&dialog.date, &date);
        dialog.clock.set_text(&local(at, "%H:%M:%S"));
        dialog.changed();
        // Preserve the actual occurrence of a repeated local hour.
        dialog.offset.set_active_id(Some(&at.to_string()));
        dialog.window.present();
        dialog.clock.grab_focus();
        dialog.clock.select_region(0, -1);
        if dialog.target() == Some(at) {
            // Recheck only an alert that could still be waiting on the
            // original MP4. Typing, manual search or closing cancels retries.
            let recent = DateTime::now_utc().is_ok_and(|t| (0..45).contains(&(t.to_unix() - at)));
            dialog.submit(None, Some(if recent { 10 } else { 0 }));
        }
    }

    pub fn jump_to_time(&self) {
        if let Some(dialog) = self.time_search() {
            dialog.open(self);
        }
    }

    fn time_search(&self) -> Option<&Rc<Search>> {
        if !self.can_jump() {
            return None;
        }
        let parent = self.view.toplevel()?.downcast::<Window>().ok()?;
        Some(
            self.compare
                .search
                .get_or_init(|| Search::new(self, &parent)),
        )
    }

    pub(super) fn open_moment(&self, point: Point, file: PlaybackFile) {
        let previous = self.compare.close().unwrap_or_else(|| {
            Point::capture(self)
                .map(Back::Result)
                .unwrap_or(Back::Results)
        });
        self.compare.show(point.clone(), Some(previous));
        self.show_point(point, Some(file));
        self.refresh_comparison();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{fs, path::Path};

    #[test]
    #[ignore = "requires a private GTK display with TZ=America/New_York"]
    fn opening_jump_preserves_a_known_occurrence_but_manual_edits_do_not() -> Result<()> {
        gtk::init()?;
        let dir = tempfile::tempdir()?;
        let cfg = fixture(dir.path())?;
        let times = local_times((2025, 10, 2), "01:30:00", &TimeZone::local()).unwrap();
        assert_eq!(times.len(), 2);
        let archive = Archive::imported_reader(&cfg)?;
        let mut clip = archive.clips(&cfg.camera[0], 101, 102)?.remove(0);
        let parent = Window::new(gtk::WindowType::Toplevel);
        let copies = Copies::new(&parent, dir.path().join("test.toml"));
        let review = Review::new(Rc::new(cfg), Some(archive), false, copies);
        parent.add(&review.view);
        parent.show_all();
        let dialog = Search::new(&review, &parent);
        for at in times {
            clip.start = at as f64;
            clip.end = clip.start + 5.;
            {
                let mut player = review.player.borrow_mut();
                player.clips = Arc::new(vec![clip.clone()]);
                player.seek = Some(0.);
            }
            dialog.open(&review);
            assert_eq!(dialog.target(), Some(at));
            assert!(dialog.go.is_sensitive());
            dialog.clock.set_text("01:31:00");
            assert_eq!(dialog.target(), None);
            assert!(!dialog.go.is_sensitive());
            dialog.hide();
        }
        Ok(())
    }

    #[test]
    fn civil_times_reject_holes_and_offer_both_sides_of_a_repeat() {
        let zone = TimeZone::new(Some("America/New_York"));
        assert!(local_times((2025, 2, 9), "02:00", &zone).is_err());
        assert!(local_times((2025, 2, 9), "02:59:59", &zone).is_err());
        let times = local_times((2025, 10, 2), "01:30:45", &zone).unwrap();
        let rendered = times
            .iter()
            .map(|t| in_zone(*t, "%H:%M:%S %:z", &zone))
            .collect::<Vec<_>>();
        assert_eq!(rendered, ["01:30:45 -04:00", "01:30:45 -05:00"]);
        assert_eq!(times[1] - times[0], 3600);

        let half_hour = TimeZone::new(Some("Australia/Lord_Howe"));
        let times = local_times((2025, 3, 6), "01:45", &half_hour).unwrap();
        assert_eq!(times[1] - times[0], 1800);
        assert!(local_times((2025, 9, 5), "02:15", &half_hour).is_err());
        let skipped = TimeZone::new(Some("Pacific/Apia"));
        assert!(local_times((2011, 11, 30), "12:00:00", &skipped).is_err());
    }

    #[test]
    fn calendar_months_start_at_zero_and_seconds_are_optional_but_strict() {
        let utc = TimeZone::utc();
        assert_eq!(local_times((1969, 11, 31), "23:00", &utc), Ok(vec![-3600]));
        assert_eq!(local_times((1970, 0, 1), "00:00", &utc), Ok(vec![0]));
        assert_eq!(local_times((1970, 0, 1), "23:59:59", &utc), Ok(vec![86399]));
        assert!(local_times((2024, 1, 29), "19:00", &utc).is_ok());
        assert!(local_times((2025, 1, 29), "19:00", &utc).is_err());
        assert!(local_times((2025, 12, 1), "19:00", &utc).is_err());
        for invalid in [
            "",
            "7:09",
            "12",
            "24:00",
            "18:60",
            "12:55:60",
            "00:+5",
            "1:00:00:00",
        ] {
            assert!(local_times((2025, 5, 1), invalid, &utc).is_err());
        }
    }

    #[test]
    fn direct_lookup_ignores_an_empty_filter_and_the_display_cap() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let cfg = fixture(dir.path())?;
        let camera = &cfg.camera[0];
        for empty in [false, true] {
            let archive = Archive::desktop_filtered(
                &cfg,
                false,
                false,
                None,
                &DesktopFilter {
                    label: empty.then(|| "unknown".into()),
                    ..Default::default()
                },
            )?;
            assert_eq!(archive.overview.capped, !empty);
            assert_eq!(archive.events.is_empty(), empty);
            assert!(archive.events.iter().all(|e| e.camera == 1));
            let Answer::Open(point, file) = find(&archive, camera, 0, 102, None, &|| true)? else {
                panic!("The selected recording should open");
            };
            assert_eq!(point.at, 102.);
            assert_eq!(point.offset, 1.75);
            assert_eq!(file.file().metadata()?.len(), "outer".len() as u64);
            assert!(find(&archive, camera, 0, 102, None, &|| false).is_err());
        }
        Ok(())
    }

    #[test]
    fn crowded_context_keeps_only_the_verified_jump_target() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let cfg = fixture(dir.path())?;
        rusqlite::Connection::open(dir.path().join("index.db"))?.execute_batch(
            "DELETE FROM recordings;
             INSERT INTO recordings VALUES ('gate','outer.mp4',99,101);
             WITH RECURSIVE many(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM many WHERE i<512)
             INSERT INTO recordings SELECT 'gate','missing.mp4',102,103 FROM many;",
        )?;
        let db = Archive::imported_reader(&cfg)?;
        let cam = &cfg.camera[0];
        let target = db.verified_clip_at(cam, 100., || true)?.unwrap();
        let open = |active: &dyn Fn() -> bool| checked_moment(&db, cam, 0, 100., &target, active);
        let (point, _) = open(&|| true)?;
        assert_eq!((point.clips.len(), point.offset), (1, 1.));
        let polls = Cell::new(0);
        assert!(open(&|| {
            polls.set(polls.get() + 1);
            polls.get() <= 513
        })
        .is_err());
        fs::write(dir.path().join("outer.mp4"), b"replacement")?;
        assert!(open(&|| true).is_err());
        Ok(())
    }

    #[test]
    fn jump_opens_an_imported_recording_before_the_epoch() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let cfg = fixture(dir.path())?;
        rusqlite::Connection::open(dir.path().join("index.db"))?
            .execute_batch("INSERT INTO recordings VALUES ('gate','outer.mp4',-3601,-3599)")?;
        let db = Archive::imported_reader(&cfg)?;
        let Answer::Open(point, _) = find(&db, &cfg.camera[0], 0, -3600, None, &|| true)? else {
            panic!("Pre-epoch clip should open");
        };
        assert_eq!((point.at, point.offset), (-3600., 1.));
        Ok(())
    }

    #[test]
    fn gaps_offer_verified_neighbors_but_do_not_start_playback_until_requested() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let cfg = fixture(dir.path())?;
        let db = Archive::imported_reader(&cfg)?;
        let cam = &cfg.camera[0];
        let Answer::Gap(choices) = find(&db, cam, 0, 104, None, &|| true)? else {
            panic!("No recording covers the requested second");
        };
        assert_eq!(choices[0].as_ref().unwrap().at, 102.);
        assert_eq!(choices[1].as_ref().unwrap().at, 108.5);
        let Answer::Open(point, _) = find(&db, cam, 0, 104, choices[1].clone(), &|| true)? else {
            panic!("The later alternative should open");
        };
        assert_eq!((point.at, point.offset), (108.5, 0.));
        fs::write(dir.path().join("next.mp4"), "replacement")?;
        assert!(find(&db, cam, 0, 104, choices[1].clone(), &|| true).is_err());
        let Answer::Gap(after) = find(&db, cam, 0, 109, None, &|| true)? else {
            panic!("After the last clip");
        };
        assert_eq!(after[0].as_ref().unwrap().at, 108.5);
        assert!(after[1].is_none());
        let active = Cell::new(3);
        assert!(find(&db, cam, 0, 104, None, &|| {
            active.set(active.get() - 1);
            active.get() > 0
        })
        .is_err());
        let mut empty = cam.clone();
        empty.id = "empty".into();
        let Answer::Gap(none) = find(&db, &empty, 0, 104, None, &|| true)? else {
            panic!("An empty camera has no recording")
        };
        assert!(none.iter().all(Option::is_none));
        Ok(())
    }

    fn fixture(dir: &Path) -> Result<Config> {
        let mut cfg = Config::load(Path::new("cameras.example.toml"))?;
        cfg.recordings = Some(dir.to_owned());
        cfg.archive_db = Some(dir.join("index.db"));
        rusqlite::Connection::open(dir.join("index.db"))?.execute_batch(
            "CREATE TABLE event(id,camera,label,start_time,end_time);
             WITH RECURSIVE many(i) AS (
                SELECT 1 UNION ALL SELECT i+1 FROM many WHERE i<5001
             ) INSERT INTO event SELECT CAST(i AS TEXT),'garage','person',200+i,201+i FROM many;
             INSERT INTO event VALUES ('hidden','gate','motion',101,102);
             CREATE TABLE recordings(camera,path,start_time REAL,end_time REAL);
             INSERT INTO recordings VALUES
                ('garage','other.mp4',103,108),
                ('gate','outer.mp4',100.25,102.125),
                ('gate','nested.mp4',101,101.5),
                ('gate','expired.mp4',103,104),
                ('gate','missing.mp4',105,106),
                ('gate','next.mp4',108.5,108.75);",
        )?;
        for name in ["outer", "nested", "next", "other"] {
            fs::write(dir.join(format!("{name}.mp4")), name)?;
        }
        Ok(cfg)
    }
}
