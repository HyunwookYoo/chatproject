//! When my own record is next published or looked up, and the progress the screen shows.
//! Pure: the account actor passes the time in and applies the result.
#![cfg_attr(
    not(test),
    expect(dead_code, reason = "the account actor's publish loop drives it")
)]
use super::super::{PublicationState, PublishProgress, PublishStep};
use crate::CoreError;
use std::time::Duration;

pub(super) const FAST_DELAYS_S: [u64; 5] = [3, 5, 10, 20, 40];
pub(super) const STEADY_DELAY_S: u64 = 60;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Attempt {
    Failed,
    Published,
    Observed,
}

#[derive(Clone, Copy)]
struct Streak {
    since: u64,
    attempts: u32,
    step: PublishStep,
}

#[derive(Default)]
pub(super) struct PublishRetry {
    /// Open from the first attempt until my record is observed.
    streak: Option<Streak>,
    /// Attempts since the streak opened or the last `reset`; picks the delay.
    done: u32,
}
impl PublishRetry {
    pub(super) fn start(&mut self, now: u64) {
        self.open(now);
    }
    pub(super) fn finish(&mut self, attempt: Attempt, now: u64) -> Duration {
        let step = match attempt {
            Attempt::Observed => {
                self.streak = None;
                self.done = 0;
                return Duration::from_secs(STEADY_DELAY_S);
            }
            Attempt::Failed => PublishStep::NoAnswer,
            Attempt::Published => PublishStep::Checking,
        };
        let streak = self.open(now);
        streak.attempts = streak.attempts.saturating_add(1);
        streak.step = step;
        self.done = self.done.saturating_add(1);
        let delay = FAST_DELAYS_S.get(self.done as usize - 1).copied().unwrap_or(STEADY_DELAY_S);
        Duration::from_secs(delay)
    }
    /// The next delays start fast again; the streak keeps its start and count.
    pub(super) fn reset(&mut self) {
        self.done = 0;
    }
    pub(super) fn progress(&self, next_at: u64) -> Option<PublishProgress> {
        self.streak.map(|s| PublishProgress {
            step: s.step,
            since: s.since,
            attempts: s.attempts,
            next_at,
        })
    }
    fn open(&mut self, now: u64) -> &mut Streak {
        self.streak.get_or_insert(Streak {
            since: now,
            attempts: 0,
            step: PublishStep::Trying,
        })
    }
}

pub(super) fn attempt_of(
    result: &Result<(), CoreError>,
    state: PublicationState,
    pending: usize,
) -> Attempt {
    if state == PublicationState::Observed && pending == 0 {
        Attempt::Observed
    } else if result.is_ok() && pending > 0 {
        Attempt::Published
    } else {
        Attempt::Failed
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ErrorCode;

    #[test]
    fn fast_delays_then_steady() {
        let mut r = PublishRetry::default();
        r.start(1000);
        let got: Vec<u64> = (0..7).map(|_| r.finish(Attempt::Failed, 1000).as_secs()).collect();
        assert_eq!(got, [3, 5, 10, 20, 40, 60, 60]);
    }

    #[test]
    fn published_waits_three_seconds_then_observed_ends_the_streak() {
        let mut r = PublishRetry::default();
        r.start(1000);
        assert_eq!(r.finish(Attempt::Published, 1001).as_secs(), 3);
        assert_eq!(
            r.progress(1004).unwrap(),
            PublishProgress { step: PublishStep::Checking, since: 1000, attempts: 1, next_at: 1004 }
        );
        assert_eq!(r.finish(Attempt::Observed, 1004).as_secs(), 60);
        assert_eq!(r.progress(1064), None);
    }

    #[test]
    fn reset_restarts_fast_delays_and_keeps_since() {
        let mut r = PublishRetry::default();
        r.start(1000);
        for _ in 0..3 {
            r.finish(Attempt::Failed, 1000);
        }
        r.reset();
        assert_eq!(r.finish(Attempt::Failed, 1020).as_secs(), 3);
        assert_eq!(
            r.progress(1023),
            Some(PublishProgress { step: PublishStep::NoAnswer, since: 1000, attempts: 4, next_at: 1023 })
        );
    }

    #[test]
    fn a_new_streak_after_observed_starts_at_trying() {
        let mut r = PublishRetry::default();
        r.start(1000);
        r.finish(Attempt::Failed, 1000);
        r.finish(Attempt::Observed, 1003);
        r.start(2000);
        assert_eq!(
            r.progress(2000),
            Some(PublishProgress { step: PublishStep::Trying, since: 2000, attempts: 0, next_at: 2000 })
        );
        assert_eq!(r.finish(Attempt::Failed, 2000).as_secs(), 3);
    }

    #[test]
    fn start_during_a_streak_keeps_it() {
        let mut r = PublishRetry::default();
        r.start(1000);
        r.finish(Attempt::Failed, 1000);
        r.start(1003);
        assert_eq!(
            r.progress(1008),
            Some(PublishProgress { step: PublishStep::NoAnswer, since: 1000, attempts: 1, next_at: 1008 })
        );
    }

    #[test]
    fn attempt_of_table() {
        let ok = Ok(());
        let unavailable = Err(CoreError::new(ErrorCode::RecordUnavailable, "fixture"));
        let conflict = Err(CoreError::new(ErrorCode::RecordConflict, "fixture"));
        assert_eq!(attempt_of(&ok, PublicationState::Observed, 0), Attempt::Observed);
        assert_eq!(attempt_of(&ok, PublicationState::Pending, 1), Attempt::Published);
        assert_eq!(attempt_of(&unavailable, PublicationState::LocalBlocked, 1), Attempt::Failed);
        assert_eq!(attempt_of(&ok, PublicationState::Observed, 1), Attempt::Published);
        assert_eq!(attempt_of(&conflict, PublicationState::Conflict, 1), Attempt::Failed);
    }
}
