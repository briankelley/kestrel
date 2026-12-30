//! A small, session-only history of the highlights this viewer observed.
//! It never needs to touch the video files or poll the recorder separately.
use std::{
    collections::VecDeque,
    time::{Duration, Instant},
};

const LIMIT: usize = 60;
const SNOOZE: Duration = Duration::from_secs(15 * 60);
pub(super) const HIGHLIGHT: u64 = 8;

#[derive(Clone, Copy)]
pub(super) struct Alert {
    pub camera: usize,
    pub start: u64,
    pub last: u64,
}

#[derive(Clone, Copy, Default)]
struct Observation {
    time: u64,
    tick: Option<u64>,
    lit_until: Option<Instant>,
    accepted: bool,
}

// Both processes use the same Linux monotonic clock. Keep the original
// boundary for older recorders whose Unix timestamps are ambiguous after
// a backward step. Modern reports can establish that a hit was truly new.
#[derive(Clone, Copy)]
pub(super) struct Boundary {
    original: u64,
    through: u64,
    tick: u64,
    automatic: bool,
}

impl Boundary {
    pub(super) fn new(now: u64) -> Self {
        Self {
            original: now,
            through: now,
            tick: glib::monotonic_time() as u64,
            automatic: false,
        }
    }

    pub(super) fn observe_clock(&mut self, now: u64) {
        self.through = self.through.min(now);
    }

    pub(super) fn allows(self, at: u64, tick: Option<u64>) -> bool {
        match tick {
            Some(tick) => tick > self.tick && (self.automatic || at > self.through),
            None => at > self.original,
        }
    }
}

pub(super) struct History {
    seen: Vec<Observation>,
    enabled_after: Vec<Option<Boundary>>,
    pub entries: VecDeque<Alert>,
    pub generation: u64,
    until: Option<Instant>,
    schedules: VecDeque<(u64, u64, super::AlertHours)>,
    current: super::AlertHours,
    muted_through: Option<Boundary>,
}

impl History {
    pub fn new(cameras: usize) -> Self {
        Self {
            seen: vec![Observation::default(); cameras],
            enabled_after: vec![None; cameras],
            entries: VecDeque::with_capacity(LIMIT),
            generation: 0,
            until: None,
            schedules: VecDeque::new(),
            current: super::AlertHours::default(),
            muted_through: None,
        }
    }

    pub fn toggle(&mut self, clock: Instant, now: u64) {
        if self.remaining(clock, now).is_zero() {
            self.until = Some(clock + SNOOZE);
            for observed in &mut self.seen {
                observed.lit_until = None;
                observed.accepted = false;
            }
        } else {
            self.resume(now);
        }
    }

    fn resume(&mut self, now: u64) {
        self.until = None;
        // Recorder timestamps only resolve to seconds. Suppress partial
        // seconds too, including a first delayed snapshot on reconnect.
        self.muted_through = Some(Boundary::new(now));
    }

    pub fn remaining(&mut self, clock: Instant, now: u64) -> Duration {
        self.remaining_at(clock, Duration::from_secs(now))
    }

    pub(super) fn remaining_at(&mut self, clock: Instant, wall: Duration) -> Duration {
        let now = wall.as_secs();
        if let Some(until) = self.until {
            if clock < until {
                return until - clock;
            }
            // The GTK loop may wake late. Place both cutoffs at expiry,
            // not at the next refresh. Manual Resume uses the click itself.
            let late = clock.duration_since(until);
            let mut boundary = Boundary::new(wall.saturating_sub(late).as_secs());
            boundary.automatic = true;
            boundary.tick = boundary
                .tick
                .saturating_sub(u64::try_from(late.as_micros()).unwrap_or(u64::MAX));
            self.muted_through = Some(boundary);
            self.until = None;
        }
        // A backwards clock step starts a new partial second. Preserve
        // the cutoff through that second, then accept genuinely new hits.
        // Never discard the boundary based on age alone. The recorder
        // can send a retained hit after a later wall-clock rollback.
        if let Some(boundary) = &mut self.muted_through {
            boundary.observe_clock(now);
        }
        Duration::ZERO
    }

    pub fn alert_changed(&mut self, camera: usize, now: u64) {
        self.seen[camera].lit_until = None;
        self.seen[camera].accepted = false;
        self.enabled_after[camera] = Some(Boundary::new(now));
    }

    pub fn schedule_changed(
        &mut self,
        previous: super::AlertHours,
        current: super::AlertHours,
        now: u64,
    ) {
        // A regular scheduled start remains inclusive. An edit that opens
        // a quiet window suppresses delayed reports through the edit second.
        self.current = current;
        if previous == current {
            return;
        }
        // Only edits inside the highlight window can affect a new hit.
        // Keep detection order even across a backwards wall-clock step.
        let tick = glib::monotonic_time() as u64;
        self.forget_old_edits(tick);
        self.schedules.push_back((now, tick, previous));
        if !previous.allows(now) && current.allows(now) {
            self.muted_through = Some(Boundary::new(now));
        }
    }

    fn forget_old_edits(&mut self, tick: u64) {
        self.schedules
            .retain(|&(_, end, _)| tick.saturating_sub(end) < HIGHLIGHT * 1_000_000);
    }

    #[cfg(test)]
    fn observe(&mut self, camera: usize, at: Option<u64>, now: u64, enabled: bool) -> bool {
        self.observe_report(camera, at, now, enabled, None, Instant::now())
    }

    // Both the bell and the list use this decision. Consume muted, disabled
    // and out-of-hours hits so a setting change cannot replay them later.
    pub fn observe_report(
        &mut self,
        camera: usize,
        at: Option<u64>,
        now: u64,
        enabled: bool,
        tick: Option<u64>,
        clock: Instant,
    ) -> bool {
        // Legacy reports only have a wall timestamp. A stale edit can
        // otherwise become applicable again after a clock correction.
        self.forget_old_edits(glib::monotonic_time() as u64);
        let cutoff = &mut self.enabled_after[camera];
        if let Some(boundary) = cutoff {
            boundary.observe_clock(now);
        }
        let seen = &mut self.seen[camera];
        seen.lit_until = seen.lit_until.filter(|&end| clock < end);
        let Some(at) = at else { return false };
        let Some(age) = now.checked_sub(at) else {
            return false;
        };
        let tick = tick.filter(|&t| t != 0);
        let order = tick.zip(seen.tick).map(|(a, b)| a.cmp(&b));
        if order.is_some_and(|o| o.is_lt()) {
            return false;
        }
        let age = tick.map_or_else(
            || Duration::from_secs(age),
            |t| Duration::from_micros((glib::monotonic_time() as u64).saturating_sub(t)),
        );
        let highlight = Duration::from_secs(HIGHLIGHT);
        if age >= highlight {
            // Consume an expired identity even if the next wall-clock
            // sample makes its Unix timestamp appear recent again.
            if at >= seen.time || order.is_some_and(|o| o.is_gt()) {
                *seen = Observation {
                    time: at,
                    tick: tick.or(seen.tick),
                    lit_until: None,
                    // Expiry only ends the highlight. Preserve grouping
                    // for the same accepted detection, never a new hit.
                    accepted: enabled
                        && seen.accepted
                        && at == seen.time
                        && order.is_none_or(|o| o.is_eq()),
                };
            }
            return false;
        }
        let accept = enabled
            && self
                .schedules
                .iter()
                .find(|&&(end, mark, _)| tick.map_or(at < end, |hit| hit < mark))
                .map_or(self.current, |&(_, _, hours)| hours)
                .allows(at)
            && cutoff.is_none_or(|b| b.allows(at, tick))
            && self.until.is_none()
            && self.muted_through.is_none_or(|b| b.allows(at, tick));
        let newer = order.is_some_and(|o| o.is_gt());
        if at == seen.time && !newer {
            seen.accepted &= accept;
            seen.lit_until = seen.lit_until.filter(|_| accept);
            seen.tick = tick.or(seen.tick);
            return seen.lit_until.is_some();
        }
        if !newer && at < seen.time && seen.time <= now {
            return false;
        }
        // A delayed snapshot can arrive after the old light went out.
        // Group from the previous accepted detection, independent of delivery.
        let continuous = seen.accepted
            && at >= seen.time
            && tick.zip(seen.tick).map_or_else(
                || at - seen.time < HIGHLIGHT,
                |(new, old)| new.saturating_sub(old) < HIGHLIGHT * 1_000_000,
            );
        *seen = Observation {
            time: at,
            tick,
            lit_until: accept.then(|| clock + (highlight - age)),
            accepted: accept,
        };
        if accept {
            let previous = continuous
                .then(|| {
                    self.entries
                        .iter()
                        .position(|a| a.camera == camera && a.start <= at && at - a.start < 300)
                })
                .flatten();
            self.generation = self.generation.wrapping_add(1);
            let mut entry = previous
                .and_then(|i| self.entries.remove(i))
                .unwrap_or(Alert {
                    camera,
                    start: at,
                    last: at,
                });
            entry.last = at;
            if self.entries.len() == LIMIT {
                self.entries.pop_back();
            }
            self.entries.push_front(entry);
        }
        accept
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn highlights_collapse_per_camera_and_keep_the_start() {
        let mut h = History::new(2);
        for (i, t) in [(0, 10), (1, 12), (0, 17), (0, 17), (0, 24)] {
            assert!(h.observe(i, Some(t), t, true));
        }
        assert_eq!(h.generation, 4, "three distinct hits on A and one on B");
        assert_eq!(h.entries.len(), 2);
        assert_eq!((h.entries[0].start, h.entries[0].last), (10, 24));
        assert!(h.observe(0, Some(32), 32, true));
        assert_eq!(h.entries.len(), 3);
        assert_eq!(h.entries[0].start, 32);
        assert!(!h.observe(0, Some(31), 32, true));
        assert!(!h.observe(0, Some(35), 33, true));
        assert!(!h.observe(0, Some(32), 40, true));
        h.entries.clear();
        assert!(!h.observe(0, Some(32), 33, true));
        assert!(h.entries.is_empty());
        assert!(h.observe(0, Some(33), 33, true));
        assert_eq!(h.entries[0].start, 33);
    }

    #[test]
    fn long_running_motion_and_session_history_are_bounded() {
        let mut h = History::new(1);
        for t in 1..=301 {
            assert!(h.observe(0, Some(t), t, true));
        }
        assert_eq!(h.entries.len(), 2);
        assert_eq!(h.entries[0].start, 301);
        for t in (400..=3000).step_by(10) {
            h.observe(0, Some(t), t, true);
        }
        assert_eq!(h.entries.len(), LIMIT);
        assert_eq!(h.entries[0].start, 3000);
    }

    #[test]
    fn a_clock_step_after_resume_never_replays_a_delayed_quiet_hit() {
        for now in [104, 50] {
            let mut h = History::new(1);
            let start = Instant::now();
            h.toggle(start, 40);
            h.toggle(start + Duration::from_secs(65), 105);
            assert!(h.remaining(start + Duration::from_secs(66), now).is_zero());
            assert!(!h.observe(0, Some(now - 4), now, true));
            assert!(!h.observe(0, Some(now), now, true));
            let mark = h.muted_through.unwrap().tick + 1;
            assert!(h.observe_report(0, Some(now + 1), now + 1, true, Some(mark), Instant::now()));
            assert_eq!(h.entries.len(), 1);
        }
    }

    #[test]
    fn quiet_cutoff_survives_a_later_clock_rollback() {
        let mut h = History::new(1);
        let clock = Instant::now();
        h.toggle(clock, 100);
        h.toggle(clock, 105);
        h.remaining(clock, 113);
        h.remaining(clock, 106);
        assert!(!h.observe(0, Some(105), 106, true));
        assert!(h.observe(0, Some(106), 106, true));
    }

    #[test]
    fn enabling_one_camera_ignores_earlier_hits_and_the_transition_second() {
        let mut h = History::new(2);
        h.alert_changed(0, 110);
        assert!(!h.observe(0, Some(109), 111, true));
        assert!(!h.observe(0, Some(110), 111, true));
        assert!(h.observe(1, Some(109), 111, true));
        assert!(h.observe(0, Some(111), 111, true));
        h.alert_changed(0, 120);
        assert!(!h.observe(0, Some(50), 50, true));
        let mark = h.enabled_after[0].unwrap().tick + 1;
        assert!(h.observe_report(0, Some(51), 51, true, Some(mark), Instant::now()));
    }

    #[test]
    fn clock_rollback_requires_a_new_hit_for_enable_and_resume() {
        for quiet in [false, true] {
            let mut h = History::new(1);
            let clock = Instant::now();
            let mark = if quiet {
                h.toggle(clock, 115);
                h.toggle(clock, 120);
                h.muted_through.unwrap().tick
            } else {
                h.alert_changed(0, 120);
                h.enabled_after[0].unwrap().tick
            };
            h.remaining(clock, 118);
            assert!(!h.observe_report(0, None, 118, true, None, clock));
            assert!(!h.observe_report(0, Some(119), 119, true, Some(mark - 1), clock));
            assert!(!h.observe_report(0, Some(119), 119, true, None, clock));
            assert!(h.entries.is_empty());
            // A real hit in the same corrected Unix second is distinguishable.
            assert!(h.observe_report(0, Some(119), 119, true, Some(mark + 1), clock));
            assert_eq!(h.generation, 1);
            assert!(!h.observe_report(0, Some(120), 120, true, Some(mark - 1), clock));
            assert_eq!(h.generation, 1);
        }
    }

    #[test]
    fn delayed_highlight_expires_once_even_if_the_clock_moves_back() {
        let mut h = History::new(1);
        let start = Instant::now();
        let tick_base = glib::monotonic_time() as u64;
        let mut observe = |at, now, elapsed| {
            h.observe_report(
                0,
                Some(at),
                now,
                true,
                Some(tick_base - if at == 100 { 6_000_000 } else { 0 }),
                start + Duration::from_secs(elapsed),
            )
        };
        assert!(observe(100, 106, 0));
        assert!(observe(100, 104, 1));
        assert!(!observe(100, 104, 2));
        assert!(!observe(100, 104, 3));
        assert!(observe(104, 104, 3));
        assert!(observe(104, 112, 4));
        assert!(!observe(104, 105, 11));
        assert_eq!(h.generation, 2);
    }

    #[test]
    fn first_expired_report_cannot_be_revived_by_a_clock_step() {
        let tick = glib::monotonic_time() as u64;
        let mut h = History::new(2);
        assert!(!h.observe(0, Some(100), 110, true));
        assert!(!h.observe(0, Some(100), 101, true));
        assert!(h.observe(0, Some(101), 101, true));
        let clock = Instant::now();
        assert!(!h.observe_report(1, Some(100), 101, true, Some(tick - 10_000_000), clock));
        assert!(h.observe_report(1, Some(101), 101, true, Some(tick), clock));
    }

    #[test]
    fn an_expired_highlight_can_still_group_close_detections() {
        let mut h = History::new(1);
        assert!(h.observe(0, Some(100), 100, true));
        assert!(!h.observe(0, Some(100), 108, true));
        assert!(h.seen[0].lit_until.is_none());
        assert!(h.observe(0, Some(107), 108, true));
        assert_eq!(h.entries.len(), 1);
        assert_eq!((h.entries[0].start, h.entries[0].last), (100, 107));
        assert!(!h.observe(0, Some(115), 123, true));
        assert!(h.observe(0, Some(122), 123, true));
        assert_eq!(h.entries[0].start, 122);
    }

    #[test]
    fn legacy_hits_ignore_expired_edits_after_a_clock_rollback() {
        use super::super::AlertHours;
        let mut h = History::new(1);
        let old = AlertHours::from(toml::Value::String("11:00-13:00".into()));
        let noon = glib::DateTime::from_local(2025, 1, 14, 12, 0, 0.)
            .unwrap()
            .to_unix() as u64;
        h.schedule_changed(old, AlertHours::default(), noon);
        h.schedules[0].1 = glib::monotonic_time() as u64 - 9_000_000;
        let ten = noon - 7200;
        assert!(h.observe(0, Some(ten), ten, true));
    }

    #[test]
    fn fractional_age_and_grouping_follow_detections_not_delivery() {
        let mut h = History::new(1);
        let clock = Instant::now();
        let tick = glib::monotonic_time() as u64;
        assert!(h.observe_report(0, Some(100), 108, true, Some(tick - 7_150_000), clock));
        assert!(h.seen[0].lit_until.unwrap() <= clock + Duration::from_millis(850));
        assert!(h.observe_report(
            0,
            Some(107),
            109,
            true,
            Some(tick - 50_000),
            clock + Duration::from_secs(1)
        ));
        assert_eq!(h.entries.len(), 1);
        assert_eq!((h.entries[0].start, h.entries[0].last), (100, 107));
    }

    #[test]
    fn automatic_quiet_ends_before_the_first_late_heartbeat_second() {
        let mut h = History::new(2);
        let clock = Instant::now();
        h.toggle(clock, 10);
        let late = clock + SNOOZE + Duration::from_millis(200);
        h.remaining_at(late, Duration::from_millis(911_050));
        let mark = h.muted_through.unwrap().tick;
        assert!(!h.observe_report(0, Some(910), 911, true, Some(mark - 1), late));
        assert!(h.observe_report(0, Some(910), 911, true, Some(mark + 1), late));
        assert!(h.observe(1, Some(911), 911, true));
    }

    #[test]
    fn delayed_motion_observes_the_schedule_at_its_detection() {
        use super::super::AlertHours;
        let mut h = History::new(2);
        let old = AlertHours::from(toml::Value::String("10:00-18:00".into()));
        let next = AlertHours::from(toml::Value::String("10:01-18:00".into()));
        let edit = glib::DateTime::from_local(2025, 1, 14, 10, 1, 2.)
            .unwrap()
            .to_unix() as u64;
        h.schedule_changed(old, next, edit);
        assert!(h.observe(0, Some(edit - 3), edit, true));
        h.schedule_changed(next, AlertHours::default(), edit);
        let tick = glib::monotonic_time() as u64;
        let rolled = edit - 3600;
        h.remaining(Instant::now(), rolled);
        assert!(h.observe_report(
            1,
            Some(rolled + 1),
            rolled + 1,
            true,
            Some(tick + 1),
            Instant::now()
        ));
    }

    #[test]
    fn delayed_heartbeat_does_not_extend_a_pause() {
        let mut h = History::new(2);
        let clock = Instant::now();
        h.toggle(clock, 10);
        let late = clock + SNOOZE + Duration::from_secs(4);
        assert!(h.remaining(late, 914).is_zero());
        assert!(!h.observe(0, Some(910), 914, true));
        assert!(h.observe(0, Some(912), 914, true));
        let tick = glib::monotonic_time() as u64;
        assert!(!h.observe_report(1, Some(911), 914, true, Some(tick - 5_000_000), late));
        assert!(h.observe_report(1, Some(912), 914, true, Some(tick - 2_000_000), late));
    }

    #[test]
    fn disabling_an_alert_clears_a_cached_highlight_without_replaying_it() {
        let mut h = History::new(1);
        assert!(h.observe(0, Some(10), 10, true));
        assert!(!h.observe(0, Some(10), 10, false));
        assert!(!h.observe(0, Some(10), 10, true));
        assert!(h.observe(0, Some(11), 11, true));
        assert!(!h.observe(0, Some(11), 19, true));
    }

    #[test]
    fn quiet_hits_cannot_reappear_when_alerts_resume_or_a_camera_reconnects() {
        let mut h = History::new(2);
        let start = Instant::now();
        assert!(!h.observe(0, Some(10), 10, false));
        assert!(!h.observe(0, Some(10), 11, true));
        h.toggle(start, 11);
        assert!(!h.observe(0, Some(12), 12, true));
        assert_eq!(
            h.remaining(start + Duration::from_secs(899), 9000),
            Duration::from_secs(1)
        );
        assert!(h.remaining(start + SNOOZE, 9010).is_zero());
        assert!(!h.observe(1, Some(9009), 9011, true));
        assert!(!h.observe(0, Some(9010), 9011, true));
        assert!(h.observe(0, Some(9011), 9011, true));
        h.toggle(start + SNOOZE, 9012);
        h.toggle(start + SNOOZE + Duration::from_secs(1), 9013);
        assert!(!h.observe(1, Some(9012), 9014, true));
        assert!(h.observe(0, Some(9014), 9014, true));
        assert_eq!(h.entries.len(), 2);
    }
}
