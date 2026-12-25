//! The texts that went by while this device was out of a group's branch (M9 design 8.4). It asks its
//! account's other devices for them, one at a time and only over sessions that are up. If they are
//! still missing after a while, a line in the conversation says so. Everybody else is asked too, with
//! what else does not open (`send`), and the line does not wait for them.
//!
//! Which ones are missing is in the database (`group_store::missed`), so a new session, also after a
//! restart, asks for what is left.
use super::sync::{Out, Question, in_turn};
use super::*;
use std::ops::Range;

/// How much later than it was missed a text is asked for: the others may get it through this device.
const ASK_LATER_MS: u64 = 5_000;

/// What is missing in one group. The places are those in this device's log.
#[derive(Default)]
pub(super) struct Missed {
    /// The newest missed text, 0 if there is none.
    newest: u64,
    /// The other devices are asked for the texts up to here.
    ask_to: u64,
    /// When that moves on, and to where. One that comes meanwhile waits for the next time, or many
    /// could put it off for ever.
    next: Option<(u64, u64)>,
    /// A line still has to say that texts are missing.
    untold: bool,
    /// Since when it waits for them, as that is stored.
    back_at: Option<u64>,
}
impl Missed {
    /// What was missed before the start can be asked for at once.
    pub(super) fn new(status: &GroupStatus) -> Self {
        Self {
            ask_to: status.missed,
            ..Self::default()
        }
    }
    pub(super) fn read(&mut self, status: &GroupStatus) {
        self.newest = status.missed;
        (self.untold, self.back_at) = (status.untold, status.back_at_ms);
    }
    /// Whether the line waited long enough. A time ahead of now comes from a clock that was wrong.
    fn is_late(&self, now: u64) -> bool {
        let since = |at| now.checked_sub(at).is_none_or(|ms| ms >= ASK_AGAIN_MS);
        self.back_at.is_some_and(since)
    }
    fn go_on(&mut self, now: u64) {
        if let Some((_, to)) = self.next.take_if(|next| next.0 <= now) {
            self.ask_to = to;
        }
        if self.next.is_none() && self.ask_to < self.newest {
            self.next = Some((now.saturating_add(ASK_LATER_MS), self.newest));
        }
    }
}

impl Manager {
    /// After which place and up to which one `device` is still to be asked for the missed texts of a
    /// group. Only a device of this account is.
    fn may_have(&self, device: DeviceId, group: GroupId) -> Option<Range<u64>> {
        let runtime = &self.messages.group;
        let known = runtime.groups.as_ref()?.get(&group)?;
        let own = self.group_me().is_ok_and(|me| me.peer == device.peer);
        if !own || !known.members.contains(&device) {
            return None;
        }
        let after = runtime.links.get(&device)?.missed.get(&group);
        let places = after.copied().unwrap_or(0)..known.missed.ask_to;
        (!places.is_empty()).then_some(places)
    }
    pub(super) async fn next_missed(
        &mut self,
        device: DeviceId,
        request: Request,
    ) -> Result<Option<(Out, Question)>, CoreError> {
        let runtime = &self.messages.group;
        let (Some(groups), Some(link)) = (&runtime.groups, runtime.links.get(&device)) else {
            return Ok(None);
        };
        for group in in_turn(groups, link.missed_in) {
            let Some(places) = self.may_have(device, group) else {
                continue;
            };
            let after = places.start;
            let op = GroupDbOp::Missed { after };
            let reply = self.groups_db(group, op, request).await;
            let Ok(GroupDbReply::Missed(next)) = reply else {
                self.rest(device, []);
                return reply.map(|_| None);
            };
            let Some(link) = self.link_of(device) else {
                return Ok(None);
            };
            let Some((seq, hash)) = next else {
                // Others gave the rest.
                link.missed.insert(group, places.end);
                continue;
            };
            link.missed.insert(group, seq);
            link.missed_in = Some(group);
            let frame = GroupFrame::Plain { group, hash };
            let out = Out::Plain {
                group,
                seq,
                hash,
                missed: true,
            };
            return Ok(Some((out, Question::Group(frame))));
        }
        Ok(None)
    }

    /// Writes the lines that are due. This account's other devices had some time to come, counted from
    /// the return and not from each start, and one that is there is asked for everything first.
    pub(super) async fn tell_missed(&mut self, request: Request) -> Result<(), CoreError> {
        let now = self.schedule_now();
        let runtime = &mut self.messages.group;
        for known in runtime.groups.iter_mut().flat_map(BTreeMap::values_mut) {
            known.missed.go_on(now);
        }
        let runtime = &self.messages.group;
        let asks = |device: DeviceId, group: GroupId| {
            let link = runtime.links.get(&device);
            let link = link.filter(|link| link.rest_until <= now);
            link.is_some_and(|link| {
                matches!(&link.out, Some(Out::Plain { group: of, missed: true, .. }) if *of == group)
                    || runtime.versions.get(&device) == Some(&Version::M9)
                        && self.may_have(device, group).is_some()
            })
        };
        let wall = self.services.clock.wall_ms();
        let mut due = Vec::new();
        for (group, known) in runtime.groups.iter().flatten() {
            let missed = &known.missed;
            if missed.untold != missed.back_at.is_some() {
                due.push((*group, GroupDbOp::WaitForMissed { now }));
            } else if missed.is_late(now)
                && runtime.linked_by <= now
                && !known.members.iter().any(|device| asks(*device, *group))
            {
                due.push((*group, GroupDbOp::TellMissed { wall }));
            }
        }
        for (group, op) in due {
            self.groups_db(group, op, request).await?;
            if let Some(known) = self.known_group(group) {
                known.stale = true;
            }
        }
        Ok(())
    }
    #[cfg(all(feature = "test-hooks", debug_assertions))]
    pub(super) fn asks_for_missed(&self, device: DeviceId) -> bool {
        let mut groups = self.messages.group.groups.iter().flatten();
        groups.any(|(group, _)| self.may_have(device, *group).is_some())
    }
}
