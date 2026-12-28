//! The history messages of frame kind 18, `[1, op, ...]`: requests use ops 16-19 and replies ops
//! 24-26.
//!
//! `mailbox::wire` passes these ops on to here, and its decoding rules hold here too, but for the
//! items of a page: one that this build cannot read is left out and counted.
use std::ops::RangeInclusive;

use minicbor::data::Type;
use minicbor::{Decoder, Encoder};
use zeroize::Zeroizing;

use super::{
    HeadOf, HistoryAt, HistoryEnd, HistoryHead, HistoryId, HistoryInvite, HistoryItem, HistoryPage,
    HistoryText, PAGE_ITEMS, StartLine,
};
use crate::CoreError;
use crate::group::card::list;
use crate::group::{MAX_NAME_BYTES, MAX_PEOPLE, MAX_TITLE_BYTES};
use crate::mailbox::wire::{
    MAX_PLAIN_BODY, array, blob, conversation, finish, fixed, install, int, invalid, open, peer,
    start,
};
use crate::message::types::{MessageId, MessageKey};
use crate::mls::wire::MAX_INNER;

type R<T> = Result<T, CoreError>;

/// The ops of a [`HistoryFrame`] and of a [`HistoryReply`].
pub(crate) const REQUESTS: RangeInclusive<u64> = OP_OFFER..=OP_STOP;
pub(crate) const REPLIES: RangeInclusive<u64> = RE_PAGE..=RE_LATER;

const OP_OFFER: u64 = 16;
const OP_REQ: u64 = 17;
const OP_DONE: u64 = 18;
const OP_STOP: u64 = 19;
const RE_PAGE: u64 = 24;
const RE_GONE: u64 = 25;
const RE_LATER: u64 = 26;

const HEADS: u64 = 0;
const TEXTS: u64 = 1;
const LAST: u64 = 2;

const DIRECT: u64 = 0;
const GROUP: u64 = 1;
const TEXT: u64 = 2;

const DONE: u64 = 0;
const STOPPED: u64 = 1;
const FULL: u64 = 2;

/// `message.kind` of an invite, and the largest one that is handed over.
const INVITE_KIND: u8 = 2;
const MAX_KIND: u8 = 7;
/// Largest `group_invite.state`.
const MAX_INVITE_STATE: u8 = 2;

/// What is left for items in a `Page`, `[1, 24, [item, ...], next, failed]`: the longest `next` is
/// `[0, conversation, part]`.
const ROOM: usize = MAX_INNER - (1 + 1 + 2 + 3 + (1 + 1 + 34 + 5) + 5);

/// A request between two devices of an account about a hand-over.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HistoryFrame {
    /// The person wants to give the other device this many texts.
    Offer {
        id: HistoryId,
        texts: u64,
        conversations: u32,
    },
    /// Asks for a page. `got`: how many texts are here already.
    Req {
        id: HistoryId,
        at: HistoryAt,
        got: u64,
    },
    /// The device that takes says how it ended. `skipped`: what it did not get or could not keep.
    Done {
        id: HistoryId,
        end: HistoryEnd,
        got: u64,
        skipped: u32,
    },
    /// The device that gives has stopped.
    Stop { id: HistoryId },
}

/// The answer to a [`HistoryFrame`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HistoryReply {
    Page(HistoryPage),
    /// There is no permission, or none any more.
    Gone,
    /// Not now. An older version says `Busy` instead.
    Later,
}

fn flag(d: &mut Decoder<'_>) -> R<bool> {
    d.bool().map_err(|_| invalid())
}
fn small<T: TryFrom<u64>>(d: &mut Decoder<'_>) -> R<T> {
    int(d)?.try_into().map_err(|_| invalid())
}
fn string(d: &mut Decoder<'_>, max: usize) -> R<String> {
    let text = d.str().map_err(|_| invalid())?;
    if text.len() > max {
        return Err(invalid());
    }
    Ok(text.to_owned())
}
fn maybe<T>(d: &mut Decoder<'_>, value: impl FnOnce(&mut Decoder<'_>) -> R<T>) -> R<Option<T>> {
    if d.datatype().map_err(|_| invalid())? != Type::Null {
        return value(d).map(Some);
    }
    d.null().map_err(|_| invalid())?;
    Ok(None)
}
fn put_maybe<T>(
    e: &mut Encoder<Vec<u8>>,
    value: Option<T>,
    put: impl FnOnce(&mut Encoder<Vec<u8>>, T),
) {
    match value {
        Some(value) => put(e, value),
        None => {
            e.null().unwrap();
        }
    }
}
fn put_maybe_int(e: &mut Encoder<Vec<u8>>, value: Option<u64>) {
    put_maybe(e, value, |e, n| {
        e.u64(n).unwrap();
    });
}

/// `[step]` at the beginning of a step, else `[step, ...]` with the place in it.
pub(crate) fn put_at(e: &mut Encoder<Vec<u8>>, at: &HistoryAt) {
    match at {
        HistoryAt::Heads { after: None } => {
            e.array(1).unwrap().u64(HEADS).unwrap();
        }
        HistoryAt::Heads {
            after: Some((conversation, part)),
        } => {
            e.array(3).unwrap().u64(HEADS).unwrap();
            e.bytes(&conversation.0).unwrap().u32(*part).unwrap();
        }
        HistoryAt::Texts { before: None } => {
            e.array(1).unwrap().u64(TEXTS).unwrap();
        }
        HistoryAt::Texts {
            before: Some((sent_at_ms, row)),
        } => {
            e.array(3).unwrap().u64(TEXTS).unwrap();
            e.u64(*sent_at_ms).unwrap().u64(*row).unwrap();
        }
        HistoryAt::Last { after } => {
            e.array(2).unwrap().u64(LAST).unwrap().u64(*after).unwrap();
        }
    }
}
/// Reads what `put_at` writes.
pub(crate) fn take_at(d: &mut Decoder<'_>) -> R<HistoryAt> {
    let fields = array(d, 3)?;
    Ok(match (int(d)?, fields) {
        (HEADS, 1) => HistoryAt::Heads { after: None },
        (HEADS, 3) => HistoryAt::Heads {
            after: Some((conversation(d)?, small(d)?)),
        },
        (TEXTS, 1) => HistoryAt::Texts { before: None },
        (TEXTS, 3) => HistoryAt::Texts {
            before: Some((int(d)?, int(d)?)),
        },
        (LAST, 2) => HistoryAt::Last { after: int(d)? },
        _ => return Err(invalid()),
    })
}

fn put_head(e: &mut Encoder<Vec<u8>>, head: &HistoryHead) {
    let (fields, tag) = match &head.of {
        HeadOf::Direct { .. } => (5, DIRECT),
        HeadOf::Group { .. } => (9, GROUP),
    };
    e.array(fields).unwrap().u64(tag).unwrap();
    e.bytes(&head.conversation.0).unwrap();
    e.u64(head.lamport_max).unwrap();
    e.u64(head.last_at_ms).unwrap();
    match &head.of {
        HeadOf::Direct { peer } => {
            e.bytes(&peer.0).unwrap();
        }
        HeadOf::Group {
            title,
            members,
            left,
            names,
            starts,
        } => {
            e.str(title).unwrap().u32(*members).unwrap();
            e.bool(*left).unwrap();
            e.array(names.len() as u64).unwrap();
            for (person, name) in names {
                e.array(2).unwrap();
                e.bytes(&person.0).unwrap().str(name).unwrap();
            }
            e.array(starts.len() as u64).unwrap();
            for line in starts {
                e.array(2).unwrap().bytes(&line.id.0).unwrap();
                put_maybe_int(e, line.lamport);
            }
        }
    }
}
/// Reads a head after its tag.
fn take_head(d: &mut Decoder<'_>, tag: u64) -> R<HistoryHead> {
    Ok(HistoryHead {
        conversation: conversation(d)?,
        lamport_max: int(d)?,
        last_at_ms: int(d)?,
        of: if tag == DIRECT {
            HeadOf::Direct { peer: peer(d)? }
        } else {
            HeadOf::Group {
                title: string(d, MAX_TITLE_BYTES)?,
                members: small(d)?,
                left: flag(d)?,
                // The frame bounds these two.
                names: list(d, MAX_INNER, |d| match array(d, 2)? {
                    2 => Ok((peer(d)?, string(d, MAX_NAME_BYTES)?)),
                    _ => Err(invalid()),
                })?,
                starts: list(d, MAX_INNER, |d| match array(d, 2)? {
                    2 => Ok(StartLine {
                        id: MessageId(fixed(d)?),
                        lamport: maybe(d, int)?,
                    }),
                    _ => Err(invalid()),
                })?,
            }
        },
    })
}

fn put_invite(e: &mut Encoder<Vec<u8>>, invite: &HistoryInvite) {
    e.array(6).unwrap().bytes(&invite.invite).unwrap();
    e.str(&invite.title).unwrap();
    e.array(invite.names.len() as u64).unwrap();
    for name in &invite.names {
        e.str(name).unwrap();
    }
    e.u32(invite.count).unwrap().u8(invite.state).unwrap();
    put_maybe(e, invite.accepted_by, |e, id| {
        e.bytes(&id.0).unwrap();
    });
}
fn take_invite(d: &mut Decoder<'_>) -> R<HistoryInvite> {
    if array(d, 6)? != 6 {
        return Err(invalid());
    }
    let invite = HistoryInvite {
        invite: blob(d, MAX_INNER)?,
        title: string(d, MAX_TITLE_BYTES)?,
        names: list(d, MAX_PEOPLE, |d| string(d, MAX_NAME_BYTES))?,
        count: small(d)?,
        state: small(d)?,
        accepted_by: maybe(d, |d| Ok(MessageId(fixed(d)?)))?,
    };
    if invite.state > MAX_INVITE_STATE {
        return Err(invalid());
    }
    Ok(invite)
}

fn put_text(e: &mut Encoder<Vec<u8>>, text: &HistoryText) {
    e.array(18).unwrap().u64(TEXT).unwrap();
    e.bytes(&text.key.conversation.0).unwrap();
    e.bytes(&text.key.sender.0).unwrap();
    e.bytes(&text.key.installation.0).unwrap();
    e.bytes(&text.key.id.0).unwrap();
    e.u8(text.kind).unwrap().u64(text.lamport).unwrap();
    e.bytes(&text.prev_hash).unwrap();
    e.bytes(&text.payload_hash).unwrap();
    e.u64(text.sent_at_ms).unwrap();
    e.u64(text.recv_at_ms).unwrap();
    e.str(&text.body).unwrap();
    put_maybe_int(e, text.delivered_at_ms);
    put_maybe_int(e, text.read_at_ms);
    e.bool(text.seen).unwrap();
    e.bool(text.over_mls).unwrap().bool(text.late).unwrap();
    put_maybe(e, text.invite.as_ref(), put_invite);
}
/// Reads a text after its tag.
fn take_text(d: &mut Decoder<'_>) -> R<HistoryText> {
    let text = HistoryText {
        key: MessageKey {
            conversation: conversation(d)?,
            sender: peer(d)?,
            installation: install(d)?,
            id: MessageId(fixed(d)?),
        },
        kind: small(d)?,
        lamport: int(d)?,
        prev_hash: fixed(d)?,
        payload_hash: fixed(d)?,
        sent_at_ms: int(d)?,
        recv_at_ms: int(d)?,
        body: string(d, MAX_PLAIN_BODY)?,
        delivered_at_ms: maybe(d, int)?,
        read_at_ms: maybe(d, int)?,
        seen: flag(d)?,
        over_mls: flag(d)?,
        late: flag(d)?,
        invite: maybe(d, take_invite)?,
    };
    let known = (1..=MAX_KIND).contains(&text.kind);
    if !known || (text.invite.is_some() && text.kind != INVITE_KIND) {
        return Err(invalid());
    }
    Ok(text)
}

fn put_item(e: &mut Encoder<Vec<u8>>, item: &HistoryItem) {
    match item {
        HistoryItem::Head(head) => put_head(e, head),
        HistoryItem::Text(text) => put_text(e, text),
    }
}
fn take_item(d: &mut Decoder<'_>) -> R<HistoryItem> {
    let fields = array(d, 18)?;
    Ok(match (int(d)?, fields) {
        (tag @ DIRECT, 5) | (tag @ GROUP, 9) => HistoryItem::Head(take_head(d, tag)?),
        (TEXT, 18) => HistoryItem::Text(take_text(d)?),
        _ => return Err(invalid()),
    })
}

/// What is still to come in an array, a map or a tag.
enum Open {
    Items(u64),
    /// Of an endless array.
    Endless,
    /// Of an endless map, before a key and before its value.
    Key,
    Value,
}
/// Passes over one item, whatever it is. `Decoder::skip` would also take a break where none belongs.
fn skip(d: &mut Decoder<'_>) -> R<()> {
    let mut open = Vec::new();
    loop {
        let begun = match d.datatype().map_err(|_| invalid())? {
            Type::Array | Type::ArrayIndef => {
                let items = d.array().map_err(|_| invalid())?;
                items.map_or(Open::Endless, Open::Items)
            }
            Type::Map | Type::MapIndef => {
                let pairs = d.map().map_err(|_| invalid())?;
                pairs.map_or(Open::Key, |n| Open::Items(n.saturating_mul(2)))
            }
            Type::Tag => {
                d.tag().map_err(|_| invalid())?;
                Open::Items(1)
            }
            Type::Break => {
                let Some(Open::Endless | Open::Key) = open.pop() else {
                    return Err(invalid());
                };
                d.set_position(d.position() + 1);
                Open::Items(0)
            }
            _ => {
                d.skip().map_err(|_| invalid())?;
                Open::Items(0)
            }
        };
        if !matches!(begun, Open::Items(0)) {
            open.push(begun);
            continue;
        }
        // An item has ended, and with it all that it was the last one of.
        loop {
            match open.last_mut() {
                None => return Ok(()),
                Some(Open::Items(1)) => {
                    open.pop();
                    continue;
                }
                Some(Open::Items(n)) => *n -= 1,
                Some(Open::Endless) => {}
                Some(at @ Open::Key) => *at = Open::Value,
                Some(at @ Open::Value) => *at = Open::Key,
            }
            break;
        }
    }
}

/// The item that these bytes are, if this build can read it.
fn read_item(bytes: &[u8]) -> Option<HistoryItem> {
    let item = take_item(&mut Decoder::new(bytes)).ok()?;
    let mut e = Encoder::new(Vec::new());
    put_item(&mut e, &item);
    (e.into_writer() == bytes).then_some(item)
}
/// Reads the page in `inner` after its op. An item that this build cannot read, as a newer one may
/// send, is left out and counted: the page would be the same if it was asked for again.
fn take_page(d: &mut Decoder<'_>, inner: &[u8]) -> R<HistoryPage> {
    let count = array(d, PAGE_ITEMS)?;
    let first = d.position();
    let mut items = Vec::new();
    for _ in 0..count {
        let at = d.position();
        skip(d)?;
        items.extend(read_item(&inner[at..d.position()]));
    }
    let raw = &inner[first..d.position()];
    let next = maybe(d, take_at)?;
    let failed: u32 = small(d)?;
    let mut e = start(5, RE_PAGE);
    e.array(count as u64).unwrap();
    e.writer_mut().extend_from_slice(raw);
    put_maybe(&mut e, next.as_ref(), put_at);
    e.u32(failed).unwrap();
    if *finish(e) != *inner {
        return Err(invalid());
    }
    let left_out = (count - items.len()) as u32;
    Ok(HistoryPage {
        items,
        next,
        failed: failed.saturating_add(left_out),
    })
}

impl HistoryFrame {
    /// The canonical CBOR body, without the account envelope.
    pub(crate) fn inner(&self) -> Zeroizing<Vec<u8>> {
        let of = |fields, op, id: &HistoryId| {
            let mut e = start(fields, op);
            e.bytes(&id.0).unwrap();
            e
        };
        let mut e;
        match self {
            Self::Offer {
                id,
                texts,
                conversations,
            } => {
                e = of(5, OP_OFFER, id);
                e.u64(*texts).unwrap().u32(*conversations).unwrap();
            }
            Self::Req { id, at, got } => {
                e = of(5, OP_REQ, id);
                put_at(&mut e, at);
                e.u64(*got).unwrap();
            }
            Self::Done {
                id,
                end,
                got,
                skipped,
            } => {
                e = of(6, OP_DONE, id);
                let end = match end {
                    HistoryEnd::Done => DONE,
                    HistoryEnd::Stopped => STOPPED,
                    HistoryEnd::Full => FULL,
                };
                e.u64(end).unwrap().u64(*got).unwrap();
                e.u32(*skipped).unwrap();
            }
            Self::Stop { id } => e = of(3, OP_STOP, id),
        }
        finish(e)
    }

    pub(crate) fn decode(inner: &[u8]) -> R<Self> {
        let (mut d, fields, op) = open(inner)?;
        let d = &mut d;
        let id = HistoryId(fixed(d)?);
        let frame = match (op, fields) {
            (OP_OFFER, 5) => Self::Offer {
                id,
                texts: int(d)?,
                conversations: small(d)?,
            },
            (OP_REQ, 5) => Self::Req {
                id,
                at: take_at(d)?,
                got: int(d)?,
            },
            (OP_DONE, 6) => Self::Done {
                id,
                end: match int(d)? {
                    DONE => HistoryEnd::Done,
                    STOPPED => HistoryEnd::Stopped,
                    FULL => HistoryEnd::Full,
                    _ => return Err(invalid()),
                },
                got: int(d)?,
                skipped: small(d)?,
            },
            (OP_STOP, 3) => Self::Stop { id },
            _ => return Err(invalid()),
        };
        if *frame.inner() != *inner {
            return Err(invalid());
        }
        Ok(frame)
    }
}

impl HistoryReply {
    /// The canonical CBOR body, without the account envelope.
    pub(crate) fn inner(&self) -> Zeroizing<Vec<u8>> {
        let mut e;
        match self {
            Self::Page(page) => {
                e = start(5, RE_PAGE);
                e.array(page.items.len() as u64).unwrap();
                page.items.iter().for_each(|item| put_item(&mut e, item));
                put_maybe(&mut e, page.next.as_ref(), put_at);
                e.u32(page.failed).unwrap();
            }
            Self::Gone => e = start(2, RE_GONE),
            Self::Later => e = start(2, RE_LATER),
        }
        finish(e)
    }

    pub(crate) fn decode(inner: &[u8]) -> R<Self> {
        let (mut d, fields, op) = open(inner)?;
        let d = &mut d;
        let reply = match (op, fields) {
            (RE_PAGE, 5) => return take_page(d, inner).map(Self::Page),
            (RE_GONE, 2) => Self::Gone,
            (RE_LATER, 2) => Self::Later,
            _ => return Err(invalid()),
        };
        if *reply.inner() != *inner {
            return Err(invalid());
        }
        Ok(reply)
    }
}

/// Fills a page from `items`. Each comes with the place after it, where the next page goes on.
/// `end` is the place after all of them. An item that no page can carry is left out and counted.
pub(crate) fn page(
    items: impl Iterator<Item = (HistoryItem, HistoryAt)>,
    end: Option<HistoryAt>,
) -> HistoryPage {
    let mut page = HistoryPage {
        items: Vec::new(),
        next: None,
        failed: 0,
    };
    let mut used = 0;
    for (item, after) in items {
        let mut e = Encoder::new(Vec::new());
        put_item(&mut e, &item);
        let size = e.into_writer().len();
        if size > ROOM {
            page.failed += 1;
        } else if page.items.len() == PAGE_ITEMS || used + size > ROOM {
            // There is an item in the page, so `next` is a place.
            return page;
        } else {
            used += size;
            page.items.push(item);
        }
        page.next = Some(after);
    }
    page.next = end;
    page
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::account::{InstallationId, PeerId};
    use crate::mailbox::wire::{MailboxFrame, MailboxReply};
    use crate::message::types::ConversationId;

    const ID: HistoryId = HistoryId([0xaa; 16]);
    const TALK: ConversationId = ConversationId([0xbb; 32]);
    const PERSON: PeerId = PeerId([0xcd; 32]);
    const LAST: u64 = i64::MAX as u64;

    fn head(of: HeadOf) -> HistoryItem {
        HistoryItem::Head(HistoryHead {
            conversation: TALK,
            lamport_max: 300,
            last_at_ms: 1_800_000_000_000,
            of,
        })
    }
    fn direct() -> HistoryItem {
        head(HeadOf::Direct { peer: PERSON })
    }
    fn group(title: &str, name: &str) -> HistoryItem {
        let line = |lamport| StartLine {
            id: MessageId([4; 16]),
            lamport,
        };
        head(HeadOf::Group {
            title: title.into(),
            members: 50,
            left: true,
            names: vec![(PERSON, name.into()), (PeerId([1; 32]), String::new())],
            starts: vec![line(Some(7)), line(None)],
        })
    }
    fn plain_text(body: String) -> HistoryText {
        HistoryText {
            key: MessageKey {
                conversation: TALK,
                sender: PERSON,
                installation: InstallationId([0xab; 32]),
                id: MessageId([5; 16]),
            },
            kind: 1,
            lamport: 6,
            prev_hash: [7; 32],
            payload_hash: [8; 32],
            sent_at_ms: 9,
            recv_at_ms: 10,
            body,
            delivered_at_ms: None,
            read_at_ms: None,
            seen: false,
            over_mls: false,
            late: false,
            invite: None,
        }
    }
    fn text(body: String) -> HistoryItem {
        HistoryItem::Text(plain_text(body))
    }
    fn invite(body: usize, accepted_by: Option<MessageId>) -> HistoryItem {
        HistoryItem::Text(HistoryText {
            kind: 2,
            delivered_at_ms: Some(11),
            read_at_ms: Some(LAST),
            seen: true,
            over_mls: true,
            late: true,
            invite: Some(HistoryInvite {
                invite: vec![0xef; body],
                title: "hidden title".into(),
                names: vec!["hidden name".into()],
                count: 3,
                state: 1,
                accepted_by,
            }),
            ..plain_text("hidden text".into())
        })
    }
    fn places() -> [HistoryAt; 5] {
        [
            HistoryAt::Heads { after: None },
            HistoryAt::Heads {
                after: Some((TALK, u32::MAX)),
            },
            HistoryAt::Texts { before: None },
            HistoryAt::Texts {
                before: Some((LAST, 12)),
            },
            HistoryAt::Last { after: LAST },
        ]
    }
    fn frames() -> Vec<HistoryFrame> {
        let mut frames = vec![
            HistoryFrame::Offer {
                id: ID,
                texts: 8_214,
                conversations: 15,
            },
            HistoryFrame::Stop { id: ID },
        ];
        frames.extend(places().map(|at| HistoryFrame::Req {
            id: ID,
            at,
            got: 5_120,
        }));
        let ends = [HistoryEnd::Done, HistoryEnd::Stopped, HistoryEnd::Full];
        frames.extend(ends.map(|end| HistoryFrame::Done {
            id: ID,
            end,
            got: 8_214,
            skipped: 3,
        }));
        frames
    }
    fn replies() -> Vec<HistoryReply> {
        let items = vec![
            direct(),
            group("hidden title", "hidden name"),
            text("hidden text".into()),
            invite(300, None),
            invite(300, Some(MessageId([6; 16]))),
        ];
        let page = |items, next| {
            HistoryReply::Page(HistoryPage {
                items,
                next,
                failed: 2,
            })
        };
        let mut replies = vec![HistoryReply::Gone, HistoryReply::Later, page(items, None)];
        replies.extend(places().map(|at| page(Vec::new(), Some(at))));
        replies
    }

    #[test]
    fn every_history_message_reads_back_as_it_was() {
        for frame in frames() {
            let frame = MailboxFrame::History(frame);
            assert!(MailboxFrame::decode(&frame.inner()).unwrap() == frame);
            assert_eq!(frame.encode()[..3], [0x83, 1, 18]);
        }
        for reply in replies() {
            let reply = MailboxReply::History(reply);
            assert!(MailboxReply::decode(&reply.inner()).unwrap() == reply);
            assert_eq!(reply.encode()[..3], [0x83, 1, 18]);
        }
        // Written out by hand: another version must read the same bytes.
        let hex = |inner: &[u8]| data_encoding::HEXLOWER.encode(inner);
        let id = "50".to_owned() + &"aa".repeat(16);
        let req = HistoryFrame::Req {
            id: ID,
            at: HistoryAt::Texts {
                before: Some((300, 9)),
            },
            got: 5,
        };
        assert_eq!(hex(&req.inner()), format!("850111{id}830119012c0905"));
        let stop = HistoryFrame::Stop { id: ID };
        assert_eq!(hex(&stop.inner()), format!("830113{id}"));
        let empty = HistoryReply::Page(HistoryPage {
            items: Vec::new(),
            next: None,
            failed: 0,
        });
        assert_eq!(hex(&empty.inner()), "8501181880f600");
        assert_eq!(hex(&HistoryReply::Gone.inner()), "82011819");
        assert_eq!(hex(&HistoryReply::Later.inner()), "8201181a");
    }

    #[test]
    fn a_history_request_is_never_read_as_a_reply() {
        for frame in frames() {
            assert!(MailboxReply::decode(&frame.inner()).is_err());
            assert!(HistoryReply::decode(&frame.inner()).is_err());
        }
        for reply in replies() {
            assert!(MailboxFrame::decode(&reply.inner()).is_err());
            assert!(HistoryFrame::decode(&reply.inner()).is_err());
        }
    }

    /// Whether the bytes are read, and as what they are.
    fn frame_reads(inner: &[u8]) -> bool {
        MailboxFrame::decode(inner).is_ok_and(|frame| *frame.inner() == *inner)
    }
    fn reply_reads(inner: &[u8]) -> bool {
        MailboxReply::decode(inner).is_ok_and(|reply| *reply.inner() == *inner)
    }
    type Reads = fn(&[u8]) -> bool;
    fn messages() -> Vec<(Vec<u8>, Reads)> {
        let frames = frames()
            .into_iter()
            .map(|f| (f.inner().to_vec(), frame_reads as Reads));
        let replies = replies()
            .into_iter()
            .map(|r| (r.inner().to_vec(), reply_reads as Reads));
        frames.chain(replies).collect()
    }

    fn item_bytes(item: &HistoryItem) -> Vec<u8> {
        let mut e = Encoder::new(Vec::new());
        put_item(&mut e, item);
        e.into_writer()
    }
    /// A page as another build may send it: its items are any bytes.
    fn page_bytes(items: &[Vec<u8>], next: Option<HistoryAt>, failed: u32) -> Vec<u8> {
        let mut e = start(5, RE_PAGE);
        e.array(items.len() as u64).unwrap();
        e.writer_mut().extend(items.concat());
        put_maybe(&mut e, next.as_ref(), put_at);
        e.u32(failed).unwrap();
        e.into_writer()
    }
    fn read_page(inner: &[u8]) -> R<HistoryPage> {
        match MailboxReply::decode(inner)? {
            MailboxReply::History(HistoryReply::Page(page)) => Ok(page),
            _ => panic!("not a page"),
        }
    }
    /// Whether the item is read. If not, it must be left out of a page that is read.
    fn item_reads(item: Vec<u8>) -> bool {
        let inner = page_bytes(&[item], None, 0);
        let page = read_page(&inner).unwrap();
        assert_eq!(page.items.len() + page.failed as usize, 1);
        assert_eq!(page.failed == 0, reply_reads(&inner));
        page.failed == 0
    }

    #[test]
    fn what_is_not_canonical_is_refused() {
        for (inner, reads) in messages() {
            assert!(reads(&inner));
            assert!(!reads(&[&inner[..], &[0]].concat()), "trailing");
            let long = [&[0x98, inner[0] & 0x1f], &inner[1..]].concat();
            assert!(!reads(&long), "long array head");
            let endless = [&[0x9f], &inner[1..], &[0xff]].concat();
            assert!(!reads(&endless), "endless array");
            let version = [&inner[..1], &[2], &inner[2..]].concat();
            assert!(!reads(&version), "version 2");
        }
        // `got` as 5 and as a longer 5.
        let req = [&[0x85, 1, 17, 0x50][..], &[1; 16], &[0x82, 2, 0]].concat();
        assert!(frame_reads(&[&req[..], &[5]].concat()));
        assert!(!frame_reads(&[&req[..], &[0x18, 5]].concat()));

        // The frame of a page: the head of its items, `next` and `failed`, beside a wrong item.
        let page = |parts: [&[u8]; 3]| {
            let inner = [&[0x85, 1, 0x18, 24], parts[0], &[0], parts[1], parts[2]].concat();
            MailboxReply::decode(&inner).is_ok()
        };
        assert!(page([&[0x81], &[0x82, 2, 5], &[2]]));
        assert!(!page([&[0x98, 1], &[0x82, 2, 5], &[2]]), "long head");
        assert!(!page([&[0x9f], &[0xff, 0x82, 2, 5], &[2]]), "endless items");
        assert!(!page([&[0x82], &[0x82, 2, 5], &[2]]), "an item too few");
        assert!(!page([&[0x81], &[0x82, 2, 0x18, 5], &[2]]), "long place");
        assert!(!page([&[0x81], &[0x82, 3, 5], &[2]]), "unknown step");
        assert!(!page([&[0x81], &[0x82, 2, 5], &[0x18, 2]]), "long count");
        assert!(!page([
            &[0x81],
            &[0x82, 2, 5],
            &[0x1b, 0, 0, 0, 1, 0, 0, 0, 0]
        ]));
        assert!(!page([&[0x81], &[0x82, 2, 5], &[2, 0]]), "trailing");

        // An item is left out alone.
        let head = item_bytes(&direct());
        assert!(item_reads(head.clone()));
        assert!(
            !item_reads([&[0x85, 0x18, 0], &head[2..]].concat()),
            "long tag"
        );
        let lamport = [0x19, 1, 44];
        assert_eq!(head[36..39], lamport);
        let long = [&head[..36], &[0x1a, 0, 0, 1, 44], &head[39..]].concat();
        assert!(!item_reads(long), "long integer");
        assert!(!item_reads([&[0x98, 5], &head[1..]].concat()), "long head");
        assert!(
            !item_reads([&[0x9f], &head[1..], &[0xff]].concat()),
            "endless"
        );
        assert!(
            !item_reads([&[0x86], &head[1..], &[0]].concat()),
            "a field more"
        );

        let reads = |text: HistoryText| item_reads(item_bytes(&HistoryItem::Text(text)));
        for kind in 0..=9 {
            let text = HistoryText {
                kind,
                ..plain_text("a".into())
            };
            assert_eq!(reads(text), (1..=7).contains(&kind), "kind {kind}");
        }
        assert!(reads(plain_text("a".repeat(16_384))));
        assert!(!reads(plain_text("a".repeat(16_385))));
        assert!(!reads(plain_text("a".repeat(17 * 1_024))));
        let sent = |sent_at_ms| HistoryText {
            sent_at_ms,
            ..plain_text("a".into())
        };
        assert!(reads(sent(LAST)));
        assert!(!reads(sent(LAST + 1)));

        let reads = |title: usize, name: usize| {
            item_reads(item_bytes(&group(&"t".repeat(title), &"n".repeat(name))))
        };
        assert!(reads(128, 64));
        assert!(!reads(129, 64));
        assert!(!reads(128, 65));

        let reads = |change: fn(&mut HistoryText)| {
            let HistoryItem::Text(mut text) = invite(300, None) else {
                unreachable!()
            };
            change(&mut text);
            item_reads(item_bytes(&HistoryItem::Text(text)))
        };
        assert!(reads(|_| ()));
        assert!(reads(|text| text.invite = None));
        assert!(!reads(|text| text.kind = 1), "a card of another kind");
        assert!(!reads(|text| text.invite.as_mut().unwrap().invite.clear()));
        assert!(!reads(|text| text.invite.as_mut().unwrap().state = 3));
        assert!(!reads(
            |text| text.invite.as_mut().unwrap().title = "t".repeat(129)
        ));
        assert!(!reads(
            |text| text.invite.as_mut().unwrap().names = vec!["n".repeat(65)]
        ));
        assert!(!reads(
            |text| text.invite.as_mut().unwrap().names = vec!["n".into(); 51]
        ));

        let many = |item: Vec<u8>, count| read_page(&page_bytes(&vec![item; count], None, 0));
        assert_eq!(many(head.clone(), 512).unwrap().items.len(), 512);
        assert!(many(head, 513).is_err());
        assert_eq!(many(vec![0], 512).unwrap().failed, 512);
        assert!(many(vec![0], 513).is_err());
    }

    #[test]
    fn one_wrong_item_leaves_the_others() {
        let good = [direct(), text("hidden text".into())];
        let [first, last] = good.each_ref().map(item_bytes);
        let mut newer = plain_text("a".into());
        newer.kind = 8;
        let next = Some(HistoryAt::Last { after: 7 });
        for wrong in [
            // Unknown tags, the second with more fields than any item of this build.
            vec![0x82, 7, 0x61, b'a'],
            [&[0x98, 30, 3][..], &[0; 29]].concat(),
            item_bytes(&HistoryItem::Text(newer)),
            vec![0x80],
            vec![5],
            vec![0xf6],
        ] {
            let read = |items: &[Vec<u8>], failed| read_page(&page_bytes(items, next, failed));
            let items = [first.clone(), wrong.clone(), last.clone()];
            let page = read(&items, 2).unwrap();
            assert_eq!(page.items, good);
            assert_eq!((page.next, page.failed), (next, 3));
            // Nothing but wrong ones, and a count that cannot grow.
            let page = read(&[wrong.clone(), wrong], u32::MAX).unwrap();
            assert_eq!((page.items.len(), page.next), (0, next));
            assert_eq!(page.failed, u32::MAX);
        }
    }

    #[test]
    fn an_unknown_item_is_passed_over_whatever_is_in_it() {
        let read = |item: &[u8]| {
            let items = [item.to_vec(), item_bytes(&direct())];
            read_page(&page_bytes(&items, None, 0))
        };
        // `[_ {_ "a": [1, (_ h'07')]}, 1(1.5), {1: 2}]`
        let mixed = [
            0x9f, 0xbf, 0x61, b'a', 0x82, 1, 0x5f, 0x41, 7, 0xff, 0xff, 0xc1, 0xf9, 0x3e, 0, 0xa1,
            1, 2, 0xff,
        ];
        let deep = |head: u8, end: &[u8]| [&vec![head; 30_000][..], end].concat();
        for item in [
            &mixed[..],
            &deep(0x81, &[0]),
            &deep(0xc1, &[0]),
            &deep(0x9f, &[0xff; 30_000]),
        ] {
            let page = read(item).unwrap();
            assert_eq!((page.items, page.failed), (vec![direct()], 1));
        }
        for broken in [
            // Breaks where none belongs, and an endless array without one.
            &[0xff][..],
            &[0x82, 1, 0xff],
            &[0x9f, 0x82, 1, 0xff],
            &[0xbf, 1, 0xff],
            &[0xc1, 0xff],
            &[0x9f],
            // A reserved head, and an integer among the parts of a byte string.
            &[0x1c],
            &[0x5f, 1, 0xff],
            // Lengths with nothing behind them.
            &[0x9b, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff],
            &[0xbb, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff],
            &[0x5b, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff],
            &deep(0x81, &[]),
        ] {
            assert!(
                read(broken).is_err(),
                "{:02x?}",
                &broken[..broken.len().min(9)]
            );
        }
    }

    /// Whether `page` is `whole` without some items, which it counts.
    fn left_out(page: &MailboxReply, whole: &MailboxReply) -> bool {
        use HistoryReply::Page;
        use MailboxReply::History;
        let (History(Page(page)), History(Page(whole))) = (page, whole) else {
            return false;
        };
        let mut rest = whole.items.iter();
        page.items.len() < whole.items.len()
            && page.items.len() + page.failed as usize == whole.items.len() + whole.failed as usize
            && page
                .items
                .iter()
                .all(|item| rest.any(|other| other == item))
            && page.next == whole.next
    }

    #[test]
    fn damaged_bytes_never_panic_and_never_read_as_something_else() {
        for (inner, reads) in messages() {
            let whole = MailboxReply::decode(&inner);
            for at in 0..inner.len() {
                assert!(!reads(&inner[..at]), "cut at {at}");
                assert!(MailboxReply::decode(&inner[..at]).is_err(), "cut at {at}");
                for value in [inner[at] ^ (1 << (at % 8)), 0xff, 0x9b, 0x5b] {
                    let mut bad = inner.clone();
                    bad[at] = value;
                    let frame = MailboxFrame::decode(&bad);
                    assert!(frame.is_err() || frame_reads(&bad), "byte {at}");
                    if let Ok(reply) = MailboxReply::decode(&bad) {
                        let known = whole.as_ref().is_ok_and(|whole| left_out(&reply, whole));
                        assert!(known || reply_reads(&bad), "byte {at}");
                    }
                }
            }
        }
    }

    /// Items with their places. The place of the first one is 1.
    fn placed(
        items: impl IntoIterator<Item = HistoryItem>,
    ) -> impl Iterator<Item = (HistoryItem, HistoryAt)> {
        items
            .into_iter()
            .zip((1..).map(|after| HistoryAt::Last { after }))
    }
    fn reads_back(page: &HistoryPage) {
        let reply = HistoryReply::Page(page.clone());
        assert!(reply.inner().len() <= 61_434, "{} B", reply.inner().len());
        assert!(HistoryReply::decode(&reply.inner()).unwrap() == reply);
    }

    #[test]
    fn a_page_is_never_longer_than_a_frame() {
        let before = |n: u64| HistoryAt::Texts {
            before: Some((1_000 - n, n)),
        };
        let texts = (1..=10).map(|n| (text("a".repeat(16_384)), before(n)));
        let part = page(texts, None);
        reads_back(&part);
        assert_eq!(part.items.len(), 3);
        assert_eq!(part.next, Some(before(3)));
        assert_eq!(part.failed, 0);

        // Every length around the limit, with the longest place and count beside it.
        let next = HistoryAt::Heads {
            after: Some((TALK, u32::MAX)),
        };
        let longest = (60_900..61_434)
            .rev()
            .map(|len| page([(invite(len, None), next)].into_iter(), Some(next)))
            .find(|page| page.failed == 0)
            .unwrap();
        assert_eq!(longest.items.len(), 1);
        let full = HistoryReply::Page(HistoryPage {
            failed: u32::MAX,
            ..longest
        });
        assert!((61_400..=61_434).contains(&full.inner().len()));
    }

    #[test]
    fn a_page_has_at_most_512_items() {
        let part = page(placed(vec![direct(); 600]), None);
        reads_back(&part);
        assert_eq!(part.items.len(), 512);
        assert_eq!(part.next, Some(HistoryAt::Last { after: 512 }));
        // Exactly full, and nothing after it.
        let end = Some(HistoryAt::Texts { before: None });
        let part = page(placed(vec![direct(); 512]), end);
        assert_eq!((part.items.len(), part.next), (512, end));
        assert_eq!(page(placed([]), None).next, None);
    }

    #[test]
    fn an_item_too_long_for_any_page_is_counted() {
        let end = Some(HistoryAt::Texts { before: None });
        for long_first in [true, false] {
            let mut items = vec![invite(61_440, None), text("a".into())];
            if !long_first {
                items.reverse();
            }
            let part = page(placed(items), end);
            reads_back(&part);
            assert_eq!((part.items.len(), part.failed), (1, 1));
            assert_eq!(part.next, end);
        }
        // One that was left out before the page was full is not asked for again.
        let long = |_| text("a".repeat(16_384));
        let items = (0..3)
            .map(long)
            .chain([invite(61_440, None)])
            .chain((0..2).map(long));
        let part = page(placed(items), None);
        assert_eq!((part.items.len(), part.failed), (3, 1));
        assert_eq!(part.next, Some(HistoryAt::Last { after: 4 }));
    }

    #[test]
    fn debug_shows_no_text_name_or_id() {
        let mut printed = String::new();
        for frame in frames() {
            printed += &format!("{frame:?} {frame:#?} ");
        }
        for reply in replies() {
            printed += &format!("{reply:?} {reply:#?} ");
            if let HistoryReply::Page(page) = reply {
                for item in page.items {
                    match item {
                        HistoryItem::Head(head) => printed += &format!("{head:?} {:?} ", head.of),
                        HistoryItem::Text(text) => {
                            printed += &format!("{text:?} {:?} ", text.invite)
                        }
                    }
                }
            }
        }
        // The ids, keys and texts of these fixtures, as numbers and as text.
        let numbers = [0xaa, 0xab, 0xbb, 0xcd, 0xef].map(|b: u8| b.to_string());
        for leak in numbers.into_iter().chain(["hidden".into()]) {
            assert!(!printed.contains(&leak), "{leak} in {printed}");
        }
        assert!(printed.contains("Offer") && printed.contains("8214"));
    }
}
