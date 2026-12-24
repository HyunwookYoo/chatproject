//! The texts that went by while this device was on a branch that lost (design 8.4). It gets their
//! entries but has no key for them. Another device of this account may hand them over in plain, and
//! if none does, one line in the conversation says that some are missing.
use super::super::store::{TEXT_KIND, bytes, find, integer, uint};
use super::entries::{APP, DONE, MISSED, line, store_text};
use super::states::State;
use super::*;
use crate::account::InstallationId;
use crate::mailbox::wire::PlainRecord;
use crate::mls::payload::{ChatMessage, Content};

/// `message.kind` of the line.
const GAP_LINE: u8 = 7;

/// A Welcome brought this device from the state `old` to `new`. It was out since the last state that
/// both branches went through, and may not have the keys of that one any more either. If the line for
/// an earlier time is not written yet, one line is for both.
pub(super) fn came_back(g: &Group<'_>, old: &State, new: &State) -> R<()> {
    // Nothing signs the new list, so it may also end with a Commit of the old one.
    let (_, before) = new.commits.split_last().ok_or_else(corrupt)?;
    let mut mine = old.commits.iter().rev();
    let common = mine.find(|commit| before.contains(commit));
    write(
        g.tx,
        "UPDATE group_chat SET out_from=iif(back_in IS NULL,?2,min(out_from,?2)),out_until=?3,back_in=?4 WHERE conversation=?1",
        params![
            g.id.0.as_slice(),
            integer(common.map_or(0, |commit| commit.0))?,
            integer(new.epoch)?,
            new.hash.0.as_slice()
        ],
    )?;
    // A read position is nothing to miss.
    write(
        g.tx,
        "UPDATE group_entry SET state=4 WHERE conversation=?1 AND kind=2 AND state=2 AND tag IS NOT X'' AND epoch>=(SELECT out_from FROM group_chat WHERE conversation=?1) AND epoch<?2",
        params![g.id.0.as_slice(), integer(new.epoch)?],
    )?;
    Ok(())
}
/// Whether this device was out when a text of this epoch was sealed.
pub(super) fn was_out(g: &Group<'_>, epoch: u64) -> R<bool> {
    let out = one(
        g.tx,
        "SELECT 1 FROM group_chat WHERE conversation=?1 AND ?2>=out_from AND ?2<out_until",
        params![g.id.0.as_slice(), integer(epoch)?],
        |_| Ok(()),
    )?;
    Ok(out.is_some())
}

/// The place in the log of the newest text that was missed, 0 if there is none.
pub(super) fn newest(g: &Group<'_>) -> R<u64> {
    let newest = one(
        g.tx,
        "SELECT coalesce(max(seq),0) FROM group_entry WHERE conversation=?1 AND state=4",
        params![g.id.0.as_slice()],
        |r| uint(r, 0),
    )?;
    Ok(newest.unwrap_or(0))
}
/// The first one after this place.
pub(super) fn next(g: &Group<'_>, after: u64) -> R<Option<(u64, EntryHash)>> {
    one(
        g.tx,
        "SELECT seq,hash FROM group_entry WHERE conversation=?1 AND state=4 AND seq>?2 ORDER BY seq LIMIT 1",
        params![g.id.0.as_slice(), integer(after)?],
        |r| Ok((uint(r, 0)?, EntryHash(bytes(r, 1)?))),
    )
}

/// What this device knows of the text in an `App`.
pub(crate) enum Carried {
    Text(PlainRecord),
    /// It opened the entry, and there is no text in it.
    NoText,
    Unknown,
}
/// The text that an entry carries, for another device of this account and nobody else.
pub(super) fn plain(g: &Group<'_>, to: DeviceId, hash: EntryHash) -> R<Carried> {
    if to.peer != g.me.peer || !g.now.allows(to) {
        return Ok(Carried::Unknown);
    }
    let without = one(
        g.tx,
        "SELECT msg_id IS NULL FROM group_entry WHERE conversation=?1 AND hash=?2 AND kind=?3 AND state=?4",
        params![g.id.0.as_slice(), hash.0.as_slice(), APP, DONE],
        |r| r.get(0),
    )?;
    if without == Some(true) {
        return Ok(Carried::NoText);
    }
    let text = one(
        g.tx,
        "SELECT m.sender_peer,m.sender_install,m.msg_id,m.lamport,m.prev_hash,m.sent_at_ms,m.body FROM group_entry e JOIN message m ON m.conversation=e.conversation AND m.sender_peer=e.maker_peer AND m.sender_install=e.maker_install AND m.msg_id=e.msg_id WHERE e.conversation=?1 AND e.hash=?2 AND m.kind=?3",
        params![g.id.0.as_slice(), hash.0.as_slice(), TEXT_KIND],
        |r| {
            Ok(PlainRecord {
                conversation: g.id,
                sender_peer: PeerId(bytes(r, 0)?),
                sender_install: InstallationId(bytes(r, 1)?),
                msg_id: MessageId(bytes(r, 2)?),
                lamport: uint(r, 3)?,
                prev_hash: bytes(r, 4)?,
                sent_at_ms: uint(r, 5)?,
                kind: TEXT_KIND,
                body: r.get(6)?,
            })
        },
    )?;
    Ok(text.map_or(Carried::Unknown, Carried::Text))
}
/// Takes what another device of this account says is the text of an entry, `None` if it has none. A
/// record that cannot be it changes nothing, and the entry stays missed. Returns the text if it is new.
pub(super) fn take(
    g: &Group<'_>,
    hash: EntryHash,
    record: Option<PlainRecord>,
    wall: u64,
) -> R<Option<MessageKey>> {
    let seq = one(
        g.tx,
        "SELECT seq FROM group_entry WHERE conversation=?1 AND hash=?2 AND state=?3",
        params![g.id.0.as_slice(), hash.0.as_slice(), MISSED],
        |r| uint(r, 0),
    )?;
    // Whoever is leaving reads no more.
    let Some(seq) = seq.filter(|_| g.phase == GroupPhase::Member) else {
        return Ok(None);
    };
    let Some(record) = record else {
        write(
            g.tx,
            "UPDATE group_entry SET state=?2 WHERE seq=?1",
            params![integer(seq)?, DONE],
        )?;
        return Ok(None);
    };
    let maker = DeviceId {
        installation: record.sender_install,
        peer: record.sender_peer,
    };
    let fine = record.conversation == g.id && record.kind == TEXT_KIND && maker != g.me;
    if !fine {
        return Ok(None);
    }
    let key = MessageKey {
        conversation: g.id,
        sender: maker.peer,
        installation: maker.installation,
        id: record.msg_id,
    };
    let message = ChatMessage {
        msg_id: record.msg_id,
        lamport: record.lamport,
        prev_hash: record.prev_hash,
        sent_at_ms: record.sent_at_ms,
        content: Content::Text {
            body: record.body.clone(),
        },
    };
    let stored = store_text(g, maker, &message, &record.body, hash, wall)?;
    // It may have been here before, sealed another time.
    if find(g.tx, key)?.is_some() {
        write(
            g.tx,
            "UPDATE group_entry SET state=?2,maker_peer=?3,maker_install=?4 WHERE seq=?1",
            params![
                integer(seq)?,
                DONE,
                maker.peer.0.as_slice(),
                maker.installation.0.as_slice()
            ],
        )?;
    }
    Ok(stored)
}

/// The Commit that brought this device back, if texts are missing since and no line says so.
pub(super) fn untold(g: &Group<'_>) -> R<Option<CommitHash>> {
    one(
        g.tx,
        "SELECT back_in FROM group_chat c WHERE conversation=?1 AND back_in IS NOT NULL AND EXISTS(SELECT 1 FROM group_entry e WHERE e.conversation=?1 AND e.state=4 AND e.epoch>=c.out_from AND e.epoch<c.out_until)",
        params![g.id.0.as_slice()],
        |r| bytes(r, 0).map(CommitHash),
    )
}
/// Since when the line waits for the texts.
pub(super) fn back_at(g: &Group<'_>) -> R<Option<u64>> {
    one(
        g.tx,
        "SELECT back_at_ms FROM group_chat WHERE conversation=?1 AND back_at_ms IS NOT NULL",
        params![g.id.0.as_slice()],
        |r| uint(r, 0),
    )
}
/// Begins that wait, or ends it when no text is missing any more: one that comes later has its own.
pub(super) fn wait(g: &Group<'_>, now: u64) -> R<()> {
    let missing = untold(g)?.is_some();
    write(
        g.tx,
        "UPDATE group_chat SET back_at_ms=iif(?3,?2,NULL) WHERE conversation=?1",
        params![g.id.0.as_slice(), integer(now)?, missing],
    )?;
    Ok(())
}
/// Writes that line. Its text is the name of this device's person, like that of the line at the start.
pub(super) fn tell(g: &Group<'_>, wall: u64) -> R<()> {
    let Some(back_in) = untold(g)? else {
        return Ok(());
    };
    if let Some(me) = g.now.people.get(&g.me.peer) {
        line(g, GAP_LINE, g.me.peer, ChangeId(back_in.0), &me.name, wall)?;
    }
    write(
        g.tx,
        "UPDATE group_chat SET back_in=NULL,back_at_ms=NULL WHERE conversation=?1",
        params![g.id.0.as_slice()],
    )?;
    g.changed()
}
