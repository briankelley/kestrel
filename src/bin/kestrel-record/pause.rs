//! A temporary override for new motion hits only. The recorder owns it so
//! closing the wall cannot resume capture, and restarting the recorder always
//! returns to the saved camera rules. No disk access under this lock.
use kestrel_wall::activity::{desk::Answer, MotionMode, MotionStatus};
use std::sync::{Arc, Mutex};

#[derive(Clone)]
pub(super) struct Switch(Arc<Mutex<State>>);

struct State {
    status: MotionStatus,
    changed_us: i64,
}

impl State {
    fn set(&mut self, mode: MotionMode, now: i64) {
        // The random starting revision distinguishes recorder lifetimes.
        // Advance even on automatic resume, so a delayed click cannot
        // affect a later pause or a restarted recorder.
        self.status.revision = u128::from_le_bytes(self.status.revision)
            .wrapping_add(1)
            .to_le_bytes();
        self.status.mode = mode;
        self.changed_us = now;
    }

    fn status(&mut self, now: i64) -> MotionStatus {
        if let MotionMode::Timed(seconds) = self.status.mode {
            let elapsed = now.saturating_sub(self.changed_us).max(0) / 1_000_000;
            if elapsed < i64::from(seconds) {
                return MotionStatus {
                    mode: MotionMode::Timed(seconds - elapsed as u32),
                    ..self.status
                };
            }
            self.set(MotionMode::Running, now);
        }
        self.status
    }

    fn request(&mut self, revision: [u8; 16], mode: MotionMode, sent_us: i64, now: i64) -> Answer {
        // Do not apply a change minutes after a blocked store recovered.
        if !(0..=5_000_000).contains(&now.saturating_sub(sent_us))
            || self.status(now).revision != revision
        {
            return Answer::Changed;
        }
        if !mode.valid()
            || (self.status.mode == MotionMode::Running) == (mode == MotionMode::Running)
        {
            return Answer::Invalid;
        }
        self.set(mode, now);
        Answer::Saved
    }
}

impl Switch {
    pub fn new() -> Option<Self> {
        let mut revision = [0; 16];
        getrandom::fill(&mut revision).ok()?;
        Some(Self(Arc::new(Mutex::new(State {
            status: MotionStatus {
                revision,
                mode: MotionMode::Running,
            },
            changed_us: 0,
        }))))
    }

    pub fn request(&self, revision: [u8; 16], mode: MotionMode, sent_us: i64) -> Answer {
        self.0.lock().map_or(Answer::Failed, |mut state| {
            state.request(revision, mode, sent_us, glib::monotonic_time())
        })
    }

    pub fn status(&self) -> Option<MotionStatus> {
        Some(self.0.lock().ok()?.status(glib::monotonic_time()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use MotionMode::{Paused, Running, Timed};

    #[test]
    fn timer_expires_without_a_viewer_and_stale_clicks_cannot_change_it() {
        let control = Switch::new().unwrap();
        let mut state = control.0.lock().unwrap();
        let original = state.status(0).revision;
        assert_eq!(state.request(original, Timed(60), 0, 0), Answer::Saved);
        let pause = state.status(1_000_000);
        assert_eq!(pause.mode, Timed(59));
        assert_eq!(state.status(59_999_999).mode, Timed(1));
        assert_eq!(
            state.request(pause.revision, Running, 59_999_999, 60_000_000),
            Answer::Changed
        );
        let resumed = state.status(60_000_000);
        assert_eq!(resumed.mode, Running);
        assert_ne!(resumed.revision, original);
        assert_eq!(
            state.request(original, Paused, 60_000_000, 60_000_000),
            Answer::Changed
        );
    }

    #[test]
    fn manual_pause_survives_viewers_and_ends_on_resume_or_restart() {
        let first = Switch::new().unwrap();
        let revision = first.status().unwrap().revision;
        let mut state = first.0.lock().unwrap();
        for invalid in [Running, Timed(0), Timed(MotionMode::MAX_SECONDS + 1)] {
            assert_eq!(state.request(revision, invalid, 0, 0), Answer::Invalid);
        }
        assert_eq!(
            state.request(revision, Paused, 0, 5_000_001),
            Answer::Changed
        );
        assert_eq!(state.request(revision, Paused, 100, 99), Answer::Changed);
        assert_eq!(state.request(revision, Paused, 100, 100), Answer::Saved);
        drop(state);
        let second_view = first.clone();
        drop(first);
        let paused = second_view.status().unwrap();
        assert_eq!(paused.mode, Paused);
        let fresh = Switch::new().unwrap();
        assert_eq!(fresh.status().unwrap().mode, Running);
        assert_eq!(
            fresh.request(paused.revision, Running, glib::monotonic_time()),
            Answer::Changed
        );
        assert_eq!(
            second_view.request(paused.revision, Running, glib::monotonic_time()),
            Answer::Saved
        );
        assert_eq!(second_view.status().unwrap().mode, Running);
        assert_eq!(
            second_view.request(paused.revision, Running, glib::monotonic_time()),
            Answer::Changed
        );
    }
}
