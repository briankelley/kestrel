use crate::{
    model::*,
    video::{PlaybackFile, *},
    widgets::*,
    zoom::{self, Zoom},
};
use gst::prelude::*;
use gtk::{
    gdk, prelude::*, Box as BoxUi, Button, ComboBoxText, Label, ListBox, Orientation, Scale,
};
use std::{
    cell::{Cell, RefCell},
    rc::{Rc, Weak},
    sync::Arc,
};

mod compare;
mod copies;
mod export;
mod frames;
pub(crate) mod incident_ui;
mod notebook;
mod preview;
mod reader;
mod replay;
mod timeline;
pub use copies::Copies;
pub(crate) use export::incident;
pub(crate) use frames::frame_index_worker;
use preview::{Previews, Scan};
use reader::{Index, Reader, Selection};
pub use replay::Replay;

const PAGE: usize = 50;
const SPEEDS: [f64; 5] = [0.25, 0.5, 1., 2., 4.];
const NORMAL: u32 = 2;
const SAVE_RESULT: &str = "Save the original clips for this result  (Ctrl+S)";

fn limit_choice_names(choice: &ComboBoxText, width: i32) {
    for cell in choice.cells() {
        if let Ok(text) = cell.downcast::<gtk::CellRendererText>() {
            text.set_ellipsize(gtk::pango::EllipsizeMode::End);
            text.set_single_paragraph_mode(true);
            text.set_max_width_chars(width);
        }
    }
    choice.connect_changed(|choice| choice.set_tooltip_text(choice.active_text().as_deref()));
}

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
    if sec >= 3600 {
        format!("{}:{:02}:{:02}", sec / 3600, (sec % 3600) / 60, sec % 60)
    } else {
        format!("{:02}:{:02}", sec / 60, sec % 60)
    }
}

// A stalled file read, decoder teardown or settings publication must not
// keep an archive reader busy after its deadline. Each stage brings its
// own bounded permit and retains it until the worker really exits.
fn isolated<T: Send + 'static>(
    name: &'static str,
    slot: impl Send + 'static,
    active: &dyn Fn() -> bool,
    run: impl FnOnce(&dyn Fn() -> bool) -> anyhow::Result<T> + Send + 'static,
) -> anyhow::Result<T> {
    use std::sync::mpsc;
    anyhow::ensure!(active(), "Read cancelled");
    let (send, result) = mpsc::sync_channel(1);
    let interest = Arc::new(());
    let current = Arc::downgrade(&interest);
    std::thread::Builder::new()
        .name(name.into())
        .spawn(move || {
            let value = run(&|| current.strong_count() > 0);
            drop(slot);
            let _ = send.send(value);
        })?;
    while active() {
        match result.recv_timeout(std::time::Duration::from_millis(20)) {
            Ok(value) => {
                anyhow::ensure!(active(), "Read cancelled");
                return value;
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => anyhow::bail!("Read interrupted"),
            Err(mpsc::RecvTimeoutError::Timeout) => (),
        }
    }
    anyhow::bail!("Read cancelled")
}

/// A growing event keeps its place even when its end time changes.
fn refreshed_position(events: &[Event], visible: &[usize], selected: &Event) -> Option<usize> {
    let mut found = None;
    let mut ambiguous = false;
    for (position, &id) in visible.iter().enumerate() {
        let event = &events[id];
        if event.camera != selected.camera
            || event.id != selected.id
            || event.label != selected.label
            || event.row != selected.row
        {
            continue;
        }
        // The first segment in a five-minute recording bucket may expire.
        if selected.id.is_none() && selected.label == "footage" {
            if event.start.div_euclid(300) == selected.start.div_euclid(300) {
                return Some(position);
            }
        } else if event.exact_start == selected.exact_start {
            // A reused import ID with no row identity may be the surviving
            // peer of a deleted detection. Require both exact endpoints.
            if event.exact_end == selected.exact_end {
                return Some(position);
            }
            if selected.id.is_none() || selected.row.is_some() {
                ambiguous |= found.replace(position).is_some();
            }
        }
    }
    found.filter(|_| !ambiguous)
}

// Retention may trim the leading clips off a native motion run. Its
// successor has no stable event ID, so use the current clip and playhead
// only to nominate a row. Reconciliation still verifies the recording.
fn surviving_motion(
    events: &[Event],
    visible: &[usize],
    selected: &Event,
    start: f64,
    offset: f64,
) -> Option<usize> {
    if selected.id.is_some()
        || selected.label != "motion"
        || start < selected.exact_start
        || !(0.0..selected.exact_end - start).contains(&offset)
    {
        return None;
    }
    visible.iter().position(|&id| {
        let event = &events[id];
        event.camera == selected.camera
            && event.id.is_none()
            && event.label == selected.label
            && event.exact_start <= start
            && offset < event.exact_end - start
    })
}

fn retained_clip(clips: &[Clip], current: &Clip, offset: f64) -> Option<usize> {
    clips.iter().position(|clip| {
        clip.same_recording(current) && (0.0..clip.end - clip.start).contains(&offset)
    })
}

const STALE_BOOKMARK: &str = "The recording archive changed. Reopen Bookmarks to refresh the list.";

#[derive(Clone, Copy)]
pub enum Target {
    Alert(i64),
    Bookmark {
        start: f64,
        end: f64,
        source: BookmarkSource,
    },
}

#[derive(Clone, Default)]
enum OnLoad {
    #[default]
    Play,
    Jump(Target),
    Results,
}

#[derive(Clone, Default)]
struct Filters {
    camera: Option<usize>,
    native: Option<bool>,
    kind: Option<glib::GString>,
    day: Option<glib::GString>,
    hour: Option<u32>,
    restore: Option<Event>,
    on_load: OnLoad,
}

impl Filters {
    fn request(
        retry: Option<(Self, bool)>,
        refresh: bool,
        widgets: impl FnOnce() -> Self,
    ) -> (Self, bool) {
        // Retry and F5 repeat the original scan, including an alert or
        // bookmark. A deliberate change of filters starts a fresh search.
        retry
            .filter(|_| refresh)
            .unwrap_or_else(|| (widgets(), refresh))
    }

    fn for_retry(&self, use_native: bool) -> Self {
        // Auto-selection is a first-entry decision. Remember the source the
        // scan tried, even if its disk disappears before the next attempt.
        Self {
            native: self.native.or(Some(use_native)),
            ..self.clone()
        }
    }

    fn query(&self) -> DesktopFilter {
        DesktopFilter {
            day: self.day.as_ref().map(ToString::to_string),
            label: self.kind.as_ref().map(ToString::to_string),
            // The first row is "All hours". Midnight is the second row.
            hour: self
                .hour
                .and_then(|row| row.checked_sub(1))
                .and_then(|h| u8::try_from(h).ok()),
        }
    }
}

fn date_label(day: &str) -> String {
    // An overview key is already a local date. Format without converting
    // time zones again, even on days when local midnight did not exist.
    glib::DateTime::from_iso8601(&format!("{day}T12:00:00Z"), None)
        .and_then(|date| date.format("%b %-d, %Y"))
        .map(|date| date.to_string())
        .unwrap_or_else(|_| day.to_owned())
}

/// Choose a covered instant from time-ordered segments. A backward jump
/// into a hole should land before it, or the left arrow can get stuck.
fn seek_target(
    intervals: impl Iterator<Item = (f64, f64)>,
    when: f64,
    backwards: bool,
) -> Option<(usize, f64)> {
    let mut previous = None;
    let mut furthest = f64::NEG_INFINITY;
    for (index, (start, end)) in intervals.enumerate() {
        if end > when {
            if backwards && start > when && previous.is_some() {
                return previous;
            }
            let offset = (when - start).max(0.);
            return Some((index, offset));
        }
        if end > furthest {
            furthest = end;
            previous = Some((index, (end - start - 0.1).max(0.)));
        }
    }
    previous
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

/// Skip any nested segments, then skip the already-viewed prefix of
/// a partial overlap. Gaps start at the first frame after the hole.
fn next_unseen(
    intervals: impl Iterator<Item = (f64, f64)>,
    covered_to: f64,
) -> Option<(usize, f64)> {
    intervals.enumerate().find_map(|(i, (start, end))| {
        (end > covered_to).then_some((i, (covered_to - start).max(0.)))
    })
}

#[derive(Debug, PartialEq)]
enum Transition<T> {
    Open(usize, f64, T),
    // Automatic motion playback exhausted its loaded clips. Start a
    // fresh window at the end of the last segment actually played.
    Advance(f64),
}

// The same bounded list serves explicit seeks and automatic transitions.
fn open_transition<T>(
    preferred: (usize, f64),
    covered: Option<f64>,
    intervals: impl Iterator<Item = (f64, f64)>,
    mut open: impl FnMut(usize) -> anyhow::Result<Option<T>>,
) -> anyhow::Result<Transition<T>> {
    let (index, offset) = preferred;
    if let Some(file) = open(index)? {
        return Ok(Transition::Open(index, offset, file));
    }
    if let Some(cut) = covered {
        for (i, (start, end)) in intervals.enumerate().skip(index + 1) {
            if end > cut {
                if let Some(file) = open(i)? {
                    return Ok(Transition::Open(i, (cut - start).max(0.), file));
                }
            }
        }
        return Ok(Transition::Advance(cut));
    }
    anyhow::bail!("Recording unavailable")
}

// Resume can arrive before preroll completes. Let the queued seek
// establish the requested offset and speed before playing.
fn playback_state(paused: bool, seek: Option<f64>) -> gst::State {
    if paused || seek.is_some() {
        gst::State::Paused
    } else {
        gst::State::Playing
    }
}

struct Playback {
    // A comparison keeps the original selection without copying a long
    // event, even when the user visits several other cameras.
    clips: Arc<Vec<Clip>>,
    camera: usize,
    active: usize,
    feed: Option<Feed>,
    zoom: Zoom,
    seek: Option<f64>,
    trim_seek: bool,
    advancing: bool,
    paused: bool,
    finished: bool,
}

// After a failed refresh, playback may still have the previous clips. Only
// a successful read of the displayed result makes those clips exportable.
#[derive(Clone, Copy, PartialEq, Eq)]
enum ClipList {
    Unavailable,
    Opening,
    Refreshing,
    Ready,
}

impl Playback {
    // A GL redraw of a paused sample must return to its exact presentation
    // timestamp. A later scrub supersedes both the time and the trim flag.
    fn queue_seek(&mut self, target: Option<f64>, trim: bool) {
        self.advancing = false;
        self.seek = target;
        self.trim_seek = trim;
    }

    fn take_seek(&mut self) -> Option<(f64, bool)> {
        self.seek
            .take()
            .map(|target| (target, std::mem::take(&mut self.trim_seek)))
    }

    fn next_clip(&self, rescan: bool) -> Option<(usize, f64)> {
        // A comparison or motion mark can select a nested segment. Revisit
        // earlier tails only in bounded comparison and native motion windows.
        let intervals = self.clips.iter().map(|clip| (clip.start, clip.end));
        if rescan {
            // These windows can revisit the active row. Keep the indexed
            // cut so that a short file cannot select itself again.
            return next_unseen(intervals, self.clips[self.active].end);
        }
        let span = self.feed.as_ref().and_then(Feed::ended_span);
        next_forward(intervals, self.active, span)
    }
}

pub struct Review {
    pub view: BoxUi,
    weak: Weak<Self>,
    archive: RefCell<Option<Index>>,
    reader: Reader,
    frames: frames::Steps,
    compare: compare::Compare,
    clip_list: Cell<ClipList>,
    footage: bool,
    cfg: Rc<Config>,
    holder: BoxUi,
    parked: RefCell<Option<tokio::sync::oneshot::Receiver<Feed>>>,
    play: Button,
    speed: ComboBoxText,
    reset: Button,
    save: Button,
    copies: Rc<Copies>,
    name: Label,
    time: Label,
    scale: Scale,
    timeline: timeline::Timeline,
    event_bar: timeline::EventBar,
    count: Label,
    refresh: Button,
    scanning: RefCell<Option<glib::JoinHandle<()>>>,
    deferred_decoder: Cell<bool>,
    refresh_after_window: Cell<bool>,
    retry: RefCell<Option<(Filters, bool)>>,
    scan_gate: Arc<tokio::sync::Semaphore>,
    import_gate: Arc<tokio::sync::Semaphore>,
    native_unavailable: Cell<bool>,
    preview_gate: Arc<tokio::sync::Semaphore>,
    grid_filters: RefCell<Option<Filters>>,
    context: Cell<Option<usize>>,
    bookmarks: RefCell<std::collections::HashMap<Option<usize>, (bool, Event)>>,
    previews: RefCell<Previews>,
    preview_polling: Cell<bool>,
    scroll: gtk::Adjustment,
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
        footage: bool,
        copies: Rc<Copies>,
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
        let chart = button("chart", "Day", "See all cameras by hour  (D)");
        class(&chart, "outline");
        chart.set_sensitive(false);
        line.add(&chart);
        let refresh = Button::with_label("Refresh");
        class(&refresh, "outline");
        refresh.set_can_focus(false);
        refresh.set_tooltip_text(Some("Check for new recordings  (F5)"));
        line.add(&refresh);
        head.add(&line);
        let which = ComboBoxText::new();
        limit_choice_names(&which, if footage { 26 } else { 11 });
        which.append_text("All cameras");
        for cam in &cfg.camera {
            which.append_text(&cam.name);
        }
        which.set_active(Some(0));
        let kind = ComboBoxText::new();
        limit_choice_names(&kind, 11);
        kind.append_text("All types");
        kind.set_active(Some(0));
        let filters = row(5);
        filters.set_homogeneous(true);
        filters.pack_start(&which, true, true, 0);
        if !footage {
            filters.pack_start(&kind, true, true, 0);
        }
        head.add(&filters);
        let source = ComboBoxText::new();
        source.set_no_show_all(true);
        head.add(&source);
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
        let stage = col(0);
        let holder = col(0);
        class(&holder, "tile");
        let overlay = gtk::Overlay::new();
        let base = col(0);
        class(&base, "tile");
        overlay.add(&base);
        overlay.add_overlay(&holder);
        let surface = gtk::EventBox::new();
        surface.set_above_child(true);
        surface.set_visible_window(false);
        surface.add(&overlay);
        stage.pack_start(&surface, true, true, 0);
        let bar = col(9);
        class(&bar, "playbar");
        stage.add(&bar);
        let line = row(10);
        let prev = button("left", "", "Previous result");
        let play = button(
            "play",
            "",
            "Play or pause  (Space)    /    Step by frame  (, and .)",
        );
        class(&play, "outline");
        let next = button("right", "", "Next result");
        let compare = compare::Compare::new(&cfg.camera, &side, &prev, &next, chart);
        view.add(&compare.sidebar);
        view.pack_start(&stage, true, true, 0);
        for b in [&prev, &play, &next] {
            line.add(b);
        }
        let speed = ComboBoxText::new();
        class(&speed, "playback-speed");
        for rate in SPEEDS {
            speed.append_text(&format!("{rate}×"));
        }
        speed.set_active(Some(NORMAL));
        speed.set_tooltip_text(Some(
            "Playback speed   /   [ slower   ] faster   Backspace resets",
        ));
        if let Some(accessible) = speed.accessible() {
            accessible.set_name("Playback speed");
        }
        line.add(&speed);
        let name = label("Choose an event", "evtitle");
        name.set_ellipsize(gtk::pango::EllipsizeMode::End);
        name.set_single_line_mode(true);
        name.set_max_width_chars(1);
        let time = label("", "clock");
        time.set_xalign(0.);
        // Even a stepped frame late in a long event must leave the window
        // controls reachable. Prioritize the current position over duration.
        time.set_ellipsize(gtk::pango::EllipsizeMode::End);
        time.connect_label_notify(|time| time.set_tooltip_text(Some(&time.text())));
        name.connect_label_notify(|name| name.set_tooltip_text(Some(&name.text())));
        name.set_xalign(0.);
        let details = row(10);
        details.pack_start(&name, true, true, 0);
        details.add(&time);
        line.pack_start(&details, true, true, 0);
        let reset = button("undo", "1×", "Reset playback zoom");
        class(&reset, "outline");
        reset.set_no_show_all(true);
        line.add(&reset);
        let save = button("save", "Save a copy", SAVE_RESULT);
        class(&save, "outline");
        save.set_sensitive(false);
        line.add(&save);
        let scale = Scale::with_range(Orientation::Horizontal, 0., 1., 0.1);
        scale.set_draw_value(false);
        scale.set_can_focus(false);
        let timeline = timeline::Timeline::new(&scale);
        let scrubber = row(8);
        scrubber.pack_start(&timeline.widget, true, true, 0);
        scrubber.add(&timeline.motion);
        let event_bar = timeline::EventBar::new();
        bar.add(&event_bar.widget);
        bar.add(&scrubber);
        bar.add(&line);
        let compact = Cell::new(false);
        let copy = save.clone();
        bar.connect_size_allocate(move |bar, area| {
            let short = area.width() < 690;
            if compact.replace(short) != short {
                if short {
                    class(bar, "compact");
                } else {
                    bar.style_context().remove_class("compact");
                }
                line.set_spacing(if short { 4 } else { 10 });
                // Use the height of the buttons for two lines on short
                // displays so a zoomed frame still has space for its clock.
                details.set_orientation(if short {
                    Orientation::Vertical
                } else {
                    Orientation::Horizontal
                });
                details.set_spacing(if short { 0 } else { 10 });
                copy.set_label(if short { "Save" } else { "Save a copy" });
            }
        });
        let r = Rc::new_cyclic(|weak| Self {
            view,
            weak: weak.clone(),
            archive: RefCell::new(archive.map(Index::new)),
            reader: Reader::default(),
            frames: frames::Steps::default(),
            compare,
            clip_list: Cell::new(ClipList::Unavailable),
            footage,
            cfg,
            holder,
            parked: RefCell::default(),
            play,
            speed,
            reset,
            save,
            copies,
            name,
            time,
            scale,
            timeline,
            event_bar,
            count,
            refresh,
            scanning: RefCell::new(None),
            deferred_decoder: Cell::new(false),
            refresh_after_window: Cell::new(false),
            retry: RefCell::default(),
            scan_gate: Arc::new(tokio::sync::Semaphore::new(1)),
            import_gate: Arc::new(tokio::sync::Semaphore::new(1)),
            native_unavailable: Cell::new(false),
            preview_gate: Arc::new(tokio::sync::Semaphore::new(2)),
            grid_filters: RefCell::new(None),
            context: Cell::new(None),
            bookmarks: RefCell::default(),
            previews: RefCell::new(Previews::default()),
            preview_polling: Cell::new(false),
            scroll: scroll.vadjustment(),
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
                clips: Arc::default(),
                camera: 0,
                active: 0,
                feed: None,
                zoom: Zoom::default(),
                seek: None,
                trim_seek: false,
                advancing: false,
                paused: true,
                finished: false,
            }),
        });
        r.update_days(None);
        r.compare.connect(&r);
        r.event_bar.connect(r.weak.clone());
        r.timeline.motion.connect_clicked(glib::clone!(
            #[weak]
            r,
            move |_| r.jump_motion(false)
        ));
        let weak = Rc::downgrade(&r);
        r.save.connect_clicked(move |_| {
            if let Some(review) = weak.upgrade() {
                review.save_copy();
            }
        });
        let state = Rc::downgrade(&r);
        let click = state.clone();
        let adjust = state.clone();
        zoom::connect(
            &surface,
            move || {
                let review = state.upgrade()?;
                let player = review.player.borrow();
                let feed = player.feed.as_ref()?;
                (!player.finished && player.zoom.scale() > 1.).then(|| feed.pan_target())
            },
            move |button| {
                if button == 1 {
                    if let Some(review) = click.upgrade() {
                        review.toggle();
                    }
                }
            },
            move |change| adjust.upgrade().is_some_and(|review| review.zoom(change)),
        );
        let weak = Rc::downgrade(&r);
        r.reset.connect_clicked(move |_| {
            if let Some(review) = weak.upgrade() {
                review.zoom(zoom::Adjustment::Scroll(-12., (0., 0.)));
            }
        });
        let weak = Rc::downgrade(&r);
        r.refresh.connect_clicked(move |_| {
            if let Some(r) = weak.upgrade() {
                r.load_library(true);
            }
        });
        for selector in [&r.which, &r.source, &r.kind, &r.days, &r.hours] {
            let weak = Rc::downgrade(&r);
            selector.connect_changed(move |_| {
                if let Some(r) = weak.upgrade() {
                    if !r.updating.get() {
                        r.load_library(false);
                    }
                }
            });
        }
        let weak = Rc::downgrade(&r);
        r.list.connect_row_selected(move |_, item| {
            if let (Some(r), Some(row)) = (weak.upgrade(), item) {
                if r.updating.get() {
                    return;
                }
                let index = r
                    .visible
                    .borrow()
                    .get(r.offset.get() + row.index() as usize)
                    .copied();
                if let Some(i) = index {
                    r.select(i, false);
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
        r.speed.connect_changed(move |_| {
            if let Some(r) = weak.upgrade() {
                r.apply_speed();
            }
        });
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
        r.scale.connect_change_value(glib::clone!(
            #[weak]
            r,
            #[upgrade_or]
            glib::Propagation::Proceed,
            move |_, _, _| {
                r.event_bar.cancel_seek();
                glib::Propagation::Proceed
            }
        ));
        r.timeline.connect_seek(move |value| {
            if let Some(r) = weak.upgrade() {
                r.scrub(value, false);
            }
        });
        r
    }
    pub fn step(&self, d: i32) {
        if self.comparing() {
            self.step_comparison(d);
            return;
        }
        if !self.list.is_sensitive() {
            return;
        }
        let n = self.list.selected_row().map_or(0, |row| row.index() + d);
        if let Some(next) = self.list.row_at_index(n) {
            self.list.select_row(Some(&next));
            next.grab_focus();
        } else if d > 0 && self.offset.get() + PAGE < self.visible.borrow().len() {
            self.page(self.offset.get() + PAGE, 0);
        } else if d < 0 && self.offset.get() > 0 {
            self.page(self.offset.get() - PAGE, PAGE - 1);
        }
    }
    fn update_days(&self, day: Option<&str>) {
        self.updating.set(true);
        self.days.remove_all();
        self.days.append_text("All dates");
        if let Some(a) = self.archive.borrow().as_ref() {
            for id in &a.overview.days {
                self.days.append(Some(id), &date_label(id));
            }
            self.days.set_tooltip_text(
                a.overview
                    .overview_capped
                    .then_some("Showing recent dates and a limited list of event types."),
            );
        }
        self.days.set_active(Some(0));
        if let Some(day) = day {
            // A change of camera can remove this day from the overview.
            // Keep the visible filter consistent with the query we ran.
            if !self.days.set_active_id(Some(day)) {
                self.days.append(Some(day), &date_label(day));
                self.days.set_active_id(Some(day));
            }
        }
        self.updating.set(false);
    }

    fn selected_index(&self) -> Option<usize> {
        let row = self.list.selected_row()?.index() as usize;
        self.visible.borrow().get(self.offset.get() + row).copied()
    }
    fn selected_time(&self) -> Option<i64> {
        self.archive
            .borrow()
            .as_ref()?
            .displayed_time(self.selected_index()?)
    }
    fn selected(&self) -> Option<Event> {
        let index = self.selected_index()?;
        self.archive.borrow().as_ref()?.events.get(index).cloned()
    }
    fn filters(&self) -> Filters {
        Filters {
            camera: self
                .which
                .active()
                .and_then(|i| i.checked_sub(1))
                .map(|i| i as usize),
            native: self.source.active_id().map(|id| id == "native"),
            kind: self.kind.active_id(),
            day: self.days.active_id(),
            hour: self.hours.active(),
            restore: None,
            on_load: OnLoad::Play,
        }
    }
    fn load_library(&self, preserve: bool) {
        // A committed Full event seek owns the reader. Reconcile only after
        // its window replaces the old clip list. Repeated F5s coalesce.
        if preserve
            && self.clip_list.get() == ClipList::Opening
            && self.event_bar.current().is_some()
        {
            self.refresh_after_window.set(true);
            return;
        }
        let (filters, keep) = Filters::request(self.retry.take(), preserve, || self.filters());
        self.scan(filters, keep);
    }
    fn loading(&self, busy: bool) {
        self.refresh.set_sensitive(!busy);
        self.refresh
            .set_label(if busy { "Reading…" } else { "Refresh" });
        for input in [
            &self.which,
            &self.source,
            &self.kind,
            &self.days,
            &self.hours,
        ] {
            input.set_sensitive(!busy);
        }
    }
    fn cancel_event_seek(&self) {
        // A speculative slider value has not issued a read yet. Restore
        // the actual playhead before a refresh or a Test zones session.
        self.event_bar.cancel_seek();
        if self.event_bar.current().is_some() {
            if let Some(at) = self.motion_position() {
                self.event_bar.position(at);
            }
        }
    }
    fn scan(&self, filters: Filters, preserve: bool) {
        self.timeline.cancel_seek();
        if self.scanning.borrow().is_some() || !self.open.get() {
            return;
        }
        self.cancel_event_seek();
        self.retry.take();
        self.updating.set(true);
        self.which
            .set_active(Some(filters.camera.map_or(0, |i| i as u32 + 1)));
        // Remember an explicit recorder request even if the worker cannot
        // start. Retry must not inherit an earlier imported selection.
        if filters.native == Some(true) && !self.source.set_active_id(Some("native")) {
            self.source.append(Some("native"), "Kestrel");
            self.source.set_active_id(Some("native"));
        }
        // Changing cameras can clear both filters. Reflect the request
        // even if the scan later times out and only Retry remains.
        for (combo, value, day) in [
            (&self.days, &filters.day, true),
            (&self.kind, &filters.kind, false),
        ] {
            if let Some(id) = value {
                if !combo.set_active_id(Some(id)) {
                    let display = if day { date_label(id) } else { title(id) };
                    combo.append(Some(id), &display);
                    combo.set_active_id(Some(id));
                }
            } else {
                combo.set_active(Some(0));
            }
        }
        self.hours.set_active(Some(filters.hour.unwrap_or(0)));
        self.updating.set(false);
        let gate = if filters.native == Some(false) {
            self.import_gate.clone()
        } else {
            self.scan_gate.clone()
        };
        let weak = self.weak.clone();
        let cfg = self.cfg.clone();
        let footage = self.footage;
        // Wake GTK as soon as the index arrives, independently of the wall's
        // 125 ms health interval. Leaving the page cancels this continuation.
        let task = glib::MainContext::ref_thread_default().spawn_local(async move {
            let result = Scan::start(
                &cfg,
                footage,
                filters.native,
                filters.camera,
                filters.query(),
                gate,
            )
            .await;
            if let Some(review) = weak.upgrade() {
                review.accept_results(result, filters, preserve);
            }
        });
        self.scanning.replace(Some(task));
        self.loading(true);
        if !preserve {
            self.list.set_sensitive(false);
            self.release_results();
            self.name.set_text("Reading archive…");
            self.count.set_text("");
            self.pager.hide();
        }
    }

    fn accept_results(&self, result: Option<Scan>, filters: Filters, preserve: bool) {
        self.scanning.take();
        let deferred = self.deferred_decoder.replace(false);
        self.loading(false);
        self.list.set_sensitive(true);
        self.refresh
            .set_tooltip_text(Some("Check for new recordings  (F5)"));
        let Some(mut scan) = result else {
            self.retry.replace(Some((filters, preserve)));
            self.refresh.set_label("Retry");
            if !preserve {
                self.blank("Cannot read the archive. Try Refresh.");
            } else if deferred {
                self.resume_pending_seek();
            }
            return;
        };
        let archive = scan.archive.take();
        let changed_source = self
            .source
            .active_id()
            .is_some_and(|id| (id == "native") != scan.use_native);
        if preserve && self.archive.borrow().is_some() && (archive.is_none() || changed_source) {
            self.retry
                .replace(Some((filters.for_retry(scan.use_native), preserve)));
            self.refresh.set_label("Retry");
            self.refresh
                .set_tooltip_text(Some("Refresh failed. Showing previous results."));
            if deferred {
                self.resume_pending_seek();
            }
            return;
        }
        if archive.is_none() {
            self.retry
                .replace(Some((filters.for_retry(scan.use_native), preserve)));
            self.refresh.set_label("Retry");
        }
        let selected = if preserve {
            self.archive.borrow().as_ref().and_then(|previous| {
                if !previous.same_archive(archive.as_ref()?) {
                    return None;
                }
                self.selected()
            })
        } else if filters.native == Some(scan.use_native) {
            filters.restore
        } else {
            None
        };
        self.updating.set(true);
        self.source.remove_all();
        // An explicit import skips the native disk. Keep its last status.
        if filters.native != Some(false) || !scan.imported {
            self.native_unavailable
                .set(scan.native_unavailable || (scan.use_native && archive.is_none()));
        }
        if scan.native || scan.use_native {
            self.source.append(
                Some("native"),
                if self.native_unavailable.get() {
                    "Kestrel unavailable"
                } else if self.footage {
                    "Kestrel"
                } else {
                    "Kestrel motion"
                },
            );
        }
        if scan.imported {
            self.source.append(Some("import"), "Frigate archive");
        }
        self.source
            .set_visible((scan.native || scan.use_native) && scan.imported);
        self.source
            .set_active_id(Some(if scan.use_native { "native" } else { "import" }));
        self.previews.replace(Previews::new(&mut scan));
        if !self.footage {
            self.kind.remove_all();
            self.kind.append_text("All types");
            if let Some(a) = &archive {
                for k in &a.overview.labels {
                    self.kind.append(Some(k), &title(k));
                }
            }
            self.kind.set_active(Some(0));
            if let Some(kind) = filters.kind {
                if !self.kind.set_active_id(Some(&kind)) {
                    self.kind.append(Some(&kind), &title(&kind));
                    self.kind.set_active_id(Some(&kind));
                }
            }
        }
        self.archive.replace(archive);
        self.update_days(filters.day.as_deref());
        self.populate_with_selection(selected, matches!(filters.on_load, OnLoad::Play), preserve);
        if let (OnLoad::Jump(at), Some(camera)) = (filters.on_load, filters.camera) {
            if scan.use_native && self.archive.borrow().is_some() {
                self.jump_to_recording(camera, at);
            }
        }
    }
    fn populate_with_selection(&self, selected: Option<Event>, autoplay: bool, preserve: bool) {
        let db = self.archive.borrow();
        let total = db.as_ref().map_or(0, |a| a.events.len());
        let visible = (0..total).collect::<Vec<_>>();
        let capped = db.as_ref().is_some_and(|a| a.overview.capped);
        self.count
            .set_text(&format!("{total}{}", if capped { "+" } else { "" }));
        self.count.set_tooltip_text(capped.then_some(
            "Showing the newest 5,000 matches. Choose a camera, date or hour to narrow the list.",
        ));
        let matched = selected
            .as_ref()
            .zip(db.as_ref())
            .and_then(|(previous, archive)| {
                let direct = refreshed_position(&archive.events, &visible, previous);
                if !preserve || !self.native_motion() {
                    return direct;
                }
                let p = self.player.borrow();
                let position = self
                    .frames
                    .cursor()
                    .or_else(|| compare::playhead_offset(&p, self.scale.value()));
                match (p.clips.get(p.active), position) {
                    (Some(clip), Some(offset)) => {
                        surviving_motion(&archive.events, &visible, previous, clip.start, offset)
                    }
                    _ => direct,
                }
            });
        let position = matched.unwrap_or(0);
        let keep_playing = matched.is_some() && !self.player.borrow().clips.is_empty();
        self.visible.replace(visible);
        self.show_page(
            position / PAGE * PAGE,
            (total == 0 || (autoplay && (!preserve || matched.is_some())))
                .then_some(position % PAGE),
            keep_playing,
        );
    }
    fn page(&self, first: usize, selected: usize) {
        self.show_page(first, Some(selected), false);
    }
    fn show_page(&self, first: usize, selected: Option<usize>, keep_playing: bool) {
        self.previews.borrow_mut().change_page();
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
        let suffix = if self
            .archive
            .borrow()
            .as_ref()
            .is_some_and(|a| a.overview.capped)
        {
            "+"
        } else {
            ""
        };
        self.range
            .set_text(&format!("{} – {} of {}{}", first + 1, end, count, suffix));
        let db = self.archive.borrow();
        let native = self.source.active_id().as_deref() == Some("native");
        let Some(a) = db.as_ref() else {
            self.blank(if native {
                "Kestrel archive unavailable"
            } else if self.footage {
                "No footage indexed"
            } else {
                "No event archive configured"
            });
            return;
        };
        let native_events = !self.footage && native;
        for (index, &n) in visible.iter().skip(first).take(PAGE).enumerate() {
            let e = &a.events[n];
            let at = a.displayed_time(n).unwrap_or(e.start);
            let group = row(12);
            if at != e.start {
                group.set_tooltip_text(Some(&format!(
                    "Started {}. Opening at the selected time.",
                    local(e.start, "%b %-d, %Y  %H:%M:%S")
                )));
            }
            if native || e.thumbnail.is_some() {
                if let Some(image) = self.previews.borrow_mut().image(index, n, !native) {
                    group.add(&image);
                }
            }
            let item = col(5);
            item.set_valign(gtk::Align::Center);
            group.pack_start(&item, true, true, 0);
            let top = row(8);
            let heading = if self.footage || native_events {
                self.cfg.camera[e.camera].name.clone()
            } else {
                title(&e.label)
            };
            let headline = label(&heading, "evtitle");
            headline.set_ellipsize(gtk::pango::EllipsizeMode::End);
            headline.set_tooltip_text(Some(&heading));
            headline.set_single_line_mode(true);
            headline.set_max_width_chars(1);
            headline.set_xalign(0.);
            top.pack_start(&headline, true, true, 0);
            let clock = label(&local(at, "%H:%M:%S"), "clock");
            if at != e.start {
                class(&clock, "healthy");
            }
            top.add(&clock);
            item.add(&top);
            let sub = row(6);
            let subtitle = if native_events {
                let scores = a.overview.objects.get(n).copied().unwrap_or_default();
                let labels = ["Person", "Vehicle", "Animal"]
                    .into_iter()
                    .zip(scores)
                    .filter(|(_, score)| *score > 0)
                    .map(|(kind, score)| format!("{kind} {score}%"))
                    .collect::<Vec<_>>();
                if labels.is_empty() {
                    format!("Motion  ·  {}", stamp(e.duration))
                } else {
                    format!("{}  ·  {}", labels.join(" · "), stamp(e.duration))
                }
            } else if self.footage {
                stamp(e.duration)
            } else {
                self.cfg.camera[e.camera].name.clone()
            };
            let description = label(&subtitle, "dim");
            if native_events
                && a.overview
                    .objects
                    .get(n)
                    .is_some_and(|v| v.iter().any(|&s| s > 0))
            {
                class(&description, "healthy");
            }
            description.set_ellipsize(gtk::pango::EllipsizeMode::End);
            description.set_tooltip_text(Some(&subtitle));
            description.set_single_line_mode(true);
            description.set_max_width_chars(1);
            description.set_xalign(0.);
            sub.pack_start(&description, true, true, 0);
            sub.add(&label(&local(at, "%b %-d"), "dim"));
            item.add(&sub);
            self.list.add(&group);
        }
        self.list.show_all();
        // An alert has its own time lookup. Never start an unrelated result
        // while checking for the recording or offering an adjacent clip.
        let Some(selected) = selected else {
            self.blank("Choose a recording");
            return;
        };
        if let Some(r) = self.list.row_at_index(selected as i32) {
            self.updating.set(true);
            self.list.select_row(Some(&r));
            self.updating.set(false);
            self.select(visible[first + selected], keep_playing);
            r.grab_focus();
            if selected == 0 {
                if let Some(scroll) = self.list.adjustment() {
                    scroll.set_value(0.);
                }
            }
        } else {
            self.blank(if self.filters().query() != DesktopFilter::default() {
                "No matching results"
            } else if a.events.is_empty() && native_events {
                "No motion events yet"
            } else if a.events.is_empty() && self.footage {
                "No recordings yet"
            } else {
                "No matching results"
            });
        }
    }
    pub fn refresh(&self) {
        if self.comparing() {
            self.refresh_comparison();
        } else {
            self.load_library(true);
        }
    }
    fn can_save(&self) -> bool {
        self.clip_list.get() == ClipList::Ready && !self.copies.busy() && !self.compare.switching()
    }
    pub fn save_copy(&self) {
        self.timeline.cancel_seek();
        if !self.can_save() {
            return;
        }
        let p = self.player.borrow();
        if p.clips.is_empty() {
            return;
        }
        let native = self.source.active_id().as_deref() == Some("native");
        let cursor = self.frames.cursor();
        let point = cursor
            .or_else(|| compare::playhead_offset(&p, self.scale.value()))
            .map(|offset| copies::Point {
                index: p.active,
                offset,
                exact: cursor.is_some(),
            });
        self.copies
            .choose(self.cfg.clone(), native, p.camera, p.clips.clone(), point);
    }
    pub fn enter(&self, camera: Option<usize>, from_recorder: bool, alert: Option<Target>) {
        if from_recorder && self.open.get() {
            self.leave();
        }
        if self.open.replace(true) {
            return;
        }
        // A direct jump answers "what happened here?" without carrying over
        // a date or label from an unrelated search. Keep that search for later.
        self.context.set(camera);
        let mut filters = if camera.is_some() {
            if self.grid_filters.borrow().is_none() {
                self.grid_filters.replace(Some(self.filters()));
            }
            Filters {
                camera,
                on_load: alert.map_or(OnLoad::Play, OnLoad::Jump),
                native: if from_recorder {
                    Some(true)
                } else {
                    self.filters().native
                },
                ..Filters::default()
            }
        } else {
            self.grid_filters.take().unwrap_or_else(|| self.filters())
        };
        if !from_recorder {
            if let Some((native, event)) = self.bookmarks.borrow().get(&camera) {
                if filters.native == Some(*native) {
                    filters.restore = Some(event.clone());
                }
            }
        }
        self.scan(filters, false);
    }
    pub fn leave(&self) {
        self.retry.take();
        if self.open.replace(false) {
            if let (Some(source), Some(event)) = (self.source.active_id(), self.selected()) {
                self.bookmarks
                    .borrow_mut()
                    .insert(self.context.get(), (source == "native", event));
            }
        }
        if let Some(task) = self.scanning.take() {
            task.abort();
        }
        self.release_results();
    }
    fn release_results(&self) {
        self.compare.discard();
        self.reset_playback();
        self.previews.replace(Previews::default());
        self.archive.take();
        self.visible.borrow_mut().clear();
        for row in self.list.children() {
            self.list.remove(&row);
        }
    }
    fn clear_feed(&self) {
        self.frames.clear();
        self.reset.hide();
        // Unparent video widgets on GTK before their decoders stop.
        for w in self.holder.children() {
            self.holder.remove(&w);
        }
        self.player.borrow_mut().feed = None;
        self.parked.take();
    }
    fn reset_playback(&self) {
        self.refresh_after_window.set(false);
        self.deferred_decoder.set(false);
        self.reader.cancel();
        self.clip_list.set(ClipList::Unavailable);
        self.timeline.clear();
        self.event_bar.clear();
        self.scale.set_sensitive(false);
        self.save.set_sensitive(false);
        self.play.set_sensitive(false);
        self.clear_feed();
        self.player.borrow_mut().clips = Arc::default();
        self.time.set_text("");
    }
    fn blank(&self, reason: &str) {
        self.reset_playback();
        self.name.set_text(reason);
        let w = placeholder(reason, "Choose another result or adjust the filters");
        self.holder.pack_start(&w, true, true, 0);
        w.show_all();
    }
    fn native_motion(&self) -> bool {
        !self.footage && self.source.active_id().as_deref() == Some("native")
    }
    fn motion_position(&self) -> Option<f64> {
        let p = self.player.borrow();
        let clip = p.clips.get(p.active)?;
        let offset = self
            .frames
            .cursor()
            .or_else(|| compare::playhead_offset(&p, self.scale.value()))?;
        Some(clip.start + offset)
    }

    fn select(&self, n: usize, refresh: bool) {
        let db = self.archive.borrow();
        let Some(a) = db.as_ref() else { return };
        if refresh {
            self.frames.cancel_lookup();
            self.clip_list.set(ClipList::Refreshing);
            self.save.set_sensitive(false);
        } else {
            self.reset_playback();
            self.clip_list.set(ClipList::Opening);
            self.name.set_text("Opening recording…");
        }
        let event = a.events[n].clone();
        let filter = self.filters().query();
        let mut matching_time = a.overview.seek.get(n).copied().flatten();
        if refresh && self.native_motion() {
            if let Some(at) = self.motion_position() {
                matching_time = Some(at.floor() as i64);
            }
        }
        let mut cam = self.cfg.camera[event.camera].clone();
        cam.url.clear();
        let footage = self.footage;
        let native = self.source.active_id().as_deref() == Some("native");
        let weak = self.weak.clone();
        self.reader.request_private(
            a,
            &self.cfg,
            std::time::Duration::from_secs(10),
            move |archive, _| {
                let bounds = if refresh && native && !footage {
                    // A native refresh is centered on the operator's current
                    // position, even after manually leaving a filtered hour.
                    matching_time.map(|at| at..i64::MAX)
                } else if filter.hour.is_some() || filter.day.is_some() {
                    let at = matching_time.unwrap_or(event.start);
                    Some(filter.playback_range(at, glib::TimeZone::local())?)
                } else {
                    None
                };
                Selection::read(archive, &cam, event, footage, native, refresh, bounds)
            },
            move |result| {
                if let Some(review) = weak.upgrade() {
                    if refresh && review.native_motion() {
                        // While the query was pending, playback or a seek
                        // may have crossed its half-open, centered window.
                        // Re-read around the latest position before testing
                        // recording identity, even if the old window emptied.
                        if let (Some(read), Some(center), Some(at)) =
                            (&result, matching_time, review.motion_position())
                        {
                            let half = Archive::WINDOW_SECONDS / 2.;
                            let bounds = read.event.exact_start..read.event.exact_end;
                            if bounds.contains(&at)
                                && !(-half..half).contains(&(at - center as f64))
                            {
                                return review.select(n, true);
                            }
                        }
                    }
                    review.selected_clips(result);
                }
            },
        );
    }
    fn selected_clips(&self, result: Option<Selection>) {
        let refresh = self.clip_list.replace(ClipList::Unavailable) == ClipList::Refreshing;
        let Some(Selection {
            event: e,
            mut clips,
            index,
            offset,
            file,
        }) = result
        else {
            if refresh {
                self.refresh.set_label("Retry");
                self.refresh
                    .set_tooltip_text(Some("Refresh failed. Keeping previous playback."));
                self.resume_pending_seek();
            } else if self.filters().query().hour.is_some() {
                self.blank("Recording unavailable for the selected hour");
            } else {
                self.blank("Recording unavailable");
            }
            return;
        };
        if clips.is_empty() {
            if refresh {
                self.list.unselect_all();
            }
            self.blank(if refresh && self.native_motion() {
                "Recording expired. Choose another result."
            } else if self.filters().query().hour.is_some() {
                "No recording for the selected hour"
            } else if self.filters().query().day.is_some() {
                "No recording for the selected date"
            } else {
                "Recording unavailable"
            });
            return;
        }
        self.describe(&e, &clips);
        self.scale.set_sensitive(true);
        self.play.set_sensitive(true);
        if refresh && self.reconcile(&mut clips) {
            self.clip_list.set(ClipList::Ready);
            return;
        }
        if refresh && self.native_motion() {
            self.list.unselect_all();
            self.blank("Recording expired. Choose another result.");
            return;
        }
        // A refresh that cannot keep the same position starts a new
        // selection. Never reuse a previous selection's zoom or decoder.
        if refresh {
            self.clear_feed();
        }
        self.scale.set_value(0.);
        {
            let mut p = self.player.borrow_mut();
            p.clips = Arc::new(clips);
            p.camera = e.camera;
            p.paused = false;
            p.zoom = Zoom::default();
        }
        self.clip_list.set(ClipList::Ready);
        if refresh {
            self.show_clip(index, offset);
        } else {
            self.start_clip(index, offset, file);
        }
    }
    fn describe(&self, event: &Event, clips: &[Clip]) {
        if self.native_motion() && event.exact_end - event.exact_start > Archive::WINDOW_SECONDS {
            self.event_bar.show(event, clips[0].start);
            self.save.set_tooltip_text(Some(
                "Save the clips loaded on the lower timeline  (Ctrl+S)",
            ));
        } else {
            self.event_bar.clear();
            self.save.set_tooltip_text(Some(SAVE_RESULT));
        }
        self.name.set_text(&format!(
            "{}    /    {}    /    {}",
            self.cfg.camera[event.camera].name,
            title(&event.label),
            local(event.start, "%b %-d, %Y   %H:%M:%S")
        ));
        self.timeline
            .set(clips, (!self.footage).then_some(event.exact_start));
    }
    // Always refresh the clip list, even when the event bounds don't change.
    // A middle clip can expire, or a growing event can acquire a new tail.
    fn reconcile(&self, clips: &mut Vec<Clip>) -> bool {
        let mut p = self.player.borrow_mut();
        let Some(current) = p.clips.get(p.active) else {
            return false;
        };
        let offset = self
            .frames
            .cursor()
            .or_else(|| compare::playhead_offset(&p, self.scale.value()))
            .or(p.seek)
            .unwrap_or_else(|| self.scale.value() - (current.start - p.clips[0].start));
        let position = current.start + offset;
        let same = retained_clip(clips, current, offset);
        // Native motion runs can change their bounds as retention advances.
        // An overlapping replacement is not the file being watched.
        if self.native_motion() && same.is_none() {
            return false;
        }
        let Some(i) = same.or_else(|| {
            clips
                .iter()
                .position(|clip| clip.start <= position && position < clip.end)
        }) else {
            return false;
        };
        let offset = if same.is_some() {
            offset
        } else {
            position - clips[i].start
        };
        if same.is_some() && p.feed.is_some() {
            let origin = current.start - p.clips[0].start;
            let marker = self
                .frames
                .settled_marker(origin + offset, p.paused)
                .and_then(|mark| self.timeline.retained_marker(i, mark - origin));
            self.frames.restore(self.frames.cursor(), marker);
        }
        p.active = i;
        let elapsed = ((clips[i].start - clips[0].start) + offset).max(0.);
        self.scale.set_value(elapsed);
        self.event_bar.position(position);
        self.time.set_text(&format!(
            "{}  /  {}",
            stamp(elapsed),
            stamp(self.timeline.duration())
        ));
        p.clips = Arc::new(std::mem::take(clips));
        if same.is_none() || p.feed.is_none() {
            drop(p);
            self.show_clip(i, offset);
        } else if p.finished {
            if let Some((index, offset)) = p.next_clip(self.native_motion()) {
                let cut = self.native_motion().then_some(p.clips[p.active].end);
                drop(p);
                self.open_segment(index, offset, cut);
            }
        }
        true
    }
    // A failed refresh may have superseded a pending seek. Recheck the
    // clip on the retained archive before requesting another decoder.
    fn resume_pending_seek(&self) {
        let p = self.player.borrow();
        if p.feed.is_none() && p.active < p.clips.len() {
            let (i, offset) = (p.active, p.seek.unwrap_or(0.));
            drop(p);
            self.show_clip(i, offset);
        }
    }
    fn show_clip(&self, i: usize, offset: f64) {
        self.open_segment(i, offset, None);
    }
    fn open_segment(&self, i: usize, offset: f64, covered: Option<f64>) {
        self.deferred_decoder.set(false);
        self.frames.clear();
        let old = self.player.borrow_mut().feed.take();
        if let Some(feed) = old {
            self.holder.remove(&feed.widget);
            self.parked.replace(Some(feed.park()));
        }
        let db = self.archive.borrow();
        let Some(a) = db.as_ref() else { return };
        let clips = {
            let mut p = self.player.borrow_mut();
            p.active = i;
            p.finished = false;
            // A scrub within this clip may update the target before it opens.
            p.queue_seek(Some(offset), false);
            // Let the pending refresh reconcile this target with the latest
            // clips, even if a segment ends or we scrub across a boundary.
            if self.clip_list.get() == ClipList::Refreshing {
                return;
            }
            p.advancing = covered.is_some();
            p.clips.clone()
        };
        let weak = self.weak.clone();
        self.reader.request_private(
            a,
            &self.cfg,
            std::time::Duration::from_secs(10),
            move |archive, active| {
                open_transition(
                    (i, offset),
                    covered,
                    clips.iter().map(|clip| (clip.start, clip.end)),
                    |index| {
                        anyhow::ensure!(active(), "Playback canceled");
                        Ok(archive
                            .open_clip_active(&clips[index], active)
                            .map(PlaybackFile::inspect)
                            .ok())
                    },
                )
            },
            move |result| {
                let Some(review) = weak.upgrade() else { return };
                let (index, target, file) = match result {
                    Some(Transition::Open(index, target, file)) => (index, target, file),
                    Some(Transition::Advance(at)) if review.player.borrow().advancing => {
                        // A pending scrub owns the next read. The provisional
                        // segment has no decoder, even for a same-clip seek.
                        review.player.borrow_mut().finished = true;
                        if review.event_bar.seeking() || review.timeline.dragging() {
                            return;
                        }
                        if let Some(event) = review.event_bar.current().filter(|e| at < e.exact_end)
                        {
                            review.shift_window(event, at, false, true);
                            return;
                        }
                        review.blank("Cannot open video");
                        return;
                    }
                    _ => {
                        review.blank("Cannot open video");
                        return;
                    }
                };
                // A scrub on the provisional clip supersedes automatic
                // advance, even when it requests the same offset.
                let player = review.player.borrow();
                let target = if index == i {
                    player.seek.unwrap_or(target)
                } else if player.advancing {
                    target
                } else {
                    drop(player);
                    review.blank("Cannot open video");
                    return;
                };
                drop(player);
                review.start_clip(index, target, Some(file));
            },
        );
    }
    fn start_clip(&self, i: usize, offset: f64, file: Option<PlaybackFile>) {
        let Some(file) = file else {
            self.blank("Cannot open video");
            return;
        };
        // Reuse only if READY completed before the new file opened and
        // both descriptors have the same verified stream format.
        let ready = self
            .parked
            .take()
            .and_then(|mut ready| ready.try_recv().ok());
        let file = if let Some(mut feed) = ready {
            match feed.reopen(file) {
                Ok(()) => return self.attach_clip(i, offset, feed),
                Err(file) => file,
            }
        } else {
            file
        };
        {
            // Retain scrubs and pause changes while a slot becomes available.
            let mut p = self.player.borrow_mut();
            p.active = i;
            p.finished = false;
            p.queue_seek(Some(offset), false);
        }
        let weak = self.weak.clone();
        let wait = playback_slot(move |slot| {
            let Some(review) = weak.upgrade() else { return };
            let Some(slot) = slot else {
                if review.scanning.borrow().is_some() {
                    // Refresh still needs the previous clips and latest seek
                    // to reconcile the playhead once the index arrives.
                    review.deferred_decoder.set(true);
                } else {
                    review.blank("Playback decoders busy. Try again.");
                }
                return;
            };
            let p = review.player.borrow();
            let offset = p.seek.unwrap_or(offset);
            let result = Feed::recording(
                &review.cfg,
                &review.cfg.camera[p.camera],
                file,
                p.zoom,
                slot,
            );
            drop(p);
            match result {
                Ok(feed) => review.attach_clip(i, offset, feed),
                Err(_) => review.blank("Cannot open video"),
            }
        });
        if let Some(wait) = wait {
            self.reader.await_decoder(wait);
        }
    }
    fn attach_clip(&self, i: usize, offset: f64, mut f: Feed) {
        let mut p = self.player.borrow_mut();
        let weak = self.weak.clone();
        f.watch_playback(move |message| {
            if let Some(review) = weak.upgrade() {
                review.update_playback(Some(message));
            }
        });
        if f.widget.parent().is_none() {
            self.holder.pack_start(&f.widget, true, true, 0);
        }
        p.zoom = f.current_zoom();
        self.show_zoom(p.zoom.scale());
        f.widget.show();
        p.active = i;
        p.finished = false;
        // Let the first seek set the speed before the new clip starts moving.
        let target = (offset > 0. || p.paused || self.rate() != 1.).then_some(offset);
        p.queue_seek(target, false);
        if p.seek.is_some() {
            f.preroll();
        } else {
            f.start();
        }
        p.feed = Some(f);
        self.play
            .set_image(Some(&icon(if p.paused { "play" } else { "pause" }, 17)));
    }
    fn show_zoom(&self, scale: f64) {
        self.reset.set_visible(scale > 1.);
        if scale > 1. {
            self.reset.set_label(&format!("{scale:.1}×"));
        }
    }
    fn zoom(&self, change: zoom::Adjustment) -> bool {
        let mut p = self.player.borrow_mut();
        if p.finished {
            return false;
        }
        let refresh = p.paused && p.seek.is_none();
        let Some(feed) = p.feed.as_mut() else {
            return false;
        };
        let Some(scale) = feed.zoom(change) else {
            return false;
        };
        let zoom = feed.current_zoom();
        // GL transforms need a new preroll. Software zoom redraws the current frame.
        if refresh && feed.hw && !feed.waiting() {
            let shown = feed.displayed_time();
            let target = shown.or_else(|| feed.position()).unwrap_or_else(|| {
                (self.scale.value() + p.clips[0].start - p.clips[p.active].start).max(0.)
            });
            p.queue_seek(Some(target), shown.is_some());
        }
        p.zoom = zoom;
        if matches!(change, zoom::Adjustment::Scroll(..)) {
            self.show_zoom(scale);
        }
        true
    }
    fn rate(&self) -> f64 {
        SPEEDS[self.speed.active().unwrap_or(NORMAL) as usize]
    }

    pub fn adjust_speed(&self, direction: i32) {
        let index = self.speed.active().unwrap_or(NORMAL);
        let next = if direction == 0 {
            NORMAL
        } else {
            index
                .saturating_add_signed(direction)
                .min(SPEEDS.len() as u32 - 1)
        };
        self.speed.set_active(Some(next));
    }

    fn apply_speed(&self) {
        let mut p = self.player.borrow_mut();
        // The latest speed applies to an in-flight seek or the next clip.
        if p.finished || p.seek.is_some() {
            return;
        }
        let Some(f) = p.feed.as_ref() else { return };
        let elapsed = self.scale.value() + p.clips[0].start - p.clips[p.active].start;
        let shown = if p.paused { f.displayed_time() } else { None };
        let offset = shown.or_else(|| f.position());
        p.queue_seek(Some(offset.unwrap_or(elapsed).max(0.)), shown.is_some());
    }

    pub fn toggle(&self) {
        self.timeline.cancel_seek();
        self.frames.cancel();
        let mut p = self.player.borrow_mut();
        if p.clips.is_empty() {
            return;
        }
        if p.finished {
            p.paused = false;
            drop(p);
            if let Some(event) = self.event_bar.current() {
                let start = event.exact_start;
                self.shift_window(event, start, false, false);
            } else {
                self.show_clip(0, 0.);
            }
            return;
        }
        p.paused = !p.paused;
        if let Some(f) = &p.feed {
            let _ = f.pipeline.set_state(playback_state(p.paused, p.seek));
        }
        self.play
            .set_image(Some(&icon(if p.paused { "play" } else { "pause" }, 17)));
    }
    pub fn jump(&self, delta: f64) {
        self.timeline.cancel_seek();
        let target = self.scale.value() + delta;
        if let Some(event) = self.event_bar.current() {
            if target < 0. || target >= self.timeline.duration() {
                let start = self.player.borrow().clips[0].start;
                let when = (start + target).clamp(event.exact_start, event.exact_end);
                self.shift_window(event, when, delta < 0., false);
                return;
            }
        }
        self.scrub(
            target.clamp(0., self.scale.adjustment().upper()),
            delta < 0.,
        );
    }
    // The lower timeline always describes exactly the clips that can be
    // copied. Reopen against the same store and catalog for each window.
    fn shift_window(&self, event: Event, at: f64, backwards: bool, advancing: bool) {
        // A failed refresh keeps the last event and playing feed. It can
        // still request a fresh window, but only that successful read may
        // restore Save and the other controls that require verified clips.
        if advancing && self.event_bar.seeking() {
            return;
        }
        let available = self.clip_list.get() == ClipList::Ready
            || (self.clip_list.get() == ClipList::Unavailable
                && self.event_bar.current().is_some());
        if self.comparing() || self.scanning.borrow().is_some() || !available {
            return;
        }
        let db = self.archive.borrow();
        let Some(index) = db.as_ref() else { return };
        self.clip_list.set(ClipList::Opening);
        self.timeline.cancel_seek();
        self.event_bar.cancel_seek();
        self.scale.set_sensitive(false);
        self.event_bar.scale.set_sensitive(false);
        self.play.set_sensitive(false);
        self.save.set_sensitive(false);
        self.clear_feed();
        self.name.set_text("Opening event window…");
        let mut cam = self.cfg.camera[event.camera].clone();
        cam.url.clear();
        let weak = self.weak.clone();
        self.reader.request_private(
            index,
            &self.cfg,
            std::time::Duration::from_secs(10),
            move |archive, _| Selection::window(archive, &cam, event, at, backwards, advancing),
            move |result| {
                let Some(review) = weak.upgrade() else { return };
                let refresh = review.refresh_after_window.take();
                if let Some(selection) = result {
                    review.install_window(selection);
                } else {
                    review.blank("Event window unavailable. Refresh and try again.");
                }
                if refresh {
                    review.refresh();
                }
            },
        );
    }

    fn install_window(&self, selection: Selection) {
        let Selection {
            event,
            clips,
            index,
            offset,
            file,
        } = selection;
        self.describe(&event, &clips);
        let at = clips[index].start + offset;
        self.scale.set_value(at - clips[0].start);
        self.event_bar.position(at);
        self.scale.set_sensitive(true);
        self.play.set_sensitive(true);
        self.clip_list.set(ClipList::Ready);
        self.player.borrow_mut().clips = Arc::new(clips);
        self.start_clip(index, offset, file);
    }

    fn scrub(&self, value: f64, backwards: bool) {
        let p = self.player.borrow();
        if p.clips.is_empty() {
            return;
        }
        let when = p.clips[0].start + value;
        let intervals = p.clips.iter().map(|clip| (clip.start, clip.end));
        let Some((i, offset)) = seek_target(intervals, when, backwards) else {
            return;
        };
        drop(p);
        self.seek_clip(i, offset, false);
    }

    fn seek_clip(&self, i: usize, offset: f64, frame: bool) {
        // The old window remains visible until its replacement arrives.
        // A keyboard seek must not cancel the read that owns the controls.
        if self.clip_list.get() == ClipList::Opening {
            return;
        }
        self.event_bar.cancel_seek();
        self.frames.cancel();
        let mut p = self.player.borrow_mut();
        let Some(clip) = p.clips.get(i) else { return };
        self.scale.set_value(clip.start - p.clips[0].start + offset);
        self.event_bar.position(clip.start + offset);
        if i == p.active && !p.finished {
            if p.seek.is_some() || p.feed.as_ref().is_some_and(Feed::waiting) {
                p.queue_seek(Some(offset), frame);
            } else if let Some(f) = &mut p.feed {
                if !f.seek_at_rate(offset, self.rate(), frame) {
                    drop(p);
                    self.blank("Cannot seek in this recording");
                }
            }
        } else {
            drop(p);
            self.show_clip(i, offset);
        }
    }
    fn poll_previews(&self) -> bool {
        self.archive.borrow().as_ref().is_some_and(|archive| {
            self.previews.borrow_mut().tick(
                &self.list,
                &self.scroll,
                &archive.events,
                &self.preview_gate,
            )
        })
    }
    pub fn tick(self: &Rc<Self>) {
        if !self.open.get() {
            return;
        }
        self.save.set_sensitive(self.can_save());
        self.compare.update_buttons(self);
        // The wall's 125 ms health checks should not limit thumbnail delivery.
        // Stop the fast poll as soon as visible rows have been filled.
        if !self.preview_polling.get() && self.poll_previews() {
            self.preview_polling.set(true);
            let weak = Rc::downgrade(self);
            glib::timeout_add_local(std::time::Duration::from_millis(16), move || {
                let Some(review) = weak.upgrade() else {
                    return glib::ControlFlow::Break;
                };
                if review.poll_previews() {
                    glib::ControlFlow::Continue
                } else {
                    review.preview_polling.set(false);
                    glib::ControlFlow::Break
                }
            });
        }
        self.update_playback(None);
    }

    fn update_playback(&self, message: Option<&gst::MessageRef>) {
        let mut p = self.player.borrow_mut();
        if p.finished {
            return;
        }
        let Some(f) = p.feed.as_mut() else {
            return;
        };
        let mut health = f.check_message(message);
        // Short segments may already have reached EOS on the first tick.
        // Honor the latest pending seek before advancing or finishing.
        if matches!(health, Health::Running | Health::Ended) {
            let paused = p.paused;
            if let Some((target, trim)) = p.take_seek() {
                let feed = p.feed.as_mut().unwrap();
                if !feed.seek_at_rate(target, self.rate(), trim || self.frames.exact(target)) {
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
                let motion = self.native_motion() && !self.comparing();
                if let Some((index, offset)) =
                    p.next_clip(motion || self.compare.alternate(p.camera))
                {
                    let cut = motion.then_some(p.clips[p.active].end);
                    drop(p);
                    self.open_segment(index, offset, cut);
                } else if let Some(event) = self
                    .event_bar
                    .current()
                    .filter(|event| p.clips[p.active].end < event.exact_end)
                {
                    let at = p.clips[p.active].end;
                    drop(p);
                    self.shift_window(event, at, false, true);
                } else {
                    p.finished = true;
                    self.play.set_image(Some(&icon("play", 17)));
                }
            }
            Health::Running if self.timeline.dragging() => {}
            Health::Running => {
                let first = p.clips[0].start;
                let Some(position) = p.feed.as_ref().and_then(Feed::position) else {
                    return;
                };
                let t = p.clips[p.active].start - first + position;
                self.scale.set_value(t);
                self.event_bar.position(first + t);
                self.time
                    .set_text(&self.frames.label(t, self.timeline.duration()));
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

    #[test]
    fn a_retired_window_tail_allows_automatic_playback_to_continue() {
        let tail = [(580., 590.), (590., 600.)];
        let transition = |cut| {
            open_transition((1, 0.), cut, tail.into_iter(), |i| {
                assert_eq!(i, 1);
                Ok(None::<()>)
            })
        };
        assert!(transition(None).is_err());
        assert_eq!(transition(Some(590.)).unwrap(), Transition::Advance(590.));
        assert!(
            open_transition::<()>((1, 0.), Some(590.), tail.into_iter(), |_| {
                anyhow::bail!("Playback canceled")
            })
            .is_err()
        );
    }

    #[test]
    fn only_automatic_motion_playback_skips_a_retired_segment() -> anyhow::Result<()> {
        let clips = [(0., 10.), (8., 15.), (9., 10.), (9.5, 16.), (25., 30.)];
        let advance = |end, missing| {
            open_transition((1, 2.), end, clips.into_iter(), |i| {
                assert_ne!(i, 2, "already covered");
                Ok((i != 1 && i != missing).then_some(i))
            })
        };
        assert!(advance(None, 0).is_err());
        assert_eq!(advance(Some(10.), 0)?, Transition::Open(3, 0.5, 3));
        assert_eq!(advance(Some(10.), 3)?, Transition::Open(4, 0., 4));
        Ok(())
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
    fn resume_waits_for_the_queued_seek_before_playing() -> anyhow::Result<()> {
        gst::init()?;
        let pipeline = gst::parse::launch("videotestsrc ! fakesink sync=true")?
            .downcast::<gst::Pipeline>()
            .unwrap();
        let wait = gst::ClockTime::from_seconds(3);
        let states = (|| -> anyhow::Result<_> {
            pipeline.set_state(gst::State::Paused)?;
            // Resume while the newly attached clip still has a seek queued.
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
    fn playback_skips_overlaps_and_can_seek_both_ways_across_gaps() {
        let parts = [(10., 20.), (11., 12.), (18., 23.), (35., 39.), (36., 37.)];
        // A mark in the nested [11,12) clip must return to the outer tail.
        assert_eq!(next_unseen(parts.into_iter(), 12.), Some((0, 2.)));
        assert_eq!(next_unseen(parts[1..].iter().copied(), 20.), Some((1, 2.)));
        assert_eq!(next_unseen(parts[3..].iter().copied(), 23.), Some((0, 0.)));
        assert_eq!(next_unseen(parts[4..].iter().copied(), 39.), None);
        assert_eq!(seek_target(parts.into_iter(), 14., false), Some((0, 4.)));
        assert_eq!(seek_target(parts.into_iter(), 20., false), Some((2, 2.)));
        assert_eq!(seek_target(parts.into_iter(), 25., false), Some((3, 0.)));
        assert_eq!(seek_target(parts.into_iter(), 25., true), Some((2, 4.9)));
        assert_eq!(seek_target(parts.into_iter(), 39., false), Some((3, 3.9)));
        assert_eq!(
            seek_target([(0., 0.125)].into_iter(), 0.100, false),
            Some((0, 0.100))
        );
        assert_eq!(
            seek_target([(1., 1.04)].into_iter(), 1.04, false),
            Some((0, 0.))
        );
    }
    #[test]
    fn retry_keeps_the_auto_selected_source_until_a_new_search() {
        for native in [true, false] {
            let failed = Filters::default().for_retry(native);
            let widgets = || Filters {
                native: Some(!native),
                ..Filters::default()
            };
            let (retry, _) = Filters::request(Some((failed.clone(), false)), true, widgets);
            assert_eq!(retry.native, Some(native));
            let (fresh, _) = Filters::request(Some((failed, false)), false, widgets);
            assert_eq!(fresh.native, Some(!native));
        }
    }

    #[test]
    fn retry_keeps_an_alert_until_success_or_a_new_search() {
        let failed = || {
            Some((
                Filters {
                    camera: Some(3),
                    native: Some(true),
                    on_load: OnLoad::Jump(Target::Alert(789)),
                    ..Filters::default()
                },
                false,
            ))
        };
        let widgets = || Filters {
            hour: Some(9),
            ..Filters::default()
        };
        let (retry, preserve) = Filters::request(failed(), true, widgets);
        assert!(!preserve && matches!(retry.on_load, OnLoad::Jump(Target::Alert(789))));
        assert_eq!(
            (retry.camera, retry.native, retry.hour),
            (Some(3), Some(true), None)
        );
        for (previous, refresh) in [(failed(), false), (None, true)] {
            let (fresh, preserve) = Filters::request(previous, refresh, widgets);
            assert!(matches!(fresh.on_load, OnLoad::Play));
            assert_eq!((fresh.hour, preserve), (Some(9), refresh));
        }
    }

    #[test]
    fn hour_selection_distinguishes_all_hours_from_midnight() {
        let mut f = Filters {
            hour: Some(0),
            ..Filters::default()
        };
        assert_eq!(f.query(), DesktopFilter::default());
        f.hour = Some(1);
        assert_eq!(f.query().hour, Some(0));
        f.hour = Some(24);
        assert_eq!(f.query().hour, Some(23));
        assert_eq!(date_label("2024-02-29"), local_day_label_for_test());
        fn local_day_label_for_test() -> String {
            glib::DateTime::from_utc(2024, 2, 29, 0, 0, 0.)
                .unwrap()
                .format("%b %-d, %Y")
                .unwrap()
                .to_string()
        }
    }

    #[test]
    fn long_recordings_and_local_date_filters_use_consistent_times() {
        assert_eq!(stamp(3599.9), "59:59");
        assert_eq!(stamp(3601.), "1:00:01");
        assert_eq!(stamp(86460.), "24:01:00");
        let utc = glib::TimeZone::utc();
        assert_eq!(in_zone(0, "%Y-%m-%d %H", &utc), "1970-01-01 00");
        assert_eq!(in_zone(-1, "%Y-%m-%d %H", &utc), "1969-12-31 23");
        assert_eq!(in_zone(0, "%-d", &utc), "1");
    }
    #[test]
    fn imported_detections_in_the_same_second_retain_their_own_selection() {
        let first = Event {
            row: None,
            id: Some("guest".into()),
            camera: 1,
            label: "person".into(),
            start: 100,
            end: 110,
            exact_start: 100.,
            exact_end: 110.,
            duration: 10.,
            thumbnail: None,
        };
        let mut second = Event {
            id: Some("courier".into()),
            ..first.clone()
        };
        let events = [first, second.clone()];
        second.end += 10;
        assert_eq!(refreshed_position(&events, &[0, 1], &second), Some(1));
        assert_eq!(refreshed_position(&events, &[0], &second), None);
        let mut repeated = vec![second.clone(); 4];
        repeated[0].exact_start = 200.;
        repeated[0].start = 200;
        repeated[1].exact_start = 100.5;
        repeated[2].label = "car".into();
        repeated[3].exact_end += 1.;
        assert_eq!(refreshed_position(&repeated, &[0, 1, 2, 3], &second), None);
        repeated.push(second.clone());
        assert_eq!(
            refreshed_position(&repeated, &[0, 1, 2, 3, 4], &second),
            Some(4)
        );
        repeated[4].exact_end += 5.;
        assert_eq!(
            refreshed_position(&repeated, &[0, 1, 2, 3, 4], &second),
            None
        );
    }

    #[test]
    fn retention_requires_the_same_verified_recording_and_an_in_range_cursor() -> anyhow::Result<()>
    {
        let temp = tempfile::tempdir()?;
        let mut cfg = Config::parse(include_str!("../cameras.example.toml"))?;
        cfg.store = Some(temp.path().to_owned());
        let db = rusqlite::Connection::open(temp.path().join("index.db"))?;
        db.execute_batch(
            "CREATE TABLE recordings(camera,path,start_time,end_time);
             INSERT INTO recordings VALUES ('gate','a.mp4',100,110),('gate','b.mp4',110,120);",
        )?;
        for name in ["a.mp4", "b.mp4"] {
            std::fs::write(temp.path().join(name), b"fixture")?;
        }
        let archive = Archive::motion_reader(&cfg)?;
        let list = || archive.clips(&cfg.camera[0], 100, 120);
        let old = list()?;
        db.execute("DELETE FROM recordings WHERE start_time=100", [])?;
        let retained = list()?;
        assert_eq!(retained_clip(&retained, &old[1], 5.), Some(0));
        assert_eq!(retained_clip(&retained, &old[1], 10.), None);
        std::fs::write(temp.path().join("b.mp4"), b"replacement")?;
        assert_eq!(retained_clip(&list()?, &old[1], 5.), None);
        Ok(())
    }

    #[test]
    #[ignore = "requires a disposable GTK display and exclusive playback slots"]
    fn long_event_bar_seeks_across_windows_and_refresh_keeps_the_playhead() -> anyhow::Result<()> {
        use std::time::Duration;
        gtk::init()?;
        let ctx = glib::MainContext::default();
        let wait = |ready: &dyn Fn() -> bool| {
            ctx.block_on(async {
                glib::future_with_timeout(Duration::from_secs(3), async {
                    while !ready() {
                        glib::timeout_future(Duration::from_millis(5)).await;
                    }
                })
                .await
            })
        };
        // Occupy every slot so no decoder can start on these fixture bytes.
        let slots = Rc::new(RefCell::new(Vec::new()));
        for _ in 0..4 {
            let held = slots.clone();
            assert!(playback_slot(move |p| held.borrow_mut().push(p.unwrap())).is_none());
        }
        let temp = tempfile::tempdir()?;
        let mut cfg = Config::parse(include_str!("../cameras.example.toml"))?;
        cfg.store = Some(temp.path().to_owned());
        let db = rusqlite::Connection::open(temp.path().join("index.db"))?;
        db.execute_batch(
            "CREATE TABLE recordings(camera,path,start_time,end_time);
           WITH RECURSIVE segment(t) AS (VALUES(0) UNION ALL SELECT t+10 FROM segment WHERE t<7190)
           INSERT INTO recordings SELECT 'gate','a.mp4',t,t+10 FROM segment;
           CREATE TABLE motion_events(camera,start_time,end_time);
           INSERT INTO motion_events VALUES('gate',0,7200);",
        )?;
        std::io::copy(
            &mut frames::fixture()?,
            &mut std::fs::File::create(temp.path().join("a.mp4"))?,
        )?;
        let window = gtk::Window::new(gtk::WindowType::Toplevel);
        let copies = Copies::new(&window, temp.path().join("test.toml"));
        let review = Review::new(Rc::new(cfg), None, false, copies);
        window.set_default_size(1152, 720);
        window.add(&review.view);
        window.show_all();
        review.enter(None, false, None);
        wait(&|| review.clip_list.get() == ClipList::Ready)?;
        assert!(review.event_bar.widget.is_visible());
        assert_eq!(review.event_bar.scale.adjustment().upper(), 7200.);
        assert_eq!(review.timeline.duration(), 600.);
        review.toggle();
        // A segment retired after discovery must not hide the next
        // window. Hold all decoder slots and exercise the real reader.
        db.execute("DELETE FROM recordings WHERE start_time=590", [])?;
        review.open_segment(59, 0., Some(590.));
        wait(&|| review.event_bar.scale.value() == 600.)?;
        assert!(review.player.borrow().paused);
        db.execute("INSERT INTO recordings VALUES('gate','a.mp4',590,600)", [])?;
        review.shift_window(review.event_bar.current().unwrap(), 0., false, false);
        wait(&|| review.clip_list.get() == ClipList::Ready)?;
        let seek = |when: f64| {
            review
                .event_bar
                .scale
                .emit_by_name::<bool>("change-value", &[&gtk::ScrollType::Jump, &when]);
        };
        // The generated segment's last PTS is 1.96. Period verifies and
        // installs the next window without resuming playback or rounding.
        review.scrub(591.96, false);
        db.execute(
            "UPDATE recordings SET path='missing.mp4' WHERE start_time>=600",
            [],
        )?;
        let previous = review.player.borrow().seek;
        review.step_frame(false);
        wait(&|| !review.frames.pending())?;
        assert_eq!(review.player.borrow().seek, previous);
        assert_eq!(review.event_bar.scale.value(), 591.96);
        assert!(review.player.borrow().paused);
        db.execute(
            "UPDATE recordings SET path='a.mp4' WHERE start_time>=600",
            [],
        )?;
        review.step_frame(false);
        wait(&|| review.frames.cursor() == Some(0.))?;
        assert!(review.player.borrow().paused);
        assert_eq!(review.event_bar.scale.value(), 600.);
        assert_eq!(review.player.borrow().seek, Some(0.));
        // The first frame in a later window has no preceding loaded clip.
        review.shift_window(review.event_bar.current().unwrap(), 3690., false, false);
        wait(&|| review.clip_list.get() == ClipList::Ready)?;
        review.scrub(0., false);
        let before = review.player.borrow().clips[0].start;
        assert_eq!(before, 3390.);
        db.execute(
            "UPDATE recordings SET path='missing.mp4' WHERE start_time<3390",
            [],
        )?;
        review.step_frame(true);
        wait(&|| !review.frames.pending())?;
        assert_eq!(review.event_bar.scale.value(), before);
        assert!(review.player.borrow().paused);
        db.execute(
            "UPDATE recordings SET path='a.mp4' WHERE start_time<3390",
            [],
        )?;
        review.step_frame(true);
        wait(&|| !review.frames.pending())?;
        assert_eq!(review.event_bar.scale.value(), 3381.96);
        assert!(review.player.borrow().paused);
        // A queued EOS must not replace a newer Full event request.
        seek(900.);
        review.shift_window(review.event_bar.current().unwrap(), 3690., false, true);
        assert!(review.clip_list.get() == ClipList::Ready);
        wait(&|| {
            review
                .player
                .borrow()
                .clips
                .first()
                .is_some_and(|c| c.start == 600.)
        })?;
        assert_eq!(review.event_bar.scale.value(), 900.);
        review.shift_window(review.event_bar.current().unwrap(), 105., false, false);
        wait(&|| review.clip_list.get() == ClipList::Ready)?;
        // Before debounce, F5 discards an uncommitted slider position.
        review.scrub(105., false);
        seek(800.);
        review.prepare_replay();
        assert_eq!(review.event_bar.scale.value(), 105.);
        ctx.block_on(glib::timeout_future(Duration::from_millis(150)));
        assert_eq!(review.event_bar.scale.value(), 105.);
        assert!(review.player.borrow().paused);
        seek(800.);
        review.refresh();
        assert_eq!(review.event_bar.scale.value(), 105.);
        wait(&|| review.scanning.borrow().is_none() && review.clip_list.get() == ClipList::Ready)?;
        ctx.block_on(glib::timeout_future(Duration::from_millis(150)));
        assert_eq!(review.event_bar.scale.value(), 105.);
        // Once the timer has issued the window read, let that seek finish
        // before Refresh reconciles the newly committed position.
        review.shift_window(review.event_bar.current().unwrap(), 3690., false, false);
        review.refresh();
        assert!(review.scanning.borrow().is_none());
        wait(&|| review.scanning.borrow().is_none() && review.clip_list.get() == ClipList::Ready)?;
        assert_eq!(review.event_bar.scale.value(), 3690.);
        seek(800.);
        seek(3680.);
        wait(&|| {
            let p = review.player.borrow();
            p.clips
                .get(p.active)
                .is_some_and(|clip| clip.start == 3680.)
        })?;
        assert!(review.player.borrow().paused);
        review.jump(10.);
        review.refresh();
        wait(&|| review.scanning.borrow().is_none() && review.clip_list.get() == ClipList::Ready)?;
        assert_eq!(review.event_bar.scale.value(), 3690.);
        assert_eq!(review.player.borrow().clips.len(), 60);
        let end = review.player.borrow().clips.last().unwrap().end;
        // A failed second-stage refresh retains the old window for
        // playback only. EOS can still open verified clips beyond it.
        review.clip_list.set(ClipList::Refreshing);
        review.selected_clips(None);
        assert!(!review.can_save());
        review.shift_window(review.event_bar.current().unwrap(), end, false, true);
        assert!(review.clip_list.get() == ClipList::Opening);
        // A key arriving during the read must not reopen an old clip.
        review.jump(10.);
        assert_eq!(review.event_bar.scale.value(), 3690.);
        wait(&|| review.clip_list.get() == ClipList::Ready)?;
        assert_eq!(review.event_bar.scale.value(), end);
        assert!(review.player.borrow().paused);
        // A newer keyboard seek supersedes the debounced event slider.
        seek(800.);
        review.jump(10.);
        ctx.block_on(glib::timeout_future(Duration::from_millis(180)));
        assert_eq!(review.event_bar.scale.value(), end + 10.);
        review.scrub(2., false);
        review.jump(-10.);
        wait(&|| review.clip_list.get() == ClipList::Ready)?;
        assert_eq!(review.event_bar.scale.value(), end - 308.);
        // The second seek still belongs to this event, but lies beyond
        // the window requested by Refresh. Preserve its exact offset.
        let start = review.player.borrow().clips[0].start;
        review.scrub(50., false);
        review.select(0, true);
        review.scrub(500.125, false);
        wait(&|| review.clip_list.get() != ClipList::Refreshing)?;
        assert!(review.clip_list.get() == ClipList::Ready);
        assert_eq!(review.event_bar.scale.value(), start + 500.125);
        assert_eq!(review.player.borrow().seek, Some(0.125));
        db.execute("DELETE FROM recordings", [])?;
        review.select(0, true);
        wait(&|| review.clip_list.get() != ClipList::Refreshing)?;
        assert!(review.player.borrow().clips.is_empty());
        assert!(review.list.selected_row().is_none());
        assert!(review.name.text().contains("expired"));
        // Inspect immediately, before any worker result can reach GTK.
        let mut filters = review.filters();
        filters.day = Some("2025-10-01".into());
        filters.kind = Some("person".into());
        review.scan(filters, false);
        assert_eq!(review.days.active_id().as_deref(), Some("2025-10-01"));
        assert_eq!(review.kind.active_id().as_deref(), Some("person"));
        wait(&|| review.scanning.borrow().is_none())?;
        let mut filters = review.filters();
        filters.day = None;
        filters.kind = None;
        review.scan(filters, false);
        assert!(review.days.active_id().is_none() && review.kind.active_id().is_none());
        review.leave();
        assert!(review.event_bar.current().is_none());
        Ok(())
    }

    #[test]
    #[ignore = "requires a disposable GTK display and exclusive playback slots"]
    fn refresh_preserves_a_seek_when_the_previous_decoder_wait_expires() -> anyhow::Result<()> {
        use std::time::Duration;
        gtk::init()?;
        let ctx = glib::MainContext::default();
        let wait = |ready: &dyn Fn() -> bool| {
            ctx.block_on(async {
                glib::future_with_timeout(Duration::from_secs(3), async {
                    while !ready() {
                        glib::timeout_future(Duration::from_millis(5)).await;
                    }
                })
                .await
            })
        };
        // Occupy every slot so no decoder can start on these fixture bytes.
        let slots = Rc::new(RefCell::new(Vec::new()));
        for _ in 0..4 {
            let held = slots.clone();
            assert!(playback_slot(move |p| held.borrow_mut().push(p.unwrap())).is_none());
        }
        let temp = tempfile::tempdir()?;
        let mut cfg = Config::parse(include_str!("../cameras.example.toml"))?;
        cfg.store = Some(temp.path().to_owned());
        let db = rusqlite::Connection::open(temp.path().join("index.db"))?;
        db.execute_batch(
            "CREATE TABLE recordings(camera,path,start_time,end_time);
             INSERT INTO recordings VALUES ('gate','a.mp4',100,110);",
        )?;
        std::fs::write(temp.path().join("a.mp4"), b"fixture")?;
        let window = gtk::Window::new(gtk::WindowType::Toplevel);
        let copies = Copies::new(&window, temp.path().join("test.toml"));
        let review = Review::new(Rc::new(cfg), None, true, copies);
        review.enter(None, false, None);
        wait(&|| review.clip_list.get() == ClipList::Ready)?;
        review.toggle();
        review.scrub(4.125, false);
        for success in [true, false] {
            // Arm the real slot timeout, then start Refresh immediately
            // before GTK delivers it. Keep the scan in its first stage.
            ctx.block_on(glib::timeout_future(Duration::from_millis(50)));
            std::thread::sleep(Duration::from_millis(2050));
            let gate = review.scan_gate.clone().try_acquire_owned()?;
            review.refresh();
            wait(&|| review.deferred_decoder.get() || review.player.borrow().clips.is_empty())?;
            assert!(review.scanning.borrow().is_some());
            assert_eq!(review.player.borrow().clips.len(), 1);
            assert!(review.player.borrow().paused);
            let at = if success { 5.25 } else { 6.375 };
            review.scrub(at, false);
            if !success {
                review.scan_gate.close();
            }
            drop(gate);
            wait(&|| {
                review.scanning.borrow().is_none() && review.clip_list.get() == ClipList::Ready
            })?;
            let player = review.player.borrow();
            assert!(player.paused);
            assert_eq!(player.seek, Some(at));
            assert_eq!(review.scale.value(), at);
        }
        // Even a failed scan must resume the old seek. A second timeout
        // after Refresh ends still reports the usual decoder pressure.
        wait(&|| review.player.borrow().clips.is_empty())?;
        assert_eq!(
            review.name.text().as_str(),
            "Playback decoders busy. Try again."
        );
        review.leave();
        Ok(())
    }

    #[test]
    fn recordings_refresh_tracks_its_camera_and_five_minute_bucket() {
        let event = |start: i64, camera| Event {
            row: None,
            id: None,
            camera,
            label: "footage".into(),
            start,
            end: start + 1,
            exact_start: start as f64,
            exact_end: (start + 1) as f64,
            duration: 1.,
            thumbnail: None,
        };
        let events = [event(305, 1), event(600, 0), event(599, 0)];
        assert_eq!(
            refreshed_position(&events, &[0, 1, 2], &event(305, 0)),
            Some(2)
        );
        assert_eq!(
            refreshed_position(&events, &[0, 1, 2], &event(299, 0)),
            None
        );
    }

    #[test]
    fn refreshing_retains_the_same_event_across_page_boundaries() {
        let selected = Event {
            row: None,
            id: None,
            camera: 2,
            label: "motion".into(),
            start: 1234,
            end: 1255,
            exact_start: 1234.,
            exact_end: 1255.,
            duration: 21.,
            thumbnail: None,
        };
        let mut events = vec![
            Event {
                camera: 1,
                ..selected.clone()
            };
            PAGE
        ];
        events.push(selected.clone());
        let visible = (0..events.len()).collect::<Vec<_>>();
        assert_eq!(refreshed_position(&events, &visible, &selected), Some(PAGE));
        events[PAGE].exact_start = 1244.;
        events[PAGE].start = 1244;
        assert_eq!(refreshed_position(&events, &visible, &selected), None);
        assert_eq!(
            surviving_motion(&events, &visible, &selected, 1244., 5.),
            Some(PAGE)
        );
        assert_eq!(
            surviving_motion(&events, &visible, &selected, 1234., 5.),
            None
        );
        assert_eq!(
            surviving_motion(&events, &visible, &selected, 1244., 11.),
            None
        );
        // Adding a precise PTS to an epoch can round up to the exclusive end.
        assert_eq!(
            surviving_motion(&events, &visible, &selected, 1244., 11_f64.next_down()),
            Some(PAGE)
        );
        events[PAGE] = selected.clone();
        events[PAGE].end += 10;
        assert_eq!(refreshed_position(&events, &visible, &selected), Some(PAGE));
        assert_eq!(
            refreshed_position(&events, &visible[..PAGE], &selected),
            None
        );
    }
}
