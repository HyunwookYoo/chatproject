//! Push rows of the message store (M7, schema v4): the handles this device has (`push_local`,
//! `push_tag`), the ones others announced (`push_peer`, `push_own`) and the per-device delivery
//! of sealed `PushHandle` frames and (M8, kind 2) `QueueRef` frames (`push_delivery`, the
//! `mls_delivery` way). Every statement on `push_delivery` names the kinds it means. The `pub(super)`
//! helpers run inside the caller's transaction; each `PushDbOp` is its own transaction (one per
//! conversation for `Seal`).
use push_wire::{
    BASE64URL_NOPAD, PUSH_CIPHER_MAX, Platform, PushItem, PushItemKind, PushRequest,
    RENEW_AFTER_MS, Tag,
};
use rusqlite::{Connection, OptionalExtension, Transaction, params};
use std::collections::BTreeMap;

use super::mls_group::{Delivery, group_row, signer_of, sql};
use super::group_store::view::writers;
use super::mls_store::{Fault, finish, seal_one};
use super::store::{Identity, MessageDbReply, bytes, integer, uint};
use super::types::{ConversationId, MessageId, MessageKey};
use crate::account::{InstallationId, PeerId, storage::schema::LocalAccount};
use crate::mailbox::wire::HandoffEntry;
use crate::mls::{
    MlsProvider,
    kv::KvStore,
    payload::{ChatMessage, push_handle_message},
    push_ct::strip_group_id,
    wire::MlsFrame,
};
use crate::push::{PushStatus, ios_state};
use crate::{CoreError, ErrorCode};
use openmls_traits::OpenMlsProvider as _;

type R<T> = Result<T, CoreError>;

/// Most due `push_delivery` rows one `DueDeliveries` returns.
const DUE_MAX: i64 = 16;
/// Most unreachable recipients one `UnreachableDue` returns.
const UNREACHABLE_MAX: usize = 64;
/// A frame refused this often (about 9 min of connection), for want of the group or of the contact, is
/// worth no dial of its own: it goes when there is a session anyway, or when the recipient joins the
/// group (`joined`).
pub(crate) const DIAL_TRIES: u64 = 10;

/// This device's `push_local` row.
#[derive(Clone)]
pub(crate) struct PushLocal {
    pub enabled: bool,
    pub platform: Option<Platform>,
    pub token: Option<String>,
    pub own_handle: Option<Vec<u8>>,
}

/// The handles one renewal asks the proxy for: the conversations (with their tags) and the
/// own-device tag, under `platform` and `token`.
pub(crate) struct RenewPlan {
    pub platform: Platform,
    pub token: String,
    pub due: Vec<(ConversationId, Tag)>,
    pub own: Option<Tag>,
}

/// Handles the proxy issued for one renewal under `platform` and `token`.
pub(crate) struct Issued {
    pub platform: Platform,
    pub token: String,
    /// Wall time they are stored as issued at (each conversation: at least its last + 1).
    pub now: u64,
    pub handles: Vec<(ConversationId, Tag, Vec<u8>)>,
    pub own: Option<(Tag, Vec<u8>)>,
}

/// What a `push_delivery` row carries: one frame of each kind per conversation and recipient.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum FrameKind {
    PushHandle = 1,
    /// M8 spec 7: sealed by `queue_store`.
    QueueRef = 2,
}

impl FrameKind {
    pub(crate) fn value(self) -> i64 {
        self as i64
    }
    fn from_value(value: i64) -> Option<Self> {
        match value {
            1 => Some(Self::PushHandle),
            2 => Some(Self::QueueRef),
            _ => None,
        }
    }
}

fn frame_kind(r: &rusqlite::Row<'_>, index: usize) -> rusqlite::Result<FrameKind> {
    let value: i64 = r.get(index)?;
    FrameKind::from_value(value).ok_or(rusqlite::Error::IntegralValueOutOfRange(index, value))
}

/// A due `push_delivery` row.
pub(crate) struct PushDue {
    pub conversation: ConversationId,
    pub recipient: InstallationId,
    pub kind: FrameKind,
    pub wire: Vec<u8>,
    /// Tries over a session before this one.
    pub attempts: u64,
}

/// The push decision of a text's first attempt (spec 6.1), made inside the transaction that
/// records the attempt's outcome: what the actor knows, and the `/push` decided on.
pub(crate) struct FirstAttempt {
    /// The peer account's current devices.
    pub devices: Vec<InstallationId>,
    /// The devices the attempt reached: the one that acknowledged the text, and those sent a
    /// copy of it.
    pub reached: Vec<InstallationId>,
    /// Those of them that were sent a copy, with their accounts. Nobody knows yet whether they
    /// took it.
    pub copied: Vec<(PeerId, InstallationId)>,
    /// Pushes may go out. Without them only `open` is decided.
    pub push: bool,
    pub wall: u64,
    /// Set by `decide`: the push to send, if any.
    pub batch: Option<PushBatch>,
    /// Set by `decide`: the devices of `copied` that are decided on with their answer.
    pub open: Vec<InstallationId>,
    /// Set by `decide`: the text was pushed before. No row stands for the devices of `open`, and only
    /// their queues are left to decide on.
    pub pushed: bool,
}

/// The conversation a received push's tag names (spec 5.3): one with an MLS group, whose current
/// handle carries that tag, or a group this device is in, which one of a while ago may name too.
pub(crate) struct Tagged {
    pub conversation: ConversationId,
    pub of: TaggedOf,
}
pub(crate) enum TaggedOf {
    Contact { peer: PeerId, group_id: Vec<u8> },
    Group { title: String },
}

/// Whose handles a `/push` carries, so where a `gone` one is withdrawn.
#[derive(Clone, Copy)]
pub(crate) enum PushTo {
    /// The peers' of this conversation (`push_peer`).
    Peer(ConversationId),
    /// My own devices' (`push_own`).
    Own,
    /// Those on the cards of this group (`group_card`).
    Group(ConversationId),
}

/// A device that has not answered to the copy of a text of this device to contact `peer`.
pub(crate) struct CopyLeft {
    pub key: MessageKey,
    pub peer: PeerId,
    pub to: InstallationId,
}

/// One `/push` request, and for each of its items (same order) whose handle it carries, so a
/// `gone` result withdraws exactly that handle.
pub(crate) struct PushBatch {
    pub to: PushTo,
    pub targets: Vec<(InstallationId, Vec<u8>)>,
    pub request: PushRequest,
}

impl FirstAttempt {
    /// Decides once per text, in the caller's transaction: nothing while push is off here or
    /// before the text is sealed; otherwise `pushed = 1`, and each current device of the peer
    /// with a handle that the attempt did not reach gets the text's ciphertext without its group
    /// id (`cipher`, or `wake` when that is over `PUSH_CIPHER_MAX`). A ciphertext that cannot be
    /// stripped is not pushed, then or later: a push is never tried again. The devices sent a copy
    /// are decided on later.
    pub(super) fn decide(&mut self, tx: &Transaction<'_>, key: MessageKey) -> R<()> {
        let id = params![
            key.conversation.0.as_slice(),
            key.sender.0.as_slice(),
            key.installation.0.as_slice(),
            key.id.0.as_slice()
        ];
        let row: Option<(bool, i64, Vec<u8>)> = tx
            .query_row(
                "SELECT pushed,codec,wire FROM outbox WHERE conversation=?1 AND sender_peer=?2 AND sender_install=?3 AND msg_id=?4",
                id,
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()
            .map_err(sql)?;
        let wire = match row {
            Some((false, 2, wire)) => wire,
            Some((true, 2, _)) => {
                self.open = self.copied.iter().map(|(_, device)| *device).collect();
                self.pushed = true;
                return Ok(());
            }
            _ => return Ok(()),
        };
        self.open = open_copies(tx, key, &self.copied, self.wall)?;
        if !self.push || !load_local(tx)?.enabled {
            return Ok(());
        }
        tx.execute(
            "UPDATE outbox SET pushed=1 WHERE conversation=?1 AND sender_peer=?2 AND sender_install=?3 AND msg_id=?4",
            id,
        )
        .map_err(sql)?;
        let Some(stripped) = stripped_ciphertext(&wire) else {
            return Ok(());
        };
        self.batch = text_batch(tx, key.conversation, &stripped, |i| {
            self.devices.contains(i) && !self.reached.contains(i)
        })?;
        Ok(())
    }
}

/// The push of a text to the `wanted` devices of the peer that announced a handle.
fn text_batch(
    tx: &Transaction<'_>,
    conversation: ConversationId,
    stripped: &[u8],
    wanted: impl Fn(&InstallationId) -> bool,
) -> R<Option<PushBatch>> {
    let targets: Vec<(InstallationId, Vec<u8>)> = {
        let mut q = tx
            .prepare("SELECT installation,handle FROM push_peer WHERE conversation=?1 AND handle IS NOT NULL ORDER BY installation")
            .map_err(sql)?;
        q.query_map(params![conversation.0.as_slice()], |r| {
            Ok((InstallationId(bytes(r, 0)?), r.get(1)?))
        })
        .map_err(sql)?
        .collect::<Result<Vec<_>, _>>()
        .map_err(sql)?
    };
    let targets: Vec<_> = targets.into_iter().filter(|(i, _)| wanted(i)).collect();
    Ok((!targets.is_empty())
        .then(|| batch(PushTo::Peer(conversation), targets, item_kind(stripped))))
}

// Copies: the devices that were sent a copy of a text of this device and have not answered. A row in
// `group_unpushed` stands for each, as for the devices that lack a text of a group.

/// How long after it was sent a text is still decided on, as in a group.
const COPY_MS: u64 = 86_400_000;

/// Waits for the answers of these devices to a copy of text `key`. One that announced neither a
/// handle nor a queue is left out, as nothing could be done for it.
fn open_copies(
    tx: &Transaction<'_>,
    key: MessageKey,
    copied: &[(PeerId, InstallationId)],
    wall: u64,
) -> R<Vec<InstallationId>> {
    let mut open = Vec::new();
    for (peer, installation) in copied {
        let added = tx
            .execute(
                "INSERT OR REPLACE INTO group_unpushed SELECT ?1,?2,?3,?4,?5 WHERE EXISTS(SELECT 1 FROM push_peer WHERE conversation=?1 AND installation=?4 AND handle IS NOT NULL) OR EXISTS(SELECT 1 FROM queue_peer WHERE conversation=?1 AND installation=?4 AND queue_id IS NOT NULL AND dead=0)",
                params![
                    key.conversation.0.as_slice(),
                    key.id.0.as_slice(),
                    peer.0.as_slice(),
                    installation.0.as_slice(),
                    integer(wall)?
                ],
            )
            .map_err(sql)?;
        if added > 0 {
            open.push(*installation);
        }
    }
    Ok(open)
}

/// The frame of this device's text `key` while a copy of it waits for an answer, from the log: the
/// outbox row goes with the first `Ack`.
fn open_frame(c: &Connection, key: MessageKey) -> R<Option<Vec<u8>>> {
    let body: Option<Vec<u8>> = c
        .query_row(
            "SELECT s.body FROM mailbox_store s JOIN message m USING(conversation,sender_peer,sender_install,msg_id) WHERE s.conversation=?1 AND s.sender_peer=?2 AND s.sender_install=?3 AND s.msg_id=?4 AND s.kind=1 AND m.cancel_requested=0 AND EXISTS(SELECT 1 FROM group_unpushed WHERE conversation=?1 AND msg_id=?4) ORDER BY s.seq DESC LIMIT 1",
            params![
                key.conversation.0.as_slice(),
                key.sender.0.as_slice(),
                key.installation.0.as_slice(),
                key.id.0.as_slice()
            ],
            |r| r.get(0),
        )
        .optional()
        .map_err(sql)?;
    Ok(body.map(|body| crate::account::auth::envelope(17, &body)))
}

/// Text `key` waits for no answer of `devices` any more. Those of `push` that it waited for are
/// pushed to, once, unless the contact has read the text on another device.
fn end_copies(
    tx: &Transaction<'_>,
    key: MessageKey,
    devices: &[InstallationId],
    push: &[InstallationId],
) -> R<Option<PushBatch>> {
    let frame = if push.is_empty() {
        None
    } else {
        open_frame(tx, key)?
    };
    let mut ended = Vec::new();
    for device in devices {
        let rows = tx
            .execute(
                "DELETE FROM group_unpushed WHERE conversation=?1 AND msg_id=?2 AND installation=?3",
                params![
                    key.conversation.0.as_slice(),
                    key.id.0.as_slice(),
                    device.0.as_slice()
                ],
            )
            .map_err(sql)?;
        if rows > 0 {
            ended.push(*device);
        }
    }
    let Some(stripped) = frame.as_deref().and_then(stripped_ciphertext) else {
        return Ok(None);
    };
    let read: bool = tx
        .query_row(
            "SELECT read_at_ms IS NOT NULL FROM message WHERE conversation=?1 AND sender_peer=?2 AND sender_install=?3 AND msg_id=?4",
            params![
                key.conversation.0.as_slice(),
                key.sender.0.as_slice(),
                key.installation.0.as_slice(),
                key.id.0.as_slice()
            ],
            |r| r.get(0),
        )
        .map_err(sql)?;
    if read || !load_local(tx)?.enabled {
        return Ok(None);
    }
    text_batch(tx, key.conversation, &stripped, |i| {
        ended.contains(i) && push.contains(i)
    })
}

/// The texts to contacts that still wait for answers, after dropping those that are too old.
fn copies_left(tx: &Transaction<'_>, identity: Identity, wall: u64) -> R<Vec<CopyLeft>> {
    tx.execute(
        "DELETE FROM group_unpushed WHERE made_at_ms<?1 AND conversation IN (SELECT id FROM conversation WHERE kind=1)",
        params![integer(wall.saturating_sub(COPY_MS))?],
    )
    .map_err(sql)?;
    tx.prepare("SELECT u.conversation,u.msg_id,v.peer,u.installation FROM group_unpushed u JOIN conversation v ON v.id=u.conversation WHERE v.kind=1 ORDER BY u.made_at_ms")
        .map_err(sql)?
        .query_map([], |r| {
            Ok(CopyLeft {
                key: MessageKey {
                    conversation: ConversationId(bytes(r, 0)?),
                    sender: identity.peer,
                    installation: identity.installation,
                    id: MessageId(bytes(r, 1)?),
                },
                peer: PeerId(bytes(r, 2)?),
                to: InstallationId(bytes(r, 3)?),
            })
        })
        .map_err(sql)?
        .collect::<Result<_, _>>()
        .map_err(sql)
}
/// The ciphertext without its group id, or only the word that there is one if it is too long.
pub(super) fn item_kind(stripped: &[u8]) -> PushItemKind {
    if stripped.len() <= PUSH_CIPHER_MAX {
        PushItemKind::Cipher {
            e: BASE64URL_NOPAD.encode(stripped),
        }
    } else {
        PushItemKind::Wake
    }
}

/// The MLS ciphertext of a stored kind 17 `App` frame, its group id stripped (spec 5.3).
fn stripped_ciphertext(wire: &[u8]) -> Option<Vec<u8>> {
    let inner = crate::account::auth::payload(wire, 17).ok()?;
    let MlsFrame::App { ciphertext, .. } = MlsFrame::decode(&inner).ok()? else {
        return None;
    };
    strip_group_id(&ciphertext).ok()
}

/// One request with an item of `kind` for each target's handle.
pub(super) fn batch(
    to: PushTo,
    targets: Vec<(InstallationId, Vec<u8>)>,
    kind: PushItemKind,
) -> PushBatch {
    let items = targets
        .iter()
        .map(|(_, handle)| PushItem {
            handle: BASE64URL_NOPAD.encode(handle),
            kind: kind.clone(),
        })
        .collect();
    PushBatch {
        to,
        targets,
        request: PushRequest { items },
    }
}

pub(crate) enum PushDbOp {
    Local,
    /// The platform `push_configure` gave. A change drops the token and every handle.
    Configure(Option<Platform>),
    /// A new FCM/APNs token. A change (taken only while push is on) drops every handle so the
    /// next renewal issues them all again (spec 5.1).
    SetToken { platform: Platform, token: String },
    /// Push on, or off at `now` (wall): off drops the token and the handles and queues a
    /// withdrawal for every conversation that had one (spec 8).
    SetEnabled { enabled: bool, now: u64 },
    /// What is due at `now` (wall), after giving every conversation with a group a tag. `own`:
    /// the account has another device, so an Android device keeps an own-device handle.
    Renew { now: u64, own: bool },
    StoreIssued(Box<Issued>),
    /// Seals a `PushHandle` (or a withdrawal) for every conversation whose current state is not
    /// announced yet, queued for each current device of its peer (`devices`); `wall` is the
    /// frame time of the log, `now` the scheduler time the deliveries are due at.
    Seal {
        devices: Vec<(PeerId, Vec<InstallationId>)>,
        wall: u64,
        now: u64,
    },
    DueDeliveries {
        now: u64,
        recipients: Vec<InstallationId>,
    },
    UnreachableDue { now: u64 },
    /// `handles_waiting`. Replies `Waiting`.
    HandlesWaiting { since: u64 },
    Delivered {
        conversation: ConversationId,
        recipient: InstallationId,
        kind: FrameKind,
        wire: Vec<u8>,
        outcome: Delivery,
        now: u64,
    },
    /// `recipient` has the conversation's group now (its `Welcome` was acknowledged): its frames
    /// there are due at `now` (scheduler time), the back-off started over. Replies `Count`.
    Joined {
        conversation: ConversationId,
        recipient: InstallationId,
        now: u64,
    },
    /// The queued frames of both kinds for a mailbox (M6 spec 7), one per conversation and
    /// frame; marked handed off. Only frames queued for a device of the peer account: a mailbox
    /// delivers to that account alone, so a row of one of my devices (`own`) is no reason.
    HandOff { own: Vec<InstallationId> },
    /// Drops what revoked or unlisted devices announced and what is queued for them: `own` are
    /// this account's other current devices, `peers` each known account's current ones.
    Prune {
        own: Vec<InstallationId>,
        peers: Vec<(PeerId, Vec<InstallationId>)>,
    },
    Status,
    /// The `read` push for those of my devices in `offline` (no session now) that announced an
    /// own-device handle (spec 7); none while push is off here.
    ReadClear { offline: Vec<InstallationId> },
    /// The proxy answered `gone` for these handles: a peer's (of `conversation`) becomes a
    /// withdrawal that keeps its send time (Ruling R10), my own device's goes. A handle replaced
    /// meanwhile stays. Those of a group are the group's (`GroupDbOp::PushGone`).
    Gone {
        conversation: Option<ConversationId>,
        gone: Vec<(InstallationId, Vec<u8>)>,
    },
    /// These own texts (each with its peer's current devices) go to a mailbox before their
    /// first attempt had a result: their push is decided now as if no device was reached, in
    /// one transaction (spec 6.1: the mailbox never pushes, and this device may be suspended
    /// before its next attempt). Replies `Batches`.
    HandedOff {
        texts: Vec<(MessageKey, Vec<InstallationId>)>,
    },
    /// `end_copies`. Replies `Batch`.
    EndCopies {
        key: MessageKey,
        devices: Vec<InstallationId>,
        push: Vec<InstallationId>,
    },
    /// `copies_left` at `wall`. Replies `CopiesLeft`.
    CopiesLeft {
        wall: u64,
    },
    /// `open_frame`. Replies `Frame`.
    OpenFrame(MessageKey),
    /// The conversation of a received push's tag, if this device has a current handle with it
    /// (a withdrawn one, or one of a conversation gone, names none). `now` is wall time. Replies `Tagged`.
    Tagged { tag: Tag, now: u64 },
    /// Whether a received text is seen here already (`None`: not stored). Replies `Seen`.
    Seen(MessageKey),
    /// Whether a read clear push's tag is this device's own-device tag with a current handle
    /// (spec 7; withdrawn, it names nothing). Replies `Own`.
    OwnTag(Tag),
    /// A "새 메시지" notification alerts for a push of the conversation (Ruling R13): marks it,
    /// and replies `Generic` with its unread count and whether one alerted already.
    Generic(ConversationId),
}

impl PushDbOp {
    pub(crate) fn writes(&self) -> bool {
        !matches!(
            self,
            Self::Local
                | Self::DueDeliveries { .. }
                | Self::UnreachableDue { .. }
                | Self::HandlesWaiting { .. }
                | Self::Status
                | Self::ReadClear { .. }
                | Self::OpenFrame(_)
                | Self::Tagged { .. }
                | Self::Seen(_)
                | Self::OwnTag(_)
        )
    }
}

pub(crate) enum PushDbReply {
    Local(PushLocal),
    Count(u64),
    /// `None`: push is off, or this device has no platform or token.
    Plan(Option<RenewPlan>),
    Sealed {
        announced: u32,
        withdrawn: u32,
    },
    /// Due rows of the given recipients, when the next row is due (`None`: no later one), and
    /// whether any due row (of any recipient) is left.
    Due {
        rows: Vec<PushDue>,
        next: Option<u64>,
        left: bool,
    },
    /// Due rows' recipients with the account of their conversation.
    Unreachable(Vec<(ConversationId, InstallationId, PeerId)>),
    Waiting(bool),
    Handoff(Vec<HandoffEntry>),
    /// Some conversation has a state not sealed yet.
    Pruned {
        unsealed: bool,
    },
    Status(PushStatus),
    /// The push to send, if any.
    Batch(Option<PushBatch>),
    /// The pushes to send, one per message.
    Batches(Vec<PushBatch>),
    CopiesLeft(Vec<CopyLeft>),
    Frame(Option<Vec<u8>>),
    /// What `FirstAttempt::decide` set.
    First {
        batch: Option<PushBatch>,
        open: Vec<InstallationId>,
        pushed: bool,
    },
    Tagged(Option<Tagged>),
    Seen(Option<bool>),
    Own(bool),
    Generic { unread: u64, pending: bool },
}

pub(super) fn push_op(
    c: &mut Connection,
    identity: Identity,
    local: &LocalAccount,
    op: PushDbOp,
    fault: Fault,
) -> R<MessageDbReply> {
    let reply = match op {
        PushDbOp::Local => PushDbReply::Local(load_local(c)?),
        PushDbOp::Configure(platform) => {
            let tx = c.transaction().map_err(sql)?;
            let stored = load_local(&tx)?.platform;
            if stored == platform {
                return Ok(MessageDbReply::Push(PushDbReply::Count(0)));
            }
            tx.execute(
                "UPDATE push_local SET platform=?1,token=NULL,own_handle=NULL WHERE id=1",
                params![platform.map(Platform::to_byte)],
            )
            .map_err(sql)?;
            drop_handles(&tx)?;
            finish(tx, fault)?;
            PushDbReply::Count(1)
        }
        PushDbOp::SetToken { platform, token } => {
            if token.is_empty() || token.len() > push_wire::MAX_TOKEN {
                return Err(CoreError::new(ErrorCode::InvalidConfig, "push_token"));
            }
            let tx = c.transaction().map_err(sql)?;
            let stored = load_local(&tx)?;
            // Off: the token is not kept (spec 8); the app sets it again when push is on.
            if !stored.enabled
                || (stored.platform == Some(platform) && stored.token.as_ref() == Some(&token))
            {
                return Ok(MessageDbReply::Push(PushDbReply::Count(0)));
            }
            tx.execute(
                "UPDATE push_local SET platform=?1,token=?2,own_handle=NULL WHERE id=1",
                params![platform.to_byte(), token],
            )
            .map_err(sql)?;
            drop_handles(&tx)?;
            finish(tx, fault)?;
            PushDbReply::Count(1)
        }
        PushDbOp::SetEnabled { enabled, now } => {
            let tx = c.transaction().map_err(sql)?;
            if load_local(&tx)?.enabled == enabled {
                return Ok(MessageDbReply::Push(PushDbReply::Count(0)));
            }
            let mut withdrawn = 0;
            if enabled {
                tx.execute("UPDATE push_local SET enabled=1 WHERE id=1", [])
                    .map_err(sql)?;
            } else {
                tx.execute(
                    "UPDATE push_local SET enabled=0,token=NULL,own_handle=NULL WHERE id=1",
                    [],
                )
                .map_err(sql)?;
                // Every conversation that ever had a handle gets an empty one, sent later than
                // anything sent before (Ruling R11); one never issued has nothing to withdraw.
                withdrawn = tx
                    .execute(
                        "UPDATE push_tag SET handle=NULL,issued_at_ms=max(?1,issued_at_ms+1),announced=0 WHERE issued_at_ms IS NOT NULL",
                        params![integer(now)?],
                    )
                    .map_err(sql)?;
                drop_handles(&tx)?;
            }
            finish(tx, fault)?;
            PushDbReply::Count(withdrawn as u64)
        }
        PushDbOp::Renew { now, own } => PushDbReply::Plan(renew(c, now, own, fault)?),
        PushDbOp::StoreIssued(issued) => PushDbReply::Count(store_issued(c, &issued, fault)?),
        PushDbOp::Seal { devices, wall, now } => {
            let (announced, withdrawn) = seal(c, identity, local, &devices, wall, now, fault)?;
            PushDbReply::Sealed {
                announced,
                withdrawn,
            }
        }
        PushDbOp::DueDeliveries { now, recipients } => due(c, now, &recipients)?,
        PushDbOp::UnreachableDue { now } => {
            let mine = local.records.accepted.iter();
            let mine: Vec<_> =
                mine.flat_map(|own| &own.record.devices).map(|device| device.installation_id).collect();
            let gives = |to: &InstallationId, peer: &PeerId| {
                local.contacts.iter().any(|contact| contact.peer == *peer) || mine.contains(to)
            };
            PushDbReply::Unreachable(unreachable(c, now, gives)?)
        }
        PushDbOp::HandlesWaiting { since } => {
            let contact = |peer: &PeerId| local.contacts.iter().any(|c| c.peer == *peer);
            PushDbReply::Waiting(handles_waiting(c, since, contact)?)
        }
        PushDbOp::Delivered {
            conversation,
            recipient,
            kind,
            wire,
            outcome,
            now,
        } => PushDbReply::Count(delivered(
            c,
            (conversation, recipient, kind, &wire),
            outcome,
            now,
            fault,
        )?),
        PushDbOp::Joined {
            conversation,
            recipient,
            now,
        } => PushDbReply::Count(joined(c, conversation, recipient, now, fault)?),
        PushDbOp::HandOff { own } => PushDbReply::Handoff(hand_off(c, &own, fault)?),
        PushDbOp::Prune { own, peers } => {
            prune(c, &own, &peers, fault)?;
            // A state not sealed for want of a known device may be sealed now. A group's handle is on
            // this device's card and never sealed.
            let unsealed = c
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM push_tag WHERE announced=0 AND conversation NOT IN (SELECT conversation FROM group_chat))",
                    [],
                    |r| r.get(0),
                )
                .map_err(sql)?;
            PushDbReply::Pruned { unsealed }
        }
        PushDbOp::Status => {
            let local = load_local(c)?;
            let (handles, oldest) = c
                .query_row(
                    "SELECT count(*),min(issued_at_ms) FROM push_tag WHERE handle IS NOT NULL",
                    [],
                    |r| Ok((uint(r, 0)?, r.get::<_, Option<i64>>(1)?)),
                )
                .map_err(sql)?;
            PushDbReply::Status(PushStatus {
                enabled: local.enabled,
                platform: local.platform,
                handles: u32::try_from(handles).unwrap_or(u32::MAX),
                oldest_issued_at_ms: oldest.and_then(|at| u64::try_from(at).ok()),
            })
        }
        PushDbOp::ReadClear { offline } => {
            let targets: Vec<(InstallationId, Vec<u8>)> = if load_local(c)?.enabled {
                let mut q = c
                    .prepare("SELECT installation,handle FROM push_own ORDER BY installation")
                    .map_err(sql)?;
                q.query_map([], |r| Ok((InstallationId(bytes(r, 0)?), r.get(1)?)))
                    .map_err(sql)?
                    .collect::<Result<Vec<_>, _>>()
                    .map_err(sql)?
            } else {
                Vec::new()
            };
            let targets: Vec<_> = targets
                .into_iter()
                .filter(|(i, _)| offline.contains(i))
                .collect();
            PushDbReply::Batch(
                (!targets.is_empty()).then(|| batch(PushTo::Own, targets, PushItemKind::Read)),
            )
        }
        PushDbOp::Gone { conversation, gone } => {
            let tx = c.transaction().map_err(sql)?;
            let mut changed = 0;
            for (installation, handle) in &gone {
                changed += match conversation {
                    Some(conversation) => tx.execute(
                        "UPDATE push_peer SET handle=NULL WHERE conversation=?1 AND installation=?2 AND handle=?3",
                        params![conversation.0.as_slice(), installation.0.as_slice(), handle],
                    ),
                    None => tx.execute(
                        "DELETE FROM push_own WHERE installation=?1 AND handle=?2",
                        params![installation.0.as_slice(), handle],
                    ),
                }
                .map_err(sql)?;
            }
            finish(tx, fault)?;
            PushDbReply::Count(changed as u64)
        }
        PushDbOp::HandedOff { texts } => {
            let tx = c.transaction().map_err(sql)?;
            let mut batches = Vec::new();
            for (key, devices) in texts {
                let mut first = FirstAttempt {
                    devices,
                    reached: Vec::new(),
                    copied: Vec::new(),
                    push: true,
                    wall: 0,
                    batch: None,
                    open: Vec::new(),
                    pushed: false,
                };
                first.decide(&tx, key)?;
                batches.extend(first.batch);
            }
            finish(tx, fault)?;
            PushDbReply::Batches(batches)
        }
        PushDbOp::EndCopies { key, devices, push } => {
            let tx = c.transaction().map_err(sql)?;
            let batch = end_copies(&tx, key, &devices, &push)?;
            finish(tx, fault)?;
            PushDbReply::Batch(batch)
        }
        PushDbOp::CopiesLeft { wall } => {
            let tx = c.transaction().map_err(sql)?;
            let left = copies_left(&tx, identity, wall)?;
            finish(tx, fault)?;
            PushDbReply::CopiesLeft(left)
        }
        PushDbOp::OpenFrame(key) => PushDbReply::Frame(open_frame(c, key)?),
        PushDbOp::Tagged { tag, now } => {
            let contact = c
                .query_row(
                    "SELECT p.conversation,v.peer,m.group_id FROM push_tag p JOIN conversation v ON v.id=p.conversation JOIN mls_conversation m ON m.conversation=p.conversation WHERE p.tag=?1 AND p.handle IS NOT NULL",
                    params![tag.as_slice()],
                    |r| {
                        Ok(Tagged {
                            conversation: ConversationId(bytes(r, 0)?),
                            of: TaggedOf::Contact {
                                peer: PeerId(bytes(r, 1)?),
                                group_id: r.get(2)?,
                            },
                        })
                    },
                )
                .optional()
                .map_err(sql)?;
            let group = || {
                c.query_row(
                    &format!("SELECT conversation,title FROM ({GROUP_TAGS}) JOIN group_chat USING(conversation) WHERE live AND tag=?1 AND NOT EXISTS(SELECT 1 FROM push_old_tag WHERE tag=?1 AND until_ms<=?2)"),
                    params![tag.as_slice(), integer(now)?],
                    |r| {
                        Ok(Tagged {
                            conversation: ConversationId(bytes(r, 0)?),
                            of: TaggedOf::Group { title: r.get(1)? },
                        })
                    },
                )
                .optional()
                .map_err(sql)
            };
            PushDbReply::Tagged(match contact {
                Some(contact) => Some(contact),
                None => group()?,
            })
        }
        PushDbOp::Seen(key) => PushDbReply::Seen(
            c.query_row(
                "SELECT seen_local FROM message WHERE conversation=?1 AND sender_peer=?2 AND sender_install=?3 AND msg_id=?4",
                params![
                    key.conversation.0.as_slice(),
                    key.sender.0.as_slice(),
                    key.installation.0.as_slice(),
                    key.id.0.as_slice()
                ],
                |r| r.get(0),
            )
            .optional()
            .map_err(sql)?,
        ),
        PushDbOp::OwnTag(tag) => PushDbReply::Own(
            c.query_row(
                "SELECT EXISTS(SELECT 1 FROM push_local WHERE id=1 AND own_tag=?1 AND own_handle IS NOT NULL)",
                params![tag.as_slice()],
                |r| r.get(0),
            )
            .map_err(sql)?,
        ),
        PushDbOp::Generic(conversation) => {
            let tx = c.transaction().map_err(sql)?;
            let id = params![conversation.0.as_slice()];
            let unread = tx
                .query_row("SELECT unread FROM conversation WHERE id=?1", id, |r| uint(r, 0))
                .optional()
                .map_err(sql)?
                .unwrap_or(0);
            let pending = generic_pending(&tx, conversation)?;
            tx.execute("UPDATE push_tag SET generic=1 WHERE conversation=?1", id)
                .map_err(sql)?;
            finish(tx, fault)?;
            PushDbReply::Generic { unread, pending }
        }
    };
    Ok(MessageDbReply::Push(reply))
}

/// The tags of all groups, also those of a while ago, and whether a push of one names its group now:
/// this device is in, and the tag has a handle. An old tag has an end, which `Tagged` looks at; its state
/// file stays until the app looks after the tags again (`renew`), as nothing else can take it away.
const GROUP_TAGS: &str = "SELECT t.tag,t.conversation,t.has AND g.phase=0 AND g.joined_at_ms IS NOT NULL AS live FROM (SELECT tag,conversation,handle IS NOT NULL AS has FROM push_tag UNION ALL SELECT tag,conversation,1 FROM push_old_tag) t JOIN group_chat g USING(conversation)";

/// No push comes any more for what this device gave out. `issued_at_ms` stays: it is the floor of the
/// next frame time (Ruling R11).
fn drop_handles(tx: &Transaction<'_>) -> R<()> {
    tx.execute("UPDATE push_tag SET handle=NULL", []).map_err(sql)?;
    tx.execute("DELETE FROM push_old_tag", []).map_err(sql)?;
    ios_state::changed_all();
    Ok(())
}

pub(super) fn new_tag() -> R<Tag> {
    let mut tag: Tag = [0; 16];
    getrandom::fill(&mut tag).map_err(|_| CoreError::new(ErrorCode::NotAvailable, "push_tag"))?;
    Ok(tag)
}

pub(super) fn load_local(c: &Connection) -> R<PushLocal> {
    c.query_row(
        "SELECT enabled,platform,token,own_handle FROM push_local WHERE id=1",
        [],
        |r| {
            Ok(PushLocal {
                enabled: r.get(0)?,
                platform: r
                    .get::<_, Option<u8>>(1)?
                    .and_then(Platform::from_byte),
                token: r.get(2)?,
                own_handle: r.get(3)?,
            })
        },
    )
    .map_err(sql)
}

fn renew(c: &mut Connection, now: u64, own: bool, fault: Fault) -> R<Option<RenewPlan>> {
    let tx = c.transaction().map_err(sql)?;
    let local = load_local(&tx)?;
    let (true, Some(platform), Some(token)) = (local.enabled, local.platform, local.token) else {
        return Ok(None);
    };
    let old: Vec<Tag> = tx
        .prepare("DELETE FROM push_old_tag WHERE until_ms<=?1 RETURNING tag")
        .map_err(sql)?
        .query_map(params![integer(now)?], |r| bytes::<16>(r, 0))
        .map_err(sql)?
        .collect::<Result<_, _>>()
        .map_err(sql)?;
    old.into_iter().for_each(ios_state::gone);
    // Spec 5.1: every conversation with a group gets a tag of its own (never announced yet), and so does
    // every group that this device is in.
    let untagged: Vec<[u8; 32]> = {
        let mut q = tx
            .prepare("SELECT m.conversation FROM (SELECT conversation FROM mls_conversation UNION SELECT conversation FROM group_chat WHERE phase=0 AND joined_at_ms IS NOT NULL) m WHERE NOT EXISTS(SELECT 1 FROM push_tag p WHERE p.conversation=m.conversation)")
            .map_err(sql)?;
        q.query_map([], |r| bytes::<32>(r, 0))
            .map_err(sql)?
            .collect::<Result<_, _>>()
            .map_err(sql)?
    };
    for conversation in untagged {
        tx.execute(
            "INSERT INTO push_tag VALUES(?1,?2,NULL,NULL,1,0)",
            params![conversation.as_slice(), new_tag()?.as_slice()],
        )
        .map_err(sql)?;
    }
    // Issued at or before this is due again; before `RENEW_AFTER_MS` of wall time nothing is.
    let renew_at = now
        .checked_sub(RENEW_AFTER_MS)
        .map(integer)
        .transpose()?
        .unwrap_or(-1);
    // The proxy takes only so many of these in a minute, so many groups come after the 1:1 conversations.
    let due = {
        let mut q = tx
            .prepare("SELECT p.conversation,p.tag FROM push_tag p LEFT JOIN mls_conversation m USING(conversation) LEFT JOIN group_chat g ON g.conversation=p.conversation AND g.phase=0 AND g.joined_at_ms IS NOT NULL WHERE (m.conversation IS NOT NULL OR g.conversation IS NOT NULL) AND (p.handle IS NULL OR p.issued_at_ms IS NULL OR p.issued_at_ms<=?1) ORDER BY g.conversation IS NOT NULL,p.conversation")
            .map_err(sql)?;
        q.query_map(params![renew_at], |r| {
            Ok((ConversationId(bytes(r, 0)?), bytes::<16>(r, 1)?))
        })
        .map_err(sql)?
        .collect::<Result<Vec<_>, _>>()
        .map_err(sql)?
    };
    // The own-device handle is for read clearing, which is Android only (spec 5.2, 7).
    let own = if own && platform == Platform::Fcm {
        tx.query_row(
            "SELECT own_tag FROM push_local WHERE id=1 AND (own_handle IS NULL OR own_issued_at_ms IS NULL OR own_issued_at_ms<=?1)",
            params![renew_at],
            |r| bytes::<16>(r, 0),
        )
        .optional()
        .map_err(sql)?
    } else {
        None
    };
    finish(tx, fault)?;
    Ok(Some(RenewPlan {
        platform,
        token,
        due,
        own,
    }))
}

/// Stores what the proxy issued, only while push is still on under the same platform and token
/// (a reply that comes back after push went off, or after the token changed, is dropped).
fn store_issued(c: &mut Connection, issued: &Issued, fault: Fault) -> R<u64> {
    let tx = c.transaction().map_err(sql)?;
    let current: bool = tx
        .query_row(
            "SELECT enabled=1 AND platform=?1 AND token=?2 FROM push_local WHERE id=1",
            params![issued.platform.to_byte(), issued.token],
            |r| r.get::<_, Option<bool>>(0),
        )
        .map_err(sql)?
        .unwrap_or(false);
    if !current {
        return Ok(0);
    }
    let now = integer(issued.now)?;
    let fits = |handle: &[u8]| (1..=MAX_HANDLE).contains(&handle.len());
    let mut stored = 0;
    for (conversation, tag, handle) in &issued.handles {
        if !fits(handle) {
            continue;
        }
        let updated = tx
            .execute(
                "UPDATE push_tag SET handle=?3,issued_at_ms=max(?4,coalesce(issued_at_ms+1,0)),announced=0 WHERE conversation=?1 AND tag=?2",
                params![conversation.0.as_slice(), tag.as_slice(), handle, now],
            )
            .map_err(sql)?;
        if updated > 0 {
            ios_state::changed(conversation.0);
        }
        stored += updated;
    }
    if let Some((tag, handle)) = &issued.own
        && fits(handle)
    {
        stored += tx
            .execute(
                "UPDATE push_local SET own_handle=?2,own_issued_at_ms=max(?3,coalesce(own_issued_at_ms+1,0)) WHERE id=1 AND own_tag=?1",
                params![tag.as_slice(), handle, now],
            )
            .map_err(sql)?;
    }
    finish(tx, fault)?;
    Ok(stored as u64)
}

/// The current devices of account `peer` in `devices` (each peer account's), `None` when none
/// is known yet: a frame for them is sealed once one is (the ratchet does not move).
pub(super) fn recipients(
    devices: &[(PeerId, Vec<InstallationId>)],
    peer: [u8; 32],
) -> Option<&[InstallationId]> {
    devices
        .iter()
        .find(|(p, _)| p.0 == peer)
        .map(|(_, r)| r.as_slice())
        .filter(|r| !r.is_empty())
}

/// Seals this device's routing frames (`PushHandle`, `QueueRef`): `wall` is the time they are
/// sealed at, `now` the scheduler time their deliveries are due at.
pub(super) struct Routing<'a> {
    pub identity: Identity,
    pub local: &'a LocalAccount,
    pub wall: u64,
    pub now: u64,
}

impl Routing<'_> {
    /// Seals `message` in the conversation's group, in `tx`, and queues its frame of `kind`
    /// for each of `recipients`: a newer frame of a kind replaces what is still queued of it
    /// (plan 2). False when it cannot be sealed now (no group, or a group that cannot seal):
    /// tried again with a later pass.
    pub(super) fn seal(
        &self,
        tx: &Transaction<'_>,
        conversation: ConversationId,
        message: &ChatMessage,
        kind: FrameKind,
        recipients: &[InstallationId],
    ) -> R<bool> {
        let Some(group) = group_row(tx, conversation)? else {
            return Ok(false);
        };
        let provider = MlsProvider::new(KvStore::load_scope(tx, conversation.0)?);
        let (signer, _) = signer_of(self.local);
        let key = MessageKey {
            conversation,
            sender: self.identity.peer,
            installation: self.identity.installation,
            id: message.msg_id,
        };
        let sealed = seal_one(
            tx,
            &provider,
            &signer,
            self.identity,
            key,
            &group.group_id,
            message,
            self.wall,
        );
        let frame = match sealed {
            Ok((_, frame)) => frame,
            Err(error) if error.code == ErrorCode::InvalidMessage => return Ok(false),
            Err(error) => return Err(error),
        };
        for recipient in recipients {
            tx.execute(
                "INSERT OR REPLACE INTO push_delivery VALUES(?1,?2,?3,?4,?5,0,?6,0)",
                params![
                    conversation.0.as_slice(),
                    recipient.0.as_slice(),
                    kind.value(),
                    message.msg_id.0.as_slice(),
                    frame,
                    integer(self.now)?
                ],
            )
            .map_err(sql)?;
        }
        provider.storage().flush(tx, conversation.0)?;
        Ok(true)
    }
}

#[allow(clippy::too_many_arguments)]
fn seal(
    c: &mut Connection,
    identity: Identity,
    local: &LocalAccount,
    devices: &[(PeerId, Vec<InstallationId>)],
    wall: u64,
    now: u64,
    fault: Fault,
) -> R<(u32, u32)> {
    type Pending = ([u8; 32], [u8; 32], Option<Vec<u8>>, Option<u64>);
    let pending: Vec<Pending> = {
        let mut q = c
            .prepare("SELECT p.conversation,v.peer,p.handle,p.issued_at_ms FROM push_tag p JOIN conversation v ON v.id=p.conversation JOIN mls_conversation m ON m.conversation=p.conversation WHERE p.announced=0 ORDER BY p.conversation")
            .map_err(sql)?;
        q.query_map([], |r| {
            Ok((
                bytes::<32>(r, 0)?,
                bytes::<32>(r, 1)?,
                r.get(2)?,
                r.get::<_, Option<i64>>(3)?.and_then(|at| u64::try_from(at).ok()),
            ))
        })
        .map_err(sql)?
        .collect::<Result<_, _>>()
        .map_err(sql)?
    };
    let routing = Routing {
        identity,
        local,
        wall,
        now,
    };
    let (mut announced, mut withdrawn) = (0, 0);
    for (conversation, peer, handle, issued_at_ms) in pending {
        let conversation = ConversationId(conversation);
        let Some(recipients) = recipients(devices, peer) else {
            continue;
        };
        let Some(issued_at_ms) = issued_at_ms else {
            continue;
        };
        let handle_sent = handle.is_some();
        let tx = c.transaction().map_err(sql)?;
        let message =
            push_handle_message(identity.installation, issued_at_ms, handle.unwrap_or_default());
        if !routing.seal(&tx, conversation, &message, FrameKind::PushHandle, recipients)? {
            continue;
        }
        tx.execute(
            "UPDATE push_tag SET announced=1 WHERE conversation=?1",
            params![conversation.0.as_slice()],
        )
        .map_err(sql)?;
        finish(tx, fault)?;
        if handle_sent {
            announced += 1;
        } else {
            withdrawn += 1;
        }
    }
    Ok((announced, withdrawn))
}

/// The handle that this device announced in the conversation, and when it was issued. One that is not
/// announced yet goes to all devices at once (`seal`).
pub(super) fn announced_handle(
    c: &Connection,
    conversation: ConversationId,
) -> R<Option<(Vec<u8>, u64)>> {
    c.query_row(
        "SELECT handle,issued_at_ms FROM push_tag WHERE conversation=?1 AND announced=1 AND handle IS NOT NULL",
        params![conversation.0.as_slice()],
        |r| Ok((r.get(0)?, uint(r, 1)?)),
    )
    .optional()
    .map_err(sql)
}

/// This device joined the conversation's group or made it, or gives the peer again what it held back
/// (`GroupOp::GiveAgain`). With push off, the withdrawal of its handle is to be sealed again (`seal`):
/// one that was still queued may not open there.
pub(super) fn withdraw_again(tx: &Transaction<'_>, conversation: ConversationId) -> R<()> {
    tx.execute(
        "UPDATE push_tag SET announced=0 WHERE conversation=?1 AND handle IS NULL AND issued_at_ms IS NOT NULL AND (SELECT enabled FROM push_local WHERE id=1)=0",
        params![conversation.0.as_slice()],
    )
    .map_err(sql)?;
    Ok(())
}

/// How the frame `wire` of `kind` sent to `recipient` ended: taken (its row goes), or tried
/// again later with the M4 back-off. A frame replaced meanwhile (a newer one of the same kind, or
/// the same message sealed again in another group) is another row, left as it is; a row of the
/// other kind is never touched. Returns the rows changed.
fn delivered(
    c: &mut Connection,
    (conversation, recipient, kind, wire): (ConversationId, InstallationId, FrameKind, &[u8]),
    outcome: Delivery,
    now: u64,
    fault: Fault,
) -> R<u64> {
    let tx = c.transaction().map_err(sql)?;
    let key = params![
        conversation.0.as_slice(),
        recipient.0.as_slice(),
        wire,
        kind.value()
    ];
    let changed = match outcome {
        Delivery::Acked | Delivery::Settled | Delivery::Lost => tx
            .execute(
                "DELETE FROM push_delivery WHERE conversation=?1 AND recipient_install=?2 AND kind=?4 AND wire=?3",
                key,
            )
            .map_err(sql)?,
        Delivery::Retry | Delivery::Refused => {
            let attempts: Option<u64> = tx
                .query_row(
                    "SELECT attempts FROM push_delivery WHERE conversation=?1 AND recipient_install=?2 AND kind=?4 AND wire=?3",
                    key,
                    |r| uint(r, 0),
                )
                .optional()
                .map_err(sql)?;
            match attempts {
                Some(attempts) => {
                    // The M4 receipt back-off: 1 s doubling to 5 min.
                    // No answer, or `Busy`, is no refusal (`push::routing_outcome`), so it grows the
                    // wait (up to 4 min) and reaches no limit.
                    let counts = outcome == Delivery::Refused || attempts < DIAL_TRIES - 1;
                    let attempts = attempts.saturating_add(counts.into()).min(u64::from(u32::MAX));
                    let next = now.saturating_add(super::scheduler::retry_delay(attempts));
                    tx.execute(
                        "UPDATE push_delivery SET attempts=?4,next_retry_at_ms=?5 WHERE conversation=?1 AND recipient_install=?2 AND kind=?6 AND wire=?3",
                        params![
                            conversation.0.as_slice(),
                            recipient.0.as_slice(),
                            wire,
                            integer(attempts)?,
                            integer(next)?,
                            kind.value()
                        ],
                    )
                    .map_err(sql)?
                }
                None => 0,
            }
        }
    };
    finish(tx, fault)?;
    Ok(changed as u64)
}

/// A "no group" answer before the join grew the row's wait (`delivered`, up to 5 min); the
/// recipient has the group now, so nothing is gained by waiting it out. Returns the rows changed.
fn joined(
    c: &mut Connection,
    conversation: ConversationId,
    recipient: InstallationId,
    now: u64,
    fault: Fault,
) -> R<u64> {
    let tx = c.transaction().map_err(sql)?;
    let changed = tx
        .execute(
            "UPDATE push_delivery SET attempts=0,next_retry_at_ms=min(next_retry_at_ms,?3) WHERE conversation=?1 AND recipient_install=?2 AND kind IN (1,2)",
            params![
                conversation.0.as_slice(),
                recipient.0.as_slice(),
                integer(now)?
            ],
        )
        .map_err(sql)?;
    finish(tx, fault)?;
    Ok(changed as u64)
}

/// The recipients of due frames that are worth a dial, of those that `gives` allows.
fn unreachable(
    c: &Connection,
    now: u64,
    gives: impl Fn(&InstallationId, &PeerId) -> bool,
) -> R<Vec<(ConversationId, InstallationId, PeerId)>> {
    let mut q = c
        .prepare("SELECT DISTINCT d.conversation,d.recipient_install,v.peer FROM push_delivery d JOIN conversation v ON v.id=d.conversation WHERE d.kind IN (1,2) AND d.next_retry_at_ms<=?1 AND d.attempts<?2 ORDER BY d.recipient_install,d.conversation")
        .map_err(sql)?;
    q.query_map(params![integer(now)?, integer(DIAL_TRIES)?], |r| {
        Ok((
            ConversationId(bytes(r, 0)?),
            InstallationId(bytes(r, 1)?),
            PeerId(bytes(r, 2)?),
        ))
    })
    .map_err(sql)?
    .filter(|row| !matches!(row, Ok((_, to, peer)) if !gives(to, peer)))
    .take(UNREACHABLE_MAX)
    .collect::<Result<_, _>>()
    .map_err(sql)
}

/// Whether a handle issued (or withdrawn) after `since` (wall time) still waits for a device of a
/// `contact` that has not refused it `DIAL_TRIES` times.
fn handles_waiting(c: &Connection, since: u64, contact: impl Fn(&PeerId) -> bool) -> R<bool> {
    let mut q = c
        .prepare("SELECT DISTINCT v.peer FROM push_delivery d JOIN conversation v ON v.id=d.conversation JOIN push_tag p ON p.conversation=d.conversation WHERE d.kind=1 AND d.attempts<?1 AND p.issued_at_ms>?2")
        .map_err(sql)?;
    let peers = q
        .query_map(params![integer(DIAL_TRIES)?, integer(since)?], |r| {
            Ok(PeerId(bytes(r, 0)?))
        })
        .map_err(sql)?
        .collect::<Result<Vec<_>, _>>()
        .map_err(sql)?;
    Ok(peers.iter().any(contact))
}

fn due(c: &Connection, now: u64, recipients: &[InstallationId]) -> R<PushDbReply> {
    let now_value = integer(now)?;
    let rows = if recipients.is_empty() {
        Vec::new()
    } else {
        let reachable = vec!["?"; recipients.len()].join(",");
        let mut q = c
            .prepare(&format!("SELECT conversation,recipient_install,kind,wire,attempts FROM push_delivery WHERE kind IN (1,2) AND next_retry_at_ms<=? AND recipient_install IN ({reachable}) ORDER BY next_retry_at_ms,conversation,recipient_install,kind LIMIT {DUE_MAX}"))
            .map_err(sql)?;
        let mut values: Vec<rusqlite::types::Value> = vec![now_value.into()];
        values.extend(recipients.iter().map(|r| r.0.to_vec().into()));
        q.query_map(rusqlite::params_from_iter(values.iter()), |r| {
            Ok(PushDue {
                conversation: ConversationId(bytes(r, 0)?),
                recipient: InstallationId(bytes(r, 1)?),
                kind: frame_kind(r, 2)?,
                wire: r.get(3)?,
                attempts: uint(r, 4)?,
            })
        })
        .map_err(sql)?
        .collect::<Result<_, _>>()
        .map_err(sql)?
    };
    let (next, left) = c
        .query_row(
            "SELECT (SELECT min(next_retry_at_ms) FROM push_delivery WHERE kind IN (1,2) AND next_retry_at_ms>?1),EXISTS(SELECT 1 FROM push_delivery WHERE kind IN (1,2) AND next_retry_at_ms<=?1)",
            params![now_value],
            |r| Ok((r.get::<_, Option<i64>>(0)?, r.get::<_, bool>(1)?)),
        )
        .map_err(sql)?;
    Ok(PushDbReply::Due {
        rows,
        next: next.and_then(|at| u64::try_from(at).ok()),
        left,
    })
}

/// A queued frame as `hand_off` reads it: conversation, peer account, msg_id, frame.
type QueuedFrame = ([u8; 32], [u8; 32], [u8; 16], Vec<u8>);

fn hand_off(c: &mut Connection, own: &[InstallationId], fault: Fault) -> R<Vec<HandoffEntry>> {
    let tx = c.transaction().map_err(sql)?;
    let mine = vec!["?"; own.len()].join(",");
    let own: Vec<&[u8]> = own.iter().map(|i| i.0.as_slice()).collect();
    let rows: Vec<QueuedFrame> = {
        let mut q = tx
            .prepare(&format!("SELECT d.conversation,v.peer,d.msg_id,min(d.wire) FROM push_delivery d JOIN conversation v ON v.id=d.conversation WHERE d.kind IN (1,2) AND d.recipient_install NOT IN ({mine}) GROUP BY d.conversation,d.msg_id ORDER BY d.conversation,d.msg_id"))
            .map_err(sql)?;
        q.query_map(rusqlite::params_from_iter(&own), |r| {
            Ok((bytes(r, 0)?, bytes(r, 1)?, bytes(r, 2)?, r.get(3)?))
        })
        .map_err(sql)?
        .collect::<Result<_, _>>()
        .map_err(sql)?
    };
    tx.execute(
        &format!("UPDATE push_delivery SET handed_off=1 WHERE kind IN (1,2) AND handed_off=0 AND recipient_install NOT IN ({mine})"),
        rusqlite::params_from_iter(&own),
    )
    .map_err(sql)?;
    finish(tx, fault)?;
    // The row holds the complete kind 17 `App` frame; the mailbox gets its ciphertext.
    Ok(rows
        .into_iter()
        .filter_map(|(conversation, peer, msg_id, wire)| {
            let inner = crate::account::auth::payload(&wire, 17).ok()?;
            match MlsFrame::decode(&inner).ok()? {
                MlsFrame::App {
                    conversation: id,
                    ciphertext,
                } if id.0 == conversation => Some(HandoffEntry {
                    conversation: id,
                    peer: PeerId(peer),
                    msg_id: MessageId(msg_id),
                    ciphertext,
                }),
                _ => None,
            }
        })
        .collect())
}

fn prune(
    c: &mut Connection,
    own: &[InstallationId],
    peers: &[(PeerId, Vec<InstallationId>)],
    fault: Fault,
) -> R<u64> {
    let tx = c.transaction().map_err(sql)?;
    let mut dropped = 0;
    let owned: Vec<[u8; 32]> = {
        let mut q = tx.prepare("SELECT installation FROM push_own").map_err(sql)?;
        q.query_map([], |r| bytes::<32>(r, 0))
            .map_err(sql)?
            .collect::<Result<_, _>>()
            .map_err(sql)?
    };
    for installation in owned.iter().filter(|i| !own.iter().any(|o| o.0 == **i)) {
        dropped += tx
            .execute(
                "DELETE FROM push_own WHERE installation=?1",
                params![installation.as_slice()],
            )
            .map_err(sql)?;
    }
    // A revoked device never comes back (its frames are refused as not current): its rows go.
    for (table, column) in [
        ("push_peer", "installation"),
        ("push_delivery", "recipient_install"),
    ] {
        let rows: Vec<([u8; 32], [u8; 32], [u8; 32])> = {
            let mut q = tx
                .prepare(&format!("SELECT t.conversation,t.{column},v.peer FROM {table} t JOIN conversation v ON v.id=t.conversation"))
                .map_err(sql)?;
            q.query_map([], |r| Ok((bytes(r, 0)?, bytes(r, 1)?, bytes(r, 2)?)))
                .map_err(sql)?
                .collect::<Result<_, _>>()
                .map_err(sql)?
        };
        for (conversation, installation, peer) in rows {
            // A `QueueRef` is queued for my other devices too.
            let gone = !own.iter().any(|o| o.0 == installation)
                && peers
                    .iter()
                    .find(|(p, _)| p.0 == peer)
                    .is_some_and(|(_, current)| !current.iter().any(|i| i.0 == installation));
            if gone {
                dropped += tx
                    .execute(
                        &format!("DELETE FROM {table} WHERE conversation=?1 AND {column}=?2"),
                        params![conversation.as_slice(), installation.as_slice()],
                    )
                    .map_err(sql)?;
            }
        }
    }
    // Nothing to drop (the usual case): nothing is committed.
    if dropped > 0 {
        finish(tx, fault)?;
    }
    Ok(dropped as u64)
}

/// Own device `installation` announced its own-device handle (`None`: it has none), in the
/// transaction recording its `Announce` (spec 5.2).
pub(super) fn store_own_handle(
    tx: &Transaction<'_>,
    installation: InstallationId,
    handle: Option<&[u8]>,
) -> R<()> {
    match handle.filter(|h| (1..=MAX_HANDLE).contains(&h.len())) {
        Some(handle) => tx.execute(
            "INSERT INTO push_own VALUES(?1,?2) ON CONFLICT(installation) DO UPDATE SET handle=excluded.handle",
            params![installation.0.as_slice(), handle],
        ),
        None => tx.execute(
            "DELETE FROM push_own WHERE installation=?1",
            params![installation.0.as_slice()],
        ),
    }
    .map_err(sql)?;
    Ok(())
}

/// A mailbox delivered this device's `PushHandle` or `QueueRef` frame `msg_id` (its `Delivered`
/// note, M6 spec 7): the peer account has it, so it is no longer queued for any of its devices.
/// What is queued for `own` (this account's devices; a `QueueRef`'s) stays. The note names no
/// kind; a msg_id names one, since the two kinds derive theirs under different domains
/// (`payload::routing_message`).
pub(super) fn drop_delivered(
    tx: &Transaction<'_>,
    conversation: ConversationId,
    msg_id: MessageId,
    own: &[InstallationId],
) -> R<()> {
    let recipients: Vec<[u8; 32]> = tx
        .prepare("SELECT recipient_install FROM push_delivery WHERE conversation=?1 AND kind IN (1,2) AND msg_id=?2")
        .map_err(sql)?
        .query_map(params![conversation.0.as_slice(), msg_id.0.as_slice()], |r| {
            bytes::<32>(r, 0)
        })
        .map_err(sql)?
        .collect::<Result<_, _>>()
        .map_err(sql)?;
    for recipient in recipients.iter().filter(|r| !own.iter().any(|o| o.0 == **r)) {
        tx.execute(
            "DELETE FROM push_delivery WHERE conversation=?1 AND recipient_install=?2 AND kind IN (1,2) AND msg_id=?3",
            params![conversation.0.as_slice(), recipient.as_slice(), msg_id.0.as_slice()],
        )
        .map_err(sql)?;
    }
    Ok(())
}

/// Ruling R13: a "새 메시지" notification alerted for a push of the conversation, and no text
/// has taken its place since (`end_generic`) nor was it read up; another generic one does not
/// alert again.
pub(super) fn generic_pending(c: &Connection, conversation: ConversationId) -> R<bool> {
    Ok(c.query_row(
        "SELECT generic FROM push_tag WHERE conversation=?1",
        params![conversation.0.as_slice()],
        |r| r.get::<_, bool>(0),
    )
    .optional()
    .map_err(sql)?
    .unwrap_or(false))
}

/// Ruling R13 (final review 1): a text of the other account is notified after the
/// conversation's generic push notification; it takes that notification's place and ends it.
/// Whether one was pending.
pub(super) fn end_generic(tx: &Transaction<'_>, conversation: ConversationId) -> R<bool> {
    let ended = tx
        .execute(
            "UPDATE push_tag SET generic=0 WHERE conversation=?1 AND generic=1",
            params![conversation.0.as_slice()],
        )
        .map_err(sql)?;
    Ok(ended > 0)
}

/// In the transaction of a read of the conversation (here, or synced from another of my devices
/// with a text not here yet, which may be the one the generic notification stood for): once
/// nothing is unread, the generic push notification ends (Ruling R13), and that of an accepted
/// invite. A wake's generic notification shows before its text is stored, while `unread` may still
/// be 0. Whether it ended one (its notification is then cancelled, Ruling R21).
pub(super) fn read_up(tx: &Transaction<'_>, conversation: ConversationId) -> R<bool> {
    let ended = tx
        .execute(
            "UPDATE push_tag SET generic=0 WHERE conversation=?1 AND generic=1 AND (SELECT unread FROM conversation WHERE id=?1)=0",
            params![conversation.0.as_slice()],
        )
        .map_err(sql)?;
    let answer = super::group_store::invite::answer_read(tx, conversation)?;
    Ok(ended > 0 || answer)
}

/// What the iOS state files (`push::ios_state`) read: a tag names a conversation exactly as
/// `PushDbOp::Tagged` finds it (a current handle, a group, the conversation), and the file holds
/// the contact's alias and devices from `local` with the conversation's `export_snapshot`, or a group's
/// title and the names of its people with the group's. A read that fails is `None`: no file is written or removed
/// for it. A device that was removed from its account has no tag that names anything.
pub(crate) struct IosStateSource<'a> {
    pub c: &'a Connection,
    pub local: &'a LocalAccount,
}
/// Whether this device was removed from its account: the newest record found in the network does not list
/// it. Nobody tells the device itself.
fn is_out(local: &LocalAccount) -> bool {
    let records = &local.records;
    let found = records.accepted.iter().chain(&records.conflict).max_by_key(|found| found.seq);
    let me = local.device.installation_id();
    found.is_some_and(|found| found.record.devices.iter().all(|device| device.installation_id != me))
}
/// The devices that `peer` has now, whose 1:1 messages this device takes.
fn devices(local: &LocalAccount, peer: PeerId) -> Vec<InstallationId> {
    let known = local.remote.iter().find(|known| known.peer == peer);
    let listed = known.iter().flat_map(|known| &known.accepted.record.devices);
    listed.map(|device| device.installation_id).collect()
}
impl IosStateSource<'_> {
    /// What changes with the account, which was `before`: all files go when this device is out, and come
    /// when it is in again, those of the groups have the names that this person gave to contacts, and that
    /// of a contact has its name and its devices.
    pub(crate) fn after_account(&self, before: Option<&LocalAccount>) -> ios_state::Changes {
        let names = |local: &LocalAccount| -> BTreeMap<_, _> {
            let contacts = local.contacts.iter();
            contacts.map(|c| (c.peer, c.alias.clone())).collect()
        };
        let mut changes = ios_state::Changes {
            all: before.is_some_and(|before| is_out(before) != is_out(self.local)),
            ..Default::default()
        };
        let Some(before) = before.filter(|_| !changes.all) else {
            return changes;
        };
        let (had, has) = (names(before), names(self.local));
        if had != has {
            let groups = || -> rusqlite::Result<_> {
                let mut q = self.c.prepare("SELECT conversation FROM group_chat WHERE phase=0")?;
                q.query_map([], |r| bytes::<32>(r, 0))?.collect()
            };
            changes.conversations = groups().unwrap_or_default();
        }
        for known in &self.local.remote {
            if had.get(&known.peer) != has.get(&known.peer)
                || devices(before, known.peer) != devices(self.local, known.peer)
            {
                let peer = known.peer.0.as_slice();
                let find = "SELECT id FROM conversation WHERE peer=?1";
                let found = self.c.query_row(find, params![peer], |r| bytes::<32>(r, 0));
                changes.conversations.extend(found);
            }
        }
        changes
    }
}

impl ios_state::StateSource for IosStateSource<'_> {
    fn targets(&self, conversation: [u8; 32]) -> Vec<(Tag, bool)> {
        let read = || -> rusqlite::Result<Vec<(Tag, bool)>> {
            let mut q = self.c.prepare_cached(&format!("SELECT tag,live FROM ({GROUP_TAGS}) WHERE conversation=?1 UNION ALL SELECT p.tag,p.handle IS NOT NULL AND EXISTS(SELECT 1 FROM mls_conversation m WHERE m.conversation=p.conversation) AND EXISTS(SELECT 1 FROM conversation v WHERE v.id=p.conversation) FROM push_tag p WHERE p.conversation=?1 AND NOT EXISTS(SELECT 1 FROM group_chat g WHERE g.conversation=p.conversation)"))?;
            q.query_map(params![conversation.as_slice()], |r| {
                Ok((bytes::<16>(r, 0)?, r.get::<_, bool>(1)? && !is_out(self.local)))
            })?
            .collect()
        };
        read().unwrap_or_default()
    }

    fn live(&self) -> Option<Vec<([u8; 32], Tag)>> {
        if is_out(self.local) {
            return Some(Vec::new());
        }
        let mut q = self
            .c
            .prepare(&format!("SELECT p.conversation,p.tag FROM push_tag p JOIN conversation v ON v.id=p.conversation JOIN mls_conversation m ON m.conversation=p.conversation WHERE p.handle IS NOT NULL UNION ALL SELECT conversation,tag FROM ({GROUP_TAGS}) WHERE live"))
            .ok()?;
        q.query_map([], |r| Ok((bytes::<32>(r, 0)?, bytes::<16>(r, 1)?)))
            .ok()?
            .collect::<Result<_, _>>()
            .ok()
    }

    fn contents(&self, conversation: [u8; 32]) -> Option<Vec<u8>> {
        let peer: Option<[u8; 32]> = self
            .c
            .query_row(
                "SELECT peer FROM conversation WHERE id=?1",
                params![conversation.as_slice()],
                |r| r.get(0),
            )
            .ok()?;
        let snapshot = crate::mls::nse::export_snapshot(self.c, ConversationId(conversation)).ok()?;
        let Some(peer) = peer else {
            let (title, writers) = writers(self.c, self.local, ConversationId(conversation)).ok()?;
            return Some(ios_state::encode_group_state(&title, &writers, &snapshot));
        };
        let alias = self
            .local
            .contacts
            .iter()
            .find(|contact| contact.peer.0 == peer)
            .map_or("", |contact| contact.alias.as_str());
        let contact = ios_state::Writer {
            person: PeerId(peer),
            name: "".into(),
            devices: devices(self.local, PeerId(peer)),
        };
        Some(ios_state::encode_state(alias, &contact, &snapshot))
    }
}

/// Longest handle `push_peer`, `push_tag`, `push_own` and a kind 18 `Announce` take (their
/// CHECKs).
pub(crate) const MAX_HANDLE: usize = 1_024;

/// A `PushHandle` the other account's device `installation` sealed in `conversation` at
/// `sent_at_ms` (its `ChatMessage.sent_at_ms`, spec 5.2): its row becomes this handle, or a
/// withdrawal tombstone (`handle` NULL) when the handle is empty. Only a frame sent later than
/// the stored one replaces it (Ruling R10): an older or equally old one arriving late, through
/// the device log or a hand-over, never brings back a handle that was replaced or withdrawn.
/// A handle longer than `push_peer` takes, or a send time SQLite cannot hold, changes nothing
/// (the frame is still taken, so its sender stops resending it). Returns whether the row
/// changed.
pub(super) fn store_peer_handle(
    tx: &Transaction<'_>,
    conversation: ConversationId,
    installation: InstallationId,
    handle: &[u8],
    sent_at_ms: u64,
    now: i64,
) -> R<bool> {
    let Ok(sent_at_ms) = i64::try_from(sent_at_ms) else {
        return Ok(false);
    };
    if handle.len() > MAX_HANDLE {
        return Ok(false);
    }
    let handle = (!handle.is_empty()).then_some(handle);
    let changed = tx
        .execute(
            "INSERT INTO push_peer VALUES(?1,?2,?3,?4,?5) ON CONFLICT(conversation,installation) DO UPDATE SET handle=excluded.handle,sent_at_ms=excluded.sent_at_ms,received_at_ms=excluded.received_at_ms WHERE excluded.sent_at_ms>push_peer.sent_at_ms",
            params![
                conversation.0.as_slice(),
                installation.0.as_slice(),
                handle,
                sent_at_ms,
                now
            ],
        )
        .map_err(sql)?;
    Ok(changed > 0)
}

/// One `push_peer` row, for fixture assertions.
#[cfg(all(feature = "test-hooks", debug_assertions))]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PushPeerRow {
    pub conversation: ConversationId,
    pub installation: InstallationId,
    /// `None`: withdrawn.
    pub handle: Option<Vec<u8>>,
    pub sent_at_ms: u64,
    pub received_at_ms: u64,
}

/// What a fixture sees of the received handles.
#[cfg(all(feature = "test-hooks", debug_assertions))]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PushPeerState {
    /// By conversation and installation.
    pub peers: Vec<PushPeerRow>,
    /// `mailbox_notify` rows: texts marked for a notification.
    pub mailbox_notify: u64,
}

#[cfg(all(feature = "test-hooks", debug_assertions))]
pub(super) fn fixture_peer_state(c: &rusqlite::Connection) -> R<PushPeerState> {
    let peers = c
        .prepare("SELECT conversation,installation,handle,sent_at_ms,received_at_ms FROM push_peer ORDER BY conversation,installation")
        .map_err(sql)?
        .query_map([], |r| {
            Ok(PushPeerRow {
                conversation: ConversationId(bytes::<32>(r, 0)?),
                installation: InstallationId(bytes::<32>(r, 1)?),
                handle: r.get(2)?,
                sent_at_ms: uint(r, 3)?,
                received_at_ms: uint(r, 4)?,
            })
        })
        .map_err(sql)?
        .collect::<Result<_, _>>()
        .map_err(sql)?;
    let mailbox_notify = c
        .query_row("SELECT count(*) FROM mailbox_notify", [], |r| uint(r, 0))
        .map_err(sql)?;
    Ok(PushPeerState {
        peers,
        mailbox_notify,
    })
}

/// One `push_tag` row, for fixture assertions.
#[cfg(all(feature = "test-hooks", debug_assertions))]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PushTagRow {
    pub conversation: ConversationId,
    pub tag: Tag,
    pub handle: Option<Vec<u8>>,
    pub issued_at_ms: Option<u64>,
    pub announced: bool,
}

/// One `push_delivery` row, for fixture assertions.
#[cfg(all(feature = "test-hooks", debug_assertions))]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PushDeliveryRow {
    pub conversation: ConversationId,
    pub recipient: InstallationId,
    /// 1 `PushHandle`, 2 `QueueRef`.
    pub kind: u8,
    pub msg_id: MessageId,
    pub attempts: u64,
    pub handed_off: bool,
}

/// What a fixture sees of this device's own handles and their delivery.
#[cfg(all(feature = "test-hooks", debug_assertions))]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PushState {
    pub enabled: bool,
    pub platform: Option<Platform>,
    pub token: Option<String>,
    pub own_tag: Tag,
    pub own_handle: Option<Vec<u8>>,
    pub own_issued_at_ms: Option<u64>,
    /// By conversation.
    pub tags: Vec<PushTagRow>,
    /// `push_old_tag`: the group, the tag and until when (wall time).
    pub old_tags: Vec<(ConversationId, Tag, u64)>,
    /// `push_own`, by installation.
    pub own: Vec<(InstallationId, Vec<u8>)>,
    /// By conversation, recipient and kind.
    pub deliveries: Vec<PushDeliveryRow>,
}

#[cfg(all(feature = "test-hooks", debug_assertions))]
pub(super) fn fixture_state(c: &rusqlite::Connection) -> R<PushState> {
    let local = load_local(c)?;
    let (own_tag, own_issued_at_ms) = c
        .query_row(
            "SELECT own_tag,own_issued_at_ms FROM push_local WHERE id=1",
            [],
            |r| Ok((bytes::<16>(r, 0)?, r.get::<_, Option<i64>>(1)?)),
        )
        .map_err(sql)?;
    let tags = c
        .prepare("SELECT conversation,tag,handle,issued_at_ms,announced FROM push_tag ORDER BY conversation")
        .map_err(sql)?
        .query_map([], |r| {
            Ok(PushTagRow {
                conversation: ConversationId(bytes(r, 0)?),
                tag: bytes(r, 1)?,
                handle: r.get(2)?,
                issued_at_ms: r.get::<_, Option<i64>>(3)?.map(|at| at as u64),
                announced: r.get(4)?,
            })
        })
        .map_err(sql)?
        .collect::<Result<_, _>>()
        .map_err(sql)?;
    let old_tags = c
        .prepare("SELECT conversation,tag,until_ms FROM push_old_tag ORDER BY conversation,until_ms")
        .map_err(sql)?
        .query_map([], |r| Ok((ConversationId(bytes(r, 0)?), bytes(r, 1)?, uint(r, 2)?)))
        .map_err(sql)?
        .collect::<Result<_, _>>()
        .map_err(sql)?;
    let own = c
        .prepare("SELECT installation,handle FROM push_own ORDER BY installation")
        .map_err(sql)?
        .query_map([], |r| Ok((InstallationId(bytes(r, 0)?), r.get(1)?)))
        .map_err(sql)?
        .collect::<Result<_, _>>()
        .map_err(sql)?;
    let deliveries = c
        .prepare("SELECT conversation,recipient_install,kind,msg_id,attempts,handed_off FROM push_delivery WHERE kind IN (1,2) ORDER BY conversation,recipient_install,kind")
        .map_err(sql)?
        .query_map([], |r| {
            Ok(PushDeliveryRow {
                conversation: ConversationId(bytes(r, 0)?),
                recipient: InstallationId(bytes(r, 1)?),
                kind: frame_kind(r, 2)? as u8,
                msg_id: MessageId(bytes(r, 3)?),
                attempts: uint(r, 4)?,
                handed_off: r.get(5)?,
            })
        })
        .map_err(sql)?
        .collect::<Result<_, _>>()
        .map_err(sql)?;
    Ok(PushState {
        enabled: local.enabled,
        platform: local.platform,
        token: local.token,
        own_tag,
        own_handle: local.own_handle,
        own_issued_at_ms: own_issued_at_ms.map(|at| at as u64),
        tags,
        old_tags,
        own,
        deliveries,
    })
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;

    const PC: InstallationId = InstallationId([10; 32]);
    pub(in crate::message) const PHONE: InstallationId = InstallationId([11; 32]);
    const PEER: PeerId = PeerId([2; 32]);
    pub(in crate::message) const ME: Identity = Identity {
        peer: PeerId([1; 32]),
        installation: InstallationId([9; 32]),
    };
    pub(in crate::message) const KEY: MessageKey = MessageKey {
        conversation: ConversationId([7; 32]),
        sender: ME.peer,
        installation: ME.installation,
        id: MessageId([5; 16]),
    };

    /// A sealed text to a contact with a PC and a phone, before its first attempt has a result. Both
    /// announced a handle, the handle being the device's number.
    pub(in crate::message) fn sealed_text() -> (Connection, Vec<u8>) {
        let c = Connection::open_in_memory().unwrap();
        c.execute_batch(include_str!("../storage/schema.sql"))
            .unwrap();
        let app = MlsFrame::App {
            conversation: KEY.conversation,
            ciphertext: vec![0, 1, 0, 2, 1, 7, 42],
        };
        let wire = app.encode().to_vec();
        let id = params![
            KEY.conversation.0,
            KEY.sender.0,
            KEY.installation.0,
            KEY.id.0
        ];
        c.execute(
            "INSERT INTO conversation VALUES(?1,?2,0,zeroblob(32),0,0,1)",
            params![KEY.conversation.0, PEER.0],
        )
        .unwrap();
        c.execute("INSERT INTO message VALUES(?1,?2,?3,?4,1,zeroblob(32),zeroblob(32),5,5,'hi',1,0,NULL,NULL,1,0,NULL,NULL,x'',1)", id).unwrap();
        c.execute(
            "INSERT INTO outbox VALUES(?1,?2,?3,?4,2,x'01',0,0,0,0,0,0,0,NULL)",
            id,
        )
        .unwrap();
        c.execute("UPDATE outbox SET wire=?1", params![wire])
            .unwrap();
        c.execute("INSERT INTO mailbox_store(conversation,sender_peer,sender_install,kind,msg_id,hash,body,recorded_at_ms) VALUES(?1,?2,?3,1,?4,zeroblob(32),x'01',5)", id).unwrap();
        c.execute(
            "UPDATE mailbox_store SET body=?1",
            params![app.inner().as_slice()],
        )
        .unwrap();
        c.execute(
            "INSERT INTO push_local VALUES(1,1,NULL,NULL,zeroblob(16),NULL,NULL)",
            [],
        )
        .unwrap();
        for device in [PC, PHONE] {
            c.execute(
                "INSERT INTO push_peer VALUES(?1,?2,?3,5,5)",
                params![KEY.conversation.0, device.0, &device.0[..1]],
            )
            .unwrap();
        }
        (c, wire)
    }
    /// The PC answers and the phone is sent a copy at `wall`: what the attempt decides, and which
    /// devices it leaves open.
    pub(in crate::message) fn answered_by_pc(
        c: &mut Connection,
        wall: u64,
    ) -> (Vec<Vec<u8>>, Vec<InstallationId>) {
        let tx = c.transaction().unwrap();
        let mut first = FirstAttempt {
            devices: vec![PC, PHONE],
            reached: vec![PC, PHONE],
            copied: vec![(PEER, PHONE)],
            push: true,
            wall,
            batch: None,
            open: Vec::new(),
            pushed: false,
        };
        first.decide(&tx, KEY).unwrap();
        tx.execute("DELETE FROM outbox", []).unwrap();
        tx.commit().unwrap();
        (handles(first.batch), first.open)
    }
    fn handles(batch: Option<PushBatch>) -> Vec<Vec<u8>> {
        let targets = batch.into_iter().flat_map(|batch| batch.targets);
        targets.map(|(_, handle)| handle).collect()
    }
    pub(in crate::message) fn end(c: &mut Connection, push: &[InstallationId]) -> Vec<Vec<u8>> {
        let tx = c.transaction().unwrap();
        let batch = end_copies(&tx, KEY, &[PHONE], push).unwrap();
        tx.commit().unwrap();
        handles(batch)
    }

    #[test]
    fn a_copy_without_an_answer_is_pushed_once() {
        let (mut c, _) = sealed_text();
        assert_eq!(answered_by_pc(&mut c, 5), (vec![], vec![PHONE]));
        assert_eq!(end(&mut c, &[PHONE]), [[11]]);
        assert!(end(&mut c, &[PHONE]).is_empty());
    }

    #[test]
    fn a_copy_that_is_answered_or_read_elsewhere_is_not_pushed() {
        let (mut c, _) = sealed_text();
        answered_by_pc(&mut c, 5);
        assert!(end(&mut c, &[]).is_empty());
        assert!(end(&mut c, &[PHONE]).is_empty());

        let (mut c, _) = sealed_text();
        answered_by_pc(&mut c, 5);
        c.execute("UPDATE message SET read_at_ms=6", []).unwrap();
        assert!(end(&mut c, &[PHONE]).is_empty());
    }

    /// iOS shows every push, so the phone gets no second one for the text, whatever it answers.
    #[test]
    fn a_text_that_was_pushed_before_waits_without_a_row() {
        let (mut c, _) = sealed_text();
        c.execute("UPDATE outbox SET pushed=1", []).unwrap();
        assert_eq!(answered_by_pc(&mut c, 5), (vec![], vec![PHONE]));
        assert!(end(&mut c, &[PHONE]).is_empty());

        // The attempt that pushed it was acknowledged, but the text stayed in the outbox: its row is
        // there, and the wait of the next attempt ends it.
        let (mut c, _) = sealed_text();
        let tx = c.transaction().unwrap();
        open_copies(&tx, KEY, &[(PEER, PHONE)], 5).unwrap();
        tx.execute("UPDATE outbox SET pushed=1", []).unwrap();
        tx.commit().unwrap();
        assert_eq!(answered_by_pc(&mut c, 6), (vec![], vec![PHONE]));
        assert_eq!(end(&mut c, &[PHONE]), [[11]]);
        assert!(end(&mut c, &[PHONE]).is_empty());
    }

    #[test]
    fn copies_of_the_last_day_are_left_after_a_stop() {
        let day = 86_400_000;
        for (later, left) in [(day, vec![PHONE]), (day + 1, vec![])] {
            let (mut c, _) = sealed_text();
            answered_by_pc(&mut c, 5);
            // The rows of a group are the group's.
            c.execute(
                "INSERT INTO conversation VALUES(zeroblob(32),NULL,0,zeroblob(32),0,0,2)",
                [],
            )
            .unwrap();
            c.execute("INSERT INTO group_unpushed VALUES(zeroblob(32),zeroblob(16),zeroblob(32),zeroblob(32),5)", []).unwrap();
            let tx = c.transaction().unwrap();
            let copies = copies_left(&tx, ME, 5 + later).unwrap();
            assert!(
                copies
                    .iter()
                    .all(|copy| copy.key == KEY && copy.peer == PEER)
            );
            assert_eq!(copies.iter().map(|copy| copy.to).collect::<Vec<_>>(), left);
            let rows: i64 = tx
                .query_row("SELECT count(*) FROM group_unpushed", [], |r| r.get(0))
                .unwrap();
            assert_eq!(rows, left.len() as i64 + 1);
        }
    }

    /// One that is still to be sealed for everybody, and a withdrawal, are not given to a device that
    /// is added.
    #[test]
    fn only_an_announced_handle_is_given_again() {
        let c = Connection::open_in_memory().unwrap();
        c.execute_batch(include_str!("../storage/schema.sql"))
            .unwrap();
        let conv = ConversationId([1; 32]);
        assert_eq!(announced_handle(&c, conv).unwrap(), None);
        c.execute(
            "INSERT INTO push_tag VALUES(?1,zeroblob(16),x'07',5,0,0)",
            [conv.0.as_slice()],
        )
        .unwrap();
        assert_eq!(announced_handle(&c, conv).unwrap(), None);
        c.execute("UPDATE push_tag SET announced=1", []).unwrap();
        assert_eq!(announced_handle(&c, conv).unwrap(), Some((vec![7], 5)));
        c.execute("UPDATE push_tag SET handle=NULL", []).unwrap();
        assert_eq!(announced_handle(&c, conv).unwrap(), None);
    }

    /// One `PushHandle` and one `QueueRef` frame queued for the same device of a conversation:
    /// its acknowledgement of the `QueueRef` takes that row only, and a retry backs off that
    /// row only.
    #[test]
    fn ack_of_queue_ref_deletes_only_its_kind() {
        let mut c = Connection::open_in_memory().unwrap();
        c.execute_batch(include_str!("../storage/schema.sql"))
            .unwrap();
        let (conv, to) = (ConversationId([1; 32]), InstallationId([2; 32]));
        let (handle_frame, queue_frame) = ([3].as_slice(), [4].as_slice());
        for (kind, frame) in [
            (FrameKind::PushHandle, handle_frame),
            (FrameKind::QueueRef, queue_frame),
        ] {
            c.execute(
                "INSERT INTO push_delivery VALUES(?1,?2,?3,zeroblob(16),?4,0,0,0)",
                params![
                    conv.0.as_slice(),
                    to.0.as_slice(),
                    kind.value(),
                    frame
                ],
            )
            .unwrap();
        }
        let rows = |c: &Connection| -> Vec<(i64, i64)> {
            c.prepare("SELECT kind,attempts FROM push_delivery ORDER BY kind")
                .unwrap()
                .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
                .unwrap()
                .map(Result::unwrap)
                .collect()
        };
        use super::super::mls_store::NO_FAULT;
        // The handle's frame under the other kind names no row.
        let wrong = (conv, to, FrameKind::QueueRef, handle_frame);
        assert_eq!(
            delivered(&mut c, wrong, Delivery::Acked, 5, NO_FAULT).unwrap(),
            0
        );
        let queue = (conv, to, FrameKind::QueueRef, queue_frame);
        assert_eq!(
            delivered(&mut c, queue, Delivery::Retry, 5, NO_FAULT).unwrap(),
            1
        );
        assert_eq!(rows(&c), [(1, 0), (2, 1)]);
        assert_eq!(
            delivered(&mut c, queue, Delivery::Acked, 5, NO_FAULT).unwrap(),
            1
        );
        assert_eq!(rows(&c), [(1, 0)]);
        // The answer to a frame that was replaced: the same message, sealed again.
        let replaced = (conv, to, FrameKind::PushHandle, [5].as_slice());
        for late in [Delivery::Settled, Delivery::Retry] {
            assert_eq!(delivered(&mut c, replaced, late, 5, NO_FAULT).unwrap(), 0);
            assert_eq!(rows(&c), [(1, 0)]);
        }
        let handle = (conv, to, FrameKind::PushHandle, handle_frame);
        assert_eq!(
            delivered(&mut c, handle, Delivery::Acked, 5, NO_FAULT).unwrap(),
            1
        );
        assert!(rows(&c).is_empty());
    }

    /// A `QueueRef` queued for a peer's device and for my other device, under one conversation
    /// whose peer account lists only its own device.
    fn queued_for_both() -> (Connection, ConversationId, MessageId, PeerId, [InstallationId; 2]) {
        let c = Connection::open_in_memory().unwrap();
        c.execute_batch(include_str!("../storage/schema.sql"))
            .unwrap();
        let (conv, peer, id) = (ConversationId([1; 32]), PeerId([9; 32]), MessageId([4; 16]));
        let (theirs, mine) = (InstallationId([2; 32]), InstallationId([3; 32]));
        c.execute(
            "INSERT INTO conversation VALUES(?1,?2,0,zeroblob(32),0,0,1)",
            params![conv.0.as_slice(), peer.0.as_slice()],
        )
        .unwrap();
        for to in [theirs, mine] {
            c.execute(
                "INSERT INTO push_delivery VALUES(?1,?2,2,?3,x'01',0,0,1)",
                params![conv.0.as_slice(), to.0.as_slice(), id.0.as_slice()],
            )
            .unwrap();
        }
        (c, conv, id, peer, [theirs, mine])
    }

    /// A device that is off is dialed for a new frame, not for one that it has refused many times. Once
    /// it has joined the group, it is dialed for that one too.
    #[test]
    fn many_tries_end_the_dials_until_the_device_joins() {
        let (mut c, conv, _, peer, [theirs, mine]) = queued_for_both();
        assert_eq!(unreachable(&c, 5, |_, _| true).unwrap(), [(conv, theirs, peer), (conv, mine, peer)]);
        assert_eq!(unreachable(&c, 5, |to, _| *to == mine).unwrap(), [(conv, mine, peer)]);
        let frame = (conv, theirs, FrameKind::QueueRef, [1].as_slice());
        for _ in 0..DIAL_TRIES {
            assert_eq!(unreachable(&c, u64::MAX >> 1, |_, _| true).unwrap().len(), 2);
            delivered(&mut c, frame, Delivery::Refused, 5, super::super::mls_store::NO_FAULT).unwrap();
        }
        assert_eq!(unreachable(&c, u64::MAX >> 1, |_, _| true).unwrap(), [(conv, mine, peer)]);
        joined(&mut c, conv, theirs, 6, super::super::mls_store::NO_FAULT).unwrap();
        assert_eq!(unreachable(&c, 6, |_, _| true).unwrap().len(), 2);
    }

    /// The network is held for a new handle that can still go, and for nothing else.
    #[test]
    fn only_a_new_handle_that_can_go_is_waited_for() {
        let (c, conv, _, peer, [theirs, mine]) = queued_for_both();
        c.execute(
            "INSERT INTO push_tag VALUES(?1,zeroblob(16),x'01',100,1,0)",
            params![conv.0.as_slice()],
        )
        .unwrap();
        c.execute("DELETE FROM push_delivery WHERE recipient_install=?1", params![mine.0.as_slice()])
            .unwrap();
        let waiting = |since| handles_waiting(&c, since, |p| *p == peer).unwrap();
        assert!(!waiting(99), "a QueueRef");
        c.execute("UPDATE push_delivery SET kind=1", []).unwrap();
        assert!(waiting(99));
        assert!(!waiting(100), "an old one");
        assert!(!handles_waiting(&c, 99, |_| false).unwrap(), "a deleted contact");
        let tries = |n: u64| {
            c.execute(
                "UPDATE push_delivery SET attempts=?1 WHERE recipient_install=?2",
                params![integer(n).unwrap(), theirs.0.as_slice()],
            )
            .unwrap();
        };
        tries(DIAL_TRIES - 1);
        assert!(waiting(99));
        tries(DIAL_TRIES);
        assert!(!waiting(99), "refused");
    }

    /// A device that gives no answer, or is busy, has refused nothing. However often that is, the frame
    /// comes to neither limit, and it does not take away what refusals have counted.
    #[test]
    fn only_refusals_bring_a_frame_to_its_limits() {
        let (mut c, conv, _, _, [theirs, _]) = queued_for_both();
        let frame = (conv, theirs, FrameKind::QueueRef, [1].as_slice());
        let mut tries = |outcome, times: u64| -> (u64, u64) {
            for _ in 0..times {
                delivered(&mut c, frame, outcome, 5, super::super::mls_store::NO_FAULT).unwrap();
            }
            c.query_row(
                "SELECT attempts,next_retry_at_ms-5 FROM push_delivery WHERE recipient_install=?1",
                params![theirs.0.as_slice()],
                |r| Ok((uint(r, 0)?, uint(r, 1)?)),
            )
            .unwrap()
        };
        assert_eq!(tries(Delivery::Retry, 400), (DIAL_TRIES - 1, 256_000));
        assert_eq!(tries(Delivery::Refused, 20), (DIAL_TRIES + 19, 300_000));
        assert_eq!(tries(Delivery::Retry, 400), (DIAL_TRIES + 19, 300_000));
    }

    fn recipients_left(c: &Connection) -> Vec<[u8; 32]> {
        c.prepare("SELECT recipient_install FROM push_delivery ORDER BY recipient_install")
            .unwrap()
            .query_map([], |r| bytes::<32>(r, 0))
            .unwrap()
            .map(Result::unwrap)
            .collect()
    }

    /// Post-final review m6: a frame left queued for my other device alone is not handed to a
    /// mailbox, which delivers to the peer account only (it was handed over again at every
    /// background, for up to 7 days). A frame also queued for a peer device goes once, and only
    /// the peer's row is marked.
    #[test]
    fn hand_off_takes_only_frames_queued_for_the_peer() {
        use super::super::mls_store::NO_FAULT;
        let (mut c, conv, id, peer, [_, mine]) = queued_for_both();
        let wire = |conversation| {
            MlsFrame::App {
                conversation,
                ciphertext: vec![7; 8],
            }
            .encode()
            .to_vec()
        };
        c.execute("UPDATE push_delivery SET wire=?1,handed_off=0", params![wire(conv)])
            .unwrap();
        // Another conversation (one per peer), whose frame waits for my device alone.
        let (mine_only, other) = (ConversationId([5; 32]), MessageId([6; 16]));
        c.execute(
            "INSERT INTO conversation VALUES(?1,?2,0,zeroblob(32),0,0,1)",
            params![mine_only.0.as_slice(), [8u8; 32].as_slice()],
        )
        .unwrap();
        c.execute(
            "INSERT INTO push_delivery VALUES(?1,?2,2,?3,?4,0,0,0)",
            params![
                mine_only.0.as_slice(),
                mine.0.as_slice(),
                other.0.as_slice(),
                wire(mine_only)
            ],
        )
        .unwrap();

        let handed = hand_off(&mut c, &[mine], NO_FAULT).unwrap();
        let handed: Vec<_> = handed.iter().map(|e| (e.conversation, e.peer, e.msg_id)).collect();
        assert_eq!(handed, [(conv, peer, id)]);
        let marked: Vec<([u8; 32], bool)> = c
            .prepare("SELECT recipient_install,handed_off FROM push_delivery ORDER BY conversation,recipient_install")
            .unwrap()
            .query_map([], |r| Ok((bytes::<32>(r, 0)?, r.get(1)?)))
            .unwrap()
            .map(Result::unwrap)
            .collect();
        assert_eq!(marked, [([2; 32], true), (mine.0, false), (mine.0, false)]);
    }

    /// The mailbox delivered the frame to the peer account: its rows go, mine stays.
    #[test]
    fn mailbox_delivery_to_the_peer_keeps_my_devices_row() {
        let (mut c, conv, id, _, [_, mine]) = queued_for_both();
        let tx = c.transaction().unwrap();
        drop_delivered(&tx, conv, id, &[mine]).unwrap();
        tx.commit().unwrap();
        assert_eq!(recipients_left(&c), [mine.0]);
    }

    /// A device list change keeps what is queued for my other current device although the
    /// peer's record does not list it, and drops it once it is not current either.
    #[test]
    fn prune_keeps_my_current_devices_rows() {
        use super::super::mls_store::NO_FAULT;
        let (mut c, _, _, peer, [theirs, mine]) = queued_for_both();
        prune(&mut c, &[mine], &[(peer, vec![theirs])], NO_FAULT).unwrap();
        assert_eq!(recipients_left(&c), [theirs.0, mine.0]);
        prune(&mut c, &[], &[(peer, vec![theirs])], NO_FAULT).unwrap();
        assert_eq!(recipients_left(&c), [theirs.0]);
    }
}
