//! The texts that went by while this device was on a branch that lost (design 8.4). It gets their
//! entries but has no key for them. Another device of this account or one of the writer may hand them
//! over in plain, and if none does, one line in the conversation says that some are missing.
use super::super::store::{TEXT_KIND, bytes, find, integer, uint};
use super::entries::{APP, DONE, MISSED, NOT_OPENED, WAITING, line, store_text};
use super::states::State;
use super::*;
use crate::account::InstallationId;
use crate::group::mls::Mark;
use crate::mailbox::wire::PlainRecord;
use crate::mls::payload::{ChatMessage, Content};
use std::collections::BTreeSet;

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
/// The text that an entry carries. Another device of this account gets any. One of somebody else gets
/// what this account wrote, if it may have the entry and that was not written `alone`, which an entry of a
/// branch that lost does not show. The answer does not tell why there is none.
pub(super) fn plain(g: &Group<'_>, to: DeviceId, hash: EntryHash) -> R<Carried> {
    if !g.now.allows(to) {
        return Ok(Carried::Unknown);
    }
    let own = to.peer == g.me.peer;
    let without = one(
        g.tx,
        "SELECT msg_id IS NULL FROM group_entry WHERE conversation=?1 AND hash=?2 AND kind=?3 AND state=?4",
        params![g.id.0.as_slice(), hash.0.as_slice(), APP, DONE],
        |r| r.get(0),
    )?;
    if own && without == Some(true) {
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
    let text = text.filter(|text| own || text.sender_peer == g.me.peer);
    if let Some(text) = text.as_ref().filter(|_| !own)
        && (texts::alone(g, text.sender_install, text.msg_id)?
            || serve::shown(g, &[hash], &[to])? != [[hash]])
    {
        return Ok(Carried::Unknown);
    }
    Ok(text.map_or(Carried::Unknown, Carried::Text))
}
/// Takes what `from` says is the text of an entry that did not open, `None` if it has none. Another
/// device of this account is believed. Somebody else can only give an own text, and only the one that
/// the entry says it carries. What cannot be it changes nothing. Returns the text if it is new.
pub(super) fn take(
    g: &Group<'_>,
    from: DeviceId,
    hash: EntryHash,
    record: Option<PlainRecord>,
    wall: u64,
) -> R<Option<MessageKey>> {
    let entry = one(
        g.tx,
        "SELECT seq,tag FROM group_entry WHERE conversation=?1 AND hash=?2 AND kind=?3 AND state IN (?4,?5)",
        params![
            g.id.0.as_slice(),
            hash.0.as_slice(),
            APP,
            NOT_OPENED,
            MISSED
        ],
        |r| Ok((uint(r, 0)?, r.get::<_, Option<Vec<u8>>>(1)?)),
    )?;
    // Whoever is leaving reads no more.
    let may = g.phase == GroupPhase::Member && g.now.allows(from);
    let Some((seq, tag)) = entry.filter(|_| may) else {
        return Ok(None);
    };
    let own = from.peer == g.me.peer;
    let Some(record) = record else {
        if own {
            write(
                g.tx,
                "UPDATE group_entry SET state=?2 WHERE seq=?1",
                params![integer(seq)?, DONE],
            )?;
        }
        return Ok(None);
    };
    let maker = DeviceId {
        installation: record.sender_install,
        peer: record.sender_peer,
    };
    let mark = Mark::text(maker, record.msg_id);
    let believed = own || maker.peer == from.peer && tag.as_deref() == Some(mark.tag());
    let fine = record.conversation == g.id && record.kind == TEXT_KIND && maker != g.me;
    if !fine || !believed {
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
/// The entries from before `oldest` go now. Whoever has a text that never opened here did not come in all
/// that time, so a line says that it is missing: one for all that go at once.
pub(super) fn tell_gone(g: &Group<'_>, oldest: u64, wall: u64) -> R<()> {
    let gone = rows(
        g.tx,
        "SELECT hash,tag FROM group_entry WHERE conversation=?1 AND kind=?2 AND state IN (?3,?4) AND tag IS NOT X'' AND recorded_at_ms<?5 ORDER BY seq",
        params![g.id.0.as_slice(), APP, WAITING, NOT_OPENED, integer(oldest)?],
        |r| Ok((bytes(r, 0)?, r.get::<_, Option<Vec<u8>>>(1)?)),
    )?;
    let me = g.now.people.get(&g.me.peer);
    let Some(me) = me.filter(|_| g.phase == GroupPhase::Member && !gone.is_empty()) else {
        return Ok(());
    };
    // Its text may be here, although no entry says so any more.
    let here: BTreeSet<_> = rows(
        g.tx,
        "SELECT sender_install,sender_peer,msg_id FROM message WHERE conversation=?1 AND kind=?2",
        params![g.id.0.as_slice(), TEXT_KIND],
        |r| {
            let maker = DeviceId {
                installation: InstallationId(bytes(r, 0)?),
                peer: PeerId(bytes(r, 1)?),
            };
            Ok(Mark::text(maker, MessageId(bytes(r, 2)?)).tag().to_vec())
        },
    )?
    .into_iter()
    .collect();
    let mut gone = gone.into_iter();
    let missing = gone.find(|(_, tag)| tag.as_ref().is_none_or(|tag| !here.contains(tag)));
    if let Some((hash, _)) = missing {
        line(g, GAP_LINE, g.me.peer, ChangeId(hash), &me.name, wall)?;
        g.changed()?;
    }
    Ok(())
}
