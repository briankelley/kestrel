//! Compare one absolute instant without changing the result list. The
//! original selection remains pinned even while another camera is playing.
use super::*;
use anyhow::{ensure, Context, Result};
mod day;
mod jump;

#[derive(Clone)]
struct Point {
    camera: usize,
    clips: Arc<Vec<Clip>>,
    index: usize,
    at: f64,
    // Never reconstruct an exact seek from the epoch. Subtracting the
    // clip start can put it a few nanoseconds on the previous picture.
    offset: f64,
    exact: bool,
    marker: Option<f64>,
    zoom: Zoom,
}

pub(super) fn playhead_offset(player: &Playback, elapsed: f64) -> Option<f64> {
    let clip = player.clips.get(player.active)?;
    if let Some(target) = player.seek {
        return bounded_offset(clip.start, clip.end, target);
    }
    let feed = player.feed.as_ref()?;
    // Prefer the displayed frame over a running pipeline clock. A seek
    // still waiting for preroll already has a more recent destination.
    let offset = feed
        .displayed_time()
        .or_else(|| feed.position())
        .unwrap_or_else(|| elapsed - (clip.start - player.clips[0].start));
    bounded_offset(clip.start, clip.end, offset)
}

impl Point {
    fn capture(review: &Review) -> Option<Self> {
        let player = review.player.borrow();
        let clip = player.clips.get(player.active)?;
        let cursor = review.frames.cursor();
        let offset = cursor.or_else(|| playhead_offset(&player, review.scale.value()))?;
        Some(Self {
            camera: player.camera,
            clips: player.clips.clone(),
            index: player.active,
            at: lookup_time(clip.start, offset),
            offset,
            exact: cursor.is_some(),
            marker: review
                .frames
                .settled_marker(review.scale.value(), player.paused),
            zoom: player.zoom,
        })
    }

    fn reopenable(&self, archive: &Archive) -> Option<Clip> {
        let clip = &self.clips[self.index];
        archive.open_clip(clip).ok().map(|_| clip.clone())
    }

    fn relative_to(&self, start: f64) -> f64 {
        ((self.clips[self.index].start - start) + self.offset).max(0.)
    }

    fn other(camera: usize, at: f64, wanted: &Clip, clips: Vec<Clip>) -> Result<Self> {
        Self::matching(camera, at, wanted, clips).context("Comparison clip no longer available")
    }

    fn matching(camera: usize, at: f64, wanted: &Clip, mut clips: Vec<Clip>) -> Option<Self> {
        // A result may have expired or been replaced since discovery. Never
        // use the nearest clip or fall through to the first one after a gap.
        let index = clips.iter().position(|clip| {
            clip.same_recording(wanted)
                && clip.end == wanted.end
                && clip.start <= at
                && at < clip.end
        })?;
        // Apply the recorder's one-second grouping tolerance on both sides
        // of the chosen frame. Smaller gaps are still marked on the timeline.
        let mut first = 0;
        let mut end = f64::NEG_INFINITY;
        let mut limit = clips.len();
        for (i, clip) in clips.iter().enumerate() {
            if clip.start > end + 1. {
                if i > index {
                    limit = i;
                    break;
                }
                first = i;
            }
            end = end.max(clip.end);
        }
        clips.truncate(limit);
        clips.drain(..first);
        Some(Self {
            camera,
            at,
            offset: at - wanted.start,
            exact: false,
            marker: None,
            clips: Arc::new(clips),
            index: index - first,
            zoom: Zoom::default(),
        })
    }
}

// Clip boundaries are f64 epoch seconds. For half-open membership the
// lookup key must be the greatest representable time <= the pinned instant.
// TwoSum recovers the residual even when adding a sub-microsecond PTS to
// a large epoch. Actual playback still uses the unrounded local offset.
fn lookup_time(start: f64, offset: f64) -> f64 {
    let sum = start + offset;
    let delta = sum - start;
    let residual = (start - (sum - delta)) + (offset - delta);
    if residual < 0. {
        sum.next_down()
    } else {
        sum
    }
}

fn bounded_offset(start: f64, end: f64, offset: f64) -> Option<f64> {
    if !offset.is_finite() || !start.is_finite() || !end.is_finite() || start >= end {
        return None;
    }
    // An EOS position can report the clip's exclusive end. Stay inside
    // this clip, never on the first frame of an adjoining recording.
    let offset = offset.max(0.);
    Some(if offset >= end - start {
        (end - start - 0.001).max(0.)
    } else {
        offset
    })
}

enum Opened {
    Ready(Point, PlaybackFile),
    Unavailable,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Picture {
    Opening,
    Ready,
    Failed,
}

impl Picture {
    fn current(review: &Review) -> (usize, Self) {
        let player = review.player.borrow();
        let ready = player.seek.is_none()
            && player.feed.as_ref().is_some_and(|feed| {
                !feed.waiting()
                    && feed.pipeline.pending_state() == gst::State::VoidPending
                    && feed.displayed_time().is_some()
            });
        let state = if ready {
            Self::Ready
        } else if player.clips.is_empty() || player.finished {
            Self::Failed
        } else {
            Self::Opening
        };
        (player.camera, state)
    }
}

enum Back {
    Result(Point),
    Results,
}

struct Session {
    original: Point,
    // A time search can start from an empty list, or replace an earlier
    // comparison. Always go straight back to the underlying result list.
    previous: Option<Back>,
    // Empty while checking. Camera indices always match the configured
    // number shortcuts, including when only a few cameras have footage.
    choices: Vec<Option<Clip>>,
    pending: Option<usize>,
    failed: bool,
}

impl Session {
    fn step(&self, current: usize, delta: i32) -> Option<usize> {
        let n = self.choices.len();
        let from = self.pending.unwrap_or(current);
        (1..n)
            .map(|step| if delta < 0 { from + n - step } else { from + step } % n)
            .find(|&index| self.choices[index].is_some())
    }
}

pub(super) struct Compare {
    pub sidebar: gtk::Stack,
    open: Button,
    jump: Button,
    chart: Button,
    day: std::cell::OnceCell<Rc<day::Day>>,
    change_time: Button,
    search: std::cell::OnceCell<Rc<jump::Search>>,
    back: Button,
    refresh: Button,
    at: Label,
    status: Label,
    cameras: Vec<(Button, Label)>,
    prev: Button,
    next: Button,
    session: RefCell<Option<Session>>,
    rendered: Cell<Option<(usize, Picture)>>,
    full: glib::WeakRef<Button>,
    reader: Reader,
}

impl Compare {
    pub fn new(
        cameras: &[Camera],
        results: &BoxUi,
        prev: &Button,
        next: &Button,
        chart: Button,
    ) -> Self {
        let sidebar = gtk::Stack::new();
        let open = button(
            "swap",
            "Compare",
            "Pause and check other cameras at this time  (C)",
        );
        class(&open, "outline");
        open.set_sensitive(false);
        let bar = row(6);
        class(&bar, "pager");
        let jump = button(
            "events",
            "Jump to time",
            "Find a recording by camera, date and time  (T)",
        );
        class(&jump, "outline");
        jump.set_sensitive(false);
        bar.pack_start(&jump, true, true, 0);
        if cameras.len() > 1 {
            bar.pack_start(&open, true, true, 0);
        }
        results.add(&bar);
        sidebar.add_named(results, "results");

        let panel = col(0);
        class(&panel, "side");
        let head = col(8);
        class(&head, "sidebar-head");
        let line = row(8);
        let back = button(
            "back",
            "Results",
            "Return to the original selection  (C or Esc)",
        );
        class(&back, "outline");
        line.add(&label("Same moment", "heading"));
        spacer(&line);
        line.add(&back);
        head.add(&line);
        let at = label("", "clock");
        at.set_xalign(0.);
        let change_time = button("events", "", "Jump to another time  (T)");
        class(&change_time, "history-link");
        let time = row(5);
        time.pack_start(&at, true, true, 0);
        time.add(&change_time);
        head.add(&time);
        panel.add(&head);

        let scroll = gtk::ScrolledWindow::new(gtk::Adjustment::NONE, gtk::Adjustment::NONE);
        scroll.set_policy(gtk::PolicyType::Never, gtk::PolicyType::Automatic);
        let choices = col(1);
        choices.set_margin_start(6);
        choices.set_margin_end(6);
        let mut buttons = Vec::new();
        for (i, camera) in cameras.iter().enumerate() {
            let button = Button::new();
            class(&button, "compare-camera");
            button.set_tooltip_text(Some(&camera.name));
            if let Some(accessible) = button.accessible() {
                accessible.set_name(&camera.name);
            }
            let line = row(10);
            let key = if i < 10 {
                ((i + 1) % 10).to_string()
            } else {
                String::new()
            };
            let number = label(&key, "dim");
            number.set_width_chars(2);
            line.add(&number);
            let name = label(&camera.name, "evtitle");
            name.set_xalign(0.);
            name.set_ellipsize(gtk::pango::EllipsizeMode::End);
            name.set_single_line_mode(true);
            name.set_max_width_chars(1);
            line.pack_start(&name, true, true, 0);
            let state = label("", "dim");
            line.add(&state);
            button.add(&line);
            choices.add(&button);
            buttons.push((button, state));
        }
        scroll.add(&choices);
        panel.pack_start(&scroll, true, true, 0);

        let bar = row(6);
        class(&bar, "pager");
        let status = label("", "dim");
        status.set_xalign(0.);
        status.set_ellipsize(gtk::pango::EllipsizeMode::End);
        bar.pack_start(&status, true, true, 0);
        let refresh = Button::with_label("Refresh");
        class(&refresh, "outline");
        refresh.set_tooltip_text(Some("Check recordings again at the pinned time  (F5)"));
        bar.add(&refresh);
        panel.add(&bar);
        sidebar.add_named(&panel, "compare");

        Self {
            sidebar,
            open,
            jump,
            chart,
            day: std::cell::OnceCell::new(),
            change_time,
            search: std::cell::OnceCell::new(),
            back,
            refresh,
            at,
            status,
            cameras: buttons,
            prev: prev.clone(),
            next: next.clone(),
            session: RefCell::default(),
            rendered: Cell::default(),
            full: glib::WeakRef::new(),
            reader: Reader::default(),
        }
    }

    pub fn connect(&self, review: &Rc<Review>) {
        self.chart.connect_clicked(glib::clone!(
            #[weak]
            review,
            move |_| review.show_day()
        ));
        for button in [&self.jump, &self.change_time] {
            let weak = Rc::downgrade(review);
            button.connect_clicked(move |_| {
                if let Some(review) = weak.upgrade() {
                    review.jump_to_time();
                }
            });
        }
        for button in [&self.open, &self.back] {
            let weak = Rc::downgrade(review);
            button.connect_clicked(move |_| {
                if let Some(review) = weak.upgrade() {
                    review.toggle_compare();
                }
            });
        }
        let weak = Rc::downgrade(review);
        self.refresh.connect_clicked(move |_| {
            if let Some(review) = weak.upgrade() {
                review.refresh_comparison();
            }
        });
        for (i, (button, _)) in self.cameras.iter().enumerate() {
            let weak = Rc::downgrade(review);
            button.connect_clicked(move |_| {
                if let Some(review) = weak.upgrade() {
                    review.compare_camera(i);
                }
            });
        }
    }

    // A modal window intercepts F11. Mirror the real top-bar button so
    // both keyboard and mouse keep the same screen state and exit label.
    fn add_fullscreen(&self, window: &gtk::Window, bar: &BoxUi) {
        let Some(full) = self.full.upgrade() else {
            return;
        };
        let mirror = Button::new();
        class(&mirror, "outline");
        mirror.set_tooltip_text(Some("Toggle full screen  (F11)"));
        full.bind_property("label", &mirror, "label")
            .sync_create()
            .build();
        mirror.connect_clicked(glib::clone!(
            #[weak]
            full,
            move |_| full.emit_clicked()
        ));
        bar.add(&mirror);
        let keys = gtk::AccelGroup::new();
        window.add_accel_group(&keys);
        mirror.add_accelerator(
            "activate",
            &keys,
            *gdk::keys::constants::F11,
            gdk::ModifierType::empty(),
            gtk::AccelFlags::VISIBLE,
        );
    }

    pub fn update_buttons(&self, review: &Review) {
        // A successful archive read says nothing about decoding. Follow
        // the active player through preroll, queued seeks and later errors.
        if self.session.borrow().is_some() {
            let state = Picture::current(review);
            if self.rendered.get() != Some(state) {
                self.paint(state, None);
            }
        }
        self.open.set_sensitive(review.can_compare());
        let available = review.can_jump();
        self.jump.set_sensitive(available);
        self.chart.set_sensitive(available);
        self.change_time.set_sensitive(available);
    }

    pub fn discard(&self) {
        if let Some(day) = self.day.get() {
            day.hide();
        }
        if let Some(search) = self.search.get() {
            search.hide();
        }
        self.close();
    }

    pub fn switching(&self) -> bool {
        self.session
            .borrow()
            .as_ref()
            .is_some_and(|s| s.pending.is_some())
    }

    pub fn alternate(&self, camera: usize) -> bool {
        self.session
            .borrow()
            .as_ref()
            .is_some_and(|s| s.previous.is_some() || s.original.camera != camera)
    }

    fn show(&self, original: Point, previous: Option<Back>) {
        self.at
            .set_text(&timeline::timestamp(original.at, &glib::TimeZone::local()));
        self.at
            .set_tooltip_text(Some(&local(original.at.floor() as i64, "%Z  UTC%:z")));
        self.session.replace(Some(Session {
            original,
            previous,
            choices: vec![],
            pending: None,
            failed: false,
        }));
        self.prev
            .set_tooltip_text(Some("Previous camera at this time  (↑)"));
        self.next
            .set_tooltip_text(Some("Next camera at this time  (↓)"));
        self.sidebar.set_visible_child_name("compare");
    }

    fn close(&self) -> Option<Back> {
        let session = self.session.take()?;
        self.rendered.set(None);
        self.reader.cancel();
        self.sidebar.set_visible_child_name("results");
        self.prev.set_sensitive(true);
        self.next.set_sensitive(true);
        self.prev.set_tooltip_text(Some("Previous result"));
        self.next.set_tooltip_text(Some("Next result"));
        Some(session.previous.unwrap_or(Back::Result(session.original)))
    }

    fn paint(&self, (viewing, picture): (usize, Picture), message: Option<&str>) {
        let session = self.session.borrow();
        let Some(session) = session.as_ref() else {
            return;
        };
        self.rendered.set(Some((viewing, picture)));
        let checking = session.choices.is_empty();
        let count = session.choices.iter().flatten().count();
        // The current player can retain a retired file by descriptor. It
        // may still switch to another camera, even with one choice left.
        let other = session
            .choices
            .iter()
            .enumerate()
            .any(|(i, clip)| i != viewing && clip.is_some());
        let summary = if count == 1 {
            "1 camera with video".to_owned()
        } else {
            format!("{count} cameras with video")
        };
        let status = message.unwrap_or(if checking {
            "Checking recordings…"
        } else if session.pending.is_some() || picture == Picture::Opening {
            "Opening recording…"
        } else if picture == Picture::Failed {
            "Playback failed. Try another camera."
        } else if session.failed {
            "Check failed. Try Refresh."
        } else if !other {
            "No other recordings"
        } else {
            &summary
        });
        self.status.set_text(status);
        self.status.set_tooltip_text(Some(status));
        self.refresh.set_sensitive(!checking);
        self.prev.set_sensitive(other);
        self.next.set_sensitive(other);
        for (i, (button, detail)) in self.cameras.iter().enumerate() {
            let available = !checking && session.choices[i].is_some();
            active(button, i == viewing && picture == Picture::Ready);
            button.set_sensitive(available);
            let state = if checking {
                "Checking…"
            } else if session.pending == Some(i) || (i == viewing && picture == Picture::Opening) {
                "Opening…"
            } else if i == viewing && picture == Picture::Failed {
                "Failed"
            } else if !available && i == viewing {
                "Viewing only"
            } else if !available && session.failed {
                "Unavailable"
            } else if !available {
                "No clip"
            } else if i == session.original.camera && session.previous.is_some() {
                "Pinned"
            } else if i == session.original.camera {
                "Original"
            } else if i == viewing {
                "Viewing"
            } else {
                "Recorded"
            };
            detail.set_text(state);
            if let Some(accessible) = button.accessible() {
                accessible.set_description(state);
            }
        }
    }
}

fn lookup_camera(camera: &Camera) -> Camera {
    let mut camera = camera.clone();
    camera.url.clear();
    camera
}

impl Review {
    pub fn bind_fullscreen(&self, full: &Button) {
        self.compare.full.set(Some(full));
    }

    pub fn comparing(&self) -> bool {
        self.compare.session.borrow().is_some()
    }

    pub(super) fn can_compare(&self) -> bool {
        self.cfg.camera.len() > 1
            && self.scanning.borrow().is_none()
            && self.clip_list.get() == ClipList::Ready
            && self.player.borrow().feed.is_some()
    }

    pub fn toggle_compare(&self) {
        self.timeline.cancel_seek();
        if let Some(original) = self.compare.close() {
            match original {
                Back::Result(point) => self.show_point(point, None),
                // A recorder alert may have waited for a clip that wasn't
                // present during the original scan. Refresh once, without
                // automatically playing another event.
                Back::Results => self.scan(
                    Filters {
                        on_load: OnLoad::Results,
                        ..self.filters()
                    },
                    false,
                ),
            }
            if let Some(row) = self.list.selected_row() {
                row.grab_focus();
            }
            return;
        }
        if !self.can_compare() {
            return;
        }
        let Some(original) = Point::capture(self) else {
            return;
        };
        let should_pause = {
            let p = self.player.borrow();
            !p.paused && !p.finished
        };
        if should_pause {
            self.toggle();
        } else {
            // A frame lookup started before Compare must not move the pin.
            self.frames
                .restore(original.exact.then_some(original.offset), original.marker);
        }
        self.event_bar.clear();
        self.timeline.pin(&original.clips, original.at);
        self.compare.show(original, None);
        self.refresh_comparison();
    }

    pub(super) fn refresh_comparison(&self) {
        let db = self.archive.borrow();
        let Some(archive) = db.as_ref() else { return };
        let original = {
            let mut session = self.compare.session.borrow_mut();
            let Some(session) = session.as_mut() else {
                return;
            };
            session.choices.clear();
            session.pending = None;
            session.original.clone()
        };
        self.compare.paint(Picture::current(self), None);
        let cameras = self
            .cfg
            .camera
            .iter()
            .map(lookup_camera)
            .collect::<Vec<_>>();
        let weak = self.weak.clone();
        self.compare.reader.request_private(
            archive,
            &self.cfg,
            std::time::Duration::from_secs(10),
            move |archive, active| {
                let mut choices = Vec::with_capacity(cameras.len());
                for (i, camera) in cameras.iter().enumerate() {
                    ensure!(active(), "Comparison canceled");
                    choices.push(if i == original.camera {
                        original.reopenable(archive)
                    } else {
                        archive.verified_clip_at(camera, original.at, active)?
                    });
                }
                Ok(choices)
            },
            move |choices| {
                if let Some(review) = weak.upgrade() {
                    review.accept_choices(choices);
                }
            },
        );
    }

    fn accept_choices(&self, choices: Option<Vec<Option<Clip>>>) {
        let pending = {
            let mut session = self.compare.session.borrow_mut();
            let Some(session) = session.as_mut() else {
                return;
            };
            session.failed = choices.is_none();
            session.choices = choices.unwrap_or_else(|| vec![None; self.cfg.camera.len()]);
            session.pending.take()
        };
        let camera = self.player.borrow().camera;
        self.compare.paint(Picture::current(self), None);
        // Time and day searches can begin on a camera far below the fold.
        // Wait until the scan enables its button before asking GTK to scroll.
        self.compare.cameras[camera].0.grab_focus();
        if let Some(camera) = pending {
            self.compare_camera(camera);
        }
    }

    pub(super) fn step_comparison(&self, delta: i32) {
        let next = self
            .compare
            .session
            .borrow()
            .as_ref()
            .and_then(|s| s.step(self.player.borrow().camera, delta));
        if let Some(camera) = next {
            self.compare_camera(camera);
        }
    }

    pub fn compare_camera(&self, camera: usize) {
        let Some(cam) = self.cfg.camera.get(camera) else {
            return;
        };
        let db = self.archive.borrow();
        let Some(archive) = db.as_ref() else { return };
        let (original, wanted) = {
            let mut session = self.compare.session.borrow_mut();
            let Some(session) = session.as_mut() else {
                return;
            };
            if session.choices.is_empty() {
                // Handle a fast "C, 2" before even a slow disk replies.
                session.pending = Some(camera);
                return;
            }
            let Some(clip) = session.choices[camera].clone() else {
                return;
            };
            session.pending = Some(camera);
            (session.original.clone(), clip)
        };
        self.compare.paint(Picture::current(self), None);
        let cam = lookup_camera(cam);
        let weak = self.weak.clone();
        self.compare.reader.request_private(
            archive,
            &self.cfg,
            std::time::Duration::from_secs(6),
            move |archive, active| {
                let match_frame = original.exact && original.camera != camera;
                let mut point = if original.camera == camera {
                    original
                } else {
                    let context = archive
                        .comparison_clips_for(&cam, original.at, &wanted, active)
                        .and_then(|clips| Point::other(camera, original.at, &wanted, clips));
                    let mut point = match context {
                        Ok(point) => point,
                        Err(error) => {
                            // A failed context query alone is not proof of
                            // retirement. Check the exact discovery again.
                            if active()
                                && archive.open_clip_active(&wanted, active).is_err()
                                && active()
                            {
                                return Ok(Opened::Unavailable);
                            }
                            return Err(error);
                        }
                    };
                    point.offset = original.relative_to(wanted.start);
                    point
                };
                ensure!(active(), "Comparison canceled");
                let file = match archive.open_clip_active(&point.clips[point.index], active) {
                    Ok(file) => file,
                    Err(_) if active() => return Ok(Opened::Unavailable),
                    Err(error) => return Err(error),
                };
                let file = PlaybackFile::inspect(file);
                // Only a stepped pin justifies reading timestamps here. A
                // different camera may have a different frame cadence.
                if match_frame {
                    let clip = &point.clips[point.index];
                    if let Some(offset) =
                        frames::near_frame(file.file(), point.offset, clip.end - clip.start, active)
                    {
                        point.offset = offset;
                        point.exact = true;
                    }
                    ensure!(active(), "Comparison canceled");
                }
                Ok(Opened::Ready(point, file))
            },
            move |result| {
                if let Some(review) = weak.upgrade() {
                    review.accept_point(camera, result);
                }
            },
        );
    }

    fn accept_point(&self, camera: usize, result: Option<Opened>) {
        {
            let mut session = self.compare.session.borrow_mut();
            let Some(session) = session.as_mut() else {
                return;
            };
            if session.pending != Some(camera) {
                return;
            }
            session.pending = None;
            if matches!(result, Some(Opened::Unavailable)) {
                session.choices[camera] = None;
            }
        }
        let message = match result {
            Some(Opened::Ready(point, file)) => {
                self.show_point(point, Some(file));
                None
            }
            Some(Opened::Unavailable) => Some("Clip unavailable. Refresh."),
            // Pool pressure and deadlines do not invalidate discovery.
            None => Some("Could not check recording. Try again."),
        };
        self.compare.paint(Picture::current(self), message);
        if message.is_none() {
            // Keyboard navigation may have reached a camera below the fold.
            self.compare.cameras[camera].0.grab_focus();
        }
    }

    fn show_point(&self, point: Point, file: Option<PlaybackFile>) {
        let comparison = self.comparing();
        let offset = point.offset;
        let elapsed = point.relative_to(point.clips[0].start);
        // Going back without leaving the original camera needs no disk read.
        let reuse = {
            let p = self.player.borrow();
            Arc::ptr_eq(&point.clips, &p.clips)
                && p.active == point.index
                && p.zoom == point.zoom
                && p.feed
                    .as_ref()
                    .is_some_and(|feed| file.as_ref().is_none_or(|input| feed.can_reopen(input)))
                && !p.finished
        };
        if !reuse {
            self.reset_playback();
        }
        if comparison {
            let alternate = self.compare.alternate(point.camera);
            let context = if alternate {
                "Nearby clips"
            } else {
                "Original result"
            };
            self.name.set_text(&format!(
                "{}    /    {context}",
                self.cfg.camera[point.camera].name
            ));
            self.save.set_tooltip_text(Some(if alternate {
                "Save only this camera’s clips on the timeline, in full. Includes neighboring clips within 30 seconds of the pinned time.  (Ctrl+S)"
            } else {
                SAVE_RESULT
            }));
            self.timeline.pin(&point.clips, point.at);
        } else if let Some(selected) = self.selected() {
            self.describe(&selected, &point.clips);
        }
        self.scale.set_sensitive(true);
        self.scale.set_value(elapsed);
        self.event_bar.position(point.at);
        self.time.set_text(&format!(
            "{}  /  {}",
            stamp(elapsed),
            stamp(self.timeline.duration())
        ));
        self.play.set_sensitive(true);
        self.play.set_image(Some(&icon("play", 17)));
        self.clip_list.set(ClipList::Ready);
        let mut p = self.player.borrow_mut();
        p.paused = true;
        if reuse {
            p.queue_seek(Some(offset), false);
            if let Some(feed) = &p.feed {
                let _ = feed.pipeline.set_state(gst::State::Paused);
            }
        } else {
            p.camera = point.camera;
            p.zoom = point.zoom;
            p.clips = point.clips;
            drop(p);
            if file.is_some() {
                self.start_clip(point.index, offset, file);
            } else {
                self.show_clip(point.index, offset);
            }
        }
        self.frames
            .restore(point.exact.then_some(offset), point.marker);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rusqlite::Connection;
    use std::{fs, path::Path};

    fn midnight() -> i64 {
        glib::DateTime::from_local(2025, 1, 15, 0, 0, 0.)
            .unwrap()
            .to_unix()
    }

    fn fixture(dir: &Path) -> Result<(Config, Archive)> {
        let mut cfg = Config::load(Path::new("cameras.example.toml"))?;
        cfg.recordings = Some(dir.to_owned());
        cfg.archive_db = Some(dir.join("index.db"));
        let db = Connection::open(dir.join("index.db"))?;
        db.execute_batch(
            "CREATE TABLE event(id,camera,label,start_time,end_time);
             INSERT INTO event VALUES ('gate-event','gate','person',86399,86401);
             CREATE TABLE recordings(camera,path,start_time REAL,end_time REAL);
             INSERT INTO recordings VALUES
                ('gate','gate.mp4',86396,86402),
                ('garage','before.mp4',86382,86385),
                ('garage','left.mp4',86390,86400.125),
                ('garage','right.mp4',86400.125,86410),
                ('garage','nested.mp4',86401,86403),
                ('garage','next.mp4',86410.25,86416),
                ('garage','after.mp4',86418,86425);",
        )?;
        let shift = midnight() - 86400;
        db.execute(
            "UPDATE event SET start_time=start_time+?1,end_time=end_time+?1",
            [shift],
        )?;
        db.execute(
            "UPDATE recordings SET start_time=start_time+?1,end_time=end_time+?1",
            [shift],
        )?;
        for name in ["gate", "before", "left", "right", "nested", "next", "after"] {
            fs::write(dir.join(format!("{name}.mp4")), name)?;
        }
        // The selected hour ends at local midnight and only camera 1 has
        // a detection. Camera 2 has footage on both sides of midnight.
        let archive = Archive::desktop_filtered(
            &cfg,
            false,
            false,
            Some(0),
            &DesktopFilter {
                label: Some("person".into()),
                day: Some("2025-01-14".into()),
                hour: Some(23),
            },
        )?;
        assert_eq!(archive.events.len(), 1);
        assert_eq!(archive.events[0].camera, 0);
        Ok((cfg, archive))
    }

    fn private_comparison(dir: &Path) -> Result<(gtk::Window, Rc<Review>)> {
        gtk::init()?;
        gst::init()?;
        let (mut cfg, archive) = fixture(dir)?;
        cfg.camera[0].codec = "h264".into();
        std::io::copy(
            &mut frames::fixture()?,
            &mut fs::File::create(dir.join("gate.mp4"))?,
        )?;
        let at = midnight() as f64 - 3.;
        let choices = cfg
            .camera
            .iter()
            .map(|cam| archive.verified_clip_at(cam, at, || true))
            .collect::<Result<Vec<_>>>()?;
        let gate = choices[0].as_ref().unwrap();
        let original = Point::other(0, at, gate, vec![gate.clone()])?;
        let window = gtk::Window::new(gtk::WindowType::Toplevel);
        let copies = Copies::new(&window, dir.join("test.toml"));
        let review = Review::new(Rc::new(cfg), Some(archive), false, copies);
        window.add(&review.view);
        window.show_all();
        review.open.set(true);
        review.compare.show(original, None);
        review.accept_choices(Some(choices));
        Ok((window, review))
    }

    fn wait_until(ready: impl Fn() -> bool) -> Result<()> {
        use std::time::Duration;
        glib::MainContext::default().block_on(async {
            glib::future_with_timeout(Duration::from_secs(4), async {
                while !ready() {
                    glib::timeout_future(Duration::from_millis(10)).await;
                }
            })
            .await
        })?;
        Ok(())
    }

    #[test]
    #[ignore = "requires a disposable GTK display and isolated generated playback"]
    fn comparison_busy_readers_do_not_erase_the_verified_choice() -> Result<()> {
        use std::{sync::mpsc, time::Duration};
        let dir = tempfile::tempdir()?;
        let (_window, review) = private_comparison(dir.path())?;
        let mut holds = Vec::new();
        for _ in 0..2 {
            let (started, entered) = mpsc::channel();
            let (release, hold) = mpsc::channel();
            holds.push(release);
            review.compare.reader.request_private(
                review.archive.borrow().as_ref().unwrap(),
                &review.cfg,
                Duration::from_secs(10),
                move |_, _| {
                    started.send(())?;
                    hold.recv_timeout(Duration::from_secs(8))?;
                    Ok(())
                },
                |_| {},
            );
            wait_until(|| entered.try_recv().is_ok())?;
        }
        review.compare_camera(1);
        wait_until(|| !review.compare.switching())?;
        assert!(review.compare.cameras[1].0.is_sensitive());
        assert!(review.compare.session.borrow().as_ref().unwrap().choices[1].is_some());
        drop(holds);
        review.leave();
        Ok(())
    }

    #[test]
    #[ignore = "requires a disposable GTK display and isolated generated playback"]
    fn failed_comparison_decoder_keeps_other_cameras_available() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let (_window, review) = private_comparison(dir.path())?;
        let (retry, state) = &review.compare.cameras[1];
        review.compare_camera(1);
        assert_eq!(state.text().as_str(), "Opening…");
        wait_until(|| {
            review.tick();
            review.player.borrow().camera == 1 && review.clip_list.get() == ClipList::Unavailable
        })?;
        review.tick();
        assert_eq!(state.text().as_str(), "Failed");
        assert!(retry.is_sensitive());
        assert!(review.compare.cameras[0].0.is_sensitive());
        review.compare_camera(0);
        wait_until(|| {
            review.tick();
            review.player.borrow().camera == 0
                && review
                    .player
                    .borrow()
                    .feed
                    .as_ref()
                    .and_then(Feed::displayed_time)
                    .is_some()
                // The first draw can arrive before the pending seek and
                // decoder state have settled. The sidebar updates on tick.
                && review.compare.cameras[0].1.text().as_str() == "Original"
        })?;
        assert!(Picture::current(&review) == (0, Picture::Ready));
        fs::remove_file(dir.path().join("left.mp4"))?;
        review.compare_camera(1);
        wait_until(|| !review.compare.switching())?;
        assert!(!retry.is_sensitive());
        assert_eq!(state.text().as_str(), "No clip");
        assert_eq!(review.player.borrow().camera, 0);
        review.leave();
        Ok(())
    }

    #[test]
    #[ignore = "requires a private GTK display for simulated keyboard events"]
    fn archive_dialogs_mirror_the_screen_control_and_keep_the_modal_open() -> Result<()> {
        fn control(widget: gtk::Widget) -> Option<Button> {
            if let Some(button) = widget.downcast_ref::<Button>() {
                return (button.label().as_deref() == Some("Full screen")).then(|| button.clone());
            }
            widget
                .downcast_ref::<gtk::Container>()?
                .children()
                .into_iter()
                .find_map(control)
        }
        let dir = tempfile::tempdir()?;
        let (window, review) = private_comparison(dir.path())?;
        let full = Button::with_label("Full screen");
        full.connect_clicked(|button| {
            button.set_label(if button.label().as_deref() == Some("Full screen") {
                "Exit full screen  ·  F11"
            } else {
                "Full screen"
            });
        });
        review.bind_fullscreen(&full);
        for day in [true, false] {
            if day {
                review.show_day();
            } else {
                review.jump_to_time();
            }
            let dialog = gtk::Window::list_toplevels()
                .into_iter()
                .filter_map(|w| w.downcast::<gtk::Window>().ok())
                .find(|w| w.is_visible() && w.transient_for().as_ref() == Some(&window))
                .context("Missing archive dialog")?;
            let mirror = control(dialog.clone().upcast()).context("No full-screen control")?;
            mirror.emit_clicked();
            assert_eq!(mirror.label().as_deref(), Some("Exit full screen  ·  F11"));
            assert!(dialog.is_visible());
            assert!(gtk::accel_groups_activate(
                &dialog,
                *gdk::keys::constants::F11,
                gdk::ModifierType::empty()
            ));
            wait_until(|| full.label().as_deref() == Some("Full screen")).context("Dialog F11")?;
            assert_eq!(mirror.label(), full.label());
            assert!(dialog.is_visible());
            review.compare.discard();
        }
        review.leave();
        Ok(())
    }

    #[test]
    fn absolute_playhead_handles_subseconds_and_exclusive_ends() {
        let epoch = 1_800_000_000.;
        assert_eq!(epoch + 0.999999900, epoch + 1.);
        assert!(lookup_time(epoch, 0.999999900) < epoch + 1.);
        assert_eq!(lookup_time(epoch, 1.), epoch + 1.);
        assert_eq!(lookup_time(epoch, 1.000000100), epoch + 1.);
        let start = 1_800_000_000.125;
        assert_eq!(bounded_offset(start, start + 2., 0.6), Some(0.6));
        assert_eq!(bounded_offset(start, start + 2., -1.), Some(0.));
        assert!(bounded_offset(start, start + 2., 2.).unwrap() < 2.);
        assert_eq!(bounded_offset(start, start + 0.0005, 1.), Some(0.));
        assert_eq!(bounded_offset(start, start, 0.), None);
        assert_eq!(bounded_offset(start, start + 1., f64::NAN), None);
    }

    #[test]
    fn camera_without_a_detection_covers_midnight_and_a_fractional_cut() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let (cfg, archive) = fixture(dir.path())?;
        let camera = lookup_camera(&cfg.camera[1]);
        assert!(camera.url.is_empty());
        for (delta, index, offset) in [
            (-0.25, 0, 9.75),
            (0., 0, 10.),
            (0.124, 0, 10.124),
            (0.125, 1, 0.),
            (0.126, 1, 0.001),
            (10.25, 3, 0.),
        ] {
            let at = midnight() as f64 + delta;
            let wanted = archive.clip_at(&camera, at, || true)?.unwrap();
            let context = archive.comparison_clips(&camera, at, || true)?;
            let point = Point::other(1, at, &wanted, context)?;
            assert_eq!(point.clips.len(), 4);
            assert_eq!(point.index, index);
            assert!((point.offset - offset).abs() < 1e-6);
            assert_eq!(point.clips[point.index].start + point.offset, at);
            archive.open_clip(&point.clips[point.index])?;
        }
        // A short gap within an event is still a gap at the playhead.
        let gap = midnight() as f64 + 10.125;
        assert!(archive.clip_at(&camera, gap, || true)?.is_none());
        let left = archive.clip_at(&camera, gap - 1., || true)?.unwrap();
        let context = archive.comparison_clips(&camera, gap, || true)?;
        assert!(Point::other(1, gap, &left, context).is_err());
        Ok(())
    }

    #[test]
    fn changed_clip_cannot_redirect_a_pending_comparison_to_another_recording() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let (cfg, archive) = fixture(dir.path())?;
        let camera = &cfg.camera[1];
        let at = midnight() as f64 + 2.;
        let expected = archive.clip_at(camera, at, || true)?.unwrap();
        let pin = Point::other(
            1,
            at,
            &expected,
            archive.comparison_clips(camera, at, || true)?,
        )?;
        assert!(pin.reopenable(&archive).is_some());
        let path = dir.path().join("nested.mp4");
        fs::remove_file(&path)?;
        assert!(pin.reopenable(&archive).is_none());
        assert!(archive.clip_at(camera, at, || true)?.is_some());
        let context = || archive.comparison_clips(camera, at, || true);
        assert!(Point::other(1, at, &expected, context()?).is_err());
        fs::write(&path, "replacement file")?;
        assert!(Point::other(1, at, &expected, context()?).is_err());
        assert!(archive.open_clip(&expected).is_err());
        Ok(())
    }

    #[test]
    fn navigation_skips_gaps_and_follows_an_earlier_recording_after_an_overlap() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let (cfg, archive) = fixture(dir.path())?;
        let camera = &cfg.camera[1];
        let at = midnight() as f64 + 2.;
        let clip = archive.clip_at(camera, at, || true)?.unwrap();
        let point = Point::other(1, at, &clip, archive.comparison_clips(camera, at, || true)?)?;
        assert_eq!(point.index, 2);
        let mut player = Playback {
            clips: point.clips.clone(),
            camera: 1,
            active: point.index,
            feed: None,
            zoom: Zoom::default(),
            seek: None,
            trim_seek: false,
            advancing: false,
            paused: true,
            finished: false,
        };
        player.queue_seek(Some(0.25), true);
        assert_eq!(playhead_offset(&player, 0.), Some(0.25));
        assert_eq!(player.take_seek(), Some((0.25, true)));
        player.queue_seek(Some(0.25), true);
        player.queue_seek(Some(0.5), false);
        assert_eq!(player.take_seek(), Some((0.5, false)));
        assert_eq!(player.next_clip(true), Some((1, 2.875)));
        player.active = 1;
        assert_eq!(player.next_clip(true), Some((3, 0.)));
        player.active = 3;
        assert_eq!(player.next_clip(true), None);

        let mut session = Session {
            original: point,
            previous: None,
            choices: Vec::new(),
            pending: None,
            failed: false,
        };
        assert_eq!(session.step(1, 1), None);
        session.choices = vec![
            None,
            Some(clip.clone()),
            None,
            Some(clip.clone()),
            Some(clip),
        ];
        assert_eq!(session.step(1, 1), Some(3));
        assert_eq!(session.step(1, -1), Some(4));
        session.pending = Some(4);
        assert_eq!(session.step(1, -1), Some(3));
        assert_eq!(session.step(1, 1), Some(1));
        Ok(())
    }
}
