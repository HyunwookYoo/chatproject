//! Sealing this device's texts and read positions, asking for texts that did not open, and
//! notifying what came (M9 design 7.4, 9.1, 10).
//!
//! What waits is in the rows (`group_store::texts`), and so is since when, so an app that is open for
//! a few seconds at a time gets there too.
use super::sync::{Link, Out, Question, TURN_ENTRIES};
use super::*;
use crate::group::{ALONE_MS, READ_EVERY_MS};
use crate::message::group_store::entries::NOTIFIER;
use crate::message::group_store::texts::Due;
use crate::message::mailbox_store::{MailboxDbOp, MailboxDbReply};
use std::ops::Range;

/// How long after a try that sealed nothing the next one comes, unless the group changes before.
const SEAL_AGAIN_MS: u64 = 5_000;
/// How long a notification waits for more texts while entries still come in.
const NOTIFY_GATHER_MS: u64 = 5_000;
/// A question about a text that does not open, and the answer to one, wait for a pull: it may bring
/// what opens the text, or the state to seal it in. They wait for this long at most, counted from when
/// the two devices met. Whoever gives without end cannot move that, and only makes them ask and seal
/// too early.
const PULL_WAIT_MS: u64 = 10_000;
/// How long after a device was busy it is asked for a text once more.
const UNOPENED_AGAIN_MS: u64 = 5_000;
/// A device is asked about `TURN_ENTRIES` texts at most in this time.
const ASKED_MS: u64 = 1_000;

/// What one device is asked about the texts that do not open here, as long as its session lasts.
#[derive(Default)]
pub(super) struct Asking {
    walks: BTreeMap<GroupId, Walk>,
    /// The group that it was asked about last. The others have their turn before that one.
    last: Option<GroupId>,
    /// Since when it was asked about how many (scheduler time).
    asked: (u64, usize),
}
impl Asking {
    fn count_at(&self, now: u64) -> usize {
        let (since, count) = self.asked;
        if now.abs_diff(since) < ASKED_MS {
            count
        } else {
            0
        }
    }
}
/// One way through a group's log. It goes past an entry that nobody has an answer for, and ends before
/// the next one begins, so each entry has its turn however many others a member adds.
#[derive(Clone)]
struct Walk {
    /// This device's state when it began. In another one it cannot open other entries.
    tip: CommitHash,
    to: u64,
    /// After which place it still has to look and up to which one, the next part last.
    left: Vec<Range<u64>>,
    /// The first question picks any entry, or a session that is always short would never come to the
    /// end.
    begun: bool,
    /// The device could not say about an entry after this place. The next walk begins there, and not
    /// before this time (scheduler time).
    again: Option<(u64, u64)>,
}

/// Texts and reads that came and are not notified yet. The marks for the texts are in the database.
pub(super) struct Notices {
    since: u64,
    /// Where this person has read on another device.
    read: BTreeSet<GroupId>,
}

impl Known {
    /// What to seal now. A text waits until one member's device gave everything it has, so that it is
    /// sealed in the state the others are in, or until it is clear that nobody is there.
    pub(super) fn to_seal(&self, now: u64, linked_by: u64) -> Option<Due> {
        if self.seal_after > now {
            return None;
        }
        // A time ahead of now comes from a clock that was wrong.
        let passed = |since: u64, ms| now.checked_sub(since).is_none_or(|passed| passed >= ms);
        let mut stands = self.stands.iter();
        let met = stands.any(|(device, stand)| stand.gave && self.members.contains(device));
        let alone = linked_by <= now;
        let texts = self.waiting.text_since;
        if texts.is_some_and(|since| met || alone && passed(since, ALONE_MS)) {
            return Some(Due::Text);
        }
        let read = self.waiting.read_after;
        let read = read.filter(|last| (met || alone) && passed(*last, READ_EVERY_MS));
        read.map(|_| Due::Read)
    }
    /// The walk that a device is on, or its next one if there is something to ask.
    fn walk(&self, last: Option<&Walk>, now: u64) -> Option<Walk> {
        let to = self.waiting.unopened;
        let (from, at) = match last {
            Some(walk) if !walk.left.is_empty() && to > 0 => return Some(walk.clone()),
            Some(walk) if walk.tip == self.tip => walk.again.unwrap_or((walk.to, 0)),
            _ => (0, 0),
        };
        (from < to && at <= now).then(|| Walk {
            tip: self.tip,
            to,
            left: std::iter::once(from..to).collect(),
            begun: false,
            again: None,
        })
    }
    pub(super) fn is_catching_up(&self) -> bool {
        self.pull.is_some() || !self.due.is_empty()
    }
    /// See `PULL_WAIT_MS`.
    fn waits_for_pull(&self, link: Option<&Link>, now: u64) -> bool {
        self.is_catching_up() && !link.is_some_and(|link| link.waited(now))
    }
}
impl Link {
    fn waited(&self, now: u64) -> bool {
        let met = now.checked_sub(self.since);
        met.is_none_or(|ms| ms >= PULL_WAIT_MS)
    }
}

impl Manager {
    /// Seals what is due. A failure is not the other groups' matter: the text stays where it is, and
    /// is tried again.
    pub(super) async fn seal_texts(&mut self, request: Request) {
        let now = self.schedule_now();
        let runtime = &self.messages.group;
        let groups = runtime.groups.iter().flatten();
        let due = groups.filter_map(|(group, known)| {
            let due = known.to_seal(now, runtime.linked_by)?;
            Some((*group, due))
        });
        for (group, due) in due.collect::<Vec<_>>() {
            self.seal_due(group, due, request).await;
        }
    }
    async fn seal_due(&mut self, group: GroupId, due: Due, request: Request) {
        let (now, wall) = (self.schedule_now(), self.services.clock.wall_ms());
        let (mut sealed, mut removed) = (Vec::new(), false);
        let done = loop {
            let op = GroupDbOp::Seal { due, now, wall };
            match self.groups_db(group, op, request).await {
                Ok(GroupDbReply::Sealed {
                    entry: Some(hash),
                    more,
                }) => {
                    sealed.push(hash);
                    if !more || sealed.len() == TURN_ENTRIES {
                        break true;
                    }
                }
                // Somebody who has to go would read it. That says nothing of whether they are out
                // afterwards, so the store looks again. A read position is not worth a Commit.
                Ok(GroupDbReply::Busy) if due == Due::Text && !removed => {
                    removed = true;
                    if self.group_commit_removals(group, request).await.is_err() {
                        break false;
                    }
                }
                _ => break false,
            }
        };
        if !done && let Some(known) = self.known_group(group) {
            known.seal_after = now.saturating_add(SEAL_AGAIN_MS);
            known.stale = true;
        }
        if !sealed.is_empty() {
            self.group_spread(group, sealed, request).await;
        }
    }

    /// The person wrote a text, or read some.
    pub(super) fn group_has_more(&mut self, group: GroupId) {
        if let Some(known) = self.known_group(group) {
            known.seal_after = 0;
        }
        self.group_work_soon(group);
    }

    /// Which group's texts `device` is asked to seal again now. Only the maker of one can, and nobody
    /// else knows who that is, so each member's device is asked.
    fn unopened_for(&self, device: DeviceId) -> Option<(GroupId, Walk)> {
        let now = self.schedule_now();
        let runtime = &self.messages.group;
        let link = runtime.links.get(&device)?;
        let asking = &link.asking;
        if link.rest_until > now || asking.count_at(now) == TURN_ENTRIES {
            return None;
        }
        let groups = runtime.groups.as_ref()?;
        let turns = |later| {
            let of = groups.iter();
            of.filter(move |(group, _)| (Some(**group) > asking.last) == later)
        };
        turns(true).chain(turns(false)).find_map(|(group, known)| {
            let asks = known.members.contains(&device)
                && !known.waits_for_pull(Some(link), now)
                && !known.is_apart(device);
            let walk = known.walk(asking.walks.get(group), now);
            walk.filter(|_| asks).map(|walk| (*group, walk))
        })
    }
    /// Whether a question about a text goes before everything else. One a second does after a while, as
    /// a device may have more to give and to be told without end, also if another one feeds it.
    pub(super) fn asks_late(&self, device: DeviceId) -> bool {
        let now = self.schedule_now();
        let link = self.messages.group.links.get(&device);
        link.is_some_and(|link| link.waited(now) && link.asking.count_at(now) == 0)
    }
    pub(super) async fn next_unopened(
        &mut self,
        device: DeviceId,
        request: Request,
    ) -> Result<Option<(Out, Question)>, CoreError> {
        while let Some((group, mut walk)) = self.unopened_for(device)
            && let Some(Range {
                start: after,
                end: to,
            }) = walk.left.pop()
        {
            let any = !std::mem::replace(&mut walk.begun, true);
            let op = GroupDbOp::Unopened { after, to, any };
            let reply = self.groups_db(group, op, request).await;
            let Ok(GroupDbReply::Missed(next)) = reply else {
                self.rest(device, []);
                return reply.map(|_| None);
            };
            if let Some((seq, _)) = next {
                let before = if any { after..seq - 1 } else { 0..0 };
                let rest = [before, seq..to].into_iter();
                walk.left.extend(rest.filter(|part| !part.is_empty()));
            }
            let now = self.schedule_now();
            let Some(link) = self.link_of(device) else {
                return Ok(None);
            };
            let asking = &mut link.asking;
            asking.walks.insert(group, walk);
            if let Some((seq, hash)) = next {
                asking.last = Some(group);
                asking.asked = match asking.count_at(now) {
                    0 => (now, 1),
                    count => (asking.asked.0, count + 1),
                };
                let frame = GroupFrame::NotOpened { group, hash };
                let out = Out::NotOpened(group, seq);
                return Ok(Some((out, Question::Group(frame))));
            }
        }
        Ok(None)
    }
    /// `device` could not say. The other entries do not wait for that.
    pub(super) fn unopened_again(&mut self, device: DeviceId, group: GroupId, seq: u64) {
        let at = self.schedule_now().saturating_add(UNOPENED_AGAIN_MS);
        let link = self.link_of(device);
        if let Some(walk) = link.and_then(|link| link.asking.walks.get_mut(&group)) {
            let from = walk.again.map_or(seq - 1, |again| again.0.min(seq - 1));
            walk.again = Some((from, at));
        }
    }
    /// `from` cannot open an entry of this device.
    pub(super) async fn not_opened(
        &mut self,
        from: DeviceId,
        group: GroupId,
        hash: EntryHash,
        request: Request,
    ) -> Result<GroupReply, CoreError> {
        let now = self.schedule_now();
        let runtime = &self.messages.group;
        let known = runtime.groups.as_ref().and_then(|g| g.get(&group));
        let Some(known) = known.filter(|known| known.members.contains(&from)) else {
            return Ok(GroupReply::Refused);
        };
        if known.waits_for_pull(runtime.links.get(&from), now) {
            return Ok(GroupReply::Busy);
        }
        // It may still be on its way to the state that the other one is in.
        let no = if known.is_catching_up() {
            GroupReply::Busy
        } else {
            GroupReply::Refused
        };
        if known.is_apart(from) {
            return Ok(no);
        }
        let op = GroupDbOp::NotOpened { by: from, hash };
        let reply = self.groups_db(group, op, request).await?;
        if !matches!(reply, GroupDbReply::Again(true)) {
            return Ok(no);
        }
        self.group_work_soon(group);
        Ok(GroupReply::Ok)
    }

    /// Something came that a notification may have to show, or to stop showing.
    pub(super) fn has_notices(&mut self, read: Option<GroupId>) {
        let since = self.schedule_now();
        let notices = self.messages.group.notices.get_or_insert(Notices {
            since,
            read: BTreeSet::new(),
        });
        notices.read.extend(read);
    }
    /// What came together is one notification, so this waits a little while more comes in.
    pub(super) async fn notify_group(&mut self, request: Request) -> Result<(), CoreError> {
        let now = self.schedule_now();
        let runtime = &self.messages.group;
        let Some(notices) = &runtime.notices else {
            return Ok(());
        };
        let mut groups = runtime.groups.iter().flat_map(BTreeMap::values);
        let gathers = now.saturating_sub(notices.since) < NOTIFY_GATHER_MS;
        if gathers && groups.any(Known::is_catching_up) {
            return Ok(());
        }
        let op = MailboxDbOp::TakeNotify {
            holder: Some(NOTIFIER),
            running: Vec::new(),
            read: notices.read.iter().copied().collect(),
        };
        if let MailboxDbReply::Notify(items) = self.mailbox_db(op, request).await? {
            self.messages.group.notices = None;
            self.publish_notify(items);
        }
        Ok(())
    }
    #[cfg(all(feature = "test-hooks", debug_assertions))]
    pub(super) fn is_sending(&self) -> bool {
        let (now, runtime) = (self.schedule_now(), &self.messages.group);
        let mut groups = runtime.groups.iter().flat_map(BTreeMap::values);
        let mut links = runtime.links.keys();
        runtime.notices.is_some()
            || groups.any(|known| known.to_seal(now, runtime.linked_by).is_some())
            || links.any(|device| self.unopened_for(*device).is_some())
    }
}
