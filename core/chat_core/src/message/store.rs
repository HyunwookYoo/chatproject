use super::types::*;
use super::wire::{Frame, ReceiptFrame, ReceiptKind, TextFrame};
use crate::{
    CoreError, ErrorCode,
    account::{InstallationId, PeerId, contacts::Contact, storage::schema::LocalAccount},
    storage::worker::StorageHandle,
};
use rusqlite::{Connection, OptionalExtension, Row, Transaction, params};
use sha2::{Digest, Sha256};
use std::sync::{Arc, Mutex};
use zeroize::Zeroizing;
type R<T> = Result<T, CoreError>;
#[derive(Clone, Copy)]
pub(crate) struct Identity {
    pub peer: PeerId,
    pub installation: InstallationId,
}
#[derive(Clone)]
pub(crate) struct MessageRepo {
    storage: StorageHandle,
    identity: Identity,
}
/// Who a received application ciphertext came from (M6 spec 7): the account and device whose
/// session (or log entry) carried it, and that account's current devices. Any of those may have
/// sealed it; the MLS leaf that did is its sender.
pub(crate) struct OpenFrom {
    pub peer: PeerId,
    /// `None` for a push (M7): no device carried it.
    pub transport: Option<InstallationId>,
    pub allowed: Vec<InstallationId>,
    /// The own device whose log it came from (a pull), if it did: a text from the other account
    /// stored just now is marked for that pull's notification (Ruling 35).
    pub pull: Option<InstallationId>,
    /// The queue server this device uses (`None`: none): a received `QueueRef` is taken only
    /// on it (M8 spec 7.2).
    pub queue_url: Option<std::sync::Arc<str>>,
    /// A queue entry (M8 spec 3): no `Ack` tells its sender, so a text from the other account
    /// stored just now gets a `Delivered` receipt job, sent like a `Read` receipt (directly, or
    /// into the sender's queue).
    pub delivered_receipt: bool,
}
/// The relay stored for each device, by its transport key (`device_relay`).
pub(crate) type DeviceRelays = Vec<([u8; 32], String)>;
pub(crate) enum MessageDbOp {
    Observed(Box<MessageDbOp>),
    /// The user saw these received messages: conversation, keys, scheduler time (receipt jobs)
    /// and wall time (a `Read` receipt sealed now).
    MarkRead(ConversationId, Vec<MessageKey>, u64, u64),
    #[cfg(all(feature="test-hooks",debug_assertions))]
    RejectedPrepare(MessageKey, InstallationId, u64, PrepareTransition),
    Due(u64, Vec<PeerId>, [Option<DueCursor>; 2]),
    RecoverScheduler(u64),
    SettleCompleted(MessageKey),
    Defer(MessageKey, bool, u64),
    Cancel(MessageKey, u64),
    /// Cancels every text this installation sent to the peer still in the outbox, as `Cancel`
    /// does one (contact deletion, invite consent spec 13.2): peer, wall ms.
    CancelPeer(PeerId, u64),
    Retry(MessageKey, u64),
    ReleasePeer(PeerId, u64),
    /// What waits for its next try with this person is due (`mls_store::wake`): peer, scheduler time.
    Wake(PeerId, u64),
    ResetUnlaunched(MessageKey, PrepareToken),
    Receive(TextFrame, [u8; 32], u64, u64),
    Prepare(MessageKey, InstallationId, bool, u64, u64, PrepareTransition),
    Target(MessageKey, bool),
    ApplyReceipt(ReceiptFrame, PeerId, u64),
    Applied(ReceiptFrame, PeerId),
    AttemptOutcome(MessageKey, Option<BlockReason>, Option<ErrorCode>, bool),
    Open(PeerId, PeerId),
    Enqueue(PeerId, MessageId, String, u64),
    /// Codec 3 row -> MLS ciphertext (codec 2), `processed_ct` for the own ciphertext.
    Seal(MessageKey, u64),
    /// Seals the receipt this device owes for a received MLS message, if no attempt did yet
    /// (now): its sender's queue can then carry it (M8 spec 8.1).
    SealReceipt(MessageKey, u64),
    /// Seals every codec 3 row of the conversation, in lamport order.
    SealPending(ConversationId, u64),
    /// Holds every own text of the conversation that waits for a group (codec 3): `Blocked`
    /// until the user's retry. Receipts are not held.
    BlockPending(ConversationId, BlockReason),
    /// Seals a codec 2 row again. Counted (`reencrypts += 1`, the third time it fails) after a
    /// decrypt failure; not counted when only the epoch moved on under it (C1).
    Reencrypt(MessageKey, u64, bool),
    /// A received MLS application ciphertext: who it came from, conversation, ciphertext, now.
    OpenApp(OpenFrom, ConversationId, Vec<u8>, u64),
    MarkWaitingPeerUpdate(MessageKey, bool),
    /// The recipient installation `Ack`ed a sent `App` frame: delivered (now).
    MlsAcked(MessageKey, InstallationId, u64),
    /// The recipient could not open the sealed receipt for a received message: its next
    /// attempt seals it again.
    ResealReceipt(MessageKey),
    /// Test-hook builds: the M4-peer fixture's plaintext frame for a row awaiting encryption.
    #[cfg(all(feature = "test-hooks", debug_assertions))]
    M4Encode(MessageKey),
    /// Test-hook builds: seals a `PushHandle` or `QueueRef` (content, issued at) in the
    /// conversation's group as this device and returns the MLS ciphertext; only the ratchet
    /// changes.
    #[cfg(all(feature = "test-hooks", debug_assertions))]
    SealRouting(ConversationId, crate::mls::payload::Content, u64),
    MlsGroupOp(ConversationId, super::mls_group::GroupOp),
    /// A group conversation (M9).
    Group(ConversationId, super::group_store::GroupDbOp),
    /// The device log: pages, cursors, retention (M6).
    Mailbox(super::mailbox_store::MailboxDbOp),
    /// This device's push handles and their delivery (M7).
    Push(super::push_store::PushDbOp),
    /// This device's queues and the ones other devices announced (M8).
    Queue(super::queue_store::QueueDbOp),
    /// Past conversations that go to or come from another own device (M9b).
    History(super::history_store::HistoryDbOp),
    /// The outcome of a text's first attempt (`MlsAcked`, `AttemptOutcome`, or `Defer` of a
    /// text no device was reached for) with its push decision in the same transaction (M7 spec
    /// 6.1). Replies `Push(First)`.
    FirstAttempt(Box<MessageDbOp>, Box<super::push_store::FirstAttempt>),
    /// Notification items (M6) for texts just stored: per conversation, those of the keys that
    /// came from the other account and are still not seen here; and an item (maybe with no new
    /// message) for each conversation whose messages were read on another own device.
    NotifyItems(Vec<MessageKey>, Vec<ConversationId>),
    Messages(ConversationId, Option<MessageCursor>, u32),
    Conversations(Option<ConversationCursor>, u32),
    /// Every relay stored for a device this account keeps (`relay_store`).
    Relays,
    /// Stores the relay (as an invite carries it) of the device with this transport key, if the
    /// account keeps it. Replies `RelayStored`.
    RelaySeen([u8; 32], String),
}

impl MessageDbOp {
    /// Whether another operation follows at once, so that what is made of the result can wait for it. After
    /// the last entry that a turn takes, that is the one that reads the group again.
    pub(crate) fn has_more(&self) -> bool {
        match self {
            Self::Observed(op) => op.has_more(),
            Self::Group(_, op) => {
                use super::group_store::GroupDbOp::{Take, TakeQueued};
                matches!(op, Take { .. } | TakeQueued { .. })
            }
            _ => false,
        }
    }
}
#[cfg(all(feature = "test-hooks", debug_assertions))]
impl MessageDbOp {
    /// The operation's name, for the worker's timing counters.
    pub(crate) fn kind(&self) -> &'static str {
        match self {
            Self::Observed(op) | Self::FirstAttempt(op, _) => op.kind(),
            Self::MarkRead(..) => "MarkRead",
            Self::RejectedPrepare(..) => "RejectedPrepare",
            Self::Due(..) => "Due",
            Self::RecoverScheduler(..) => "RecoverScheduler",
            Self::SettleCompleted(..) => "SettleCompleted",
            Self::Defer(..) => "Defer",
            Self::Cancel(..) => "Cancel",
            Self::CancelPeer(..) => "CancelPeer",
            Self::Retry(..) => "Retry",
            Self::ReleasePeer(..) => "ReleasePeer",
            Self::Wake(..) => "Wake",
            Self::ResetUnlaunched(..) => "ResetUnlaunched",
            Self::Receive(..) => "Receive",
            Self::Prepare(..) => "Prepare",
            Self::Target(..) => "Target",
            Self::ApplyReceipt(..) => "ApplyReceipt",
            Self::Applied(..) => "Applied",
            Self::AttemptOutcome(..) => "AttemptOutcome",
            Self::Open(..) => "Open",
            Self::Enqueue(..) => "Enqueue",
            Self::Seal(..) => "Seal",
            Self::SealReceipt(..) => "SealReceipt",
            Self::SealPending(..) => "SealPending",
            Self::BlockPending(..) => "BlockPending",
            Self::Reencrypt(..) => "Reencrypt",
            Self::OpenApp(..) => "OpenApp",
            Self::MarkWaitingPeerUpdate(..) => "MarkWaitingPeerUpdate",
            Self::MlsAcked(..) => "MlsAcked",
            Self::ResealReceipt(..) => "ResealReceipt",
            Self::M4Encode(..) => "M4Encode",
            Self::SealRouting(..) => "SealRouting",
            Self::MlsGroupOp(..) => "MlsGroupOp",
            Self::Group(..) => "Group",
            Self::Mailbox(..) => "Mailbox",
            Self::Push(..) => "Push",
            Self::Queue(..) => "Queue",
            Self::History(..) => "History",
            Self::NotifyItems(..) => "NotifyItems",
            Self::Messages(..) => "Messages",
            Self::Conversations(..) => "Conversations",
            Self::Relays => "Relays",
            Self::RelaySeen(..) => "RelaySeen",
        }
    }
}

// Provenance of one Prepare, not authority to send. Only its SQL execution can
// become eligible; dropping a queued/rejected operation settles Pending too.
#[derive(Clone)]
pub(crate) struct PrepareToken(Arc<Mutex<PrepareState>>);
#[derive(Clone, Copy, PartialEq, Eq)]
enum PrepareState {
    Pending,
    RejectedWithoutMutation,
    EligibleForTransition,
}
pub(crate) struct PrepareTransition(PrepareToken);
impl PrepareToken {
    pub(crate) fn new() -> (Self, PrepareTransition) {
        let token = Self(Arc::new(Mutex::new(PrepareState::Pending)));
        (token.clone(), PrepareTransition(token))
    }
    fn eligible(&self) -> R<bool> {
        match *self.0.lock().unwrap() {
            PrepareState::Pending => Err(CoreError::new(ErrorCode::Busy, "prepare_pending")),
            PrepareState::RejectedWithoutMutation => Ok(false),
            PrepareState::EligibleForTransition => Ok(true),
        }
    }
}
impl PrepareTransition {
    fn eligible(&self) {
        *self.0.0.lock().unwrap() = PrepareState::EligibleForTransition;
    }
}
impl Drop for PrepareTransition {
    fn drop(&mut self) {
        let mut state = self.0.0.lock().unwrap();
        if *state == PrepareState::Pending {
            *state = PrepareState::RejectedWithoutMutation;
        }
    }
}

pub(super) fn invalid() -> CoreError {
    CoreError::new(ErrorCode::InvalidMessage, "invalid_message")
}
pub(crate) fn sql_error(e: rusqlite::Error) -> CoreError {
    if let rusqlite::Error::SqliteFailure(code, _) = e
        && code.code == rusqlite::ErrorCode::DiskFull
    {
        return CoreError::new(ErrorCode::StorageFull, "message_storage_full");
    }
    CoreError::new(ErrorCode::StorageUncertain, "message_storage_uncertain")
}
pub(super) fn integer(n: u64) -> R<i64> {
    n.try_into().map_err(|_| invalid())
}
fn limit(n: u32) -> R<i64> {
    if (1..=50).contains(&n) {
        Ok(i64::from(n))
    } else {
        Err(invalid())
    }
}
pub(crate) fn conversation_id(local: PeerId, peer: PeerId) -> R<ConversationId> {
    if local == peer {
        return Err(CoreError::new(
            ErrorCode::SelfConnection,
            "self_conversation",
        ));
    }
    let (a, b) = if local < peer {
        (local, peer)
    } else {
        (peer, local)
    };
    let mut hash = Sha256::new();
    hash.update(b"ChatProject/dm/v1");
    hash.update(a.0);
    hash.update(b.0);
    Ok(ConversationId(hash.finalize().into()))
}
const COLUMNS: &str = "conversation,sender_peer,sender_install,msg_id,lamport,sent_at_ms,body,outgoing,outcome,delivered_at_ms,read_at_ms,cancel_requested,block_reason,kind,
    (SELECT count(*) FROM group_read r WHERE r.conversation=message.conversation AND r.since<message.lamport AND r.lamport>=message.lamport AND r.person<>message.sender_peer)";
pub(super) fn uint(row: &Row<'_>, n: usize) -> rusqlite::Result<u64> {
    let value: i64 = row.get(n)?;
    value.try_into().map_err(|_| rusqlite::Error::InvalidQuery)
}
pub(super) fn bytes<const N: usize>(row: &Row<'_>, n: usize) -> rusqlite::Result<[u8; N]> {
    let b: Vec<u8> = row.get(n)?;
    b.try_into().map_err(|_| rusqlite::Error::InvalidQuery)
}
fn message_row(row: &Row<'_>) -> rusqlite::Result<MessageView> {
    let outcome: i64 = row.get(8)?;
    let delivered: Option<i64> = row.get(9)?;
    let read: Option<i64> = row.get(10)?;
    let cancel: bool = row.get(11)?;
    let state = if read.is_some() {
        DeliveryState::Read
    } else if delivered.is_some() {
        DeliveryState::Delivered
    } else if cancel {
        DeliveryState::Cancelled
    } else {
        match outcome {
            0 => DeliveryState::Queued,
            1 => DeliveryState::SentDirect,
            2 => DeliveryState::Blocked,
            3 => DeliveryState::Failed,
            _ => return Err(rusqlite::Error::InvalidQuery),
        }
    };
    Ok(MessageView {
        key: MessageKey {
            conversation: ConversationId(bytes(row, 0)?),
            sender: PeerId(bytes(row, 1)?),
            installation: InstallationId(bytes(row, 2)?),
            id: MessageId(bytes(row, 3)?),
        },
        lamport: uint(row, 4)?,
        sent_at_ms: uint(row, 5)?,
        body: row.get(6)?,
        outgoing: row.get(7)?,
        state,
        cancel_requested: cancel,
        block: match row.get::<_, Option<i64>>(12)? {
            None => None,
            Some(1) => Some(BlockReason::Account),
            Some(2) => Some(BlockReason::ContactRequired),
            Some(3) => Some(BlockReason::Storage),
            _ => return Err(rusqlite::Error::InvalidQuery),
        },
        kind: match row.get(13)? {
            TEXT_KIND => MessageKind::Text,
            INVITE_KIND | ANSWER_KIND => MessageKind::Invite,
            3 => MessageKind::Joined,
            4 => MessageKind::Left,
            5 => MessageKind::Removed,
            6 => MessageKind::Renamed,
            7 => MessageKind::Gap,
            8 => MessageKind::Start,
            _ => return Err(rusqlite::Error::InvalidQuery),
        },
        read_by: row.get(14)?,
    })
}
pub(super) fn find(c: &Connection, key: MessageKey) -> R<Option<MessageView>> {
    c.query_row(&format!("SELECT {COLUMNS} FROM message WHERE conversation=?1 AND sender_peer=?2 AND sender_install=?3 AND msg_id=?4"),
        params![key.conversation.0.as_slice(),key.sender.0.as_slice(),key.installation.0.as_slice(),key.id.0.as_slice()],message_row).optional().map_err(sql_error)
}
fn revision(c: &Connection) -> R<u64> {
    c.query_row(
        "SELECT message_revision FROM storage_meta WHERE singleton=1",
        [],
        |r| uint(r, 0),
    )
    .map_err(sql_error)
}
/// Cancels one own text not cancelled yet: no attempt starts again, its outbox job goes, and a
/// mailbox this device may have handed the ciphertext to stops trying it (Ruling 26).
pub(super) fn cancel_row(tx: &Transaction<'_>, key: MessageKey, now: u64) -> R<()> {
    tx.execute("UPDATE message SET cancel_requested=1 WHERE conversation=?1 AND sender_peer=?2 AND sender_install=?3 AND msg_id=?4",params![key.conversation.0.as_slice(),key.sender.0.as_slice(),key.installation.0.as_slice(),key.id.0.as_slice()]).map_err(sql_error)?;
    let queued=tx.execute("DELETE FROM outbox WHERE conversation=?1 AND sender_peer=?2 AND sender_install=?3 AND msg_id=?4",params![key.conversation.0.as_slice(),key.sender.0.as_slice(),key.installation.0.as_slice(),key.id.0.as_slice()]).map_err(sql_error)?;
    if queued>0 {
        super::mailbox_store::record_note(tx,key.conversation,key.sender,key.installation,&crate::mailbox::wire::EntryBody::HandoffWithdraw{msg_id:key.id},now)?;
    }
    touch(tx,&[key])
}
/// Notes that these messages changed: their conversation moves up in the list, unless they are
/// answers to invites, which nobody sees.
pub(super) fn touch(tx: &Transaction<'_>, keys: &[MessageKey]) -> R<()> {
    let revision = integer(bump(tx)?)?;
    for key in keys {
        tx.execute(
            &format!("UPDATE conversation SET change_revision=?5 WHERE id=?1 AND EXISTS(SELECT 1 FROM message WHERE conversation=?1 AND sender_peer=?2 AND sender_install=?3 AND msg_id=?4 AND kind<>{ANSWER_KIND})"),
            params![key.conversation.0.as_slice(),key.sender.0.as_slice(),key.installation.0.as_slice(),key.id.0.as_slice(),revision],
        )
        .map_err(sql_error)?;
    }
    Ok(())
}
pub(super) fn bump(tx: &Transaction<'_>) -> R<u64> {
    let next = revision(tx)?
        .checked_add(1)
        .filter(|n| *n <= i64::MAX as u64)
        .ok_or_else(invalid)?;
    tx.execute(
        "UPDATE storage_meta SET message_revision=?1 WHERE singleton=1",
        params![next as i64],
    )
    .map_err(sql_error)?;
    Ok(next)
}
pub(super) fn ensure_conversation(tx: &Transaction<'_>, id: ConversationId, peer: PeerId) -> R<()> {
    let kind: Option<u8> = tx
        .query_row(
            "SELECT kind FROM conversation WHERE id=?1",
            params![id.0.as_slice()],
            |r| r.get(0),
        )
        .optional()
        .map_err(sql_error)?;
    if kind == Some(2) {
        // `id` is made of the two accounts, and a group's id of its `Found`. So this is no group:
        // somebody invited to one under this id before the two people met.
        super::group_store::join::drop_false(tx, id)?;
        let rev = bump(tx)?;
        tx.execute(
            "UPDATE conversation SET kind=1,peer=?2,change_revision=?3 WHERE id=?1",
            params![id.0.as_slice(), peer.0.as_slice(), rev as i64],
        )
        .map_err(sql_error)?;
    }
    if kind.is_none() {
        let rev = bump(tx)?;
        tx.execute(
            "INSERT INTO conversation VALUES(?1,?2,0,?3,?4,0,1)",
            params![
                id.0.as_slice(),
                peer.0.as_slice(),
                [0u8; 32].as_slice(),
                rev as i64
            ],
        )
        .map_err(sql_error)?;
    }
    Ok(())
}
fn conversation(c: &Connection, id: ConversationId) -> R<ConversationView> {
    let (peer, unread, change): (Option<_>, u64, u64) = c
        .query_row(
            "SELECT peer,unread,change_revision FROM conversation WHERE id=?1",
            params![id.0.as_slice()],
            |r| Ok((r.get(0)?, uint(r, 1)?, uint(r, 2)?)),
        )
        .optional()
        .map_err(sql_error)?
        .ok_or_else(|| CoreError::new(ErrorCode::MessageNotFound, "conversation_not_found"))?;
    let last=c.query_row(&format!("SELECT {COLUMNS} FROM message WHERE conversation=?1 AND kind<>{ANSWER_KIND} ORDER BY lamport DESC,sender_install DESC,msg_id DESC LIMIT 1"),params![id.0.as_slice()],message_row).optional().map_err(sql_error)?;
    Ok(ConversationView {
        id,
        peer: peer.map(PeerId),
        group: match peer {
            Some(_) => None,
            None => Some(super::group_store::view::summary(c, id)?),
        },
        last,
        unread,
        change_revision: change,
    })
}
// The fault argument exists only in test-hook builds; the MLS operations always take one value.
#[cfg(all(feature = "test-hooks", debug_assertions))]
macro_rules! mls_fault { ($fault:ident) => { $fault }; }
#[cfg(not(all(feature = "test-hooks", debug_assertions)))]
macro_rules! mls_fault { ($fault:ident) => { () }; }
pub(crate) fn execute(
    c: &mut Connection,
    identity: Identity,
    local: &LocalAccount,
    op: MessageDbOp,
    #[cfg(all(feature = "test-hooks", debug_assertions))] fault: Option<
        crate::storage::worker::CommitFault,
    >,
) -> R<MessageDbReply> {
    #[cfg(all(feature = "test-hooks", debug_assertions))]
    if fault == Some(crate::storage::worker::CommitFault::WriteDenied)
        && op.faultable(identity)?
    {
        c.pragma_update(None, "query_only", true)
            .map_err(sql_error)?;
    }
    match op {
        MessageDbOp::Observed(op) => {
            let before = revision(c)?;
            let key = op.key(identity)?;
            let prior = key.map(|k| find(c, k)).transpose()?.flatten().map(|m| (m.state, m.cancel_requested, m.block));
            let cid = match &*op {
                MessageDbOp::Open(local, peer) => Some(conversation_id(*local, *peer)?),
                MessageDbOp::ReleasePeer(peer, _) | MessageDbOp::CancelPeer(peer, _) => {
                    Some(conversation_id(identity.peer, *peer)?)
                }
                MessageDbOp::MarkRead(id, ..) => Some(*id),
                MessageDbOp::SealPending(id, _) | MessageDbOp::BlockPending(id, _) => Some(*id),
                // Group operations that span conversations (deliveries, holds) pass a zero id.
                MessageDbOp::MlsGroupOp(id, _) | MessageDbOp::Group(id, _) => (id.0 != [0; 32]).then_some(*id),
                MessageDbOp::OpenApp(_, id, _, _) => Some(*id),
                MessageDbOp::Mailbox(super::mailbox_store::MailboxDbOp::ApplyNote { entry, .. }) => {
                    Some(entry.conversation)
                }
                MessageDbOp::Mailbox(super::mailbox_store::MailboxDbOp::StorePlain { record, .. }) => {
                    Some(record.conversation)
                }
                MessageDbOp::Mailbox(super::mailbox_store::MailboxDbOp::HandoffResult { conversation, .. }) => {
                    Some(*conversation)
                }
                _ => key.map(|k| k.conversation),
            };
            let reply = execute(c, identity, local, *op, #[cfg(all(feature="test-hooks",debug_assertions))] fault)?;
            let after = revision(c)?;
            // The device log's head after the operation: the actor tells the other own devices
            // when it moved (M6 `Notify`).
            let head = super::mailbox_store::high_water(c)?;
            let mut events = Vec::new();
            if after > before {
                let others = match &reply {
                    MessageDbReply::GroupDb(reply) => reply.others(),
                    MessageDbReply::History(super::history_store::HistoryDbReply::Took { changed, .. }) => changed.clone(),
                    _ => Vec::new(),
                };
                events.extend(others.into_iter().map(|conversation| crate::CoreEvent::MessagesChanged { revision: after, conversation }));
            }
            if after > before && let Some(conversation) = cid {
                events.push(crate::CoreEvent::MessagesChanged { revision: after, conversation });
                if let Some(key) = key && let Some(view) = find(c, key)?
                    && prior != Some((view.state, view.cancel_requested, view.block)) {
                    events.push(crate::CoreEvent::MessageStateChanged { revision: after, key, state: view.state, cancel_requested: view.cancel_requested });
                }
            }
            Ok(MessageDbReply::Observed(Box::new(reply), events, head))
        }
        MessageDbOp::MarkRead(id, keys, now, wall) => mark_read(c, identity, local, id, keys, (now, wall), #[cfg(all(feature="test-hooks",debug_assertions))] fault),
        #[cfg(all(feature="test-hooks",debug_assertions))]
        MessageDbOp::RejectedPrepare(key,receiver,now,transition) => {
            let state:Option<u64>=c.query_row("SELECT dispatch_state FROM outbox WHERE conversation=?1 AND sender_peer=?2 AND sender_install=?3 AND msg_id=?4",params![key.conversation.0.as_slice(),key.sender.0.as_slice(),key.installation.0.as_slice(),key.id.0.as_slice()],|r|uint(r,0)).optional().map_err(sql_error)?;
            if state!=Some(1) {return Err(invalid());}
            prepare(c,identity,key,receiver,false,now,transition,fault)
        }
        MessageDbOp::Retry(key, _) => {
            let peer=target(c,identity,key,false)?;
            release_blocked(c,peer,Some(key),#[cfg(all(feature="test-hooks",debug_assertions))] fault)?;
            super::mls_store::revive_capped(c,key,mls_fault!(fault))?;
            Ok(MessageDbReply::Message(find(c,key)?.ok_or_else(missing)?))
        }
        MessageDbOp::ReleasePeer(peer, _) => {
            release_blocked(c,peer,None,#[cfg(all(feature="test-hooks",debug_assertions))] fault)?;
            Ok(MessageDbReply::Done)
        }
        MessageDbOp::Wake(peer, now) => {
            super::mls_store::wake(c, conversation_id(identity.peer, peer)?, now, mls_fault!(fault))?;
            Ok(MessageDbReply::Done)
        }
        MessageDbOp::Cancel(key, now) => {
            let tx=c.transaction().map_err(sql_error)?;
            target(&tx,identity,key,false)?;
            if !find(&tx,key)?.ok_or_else(missing)?.cancel_requested {
                cancel_row(&tx,key,now)?;
            }
            let view=find(&tx,key)?.unwrap();
            commit(tx,#[cfg(all(feature="test-hooks",debug_assertions))] fault)?;
            Ok(MessageDbReply::Message(view))
        },
        MessageDbOp::CancelPeer(peer, now) => {
            let conversation=conversation_id(identity.peer,peer)?;
            let tx=c.transaction().map_err(sql_error)?;
            // Delivered or read rows are left as they are, even with an outbox row.
            let ids=tx.prepare("SELECT o.msg_id FROM outbox o JOIN message m USING(conversation,sender_peer,sender_install,msg_id) WHERE o.conversation=?1 AND o.sender_peer=?2 AND o.sender_install=?3 AND m.cancel_requested=0 AND m.delivered_at_ms IS NULL AND m.read_at_ms IS NULL")
                .and_then(|mut s|s.query_map(params![conversation.0.as_slice(),identity.peer.0.as_slice(),identity.installation.0.as_slice()],|r|bytes::<16>(r,0))?.collect::<rusqlite::Result<Vec<_>>>())
                .map_err(sql_error)?;
            if ids.is_empty() {return Ok(MessageDbReply::Done);}
            for id in ids {
                cancel_row(&tx,MessageKey{conversation,sender:identity.peer,installation:identity.installation,id:MessageId(id)},now)?;
            }
            commit(tx,#[cfg(all(feature="test-hooks",debug_assertions))] fault)?;
            Ok(MessageDbReply::Done)
        }
        MessageDbOp::Due(now, excluded, cursors) => due(c, identity, now, excluded, cursors),
        MessageDbOp::RecoverScheduler(now) => {
            release_waits(c, local, #[cfg(all(feature = "test-hooks", debug_assertions))] fault)?;
            let tx = c.transaction().map_err(sql_error)?;
            let now = integer(now)?;
            // Called only once by a new Manager before any local launch. A mailbox's outbox
            // waits at most its own cap (Ruling 7).
            let cap = integer(outbox_delay_cap(&tx)?)?;
            tx.execute("UPDATE outbox SET dispatch_state=CASE WHEN dispatch_state=1 THEN 0 ELSE dispatch_state END,next_retry_at_ms=?1+min(max(next_retry_at_ms-?1,0),retry_delay_ms,?2)",params![now,cap]).map_err(sql_error)?;
            tx.execute("UPDATE receipt_job SET next_retry_at_ms=?1+min(max(next_retry_at_ms-?1,0),300000)",params![now]).map_err(sql_error)?;
            // The wall clock may have been set back since.
            let held = now.saturating_add(integer(super::mls_group::WELCOME_HOLD_MS)?);
            tx.execute("UPDATE mls_delivery SET next_retry_at_ms=?1 WHERE kind=2 AND attempts=0 AND next_retry_at_ms>?1",params![held]).map_err(sql_error)?;
            tx.commit().map_err(sql_error)?;
            Ok(MessageDbReply::Done)
        }
        MessageDbOp::SettleCompleted(k) => {
            // Exact actor-owned completed launch. Never reconstruct a deleted job.
            let tx=c.transaction().map_err(sql_error)?;
            tx.execute("UPDATE outbox SET dispatch_state=0 WHERE conversation=?1 AND sender_peer=?2 AND sender_install=?3 AND msg_id=?4 AND dispatch_state=1",params![k.conversation.0.as_slice(),k.sender.0.as_slice(),k.installation.0.as_slice(),k.id.0.as_slice()]).map_err(sql_error)?;
            commit(tx,#[cfg(all(feature="test-hooks",debug_assertions))] fault)?;
            Ok(MessageDbReply::Done)
        }
        MessageDbOp::Defer(k, receipt, now) => defer(c, k, receipt, now, None, #[cfg(all(feature = "test-hooks", debug_assertions))] fault),
        MessageDbOp::ResetUnlaunched(k, provenance) => {
            if k.sender != identity.peer || k.installation != identity.installation {
                return Err(invalid());
            }
            // The FIFO worker has settled the original operation before this read.
            if !provenance.eligible()? {
                return Ok(MessageDbReply::Done);
            }
            let tx = c.transaction().map_err(sql_error)?;
            tx.execute("UPDATE outbox SET dispatch_state=0 WHERE conversation=?1 AND sender_peer=?2 AND sender_install=?3 AND msg_id=?4 AND dispatch_state=1 AND EXISTS(SELECT 1 FROM message m WHERE m.conversation=?1 AND m.sender_peer=?2 AND m.sender_install=?3 AND m.msg_id=?4 AND m.cancel_requested=0 AND m.delivered_at_ms IS NULL)",params![k.conversation.0.as_slice(),k.sender.0.as_slice(),k.installation.0.as_slice(),k.id.0.as_slice()]).map_err(sql_error)?;
            commit(
                tx,
                #[cfg(all(feature = "test-hooks", debug_assertions))]
                fault,
            )?;
            Ok(MessageDbReply::Done)
        }
        MessageDbOp::Receive(text, hash, now, schedule_now) => receive(
            c,
            identity,
            text,
            hash,
            now,
            schedule_now,
            #[cfg(all(feature = "test-hooks", debug_assertions))]
            fault,
        ),
        MessageDbOp::Target(key, true) => {
            let peer = target(c, identity, key, true)?;
            Ok(MessageDbReply::ReceiptPeer(peer, super::mls_store::received_over_mls(c, key)?))
        }
        MessageDbOp::Target(key, false) => {
            target(c, identity, key, false).map(MessageDbReply::Peer)
        }
        // A receipt for a message that came over MLS is sealed and goes back over MLS.
        MessageDbOp::Prepare(key, receiver, true, wall, now, _)
            if super::mls_store::received_over_mls(c, key)? =>
        {
            super::mls_store::prepare_receipt(c, identity, local, key, receiver, wall, now, mls_fault!(fault))
        }
        MessageDbOp::Prepare(key, receiver, receipt, _wall, now, transition) => prepare(
            c,
            identity,
            key,
            receiver,
            receipt,
            now,
            transition,
            #[cfg(all(feature = "test-hooks", debug_assertions))]
            fault,
        ),
        MessageDbOp::ApplyReceipt(r, peer, now) => apply_receipt(
            c,
            identity,
            r,
            peer,
            now,
            #[cfg(all(feature = "test-hooks", debug_assertions))]
            fault,
        ),
        MessageDbOp::Applied(r, peer) => applied(
            c,
            identity,
            r,
            peer,
            #[cfg(all(feature = "test-hooks", debug_assertions))]
            fault,
        ),
        MessageDbOp::AttemptOutcome(key, block, failure, written) => attempt_outcome(
            c,
            key,
            block,
            failure,
            written,
            None,
            #[cfg(all(feature = "test-hooks", debug_assertions))]
            fault,
        ),
        MessageDbOp::Open(local, peer) => {
            if local != identity.peer {
                return Err(CoreError::new(
                    ErrorCode::AccountRestricted,
                    "message_identity_mismatch",
                ));
            }
            let id = conversation_id(local, peer)?;
            let tx = c.transaction().map_err(sql_error)?;
            ensure_conversation(&tx, id, peer)?;
            let view = conversation(&tx, id)?;
            tx.commit().map_err(sql_error)?;
            Ok(MessageDbReply::Conversation(view))
        }
        MessageDbOp::Enqueue(peer, id, body, now) => {
            let cid = conversation_id(identity.peer, peer)?;
            let key = MessageKey {
                conversation: cid,
                sender: identity.peer,
                installation: identity.installation,
                id,
            };
            // Idempotency precedes body/time validation and quotas, including terminal rows.
            if let Some(original) = find(c, key)? {
                return if original.body == body {
                    Ok(MessageDbReply::Message(original))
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
            if body.len() > 16384 {
                return Err(CoreError::new(
                    ErrorCode::MessageTooLarge,
                    "message_text_too_large",
                ));
            }
            let now = integer(now)?;
            #[cfg(all(feature = "test-hooks", debug_assertions))]
            if fault == Some(crate::storage::worker::CommitFault::WriteDenied) {
                c.pragma_update(None, "query_only", true)
                    .map_err(sql_error)?;
            }
            let tx = c.transaction().map_err(sql_error)?;
            enqueue(&tx, key, peer, TEXT_KIND, body, None, now)?;
            let view = find(&tx, key)?.ok_or_else(invalid)?;
            #[cfg(all(feature = "test-hooks", debug_assertions))]
            if fault == Some(crate::storage::worker::CommitFault::BeforeCommit) {
                return Err(CoreError::new(
                    ErrorCode::StorageUncertain,
                    "message_storage_uncertain",
                ));
            }
            tx.commit().map_err(sql_error)?;
            #[cfg(all(feature = "test-hooks", debug_assertions))]
            if fault == Some(crate::storage::worker::CommitFault::AfterCommit) {
                return Err(CoreError::new(
                    ErrorCode::StorageUncertain,
                    "message_storage_uncertain",
                ));
            }
            Ok(MessageDbReply::Message(view))
        }
        MessageDbOp::Seal(key, now) => super::mls_store::seal(c, identity, local, key, now, mls_fault!(fault)),
        MessageDbOp::SealReceipt(key, now) => super::mls_store::seal_owed_receipt(c, identity, local, key, now, mls_fault!(fault)),
        MessageDbOp::SealPending(id, now) => super::mls_store::seal_pending(c, identity, local, id, now, mls_fault!(fault)),
        MessageDbOp::BlockPending(id, reason) => super::mls_store::block_pending(c, identity, id, reason, mls_fault!(fault)),
        MessageDbOp::Reencrypt(key, now, counted) => super::mls_store::reencrypt(c, identity, local, key, now, counted, mls_fault!(fault)),
        MessageDbOp::OpenApp(from, id, ciphertext, now) => super::mls_store::open_app(c, identity, local, &from, id, ciphertext, now, mls_fault!(fault)),
        MessageDbOp::MarkWaitingPeerUpdate(key, waiting) => super::mls_store::mark_waiting(c, identity, key, waiting, mls_fault!(fault)),
        MessageDbOp::MlsAcked(key, recipient, now) => super::mls_store::acked(c, identity, key, recipient, now, None, mls_fault!(fault)),
        MessageDbOp::FirstAttempt(op, mut first) => {
            let decide = Some(&mut *first);
            match *op {
                MessageDbOp::MlsAcked(key, recipient, now) => super::mls_store::acked(c, identity, key, recipient, now, decide, mls_fault!(fault))?,
                MessageDbOp::AttemptOutcome(key, block, failure, written) => attempt_outcome(c, key, block, failure, written, decide, #[cfg(all(feature = "test-hooks", debug_assertions))] fault)?,
                MessageDbOp::Defer(key, false, now) => defer(c, key, false, now, decide, #[cfg(all(feature = "test-hooks", debug_assertions))] fault)?,
                _ => return Err(invalid()),
            };
            let super::push_store::FirstAttempt {
                batch,
                open,
                pushed,
                ..
            } = *first;
            Ok(MessageDbReply::Push(
                super::push_store::PushDbReply::First {
                    batch,
                    open,
                    pushed,
                },
            ))
        }
        MessageDbOp::ResealReceipt(key) => super::mls_store::reseal_receipt(c, key, mls_fault!(fault)),
        #[cfg(all(feature = "test-hooks", debug_assertions))]
        MessageDbOp::M4Encode(key) => super::mls_store::m4_encode(c, identity, key),
        #[cfg(all(feature = "test-hooks", debug_assertions))]
        MessageDbOp::SealRouting(id, content, issued_at_ms) => super::mls_store::fixture_seal_routing(c, identity, local, id, content, issued_at_ms),
        MessageDbOp::MlsGroupOp(id, op) => super::mls_group::group_op(c, identity, local, id, op, mls_fault!(fault)),
        MessageDbOp::Mailbox(op) => super::mailbox_store::mailbox_op(c, identity, &local.contacts, op, mls_fault!(fault)),
        MessageDbOp::Push(op) => super::push_store::push_op(c, identity, local, op, mls_fault!(fault)),
        MessageDbOp::Queue(op) => super::queue_store::queue_op(c, identity, local, op, mls_fault!(fault)),
        MessageDbOp::History(op) => super::history_store::history_op(c, identity, local, op, mls_fault!(fault)),
        MessageDbOp::Group(id, op) => super::group_store::group_op(c, identity, local, id, op, mls_fault!(fault)),
        MessageDbOp::Relays => super::relay_store::load(c).map(MessageDbReply::Relays),
        MessageDbOp::RelaySeen(transport, relay) => {
            super::relay_store::store(c, local, transport, &relay).map(MessageDbReply::RelayStored)
        }
        MessageDbOp::NotifyItems(keys, read) => {
            let tx = c.transaction().map_err(sql_error)?;
            let items = notify_items(&tx, &local.contacts, &keys, &read)?;
            commit(tx,#[cfg(all(feature="test-hooks",debug_assertions))] fault)?;
            Ok(MessageDbReply::Notify(items))
        }
        MessageDbOp::Messages(id, before, n) => {
            let take = limit(n)?;
            let (lamport, install, msg) = match before {
                Some(b) => (integer(b.lamport)?, b.installation.0, b.id.0),
                None => (0, [0; 32], [0; 16]),
            };
            let mut q=c.prepare(&format!("SELECT {COLUMNS} FROM message WHERE conversation=?1 AND kind<>{ANSWER_KIND} AND (?2=0 OR (lamport,sender_install,msg_id)<(?3,?4,?5)) ORDER BY lamport DESC,sender_install DESC,msg_id DESC LIMIT ?6")).map_err(sql_error)?;
            let mut items = q
                .query_map(
                    params![
                        id.0.as_slice(),
                        before.is_some(),
                        lamport,
                        install.as_slice(),
                        msg.as_slice(),
                        take + 1
                    ],
                    message_row,
                )
                .map_err(sql_error)?
                .collect::<Result<Vec<_>, _>>()
                .map_err(sql_error)?;
            let more = items.len() > n as usize;
            items.truncate(n as usize);
            let next = if more {
                items.last().map(|m| MessageCursor {
                    lamport: m.lamport,
                    installation: m.key.installation,
                    id: m.key.id,
                })
            } else {
                None
            };
            Ok(MessageDbReply::Messages(MessagePage {
                revision: revision(c)?,
                items,
                next,
            }))
        }
        MessageDbOp::Conversations(before, n) => {
            let take = limit(n)?;
            let (change, id) = if let Some(b) = before {
                let current = conversation(c, b.id).map_err(|e| {
                    if e.code == ErrorCode::MessageNotFound {
                        invalid()
                    } else {
                        e
                    }
                })?;
                if current.change_revision != b.change_revision {
                    return Err(invalid());
                }
                (integer(b.change_revision)?, b.id.0)
            } else {
                (0, [0; 32])
            };
            // A group that the person gave up before getting in, or that only another own device had, is
            // no conversation. The row stays: a later invite goes on with it.
            let mut q=c.prepare("SELECT id FROM conversation c WHERE (?1=0 OR (change_revision,id)<(?2,?3)) AND NOT EXISTS(SELECT 1 FROM group_chat g WHERE g.conversation=c.id AND g.phase>0 AND g.joined_at_ms IS NULL AND NOT EXISTS(SELECT 1 FROM message m WHERE m.conversation=c.id)) ORDER BY change_revision DESC,id DESC LIMIT ?4").map_err(sql_error)?;
            let ids = q
                .query_map(
                    params![before.is_some(), change, id.as_slice(), take + 1],
                    |r| bytes::<32>(r, 0),
                )
                .map_err(sql_error)?
                .collect::<Result<Vec<_>, _>>()
                .map_err(sql_error)?;
            let more = ids.len() > n as usize;
            let items = ids
                .into_iter()
                .take(n as usize)
                .map(|id| conversation(c, ConversationId(id)))
                .collect::<R<Vec<_>>>()?;
            let next = if more {
                items.last().map(|c| ConversationCursor {
                    change_revision: c.change_revision,
                    id: c.id,
                })
            } else {
                None
            };
            Ok(MessageDbReply::Conversations(ConversationPage {
                revision: revision(c)?,
                items,
                next,
            }))
        }
    }
}
/// `message.kind` of what goes from person to person.
pub(super) const TEXT_KIND: u8 = 1;
pub(super) const INVITE_KIND: u8 = 2;
/// An answer to an invite. Its row is there for the way of a message only: it is never shown.
pub(super) const ANSWER_KIND: u8 = 9;

/// Puts a message of this installation into its 1:1 conversation with `peer` and into the outbox.
/// `content` is what is sealed when that is not the text `body`.
pub(super) fn enqueue(
    tx: &Transaction<'_>,
    key: MessageKey,
    peer: PeerId,
    kind: u8,
    body: String,
    content: Option<crate::mls::payload::Content>,
    now: i64,
) -> R<()> {
    let cid = key.conversation;
    ensure_conversation(tx, cid, peer)?;
    let (maximum, prev): (u64, Vec<u8>) = tx
        .query_row(
            "SELECT lamport_max,local_prev_hash FROM conversation WHERE id=?1",
            params![cid.0.as_slice()],
            |r| Ok((uint(r, 0)?, r.get(1)?)),
        )
        .map_err(sql_error)?;
    let lamport = maximum
        .checked_add(1)
        .filter(|n| *n <= i64::MAX as u64)
        .ok_or_else(invalid)?;
    let frame = TextFrame {
        key,
        lamport,
        prev_hash: prev.try_into().map_err(|_| invalid())?,
        sent_at_ms: now as u64,
        body,
    };
    // The canonical M4 text frame is never sent (the row is sealed with MLS), but its
    // hash is the message's `payload_hash` and chain hash, one rule for rows promoted
    // from M4 and rows made now: M4 receipts for promoted rows keep matching, and
    // `reconcile` checks a delivered row (outbox row gone) the same way for both.
    let (wire, hash) = frame.encode();
    if wire.len() > 61440 {
        return Err(CoreError::new(
            ErrorCode::MessageTooLarge,
            "message_frame_too_large",
        ));
    }
    let payload = content
        .map(|content| {
            crate::mls::payload::ChatMessage {
                msg_id: key.id,
                lamport,
                prev_hash: frame.prev_hash,
                sent_at_ms: frame.sent_at_ms,
                content,
            }
            .encode_padded()
        })
        .transpose()?;
    // The row is enqueued awaiting encryption (codec 3); it reserves the size it will
    // seal to, so sealing it later rarely finds the outbox full.
    let (count, bytes) = super::mls_store::outbox_usage(tx)?;
    let reserved = match &payload {
        Some(payload) => super::mls_store::sealed_bytes(payload.len()),
        None => super::mls_store::reserved_bytes(frame.body.len()),
    };
    if count >= 10_000 || bytes + reserved > super::mls_store::outbox_cap() {
        return Err(CoreError::new(ErrorCode::StorageFull, "message_queue_full"));
    }
    insert_outgoing(tx, &frame, &hash, 3, &[], kind, payload.as_ref().map(|p| p.as_slice()))?;
    tx.execute("UPDATE conversation SET lamport_max=?2,local_prev_hash=?3 WHERE id=?1",params![cid.0.as_slice(),lamport as i64,hash.as_slice()]).map_err(sql_error)?;
    touch(tx, &[key])
}
fn insert_outgoing(
    tx: &Transaction<'_>,
    frame: &TextFrame,
    hash: &[u8; 32],
    codec: u8,
    wire: &[u8],
    kind: u8,
    payload: Option<&[u8]>,
) -> R<()> {
    let k = frame.key;
    tx.execute(
        "INSERT INTO message VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?8,?9,1,0,NULL,NULL,1,0,NULL,NULL,?10,?11)",
        params![
            k.conversation.0.as_slice(),
            k.sender.0.as_slice(),
            k.installation.0.as_slice(),
            k.id.0.as_slice(),
            integer(frame.lamport)?,
            frame.prev_hash.as_slice(),
            hash.as_slice(),
            integer(frame.sent_at_ms)?,
            frame.body,
            [].as_slice() as &[u8],
            kind
        ],
    )
    .map_err(sql_error)?;
    tx.execute(
        "INSERT INTO outbox(conversation,sender_peer,sender_install,msg_id,codec,wire,attempts,retry_delay_ms,next_retry_at_ms,dispatch_state,payload) VALUES(?1,?2,?3,?4,?5,?6,0,1000,0,0,?7)",
        params![
            k.conversation.0.as_slice(),
            k.sender.0.as_slice(),
            k.installation.0.as_slice(),
            k.id.0.as_slice(),
            codec,
            wire,
            payload
        ],
    )
    .map_err(sql_error)?;
    Ok(())
}
/// Query the actual outcome after reopening before any further message work.
pub(crate) fn reconcile(c: &mut Connection, pending: PendingMessage) -> R<()> {
    let key = pending.key;
    if let Some(m) = find(c, key)? {
        let (prev,hash,wire):(Vec<u8>,Vec<u8>,Option<Vec<u8>>)=c.query_row("SELECT m.prev_hash,m.payload_hash,o.wire FROM message m LEFT JOIN outbox o USING(conversation,sender_peer,sender_install,msg_id) WHERE m.conversation=?1 AND m.sender_peer=?2 AND m.sender_install=?3 AND m.msg_id=?4",params![key.conversation.0.as_slice(),key.sender.0.as_slice(),key.installation.0.as_slice(),key.id.0.as_slice()],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?))).map_err(sql_error)?;
        let raw:Vec<u8>=c.query_row("SELECT attempted_receivers FROM message WHERE conversation=?1 AND sender_peer=?2 AND sender_install=?3 AND msg_id=?4",params![key.conversation.0.as_slice(),key.sender.0.as_slice(),key.installation.0.as_slice(),key.id.0.as_slice()],|r|r.get(0)).map_err(sql_error)?;
        receivers(&raw)?;
        // An MLS row (outbox codec 2/3, or a received row whose payload hash is the remembered
        // MLS ciphertext hash) is not an M4 frame: its wire is not the canonical M4 encoding. A
        // promoted M4 row keeps its canonical payload hash even after it is sealed.
        let mls:bool=c.query_row("SELECT EXISTS(SELECT 1 FROM outbox WHERE conversation=?1 AND sender_peer=?2 AND sender_install=?3 AND msg_id=?4 AND codec IN (2,3)) OR EXISTS(SELECT 1 FROM processed_ct WHERE codec=2 AND sender_peer=?2 AND sender_install=?3 AND hash=?5)",params![key.conversation.0.as_slice(),key.sender.0.as_slice(),key.installation.0.as_slice(),key.id.0.as_slice(),hash.as_slice()],|r|r.get(0)).map_err(sql_error)?;
        // A received text has no `processed_ct` row when another own device handed it over and it
        // is from before MLS (`came_here`): its hash, checked below, says that it is whole.
        if !m.outgoing && wire.is_some() {
            return Err(CoreError::new(
                ErrorCode::StorageCorrupt,
                "message_outcome_invalid",
            ));
        }
        let frame = TextFrame {
            key,
            lamport: m.lamport,
            prev_hash: prev.try_into().map_err(|_| invalid())?,
            sent_at_ms: m.sent_at_ms,
            body: m.body,
        };
        let (canonical, digest) = frame.encode();
        if (!mls && (digest.as_slice() != hash
            || wire.as_ref().is_some_and(|w| *w != *canonical)))
            || (m.outgoing
                && wire.is_none()
                && matches!(
                    m.state,
                    DeliveryState::Queued | DeliveryState::SentDirect | DeliveryState::Blocked
                ))
        {
            return Err(CoreError::new(
                ErrorCode::StorageCorrupt,
                "message_outcome_invalid",
            ));
        }
    }
    if pending
        .prebyte_attempt
        .as_ref()
        .map(PrepareToken::eligible)
        .transpose()?
        .unwrap_or(false)
    {
        c.execute("UPDATE outbox SET dispatch_state=0 WHERE conversation=?1 AND sender_peer=?2 AND sender_install=?3 AND msg_id=?4 AND dispatch_state=1 AND EXISTS(SELECT 1 FROM message m WHERE m.conversation=?1 AND m.sender_peer=?2 AND m.sender_install=?3 AND m.msg_id=?4 AND m.cancel_requested=0 AND m.delivered_at_ms IS NULL)",params![key.conversation.0.as_slice(),key.sender.0.as_slice(),key.installation.0.as_slice(),key.id.0.as_slice()]).map_err(sql_error)?;
    }
    Ok(())
}

#[cfg(all(feature = "test-hooks", debug_assertions))]
pub struct MessageFacts {
    pub messages: u64,
    pub jobs: u64,
    pub quota_bytes: u64,
    pub wire: Vec<u8>,
    pub hash: [u8; 32],
    pub prev_hash: [u8; 32],
    pub attempted_receivers: Vec<InstallationId>,
    pub receipt_jobs: u64,
    pub processed: u64,
    pub dispatch_state: Option<u64>,
    pub retry: Option<(u64, u64, u64)>,
    pub receipt_retry: Option<(u64, u64)>,
    /// The user saw the message on this device (or on another own device, M6).
    pub seen_local: bool,
}
#[cfg(all(feature = "test-hooks", debug_assertions))]
pub(crate) enum FixtureOp {
    SaturateAttempts(MessageKey, bool, tokio::sync::oneshot::Sender<R<()>>),
    Counts(tokio::sync::oneshot::Sender<R<(u64, u64, u64, u64)>>),
    Facts(MessageKey, tokio::sync::oneshot::Sender<R<MessageFacts>>),
    Fill(
        MessageKey,
        u64,
        Option<u64>,
        tokio::sync::oneshot::Sender<R<()>>,
    ),
    Delivered(MessageKey, tokio::sync::oneshot::Sender<R<()>>),
    Lamport(ConversationId, u64, tokio::sync::oneshot::Sender<R<()>>),
    OutboxRetry(MessageKey, u64, u64, u64, tokio::sync::oneshot::Sender<R<()>>),
    MlsPromote(MessageKey, tokio::sync::oneshot::Sender<R<()>>),
    MlsOutbox(MessageKey, tokio::sync::oneshot::Sender<R<super::mls_store::MlsOutbox>>),
    MlsState(ConversationId, tokio::sync::oneshot::Sender<R<super::mls_store::MlsState>>),
    MlsOutboxCap(Option<u64>, tokio::sync::oneshot::Sender<()>),
    MlsClearCommitFlag(ConversationId, tokio::sync::oneshot::Sender<R<()>>),
    /// Body of one queued delivery: conversation, recipient, kind, epoch.
    MlsDeliveryFrame(ConversationId, InstallationId, u8, u64, tokio::sync::oneshot::Sender<R<Option<Vec<u8>>>>),
    /// Queues (`Some(body, next_retry_at_ms)`) or deletes (`None`) one delivery row.
    MlsSetDelivery(ConversationId, InstallationId, u8, u64, Option<(Vec<u8>, u64)>, tokio::sync::oneshot::Sender<R<()>>),
    /// Optionally writes one raw `mls_kv` row into the global scope (key, value as given), then
    /// lists the labels of every global-scope row.
    MlsGlobalRows(Option<(Vec<u8>, Vec<u8>)>, tokio::sync::oneshot::Sender<R<Vec<String>>>),
    /// Writes one raw `mls_kv` row (key, value as given) into a conversation's scope.
    MlsPlantRow(ConversationId, Vec<u8>, Vec<u8>, tokio::sync::oneshot::Sender<R<()>>),
    MailboxState(tokio::sync::oneshot::Sender<R<super::mailbox_store::MailboxState>>),
    /// The database size: `page_count × page_size` (the M6 per-entry size measurement).
    DbBytes(tokio::sync::oneshot::Sender<R<u64>>),
    /// Records a `Frame` entry with this body at this time.
    MailboxRecord(Vec<u8>, u64, tokio::sync::oneshot::Sender<R<Option<u64>>>),
    /// Records a `Frame` entry of this conversation, sender account and installation.
    MailboxRecordAs(
        ConversationId,
        PeerId,
        InstallationId,
        Vec<u8>,
        u64,
        tokio::sync::oneshot::Sender<R<Option<u64>>>,
    ),
    /// Device, handoff and status-ahead rows of an installation at a time.
    MailboxSeed(InstallationId, u64, tokio::sync::oneshot::Sender<R<()>>),
    /// Records an installation as a mailbox device (or not) at a time.
    MailboxMark(InstallationId, bool, u64, tokio::sync::oneshot::Sender<R<()>>),
    /// Deletes one message row and the jobs that refer to it (as deleting its conversation
    /// would).
    DropMessage(MessageKey, tokio::sync::oneshot::Sender<R<()>>),
    /// Runs one statement and answers with its rows.
    Sql(String, tokio::sync::oneshot::Sender<R<Vec<Vec<rusqlite::types::Value>>>>),
    /// The `push_peer` rows and the number of `mailbox_notify` marks.
    PushPeerState(tokio::sync::oneshot::Sender<R<super::push_store::PushPeerState>>),
    /// This device's push rows (`push_local`, `push_tag`, `push_own`, `push_delivery`).
    PushState(tokio::sync::oneshot::Sender<R<super::push_store::PushState>>),
    /// The `queue_own` and `queue_peer` rows.
    QueueTables(tokio::sync::oneshot::Sender<R<super::queue_store::QueueTables>>),
    /// The `device_relay` rows, in transport key order.
    DeviceRelays(tokio::sync::oneshot::Sender<R<DeviceRelays>>),
    /// Deletes every `device_relay` row.
    DropDeviceRelays(tokio::sync::oneshot::Sender<R<()>>),
    /// `true`: every row written to `device_relay` is refused, also across reopens, until
    /// `false`. Deletes still run.
    DeviceRelayWriteFault(bool, tokio::sync::oneshot::Sender<R<()>>),
    /// `true`: `device_relay` is moved aside and a view that fails every read and write takes
    /// its name, also across reopens; `false` puts the table back.
    DeviceRelayReadFault(bool, tokio::sync::oneshot::Sender<R<()>>),
}
#[cfg(all(feature = "test-hooks", debug_assertions))]
pub(crate) fn fixture(c: &mut Connection, op: FixtureOp) {
    match op {
        FixtureOp::SaturateAttempts(k,receipt,reply) => {
            let table=if receipt {"receipt_job"} else {"outbox"};
            let result=c.execute(&format!("UPDATE {table} SET attempts=4294967295 WHERE conversation=?1 AND sender_peer=?2 AND sender_install=?3 AND msg_id=?4"),params![k.conversation.0.as_slice(),k.sender.0.as_slice(),k.installation.0.as_slice(),k.id.0.as_slice()]).map(|_|()).map_err(sql_error);
            let _=reply.send(result);
        }
        FixtureOp::Counts(reply) => {
            let result=c.query_row("SELECT (SELECT count(*) FROM message),(SELECT count(*) FROM processed_ct),(SELECT count(*) FROM receipt_job),message_revision FROM storage_meta WHERE singleton=1",[],|r|Ok((uint(r,0)?,uint(r,1)?,uint(r,2)?,uint(r,3)?))).map_err(sql_error);
            let _ = reply.send(result);
        }
        FixtureOp::Facts(key, tx) => {
            let result = (|| {
                let (messages,jobs,quota_bytes):(u64,u64,u64)=c.query_row("SELECT (SELECT count(*) FROM message),count(*),coalesce(sum(length(wire)),0) FROM outbox",[],|r|Ok((uint(r,0)?,uint(r,1)?,uint(r,2)?))).map_err(sql_error)?;
                let (hash,wire):([u8;32],Vec<u8>)=c.query_row("SELECT payload_hash,coalesce(o.wire,X'') FROM message m LEFT JOIN outbox o USING(conversation,sender_peer,sender_install,msg_id) WHERE conversation=?1 AND sender_peer=?2 AND sender_install=?3 AND msg_id=?4",params![key.conversation.0.as_slice(),key.sender.0.as_slice(),key.installation.0.as_slice(),key.id.0.as_slice()],|r|Ok((bytes(r,0)?,r.get(1)?))).map_err(sql_error)?;
                let (prev_hash,attempted):( [u8;32],Vec<u8>)=c.query_row("SELECT prev_hash,attempted_receivers FROM message WHERE conversation=?1 AND sender_peer=?2 AND sender_install=?3 AND msg_id=?4",params![key.conversation.0.as_slice(),key.sender.0.as_slice(),key.installation.0.as_slice(),key.id.0.as_slice()],|r|Ok((bytes(r,0)?,r.get(1)?))).map_err(sql_error)?;
                let (receipt_jobs,processed):(u64,u64)=c.query_row("SELECT (SELECT count(*) FROM receipt_job),(SELECT count(*) FROM processed_ct)",[],|r|Ok((uint(r,0)?,uint(r,1)?))).map_err(sql_error)?;
                let dispatch_state=c.query_row("SELECT dispatch_state FROM outbox WHERE conversation=?1 AND sender_peer=?2 AND sender_install=?3 AND msg_id=?4",params![key.conversation.0.as_slice(),key.sender.0.as_slice(),key.installation.0.as_slice(),key.id.0.as_slice()],|r|uint(r,0)).optional().map_err(sql_error)?;
                Ok(MessageFacts {
                    prev_hash,
                    attempted_receivers: receivers(&attempted)?,
                    retry: c.query_row("SELECT attempts,retry_delay_ms,next_retry_at_ms FROM outbox WHERE conversation=?1 AND sender_peer=?2 AND sender_install=?3 AND msg_id=?4",params![key.conversation.0.as_slice(),key.sender.0.as_slice(),key.installation.0.as_slice(),key.id.0.as_slice()],|r|Ok((uint(r,0)?,uint(r,1)?,uint(r,2)?))).optional().map_err(sql_error)?,
                    receipt_retry: c.query_row("SELECT attempts,next_retry_at_ms FROM receipt_job WHERE conversation=?1 AND sender_peer=?2 AND sender_install=?3 AND msg_id=?4 ORDER BY kind DESC LIMIT 1",params![key.conversation.0.as_slice(),key.sender.0.as_slice(),key.installation.0.as_slice(),key.id.0.as_slice()],|r|Ok((uint(r,0)?,uint(r,1)?))).optional().map_err(sql_error)?,
                    receipt_jobs,
                    processed,
                    dispatch_state,
                    seen_local: c.query_row("SELECT seen_local FROM message WHERE conversation=?1 AND sender_peer=?2 AND sender_install=?3 AND msg_id=?4",params![key.conversation.0.as_slice(),key.sender.0.as_slice(),key.installation.0.as_slice(),key.id.0.as_slice()],|r|r.get(0)).map_err(sql_error)?,
                    messages,
                    jobs,
                    quota_bytes,
                    wire,
                    hash,
                })
            })();
            let _ = tx.send(result);
        }
        FixtureOp::Fill(key, count, target, reply) => {
            let result = fill(c, key, count, target);
            let _ = reply.send(result);
        }
        FixtureOp::Lamport(id, value, reply) => {
            let result = integer(value).and_then(|v| {
                c.execute(
                    "UPDATE conversation SET lamport_max=?2 WHERE id=?1",
                    params![id.0.as_slice(), v],
                )
                .map(|_| ())
                .map_err(sql_error)
            });
            let _ = reply.send(result);
        }
        FixtureOp::OutboxRetry(k, attempts, delay, next, reply) => {
            let result = (|| {
                let (a, d, n) = (integer(attempts)?, integer(delay)?, integer(next)?);
                let changed = c.execute("UPDATE outbox SET attempts=?5,retry_delay_ms=?6,next_retry_at_ms=?7 WHERE conversation=?1 AND sender_peer=?2 AND sender_install=?3 AND msg_id=?4",params![k.conversation.0.as_slice(),k.sender.0.as_slice(),k.installation.0.as_slice(),k.id.0.as_slice(),a,d,n]).map_err(sql_error)?;
                if changed == 1 { Ok(()) } else { Err(missing()) }
            })();
            let _ = reply.send(result);
        }
        FixtureOp::MlsPromote(key, reply) => {
            let _ = reply.send(super::mls_store::fixture_promote(c, key));
        }
        FixtureOp::MlsOutbox(key, reply) => {
            let _ = reply.send(super::mls_store::fixture_outbox(c, key));
        }
        FixtureOp::MlsOutboxCap(cap, reply) => {
            super::mls_store::fixture_outbox_cap(cap);
            let _ = reply.send(());
        }
        FixtureOp::MlsState(id, reply) => {
            let _ = reply.send(super::mls_store::fixture_state(c, id));
        }
        FixtureOp::MlsClearCommitFlag(id, reply) => {
            let _ = reply.send(super::mls_store::fixture_clear_commit_flag(c, id));
        }
        FixtureOp::MlsDeliveryFrame(id, recipient, kind, epoch, reply) => {
            let result = integer(epoch).and_then(|epoch| {
                c.query_row(
                    "SELECT body FROM mls_delivery WHERE conversation=?1 AND recipient_install=?2 AND kind=?3 AND epoch=?4",
                    params![id.0.as_slice(), recipient.0.as_slice(), kind, epoch],
                    |r| r.get(0),
                )
                .optional()
                .map_err(sql_error)
            });
            let _ = reply.send(result);
        }
        FixtureOp::MlsGlobalRows(plant, reply) => {
            let result = (|| {
                if let Some((key, value)) = plant {
                    c.execute(
                        "INSERT OR REPLACE INTO mls_kv VALUES(zeroblob(32),?1,?2)",
                        params![key, value],
                    )
                    .map_err(sql_error)?;
                }
                let mut q = c
                    .prepare("SELECT key FROM mls_kv WHERE scope=zeroblob(32) ORDER BY rowid")
                    .map_err(sql_error)?;
                let keys = q
                    .query_map([], |r| r.get::<_, Vec<u8>>(0))
                    .map_err(sql_error)?
                    .collect::<Result<Vec<_>, _>>()
                    .map_err(sql_error)?;
                Ok(keys
                    .iter()
                    .map(|key| {
                        let len = key.first().copied().unwrap_or(0) as usize;
                        String::from_utf8_lossy(key.get(1..1 + len).unwrap_or_default()).into_owned()
                    })
                    .collect())
            })();
            let _ = reply.send(result);
        }
        FixtureOp::MlsPlantRow(id, key, value, reply) => {
            let result = c
                .execute(
                    "INSERT OR REPLACE INTO mls_kv VALUES(?1,?2,?3)",
                    params![id.0.as_slice(), key, value],
                )
                .map(|_| ())
                .map_err(sql_error);
            let _ = reply.send(result);
        }
        FixtureOp::MailboxState(reply) => {
            let _ = reply.send(super::mailbox_store::fixture_state(c));
        }
        FixtureOp::DbBytes(reply) => {
            // SQLCipher answers `PRAGMA page_size` itself; the table-valued forms read SQLite's.
            let _ = reply.send(
                c.query_row("SELECT page_count*page_size FROM pragma_page_count(),pragma_page_size()", [], |r| r.get::<_, i64>(0))
                    .map(|v| v as u64)
                    .map_err(sql_error),
            );
        }
        FixtureOp::MailboxRecord(body, now, reply) => {
            let _ = reply.send(super::mailbox_store::fixture_record(c, &body, now));
        }
        FixtureOp::MailboxRecordAs(conversation, peer, installation, body, now, reply) => {
            let ids = (conversation, peer, installation);
            let _ = reply.send(super::mailbox_store::fixture_record_as(c, ids, &body, now));
        }
        FixtureOp::MailboxSeed(installation, at, reply) => {
            let _ = reply.send(super::mailbox_store::fixture_seed(c, installation, at));
        }
        FixtureOp::MailboxMark(installation, mailbox, at, reply) => {
            let _ = reply.send(super::mailbox_store::fixture_mark(c, installation, mailbox, at));
        }
        FixtureOp::PushPeerState(reply) => {
            let _ = reply.send(super::push_store::fixture_peer_state(c));
        }
        FixtureOp::PushState(reply) => {
            let _ = reply.send(super::push_store::fixture_state(c));
        }
        FixtureOp::QueueTables(reply) => {
            let _ = reply.send(super::queue_store::fixture_state(c));
        }
        FixtureOp::DeviceRelays(reply) => {
            let _ = reply.send(super::relay_store::load(c));
        }
        FixtureOp::DropDeviceRelays(reply) => {
            let _ = reply.send(c.execute("DELETE FROM device_relay", []).map(|_| ()).map_err(sql_error));
        }
        FixtureOp::DeviceRelayWriteFault(on, reply) => {
            let sql = if on {
                "CREATE TRIGGER device_relay_insert_fault BEFORE INSERT ON device_relay
                     BEGIN SELECT RAISE(ABORT, 'device_relay_fault'); END;
                 CREATE TRIGGER device_relay_update_fault BEFORE UPDATE ON device_relay
                     BEGIN SELECT RAISE(ABORT, 'device_relay_fault'); END"
            } else {
                "DROP TRIGGER device_relay_insert_fault; DROP TRIGGER device_relay_update_fault"
            };
            let _ = reply.send(c.execute_batch(sql).map_err(sql_error));
        }
        FixtureOp::DeviceRelayReadFault(on, reply) => {
            // abs() of the smallest integer is an integer overflow, raised when the view is read.
            let sql = if on {
                "ALTER TABLE device_relay RENAME TO device_relay_aside;
                 CREATE VIEW device_relay(transport,relay) AS
                     SELECT NULL,NULL WHERE abs(-9223372036854775807-1)"
            } else {
                "DROP VIEW device_relay; ALTER TABLE device_relay_aside RENAME TO device_relay"
            };
            let _ = reply.send(c.execute_batch(sql).map_err(sql_error));
        }
        FixtureOp::Sql(sql, reply) => {
            let run = || -> rusqlite::Result<Vec<Vec<rusqlite::types::Value>>> {
                let mut statement = c.prepare(&sql)?;
                let columns = statement.column_count();
                statement
                    .query_map([], |row| (0..columns).map(|n| row.get(n)).collect())?
                    .collect()
            };
            let _ = reply.send(run().map_err(|e| CoreError::new(ErrorCode::InvalidMessage, e.to_string())));
        }
        FixtureOp::DropMessage(k, reply) => {
            let result = ["receipt_job", "mls_receipt", "outbox", "message"].iter().try_for_each(|table| {
                c.execute(&format!("DELETE FROM {table} WHERE conversation=?1 AND sender_peer=?2 AND sender_install=?3 AND msg_id=?4"), params![k.conversation.0.as_slice(), k.sender.0.as_slice(), k.installation.0.as_slice(), k.id.0.as_slice()]).map(|_| ()).map_err(sql_error)
            });
            let _ = reply.send(result);
        }
        FixtureOp::MlsSetDelivery(id, recipient, kind, epoch, row, reply) => {
            let result = (|| {
                let epoch = integer(epoch)?;
                match row {
                    Some((body, next)) => c.execute(
                        "INSERT OR REPLACE INTO mls_delivery VALUES(?1,?2,?3,?4,?5,0,?6)",
                        params![id.0.as_slice(), recipient.0.as_slice(), kind, epoch, body, integer(next)?],
                    ),
                    None => c.execute(
                        "DELETE FROM mls_delivery WHERE conversation=?1 AND recipient_install=?2 AND kind=?3 AND epoch=?4",
                        params![id.0.as_slice(), recipient.0.as_slice(), kind, epoch],
                    ),
                }
                .map(|_| ())
                .map_err(sql_error)
            })();
            let _ = reply.send(result);
        }
        FixtureOp::Delivered(key, reply) => {
            let result = (|| {
                let tx = c.transaction().map_err(sql_error)?;
                tx.execute("UPDATE message SET delivered_at_ms=1 WHERE conversation=?1 AND sender_peer=?2 AND sender_install=?3 AND msg_id=?4",params![key.conversation.0.as_slice(),key.sender.0.as_slice(),key.installation.0.as_slice(),key.id.0.as_slice()]).map_err(sql_error)?;
                tx.execute("DELETE FROM outbox WHERE conversation=?1 AND sender_peer=?2 AND sender_install=?3 AND msg_id=?4",params![key.conversation.0.as_slice(),key.sender.0.as_slice(),key.installation.0.as_slice(),key.id.0.as_slice()]).map_err(sql_error)?;
                let rev = bump(&tx)?;
                tx.execute(
                    "UPDATE conversation SET change_revision=?2 WHERE id=?1",
                    params![key.conversation.0.as_slice(), rev as i64],
                )
                .map_err(sql_error)?;
                tx.commit().map_err(sql_error)
            })();
            let _ = reply.send(result);
        }
    }
}
#[cfg(all(feature = "test-hooks", debug_assertions))]
fn fill(c: &mut Connection, key: MessageKey, count: u64, target: Option<u64>) -> R<()> {
    let tx = c.transaction().map_err(sql_error)?;
    let (mut jobs, mut total): (u64, u64) = tx
        .query_row(
            "SELECT count(*),coalesce(sum(length(wire)),0) FROM outbox",
            [],
            |r| Ok((uint(r, 0)?, uint(r, 1)?)),
        )
        .map_err(sql_error)?;
    let (mut lamport, prev): (u64, Vec<u8>) = tx
        .query_row(
            "SELECT lamport_max,local_prev_hash FROM conversation WHERE id=?1",
            params![key.conversation.0.as_slice()],
            |r| Ok((uint(r, 0)?, r.get(1)?)),
        )
        .map_err(sql_error)?;
    let mut prev: [u8; 32] = prev.try_into().map_err(|_| invalid())?;
    while jobs < count || target.is_some_and(|t| total < t) {
        lamport += 1;
        let mut frame = TextFrame {
            key: MessageKey {
                id: MessageId((lamport as u128 + 1000).to_be_bytes()),
                ..key
            },
            lamport,
            prev_hash: prev,
            sent_at_ms: 1,
            body: "x".repeat(if target.is_some() { 16384 } else { 1 }),
        };
        let (mut wire, mut hash) = frame.encode();
        if let Some(target) = target {
            let remaining = target - total;
            if remaining < wire.len() as u64 {
                let overhead = wire.len() - frame.body.len();
                let expected = (remaining as usize).saturating_sub(overhead);
                let mut found = false;
                for size in expected.saturating_sub(3).max(1)..=(expected + 3).min(16384) {
                    frame.body = "x".repeat(size);
                    (wire, hash) = frame.encode();
                    if wire.len() as u64 == remaining {
                        found = true;
                        break;
                    }
                }
                if !found {
                    return Err(invalid());
                }
            }
        }
        // Stand-in sealed rows (codec 2) of an exact wire size: the quota counts their frames.
        insert_outgoing(&tx, &frame, &hash, 2, &wire, TEXT_KIND, None)?;
        prev = hash;
        jobs += 1;
        total += wire.len() as u64;
    }
    let rev = bump(&tx)?;
    tx.execute(
        "UPDATE conversation SET lamport_max=?2,local_prev_hash=?3,change_revision=?4 WHERE id=?1",
        params![
            key.conversation.0.as_slice(),
            integer(lamport)?,
            prev.as_slice(),
            rev as i64
        ],
    )
    .map_err(sql_error)?;
    tx.commit().map_err(sql_error)
}
pub(crate) enum MessageDbReply {
    /// The reply, its events, and the device log's head (largest seq handed out) afterwards.
    Observed(Box<MessageDbReply>, Vec<crate::CoreEvent>, u64),
    Due(
        Vec<super::scheduler::Dispatch>,
        Vec<super::scheduler::Dispatch>,
        [Option<DueCursor>; 2],
    ),
    Receipt(ReceiptFrame),
    Prepared(Zeroizing<Vec<u8>>, Option<ReceiptFrame>),
    Peer(PeerId),
    Done,
    /// The conversation has no group that may be sealed in; nothing was sealed. Either it has none yet, or a
    /// device that has to go is still in it (`mls_group::someone_has_to_go`).
    NeedGroup(ConversationId),
    Sealed { ct_hash: [u8; 32] },
    Count(u64),
    /// The reply to send for a received MLS ciphertext.
    Opened(crate::mls::wire::MlsReply),
    /// A received MLS text that M4 would refuse: answered with an M4 `Reject(InvalidMessage)`.
    Rejected,
    /// The reply for a received MLS ciphertext that carried (or carried before) this text; true
    /// when the text came from the other account and was stored just now.
    OpenedText(crate::mls::wire::MlsReply, MessageKey, bool),
    /// An answer to an invite, stored just now, and what of it the group's log did not have.
    OpenedAnswer {
        reply: crate::mls::wire::MlsReply,
        key: MessageKey,
        answered: (crate::group::GroupId, Vec<crate::group::EntryHash>),
    },
    /// The reply for my `Read` receipt from another of my devices that made messages of the
    /// conversation read here just now (M6, spec 6.4), or ended its generic push notification
    /// (Ruling R21).
    OpenedRead(crate::mls::wire::MlsReply, ConversationId),
    /// The reply for a `PushHandle` of the other account's device `installation` (its MLS
    /// leaf) that just changed what `push_peer` holds for it in `conversation` (M7 spec 5.2).
    OpenedPushHandle {
        reply: crate::mls::wire::MlsReply,
        conversation: ConversationId,
        installation: InstallationId,
    },
    /// The account a receipt goes to, and whether the message came over MLS (its receipt may
    /// then go to any device of that account in the group).
    ReceiptPeer(PeerId, bool),
    /// A received MLS ciphertext of the current epoch (`epoch`) whose sender's ratchet is too far
    /// ahead of this device's view of it (C1). Nothing changed; only a new epoch can help.
    FarAhead { epoch: u64 },
    /// A received MLS ciphertext of the right account sealed by a leaf that is not one of its
    /// current devices (revoked or no longer listed since). Nothing changed; it is not taken.
    NotCurrent,
    Group(super::mls_group::GroupReply),
    GroupDb(super::group_store::GroupDbReply),
    Mailbox(super::mailbox_store::MailboxDbReply),
    Push(super::push_store::PushDbReply),
    Queue(super::queue_store::QueueDbReply),
    History(super::history_store::HistoryDbReply),
    Notify(Vec<crate::event::NotifyItem>),
    /// `MarkRead`: how many messages were read just now, and the conversation's notification
    /// item when the read changed what it shows (none otherwise; Ruling R21).
    Read(u64, Vec<crate::event::NotifyItem>),
    Conversation(ConversationView),
    Message(MessageView),
    Messages(MessagePage),
    Conversations(ConversationPage),
    Relays(DeviceRelays),
    /// `RelaySeen`: whether the relay was stored (`false`: no device this account keeps).
    RelayStored(bool),
    /// Test-hook builds: an MLS ciphertext a fixture sealed.
    #[cfg(all(feature = "test-hooks", debug_assertions))]
    Ciphertext(Vec<u8>),
}
impl MessageRepo {
    pub(crate) fn new(storage: StorageHandle, local: &LocalAccount) -> Self {
        Self {
            storage,
            identity: Identity {
                peer: local.keys.peer_id(),
                installation: local.device.installation_id(),
            },
        }
    }
    pub(crate) async fn due_hint(&self, now: u64) -> R<bool> {
        self.storage.due_hint(now).await
    }
    pub(crate) async fn retry_send(&self, key: MessageKey, now_ms: u64) -> R<MessageView> {
        match self.operation(MessageDbOp::Retry(key,now_ms)).await? {
            MessageDbReply::Message(view)=>Ok(view), _=>unreachable!()
        }
    }
    pub(crate) async fn cancel_send(&self, key: MessageKey, now_ms: u64) -> R<MessageView> {
        match self.operation(MessageDbOp::Cancel(key, now_ms)).await? {
            MessageDbReply::Message(view)=>Ok(view), _=>unreachable!()
        }
    }
    pub(crate) fn local_peer(&self) -> PeerId {
        self.identity.peer
    }
    pub(crate) async fn open_dm(&self, local: PeerId, peer: PeerId) -> R<ConversationView> {
        match self
            .storage
            .message(self.identity, MessageDbOp::Open(local, peer))
            .await?
        {
            MessageDbReply::Conversation(v) => Ok(v),
            _ => unreachable!(),
        }
    }
    pub(crate) async fn enqueue(
        &self,
        peer: PeerId,
        id: MessageId,
        body: String,
        now_ms: u64,
    ) -> R<MessageView> {
        match self
            .storage
            .message(self.identity, MessageDbOp::Enqueue(peer, id, body, now_ms))
            .await?
        {
            MessageDbReply::Message(v) => Ok(v),
            _ => unreachable!(),
        }
    }
    pub(crate) async fn load_messages(
        &self,
        id: ConversationId,
        before: Option<MessageCursor>,
        limit: u32,
    ) -> R<MessagePage> {
        match self
            .storage
            .message(self.identity, MessageDbOp::Messages(id, before, limit))
            .await?
        {
            MessageDbReply::Messages(v) => Ok(v),
            _ => unreachable!(),
        }
    }
    pub(crate) async fn list_conversations(
        &self,
        before: Option<ConversationCursor>,
        limit: u32,
    ) -> R<ConversationPage> {
        match self
            .storage
            .message(self.identity, MessageDbOp::Conversations(before, limit))
            .await?
        {
            MessageDbReply::Conversations(v) => Ok(v),
            _ => unreachable!(),
        }
    }
}

impl MessageDbOp {
    /// Operations that change stored state and so take an injected commit fault. Those that
    /// know their message up front are exactly the ones with a key; the MLS operations that
    /// learn it only after decrypting, or that act on a whole conversation, are listed.
    pub(crate) fn faultable(&self, identity: Identity) -> R<bool> {
        Ok(match self {
            Self::Observed(op) => return op.faultable(identity),
            Self::SealPending(..) | Self::BlockPending(..) | Self::OpenApp(..) => true,
            // The M4-peer fixture's frame is what its enqueue would have stored: not a step
            // of the attempt that fault tests interrupt.
            #[cfg(all(feature = "test-hooks", debug_assertions))]
            Self::M4Encode(_) | Self::SealRouting(..) => false,
            Self::MlsGroupOp(_, op) => op.writes(),
            Self::Group(_, op) => op.writes(),
            Self::Mailbox(op) => op.writes(),
            Self::Push(op) => op.writes(),
            Self::Queue(op) => op.writes(),
            Self::History(op) => op.writes(),
            Self::FirstAttempt(op, _) => return op.faultable(identity),
            _ => self.key(identity)?.is_some(),
        })
    }
    /// Test hooks: a received MLS application ciphertext (its message is known only inside).
    #[cfg(all(feature = "test-hooks", debug_assertions))]
    pub(crate) fn opens_app(&self) -> bool {
        match self {
            Self::Observed(op) => op.opens_app(),
            Self::OpenApp(..) => true,
            _ => false,
        }
    }
    pub(crate) fn key(&self, identity: Identity) -> R<Option<MessageKey>> {
        Ok(match self {
            Self::Observed(op) | Self::FirstAttempt(op, _) => return op.key(identity),
            Self::MarkRead(_, keys, ..) => keys.first().copied(),
            Self::Enqueue(peer, id, _, _) => Some(MessageKey {
                conversation: conversation_id(identity.peer, *peer)?,
                sender: identity.peer,
                installation: identity.installation,
                id: *id,
            }),
            Self::Receive(t, _, _, _) => Some(t.key),
            Self::Seal(k, _) | Self::SealReceipt(k, _) | Self::Reencrypt(k, _, _) | Self::MarkWaitingPeerUpdate(k, _) => Some(*k),
            Self::MlsAcked(k, _, _) | Self::ResealReceipt(k) => Some(*k),
            #[cfg(all(feature="test-hooks",debug_assertions))]
            Self::RejectedPrepare(k,_,_,_) => Some(*k),
            Self::Retry(k, _)
            | Self::Cancel(k, _)
            | Self::SettleCompleted(k)
            | Self::Defer(k, _, _)
            | Self::ResetUnlaunched(k, _)
            | Self::Prepare(k, _, _, _, _, _)
            | Self::AttemptOutcome(k, _, _, _) => Some(*k),
            Self::ApplyReceipt(r, _, _) | Self::Applied(r, _) => Some(r.key),
            _ => None,
        })
    }
}
/// Of `keys` (texts just stored), those received from the other account and still not seen here,
/// counted per conversation, with the conversation's peer and unread count. Each conversation of
/// `read` (read on another own device) gets an item too, with no new message if none counted: the
/// app clears or updates what it shows for it.
///
/// Ruling R13 (final review 1): the first text of the other account notified after a generic
/// push notification ("새 메시지") of its conversation alerted takes that notification's place,
/// in this transaction: silently (the generic one alerted for it, `silenced`), and ending it, so
/// the next text alerts. One that came read already clears or updates what it shows.
pub(super) fn notify_items(
    tx: &Transaction<'_>,
    contacts: &[Contact],
    keys: &[MessageKey],
    read: &[ConversationId],
) -> R<Vec<crate::event::NotifyItem>> {
    let keys: std::collections::BTreeSet<MessageKey> = keys.iter().copied().collect();
    let mut counts: std::collections::BTreeMap<ConversationId, u32> =
        read.iter().map(|id| (*id, 0)).collect();
    // How many of them say that somebody accepted an invite. They are no unread messages.
    let mut accepts = std::collections::BTreeMap::<ConversationId, u32>::new();
    let mut received = std::collections::BTreeSet::new();
    for k in keys {
        let seen: Option<bool> = tx
            .query_row(
                "SELECT seen_local FROM message WHERE conversation=?1 AND sender_peer=?2 AND sender_install=?3 AND msg_id=?4 AND outgoing=0",
                params![k.conversation.0.as_slice(), k.sender.0.as_slice(), k.installation.0.as_slice(), k.id.0.as_slice()],
                |r| r.get(0),
            )
            .optional()
            .map_err(sql_error)?;
        match seen {
            Some(false) => *counts.entry(k.conversation).or_default() += 1,
            Some(true) if super::group_store::invite::answer_shows(tx, k)? => {
                *counts.entry(k.conversation).or_default() += 1;
                *accepts.entry(k.conversation).or_default() += 1;
            }
            Some(true) => {}
            None => continue,
        }
        received.insert(k.conversation);
    }
    let mut ended = std::collections::BTreeSet::new();
    for conversation in received {
        if super::push_store::end_generic(tx, conversation)? {
            counts.entry(conversation).or_default();
            ended.insert(conversation);
        }
    }
    counts
        .into_iter()
        .map(|(conversation, new_messages)| {
            let (peer, unread) = tx
                .query_row(
                    "SELECT peer,unread FROM conversation WHERE id=?1",
                    params![conversation.0.as_slice()],
                    |r| Ok((r.get::<_, Option<_>>(0)?, uint(r, 1)?)),
                )
                .map_err(sql_error)?;
            let silenced = new_messages > 0 && ended.contains(&conversation);
            let accepts = accepts.get(&conversation).copied().unwrap_or_default();
            let unread = unread.saturating_add(accepts.into());
            let (title, preview) = match peer {
                Some(_) if accepts > 0 => {
                    let more = u32::try_from(unread - 1).unwrap_or(u32::MAX);
                    (String::new(), Some(preview_text(ACCEPTED_TEXT, more)))
                }
                // The alias is the actor's (`publish_notify`).
                Some(_) => (String::new(), last_unread_preview(tx, conversation, unread)?),
                None => super::group_store::view::notice(tx, contacts, conversation, unread)?,
            };
            Ok(crate::event::NotifyItem {
                conversation,
                peer: peer.map(PeerId),
                new_messages: if silenced { 0 } else { new_messages },
                unread,
                title,
                preview,
                silenced,
            })
        })
        .collect()
}
/// Longest start of a text a notification shows, in bytes (M7; the iOS extension's too).
pub(crate) const PREVIEW_BYTES: usize = 48;
/// The start of `body` a notification shows: at most `PREVIEW_BYTES` bytes, cut at a character
/// boundary.
pub(crate) fn preview_prefix(body: &str) -> &str {
    prefix(body, PREVIEW_BYTES)
}
fn prefix(text: &str, bytes: usize) -> &str {
    let mut end = text.len().min(bytes);
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}
/// A notification's body (M7): the start of the last unread text (`preview_prefix`), and
/// `"<start> 외 N개"` when `more` (N) other messages are unread too.
pub fn preview_text(body: &str, more: u32) -> String {
    let prefix = preview_prefix(body);
    if more == 0 {
        prefix.to_owned()
    } else {
        format!("{prefix} 외 {more}개")
    }
}
/// What a notification shows of an invite to a group with this title, if it has one.
pub(crate) fn invite_text(title: &str) -> String {
    match title {
        "" | super::group_store::invite::NO_TITLE => "그룹 초대".to_owned(),
        title => {
            // The end of a long title is cut here, so that the mark after it stays.
            const BEFORE: &str = "그룹 초대: ";
            let room = PREVIEW_BYTES - BEFORE.len() - isolated("").len();
            format!("{BEFORE}{}", isolated(prefix(title, room)))
        }
    }
}
/// A name that somebody else chose, in a sentence. Its direction ends with it, as with `isolatedName` in
/// the app.
fn isolated(name: &str) -> String {
    format!("\u{2068}{name}\u{2069}")
}
/// What a notification shows of a text in a group.
pub(crate) fn said_by(name: &str, text: &str) -> String {
    format!("{}: {text}", isolated(name))
}
/// What a notification shows of the first answer that accepts an invite.
pub(crate) const ACCEPTED_TEXT: &str = "그룹 초대를 수락했어요";
/// `preview_text` of the conversation's last unread text from the other account, the other
/// unread ones counted; `None` with nothing unread.
fn last_unread_preview(c: &Connection, conversation: ConversationId, unread: u64) -> R<Option<String>> {
    if unread == 0 {
        return Ok(None);
    }
    let last: Option<(String, u8)> = c
        .query_row(
            "SELECT body,kind FROM message WHERE conversation=?1 AND outgoing=0 AND seen_local=0 ORDER BY lamport DESC,sender_install DESC,msg_id DESC LIMIT 1",
            params![conversation.0.as_slice()],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()
        .map_err(sql_error)?;
    let more = u32::try_from(unread - 1).unwrap_or(u32::MAX);
    Ok(last.map(|(body, kind)| match kind {
        INVITE_KIND => preview_text(&invite_text(&body), more),
        _ => preview_text(&body, more),
    }))
}
impl MessageRepo {
    pub(crate) async fn operation(&self, op: MessageDbOp) -> R<MessageDbReply> {
        self.storage.message(self.identity, op).await
    }
}
pub(super) fn conflict() -> CoreError {
    CoreError::new(ErrorCode::MessageConflict, "message_conflict")
}
pub(super) fn missing() -> CoreError {
    CoreError::new(ErrorCode::MessageNotFound, "message_not_found")
}
pub(super) fn receipt_for(
    c: &Connection,
    key: MessageKey,
    recipient: InstallationId,
    kind: ReceiptKind,
) -> R<ReceiptFrame> {
    let hash=c.query_row("SELECT payload_hash FROM message WHERE conversation=?1 AND sender_peer=?2 AND sender_install=?3 AND msg_id=?4",params![key.conversation.0.as_slice(),key.sender.0.as_slice(),key.installation.0.as_slice(),key.id.0.as_slice()],|r|bytes(r,0)).optional().map_err(sql_error)?.ok_or_else(missing)?;
    Ok(ReceiptFrame {
        kind,
        key,
        text_hash: hash,
        recipient,
    })
}
pub(super) fn commit(
    tx: Transaction<'_>,
    #[cfg(all(feature = "test-hooks", debug_assertions))] fault: Option<
        crate::storage::worker::CommitFault,
    >,
) -> R<()> {
    #[cfg(all(feature = "test-hooks", debug_assertions))]
    if fault == Some(crate::storage::worker::CommitFault::BeforeCommit) {
        return Err(CoreError::new(
            ErrorCode::StorageUncertain,
            "message_storage_uncertain",
        ));
    }
    tx.commit().map_err(sql_error)?;
    #[cfg(all(feature = "test-hooks", debug_assertions))]
    if fault == Some(crate::storage::worker::CommitFault::AfterCommit) {
        return Err(CoreError::new(
            ErrorCode::StorageUncertain,
            "message_storage_uncertain",
        ));
    }
    Ok(())
}
fn receive(
    c: &mut Connection,
    identity: Identity,
    text: TextFrame,
    hash: [u8; 32],
    now: u64,
    schedule_now: u64,
    #[cfg(all(feature = "test-hooks", debug_assertions))] fault: Option<
        crate::storage::worker::CommitFault,
    >,
) -> R<MessageDbReply> {
    let k = text.key;
    if conversation_id(identity.peer, k.sender)? != k.conversation {
        return Err(invalid());
    }
    let now = integer(now)?;
    let tx = c.transaction().map_err(sql_error)?;
    // Downgrade guard: once an installation of the peer sent this device MLS, a plaintext text
    // frame from that installation is refused (an M4 app sends nothing else; an M5 app never
    // sends one). The peer's other installations may still run M4 and are not affected.
    let peer_mls: bool = tx
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM mls_peer WHERE conversation=?1 AND installation=?2)",
            params![k.conversation.0.as_slice(), k.installation.0.as_slice()],
            |r| r.get(0),
        )
        .map_err(sql_error)?;
    if peer_mls {
        return Err(CoreError::new(
            ErrorCode::UnsupportedMessageVersion,
            "plaintext_after_mls",
        ));
    }
    if let Some(existing) = find(&tx, k)? {
        let receipt = receipt_for(&tx, k, identity.installation, ReceiptKind::Delivered)?;
        if existing.outgoing || receipt.text_hash != hash {
            return Err(conflict());
        }
        return Ok(MessageDbReply::Receipt(receipt));
    }
    let maximum: Option<u64> = tx
        .query_row(
            "SELECT lamport_max FROM conversation WHERE id=?1",
            params![k.conversation.0.as_slice()],
            |r| uint(r, 0),
        )
        .optional()
        .map_err(sql_error)?;
    if text.lamport
        > maximum
            .unwrap_or(0)
            .saturating_add(1_000_000)
            .min(i64::MAX as u64)
    {
        return Err(invalid());
    }
    let collision:bool=tx.query_row("SELECT EXISTS(SELECT 1 FROM message WHERE conversation=?1 AND lamport=?2 AND sender_install=?3 AND msg_id=?4)",params![k.conversation.0.as_slice(),integer(text.lamport)?,k.installation.0.as_slice(),k.id.0.as_slice()],|r|r.get(0)).map_err(sql_error)?;
    if collision {
        return Err(conflict());
    }
    ensure_conversation(&tx, k.conversation, k.sender)?;
    tx.execute(
        "INSERT INTO message VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,0,0,?9,NULL,0,0,NULL,NULL,X'',1)",
        params![
            k.conversation.0.as_slice(),
            k.sender.0.as_slice(),
            k.installation.0.as_slice(),
            k.id.0.as_slice(),
            integer(text.lamport)?,
            text.prev_hash.as_slice(),
            hash.as_slice(),
            integer(text.sent_at_ms)?,
            now,
            text.body
        ],
    )
    .map_err(sql_error)?;
    tx.execute(
        "INSERT INTO processed_ct VALUES(1,?1,?2,?3,?4)",
        params![
            k.sender.0.as_slice(),
            k.installation.0.as_slice(),
            hash.as_slice(),
            now
        ],
    )
    .map_err(sql_error)?;
    tx.execute(
        "INSERT INTO receipt_job VALUES(?1,?2,?3,?4,?5,1,?6,1)",
        params![
            k.conversation.0.as_slice(),
            k.sender.0.as_slice(),
            k.installation.0.as_slice(),
            k.id.0.as_slice(),
            identity.installation.0.as_slice(),
            integer(schedule_now.checked_add(1000).ok_or_else(invalid)?)?
        ],
    )
    .map_err(sql_error)?;
    let rev = bump(&tx)?;
    tx.execute("UPDATE conversation SET lamport_max=max(lamport_max,?2),unread=unread+1,change_revision=?3 WHERE id=?1",params![k.conversation.0.as_slice(),integer(text.lamport)?,integer(rev)?]).map_err(sql_error)?;
    let receipt = receipt_for(&tx, k, identity.installation, ReceiptKind::Delivered)?;
    commit(
        tx,
        #[cfg(all(feature = "test-hooks", debug_assertions))]
        fault,
    )?;
    Ok(MessageDbReply::Receipt(receipt))
}
pub(super) fn target(
    c: &Connection,
    identity: Identity,
    key: MessageKey,
    receipt: bool,
) -> R<PeerId> {
    // Routing only needs direction and peer. Do not load either message body
    // or build a conversation preview on every attempt.
    let (outgoing, peer) = c
        .prepare_cached(
            "SELECT m.outgoing, c.peer FROM message m JOIN conversation c ON c.id=m.conversation
             WHERE m.conversation=?1 AND m.sender_peer=?2 AND m.sender_install=?3 AND m.msg_id=?4 AND c.kind=1",
        )
        .map_err(sql_error)?
        .query_row(
            params![
                key.conversation.0.as_slice(),
                key.sender.0.as_slice(),
                key.installation.0.as_slice(),
                key.id.0.as_slice()
            ],
            |row| Ok((row.get::<_, bool>(0)?, PeerId(bytes(row, 1)?))),
        )
        .optional()
        .map_err(sql_error)?
        .ok_or_else(missing)?;
    if receipt {
        if outgoing || key.sender == identity.peer {
            return Err(invalid());
        }
        Ok(key.sender)
    } else {
        if !outgoing || key.sender != identity.peer || key.installation != identity.installation {
            return Err(invalid());
        }
        Ok(peer)
    }
}
pub(crate) fn receivers(raw: &[u8]) -> R<Vec<InstallationId>> {
    if raw.len() > 160 || !raw.len().is_multiple_of(32) {
        return Err(invalid());
    }
    let ids: Vec<_> = raw
        .chunks_exact(32)
        .map(|b| InstallationId(b.try_into().unwrap()))
        .collect();
    if ids.windows(2).any(|w| w[0] >= w[1]) {
        return Err(invalid());
    }
    Ok(ids)
}
#[cfg_attr(all(feature = "test-hooks", debug_assertions), expect(clippy::too_many_arguments, reason = "Test-only fault argument keeps production persistence signature unchanged"))]
fn prepare(
    c: &mut Connection,
    identity: Identity,
    k: MessageKey,
    receiver: InstallationId,
    receipt: bool,
    now: u64,
    transition: PrepareTransition,
    #[cfg(all(feature = "test-hooks", debug_assertions))] fault: Option<
        crate::storage::worker::CommitFault,
    >,
) -> R<MessageDbReply> {
    target(c, identity, k, receipt)?;
    let tx = c.transaction().map_err(sql_error)?;
    let prepared = if receipt {
        if receiver != k.installation {
            return Err(invalid());
        }
        let kind:u64=tx.query_row("SELECT kind FROM receipt_job WHERE conversation=?1 AND sender_peer=?2 AND sender_install=?3 AND msg_id=?4 AND recipient_install=?5 ORDER BY kind DESC LIMIT 1",params![k.conversation.0.as_slice(),k.sender.0.as_slice(),k.installation.0.as_slice(),k.id.0.as_slice(),identity.installation.0.as_slice()],|r|uint(r,0)).optional().map_err(sql_error)?.ok_or_else(missing)?;
        let r = receipt_for(
            &tx,
            k,
            identity.installation,
            if kind == 2 {
                ReceiptKind::Read
            } else {
                ReceiptKind::Delivered
            },
        )?;
        schedule_retry(&tx, k, true, now)?;
        MessageDbReply::Prepared(Frame::Receipt(r.clone()).envelope(), Some(r))
    } else {
        let (raw,wire,state,codec):(Vec<u8>,Vec<u8>,u64,u64)=tx.query_row("SELECT attempted_receivers,wire,dispatch_state,codec FROM message JOIN outbox USING(conversation,sender_peer,sender_install,msg_id) WHERE conversation=?1 AND sender_peer=?2 AND sender_install=?3 AND msg_id=?4 AND cancel_requested=0",params![k.conversation.0.as_slice(),k.sender.0.as_slice(),k.installation.0.as_slice(),k.id.0.as_slice()],|r|Ok((r.get(0)?,r.get(1)?,uint(r,2)?,uint(r,3)?))).optional().map_err(sql_error)?.ok_or_else(missing)?;
        if state == 1 {
            return Err(CoreError::new(ErrorCode::Busy, "message_in_flight"));
        }
        // A row still waiting for encryption has no wire to send. (In test-hook builds the
        // M4-peer fixture puts its plaintext frame there; production rows never have one.)
        #[cfg(all(feature = "test-hooks", debug_assertions))]
        let unsealed = codec == 3 && wire.is_empty();
        #[cfg(not(all(feature = "test-hooks", debug_assertions)))]
        let unsealed = codec == 3;
        if unsealed {
            return Err(CoreError::new(ErrorCode::NotAvailable, "message_not_sealed"));
        }
        let mut allowed = receivers(&raw)?;
        if !allowed.contains(&receiver) {
            if allowed.len() == 5 {
                return Err(CoreError::new(
                    ErrorCode::AccountRestricted,
                    "receiver_limit",
                ));
            }
            allowed.push(receiver);
            allowed.sort();
        }
        let packed: Vec<_> = allowed.iter().flat_map(|i| i.0).collect();
        integer(now)?;
        // All definite no-mutation validation has passed. From here a storage
        // error/fenced reply may hide this attempt's own transition.
        transition.eligible();
        tx.execute("UPDATE message SET attempted_receivers=?5 WHERE conversation=?1 AND sender_peer=?2 AND sender_install=?3 AND msg_id=?4",params![k.conversation.0.as_slice(),k.sender.0.as_slice(),k.installation.0.as_slice(),k.id.0.as_slice(),packed]).map_err(sql_error)?;
        schedule_retry(&tx, k, false, now)?;
        tx.execute("UPDATE outbox SET dispatch_state=1 WHERE conversation=?1 AND sender_peer=?2 AND sender_install=?3 AND msg_id=?4",params![k.conversation.0.as_slice(),k.sender.0.as_slice(),k.installation.0.as_slice(),k.id.0.as_slice()]).map_err(sql_error)?;
        MessageDbReply::Prepared(Zeroizing::new(wire), None)
    };
    commit(
        tx,
        #[cfg(all(feature = "test-hooks", debug_assertions))]
        fault,
    )?;
    Ok(prepared)
}
fn apply_receipt(
    c: &mut Connection,
    identity: Identity,
    r: ReceiptFrame,
    peer: PeerId,
    now: u64,
    #[cfg(all(feature = "test-hooks", debug_assertions))] fault: Option<
        crate::storage::worker::CommitFault,
    >,
) -> R<MessageDbReply> {
    let k = r.key;
    let tx = c.transaction().map_err(sql_error)?;
    let m = find(&tx, k)?.ok_or_else(missing)?;
    let expected = receipt_for(&tx, k, r.recipient, r.kind)?;
    if !m.outgoing
        || k.sender != identity.peer
        || k.installation != identity.installation
        || conversation_id(identity.peer, peer)? != k.conversation
        || expected.text_hash != r.text_hash
    {
        return Err(invalid());
    }
    let raw:Vec<u8>=tx.query_row("SELECT attempted_receivers FROM message WHERE conversation=?1 AND sender_peer=?2 AND sender_install=?3 AND msg_id=?4",params![k.conversation.0.as_slice(),k.sender.0.as_slice(),k.installation.0.as_slice(),k.id.0.as_slice()],|r|r.get(0)).map_err(sql_error)?;
    if !receivers(&raw)?.contains(&r.recipient) {
        return Err(invalid());
    }
    let changed=tx.execute("UPDATE message SET delivered_at_ms=coalesce(delivered_at_ms,?5),read_at_ms=CASE WHEN ?6=2 THEN coalesce(read_at_ms,?5) ELSE read_at_ms END WHERE conversation=?1 AND sender_peer=?2 AND sender_install=?3 AND msg_id=?4 AND (delivered_at_ms IS NULL OR (?6=2 AND read_at_ms IS NULL))",params![k.conversation.0.as_slice(),k.sender.0.as_slice(),k.installation.0.as_slice(),k.id.0.as_slice(),integer(now)?,r.kind.number()]).map_err(sql_error)?;
    tx.execute("DELETE FROM outbox WHERE conversation=?1 AND sender_peer=?2 AND sender_install=?3 AND msg_id=?4",params![k.conversation.0.as_slice(),k.sender.0.as_slice(),k.installation.0.as_slice(),k.id.0.as_slice()]).map_err(sql_error)?;
    if changed > 0 {
        touch(&tx, &[k])?;
    }
    commit(
        tx,
        #[cfg(all(feature = "test-hooks", debug_assertions))]
        fault,
    )?;
    Ok(MessageDbReply::Receipt(r))
}
fn applied(
    c: &mut Connection,
    identity: Identity,
    r: ReceiptFrame,
    peer: PeerId,
    #[cfg(all(feature = "test-hooks", debug_assertions))] fault: Option<
        crate::storage::worker::CommitFault,
    >,
) -> R<MessageDbReply> {
    let k = r.key;
    let tx = c.transaction().map_err(sql_error)?;
    let m = find(&tx, k)?.ok_or_else(missing)?;
    let expected = receipt_for(&tx, k, identity.installation, r.kind)?;
    if m.outgoing || k.sender != peer || expected != r {
        return Err(invalid());
    }
    tx.execute("DELETE FROM receipt_job WHERE conversation=?1 AND sender_peer=?2 AND sender_install=?3 AND msg_id=?4 AND recipient_install=?5 AND kind<=?6",params![k.conversation.0.as_slice(),k.sender.0.as_slice(),k.installation.0.as_slice(),k.id.0.as_slice(),r.recipient.0.as_slice(),r.kind.number()]).map_err(sql_error)?;
    // The sealed MLS receipt of a settled job is not sent again.
    tx.execute("DELETE FROM mls_receipt WHERE conversation=?1 AND sender_peer=?2 AND sender_install=?3 AND msg_id=?4 AND kind<=?5",params![k.conversation.0.as_slice(),k.sender.0.as_slice(),k.installation.0.as_slice(),k.id.0.as_slice(),r.kind.number()]).map_err(sql_error)?;
    commit(
        tx,
        #[cfg(all(feature = "test-hooks", debug_assertions))]
        fault,
    )?;
    Ok(MessageDbReply::Done)
}
/// `first`: the text's first attempt, decided on in this transaction before the row can go (not
/// for a message given up on).
fn attempt_outcome(
    c: &mut Connection,
    k: MessageKey,
    block: Option<BlockReason>,
    failure: Option<ErrorCode>,
    written: bool,
    first: Option<&mut super::push_store::FirstAttempt>,
    #[cfg(all(feature = "test-hooks", debug_assertions))] fault: Option<
        crate::storage::worker::CommitFault,
    >,
) -> R<MessageDbReply> {
    let tx = c.transaction().map_err(sql_error)?;
    // A message given up on after too many re-encryptions (reencrypts reached 3) stays failed
    // until the user's Retry; a late attempt outcome must not revive it.
    let exists:bool=tx.query_row("SELECT EXISTS(SELECT 1 FROM outbox WHERE conversation=?1 AND sender_peer=?2 AND sender_install=?3 AND msg_id=?4 AND reencrypts<3)",params![k.conversation.0.as_slice(),k.sender.0.as_slice(),k.installation.0.as_slice(),k.id.0.as_slice()],|r|r.get(0)).map_err(sql_error)?;
    if exists {
        if let Some(first) = first {
            first.decide(&tx, k)?;
        }
        let reason = block.map(|b| match b {
            BlockReason::Account => 1,
            BlockReason::ContactRequired => 2,
            BlockReason::Storage => 3,
        });
        let code = failure.map(|c| match c {
            ErrorCode::UnsupportedMessageVersion => "UnsupportedMessageVersion",
            _ => "InvalidMessage",
        });
        tx.execute("UPDATE message SET outcome=CASE WHEN ?5 IS NOT NULL THEN 2 WHEN ?6 IS NOT NULL THEN 3 WHEN ?7 THEN 1 ELSE outcome END,block_reason=?5,failure_code=?6 WHERE conversation=?1 AND sender_peer=?2 AND sender_install=?3 AND msg_id=?4",params![k.conversation.0.as_slice(),k.sender.0.as_slice(),k.installation.0.as_slice(),k.id.0.as_slice(),reason,code,written]).map_err(sql_error)?;
        if failure.is_some() {
            tx.execute("DELETE FROM outbox WHERE conversation=?1 AND sender_peer=?2 AND sender_install=?3 AND msg_id=?4",params![k.conversation.0.as_slice(),k.sender.0.as_slice(),k.installation.0.as_slice(),k.id.0.as_slice()]).map_err(sql_error)?;
        } else {
            tx.execute("UPDATE outbox SET dispatch_state=?5 WHERE conversation=?1 AND sender_peer=?2 AND sender_install=?3 AND msg_id=?4",params![k.conversation.0.as_slice(),k.sender.0.as_slice(),k.installation.0.as_slice(),k.id.0.as_slice(),if block.is_some() {2} else {0}]).map_err(sql_error)?;
        }
        touch(&tx, &[k])?;
    }
    commit(
        tx,
        #[cfg(all(feature = "test-hooks", debug_assertions))]
        fault,
    )?;
    Ok(MessageDbReply::Done)
}

/// The worker checks the actual SQL account membership before recording a receiver.
/// A caller's installation ID is never itself a membership grant.
pub(crate) fn authorize(c: &Connection, local: &LocalAccount, op: &MessageDbOp) -> R<()> {
    if let MessageDbOp::Observed(op) = op { return authorize(c, local, op); }
    let retry = match op {
        MessageDbOp::Retry(key, now) => Some((target(c,Identity { peer:local.keys.peer_id(),installation:local.device.installation_id() },*key,false)?,*now)),
        MessageDbOp::ReleasePeer(peer, now) => Some((*peer,*now)),
        _=>None,
    };
    if let Some((peer,now))=retry {
        let now=now/1000;
        let own=local.records.accepted.as_ref().filter(|r|
            local.records.conflict.is_none() && local.records.state!=crate::account::PublicationState::Conflict
            && r.seq>=local.records.observed_seq && r.record.generation==local.records.generation
            && r.current(now) && !r.record.is_expired(now)
            && r.record.devices.iter().any(|d|d.installation_id==local.device.installation_id() && d.transport_public_key==local.device.transport_public_key())
            && !local.records.tombstones.iter().any(|t|t.target_installation==local.device.installation_id() || t.target_transport==local.device.transport_public_key()));
        let remote=local.remote.iter().find(|r|r.peer==peer && r.conflict.is_none() && r.accepted.seq>=r.floor
            && r.accepted.current(now) && !r.accepted.record.is_expired(now));
        if own.is_none() || remote.is_none() {return Err(CoreError::new(ErrorCode::AccountRestricted,"retry_not_authorized"));}
        if !local.contacts.iter().any(|c|c.peer==peer) {return Err(CoreError::new(ErrorCode::ContactRequired,"retry_contact_required"));}
    }
    let prepare = match op {
        MessageDbOp::Prepare(key,receiver,receipt,now,_,_) => Some((key,receiver,*receipt,now)),
        #[cfg(all(feature="test-hooks",debug_assertions))]
        MessageDbOp::RejectedPrepare(key,receiver,now,_) => Some((key,receiver,false,now)),
        _=>None,
    };
    if let Some((key,receiver,receipt,now)) = prepare {
        let identity = Identity {
            peer: local.keys.peer_id(),
            installation: local.device.installation_id(),
        };
        let peer = target(c, identity, *key, receipt)?;
        let accepted = local
            .remote
            .iter()
            .find(|r| r.peer == peer)
            .filter(|r| {
                r.conflict.is_none() && r.accepted.seq >= r.floor && r.accepted.current(now / 1000)
            })
            .ok_or_else(|| {
                CoreError::new(ErrorCode::AccountRestricted, "receiver_not_authorized")
            })?;
        if !local.contacts.iter().any(|c| c.peer == peer)
            || !accepted
                .accepted
                .record
                .devices
                .iter()
                .any(|d| d.installation_id == *receiver)
        {
            return Err(CoreError::new(
                ErrorCode::AccountRestricted,
                "receiver_not_authorized",
            ));
        }
    }
    Ok(())
}
#[cfg(test)]
mod receiver_tests {
    use super::*;
    #[test]
    fn prepare_provenance_retains_exact_pending_token_until_operation_drop() {
        let identity = Identity {
            peer: PeerId([1; 32]),
            installation: InstallationId([2; 32]),
        };
        let key = MessageKey {
            conversation: ConversationId([3; 32]),
            sender: identity.peer,
            installation: identity.installation,
            id: MessageId([4; 16]),
        };
        let (token, transition) = PrepareToken::new();
        let op = MessageDbOp::Prepare(key, InstallationId([5; 32]), false, 1, 1, transition);
        let pending = op.pending(identity).unwrap().unwrap();
        let retained = pending.clone();
        assert!(token.eligible().is_err());
        assert!(
            retained
                .prebyte_attempt
                .as_ref()
                .unwrap()
                .eligible()
                .is_err()
        );
        drop(op); // includes queue rejection, cancelled request and worker validation failure
        assert!(!token.eligible().unwrap());
        assert!(!retained.prebyte_attempt.unwrap().eligible().unwrap());
        assert!(retained.key == key);
        let (eligible, transition) = PrepareToken::new();
        transition.eligible();
        drop(transition);
        assert!(eligible.eligible().unwrap());
        assert!(!token.eligible().unwrap()); // one operation cannot confer another's ownership
    }
    #[test]
    fn packed_receivers_require_sorted_distinct_bounded_fixed_width_ids() {
        assert!(receivers(&[]).unwrap().is_empty());
        assert_eq!(receivers(&[1; 32]).unwrap(), vec![InstallationId([1; 32])]);
        let valid: Vec<u8> = (1..=5).flat_map(|n| [n; 32]).collect();
        assert_eq!(receivers(&valid).unwrap().len(), 5);
        for invalid in [
            vec![1; 31],
            vec![1; 64],
            vec![1; 161],
            (1..=6).flat_map(|n| [n; 32]).collect(),
            [vec![2; 32], vec![1; 32]].concat(),
        ] {
            assert!(receivers(&invalid).is_err());
        }
    }
}

#[derive(Clone)]
pub(crate) struct PendingMessage {
    pub key: MessageKey,
    pub prebyte_attempt: Option<PrepareToken>,
}
impl MessageDbOp {
    pub(crate) fn pending(&self, identity: Identity) -> R<Option<PendingMessage>> {
        if let Self::Observed(op) = self { return op.pending(identity); }
        Ok(self.key(identity)?.map(|key| PendingMessage {
            key,
            prebyte_attempt: match self {
                Self::Prepare(_, _, false, _, _, transition) => Some(transition.0.clone()),
                Self::ResetUnlaunched(_, token) => Some(token.clone()),
                _ => None,
            },
        }))
    }
}

/// The longest an outbox row waits between attempts: 30 s while this device is a mailbox (M6
/// roadmap, Ruling 7), otherwise `MAX_DELAY_MS`. Read in the transaction that schedules.
fn outbox_delay_cap(c: &Connection) -> R<u64> {
    Ok(if super::mailbox_store::mailbox_enabled(c)? {
        crate::mailbox::MAILBOX_MAX_DELAY_MS
    } else {
        super::scheduler::MAX_DELAY_MS
    })
}
/// The job backs off; `first`: a text's first attempt reached no device, decided on here too.
fn defer(
    c: &mut Connection,
    k: MessageKey,
    receipt: bool,
    now: u64,
    first: Option<&mut super::push_store::FirstAttempt>,
    #[cfg(all(feature = "test-hooks", debug_assertions))] fault: Option<
        crate::storage::worker::CommitFault,
    >,
) -> R<MessageDbReply> {
    let tx = c.transaction().map_err(sql_error)?;
    if let Some(first) = first {
        first.decide(&tx, k)?;
    }
    schedule_retry(&tx, k, receipt, now)?;
    commit(tx,#[cfg(all(feature = "test-hooks", debug_assertions))] fault)?;
    Ok(MessageDbReply::Done)
}
pub(super) fn schedule_retry(tx: &Transaction<'_>, k: MessageKey, receipt: bool, now: u64) -> R<()> {
    let table = if receipt { "receipt_job" } else { "outbox" };
    let filter = "conversation=?1 AND sender_peer=?2 AND sender_install=?3 AND msg_id=?4";
    let count = tx.query_row(&format!("SELECT max(attempts) FROM {table} WHERE {filter}"),
        params![k.conversation.0.as_slice(),k.sender.0.as_slice(),k.installation.0.as_slice(),k.id.0.as_slice()],
        |r| r.get::<_,Option<i64>>(0)).map_err(sql_error)?;
    let Some(count) = count else { return Ok(()) };
    let count = (count as u64).saturating_add(1).min(u32::MAX as u64);
    let delay = if receipt {
        super::scheduler::retry_delay(count)
    } else {
        super::scheduler::retry_delay_capped(count, outbox_delay_cap(tx)?)
    };
    let next = integer(now.checked_add(delay).ok_or_else(invalid)?)?;
    let extra = if receipt { String::new() } else { format!(",retry_delay_ms={delay}") };
    tx.execute(&format!("UPDATE {table} SET attempts=?5,next_retry_at_ms=?6{extra} WHERE {filter}"),
        params![k.conversation.0.as_slice(),k.sender.0.as_slice(),k.installation.0.as_slice(),k.id.0.as_slice(),integer(count)?,next]).map_err(sql_error)?;
    Ok(())
}
#[derive(Clone, Copy)]
pub(crate) struct DueCursor {
    at: i64,
    conversation: ConversationId,
    rowid: i64,
}
#[derive(Clone, Copy, Debug)]
enum DueSeek {
    Start,
    Row,
    Conversation,
    Time,
}
fn due_sql(receipt: bool, seek: DueSeek) -> String {
    let (table, index, state) = if receipt {
        ("receipt_job", "receipt_due", "")
    } else {
        // Rows awaiting encryption (codec 3) are due too: the actor seals them first.
        ("outbox", "outbox_due", "AND j.dispatch_state=0")
    };
    let after = match seek {
        DueSeek::Start => "",
        DueSeek::Row => "AND j.next_retry_at_ms=?2 AND j.conversation=?3 AND j.rowid>?4",
        DueSeek::Conversation => "AND j.next_retry_at_ms=?2 AND j.conversation>?3",
        DueSeek::Time => "AND j.next_retry_at_ms>?2",
    };
    format!(
        "SELECT j.conversation,j.sender_peer,j.sender_install,j.msg_id,c.peer,j.next_retry_at_ms,j.rowid FROM {table} j INDEXED BY {index} JOIN conversation c ON c.id=j.conversation WHERE j.next_retry_at_ms<=?1 {state} {after} ORDER BY j.next_retry_at_ms,j.conversation,j.rowid LIMIT ?5"
    )
}
struct DueKeys {
    rows: Vec<(MessageKey, PeerId, DueCursor)>,
    #[cfg(test)]
    steps: i32,
}
fn scan_due(c: &Connection, receipt: bool, now: u64, cursor: Option<DueCursor>) -> R<DueKeys> {
    let seeks: &[DueSeek] = if cursor.is_some() {
        &[DueSeek::Row, DueSeek::Conversation, DueSeek::Time]
    } else {
        &[DueSeek::Start]
    };
    let cursor = cursor.unwrap_or(DueCursor {
        at: 0,
        conversation: ConversationId([0; 32]),
        rowid: 0,
    });
    let mut selected = DueKeys {
        rows: Vec::new(),
        #[cfg(test)]
        steps: 0,
    };
    for seek in seeks {
        // Separate equality prefixes let SQLite seek the implicit index rowid.
        // A row-value comparison only seeks its explicit (time,conversation)
        // prefix and would rescan every prior row tied at that prefix.
        let mut stmt = c.prepare(&due_sql(receipt, *seek)).map_err(sql_error)?;
        let rows = stmt
            .query_map(
                params![
                    integer(now)?,
                    cursor.at,
                    cursor.conversation.0.as_slice(),
                    cursor.rowid,
                    16 - selected.rows.len() as i64
                ],
                |r| {
                    Ok((
                        MessageKey {
                            conversation: ConversationId(bytes(r, 0)?),
                            sender: PeerId(bytes(r, 1)?),
                            installation: InstallationId(bytes(r, 2)?),
                            id: MessageId(bytes(r, 3)?),
                        },
                        PeerId(bytes(r, 4)?),
                        DueCursor {
                            at: r.get(5)?,
                            conversation: ConversationId(bytes(r, 0)?),
                            rowid: r.get(6)?,
                        },
                    ))
                },
            )
            .map_err(sql_error)?
            .collect::<Result<Vec<_>, _>>()
            .map_err(sql_error)?;
        selected.rows.extend(rows);
        #[cfg(test)]
        {
            selected.steps += stmt.get_status(rusqlite::StatementStatus::VmStep);
        }
        if selected.rows.len() == 16 {
            break;
        }
    }
    Ok(selected)
}
// Advisory scheduling presence only: never returns keys, bodies or authority.
pub(crate) fn due_hint(c: &Connection, now: u64) -> R<bool> {
    c.query_row(
        "SELECT EXISTS(SELECT 1 FROM outbox INDEXED BY outbox_due WHERE dispatch_state=0 AND next_retry_at_ms<=?1 LIMIT 1) OR EXISTS(SELECT 1 FROM receipt_job INDEXED BY receipt_due WHERE next_retry_at_ms<=?1 LIMIT 1)",
        params![integer(now)?], |r| r.get(0),
    ).map_err(sql_error)
}
fn due(
    c: &Connection,
    identity: Identity,
    now: u64,
    excluded: Vec<PeerId>,
    mut cursors: [Option<DueCursor>; 2],
) -> R<MessageDbReply> {
    use super::scheduler::Dispatch;
    let mut batches = Vec::new();
    for (kind, receipt) in [false, true].into_iter().enumerate() {
        // Bound indexed key work before reading payloads. Advance over exclusions
        // and duplicate peers too; a full backlog cannot pin selection at its head.
        let rows = scan_due(c, receipt, now, cursors[kind])?.rows;
        cursors[kind] = if rows.len() == 16 {
            rows.last().map(|r| r.2)
        } else {
            None
        };
        let mut jobs: Vec<Dispatch> = Vec::new();
        for (key, peer, _) in rows {
            if excluded.contains(&peer) || jobs.iter().any(|j| j.peer == peer) {
                continue;
            }
            let wire = if receipt {
                let kind:u64=c.query_row("SELECT max(kind) FROM receipt_job WHERE conversation=?1 AND sender_peer=?2 AND sender_install=?3 AND msg_id=?4",params![key.conversation.0.as_slice(),key.sender.0.as_slice(),key.installation.0.as_slice(),key.id.0.as_slice()],|r|uint(r,0)).map_err(sql_error)?;
                Frame::Receipt(receipt_for(c,key,identity.installation,if kind==2 {ReceiptKind::Read} else {ReceiptKind::Delivered})?).envelope()
            } else {
                Zeroizing::new(c.query_row("SELECT wire FROM outbox WHERE conversation=?1 AND sender_peer=?2 AND sender_install=?3 AND msg_id=?4",params![key.conversation.0.as_slice(),key.sender.0.as_slice(),key.installation.0.as_slice(),key.id.0.as_slice()],|r|r.get(0)).map_err(sql_error)?)
            };
            jobs.push(Dispatch {key,peer,wire,ticket:0,ahead:Vec::new()});
        }
        batches.push(jobs);
    }
    let receipts = batches.pop().unwrap();
    Ok(MessageDbReply::Due(
        batches.pop().unwrap(),
        receipts,
        cursors,
    ))
}

/// Earlier versions blocked a text for `Account` when an account record was only over. Such texts of
/// contacts are due again, but none while the own record or the contact's is in conflict.
fn release_waits(c:&mut Connection,local:&LocalAccount,
    #[cfg(all(feature="test-hooks",debug_assertions))] fault:Option<crate::storage::worker::CommitFault>) -> R<()> {
    let own=&local.records;
    if own.conflict.is_some() || own.state==crate::account::PublicationState::Conflict || own.removed(local) {return Ok(());}
    let held:Vec<(PeerId,MessageKey)>=c.prepare("SELECT v.peer,m.conversation,m.sender_peer,m.sender_install,m.msg_id FROM outbox o JOIN message m USING(conversation,sender_peer,sender_install,msg_id) JOIN conversation v ON v.id=o.conversation WHERE o.dispatch_state=2 AND m.block_reason=1 AND v.peer IS NOT NULL")
        .and_then(|mut s|s.query_map([],|r|Ok((PeerId(bytes(r,0)?),MessageKey{conversation:ConversationId(bytes(r,1)?),sender:PeerId(bytes(r,2)?),installation:InstallationId(bytes(r,3)?),id:MessageId(bytes(r,4)?)})))?.collect())
        .map_err(sql_error)?;
    for (peer,key) in held {
        if local.contacts.iter().any(|c|c.peer==peer) && !local.remote.iter().any(|r|r.peer==peer && r.conflict.is_some()) {
            release_blocked(c,peer,Some(key),#[cfg(all(feature="test-hooks",debug_assertions))] fault)?;
        }
    }
    Ok(())
}
fn release_blocked(c:&mut Connection,peer:PeerId,key:Option<MessageKey>,
    #[cfg(all(feature="test-hooks",debug_assertions))] fault:Option<crate::storage::worker::CommitFault>) -> R<()> {
    let tx=c.transaction().map_err(sql_error)?;
    let condition=if key.is_some() {" AND sender_peer=?2 AND sender_install=?3 AND msg_id=?4"} else {""};
    let mut values:Vec<rusqlite::types::Value>=vec![peer.0.to_vec().into()];
    if let Some(k)=key {values.extend([k.sender.0.to_vec().into(),k.installation.0.to_vec().into(),k.id.0.to_vec().into()]);}
    let filter=format!("conversation=(SELECT id FROM conversation WHERE peer=?1){condition} AND cancel_requested=0 AND delivered_at_ms IS NULL AND outcome=2");
    // Only rows with retained retry work can be released; never recreate terminal payloads.
    let released:Vec<u8>=tx.prepare(&format!("UPDATE message SET outcome=0,block_reason=NULL WHERE {filter} AND EXISTS(SELECT 1 FROM outbox o WHERE o.conversation=message.conversation AND o.sender_peer=message.sender_peer AND o.sender_install=message.sender_install AND o.msg_id=message.msg_id AND o.dispatch_state=2) RETURNING kind"))
        .and_then(|mut s|s.query_map(rusqlite::params_from_iter(values.iter()),|r|r.get(0))?.collect())
        .map_err(sql_error)?;
    tx.execute(&format!("UPDATE outbox SET dispatch_state=0,next_retry_at_ms=0 WHERE conversation=(SELECT id FROM conversation WHERE peer=?1){condition} AND dispatch_state=2 AND EXISTS(SELECT 1 FROM message m WHERE m.conversation=outbox.conversation AND m.sender_peer=outbox.sender_peer AND m.sender_install=outbox.sender_install AND m.msg_id=outbox.msg_id AND m.outcome=0 AND m.cancel_requested=0 AND m.delivered_at_ms IS NULL)"),rusqlite::params_from_iter(values.iter())).map_err(sql_error)?;
    if released.iter().any(|kind|*kind!=ANSWER_KIND) {
        let rev=bump(&tx)?;
        tx.execute("UPDATE conversation SET change_revision=?2 WHERE peer=?1",params![peer.0.as_slice(),integer(rev)?]).map_err(sql_error)?;
    }
    commit(tx,#[cfg(all(feature="test-hooks",debug_assertions))] fault)
}

#[cfg(test)]
mod due_tests {
    use super::*;
    fn backlog(count: u64) -> Connection {
        let mut c = Connection::open_in_memory().unwrap();
        c.execute_batch(include_str!("../storage/schema.sql"))
            .unwrap();
        c.execute_batch("PRAGMA foreign_keys=ON").unwrap();
        let tx = c.transaction().unwrap();
        for peer in [1u8, 2] {
            tx.execute(
                "INSERT INTO conversation VALUES(?1,?1,0,?1,0,0,1)",
                params![[peer; 32].as_slice()],
            )
            .unwrap();
        }
        for n in 0..=count {
            let peer = if n < count { 1u8 } else { 2 };
            let id = (n as u128).to_be_bytes();
            tx.execute("INSERT INTO message VALUES(?1,?1,?1,?2,?3,?1,?1,0,0,'body',0,0,NULL,NULL,0,0,NULL,NULL,X'',1)",params![[peer;32].as_slice(),id.as_slice(),n as i64]).unwrap();
            tx.execute(
                "INSERT INTO receipt_job VALUES(?1,?1,?1,?2,?1,1,0,0)",
                params![[peer; 32].as_slice(), id.as_slice()],
            )
            .unwrap();
            tx.execute(
                "INSERT INTO outbox(conversation,sender_peer,sender_install,msg_id,codec,wire,attempts,retry_delay_ms,next_retry_at_ms,dispatch_state) VALUES(?1,?1,?1,?2,2,X'01',0,0,0,0)",
                params![[peer; 32].as_slice(), id.as_slice()],
            )
            .unwrap();
        }
        tx.commit().unwrap();
        c
    }
    #[test]
    fn dispatch_target_checks_direction_and_sender_device() {
        let c = backlog(2);
        let me = Identity {
            peer: PeerId([1; 32]),
            installation: InstallationId([1; 32]),
        };
        let key = MessageKey {
            conversation: ConversationId([1; 32]),
            sender: me.peer,
            installation: me.installation,
            id: MessageId([0; 16]),
        };
        let other = Identity {
            peer: PeerId([3; 32]),
            installation: InstallationId([3; 32]),
        };
        assert_eq!(target(&c, other, key, true).unwrap(), me.peer);
        assert_eq!(
            target(&c, me, key, true).unwrap_err().code,
            ErrorCode::InvalidMessage
        );
        assert_eq!(
            target(&c, me, key, false).unwrap_err().code,
            ErrorCode::InvalidMessage
        );
        c.execute(
            "UPDATE conversation SET peer=?1 WHERE id=?2",
            params![other.peer.0.as_slice(), key.conversation.0.as_slice()],
        )
        .unwrap();
        c.execute(
            "UPDATE message SET outgoing=1 WHERE msg_id=?1",
            params![key.id.0.as_slice()],
        )
        .unwrap();
        assert_eq!(target(&c, me, key, false).unwrap(), other.peer);
        let sibling = Identity {
            installation: other.installation,
            ..me
        };
        assert_eq!(
            target(&c, sibling, key, false).unwrap_err().code,
            ErrorCode::InvalidMessage
        );
        assert_eq!(
            target(&c, other, key, true).unwrap_err().code,
            ErrorCode::InvalidMessage
        );
        let missing_key = MessageKey {
            id: MessageId([9; 16]),
            ..key
        };
        assert_eq!(
            target(&c, me, missing_key, false).unwrap_err().code,
            ErrorCode::MessageNotFound
        );
    }

    #[test]
    fn indexed_due_selection_work_is_bounded_before_payload_reads() {
        let c = backlog(8192);
        for receipt in [true, false] {
            for cursor in [
                None,
                Some(DueCursor {
                    at: 0,
                    conversation: ConversationId([1; 32]),
                    rowid: 8000,
                }),
                Some(DueCursor {
                    at: 0,
                    conversation: ConversationId([1; 32]),
                    rowid: 8192,
                }),
                Some(DueCursor {
                    at: 0,
                    conversation: ConversationId([2; 32]),
                    rowid: 8193,
                }),
            ] {
                let selected = scan_due(&c, receipt, 0, cursor).unwrap();
                eprintln!(
                    "native sqlite {} receipt={receipt} cursor_row={:?} rows={} VMsteps={}",
                    rusqlite::version(),
                    cursor.map(|c| c.rowid),
                    selected.rows.len(),
                    selected.steps
                );
                assert!(
                    selected.steps < 2000,
                    "selection must bound native VM work before payload reads: {}",
                    selected.steps
                );
                assert!(selected.rows.len() <= 16);
                let (_, steps) = measured_due(&c, 0, vec![], [cursor, cursor]);
                eprintln!("whole due including payload native progress steps={steps}");
                assert!(steps < 3000);

                for seek in [
                    DueSeek::Start,
                    DueSeek::Row,
                    DueSeek::Conversation,
                    DueSeek::Time,
                ] {
                    let sql = due_sql(receipt, seek);
                    let mut plan = c.prepare(&format!("EXPLAIN QUERY PLAN {sql}")).unwrap();
                    let plan: Vec<String> = plan
                        .query_map(params![0, 0, [1u8; 32].as_slice(), 8000, 16], |r| r.get(3))
                        .unwrap()
                        .collect::<Result<_, _>>()
                        .unwrap();
                    eprintln!("receipt={receipt} seek={seek:?} plan={plan:?}");
                    assert!(
                        plan.iter()
                            .all(|p| !p.contains("TEMP B-TREE") && !p.starts_with("SCAN"))
                    );
                    assert!(plan.iter().any(|p| p.contains(if receipt {
                        "receipt_due"
                    } else {
                        "outbox_due"
                    })));
                }
            }
        }
    }
    // Read-only native VM observation of the actual due operation including
    // payload lookups. The callback always continues; no feature/schema change.
    fn measured_due(
        c: &Connection,
        now: u64,
        excluded: Vec<PeerId>,
        cursors: [Option<DueCursor>; 2],
    ) -> (MessageDbReply, u64) {
        unsafe extern "C" fn count(p: *mut std::ffi::c_void) -> std::ffi::c_int {
            unsafe {
                *(p as *mut u64) += 1;
            }
            0
        }
        let mut steps = 0u64;
        // The synchronous connection cannot outlive this stack counter; remove
        // the observer before inspecting/unwrap of the operation result.
        unsafe {
            rusqlite::ffi::sqlite3_progress_handler(
                c.handle(),
                1,
                Some(count),
                (&mut steps as *mut u64).cast(),
            );
        }
        let result = due(
            c,
            Identity {
                peer: PeerId([3; 32]),
                installation: InstallationId([3; 32]),
            },
            now,
            excluded,
            cursors,
        );
        unsafe {
            rusqlite::ffi::sqlite3_progress_handler(c.handle(), 0, None, std::ptr::null_mut());
        }
        (result.unwrap(), steps)
    }
    #[test]
    fn due_hint_native_work_is_bounded_for_empty_future_blocked_and_due_rows() {
        unsafe extern "C" fn count(p: *mut std::ffi::c_void) -> std::ffi::c_int {
            unsafe {
                *(p as *mut u64) += 1;
            }
            0
        }
        let c = backlog(8192);
        let measure = |expected| {
            let mut steps = 0u64;
            unsafe {
                rusqlite::ffi::sqlite3_progress_handler(
                    c.handle(),
                    1,
                    Some(count),
                    (&mut steps as *mut u64).cast(),
                );
            }
            let result = due_hint(&c, 0);
            unsafe {
                rusqlite::ffi::sqlite3_progress_handler(c.handle(), 0, None, std::ptr::null_mut());
            }
            assert_eq!(result.unwrap(), expected);
            eprintln!("due_hint expected={expected} native_VM_steps={steps}");
            assert!(steps < 200, "presence hint must seek, never scan backlog");
        };
        measure(true);
        c.execute("UPDATE outbox SET dispatch_state=2", []).unwrap();
        c.execute("UPDATE receipt_job SET next_retry_at_ms=1", [])
            .unwrap();
        measure(false);
        c.execute("UPDATE outbox SET dispatch_state=0,next_retry_at_ms=1", [])
            .unwrap();
        measure(false);
        c.execute(
            "UPDATE outbox SET next_retry_at_ms=0 WHERE rowid=(SELECT max(rowid) FROM outbox)",
            [],
        )
        .unwrap();
        measure(true);
        c.execute("UPDATE outbox SET dispatch_state=1", []).unwrap();
        measure(false);
        c.execute("UPDATE receipt_job SET next_retry_at_ms=0 WHERE rowid=(SELECT max(rowid) FROM receipt_job)",[]).unwrap();
        measure(true);
        c.execute("DELETE FROM receipt_job", []).unwrap();
        c.execute("DELETE FROM outbox", []).unwrap();
        measure(false);
        c.execute_batch("DROP INDEX receipt_due").unwrap();
        assert!(due_hint(&c, 0).is_err(), "probe errors must propagate");
    }

    #[test]
    fn due_later_time_and_full_payload_batch_remain_bounded() {
        let c = backlog(8192);
        for table in ["outbox", "receipt_job"] {
            c.execute(
                &format!("UPDATE {table} SET next_retry_at_ms=5 WHERE conversation=?1"),
                params![[2u8; 32].as_slice()],
            )
            .unwrap();
        }
        let cursor = Some(DueCursor {
            at: 0,
            conversation: ConversationId([1; 32]),
            rowid: 8192,
        });
        for receipt in [false, true] {
            assert!(scan_due(&c, receipt, 4, cursor).unwrap().rows.is_empty());
            let selected = scan_due(&c, receipt, 5, cursor).unwrap();
            assert_eq!(selected.rows.len(), 1);
            assert_eq!(selected.rows[0].1, PeerId([2; 32]));
            assert!(selected.steps < 2000);
            eprintln!(
                "later-time receipt={receipt} native VMsteps={}",
                selected.steps
            );
        }
        for peer in 3u8..=18 {
            c.execute(
                "INSERT INTO conversation VALUES(?1,?1,0,?1,0,0,1)",
                params![[peer; 32].as_slice()],
            )
            .unwrap();
            c.execute("INSERT INTO message VALUES(?1,?1,?1,?2,0,?1,?1,0,0,'body',0,0,NULL,NULL,0,0,NULL,NULL,X'',1)",params![[peer;32].as_slice(),[peer;16].as_slice()]).unwrap();
            c.execute(
                "INSERT INTO receipt_job VALUES(?1,?1,?1,?2,?1,1,0,0)",
                params![[peer; 32].as_slice(), [peer; 16].as_slice()],
            )
            .unwrap();
            c.execute(
                "INSERT INTO outbox(conversation,sender_peer,sender_install,msg_id,codec,wire,attempts,retry_delay_ms,next_retry_at_ms,dispatch_state) VALUES(?1,?1,?1,?2,2,X'01',0,0,0,0)",
                params![[peer; 32].as_slice(), [peer; 16].as_slice()],
            )
            .unwrap();
        }
        let (MessageDbReply::Due(text, receipts, _), steps) =
            measured_due(&c, 5, vec![], [cursor, cursor])
        else {
            unreachable!()
        };
        assert_eq!(text.len(), 16);
        assert_eq!(receipts.len(), 16);
        eprintln!("32 payload candidates native progress steps={steps}");
        assert!(steps < 5000);
    }
    #[test]
    fn excluded_backlog_continues_to_other_peer_and_wraps() {
        let c = backlog(8192);
        let mut cursors = [None, None];
        for page in 0..=512 {
            let (MessageDbReply::Due(text, receipts, next), steps) =
                measured_due(&c, 0, vec![PeerId([1; 32])], cursors)
            else {
                unreachable!()
            };
            assert!(steps < 3000);
            assert!(text.len() + receipts.len() <= 32);
            if page < 512 {
                assert!(text.is_empty() && receipts.is_empty());
            } else {
                assert_eq!(text.len(), 1);
                assert_eq!(receipts.len(), 1);
                assert_eq!(receipts[0].peer, PeerId([2; 32]));
            }
            cursors = next;
        }
        assert!(cursors.iter().all(Option::is_none));
        let (MessageDbReply::Due(text, receipts, _), steps) = measured_due(&c, 0, vec![], cursors)
        else {
            unreachable!()
        };
        assert!(steps < 3000);
        assert_eq!(text.len(), 1);
        assert_eq!(receipts.len(), 1);
        assert_eq!(receipts[0].peer, PeerId([1; 32]));
    }
}

/// Whether received message `key` came to this device itself, or over MLS: such a message has a
/// `processed_ct` row (codec 1 or 2), and none is ever deleted. A text from before MLS that
/// another own device handed over has none (M9b spec 8.4): its sender never tried this device and
/// refuses its receipts.
fn came_here(c: &Connection, key: MessageKey) -> R<bool> {
    c.query_row(
        "SELECT EXISTS(SELECT 1 FROM message m JOIN processed_ct p ON p.codec IN (1,2) AND p.sender_peer=m.sender_peer AND p.sender_install=m.sender_install AND p.hash=m.payload_hash WHERE m.conversation=?1 AND m.sender_peer=?2 AND m.sender_install=?3 AND m.msg_id=?4)",
        params![key.conversation.0.as_slice(), key.sender.0.as_slice(), key.installation.0.as_slice(), key.id.0.as_slice()],
        |r| r.get(0),
    )
    .map_err(sql_error)
}

fn mark_read(
    c: &mut Connection,
    identity: Identity,
    local: &LocalAccount,
    id: ConversationId,
    keys: Vec<MessageKey>,
    (now, wall): (u64, u64),
    #[cfg(all(feature = "test-hooks", debug_assertions))] fault: Option<
        crate::storage::worker::CommitFault,
    >,
) -> R<MessageDbReply> {
    if keys.len() > 50 {
        return Err(invalid());
    }
    let now = integer(now)?;
    let tx = c.transaction().map_err(sql_error)?;
    let current = conversation(&tx, id)?;
    let share_read: bool = tx
        .query_row("SELECT share_read FROM service_local WHERE id=1", [], |row| row.get(0))
        .map_err(sql_error)?;
    // Validate the whole supplied visible set before changing any fact or job.
    for key in &keys {
        if key.conversation != id {
            return Err(invalid());
        }
        let view = find(&tx, *key)?.ok_or_else(missing)?;
        if view.outgoing || key.sender == identity.peer || Some(key.sender) != current.peer {
            return Err(invalid());
        }
    }
    let mut changed = 0usize;
    for key in keys {
        let k = key;
        let count = tx.execute("UPDATE message SET seen_local=1 WHERE conversation=?1 AND sender_peer=?2 AND sender_install=?3 AND msg_id=?4 AND seen_local=0", params![k.conversation.0.as_slice(), k.sender.0.as_slice(), k.installation.0.as_slice(), k.id.0.as_slice()]).map_err(sql_error)?;
        if count == 0 {
            continue;
        }
        changed += count;
        if !share_read || !came_here(&tx, k)? {
            continue;
        }
        // Read subsumes Delivered. Repeating mark_read never resets an existing obligation's backoff.
        tx.execute("DELETE FROM receipt_job WHERE conversation=?1 AND sender_peer=?2 AND sender_install=?3 AND msg_id=?4 AND recipient_install=?5 AND kind=1", params![k.conversation.0.as_slice(), k.sender.0.as_slice(), k.installation.0.as_slice(), k.id.0.as_slice(), identity.installation.0.as_slice()]).map_err(sql_error)?;
        tx.execute(
            "INSERT OR IGNORE INTO receipt_job VALUES(?1,?2,?3,?4,?5,2,?6,0)",
            params![
                k.conversation.0.as_slice(),
                k.sender.0.as_slice(),
                k.installation.0.as_slice(),
                k.id.0.as_slice(),
                identity.installation.0.as_slice(),
                now
            ],
        )
        .map_err(sql_error)?;
        // Ruling 36: only a storage failure fails the read; when the MLS state cannot seal the
        // receipt here (unreadable, no group, seal failed) the receipt job seals it later.
        if let Err(e) = super::mls_store::seal_read(&tx, identity, local, k, wall)
            && matches!(e.code, ErrorCode::StorageUncertain | ErrorCode::StorageFull)
        {
            return Err(e);
        }
    }
    if changed > 0 {
        let rev = bump(&tx)?;
        tx.execute(
            "UPDATE conversation SET unread=unread-?2,change_revision=?3 WHERE id=?1",
            params![id.0.as_slice(), changed as i64, integer(rev)?],
        )
        .map_err(sql_error)?;
    }
    // The user read the conversation here (also when nothing was unread, Ruling R13).
    let ended = super::push_store::read_up(&tx, id)?;
    // Ruling R21: what the notification shows follows the read (cancelled once nothing is
    // unread, else updated without alerting); a read that changed nothing leaves it.
    let notify = if changed > 0 || ended {
        notify_items(&tx, &local.contacts, &[], &[id])?
    } else {
        Vec::new()
    };
    commit(
        tx,
        #[cfg(all(feature = "test-hooks", debug_assertions))]
        fault,
    )?;
    // How many were read just now (M7: only those clear notifications on my other devices).
    Ok(MessageDbReply::Read(changed as u64, notify))
}
