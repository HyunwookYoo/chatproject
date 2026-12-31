//! When my own record is next published, looked up or put again, and the progress the screen
//! shows. Pure but for `keep_alive_delay`'s draw: the account actor passes the time and the
//! waits in and applies the result.
use super::super::{PublicationState, PublishProgress, PublishStep};
use crate::{CoreError, ErrorCode};
use std::time::Duration;

pub(super) const FAST_DELAYS_S: [u64; 5] = [3, 5, 10, 20, 40];
/// A new device looks sooner for the list that finishes its link: a person waits for it.
pub(super) const IMPORT_DELAYS_S: [u64; 7] = [1, 2, 3, 5, 10, 20, 40];
pub(super) const STEADY_DELAY_S: u64 = 60;
/// A resume nudge waits this long after the last attempt ended: the soonest the schedule itself
/// tries again.
pub(super) const NUDGE_MIN_GAP: Duration = Duration::from_secs(FAST_DELAYS_S[0]);
/// An observed record is put again at most this long after this device last put it. BEP 44 lets
/// a node drop an item that is not put again within 2 hours and asks for a put once an hour.
pub(super) const KEEP_ALIVE_S: u64 = 3600;
/// Up to this much is taken off each wait at random, so the puts keep no fixed clock.
pub(super) const KEEP_ALIVE_JITTER_S: u64 = 600;

/// `KEEP_ALIVE_S` less a random part of `KEEP_ALIVE_JITTER_S`: the wait before my observed
/// record is put again, and before a record in conflict, or one whose renewal was refused, is
/// looked up again.
pub(super) fn keep_alive_delay() -> Duration {
    let jitter = getrandom::u64().unwrap_or(0) % (KEEP_ALIVE_JITTER_S + 1);
    Duration::from_secs(KEEP_ALIVE_S - jitter)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Attempt {
    /// The record network did not answer (`RecordUnavailable`, `NetworkTimeout`).
    Unanswered,
    /// This device may not publish now (the clock, membership).
    Blocked,
    /// My record is in conflict. `reconcile` holds every lookup while it is, so only the user's
    /// `Resolve` or `RepublishAccepted` ends it. Any lookup ends one that is none by M3 5.1 (`drop_old_conflict`).
    Conflict,
    Published,
    Observed,
}

/// When the accepted packet `hash` is next put again.
#[derive(Clone, Copy)]
struct Kept {
    hash: [u8; 32],
    due: u64,
}

#[derive(Clone, Copy)]
struct Streak {
    since: u64,
    attempts: u32,
    step: PublishStep,
    /// A put got through.
    put: bool,
}

#[derive(Default)]
pub(super) struct PublishRetry {
    /// Open from the first attempt until my record is observed or publishing is blocked.
    streak: Option<Streak>,
    /// Attempts since the streak opened or the last `reset`; picks the delay.
    done: u32,
    /// When the last attempt ended.
    ended: Option<tokio::time::Instant>,
    /// The packet this device last put, and when it is put again.
    kept: Option<Kept>,
    /// The network refused the renewal of the attempt that ends next (`refused`).
    refused: bool,
    /// It refused the one before too, with no list found since: the looks are far apart.
    quiet: bool,
    /// The attempts look for the list of a pending import.
    pub(super) import: bool,
    /// The put that ends next is looked up at once (`confirm_at_once`).
    at_once: bool,
}
impl PublishRetry {
    pub(super) fn start(&mut self, now: u64) {
        self.open(now);
    }
    /// How long until the next attempt after one that ended as `attempt`; `None` once my record
    /// is observed, which is put again (`keep_alive`) and never looked up on a schedule.
    /// `quiet` is the wait in conflict and after a renewal that was refused again
    /// (`keep_alive_delay`).
    pub(super) fn finish(
        &mut self,
        attempt: Attempt,
        now: u64,
        ended: tokio::time::Instant,
        quiet: Duration,
    ) -> Option<Duration> {
        self.ended = Some(ended);
        let refused = std::mem::take(&mut self.refused);
        let at_once = std::mem::take(&mut self.at_once);
        let step = match attempt {
            Attempt::Observed | Attempt::Blocked | Attempt::Conflict => {
                self.streak = None;
                self.done = 0;
                self.quiet = false;
                return match attempt {
                    Attempt::Observed => None,
                    Attempt::Conflict => Some(quiet),
                    _ => Some(Duration::from_secs(STEADY_DELAY_S)),
                };
            }
            Attempt::Unanswered => PublishStep::NoAnswer,
            Attempt::Published => PublishStep::Checking,
        };
        let streak = self.open(now);
        streak.attempts = streak.attempts.saturating_add(1);
        // The servers are back: the delays start fast again, so the put is soon looked for. Once in a
        // streak, so that servers that come and go are not asked more.
        let back = attempt == Attempt::Published && !streak.put && streak.step == PublishStep::NoAnswer;
        streak.put |= attempt == Attempt::Published;
        streak.step = step;
        if back {
            self.done = 0;
        }
        if attempt == Attempt::Published {
            self.quiet = false;
        } else if refused {
            if std::mem::replace(&mut self.quiet, true) {
                return Some(quiet);
            }
            self.done = 0;
        }
        if at_once && attempt == Attempt::Published {
            return Some(Duration::ZERO);
        }
        let delays = if self.import { IMPORT_DELAYS_S.as_slice() } else { &FAST_DELAYS_S };
        let delay = delays.get(self.done as usize).copied().unwrap_or(STEADY_DELAY_S);
        self.done = self.done.saturating_add(1);
        Some(Duration::from_secs(delay))
    }
    /// The wait before the first look of a pending import; the next ones follow on from it.
    pub(super) fn first_import_delay(&mut self) -> Duration {
        self.done = 1;
        Duration::from_secs(IMPORT_DELAYS_S[0])
    }
    /// The next attempt puts a new list. The one after it, which looks for that list, does not
    /// wait, but for a put that failed.
    pub(super) fn confirm_at_once(&mut self) {
        self.at_once = true;
    }
    /// The next delays start fast again; the streak keeps its start and count.
    pub(super) fn reset(&mut self) {
        self.done = 0;
    }
    /// The network refused my renewal as not the most recent: my record is looked up again after the
    /// first fast delay. Once: if that renewal is refused too, the next look waits `quiet`.
    pub(super) fn refused(&mut self) {
        self.refused = true;
    }
    /// Whether the renewals are refused again and again.
    pub(super) fn is_quiet(&self) -> bool {
        self.quiet
    }
    /// This device put the packet `hash` at `now`, or set out to: it is put again `delay` later.
    pub(super) fn kept(&mut self, hash: [u8; 32], now: u64, delay: Duration) {
        self.kept = Some(Kept {
            hash,
            due: now.saturating_add(delay.as_secs()),
        });
    }
    /// Whether to put the accepted packet `hash` again at `now`; when it is, the next put is
    /// `delay()` on. A packet this device has not put starts that wait now, unput: the lookup
    /// that found it shows the network holds it.
    pub(super) fn keep_alive(
        &mut self,
        hash: [u8; 32],
        now: u64,
        delay: impl FnOnce() -> Duration,
    ) -> bool {
        let due = self.kept.filter(|k| k.hash == hash).map(|k| now >= k.due);
        if due != Some(false) {
            self.kept(hash, now, delay());
        }
        due == Some(true)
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
            put: false,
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
        (_, PublicationState::Conflict) => Attempt::Conflict,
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

    /// The conflict wait a test passes as `keep_alive_delay`.
    const QUIET: Duration = Duration::from_secs(3_300);

    /// `finish` now: the seconds to the next attempt, `None` for none.
    fn end(r: &mut PublishRetry, attempt: Attempt, now: u64) -> Option<u64> {
        r.finish(attempt, now, Instant::now(), QUIET).map(|d| d.as_secs())
    }

    #[test]
    fn fast_delays_then_steady() {
        let mut r = PublishRetry::default();
        r.start(1000);
        let got: Vec<Option<u64>> = (0..7).map(|_| end(&mut r, Attempt::Unanswered, 1000)).collect();
        assert_eq!(got, [3, 5, 10, 20, 40, 60, 60].map(Some));
    }

    #[test]
    fn published_waits_three_seconds_then_observed_ends_the_streak_with_no_attempt_ahead() {
        let mut r = PublishRetry::default();
        r.start(1000);
        assert_eq!(end(&mut r, Attempt::Published, 1001), Some(3));
        assert_eq!(
            r.progress(1004).unwrap(),
            PublishProgress { step: PublishStep::Checking, since: 1000, attempts: 1, next_at: 1004 }
        );
        assert_eq!(end(&mut r, Attempt::Observed, 1004), None);
        assert_eq!(r.progress(1064), None);
    }

    #[test]
    fn the_first_put_after_an_outage_is_looked_for_soon() {
        let mut r = PublishRetry::default();
        r.start(1000);
        for _ in 0..7 {
            end(&mut r, Attempt::Unanswered, 1000);
        }
        // Servers that come and go start the fast delays only once.
        let answers = [Attempt::Published, Attempt::Unanswered].repeat(4);
        let got: Vec<Option<u64>> = answers.into_iter().map(|a| end(&mut r, a, 1000)).collect();
        assert_eq!(got, [3, 5, 10, 20, 40, 60, 60, 60].map(Some));
    }

    #[test]
    fn a_pending_import_looks_after_1_2_3_and_5_seconds_and_then_as_the_rest() {
        let mut r = PublishRetry { import: true, ..Default::default() };
        r.start(1000);
        assert_eq!(r.first_import_delay().as_secs(), 1);
        let got: Vec<Option<u64>> = (0..8).map(|_| end(&mut r, Attempt::Published, 1000)).collect();
        assert_eq!(got, [2, 3, 5, 10, 20, 40, 60, 60].map(Some));
    }

    #[test]
    fn a_new_list_is_looked_up_at_once_after_its_put_and_only_then() {
        let mut r = PublishRetry::default();
        r.start(1000);
        r.confirm_at_once();
        assert_eq!(end(&mut r, Attempt::Published, 1000), Some(0));
        assert_eq!(end(&mut r, Attempt::Published, 1000), Some(3));
        r.reset();
        r.confirm_at_once();
        assert_eq!(end(&mut r, Attempt::Unanswered, 1000), Some(3));
        assert_eq!(end(&mut r, Attempt::Published, 1000), Some(5));
    }

    #[test]
    fn reset_restarts_fast_delays_and_keeps_since() {
        let mut r = PublishRetry::default();
        r.start(1000);
        for _ in 0..3 {
            end(&mut r, Attempt::Unanswered, 1000);
        }
        r.reset();
        assert_eq!(end(&mut r, Attempt::Unanswered, 1020), Some(3));
        assert_eq!(
            r.progress(1023),
            Some(PublishProgress { step: PublishStep::NoAnswer, since: 1000, attempts: 4, next_at: 1023 })
        );
    }

    #[test]
    fn a_new_streak_after_observed_starts_at_trying() {
        let mut r = PublishRetry::default();
        r.start(1000);
        end(&mut r, Attempt::Unanswered, 1000);
        end(&mut r, Attempt::Observed, 1003);
        r.start(2000);
        assert_eq!(
            r.progress(2000),
            Some(PublishProgress { step: PublishStep::Trying, since: 2000, attempts: 0, next_at: 2000 })
        );
        assert_eq!(end(&mut r, Attempt::Unanswered, 2000), Some(3));
    }

    #[test]
    fn start_during_a_streak_keeps_it() {
        let mut r = PublishRetry::default();
        r.start(1000);
        end(&mut r, Attempt::Unanswered, 1000);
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
        assert_eq!(attempt_of(&conflict, PublicationState::Conflict, 1), Attempt::Conflict);
        assert_eq!(attempt_of(&restricted, PublicationState::LocalBlocked, 1), Attempt::Blocked);
        assert_eq!(attempt_of(&unavailable, PublicationState::Conflict, 1), Attempt::Conflict);
        assert_eq!(attempt_of(&conflict, PublicationState::LocalBlocked, 0), Attempt::Blocked);
    }

    #[test]
    fn blocked_ends_the_streak_until_the_next_start() {
        let mut r = PublishRetry::default();
        r.start(1000);
        end(&mut r, Attempt::Unanswered, 1000);
        assert_eq!(end(&mut r, Attempt::Blocked, 1003), Some(60));
        assert_eq!(r.progress(1063), None);
        r.start(1063);
        assert_eq!(end(&mut r, Attempt::Unanswered, 1063), Some(3));
    }

    #[test]
    fn a_conflict_ends_the_streak_and_waits_the_quiet_delay() {
        let mut r = PublishRetry::default();
        r.start(1000);
        end(&mut r, Attempt::Unanswered, 1000);
        assert_eq!(end(&mut r, Attempt::Conflict, 1003), Some(QUIET.as_secs()));
        assert_eq!(r.progress(1003), None);
    }

    #[test]
    fn a_refused_renewal_is_looked_up_soon_once_and_then_seldom() {
        let mut r = PublishRetry::default();
        r.start(1000);
        let end_refused = |r: &mut PublishRetry| {
            r.refused();
            end(r, Attempt::Unanswered, 1000)
        };
        end(&mut r, Attempt::Unanswered, 1000);
        assert_eq!(end_refused(&mut r), Some(3));
        assert_eq!([(); 3].map(|()| end_refused(&mut r)), [Some(QUIET.as_secs()); 3]);
        // No answer at all: the fast looks, which put nothing.
        assert_eq!(end(&mut r, Attempt::Unanswered, 1000), Some(5));
        assert_eq!(end_refused(&mut r), Some(QUIET.as_secs()));
        // A renewal that got through, or a list that was found, starts it anew.
        for good in [Attempt::Published, Attempt::Observed] {
            end(&mut r, good, 1000);
            assert_eq!(end_refused(&mut r), Some(3));
        }
    }

    #[test]
    fn keep_alive_comes_the_delay_after_the_last_put() {
        let mut r = PublishRetry::default();
        let (a, b, q) = ([1; 32], [2; 32], QUIET.as_secs());
        let quiet = || QUIET;
        r.kept(a, 1000, QUIET);
        assert!(!r.keep_alive(a, 1000 + q - 1, quiet));
        assert!(r.keep_alive(a, 1000 + q, quiet));
        assert!(!r.keep_alive(a, 1000 + 2 * q - 1, quiet), "the put moved the next one on");
        assert!(r.keep_alive(a, 1000 + 2 * q, quiet));
        assert!(!r.keep_alive(b, 5000, quiet), "a packet this device never put waits first");
        assert!(!r.keep_alive(b, 5000 + q - 1, quiet));
        assert!(r.keep_alive(b, 5000 + q, quiet));
    }

    #[test]
    fn keep_alive_delay_is_an_hour_less_up_to_ten_minutes() {
        for _ in 0..1000 {
            let delay = keep_alive_delay().as_secs();
            assert!((KEEP_ALIVE_S - KEEP_ALIVE_JITTER_S..=KEEP_ALIVE_S).contains(&delay), "{delay}");
        }
        assert_eq!((KEEP_ALIVE_S, KEEP_ALIVE_JITTER_S), (3600, 600));
    }

    #[test]
    fn nudge_waits_out_the_gap_after_an_attempt_ends() {
        let mut r = PublishRetry::default();
        assert_eq!(r.nudge_not_before(), None);
        let t0 = Instant::now();
        r.start(1000);
        r.finish(Attempt::Unanswered, 1000, t0, QUIET);
        assert_eq!(r.nudge_not_before(), Some(t0 + Duration::from_secs(3)));
        r.finish(Attempt::Observed, 1003, t0 + Duration::from_secs(3), QUIET);
        assert_eq!(r.nudge_not_before(), Some(t0 + Duration::from_secs(6)));
        assert_eq!(NUDGE_MIN_GAP, Duration::from_secs(FAST_DELAYS_S[0]));
    }
}
