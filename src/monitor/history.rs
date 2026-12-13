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
    accepted: bool,
}

pub(super) struct History {
    seen: Vec<Observation>,
    pub entries: VecDeque<Alert>,
    pub generation: u64,
    until: Option<Instant>,
    muted_through: Option<u64>,
}

impl History {
    pub fn new(cameras: usize) -> Self {
        Self {
            seen: vec![Observation::default(); cameras],
            entries: VecDeque::with_capacity(LIMIT),
            generation: 0,
            until: None,
            muted_through: None,
        }
    }

    pub fn toggle(&mut self, clock: Instant, now: u64) {
        if self.remaining(clock, now).is_zero() {
            self.until = Some(clock + SNOOZE);
            for observed in &mut self.seen {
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
        self.muted_through = Some(now);
    }

    pub fn remaining(&mut self, clock: Instant, now: u64) -> Duration {
        if let Some(until) = self.until {
            if clock < until {
                return until - clock;
            }
            self.resume(now);
        }
        if self
            .muted_through
            .is_some_and(|end| now < end || now - end >= HIGHLIGHT)
        {
            self.muted_through = None;
        }
        Duration::ZERO
    }

    // Both the bell and the list use this decision. Consume muted, disabled
    // and out-of-hours hits so a setting change cannot replay them later.
    pub fn observe(&mut self, camera: usize, at: Option<u64>, now: u64, enabled: bool) -> bool {
        let Some(at) = at.filter(|&at| at <= now && now - at < HIGHLIGHT) else {
            return false;
        };
        let seen = &mut self.seen[camera];
        let accept = enabled && self.until.is_none() && self.muted_through.is_none_or(|t| at > t);
        if at == seen.time {
            seen.accepted &= accept;
            return seen.accepted;
        }
        if at < seen.time && seen.time <= now {
            return false;
        }
        let continuous = seen.accepted && at >= seen.time && at - seen.time < HIGHLIGHT;
        *seen = Observation {
            time: at,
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
            if previous.is_none() {
                self.generation = self.generation.wrapping_add(1);
            }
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
        assert_eq!(h.entries.len(), 2);
        assert_eq!((h.entries[0].start, h.entries[0].last), (10, 24));
        assert!(h.observe(0, Some(32), 32, true));
        assert_eq!(h.entries.len(), 3);
        assert_eq!(h.entries[0].start, 32);
        assert!(!h.observe(0, Some(31), 32, true));
        assert!(!h.observe(0, Some(35), 33, true));
        assert!(!h.observe(0, Some(32), 40, true));
        h.entries.clear();
        assert!(h.observe(0, Some(32), 33, true));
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
