//! What this device still has to put into other devices' queues, and its own queue and card (M9 design
//! 6.4, 9.3).
//!
//! Only the device that made an entry puts it into queues. `group_queued` is what it still has to do:
//!
//! | a row | when |
//! |---|---|
//! | is written | with the entry, one for each other device whose card names a queue then (`add`) |
//! | goes | the queue took it, or the device got it over a session first (`entries::handed`, `given`) |
//! | goes | the device may not have it, its card names no queue on this server, or the mode is "never" |
//! | goes | the queue said no too often (`LIMITED_TRIES`, `GONE_TRIES`) |
//! | goes | the budget has no room. What says who is in waits for that (`WHO_IS_IN_TRIES`) |
//!
//! So an entry goes in once, also after a restart and after the server dropped it: others have it too.
//! If the app ends between the server's yes and `queued`, the same bytes go again and the server keeps
//! one of them.
//!
//! A device that a Commit adds has nothing yet. Whoever makes the Commit also gives it what the new state
//! reflects, whoever made that. These rows are `packed`: one item carries as many as fit.
use super::super::mls_group::signer_of;
use super::super::queue_store::{self, NewQueue, SEND_BODY_JSON, SEND_ITEM_JSON};
use super::super::store::{bytes, integer, uint};
use super::entries::{self, COMMIT, FACT, REFLECTED, WELCOME, device};
use super::serve::{Give, Shelf};
use super::*;
use crate::account::random_secret;
use crate::group::card::DeviceCard;
use crate::group::wire::{ENTRY_HEAD, GroupFrame, ROOM};
use crate::mailbox::verdict::QueueMode;
use crate::mls::payload::QueueRefBody;
use crate::queue::QueueEntry;
use queue_wire::{MAX_BODY, MAX_ITEMS, QueueId};
use zeroize::Zeroizing;

/// What all groups put into queues at once, and in an hour: half of what the server takes from a client.
const BUDGET: u64 = 16 << 20;
const BUDGET_HOUR: u64 = 2 << 20;
const HOUR_MS: u64 = 3_600_000;
/// How often an item is tried that its queue has no room for now. The pause doubles from a second, so
/// this takes two minutes and the queue takes 120 other items meanwhile.
const LIMITED_TRIES: u32 = 8;
/// The same for what says who is in the group (`Commit` and `Change`, and for a newcomer `Welcome` and
/// `Reflected`), at its queue or because the budget has no room. This takes a day, so a member that fills a
/// queue for less does not keep it out. One that does it all day does, and the queue's device cannot tell.
const WHO_IS_IN_TRIES: u32 = 296;
/// The same for a queue that the server does not know. It may be about to be made.
const GONE_TRIES: u32 = 3;
/// How long this device keeps its queue at least after it changed it because somebody was out. Without that a
/// member that adds and removes devices would use up how many queues the server lets the others make.
const CHANGE_MS: u64 = 600_000;
/// How many entries one item carries. Each is a transaction where it is taken.
pub(crate) const MAX_PARCEL: usize = 64;
const PAUSE_MS: u64 = 1_000;
const MAX_PAUSE_MS: u64 = 300_000;

/// How this device can be reached now, for its card.
#[derive(Clone, Default)]
pub(crate) struct Reach {
    /// The queue server it uses, if there is one.
    pub server: Option<String>,
    /// The verdict asks for a queue when the mode is `Auto`.
    pub wanted: bool,
    /// `None`: not known now, so the last one stays on the card.
    pub relay: Option<String>,
}
impl Reach {
    fn queue_server(&self, tx: &Transaction<'_>) -> R<Option<&str>> {
        let wants = match queue_store::mode(tx)? {
            QueueMode::Auto => self.wanted,
            QueueMode::Always => true,
            QueueMode::Never => false,
        };
        Ok(self.server.as_deref().filter(|_| wants))
    }
}

/// Items of one `SEND`, and when to look for more (scheduler time).
#[derive(Default)]
pub(crate) struct ToQueue {
    pub items: Vec<QueueItem>,
    pub next: Option<u64>,
}
pub(crate) struct QueueItem {
    /// The rows it stands for.
    pub rows: Vec<u64>,
    pub queue_id: QueueId,
    pub sender_secret: Zeroizing<[u8; 32]>,
    /// Sealed for that queue.
    pub ct: Vec<u8>,
}
/// Why a queue did not take an item.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum NotTaken {
    Limited,
    Gone,
    /// Trying again would change nothing.
    Refused,
}

/// What happens to this device's queue of a group.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OwnQueue {
    Stays,
    /// It was given up, so the server has to hear of it.
    Goes,
    /// Somebody knows it who is out. It goes once this device has read it.
    Unread,
    /// The same, but not before this (scheduler time).
    Later(u64),
}

/// The cards of the other devices that are allowed.
pub(super) fn cards(g: &Group<'_>) -> R<Vec<DeviceCard>> {
    let found = rows(
        g.tx,
        "SELECT peer,installation,body FROM group_card WHERE conversation=?1 ORDER BY peer,installation",
        params![g.id.0.as_slice()],
        |r| Ok((device(r)?, r.get::<_, Vec<u8>>(2)?)),
    )?;
    let found = found.into_iter();
    let others = found.filter(|(device, _)| *device != g.me && g.now.allows(*device));
    others.map(|(_, body)| read_card(g, &body)).collect()
}
fn read_card(g: &Group<'_>, body: &[u8]) -> R<DeviceCard> {
    match Entry::decode(g.id, body)? {
        Entry::Card(card) => Ok(card),
        _ => Err(corrupt()),
    }
}

/// The other devices whose cards name a queue. None while this device's own queue is turned off.
pub(super) fn with_queue(g: &Group<'_>) -> R<Vec<DeviceId>> {
    if queue_store::mode(g.tx)? == QueueMode::Never {
        return Ok(Vec::new());
    }
    let cards = cards(g)?.into_iter().filter(|card| card.queue.is_some());
    Ok(cards.map(|card| card.device).collect())
}
/// This device made these entries, and they go into the queues of these devices.
pub(super) fn add(g: &Group<'_>, made: &[EntryHash], to: &[DeviceId], wall: u64) -> R<()> {
    made.iter()
        .try_for_each(|hash| put(g, *hash, to, false, wall))
}
/// This device lets these devices in, and the state they come into reflects these changes.
pub(super) fn add_reflected(g: &Group<'_>, ids: &[ChangeId], to: &[DeviceId], wall: u64) -> R<()> {
    if to.is_empty() {
        return Ok(());
    }
    for id in ids {
        let body = one(
            g.tx,
            "SELECT body FROM group_change WHERE conversation=?1 AND id=?2",
            params![g.id.0.as_slice(), id.0.as_slice()],
            |r| r.get::<_, Vec<u8>>(0),
        )?;
        put(g, Entry::hash(&body.ok_or_else(corrupt)?), to, true, wall)?;
    }
    Ok(())
}
fn put(g: &Group<'_>, hash: EntryHash, to: &[DeviceId], packed: bool, wall: u64) -> R<()> {
    for device in to {
        write(
            g.tx,
            "INSERT OR IGNORE INTO group_queued(conversation,peer,installation,hash,packed,tries,after_ms,made_at_ms) VALUES(?1,?2,?3,?4,?5,0,0,?6)",
            params![
                g.id.0.as_slice(),
                device.peer.0.as_slice(),
                device.installation.0.as_slice(),
                hash.0.as_slice(),
                packed,
                integer(wall)?
            ],
        )?;
    }
    Ok(())
}
/// `to` got these over a session.
pub(super) fn given(g: &Group<'_>, hash: EntryHash, to: DeviceId) -> R<()> {
    write(
        g.tx,
        "DELETE FROM group_queued WHERE conversation=?1 AND peer=?2 AND installation=?3 AND hash=?4",
        params![
            g.id.0.as_slice(),
            to.peer.0.as_slice(),
            to.installation.0.as_slice(),
            hash.0.as_slice()
        ],
    )?;
    Ok(())
}
/// `to` compared the changes with this device's and has its log up to here.
pub(super) fn given_up_to(g: &Group<'_>, seq: u64, to: DeviceId) -> R<()> {
    write(
        g.tx,
        "DELETE FROM group_queued WHERE conversation=?1 AND peer=?2 AND installation=?3 AND (packed=1 OR hash IN (SELECT hash FROM group_entry WHERE conversation=?1 AND seq<=?4))",
        params![
            g.id.0.as_slice(),
            to.peer.0.as_slice(),
            to.installation.0.as_slice(),
            integer(seq)?
        ],
    )?;
    Ok(())
}
pub(super) fn prune(g: &Group<'_>, oldest: u64) -> R<()> {
    write(
        g.tx,
        "DELETE FROM group_queued WHERE conversation=?1 AND made_at_ms<?2",
        params![g.id.0.as_slice(), integer(oldest)?],
    )?;
    Ok(())
}

/// What is left of the budget at `now` (scheduler time). That time only goes on while the app runs, and
/// after a start it comes from the device's clock. So a gap from before the start (`first`) counts for an
/// hour at most, and one below zero for nothing: no clock can lock the budget or open it.
fn budget(tx: &Transaction<'_>, now: u64, first: bool) -> R<u64> {
    let kept = one(
        tx,
        "SELECT tokens,at_ms FROM group_budget WHERE id=1",
        [],
        |r| Ok((uint(r, 0)?, uint(r, 1)?)),
    )?;
    let (tokens, at) = kept.ok_or_else(corrupt)?;
    let most = if first { HOUR_MS } else { u64::MAX };
    let passed = now
        .saturating_sub(at)
        .min(most)
        .min(BUDGET / BUDGET_HOUR * HOUR_MS);
    Ok((tokens + passed * BUDGET_HOUR / HOUR_MS).min(BUDGET))
}
fn keep_budget(tx: &Transaction<'_>, tokens: u64, now: u64) -> R<()> {
    write(
        tx,
        "UPDATE group_budget SET tokens=?1,at_ms=?2 WHERE id=1",
        params![integer(tokens)?, integer(now)?],
    )?;
    Ok(())
}

/// Entries that go to one device in one item.
struct Parcel<'a> {
    queue: &'a QueueRefBody,
    rows: Vec<u64>,
    entries: Vec<Vec<u8>>,
    /// Of `ROOM`.
    used: usize,
}

/// The next `SEND` for the devices that are not `near`, which have a session. Its bytes are taken from
/// the budget. `first`: the first look since the app started.
pub(super) fn to_queue(
    g: &Group<'_>,
    near: &[DeviceId],
    server: &str,
    (now, first): (u64, bool),
) -> R<ToQueue> {
    let mut found = ToQueue::default();
    if queue_store::mode(g.tx)? == QueueMode::Never {
        write(
            g.tx,
            "DELETE FROM group_queued WHERE conversation=?1",
            params![g.id.0.as_slice()],
        )?;
        return Ok(found);
    }
    let waiting = rows(
        g.tx,
        "SELECT peer,installation,n,hash,packed,after_ms FROM group_queued WHERE conversation=?1 ORDER BY n",
        params![g.id.0.as_slice()],
        |r| {
            let (n, hash) = (uint(r, 2)?, bytes(r, 3).map(EntryHash)?);
            Ok((device(r)?, n, hash, r.get::<_, bool>(4)?, uint(r, 5)?))
        },
    )?;
    if waiting.is_empty() && !first {
        return Ok(found);
    }
    let mut left = budget(g.tx, now, first)?;
    let cards: BTreeMap<_, _> = cards(g)?.into_iter().map(|c| (c.device, c)).collect();
    let queue_of = |device: &DeviceId| {
        let queue = cards.get(device)?.queue.as_ref()?;
        (queue.server_url == server).then_some(queue)
    };
    let (mut shelf, mut parcels) = (None, Vec::<Parcel<'_>>::new());
    let (mut open, mut over) = (BTreeMap::<DeviceId, usize>::new(), Vec::new());
    for (device, n, hash, packed, after) in waiting {
        if near.contains(&device) {
            continue;
        }
        // A pause that is longer than any comes from a clock that was wrong.
        if after > now && after <= now.saturating_add(MAX_PAUSE_MS) {
            found.next = Some(found.next.map_or(after, |next: u64| next.min(after)));
            continue;
        }
        let Some(queue) = queue_of(&device) else {
            over.push(n);
            continue;
        };
        let shelf = match &mut shelf {
            Some(shelf) => shelf,
            none => none.insert(Shelf::new(g)?),
        };
        let entry = match shelf.give(device, hash)? {
            Give::Body(entry) => entry,
            Give::Later => continue,
            Give::Never => {
                over.push(n);
                continue;
            }
        };
        let size = ENTRY_HEAD + entry.len();
        let begun = open.get(&device).filter(|_| packed).copied();
        let begun = begun.filter(|at| {
            let parcel = &parcels[*at];
            parcel.used + size <= ROOM && parcel.entries.len() < MAX_PARCEL
        });
        let at = match begun {
            Some(at) => at,
            None if parcels.len() == MAX_ITEMS => {
                // There may be no room for any of these.
                found.next = Some(now);
                break;
            }
            None => {
                parcels.push(Parcel {
                    queue,
                    rows: Vec::new(),
                    entries: Vec::new(),
                    used: 0,
                });
                parcels.len() - 1
            }
        };
        if packed {
            open.insert(device, at);
        }
        let parcel = &mut parcels[at];
        parcel.rows.push(n);
        parcel.entries.push(entry);
        parcel.used += size;
    }
    let mut body = SEND_BODY_JSON;
    for parcel in parcels {
        let frame = GroupFrame::Put {
            group: g.id,
            entries: parcel.entries,
        };
        let entry = QueueEntry {
            sender_peer: g.me.peer,
            sender_install: g.me.installation,
            frame: frame.encode().to_vec(),
        };
        let ct = entry.seal(&parcel.queue.sender_secret);
        let size = ct.len().div_ceil(3) * 4 + SEND_ITEM_JSON;
        if body + size > MAX_BODY {
            break;
        }
        let Some(rest) = left.checked_sub(ct.len() as u64) else {
            for n in parcel.rows {
                if !says_who_is_in(g, n)? {
                    over.push(n);
                } else if let Some(at) = again(g, n, WHO_IS_IN_TRIES, now)? {
                    found.next = Some(found.next.map_or(at, |next| next.min(at)));
                }
            }
            continue;
        };
        (left, body) = (rest, body + size);
        found.items.push(QueueItem {
            rows: parcel.rows,
            queue_id: parcel.queue.queue_id,
            sender_secret: parcel.queue.sender_secret.clone(),
            ct,
        });
    }
    for n in over {
        write(
            g.tx,
            "DELETE FROM group_queued WHERE n=?1",
            params![integer(n)?],
        )?;
    }
    keep_budget(g.tx, left, now)?;
    Ok(found)
}
/// Only changes are packed.
fn says_who_is_in(g: &Group<'_>, n: u64) -> R<bool> {
    let found = one(
        g.tx,
        "SELECT 1 FROM group_queued q WHERE conversation=?1 AND n=?2 AND (packed=1 OR EXISTS(SELECT 1 FROM group_entry e WHERE e.conversation=q.conversation AND e.hash=q.hash AND e.kind IN (?3,?4,?5,?6)))",
        params![
            g.id.0.as_slice(),
            integer(n)?,
            FACT,
            COMMIT,
            WELCOME,
            REFLECTED
        ],
        |_| Ok(()),
    )?;
    Ok(found.is_some())
}
/// A row that did not go waits for a while, and longer each time. After so many tries it goes away. Returns
/// when to try it again.
fn again(g: &Group<'_>, n: u64, most: u32, now: u64) -> R<Option<u64>> {
    let row = params![g.id.0.as_slice(), integer(n)?];
    let tried = one(
        g.tx,
        "SELECT tries FROM group_queued WHERE conversation=?1 AND n=?2",
        row,
        |r| r.get::<_, u32>(0),
    )?;
    let Some(tried) = tried else {
        return Ok(None);
    };
    if tried + 1 >= most {
        write(
            g.tx,
            "DELETE FROM group_queued WHERE conversation=?1 AND n=?2",
            row,
        )?;
        return Ok(None);
    }
    let at = now.saturating_add((PAUSE_MS << tried.min(9)).min(MAX_PAUSE_MS));
    write(
        g.tx,
        "UPDATE group_queued SET tries=?3,after_ms=?4 WHERE conversation=?1 AND n=?2",
        params![g.id.0.as_slice(), integer(n)?, tried + 1, integer(at)?],
    )?;
    Ok(Some(at))
}
/// What came of a `SEND`. The server counts no bytes that it did not keep, so they come `back`. Returns the
/// texts that are sent with this.
pub(super) fn queued(
    g: &Group<'_>,
    taken: &[u64],
    not: &[(u64, NotTaken)],
    back: u64,
    now: u64,
) -> R<Vec<MessageKey>> {
    let mut sent = Vec::new();
    if back > 0 {
        write(
            g.tx,
            "UPDATE group_budget SET tokens=min(tokens+?1,?2) WHERE id=1",
            params![integer(back)?, integer(BUDGET)?],
        )?;
    }
    for n in taken {
        let row = params![g.id.0.as_slice(), integer(*n)?];
        let hash = one(
            g.tx,
            "SELECT hash FROM group_queued WHERE conversation=?1 AND n=?2",
            row,
            |r| bytes(r, 0).map(EntryHash),
        )?;
        // It got the entry over a session meanwhile.
        let Some(hash) = hash else { continue };
        write(
            g.tx,
            "DELETE FROM group_queued WHERE conversation=?1 AND n=?2",
            row,
        )?;
        sent.extend(entries::sent(g, hash)?);
    }
    for (n, why) in not {
        let most = match why {
            NotTaken::Limited if says_who_is_in(g, *n)? => WHO_IS_IN_TRIES,
            NotTaken::Limited => LIMITED_TRIES,
            NotTaken::Gone => GONE_TRIES,
            NotTaken::Refused => 0,
        };
        again(g, *n, most, now)?;
    }
    if !sent.is_empty() {
        g.changed()?;
    }
    Ok(sent)
}

// This device's own queue and card

/// Somebody is out who knows this device's queue of the group. `leave_known` does the rest.
pub(super) fn somebody_is_out(g: &Group<'_>) -> R<()> {
    write(
        g.tx,
        "UPDATE group_chat SET queue_out=1 WHERE conversation=?1",
        params![g.id.0.as_slice()],
    )?;
    Ok(())
}
/// The same for a device that is in now. Its request named its queue to all who were in then, and the
/// changes that say who that was came in any order.
pub(super) fn came_in(g: &Group<'_>) -> R<()> {
    let made = one(
        g.tx,
        "SELECT created_at_ms FROM queue_own WHERE conversation=?1 AND state=0",
        params![g.id.0.as_slice()],
        |r| uint(r, 0),
    )?;
    if made.is_some_and(|made| g.facts.may_have_lost_some(&g.now, made)) {
        somebody_is_out(g)?;
    }
    Ok(())
}
/// Gives up this device's queue if somebody knows it who is out, and with it the tag that its pushes name.
/// While this device has to come in again, its Welcome may be there, and while it leaves, what ends that.
/// `now` is the scheduler's.
pub(super) fn leave_known(
    g: &Group<'_>,
    read: bool,
    (now, wall): (u64, u64),
) -> R<OwnQueue> {
    let last = one(
        g.tx,
        "SELECT queue_out_ms FROM group_chat WHERE conversation=?1 AND queue_out=1",
        params![g.id.0.as_slice()],
        |r| uint(r, 0),
    )?;
    let Some(last) = last else {
        return Ok(OwnQueue::Stays);
    };
    if !g.now.allows(g.me) || states::lost(g)?.is_some() {
        return Ok(OwnQueue::Stays);
    }
    let (has, tag) = (active(g, "")?.is_some(), push::is_known(g)?);
    // A time ahead of now comes from a clock that was wrong.
    if (has || tag) && now.abs_diff(last) < CHANGE_MS {
        return Ok(OwnQueue::Later(last + CHANGE_MS));
    }
    if has && !read {
        return Ok(OwnQueue::Unread);
    }
    give_up_queues(g.tx, g.id)?;
    if tag {
        push::change_tag(g, wall)?;
    }
    write(
        g.tx,
        "UPDATE group_chat SET queue_out=0,queue_out_ms=iif(?2,?3,queue_out_ms) WHERE conversation=?1",
        params![g.id.0.as_slice(), has || tag, integer(now)?],
    )?;
    Ok(if has { OwnQueue::Goes } else { OwnQueue::Stays })
}
/// The next look at the queues deletes this device's queues of the group at the server and makes a new one if
/// one is needed. What was on its way in the old ones comes over a session.
pub(super) fn give_up_queues(tx: &Transaction<'_>, group: GroupId) -> R<()> {
    write(
        tx,
        "UPDATE queue_own SET state=1,delete_at_ms=0 WHERE conversation=?1",
        params![group.0.as_slice()],
    )?;
    Ok(())
}
/// A queue of this device, and whether the server took it.
fn active(g: &Group<'_>, server: &str) -> R<Option<(QueueRefBody, bool)>> {
    one(
        g.tx,
        "SELECT queue_id,sender_secret,server_confirmed FROM queue_own WHERE conversation=?1 AND state=0",
        params![g.id.0.as_slice()],
        |r| {
            let queue = QueueRefBody {
                server_url: server.into(),
                queue_id: bytes(r, 0)?,
                sender_secret: Zeroizing::new(bytes(r, 1)?),
            };
            Ok((queue, r.get(2)?))
        },
    )
}
/// The queue for a request for a leaf. Nobody takes a card alone from a device that is not in, so the
/// request's own card names the queue before the server has it, and the next look at the queues makes it.
pub(super) fn for_request(g: &Group<'_>, reach: &Reach, wall: u64) -> R<Option<QueueRefBody>> {
    let Some(server) = reach.queue_server(g.tx)? else {
        return Ok(None);
    };
    if active(g, server)?.is_none() {
        let queue = NewQueue {
            id: *random_secret()?.as_bytes(),
            conversation: g.id,
            recipient_secret: Zeroizing::new(*random_secret()?.as_bytes()),
            sender_secret: Zeroizing::new(*random_secret()?.as_bytes()),
        };
        count_write()?;
        queue_store::insert(g.tx, &queue, wall)?;
    }
    Ok(active(g, server)?.map(|active| active.0))
}
pub(super) fn own_card(g: &Group<'_>) -> R<Option<DeviceCard>> {
    let body = one(
        g.tx,
        "SELECT body FROM group_card WHERE conversation=?1 AND peer=?2 AND installation=?3",
        params![
            g.id.0.as_slice(),
            g.me.peer.0.as_slice(),
            g.me.installation.0.as_slice()
        ],
        |r| r.get::<_, Vec<u8>>(0),
    )?;
    body.map(|body| read_card(g, &body)).transpose()
}
/// Makes a new card if the last one does not say any more how this device can be reached. Whether it lacks a
/// push handle for that too.
pub(super) fn renew_card(g: &mut Group<'_>, reach: Reach, wall: u64) -> R<(News, bool)> {
    let mut news = News::default();
    if states::current(g)?.is_none() || !g.now.allows(g.me) {
        return Ok((news, false));
    }
    let last = own_card(g)?;
    let said = last.as_ref().and_then(|card| card.queue.clone());
    let queue = match reach.queue_server(g.tx)? {
        None => None,
        Some(server) => match active(g, server)? {
            Some((queue, true)) => Some(queue),
            // One card more in between would cost all others more than what they send to the old queue.
            _ => said,
        },
    };
    let push = push::own(g, last.as_ref().and_then(|card| card.push.clone()))?;
    let (said, relay) = match &last {
        Some(card) => (
            (card.queue.as_ref(), card.push.as_ref(), card.relay.as_ref()),
            reach.relay.or(card.relay.clone()),
        ),
        None => ((None, None, None), reach.relay),
    };
    if said == (queue.as_ref(), push.handle.as_ref(), relay.as_ref()) {
        return Ok((news, push.wanted));
    }
    let serial = last.map_or(0, |card| card.serial.saturating_add(1));
    let (signer, _) = signer_of(g.local);
    let serial = serial.max(wall);
    let card = DeviceCard::sign(g.id, g.me, serial, queue, push.handle, relay, &signer)?;
    entries::make(g, &Entry::Card(card), wall, &mut news)?;
    Ok((news, push.wanted))
}
