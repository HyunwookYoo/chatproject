//! Putting a group's entries into the queues of members' devices that have no session, taking what came
//! in this device's own, and this device's cards (M9 design 6.4, 9.3).
//!
//! What still has to go is in the rows (`group_store::queue`). This sends it, one request at a time and
//! one group in turn, apart from the requests of 1:1 conversations, so neither waits for the other. A
//! device whose queue is off, or without a server, sends nothing.
use super::super::queue::Backoff;
use super::sync::{Fault, in_turn};
use super::*;
use crate::account::invite::relay_hint;
use crate::mailbox::verdict::{QueueMode, wants_queue};
use crate::message::group_store::queue::{NotTaken, Reach};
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
/// What became of an entry that came by a queue.
pub(in crate::account::manager) enum FromQueue {
    /// Nothing more to do with it.
    Done,
    /// It is new here, so others that wait may go on.
    Fresh,
    /// This device does not know yet whose it is to give.
    Waits,
    /// This device could not store it.
    Failed,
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
            // Of a request without an answer nobody knows whether the server counted it.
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

    /// An entry of a group came by this device's queue there, and names `from` as who put it in. Nothing
    /// proves that, so it is taken like one that `from` gives, and the others hear of it like of any
    /// other, `from` too.
    pub(in crate::account::manager) async fn group_from_queue(
        &mut self,
        group: GroupId,
        from: DeviceId,
        entry: Vec<u8>,
        request: Request,
    ) -> FromQueue {
        if self.load_groups(request).await.is_err() {
            return FromQueue::Failed;
        }
        let Some(known) = self.known_group(group) else {
            return FromQueue::Done;
        };
        let out = !known.state;
        let hash = Entry::hash(&entry);
        let taken = self.take_entry(group, (from, Instant::now()), None, entry, request);
        let taken = taken.await;
        self.group_soon();
        let heard = self.known_group(group).and_then(|k| k.news.get_mut(&hash));
        let fresh = heard.is_some_and(|heard| heard.by.remove(&from));
        match taken {
            Ok(_) if fresh => FromQueue::Fresh,
            Ok(_) | Err(Fault::Unreadable) => FromQueue::Done,
            // The changes that say who it is may be behind it.
            Err(Fault::Refused) if out => FromQueue::Waits,
            Err(Fault::Refused) => FromQueue::Done,
            Err(Fault::Mine(_)) => FromQueue::Failed,
        }
    }

    // This device's cards

    /// How this device can be reached may have changed, so its card of this group may be an old one.
    #[allow(dead_code)] // The push handles ask for it.
    pub(super) fn group_card_soon(&mut self, group: GroupId) {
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
            push: None,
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
                *group
            })
            .collect();
        for group in due {
            let reach = self.group_reach();
            let op = GroupDbOp::OwnCard { reach, wall };
            match self.groups_db(group, op, request).await {
                Ok(GroupDbReply::Mended(news)) if !news.entries.is_empty() => {
                    self.group_spread(group, news.entries, request).await;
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
