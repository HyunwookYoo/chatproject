//! Putting a group's entries into the queues of members' devices that have no session, taking what came
//! in this device's own, and this device's cards (M9 design 6.4, 9.3).
//!
//! What still has to go is in the rows (`group_store::queue`). This sends it, one request at a time and
//! one group in turn, apart from the requests of 1:1 conversations, so neither waits for the other. A
//! device whose queue is off, or without a server, sends nothing.
use super::super::queue::{Backoff, holds_all};
use super::sync::{Fault, in_turn};
use super::*;
use crate::account::invite::relay_hint;
use crate::mailbox::verdict::{QueueMode, wants_queue};
use crate::message::group_store::Met;
use crate::message::group_store::queue::{NotTaken, OwnQueue, Reach};
use crate::queue::{ItemResult, QueueError};

/// How often this device looks whether its cards still say how to reach it.
const CARDS_MS: u64 = 3_600_000;
/// After this device could not read or write a group's rows.
const AGAIN_MS: u64 = 5_000;

/// The queue work of all groups since the start.
#[derive(Default)]
pub(super) struct Queues {
    /// A request is on its way.
    sending: bool,
    /// The group whose items went last. The others have their turn before that one.
    last: Option<GroupId>,
    /// The budget was looked at.
    counted: bool,
    /// After a request that failed.
    next: Backoff,
}
impl Queues {
    pub(super) fn network_changed(&mut self) {
        self.next = Backoff::default();
    }
}
impl Manager {
    /// Puts what is due into queues.
    pub(super) async fn fill_queues(&mut self, request: Request) {
        let now = self.schedule_now();
        let runtime = &self.messages.group;
        if runtime.queues.sending || now < runtime.queues.next.at {
            return;
        }
        let Some(server) = self.queue_open() else {
            return;
        };
        let Some(groups) = &runtime.groups else {
            return;
        };
        let near: Vec<_> = runtime.links.keys().copied().collect();
        let due = in_turn(groups, runtime.queues.last).into_iter();
        let due: Vec<_> = due.filter(|group| groups[group].queue_at <= now).collect();
        for group in due {
            let op = GroupDbOp::ToQueue {
                near: near.clone(),
                server: server.to_string(),
                now,
                first: !self.messages.group.queues.counted,
            };
            let found = self.groups_db(group, op, request).await;
            let mut look_at = now.saturating_add(AGAIN_MS);
            if let Ok(GroupDbReply::ToQueue(found)) = found {
                let queues = &mut self.messages.group.queues;
                queues.counted = true;
                if !found.items.is_empty() {
                    (queues.sending, queues.last) = (true, Some(group));
                    return self.queue_send_group(group, found.items, request);
                }
                look_at = found.next.unwrap_or(u64::MAX);
            }
            if let Some(known) = self.known_group(group) {
                known.queue_at = look_at;
            }
        }
    }

    /// A `SEND` of a group's items came back. After one without an answer the rows stay, and the same
    /// items go again.
    pub(in crate::account::manager) async fn group_queue_answered(
        &mut self,
        ticket: u64,
        group: GroupId,
        items: Vec<(Vec<u64>, u64)>,
        answers: Result<Vec<ItemResult>, QueueError>,
    ) {
        let request = self.ready().ok().filter(|r| r.ticket == ticket);
        let runtime = &mut self.messages.group;
        // The account was locked meanwhile, and the work started over.
        let Some(request) = request.filter(|_| runtime.ticket == ticket) else {
            return;
        };
        runtime.queues.sending = false;
        let failed = answers.is_err();
        let (mut taken, mut not, mut back) = (Vec::new(), Vec::new(), 0);
        match answers {
            Ok(answers) => {
                for ((rows, size), answer) in items.into_iter().zip(answers) {
                    let why = match answer {
                        ItemResult::Ok => {
                            taken.extend(rows);
                            continue;
                        }
                        ItemResult::Limited => NotTaken::Limited,
                        ItemResult::Gone => NotTaken::Gone,
                        _ => NotTaken::Refused,
                    };
                    back += size;
                    not.extend(rows.into_iter().map(|row| (row, why)));
                }
            }
            // Of a request that went out and has no answer nobody knows whether the server counted it.
            Err(error) if error == QueueError::Network || error.refused() => {
                back = items.iter().map(|item| item.1).sum();
            }
            Err(_) => {}
        }
        let now = self.schedule_now();
        let op = GroupDbOp::Queued {
            taken,
            not,
            back,
            met: self.known_group(group).map_or(Met::Unknown, |known| known.met(None)),
            now,
        };
        let stored = self.groups_db(group, op, request).await.is_ok();
        let next = &mut self.messages.group.queues.next;
        if failed || !stored {
            next.fail(now);
        } else {
            next.ok(now, 0);
            self.group_soon();
        }
    }

    /// An entry of a group came by this device's queue there, and names `from` as who put it in. Returns
    /// whether this device is done with it: it may have failed to store it.
    pub(in crate::account::manager) async fn group_from_queue(
        &mut self,
        group: GroupId,
        from: DeviceId,
        entry: Vec<u8>,
        request: Request,
    ) -> bool {
        if self.load_groups(request).await.is_err() {
            return false;
        }
        if self.known_group(group).is_none() {
            return true;
        }
        self.group_soon();
        let taken = self.take_queued(group, from, entry, request).await;
        !matches!(taken, Err(Fault::Mine(_)))
    }
    /// Nothing proves who `from` is, so the entry is taken like one that `from` gives, and the others hear
    /// of it like of any other, `from` too.
    async fn take_queued(
        &mut self,
        group: GroupId,
        from: DeviceId,
        entry: Vec<u8>,
        request: Request,
    ) -> Result<(), Fault> {
        let (hash, wall) = (Entry::hash(&entry), self.services.clock.wall_ms());
        let op = GroupDbOp::TakeQueued { from, entry, wall };
        let by = (from, Instant::now());
        self.take_with(group, by, hash, op, request).await?;
        let heard = self.known_group(group).and_then(|k| k.news.get_mut(&hash));
        heard.map(|heard| heard.by.remove(&from));
        Ok(())
    }
    /// The groups changed since entries from their queues had to wait, or the app started.
    pub(super) async fn take_held(&mut self, request: Request) -> Result<(), CoreError> {
        let groups = self.messages.group.groups.iter().flatten();
        let due: Vec<_> = groups.filter(|g| g.1.held).map(|g| *g.0).collect();
        for group in due {
            let reply = self.groups_db(group, GroupDbOp::Held, request).await?;
            let GroupDbReply::Held(held) = reply else {
                return Err(unavailable(ErrorCode::InvalidMessage));
            };
            for (from, entry) in held {
                if let Err(Fault::Mine(error)) = self.take_queued(group, from, entry, request).await
                {
                    return Err(error);
                }
            }
            if let Some(known) = self.known_group(group) {
                known.held = false;
            }
        }
        Ok(())
    }

    // This device's own queue and card

    /// When a member's device gave everything it has, for the groups whose queues were not read to their end
    /// since.
    pub(in crate::account::manager) fn group_queues_met(&self) -> BTreeMap<GroupId, u64> {
        let groups = self.messages.group.groups.iter().flatten();
        groups
            .filter_map(|(group, known)| Some((*group, known.queue_met?)))
            .collect()
    }
    /// A queue of the group was read to its end, and that is stored.
    pub(in crate::account::manager) fn group_queue_ended(&mut self, group: GroupId) {
        if let Some(known) = self.known_group(group) {
            known.queue_met = None;
        }
    }
    /// This device's queue of the group has nothing more in it. If that is all that was put there, `whole`
    /// says when this was asked (wall time).
    pub(in crate::account::manager) async fn group_queue_read(
        &mut self,
        group: GroupId,
        whole: Option<u64>,
        request: Request,
    ) {
        let now = self.schedule_now();
        if self.load_groups(request).await.is_ok()
            && let Some(known) = self.known_group(group)
        {
            (known.queue_read, known.card_at) = (true, 0);
            known.queue_whole = whole.map(|asked_at| (now, asked_at));
            self.group_soon();
        }
    }
    /// There is more in it.
    pub(in crate::account::manager) fn group_queue_unread(&mut self, group: GroupId) {
        if let Some(known) = self.known_group(group) {
            known.queue_read = false;
        }
    }
    /// The network started again, and there may be more in all of them.
    pub(in crate::account::manager) fn group_queues_unread(&mut self) {
        let groups = self.messages.group.groups.iter_mut();
        for known in groups.flat_map(BTreeMap::values_mut) {
            known.queue_read = false;
        }
    }
    /// This device's queue of the group goes, so the others put nothing more into it. Nor does an answer
    /// that is on its way say who is in.
    pub(in crate::account::manager) fn group_queue_gone(&mut self, group: GroupId) {
        self.messages.queue.queue_gone(group);
        if let Some(known) = self.known_group(group) {
            known.queue_whole = None;
        }
    }
    /// The same for all groups.
    pub(in crate::account::manager) fn group_queues_gone(&mut self) {
        let groups = self.messages.group.groups.iter().flatten();
        for group in groups.map(|known| *known.0).collect::<Vec<_>>() {
            self.group_queue_gone(group);
        }
    }
    /// The app may stay on while the server is down. The scheduler's time may stand still while the device
    /// sleeps, and the wall clock may be set.
    pub(super) fn end_old_reads(&mut self) {
        let (now, wall) = (self.schedule_now(), self.services.clock.wall_ms());
        let groups = self.messages.group.groups.iter_mut();
        for known in groups.flat_map(BTreeMap::values_mut) {
            let whole = known.queue_whole;
            known.queue_whole = whole.filter(|at| holds_all(at.0, now) && holds_all(at.1, wall));
        }
    }
    /// How this device can be reached may have changed, so its card of this group may be an old one.
    pub(in crate::account::manager) fn group_card_soon(&mut self, group: GroupId) {
        if let Some(known) = self.known_group(group) {
            known.card_at = 0;
            self.group_soon();
        }
    }
    /// The same for all groups.
    pub(in crate::account::manager) fn group_cards_soon(&mut self) {
        let groups = self.messages.group.groups.iter_mut();
        for known in groups.flat_map(BTreeMap::values_mut) {
            known.card_at = 0;
        }
        self.group_soon();
    }
    /// How this device can be reached now. A queue is wanted only once the verdict is known.
    pub(super) fn group_reach(&self) -> Reach {
        let verdict = self.mailbox_verdict();
        Reach {
            server: self.queue_url().map(|url| url.to_string()),
            wanted: verdict.is_some_and(|verdict| wants_queue(QueueMode::Auto, &verdict)),
            relay: relay_hint(self.shared.network.home_relay()),
        }
    }
    /// Makes the cards that are due. It waits for the verdict, or the first card after each start would
    /// take the queue away and the next one bring it back.
    pub(super) async fn make_cards(&mut self, request: Request) {
        if self.queue_url().is_some() && self.mailbox_verdict().is_none() {
            return;
        }
        let (now, wall) = (self.schedule_now(), self.services.clock.wall_ms());
        let groups = self.messages.group.groups.iter_mut().flatten();
        let due = groups.filter(|g| g.1.state && g.1.card_at <= now);
        let due: Vec<_> = due
            .map(|(group, known)| {
                known.card_at = now.saturating_add(CARDS_MS);
                (*group, known.queue_read)
            })
            .collect();
        for (group, read) in due {
            let reach = self.group_reach();
            let op = GroupDbOp::OwnCard {
                reach,
                read,
                now,
                wall,
            };
            match self.groups_db(group, op, request).await {
                Ok(GroupDbReply::OwnCard {
                    news,
                    queue,
                    handle,
                }) => {
                    if handle {
                        self.push_renew_soon();
                    }
                    match queue {
                        OwnQueue::Stays => {}
                        OwnQueue::Goes => {
                            self.group_queue_gone(group);
                            self.queue_changed();
                        }
                        OwnQueue::Unread => self.queue_fetch_soon(),
                        OwnQueue::Later(at) => {
                            if let Some(known) = self.known_group(group) {
                                known.card_at = known.card_at.min(at);
                            }
                        }
                    }
                    if !news.entries.is_empty() {
                        self.group_spread(group, news.entries, request).await;
                    }
                }
                Ok(_) => {}
                Err(_) => {
                    if let Some(known) = self.known_group(group) {
                        known.card_at = now.saturating_add(AGAIN_MS);
                    }
                }
            }
        }
    }

    /// Whether nothing more goes into a queue before the clock says so.
    #[cfg(all(feature = "test-hooks", debug_assertions))]
    pub(super) fn queues_are_quiet(&self) -> bool {
        let now = self.schedule_now();
        let runtime = &self.messages.group;
        let mut groups = runtime.groups.iter().flat_map(BTreeMap::values);
        let waits = self.queue_open().is_none() || now < runtime.queues.next.at;
        !runtime.queues.sending && (waits || groups.all(|known| known.queue_at > now))
    }
}
