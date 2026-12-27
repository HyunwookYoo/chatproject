//! Getting out of a group, and what its founder does to others. Where a person's time in a group
//! stands on each of its devices is `group_chat.phase`:
//!
//! | phase | comes from | keeps | goes on when |
//! |---|---|---|---|
//! | Joining, Member | see `join` | everything | every stay of the person that is known here is over (`follow`) |
//! | Leaving | a `Leave` of any own device, or a `Remove` | everything, but takes no text | a Commit takes the person out, a member says that it did (`said_out`), nobody else is in, `KEEP_MS` went by, or this device has no state and an own one is done (`finish`) |
//! | Left | `finish`, or a guest gave up | the conversation, the title, the names of who wrote in it and the person's own `Leave`s | the person accepts another invite (`join::come_in`) |
//!
//! A `Leaving` that turns out to have a living stay goes back. All of this is worked out from the
//! rows, so it goes on after a crash or with another link. The own devices tell each other their
//! `Leave`s first and then their `Accept`s (`named`): what is over stays over, whoever names it again.
use super::super::store::{integer, uint};
use super::*;
use crate::account::random_secret;
use crate::group::change::{Change, ChangeBody};
use crate::group::{MAX_KEPT_STAYS, MAX_LEFT_STAYS, StayId, UNHEARD_MS};

fn own(g: &Group<'_>, body: ChangeBody) -> R<Entry> {
    let change = Change::sign(g.id, &g.local.keys, body)?;
    Ok(Entry::Fact(Fact::Change(change)))
}

/// Ends every stay of this person that is known here. Once more changes nothing.
pub(super) fn leave(g: &mut Group<'_>, linked: bool, wall: u64) -> R<News> {
    let mut news = News::default();
    if !matches!(g.phase, GroupPhase::Joining | GroupPhase::Member) {
        return Ok(news);
    }
    let mut stays = Vec::from_iter(g.facts.stays_of(g.me.peer).living);
    if stays.is_empty() {
        // Only the founder comes in without an `Accept`, on a device that has no `Found` yet.
        stays.push(StayId(g.id.0));
    }
    for stays in stays.chunks(MAX_LEFT_STAYS) {
        let stays = stays.to_vec();
        let leave = own(g, ChangeBody::Leave { stays })?;
        entries::make(g, &leave, wall, &mut news)?;
        entries::make_own(g.tx, g.id, g.me, Entry::hash(&leave.encode()))?;
    }
    if !linked {
        tell_inviters(g, wall)?;
    }
    Ok(news)
}

/// A device that never got in has no Commit to wait for, and perhaps no member that it could tell. So
/// the inviters hear of it once, over their 1:1 conversations. `waits_since_ms` says that this is done.
pub(super) fn tell_inviters(g: &Group<'_>, wall: u64) -> R<()> {
    let told = one(
        g.tx,
        "SELECT waits_since_ms IS NOT NULL FROM group_chat WHERE conversation=?1",
        params![g.id.0.as_slice()],
        |r| r.get(0),
    )?;
    if g.phase != GroupPhase::Leaving || told == Some(true) || states::current(g)?.is_some() {
        return Ok(());
    }
    invite::give_up(g, wall)?;
    write(
        g.tx,
        "UPDATE group_chat SET waits_since_ms=?2 WHERE conversation=?1",
        params![g.id.0.as_slice(), integer(wall)?],
    )?;
    Ok(())
}

fn as_founder(g: &Group<'_>) -> R<()> {
    if g.now.owner == Some(g.me.peer) {
        return Ok(());
    }
    Err(CoreError::new(
        ErrorCode::AccountRestricted,
        "group_not_founder",
    ))
}
pub(super) fn remove(g: &mut Group<'_>, target: PeerId, wall: u64) -> R<News> {
    as_founder(g)?;
    if target == g.me.peer || !g.now.people.contains_key(&target) {
        return Err(CoreError::new(ErrorCode::NotAvailable, "group_not_member"));
    }
    // Whoever made up people keeps none of them in. A device without a state cannot tell who is in.
    let here = match states::current(g)? {
        Some(_) => entries::leaves(g)?
            .into_iter()
            .map(|leaf| leaf.device.peer)
            .collect(),
        None => g.now.people.keys().copied().collect(),
    };
    let mut keep = g.facts.invited_by(target, &here);
    keep.truncate(MAX_KEPT_STAYS);
    let secret = random_secret()?;
    let random = secret.as_bytes().first_chunk().copied();
    let random = random.ok_or_else(corrupt)?;
    let removal = own(
        g,
        ChangeBody::Remove {
            target,
            keep,
            random,
        },
    )?;
    let mut news = News::default();
    entries::make(g, &removal, wall, &mut news)?;
    Ok(news)
}
pub(super) fn rename(g: &mut Group<'_>, title: String, wall: u64) -> R<News> {
    as_founder(g)?;
    let number = g.facts.next_rename().ok_or_else(corrupt)?;
    let rename = own(g, ChangeBody::Rename { number, title })?;
    let mut news = News::default();
    entries::make(g, &rename, wall, &mut news)?;
    Ok(news)
}

/// After a change: whether the person is still in, or still wants in, decides the phase.
pub(super) fn follow(g: &mut Group<'_>, wall: u64) -> R<()> {
    let out = g.facts.stays_of(g.me.peer).is_out();
    let phase = match g.phase {
        GroupPhase::Joining | GroupPhase::Member if out => 1,
        GroupPhase::Leaving if !out => 0,
        _ => return Ok(()),
    };
    write(
        g.tx,
        "UPDATE group_chat SET phase=?2,phase_at_ms=?3,waits_since_ms=NULL WHERE conversation=?1",
        params![g.id.0.as_slice(), phase, integer(wall)?],
    )?;
    g.phase = view::phase(g.tx, g.id)?.ok_or_else(corrupt)?;
    // Only a member's device shows pushes.
    crate::push::ios_state::changed(g.id.0);
    if out {
        texts::cancel(g.tx, g.id, true)?;
    }
    if g.phase == GroupPhase::Member {
        entries::start(g, wall)?;
    }
    g.changed()
}

/// Another own device left while this one did not know, and here the person had taken up one more
/// invite: that stay ends too, or the person would still be in. Only the device that took it up can
/// tell that this was not a return (`join::accept`), and what brings back a removed person is one.
pub(super) fn end_rest(g: &Group<'_>) -> R<Option<Entry>> {
    let mut stays = Vec::new();
    for accept in g.facts.accepts(g.me.peer) {
        let ChangeBody::Accept { invite, .. } = &accept.body else {
            continue;
        };
        let back = matches!(&invite.body, ChangeBody::Invite { lifts, .. } if !lifts.is_empty());
        let entry = Entry::Fact(Fact::Change(accept.clone())).encode();
        if !back && entries::made_here(g, Entry::hash(&entry))? {
            stays.push(StayId(invite.id().0));
        }
    }
    stays.truncate(MAX_LEFT_STAYS);
    (!stays.is_empty())
        .then(|| own(g, ChangeBody::Leave { stays }))
        .transpose()
}

/// Whether nobody is left who could make a Commit without this person. A device without a state may
/// not know everybody yet.
pub(super) fn is_last(g: &Group<'_>) -> R<bool> {
    let alone = g.phase == GroupPhase::Leaving && g.now.people.is_empty();
    Ok(alone && states::current(g)?.is_some())
}
/// For how long nobody has told this device that it is out. A time ahead of now comes from a clock that
/// was wrong, and the wait begins anew.
pub(super) fn unheard_for(g: &Group<'_>, wall: u64) -> R<u64> {
    if g.phase != GroupPhase::Leaving {
        return Ok(0);
    }
    let since = one(
        g.tx,
        "SELECT phase_at_ms FROM group_chat WHERE conversation=?1",
        params![g.id.0.as_slice()],
        |r| uint(r, 0),
    )?
    .ok_or_else(corrupt)?;
    if since > wall {
        write(
            g.tx,
            "UPDATE group_chat SET phase_at_ms=?2 WHERE conversation=?1",
            params![g.id.0.as_slice(), integer(wall)?],
        )?;
    }
    Ok(wall.saturating_sub(since))
}
/// `from` knows all that this device knows and says that it is out (design 8.5). After `UNHEARD_MS` that
/// ends the wait for a Commit, as the Commit would: every stay of the person is over here too, so a branch
/// that keeps the leaf cannot win any more. The Commit is better, as texts still come until then. Only a
/// member with a leaf can tell, for whoever is coming in has no state, and no own device, for it waits for
/// the same.
pub(super) fn said_out(g: &mut Group<'_>, from: DeviceId, wall: u64) -> R<GroupDbReply> {
    let has_leaf = entries::leaves(g)?.iter().any(|leaf| leaf.device == from);
    let tells = has_leaf && from.peer != g.me.peer && g.now.allows(from);
    if !tells || unheard_for(g, wall)? < UNHEARD_MS {
        return Ok(GroupDbReply::Done);
    }
    Ok(GroupDbReply::Stopped(finish(g, wall)?))
}
/// The `Leave`s of this person that do not count, as the stay did not begin for this device: whoever
/// invited it was removed. The removal of another founder's device may keep that stay, and nobody else would
/// have the `Leave` then. One is not needed if those that count end all its stays. A member keeps it for a
/// while (`entries::trim`). The hash of the facts does not have it, as it says what all agree on.
pub(super) fn unheard(g: &Group<'_>) -> R<Vec<(EntryHash, Vec<u8>)>> {
    let mut ids = g.facts.counting();
    ids.extend(states::current(g)?.map_or(Vec::new(), |state| state.ids));
    let (known, idle): (Vec<_>, Vec<_>) = g
        .facts
        .leaves(g.me.peer)
        .cloned()
        .partition(|leave| ids.contains(&leave.id()));
    let unheard = idle.into_iter().filter(|leave| match &leave.body {
        ChangeBody::Leave { stays } => {
            let ends = |stay: &StayId| known.iter().any(|leave| invite::ends_one(leave, &[*stay]));
            !stays.iter().all(ends)
        }
        _ => false,
    });
    let bodies = unheard.map(|leave| Entry::Fact(Fact::Change(leave)).encode());
    Ok(bodies.map(|body| (Entry::hash(&body), body)).collect())
}
/// Whether this device made one of those in this time in the group. It may be the only one that has it.
pub(super) fn holds_back(g: &Group<'_>) -> R<bool> {
    for (hash, _) in unheard(g)? {
        if entries::made_here(g, hash)? {
            return Ok(true);
        }
    }
    Ok(false)
}
/// This device is done with the group, and forgets it with all its keys. The conversation stays with
/// the title and the names it had, and the person's own `Leave`s: with them an own device that was away brings
/// nobody back with an old `Accept`. After a `Remove` there is none, so this signs one, which only
/// the own devices hear of. Returns the conversations whose cards show that now.
pub(super) fn finish(g: &mut Group<'_>, wall: u64) -> R<Vec<ConversationId>> {
    let me = g.me.peer;
    let mut left: Vec<_> = g.facts.leaves(me).cloned().collect();
    let mut over = Vec::from_iter(g.facts.stays_of(me).over);
    over.retain(|stay| !left.iter().any(|leave| invite::ends_one(leave, &[*stay])));
    for stays in over.chunks(MAX_LEFT_STAYS) {
        let stays = stays.to_vec();
        left.push(Change::sign(
            g.id,
            &g.local.keys,
            ChangeBody::Leave { stays },
        )?);
    }
    let shown = one(
        g.tx,
        "SELECT title,joined_at_ms FROM group_chat WHERE conversation=?1",
        params![g.id.0.as_slice()],
        |r| Ok((r.get::<_, String>(0)?, r.get::<_, Option<i64>>(1)?)),
    )?;
    let (title, joined_at) = shown.ok_or_else(corrupt)?;
    view::keep_names(g)?;
    let cards = start_over(g.tx, (g.local, g.me), g.id, GroupPhase::Left, left, wall)?;
    write(
        g.tx,
        "UPDATE group_chat SET title=?2,joined_at_ms=?3 WHERE conversation=?1",
        params![g.id.0.as_slice(), title, joined_at],
    )?;
    *g = Group::load(g.tx, g.id, g.local, g.me)?;
    Ok(cards)
}
/// New rows for a group in place of those of an earlier time in it, with the `Leave`s that ended it.
/// Returns the conversations whose cards show that now.
pub(super) fn start_over(
    tx: &Transaction<'_>,
    (local, me): (&LocalAccount, DeviceId),
    group: GroupId,
    phase: GroupPhase,
    left: Vec<Change>,
    wall: u64,
) -> R<Vec<ConversationId>> {
    let last = join::clear(tx, group, me, local)?;
    states::begin(tx, group, phase, last, wall)?;
    let mut g = Group::load(tx, group, local, me)?;
    let mut cards = Vec::new();
    for leave in left {
        cards.extend(keep_leave(&mut g, leave)?);
    }
    Ok(cards)
}
fn keep_leave(g: &mut Group<'_>, leave: Change) -> R<Vec<ConversationId>> {
    let cards = invite::used_up(g.tx, &leave)?;
    let leave = Fact::Change(leave);
    let body = Entry::Fact(leave.clone()).encode();
    entries::store_fact(g, &leave, &body)?;
    let mut all = g.facts.clone();
    all.insert(leave)?;
    entries::count(g, &all)?;
    Ok(cards)
}

/// Another device of this account says that the person left, or that it has forgotten the group too
/// (`done`). That one may have known nobody else in the group, or have given up after `KEEP_MS`, so
/// a device with a state goes on until a member has heard of it. One without a state has nobody to
/// wait for, but the word must be about every stay: an old one says nothing of a later leave.
pub(super) fn heard(
    tx: &Transaction<'_>,
    (local, me): (&LocalAccount, DeviceId),
    leave: Change,
    done: bool,
    wall: u64,
) -> R<News> {
    let (group, mut news) = (leave.group, News::default());
    let phase = view::phase(tx, group)?;
    if phase.is_none() {
        news.cards = start_over(tx, (local, me), group, GroupPhase::Left, vec![leave], wall)?;
        return Ok(news);
    }
    let mut g = Group::load(tx, group, local, me)?;
    if phase == Some(GroupPhase::Left) {
        if !g.facts.contains(leave.id()) {
            news.cards = keep_leave(&mut g, leave)?;
        }
        return Ok(news);
    }
    let entry = Entry::Fact(Fact::Change(leave.clone()));
    entries::take_own(&mut g, &entry, wall, &mut news)?;
    if done && g.phase == GroupPhase::Leaving && states::current(&g)?.is_none() {
        let over = g.facts.stays_of(me.peer).over;
        if over.iter().all(|stay| invite::ends_one(&leave, &[*stay])) {
            news.cards.extend(finish(&mut g, wall)?);
        }
    }
    Ok(news)
}

/// What this device says about the group to the person's other ones: which stays are over, and then
/// which go on. The founder's first stay has no `Accept`.
pub(super) fn named(g: &Group<'_>) -> Vec<MyGroup> {
    let mine = |phase, accept| MyGroup {
        group: g.id,
        phase,
        accept,
    };
    let left = if g.phase == GroupPhase::Left { 2 } else { 1 };
    let leaves = g.facts.leaves(g.me.peer);
    let mut named: Vec<_> = leaves.map(|leave| mine(left, leave.encode())).collect();
    let stays = g.facts.stays_of(g.me.peer);
    let first = stays.living.contains(&StayId(g.id.0));
    let unknown = stays.living.is_empty() && !stays.is_out() && g.phase != GroupPhase::Left;
    if first || unknown {
        named.push(mine(0, Vec::new()));
    }
    let accepts = g.facts.accepts(g.me.peer).into_iter();
    named.extend(accepts.map(|accept| mine(0, accept.encode())));
    named
}
