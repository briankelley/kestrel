//! An editor-local history of change masks, never frames. Use exactly the
//! same checks for the original and the draft, even while moving a zone.
use kestrel_wall::{
    changes::{CompiledMask, Sample},
    zones::{Settings, HEIGHT, WIDTH},
};
use std::{
    collections::VecDeque,
    time::{Duration, Instant},
};

const SPAN: Duration = Duration::from_secs(30);
const LIMIT: usize = 101; // One poll every 300 ms, plus one boundary sample.
                          // The recorder serves a comparison for at most SAMPLE_LIFETIME after
                          // capture. Neither the v1 nor the numbered probe includes its capture time.
const MAX_SAMPLE_AGE: Duration = Duration::from_secs(2);

struct Check {
    at: Instant,
    sample: Sample,
    saved: bool,
}

pub(super) struct Trail {
    saved: CompiledMask,
    recent: VecDeque<Check>,
    counts: Vec<u8>,
    held: bool,
    last_id: Option<u64>,
    resumed_at: Option<Instant>,
}

impl Trail {
    pub fn new(saved: &Settings) -> Self {
        Self {
            saved: CompiledMask::new(saved),
            recent: VecDeque::new(),
            counts: vec![0; WIDTH * HEIGHT],
            held: false,
            last_id: None,
            resumed_at: None,
        }
    }

    pub fn published(&mut self, settings: &Settings) {
        self.saved = CompiledMask::new(settings);
        for check in &mut self.recent {
            check.saved = self.saved.would_trigger(&check.sample);
        }
    }

    pub fn held(&self) -> bool {
        self.held
    }

    pub fn toggle(&mut self) {
        if self.held {
            self.held = false;
            self.resumed_at = Some(Instant::now());
            self.clear();
        } else if !self.recent.is_empty() {
            self.held = true;
        }
    }

    fn clear(&mut self) {
        self.recent.clear();
        self.counts.fill(0);
    }

    pub fn legacy_polls(&self) -> bool {
        self.last_id.is_none()
    }

    pub fn update_live(&mut self, at: Instant, id: Option<u64>, sample: Option<Sample>) {
        // The worker stamps a poll before reading the socket. A queued or
        // in-flight reply may still update Latest, but cannot seed the new
        // trail, even if the recorder repeats its number after Resume.
        if self.held || self.resumed_at.is_some_and(|resume| at < resume) {
            if id.is_some() && sample.is_some() {
                self.last_id = id;
            }
            return;
        }
        if let Some(resume) = self.resumed_at {
            // A first poll after Resume can still return a comparison made
            // during Hold. Use that number as a baseline. The next distinct
            // one was observed after this serial poll. Without numbers, wait
            // until the recorder can no longer serve a pre-Resume sample.
            if at.saturating_duration_since(resume) <= MAX_SAMPLE_AGE {
                if id.is_some() && sample.is_some() {
                    self.last_id = id;
                    self.resumed_at = None;
                }
                return;
            }
            self.resumed_at = None;
        }
        // Once numbered checks arrive a v1 fallback updates Latest only.
        // It cannot distinguish a new check from a repeated poll.
        if sample.is_none() || (self.last_id.is_some() && (id.is_none() || self.last_id == id)) {
            self.evict(at, false);
            return;
        }
        if self.legacy_polls() != id.is_none() {
            self.clear();
        }
        self.last_id = id;
        self.update(at, sample);
    }

    pub fn update(&mut self, at: Instant, sample: Option<Sample>) {
        if self.held {
            return;
        }
        let Some(sample) = sample else {
            self.evict(at, false);
            return;
        };
        self.evict(at, true);
        self.accumulate(&sample, true);
        self.recent.push_back(Check {
            at,
            saved: self.saved.score(&sample).triggered,
            sample,
        });
    }

    pub fn expire(&mut self, at: Instant) -> bool {
        let count = self.recent.len();
        if !self.held {
            self.evict(at, false);
        }
        count != self.recent.len()
    }

    fn evict(&mut self, at: Instant, adding: bool) {
        while (adding && self.recent.len() >= LIMIT)
            || self
                .recent
                .front()
                .is_some_and(|c| at.saturating_duration_since(c.at) >= SPAN)
        {
            let old = self.recent.pop_front().unwrap();
            self.accumulate(&old.sample, false);
        }
    }

    fn accumulate(&mut self, sample: &Sample, increment: bool) {
        // Visit only changed cells. The 101-check bound also keeps the
        // accumulators below u8::MAX in the full-frame lighting case.
        for (i, &byte) in sample.current.iter().enumerate() {
            let mut bits = byte;
            while bits != 0 {
                let count = &mut self.counts[i * 8 + bits.trailing_zeros() as usize];
                *count = if increment { *count + 1 } else { *count - 1 };
                bits &= bits - 1;
            }
        }
    }

    pub fn strength(&self, x: usize, y: usize) -> u8 {
        match self.counts[y * WIDTH + x] {
            0 => 0,
            1 => 1,
            2..=4 => 2,
            _ => 3,
        }
    }

    #[cfg(test)]
    pub fn summary(&self, settings: &Settings) -> Option<(usize, usize, usize)> {
        self.summary_for(&CompiledMask::new(settings))
    }

    pub fn summary_for(&self, draft: &CompiledMask) -> Option<(usize, usize, usize)> {
        if self.recent.is_empty() {
            return None;
        }
        let original = self.recent.iter().filter(|c| c.saved).count();
        let after = self
            .recent
            .iter()
            .filter(|c| draft.would_trigger(&c.sample))
            .count();
        Some((original, after, self.recent.len()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use kestrel_wall::zones::Zone;

    fn sample() -> Sample {
        let mut data = Sample::default();
        for y in 0..5 {
            data.current[y * WIDTH / 8] = u8::MAX;
        }
        data.previous = data.current;
        data
    }

    #[test]
    fn rescore_the_same_checks_without_mutating_the_original() {
        let now = Instant::now();
        let mut trail = Trail::new(&Settings::default());
        let ignored = Settings {
            zones: vec![Zone {
                x: 0.,
                y: 0.,
                w: 0.5,
                h: 1.,
                exclude: true,
            }],
            ..Settings::default()
        };
        assert!(trail.summary(&ignored).is_none());
        trail.update(now, Some(sample()));
        trail.update(now + Duration::from_secs(1), Some(Sample::default()));
        assert_eq!(trail.summary(&ignored), Some((1, 0, 2)));
        assert_eq!(trail.summary(&Settings::default()), Some((1, 1, 2)));
        assert_eq!(trail.strength(7, 4), 1);
        assert_eq!(trail.strength(8, 4), 0);
        trail.published(&ignored);
        assert_eq!(trail.summary(&ignored), Some((0, 0, 2)));
        assert_eq!(trail.summary(&Settings::default()), Some((0, 1, 2)));
        trail.update(now + SPAN, Some(Sample::default()));
        assert_eq!(trail.strength(7, 4), 0);
        assert_eq!(trail.summary(&ignored), Some((0, 0, 2)));
    }

    #[test]
    fn latest_can_go_quiet_and_only_an_explicit_hold_survives_thirty_seconds() {
        let mut trail = Trail::new(&Settings::default());
        let now = Instant::now();
        trail.toggle();
        assert!(!trail.held());
        trail.update(now, Some(sample()));
        trail.update_live(now + Duration::from_secs(3), None, None);
        assert_eq!(trail.strength(7, 4), 1);
        assert!(trail.expire(now + SPAN));
        assert!(trail.summary(&Settings::default()).is_none());
        trail.update(now, Some(sample()));
        trail.toggle();
        trail.update(now + SPAN, None);
        trail.update(now + SPAN, Some(Sample::default()));
        assert_eq!(trail.summary(&Settings::default()), Some((1, 1, 1)));
        trail.toggle();
        assert!(!trail.held());
        assert_eq!(trail.strength(7, 4), 0);
        assert!(trail.summary(&Settings::default()).is_none());
    }

    #[test]
    fn no_reply_and_resume_preserve_the_last_comparison_number() {
        let settings = Settings::default();
        let mut trail = Trail::new(&settings);
        let now = Instant::now();
        trail.update_live(now, Some(1), Some(sample()));
        trail.update_live(now, None, None);
        trail.update_live(now, Some(1), Some(sample()));
        assert_eq!(trail.summary(&settings), Some((1, 1, 1)));
        trail.toggle();
        assert!(!trail.expire(now + SPAN));
        trail.toggle();
        trail.update_live(now + SPAN, Some(1), Some(sample()));
        assert!(trail.summary(&settings).is_none());
        trail.update_live(now + SPAN, Some(2), Some(sample()));
        assert_eq!(trail.summary(&settings), Some((1, 1, 1)));
    }

    #[test]
    fn repeated_polls_count_once_but_distinct_equal_checks_count_twice() {
        let settings = Settings::default();
        let mut trail = Trail::new(&settings);
        let now = Instant::now();
        for _ in 0..6 {
            trail.update_live(now, Some(10), Some(sample()));
        }
        assert_eq!(trail.summary(&settings), Some((1, 1, 1)));
        assert_eq!(trail.strength(0, 0), 1);
        trail.update_live(now + Duration::from_secs(1), Some(12), Some(sample()));
        assert_eq!(trail.summary(&settings), Some((2, 2, 2)));
        trail.update_live(now + SPAN, Some(12), Some(sample()));
        assert_eq!(trail.summary(&settings), Some((1, 1, 1)));
        trail.update_live(now + SPAN, None, Some(Sample::default()));
        assert!(!trail.legacy_polls());
        trail.update_live(now + SPAN, Some(12), Some(sample()));
        assert_eq!(trail.summary(&settings), Some((1, 1, 1)));
        trail.update_live(now + SPAN, Some(13), Some(sample()));
        assert_eq!(trail.summary(&settings), Some((2, 2, 2)));
    }

    #[test]
    fn unnumbered_resume_waits_for_any_prior_sample_to_expire() {
        let settings = Settings::default();
        let mut trail = Trail::new(&settings);
        trail.update_live(Instant::now(), None, Some(sample()));
        trail.toggle();
        trail.toggle();
        let resume = trail.resumed_at.unwrap();
        trail.update_live(resume + Duration::from_secs(2), None, Some(sample()));
        assert!(trail.summary(&settings).is_none());
        trail.update_live(resume + Duration::from_millis(2001), None, Some(sample()));
        assert_eq!(trail.summary(&settings), Some((1, 1, 1)));
    }

    #[test]
    fn legacy_only_polls_count_until_numbered_checks_start() {
        let settings = Settings::default();
        let mut trail = Trail::new(&settings);
        let now = Instant::now();
        trail.update_live(now, None, Some(sample()));
        trail.update_live(now, None, Some(sample()));
        assert!(trail.legacy_polls());
        assert_eq!(trail.summary(&settings), Some((2, 2, 2)));
        trail.update_live(now, Some(1), Some(sample()));
        assert_eq!(trail.summary(&settings), Some((1, 1, 1)));
    }

    #[test]
    fn dense_updates_never_overflow_or_leave_ghost_cells() {
        let mut trail = Trail::new(&Settings::default());
        let now = Instant::now();
        for _ in 0..400 {
            trail.update(now, Some(sample()));
        }
        assert_eq!(trail.strength(0, 0), 3);
        assert_eq!(trail.recent.len(), LIMIT);
        for _ in 0..LIMIT {
            trail.update(now, Some(Sample::default()));
        }
        assert_eq!(trail.strength(0, 0), 0);
        assert!(trail.counts.iter().all(|&n| n == 0));
    }
}
