//! This device's own texts, and what the people in the group have read (M9 design 7.4, 9.1, 10).
//!
//! Everything a text still needs is in its rows, so a crash or a lost link leaves nothing behind
//! that a later turn does not find:
//!
//! | an own text | `message` | `group_text` |
//! |---|---|---|
//! | is written, and waits to be sealed | `outcome` 0 | `hash` NULL |
//! | is sealed, and only here | `outcome` 0 | `hash` and the state it was sealed in |
//! | is sent: another device has it (`entries::handed`) | `outcome` 1 | the same |
//! | its branch lost (`states::lost_texts`), or it is `LATE` | as it was | `hash` NULL |
//! | will not go any more (`cancel`) | `cancel_requested` 1 | no row |
//!
//! The first sealing decides who gets a text. While somebody is in who came after it was written
//! (`last_came`), it is not sealed again, as that one would get it too. Whoever was in and cannot open the
//! first entry gets the text from a device of this account (`missed::plain`).
//!
//! On the person's other devices it is one sent text, without a `group_text` row. How many have read
//! it is counted from `group_read`, which has one position for each time a person was in.
use super::super::mls_group::signer_of;
use super::super::mls_store::TEXT_LIMIT;
use super::super::store::{bytes, find, integer, invalid, notify_items, uint};
use super::entries::{self, DONE, JOINED_LINE, LAMPORT_LEAD};
use super::states::{self, State};
use super::*;
use crate::account::random_secret;
use crate::event::NotifyItem;
use crate::group::KEEP_BACK;
use crate::group::mls::{self, Mark};
use crate::mls::MAX_PAST_EPOCHS;
use crate::mls::payload::{ChatMessage, Content};

/// A text of this device that the others may not have been able to open when they got it: they keep no key
/// of a state that is further back than this from theirs (`states::trim`), which is this device's state
/// now. That holds only once it has met them, or it would seal the text at each stop on its way there.
const LATE: &str = "conversation=?1 AND sealed=1 AND EXISTS(SELECT 1 FROM group_entry e WHERE e.conversation=?1 AND e.hash=group_text.hash AND e.epoch<?5) AND EXISTS(SELECT 1 FROM message m WHERE m.conversation=?1 AND m.sender_peer=?2 AND m.sender_install=?3 AND m.msg_id=group_text.msg_id AND m.lamport>?4)";
/// The texts of this device that can be sealed now.
const DUE: &str = "group_text t JOIN message m ON m.conversation=t.conversation AND m.sender_peer=?2 AND m.sender_install=?3 AND m.msg_id=t.msg_id WHERE t.conversation=?1 AND t.hash IS NULL AND (t.sealed=0 OR m.lamport>?4)";
/// The place of the last line here that says that this person came, 0 if there is none: they were in
/// before this device.
pub(super) fn came(g: &Group<'_>, person: PeerId) -> R<u64> {
    let line = one(
        g.tx,
        "SELECT coalesce(max(lamport),0) FROM message WHERE conversation=?1 AND sender_peer=?2 AND sender_install=zeroblob(32) AND kind=?3",
        params![g.id.0.as_slice(), person.0.as_slice(), JOINED_LINE],
        |r| uint(r, 0),
    )?;
    Ok(line.unwrap_or(0))
}
/// The place of the last such line of anybody with a leaf. This device wrote what is above it before it
/// knew that all of them are in.
fn last_came(g: &Group<'_>, leaves: &[Leaf]) -> R<u64> {
    let people: BTreeSet<_> = leaves.iter().map(|leaf| leaf.device.peer).collect();
    let mut last = 0;
    for person in people {
        last = last.max(came(g, person)?);
    }
    Ok(last)
}
/// The first epoch that whoever is in this state still has keys of.
fn keys_from(state: &State) -> u64 {
    state.epoch.saturating_sub(MAX_PAST_EPOCHS as u64 + KEEP_BACK)
}

/// What this device seals next in a group.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Due {
    /// The first text that waits.
    Text,
    /// How far this person has read.
    Read,
}

fn own_key(g: &Group<'_>, id: MessageId) -> MessageKey {
    MessageKey {
        conversation: g.id,
        sender: g.me.peer,
        installation: g.me.installation,
        id,
    }
}

/// Writes a text of this device. The same one again changes nothing.
pub(super) fn write_text(
    g: &Group<'_>,
    id: MessageId,
    body: String,
    now: u64,
    wall: u64,
) -> R<MessageView> {
    let key = own_key(g, id);
    if let Some(before) = find(g.tx, key)? {
        return if before.body == body {
            Ok(before)
        } else {
            Err(CoreError::new(
                ErrorCode::MessageConflict,
                "message_id_conflict",
            ))
        };
    }
    if body.is_empty() {
        return Err(invalid());
    }
    if body.len() > TEXT_LIMIT {
        return Err(CoreError::new(
            ErrorCode::MessageTooLarge,
            "message_text_too_large",
        ));
    }
    // A person who is in may write before this device is: the text waits for its state.
    let member = match g.phase {
        GroupPhase::Member => true,
        GroupPhase::Joining => g.now.people.contains_key(&g.me.peer),
        GroupPhase::Leaving | GroupPhase::Left => false,
    };
    if !member {
        return Err(CoreError::new(ErrorCode::NotAvailable, "group_not_member"));
    }
    write(
        g.tx,
        "UPDATE conversation SET lamport_max=min(lamport_max,9223372036854775806)+1 WHERE id=?1",
        params![g.id.0.as_slice()],
    )?;
    write(
        g.tx,
        "INSERT INTO message SELECT ?1,?2,?3,?4,lamport_max,zeroblob(32),zeroblob(32),?5,?5,?6,1,0,NULL,NULL,1,0,NULL,NULL,X'',1 FROM conversation WHERE id=?1",
        params![
            g.id.0.as_slice(),
            g.me.peer.0.as_slice(),
            g.me.installation.0.as_slice(),
            id.0.as_slice(),
            integer(wall)?,
            body
        ],
    )?;
    write(
        g.tx,
        "INSERT INTO group_text VALUES(?1,?2,NULL,NULL,0,?3)",
        params![g.id.0.as_slice(), id.0.as_slice(), integer(now)?],
    )?;
    g.changed()?;
    find(g.tx, key)?.ok_or_else(corrupt)
}

/// Seals what is due in the current state and keeps the entry. `Busy`: somebody who has to go could
/// read it. That is judged here, where it is sealed, and nothing is.
pub(super) fn seal(
    g: &Group<'_>,
    due: Due,
    (push, met): (bool, bool),
    (now, wall): (u64, u64),
) -> R<GroupDbReply> {
    let nothing = GroupDbReply::Sealed {
        entry: None,
        more: false,
    };
    let Some(state) = states::current(g)?.filter(|_| may_seal(g)) else {
        return Ok(nothing);
    };
    let leaves = entries::leaves(g)?;
    let came = last_came(g, &leaves)?;
    if met {
        write(
            g.tx,
            &format!("UPDATE group_text SET hash=NULL,commit_hash=NULL WHERE {LATE}"),
            params![
                g.id.0.as_slice(),
                g.me.peer.0.as_slice(),
                g.me.installation.0.as_slice(),
                integer(came)?,
                integer(keys_from(&state))?
            ],
        )?;
    }
    let message = match due {
        Due::Text => next_text(g, came)?,
        Due::Read => next_read(g, wall)?,
    };
    let Some(message) = message else {
        return Ok(nothing);
    };
    if leaves.iter().any(|leaf| !g.now.allows(leaf.device)) {
        return Ok(GroupDbReply::Busy);
    }
    let mark = match due {
        Due::Text => Mark::text(g.me, message.msg_id),
        Due::Read => Mark::Read,
    };
    let entry = seal_app(g, &state, mark, &message.encode_padded()?, wall)?;
    let hash = Entry::hash(&entry);
    let sealed_in = state.hash.0.as_slice();
    match message.content {
        Content::GroupRead { lamport } => {
            write(
                g.tx,
                "UPDATE group_chat SET read_to=?2,read_in=?3,read_at_ms=?4 WHERE conversation=?1",
                params![
                    g.id.0.as_slice(),
                    integer(lamport)?,
                    sealed_in,
                    integer(now)?
                ],
            )?;
        }
        _ => {
            queue::add(g, &[hash], &queue::with_queue(g)?, wall)?;
            entries::carries(g, hash, g.me, message.msg_id)?;
            // The devices that a push told of the text need no other one when it is sealed again.
            let first = write(
                g.tx,
                "UPDATE group_text SET sealed=1 WHERE conversation=?1 AND msg_id=?2 AND sealed=0",
                params![g.id.0.as_slice(), message.msg_id.0.as_slice()],
            )?;
            if first > 0 && push {
                super::push::wait_for(g, message.msg_id, wall)?;
            }
            write(
                g.tx,
                "UPDATE group_text SET hash=?3,commit_hash=?4,sealed=1 WHERE conversation=?1 AND msg_id=?2",
                params![
                    g.id.0.as_slice(),
                    message.msg_id.0.as_slice(),
                    hash.0.as_slice(),
                    sealed_in
                ],
            )?;
        }
    }
    let more = due == Due::Text && next_text(g, came)?.is_some();
    Ok(GroupDbReply::Sealed {
        entry: Some(hash),
        more,
    })
}
/// The others have got this entry. If it is not `LATE` by now they can open it, and it never will be.
pub(super) fn landed(g: &Group<'_>, hash: EntryHash) -> R<()> {
    let Some(state) = states::current(g)? else {
        return Ok(());
    };
    write(
        g.tx,
        "UPDATE group_text SET sealed=2 WHERE conversation=?1 AND hash=?2 AND sealed=1 AND EXISTS(SELECT 1 FROM group_entry e WHERE e.conversation=?1 AND e.hash=?2 AND e.epoch>=?3)",
        params![g.id.0.as_slice(), hash.0.as_slice(), integer(keys_from(&state))?],
    )?;
    Ok(())
}
fn may_seal(g: &Group<'_>) -> bool {
    g.phase == GroupPhase::Member && g.now.allows(g.me)
}
/// Seals bytes in the current state and keeps them as an entry of this device.
pub(super) fn seal_app(
    g: &Group<'_>,
    state: &State,
    mark: Mark,
    plaintext: &[u8],
    wall: u64,
) -> R<Vec<u8>> {
    let provider = states::open(g, state)?;
    let (signer, _) = signer_of(g.local);
    let ciphertext = mls::seal(&provider, &signer, g.id, mark, plaintext)?;
    g.flush(&provider)?;
    let epoch = state.epoch;
    let entry = Entry::App { epoch, ciphertext }.encode();
    entries::keep(g, &entry, DONE, Some(g.me), wall)?;
    Ok(entry)
}

/// `came`: see `last_came`.
fn next_text(g: &Group<'_>, came: u64) -> R<Option<ChatMessage>> {
    one(
        g.tx,
        &format!(
            "SELECT m.msg_id,m.lamport,m.sent_at_ms,m.body FROM {DUE} ORDER BY m.lamport LIMIT 1"
        ),
        params![
            g.id.0.as_slice(),
            g.me.peer.0.as_slice(),
            g.me.installation.0.as_slice(),
            integer(came)?
        ],
        |r| {
            Ok(ChatMessage {
                msg_id: MessageId(bytes(r, 0)?),
                lamport: uint(r, 1)?,
                prev_hash: [0; 32],
                sent_at_ms: uint(r, 2)?,
                content: Content::Text { body: r.get(3)? },
            })
        },
    )
}
/// How far this person has read, if the others were not told that yet and may be.
fn untold_read(g: &Group<'_>) -> R<Option<(u64, u64)>> {
    one(
        g.tx,
        "SELECT r.lamport,c.read_at_ms FROM group_chat c JOIN group_read r ON r.conversation=c.conversation AND r.person=?2 WHERE c.conversation=?1 AND r.lamport>c.read_to AND (SELECT share_read FROM service_local WHERE id=1) ORDER BY r.lamport DESC LIMIT 1",
        params![g.id.0.as_slice(), g.me.peer.0.as_slice()],
        |r| Ok((uint(r, 0)?, uint(r, 1)?)),
    )
}
fn next_read(g: &Group<'_>, wall: u64) -> R<Option<ChatMessage>> {
    let Some((lamport, _)) = untold_read(g)? else {
        return Ok(None);
    };
    let random = random_secret()?;
    let id = random.as_bytes().first_chunk().copied();
    Ok(Some(ChatMessage {
        msg_id: MessageId(id.ok_or_else(corrupt)?),
        lamport: 0,
        prev_hash: [0; 32],
        sent_at_ms: wall,
        content: Content::GroupRead { lamport },
    }))
}

/// What waits to be sealed, and what this device could not open. All of it is empty while this device
/// can do nothing about it.
#[derive(Clone, Default)]
pub struct Waiting {
    /// When the oldest text was written that can be sealed (scheduler time).
    pub text_since: Option<u64>,
    /// There is one that has to be sealed again (`LATE`) as soon as this device has met the others.
    pub late: bool,
    /// When the last read position was sealed (scheduler time), if there is a newer one.
    pub read_after: Option<u64>,
    /// The place in the log of the newest entry with a text that no state here opens, 0 if there is
    /// none.
    pub unopened: u64,
}
/// `leaves` are the current state's.
pub(super) fn waiting(g: &Group<'_>, leaves: &[Leaf]) -> R<Waiting> {
    let Some(state) = states::current(g)?.filter(|_| may_seal(g)) else {
        return Ok(Waiting::default());
    };
    let id = params![g.id.0.as_slice()];
    let came = integer(last_came(g, leaves)?)?;
    let late = one(
        g.tx,
        &format!("SELECT 1 FROM group_text WHERE {LATE} LIMIT 1"),
        params![
            g.id.0.as_slice(),
            g.me.peer.0.as_slice(),
            g.me.installation.0.as_slice(),
            came,
            integer(keys_from(&state))?
        ],
        |_| Ok(()),
    )?;
    let since = one(
        g.tx,
        &format!("SELECT min(t.written_at_ms) FROM {DUE}"),
        params![
            g.id.0.as_slice(),
            g.me.peer.0.as_slice(),
            g.me.installation.0.as_slice(),
            came
        ],
        |r| Ok(r.get::<_, Option<i64>>(0)?.map(i64::unsigned_abs)),
    )?;
    let newest = one(
        g.tx,
        &format!("SELECT seq FROM group_entry WHERE {UNOPENED} ORDER BY seq DESC LIMIT 1"),
        id,
        |r| uint(r, 0),
    )?;
    Ok(Waiting {
        text_since: since.flatten(),
        late: late.is_some(),
        read_after: untold_read(g)?.map(|read| read.1),
        unopened: newest.unwrap_or(0).max(missed::newest(g)?),
    })
}
/// Entries whose text every member's device is asked for. One that says it is a read position is not
/// among them: whoever changed what an entry says made another entry, which its maker does not know.
const UNOPENED: &str = "conversation=?1 AND state=2 AND kind=2 AND tag IS NOT X''";
/// The first of them after this place and up to that one, or `any`, each as likely as the others. A
/// device of somebody else is asked for the missed ones here too, and an own one by `missed::next`.
pub(super) fn next_unopened(
    g: &Group<'_>,
    from: DeviceId,
    after: u64,
    to: u64,
    any: bool,
) -> R<Option<(u64, EntryHash)>> {
    let order = if any { "random()" } else { "seq" };
    one(
        g.tx,
        &format!(
            "SELECT seq,hash FROM (SELECT seq,hash FROM group_entry WHERE {UNOPENED} UNION ALL SELECT seq,hash FROM group_entry WHERE ?4 AND conversation=?1 AND state=4) WHERE seq>?2 AND seq<=?3 ORDER BY {order} LIMIT 1"
        ),
        params![
            g.id.0.as_slice(),
            integer(after)?,
            integer(to)?,
            from.peer != g.me.peer
        ],
        |r| Ok((uint(r, 0)?, EntryHash(bytes(r, 1)?))),
    )
}

// Reads

/// The person has seen everything up to `lamport` on this device. The others hear of it later, if the
/// person shares that. Returns the notification as it is now, if that changed.
pub(super) fn read(g: &Group<'_>, lamport: u64) -> R<Vec<NotifyItem>> {
    let lamport = lamport.min(i64::MAX as u64);
    let changed = see(g, lamport)?;
    let seen = one(
        g.tx,
        "SELECT max(lamport) FROM message WHERE conversation=?1 AND kind=1 AND outgoing=0 AND lamport<=?2 AND (SELECT share_read FROM service_local WHERE id=1)",
        params![g.id.0.as_slice(), integer(lamport)?],
        |r| Ok(r.get::<_, Option<i64>>(0)?.map(i64::unsigned_abs)),
    )?;
    if let Some(seen) = seen.flatten().filter(|_| g.phase == GroupPhase::Member) {
        raise(g, g.me.peer, seen)?;
    }
    if !changed {
        return Ok(Vec::new());
    }
    notify_items(g.tx, &g.local.contacts, &[], &[g.id])
}
/// Nothing up to `lamport` is unread any more. Whether the notification has to follow that.
fn see(g: &Group<'_>, lamport: u64) -> R<bool> {
    let seen = write(
        g.tx,
        "UPDATE message SET seen_local=1 WHERE conversation=?1 AND outgoing=0 AND seen_local=0 AND lamport<=?2",
        params![g.id.0.as_slice(), integer(lamport)?],
    )?;
    if seen > 0 {
        write(
            g.tx,
            "UPDATE conversation SET unread=unread-?2 WHERE id=?1",
            params![g.id.0.as_slice(), seen as i64],
        )?;
        g.changed()?;
    }
    let ended = super::super::push_store::read_up(g.tx, g.id)?;
    Ok(seen > 0 || ended)
}
/// A person's position never goes back. Whether it went on.
fn raise(g: &Group<'_>, person: PeerId, lamport: u64) -> R<bool> {
    let raised = write(
        g.tx,
        "INSERT INTO group_read SELECT ?1,?2,coalesce(max(since),0),max(?3,coalesce(max(since),0)) FROM group_read WHERE conversation=?1 AND person=?2 ON CONFLICT DO UPDATE SET lamport=excluded.lamport WHERE excluded.lamport>lamport",
        params![g.id.0.as_slice(), person.0.as_slice(), integer(lamport)?],
    )?;
    Ok(raised > 0)
}
/// This person, or all, have read nothing that is newer than the newest message here.
pub(super) fn end_reads(tx: &Transaction<'_>, group: GroupId, person: Option<PeerId>) -> R<()> {
    write(
        tx,
        "UPDATE group_read SET lamport=min(lamport,max(since,(SELECT lamport_max FROM conversation WHERE id=?1))) WHERE conversation=?1 AND person=coalesce(?2,person)",
        params![
            group.0.as_slice(),
            person.as_ref().map(|person| person.0.as_slice())
        ],
    )?;
    Ok(())
}
/// After a change: the reads of whoever went end, and whoever came reads what comes from now on.
/// This person's own position stays one: it is told to the others, who would take a new one for a read.
pub(super) fn follow_people(g: &Group<'_>, before: &Roster) -> R<()> {
    let went = |person: &&PeerId| !g.now.people.contains_key(person);
    for person in before.people.keys().filter(went) {
        end_reads(g.tx, g.id, Some(*person))?;
    }
    let came = |person: &&PeerId| **person != g.me.peer && !before.people.contains_key(person);
    for person in g.now.people.keys().filter(came) {
        write(
            g.tx,
            "INSERT INTO group_read SELECT id,?2,lamport_max,lamport_max FROM conversation WHERE id=?1 ON CONFLICT DO NOTHING",
            params![g.id.0.as_slice(), person.0.as_slice()],
        )?;
    }
    Ok(())
}
/// `maker` says how far its person has read. Whether that was another device of this account and the
/// notification has to follow: what is read there is read here, and the others were told.
pub(super) fn take_read(g: &Group<'_>, maker: DeviceId, lamport: u64) -> R<bool> {
    if g.phase != GroupPhase::Member || !g.now.allows(maker) {
        return Ok(false);
    }
    let here = entries::newest_lamport(g)?;
    let most = here.saturating_add(LAMPORT_LEAD).min(i64::MAX as u64);
    let lamport = lamport.min(most);
    if raise(g, maker.peer, lamport)? {
        g.changed()?;
    }
    if maker.peer != g.me.peer {
        return Ok(false);
    }
    write(
        g.tx,
        "UPDATE group_chat SET read_in=NULL,read_to=?2 WHERE conversation=?1 AND read_to<=?2",
        params![g.id.0.as_slice(), integer(lamport)?],
    )?;
    if lamport > here {
        write(
            g.tx,
            "UPDATE group_chat SET ahead_from=iif(ahead_to>=?2,ahead_from,?2),ahead_to=max(ahead_to,?3) WHERE conversation=?1",
            params![g.id.0.as_slice(), integer(here)?, integer(lamport)?],
        )?;
    }
    see(g, lamport)
}
/// Whether the person read texts on another device that are not known to have come here.
pub(super) fn is_read_ahead(tx: &Transaction<'_>, group: GroupId) -> R<bool> {
    let ahead = one(
        tx,
        "SELECT ahead_from<ahead_to FROM group_chat WHERE conversation=?1",
        params![group.0.as_slice()],
        |r| r.get(0),
    )?;
    Ok(ahead.unwrap_or(false))
}
/// A device gave everything it has. What was read elsewhere is here now, or never comes: it is from before
/// this device's time. A text that comes later was not read, whatever lamport it has.
pub(super) fn end_read_ahead(tx: &Transaction<'_>, group: GroupId) -> R<()> {
    if is_read_ahead(tx, group)? {
        write(
            tx,
            "UPDATE group_chat SET ahead_from=ahead_to WHERE conversation=?1",
            params![group.0.as_slice()],
        )?;
    }
    Ok(())
}
/// Whether the person read a text on another device before it came here. A text that is older than what
/// was here then is new to that device too, if it was not there yet: somebody wrote it offline.
pub(super) fn read_elsewhere(g: &Group<'_>, lamport: i64) -> R<bool> {
    let read = one(
        g.tx,
        "SELECT ?2>ahead_from AND ?2<=ahead_to FROM group_chat WHERE conversation=?1",
        params![g.id.0.as_slice(), lamport],
        |r| r.get(0),
    )?;
    Ok(read.unwrap_or(false))
}
/// The state that this device told its position in is on a branch it left: it tells the last one again.
pub(super) fn lost_read(g: &Group<'_>, state: CommitHash) -> R<()> {
    write(
        g.tx,
        "UPDATE group_chat SET read_to=0,read_in=NULL WHERE conversation=?1 AND read_in=?2",
        params![g.id.0.as_slice(), state.0.as_slice()],
    )?;
    Ok(())
}

/// This device's texts that nobody else has will not go any more, or while the person is `leaving`
/// those that are not sealed yet. No text of the group is notified from now on.
pub(super) fn cancel(tx: &Transaction<'_>, group: GroupId, leaving: bool) -> R<()> {
    write(
        tx,
        "UPDATE message SET cancel_requested=1 WHERE conversation=?1 AND kind=1 AND outgoing=1 AND outcome=0 AND (NOT ?2 OR msg_id IN (SELECT msg_id FROM group_text WHERE conversation=?1 AND hash IS NULL))",
        params![group.0.as_slice(), leaving],
    )?;
    write(
        tx,
        "DELETE FROM group_text WHERE conversation=?1 AND msg_id IN (SELECT msg_id FROM message WHERE conversation=?1 AND outgoing=1 AND cancel_requested=1)",
        params![group.0.as_slice()],
    )?;
    write(
        tx,
        "DELETE FROM mailbox_notify WHERE conversation=?1",
        params![group.0.as_slice()],
    )?;
    Ok(())
}
