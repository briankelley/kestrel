//! Re-score the recorder's latest two comparisons against a draft. Only
//! change bits travel over the local socket, never video or raw luma.
use super::{Frame, Settings};
use crate::widgets::*;
use gtk::{cairo, prelude::*, CheckButton, Label, ProgressBar};
use kestrel_wall::{
    activity::Probe,
    changes::Sample,
    zones::{HEIGHT, WIDTH},
};
use std::{
    cell::RefCell,
    sync::mpsc::{self, Receiver},
    time::{Duration, Instant},
};

struct Reading {
    at: Instant,
    sample: Option<Sample>,
}

impl Reading {
    fn fresh(&self) -> Option<&Sample> {
        self.sample
            .as_ref()
            .filter(|_| self.at.elapsed() <= Duration::from_millis(1200))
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

pub(super) struct Preview {
    pub panel: gtk::Box,
    state: Label,
    bar: ProgressBar,
    pub mark: CheckButton,
    inbox: RefCell<Option<Receiver<Reading>>>,
    last: RefCell<Option<Reading>>,
}

impl Preview {
    pub fn new() -> Self {
        let panel = col(8);
        class(&panel, "draft-preview");
        let line = row(8);
        line.add(&label("Motion test", "footstrong"));
        spacer(&line);
        let state = label("Waiting…", "dim");
        line.add(&state);
        panel.add(&line);
        let bar = ProgressBar::new();
        panel.add(&bar);
        let mark = CheckButton::with_label("Show recent movement");
        mark.set_tooltip_text(Some(
            "Green marks movement in watched areas. Orange marks movement outside them.",
        ));
        panel.add(&mark);
        panel.set_tooltip_text(Some(
            "Test the current draft using recent movement. Only saved settings affect recordings.",
        ));
        Self {
            panel,
            state,
            bar,
            mark,
            inbox: RefCell::new(None),
            last: RefCell::new(None),
        }
    }

    pub fn start(&self, probe: Option<Probe>) {
        self.stop();
        let Some(probe) = probe else { return };
        let (send, receive) = mpsc::sync_channel(1);
        let started = std::thread::Builder::new()
            .name("zone-preview".into())
            .spawn(move || loop {
                let at = Instant::now();
                let sample = probe.read().ok();
                let delay = if sample.is_some() {
                    Duration::from_millis(300)
                } else {
                    Duration::from_secs(1)
                };
                if send.send(Reading { at, sample }).is_err() {
                    break;
                }
                std::thread::sleep(delay.saturating_sub(at.elapsed()));
            });
        if started.is_ok() {
            self.inbox.replace(Some(receive));
            self.panel.show();
        }
    }

    pub fn stop(&self) {
        self.panel.hide();
        self.inbox.take();
        self.last.take();
    }

    pub fn poll(&self) -> bool {
        let incoming = self
            .inbox
            .borrow()
            .as_ref()
            .and_then(|rx| rx.try_iter().last());
        Reading::update(&mut self.last.borrow_mut(), incoming)
    }

    pub fn score(&self, settings: &Settings, ready: bool) {
        if !self.panel.is_visible() {
            return;
        }
        let observation = self.last.borrow();
        let score = observation
            .as_ref()
            .and_then(Reading::fresh)
            .filter(|_| ready)
            .map(|sample| sample.score(settings));
        let (status, ratio, hit) = match &score {
            None if observation.is_none() => ("Waiting…", 0., false),
            None => ("Unavailable", 0., false),
            Some(score) => {
                let caption = if score.triggered {
                    "Would trigger"
                } else if score.changed >= score.threshold {
                    "Needs repeat"
                } else if score.changed > 0 {
                    "Below threshold"
                } else if score.ignored > 0 {
                    "Ignored"
                } else {
                    "Quiet"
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
        self.mark.set_sensitive(score.is_some());
        self.bar.set_fraction(ratio);
    }

    pub fn draw(&self, cr: &cairo::Context, frame: Frame, settings: &Settings) {
        if !self.mark.is_active() || !self.mark.is_sensitive() {
            return;
        }
        let observation = self.last.borrow();
        let Some(sample) = observation.as_ref().and_then(Reading::fresh) else {
            return;
        };
        let mask = settings.mask();
        let w = frame.w / WIDTH as f64;
        let h = frame.h / HEIGHT as f64;
        let _ = cr.save();
        cr.set_antialias(cairo::Antialias::None);
        for (watched, (r, g, b)) in [(false, (1., 0.47, 0.33)), (true, (0.29, 0.96, 0.72))] {
            cr.set_source_rgba(r, g, b, 0.52);
            // Collapse adjacent cells into runs, including when lighting
            // changes across the entire frame at once.
            for y in 0..HEIGHT {
                let mut start = None;
                for x in 0..=WIDTH {
                    let filled =
                        x < WIDTH && mask[y * WIDTH + x] == watched && sample.changed_at(x, y);
                    if filled {
                        start.get_or_insert(x);
                    } else if let Some(first) = start.take() {
                        cr.rectangle(first as f64 * w, y as f64 * h, (x - first) as f64 * w, h);
                    }
                }
            }
            let _ = cr.fill();
        }
        let _ = cr.restore();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use kestrel_wall::changes::BYTES;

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
