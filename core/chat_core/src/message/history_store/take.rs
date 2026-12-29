//! The taking side. The wire format has checked how long things are. What is wrong beyond that is left
//! out and counted, because a page that fails would be asked for again and again.
use super::super::group_store::{entries, invite, join, one, rows as rows_of, write};
use super::super::mailbox_store::{mark_notify, stop_waiting};
use super::super::mls_store::TEXT_LIMIT;
use super::super::store::{
    ANSWER_KIND, INVITE_KIND, TEXT_KIND, bump, bytes, conversation_id, ensure_conversation, find,
    integer, invalid, uint,
};
use super::super::types::{ConversationId, MessageId, MessageKey};
use super::{Here, HistoryDbReply, R, TakeRow};
use crate::account::{InstallationId, PeerId};
use crate::history::wire::{put_at, take_at};
use crate::history::{
    GIVE_DAYS_MS, HeadOf, HistoryAt, HistoryEnd, HistoryHead, HistoryId, HistoryItem, HistoryPage,
    HistoryText,
};
use minicbor::{Decoder, Encoder};
use rusqlite::params;
use std::collections::BTreeMap;

/// `history_take.state`.
pub(crate) const OFFERED: u8 = 0;
pub(crate) const RUNNING: u8 = 1;
pub(crate) const DONE: u8 = 2;
pub(crate) const STOPPED: u8 = 3;
pub(crate) const FULL: u8 = 4;
/// `message.kind` of the line over what a device cannot see of a group. It is no text of anybody.
const START_KIND: u8 = 8;

/// The same offer again changes nothing about how far this device is. It goes on if it was full, and
/// says once more how it ended if it is over.
pub(super) fn offered(
    here: &Here<'_>,
    from: InstallationId,
    id: HistoryId,
    texts: u64,
    now: u64,
) -> R<HistoryDbReply> {
    let (total, now) = (integer(texts)?, integer(now)?);
    let known = rows(here)?
        .into_iter()
        .find(|row| row.from == from && row.id == id);
    match known.map(|row| row.state) {
        Some(DONE | STOPPED) => write(
            here.tx,
            "UPDATE history_take SET told=0 WHERE installation=?1",
            params![from.0.as_slice()],
        )?,
        Some(state) => write(
            here.tx,
            "UPDATE history_take SET state=?2,total=?3,heard_at_ms=?4 WHERE installation=?1",
            params![
                from.0.as_slice(),
                if state == FULL { RUNNING } else { state },
                total,
                now
            ],
        )?,
        None => {
            forget(here, from)?;
            write(
                here.tx,
                "INSERT OR REPLACE INTO history_take VALUES(?1,?2,?3,?4,?4,?5,?6,0,0,0,NULL)",
                params![
                    from.0.as_slice(),
                    id.0.as_slice(),
                    OFFERED,
                    now,
                    encoded(&HistoryAt::Heads { after: None }),
                    total
                ],
            )?
        }
    };
    Ok(HistoryDbReply::Done)
}

/// A page whose `next` is not after the place it is for is `InvalidMessage`, and nothing of it is kept:
/// it would be asked for without an end.
pub(super) fn take(
    here: &Here<'_>,
    from: InstallationId,
    id: HistoryId,
    page: HistoryPage,
    now: u64,
) -> R<HistoryDbReply> {
    let goes_on =
        |row: &TakeRow| row.from == from && row.id == id && matches!(row.state, OFFERED | RUNNING);
    let Some(row) = rows(here)?.into_iter().find(goes_on) else {
        return Ok(HistoryDbReply::Gone);
    };
    if let (Some(at), Some(next)) = (&row.at, &page.next)
        && !is_after(next, at)
    {
        return Err(invalid());
    }
    let mut taking = Taking {
        here,
        from,
        now,
        most: BTreeMap::new(),
        changed: Vec::new(),
        alerts: false,
    };
    let (mut got, mut lost) = (0, page.failed);
    for item in &page.items {
        let kept = match item {
            HistoryItem::Head(head) => taking.head(head)?,
            HistoryItem::Text(text) => {
                got += 1;
                taking.text(text)?
            }
        };
        lost = lost.saturating_add((!kept).into());
    }
    let Taking {
        mut changed,
        alerts,
        ..
    } = taking;
    bump(here.tx)?;
    let in_heads = |at: &Option<HistoryAt>| matches!(at, Some(HistoryAt::Heads { .. }));
    let over = page.next.is_none();
    if over || (in_heads(&row.at) && !in_heads(&page.next)) {
        changed.extend(sort(here)?);
    }
    write(
        here.tx,
        "UPDATE history_take SET state=?2,at=?3,got=got+?4,lost=min(lost+?5,?6),heard_at_ms=?7,told=0,ended_at_ms=?8 WHERE installation=?1",
        params![
            from.0.as_slice(),
            if over { DONE } else { RUNNING },
            page.next.as_ref().map(encoded),
            got,
            lost,
            u32::MAX,
            integer(now)?,
            over.then_some(integer(now)?)
        ],
    )?;
    if over {
        join_starts(here, from)?;
        changed.extend(move_starts(here)?);
        forget(here, from)?;
    }
    changed.sort();
    changed.dedup();
    Ok(HistoryDbReply::Took {
        next: page.next,
        changed,
        alerts,
    })
}

/// Only `take` knows that a hand-over is done.
pub(super) fn end(
    here: &Here<'_>,
    from: InstallationId,
    end: HistoryEnd,
    now: u64,
) -> R<HistoryDbReply> {
    let (state, ended) = match end {
        HistoryEnd::Done => return Err(invalid()),
        HistoryEnd::Stopped => (STOPPED, Some(integer(now)?)),
        HistoryEnd::Full => (FULL, None),
    };
    let was_open = write(
        here.tx,
        "UPDATE history_take SET state=?2,ended_at_ms=?3,told=0 WHERE installation=?1 AND state IN (0,1,4)",
        params![from.0.as_slice(), state, ended],
    )?;
    if was_open == 0 {
        return Ok(HistoryDbReply::Gone);
    }
    if state == STOPPED {
        // `entries::start` still goes by what it said of the lines.
        write(
            here.tx,
            "DELETE FROM history_head WHERE installation=?1",
            params![from.0.as_slice()],
        )?;
    }
    Ok(HistoryDbReply::Done)
}

pub(super) fn expire(here: &Here<'_>, now: u64) -> R<()> {
    write(
        here.tx,
        "UPDATE history_take SET heard_at_ms=?1 WHERE state IN (0,1,4) AND heard_at_ms>?1",
        params![integer(now)?],
    )?;
    for row in rows(here)? {
        if row.heard_at_ms.saturating_add(GIVE_DAYS_MS) < now {
            // Nothing happens to one that is over.
            end(here, row.from, HistoryEnd::Stopped, now)?;
        }
    }
    Ok(())
}

pub(super) fn told(here: &Here<'_>, from: InstallationId, id: HistoryId) -> R<HistoryDbReply> {
    let ended = write(
        here.tx,
        "UPDATE history_take SET told=1 WHERE installation=?1 AND id=?2 AND state IN (2,3,4)",
        params![from.0.as_slice(), id.0.as_slice()],
    )?;
    Ok(match ended {
        0 => HistoryDbReply::Gone,
        _ => HistoryDbReply::Done,
    })
}

pub(super) fn rows(here: &Here<'_>) -> R<Vec<TakeRow>> {
    rows_of(
        here.tx,
        "SELECT installation,id,state,started_at_ms,heard_at_ms,at,total,got,lost,told,ended_at_ms FROM history_take ORDER BY started_at_ms,installation",
        [],
        |r| {
            let at = r.get::<_, Option<Vec<u8>>>(5)?;
            let at = at.map(|at| take_at(&mut Decoder::new(&at))).transpose();
            Ok(TakeRow {
                from: InstallationId(bytes(r, 0)?),
                id: HistoryId(bytes(r, 1)?),
                state: r.get(2)?,
                started_at_ms: uint(r, 3)?,
                heard_at_ms: uint(r, 4)?,
                at: at.map_err(|_| rusqlite::Error::InvalidQuery)?,
                total: uint(r, 6)?,
                got: uint(r, 7)?,
                lost: r.get(8)?,
                told: r.get(9)?,
                ended_at_ms: r.get::<_, Option<i64>>(10)?.map(i64::unsigned_abs),
            })
        },
    )
}

fn encoded(at: &HistoryAt) -> Vec<u8> {
    let mut e = Encoder::new(Vec::new());
    put_at(&mut e, at);
    e.into_writer()
}
/// Whether a hand-over can go on from `at` to `next`, in the order of `HistoryAt`: the heads rise, the
/// texts fall and the rowids of the last step rise. The database can hold no place above `i64::MAX`.
fn is_after(next: &HistoryAt, at: &HistoryAt) -> bool {
    use HistoryAt::{Heads, Last, Texts};
    let holds = match next {
        Heads { .. } | Texts { before: None } => true,
        Texts {
            before: Some((sent_at, row)),
        } => integer(*sent_at).is_ok() && integer(*row).is_ok(),
        Last { after } => integer(*after).is_ok(),
    };
    holds
        && match (at, next) {
            (Heads { after: at }, Heads { after: next }) => next > at,
            (Texts { before: at }, Texts { before: next }) => {
                next.is_some_and(|next| at.is_none_or(|at| next < at))
            }
            (Last { after: at }, Last { after: next }) => next > at,
            (Heads { .. }, _) | (Texts { .. }, Last { .. }) => true,
            (Texts { .. } | Last { .. }, _) => false,
        }
}
/// What `from` said until its hand-over was done.
fn forget(here: &Here<'_>, from: InstallationId) -> R<()> {
    for sql in [
        "DELETE FROM history_head WHERE installation=?1",
        "DELETE FROM history_start WHERE from_install=?1",
    ] {
        write(here.tx, sql, params![from.0.as_slice()])?;
    }
    Ok(())
}
/// What `from` said of its lines counts from now on, together with what counted before and the line that
/// is here. A line is nowhere if one says so: min() with a NULL is NULL. The line of the first stay goes
/// above all that came. A device that came in later has the line of a return at the top too, so there
/// the place furthest down is the one over the gap.
fn join_starts(here: &Here<'_>, from: InstallationId) -> R<()> {
    let me = here.me.peer;
    let said = rows_of(
        here.tx,
        "SELECT conversation,line,min(giver,before,own),max(giver,before,own) FROM (
             SELECT s.conversation,s.line,s.lamport giver,iif(c.line IS NULL,s.lamport,c.lamport) before,coalesce(m.lamport,s.lamport) own
             FROM history_start s
             LEFT JOIN history_start c ON c.conversation=s.conversation AND c.line=s.line AND c.from_install=zeroblob(32)
             LEFT JOIN message m ON m.conversation=s.conversation AND m.sender_peer=?2 AND m.sender_install=zeroblob(32) AND m.msg_id=s.line AND m.kind=?3
             WHERE s.from_install=?1)",
        params![from.0.as_slice(), me.0.as_slice(), START_KIND],
        |r| {
            let places: [Option<i64>; 2] = [r.get(2)?, r.get(3)?];
            Ok((ConversationId(bytes(r, 0)?), MessageId(bytes(r, 1)?), places))
        },
    )?;
    for (group, line, [top, bottom]) in said {
        let lower = top != bottom && entries::is_return(here.tx, group, me, line)?;
        write(
            here.tx,
            "INSERT OR REPLACE INTO history_start VALUES(?1,?2,zeroblob(32),?3)",
            params![
                group.0.as_slice(),
                line.0.as_slice(),
                if lower { bottom } else { top }
            ],
        )?;
    }
    Ok(())
}
/// Moves the lines over what this device sees of its groups to where the history says, or hides them as
/// an answer to an invite is: a row that is deleted would give its rowid to another one. One whose place
/// is taken stays where it is. Returns the conversations that changed.
fn move_starts(here: &Here<'_>) -> R<Vec<ConversationId>> {
    rows_of(
        here.tx,
        "UPDATE OR IGNORE message SET lamport=coalesce(min(s.lamport,c.lamport_max),message.lamport),kind=iif(s.lamport IS NULL,?3,?2)
         FROM history_start s JOIN conversation c ON c.id=s.conversation
         WHERE s.from_install=zeroblob(32) AND message.conversation=s.conversation AND message.sender_peer=?1 AND message.sender_install=zeroblob(32) AND message.msg_id=s.line
             AND message.kind=?2 AND message.lamport IS NOT min(s.lamport,c.lamport_max)
         RETURNING conversation",
        params![here.me.peer.0.as_slice(), START_KIND, ANSWER_KIND],
        |r| bytes(r, 0).map(ConversationId),
    )
}
/// Puts the conversation list in the order of the last texts, of which some may be still to come.
/// Returns the conversations if the order was another one: each has a new place then.
fn sort(here: &Here<'_>) -> R<Vec<ConversationId>> {
    let places = rows_of(
        here.tx,
        "SELECT c.change_revision,c.id FROM conversation c ORDER BY max(
             coalesce((SELECT m.sent_at_ms FROM message m WHERE m.conversation=c.id AND m.kind NOT IN (?1,?2) ORDER BY m.lamport DESC,m.sender_install DESC,m.msg_id DESC LIMIT 1),0),
             coalesce((SELECT max(h.last_at_ms) FROM history_head h WHERE h.conversation=c.id),0)
         ),c.change_revision,c.id",
        params![START_KIND, ANSWER_KIND],
        |r| Ok((uint(r, 0)?, ConversationId(bytes(r, 1)?))),
    )?;
    if places.is_sorted() {
        return Ok(Vec::new());
    }
    for (_, id) in &places {
        let revision = integer(bump(here.tx)?)?;
        write(
            here.tx,
            "UPDATE conversation SET change_revision=?2 WHERE id=?1",
            params![id.0.as_slice(), revision],
        )?;
    }
    Ok(places.into_iter().map(|(_, id)| id).collect())
}

/// Whose a conversation is.
enum With {
    Peer(PeerId),
    Group,
}

/// The items of one page on their way into the database. `head` and `text` say whether the item is
/// here now.
struct Taking<'a> {
    here: &'a Here<'a>,
    from: InstallationId,
    now: u64,
    /// See `most`.
    most: BTreeMap<ConversationId, u64>,
    changed: Vec<ConversationId>,
    alerts: bool,
}
impl Taking<'_> {
    fn is_direct(&self, id: ConversationId, peer: PeerId) -> bool {
        // An `Err` is this account itself.
        conversation_id(self.here.me.peer, peer).is_ok_and(|direct| direct == id)
    }
    fn with(&self, id: ConversationId) -> R<Option<With>> {
        let peer = one(
            self.here.tx,
            "SELECT peer FROM conversation WHERE id=?1",
            params![id.0.as_slice()],
            |r| match r.get_ref(0)? {
                rusqlite::types::ValueRef::Null => Ok(With::Group),
                _ => bytes(r, 0).map(|peer| With::Peer(PeerId(peer))),
            },
        )?;
        Ok(peer)
    }

    /// The furthest place that a head or a text of a 1:1 conversation may name, as for a text that
    /// comes from its sender. Above the last place there is, nobody could write any more. It is the same
    /// for the whole page: each item would move it on.
    fn most(&mut self, id: ConversationId) -> R<u64> {
        if let Some(most) = self.most.get(&id) {
            return Ok(*most);
        }
        let newest = one(
            self.here.tx,
            "SELECT lamport_max FROM conversation WHERE id=?1",
            params![id.0.as_slice()],
            |r| uint(r, 0),
        )?;
        let most = newest.unwrap_or(0).saturating_add(entries::LAMPORT_LEAD);
        let most = most.min(i64::MAX as u64);
        self.most.insert(id, most);
        Ok(most)
    }

    /// A head that names a place too far away counts as wrong, but only that number is left out:
    /// without the head all texts of a group would be lost.
    fn head(&mut self, head: &HistoryHead) -> R<bool> {
        let (tx, id) = (self.here.tx, head.conversation);
        let Ok(last_at_ms) = integer(head.last_at_ms) else {
            return Ok(false);
        };
        let far = head.lamport_max > self.most(id)?;
        let lamport_max = if far { 0 } else { integer(head.lamport_max)? };
        let mut new_starts = Vec::new();
        let shows = match &head.of {
            HeadOf::Direct { peer } => {
                if !self.is_direct(id, *peer) {
                    return Ok(false);
                }
                let known = matches!(self.with(id)?, Some(With::Peer(_)));
                ensure_conversation(tx, id, *peer)?;
                !known
            }
            HeadOf::Group {
                title,
                members,
                names,
                starts,
                ..
            } => {
                let starts: Result<Vec<_>, _> = starts
                    .iter()
                    .map(|line| {
                        line.lamport
                            .map(integer)
                            .transpose()
                            .map(|at| (line.id, at))
                    })
                    .collect();
                let Ok(starts) = starts else {
                    return Ok(false);
                };
                if !join::can_be_group(tx, self.here.local, id)? {
                    return Ok(false);
                }
                let never_in = join::was_in(tx, id, title, *members, self.now)?;
                let mut shows = never_in;
                for (person, name) in names {
                    let new = write(
                        tx,
                        "INSERT OR IGNORE INTO group_name VALUES(?1,?2,?3)",
                        params![id.0.as_slice(), person.0.as_slice(), name],
                    )?;
                    shows |= new > 0;
                }
                for (line, lamport) in starts {
                    write(
                        tx,
                        "INSERT OR REPLACE INTO history_start VALUES(?1,?2,?3,?4)",
                        params![
                            id.0.as_slice(),
                            line.0.as_slice(),
                            self.from.0.as_slice(),
                            lamport
                        ],
                    )?;
                    if let Some(at) = lamport.filter(|_| never_in) {
                        let me = names.iter().find(|name| name.0 == self.here.me.peer);
                        new_starts.push((line, at, me.map_or("-", |me| &me.1)));
                    }
                }
                shows
            }
        };
        // This giver says of each text whether it was read, so what another device said before is not
        // needed for them. What it says from now on is.
        write(
            tx,
            "UPDATE group_chat SET ahead_from=ahead_to WHERE conversation=?1 AND NOT EXISTS(SELECT 1 FROM history_head WHERE conversation=?1 AND installation=?2)",
            params![id.0.as_slice(), self.from.0.as_slice()],
        )?;
        // A text that is written here now goes below all that is still to come.
        write(
            tx,
            "UPDATE conversation SET lamport_max=max(lamport_max,?2) WHERE id=?1",
            params![id.0.as_slice(), lamport_max],
        )?;
        write(
            tx,
            "INSERT OR REPLACE INTO history_head VALUES(?1,?2,?3)",
            params![self.from.0.as_slice(), id.0.as_slice(), last_at_ms],
        )?;
        for (line, at, name) in new_starts {
            entries::put_start(tx, id, (self.here.me.peer, name), &line.0, at, self.now)?;
        }
        if shows {
            self.changed.push(id);
        }
        Ok(!far)
    }

    /// Nothing is made of a text but its rows: no receipt, no log entry and no delivery. One that is
    /// here stays as it is, and a line goes further down if the giver has it there: without the older
    /// texts this device put it too far up.
    fn text(&mut self, text: &HistoryText) -> R<bool> {
        let (here, key) = (self.here, text.key);
        let (tx, me) = (here.tx, here.me.peer);
        if find(tx, key)?.is_some() {
            if !matches!(text.kind, TEXT_KIND | INVITE_KIND)
                && text.lamport <= self.most(key.conversation)?
            {
                self.lower_line(text)?;
            }
            return Ok(true);
        }
        let with = match self.is_direct(key.conversation, key.sender) {
            true => Some(With::Peer(key.sender)),
            false => self.with(key.conversation)?,
        };
        let fits = match &with {
            Some(With::Peer(peer)) => {
                let kind = if text.invite.is_some() {
                    INVITE_KIND
                } else {
                    TEXT_KIND
                };
                [*peer, me].contains(&key.sender) && text.kind == kind
            }
            // The lines are the group's.
            Some(With::Group) => text.kind != INVITE_KIND,
            None => false,
        };
        let times = [
            Some(text.sent_at_ms),
            Some(text.recv_at_ms),
            text.delivered_at_ms,
            text.read_at_ms,
        ]
        .map(|at| at.map(integer).transpose());
        let ([Ok(sent), Ok(received), Ok(delivered), Ok(read)], Ok(lamport)) =
            (times, integer(text.lamport))
        else {
            return Ok(false);
        };
        let Some(with) = with.filter(|_| fits && (1..=TEXT_LIMIT).contains(&text.body.len()))
        else {
            return Ok(false);
        };
        let mut card = None;
        let lamport = match with {
            With::Peer(peer) => {
                if let Some(invite) = &text.invite {
                    let to = if key.sender == me { peer } else { me };
                    let signed = invite::read(tx, here.local, key, &invite.invite, to, self.now)?;
                    let Some(signed) = signed else {
                        return Ok(false);
                    };
                    card = Some((invite, signed));
                }
                if text.lamport > self.most(key.conversation)? || self.is_taken(key, lamport)? {
                    return Ok(false);
                }
                ensure_conversation(tx, key.conversation, peer)?;
                lamport
            }
            With::Group => entries::place(tx, key, text.lamport)?,
        };

        let said = matches!(text.kind, TEXT_KIND | INVITE_KIND);
        let own = said && key.sender == me;
        // What another own device learned before the text came, as in `mls_store::store_text`.
        let ahead = rows_of(
            tx,
            "SELECT kind,at_ms FROM mailbox_status_ahead WHERE conversation=?1 AND sender_peer=?2 AND msg_id=?3",
            params![
                key.conversation.0.as_slice(),
                key.sender.0.as_slice(),
                key.id.0.as_slice()
            ],
            |r| Ok((r.get::<_, u8>(0)?, r.get::<_, i64>(1)?)),
        )?;
        let first = |known: Option<i64>, kinds: &[u8]| {
            let ahead = ahead.iter().filter(|(kind, _)| kinds.contains(kind));
            ahead.map(|(_, at)| *at).chain(known).min()
        };
        let (delivered, read) = match own {
            true => (first(delivered, &[2, 3]), first(read, &[3])),
            false => (delivered, read),
        };
        let seen = own
            || !said
            || text.seen
            || first(None, &[1]).is_some()
            || self.read_elsewhere(key.conversation, lamport)?;
        stop_waiting(tx, key)?;
        write(
            tx,
            "INSERT INTO message VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,0,NULL,NULL,X'',?16)",
            params![
                key.conversation.0.as_slice(),
                key.sender.0.as_slice(),
                key.installation.0.as_slice(),
                key.id.0.as_slice(),
                lamport,
                text.prev_hash.as_slice(),
                text.payload_hash.as_slice(),
                sent,
                received,
                text.body,
                own,
                own || !said,
                delivered,
                read,
                seen,
                text.kind
            ],
        )?;
        write(
            tx,
            // A withdrawal (kind 4) stays.
            "DELETE FROM mailbox_status_ahead WHERE conversation=?1 AND sender_peer=?2 AND msg_id=?3 AND kind<>4",
            params![
                key.conversation.0.as_slice(),
                key.sender.0.as_slice(),
                key.id.0.as_slice()
            ],
        )?;
        write(
            tx,
            "UPDATE conversation SET lamport_max=max(lamport_max,?2),unread=unread+?3 WHERE id=?1",
            params![key.conversation.0.as_slice(), lamport, !seen],
        )?;
        if text.over_mls {
            // Without it a read would go out as a plain receipt, which the sender refuses.
            write(
                tx,
                "INSERT OR IGNORE INTO processed_ct VALUES(2,?1,?2,?3,?4)",
                params![
                    key.sender.0.as_slice(),
                    key.installation.0.as_slice(),
                    text.payload_hash.as_slice(),
                    integer(self.now)?
                ],
            )?;
        }
        if let Some((card, signed)) = card {
            invite::keep(tx, key, &signed, &card.title, &card.names, card.count)?;
            write(
                tx,
                "UPDATE group_invite SET state=?2,accepted_by=?3 WHERE invite=?1",
                params![
                    signed.id().0.as_slice(),
                    card.state,
                    card.accepted_by.as_ref().map(|id| id.0.as_slice())
                ],
            )?;
            invite::catch_up(tx, here.local, here.me.into(), &signed)?;
        }
        if text.late && !seen {
            mark_notify(tx, key, self.from)?;
            self.alerts = true;
        }
        self.changed.push(key.conversation);
        Ok(true)
    }
    fn lower_line(&mut self, text: &HistoryText) -> R<()> {
        let key = text.key;
        let moved = write(
            self.here.tx,
            "UPDATE OR IGNORE message SET lamport=?5 WHERE conversation=?1 AND sender_peer=?2 AND sender_install=?3 AND msg_id=?4 AND kind=?6 AND lamport<?5",
            params![
                key.conversation.0.as_slice(),
                key.sender.0.as_slice(),
                key.installation.0.as_slice(),
                key.id.0.as_slice(),
                integer(text.lamport)?,
                text.kind
            ],
        )?;
        if moved > 0 {
            write(
                self.here.tx,
                "UPDATE conversation SET lamport_max=max(lamport_max,?2) WHERE id=?1",
                params![key.conversation.0.as_slice(), integer(text.lamport)?],
            )?;
            self.changed.push(key.conversation);
        }
        Ok(())
    }
    /// Another sender's message with the same device and message id has this place.
    fn is_taken(&self, key: MessageKey, lamport: i64) -> R<bool> {
        let taken = one(
            self.here.tx,
            "SELECT 1 FROM message WHERE conversation=?1 AND lamport=?2 AND sender_install=?3 AND msg_id=?4",
            params![
                key.conversation.0.as_slice(),
                lamport,
                key.installation.0.as_slice(),
                key.id.0.as_slice()
            ],
            |_| Ok(()),
        )?;
        Ok(taken.is_some())
    }
    /// `group_store::texts::read_elsewhere`, and never for a 1:1 conversation.
    fn read_elsewhere(&self, id: ConversationId, lamport: i64) -> R<bool> {
        let read = one(
            self.here.tx,
            "SELECT 1 FROM group_chat WHERE conversation=?1 AND ?2>ahead_from AND ?2<=ahead_to",
            params![id.0.as_slice(), lamport],
            |_| Ok(()),
        )?;
        Ok(read.is_some())
    }
}
