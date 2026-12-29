//! Whose turn it is to make the next Commit of a group, and making it (M9 design 7.1, 7.5).
//!
//! What there is to do is worked out again each time the group is read, so whatever fails here, and
//! whoever does not do its part, leaves it to be done. The actor looks at the turns at each of its
//! ticks, which it has anyway.
use super::*;
use crate::group::work::{Goal, Work, grant, keys_last_ms, turn_wait_ms, work};
use crate::group::{TURN_MS, WAIT_MS, WAIT_SPREAD_MS};
use crate::message::group_store::CommitWhy;

/// New keys wait for no turn. But several devices whose keys are old may meet at once, so each takes
/// a moment of its own.
const KEYS_SPREAD_MS: u64 = 30_000;
/// How long a device whose text waits for the Commit leaves it to those in front. The first of them has begun
/// by then, so its Commit and this one meet only where the way between the devices takes about as long as
/// this. If it does not commit, this one may meet that of the next in turn.
const FRONT_MS: u64 = 1_000;
/// The wait after a try that came to nothing, doubling up to `RETRY_MAX_MS`.
const RETRY_MS: u64 = 5_000;
const RETRY_MAX_MS: u64 = 300_000;

/// What there is to commit in a group where this device may commit now.
pub(super) struct Plan {
    work: Work,
    /// Since when this device's leaf has its keys (wall time).
    keys_at: u64,
    /// The other devices with a leaf. Only they can take a turn.
    others: BTreeSet<DeviceId>,
    turn: Option<Turn>,
}
/// Scheduler times.
#[derive(Default)]
struct Turn {
    /// The turn stays while some of this is to do, whatever else changes, or any member could put
    /// it off for ever. It is empty when the turn is for new keys.
    goal: Goal,
    /// `None` until it is set, and again when a Commit did part of the goal: its maker may be at the
    /// next one. The devices in front have `front` more after that.
    at: Option<u64>,
    front: u64,
    /// How long it waited after the last try.
    retry: u64,
}

impl Plan {
    /// `None` while this device may not commit: it is out, it is not in yet, or nobody else is known
    /// to have its last Commit. `before` is the plan from when the group was read last.
    pub(super) fn read(
        status: &GroupStatus,
        me: DeviceId,
        winner_here: bool,
        before: Option<Self>,
    ) -> Option<Self> {
        let mut others: BTreeSet<_> = status.tip.leaves.iter().copied().collect();
        let may = others.remove(&me)
            && status.phase == GroupPhase::Member
            && status.roster.allows(me)
            && !status.unproven;
        if !may {
            return None;
        }
        let leaves = status.leaves.iter().map(|leaf| (leaf.device, leaf.join_at));
        let leaves: Vec<_> = leaves.collect();
        let mut joins = status.joins.clone();
        grant(&mut joins, &leaves, winner_here);
        let work = work(&status.roster, me, &leaves, &joins);
        let mut turn = before.and_then(|before| before.turn);
        if let Some(now) = &mut turn
            && now.goal.follow(&status.roster, &leaves, &joins)
        {
            now.at = None;
        }
        let idle = work == Work::default();
        turn = turn.filter(|turn| turn.goal.is_empty() == idle);
        if turn.is_none() && !idle {
            turn = Some(Turn {
                goal: Goal::new(&work, &joins),
                ..Turn::default()
            });
        }
        Some(Self {
            turn,
            work,
            keys_at: status.keys_at_ms,
            others,
        })
    }

    /// What to commit now, if this device's turn has come. A turn begins here. While entries still
    /// come in, one of them may be the Commit that did the work, so that takes as long as one device
    /// more in front.
    ///
    /// `owes`: a text of this device waits for this Commit (`Waiting::owes`), and only this device can seal
    /// it again. Its app may end soon, so all devices in front have `FRONT_MS` together.
    fn due(
        &mut self,
        me: DeviceId,
        links: &BTreeMap<DeviceId, Link>,
        (now, wall): (u64, u64),
        (catching_up, owes): (bool, bool),
    ) -> Option<CommitWhy> {
        let online = self.others.iter().filter(|other| links.contains_key(other));
        let online: BTreeSet<_> = online.copied().collect();
        // A date far ahead comes from a clock that was wrong.
        let old = wall.abs_diff(self.keys_at) >= keys_last_ms(me);
        let why = if self.work != Work::default() {
            CommitWhy::Work
        } else if old && !online.is_empty() {
            CommitWhy::Keys
        } else {
            self.turn = None;
            return None;
        };
        let turn = self.turn.get_or_insert_default();
        let at = *turn.at.get_or_insert_with(|| {
            let (front, wait) = if why == CommitWhy::Keys {
                (0, random_to(KEYS_SPREAD_MS))
            } else {
                let front = turn_wait_ms(me, &online, &self.work.remove, 0);
                (front, WAIT_MS + random_to(WAIT_SPREAD_MS))
            };
            turn.front = front;
            now.saturating_add(wait)
        });
        let most = if owes { FRONT_MS } else { u64::MAX };
        let front = turn.front.min(most);
        let late = if catching_up { TURN_MS } else { 0 };
        (at.saturating_add(front + late) <= now).then_some(why)
    }
    /// Nothing came of this device's turn. If the same work is left, it takes another one.
    fn again(&mut self, now: u64) {
        if let Some(turn) = &mut self.turn {
            turn.retry = (turn.retry * 2).clamp(RETRY_MS, RETRY_MAX_MS);
            (turn.at, turn.front) = (Some(now.saturating_add(turn.retry)), 0);
        }
    }
}
fn random_to(most: u64) -> u64 {
    getrandom::u64().unwrap_or(0) % (most + 1)
}

impl Manager {
    /// The group is read again at the next turn of the actor, and with that what there is to commit.
    pub(super) fn group_work_soon(&mut self, group: GroupId) {
        if let Some(known) = self.known_group(group) {
            known.stale = true;
            self.group_soon();
        }
    }
    /// Another device has entries of this one. The last Commit may be among them, which held up the
    /// next.
    pub(super) fn group_has_witness(&mut self, group: GroupId) {
        if self.known_group(group).is_some_and(|g| g.plan.is_none()) {
            self.group_work_soon(group);
        }
    }

    /// Commits where this device's turn has come, in one group at a time.
    pub(super) async fn take_turns(&mut self, request: Request) -> Result<(), CoreError> {
        let me = self.group_me()?;
        let times = (self.schedule_now(), self.services.clock.wall_ms());
        let runtime = &mut self.messages.group;
        let mut groups = runtime.groups.iter_mut().flatten();
        let due = groups.find_map(|(group, known)| {
            let waits = (known.is_catching_up(), known.waiting.owes);
            let plan = known.plan.as_mut()?;
            let why = plan.due(me, &runtime.links, times, waits)?;
            Some((*group, why))
        });
        let Some((group, why)) = due else {
            return Ok(());
        };
        #[cfg(all(feature = "test-hooks", debug_assertions))]
        {
            runtime.trace.tries += 1;
        }
        // The error is not the other groups' matter, and the work is still there.
        if !matches!(self.commit_group(group, why, request).await, Ok(true)) {
            if let Some(plan) = self.known_group(group).and_then(|g| g.plan.as_mut()) {
                plan.again(times.0);
            }
            self.group_work_soon(group);
        }
        Ok(())
    }
    /// Before a text is sealed: takes out everyone who has to go, or they could read it. This waits
    /// for no turn and no other device.
    pub(super) async fn group_commit_removals(
        &mut self,
        group: GroupId,
        request: Request,
    ) -> Result<(), CoreError> {
        // One Commit may not have room for all the reasons.
        while self
            .commit_group(group, CommitWhy::Removals, request)
            .await?
        {}
        Ok(())
    }
    /// Makes a Commit and gives it to every member with a session. `false`: there was none to make.
    async fn commit_group(
        &mut self,
        group: GroupId,
        why: CommitWhy,
        request: Request,
    ) -> Result<bool, CoreError> {
        #[cfg(all(feature = "test-hooks", debug_assertions))]
        if self.messages.group.never_commit {
            return Ok(false);
        }
        let wall = self.services.clock.wall_ms();
        let known = self.known_group(group);
        let op = GroupDbOp::Commit {
            why,
            winner_here: known.is_some_and(|known| known.winner_here()),
            wall,
        };
        let GroupDbReply::Committed(made) = self.groups_db(group, op, request).await? else {
            return Err(unavailable(ErrorCode::InvalidMessage));
        };
        let Some(made) = made else {
            return Ok(false);
        };
        self.group_work_soon(group);
        self.group_spread(group, made.entries, request).await;
        Ok(true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::account::InstallationId;

    /// The time of its own is over at 1500, and three devices are in front.
    #[test]
    fn a_device_whose_text_waits_gives_all_in_front_one_second() {
        let guest = DeviceId {
            peer: PeerId([9; 32]),
            installation: InstallationId([9; 32]),
        };
        let mut plan = Plan {
            work: Work {
                add: vec![guest],
                ..Work::default()
            },
            keys_at: 0,
            others: BTreeSet::new(),
            turn: Some(Turn {
                at: Some(1_500),
                front: 3 * TURN_MS,
                ..Turn::default()
            }),
        };
        for (catching_up, owes, from) in [
            (false, true, 2_500),
            (true, true, 12_500),
            (false, false, 31_500),
        ] {
            let mut is_due = |now| {
                let waits = (catching_up, owes);
                plan.due(guest, &BTreeMap::new(), (now, 0), waits).is_some()
            };
            assert!(!is_due(from - 1), "{catching_up} {owes}");
            assert!(is_due(from), "{catching_up} {owes}");
        }
    }
}
