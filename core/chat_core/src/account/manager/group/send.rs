//! Sealing this device's texts and read positions, asking for texts that did not open, and
//! notifying what came (M9 design 7.4, 9.1, 10).
//!
//! What waits is in the rows (`group_store::texts`), and so is since when, so an app that is open for
//! a few seconds at a time gets there too.
use super::sync::{Out, Question, TURN_ENTRIES};
use super::*;
use crate::group::{ALONE_MS, READ_EVERY_MS};
use crate::message::group_store::entries::NOTIFIER;
use crate::message::group_store::texts::Due;
use crate::message::mailbox_store::{MailboxDbOp, MailboxDbReply};

/// How long after a try that sealed nothing the next one comes, unless the group changes before.
const SEAL_AGAIN_MS: u64 = 5_000;
/// How long a notification waits for more texts while entries still come in.
const NOTIFY_GATHER_MS: u64 = 5_000;
/// How long after a device was busy it is asked for a text once more.
const UNOPENED_AGAIN_MS: u64 = 5_000;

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

    /// The next text that `device` is to be asked to seal again. Only its maker can, and nobody else
    /// knows who that is, so each member's device is asked once.
    fn unopened_for(&self, device: DeviceId) -> Option<(GroupId, EntryHash)> {
        let now = self.schedule_now();
        let runtime = &self.messages.group;
        let link = runtime.links.get(&device)?;
        if link.unopened.len() >= MAX_PAGE {
            return None;
        }
        let mut groups = runtime.groups.iter().flatten();
        groups.find_map(|(group, known)| {
            let asks = known.members.contains(&device)
                && !known.is_catching_up()
                && !known.is_apart(device);
            let mut unopened = known.waiting.unopened.iter().filter(|_| asks);
            let hash = unopened.find(|hash| link.unopened.get(hash).is_none_or(|at| *at <= now));
            hash.map(|hash| (*group, *hash))
        })
    }
    pub(super) fn next_unopened(&mut self, device: DeviceId) -> Option<(Out, Question)> {
        let (group, hash) = self.unopened_for(device)?;
        self.link_of(device)?.unopened.insert(hash, u64::MAX);
        let frame = GroupFrame::NotOpened { group, hash };
        Some((Out::NotOpened(hash), Question::Group(frame)))
    }
    pub(super) fn unopened_again(&mut self, device: DeviceId, hash: EntryHash) {
        let at = self.schedule_now().saturating_add(UNOPENED_AGAIN_MS);
        if let Some(link) = self.link_of(device) {
            link.unopened.insert(hash, at);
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
        let known = self.known_group(group);
        let Some(known) = known.filter(|known| known.members.contains(&from)) else {
            return Ok(GroupReply::Refused);
        };
        // It may be on its way to the state that the other one is in.
        if known.is_catching_up() {
            return Ok(GroupReply::Busy);
        }
        if known.is_apart(from) {
            return Ok(GroupReply::Refused);
        }
        let op = GroupDbOp::NotOpened { by: from, hash };
        let reply = self.groups_db(group, op, request).await?;
        if !matches!(reply, GroupDbReply::Again(true)) {
            return Ok(GroupReply::Refused);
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
