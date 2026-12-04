//! When my own record is next published or looked up, and the progress the screen shows.
//! Pure: the account actor passes the time in and applies the result.
use super::super::{PublicationState, PublishProgress, PublishStep};
use crate::{CoreError, ErrorCode};
use std::time::Duration;

pub(super) const FAST_DELAYS_S: [u64; 5] = [3, 5, 10, 20, 40];
pub(super) const STEADY_DELAY_S: u64 = 60;
/// A resume nudge waits this long after the last attempt ended: the soonest the schedule itself
/// tries again.
pub(super) const NUDGE_MIN_GAP: Duration = Duration::from_secs(FAST_DELAYS_S[0]);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Attempt {
    /// The record network did not answer (`RecordUnavailable`, `NetworkTimeout`).
    Unanswered,
    /// This device may not publish now (a conflict, the clock, membership).
    Blocked,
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
    /// Open from the first attempt until my record is observed or publishing is blocked.
    streak: Option<Streak>,
    /// Attempts since the streak opened or the last `reset`; picks the delay.
    done: u32,
    /// When the last attempt ended.
    ended: Option<tokio::time::Instant>,
}
impl PublishRetry {
    pub(super) fn start(&mut self, now: u64) {
        self.open(now);
    }
    pub(super) fn finish(
        &mut self,
        attempt: Attempt,
        now: u64,
        ended: tokio::time::Instant,
    ) -> Duration {
        self.ended = Some(ended);
        let step = match attempt {
            Attempt::Observed | Attempt::Blocked => {
                self.streak = None;
                self.done = 0;
                return Duration::from_secs(STEADY_DELAY_S);
            }
            Attempt::Unanswered => PublishStep::NoAnswer,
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
    /// The soonest a resume nudge may try; `None` before any attempt has ended.
    pub(super) fn nudge_not_before(&self) -> Option<tokio::time::Instant> {
        self.ended.map(|ended| ended + NUDGE_MIN_GAP)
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
    match (result, state) {
        (_, PublicationState::Observed) if pending == 0 => Attempt::Observed,
        (_, PublicationState::Conflict) => Attempt::Blocked,
        (Ok(()), _) if pending > 0 => Attempt::Published,
        (Err(e), _) if matches!(e.code, ErrorCode::RecordUnavailable | ErrorCode::NetworkTimeout) => {
            Attempt::Unanswered
        }
        _ => Attempt::Blocked,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::time::Instant;

    #[test]
    fn fast_delays_then_steady() {
        let mut r = PublishRetry::default();
        r.start(1000);
        let got: Vec<u64> = (0..7).map(|_| r.finish(Attempt::Unanswered, 1000, Instant::now()).as_secs()).collect();
        assert_eq!(got, [3, 5, 10, 20, 40, 60, 60]);
    }

    #[test]
    fn published_waits_three_seconds_then_observed_ends_the_streak() {
        let mut r = PublishRetry::default();
        r.start(1000);
        assert_eq!(r.finish(Attempt::Published, 1001, Instant::now()).as_secs(), 3);
        assert_eq!(
            r.progress(1004).unwrap(),
            PublishProgress { step: PublishStep::Checking, since: 1000, attempts: 1, next_at: 1004 }
        );
        assert_eq!(r.finish(Attempt::Observed, 1004, Instant::now()).as_secs(), 60);
        assert_eq!(r.progress(1064), None);
    }

    #[test]
    fn reset_restarts_fast_delays_and_keeps_since() {
        let mut r = PublishRetry::default();
        r.start(1000);
        for _ in 0..3 {
            r.finish(Attempt::Unanswered, 1000, Instant::now());
        }
        r.reset();
        assert_eq!(r.finish(Attempt::Unanswered, 1020, Instant::now()).as_secs(), 3);
        assert_eq!(
            r.progress(1023),
            Some(PublishProgress { step: PublishStep::NoAnswer, since: 1000, attempts: 4, next_at: 1023 })
        );
    }

    #[test]
    fn a_new_streak_after_observed_starts_at_trying() {
        let mut r = PublishRetry::default();
        r.start(1000);
        r.finish(Attempt::Unanswered, 1000, Instant::now());
        r.finish(Attempt::Observed, 1003, Instant::now());
        r.start(2000);
        assert_eq!(
            r.progress(2000),
            Some(PublishProgress { step: PublishStep::Trying, since: 2000, attempts: 0, next_at: 2000 })
        );
        assert_eq!(r.finish(Attempt::Unanswered, 2000, Instant::now()).as_secs(), 3);
    }

    #[test]
    fn start_during_a_streak_keeps_it() {
        let mut r = PublishRetry::default();
        r.start(1000);
        r.finish(Attempt::Unanswered, 1000, Instant::now());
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
        let timeout = Err(CoreError::new(ErrorCode::NetworkTimeout, "fixture"));
        let restricted = Err(CoreError::new(ErrorCode::AccountRestricted, "fixture"));
        let conflict = Err(CoreError::new(ErrorCode::RecordConflict, "fixture"));
        assert_eq!(attempt_of(&ok, PublicationState::Observed, 0), Attempt::Observed);
        assert_eq!(attempt_of(&ok, PublicationState::Pending, 1), Attempt::Published);
        assert_eq!(attempt_of(&unavailable, PublicationState::LocalBlocked, 1), Attempt::Unanswered);
        assert_eq!(attempt_of(&timeout, PublicationState::Pending, 1), Attempt::Unanswered);
        assert_eq!(attempt_of(&ok, PublicationState::Observed, 1), Attempt::Published);
        assert_eq!(attempt_of(&conflict, PublicationState::Conflict, 1), Attempt::Blocked);
        assert_eq!(attempt_of(&restricted, PublicationState::LocalBlocked, 1), Attempt::Blocked);
        assert_eq!(attempt_of(&unavailable, PublicationState::Conflict, 1), Attempt::Blocked);
    }

    #[test]
    fn blocked_ends_the_streak_until_the_next_start() {
        let mut r = PublishRetry::default();
        r.start(1000);
        r.finish(Attempt::Unanswered, 1000, Instant::now());
        assert_eq!(r.finish(Attempt::Blocked, 1003, Instant::now()).as_secs(), 60);
        assert_eq!(r.progress(1063), None);
        r.start(1063);
        assert_eq!(r.finish(Attempt::Unanswered, 1063, Instant::now()).as_secs(), 3);
    }

    #[test]
    fn nudge_waits_out_the_gap_after_an_attempt_ends() {
        let mut r = PublishRetry::default();
        assert_eq!(r.nudge_not_before(), None);
        let t0 = Instant::now();
        r.start(1000);
        r.finish(Attempt::Unanswered, 1000, t0);
        assert_eq!(r.nudge_not_before(), Some(t0 + Duration::from_secs(3)));
        r.finish(Attempt::Observed, 1003, t0 + Duration::from_secs(3));
        assert_eq!(r.nudge_not_before(), Some(t0 + Duration::from_secs(6)));
        assert_eq!(NUDGE_MIN_GAP, Duration::from_secs(FAST_DELAYS_S[0]));
    }
}
