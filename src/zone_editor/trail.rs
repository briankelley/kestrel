//! An editor-local history of change masks, never frames. Use exactly the
//! same checks for the original and the draft, even while moving a zone.
use kestrel_wall::{
    changes::{CompiledMask, Decision, Sample, Tracker},
    zones::{Settings, HEIGHT, MAX_HOLD_MS, WIDTH},
};
use std::{
    cell::{Ref, RefCell},
    collections::VecDeque,
    rc::Rc,
    time::{Duration, Instant},
};

const SPAN: Duration = Duration::from_secs(30);
const LIMIT: usize = 101; // One poll every 300 ms, plus one boundary sample.
                          // The recorder serves a comparison for at most SAMPLE_LIFETIME after
                          // capture. Neither the v1 nor the numbered probe includes its capture time.
const MAX_SAMPLE_AGE: Duration = Duration::from_secs(2);

struct Check {
    at: Instant,
    running: Option<Duration>,
    sample: Sample,
    index: usize,
    restart: bool,
}

// Each unchanged mask has one running tracker. Letting a comparison leave
// the visible window discards its result, not the stream's Hold clock.
#[derive(Default)]
struct Series {
    tracker: Tracker,
    origin: Option<Instant>,
    decisions: VecDeque<Decision>,
    hits: usize,
    #[cfg(test)]
    observations: usize,
}

impl Series {
    fn push(&mut self, mask: &CompiledMask, check: &Check, visible: bool) {
        #[cfg(test)]
        {
            self.observations += 1;
        }
        if check.restart {
            self.tracker.reset();
        }
        let origin = *self.origin.get_or_insert(check.at);
        let elapsed = check
            .running
            .unwrap_or_else(|| check.at.saturating_duration_since(origin));
        let decision = self.tracker.observe(mask, &check.sample, elapsed);
        if visible {
            self.hits += usize::from(decision.score.triggered);
            self.decisions.push_back(decision);
        }
    }

    fn evict(&mut self) {
        let expired = self
            .decisions
            .pop_front()
            .expect("one decision per visible check");
        self.hits -= usize::from(expired.score.triggered);
    }
}

pub(super) struct Trail {
    saved: CompiledMask,
    original: RefCell<Option<Series>>,
    scored: RefCell<Option<(Rc<CompiledMask>, Series)>>,
    // A hidden prefix lets edited masks rebuild Hold clocks for the first
    // visible comparison, even if the next check arrives after the 30 s mark.
    warmup: VecDeque<Check>,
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
            original: RefCell::new(None),
            scored: RefCell::new(None),
            warmup: VecDeque::new(),
            recent: VecDeque::new(),
            counts: vec![0; WIDTH * HEIGHT],
            held: false,
            last_id: None,
            resumed_at: None,
        }
    }

    pub fn published(&mut self, settings: &Settings) {
        self.saved = CompiledMask::new(settings);
        self.original.take();
    }

    // The replay decoder bounds a clip to 91 frames. Keep original frame
    // numbers and discontinuities so Next trigger agrees with the readout.
    pub fn recorded<'a>(&mut self, samples: impl Iterator<Item = (Duration, Option<&'a Sample>)>) {
        self.reset();
        let origin = Instant::now();
        let mut restart = true;
        for (index, (offset, sample)) in samples.enumerate().take(LIMIT) {
            if let Some(sample) = sample {
                self.accumulate(sample, true);
                self.recent.push_back(Check {
                    at: origin + offset,
                    running: Some(offset),
                    sample: *sample,
                    index,
                    restart,
                });
                restart = false;
            } else {
                restart = true;
            }
        }
        self.held = !self.recent.is_empty();
    }

    pub fn held(&self) -> bool {
        self.held
    }

    pub fn toggle(&mut self) {
        if self.held {
            self.held = false;
            self.resumed_at = Some(Instant::now());
            self.reset();
        } else if !self.recent.is_empty() {
            self.held = true;
        }
    }

    fn reset(&mut self) {
        self.original.take();
        self.scored.take();
        self.warmup.clear();
        self.recent.clear();
        self.counts.fill(0);
    }

    pub fn legacy_polls(&self) -> bool {
        self.last_id.is_none()
    }

    #[cfg(test)]
    fn update(&mut self, at: Instant, sample: Option<Sample>) {
        self.update_live(at, None, sample);
    }

    #[cfg(test)]
    fn update_live(&mut self, at: Instant, id: Option<u64>, sample: Option<Sample>) {
        self.update_timed(at, id, None, sample);
    }

    pub fn update_timed(
        &mut self,
        at: Instant,
        id: Option<u64>,
        running: Option<Duration>,
        sample: Option<Sample>,
    ) {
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
        let Some(sample) =
            sample.filter(|_| self.last_id.is_none() || (id.is_some() && self.last_id != id))
        else {
            self.evict(at, false);
            return;
        };
        if self.legacy_polls() != id.is_none() {
            self.reset();
        }
        let consecutive = self.last_id.zip(id).is_some_and(|(previous, current)| {
            kestrel_wall::activity::consecutive(previous, current)
        });
        self.last_id = id;
        self.evict(at, true);
        self.accumulate(&sample, true);
        let mut history = self.recent.iter().rev().chain(self.warmup.iter().rev());
        let check = Check {
            at,
            running,
            index: 0,
            restart: !consecutive
                || history.next().is_some_and(|previous| {
                    if previous.sample.current != sample.previous {
                        return true;
                    }
                    // The recorder already breaks the sequence on stream gaps.
                    // Never subtract readings from different clocks.
                    match (previous.running, running) {
                        (Some(last), Some(now)) => return now < last,
                        (None, None) => {}
                        _ => return true,
                    }
                    // A numbered legacy recorder can only estimate cadence.
                    let gap = at.saturating_duration_since(previous.at);
                    let steady = history.next().is_some_and(|prior| {
                        prior.running.is_none()
                            && gap.abs_diff(previous.at.saturating_duration_since(prior.at))
                                <= Duration::from_secs(1)
                    });
                    gap > Duration::from_secs(3) && !steady
                }),
            sample,
        };
        if let Some(series) = self.original.get_mut() {
            series.push(&self.saved, &check, true);
        }
        if let Some((mask, series)) = self.scored.get_mut() {
            series.push(mask, &check, true);
        }
        self.recent.push_back(check);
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
            if let Some(series) = self.original.get_mut() {
                series.evict();
            }
            if let Some((_, series)) = self.scored.get_mut() {
                series.evict();
            }
            self.accumulate(&old.sample, false);
            // Keep the longest possible Hold interval plus the comparison
            // that crosses its boundary. Preserve two samples for estimating
            // cadence on numbered recorders without a stream clock.
            while self.warmup.len() >= LIMIT
                || self.warmup.get(1).is_some_and(|prior| {
                    let elapsed = match (old.running, prior.running) {
                        (Some(now), Some(then)) => now.saturating_sub(then),
                        _ => old.at.saturating_duration_since(prior.at),
                    };
                    old.restart || elapsed >= Duration::from_millis(u64::from(MAX_HOLD_MS))
                })
            {
                self.warmup.pop_front();
            }
            self.warmup.push_back(old);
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

    fn evaluate(&self, mask: &CompiledMask) -> Series {
        let mut series = Series::default();
        for check in &self.warmup {
            series.push(mask, check, false);
        }
        for check in &self.recent {
            series.push(mask, check, true);
        }
        series
    }

    // Scrubbing and jumping between frames must not rescore the clip or
    // change the elapsed time of a motion streak.
    fn scores(&self, mask: &Rc<CompiledMask>) -> Ref<'_, Series> {
        if self
            .scored
            .borrow()
            .as_ref()
            .is_none_or(|(previous, _)| !Rc::ptr_eq(previous, mask))
        {
            let decisions = self.evaluate(mask);
            self.scored.replace(Some((mask.clone(), decisions)));
        }
        Ref::map(self.scored.borrow(), |scores| &scores.as_ref().unwrap().1)
    }

    pub fn decision(&self, mask: &Rc<CompiledMask>, index: Option<usize>) -> Option<Decision> {
        let scores = self.scores(mask);
        match index {
            None => scores.decisions.back().copied(),
            Some(i) => self
                .recent
                .iter()
                .position(|c| c.index == i)
                .map(|j| scores.decisions[j]),
        }
    }

    pub fn next_hit(&self, mask: &Rc<CompiledMask>, index: usize) -> Option<usize> {
        let scores = self.scores(mask);
        let mut hits = self
            .recent
            .iter()
            .zip(scores.decisions.iter())
            .filter_map(|(c, d)| d.score.triggered.then_some(c.index));
        hits.clone().find(|i| *i > index).or_else(|| hits.next())
    }

    #[cfg(test)]
    pub fn summary(&self, settings: &Settings) -> Option<(usize, usize, usize)> {
        self.summary_for(&Rc::new(CompiledMask::new(settings)))
    }

    pub fn summary_for(&self, draft: &Rc<CompiledMask>) -> Option<(usize, usize, usize)> {
        if self.recent.is_empty() {
            return None;
        }
        let original = self
            .original
            .borrow_mut()
            .get_or_insert_with(|| self.evaluate(&self.saved))
            .hits;
        let after = self.scores(draft).hits;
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
    fn rolling_scores_observe_each_new_sample_once_per_mask() {
        let mut settings = Settings::default();
        settings.filters.minimum_ms = 1000;
        let mask = Rc::new(CompiledMask::new(&settings));
        let mut trail = Trail::new(&settings);
        let start = Instant::now();
        let first = 1_u64 << 63;
        for i in 0..2 * LIMIT {
            let running = Duration::from_millis(300 * i as u64);
            trail.update_timed(
                start + running,
                Some(first + i as u64),
                Some(running),
                Some(sample()),
            );
            let visible = (i + 1).min(100);
            let hits = visible.min((i + 1).saturating_sub(4));
            assert_eq!(trail.summary_for(&mask), Some((hits, hits, visible)));
            assert_eq!(trail.decision(&mask, None).unwrap().score.triggered, i >= 4);
            assert_eq!(trail.scores(&mask).observations, i + 1);
            assert_eq!(
                trail.original.borrow().as_ref().unwrap().observations,
                i + 1
            );
        }
        let edited = Rc::new(CompiledMask::new(&settings));
        assert_eq!(trail.summary_for(&edited), Some((100, 100, 100)));
        assert_eq!(
            trail.scores(&edited).observations,
            trail.warmup.len() + trail.recent.len()
        );
        assert_eq!(
            trail.original.borrow().as_ref().unwrap().observations,
            2 * LIMIT
        );
    }

    #[test]
    fn expired_marks_do_not_reset_the_comparison_clock() {
        let mut settings = Settings::default();
        settings.filters.minimum_ms = 1000;
        let mask = Rc::new(CompiledMask::new(&settings));
        let now = Instant::now();
        let first = 1_u64 << 63;
        let mut trail = Trail::new(&settings);
        for (poll, id, stream, hit) in [
            (0, 0, 0, false),
            (30, 1, 30, true),
            (60, 2, 60, true),
            (90, 4, 90, false),
            (120, 5, 1, false),
            (150, 6, 31, true),
        ] {
            let at = now + Duration::from_secs(poll);
            trail.expire(at);
            assert_eq!(trail.strength(0, 0), 0);
            assert!(trail.summary_for(&mask).is_none());
            trail.update_timed(
                at,
                Some(first + id),
                Some(Duration::from_secs(stream)),
                Some(sample()),
            );
            assert_eq!(trail.decision(&mask, None).unwrap().score.triggered, hit);
            assert_eq!(
                trail.summary_for(&mask),
                Some((usize::from(hit), usize::from(hit), 1))
            );
            assert_eq!(trail.strength(0, 0), 1);
        }
    }

    #[test]
    fn edited_hold_can_rescore_the_start_of_a_rolling_trail() {
        let mut settings = Settings::default();
        let mut trail = Trail::new(&settings);
        let now = Instant::now();
        for second in 0..=60 {
            let elapsed = Duration::from_secs(second);
            trail.update_timed(
                now + elapsed,
                Some((1 << 63) + second),
                Some(elapsed),
                Some(sample()),
            );
        }
        settings.filters.minimum_ms = MAX_HOLD_MS;
        assert_eq!(trail.summary(&settings), Some((30, 30, 30)));
        assert!(trail.warmup.len() <= 11);
        trail.toggle();
        trail.toggle();
        trail.update_timed(
            now + Duration::from_secs(61),
            Some((1 << 63) + 61),
            Some(Duration::from_secs(61)),
            Some(sample()),
        );
        assert_eq!(trail.summary(&settings), Some((1, 0, 1)));
    }

    #[test]
    fn live_hold_uses_comparison_time_even_when_polling_runs_fast_or_slow() {
        let mut settings = Settings::default();
        settings.filters.minimum_ms = 650;
        let mask = Rc::new(CompiledMask::new(&settings));
        let now = Instant::now();
        for (poll, stream, expected) in [(300, 333, true), (333, 300, false)] {
            let mut trail = Trail::new(&settings);
            for i in 0..3 {
                let at = now + Duration::from_millis(i * poll);
                let id = Some((1 << 63) + i);
                let running = Some(Duration::from_millis(i * stream));
                trail.update_timed(at, id, running, Some(sample()));
            }
            assert_eq!(
                trail.decision(&mask, None).unwrap().score.triggered,
                expected
            );
            assert_eq!(
                trail.summary_for(&mask),
                Some((expected as usize, expected as usize, 3))
            );
        }
    }

    #[test]
    fn timed_hold_breaks_on_missing_pairs_or_clock_changes_and_ignores_repeats() {
        let mut settings = Settings::default();
        settings.filters.minimum_ms = 650;
        let mask = Rc::new(CompiledMask::new(&settings));
        let mut trail = Trail::new(&settings);
        let now = Instant::now();
        let first = 1_u64 << 63;
        let mut check = |poll, id, stream: Option<u64>, hit| {
            trail.update_timed(
                now + Duration::from_secs(poll),
                Some(first + id),
                stream.map(Duration::from_millis),
                Some(sample()),
            );
            assert_eq!(trail.decision(&mask, None).unwrap().score.triggered, hit);
        };
        check(0, 0, Some(100), false);
        check(1, 0, Some(100), false);
        check(2, 2, Some(900), false);
        check(3, 3, Some(1549), false);
        check(4, 4, Some(1550), true);
        check(5, 5, Some(100), false);
        check(6, 6, None, false);
        check(7, 7, Some(3000), false);
        check(12, 8, Some(3700), true);
        assert_eq!(trail.summary_for(&mask), Some((2, 2, 8)));
        assert!(trail.expire(now + SPAN + Duration::from_secs(12)));
        assert!(trail.summary_for(&mask).is_none());
    }

    #[test]
    fn skipped_quiet_comparisons_cannot_join_two_matching_bursts() {
        let mut settings = Settings::default();
        settings.filters.minimum_ms = 1000;
        let mask = Rc::new(CompiledMask::new(&settings));
        let mut trail = Trail::new(&settings);
        let now = Instant::now();
        let first = 1_u64 << 63;
        trail.update_live(now, Some(first), Some(sample()));
        trail.update_live(
            now + Duration::from_secs(2),
            Some(first + 3),
            Some(sample()),
        );
        assert!(!trail.decision(&mask, None).unwrap().score.triggered);
        trail.update_live(
            now + Duration::from_secs(4),
            Some(first + 4),
            Some(sample()),
        );
        assert!(trail.decision(&mask, None).unwrap().score.triggered);
        for id in [Some(first + (1 << 24)), Some(4), Some(5), None, None] {
            trail.update_live(now + Duration::from_secs(6), id, Some(sample()));
            assert!(!trail.decision(&mask, None).unwrap().score.triggered);
        }
    }

    #[test]
    fn live_test_distinguishes_a_steady_slow_feed_from_an_interruption() {
        let mut settings = Settings::default();
        settings.filters.minimum_ms = 1000;
        let mask = Rc::new(CompiledMask::new(&settings));
        let now = Instant::now();
        for seconds in [2, 4] {
            let mut trail = Trail::new(&settings);
            for n in 0..=2 {
                trail.update_live(
                    now + Duration::from_secs(n * seconds),
                    Some((1 << 63) + n),
                    Some(sample()),
                );
            }
            assert!(trail.decision(&mask, None).unwrap().score.triggered);
            trail.update_live(
                now + Duration::from_secs(2 * seconds + 9),
                Some((1 << 63) + 3),
                Some(sample()),
            );
            assert!(!trail.decision(&mask, None).unwrap().score.triggered);
            let mut broken = sample();
            broken.previous = Sample::default().current;
            trail.update_live(
                now + Duration::from_secs(2 * seconds + 10),
                Some((1 << 63) + 4),
                Some(broken),
            );
            assert!(!trail.decision(&mask, None).unwrap().score.triggered);
        }
    }

    #[test]
    fn replay_preserves_source_times_and_breaks_and_scrubbing_is_order_independent() {
        let saved = Settings::default();
        let mut draft = saved.clone();
        draft.filters.minimum_ms = 500;
        let mut trail = Trail::new(&saved);
        let hit = sample();
        let frames = [
            (0, None),
            (100, Some(&hit)),
            (599, Some(&hit)),
            (600, Some(&hit)),
            (700, None),
            (1500, Some(&hit)),
            (2000, Some(&hit)),
        ];
        trail.recorded(
            frames
                .into_iter()
                .map(|(ms, s)| (Duration::from_millis(ms), s)),
        );
        let mask = Rc::new(CompiledMask::new(&draft));
        assert_eq!(trail.summary_for(&mask), Some((5, 2, 5)));
        assert!(trail.decision(&mask, Some(3)).unwrap().score.triggered);
        assert!(!trail.decision(&mask, Some(2)).unwrap().score.triggered);
        assert!(trail.decision(&mask, Some(4)).is_none());
        assert!(!trail.decision(&mask, Some(5)).unwrap().score.triggered);
        assert_eq!(trail.next_hit(&mask, 3), Some(6));
        assert_eq!(trail.next_hit(&mask, 6), Some(3));
        draft.filters.minimum_ms = 501;
        let mask = Rc::new(CompiledMask::new(&draft));
        assert_eq!(trail.next_hit(&mask, 0), None);
        assert_eq!(trail.summary(&draft), Some((5, 0, 5)));
    }

    #[test]
    fn rescore_the_same_checks_without_mutating_the_original() {
        let now = Instant::now();
        let mut trail = Trail::new(&Settings::default());
        let ignored = Settings {
            zones: vec![Zone {
                sensitivity: None,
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
        assert!(trail.warmup.len() <= LIMIT);
        for _ in 0..LIMIT {
            trail.update(now, Some(Sample::default()));
        }
        assert_eq!(trail.strength(0, 0), 0);
        assert!(trail.counts.iter().all(|&n| n == 0));
    }
}
