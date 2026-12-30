//! Own-device pull scheduling. The manager performs the actual dials and exchanges.
use super::*;
use std::sync::atomic::Ordering;

#[derive(Default)]
pub(super) struct Retry {
    // None means the wait has been spent. Keep the delay for the next failure.
    at: Option<u64>,
    delay: u64,
}

impl Runtime {
    /// Pulls from `installation` at the next poll, or again once its running pull ends.
    pub(super) fn schedule(&mut self, installation: InstallationId) {
        match self.pulls.get_mut(&installation) {
            Some(pull) => pull.again = true,
            None => {
                self.due.insert(installation);
            }
        }
    }
    /// As `schedule`, unless a back-off is running, which would start anew.
    pub(in crate::account::manager) fn look_for(&mut self, installation: InstallationId) {
        let waits = |retry: &Retry| retry.at.is_some();
        if !self.retry.get(&installation).is_some_and(waits) {
            self.schedule(installation);
        }
    }
    /// A pull from `installation` failed: it is tried again after a back-off twice the last one
    /// (`PULL_RETRY_MIN_MS` the first time), at most `PULL_RETRY_MAX_MS`.
    pub(super) fn back_off(&mut self, installation: InstallationId, now: u64) {
        let delay = self
            .retry
            .get(&installation)
            .map_or(PULL_RETRY_MIN_MS, |retry| {
                retry
                    .delay
                    .saturating_mul(2)
                    .clamp(PULL_RETRY_MIN_MS, PULL_RETRY_MAX_MS)
            });
        self.retry.insert(
            installation,
            Retry {
                at: Some(now.saturating_add(delay)),
                delay,
            },
        );
    }
    /// `installation` is dialed at the first poll with the network up, without waiting for a
    /// back-off first; the back-off it had stays for the next failure.
    pub(super) fn dial_when_online(&mut self, installation: InstallationId) {
        self.retry.entry(installation).or_default().at = None;
        self.due.insert(installation);
    }
    /// Sync over connection `conn` with `installation` stops for now (`Refused`, or a page out
    /// of order): that device is pulled from again after a back-off twice the last one
    /// (`STOPPED_RETRY_MIN_MS` the first time), at most `STOPPED_RETRY_MAX_MS`.
    pub(super) fn stop(&mut self, conn: usize, installation: InstallationId, now: u64) {
        let delay = self
            .stop_delay
            .get(&installation)
            .map_or(STOPPED_RETRY_MIN_MS, |last| {
                last.saturating_mul(2).min(STOPPED_RETRY_MAX_MS)
            });
        self.stop_delay.insert(installation, delay);
        self.stopped
            .insert(conn, (installation, now.saturating_add(delay)));
    }

    /// A pull or a `Notify` over `session` got no answer. The second in a row closes it: packets may go
    /// one way only on it, for as long as it is open. The device is dialed again after its back-off.
    /// `seen` is the count when the request went out. If that changed since, a request that was out at the
    /// same time was lost too, and one bad moment counts once.
    pub(super) fn unanswered(&mut self, session: &Session, seen: u32, now: u64) {
        let (at, wait) = self.redial.entry(session.grant.installation).or_default();
        let count = &session.unanswered;
        let counted = count.compare_exchange(seen, seen + 1, Ordering::AcqRel, Ordering::Acquire);
        if counted.is_err() || seen == 0 || now < *at {
            return;
        }
        // Starts over once it was not needed for a long time.
        let last = if now < at.saturating_add(REDIAL_MAX_MS) { *wait } else { 0 };
        *wait = last.saturating_mul(2).clamp(REDIAL_MIN_MS, REDIAL_MAX_MS);
        *at = now.saturating_add(*wait);
        session.conn.close(0u32.into(), b"no answer");
        #[cfg(all(feature = "test-hooks", debug_assertions))]
        {
            self.trace.silent += 1;
        }
    }

    pub(super) fn observe_sessions(
        &mut self,
        current_ticket: u64,
        epoch: Option<u64>,
        unchanged: bool,
        ready: BTreeSet<InstallationId>,
        connected: impl Fn(usize) -> bool,
        now: u64,
    ) {
        let (ticket, previous_epoch, before) =
            std::mem::replace(&mut self.ready, (current_ticket, epoch, ready.clone()));
        if ticket == current_ticket && epoch.is_some() && previous_epoch == epoch && unchanged {
            for installation in before.difference(&ready) {
                // The answer may still finish the pull successfully or with Refused.
                // Recheck the loss next poll, under the same lifecycle and network epoch.
                if self.pulls.contains_key(installation) {
                    self.ready.2.insert(*installation);
                    continue;
                }
                // A retry spent during a Refused wait keeps its delay but has no timer.
                let scheduled = self
                    .retry
                    .get(installation)
                    .is_some_and(|retry| retry.at.is_some());
                if !scheduled && !self.due.contains(installation) {
                    self.back_off(*installation, now);
                }
            }
        }
        let Runtime { stopped, due, .. } = self;
        // A stopped session whose wait is over is synced over again: its device is due.
        stopped.retain(|id, (installation, until)| {
            if !connected(*id) {
                return false;
            }
            if now >= *until {
                due.insert(*installation);
                return false;
            }
            true
        });
    }

    pub(super) fn take_due(&mut self, now: u64) -> BTreeSet<InstallationId> {
        for (&installation, retry) in &mut self.retry {
            if retry.at.is_some_and(|at| now >= at) {
                retry.at = None;
                self.due.insert(installation);
            }
        }
        std::mem::take(&mut self.due)
    }

    pub(super) fn waited(&self, installation: InstallationId) -> bool {
        self.retry
            .get(&installation)
            .is_some_and(|retry| retry.at.is_none())
    }

    pub(super) fn finish_pull(
        &mut self,
        holder: InstallationId,
        ended: Ended,
        again: bool,
        now: u64,
    ) {
        match ended {
            Ended::Done => {
                self.retry.remove(&holder);
                self.stop_delay.remove(&holder);
            }
            Ended::Failed => self.back_off(holder, now),
            Ended::Stopped => {}
        }
        if again {
            self.due.insert(holder);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const PEER: InstallationId = InstallationId([1; 32]);

    #[test]
    fn spent_wait_keeps_its_delay_until_a_pull_finishes() {
        let mut m = Runtime::default();
        m.back_off(PEER, 0);
        assert!(m.take_due(999).is_empty());
        assert!(m.take_due(1000).contains(&PEER));
        assert!(m.waited(PEER));
        assert!(m.take_due(1001).is_empty());
        m.finish_pull(PEER, Ended::Failed, false, 1001);
        assert!(!m.waited(PEER));
        assert!(m.take_due(3000).is_empty());
        assert!(m.take_due(3001).contains(&PEER));
        m.finish_pull(PEER, Ended::Done, true, 3001);
        assert!(!m.waited(PEER));
        assert!(m.take_due(3001).contains(&PEER));
        m.back_off(PEER, 3001);
        assert!(m.take_due(4001).contains(&PEER));
    }

    #[test]
    fn only_an_uninterrupted_network_rearms_a_spent_retry() {
        for (ticket, epoch, stable, should_retry) in [
            (1, Some(3), true, true),
            (2, Some(3), true, false),
            (1, Some(4), true, false),
            (1, None, true, false),
            (1, Some(3), false, false),
        ] {
            let mut m = Runtime::default();
            m.observe_sessions(1, Some(3), true, [PEER].into(), |_| true, 0);
            m.dial_when_online(PEER);
            assert!(m.take_due(0).contains(&PEER));
            m.observe_sessions(ticket, epoch, stable, BTreeSet::new(), |_| false, 1);
            assert_eq!(m.take_due(1001).contains(&PEER), should_retry);
        }
    }
}
