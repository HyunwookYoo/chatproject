//! Getting this device into a group. What it still has to do is in its rows, never in an event that
//! could be lost:
//!
//! - `phase` 0 without `joined_at_ms`: the person is in or has accepted, and this device asked for a
//!   leaf. Until a Welcome gives it a state it asks again (`ask_in`), at most as often as
//!   `rejoin_count` and `rejoin_after_ms` allow, and until the `deadline`. A Welcome that is refused
//!   changes nothing in that, and one that comes after the deadline still counts.
//! - `phase` 0 with `joined_at_ms`: it is in. If another branch wins that it cannot go to
//!   (`states::lost`), it asks in the same way, and keeps the state it has until a Welcome comes.
//! - `phase` 2: it is out (`leave`), or nobody let it in and there is nothing to wait for (`stop`). A
//!   new `Accept` starts over with new rows; the conversation stays.
use super::super::mls_group::signer_of;
use super::super::mls_store::GLOBAL;
use super::super::store::{conversation_id, integer, invalid, uint};
use super::*;
use crate::group::card::{DeviceCard, DeviceJoin};
use crate::group::change::{Change, ChangeBody};
use crate::group::service::InviteState;
use crate::group::wire::MyGroup;
use crate::group::{
    ASK_AGAIN_MS, KEEP_MS, LATE_ANSWER_MS, LOST_MS, MAX_DEVICES, MAX_PEOPLE, StayId, mls,
};
use crate::mls::kv::KvStore;
use crate::mls::membership::{
    REJOIN_MIN_GAP_MS, REJOIN_WINDOW_MS, after_rejoin, may_rejoin, rejoin_count_now,
};

/// The time for the limits, which no change of the device's clock moves, and the one it shows.
#[derive(Clone, Copy)]
pub(crate) struct Times {
    pub now: u64,
    pub wall: u64,
}

/// Whether a group can have this id. Only the `Found` proves an id, and that comes last, so an
/// inviter can write any id into an invite. The zero id is where this device's own keys are, and the
/// others that are refused belong to 1:1 conversations, or will once there is one with somebody this
/// device knows. `drop_false` is for the people it meets later.
///
/// What comes into this device from outside passes here before it gets any row.
pub(in crate::message) fn can_be_group(
    tx: &Transaction<'_>,
    local: &LocalAccount,
    id: GroupId,
) -> R<bool> {
    let me = local.keys.peer_id();
    let known = local.remote.iter().map(|remote| remote.peer);
    let known = known.chain(local.contacts.iter().map(|contact| contact.peer));
    let mut direct = known.filter_map(|peer| conversation_id(me, peer).ok());
    let taken = one(
        tx,
        "SELECT 1 FROM conversation WHERE id=?1 AND kind=1",
        params![id.0.as_slice()],
        |_| Ok(()),
    )?;
    Ok(id.0 != GLOBAL && taken.is_none() && direct.all(|direct| direct != id))
}

/// Accepts an invite. Nothing is done for one that is accepted already.
pub(super) fn accept(
    tx: &Transaction<'_>,
    local: &LocalAccount,
    me: DeviceId,
    key: MessageKey,
    name: String,
    at: Times,
    reach: &Reach,
) -> R<(GroupId, News)> {
    let (invite, state) = invite::answerable(tx, me.peer, key, at.wall)?;
    let group = invite.group;
    if state == InviteState::Joined {
        return Ok((group, News::default()));
    }
    let (invite, inviter) = (Box::new(invite), key.sender);
    let accept = Change::sign(group, &local.keys, ChangeBody::Accept { invite, name })?;
    let entry = Entry::Fact(Fact::Change(accept.clone())).encode();
    let phase = view::phase(tx, group)?;
    let news = come_in(tx, (local, me), group, Some(accept), at, reach)?;
    // Who is in already asks nobody, and the others hear of it like of any change.
    let g = Group::load(tx, group, local, me)?;
    invite::tell(&g, inviter)?;
    queue::add(&g, &[Entry::hash(&entry)], &queue::with_queue(&g)?, at.wall)?;
    // Whoever knew of the leave comes back with this, so the leave does not end it (`leave::end_rest`).
    if !matches!(phase, Some(GroupPhase::Leaving | GroupPhase::Left)) {
        entries::make_own(tx, group, me, Entry::hash(&entry))?;
    }
    Ok((group, news))
}
/// What this device says about its groups to the person's other ones (`leave::named`). A device that
/// does not know that the person is in names no stay past the `deadline`, or two of them would keep
/// each other trying for ever.
pub(super) fn mine(
    tx: &Transaction<'_>,
    local: &LocalAccount,
    me: DeviceId,
    wall: u64,
) -> R<Vec<MyGroup>> {
    let mut mine = Vec::new();
    let (open, over) = serve::list(tx)?;
    for group in open.into_iter().chain(over) {
        let g = Group::load(tx, group, local, me)?;
        let living = g.now.people.contains_key(&me.peer)
            || deadline(&g).is_some_and(|deadline| wall <= deadline);
        let named = leave::named(&g).into_iter();
        mine.extend(named.filter(|named| living || named.phase != 0));
    }
    Ok(mine)
}
/// Another device of this account is in this group, or comes into it, or left it.
pub(super) fn learn(
    tx: &Transaction<'_>,
    local: &LocalAccount,
    me: DeviceId,
    mine: MyGroup,
    at: Times,
    reach: &Reach,
) -> R<News> {
    let change = match mine.accept.as_slice() {
        [] => None,
        change => Some(Change::decode(change)?),
    };
    let stay = match &change {
        None => StayId(mine.group.0),
        Some(change) if change.group != mine.group || change.signer != me.peer => {
            return Err(invalid());
        }
        Some(change) => match &change.body {
            ChangeBody::Accept { invite, .. } if mine.phase == 0 => StayId(invite.id().0),
            ChangeBody::Leave { .. } if mine.phase != 0 => {
                if !can_be_group(tx, local, mine.group)? {
                    return Err(invalid());
                }
                let (leave, done) = (change.clone(), mine.phase == 2);
                return leave::heard(tx, (local, me), leave, done, at.wall);
            }
            _ => return Err(invalid()),
        },
    };
    if let Some(phase) = view::phase(tx, mine.group)? {
        let g = Group::load(tx, mine.group, local, me)?;
        let known = match &change {
            Some(accept) => g.facts.contains(accept.id()),
            None => phase != GroupPhase::Left,
        };
        // That device was away when the person left.
        if known || g.facts.stays_of(me.peer).over.contains(&stay) {
            return Ok(News::default());
        }
    }
    let news = come_in(tx, (local, me), mine.group, change, at, reach)?;
    write(
        tx,
        "UPDATE group_chat SET learned=1 WHERE conversation=?1",
        params![mine.group.0.as_slice()],
    )?;
    Ok(news)
}
/// Whether another own device named the group, or one more `Accept` for it, since this device wants in.
pub(super) fn is_learned(g: &Group<'_>) -> R<bool> {
    let learned = one(
        g.tx,
        "SELECT learned FROM group_chat WHERE conversation=?1",
        params![g.id.0.as_slice()],
        |r| r.get(0),
    )?;
    learned.ok_or_else(corrupt)
}

/// The person is in the group by `accept`, or founded it: this device takes that as a change. If it
/// has no state it asks for a leaf, and a second invite is then a second person to ask.
fn come_in(
    tx: &Transaction<'_>,
    (local, me): (&LocalAccount, DeviceId),
    group: GroupId,
    accept: Option<Change>,
    at: Times,
    reach: &Reach,
) -> R<News> {
    if !can_be_group(tx, local, group)? {
        return Err(invalid());
    }
    let record = local.records.accepted.clone();
    let record =
        record.ok_or_else(|| CoreError::new(ErrorCode::NotAvailable, "group_needs_record"))?;
    let phase = view::phase(tx, group)?;
    // Whoever is leaving and comes back asks like a new guest, if it has to ask at all.
    let begins = !matches!(phase, Some(GroupPhase::Joining | GroupPhase::Member));
    let mut news = News::default();
    if matches!(phase, None | Some(GroupPhase::Left)) {
        let left = match phase {
            None => Vec::new(),
            Some(_) => {
                let g = Group::load(tx, group, local, me)?;
                g.facts.leaves(me.peer).cloned().collect()
            }
        };
        let joining = GroupPhase::Joining;
        news.cards = leave::start_over(tx, (local, me), group, joining, left, at.wall)?;
    }
    let mut g = Group::load(tx, group, local, me)?;
    if let Some(accept) = accept {
        let accept = Entry::Fact(Fact::Change(accept));
        entries::take_own(&mut g, &accept, at.wall, &mut news)?;
    }
    let record = Entry::Fact(Fact::Record(record));
    entries::take_own(&mut g, &record, at.wall, &mut news)?;
    if begins {
        write(
            tx,
            "UPDATE group_chat SET rejoin_count=0,rejoin_after_ms=?2,learned=0 WHERE conversation=?1",
            params![
                group.0.as_slice(),
                integer(at.now.saturating_add(REJOIN_MIN_GAP_MS))?
            ],
        )?;
        g.shown()?;
    }
    let asks = !news.entries.is_empty() && g.phase == GroupPhase::Joining;
    if asks && states::current(&g)?.is_none() {
        ask(&mut g, true, reach, at.wall, &mut news)?;
    }
    Ok(news)
}

/// Another device of this account hands over its past conversations, and this group is among them. If
/// this device has nothing of the group, the person counts as out of it. One that the person is out of
/// is in the conversation list from now on, and gets its title here if it has none. Whether that shows.
pub(in crate::message) fn was_in(
    tx: &Transaction<'_>,
    group: GroupId,
    title: &str,
    members: u32,
    wall: u64,
) -> R<bool> {
    let new = view::phase(tx, group)?.is_none();
    if new {
        states::begin(tx, group, GroupPhase::Left, 0, wall)?;
    }
    let shown = write(
        tx,
        "UPDATE group_chat SET title=?2,members=iif(?3,?4,members),joined_at_ms=coalesce(joined_at_ms,?5) WHERE conversation=?1 AND phase=2 AND title='' AND (?2<>'' OR joined_at_ms IS NULL)",
        params![group.0.as_slice(), title, new, members, integer(wall)?],
    )?;
    Ok(new || shown > 0)
}

/// Forgets the group of an earlier time in it. Returns the last `join_at`, which the next one has
/// to be above.
pub(super) fn clear(
    tx: &Transaction<'_>,
    group: GroupId,
    me: DeviceId,
    local: &LocalAccount,
) -> R<u64> {
    let id = params![group.0.as_slice()];
    let last = one(
        tx,
        "SELECT join_at FROM group_chat WHERE conversation=?1",
        id,
        |r| uint(r, 0),
    )?;
    texts::cancel(tx, group, false)?;
    // Nobody tells this device who goes until it is back.
    texts::end_reads(tx, group, None)?;
    drop_rows(tx, group, Some((me, local)))?;
    write(tx, "DELETE FROM mls_kv WHERE scope=?1", id)?;
    Ok(last.unwrap_or(0))
}
/// Takes the group rows from an id that turned out to be a 1:1 conversation's. The MLS rows under it
/// are that conversation's: without a `Found` no Welcome was ever good, so the group had none. And
/// nobody but this person was in it, so the requests in it are this device's.
pub(in crate::message) fn drop_false(tx: &Transaction<'_>, id: ConversationId) -> R<()> {
    drop_rows(tx, id, None)
}
fn drop_rows(tx: &Transaction<'_>, group: GroupId, me: Option<(DeviceId, &LocalAccount)>) -> R<()> {
    forget_keys(tx, &asked(tx, group, me)?)?;
    queue::give_up_queues(tx, group)?;
    push::forget(tx, group)?;
    for table in [
        "group_change",
        "group_state",
        "group_entry",
        "group_cursor",
        "group_card",
        "group_join",
        "group_text",
        "group_queued",
        "group_held",
        "group_chat",
    ] {
        write(
            tx,
            &format!("DELETE FROM {table} WHERE conversation=?1"),
            params![group.0.as_slice()],
        )?;
    }
    Ok(())
}

/// Asks for a leaf with a new KeyPackage. The keys of the one before stay: its Welcome may be on
/// its way. `new`: after a new `Accept`.
fn ask(g: &mut Group<'_>, new: bool, reach: &Reach, wall: u64, news: &mut News) -> R<()> {
    let join_at = wall.max(g.join_at.saturating_add(1));
    let (signer, credential) = signer_of(g.local);
    let provider = MlsProvider::new(KvStore::load(g.tx, GLOBAL)?);
    let key_package = mls::key_package(&provider, &signer, &credential, join_at)?;
    count_write()?;
    provider.storage().flush(g.tx, GLOBAL)?;
    let queue = queue::for_request(g, reach, wall)?;
    let last = queue::own_card(g)?;
    let (serial, said) = last.map_or((0, None), |card| {
        (card.serial.saturating_add(1), card.push)
    });
    let serial = serial.max(join_at);
    let (push, relay) = (push::own(g, said)?.handle, reach.relay.clone());
    let card = DeviceCard::sign(g.id, g.me, serial, queue, push, relay, &signer)?;
    let join = DeviceJoin::sign(key_package, join_at, card, &signer)?;
    write(
        g.tx,
        "UPDATE group_chat SET join_at=?2 WHERE conversation=?1",
        params![g.id.0.as_slice(), integer(join_at)?],
    )?;
    g.join_at = join_at;
    entries::make(g, &Entry::Join(join.clone()), wall, news)?;
    // The inviters are asked only by someone who is not in yet.
    if states::current(g)?.is_none() && !is_over(g, wall) {
        invite::answer(g, &join, new, wall)?;
    }
    Ok(())
}

fn expiry(invite: &Change) -> Option<u64> {
    match invite.body {
        ChangeBody::Invite { expires_at_ms, .. } => Some(expires_at_ms),
        _ => None,
    }
}
/// Until when an answer to one of the person's invites counts. It comes from the invites alone, so
/// it is the same on every device of the person, whenever that heard of the group. `None` without
/// such an answer.
fn deadline(g: &Group<'_>) -> Option<u64> {
    let expires = g.facts.taken_up(g.me.peer).filter_map(expiry).max()?;
    Some(expires.saturating_add(LATE_ANSWER_MS))
}
/// The person is not in as far as this device knows, and no answer counts any more (design 8.1).
fn is_over(g: &Group<'_>, wall: u64) -> bool {
    !g.now.people.contains_key(&g.me.peer) && deadline(g).is_some_and(|deadline| wall > deadline)
}
/// After the deadline this device asks no more, but somebody may have let it in while it was off.
/// That another device says nothing of it proves nothing, as that one may not know. So it is out only
/// when no Welcome from before the deadline is kept any more. What is left then is the conversation,
/// from which a later invite works.
fn stop(g: &mut Group<'_>, wall: u64) -> R<GroupDbReply> {
    let mut invites = invite::take_back(g, wall)?;
    if deadline(g).is_none_or(|deadline| wall > deadline.saturating_add(KEEP_MS)) {
        invites.extend(leave::finish(g, wall)?);
    }
    Ok(GroupDbReply::Stopped(invites))
}

/// Asks for a leaf once more if this device needs one and somebody could grant it: a member that is
/// there (`linked`), or an inviter, as long as this device does not know the group yet. It needs one
/// while it has no state, as every member may have forgotten the request or its Welcome was refused,
/// and while its own branch has lost. It gives them a while to do without that (`waits_since`). A person
/// who gave up before getting in is told of here too, if nobody was there for that (`linked`: a
/// member is).
pub(super) fn ask_in(g: &mut Group<'_>, linked: bool, at: Times, reach: &Reach) -> R<GroupDbReply> {
    let nothing = || Ok(GroupDbReply::Mended(News::default()));
    match (g.phase, states::lost(g)?) {
        (GroupPhase::Joining, _) if states::current(g)?.is_none() => {}
        // Who said so may have been wrong, or be gone for good. If it is true, it is said again.
        (GroupPhase::Member, Some(said_at)) if at.now.abs_diff(said_at) >= LOST_MS => {
            states::outdate_lost(g)?;
            return nothing();
        }
        (GroupPhase::Member, Some(_)) if g.now.allows(g.me) => {}
        (GroupPhase::Leaving, _) if !linked => {
            leave::tell_inviters(g, at.wall)?;
            return nothing();
        }
        _ => return nothing(),
    }
    if is_over(g, at.wall) {
        return stop(g, at.wall);
    }
    let useful = if g.now.allows(g.me) {
        // Nobody can grant it while the group is full, and there it is not forgotten.
        let full = g.now.people.len() > MAX_PEOPLE || g.now.devices().len() > MAX_DEVICES;
        linked && !full
    } else {
        invite::can_answer(g)?
    };
    if useful {
        let ready = waits_since(g, at.now)?.saturating_add(ASK_AGAIN_MS);
        if ready > at.now {
            return Ok(GroupDbReply::Later(ready));
        }
    }
    let (count, kept) = one(
        g.tx,
        "SELECT rejoin_count,rejoin_after_ms FROM group_chat WHERE conversation=?1",
        params![g.id.0.as_slice()],
        |r| Ok((r.get(0)?, uint(r, 1)?)),
    )?
    .ok_or_else(corrupt)?;
    // It is a time of the clock, which was ahead if this is longer than a device ever waits.
    let after = kept.min(at.now.saturating_add(REJOIN_WINDOW_MS));
    let count = rejoin_count_now(count, after, at.now);
    let asks = useful && may_rejoin(count, after, at.now);
    let (count, after) = match asks {
        true => after_rejoin(count, at.now),
        false if after < kept => (count, after),
        false => return nothing(),
    };
    write(
        g.tx,
        "UPDATE group_chat SET rejoin_count=?2,rejoin_after_ms=?3 WHERE conversation=?1",
        params![g.id.0.as_slice(), count, integer(after)?],
    )?;
    if !asks {
        return nothing();
    }
    let mut news = News::default();
    ask(g, false, reach, at.wall, &mut news)?;
    Ok(GroupDbReply::Mended(news))
}

/// Since when this device waits for a Welcome: since now if that is not known. A time ahead of now
/// comes from a clock that was wrong, and would make the wait longer.
fn waits_since(g: &Group<'_>, now: u64) -> R<u64> {
    let kept = one(
        g.tx,
        "SELECT waits_since_ms FROM group_chat WHERE conversation=?1 AND waits_since_ms<=?2",
        params![g.id.0.as_slice(), integer(now)?],
        |r| uint(r, 0),
    )?;
    if let Some(since) = kept {
        return Ok(since);
    }
    write(
        g.tx,
        "UPDATE group_chat SET waits_since_ms=?2 WHERE conversation=?1",
        params![g.id.0.as_slice(), integer(now)?],
    )?;
    Ok(now)
}

/// A request of this device, as the log has it.
pub(super) struct Asked {
    pub seq: u64,
    pub join_at: u64,
    pub made_at: u64,
    key_package: Vec<u8>,
}
/// The requests of this device by `join_at`. Without `me` all requests in the group are its own.
/// Otherwise the log may have some that only say so, which their signature tells.
pub(super) fn asked(
    tx: &Transaction<'_>,
    group: GroupId,
    me: Option<(DeviceId, &LocalAccount)>,
) -> R<Vec<Asked>> {
    let found = rows(
        tx,
        "SELECT body,seq,recorded_at_ms FROM group_entry WHERE conversation=?1 AND kind=6",
        params![group.0.as_slice()],
        |r| Ok((r.get::<_, Vec<u8>>(0)?, uint(r, 1)?, uint(r, 2)?)),
    )?;
    let own = |join: &DeviceJoin| {
        me.is_none_or(|(me, local)| {
            join.device == me && join.verify(signer_of(local).0.public()).is_ok()
        })
    };
    let mut asked = Vec::new();
    for (body, seq, made_at) in found {
        if let Entry::Join(join) = Entry::decode(group, &body)?
            && own(&join)
        {
            asked.push(Asked {
                seq,
                join_at: join.join_at,
                made_at,
                key_package: join.key_package,
            });
        }
    }
    asked.sort_by_key(|asked| asked.join_at);
    Ok(asked)
}
/// Deletes the private keys of these requests, and the log entries that the keys are found by.
pub(super) fn forget_keys(tx: &Transaction<'_>, asked: &[Asked]) -> R<()> {
    if asked.is_empty() {
        return Ok(());
    }
    let provider = MlsProvider::new(KvStore::load(tx, GLOBAL)?);
    for asked in asked {
        mls::forget_key_package(&provider, &asked.key_package)?;
        write(
            tx,
            "DELETE FROM group_entry WHERE seq=?1",
            params![integer(asked.seq)?],
        )?;
    }
    count_write()?;
    provider.storage().flush(tx, GLOBAL)?;
    Ok(())
}
