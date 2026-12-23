//! Getting this device into a group. What it still has to do is in its rows, never in an event that
//! could be lost:
//!
//! - `phase` 0 without `joined_at_ms`: the person is in or has accepted, and this device asked for a
//!   leaf. Until a Welcome gives it a state it asks again (`ask_again`), at most as often as
//!   `rejoin_count` and `rejoin_after_ms` allow. A Welcome that is refused changes nothing in that.
//! - `phase` 0 with `joined_at_ms`: it is in.
//! - `phase` 2: it is out. A new `Accept` starts over with new rows (`clear`); the conversation
//!   stays.
use super::super::mls_group::signer_of;
use super::super::mls_store::GLOBAL;
use super::super::store::{integer, invalid, uint};
use super::*;
use crate::group::card::{DeviceCard, DeviceJoin};
use crate::group::change::{Change, ChangeBody};
use crate::group::service::InviteState;
use crate::group::wire::MyGroup;
use crate::group::{MAX_DEVICES, MAX_PEOPLE, mls};
use crate::mls::group::forget_key_package;
use crate::mls::kv::KvStore;
use crate::mls::membership::{REJOIN_MIN_GAP_MS, after_rejoin, may_rejoin, rejoin_count_now};

/// The time for the limits, which no change of the device's clock moves, and the one it shows.
#[derive(Clone, Copy)]
pub(crate) struct Times {
    pub now: u64,
    pub wall: u64,
}

/// Accepts an invite. Nothing is done for one that is accepted already.
pub(super) fn accept(
    tx: &Transaction<'_>,
    local: &LocalAccount,
    me: DeviceId,
    key: MessageKey,
    name: String,
    at: Times,
) -> R<(GroupId, Vec<EntryHash>)> {
    let (invite, state) = invite::answerable(tx, me.peer, key, at.wall)?;
    let group = invite.group;
    if state == InviteState::Joined {
        return Ok((group, Vec::new()));
    }
    if view::phase(tx, group)? == Some(GroupPhase::Leaving) {
        return Err(CoreError::new(ErrorCode::NotAvailable, "group_leaving"));
    }
    let invite = Box::new(invite);
    let accept = Change::sign(group, &local.keys, ChangeBody::Accept { invite, name })?;
    let entries = come_in(tx, local, me, group, Some(accept), at)?;
    Ok((group, entries))
}
/// The groups this person is in or comes into, each with the `Accept` that says so. The founder
/// needs none for the first stay.
pub(super) fn mine(tx: &Transaction<'_>, local: &LocalAccount, me: DeviceId) -> R<Vec<MyGroup>> {
    let mut mine = Vec::new();
    for group in serve::list(tx)? {
        let g = Group::load(tx, group, local, me)?;
        if !matches!(g.phase, GroupPhase::Joining | GroupPhase::Member) {
            continue;
        }
        let accept = g
            .facts
            .accepts(me.peer)
            .last()
            .map(|accept| accept.encode());
        mine.push(MyGroup {
            group,
            phase: 0,
            accept: accept.unwrap_or_default(),
        });
    }
    Ok(mine)
}
/// Another device of this account is in this group, or comes into it.
pub(super) fn learn(
    tx: &Transaction<'_>,
    local: &LocalAccount,
    me: DeviceId,
    mine: MyGroup,
    at: Times,
) -> R<Vec<EntryHash>> {
    let accept = match mine.accept.as_slice() {
        [] => None,
        accept => Some(Change::decode(accept)?),
    };
    let own = |accept: &Change| {
        accept.group == mine.group
            && accept.signer == me.peer
            && matches!(accept.body, ChangeBody::Accept { .. })
    };
    if !accept.iter().all(own) {
        return Err(invalid());
    }
    // What another device says about leaving comes with leaving.
    let phase = view::phase(tx, mine.group)?;
    if mine.phase != 0 || phase == Some(GroupPhase::Leaving) {
        return Ok(Vec::new());
    }
    if phase.is_some() {
        let g = Group::load(tx, mine.group, local, me)?;
        if accept
            .as_ref()
            .is_none_or(|accept| g.facts.contains(accept.id()))
        {
            return Ok(Vec::new());
        }
    }
    come_in(tx, local, me, mine.group, accept, at)
}

/// The person is in the group by `accept`, or founded it: this device takes that as a change. If it
/// has no state it asks for a leaf, and a second invite is then a second person to ask. Returns the
/// entries for the others.
fn come_in(
    tx: &Transaction<'_>,
    local: &LocalAccount,
    me: DeviceId,
    group: GroupId,
    accept: Option<Change>,
    at: Times,
) -> R<Vec<EntryHash>> {
    let record = local.records.accepted.clone();
    let record =
        record.ok_or_else(|| CoreError::new(ErrorCode::NotAvailable, "group_needs_record"))?;
    let phase = view::phase(tx, group)?;
    let begins = matches!(phase, None | Some(GroupPhase::Left));
    if begins {
        let last = clear(tx, group, me)?;
        states::begin(tx, group, GroupPhase::Joining, last, at.wall)?;
    }
    let mut g = Group::load(tx, group, local, me)?;
    let mut entries = Vec::new();
    for fact in accept
        .map(Fact::Change)
        .into_iter()
        .chain([Fact::Record(record)])
    {
        entries.extend(entries::take_own(&mut g, &Entry::Fact(fact), at.wall)?);
    }
    if begins {
        write(
            tx,
            "UPDATE group_chat SET rejoin_count=0,rejoin_after_ms=?2 WHERE conversation=?1",
            params![
                group.0.as_slice(),
                integer(at.now.saturating_add(REJOIN_MIN_GAP_MS))?
            ],
        )?;
        g.shown()?;
    }
    if !entries.is_empty() && states::current(&g)?.is_none() {
        entries.extend(ask(&mut g, at.wall)?);
    }
    Ok(entries)
}

/// Forgets the group of an earlier time in it. Returns the last `join_at`, which the next one has
/// to be above.
fn clear(tx: &Transaction<'_>, group: GroupId, me: DeviceId) -> R<u64> {
    let id = params![group.0.as_slice()];
    let last = one(
        tx,
        "SELECT join_at FROM group_chat WHERE conversation=?1",
        id,
        |r| uint(r, 0),
    )?;
    forget_keys(tx, group, me, |_, _| true)?;
    for table in [
        "group_change",
        "group_state",
        "group_entry",
        "group_cursor",
        "group_card",
        "group_join",
        "group_text",
        "group_queued",
        "group_chat",
    ] {
        write(
            tx,
            &format!("DELETE FROM {table} WHERE conversation=?1"),
            id,
        )?;
    }
    write(tx, "DELETE FROM mls_kv WHERE scope=?1", id)?;
    Ok(last.unwrap_or(0))
}

/// Asks for a leaf with a new KeyPackage. The keys of the one before stay: its Welcome may be on
/// its way.
fn ask(g: &mut Group<'_>, wall: u64) -> R<Option<EntryHash>> {
    let join_at = wall.max(g.join_at.saturating_add(1));
    let (signer, credential) = signer_of(g.local);
    let provider = MlsProvider::new(KvStore::load(g.tx, GLOBAL)?);
    let key_package = mls::key_package(&provider, &signer, &credential, join_at)?;
    count_write()?;
    provider.storage().flush(g.tx, GLOBAL)?;
    let card = DeviceCard::sign(g.id, g.me, join_at, None, None, None, &signer)?;
    let join = DeviceJoin::sign(key_package, join_at, card, &signer)?;
    write(
        g.tx,
        "UPDATE group_chat SET join_at=?2 WHERE conversation=?1",
        params![g.id.0.as_slice(), integer(join_at)?],
    )?;
    g.join_at = join_at;
    let entry = entries::take_own(g, &Entry::Join(join.clone()), wall)?;
    invite::answer(g, &join, wall)?;
    Ok(entry)
}
/// Asks once more if this device still has no state and somebody could grant it: a member that it
/// has had a session with for a while (`linked`), or the inviter, as long as this device does not
/// know the group yet. Every member may have forgotten the request, or its Welcome was refused.
pub(super) fn ask_again(g: &mut Group<'_>, linked: bool, at: Times) -> R<Option<EntryHash>> {
    if g.phase != GroupPhase::Joining || states::current(g)?.is_some() {
        return Ok(None);
    }
    let useful = if g.now.allows(g.me) {
        // Nobody can grant it while the group is full, and there it is not forgotten.
        let full = g.now.people.len() > MAX_PEOPLE || g.now.devices().len() > MAX_DEVICES;
        linked && !full
    } else {
        invite::can_answer(g)?
    };
    let (count, after) = one(
        g.tx,
        "SELECT rejoin_count,rejoin_after_ms FROM group_chat WHERE conversation=?1",
        params![g.id.0.as_slice()],
        |r| Ok((r.get(0)?, uint(r, 1)?)),
    )?
    .ok_or_else(corrupt)?;
    let count = rejoin_count_now(count, after, at.now);
    if !useful || !may_rejoin(count, after, at.now) {
        return Ok(None);
    }
    let (count, after) = after_rejoin(count, at.now);
    write(
        g.tx,
        "UPDATE group_chat SET rejoin_count=?2,rejoin_after_ms=?3 WHERE conversation=?1",
        params![g.id.0.as_slice(), count, integer(after)?],
    )?;
    ask(g, at.wall)
}

/// Deletes the private keys of this device's requests that `which` picks by their `join_at` and when
/// they were made.
pub(super) fn forget_keys(
    tx: &Transaction<'_>,
    group: GroupId,
    me: DeviceId,
    which: impl Fn(u64, u64) -> bool,
) -> R<()> {
    let asked = rows(
        tx,
        "SELECT body,recorded_at_ms FROM group_entry WHERE conversation=?1 AND kind=6 AND maker_peer=?2 AND maker_install=?3",
        params![
            group.0.as_slice(),
            me.peer.0.as_slice(),
            me.installation.0.as_slice()
        ],
        |r| Ok((r.get::<_, Vec<u8>>(0)?, uint(r, 1)?)),
    )?;
    let provider = MlsProvider::new(KvStore::load(tx, GLOBAL)?);
    for (body, made_at) in asked {
        if let Entry::Join(join) = Entry::decode(group, &body)?
            && which(join.join_at, made_at)
        {
            // One that expired cannot be read any more, and nothing can be made with its keys.
            let _ = forget_key_package(&provider, &join.key_package);
        }
    }
    count_write()?;
    provider.storage().flush(tx, GLOBAL)?;
    Ok(())
}
