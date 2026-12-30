//! Frame kind 18: own-device sync requests and replies.
//!
//! Every inner body is canonical CBOR `[1, op, ...]` and at most `MAX_INNER` (61,434 B), so the
//! complete account envelope `auth::envelope(18, inner)` stays within the 61,440 B frame limit.
//! Requests use ops 0-6 and 16-19 and replies ops 8-15 and 24-26, so a request can never be read as
//! a reply. Decoding follows `mls::wire`: the size is checked before anything is parsed, byte
//! strings and text are borrowed (never allocated from a length claim) until their length is
//! checked, array lengths are bounded before any element is read, and the result must re-encode to
//! exactly the input. Ops from 16 on are read and written by `history::wire`, by the same rules but
//! for the items of a history page: one that cannot be read is left out. So is a contact's name.
use super::PAGE_MAX_ENTRIES;
use crate::account::invite::validate_name;
use crate::account::{InstallationId, PeerId};
use crate::history::wire::{self as history, HistoryFrame, HistoryReply};
use crate::message::push_store::MAX_HANDLE;
use crate::message::types::{ConversationId, MessageId, MessageKey};
use crate::mls::wire::MAX_INNER;
use crate::{CoreError, ErrorCode};
use minicbor::{Decoder, Encoder};
use zeroize::Zeroizing;

type R<T> = Result<T, CoreError>;

const VERSION: u64 = 1;

/// Largest `PlainRecord.body`.
pub(crate) const MAX_PLAIN_BODY: usize = 16_384;
/// `PlainRecord.kind` of a text message.
const PLAIN_TEXT: u64 = 1;

/// Bytes of a `SyncResp` carrying one entry that are not the entry itself, at worst:
/// `[1, 8, [entry], next_seq, more]` is 3 (array, version, op) + 1 (entries head) + 9 (`next_seq`
/// up to `i64::MAX`) + 1 (`more`).
const SYNC_RESP_FIXED: usize = 3 + 1 + 9 + 1;
/// Bytes of a `Frame` entry that are not its body, at worst: `[seq, conversation, peer, install,
/// recorded_at, [1, body]]` is 1 + 9 + 34 + 34 + 34 + 9 + 1 (body array) + 1 (tag) + 3 (bstr head
/// for 256..=65,535 B).
const ENTRY_FIXED: usize = 1 + 9 + 34 + 34 + 34 + 9 + 1 + 1 + 3;
/// Largest `EntryBody::Frame` body for which one `LogEntry` still encodes inside one `SyncResp`
/// page within `MAX_INNER`. `record` refuses larger bodies.
pub(crate) const MAX_ENTRY_BODY: usize = MAX_INNER - SYNC_RESP_FIXED - ENTRY_FIXED;

const OP_SYNC_REQ: u64 = 0;
const OP_NOTIFY: u64 = 1;
const OP_PLAIN_REQ: u64 = 2;
const OP_HANDOFF: u64 = 3;
const OP_ANNOUNCE: u64 = 4;
const OP_TEXT_REQ: u64 = 5;
const OP_NAMES_REQ: u64 = 6;
const OP_SYNC_RESP: u64 = 8;
const OP_OK: u64 = 9;
const OP_PLAIN: u64 = 10;
const OP_NO_PLAIN: u64 = 11;
const OP_BUSY: u64 = 12;
const OP_REFUSED: u64 = 13;
const OP_TEXT: u64 = 14;
const OP_NAMES: u64 = 15;

/// Most names in one frame. A name takes at most 112 bytes: `[account, 64 bytes, time]` is
/// 1 + 34 + 66 + 9, in a byte string.
pub(crate) const PAGE_NAMES: usize = 500;

const BODY_FRAME: u64 = 1;
const BODY_DELIVERED: u64 = 2;
const BODY_HANDOFF_STOP: u64 = 3;
const BODY_HANDOFF_WITHDRAW: u64 = 4;

/// One log record of a mailbox.
#[derive(Clone, PartialEq, Eq)]
pub struct LogEntry {
    pub seq: u64,
    pub conversation: ConversationId,
    pub sender_peer: PeerId,
    pub sender_install: InstallationId,
    pub recorded_at_ms: u64,
    pub body: EntryBody,
}

#[derive(Clone, PartialEq, Eq)]
pub enum EntryBody {
    /// A kind 17 inner body.
    Frame(Vec<u8>),
    Delivered {
        msg_id: MessageId,
        receiver: InstallationId,
        at_ms: u64,
    },
    HandoffStop {
        msg_id: MessageId,
        class: u8,
        epoch: u64,
    },
    /// The origin cancelled the message (Ruling 26): a mailbox holding a ciphertext of it from
    /// that device stops trying it.
    HandoffWithdraw { msg_id: MessageId },
}

/// A decrypted message a mailbox hands back to an own device.
#[derive(Clone, PartialEq, Eq)]
pub struct PlainRecord {
    pub conversation: ConversationId,
    pub sender_peer: PeerId,
    pub sender_install: InstallationId,
    pub msg_id: MessageId,
    pub lamport: u64,
    pub prev_hash: [u8; 32],
    pub sent_at_ms: u64,
    /// 1 is Text.
    pub kind: u8,
    /// At most `MAX_PLAIN_BODY` bytes.
    pub body: String,
}

impl PlainRecord {
    pub(crate) fn key(&self) -> MessageKey {
        MessageKey {
            conversation: self.conversation,
            sender: self.sender_peer,
            installation: self.sender_install,
            id: self.msg_id,
        }
    }
}

/// A ciphertext an own device passes to a mailbox for delivery.
#[derive(Clone, PartialEq, Eq)]
pub struct HandoffEntry {
    pub conversation: ConversationId,
    pub peer: PeerId,
    pub msg_id: MessageId,
    pub ciphertext: Vec<u8>,
}

/// What a device calls a contact.
#[derive(Clone, PartialEq, Eq)]
pub struct ContactName {
    pub peer: PeerId,
    /// Empty: the contact has no name there.
    pub name: String,
    /// When the person chose it (ms), 0 if that is not known.
    pub named_at: u64,
}

fn name_inner(name: &ContactName) -> Zeroizing<Vec<u8>> {
    let mut e = Encoder::new(Vec::new());
    e.array(3).unwrap().bytes(&name.peer.0).unwrap();
    e.str(&name.name).unwrap().u64(name.named_at).unwrap();
    finish(e)
}
fn read_name(bytes: &[u8]) -> Option<ContactName> {
    let mut d = Decoder::new(bytes);
    if array(&mut d, 3).ok()? != 3 {
        return None;
    }
    let peer = peer(&mut d).ok()?;
    let name = d.str().ok().filter(|name| validate_name(name).is_ok())?;
    let name = ContactName {
        peer,
        name: name.to_owned(),
        named_at: int(&mut d).ok()?,
    };
    (*name_inner(&name) == *bytes).then_some(name)
}
fn names_inner(op: u64, items: &[impl AsRef<[u8]>]) -> Zeroizing<Vec<u8>> {
    let mut e = start(3, op);
    e.array(items.len() as u64).unwrap();
    for item in items {
        e.bytes(item.as_ref()).unwrap();
    }
    finish(e)
}
fn put_names(op: u64, names: &[ContactName]) -> Zeroizing<Vec<u8>> {
    names_inner(op, &names.iter().map(name_inner).collect::<Vec<_>>())
}
/// Reads the names in `inner` after its op. One that this device would not take from the person
/// either, or cannot read, is left out.
fn take_names(d: &mut Decoder<'_>, op: u64, inner: &[u8]) -> R<Vec<ContactName>> {
    let mut raw = Vec::new();
    for _ in 0..array(d, PAGE_NAMES)? {
        raw.push(d.bytes().map_err(|_| invalid())?);
    }
    if *names_inner(op, &raw) != *inner {
        return Err(invalid());
    }
    Ok(raw.into_iter().filter_map(read_name).collect())
}

/// A request sent to another own device.
#[derive(Clone, PartialEq, Eq)]
pub enum MailboxFrame {
    SyncReq { since_seq: u64 },
    Notify { head_seq: u64 },
    PlainReq { seq: u64 },
    /// The text itself, whether the log still has its entry or not. An older device answers
    /// `Busy`, as to anything it cannot read.
    TextReq(MessageKey),
    /// What the sender calls these contacts, at most `PAGE_NAMES` (`manager/names.rs`). An older
    /// device answers `Busy`.
    Names(Vec<ContactName>),
    /// One to `PAGE_MAX_ENTRIES` entries.
    Handoff { entries: Vec<HandoffEntry> },
    /// Whether the sender is a mailbox, its own-device push handle (M7 spec 5.2; `None`: it has
    /// none), and whether it is a qualified mailbox (M8 spec 5.2). Sent as `[1, 4, mailbox,
    /// handle or null, true]` when qualified and as M7's `[1, 4, mailbox, handle or null]`
    /// otherwise; an M6 device's `[1, 4, mailbox]` decodes with no handle, and it, the M7 form
    /// and `[.., false]` as not qualified.
    Announce {
        mailbox: bool,
        handle: Option<Vec<u8>>,
        qualified: bool,
    },
    /// About a hand-over of past conversations. An older device answers `Busy`.
    History(HistoryFrame),
}

/// Fields of the `Announce` this version sends when qualified, and the most it reads.
const ANNOUNCE_FIELDS: u64 = 5;

/// The first `fields` fields of an `Announce` (3 to `ANNOUNCE_FIELDS`, the forms M6, M7 and M8
/// send).
fn announce_inner(
    fields: u64,
    mailbox: bool,
    handle: Option<&[u8]>,
    qualified: bool,
) -> Zeroizing<Vec<u8>> {
    let mut e = start(fields, OP_ANNOUNCE);
    e.bool(mailbox).unwrap();
    if fields >= 4 {
        match handle {
            Some(handle) => e.bytes(handle).unwrap(),
            None => e.null().unwrap(),
        };
    }
    if fields >= 5 {
        e.bool(qualified).unwrap();
    }
    finish(e)
}

/// The answer to a [`MailboxFrame`].
#[derive(Clone, PartialEq, Eq)]
pub enum MailboxReply {
    SyncResp {
        entries: Vec<LogEntry>,
        next_seq: u64,
        more: bool,
    },
    Ok,
    Plain(PlainRecord),
    /// `seen`: it is read there, and that device shares what is read.
    Text {
        record: PlainRecord,
        payload_hash: [u8; 32],
        seen: bool,
    },
    /// Of the contacts in a `MailboxFrame::Names`, those with a name here that takes the place of
    /// the sender's.
    Names(Vec<ContactName>),
    NoPlain,
    Busy,
    /// The peer is not (or no longer) one of the account's devices.
    Refused,
    /// The answer to a `MailboxFrame::History`.
    History(HistoryReply),
}

pub(crate) fn invalid() -> CoreError {
    CoreError::new(ErrorCode::InvalidMessage, "invalid_mailbox_frame")
}
fn unsupported() -> CoreError {
    CoreError::new(
        ErrorCode::UnsupportedMessageVersion,
        "unsupported_message_version",
    )
}
/// An integer that fits an SQL INTEGER column.
pub(crate) fn int(d: &mut Decoder<'_>) -> R<u64> {
    let n = d.u64().map_err(|_| invalid())?;
    if n > i64::MAX as u64 {
        return Err(invalid());
    }
    Ok(n)
}
pub(crate) fn fixed<const N: usize>(d: &mut Decoder<'_>) -> R<[u8; N]> {
    d.bytes()
        .map_err(|_| invalid())?
        .try_into()
        .map_err(|_| invalid())
}
/// A non-empty byte string of at most `max` bytes, checked on the borrowed slice.
pub(crate) fn blob(d: &mut Decoder<'_>, max: usize) -> R<Vec<u8>> {
    let b = d.bytes().map_err(|_| invalid())?;
    if b.is_empty() || b.len() > max {
        return Err(invalid());
    }
    Ok(b.to_vec())
}
/// A definite array head of at most `max` items.
pub(crate) fn array(d: &mut Decoder<'_>, max: usize) -> R<usize> {
    let n = d.array().map_err(|_| invalid())?.ok_or_else(invalid)?;
    if n > max as u64 {
        return Err(invalid());
    }
    Ok(n as usize)
}
pub(crate) fn conversation(d: &mut Decoder<'_>) -> R<ConversationId> {
    Ok(ConversationId(fixed(d)?))
}
pub(crate) fn peer(d: &mut Decoder<'_>) -> R<PeerId> {
    Ok(PeerId(fixed(d)?))
}
pub(crate) fn install(d: &mut Decoder<'_>) -> R<InstallationId> {
    Ok(InstallationId(fixed(d)?))
}
fn msg_id(d: &mut Decoder<'_>) -> R<MessageId> {
    Ok(MessageId(fixed(d)?))
}

/// Starts an encoder at `[1, op, ...]` with `fields` array items in total.
pub(crate) fn start(fields: u64, op: u64) -> Encoder<Vec<u8>> {
    let mut e = Encoder::new(Vec::new());
    e.array(fields)
        .unwrap()
        .u64(VERSION)
        .unwrap()
        .u64(op)
        .unwrap();
    e
}
pub(crate) fn finish(e: Encoder<Vec<u8>>) -> Zeroizing<Vec<u8>> {
    Zeroizing::new(e.into_writer())
}
/// Checks size, array head, version and op before any field is read.
pub(crate) fn open(inner: &[u8]) -> R<(Decoder<'_>, u64, u64)> {
    if inner.len() > MAX_INNER {
        return Err(invalid());
    }
    let mut d = Decoder::new(inner);
    let fields = d.array().map_err(|_| invalid())?.ok_or_else(invalid)?;
    if d.u64().map_err(|_| invalid())? != VERSION {
        return Err(unsupported());
    }
    let op = d.u64().map_err(|_| invalid())?;
    Ok((d, fields, op))
}

fn encode_entry(e: &mut Encoder<Vec<u8>>, entry: &LogEntry) {
    e.array(6)
        .unwrap()
        .u64(entry.seq)
        .unwrap()
        .bytes(&entry.conversation.0)
        .unwrap()
        .bytes(&entry.sender_peer.0)
        .unwrap()
        .bytes(&entry.sender_install.0)
        .unwrap()
        .u64(entry.recorded_at_ms)
        .unwrap();
    encode_body(e, &entry.body);
}
fn encode_body(e: &mut Encoder<Vec<u8>>, body: &EntryBody) {
    match body {
        EntryBody::Frame(inner) => {
            e.array(2)
                .unwrap()
                .u64(BODY_FRAME)
                .unwrap()
                .bytes(inner)
                .unwrap();
        }
        EntryBody::Delivered {
            msg_id,
            receiver,
            at_ms,
        } => {
            e.array(4)
                .unwrap()
                .u64(BODY_DELIVERED)
                .unwrap()
                .bytes(&msg_id.0)
                .unwrap()
                .bytes(&receiver.0)
                .unwrap()
                .u64(*at_ms)
                .unwrap();
        }
        EntryBody::HandoffStop {
            msg_id,
            class,
            epoch,
        } => {
            e.array(4)
                .unwrap()
                .u64(BODY_HANDOFF_STOP)
                .unwrap()
                .bytes(&msg_id.0)
                .unwrap()
                .u8(*class)
                .unwrap()
                .u64(*epoch)
                .unwrap();
        }
        EntryBody::HandoffWithdraw { msg_id } => {
            e.array(2)
                .unwrap()
                .u64(BODY_HANDOFF_WITHDRAW)
                .unwrap()
                .bytes(&msg_id.0)
                .unwrap();
        }
    }
}
fn decode_entry(d: &mut Decoder<'_>) -> R<LogEntry> {
    if array(d, 6)? != 6 {
        return Err(invalid());
    }
    let seq = int(d)?;
    let conversation = conversation(d)?;
    let sender_peer = peer(d)?;
    let sender_install = install(d)?;
    let recorded_at_ms = int(d)?;
    let body = decode_body(d)?;
    Ok(LogEntry {
        seq,
        conversation,
        sender_peer,
        sender_install,
        recorded_at_ms,
        body,
    })
}
fn decode_body(d: &mut Decoder<'_>) -> R<EntryBody> {
    let items = array(d, 4)?;
    Ok(match (d.u64().map_err(|_| invalid())?, items) {
        (BODY_FRAME, 2) => EntryBody::Frame(blob(d, MAX_ENTRY_BODY)?),
        (BODY_DELIVERED, 4) => EntryBody::Delivered {
            msg_id: msg_id(d)?,
            receiver: install(d)?,
            at_ms: int(d)?,
        },
        (BODY_HANDOFF_STOP, 4) => EntryBody::HandoffStop {
            msg_id: msg_id(d)?,
            class: u8::try_from(d.u64().map_err(|_| invalid())?).map_err(|_| invalid())?,
            epoch: int(d)?,
        },
        (BODY_HANDOFF_WITHDRAW, 2) => EntryBody::HandoffWithdraw { msg_id: msg_id(d)? },
        _ => return Err(invalid()),
    })
}

/// The `mailbox_store.body` of a note (kind 2 `Delivered`, 3 `HandoffStop`, 4
/// `HandoffWithdraw`): the canonical CBOR of its `EntryBody` exactly as a `SyncResp` entry
/// carries it, `[tag, ...]` with the tag equal to the row's kind. `None` for a `Frame`, whose row
/// body is the kind 17 inner itself.
pub(crate) fn note_body(body: &EntryBody) -> Option<Vec<u8>> {
    if matches!(body, EntryBody::Frame(_)) {
        return None;
    }
    let mut e = Encoder::new(Vec::new());
    encode_body(&mut e, body);
    Some(e.into_writer())
}

/// Reads back a note row: `kind` must be its tag and `bytes` exactly its canonical encoding.
pub(crate) fn decode_note(kind: u64, bytes: &[u8]) -> R<EntryBody> {
    if kind == BODY_FRAME {
        return Err(invalid());
    }
    let mut d = Decoder::new(bytes);
    let body = decode_body(&mut d)?;
    let tag = match body {
        EntryBody::Frame(_) => BODY_FRAME,
        EntryBody::Delivered { .. } => BODY_DELIVERED,
        EntryBody::HandoffStop { .. } => BODY_HANDOFF_STOP,
        EntryBody::HandoffWithdraw { .. } => BODY_HANDOFF_WITHDRAW,
    };
    if tag != kind || d.position() != bytes.len() || note_body(&body).as_deref() != Some(bytes) {
        return Err(invalid());
    }
    Ok(body)
}

/// Writes the 9 fields of a record, which stand in the caller's array.
pub(crate) fn put_record(e: &mut Encoder<Vec<u8>>, record: &PlainRecord) {
    e.bytes(&record.conversation.0)
        .unwrap()
        .bytes(&record.sender_peer.0)
        .unwrap()
        .bytes(&record.sender_install.0)
        .unwrap()
        .bytes(&record.msg_id.0)
        .unwrap()
        .u64(record.lamport)
        .unwrap()
        .bytes(&record.prev_hash)
        .unwrap()
        .u64(record.sent_at_ms)
        .unwrap()
        .u8(record.kind)
        .unwrap()
        .str(&record.body)
        .unwrap();
}

/// Reads what `put_record` writes.
pub(crate) fn take_record(d: &mut Decoder<'_>) -> R<PlainRecord> {
    let conversation = conversation(d)?;
    let sender_peer = peer(d)?;
    let sender_install = install(d)?;
    let msg_id = msg_id(d)?;
    let lamport = int(d)?;
    let prev_hash = fixed(d)?;
    let sent_at_ms = int(d)?;
    if d.u64().map_err(|_| invalid())? != PLAIN_TEXT {
        return Err(invalid());
    }
    let body = d.str().map_err(|_| invalid())?;
    if body.len() > MAX_PLAIN_BODY {
        return Err(invalid());
    }
    Ok(PlainRecord {
        conversation,
        sender_peer,
        sender_install,
        msg_id,
        lamport,
        prev_hash,
        sent_at_ms,
        kind: PLAIN_TEXT as u8,
        body: body.to_owned(),
    })
}

impl MailboxFrame {
    /// The canonical CBOR body, without the account envelope.
    pub fn inner(&self) -> Zeroizing<Vec<u8>> {
        let mut e;
        match self {
            Self::SyncReq { since_seq } => {
                e = start(3, OP_SYNC_REQ);
                e.u64(*since_seq).unwrap();
            }
            Self::Notify { head_seq } => {
                e = start(3, OP_NOTIFY);
                e.u64(*head_seq).unwrap();
            }
            Self::PlainReq { seq } => {
                e = start(3, OP_PLAIN_REQ);
                e.u64(*seq).unwrap();
            }
            Self::TextReq(key) => {
                e = start(3, OP_TEXT_REQ);
                e.array(4)
                    .unwrap()
                    .bytes(&key.conversation.0)
                    .unwrap()
                    .bytes(&key.sender.0)
                    .unwrap()
                    .bytes(&key.installation.0)
                    .unwrap()
                    .bytes(&key.id.0)
                    .unwrap();
            }
            Self::Handoff { entries } => {
                e = start(3, OP_HANDOFF);
                e.array(entries.len() as u64).unwrap();
                for entry in entries {
                    e.array(4)
                        .unwrap()
                        .bytes(&entry.conversation.0)
                        .unwrap()
                        .bytes(&entry.peer.0)
                        .unwrap()
                        .bytes(&entry.msg_id.0)
                        .unwrap()
                        .bytes(&entry.ciphertext)
                        .unwrap();
                }
            }
            Self::Announce {
                mailbox,
                handle,
                qualified,
            } => {
                // Four fields while not qualified: what M7 reads (it refuses five).
                return announce_inner(
                    if *qualified { ANNOUNCE_FIELDS } else { 4 },
                    *mailbox,
                    handle.as_deref(),
                    *qualified,
                );
            }
            Self::Names(names) => return put_names(OP_NAMES_REQ, names),
            Self::History(frame) => return frame.inner(),
        }
        finish(e)
    }
    /// The complete kind 18 account envelope.
    pub fn encode(&self) -> Zeroizing<Vec<u8>> {
        Zeroizing::new(crate::account::auth::envelope(super::KIND, &self.inner()))
    }
    pub fn decode(inner: &[u8]) -> R<Self> {
        Self::decode_as(inner, ANNOUNCE_FIELDS)
    }
    /// `decode` as a device whose longest `Announce` has `announce_fields` fields: 4 for M7,
    /// which refuses the five-field form (M8 spec 5.2).
    fn decode_as(inner: &[u8], announce_fields: u64) -> R<Self> {
        let (mut d, fields, op) = open(inner)?;
        if history::REQUESTS.contains(&op) {
            return HistoryFrame::decode(inner).map(Self::History);
        }
        // An M6 `Announce` has no handle field (plan 2, kind 18 `Announce`), an M7 one no
        // `qualified`.
        let announce = op == OP_ANNOUNCE && (3..=announce_fields).contains(&fields);
        if fields != 3 && !announce {
            return Err(invalid());
        }
        let frame = match op {
            OP_SYNC_REQ => Self::SyncReq {
                since_seq: int(&mut d)?,
            },
            OP_NOTIFY => Self::Notify {
                head_seq: int(&mut d)?,
            },
            OP_PLAIN_REQ => Self::PlainReq { seq: int(&mut d)? },
            OP_TEXT_REQ => {
                if array(&mut d, 4)? != 4 {
                    return Err(invalid());
                }
                Self::TextReq(MessageKey {
                    conversation: conversation(&mut d)?,
                    sender: peer(&mut d)?,
                    installation: install(&mut d)?,
                    id: msg_id(&mut d)?,
                })
            }
            OP_NAMES_REQ => return take_names(&mut d, op, inner).map(Self::Names),
            OP_HANDOFF => {
                let n = array(&mut d, PAGE_MAX_ENTRIES)?;
                if n == 0 {
                    return Err(invalid());
                }
                let mut entries = Vec::with_capacity(n);
                for _ in 0..n {
                    if array(&mut d, 4)? != 4 {
                        return Err(invalid());
                    }
                    entries.push(HandoffEntry {
                        conversation: conversation(&mut d)?,
                        peer: peer(&mut d)?,
                        msg_id: msg_id(&mut d)?,
                        ciphertext: blob(&mut d, MAX_INNER)?,
                    });
                }
                Self::Handoff { entries }
            }
            OP_ANNOUNCE => {
                let mailbox = d.bool().map_err(|_| invalid())?;
                let handle = if fields < 4 {
                    None
                } else if d.datatype().map_err(|_| invalid())? == minicbor::data::Type::Null {
                    d.null().map_err(|_| invalid())?;
                    None
                } else {
                    Some(blob(&mut d, MAX_HANDLE)?)
                };
                let qualified = fields >= 5 && d.bool().map_err(|_| invalid())?;
                Self::Announce {
                    mailbox,
                    handle,
                    qualified,
                }
            }
            _ => return Err(invalid()),
        };
        let canonical = match &frame {
            Self::Announce {
                mailbox,
                handle,
                qualified,
            } => *announce_inner(fields, *mailbox, handle.as_deref(), *qualified) == *inner,
            _ => *frame.inner() == *inner,
        };
        if d.position() != inner.len() || !canonical {
            return Err(invalid());
        }
        Ok(frame)
    }
}

impl MailboxReply {
    /// The canonical CBOR body, without the account envelope.
    pub fn inner(&self) -> Zeroizing<Vec<u8>> {
        let mut e;
        match self {
            Self::SyncResp {
                entries,
                next_seq,
                more,
            } => {
                e = start(5, OP_SYNC_RESP);
                e.array(entries.len() as u64).unwrap();
                for entry in entries {
                    encode_entry(&mut e, entry);
                }
                e.u64(*next_seq).unwrap().bool(*more).unwrap();
            }
            Self::Ok => e = start(2, OP_OK),
            Self::Plain(record) => {
                e = start(11, OP_PLAIN);
                put_record(&mut e, record);
            }
            Self::Text {
                record,
                payload_hash,
                seen,
            } => {
                e = start(13, OP_TEXT);
                put_record(&mut e, record);
                e.bytes(payload_hash).unwrap().bool(*seen).unwrap();
            }
            Self::Names(names) => return put_names(OP_NAMES, names),
            Self::NoPlain => e = start(2, OP_NO_PLAIN),
            Self::Busy => e = start(2, OP_BUSY),
            Self::Refused => e = start(2, OP_REFUSED),
            Self::History(reply) => return reply.inner(),
        }
        finish(e)
    }
    /// The complete kind 18 account envelope.
    pub fn encode(&self) -> Zeroizing<Vec<u8>> {
        Zeroizing::new(crate::account::auth::envelope(super::KIND, &self.inner()))
    }
    pub fn decode(inner: &[u8]) -> R<Self> {
        let (mut d, fields, op) = open(inner)?;
        if history::REPLIES.contains(&op) {
            return HistoryReply::decode(inner).map(Self::History);
        }
        let reply = match (op, fields) {
            (OP_SYNC_RESP, 5) => {
                let n = array(&mut d, PAGE_MAX_ENTRIES)?;
                let mut entries = Vec::with_capacity(n);
                for _ in 0..n {
                    entries.push(decode_entry(&mut d)?);
                }
                Self::SyncResp {
                    entries,
                    next_seq: int(&mut d)?,
                    more: d.bool().map_err(|_| invalid())?,
                }
            }
            (OP_OK, 2) => Self::Ok,
            (OP_PLAIN, 11) => Self::Plain(take_record(&mut d)?),
            (OP_TEXT, 13) => Self::Text {
                record: take_record(&mut d)?,
                payload_hash: fixed(&mut d)?,
                seen: d.bool().map_err(|_| invalid())?,
            },
            (OP_NAMES, 3) => return take_names(&mut d, op, inner).map(Self::Names),
            (OP_NO_PLAIN, 2) => Self::NoPlain,
            (OP_BUSY, 2) => Self::Busy,
            (OP_REFUSED, 2) => Self::Refused,
            _ => return Err(invalid()),
        };
        if d.position() != inner.len() || *reply.inner() != *inner {
            return Err(invalid());
        }
        Ok(reply)
    }
}

/// Encoded size of `entry` inside a `SyncResp`.
fn entry_len(entry: &LogEntry) -> usize {
    let mut e = Encoder::new(Vec::new());
    encode_entry(&mut e, entry);
    e.into_writer().len()
}

/// Takes entries (in `seq` order) while the `SyncResp` that carries them stays within
/// `MAX_INNER` and `PAGE_MAX_ENTRIES`, always at least one. The flag says whether the iterator
/// still had an entry that did not fit. Sizes assume the worst-case `next_seq` and `more`, so the
/// real reply is never larger than measured here.
pub(crate) fn page(entries: impl Iterator<Item = LogEntry>) -> (Vec<LogEntry>, bool) {
    let mut entries = entries.peekable();
    let mut page = Vec::new();
    // `[1, 8, entries, next_seq, more]` without the entries array (head included).
    let fixed = SYNC_RESP_FIXED - 1;
    let mut body = 0;
    while let Some(next) = entries.peek() {
        let size = entry_len(next);
        let count = page.len() + 1;
        let head = if count < 24 { 1 } else { 2 };
        if !page.is_empty() && (count > PAGE_MAX_ENTRIES || fixed + head + body + size > MAX_INNER)
        {
            return (page, true);
        }
        body += size;
        page.extend(entries.next());
    }
    (page, false)
}

/// Splits `entries` (in order) into the entry lists of `Handoff` frames, each within
/// `MAX_INNER` and `PAGE_MAX_ENTRIES`. An entry too large for a frame of its own is left out.
pub(crate) fn handoff_batches(entries: Vec<HandoffEntry>) -> Vec<Vec<HandoffEntry>> {
    // `[1, 3, entries]` without the entries array head.
    const FIXED: usize = 3;
    let mut batches = Vec::new();
    let (mut batch, mut body) = (Vec::new(), 0);
    for entry in entries {
        let size = {
            let mut e = Encoder::new(Vec::new());
            e.array(4)
                .unwrap()
                .bytes(&entry.conversation.0)
                .unwrap()
                .bytes(&entry.peer.0)
                .unwrap()
                .bytes(&entry.msg_id.0)
                .unwrap()
                .bytes(&entry.ciphertext)
                .unwrap();
            e.into_writer().len()
        };
        let fits = |count: usize, body: usize| {
            let head = if count < 24 { 1 } else { 2 };
            count <= PAGE_MAX_ENTRIES && FIXED + head + body <= MAX_INNER
        };
        if !fits(1, size) {
            continue;
        }
        if !fits(batch.len() + 1, body + size) {
            batches.push(std::mem::take(&mut batch));
            body = 0;
        }
        body += size;
        batch.push(entry);
    }
    if !batch.is_empty() {
        batches.push(batch);
    }
    batches
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn handoff_batches_fit_one_frame_each_and_keep_order() {
        let entry = |n: u8, len: usize| HandoffEntry {
            conversation: ConversationId([n; 32]),
            peer: PeerId([2; 32]),
            msg_id: MessageId([n; 16]),
            ciphertext: vec![n; len],
        };
        // Two large ciphertexts cannot share a frame, one too large for any frame is left out,
        // and no frame carries more than 64 entries.
        let mut entries = vec![entry(1, 40_000), entry(2, 40_000), entry(3, MAX_INNER)];
        entries.extend((10..80).map(|n| entry(n, 100)));
        let batches = handoff_batches(entries);
        let sizes: Vec<usize> = batches.iter().map(Vec::len).collect();
        assert_eq!(sizes, [1, 64, 7]);
        let order: Vec<u8> = batches.iter().flatten().map(|e| e.msg_id.0[0]).collect();
        assert_eq!(order, [1, 2].into_iter().chain(10..80).collect::<Vec<_>>());
        for entries in batches {
            let frame = MailboxFrame::Handoff { entries };
            let inner = frame.inner();
            assert!(inner.len() <= MAX_INNER);
            assert!(MailboxFrame::decode(&inner).unwrap() == frame);
        }
    }

    fn named(n: u16, name: &str, named_at: u64) -> ContactName {
        let mut peer = [9; 32];
        peer[..2].copy_from_slice(&n.to_be_bytes());
        ContactName {
            peer: PeerId(peer),
            name: name.into(),
            named_at,
        }
    }

    #[test]
    fn a_full_page_of_the_longest_names_fits_a_frame() {
        let name = "한".repeat(21) + "a";
        let names: Vec<_> = (0..PAGE_NAMES as u16)
            .map(|n| named(n, &name, i64::MAX as u64))
            .collect();
        let frame = MailboxFrame::Names(names.clone());
        assert_eq!(frame.inner().len(), 3 + 3 + PAGE_NAMES * 112);
        assert!(frame.inner().len() <= MAX_INNER);
        assert!(MailboxFrame::decode(&frame.inner()).unwrap() == frame);
        let reply = MailboxReply::Names(names.clone());
        assert!(MailboxReply::decode(&reply.inner()).unwrap() == reply);
        // A request is no reply, and more than a page is not read.
        assert!(MailboxReply::decode(&frame.inner()).is_err());
        assert!(MailboxFrame::decode(&reply.inner()).is_err());
        let more = MailboxFrame::Names([names, vec![named(9999, "x", 1)]].concat());
        assert!(MailboxFrame::decode(&more.inner()).is_err());
        let none = MailboxReply::Names(Vec::new());
        assert_eq!(*none.inner(), [0x83, 0x01, 0x0f, 0x80]);
        assert!(MailboxReply::decode(&none.inner()).unwrap() == none);
    }

    #[test]
    fn a_bad_name_is_left_out_and_the_rest_are_read() {
        let good = [named(1, "민수", 7), named(2, "", 0), named(3, "끝", 0)];
        let bytes = |n: &ContactName| name_inner(n).to_vec();
        let mut newer = bytes(&good[0]);
        newer[0] = 0x84;
        newer.push(0);
        let items = [
            bytes(&good[0]),
            bytes(&named(4, &"x".repeat(65), 1)),
            bytes(&named(5, "two\nlines", 1)),
            bytes(&named(6, "late", u64::MAX)),
            bytes(&good[1]),
            newer,
            [bytes(&good[2]), vec![0]].concat(),
            Vec::new(),
            vec![0xff; 40],
            bytes(&good[2]),
        ];
        let read = MailboxFrame::decode(&names_inner(OP_NAMES_REQ, &items)).unwrap();
        assert!(read == MailboxFrame::Names(good.to_vec()));
        let read = MailboxReply::decode(&names_inner(OP_NAMES, &items)).unwrap();
        assert!(read == MailboxReply::Names(good.to_vec()));
    }

    /// The longest `Announce` an M7 decoder reads.
    const M7_ANNOUNCE_FIELDS: u64 = 4;

    fn announce(mailbox: bool, handle: Option<&[u8]>, qualified: bool) -> MailboxFrame {
        MailboxFrame::Announce {
            mailbox,
            handle: handle.map(<[u8]>::to_vec),
            qualified,
        }
    }

    #[test]
    fn announce_decodes_3_4_5_fields() {
        let decoded = |inner: &[u8]| MailboxFrame::decode(inner).unwrap();
        // M6 `[1, 4, mailbox]` and M7 `[1, 4, mailbox, handle or null]`: never qualified.
        assert!(decoded(&[0x83, 0x01, 0x04, 0xf5]) == announce(true, None, false));
        assert!(decoded(&[0x84, 0x01, 0x04, 0xf4, 0xf6]) == announce(false, None, false));
        assert!(
            decoded(&[0x84, 0x01, 0x04, 0xf5, 0x42, 7, 7]) == announce(true, Some(&[7, 7]), false)
        );
        // M8 `[1, 4, mailbox, handle or null, qualified]`.
        assert!(decoded(&[0x85, 0x01, 0x04, 0xf5, 0xf6, 0xf5]) == announce(true, None, true));
        assert!(
            decoded(&[0x85, 0x01, 0x04, 0xf5, 0x42, 7, 7, 0xf4])
                == announce(true, Some(&[7, 7]), false)
        );
        for bad in [
            // Six fields, a qualified that is null or a number, a handle too long, too few.
            &[0x86, 0x01, 0x04, 0xf5, 0xf6, 0xf5, 0xf5][..],
            &[0x85, 0x01, 0x04, 0xf5, 0xf6, 0xf6][..],
            &[0x85, 0x01, 0x04, 0xf5, 0xf6, 0x01][..],
            &[0x85, 0x01, 0x04, 0xf5, 0xf5][..],
            &[0x82, 0x01, 0x04][..],
            // Five fields of another op.
            &[0x85, 0x01, 0x00, 0x01, 0xf6, 0xf5][..],
        ] {
            let code = MailboxFrame::decode(bad).err().map(|e| e.code);
            assert_eq!(code, Some(ErrorCode::InvalidMessage), "{bad:02x?}");
        }
        let mut long = vec![0x85, 0x01, 0x04, 0xf5, 0x59, 0x04, 0x01];
        long.extend(std::iter::repeat_n(7, MAX_HANDLE + 1));
        long.push(0xf5);
        assert!(MailboxFrame::decode(&long).is_err());
    }

    #[test]
    fn announce_5_qualified_round_trip() {
        let longest = vec![9; MAX_HANDLE];
        for mailbox in [false, true] {
            for qualified in [false, true] {
                for handle in [None, Some(&longest[..])] {
                    let frame = announce(mailbox, handle, qualified);
                    let inner = frame.inner();
                    if qualified {
                        assert_eq!(inner[..3], [0x85, 0x01, 0x04]);
                        assert_eq!(inner[inner.len() - 1], 0xf5);
                    } else {
                        assert_eq!(inner[..3], [0x84, 0x01, 0x04]);
                    }
                    assert!(MailboxFrame::decode(&inner).unwrap() == frame);
                }
            }
        }
        assert_eq!(
            *announce(true, None, true).inner(),
            [0x85, 0x01, 0x04, 0xf5, 0xf6, 0xf5]
        );
        // What an M8 device that is not qualified never sends, it still reads.
        let five = [0x85, 0x01, 0x04, 0xf4, 0x41, 0x07, 0xf4];
        assert!(MailboxFrame::decode(&five).unwrap() == announce(false, Some(&[7]), false));
    }

    /// Controller decision on the Task 6 review: while not qualified, M8 sends the four-field
    /// form M7 reads, so an M7 own device keeps the mailbox flag and the push handle; only a
    /// qualified mailbox sends five fields, which M7 refuses (`Busy`).
    #[test]
    fn four_field_announce_while_not_qualified() {
        let m7 = |inner: &[u8]| MailboxFrame::decode_as(inner, M7_ANNOUNCE_FIELDS);
        for mailbox in [false, true] {
            for handle in [None, Some(&[7u8; 40][..])] {
                let frame = announce(mailbox, handle, false);
                let inner = frame.inner();
                assert_eq!(inner[0], 0x84, "four fields");
                assert!(m7(&inner).unwrap() == frame, "M7 reads all of it");
                let qualified = announce(mailbox, handle, true).inner();
                assert_eq!(qualified[0], 0x85);
                assert!(m7(&qualified).is_err());
            }
        }
        assert_eq!(
            *announce(true, Some(&[7]), false).inner(),
            [0x84, 0x01, 0x04, 0xf5, 0x41, 0x07]
        );
    }

    /// Spec 5.2's compatibility limit: an M7 device reads `Announce` of 3 or 4 fields only, so
    /// it refuses the five-field form and answers `Busy` (the decode error arm of the kind 18
    /// handler, account/manager/mailbox.rs). It never learns a mailbox's `qualified`.
    #[test]
    fn m7_decoder_shape_rejects_5_fields() {
        let m7 = |inner: &[u8]| MailboxFrame::decode_as(inner, M7_ANNOUNCE_FIELDS);
        let five = announce(true, Some(&[7]), true).inner();
        assert_eq!(m7(&five).err().map(|e| e.code), Some(ErrorCode::InvalidMessage));
        assert!(MailboxFrame::decode(&five).unwrap() == announce(true, Some(&[7]), true));
        // Even unqualified: the shape alone is refused (M8 sends it only when qualified).
        assert!(m7(&[0x85, 0x01, 0x04, 0xf4, 0xf6, 0xf4]).is_err());
        // What M6 and M7 send it still reads.
        assert!(m7(&[0x83, 0x01, 0x04, 0xf5]).unwrap() == announce(true, None, false));
        assert!(
            m7(&[0x84, 0x01, 0x04, 0xf5, 0x41, 0x07]).unwrap() == announce(true, Some(&[7]), false)
        );
    }

    #[test]
    fn note_bodies_round_trip_under_their_kind_only() {
        let delivered = EntryBody::Delivered {
            msg_id: MessageId([7; 16]),
            receiver: InstallationId([9; 32]),
            at_ms: 1_800_000_000_000,
        };
        let bytes = note_body(&delivered).unwrap();
        assert_eq!(bytes[..2], [0x84, 0x02], "[2, msg_id, receiver, at_ms]");
        assert!(decode_note(2, &bytes).unwrap() == delivered);
        // The tag is the row's kind: the same bytes are no other kind.
        assert!(decode_note(3, &bytes).is_err());
        assert!(decode_note(1, &bytes).is_err());
        // Trailing bytes, or anything not canonical, are refused.
        let mut longer = bytes.clone();
        longer.push(0);
        assert!(decode_note(2, &longer).is_err());
        assert!(decode_note(2, &bytes[..bytes.len() - 1]).is_err());
        let stop = EntryBody::HandoffStop {
            msg_id: MessageId([7; 16]),
            class: 2,
            epoch: 5,
        };
        assert!(decode_note(3, &note_body(&stop).unwrap()).unwrap() == stop);
        // Kind 4 (Ruling 26): `[4, msg_id]`, and it reads back under kind 4 only.
        let withdraw = EntryBody::HandoffWithdraw {
            msg_id: MessageId([7; 16]),
        };
        let bytes = note_body(&withdraw).unwrap();
        let mut expected = vec![0x82, 0x04, 0x50];
        expected.extend_from_slice(&[7; 16]);
        assert_eq!(bytes, expected);
        assert!(decode_note(4, &bytes).unwrap() == withdraw);
        assert!(decode_note(3, &bytes).is_err());
        assert!(decode_note(4, &bytes[..bytes.len() - 1]).is_err());
        // It travels in a `SyncResp` entry like the other notes.
        let resp = MailboxReply::SyncResp {
            entries: vec![LogEntry {
                seq: 4,
                conversation: ConversationId([1; 32]),
                sender_peer: PeerId([2; 32]),
                sender_install: InstallationId([3; 32]),
                recorded_at_ms: 5,
                body: withdraw,
            }],
            next_seq: 5,
            more: false,
        };
        assert!(MailboxReply::decode(&resp.inner()).unwrap() == resp);
        assert!(note_body(&EntryBody::Frame(vec![1])).is_none());
    }
}
