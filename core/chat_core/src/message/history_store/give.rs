//! The giving side: the permission, what there is to give, and one page of it.
//!
//! A row of `history_give` with state 0, 1 or 4 is the permission. `max_row` is the end of what was
//! here when it was given, and `history_skip` has what of that the usual sync brings the other
//! device, or what may go only later. Those texts and the ones above `max_row` go last.
use super::super::group_store::{Group, one, rows as list, serve, texts, view, write};
use super::super::store::{bytes, integer, sql_error, uint};
use super::super::types::{ConversationId, GroupPhase, MessageId, MessageKey};
use super::{GiveRow, Here, HistoryDbReply, R};
use crate::account::{InstallationId, PeerId};
use crate::group::DeviceId;
use crate::group::mls::Mark;
use crate::history::service::HistorySummary;
use crate::history::wire::page as fill;
use crate::history::{
    GIVE_DAYS_MS, HeadOf, HistoryAt, HistoryEnd, HistoryHead, HistoryId, HistoryInvite,
    HistoryItem, HistoryPage, HistoryText, StartLine,
};
use crate::{CoreError, ErrorCode};
use minicbor::Decoder;
use rusqlite::types::Value;
use rusqlite::{Row, named_params, params, params_from_iter};
use std::collections::btree_map::Entry;
use std::collections::{BTreeMap, BTreeSet};

/// Most names in one part of a group's head.
const NAMES: usize = 200;
const INVITE_KIND: u8 = 2;

/// Which messages (`m`) go. A text of this device goes once it is sealed, as another device cannot
/// get that ciphertext any more, or when it never will be: it was written alone in its group and goes to
/// nobody (`group_store::texts`). An invite that can still be answered comes with the usual sync.
const GIVEN: &str = "m.kind BETWEEN 1 AND 7
    AND (m.outgoing=0 OR m.delivered_at_ms IS NOT NULL
         OR (m.cancel_requested=0 AND (m.outcome=1
             OR (m.outcome=0 AND EXISTS(SELECT 1 FROM outbox o WHERE o.conversation=m.conversation
                 AND o.sender_peer=m.sender_peer AND o.sender_install=m.sender_install
                 AND o.msg_id=m.msg_id AND o.codec=2))
             OR (m.outcome=0 AND EXISTS(SELECT 1 FROM group_text t WHERE t.conversation=m.conversation
                 AND t.msg_id=m.msg_id AND (t.hash IS NOT NULL OR t.sealed=2))))))
    AND NOT (m.kind=2 AND m.outgoing=0 AND EXISTS(SELECT 1 FROM group_invite i
         WHERE i.conversation=m.conversation AND i.msg_id=m.msg_id AND i.inviter=m.sender_peer
         AND i.sender_install=m.sender_install AND i.state=0 AND i.expires_at_ms>:now))";

/// What `text` reads of a message.
const COLUMNS: &str = "m.rowid,m.conversation,m.sender_peer,m.sender_install,m.msg_id,m.kind,m.lamport,m.prev_hash,m.payload_hash,m.sent_at_ms,m.recv_at_ms,m.body,m.delivered_at_ms,m.read_at_ms,m.seen_local,
    EXISTS(SELECT 1 FROM processed_ct p WHERE p.codec=2 AND p.sender_peer=m.sender_peer AND p.sender_install=m.sender_install AND p.hash=m.payload_hash)";

/// The texts below a place, newest first. There is no limit: whoever reads stops when the page is full.
fn texts_sql() -> String {
    format!(
        "SELECT {COLUMNS},0 FROM message m WHERE (m.sent_at_ms,m.rowid)<(:sent_at,:row) AND m.rowid<=:max AND NOT EXISTS(SELECT 1 FROM history_skip s WHERE s.installation=:to AND s.row=m.rowid) AND {GIVEN} ORDER BY m.sent_at_ms DESC,m.rowid DESC"
    )
}

/// Puts off the texts between two places that may not go now: they may again before the end.
fn passed_sql() -> String {
    format!(
        "INSERT OR IGNORE INTO history_skip SELECT :to,m.rowid,0 FROM message m WHERE (m.sent_at_ms,m.rowid)<(:sent_at,:row) AND (m.sent_at_ms,m.rowid)>(:next_at,:next_row) AND m.rowid<=:max AND m.kind BETWEEN 1 AND 7 AND NOT ({GIVEN})"
    )
}

/// The texts that came since the start. `text` reads of each whether the other device still gets it from
/// the device log. An invite goes only when it is answered or has expired, so nobody hears of it.
fn since_sql() -> String {
    format!(
        "SELECT {COLUMNS},m.kind<>2 AND (m.conversation,m.sender_peer,m.sender_install,m.msg_id) IN (SELECT conversation,sender_peer,sender_install,msg_id FROM mailbox_store WHERE seq>=(SELECT next_seq FROM mailbox_cursor WHERE installation=:to) AND kind=1 AND msg_id IS NOT NULL) FROM message m WHERE m.rowid>:after AND {GIVEN} ORDER BY m.rowid"
    )
}
/// Puts off the texts of so many groups, each with its epochs. It reads the logs once, in the order in which
/// they came. By group their entries are found by hash, which reads a page of the database for each.
fn shown_sql(groups: usize) -> String {
    let groups = vec!["(?,?,?)"; groups].join(",");
    format!(
        "WITH shown(conversation,first,last) AS (VALUES {groups}) INSERT OR IGNORE INTO history_skip SELECT ?,m.rowid,1 FROM group_entry e NOT INDEXED CROSS JOIN shown s ON s.conversation=e.conversation CROSS JOIN message m ON m.conversation=e.conversation AND m.sender_peer=e.maker_peer AND m.sender_install=e.maker_install AND m.msg_id=e.msg_id WHERE e.kind=2 AND e.state<>3 AND e.epoch BETWEEN s.first AND s.last"
    )
}
/// Whether the log of a group has a text, by the mark of its entry.
const IN_GROUP: &str = "SELECT 1 FROM group_entry WHERE conversation=?1 AND length(tag)=16 AND tag=?2 AND kind=2 AND msg_id IS NOT NULL LIMIT 1";

/// `None` for what is stored wrong: the rest goes without it.
fn readable<T>(read: R<T>) -> R<Option<T>> {
    match read {
        Err(e) if !matches!(e.code, ErrorCode::StorageUncertain | ErrorCode::StorageFull) => {
            Ok(None)
        }
        read => read.map(Some),
    }
}

pub(super) fn summary(here: &Here<'_>, now: u64) -> R<HistorySummary> {
    here.tx
        .query_row(
            &format!(
                "SELECT count(DISTINCT iif(c.kind=1,c.id,NULL)),count(DISTINCT iif(c.kind=2,c.id,NULL)),count(*) FROM message m JOIN conversation c ON c.id=m.conversation WHERE {GIVEN}"
            ),
            named_params! {":now": integer(now)?},
            |r| {
                Ok(HistorySummary {
                    direct: r.get(0)?,
                    groups: r.get(1)?,
                    texts: uint(r, 2)?,
                })
            },
        )
        .map_err(sql_error)
}

pub(super) fn give(
    here: &Here<'_>,
    to: InstallationId,
    id: HistoryId,
    now: u64,
) -> R<HistoryDbReply> {
    let tx = here.tx;
    write(
        tx,
        &format!(
            "INSERT OR REPLACE INTO history_give SELECT :to,:id,0,:now,:now,(SELECT coalesce(max(rowid),0) FROM message),(SELECT count(*) FROM message m WHERE {GIVEN}),0,0,NULL"
        ),
        named_params! {
            ":to": to.0.as_slice(),
            ":id": id.0.as_slice(),
            ":now": integer(now)?
        },
    )?;
    write(
        tx,
        "DELETE FROM history_skip WHERE installation=?1",
        params![to.0.as_slice()],
    )?;
    write(
        tx,
        "INSERT OR IGNORE INTO history_skip SELECT c.installation,m.rowid,1 FROM mailbox_cursor c JOIN mailbox_store s ON s.seq>=c.next_seq JOIN message m ON m.conversation=s.conversation AND m.sender_peer=s.sender_peer AND m.sender_install=s.sender_install AND m.msg_id=s.msg_id WHERE c.installation=?1 AND s.kind=1",
        params![to.0.as_slice()],
    )?;
    skip_groups(here, to)?;
    // What may not go now may go before the end. An own text that no member has yet can lose its branch
    // and wait again.
    write(
        tx,
        &format!(
            "INSERT OR IGNORE INTO history_skip SELECT :to,m.rowid,0 FROM message m WHERE m.kind BETWEEN 1 AND 7 AND (NOT ({GIVEN}) OR (m.outgoing=1 AND m.outcome=0 AND EXISTS(SELECT 1 FROM group_text t WHERE t.conversation=m.conversation AND t.msg_id=m.msg_id)))"
        ),
        named_params! {":to": to.0.as_slice(), ":now": integer(now)?},
    )?;
    Ok(HistoryDbReply::Given(id))
}

/// Puts off the texts of the groups' entries that `to` can get from the groups.
fn skip_groups(here: &Here<'_>, to: InstallationId) -> R<()> {
    let device = DeviceId {
        installation: to,
        peer: here.me.peer,
    };
    let groups = list(
        here.tx,
        "SELECT id FROM conversation WHERE kind=2",
        [],
        |r| bytes(r, 0).map(ConversationId),
    )?;
    let mut shown = Vec::new();
    for group in groups {
        let epochs = Group::load(here.tx, group, here.local, here.me.into())
            .and_then(|g| serve::text_epochs(&g, device));
        // The usual sync brings nothing of a group that does not load.
        if let Some(epochs) = readable(epochs)?.flatten() {
            shown.push((group, epochs));
        }
    }
    // A statement has room for 10,000 of them.
    for shown in shown.chunks(1_000) {
        let mut values = Vec::new();
        for (group, epochs) in shown {
            let end = i64::try_from(*epochs.end()).unwrap_or(i64::MAX);
            values.push(Value::from(group.0.to_vec()));
            values.extend([integer(*epochs.start())?, end].map(Value::from));
        }
        values.push(Value::from(to.0.to_vec()));
        write(here.tx, &shown_sql(shown.len()), params_from_iter(values))?;
    }
    Ok(())
}

/// Reads a page if the permission holds at this moment.
pub(super) fn page(
    here: &Here<'_>,
    to: InstallationId,
    id: HistoryId,
    at: HistoryAt,
    got: u64,
    now: u64,
) -> R<HistoryDbReply> {
    expire(here, now)?;
    let allowed = one(
        here.tx,
        "UPDATE history_give SET state=1,asked_at_ms=?3,given=max(given,?4) WHERE installation=?1 AND id=?2 AND state IN (0,1,4) RETURNING max_row",
        params![
            to.0.as_slice(),
            id.0.as_slice(),
            integer(now)?,
            integer(got)?
        ],
        |r| r.get::<_, i64>(0),
    )?;
    let Some(max) = allowed else {
        return Ok(HistoryDbReply::Gone);
    };
    let page = match at {
        HistoryAt::Heads { after } => heads(here, after, now),
        HistoryAt::Texts { before } => texts(here, to, before, max, now),
        HistoryAt::Last { after } => last(here, to, after, max, now),
    };
    Ok(HistoryDbReply::Page(page?))
}

type Placed = (Option<HistoryItem>, HistoryAt);
/// As `fill`, of items that may fail to be read.
fn page_of(items: impl Iterator<Item = R<Placed>>, end: Option<HistoryAt>) -> R<HistoryPage> {
    let mut failed = None;
    let page = fill(
        items.map_while(|item| item.map_err(|e| failed = Some(e)).ok()),
        end,
    );
    failed.map_or(Ok(page), Err)
}

fn heads(here: &Here<'_>, after: Option<(ConversationId, u32)>, now: u64) -> R<HistoryPage> {
    let from = after.map_or([0; 32], |(conversation, _)| conversation.0);
    let talks = list(
        here.tx,
        &format!(
            "SELECT c.id,c.peer,c.lamport_max FROM conversation c WHERE c.id>=:from AND EXISTS(SELECT 1 FROM message m WHERE m.conversation=c.id AND {GIVEN}) ORDER BY c.id"
        ),
        named_params! {":from": from.as_slice(), ":now": integer(now)?},
        talk,
    )?;
    let parts = talks
        .into_iter()
        .flat_map(|talk| match readable(parts(here, talk, now)) {
            Err(e) => vec![Err(e)],
            Ok(parts) => (0..)
                .zip(parts.map_or(vec![None], |parts| parts.into_iter().map(Some).collect()))
                .filter(|(part, _)| after.is_none_or(|after| (talk.0, *part) > after))
                .map(|(part, head)| {
                    let after = Some((talk.0, part));
                    Ok((head.map(HistoryItem::Head), HistoryAt::Heads { after }))
                })
                .collect(),
        });
    page_of(parts, Some(HistoryAt::Texts { before: None }))
}

/// A conversation, the other person of a 1:1 one, and its `lamport_max`.
type Talk = (ConversationId, Option<PeerId>, u64);
fn talk(r: &Row<'_>) -> rusqlite::Result<Talk> {
    let peer: Option<Vec<u8>> = r.get(1)?;
    let peer = peer.map(|_| bytes(r, 1).map(PeerId)).transpose()?;
    Ok((ConversationId(bytes(r, 0)?), peer, uint(r, 2)?))
}

/// The head of a conversation, in parts.
fn parts(
    here: &Here<'_>,
    (conversation, peer, lamport_max): Talk,
    now: u64,
) -> R<Vec<HistoryHead>> {
    let last_at_ms = one(
        here.tx,
        &format!(
            "SELECT m.sent_at_ms FROM message m WHERE m.conversation=:id AND {GIVEN} ORDER BY m.lamport DESC,m.sender_install DESC,m.msg_id DESC LIMIT 1"
        ),
        named_params! {":id": conversation.0.as_slice(), ":now": integer(now)?},
        |r| uint(r, 0),
    )?
    .unwrap_or(0);
    let parts = match peer {
        Some(peer) => vec![HeadOf::Direct { peer }],
        None => group_parts(here, conversation)?,
    };
    let parts = parts.into_iter().map(|of| HistoryHead {
        conversation,
        lamport_max,
        last_at_ms,
        of,
    });
    Ok(parts.collect())
}

/// The head of a conversation with the name of `sender` alone.
fn head_for(parts: &[HistoryHead], sender: PeerId) -> Option<HistoryHead> {
    let mut head = parts.first()?.clone();
    if let HeadOf::Group { names, .. } = &mut head.of {
        let all = parts.iter().flat_map(|part| match &part.of {
            HeadOf::Group { names, .. } => &names[..],
            HeadOf::Direct { .. } => &[],
        });
        *names = all.filter(|name| name.0 == sender).cloned().collect();
    }
    Some(head)
}

fn group_parts(here: &Here<'_>, group: ConversationId) -> R<Vec<HeadOf>> {
    let tx = here.tx;
    let shown = view::summary(tx, group)?;
    let g = Group::load(tx, group, here.local, here.me.into())?;
    let wrote: BTreeSet<_> = list(
        tx,
        "SELECT DISTINCT sender_peer FROM message WHERE conversation=?1",
        params![group.0.as_slice()],
        |r| bytes(r, 0).map(PeerId),
    )?
    .into_iter()
    .collect();
    let mut names: Vec<_> = view::names(tx, group, g.facts.clone())?
        .into_iter()
        .collect();
    names.retain(|(person, _)| wrote.contains(person));
    let mut starts = starts(here, group)?;
    // Without a line of its stay, this device has the group from the start.
    if shown.phase == GroupPhase::Member
        && let Some(me) = g.now.people.get(&g.me.peer)
        && let Some(id) = me.stays.first().and_then(|stay| stay.0.first_chunk())
        && !starts.iter().any(|line| line.id.0 == *id)
    {
        starts.push(StartLine {
            id: MessageId(*id),
            lamport: None,
        });
    }
    let of = |names: &[(PeerId, String)], starts| HeadOf::Group {
        title: shown.title.clone(),
        members: shown.members,
        left: matches!(shown.phase, GroupPhase::Leaving | GroupPhase::Left),
        names: names.to_vec(),
        starts,
    };
    let (first, rest) = names.split_at(names.len().min(NAMES));
    let mut parts = vec![of(first, starts)];
    parts.extend(rest.chunks(NAMES).map(|names| of(names, Vec::new())));
    Ok(parts)
}

/// The lines over what this device sees of the group. Where it took the history of another device,
/// they stand where that says.
fn starts(here: &Here<'_>, group: ConversationId) -> R<Vec<StartLine>> {
    list(
        here.tx,
        "SELECT m.msg_id,iif(s.line IS NULL,m.lamport,s.lamport) FROM message m LEFT JOIN history_start s ON s.conversation=m.conversation AND s.line=m.msg_id AND s.from_install=zeroblob(32) WHERE m.conversation=?1 AND m.kind=8 ORDER BY m.lamport",
        params![group.0.as_slice()],
        |r| {
            Ok(StartLine {
                id: MessageId(bytes(r, 0)?),
                lamport: or_none(r, 1)?,
            })
        },
    )
}

fn texts(
    here: &Here<'_>,
    to: InstallationId,
    before: Option<(u64, u64)>,
    max: i64,
    now: u64,
) -> R<HistoryPage> {
    let (sent_at, row) = before.unwrap_or((i64::MAX as u64, i64::MAX as u64));
    let mut statement = here.tx.prepare_cached(&texts_sql()).map_err(sql_error)?;
    let found = statement
        .query_map(
            named_params! {
                ":sent_at": integer(sent_at)?,
                ":row": integer(row)?,
                ":max": max,
                ":to": to.0.as_slice(),
                ":now": integer(now)?
            },
            text,
        )
        .map_err(sql_error)?;
    let items = found.map(|found| {
        let (row, text) = found.map_err(sql_error)?;
        let before = Some((text.sent_at_ms, row));
        Ok((
            readable(with_card(here, text))?,
            HistoryAt::Texts { before },
        ))
    });
    let page = page_of(items, Some(HistoryAt::Last { after: 0 }))?;
    let (next_at, next_row) = match page.next {
        Some(HistoryAt::Texts { before }) => before.unwrap_or_default(),
        _ => (0, 0),
    };
    write(
        here.tx,
        &passed_sql(),
        named_params! {
            ":sent_at": integer(sent_at)?,
            ":row": integer(row)?,
            ":next_at": integer(next_at)?,
            ":next_row": integer(next_row)?,
            ":max": max,
            ":to": to.0.as_slice(),
            ":now": integer(now)?
        },
    )?;
    Ok(page)
}

/// What was put off, and then what came since the start: a rowid only grows.
///
/// A conversation that began here after the heads went has none on the other device. Nobody keeps which
/// ones those are, so on each page the first text of a sender in a conversation comes after a head. That
/// has no other name, so there is always room for the text beside it and each page gets further.
fn last(here: &Here<'_>, to: InstallationId, after: u64, max: i64, now: u64) -> R<HistoryPage> {
    let put_off = format!(
        "SELECT {COLUMNS},s.late=1 AND m.kind<>2 FROM history_skip s CROSS JOIN message m ON m.rowid=s.row WHERE s.installation=:to AND s.row>:after AND {GIVEN} ORDER BY s.row"
    );
    let mut put_off = here.tx.prepare_cached(&put_off).map_err(sql_error)?;
    let mut since = here.tx.prepare_cached(&since_sql()).map_err(sql_error)?;
    let (from, at) = (integer(after)?, integer(now)?);
    let put_off = put_off
        .query_map(
            named_params! {":to": to.0.as_slice(), ":after": from, ":now": at},
            text,
        )
        .map_err(sql_error)?;
    let since = since
        .query_map(
            named_params! {":to": to.0.as_slice(), ":after": from.max(max), ":now": at},
            text,
        )
        .map_err(sql_error)?;
    let mut place = after;
    let (mut heads, mut said) = (BTreeMap::new(), BTreeSet::new());
    let mut placed = |found: rusqlite::Result<_>| -> R<Vec<Placed>> {
        let (row, mut text): (u64, HistoryText) = found.map_err(sql_error)?;
        let (conversation, sender) = (text.key.conversation, text.key.sender);
        let mut items = Vec::new();
        if said.insert((conversation, sender)) {
            let parts = match heads.entry(conversation) {
                Entry::Occupied(known) => known.into_mut(),
                Entry::Vacant(new) => new.insert(parts_of(here, conversation, now)?),
            };
            let head = head_for(parts, sender).map(HistoryItem::Head);
            items.extend(head.map(|head| (Some(head), HistoryAt::Last { after: place })));
        }
        text.late = text.late || row > max.unsigned_abs() && in_group(here, &text.key)?;
        place = row;
        items.push((
            readable(with_card(here, text))?,
            HistoryAt::Last { after: row },
        ));
        Ok(items)
    };
    let items = put_off.chain(since).flat_map(|found| match placed(found) {
        Ok(items) => items.into_iter().map(Ok).collect(),
        Err(e) => vec![Err(e)],
    });
    page_of(items, None)
}
/// Nothing if the group does not load. A device that lacks the group counts its texts.
fn parts_of(here: &Here<'_>, conversation: ConversationId, now: u64) -> R<Vec<HistoryHead>> {
    let talk = one(
        here.tx,
        "SELECT c.id,c.peer,c.lamport_max FROM conversation c WHERE c.id=?1",
        params![conversation.0.as_slice()],
        talk,
    )?;
    let parts = talk.map(|talk| readable(parts(here, talk, now)));
    Ok(parts.transpose()?.flatten().unwrap_or_default())
}
fn in_group(here: &Here<'_>, key: &MessageKey) -> R<bool> {
    let maker = DeviceId {
        installation: key.installation,
        peer: key.sender,
    };
    let found = one(
        here.tx,
        IN_GROUP,
        params![
            key.conversation.0.as_slice(),
            Mark::text(maker, key.id).tag()
        ],
        |_| Ok(()),
    )?;
    Ok(found.is_some())
}

fn or_none(r: &Row<'_>, n: usize) -> rusqlite::Result<Option<u64>> {
    Ok(r.get::<_, Option<i64>>(n)?.map(|number| number as u64))
}
/// A message by its rowid, without the card of an invite.
fn text(r: &Row<'_>) -> rusqlite::Result<(u64, HistoryText)> {
    let text = HistoryText {
        key: MessageKey {
            conversation: ConversationId(bytes(r, 1)?),
            sender: PeerId(bytes(r, 2)?),
            installation: InstallationId(bytes(r, 3)?),
            id: MessageId(bytes(r, 4)?),
        },
        kind: r.get(5)?,
        lamport: uint(r, 6)?,
        prev_hash: bytes(r, 7)?,
        payload_hash: bytes(r, 8)?,
        sent_at_ms: uint(r, 9)?,
        recv_at_ms: uint(r, 10)?,
        body: r.get(11)?,
        delivered_at_ms: or_none(r, 12)?,
        read_at_ms: or_none(r, 13)?,
        seen: r.get(14)?,
        over_mls: r.get(15)?,
        late: r.get(16)?,
        invite: None,
    };
    Ok((uint(r, 0)?, text))
}

fn with_card(here: &Here<'_>, mut text: HistoryText) -> R<HistoryItem> {
    if text.kind == INVITE_KIND {
        let found = one(
            here.tx,
            "SELECT body,title,names,count,state,accepted_by FROM group_invite WHERE conversation=?1 AND inviter=?2 AND sender_install=?3 AND msg_id=?4",
            params![
                text.key.conversation.0.as_slice(),
                text.key.sender.0.as_slice(),
                text.key.installation.0.as_slice(),
                text.key.id.0.as_slice()
            ],
            |r| {
                let accepted: Option<Vec<u8>> = r.get(5)?;
                let card = HistoryInvite {
                    invite: r.get(0)?,
                    title: r.get(1)?,
                    names: Vec::new(),
                    count: r.get(3)?,
                    state: r.get(4)?,
                    accepted_by: accepted.map(|_| bytes(r, 5).map(MessageId)).transpose()?,
                };
                Ok((card, r.get::<_, Vec<u8>>(2)?))
            },
        )?;
        if let Some((mut card, names)) = found {
            card.names = Decoder::new(&names)
                .decode()
                .map_err(|_| CoreError::new(ErrorCode::StorageCorrupt, "group_storage_invalid"))?;
            text.invite = Some(card);
        }
    }
    Ok(HistoryItem::Text(text))
}

/// `got` texts are there and `skipped` are not. That all of it is there also counts when this device
/// hears of it after it ended the permission, but nothing opens that again.
pub(super) fn ended(
    here: &Here<'_>,
    to: InstallationId,
    id: HistoryId,
    end: HistoryEnd,
    (got, skipped): (u64, u32),
    now: u64,
) -> R<HistoryDbReply> {
    let state = match end {
        HistoryEnd::Done => 2,
        HistoryEnd::Stopped => 3,
        HistoryEnd::Full => 4,
    };
    let known = one(
        here.tx,
        "SELECT 1 FROM history_give WHERE installation=?1 AND id=?2",
        params![to.0.as_slice(), id.0.as_slice()],
        |_| Ok(()),
    )?;
    if known.is_none() {
        return Ok(HistoryDbReply::Gone);
    }
    write(
        here.tx,
        "UPDATE history_give SET state=?2,ended_at_ms=iif(?2=4,NULL,?3),given=max(given,?4),lost=?5 WHERE installation=?1 AND (state IN (0,1,4) OR (state=3 AND ?2=2))",
        params![
            to.0.as_slice(),
            state,
            integer(now)?,
            integer(got)?,
            skipped
        ],
    )?;
    Ok(HistoryDbReply::Done)
}

pub(super) fn stop(here: &Here<'_>, to: InstallationId, now: u64) -> R<HistoryDbReply> {
    write(
        here.tx,
        "UPDATE history_give SET state=3,ended_at_ms=?2 WHERE installation=?1 AND state IN (0,1,4)",
        params![to.0.as_slice(), integer(now)?],
    )?;
    Ok(HistoryDbReply::Done)
}

pub(super) fn expire(here: &Here<'_>, now: u64) -> R<()> {
    write(
        here.tx,
        "UPDATE history_give SET asked_at_ms=?1 WHERE state IN (0,1,4) AND asked_at_ms>?1",
        params![integer(now)?],
    )?;
    write(
        here.tx,
        "UPDATE history_give SET state=3,ended_at_ms=?1 WHERE state IN (0,1,4) AND asked_at_ms<?1-?2",
        params![integer(now)?, integer(GIVE_DAYS_MS)?],
    )?;
    Ok(())
}

pub(super) fn rows(here: &Here<'_>) -> R<Vec<GiveRow>> {
    let mut gives = list(
        here.tx,
        "SELECT installation,id,state,asked_at_ms,total,given,lost,ended_at_ms FROM history_give ORDER BY installation",
        [],
        |r| {
            Ok(GiveRow {
                to: InstallationId(bytes(r, 0)?),
                id: HistoryId(bytes(r, 1)?),
                state: r.get(2)?,
                asked_at_ms: uint(r, 3)?,
                total: uint(r, 4)?,
                given: uint(r, 5)?,
                lost: r.get(6)?,
                ended_at_ms: or_none(r, 7)?,
                unsent: 0,
            })
        },
    )?;
    if !gives.is_empty() {
        let unsent = unsent(here)?;
        for give in &mut gives {
            give.unsent = unsent;
        }
    }
    Ok(gives)
}

/// Own texts that no other device sends and that somebody else may still get: those in the outbox, also if
/// they show as sent, and those of groups that nobody has yet. An answer to an invite (kind 9) is no text
/// that a person can see. What was written alone in a group goes to nobody else (`texts::alone`).
pub(super) fn unsent(here: &Here<'_>) -> R<u32> {
    let mut unsent = here
        .tx
        .query_row(
            "SELECT count(*) FROM outbox JOIN message m USING(conversation,sender_peer,sender_install,msg_id) WHERE m.kind<>9",
            [],
            |r| r.get(0),
        )
        .map_err(sql_error)?;
    let open = list(
        here.tx,
        "SELECT t.conversation,t.msg_id,t.hash IS NOT NULL FROM group_text t JOIN message m ON m.conversation=t.conversation AND m.sender_peer=?1 AND m.sender_install=?2 AND m.msg_id=t.msg_id WHERE m.outcome=0 AND m.cancel_requested=0 AND (t.hash IS NOT NULL OR t.sealed<2) ORDER BY t.conversation",
        params![
            here.me.peer.0.as_slice(),
            here.me.installation.0.as_slice()
        ],
        |r| {
            let sealed: bool = r.get(2)?;
            Ok((ConversationId(bytes(r, 0)?), MessageId(bytes(r, 1)?), sealed))
        },
    )?;
    for texts in open.chunk_by(|one, next| one.0 == next.0) {
        let g = Group::load(here.tx, texts[0].0, here.local, here.me.into())?;
        for (_, id, sealed) in texts {
            let alone = *sealed && texts::alone(&g, here.me.installation, *id)?;
            unsent += u32::from(!alone);
        }
    }
    Ok(unsent)
}

#[cfg(test)]
mod tests {
    use super::*;
    use rusqlite::{Connection, Params};

    /// The steps of the plan for a query.
    fn plan(c: &Connection, sql: &str, values: impl Params) -> Vec<String> {
        let mut statement = c.prepare(&format!("EXPLAIN QUERY PLAN {sql}")).unwrap();
        let steps = statement.query_map(values, |r| r.get(3)).unwrap();
        steps.collect::<Result<_, _>>().unwrap()
    }

    /// Both logs can be long, and the storage writer waits for this.
    #[test]
    fn whether_a_log_has_a_text_does_not_read_the_log() {
        let c = Connection::open_in_memory().unwrap();
        c.execute_batch(include_str!("../../storage/schema.sql"))
            .unwrap();
        let place = named_params! {":to": [1u8; 32].as_slice(), ":after": 0, ":now": 0};
        let since = plan(&c, &since_sql(), place);
        for step in [
            "SEARCH m USING INTEGER PRIMARY KEY (rowid>?)",
            "SEARCH mailbox_store USING INTEGER PRIMARY KEY (rowid>?)",
        ] {
            assert!(since.iter().any(|s| s == step), "{since:?}");
        }
        let group = params![[1u8; 32].as_slice(), [1u8; 16].as_slice()];
        let group = plan(&c, IN_GROUP, group);
        assert!(
            group[0].contains("USING INDEX group_entry_tag"),
            "{group:?}"
        );
    }

    #[test]
    fn the_logs_of_the_groups_are_read_once() {
        let c = Connection::open_in_memory().unwrap();
        c.execute_batch(include_str!("../../storage/schema.sql"))
            .unwrap();
        let values = params_from_iter((0..7).map(|_| 1));
        let plan = plan(&c, &shown_sql(2), values);
        let of = |table: &str| plan.iter().filter(|step| step.contains(table)).count();
        assert!(plan.iter().any(|step| step == "SCAN e"), "{plan:?}");
        assert_eq!(of("SCAN e"), 1, "{plan:?}");
        assert_eq!(of("SEARCH m USING COVERING INDEX"), 1, "{plan:?}");
    }

    #[test]
    fn what_a_page_passed_is_found_by_its_place() {
        let c = Connection::open_in_memory().unwrap();
        c.execute_batch(include_str!("../../storage/schema.sql"))
            .unwrap();
        let places = named_params! {
            ":sent_at": 9,
            ":row": 9,
            ":next_at": 1,
            ":next_row": 1,
            ":max": 9,
            ":to": [1u8; 32].as_slice(),
            ":now": 0
        };
        let plan = plan(&c, &passed_sql(), places);
        let step = "SEARCH m USING INDEX message_sent (sent_at_ms>? AND sent_at_ms<?)";
        assert_eq!(plan[0], step, "{plan:?}");
    }

    #[test]
    fn a_page_does_not_sort_the_table() {
        let c = Connection::open_in_memory().unwrap();
        c.execute_batch(include_str!("../../storage/schema.sql"))
            .unwrap();
        c.execute_batch(
            "INSERT INTO conversation VALUES(zeroblob(32),zeroblob(32),0,zeroblob(32),0,0,1);
             WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM n WHERE i<100000)
             INSERT INTO message SELECT zeroblob(32),zeroblob(32),zeroblob(32),CAST(printf('%016d',i) AS BLOB),i,zeroblob(32),zeroblob(32),i*7919%100000,0,'text',0,0,NULL,NULL,1,0,NULL,NULL,X'',1 FROM n",
        )
        .unwrap();
        let place = named_params! {
            ":sent_at": 50_000,
            ":row": 0,
            ":max": 100_000,
            ":to": [1u8; 32].as_slice(),
            ":now": 0
        };
        let plan = plan(&c, &texts_sql(), place);
        assert!(
            plan[0].contains("SEARCH m USING INDEX message_sent"),
            "{plan:?}"
        );
        assert!(
            !plan.iter().any(|step| step.contains("TEMP B-TREE")),
            "{plan:?}"
        );
        let mut statement = c.prepare(&texts_sql()).unwrap();
        let page = statement.query_map(place, text).unwrap().take(512);
        let times: Vec<_> = page.map(|found| found.unwrap().1.sent_at_ms).collect();
        assert_eq!(times, (49_488..50_000).rev().collect::<Vec<_>>());
    }
}
