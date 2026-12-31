//! Re-run a saved segment against a draft. The reader verifies each clip
//! before handing it to an isolated decoder. Playback and recording are independent.
mod decode;

use super::*;
use crate::zone_editor::{Draft, Editor};
use anyhow::ensure;
use decode::Frame;
use gtk::{
    gdk_pixbuf::{Pixbuf, PixbufLoader},
    DrawingArea, Overlay, Window,
};
use kestrel_wall::zones;
use std::{
    path::PathBuf,
    time::{Duration, Instant},
};

// Zone publication may outlive a dismissed dialog. Keep those waits
// independent from analysis so practice replays can still decode.
static DRAFT_READS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(2);

fn settings<T: Send + 'static>(
    active: &dyn Fn() -> bool,
    load: impl FnOnce(&dyn Fn() -> bool) -> anyhow::Result<T> + Send + 'static,
) -> anyhow::Result<T> {
    super::isolated("replay-settings", DRAFT_READS.try_acquire()?, active, load)
}

const BUSY: &str = "Motion settings are busy. Close this window and try Test zones again.";
const DECODER_BUSY: &str =
    "Replay decoders are busy. Close this window and try the same segment again.";
enum Decoded {
    Ready(Vec<Frame>, String, anyhow::Result<Option<Box<Draft>>>),
    Busy,
}
fn replay_result(
    result: Result<Option<Decoded>, glib::FutureWithTimeoutError>,
) -> Result<(Vec<Frame>, String, Option<Draft>), &'static str> {
    let decoded = result
        .map_err(|_|"Testing this segment timed out. Close this window and try again.")?
        .ok_or("Couldn’t test this segment. Choose an available H.264 or H.265 recording up to 30 seconds long.")?;
    match decoded {
        Decoded::Ready(frames, name, settings) => Ok((
            frames,
            name,
            settings.map_err(|_| BUSY)?.map(|draft| *draft),
        )),
        Decoded::Busy => Err(DECODER_BUSY),
    }
}

pub struct Replay {
    pub button: Button,
    config: Option<PathBuf>,
    window: Window,
    body: BoxUi,
    state: Label,
    heading: Label,
    reader: Reader,
    session: RefCell<Option<Rc<Session>>>,
    resume: RefCell<Weak<Review>>,
}

impl Replay {
    pub fn new(parent: &Window, config: Option<PathBuf>) -> Rc<Self> {
        let open = button(
            "zones",
            "Test zones",
            "Try motion zones on the current recorded segment  (Z)",
        );
        class(&open, "outline");
        open.show_all();
        open.hide();
        open.set_no_show_all(true);
        open.set_sensitive(false);
        let window = Window::new(gtk::WindowType::Toplevel);
        window.set_title("Kestrel · Test zones");
        window.set_transient_for(Some(parent));
        window.set_destroy_with_parent(true);
        window.set_modal(true);
        window.set_decorated(false);
        window.set_type_hint(gdk::WindowTypeHint::Dialog);
        window.set_position(gtk::WindowPosition::CenterOnParent);
        class(&window, "sharing");
        let root = col(0);
        let header = row(10);
        header.set_border_width(10);
        header.add(&icon("zones", 18));
        header.add(&label("Test zones", "heading"));
        let heading = label("", "zone-copy");
        heading.set_xalign(0.);
        heading.set_ellipsize(gtk::pango::EllipsizeMode::End);
        header.pack_start(&heading, true, true, 0);
        let close = button("close", "", "Close without saving  (Esc)");
        close.set_can_focus(true);
        class(&close, "outline");
        header.add(&close);
        root.add(&header);
        root.add(&gtk::Separator::new(Orientation::Horizontal));
        let body = col(0);
        let state = label("", "zone-copy");
        state.set_line_wrap(true);
        state.set_justify(gtk::Justification::Center);
        state.set_max_width_chars(54);
        body.pack_start(&state, true, true, 0);
        root.pack_start(&body, true, true, 0);
        window.add(&root);
        root.show_all();
        crate::zone_editor::guard_escape(&window, &body);
        let r = Rc::new(Self {
            button: open,
            config,
            window,
            body,
            state,
            heading,
            reader: Reader::default(),
            session: RefCell::default(),
            resume: RefCell::default(),
        });
        close.connect_clicked(glib::clone!(
            #[weak]
            r,
            move |_| r.close(false)
        ));
        r.window.connect_delete_event(glib::clone!(
            #[weak]
            r,
            #[upgrade_or]
            glib::Propagation::Stop,
            move |_, _| {
                r.close(false);
                glib::Propagation::Stop
            }
        ));
        r.window.connect_key_press_event(glib::clone!(
            #[weak]
            r,
            #[upgrade_or]
            glib::Propagation::Proceed,
            move |w, e| {
                use gdk::keys::constants as key;
                let ctrl = e.state().contains(gdk::ModifierType::CONTROL_MASK);
                let session = r.session.borrow().clone();
                match (e.keyval(), session) {
                    (key::Escape, Some(s)) if s.editor.escape() => (),
                    (key::Escape, _) => r.close(false),
                    (key::q | key::Q, _) if ctrl => {
                        r.resume.take();
                        r.close(false);
                        if let Some(parent) = w.transient_for() {
                            parent.close();
                        }
                    }
                    (key::s | key::S, _) if ctrl => r.close(true),
                    _ if w.focused_widget().is_some_and(|f| f.is::<gtk::Entry>()) => {
                        return glib::Propagation::Proceed
                    }
                    (key::z | key::Z, Some(s)) if ctrl => s.editor.undo(),
                    (key::comma, Some(s)) => s.step(-1),
                    (key::period, Some(s)) => s.step(1),
                    (key::space, Some(s))
                        if !w
                            .focused_widget()
                            .is_some_and(|f| f.is::<gtk::ToggleButton>() || f.is::<Button>()) =>
                    {
                        s.toggle()
                    }
                    _ => return glib::Propagation::Proceed,
                }
                glib::Propagation::Stop
            }
        ));
        r
    }

    fn close(self: &Rc<Self>, save: bool) {
        let session = self.session.borrow().clone();
        if save {
            if let Some(session) = session {
                let weak = Rc::downgrade(self);
                session.editor.commit(move || {
                    if let Some(replay) = weak.upgrade() {
                        replay.close(false);
                    }
                });
            }
            return;
        }
        self.reader.cancel();
        self.window.hide();
        if let Some(s) = self.session.take() {
            s.stop();
            s.editor.close();
            self.body.remove(&s.view);
        }
        if let Some(review) = self.resume.take().upgrade() {
            review.resume_after_search();
        }
    }

    pub fn open(self: &Rc<Self>, review: &Review) {
        if self.window.is_visible() || !review.replay_ready() {
            return;
        }
        review.prepare_replay();
        let player = review.player.borrow();
        let Some(clip) = player.clips.get(player.active).cloned() else {
            return;
        };
        let Some(feed) = player.feed.as_ref() else {
            return;
        };
        let offset = player
            .seek
            .or_else(|| feed.displayed_time())
            .or_else(|| feed.position())
            .unwrap_or(0.);
        let camera = player.camera;
        let resume = !player.paused && !player.finished;
        drop(player);
        if resume {
            self.resume.replace(review.weak.clone());
            review.toggle();
        }
        let archive = review.archive.borrow();
        let Some(index) = archive.as_ref() else {
            return;
        };
        let cam = review.cfg.camera[camera].clone();
        let start = clip.start;
        let stamp = local(start.floor() as i64, "%b %-d, %Y   %H:%M:%S");
        self.heading
            .set_text(&format!("Recorded segment    ·    {stamp}"));
        self.state
            .set_text("Checking this segment and sampling motion…");
        self.state.show();
        if let Some(parent) = self.window.transient_for() {
            let (w, h) = parent.size();
            let mut width = (w - 32).clamp(920, 1500);
            let mut height = (h - 28).clamp(510, 950);
            // Kiosk displays may have no window manager to keep the close
            // and save controls on-screen when the parent is oversized.
            if let Some(monitor) = parent
                .window()
                .and_then(|win| win.display().monitor_at_window(&win))
            {
                let area = monitor.workarea();
                width = width.min(area.width().max(1));
                height = height.min(area.height().max(1));
            }
            self.window.resize(width, height);
        }
        self.window.present();
        let weak = Rc::downgrade(self);
        let motion = review.cfg.is_motion(&cam.id);
        let config = self.config.clone();
        self.reader.request_private_timed(
            index,
            &review.cfg,
            decode::TIMEOUT,
            move |db, active| {
                ensure!(clip.end - start <= 30., "Long segment");
                let (file, matched) = db.open_for_replay(&clip, &cam)?;
                let Some((frames, cam)) = decode::isolated(active, move |active| {
                    let frames = decode::analyze_indexed(&file, &cam, clip.end - start, active)?;
                    ensure!(!frames.is_empty() && active(), "Empty replay");
                    Ok((frames, cam))
                })?
                else {
                    return Ok(Decoded::Busy);
                };
                let (_, minute) = initial_frame(&frames, start, offset);
                // Imported or unmatched footage is practice only. Do not wait
                // on the settings pool or read anything from the profile.
                let Some(path) = config.filter(|_| matched) else {
                    return Ok(Decoded::Ready(frames, cam.name, Ok(None)));
                };
                let name = cam.name.clone();
                // A busy settings pool is independent of a successful decode.
                let draft = settings(active, move |active| {
                    (Config::resolve(&path).ok().as_ref() == Some(&path) && active())
                        .then(|| Draft::load_at(zones::camera_path_resolved(&path, &cam), minute))
                        .transpose()
                });
                Ok(Decoded::Ready(
                    frames,
                    name,
                    draft.map(|settings| settings.map(Box::new)),
                ))
            },
            move |result| {
                let Some(r) = weak.upgrade() else { return };
                let (frames, name, draft) = match replay_result(result) {
                    Ok(data) => data,
                    Err(message) => {
                        r.state.set_text(message);
                        return;
                    }
                };
                let mode = match (draft.is_some(), motion) {
                    (true, true) => "Save updates motion detection for this camera",
                    (true, false) => "Saved zones apply in motion mode",
                    (false, _) => "Practice only    ·    Starts with default zones",
                };
                r.heading.set_text(&format!("{stamp}    ·    {mode}"));
                let (nearest, _) = initial_frame(&frames, start, offset);
                let session = Session::new(&r, frames, start, motion, draft.is_none());
                r.state.hide();
                r.body.pack_start(&session.view, true, true, 0);
                session.view.show_all();
                session.begin(&name, nearest, draft.unwrap_or_default());
                r.session.replace(Some(session));
            },
        );
    }
}

impl Review {
    pub(super) fn prepare_replay(&self) {
        self.timeline.cancel_seek();
        self.frames.cancel_lookup();
        self.cancel_event_seek();
    }

    pub fn replay_ready(&self) -> bool {
        self.open.get()
            && self.scanning.borrow().is_none()
            && self.clip_list.get() == ClipList::Ready
            && self.archive.borrow().is_some()
            && !self.compare.switching()
            && self.player.borrow().feed.is_some()
    }
}

struct Session {
    view: BoxUi,
    editor: Rc<Editor>,
    frames: Vec<Frame>,
    start: f64,
    picture: DrawingArea,
    still: RefCell<Option<Pixbuf>>,
    seek: Scale,
    clock: Label,
    play: Button,
    timer: RefCell<Option<glib::SourceId>>,
}

impl Session {
    fn new(
        owner: &Rc<Replay>,
        frames: Vec<Frame>,
        start: f64,
        motion: bool,
        practice: bool,
    ) -> Rc<Self> {
        let hit = Button::with_label("Next trigger");
        let editor = Editor::for_clip(practice, motion, &hit);
        let view = row(0);
        let display = col(0);
        view.pack_start(&display, true, true, 0);
        view.add(&editor.panel);
        let picture = DrawingArea::new();
        let overlay = Overlay::new();
        overlay.add(&picture);
        overlay.add_overlay(&editor.surface);
        display.pack_start(&overlay, true, true, 0);
        let controls = col(5);
        class(&controls, "playbar");
        let seek = Scale::with_range(
            Orientation::Horizontal,
            0.,
            frames.len().saturating_sub(1).max(1) as f64,
            1.,
        );
        seek.set_draw_value(false);
        seek.set_round_digits(0);
        seek.set_sensitive(frames.len() > 1);
        if let Some(a) = seek.accessible() {
            a.set_name("Frame within recorded segment");
        }
        controls.add(&seek);
        let line = row(6);
        let prev = button("left", "", "Previous sample  (,)");
        let play = button("play", "", "Play sampled frames  (Space)");
        let next = button("right", "", "Next sample  (.)");
        for b in [&prev, &play, &next] {
            b.set_can_focus(true);
            line.add(b);
        }
        class(&play, "outline");
        let clock = label("", "clock");
        line.add(&clock);
        spacer(&line);
        hit.set_tooltip_text(Some(
            "Find the next check that would trigger with the draft zones",
        ));
        class(&hit, "outline");
        line.add(&hit);
        controls.add(&line);
        display.add(&controls);

        let s = Rc::new(Self {
            view,
            editor,
            frames,
            start,
            picture,
            still: RefCell::default(),
            seek,
            clock,
            play,
            timer: RefCell::default(),
        });
        for (button, save) in [(&s.editor.cancel, false), (&s.editor.save, true)] {
            button.connect_clicked(glib::clone!(
                #[weak]
                owner,
                move |_| owner.close(save)
            ));
        }
        s.picture.connect_draw(glib::clone!(
            #[weak]
            s,
            #[upgrade_or]
            glib::Propagation::Proceed,
            move |_, cr| {
                cr.set_source_rgb(0.02, 0.03, 0.045);
                let _ = cr.paint();
                if let Some(image) = s.still.borrow().as_ref() {
                    s.editor.paint_still(cr, image);
                }
                glib::Propagation::Stop
            }
        ));
        for (b, delta) in [(&prev, -1), (&next, 1)] {
            b.connect_clicked(glib::clone!(
                #[weak]
                s,
                move |_| s.step(delta)
            ));
        }
        s.play.connect_clicked(glib::clone!(
            #[weak]
            s,
            move |_| s.toggle()
        ));
        s.seek.connect_value_changed(glib::clone!(
            #[weak]
            s,
            move |_| {
                // A manual seek invalidates the current playback clock.
                if s.timer.borrow().is_some() {
                    s.stop();
                }
                s.show();
            }
        ));
        s.seek.connect_button_press_event(glib::clone!(
            #[weak]
            s,
            #[upgrade_or]
            glib::Propagation::Proceed,
            move |_, _| {
                s.stop();
                glib::Propagation::Proceed
            }
        ));
        hit.connect_clicked(glib::clone!(
            #[weak]
            s,
            move |_| s.next_hit()
        ));
        s
    }

    fn begin(&self, name: &str, nearest: usize, draft: Draft) {
        self.editor.recorded(
            name,
            draft,
            self.frames
                .iter()
                .map(|f| (Duration::from_secs_f64(f.offset), f.sample.as_ref())),
        );
        if nearest == 0 {
            self.show()
        } else {
            self.seek.set_value(nearest as f64);
        }
        self.editor.surface.grab_focus();
    }

    fn index(&self) -> usize {
        (self.seek.value() as usize).min(self.frames.len() - 1)
    }

    fn show(&self) {
        let frame = &self.frames[self.index()];
        let image = PixbufLoader::with_type("jpeg").ok().and_then(|loader| {
            loader.write(&frame.jpeg).ok()?;
            loader.close().ok()?;
            loader.pixbuf()
        });
        let valid = image.is_some();
        self.still.replace(image);
        if valid {
            self.editor
                .replay_frame(self.index(), frame.aspect, frame.sample);
            let time = self.start + frame.offset;
            self.clock.set_text(&timeline::format_timestamp(
                time,
                "%H:%M:%S",
                &glib::TimeZone::local(),
            ));
        } else {
            self.editor.set_aspect(None);
            self.clock.set_text("Missing preview");
        }
        self.picture.queue_draw();
    }

    fn step(&self, delta: i32) {
        self.stop();
        self.seek
            .set_value(self.index().saturating_add_signed(delta as isize) as f64);
    }

    fn next_hit(&self) {
        self.stop();
        if let Some(i) = self.editor.next_hit(self.index()) {
            self.seek.set_value(i as f64);
        }
    }

    fn stop(&self) {
        if let Some(source) = self.timer.take() {
            source.remove();
        }
        self.play.set_image(Some(&icon("play", 17)));
        self.play
            .set_tooltip_text(Some("Play sampled frames  (Space)"));
    }

    fn toggle(self: &Rc<Self>) {
        if self.timer.borrow().is_some() {
            self.stop();
            return;
        }
        if self.index() + 1 == self.frames.len() {
            self.seek.set_value(0.);
        }
        self.play.set_image(Some(&icon("pause", 17)));
        self.play
            .set_tooltip_text(Some("Pause sampled frames  (Space)"));
        self.schedule(Instant::now(), self.frames[self.index()].offset);
    }

    fn schedule(self: &Rc<Self>, started: Instant, offset: f64) {
        let next = self.index() + 1;
        let Some(frame) = self.frames.get(next) else {
            self.stop();
            return;
        };
        // Samples need not be evenly spaced. Use one playback clock so
        // showing a JPEG doesn't add its decode time to every interval.
        let delay = sample_delay(offset, frame.offset, started.elapsed());
        let weak = Rc::downgrade(self);
        let timer = glib::timeout_add_local_once(delay, move || {
            if let Some(s) = weak.upgrade() {
                s.timer.take();
                s.seek.set_value(next as f64);
                s.schedule(started, offset);
            }
        });
        self.timer.replace(Some(timer));
    }
}

// Sampled footage can straddle a schedule boundary. Use the actual
// displayed frame, including the same rounding as the visible timestamp.
fn initial_frame(frames: &[Frame], start: f64, offset: f64) -> (usize, Option<u16>) {
    let nearest = frames
        .iter()
        .enumerate()
        .min_by(|(_, a), (_, b)| {
            (a.offset - offset)
                .abs()
                .total_cmp(&(b.offset - offset).abs())
        })
        .map_or(0, |(i, _)| i);
    let minute = frames.get(nearest).and_then(|frame| {
        let (seconds, _) = timeline::timestamp_parts(start + frame.offset);
        glib::DateTime::from_unix_local(seconds)
            .ok()
            .map(|t| kestrel_wall::hours::week_minute(&t))
    });
    (nearest, minute)
}

#[test]
fn recorded_motion_period_tracks_the_displayed_frame_at_dusk() {
    let start = glib::DateTime::from_local(2026, 1, 15, 17, 59, 59.)
        .unwrap()
        .to_unix() as f64;
    let frame = |offset| Frame {
        offset,
        jpeg: vec![],
        aspect: 1.,
        sample: None,
    };
    let frames = [frame(0.50), frame(0.999_9)];
    let thursday = 3 * kestrel_wall::hours::DAY;
    assert_eq!(
        initial_frame(&frames, start, 0.55),
        (0, Some(thursday + 17 * 60 + 59))
    );
    assert_eq!(
        initial_frame(&frames, start, 0.95),
        (1, Some(thursday + 18 * 60))
    );
}

fn sample_delay(start: f64, next: f64, elapsed: Duration) -> Duration {
    Duration::from_secs_f64((next - start).max(0.)).saturating_sub(elapsed)
}

#[test]
fn sampled_playback_follows_clip_time_after_seeking_and_slow_redraws() {
    let ms = Duration::from_millis;
    assert_eq!(sample_delay(4., 4.5, ms(0)), ms(500));
    assert_eq!(sample_delay(4., 5.5, ms(521)), ms(979));
    assert_eq!(sample_delay(4., 5.5, ms(1510)), ms(0));
}

#[test]
fn replay_clock_rounds_before_splitting_at_second_boundaries() {
    let zone = glib::TimeZone::utc();
    let clock = |offset| timeline::format_timestamp(1_800_000_000. + offset, "%H:%M:%S", &zone);
    assert_eq!(clock(0.6), "08:00:00.600");
    assert_eq!(clock(0.999_9), "08:00:01.000");
}
