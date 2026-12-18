mod thumbnails;
use crate::{model::*, video::*, widgets::*};
use gst::prelude::*;
use gtk::{prelude::*, Box as BoxUi, Button, ComboBoxText, Label, ListBox, Orientation, Scale};
use std::{
    cell::{Cell, RefCell},
    fs::File,
    rc::Rc,
    sync::Arc,
    time::{Duration, Instant},
};
pub(crate) use thumbnails::Thumbnails;

const PAGE: usize = 50;

fn local(t: i64, format: &str) -> String {
    in_zone(t, format, &glib::TimeZone::local())
}

fn in_zone(t: i64, format: &str, zone: &glib::TimeZone) -> String {
    glib::DateTime::from_unix_utc(t)
        .and_then(|d| d.to_timezone(zone))
        .and_then(|local| local.format(format))
        .map(|s| s.to_string())
        .unwrap_or_default()
}
fn title(s: &str) -> String {
    let mut parts = s.chars();
    match parts.next() {
        Some(c) => format!("{}{}", c.to_uppercase(), parts.as_str()),
        None => String::new(),
    }
}
fn stamp(t: f64) -> String {
    let sec = t.max(0.) as i64;
    format!("{:02}:{:02}", sec / 60, sec % 60)
}

// Never hold up GTK while hashing an uncached clip. Each selection owns
// its reply channel. Canceling a pending task drops even an already queued
// reply, and signals the worker to stop between checksum blocks.
struct ClipReader {
    slots: Arc<tokio::sync::Semaphore>,
    task: RefCell<Option<glib::JoinHandle<()>>>,
}

impl ClipReader {
    fn new() -> Self {
        Self {
            slots: Arc::new(tokio::sync::Semaphore::new(2)),
            task: RefCell::new(None),
        }
    }

    fn cancel(&self) {
        if let Some(task) = self.task.take() {
            task.abort();
        }
    }

    fn request(
        &self,
        read: impl FnOnce(Arc<dyn Fn() -> bool + Send + Sync>) -> anyhow::Result<File> + Send + 'static,
        done: impl FnOnce(Option<File>) + 'static,
    ) {
        self.cancel();
        let slots = self.slots.clone();
        let timeout = Duration::from_secs(10);
        let deadline = Instant::now() + timeout;
        let task = glib::MainContext::ref_thread_default().spawn_local(async move {
            let wait = async move {
                // At most two outstanding reads, even during rapid scrubbing.
                let slot = slots.acquire_owned().await.ok()?;
                let (reply, result) = tokio::sync::oneshot::channel();
                let interest = Arc::new(());
                let pending = Arc::downgrade(&interest);
                std::thread::Builder::new()
                    .name("recording-check".into())
                    .spawn(move || {
                        let active =
                            move || pending.strong_count() > 0 && Instant::now() < deadline;
                        if active() {
                            let file = read(Arc::new(active)).ok();
                            drop(slot);
                            let _ = reply.send(file);
                        }
                    })
                    .ok()?;
                let file = result.await.ok().flatten();
                drop(interest);
                file
            };
            let remaining = deadline.saturating_duration_since(Instant::now());
            let file = glib::future_with_timeout(remaining, wait)
                .await
                .ok()
                .flatten();
            done(file.filter(|_| Instant::now() < deadline));
        });
        self.task.replace(Some(task));
    }
}

impl Drop for ClipReader {
    fn drop(&mut self) {
        self.cancel();
    }
}

// Clips are ordered by start, with longer clips first at a tie. The last
// row can end inside an earlier clip. Use the same endpoint for the scale,
// the clock and a seek to the far right.
fn playback_tail(ends: impl Iterator<Item = f64>) -> Option<usize> {
    ends.enumerate()
        .max_by(|(_, a), (_, b)| a.total_cmp(b))
        .map(|(i, _)| i)
}

// Imported timestamps can outlast the media. Bound forward playback
// without changing the catalog times used to verify a clip on reopen.
fn next_forward(
    mut intervals: impl Iterator<Item = (f64, f64)>,
    active: usize,
    span: Option<f64>,
) -> Option<(usize, f64)> {
    let (start, end) = intervals.nth(active)?;
    let cut = span.map_or(end, |seconds| end.min(start + seconds));
    let (delta, offset) = next_unseen(intervals, cut)?;
    Some((active + 1 + delta, offset))
}

fn next_unseen(
    intervals: impl Iterator<Item = (f64, f64)>,
    covered_to: f64,
) -> Option<(usize, f64)> {
    intervals.enumerate().find_map(|(i, (start, end))| {
        (end > covered_to).then_some((i, (covered_to - start).max(0.)))
    })
}

// Preroll without playing the overlap while the first seek is pending.
fn playback_state(paused: bool, seek: Option<f64>) -> gst::State {
    if paused || seek.is_some() {
        gst::State::Paused
    } else {
        gst::State::Playing
    }
}

struct Playback {
    clips: Vec<Clip>,
    tail: usize,
    camera: usize,
    active: usize,
    feed: Option<Feed>,
    seek: Option<f64>,
    paused: bool,
    finished: bool,
}
pub struct Review {
    weak: std::rc::Weak<Self>,
    reader: ClipReader,
    thumbnails: Option<Thumbnails>,
    pub view: BoxUi,
    archive: RefCell<Option<Archive>>,
    footage: bool,
    cfg: Rc<Config>,
    holder: BoxUi,
    play: Button,
    name: Label,
    time: Label,
    scale: Scale,
    count: Label,
    list: ListBox,
    which: ComboBoxText,
    kind: ComboBoxText,
    source: ComboBoxText,
    days: ComboBoxText,
    hours: ComboBoxText,
    updating: Cell<bool>,
    pager: BoxUi,
    newer: Button,
    older: Button,
    range: Label,
    offset: Cell<usize>,
    visible: RefCell<Vec<usize>>,
    player: RefCell<Playback>,
    pub open: Cell<bool>,
}
impl Review {
    pub fn new(
        cfg: Rc<Config>,
        archive: Option<Archive>,
        thumbnails: Option<Thumbnails>,
        footage: bool,
    ) -> Rc<Self> {
        let view = row(0);
        let side = col(0);
        class(&side, "side");
        side.set_width_request(318);
        let head = col(12);
        class(&head, "sidebar-head");
        let line = row(6);
        line.add(&label(
            if footage { "Recordings" } else { "Events" },
            "heading",
        ));
        spacer(&line);
        let count = label("", "dim");
        line.add(&count);
        head.add(&line);
        let which = ComboBoxText::new();
        which.append_text("All cameras");
        for cam in &cfg.camera {
            which.append_text(&cam.name);
        }
        which.set_active(Some(0));
        let kind = ComboBoxText::new();
        kind.append_text("All types");
        if let Some(a) = &archive {
            for k in a
                .events
                .iter()
                .map(|e| &e.label)
                .collect::<std::collections::BTreeSet<_>>()
            {
                kind.append(Some(k), &title(k));
            }
        }
        kind.set_active(Some(0));
        let filters = row(5);
        filters.pack_start(&which, true, true, 0);
        if !footage {
            filters.pack_start(&kind, true, true, 0);
        }
        head.add(&filters);
        let source = ComboBoxText::new();
        source.set_no_show_all(true);
        if footage {
            head.add(&source);
        }
        let days = ComboBoxText::new();
        let hours = ComboBoxText::new();
        hours.append_text("All hours");
        for hour in 0..24 {
            hours.append(Some(&format!("{hour:02}")), &format!("{hour:02}:00"));
        }
        hours.set_active(Some(0));
        let when = row(5);
        when.pack_start(&days, true, true, 0);
        when.pack_start(&hours, true, true, 0);
        head.add(&when);
        side.add(&head);
        let scroll = gtk::ScrolledWindow::new(gtk::Adjustment::NONE, gtk::Adjustment::NONE);
        scroll.set_policy(gtk::PolicyType::Never, gtk::PolicyType::Automatic);
        let list = ListBox::new();
        list.set_selection_mode(gtk::SelectionMode::Single);
        scroll.add(&list);
        side.pack_start(&scroll, true, true, 0);
        let pager = row(4);
        class(&pager, "pager");
        let newer = button("left", "", "Newer results");
        let older = button("right", "", "Older results");
        let range = label("", "dim");
        pager.add(&newer);
        pager.pack_start(&range, true, true, 0);
        pager.add(&older);
        side.add(&pager);
        view.add(&side);
        let stage = col(0);
        view.pack_start(&stage, true, true, 0);
        let holder = col(0);
        class(&holder, "tile");
        let overlay = gtk::Overlay::new();
        let base = col(0);
        class(&base, "tile");
        overlay.add(&base);
        overlay.add_overlay(&holder);
        stage.pack_start(&overlay, true, true, 0);
        let bar = col(9);
        class(&bar, "playbar");
        stage.add(&bar);
        let line = row(10);
        let prev = button("left", "", "Previous result");
        let play = button("play", "", "Play or pause  (Space)");
        class(&play, "outline");
        let next = button("right", "", "Next result");
        for b in [&prev, &play, &next] {
            line.add(b);
        }
        let name = label("Choose an event", "evtitle");
        let time = label("", "clock");
        line.add(&name);
        spacer(&line);
        line.add(&time);
        let scale = Scale::with_range(Orientation::Horizontal, 0., 1., 0.1);
        scale.set_draw_value(false);
        scale.set_can_focus(false);
        bar.add(&scale);
        bar.add(&line);
        let r = Rc::new_cyclic(|weak| Self {
            weak: weak.clone(),
            reader: ClipReader::new(),
            thumbnails,
            view,
            archive: RefCell::new(archive),
            footage,
            cfg,
            holder,
            play,
            name,
            time,
            scale,
            count,
            list,
            which,
            kind,
            source,
            days,
            hours,
            updating: Cell::new(false),
            pager,
            newer,
            older,
            range,
            offset: Cell::new(0),
            visible: RefCell::new(Vec::new()),
            open: Cell::new(false),
            player: RefCell::new(Playback {
                clips: vec![],
                tail: 0,
                camera: 0,
                active: 0,
                feed: None,
                seek: None,
                paused: true,
                finished: false,
            }),
        });
        r.update_days();
        let weak = Rc::downgrade(&r);
        r.source.connect_changed(move |_| {
            if let Some(r) = weak.upgrade() {
                if !r.updating.get() {
                    r.load_library();
                }
            }
        });
        for filter in [&r.which, &r.kind, &r.days, &r.hours] {
            let weak = Rc::downgrade(&r);
            filter.connect_changed(move |_| {
                if let Some(r) = weak.upgrade() {
                    if !r.updating.get() {
                        r.populate();
                    }
                }
            });
        }
        let weak = Rc::downgrade(&r);
        r.list.connect_row_selected(move |_, item| {
            if let (Some(r), Some(row)) = (weak.upgrade(), item) {
                let index = r
                    .visible
                    .borrow()
                    .get(r.offset.get() + row.index() as usize)
                    .copied();
                if let Some(i) = index {
                    r.select(i);
                }
            }
        });
        for (b, forward) in [(&r.newer, false), (&r.older, true)] {
            let weak = Rc::downgrade(&r);
            b.connect_clicked(move |_| {
                if let Some(r) = weak.upgrade() {
                    let first = r.offset.get();
                    r.page(
                        if forward {
                            first + PAGE
                        } else {
                            first.saturating_sub(PAGE)
                        },
                        0,
                    );
                }
            });
        }
        let weak = Rc::downgrade(&r);
        r.play.connect_clicked(move |_| {
            if let Some(r) = weak.upgrade() {
                r.toggle();
            }
        });
        for (b, delta) in [(prev, -1), (next, 1)] {
            let weak = Rc::downgrade(&r);
            b.connect_clicked(move |_| {
                if let Some(r) = weak.upgrade() {
                    r.step(delta);
                }
            });
        }
        let weak = Rc::downgrade(&r);
        r.scale.connect_change_value(move |_, _, value| {
            if let Some(r) = weak.upgrade() {
                r.scrub(value);
            }
            glib::Propagation::Stop
        });
        r
    }
    pub fn step(&self, d: i32) {
        let n = self.list.selected_row().map(|row| row.index()).unwrap_or(0);
        if let Some(next) = self.list.row_at_index(n + d) {
            self.list.select_row(Some(&next));
            next.grab_focus();
        } else if d > 0 && self.offset.get() + PAGE < self.visible.borrow().len() {
            self.page(self.offset.get() + PAGE, 0);
        } else if d < 0 && self.offset.get() > 0 {
            self.page(self.offset.get() - PAGE, PAGE - 1);
        }
    }
    fn update_days(&self) {
        self.updating.set(true);
        let day = self.days.active_id();
        self.days.remove_all();
        self.days.append_text("All dates");
        if let Some(a) = self.archive.borrow().as_ref() {
            let mut last = String::new();
            for event in &a.events {
                let id = local(event.start, "%Y-%m-%d");
                if id != last {
                    self.days
                        .append(Some(&id), &local(event.start, "%b %-d, %Y"));
                    last = id;
                }
            }
        }
        self.days.set_active(Some(0));
        if day.is_some() {
            self.days.set_active_id(day.as_deref());
        }
        self.updating.set(false);
    }
    fn load_library(&self) {
        let native = self.source.active_id().as_deref() == Some("native");
        self.archive
            .replace(Archive::footage(&self.cfg, native).ok());
        self.update_days();
        self.populate();
    }
    fn populate(&self) {
        let db = self.archive.borrow();
        let which = self.which.active().unwrap_or(0) as usize;
        let kind = self.kind.active_id();
        let day = self.days.active_id();
        let hour = self.hours.active_id();
        let mut visible = vec![];
        for (n, e) in db.iter().flat_map(|a| &a.events).enumerate() {
            if which > 0 && e.camera + 1 != which
                || kind.as_ref().is_some_and(|k| k.as_str() != e.label)
                || day
                    .as_ref()
                    .is_some_and(|d| d.as_str() != local(e.start, "%Y-%m-%d"))
                || hour
                    .as_ref()
                    .is_some_and(|h| h.as_str() != local(e.start, "%H"))
            {
                continue;
            }
            visible.push(n);
        }
        self.count.set_text(&visible.len().to_string());
        self.visible.replace(visible);
        self.page(0, 0);
    }
    fn page(&self, first: usize, selected: usize) {
        for w in self.list.children() {
            self.list.remove(&w);
        }
        self.offset.set(first);
        let visible = self.visible.borrow();
        let count = visible.len();
        let end = (first + PAGE).min(count);
        self.pager.set_visible(count > PAGE);
        self.newer.set_sensitive(first > 0);
        self.older.set_sensitive(end < count);
        self.range
            .set_text(&format!("{} – {} of {}", first + 1, end, count));
        let db = self.archive.borrow();
        let Some(a) = db.as_ref() else {
            self.blank(if self.footage {
                "No footage indexed"
            } else {
                "No event archive configured"
            });
            return;
        };
        let mut pictures = Vec::new();
        for &n in visible.iter().skip(first).take(PAGE) {
            let e = &a.events[n];
            let group = row(12);
            if let (Some(_), Some(path)) = (&self.thumbnails, &e.thumbnail) {
                let image = gtk::Image::new();
                image.set_no_show_all(true);
                group.add(&image);
                pictures.push((path.clone(), image));
            }
            let item = col(5);
            item.set_valign(gtk::Align::Center);
            group.pack_start(&item, true, true, 0);
            let top = row(8);
            let heading = if self.footage {
                self.cfg.camera[e.camera].name.clone()
            } else {
                title(&e.label)
            };
            top.add(&label(&heading, "evtitle"));
            spacer(&top);
            top.add(&label(&local(e.start, "%H:%M:%S"), "clock"));
            item.add(&top);
            let sub = row(6);
            let subtitle = if self.footage {
                stamp((e.end - e.start) as f64)
            } else {
                self.cfg.camera[e.camera].name.clone()
            };
            sub.add(&label(&subtitle, "dim"));
            spacer(&sub);
            sub.add(&label(&local(e.start, "%b %-d"), "dim"));
            item.add(&sub);
            self.list.add(&group);
        }
        self.list.show_all();
        if let Some(thumbnails) = &self.thumbnails {
            thumbnails.show(pictures);
        }
        if let Some(r) = self.list.row_at_index(selected as i32) {
            self.list.select_row(Some(&r));
            r.grab_focus();
            if selected == 0 {
                if let Some(scroll) = self.list.adjustment() {
                    scroll.set_value(0.);
                }
            }
        } else {
            self.blank("No matching results");
        }
    }
    pub fn enter(&self) {
        if self.open.replace(true) {
            return;
        }
        if self.footage {
            self.updating.set(true);
            let chosen = self.source.active_id();
            self.source.remove_all();
            let native = self
                .cfg
                .store
                .as_ref()
                .is_some_and(|p| p.join("index.db").is_file());
            let imported = self.cfg.archive_db.is_some() && self.cfg.recordings.is_some();
            if native {
                self.source.append(Some("native"), "Kestrel");
            }
            if imported {
                self.source.append(Some("import"), "Frigate archive");
            }
            self.source.set_visible(native && imported);
            self.source.set_active(Some(0));
            if chosen.is_some() {
                self.source.set_active_id(chosen.as_deref());
            }
            self.updating.set(false);
            self.load_library();
        } else if let Some(r) = self.list.selected_row() {
            self.select(self.visible.borrow()[self.offset.get() + r.index() as usize]);
        } else {
            self.populate();
        }
    }
    pub fn leave(&self) {
        self.open.set(false);
        self.clear();
    }
    fn clear(&self) {
        self.reader.cancel();
        self.player.borrow_mut().feed = None;
        for w in self.holder.children() {
            self.holder.remove(&w);
        }
    }
    fn blank(&self, reason: &str) {
        self.clear();
        self.player.borrow_mut().clips.clear();
        self.name.set_text(reason);
        self.time.set_text("");
        self.scale.set_value(0.);
        let w = placeholder(reason, "Choose another result or adjust the filters");
        self.holder.pack_start(&w, true, true, 0);
        w.show_all();
        self.play.set_sensitive(false);
    }
    fn select(&self, n: usize) {
        let db = self.archive.borrow();
        let Some(a) = db.as_ref() else { return };
        let e = &a.events[n];
        let cam = &self.cfg.camera[e.camera];
        let clips = if self.footage {
            a.group(cam, e)
        } else {
            a.clips(cam, e.start - 5, e.end.max(e.start + 5) + 5)
        }
        .unwrap_or_default();
        let Some(tail) = playback_tail(clips.iter().map(|clip| clip.end)) else {
            self.blank("Recording unavailable");
            return;
        };
        self.name.set_text(&format!(
            "{}    /    {}    /    {}",
            cam.name,
            title(&e.label),
            local(e.start, "%b %-d, %Y   %H:%M:%S")
        ));
        let to = clips[tail].end - clips[0].start;
        self.scale.set_range(0., to.max(1.));
        self.scale.clear_marks();
        self.scale.add_mark(
            (e.start as f64 - clips[0].start).max(0.),
            gtk::PositionType::Bottom,
            None,
        );
        self.scale.set_value(0.);
        {
            let mut p = self.player.borrow_mut();
            p.clips = clips;
            p.tail = tail;
            p.camera = e.camera;
            p.paused = false;
        }
        self.play.set_sensitive(true);
        let (index, offset) = {
            let p = self.player.borrow();
            let desired = if self.footage { e.start } else { e.start - 3 } as f64;
            let index = p.clips.iter().position(|c| c.end > desired).unwrap_or(0);
            (index, (desired - p.clips[index].start).max(0.))
        };
        self.show_clip(index, offset);
    }
    fn show_clip(&self, i: usize, offset: f64) {
        self.clear();
        let Some(identity) = self.archive.borrow().as_ref().map(Archive::identity) else {
            self.blank("Cannot open video");
            return;
        };
        let clip = {
            let mut p = self.player.borrow_mut();
            p.active = i;
            p.finished = false;
            p.seek = Some(offset);
            p.clips[i].clone()
        };
        let mut cfg = (*self.cfg).clone();
        cfg.username.clear();
        cfg.password.clear();
        cfg.camera.clear();
        self.time.set_text("Checking recording…");
        let weak = self.weak.clone();
        self.reader.request(
            move |active| {
                let mut archive = identity.reopen_desktop(&cfg)?;
                archive.desktop_read(move || !active(), |db| db.open_clip(&clip))
            },
            move |file| {
                if let Some(review) = weak.upgrade() {
                    review.start_clip(file);
                }
            },
        );
    }

    fn start_clip(&self, file: Option<File>) {
        let mut p = self.player.borrow_mut();
        let Some(f) = file.and_then(|file| {
            Feed::new(&self.cfg, &self.cfg.camera[p.camera], Some(Rc::new(file))).ok()
        }) else {
            drop(p);
            self.blank("Cannot open video");
            return;
        };
        self.holder.pack_start(&f.widget, true, true, 0);
        f.widget.show();
        // Keep the latest seek and pause requested during verification.
        if p.seek == Some(0.) && !p.paused {
            p.seek = None;
        }
        if f.pipeline
            .set_state(playback_state(p.paused, p.seek))
            .is_err()
        {
            drop(p);
            self.blank("Playback failed");
            return;
        }
        self.time.set_text("");
        p.feed = Some(f);
        self.play
            .set_image(Some(&icon(if p.paused { "play" } else { "pause" }, 17)));
    }
    pub fn toggle(&self) {
        let mut p = self.player.borrow_mut();
        if p.finished && !p.clips.is_empty() {
            p.paused = false;
            drop(p);
            self.show_clip(0, 0.);
            return;
        }
        p.paused = !p.paused;
        if let Some(f) = &p.feed {
            let _ = f.pipeline.set_state(playback_state(p.paused, p.seek));
            self.play
                .set_image(Some(&icon(if p.paused { "play" } else { "pause" }, 17)));
        }
    }
    pub fn jump(&self, delta: f64) {
        self.scrub((self.scale.value() + delta).clamp(0., self.scale.adjustment().upper()));
    }
    fn scrub(&self, value: f64) {
        let mut p = self.player.borrow_mut();
        if p.clips.is_empty() {
            return;
        }
        let when = p.clips[0].start + value;
        let i = p.clips.iter().position(|c| c.end > when).unwrap_or(p.tail);
        let offset =
            (when - p.clips[i].start).clamp(0., (p.clips[i].end - p.clips[i].start - 0.1).max(0.));
        self.scale.set_value(value);
        if i == p.active && !p.finished {
            if p.seek.is_some() || p.feed.as_ref().is_some_and(Feed::waiting) {
                p.seek = Some(offset);
            } else if let Some(f) = &mut p.feed {
                f.seek(offset);
            }
        } else {
            drop(p);
            self.show_clip(i, offset);
        }
    }
    pub fn tick(&self) {
        if !self.open.get() {
            return;
        }
        let mut p = self.player.borrow_mut();
        if p.finished {
            return;
        }
        let Some(f) = p.feed.as_mut() else {
            return;
        };
        let mut health = f.check();
        // Short segments may already have reached EOS on the first tick.
        // Honor the latest pending seek before advancing or finishing.
        if matches!(health, Health::Running | Health::Ended) {
            let paused = p.paused;
            if let Some(target) = p.seek.take() {
                let feed = p.feed.as_mut().unwrap();
                if !feed.seek(target) {
                    drop(p);
                    self.blank("Cannot seek in this recording");
                    return;
                }
                if feed
                    .pipeline
                    .set_state(playback_state(paused, None))
                    .is_err()
                {
                    drop(p);
                    self.blank("Playback failed");
                    return;
                }
                health = Health::Running;
            }
        }
        match health {
            Health::Ended => {
                let intervals = p.clips.iter().map(|clip| (clip.start, clip.end));
                let span = p.feed.as_ref().and_then(Feed::ended_span);
                if let Some((i, offset)) = next_forward(intervals, p.active, span) {
                    drop(p);
                    self.show_clip(i, offset);
                } else {
                    p.finished = true;
                    self.play.set_image(Some(&icon("play", 17)));
                }
            }
            Health::Running => {
                let first = p.clips[0].start;
                let t = p.clips[p.active].start - first + p.feed.as_ref().unwrap().position();
                self.scale.set_value(t);
                self.time.set_text(&format!(
                    "{}  /  {}",
                    stamp(t),
                    stamp(p.clips[p.tail].end - first)
                ));
            }
            Health::Waiting => {}
            _ => {
                drop(p);
                self.blank("Playback failed");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::sync::oneshot;

    #[test]
    fn seek_range_ends_at_the_furthest_clip_even_with_tied_starts() {
        for (clips, expected) in [
            (vec![(100., 120.), (100., 102.)], (0, 20.)),
            (vec![(100., 110.), (108., 125.), (112., 115.)], (1, 25.)),
            (vec![(100., 110.), (115., 120.)], (1, 20.)),
        ] {
            let tail = playback_tail(clips.iter().map(|&(_, end)| end)).unwrap();
            assert_eq!((tail, clips[tail].1 - clips[0].0), expected);
        }
    }

    #[test]
    fn early_end_keeps_playable_overlaps() {
        let clips = [(90., 100.), (100., 120.), (105., 115.), (118., 125.)];
        let after = |span| next_forward(clips.into_iter(), 1, span);
        assert_eq!(after(Some(5.)), Some((2, 0.)));
        assert_eq!(after(Some(7.5)), Some((2, 2.5)));
        assert_eq!(after(Some(15.)), Some((3, 0.)));
        assert_eq!(after(Some(25.)), Some((3, 2.)));
        assert_eq!(after(None), Some((3, 2.)));
    }

    #[test]
    fn playback_ends_after_the_outer_clip() {
        let clips = [(100., 120.), (100., 102.), (115., 120.)];
        assert_eq!(next_forward(clips.into_iter(), 0, None), None);
    }

    #[test]
    fn playback_skips_covered_time_and_preserves_gaps() {
        let clips = [
            (1., 5.),
            (3., 6.5),
            (4., 5.),
            (6., 9.),
            (9., 10.),
            (14., 15.),
        ];
        let after = |index| next_forward(clips.into_iter(), index, None);
        assert_eq!(after(0), Some((1, 2.)));
        assert_eq!(after(1), Some((3, 0.5)));
        assert_eq!(after(3), Some((4, 0.)));
        assert_eq!(after(4), Some((5, 0.)));
        assert_eq!(after(5), None);
    }

    #[test]
    fn playback_waits_for_the_overlap_seek_before_running() -> anyhow::Result<()> {
        gst::init()?;
        let pipeline = gst::parse_launch("videotestsrc ! fakesink sync=true")?
            .downcast::<gst::Pipeline>()
            .unwrap();
        let wait = gst::ClockTime::from_seconds(3);
        let states = (|| -> anyhow::Result<_> {
            pipeline.set_state(playback_state(false, Some(0.5)))?;
            let (ready, before, _) = pipeline.state(wait);
            ready?;
            pipeline.seek_simple(
                gst::SeekFlags::FLUSH | gst::SeekFlags::ACCURATE,
                gst::ClockTime::from_mseconds(500),
            )?;
            pipeline.set_state(playback_state(false, None))?;
            let (ready, after, _) = pipeline.state(wait);
            ready?;
            Ok((before, after))
        })();
        pipeline.set_state(gst::State::Null)?;
        assert_eq!(states?, (gst::State::Paused, gst::State::Playing));
        assert_eq!(playback_state(true, None), gst::State::Paused);
        Ok(())
    }

    #[test]
    fn a_slow_check_cannot_block_or_replace_the_new_selection() -> anyhow::Result<()> {
        let context = glib::MainContext::new();
        context.with_thread_default(|| {
            context.block_on(async {
                glib::future_with_timeout(Duration::from_secs(5), async {
                    let reader = ClipReader::new();
                    let ui = std::thread::current().id();
                    let (started, ready) = oneshot::channel();
                    let (release, held) = std::sync::mpsc::channel();
                    let (stopped, finished) = oneshot::channel();
                    let stale = Rc::new(Cell::new(false));
                    let late = stale.clone();
                    reader.request(
                        move |active| {
                            let _ = started.send(std::thread::current().id());
                            held.recv_timeout(Duration::from_secs(4))?;
                            let _ = stopped.send(!active());
                            Ok(tempfile::tempfile()?)
                        },
                        move |_| late.set(true),
                    );
                    assert_ne!(ready.await?, ui);
                    let (complete, new) = oneshot::channel();
                    reader.request(
                        |_| Ok(tempfile::tempfile()?),
                        move |file| {
                            let _ = complete.send((std::thread::current().id(), file.is_some()));
                        },
                    );
                    assert_eq!(new.await?, (ui, true));
                    release.send(())?;
                    assert!(finished.await?);
                    glib::timeout_future(Duration::ZERO).await;
                    assert!(!stale.get());
                    Ok::<_, anyhow::Error>(())
                })
                .await?
            })
        })?
    }
}
