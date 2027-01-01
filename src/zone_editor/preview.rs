//! Re-score the recorder's latest two comparisons against a draft. Only
//! change bits, sequence and time travel over the local socket.
use super::{trail::Trail, Frame, Settings};
use crate::widgets::*;
use gtk::{cairo, prelude::*, Button, Label, ProgressBar};
use kestrel_wall::{
    activity::Probe,
    changes::{CompiledMask, Decision, Sample, Suppressed, Tracker},
    zones::{HEIGHT, WIDTH},
};
use std::{
    cell::{Cell, RefCell},
    rc::Rc,
    sync::mpsc::{self, Receiver},
    time::{Duration, Instant},
};

struct Reading {
    at: Instant,
    id: Option<u64>,
    running: Option<Duration>,
    sample: Option<Sample>,
}

impl Reading {
    fn read(probe: &Probe, at: Instant) -> Self {
        let (id, running, sample) = match probe.read_timed() {
            Ok((id, running, sample)) => (id, running, Some(sample)),
            Err(_) => (None, None, None),
        };
        Self {
            at,
            id,
            running,
            sample,
        }
    }

    fn fresh(&self) -> Option<&Sample> {
        self.sample
            .as_ref()
            .filter(|_| self.at.elapsed() <= Duration::from_millis(1200))
    }

    fn poll(
        last: &mut Option<Self>,
        trail: &mut Trail,
        incoming: impl IntoIterator<Item = Self>,
    ) -> bool {
        // Every queued comparison can still belong to the 30 s trail.
        // Only Latest has the shorter freshness requirement.
        let mut newest = None;
        for reading in incoming {
            trail.update_timed(reading.at, reading.id, reading.running, reading.sample);
            newest = Some(reading);
        }
        let changed = Self::update(last, newest);
        trail.expire(Instant::now()) || changed
    }

    fn update(last: &mut Option<Self>, incoming: Option<Self>) -> bool {
        // A stalled GTK loop can leave an already stale sample in the queue.
        // Apply the same expiry to queued and previously displayed readings.
        let changed = incoming.is_some();
        if changed {
            *last = incoming;
        }
        if let Some(read) = last {
            if read.sample.is_some() && read.fresh().is_none() {
                read.sample = None;
                return true;
            }
        }
        changed
    }
}

#[derive(Clone, Copy, PartialEq)]
pub(super) enum Layer {
    Off,
    Live,
    Trail,
}

// Keep just the last effective draft. Comparing the settings also
// catches undo, an in-progress drag, and an edit with unchanged coverage.
#[derive(Default)]
struct DraftMask(RefCell<Option<(Settings, Rc<CompiledMask>)>>);

impl DraftMask {
    fn get(&self, settings: &Settings) -> Rc<CompiledMask> {
        let mut entry = self.0.borrow_mut();
        if let Some((key, mask)) = entry.as_ref() {
            if key == settings {
                return mask.clone();
            }
        }
        let mask = Rc::new(CompiledMask::new(settings));
        *entry = Some((settings.clone(), mask.clone()));
        mask
    }
}

pub(super) struct Preview {
    draft: DraftMask,
    pub panel: gtk::Box,
    state: Label,
    bar: ProgressBar,
    pub modes: [Button; 3],
    pub hold: Button,
    summary: Label,
    comparison: gtk::Box,
    layer: Cell<Layer>,
    // A saved clip is an explicit, finite set of samples. The live
    // preview's expiry and hold controls must never apply to it.
    next_trigger: Option<Button>,
    practice: bool,
    frame: RefCell<Option<Sample>>,
    frame_index: Cell<usize>,
    trail: RefCell<Trail>,
    inbox: RefCell<Option<Receiver<Reading>>>,
    last: RefCell<Option<Reading>>,
}

impl Preview {
    pub fn new(next_trigger: Option<&Button>, practice: bool) -> Self {
        let panel = col(8);
        class(&panel, "draft-preview");
        let line = row(8);
        line.add(&label("Motion test", "footstrong"));
        spacer(&line);
        let state = label("Waiting…", "dim");
        line.add(&state);
        panel.add(&line);
        let bar = ProgressBar::new();
        bar.set_tooltip_text(Some(
            "The bar shows one comparison. A trigger needs two qualifying comparisons \
             in a row in the same area and must pass all motion filters.",
        ));
        panel.add(&bar);
        let modes = ["No marks", "Latest", "30 s trail"].map(Button::with_label);
        let tools = row(4);
        for (item, hint) in modes.iter().zip([
            "Hide movement marks.",
            "Show the latest movement, green inside watched areas and orange elsewhere.",
            "Show movement over the last 30 seconds in the editor. Brighter areas moved more often.",
        ]) {
            item.set_tooltip_text(Some(hint));
            tools.pack_start(item, true, true, 0);
        }
        panel.add(&tools);
        let comparison = row(4);
        let hold = button("pause", "Hold", "Hold the current motion trail for editing");
        hold.set_can_focus(true);
        let summary = label("", "dim");
        summary.set_xalign(0.);
        summary.set_tooltip_text(Some("How many checks would trigger with the saved settings and with this draft? One event may include many checks."));
        comparison.pack_start(&summary, true, true, 0);
        comparison.add(&hold);
        comparison.show_all();
        comparison.hide();
        comparison.set_no_show_all(true);
        panel.add(&comparison);
        panel.set_tooltip_text(Some(
            "Test the current draft using recent movement. Only saved settings affect recordings.",
        ));
        Self {
            draft: DraftMask::default(),
            panel,
            state,
            bar,
            modes,
            hold,
            summary,
            comparison,
            layer: Cell::new(Layer::Off),
            next_trigger: next_trigger.cloned(),
            practice,
            frame: RefCell::default(),
            frame_index: Cell::new(0),
            trail: RefCell::new(Trail::new(&Settings::default())),
            inbox: RefCell::new(None),
            last: RefCell::new(None),
        }
    }

    pub fn start(&self, probe: Option<Probe>, original: &Settings) {
        self.stop();
        let Some(probe) = probe else { return };
        self.trail.replace(Trail::new(original));
        self.choose(Layer::Off);
        let (send, receive) = mpsc::sync_channel(1);
        let started = std::thread::Builder::new()
            .name("zone-preview".into())
            .spawn(move || loop {
                let at = Instant::now();
                let reading = Reading::read(&probe, at);
                let delay = if reading.sample.is_some() {
                    Duration::from_millis(300)
                } else {
                    Duration::from_secs(1)
                };
                if send.send(reading).is_err() {
                    break;
                }
                std::thread::sleep(delay.saturating_sub(at.elapsed()));
            });
        if started.is_ok() {
            self.inbox.replace(Some(receive));
            self.panel.show();
        }
    }

    pub fn recorded<'a>(
        &self,
        samples: impl Iterator<Item = (Duration, Option<&'a Sample>)>,
        original: &Settings,
    ) {
        let mut trail = Trail::new(original);
        trail.recorded(samples);
        self.trail.replace(trail);
        self.modes[1].set_label("Frame");
        self.modes[1].set_tooltip_text(Some("Movement at the selected frame."));
        self.modes[2].set_label("Clip trail");
        self.modes[2].set_tooltip_text(Some(
            "All movement in this segment. Brighter marks moved more often.",
        ));
        self.panel.set_tooltip_text(Some("The selected segment is sampled again. These checks can differ from the original live detector."));
        self.choose(Layer::Trail);
        self.hold.hide();
        self.panel.show();
    }

    pub fn published(&self, settings: &Settings) {
        self.trail.borrow_mut().published(settings);
    }

    pub fn show_sample(&self, index: usize, sample: Option<Sample>) {
        self.frame_index.set(index);
        self.frame.replace(sample);
    }

    pub fn next_hit(&self, settings: &Settings, index: usize) -> Option<usize> {
        self.trail.borrow().next_hit(&self.mask(settings), index)
    }

    pub fn stop(&self) {
        self.frame.take();
        self.panel.hide();
        self.inbox.take();
        self.last.take();
        self.trail.replace(Trail::new(&Settings::default()));
    }

    pub fn marking(&self) -> bool {
        self.layer.get() != Layer::Off
    }

    pub fn choose(&self, layer: Layer) {
        self.layer.set(layer);
        for (button, mode) in self
            .modes
            .iter()
            .zip([Layer::Off, Layer::Live, Layer::Trail])
        {
            active(button, mode == layer);
        }
        self.comparison
            .set_visible(self.next_trigger.is_some() || layer == Layer::Trail);
        if self.next_trigger.is_some() {
            return;
        }
        if layer != Layer::Trail && self.trail.borrow().held() {
            self.toggle_hold();
        } else {
            self.set_hold_label();
        }
    }

    fn set_hold_label(&self) {
        let held = self.trail.borrow().held();
        let action = if held {
            "Start a fresh trail"
        } else {
            "Hold the current trail while editing"
        };
        self.hold
            .set_image(Some(&icon(if held { "play" } else { "pause" }, 16)));
        self.hold.set_label(if held { "Resume" } else { "Hold" });
        self.hold.set_tooltip_text(Some(action));
        if let Some(accessible) = self.hold.accessible() {
            accessible.set_name(action);
        }
        active(&self.hold, held);
    }

    pub fn toggle_hold(&self) {
        self.trail.borrow_mut().toggle();
        self.set_hold_label();
    }

    pub fn poll(&self) -> bool {
        let inbox = self.inbox.borrow();
        Reading::poll(
            &mut self.last.borrow_mut(),
            &mut self.trail.borrow_mut(),
            inbox.iter().flat_map(Receiver::try_iter),
        )
    }

    pub fn mask(&self, settings: &Settings) -> Rc<CompiledMask> {
        self.draft.get(settings)
    }

    pub fn score(&self, settings: &Settings, ready: bool) {
        if !self.panel.is_visible() {
            return;
        }
        let observation = self.last.borrow();
        let trail = self.trail.borrow();
        let mask = self.mask(settings);
        let index = self.next_trigger.as_ref().map(|_| self.frame_index.get());
        let score = if !ready {
            None
        } else if trail.held() {
            trail.decision(&mask, index)
        } else {
            observation.as_ref().and_then(|reading| {
                let sample = reading.fresh()?;
                if reading.id.is_some() || trail.legacy_polls() {
                    if let Some(decision) = trail.decision(&mask, index) {
                        return Some(decision);
                    }
                }
                // Resume clears the trail but may leave a fresh pair. As with
                // a legacy fallback, give it no elapsed Hold time or new mark.
                Some(Tracker::default().observe(&mask, sample, Duration::ZERO))
            })
        };
        let (status, ratio, hit) = match &score {
            None if self.next_trigger.is_some() => ("Baseline", 0., false),
            None if observation.is_none() => ("Waiting…", 0., false),
            None => ("Unavailable", 0., false),
            Some(Decision { score, suppressed }) => {
                let caption = match suppressed {
                    Some(Suppressed::Brief) => "Too short",
                    Some(Suppressed::Flash) => "Light change",
                    Some(Suppressed::Small) => "Too small",
                    None if score.triggered => "Would trigger",
                    None if score.changed >= score.threshold => "Needs repeat",
                    None if score.changed > 0 => "Below threshold",
                    None if score.ignored > 0 => "Ignored",
                    None => "Quiet",
                };
                (
                    caption,
                    (score.changed as f64 / score.threshold.max(1) as f64).min(1.),
                    score.triggered,
                )
            }
        };
        self.state.set_text(status);
        if hit {
            class(&self.panel, "triggered");
        } else {
            self.panel.style_context().remove_class("triggered");
        }
        if let Some(next) = &self.next_trigger {
            let counts = trail.summary_for(&mask);
            let available = counts.is_some_and(|(_, draft, _)| draft > 0);
            next.set_sensitive(available);
            let baseline = if self.practice { "Default" } else { "Saved" };
            self.summary.set_text(&match counts {
                Some((saved, draft, total)) => format!("Trigger checks across this clip\n{baseline} {saved}/{total}   →   Draft {draft}/{total}"),
                None => "Too few frames to test motion.".into(),
            });
        } else if self.layer.get() == Layer::Trail {
            let counts = trail.summary_for(&mask);
            self.hold.set_sensitive(counts.is_some());
            let caption = if let Some((saved, draft, total)) = counts {
                let held = if trail.held() { "held " } else { "" };
                let noun = if trail.legacy_polls() {
                    "poll"
                } else {
                    "check"
                };
                let plural = if total == 1 { "" } else { "s" };
                format!("{total} {held}{noun}{plural}\nSaved {saved}  →  Draft {draft}")
            } else {
                "Waiting for checks…".into()
            };
            self.summary.set_text(&caption);
        }
        self.bar.set_fraction(ratio);
    }

    pub fn draw(&self, cr: &cairo::Context, frame: Frame, settings: &Settings) {
        let layer = self.layer.get();
        if layer == Layer::Off || !self.panel.is_visible() {
            return;
        }
        let observation = self.last.borrow();
        let recorded = self.frame.borrow();
        let sample = recorded
            .as_ref()
            .or_else(|| observation.as_ref().and_then(Reading::fresh));
        let trail = self.trail.borrow();
        if layer == Layer::Live && sample.is_none() {
            return;
        }
        let mask = self.mask(settings);
        let w = frame.w / WIDTH as f64;
        let h = frame.h / HEIGHT as f64;
        let _ = cr.save();
        cr.set_antialias(cairo::Antialias::None);
        // Encode color and intensity in a small palette. Merge runs on
        // each scanline so that a global light change costs only 90 rectangles.
        let color = |x: usize, y: usize| {
            if x >= WIDTH {
                return 0;
            }
            let strength = match layer {
                Layer::Off => 0,
                Layer::Live => u8::from(sample.is_some_and(|s| s.changed_at(x, y))) * 2,
                Layer::Trail => trail.strength(x, y),
            };
            if strength == 0 {
                0
            } else {
                strength + 3 * u8::from(mask.watches(x, y))
            }
        };
        for y in 0..HEIGHT {
            let mut start = 0;
            let mut last = color(0, y);
            for x in 1..=WIDTH {
                let ink = color(x, y);
                if last != ink {
                    if last != 0 {
                        let (r, g, b) = if last > 3 {
                            (0.29, 0.96, 0.72)
                        } else {
                            (1., 0.47, 0.33)
                        };
                        let alpha = [0.3, 0.52, 0.78][((last - 1) % 3) as usize];
                        cr.set_source_rgba(r, g, b, alpha);
                        cr.rectangle(start as f64 * w, y as f64 * h, (x - start) as f64 * w, h);
                        let _ = cr.fill();
                    }
                    start = x;
                    last = ink;
                }
            }
        }
        let _ = cr.restore();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use kestrel_wall::changes::BYTES;

    #[test]
    #[ignore = "requires an isolated GTK display"]
    fn resume_scores_fresh_pairs_without_recounting_or_crediting_hold() {
        gtk::init().unwrap();
        let preview = Preview::new(None, false);
        preview.panel.show();
        let mut settings = Settings::default();
        let sample = Sample {
            previous: [255; BYTES],
            current: [255; BYTES],
        };
        let id = Some(1 << 63);
        let at = Instant::now();
        preview
            .trail
            .borrow_mut()
            .update_timed(at, id, Some(Duration::ZERO), Some(sample));
        preview.last.replace(Some(Reading {
            at,
            id,
            running: Some(Duration::ZERO),
            sample: Some(sample),
        }));
        preview.toggle_hold();
        preview.toggle_hold();
        preview.score(&settings, true);
        assert_eq!(preview.state.text(), "Would trigger");
        settings.filters.minimum_ms = 100;
        preview.score(&settings, true);
        assert_eq!(preview.state.text(), "Too short");
        assert!(preview.trail.borrow().summary(&settings).is_none());
        preview.last.borrow_mut().as_mut().unwrap().at -= Duration::from_secs(3);
        preview.score(&settings, true);
        assert_eq!(preview.state.text(), "Unavailable");
    }

    #[test]
    fn one_compiled_mask_per_effective_draft_including_live_drags() {
        use crate::zone_editor::Draft;
        let mut draft = Draft::default();
        let cache = DraftMask::default();
        let frame = Frame::fit((640, 360), 16. / 9.).unwrap();
        let original = cache.get(&draft.preview());
        assert_eq!(original.watched_pixels(), WIDTH * HEIGHT);
        draft.press(frame, (0., 0.), 1);
        draft.drag_to(frame, (0.5, 0.5), false);
        let moved = cache.get(&draft.preview());
        assert_eq!(moved.watched_pixels(), WIDTH * HEIGHT / 4);
        assert!(moved.watches(0, 0) && !moved.watches(WIDTH / 2, 0));
        assert!(!moved.watches(usize::MAX, usize::MAX));
        assert!(!Rc::ptr_eq(&moved, &original));
        for _ in 0..4 {
            assert!(Rc::ptr_eq(&cache.get(&draft.preview()), &moved));
        }
        draft.drag_to(frame, (0.5, 0.5), true);
        assert!(Rc::ptr_eq(&cache.get(&draft.preview()), &moved));
        draft.settings.sensitivity += 1;
        let changed = cache.get(&draft.preview());
        assert!(!Rc::ptr_eq(&changed, &moved));
        assert_eq!(changed.watched_pixels(), moved.watched_pixels());
    }

    #[test]
    fn preview_polls_receive_stream_time_from_the_private_probe() -> anyhow::Result<()> {
        use kestrel_wall::activity::Address;
        use std::thread;
        let cfg = toml::from_str(
            r#"camera = [
            { id = "a", name = "Test", codec = "h264", url = "rtsps://127.0.0.1/local" }
        ]"#,
        )?;
        let path = tempfile::NamedTempFile::new()?;
        let probe = Address::new(path.path(), &cfg)?.probe(0)?;
        let server = probe.listen_timed()?;
        let mut settings = Settings::default();
        settings.filters.minimum_ms = 650;
        let mut trail = Trail::new(&settings);
        let mut last = None;
        let now = Instant::now();
        let sample = Sample {
            previous: [255; BYTES],
            current: [255; BYTES],
        };
        for n in 0..3 {
            let client = probe.clone();
            let poll = now + Duration::from_millis(n * 300);
            let running = Duration::from_millis(n * 333);
            let reader = thread::spawn(move || Reading::read(&client, poll));
            while !reader.is_finished() {
                server.publish_timed(|| Some(((1 << 63) + n, running, sample)))?;
                thread::sleep(Duration::from_millis(2));
            }
            let reading = reader.join().unwrap();
            assert_eq!(reading.running, Some(running));
            Reading::poll(&mut last, &mut trail, [reading]);
        }
        assert_eq!(trail.summary(&settings), Some((1, 1, 3)));
        Ok(())
    }

    #[test]
    fn resume_rejects_inflight_or_queued_checks_but_keeps_latest() {
        let settings = Settings::default();
        let mut trail = Trail::new(&settings);
        let mut last = None;
        let sample = Sample {
            previous: [255; BYTES],
            current: [255; BYTES],
        };
        let read = |at, id| Reading {
            at,
            id: Some(id),
            running: None,
            sample: Some(sample),
        };
        let now = Instant::now();
        Reading::poll(&mut last, &mut trail, [read(now, 1)]);
        trail.toggle();
        let queued = read(now, 2);
        let inflight = read(now, 3);
        trail.toggle();
        Reading::poll(&mut last, &mut trail, [queued, inflight]);
        assert!(last.as_ref().unwrap().fresh().is_some());
        assert!(trail.summary(&settings).is_none());
        Reading::poll(&mut last, &mut trail, [read(Instant::now(), 3)]);
        assert!(trail.summary(&settings).is_none());
        Reading::poll(&mut last, &mut trail, [read(Instant::now(), 4)]);
        assert_eq!(trail.summary(&settings), Some((1, 1, 1)));
    }

    #[test]
    fn resume_does_not_count_a_preceding_check_first_polled_after_resume() {
        let settings = Settings::default();
        let mut trail = Trail::new(&settings);
        let mut last = None;
        let read = |id| Reading {
            running: None,
            at: Instant::now(),
            id: Some(id),
            sample: Some(Sample {
                previous: [255; BYTES],
                current: [255; BYTES],
            }),
        };
        Reading::poll(&mut last, &mut trail, [read(1)]);
        trail.toggle();
        // Check 2 was already complete when Resume was clicked but has
        // never been polled, so a changed ID alone proves nothing.
        trail.toggle();
        Reading::poll(&mut last, &mut trail, [read(2), read(2)]);
        assert!(last.as_ref().unwrap().fresh().is_some());
        assert!(trail.summary(&settings).is_none());
        Reading::poll(&mut last, &mut trail, [read(3)]);
        assert_eq!(trail.summary(&settings), Some((1, 1, 1)));
    }

    #[test]
    fn delayed_numbered_checks_still_reach_the_trail_in_order() {
        let now = Instant::now();
        let sample = Sample {
            previous: [255; BYTES],
            current: [255; BYTES],
        };
        let reading = |id, age| Reading {
            at: now - Duration::from_secs(age),
            id: Some(id),
            running: None,
            sample: Some(sample),
        };
        let settings = Settings::default();
        let mut trail = Trail::new(&settings);
        let mut last = None;
        assert!(Reading::poll(
            &mut last,
            &mut trail,
            [reading(1, 32), reading(2, 3)]
        ));
        assert!(last.as_ref().unwrap().fresh().is_none());
        assert_eq!(trail.summary(&settings), Some((1, 1, 1)));
        assert!(Reading::poll(
            &mut last,
            &mut trail,
            [reading(2, 2), reading(3, 2), reading(4, 0)]
        ));
        assert!(last.as_ref().unwrap().fresh().is_some());
        assert_eq!(trail.summary(&settings), Some((3, 3, 3)));
    }

    #[test]
    fn delayed_readings_cannot_restore_a_stale_trigger() {
        let sample = Sample {
            previous: [255; BYTES],
            current: [255; BYTES],
        };
        let stalled = Instant::now() - Duration::from_secs(3);
        let reading = |at| {
            Some(Reading {
                at,
                id: Some(1),
                running: None,
                sample: Some(sample),
            })
        };
        let mut last = None;
        assert!(Reading::update(&mut last, reading(stalled)));
        assert!(last.as_ref().unwrap().sample.is_none());
        assert!(!Reading::update(&mut last, None));
        assert!(Reading::update(&mut last, reading(Instant::now())));
        let current = last.as_mut().unwrap();
        assert!(
            current
                .fresh()
                .unwrap()
                .score(&Settings::default())
                .triggered
        );
        current.at = stalled;
        assert!(current.fresh().is_none());
        assert!(Reading::update(&mut last, None));
        assert!(last.unwrap().sample.is_none());
    }
}
