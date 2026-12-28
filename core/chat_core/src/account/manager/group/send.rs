//! Sealing this device's texts and read positions, asking for texts that did not open, and
//! notifying what came (M9 design 7.4, 9.1, 10).
//!
//! What waits is in the rows (`group_store::texts`), and so is since when, so an app that is open for
//! a few seconds at a time gets there too.
use super::sync::{Out, Question, TURN_ENTRIES, in_turn};
use super::*;
use crate::group::{ALONE_MS, READ_EVERY_MS};
use crate::message::group_store::Met;
use crate::message::group_store::entries::NOTIFIER;
use crate::message::group_store::texts::Due;
use crate::message::mailbox_store::{MailboxDbOp, MailboxDbReply};
use std::ops::Range;

/// How long after a try that sealed nothing the next one comes, unless the group changes before.
const SEAL_AGAIN_MS: u64 = 5_000;
/// How long a notification waits for more texts while entries still come in.
const NOTIFY_GATHER_MS: u64 = 5_000;
/// A device is asked about `TURN_ENTRIES` texts at most in this time. An answer is more work than a
/// question, and a member can make as many entries that do not open as it likes.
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
    /// This device's state when it began. In another one other entries do not open, also older ones.
    tip: CommitHash,
    to: u64,
    /// After which place it still has to look and up to which one, the next part last.
    left: Vec<Range<u64>>,
    /// The first question picks any entry, or a session that is always short would never come to the
    /// end.
    begun: bool,
}

/// Texts and reads that came and are not notified yet. The marks for the texts are in the database.
pub(super) struct Notices {
    since: u64,
    /// Where this person has read on another device.
    read: BTreeSet<GroupId>,
}

impl Known {
    /// What to seal now. A text waits until one member's device gave everything it has, or this device's
    /// queue did and nothing can be missing from that, so that it is sealed in the state the others are
    /// in; or until it is clear that nobody is there, which holds also while somebody fills the queue
    /// faster than it can be read.
    ///
    /// What was sealed before waits for `has_met_others`: then it shows whether that is sent, or has to be
    /// sealed again.
    pub(super) fn to_seal(&self, now: u64, linked_by: u64) -> Option<Due> {
        if self.seal_after > now {
            return None;
        }
        // A time ahead of now comes from a clock that was wrong.
        let passed = |since: u64, ms| now.checked_sub(since).is_none_or(|passed| passed >= ms);
        let (met, alone) = (self.has_met(), linked_by <= now);
        let texts = self.waiting.text_since;
        let due = texts.is_some_and(|since| met || alone && passed(since, ALONE_MS));
        if due || self.waiting.unsure && self.has_met_others() {
            return Some(Due::Text);
        }
        let read = self.waiting.read_after;
        let read = read.filter(|last| (met || alone) && passed(*last, READ_EVERY_MS));
        read.map(|_| Due::Read)
    }
    /// Whether nothing more comes that a text should wait for.
    fn has_met(&self) -> bool {
        let mut stands = self.stands.iter();
        let met = stands.any(|(device, stand)| stand.gave && self.members.contains(device));
        met || self.has_whole_queue()
    }
    /// Whether this device is where the others are, so that they can open what it seals now. It is not while
    /// it waits for a Welcome or its branch has lost, and an own device may have been away as long as this
    /// one.
    pub(super) fn has_met_others(&self) -> bool {
        let mut stands = self.stands.iter();
        let met = stands.any(|(device, stand)| {
            let other = device.peer != self.me && self.members.contains(device);
            // The Welcome that brings this device there may have come since it gave everything.
            stand.gave && !(stand.ahead && self.is_apart(*device)) && other
        });
        !self.lost && (met || self.has_whole_queue())
    }
    /// `by` is linked and takes something from this device, if it may be that it did not say yet where it
    /// is.
    pub(super) fn met(&self, by: Option<DeviceId>) -> Met {
        let mut others = self.members.iter().filter(|device| device.peer != self.me);
        let silent =
            by.is_some_and(|by| self.stands.get(&by).is_none_or(|stand| stand.tip.is_none()));
        if self.has_met_others() {
            Met::Yes
        } else if self.lost || silent || others.any(|device| self.is_apart(*device)) {
            Met::Behind
        } else {
            Met::Unknown
        }
    }
    fn has_whole_queue(&self) -> bool {
        self.queue_read && self.queue_whole.is_some()
    }
    /// This device's queue has nothing more in it (`Manager::group_queue_read`).
    pub(super) fn queue_ended(&mut self, whole: Option<(u64, u64)>) {
        let had_met = self.has_met_others();
        (self.queue_read, self.queue_whole) = (true, whole);
        self.has_met_since(had_met);
    }
    /// If this device is where the others are only now, it now shows whether what they took before is sent
    /// (`Waiting::unsure`). That takes another look.
    pub(super) fn has_met_since(&mut self, had_met: bool) {
        self.stale |= !had_met && self.has_met_others();
    }
    /// The walk that a device is on, or its next one if there is something to ask.
    fn walk(&self, last: Option<&Walk>) -> Option<Walk> {
        let to = self.waiting.unopened;
        let from = match last {
            Some(walk) if !walk.left.is_empty() && to > 0 => return Some(walk.clone()),
            Some(walk) if walk.tip == self.tip => walk.to,
            _ => 0,
        };
        (from < to).then(|| Walk {
            tip: self.tip,
            to,
            left: std::iter::once(from..to).collect(),
            begun: false,
        })
    }
    pub(super) fn is_catching_up(&self) -> bool {
        self.pull.is_some() || !self.due.is_empty()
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
        let push = self.push_on();
        let (mut sealed, mut removed) = (Vec::new(), false);
        let done = loop {
            let op = GroupDbOp::Seal {
                due,
                push,
                met: self.known_group(group).is_some_and(|known| known.has_met_others()),
                now,
                wall,
            };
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
            if due == Due::Text && let Some(known) = self.known_group(group) {
                known.unpushed = None;
            }
        }
    }

    /// The person wrote a text, or read some.
    pub(super) fn group_has_more(&mut self, group: GroupId) {
        if let Some(known) = self.known_group(group) {
            known.seal_after = 0;
        }
        self.group_work_soon(group);
    }

    /// Of which group `device` is asked for a text now. Only the maker's account gives one to others, and
    /// an entry that does not open does not say whose it is, so each member's device is asked.
    fn unopened_for(&self, device: DeviceId) -> Option<(GroupId, Walk)> {
        let now = self.schedule_now();
        let runtime = &self.messages.group;
        let link = runtime.links.get(&device)?;
        let asking = &link.asking;
        if link.rest_until > now || asking.count_at(now) == TURN_ENTRIES {
            return None;
        }
        let groups = runtime.groups.as_ref()?;
        in_turn(groups, asking.last).into_iter().find_map(|group| {
            let known = groups.get(&group)?;
            let walk = known.walk(asking.walks.get(&group))?;
            known.members.contains(&device).then_some((group, walk))
        })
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
            let op = GroupDbOp::Unopened {
                from: device,
                after,
                to,
                any,
            };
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
                let frame = GroupFrame::Plain { group, hash };
                let out = Out::Plain {
                    group,
                    seq,
                    hash,
                    missed: false,
                };
                return Ok(Some((out, Question::Group(frame))));
            }
        }
        Ok(None)
    }
    /// The text at `seq` did not come, or was not stored. It is asked for once more after a while.
    pub(super) fn plain_again(&mut self, device: DeviceId, group: GroupId, seq: u64, missed: bool) {
        let Some(link) = self.link_of(device) else {
            return;
        };
        if missed {
            link.missed.insert(group, seq - 1);
        } else if let Some(walk) = link.asking.walks.get_mut(&group) {
            walk.left.push(seq - 1..seq);
        }
        self.rest(device, []);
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
