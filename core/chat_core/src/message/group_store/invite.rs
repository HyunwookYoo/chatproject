//! Invites and answers. They go from person to person as messages of the 1:1 conversation, so an
//! invite that nobody accepted never comes near the group's own entries (design 8.1).
use super::super::store::{
    ANSWER_KIND, INVITE_KIND, bytes, cancel_row, conversation_id, enqueue, integer, invalid, uint,
};
use super::super::types::ConversationId;
use super::entries;
use super::*;
use crate::account::{PeerId, random_secret};
use crate::group::card::DeviceJoin;
use crate::group::change::{Change, ChangeBody};
use crate::group::service::{InviteCard, InviteState};
use crate::group::{INVITE_MS, LATE_ANSWER_MS, MAX_DEVICES, MAX_INVITE_MS, MAX_PEOPLE, StayId};
use crate::mls::payload::Content;
use minicbor::{Decoder, Encoder};
use std::collections::BTreeSet;

/// What the 1:1 conversation shows of an invite to a group that has no name yet.
pub(in crate::message) const NO_TITLE: &str = "그룹";
/// `group_invite.state`.
pub(super) const OPEN: u8 = 0;
const JOINED: u8 = 1;
const DECLINED: u8 = 2;

fn random<const N: usize>() -> R<[u8; N]> {
    let secret = random_secret()?;
    secret.as_bytes().first_chunk().copied().ok_or_else(corrupt)
}
/// A new message of this installation to `peer`.
pub(super) fn new_key(g: &Group<'_>, peer: PeerId) -> R<MessageKey> {
    Ok(MessageKey {
        conversation: conversation_id(g.me.peer, peer)?,
        sender: g.me.peer,
        installation: g.me.installation,
        id: MessageId(random()?),
    })
}
pub(super) fn is_contact(g: &Group<'_>, peer: PeerId) -> bool {
    g.local.contacts.iter().any(|contact| contact.peer == peer)
}
pub(super) fn is_full(g: &Group<'_>) -> bool {
    g.now.people.len() >= MAX_PEOPLE || g.now.devices().len() >= MAX_DEVICES
}

/// Invites these people, all or none. Returns their 1:1 conversations.
pub(super) fn send(g: &Group<'_>, peers: &[PeerId], wall: u64) -> R<Vec<ConversationId>> {
    let me = g.now.people.get(&g.me.peer);
    let Some(me) = me.filter(|_| matches!(g.phase, GroupPhase::Joining | GroupPhase::Member))
    else {
        return Err(CoreError::new(ErrorCode::NotAvailable, "group_not_member"));
    };
    // Only the founder's first stay can bring back somebody the founder removed.
    let first = StayId(g.id.0);
    let by = if me.stays.contains(&first) {
        first
    } else {
        *me.stays.first().ok_or_else(corrupt)?
    };
    let mut names: Vec<_> = g.now.people.values().map(|p| p.name.clone()).collect();
    // In the order of the account ids they would say something about those.
    names.sort();
    let mut conversations = Vec::new();
    for peer in BTreeSet::from_iter(peers) {
        if *peer == g.me.peer || !is_contact(g, *peer) {
            return Err(CoreError::new(
                ErrorCode::ContactRequired,
                "group_invite_needs_contact",
            ));
        }
        if is_full(g) && !g.now.people.contains_key(peer) {
            return Err(CoreError::new(ErrorCode::NotAvailable, "group_full"));
        }
        let lifts = if by == first {
            g.facts.removals(*peer)
        } else {
            Vec::new()
        };
        let body = ChangeBody::Invite {
            by,
            to: *peer,
            random: random()?,
            lifts,
            expires_at_ms: wall.saturating_add(INVITE_MS),
        };
        let invite = Change::sign(g.id, &g.local.keys, body)?;
        let key = new_key(g, *peer)?;
        let content = Content::GroupInvite {
            invite: invite.encode(),
            title: g.now.title.clone(),
            names: names.clone(),
            count: names.len() as u32,
        };
        count_write()?;
        let (body, now) = (shown_as(&g.now.title), integer(wall)?);
        keep(g.tx, key, &invite, &g.now.title, &names, names.len() as u32)?;
        enqueue(g.tx, key, *peer, INVITE_KIND, body, Some(content), now)?;
        conversations.push(key.conversation);
    }
    Ok(conversations)
}

/// The text of an invite's row in the 1:1 conversation.
pub(in crate::message) fn shown_as(title: &str) -> String {
    if title.is_empty() { NO_TITLE } else { title }.to_owned()
}
/// The `Invite` in a message to `to`. `None` if it is not that, if it names no group, if it is good
/// for too long, or if it came with another message already: one invite is one card. Every part of
/// the key counts for that, as another device of the sender can choose the same message id.
pub(in crate::message) fn read(
    tx: &Transaction<'_>,
    local: &LocalAccount,
    key: MessageKey,
    invite: &[u8],
    to: PeerId,
    wall: u64,
) -> R<Option<Change>> {
    let Ok(invite) = Change::decode(invite) else {
        return Ok(None);
    };
    let fine = invite.signer == key.sender
        && matches!(&invite.body, ChangeBody::Invite { to: named, expires_at_ms, .. }
            if *named == to && *expires_at_ms <= wall.saturating_add(MAX_INVITE_MS))
        && join::can_be_group(tx, local, invite.group)?;
    let other = one(
        tx,
        "SELECT 1 FROM group_invite WHERE invite=?1 AND NOT (conversation=?2 AND sender_install=?3 AND msg_id=?4)",
        params![
            invite.id().0.as_slice(),
            key.conversation.0.as_slice(),
            key.installation.0.as_slice(),
            key.id.0.as_slice()
        ],
        |_| Ok(()),
    )?;
    Ok((fine && other.is_none()).then_some(invite))
}
/// Keeps the card of an invite.
pub(in crate::message) fn keep(
    tx: &Transaction<'_>,
    key: MessageKey,
    invite: &Change,
    title: &str,
    names: &[String],
    count: u32,
) -> R<()> {
    let ChangeBody::Invite { expires_at_ms, .. } = invite.body else {
        return Err(corrupt());
    };
    let mut e = Encoder::new(Vec::new());
    e.encode(names).map_err(|_| corrupt())?;
    write(
        tx,
        "INSERT INTO group_invite VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,NULL,0)",
        params![
            invite.id().0.as_slice(),
            key.conversation.0.as_slice(),
            key.installation.0.as_slice(),
            key.id.0.as_slice(),
            invite.group.0.as_slice(),
            invite.signer.0.as_slice(),
            title,
            e.into_writer(),
            count,
            invite.encode(),
            i64::try_from(expires_at_ms).unwrap_or(i64::MAX),
            OPEN
        ],
    )?;
    Ok(())
}
/// Whether this message is the first one that says that somebody accepted. The caller notifies that.
pub(in crate::message) fn answer_shows(tx: &Transaction<'_>, key: MessageKey) -> R<bool> {
    let first = write(
        tx,
        "UPDATE group_invite SET accept_shown=1 WHERE conversation=?1 AND accepted_by=?2",
        params![key.conversation.0.as_slice(), key.id.0.as_slice()],
    )?;
    Ok(first > 0)
}
/// `push_store::read_up` for the notification of an answer, which is no unread message.
pub(in crate::message) fn answer_read(tx: &Transaction<'_>, conversation: ConversationId) -> R<bool> {
    let ended = write(
        tx,
        "UPDATE group_invite SET accept_shown=0 WHERE conversation=?1 AND accept_shown=1 AND (SELECT unread FROM conversation WHERE id=?1)=0",
        params![conversation.0.as_slice()],
    )?;
    Ok(ended > 0)
}
/// The conversation of the card, if that is here and showed something else. The stay has the
/// invite's id.
fn set_state(tx: &Transaction<'_>, stay: StayId, state: u8) -> R<Option<ConversationId>> {
    count_write()?;
    one(
        tx,
        "UPDATE group_invite SET state=?2 WHERE invite=?1 AND state<>?2 RETURNING conversation",
        params![stay.0.as_slice(), state],
        |r| bytes(r, 0).map(ConversationId),
    )
}
/// The person left these stays, so their invites cannot be used again, on none of its devices.
/// Returns the conversations whose cards say so now.
pub(super) fn used_up(tx: &Transaction<'_>, leave: &Change) -> R<Vec<ConversationId>> {
    let ChangeBody::Leave { stays } = &leave.body else {
        return Ok(Vec::new());
    };
    let mut conversations = Vec::new();
    for stay in stays {
        conversations.extend(set_state(tx, *stay, DECLINED)?);
    }
    if !conversations.is_empty() {
        bump(tx)?;
    }
    Ok(conversations)
}
/// Shows this on the card of an invite that the person took up, unless the person has left that stay.
fn show(g: &Group<'_>, invite: &Change, state: u8) -> R<Option<ConversationId>> {
    let stay = StayId(invite.id().0);
    let state = if is_used_up(g, stay) { DECLINED } else { state };
    set_state(g.tx, stay, state)
}
fn is_used_up(g: &Group<'_>, stay: StayId) -> bool {
    let mut leaves = g.facts.leaves(g.me.peer);
    leaves.any(|leave| ends_one(leave, &[stay]))
}
/// The invite of this `Accept` was taken up, wherever that was. Returns the conversation whose card
/// says so now.
pub(super) fn accepted(g: &Group<'_>, invite: &Change) -> R<Option<ConversationId>> {
    show(g, invite, JOINED)
}
/// The person is in after all, so the cards say so again. Returns the conversations where that is
/// new.
pub(super) fn came_in(g: &Group<'_>) -> R<Vec<ConversationId>> {
    let mut conversations = Vec::new();
    for invite in g.facts.taken_up(g.me.peer) {
        conversations.extend(show(g, invite, JOINED)?);
    }
    Ok(conversations)
}
/// This person's answers count no more: they do not go out any more, and the cards show what they
/// did before, which is that the invites expired. Returns the conversations where that is new. They
/// do not move up in the list, as nobody wrote anything.
pub(super) fn take_back(g: &Group<'_>, wall: u64) -> R<Vec<ConversationId>> {
    let mut conversations = Vec::new();
    for invite in g.facts.taken_up(g.me.peer) {
        let key = new_key(g, invite.signer)?;
        cancel_answers(g, key, wall)?;
        conversations.extend(show(g, invite, OPEN)?);
    }
    if !conversations.is_empty() {
        bump(g.tx)?;
    }
    Ok(conversations)
}
/// An invite may come here after its `Accept` or its `Leave`: to a device that gets the group's
/// changes first.
pub(in crate::message) fn catch_up(
    tx: &Transaction<'_>,
    local: &LocalAccount,
    me: DeviceId,
    invite: &Change,
) -> R<()> {
    if let Some(g) = answered(tx, local, me, invite)? {
        accepted(&g, invite)?;
    }
    Ok(())
}
/// The group of this invite, if that says that the invite was accepted or is used up.
pub(super) fn answered<'a>(
    tx: &'a Transaction<'a>,
    local: &'a LocalAccount,
    me: DeviceId,
    invite: &Change,
) -> R<Option<Group<'a>>> {
    if view::phase(tx, invite.group)?.is_none() {
        return Ok(None);
    }
    let g = Group::load(tx, invite.group, local, me)?;
    let stay = StayId(invite.id().0);
    let answered = g.facts.accept(stay).is_some() || is_used_up(&g, stay);
    Ok(answered.then_some(g))
}

struct Row {
    invite: Change,
    card: InviteCard,
}
fn row(tx: &Transaction<'_>, key: MessageKey, wall: u64) -> R<Row> {
    let found = one(
        tx,
        "SELECT body,inviter,title,names,count,expires_at_ms,state,group_id FROM group_invite WHERE conversation=?1 AND msg_id=?2 AND inviter=?3 AND sender_install=?4",
        params![
            key.conversation.0.as_slice(),
            key.id.0.as_slice(),
            key.sender.0.as_slice(),
            key.installation.0.as_slice()
        ],
        |r| {
            Ok((
                r.get::<_, Vec<u8>>(0)?,
                r.get::<_, Vec<u8>>(3)?,
                r.get::<_, u8>(6)?,
                InviteCard {
                    group: ConversationId(bytes(r, 7)?),
                    inviter: PeerId(bytes(r, 1)?),
                    title: r.get(2)?,
                    names: Vec::new(),
                    count: r.get(4)?,
                    expires_at_ms: uint(r, 5)?,
                    state: InviteState::Open,
                },
            ))
        },
    )?;
    let (body, names, state, mut card) = found
        .ok_or_else(|| CoreError::new(ErrorCode::MessageNotFound, "group_invite_not_found"))?;
    card.names = Decoder::new(&names).decode().map_err(|_| corrupt())?;
    card.state = match state {
        OPEN if card.expires_at_ms <= wall => InviteState::Expired,
        OPEN => InviteState::Open,
        JOINED => InviteState::Joined,
        DECLINED => InviteState::Declined,
        _ => return Err(corrupt()),
    };
    Ok(Row {
        invite: Change::decode(&body)?,
        card,
    })
}
pub(super) fn card(tx: &Transaction<'_>, key: MessageKey, wall: u64) -> R<InviteCard> {
    Ok(row(tx, key, wall)?.card)
}
/// An invite this person got and can still answer, or has accepted already.
pub(super) fn answerable(
    tx: &Transaction<'_>,
    me: PeerId,
    key: MessageKey,
    wall: u64,
) -> R<(Change, InviteState)> {
    let Row { invite, card } = row(tx, key, wall)?;
    let refused = |code, detail| Err(CoreError::new(code, detail));
    match card.state {
        _ if invite.signer == me => refused(ErrorCode::NotAvailable, "group_invite_own"),
        InviteState::Expired => refused(ErrorCode::InviteExpired, "group_invite_expired"),
        InviteState::Declined => refused(ErrorCode::NotAvailable, "group_invite_declined"),
        state => Ok((invite, state)),
    }
}
/// The inviter is not told (design 5).
pub(super) fn decline(tx: &Transaction<'_>, me: PeerId, key: MessageKey, wall: u64) -> R<()> {
    let (invite, state) = answerable(tx, me, key, wall)?;
    if state != InviteState::Open {
        return Err(CoreError::new(ErrorCode::NotAvailable, "group_joined"));
    }
    set_state(tx, StayId(invite.id().0), DECLINED)?;
    let revision = integer(bump(tx)?)?;
    write(
        tx,
        "UPDATE conversation SET change_revision=?2 WHERE id=?1",
        params![key.conversation.0.as_slice(), revision],
    )?;
    Ok(())
}

/// Who has an invite from this account that can still be accepted.
pub(super) fn invited(g: &Group<'_>, wall: u64) -> R<Vec<PeerId>> {
    if !g.now.people.contains_key(&g.me.peer) {
        return Ok(Vec::new());
    }
    let invites = rows(
        g.tx,
        "SELECT i.body FROM group_invite i JOIN message m ON m.conversation=i.conversation AND m.msg_id=i.msg_id AND m.sender_peer=i.inviter AND m.sender_install=i.sender_install WHERE i.group_id=?1 AND i.inviter=?2 AND i.state=0 AND i.expires_at_ms>?3 AND m.cancel_requested=0",
        params![g.id.0.as_slice(), g.me.peer.0.as_slice(), integer(wall)?],
        |r| r.get::<_, Vec<u8>>(0),
    )?;
    let mut invited = BTreeSet::new();
    for invite in invites {
        if let ChangeBody::Invite { to, .. } = Change::decode(&invite)?.body
            && !g.now.people.contains_key(&to)
        {
            invited.insert(to);
        }
    }
    Ok(invited.into_iter().collect())
}

/// Gives each inviter what its devices need to take this one in: the `Accept`, the account record
/// and `join`. A `new` one takes the place of an older answer that is still on its way, as it has
/// another `Accept`. Otherwise the older one is as good.
pub(super) fn answer(g: &Group<'_>, join: &DeviceJoin, new: bool, wall: u64) -> R<()> {
    for (inviter, accepts) in inviters(g, g.facts.accepts(g.me.peer)) {
        let key = new_key(g, inviter)?;
        if new || on_the_way(g, key.conversation)?.is_empty() {
            put_answer(g, inviter, &accepts, Some(join), wall)?;
        }
    }
    Ok(())
}
/// Tells the inviters of a person that never got in that it does not want to any more (design 8.1).
/// The `Accept` goes along, as they may have never got it.
pub(super) fn give_up(g: &Group<'_>, wall: u64) -> R<()> {
    let me = g.me.peer;
    let counts = |invite: &Change| match invite.body {
        ChangeBody::Invite { expires_at_ms, .. } => {
            wall <= expires_at_ms.saturating_add(LATE_ANSWER_MS)
        }
        _ => false,
    };
    for (inviter, accepts) in inviters(g, g.facts.all_accepts(me).collect()) {
        let (mut stays, mut changes) = (Vec::new(), Vec::new());
        for accept in accepts {
            if let ChangeBody::Accept { invite, .. } = &accept.body
                && counts(invite)
            {
                stays.push(StayId(invite.id().0));
                changes.push(accept);
            }
        }
        changes.extend(g.facts.leaves(me).filter(|leave| ends_one(leave, &stays)));
        if !stays.is_empty() {
            put_answer(g, inviter, &changes, None, wall)?;
        }
    }
    Ok(())
}
/// Whether a `Leave` is about one of these stays.
pub(super) fn ends_one(leave: &Change, of: &[StayId]) -> bool {
    matches!(&leave.body, ChangeBody::Leave { stays } if of.iter().any(|stay| stays.contains(stay)))
}
/// Queues an answer in place of those that are still on their way.
fn put_answer(
    g: &Group<'_>,
    inviter: PeerId,
    changes: &[&Change],
    join: Option<&DeviceJoin>,
    wall: u64,
) -> R<()> {
    let key = new_key(g, inviter)?;
    let told = is_told(g, key)?;
    cancel_answers(g, key, wall)?;
    let record = g.facts.record(g.me.peer).ok_or_else(corrupt)?.clone();
    let encoded = |change: &&Change| Fact::Change((*change).clone()).encode();
    let content = Content::GroupAnswer {
        group: g.id,
        changes: changes.iter().map(encoded).collect(),
        record: Fact::Record(record).encode(),
        join: join.map(DeviceJoin::encode),
    };
    count_write()?;
    let (body, now) = (g.id.to_string(), integer(wall)?);
    enqueue(g.tx, key, inviter, ANSWER_KIND, body, Some(content), now)?;
    set_told(g, key, told)
}
/// Whether the inviter's phones need no push for an answer that follows those before. An iPhone shows each
/// push, so there is one for all answers after the person accepted, from the device where that was.
fn is_told(g: &Group<'_>, key: MessageKey) -> R<bool> {
    let waits = one(
        g.tx,
        "SELECT min(o.pushed) FROM outbox o JOIN message m USING(conversation,sender_peer,sender_install,msg_id) WHERE o.conversation=?1 AND o.sender_install=?2 AND m.kind=?3 AND m.body=?4",
        params![
            key.conversation.0.as_slice(),
            key.installation.0.as_slice(),
            ANSWER_KIND,
            g.id.to_string()
        ],
        |r| r.get::<_, Option<bool>>(0),
    )?;
    Ok(waits.flatten() != Some(false))
}
fn set_told(g: &Group<'_>, key: MessageKey, told: bool) -> R<()> {
    write(
        g.tx,
        "UPDATE outbox SET pushed=?5 WHERE conversation=?1 AND sender_peer=?2 AND sender_install=?3 AND msg_id=?4",
        params![
            key.conversation.0.as_slice(),
            key.sender.0.as_slice(),
            key.installation.0.as_slice(),
            key.id.0.as_slice(),
            told
        ],
    )?;
    Ok(())
}
/// The person accepted the invite of `inviter` here just now, and its phones are to show that.
pub(super) fn tell(g: &Group<'_>, inviter: PeerId) -> R<()> {
    let key = new_key(g, inviter)?;
    for id in on_the_way(g, key.conversation)? {
        set_told(g, MessageKey { id, ..key }, false)?;
    }
    Ok(())
}
/// The contacts whose invites these `Accept`s are for, each with its own.
fn inviters<'a>(g: &Group<'_>, accepts: Vec<&'a Change>) -> BTreeMap<PeerId, Vec<&'a Change>> {
    let mut inviters: BTreeMap<_, Vec<_>> = BTreeMap::new();
    for accept in accepts {
        if let ChangeBody::Accept { invite, .. } = &accept.body
            && is_contact(g, invite.signer)
        {
            inviters.entry(invite.signer).or_default().push(accept);
        }
    }
    inviters
}
/// The answers of this device that a contact does not have yet and may still get.
fn on_the_way(g: &Group<'_>, conversation: ConversationId) -> R<Vec<MessageId>> {
    rows(
        g.tx,
        "SELECT o.msg_id FROM outbox o JOIN message m USING(conversation,sender_peer,sender_install,msg_id) WHERE o.conversation=?1 AND o.sender_install=?2 AND m.kind=?3 AND m.body=?4",
        params![
            conversation.0.as_slice(),
            g.me.installation.0.as_slice(),
            ANSWER_KIND,
            g.id.to_string()
        ],
        |r| bytes(r, 0).map(MessageId),
    )
}
/// In the conversation of `key`, which is one of this device.
fn cancel_answers(g: &Group<'_>, key: MessageKey, wall: u64) -> R<()> {
    for old in on_the_way(g, key.conversation)? {
        cancel_row(g.tx, MessageKey { id: old, ..key }, wall)?;
    }
    Ok(())
}
/// Whether another answer could help: there is somebody who has every one of them so far.
pub(super) fn can_answer(g: &Group<'_>) -> R<bool> {
    for inviter in inviters(g, g.facts.accepts(g.me.peer)).keys() {
        let conversation = new_key(g, *inviter)?.conversation;
        if on_the_way(g, conversation)?.is_empty() {
            return Ok(true);
        }
    }
    Ok(false)
}

/// An answer that says of itself nothing but the truth: everything in it is its sender's.
pub(in crate::message) struct Answer {
    group: GroupId,
    accepts: Vec<Change>,
    leaves: Vec<Change>,
    record: Fact,
    join: Option<DeviceJoin>,
}
impl Answer {
    pub fn read(
        sender: PeerId,
        group: GroupId,
        changes: &[Vec<u8>],
        record: &[u8],
        join: Option<&[u8]>,
    ) -> R<Self> {
        let (mut accepts, mut leaves) = (Vec::new(), Vec::new());
        for change in changes {
            match Fact::decode(change)? {
                Fact::Change(change) if change.signer == sender && change.group == group => {
                    match change.body {
                        ChangeBody::Accept { .. } => accepts.push(change),
                        ChangeBody::Leave { .. } => leaves.push(change),
                        _ => {}
                    }
                }
                _ => return Err(invalid()),
            }
        }
        let record = Fact::decode(record)?;
        let join = join.map(DeviceJoin::decode).transpose()?;
        let theirs = |join: &DeviceJoin| join.device.peer == sender && join.card.group == group;
        let fine = matches!(&record, Fact::Record(_))
            && entries::person(&record) == sender
            && join.iter().all(theirs);
        if !fine {
            return Err(invalid());
        }
        Ok(Self {
            group,
            accepts,
            leaves,
            record,
            join,
        })
    }

    /// Puts what the group does not have into its log, to be applied by a `Settle`. An `Accept` of
    /// somebody else's invite does not come in here, nor one by whom the invite was not for, nor one
    /// that is too late. A `Leave` counts only with an `Accept` that it ends, and goes first: nobody
    /// has to see somebody come who is gone already.
    ///
    /// The person hears once that somebody accepted: from this message if it is the first one here that
    /// says so (`answer_shows`). The later ones only say it again.
    pub fn put(
        self,
        tx: &Transaction<'_>,
        local: &LocalAccount,
        me: DeviceId,
        message: MessageId,
        wall: u64,
    ) -> R<Vec<EntryHash>> {
        if matches!(view::phase(tx, self.group)?, None | Some(GroupPhase::Left)) {
            return Ok(Vec::new());
        }
        let g = Group::load(tx, self.group, local, me)?;
        let mut known = Vec::new();
        for accept in &self.accepts {
            known.extend(g.has(accept.id())?.then(|| accept.id()));
        }
        let counts = |accept: &Change| match &accept.body {
            ChangeBody::Accept { invite, .. } => match invite.body {
                ChangeBody::Invite {
                    to, expires_at_ms, ..
                } => {
                    let last = expires_at_ms.saturating_add(LATE_ANSWER_MS);
                    invite.signer == me.peer
                        && to == accept.signer
                        && (wall <= last || known.contains(&accept.id()))
                }
                _ => false,
            },
            _ => false,
        };
        let accepts: Vec<_> = self.accepts.into_iter().filter(counts).collect();
        if accepts.is_empty() {
            return Ok(Vec::new());
        }
        let begun = accepts.iter().filter_map(|accept| match &accept.body {
            ChangeBody::Accept { invite, .. } => Some(StayId(invite.id().0)),
            _ => None,
        });
        let begun: Vec<_> = begun.collect();
        if self.join.is_some() {
            for stay in &begun {
                write(
                    tx,
                    "UPDATE group_invite SET accepted_by=?2 WHERE invite=?1 AND accepted_by IS NULL",
                    params![stay.0.as_slice(), message.0.as_slice()],
                )?;
            }
        }
        let leaves = self.leaves.into_iter();
        let leaves = leaves.filter(|leave| ends_one(leave, &begun));
        let facts = leaves.chain(accepts).map(Fact::Change).chain([self.record]);
        let entries = facts.map(Entry::Fact).chain(self.join.map(Entry::Join));
        let mut put = Vec::new();
        for entry in entries {
            put.extend(entries::put(&g, &entry, wall)?);
        }
        queue::add(&g, &put, &queue::with_queue(&g)?, wall)?;
        Ok(put)
    }
}
