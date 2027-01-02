//! MLS operations of the message store. Each one is a single SQL transaction that carries the
//! MLS state it changed (`mls_kv`, `mls_conversation`) together with the `message`, `outbox` and
//! `processed_ct` rows, so a crash or a rolled-back transaction can never leave a ratchet that
//! moved without the message it opened, or the reverse.
//!
//! A `KvStore` is loaded per operation and `flush`ed into the operation's transaction only on
//! success. `flush` clears its dirty set before the caller commits, so after any failure the
//! store (and its provider) is dropped; the next operation loads a fresh one.
use super::group_store::invite;
use super::mailbox_store::{record_frame, record_note};
use super::mls_group::{check_own, group_row, signer_of, someone_has_to_go, sql, unseal_unacked};
use super::store::{
    ANSWER_KIND, INVITE_KIND, Identity, TEXT_KIND, MessageDbReply, OpenFrom, bump, bytes, cancel_row, commit, ensure_conversation, find, integer,
    invalid, missing, receipt_for, schedule_retry, target, touch, uint,
};
use super::types::*;
use super::wire::ReceiptKind;
use crate::mailbox::wire::{EntryBody, PlainRecord};
use crate::mls::{
    MlsProvider,
    group::{self, OpenFailure, Opened},
    kv::KvStore,
    payload::{ChatMessage, Content},
    wire::{MlsFrame, MlsReply},
};
use crate::{
    CoreError, ErrorCode,
    account::{InstallationId, PeerId, storage::schema::LocalAccount},
};
use openmls_basic_credential::SignatureKeyPair;
use openmls_traits::OpenMlsProvider as _;
use rusqlite::{Connection, OptionalExtension, Transaction, params};
use sha2::{Digest, Sha256};

type R<T> = Result<T, CoreError>;
/// The injected commit fault of test-hook builds; nothing in production builds.
#[cfg(all(feature = "test-hooks", debug_assertions))]
pub(super) type Fault = Option<crate::storage::worker::CommitFault>;
#[cfg(not(all(feature = "test-hooks", debug_assertions)))]
pub(super) type Fault = ();
/// No injected fault, in either build.
#[cfg(all(feature = "test-hooks", debug_assertions))]
pub(super) const NO_FAULT: Fault = None;
#[cfg(not(all(feature = "test-hooks", debug_assertions)))]
pub(super) const NO_FAULT: Fault = ();
pub(super) fn finish(tx: Transaction<'_>, fault: Fault) -> R<()> {
    #[cfg(all(feature = "test-hooks", debug_assertions))]
    return commit(tx, fault);
    #[cfg(not(all(feature = "test-hooks", debug_assertions)))]
    {
        let () = fault;
        commit(tx)
    }
}

/// Rows of group-independent labels (KeyPackages, signature keys) live in this scope.
pub(super) const GLOBAL: [u8; 32] = [0; 32];
/// Largest complete frame (M4 transport limit).
pub(super) const MAX_FRAME: usize = 61_440;
/// A message that was re-encrypted this many times is given up on.
const REENCRYPT_CAP: u64 = 3;
pub(super) const TEXT_LIMIT: usize = 16_384;
/// The outbox holds at most this many wire bytes (M4 rule), sealed frames included.
const OUTBOX_BYTES: u64 = 128 * 1024 * 1024;
/// Upper bound of what sealing adds to a padded plaintext bucket (MLS framing, AEAD tag,
/// signature, kind 17 frame): the largest bucket plus this is the frame limit.
const SEAL_OVERHEAD: usize = MAX_FRAME - crate::mls::payload::MAX_BUCKET;
/// CBOR bytes of a text `ChatMessage` other than its body (array, version, msg_id, lamport,
/// prev_hash, sent_at, content header, body string header), at their largest.
const TEXT_HEAD: usize = 76;

/// Outbox bytes a row awaiting encryption (codec 3) reserves: the frame its body will seal to,
/// at most (the bucket it pads to plus `SEAL_OVERHEAD`). Accounting this at enqueue time keeps
/// a later seal from finding the outbox full.
pub(super) fn reserved_bytes(body_len: usize) -> u64 {
    let bucket = crate::mls::payload::BUCKETS
        .into_iter()
        .find(|bucket| *bucket > body_len + TEXT_HEAD)
        .unwrap_or(crate::mls::payload::MAX_BUCKET);
    sealed_bytes(bucket)
}
/// The same for a payload that is padded already.
pub(super) fn sealed_bytes(bucket: usize) -> u64 {
    (bucket + SEAL_OVERHEAD).min(MAX_FRAME) as u64
}

/// `(rows, bytes)` of the outbox for its 10,000 row / 128 MiB caps: a sealed row counts its
/// frame, a row awaiting encryption what `reserved_bytes` reserves for it.
pub(super) fn outbox_usage(c: &Connection) -> R<(u64, u64)> {
    let mut reserve = format!(
        "CASE WHEN o.payload IS NOT NULL THEN min(length(o.payload)+{SEAL_OVERHEAD},{MAX_FRAME})"
    );
    for bucket in crate::mls::payload::BUCKETS {
        reserve.push_str(&format!(
            " WHEN length(CAST(m.body AS BLOB))+{TEXT_HEAD}<{bucket} THEN {}",
            sealed_bytes(bucket)
        ));
    }
    reserve.push_str(&format!(" ELSE {MAX_FRAME} END"));
    c.query_row(
        &format!("SELECT count(*),coalesce(sum(CASE WHEN o.codec=3 THEN {reserve} ELSE length(o.wire) END),0) FROM outbox o JOIN message m USING(conversation,sender_peer,sender_install,msg_id)"),
        [],
        |r| Ok((uint(r, 0)?, uint(r, 1)?)),
    )
    .map_err(sql)
}

#[cfg(all(feature = "test-hooks", debug_assertions))]
thread_local! {
    /// Lowered outbox byte cap for tests, per storage writer thread.
    static OUTBOX_CAP: std::cell::Cell<Option<u64>> = const { std::cell::Cell::new(None) };
}
pub(super) fn outbox_cap() -> u64 {
    #[cfg(all(feature = "test-hooks", debug_assertions))]
    if let Some(cap) = OUTBOX_CAP.with(|c| c.get()) {
        return cap;
    }
    OUTBOX_BYTES
}
/// Replacing `old_len` wire bytes of one row by `new_len` must keep the whole outbox within the
/// cap. Checked inside the sealing transaction, so a refusal writes nothing.
fn check_outbox_cap(tx: &Transaction<'_>, old_len: u64, new_len: u64) -> R<()> {
    let total: u64 = tx
        .query_row(
            "SELECT coalesce(sum(length(wire)),0) FROM outbox",
            [],
            |r| uint(r, 0),
        )
        .map_err(sql)?;
    if total.saturating_sub(old_len).saturating_add(new_len) > outbox_cap() {
        return Err(CoreError::new(ErrorCode::StorageFull, "message_queue_full"));
    }
    Ok(())
}
/// SHA-256 of the MLS ciphertext inside a stored kind 17 `App` frame.
fn wire_ciphertext_hash(wire: &[u8]) -> R<[u8; 32]> {
    let inner = crate::account::auth::payload(wire, 17).map_err(|_| invalid())?;
    match MlsFrame::decode(&inner).map_err(|_| invalid())? {
        MlsFrame::App { ciphertext, .. } => Ok(Sha256::digest(&ciphertext).into()),
        _ => Err(invalid()),
    }
}

struct Outgoing {
    codec: i64,
    reencrypts: u64,
    dispatch_state: u64,
    wire: Vec<u8>,
    message: ChatMessage,
}
fn load_outgoing(tx: &Transaction<'_>, key: MessageKey) -> R<Outgoing> {
    let (mut outgoing, payload) = tx.query_row(
        "SELECT o.codec,o.reencrypts,m.lamport,m.prev_hash,m.sent_at_ms,m.body,o.dispatch_state,o.wire,o.payload FROM message m JOIN outbox o USING(conversation,sender_peer,sender_install,msg_id) WHERE m.conversation=?1 AND m.sender_peer=?2 AND m.sender_install=?3 AND m.msg_id=?4 AND m.outgoing=1 AND m.cancel_requested=0",
        params![key.conversation.0.as_slice(), key.sender.0.as_slice(), key.installation.0.as_slice(), key.id.0.as_slice()],
        |r| Ok((Outgoing {
            codec: r.get(0)?,
            reencrypts: uint(r, 1)?,
            dispatch_state: uint(r, 6)?,
            wire: r.get(7)?,
            message: ChatMessage {
                msg_id: key.id,
                lamport: uint(r, 2)?,
                prev_hash: bytes(r, 3)?,
                sent_at_ms: uint(r, 4)?,
                content: Content::Text { body: r.get(5)? },
            },
        }, r.get::<_, Option<Vec<u8>>>(8)?)),
    )
    .optional()
    .map_err(sql)?
    .ok_or_else(missing)?;
    if let Some(payload) = payload {
        outgoing.message = ChatMessage::decode_padded(&payload)?;
    }
    Ok(outgoing)
}

/// Whether this content is a message with a row, not one about a message or a device.
fn has_row(content: &Content) -> bool {
    matches!(
        content,
        Content::Text { .. } | Content::GroupInvite { .. } | Content::GroupAnswer { .. }
    )
}

/// Seals `message`, remembers the ciphertext hash (so this device recognises it if it comes
/// back) and returns the hash and the complete kind 17 frame.
#[allow(clippy::too_many_arguments)]
pub(super) fn seal_one(
    tx: &Transaction<'_>,
    provider: &MlsProvider,
    signer: &SignatureKeyPair,
    identity: Identity,
    key: MessageKey,
    group_id: &[u8],
    message: &ChatMessage,
    now: u64,
) -> R<([u8; 32], Vec<u8>)> {
    let ciphertext = group::seal(provider, signer, group_id, message)?;
    let hash: [u8; 32] = Sha256::digest(&ciphertext).into();
    let app = MlsFrame::App {
        conversation: key.conversation,
        ciphertext,
    };
    let frame = app.encode();
    if frame.len() > MAX_FRAME {
        return Err(CoreError::new(
            ErrorCode::MessageTooLarge,
            "message_frame_too_large",
        ));
    }
    tx.execute(
        "INSERT OR IGNORE INTO processed_ct VALUES(2,?1,?2,?3,?4)",
        params![
            identity.peer.0.as_slice(),
            identity.installation.0.as_slice(),
            hash.as_slice(),
            integer(now)?
        ],
    )
    .map_err(sql)?;
    // Every sealed frame goes into the device log (spec 5.1): a message names its id, a
    // receipt does not.
    let id = has_row(&message.content).then_some(message.msg_id);
    record_frame(tx, identity.peer, identity.installation, id, &app, now)?;
    Ok((hash, frame.to_vec()))
}

pub(super) fn seal(
    c: &mut Connection,
    identity: Identity,
    local: &LocalAccount,
    key: MessageKey,
    now: u64,
    fault: Fault,
) -> R<MessageDbReply> {
    check_own(identity, key)?;
    let tx = c.transaction().map_err(sql)?;
    let outgoing = load_outgoing(&tx, key)?;
    match outgoing.codec {
        3 => {}
        // Already sealed: report the ciphertext it carries, never seal twice.
        2 => {
            return Ok(MessageDbReply::Sealed {
                ct_hash: wire_ciphertext_hash(&outgoing.wire)?,
            });
        }
        _ => return Err(invalid()),
    }
    let Some(group) = group_row(&tx, key.conversation)? else {
        return Ok(MessageDbReply::NeedGroup(key.conversation));
    };
    let provider = MlsProvider::new(KvStore::load_scope(&tx, key.conversation.0)?);
    if someone_has_to_go(&tx, identity, local, key.conversation, &provider, &group.group_id)? {
        return Ok(MessageDbReply::NeedGroup(key.conversation));
    }
    let (signer, _) = signer_of(local);
    let (hash, frame) = seal_one(
        &tx,
        &provider,
        &signer,
        identity,
        key,
        &group.group_id,
        &outgoing.message,
        now,
    )?;
    check_outbox_cap(&tx, outgoing.wire.len() as u64, frame.len() as u64)?;
    store_sealed(&tx, key, &frame)?;
    provider.storage().flush(&tx, key.conversation.0)?;
    finish(tx, fault)?;
    Ok(MessageDbReply::Sealed { ct_hash: hash })
}

/// Never touches `message.payload_hash`: for a promoted M4 row it is the canonical M4 text hash
/// that M4 receipts are checked against. The own ciphertext hash lives in `processed_ct`.
fn store_sealed(tx: &Transaction<'_>, key: MessageKey, frame: &[u8]) -> R<()> {
    tx.execute(
        "UPDATE outbox SET codec=2,wire=?5,waiting_peer_update=0 WHERE conversation=?1 AND sender_peer=?2 AND sender_install=?3 AND msg_id=?4",
        params![key.conversation.0.as_slice(), key.sender.0.as_slice(), key.installation.0.as_slice(), key.id.0.as_slice(), frame],
    )
    .map_err(sql)?;
    Ok(())
}

/// Seals every waiting (codec 3) row of the conversation in lamport order, in one transaction:
/// the batch is atomic. If any row would push the outbox over its byte cap the whole batch fails
/// with `StorageFull` and nothing (rows, ratchet, markers) is written.
pub(super) fn seal_pending(
    c: &mut Connection,
    identity: Identity,
    local: &LocalAccount,
    conversation: ConversationId,
    now: u64,
    fault: Fault,
) -> R<MessageDbReply> {
    let tx = c.transaction().map_err(sql)?;
    let Some(group) = group_row(&tx, conversation)? else {
        return Ok(MessageDbReply::NeedGroup(conversation));
    };
    let provider = MlsProvider::new(KvStore::load_scope(&tx, conversation.0)?);
    if someone_has_to_go(&tx, identity, local, conversation, &provider, &group.group_id)? {
        // What is sealed already opens on that device too: it is sealed again without it.
        unseal_unacked(&tx, conversation)?;
        finish(tx, fault)?;
        return Ok(MessageDbReply::NeedGroup(conversation));
    }
    let ids: Vec<[u8; 16]> = {
        let mut q = tx
            .prepare("SELECT o.msg_id FROM outbox o JOIN message m USING(conversation,sender_peer,sender_install,msg_id) WHERE o.conversation=?1 AND o.sender_peer=?2 AND o.sender_install=?3 AND o.codec=3 AND m.outgoing=1 AND m.cancel_requested=0 ORDER BY m.lamport,o.msg_id")
            .map_err(sql)?;
        q.query_map(
            params![
                conversation.0.as_slice(),
                identity.peer.0.as_slice(),
                identity.installation.0.as_slice()
            ],
            |r| bytes::<16>(r, 0),
        )
        .map_err(sql)?
        .collect::<Result<_, _>>()
        .map_err(sql)?
    };
    if ids.is_empty() {
        return Ok(MessageDbReply::Count(0));
    }
    let (signer, _) = signer_of(local);
    for id in &ids {
        let key = MessageKey {
            conversation,
            sender: identity.peer,
            installation: identity.installation,
            id: MessageId(*id),
        };
        let outgoing = load_outgoing(&tx, key)?;
        let (_, frame) = seal_one(
            &tx,
            &provider,
            &signer,
            identity,
            key,
            &group.group_id,
            &outgoing.message,
            now,
        )?;
        check_outbox_cap(&tx, outgoing.wire.len() as u64, frame.len() as u64)?;
        store_sealed(&tx, key, &frame)?;
        // A row that waited for the group (backing off meanwhile) can go out now.
        tx.execute(
            "UPDATE outbox SET next_retry_at_ms=min(next_retry_at_ms,?5) WHERE conversation=?1 AND sender_peer=?2 AND sender_install=?3 AND msg_id=?4",
            params![key.conversation.0.as_slice(), key.sender.0.as_slice(), key.installation.0.as_slice(), key.id.0.as_slice(), integer(now)?],
        )
        .map_err(sql)?;
    }
    provider.storage().flush(&tx, conversation.0)?;
    finish(tx, fault)?;
    Ok(MessageDbReply::Count(ids.len() as u64))
}

/// Holds the conversation's own texts that wait for a group (codec 3, not cancelled, not
/// delivered, not in flight) as `Blocked(reason)`, in one transaction, as an M4 refusal holds
/// one text; the user's retry releases them (`release_blocked`). Receipt jobs are not touched.
pub(super) fn block_pending(
    c: &mut Connection,
    identity: Identity,
    conversation: ConversationId,
    reason: BlockReason,
    fault: Fault,
) -> R<MessageDbReply> {
    let reason = match reason {
        BlockReason::Account => 1,
        BlockReason::ContactRequired => 2,
        BlockReason::Storage => 3,
    };
    let tx = c.transaction().map_err(sql)?;
    let args = params![
        conversation.0.as_slice(),
        identity.peer.0.as_slice(),
        identity.installation.0.as_slice(),
        reason
    ];
    let held: Vec<u8> = tx
        .prepare(
            "UPDATE message SET outcome=2,block_reason=?4 WHERE conversation=?1 AND sender_peer=?2 AND sender_install=?3 AND outgoing=1 AND cancel_requested=0 AND delivered_at_ms IS NULL AND outcome IN (0,1) AND EXISTS(SELECT 1 FROM outbox o WHERE o.conversation=message.conversation AND o.sender_peer=message.sender_peer AND o.sender_install=message.sender_install AND o.msg_id=message.msg_id AND o.codec=3 AND o.dispatch_state=0) RETURNING kind",
        )
        .and_then(|mut q| q.query_map(args, |r| r.get(0))?.collect())
        .map_err(sql)?;
    if !held.is_empty() {
        tx.execute(
            "UPDATE outbox SET dispatch_state=2 WHERE conversation=?1 AND sender_peer=?2 AND sender_install=?3 AND codec=3 AND dispatch_state=0 AND EXISTS(SELECT 1 FROM message m WHERE m.conversation=outbox.conversation AND m.sender_peer=outbox.sender_peer AND m.sender_install=outbox.sender_install AND m.msg_id=outbox.msg_id AND m.outcome=2 AND m.block_reason=?4)",
            args,
        )
        .map_err(sql)?;
    }
    if held.iter().any(|kind| *kind != ANSWER_KIND) {
        let revision = bump(&tx)?;
        tx.execute(
            "UPDATE conversation SET change_revision=?2 WHERE id=?1",
            params![conversation.0.as_slice(), integer(revision)?],
        )
        .map_err(sql)?;
    }
    finish(tx, fault)?;
    Ok(MessageDbReply::Count(held.len() as u64))
}

/// Seals a sent message again after the receiver could not open the first ciphertext. The
/// message id, lamport and everything else stay; only the ciphertext is new. The third
/// `counted` time the message is given up on (a user `Retry` starts the count over). Not
/// `counted`: the recipient moved to a newer epoch under the ciphertext (C1), which says
/// nothing against the message.
#[allow(clippy::too_many_arguments)]
pub(super) fn reencrypt(
    c: &mut Connection,
    identity: Identity,
    local: &LocalAccount,
    key: MessageKey,
    now: u64,
    counted: bool,
    fault: Fault,
) -> R<MessageDbReply> {
    check_own(identity, key)?;
    let tx = c.transaction().map_err(sql)?;
    let outgoing = load_outgoing(&tx, key)?;
    match outgoing.codec {
        2 => {}
        // Back to awaiting encryption (the device left the group the ciphertext was for): it is
        // sealed afresh in the next group, so a late failure report has nothing to re-encrypt.
        3 => return Ok(MessageDbReply::Done),
        _ => return Err(invalid()),
    }
    // An attempt is in flight: its outcome has not been recorded yet, and a new ciphertext
    // (or giving the message up) must not race it.
    if outgoing.dispatch_state == 1 {
        return Err(CoreError::new(ErrorCode::Busy, "message_in_flight"));
    }
    if outgoing.reencrypts >= REENCRYPT_CAP {
        return Ok(MessageDbReply::Done);
    }
    let Some(group) = group_row(&tx, key.conversation)? else {
        return Ok(MessageDbReply::NeedGroup(key.conversation));
    };
    let provider = MlsProvider::new(KvStore::load_scope(&tx, key.conversation.0)?);
    if someone_has_to_go(&tx, identity, local, key.conversation, &provider, &group.group_id)? {
        return Ok(MessageDbReply::NeedGroup(key.conversation));
    }
    let (signer, _) = signer_of(local);
    let (_, frame) = seal_one(
        &tx,
        &provider,
        &signer,
        identity,
        key,
        &group.group_id,
        &outgoing.message,
        now,
    )?;
    check_outbox_cap(&tx, outgoing.wire.len() as u64, frame.len() as u64)?;
    let count = outgoing.reencrypts + u64::from(counted);
    let capped = count >= REENCRYPT_CAP;
    tx.execute(
        // A given-up message is parked (2) so it is never due; otherwise it is due right away. The recipient
        // was there, so the back-off starts over.
        "UPDATE outbox SET wire=?5,reencrypts=?6,dispatch_state=?7,next_retry_at_ms=?8,attempts=0 WHERE conversation=?1 AND sender_peer=?2 AND sender_install=?3 AND msg_id=?4",
        params![
            key.conversation.0.as_slice(), key.sender.0.as_slice(), key.installation.0.as_slice(), key.id.0.as_slice(),
            frame, integer(count)?, if capped { 2 } else { 0 }, integer(now)?
        ],
    )
    .map_err(sql)?;
    if capped {
        tx.execute(
            "UPDATE message SET outcome=3,failure_code='InvalidMessage' WHERE conversation=?1 AND sender_peer=?2 AND sender_install=?3 AND msg_id=?4",
            params![key.conversation.0.as_slice(), key.sender.0.as_slice(), key.installation.0.as_slice(), key.id.0.as_slice()],
        )
        .map_err(sql)?;
        // Nobody sees an answer to an invite, so nobody can retry it: the next one takes its place.
        match outgoing.message.content {
            Content::GroupAnswer { .. } => cancel_row(&tx, key, now)?,
            _ => touch(&tx, &[key])?,
        }
    }
    provider.storage().flush(&tx, key.conversation.0)?;
    finish(tx, fault)?;
    Ok(MessageDbReply::Done)
}

/// The user's `Retry` of a message that was given up on after too many re-encryptions: the
/// count starts over and the sealed ciphertext it still holds becomes sendable again.
pub(super) fn revive_capped(c: &mut Connection, key: MessageKey, fault: Fault) -> R<()> {
    let tx = c.transaction().map_err(sql)?;
    let changed = tx
        .execute(
            "UPDATE message SET outcome=0,failure_code=NULL WHERE conversation=?1 AND sender_peer=?2 AND sender_install=?3 AND msg_id=?4 AND outcome=3 AND cancel_requested=0 AND delivered_at_ms IS NULL AND EXISTS(SELECT 1 FROM outbox o WHERE o.conversation=message.conversation AND o.sender_peer=message.sender_peer AND o.sender_install=message.sender_install AND o.msg_id=message.msg_id AND o.codec=2 AND o.reencrypts>=3)",
            params![key.conversation.0.as_slice(), key.sender.0.as_slice(), key.installation.0.as_slice(), key.id.0.as_slice()],
        )
        .map_err(sql)?;
    if changed > 0 {
        tx.execute(
            "UPDATE outbox SET reencrypts=0,dispatch_state=0,next_retry_at_ms=0 WHERE conversation=?1 AND sender_peer=?2 AND sender_install=?3 AND msg_id=?4",
            params![key.conversation.0.as_slice(), key.sender.0.as_slice(), key.installation.0.as_slice(), key.id.0.as_slice()],
        )
        .map_err(sql)?;
        touch(&tx, &[key])?;
    }
    finish(tx, fault)
}

/// Everything of a 1:1 conversation that waits for its next try is due now. A frame whose turn is
/// sooner keeps it, and none loses its count. A Welcome before its first try waits for something else
/// (`mls_group::WELCOME_HOLD_MS`).
pub(super) fn wake(
    c: &mut Connection,
    conversation: ConversationId,
    now: u64,
    fault: Fault,
) -> R<()> {
    let tx = c.transaction().map_err(sql)?;
    for (table, but) in [
        ("outbox", ""),
        ("receipt_job", ""),
        ("mls_delivery", " AND NOT(kind=2 AND attempts=0)"),
        ("push_delivery", ""),
    ] {
        tx.execute(
            &format!("UPDATE {table} SET next_retry_at_ms=?2 WHERE conversation=?1 AND next_retry_at_ms>?2{but}"),
            params![conversation.0.as_slice(), integer(now)?],
        )
        .map_err(sql)?;
    }
    finish(tx, fault)
}

pub(super) fn mark_waiting(
    c: &mut Connection,
    identity: Identity,
    key: MessageKey,
    waiting: bool,
    fault: Fault,
) -> R<MessageDbReply> {
    check_own(identity, key)?;
    let tx = c.transaction().map_err(sql)?;
    tx.execute(
        "UPDATE outbox SET waiting_peer_update=?5 WHERE conversation=?1 AND sender_peer=?2 AND sender_install=?3 AND msg_id=?4",
        params![key.conversation.0.as_slice(), key.sender.0.as_slice(), key.installation.0.as_slice(), key.id.0.as_slice(), waiting],
    )
    .map_err(sql)?;
    finish(tx, fault)?;
    Ok(MessageDbReply::Done)
}

/// Whether a received message came over MLS (its payload hash is a remembered MLS ciphertext
/// hash of its sender), so its receipts go back over MLS too. Messages received from an M4
/// peer (codec 1) keep the M4 kind 16 `Receipt`.
pub(super) fn received_over_mls(c: &Connection, key: MessageKey) -> R<bool> {
    c.query_row(
        "SELECT EXISTS(SELECT 1 FROM message m JOIN processed_ct p ON p.codec=2 AND p.sender_peer=m.sender_peer AND p.sender_install=m.sender_install AND p.hash=m.payload_hash WHERE m.conversation=?1 AND m.sender_peer=?2 AND m.sender_install=?3 AND m.msg_id=?4 AND m.outgoing=0)",
        params![key.conversation.0.as_slice(), key.sender.0.as_slice(), key.installation.0.as_slice(), key.id.0.as_slice()],
        |r| r.get(0),
    )
    .map_err(sql)
}

/// The `Prepare` of a receipt job for a message received over MLS: the receipt (`Read` after
/// `mark_read`) is sealed as an MLS `Content::Receipt` for the message, in the same
/// transaction that moves the job's retry time, and sent as a kind 17 `App` frame. Each attempt
/// seals afresh (a receipt has no outbox row to keep a ciphertext in); the receiver applies a
/// receipt idempotently. The returned `ReceiptFrame` names the job the `Ack` settles.
#[allow(clippy::too_many_arguments)]
pub(super) fn prepare_receipt(
    c: &mut Connection,
    identity: Identity,
    local: &LocalAccount,
    key: MessageKey,
    receiver: InstallationId,
    wall: u64,
    now: u64,
    fault: Fault,
) -> R<MessageDbReply> {
    target(c, identity, key, true)?;
    let tx = c.transaction().map_err(sql)?;
    let kind: u64 = tx
        .query_row(
            "SELECT kind FROM receipt_job WHERE conversation=?1 AND sender_peer=?2 AND sender_install=?3 AND msg_id=?4 AND recipient_install=?5 ORDER BY kind DESC LIMIT 1",
            params![key.conversation.0.as_slice(), key.sender.0.as_slice(), key.installation.0.as_slice(), key.id.0.as_slice(), identity.installation.0.as_slice()],
            |r| uint(r, 0),
        )
        .optional()
        .map_err(sql)?
        .ok_or_else(missing)?;
    let receipt = receipt_for(
        &tx,
        key,
        identity.installation,
        if kind == 2 {
            ReceiptKind::Read
        } else {
            ReceiptKind::Delivered
        },
    )?;
    let Some(group) = group_row(&tx, key.conversation)? else {
        return Ok(MessageDbReply::NeedGroup(key.conversation));
    };
    // The message's sender, or (spec 11: it is off) another device of its account that holds a
    // leaf in the group: any of them can open it, and the sender gets it from that one's log.
    if receiver != key.installation
        && !crate::mls::membership::group_installations(
            &MlsProvider::new(KvStore::load_scope(&tx, key.conversation.0)?),
            &group.group_id,
        )?
        .contains(&receiver)
    {
        return Err(invalid());
    }
    schedule_retry(&tx, key, true, now)?;
    let frame = sealed_receipt(&tx, identity, local, key, &group.group_id, receipt.kind, wall)?;
    finish(tx, fault)?;
    Ok(MessageDbReply::Prepared(
        zeroize::Zeroizing::new(frame),
        Some(receipt),
    ))
}

/// The receipt this device owes for received message `key` (its job's highest kind), sealed now
/// if no attempt sealed it yet, so a queue can carry it while no device of the message's sender
/// is reached (M8 spec 8.1); its attempts then send this same frame. Nothing for a message that
/// did not come over MLS or has no open job; `NeedGroup` without a group, as `prepare_receipt`.
pub(super) fn seal_owed_receipt(
    c: &mut Connection,
    identity: Identity,
    local: &LocalAccount,
    key: MessageKey,
    wall: u64,
    fault: Fault,
) -> R<MessageDbReply> {
    target(c, identity, key, true)?;
    let tx = c.transaction().map_err(sql)?;
    if !received_over_mls(&tx, key)? {
        return Ok(MessageDbReply::Done);
    }
    let kind: Option<u64> = tx
        .query_row(
            "SELECT kind FROM receipt_job WHERE conversation=?1 AND sender_peer=?2 AND sender_install=?3 AND msg_id=?4 AND recipient_install=?5 ORDER BY kind DESC LIMIT 1",
            params![key.conversation.0.as_slice(), key.sender.0.as_slice(), key.installation.0.as_slice(), key.id.0.as_slice(), identity.installation.0.as_slice()],
            |r| uint(r, 0),
        )
        .optional()
        .map_err(sql)?;
    let Some(kind) = kind else {
        return Ok(MessageDbReply::Done);
    };
    let Some(group) = group_row(&tx, key.conversation)? else {
        return Ok(MessageDbReply::NeedGroup(key.conversation));
    };
    let kind = if kind == 2 {
        ReceiptKind::Read
    } else {
        ReceiptKind::Delivered
    };
    sealed_receipt(&tx, identity, local, key, &group.group_id, kind, wall)?;
    finish(tx, fault)?;
    Ok(MessageDbReply::Done)
}

/// Receipt `kind` for received message `key` as its attempts send it: sealed by an earlier
/// attempt (the same ciphertext goes out again, spec 5.3), or sealed now.
fn sealed_receipt(
    tx: &Transaction<'_>,
    identity: Identity,
    local: &LocalAccount,
    key: MessageKey,
    group_id: &[u8],
    kind: ReceiptKind,
    wall: u64,
) -> R<Vec<u8>> {
    let number: i64 = match kind {
        ReceiptKind::Delivered => 1,
        ReceiptKind::Read => 2,
    };
    let sealed: Option<Vec<u8>> = tx
        .query_row(
            "SELECT wire FROM mls_receipt WHERE conversation=?1 AND sender_peer=?2 AND sender_install=?3 AND msg_id=?4 AND kind=?5",
            params![
                key.conversation.0.as_slice(),
                key.sender.0.as_slice(),
                key.installation.0.as_slice(),
                key.id.0.as_slice(),
                number
            ],
            |r| r.get(0),
        )
        .optional()
        .map_err(sql)?;
    match sealed {
        Some(frame) => Ok(frame),
        None => seal_receipt(tx, identity, local, key, group_id, kind, wall),
    }
}

/// Final review I2: the `Read` receipt for received message `key` that `mark_read` just made
/// seen, sealed now when the message came over MLS and its conversation has a group, in the
/// `mark_read` transaction. Sealing logs it (spec 6.4: my other devices take my read from my
/// log), so my read reaches them whether or not the contact can be reached; the receipt job's
/// attempts then send this same frame. Without a group nothing happens here: the attempt
/// seals it, or waits for a group, as before.
pub(super) fn seal_read(
    tx: &Transaction<'_>,
    identity: Identity,
    local: &LocalAccount,
    key: MessageKey,
    wall: u64,
) -> R<()> {
    if !received_over_mls(tx, key)? {
        return Ok(());
    }
    let Some(group) = group_row(tx, key.conversation)? else {
        return Ok(());
    };
    seal_receipt(
        tx,
        identity,
        local,
        key,
        &group.group_id,
        ReceiptKind::Read,
        wall,
    )
    .map(|_| ())
}

/// Seals receipt `kind` for received message `key` in group `group_id` at `wall`: logged (as
/// every sealed frame) and kept in `mls_receipt`, so the job's attempts resend this frame.
fn seal_receipt(
    tx: &Transaction<'_>,
    identity: Identity,
    local: &LocalAccount,
    key: MessageKey,
    group_id: &[u8],
    kind: ReceiptKind,
    wall: u64,
) -> R<Vec<u8>> {
    let (lamport, prev): (u64, Vec<u8>) = tx
        .query_row(
            "SELECT lamport_max,local_prev_hash FROM conversation WHERE id=?1",
            params![key.conversation.0.as_slice()],
            |r| Ok((uint(r, 0)?, r.get(1)?)),
        )
        .map_err(sql)?;
    let number: u8 = match kind {
        ReceiptKind::Delivered => 1,
        ReceiptKind::Read => 2,
    };
    // A receipt is not a message of its own: an id derived from what it acknowledges.
    let mut id = Sha256::new();
    id.update(b"ChatProject/m5/receipt-id/v1");
    id.update(key.conversation.0);
    id.update(key.sender.0);
    id.update(key.installation.0);
    id.update(key.id.0);
    id.update([number]);
    id.update(wall.to_be_bytes());
    let id: [u8; 32] = id.finalize().into();
    let message = ChatMessage {
        msg_id: MessageId(id[..16].try_into().map_err(|_| invalid())?),
        lamport,
        prev_hash: prev.try_into().map_err(|_| invalid())?,
        sent_at_ms: wall,
        content: Content::Receipt {
            kind,
            targets: vec![key.id],
        },
    };
    let provider = MlsProvider::new(KvStore::load_scope(tx, key.conversation.0)?);
    let (signer, _) = signer_of(local);
    let (_, frame) = seal_one(
        tx, &provider, &signer, identity, key, group_id, &message, wall,
    )?;
    tx.execute(
        "INSERT OR REPLACE INTO mls_receipt VALUES(?1,?2,?3,?4,?5,?6)",
        params![
            key.conversation.0.as_slice(),
            key.sender.0.as_slice(),
            key.installation.0.as_slice(),
            key.id.0.as_slice(),
            i64::from(number),
            frame.as_slice()
        ],
    )
    .map_err(sql)?;
    provider.storage().flush(tx, key.conversation.0)?;
    Ok(frame)
}

/// The recipient could not open the sealed receipt for received message `key`: it is
/// forgotten, so the next attempt seals one in the current epoch.
pub(super) fn reseal_receipt(
    c: &mut Connection,
    key: MessageKey,
    fault: Fault,
) -> R<MessageDbReply> {
    let tx = c.transaction().map_err(sql)?;
    tx.execute(
        "DELETE FROM mls_receipt WHERE conversation=?1 AND sender_peer=?2 AND sender_install=?3 AND msg_id=?4",
        params![key.conversation.0.as_slice(), key.sender.0.as_slice(), key.installation.0.as_slice(), key.id.0.as_slice()],
    )
    .map_err(sql)?;
    finish(tx, fault)?;
    Ok(MessageDbReply::Done)
}

/// The synchronous `Ack` of a sent `App` frame: the recipient stored the message (spec: the
/// same meaning as an M4 `Receipt`), so it is `Delivered` and leaves the outbox. The recipient
/// must be one this message was prepared for. Never undoes `Read`. `first`: its first attempt,
/// whose push is decided on in this transaction before the outbox row goes (M7 spec 6.1).
pub(super) fn acked(
    c: &mut Connection,
    identity: Identity,
    key: MessageKey,
    recipient: InstallationId,
    now: u64,
    first: Option<&mut super::push_store::FirstAttempt>,
    fault: Fault,
) -> R<MessageDbReply> {
    check_own(identity, key)?;
    let tx = c.transaction().map_err(sql)?;
    let message = find(&tx, key)?.ok_or_else(missing)?;
    let raw: Vec<u8> = tx
        .query_row(
            "SELECT attempted_receivers FROM message WHERE conversation=?1 AND sender_peer=?2 AND sender_install=?3 AND msg_id=?4",
            params![key.conversation.0.as_slice(), key.sender.0.as_slice(), key.installation.0.as_slice(), key.id.0.as_slice()],
            |r| r.get(0),
        )
        .map_err(sql)?;
    if !message.outgoing || !super::store::receivers(&raw)?.contains(&recipient) {
        return Err(invalid());
    }
    if let Some(first) = first {
        first.decide(&tx, key)?;
    }
    let changed = tx
        .execute(
            "UPDATE message SET delivered_at_ms=?5 WHERE conversation=?1 AND sender_peer=?2 AND sender_install=?3 AND msg_id=?4 AND delivered_at_ms IS NULL",
            params![key.conversation.0.as_slice(), key.sender.0.as_slice(), key.installation.0.as_slice(), key.id.0.as_slice(), integer(now)?],
        )
        .map_err(sql)?;
    tx.execute(
        "DELETE FROM outbox WHERE conversation=?1 AND sender_peer=?2 AND sender_install=?3 AND msg_id=?4",
        params![key.conversation.0.as_slice(), key.sender.0.as_slice(), key.installation.0.as_slice(), key.id.0.as_slice()],
    )
    .map_err(sql)?;
    if changed > 0 {
        touch(&tx, &[key])?;
        // The other own devices learn it from the log (spec 6.4): their copies show it too.
        record_note(
            &tx,
            key.conversation,
            key.sender,
            key.installation,
            &EntryBody::Delivered {
                msg_id: key.id,
                receiver: recipient,
                at_ms: now,
            },
            now,
        )?;
    }
    finish(tx, fault)?;
    Ok(MessageDbReply::Done)
}

/// Test-hook builds only: the M4-peer fixture (a core that speaks only kind 16) puts the
/// canonical M4 text frame of a row awaiting encryption into its `wire`, so its `Prepare` sends
/// that plaintext frame the way a released M4 app does. Production builds have no such path.
#[cfg(all(feature = "test-hooks", debug_assertions))]
pub(super) fn m4_encode(
    c: &mut Connection,
    identity: Identity,
    key: MessageKey,
) -> R<MessageDbReply> {
    check_own(identity, key)?;
    let Some(message) = find(c, key)? else {
        return Err(missing());
    };
    let prev: Vec<u8> = c
        .query_row(
            "SELECT prev_hash FROM message WHERE conversation=?1 AND sender_peer=?2 AND sender_install=?3 AND msg_id=?4",
            params![key.conversation.0.as_slice(), key.sender.0.as_slice(), key.installation.0.as_slice(), key.id.0.as_slice()],
            |r| r.get(0),
        )
        .map_err(sql)?;
    let (wire, _) = super::wire::TextFrame {
        key,
        lamport: message.lamport,
        prev_hash: prev.try_into().map_err(|_| invalid())?,
        sent_at_ms: message.sent_at_ms,
        body: message.body,
    }
    .encode();
    c.execute(
        "UPDATE outbox SET wire=?5 WHERE conversation=?1 AND sender_peer=?2 AND sender_install=?3 AND msg_id=?4 AND codec=3 AND wire=X''",
        params![key.conversation.0.as_slice(), key.sender.0.as_slice(), key.installation.0.as_slice(), key.id.0.as_slice(), wire.as_slice()],
    )
    .map_err(sql)?;
    Ok(MessageDbReply::Done)
}

#[cfg(all(feature = "test-hooks", debug_assertions))]
thread_local! {
    /// How often the MLS engine's `open` ran on this (the storage writer) thread.
    static OPEN_CALLS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}
fn open_counted(
    p: &MlsProvider,
    group_id: &[u8],
    ciphertext: &[u8],
) -> Result<Opened, OpenFailure> {
    #[cfg(all(feature = "test-hooks", debug_assertions))]
    OPEN_CALLS.with(|n| n.set(n.get() + 1));
    group::open(p, group_id, ciphertext)
}

fn decrypt_failed(class: u8, epoch: u64) -> MessageDbReply {
    MessageDbReply::Opened(MlsReply::DecryptFailed { class, epoch })
}

/// Opens one received application ciphertext and stores the message it carries, in one
/// transaction. `from` is the account the authenticated transport (or log entry) names and its
/// current devices; the MLS leaf that sealed it must be one of them (M6 spec 7: another device
/// of the account may hand it over as is), and is its sender here.
///
/// * the device's own ciphertext coming back, or one already in `processed_ct` from that
///   account (whichever of its devices carried it), is acknowledged without opening (a replay
///   would only fail with secret reuse);
/// * a ciphertext that cannot be opened changes nothing and answers `DecryptFailed`;
/// * an undecodable plaintext or unknown content still advances the ratchet and is
///   acknowledged, so its sender stops retrying;
/// * a `Receipt` is applied to this device's sent messages and acknowledged;
/// * a new text from the other account that a queue entry brought (`delivered_receipt`) gets
///   a `Delivered` receipt job: no `Ack` tells its sender (M8 spec 3);
/// * a text M4 would refuse advances the ratchet but stores nothing and is `Rejected` (the
///   sender gives the message up, as for an M4 `Reject`);
/// * the same message id again (a re-encrypted resend) stores nothing new;
/// * a copy of a text another device of this account sent (spec 5.3) is stored as that
///   device's outgoing message, shown sent (`SentDirect`), never unread and never answered with
///   a receipt;
/// * a `Read` receipt another device of this account sent means the user read those messages
///   there (spec 6.4): they are read here too, and no receipt goes from here. Its `Delivered`
///   receipt says nothing to this device and is dropped.
/// * a `PushHandle` (M7 spec 5.2) is no message: from the other account it becomes (or, empty,
///   withdraws) the `push_peer` row of the leaf that sealed it, unless that row is from a frame
///   sent no earlier (Ruling R10); another device of this account's is only taken. Neither is
///   stored, counted unread or notified.
/// * an invite into a group is shown in the conversation and its card is kept, in the same
///   transaction. One that this device cannot use is `Rejected`;
/// * an answer to an invite has a row that is never shown, and what it brings waits in the group's
///   log, in the same transaction (M9 spec 8.1).
#[allow(clippy::too_many_arguments)]
pub(super) fn open_app(
    c: &mut Connection,
    identity: Identity,
    local: &LocalAccount,
    from: &OpenFrom,
    conversation: ConversationId,
    ciphertext: Vec<u8>,
    now: u64,
    fault: Fault,
) -> R<MessageDbReply> {
    let ct_hash: [u8; 32] = Sha256::digest(&ciphertext).into();
    let ack = MessageDbReply::Opened(MlsReply::Ack { ct_hash });
    if from.transport == Some(identity.installation) {
        return Ok(ack);
    }
    let sender_peer = from.peer;
    // A copy from another device of this account: the conversation must have a group here,
    // which the caller checked is one with a contact.
    let own = sender_peer == identity.peer;
    if !own && super::store::conversation_id(identity.peer, sender_peer)? != conversation {
        return Err(invalid());
    }
    let now = integer(now)?;
    let tx = c.transaction().map_err(sql)?;
    // Seen before, from whichever device of the account carried it then: answered as it was
    // answered then. A ciphertext whose text was refused stays refused (never an `Ack`, which
    // would mean stored).
    let seen: Option<u8> = tx
        .query_row(
            "SELECT max(codec) FROM processed_ct WHERE codec IN (2,3) AND sender_peer=?1 AND hash=?2",
            params![sender_peer.0.as_slice(), ct_hash.as_slice()],
            |r| r.get(0),
        )
        .map_err(sql)?;
    match seen {
        Some(REJECTED_CT) => return Ok(MessageDbReply::Rejected),
        Some(_) => {
            // The text it carried, if any (its first ciphertext is its payload hash), under the
            // leaf that sealed it.
            let text: Option<([u8; 32], [u8; 16])> = tx
                .query_row(
                    "SELECT sender_install,msg_id FROM message WHERE conversation=?1 AND sender_peer=?2 AND payload_hash=?3",
                    params![conversation.0.as_slice(), sender_peer.0.as_slice(), ct_hash.as_slice()],
                    |r| Ok((bytes::<32>(r, 0)?, bytes::<16>(r, 1)?)),
                )
                .optional()
                .map_err(sql)?;
            return Ok(match text {
                Some((installation, id)) => MessageDbReply::OpenedText(
                    MlsReply::Ack { ct_hash },
                    MessageKey {
                        conversation,
                        sender: sender_peer,
                        installation: InstallationId(installation),
                        id: MessageId(id),
                    },
                    false,
                ),
                None => ack,
            });
        }
        None => {}
    }
    let Some(group) = group_row(&tx, conversation)? else {
        return Ok(decrypt_failed(group::CLASS_NO_GROUP, 0));
    };
    let provider = MlsProvider::new(KvStore::load_scope(&tx, conversation.0)?);
    let opened = match open_counted(&provider, &group.group_id, &ciphertext) {
        Ok(opened) => opened,
        // The sender is too far ahead in this epoch: the actor moves the group on (C1).
        Err(failure) if failure.far_ahead == Some(group.epoch) => {
            return Ok(MessageDbReply::FarAhead { epoch: group.epoch });
        }
        // Too far ahead in an older epoch: no resend of it can open here, one sealed in the
        // current epoch can. Answered like a missing Commit with this device's epoch, so the
        // sender seals it again once it is there (without spending its re-encryption budget).
        Err(failure) if failure.far_ahead.is_some() => {
            return Ok(decrypt_failed(group::CLASS_FUTURE_EPOCH, group.epoch));
        }
        Err(failure) => return Ok(decrypt_failed(failure.class, group.epoch)),
    };
    // The leaf that sealed it: a current device of the account, which is the sender here. Its
    // credential must name that account too (an installation id is unique only within one
    // record, so another account's record could list it).
    let (account, sender_install, message) = match opened {
        Opened::Application {
            account,
            sender,
            message,
        } => (account, sender, Some(message)),
        Opened::Undecodable { account, sender } => (account, sender, None),
        // A Commit is applied through the group protocol (with its members vetted), never here.
        Opened::Commit { .. } => return Ok(decrypt_failed(group::CLASS_OTHER, group.epoch)),
    };
    if account != sender_peer {
        return Err(invalid());
    }
    // A leaf of the account that is not (any more) a current device: nothing kept, whatever
    // path brought it (the caller decides what that means).
    if !from.allowed.contains(&sender_install) {
        return Ok(MessageDbReply::NotCurrent);
    }
    let mut stored = Stored::Yes;
    let mut text = None;
    let mut read = false;
    let mut peer_handle = false;
    let mut answered = None;
    if let Some(message) = message {
        if has_row(&message.content) {
            text = Some(MessageKey {
                conversation,
                sender: sender_peer,
                installation: sender_install,
                id: message.msg_id,
            });
        }
        stored = match &message.content {
            Content::Text { body } => store_text(
                &tx,
                sender_peer,
                sender_install,
                conversation,
                &message,
                TEXT_KIND,
                body,
                &ct_hash,
                now,
                own,
            )?,
            Content::GroupInvite {
                invite,
                title,
                names,
                count,
            } => {
                let to = match own {
                    true => conversation_peer(&tx, conversation)?,
                    false => Some(identity.peer),
                };
                let key = text.ok_or_else(invalid)?;
                match to {
                    None => Stored::Rejected,
                    Some(to) => {
                        let card = (invite.as_slice(), title.as_str(), names.as_slice(), *count);
                        store_invite(&tx, (local, identity), key, to, &message, card, &ct_hash, now)?
                    }
                }
            }
            Content::GroupAnswer {
                group,
                changes,
                record,
                join,
            } => match invite::Answer::read(sender_peer, *group, changes, record, join.as_deref())
            {
                Err(_) => Stored::Rejected,
                Ok(answer) => {
                    let stored = store_text(
                        &tx,
                        sender_peer,
                        sender_install,
                        conversation,
                        &message,
                        ANSWER_KIND,
                        &group.to_string(),
                        &ct_hash,
                        now,
                        own,
                    )?;
                    if matches!(stored, Stored::New) && !own {
                        let put = answer.put(&tx, local, identity.into(), message.msg_id, now as u64)?;
                        answered = (!put.is_empty()).then_some((*group, put));
                    }
                    stored
                }
            },
            Content::Receipt {
                kind: ReceiptKind::Read,
                targets,
            } if own => {
                if let Some(peer) = conversation_peer(&tx, conversation)? {
                    read = apply_own_read(&tx, conversation, peer, targets, now)?;
                }
                Stored::Yes
            }
            Content::Receipt { .. } if own => Stored::Yes,
            Content::Receipt { kind, targets } => {
                apply_receipt(&tx, identity, conversation, *kind, targets, now)?;
                Stored::Yes
            }
            Content::PushHandle { handle } => {
                if !own {
                    peer_handle = super::push_store::store_peer_handle(
                        &tx,
                        conversation,
                        sender_install,
                        handle,
                        message.sent_at_ms,
                        now,
                    )?;
                }
                Stored::Yes
            }
            // M8 spec 7.2: the sender's queue (or its withdrawal), from either account, since
            // my other devices send in this conversation too.
            Content::QueueRef(queue) => {
                super::queue_store::store_peer_ref(
                    &tx,
                    conversation,
                    sender_install,
                    queue.as_ref(),
                    message.sent_at_ms,
                    now,
                    from.queue_url.as_deref(),
                )?;
                Stored::Yes
            }
            // A `GroupRead` belongs to a group. Content this version does not know is dropped (spec
            // 5.1 `Custom` fallback).
            Content::GroupRead { .. } | Content::Custom { .. } => Stored::Yes,
        };
    }
    tx.execute(
        "INSERT INTO processed_ct VALUES(?1,?2,?3,?4,?5)",
        params![
            match stored {
                Stored::Yes | Stored::New => 2,
                Stored::Rejected => REJECTED_CT,
            },
            sender_peer.0.as_slice(),
            sender_install.0.as_slice(),
            ct_hash.as_slice(),
            now
        ],
    )
    .map_err(sql)?;
    // A taken frame goes into the device log as received, under the leaf that sent it.
    if matches!(stored, Stored::Yes | Stored::New) {
        let app = MlsFrame::App {
            conversation,
            ciphertext,
        };
        let id = text.map(|key| key.id);
        record_frame(&tx, sender_peer, sender_install, id, &app, now as u64)?;
    }
    // Ruling 35: a new text from the other account that a pull brought is notified at that
    // pull's end; marked here so that a device dying first still notifies it.
    if let (Stored::New, Some(key), false, Some(holder)) = (&stored, text, own, from.pull) {
        super::mailbox_store::mark_notify(&tx, key, holder)?;
    }
    // M8 spec 3: a text from the other account taken from a queue is `Delivered` once its
    // sender hears so from this device: a receipt job, due now. Taken again (any path), it is
    // no longer new, so it never gets a second one.
    if let (Stored::New, Some(key), false, true) = (&stored, text, own, from.delivered_receipt) {
        tx.execute(
            "INSERT OR IGNORE INTO receipt_job VALUES(?1,?2,?3,?4,?5,1,0,0)",
            params![
                key.conversation.0.as_slice(),
                key.sender.0.as_slice(),
                key.installation.0.as_slice(),
                key.id.0.as_slice(),
                identity.installation.0.as_slice()
            ],
        )
        .map_err(sql)?;
    }
    if !own {
        tx.execute(
            "UPDATE mls_conversation SET peer_mls=1 WHERE conversation=?1 AND peer_mls=0",
            params![conversation.0.as_slice()],
        )
        .map_err(sql)?;
        mark_peer_mls(&tx, conversation, sender_install)?;
    }
    provider.storage().flush(&tx, conversation.0)?;
    finish(tx, fault)?;
    if let (Some(answered), Some(key)) = (answered, text) {
        let reply = MlsReply::Ack { ct_hash };
        return Ok(MessageDbReply::OpenedAnswer {
            reply,
            key,
            answered,
        });
    }
    Ok(match (stored, text) {
        (Stored::Rejected, _) => MessageDbReply::Rejected,
        // Only a text stored just now from the other account is new for a notification.
        (Stored::New, Some(key)) => {
            MessageDbReply::OpenedText(MlsReply::Ack { ct_hash }, key, !own)
        }
        (Stored::Yes, Some(key)) => {
            MessageDbReply::OpenedText(MlsReply::Ack { ct_hash }, key, false)
        }
        (Stored::Yes | Stored::New, None) if read => {
            MessageDbReply::OpenedRead(MlsReply::Ack { ct_hash }, conversation)
        }
        (Stored::Yes | Stored::New, None) if peer_handle => MessageDbReply::OpenedPushHandle {
            reply: MlsReply::Ack { ct_hash },
            conversation,
            installation: sender_install,
        },
        (Stored::Yes | Stored::New, None) => ack,
    })
}

/// The other account of a conversation, if this device has the conversation.
fn conversation_peer(tx: &Transaction<'_>, conversation: ConversationId) -> R<Option<PeerId>> {
    tx.query_row(
        "SELECT peer FROM conversation WHERE id=?1",
        params![conversation.0.as_slice()],
        |r| bytes::<32>(r, 0),
    )
    .optional()
    .map_err(sql)
    .map(|peer| peer.map(PeerId))
}

/// My `Read` receipt from another of my devices (spec 6.4): the user read `targets` (messages
/// of the conversation's `peer`) there. Each one here becomes seen and leaves `unread`, and its
/// receipt jobs and sealed receipts go (the peer has my other device's receipt; nothing is sent
/// from here). A target not here yet is kept in `mailbox_status_ahead` (kind 1) for when it
/// comes. Returns whether that changed what this device shows of the conversation: messages
/// became read just now, or its generic push notification ended (Ruling R21).
fn apply_own_read(
    tx: &Transaction<'_>,
    conversation: ConversationId,
    peer: PeerId,
    targets: &[MessageId],
    now: i64,
) -> R<bool> {
    let mut read = Vec::new();
    let mut absent = false;
    for id in targets {
        let found: Option<([u8; 32], bool)> = tx
            .query_row(
                "SELECT sender_install,seen_local FROM message WHERE conversation=?1 AND sender_peer=?2 AND msg_id=?3 AND outgoing=0",
                params![conversation.0.as_slice(), peer.0.as_slice(), id.0.as_slice()],
                |r| Ok((bytes::<32>(r, 0)?, r.get(1)?)),
            )
            .optional()
            .map_err(sql)?;
        let Some((installation, seen)) = found else {
            absent = true;
            tx.execute(
                "INSERT OR IGNORE INTO mailbox_status_ahead VALUES(?1,?2,?3,1,?4)",
                params![
                    conversation.0.as_slice(),
                    peer.0.as_slice(),
                    id.0.as_slice(),
                    now
                ],
            )
            .map_err(sql)?;
            continue;
        };
        let key = MessageKey {
            conversation,
            sender: peer,
            installation: InstallationId(installation),
            id: *id,
        };
        let row = params![
            key.conversation.0.as_slice(),
            key.sender.0.as_slice(),
            key.installation.0.as_slice(),
            key.id.0.as_slice()
        ];
        for statement in [
            "DELETE FROM receipt_job WHERE conversation=?1 AND sender_peer=?2 AND sender_install=?3 AND msg_id=?4",
            "DELETE FROM mls_receipt WHERE conversation=?1 AND sender_peer=?2 AND sender_install=?3 AND msg_id=?4",
        ] {
            tx.execute(statement, row).map_err(sql)?;
        }
        if !seen {
            tx.execute(
                "UPDATE message SET seen_local=1 WHERE conversation=?1 AND sender_peer=?2 AND sender_install=?3 AND msg_id=?4",
                row,
            )
            .map_err(sql)?;
            read.push(key);
        }
    }
    if !read.is_empty() {
        let revision = bump(tx)?;
        tx.execute(
            "UPDATE conversation SET unread=unread-?2,change_revision=?3 WHERE id=?1",
            params![
                conversation.0.as_slice(),
                read.len() as i64,
                integer(revision)?
            ],
        )
        .map_err(sql)?;
    }
    // Ruling R13 (final review 1): only a read of a text not here yet may be of the one a
    // generic push notification stood for. A read of texts all here may be older than that
    // notification and leaves it; its text ends it when it comes (`notify_items`).
    let ended = absent && super::push_store::read_up(tx, conversation)?;
    Ok(!read.is_empty() || ended)
}

/// `processed_ct` codec of a received MLS ciphertext whose text was refused (2 is one that was
/// taken): a repeat is refused again, never acknowledged.
const REJECTED_CT: u8 = 3;

/// Records that `installation` of the conversation's peer account spoke MLS to this device.
/// Monotonic: kept in its own table, untouched when the group is dropped or rejoined (the
/// downgrade guard, per installation).
pub(super) fn mark_peer_mls(
    tx: &Transaction<'_>,
    conversation: ConversationId,
    installation: InstallationId,
) -> R<()> {
    tx.execute(
        "INSERT OR IGNORE INTO mls_peer VALUES(?1,?2)",
        params![conversation.0.as_slice(), installation.0.as_slice()],
    )
    .map_err(sql)?;
    Ok(())
}

/// Whether a decrypted application message was taken (stored, already stored, or nothing to
/// store) or refused the way M4 refuses a text frame.
pub(super) enum Stored {
    Yes,
    /// Taken, and its text was inserted just now.
    New,
    Rejected,
}

/// Applies the peer's MLS `Receipt` to this account's sent messages (M4 `apply_receipt` rules):
/// `Read` implies delivered and neither is ever undone. It counts for the message whichever of
/// my devices sent it (spec 6.4: the copies of my other devices' messages show it too); only
/// this device's own outbox row is removed. A target not here yet is kept in
/// `mailbox_status_ahead` (kind 2 delivered, 3 read) for when it comes.
fn apply_receipt(
    tx: &Transaction<'_>,
    identity: Identity,
    conversation: ConversationId,
    kind: ReceiptKind,
    targets: &[MessageId],
    now: i64,
) -> R<()> {
    let read = kind == ReceiptKind::Read;
    let mut changed = Vec::new();
    for id in targets {
        let senders: Vec<[u8; 32]> = {
            let mut q = tx
                .prepare("SELECT sender_install FROM message WHERE conversation=?1 AND sender_peer=?2 AND msg_id=?3 AND outgoing=1")
                .map_err(sql)?;
            q.query_map(
                params![
                    conversation.0.as_slice(),
                    identity.peer.0.as_slice(),
                    id.0.as_slice()
                ],
                |r| bytes::<32>(r, 0),
            )
            .map_err(sql)?
            .collect::<Result<_, _>>()
            .map_err(sql)?
        };
        if senders.is_empty() {
            tx.execute(
                "INSERT OR IGNORE INTO mailbox_status_ahead VALUES(?1,?2,?3,?4,?5)",
                params![
                    conversation.0.as_slice(),
                    identity.peer.0.as_slice(),
                    id.0.as_slice(),
                    if read { 3 } else { 2 },
                    now
                ],
            )
            .map_err(sql)?;
            continue;
        }
        for installation in senders {
            let key = params![
                conversation.0.as_slice(),
                identity.peer.0.as_slice(),
                installation.as_slice(),
                id.0.as_slice()
            ];
            let updated = tx
                .execute(
                    "UPDATE message SET delivered_at_ms=coalesce(delivered_at_ms,?5),read_at_ms=CASE WHEN ?6 THEN coalesce(read_at_ms,?5) ELSE read_at_ms END WHERE conversation=?1 AND sender_peer=?2 AND sender_install=?3 AND msg_id=?4 AND (delivered_at_ms IS NULL OR (?6 AND read_at_ms IS NULL))",
                    params![
                        conversation.0.as_slice(),
                        identity.peer.0.as_slice(),
                        installation.as_slice(),
                        id.0.as_slice(),
                        now,
                        read
                    ],
                )
                .map_err(sql)?;
            if updated > 0 {
                changed.push(MessageKey {
                    conversation,
                    sender: identity.peer,
                    installation: InstallationId(installation),
                    id: *id,
                });
            }
            if installation == identity.installation.0 {
                tx.execute(
                    "DELETE FROM outbox WHERE conversation=?1 AND sender_peer=?2 AND sender_install=?3 AND msg_id=?4",
                    key,
                )
                .map_err(sql)?;
            }
        }
    }
    if !changed.is_empty() {
        touch(tx, &changed)?;
    }
    Ok(())
}

/// Stores a message with an invite to `to` and its card, if that is one: `card` is the signed
/// `Invite`, the title, the names and the count.
#[allow(clippy::too_many_arguments)]
pub(super) fn store_invite(
    tx: &Transaction<'_>,
    (local, identity): (&LocalAccount, Identity),
    key: MessageKey,
    to: PeerId,
    message: &ChatMessage,
    (invite, title, names, count): (&[u8], &str, &[String], u32),
    ct_hash: &[u8; 32],
    now: i64,
) -> R<Stored> {
    let Some(invite) = invite::read(tx, local, key, invite, to, now as u64)? else {
        return Ok(Stored::Rejected);
    };
    let stored = store_text(
        tx,
        key.sender,
        key.installation,
        key.conversation,
        message,
        INVITE_KIND,
        &invite::shown_as(title),
        ct_hash,
        now,
        key.sender == identity.peer,
    )?;
    if matches!(stored, Stored::New) {
        invite::keep(tx, key, &invite, title, names, count)?;
        invite::catch_up(tx, local, identity.into(), &invite)?;
    }
    Ok(stored)
}

/// Stores a received text the way M4 `receive` does (same sender/conversation rules, idempotent
/// on the logical key and body). What M4 would refuse (an empty or too long body, an
/// out-of-range lamport or time, a different body or position for a known id) is `Rejected`:
/// nothing is stored, but the ratchet still moves, and the sender is told it failed for good.
///
/// `kind` is `message.kind`. An answer to an invite is stored seen, as nobody will read it.
///
/// `own`: the copy of a text another device of this account sent (spec 5.3). It is stored as
/// that device's outgoing message (same logical key), shown sent (`SentDirect`), not unread;
/// it never gets a receipt job and is never sent from here (no outbox row).
#[allow(clippy::too_many_arguments)]
fn store_text(
    tx: &Transaction<'_>,
    sender_peer: PeerId,
    sender_install: InstallationId,
    conversation: ConversationId,
    message: &ChatMessage,
    kind: u8,
    body: &str,
    ct_hash: &[u8; 32],
    now: i64,
    own: bool,
) -> R<Stored> {
    let key = MessageKey {
        conversation,
        sender: sender_peer,
        installation: sender_install,
        id: message.msg_id,
    };
    let (lamport, sent_at) = (
        i64::try_from(message.lamport),
        i64::try_from(message.sent_at_ms),
    );
    let (Ok(lamport), Ok(sent_at)) = (lamport, sent_at) else {
        return Ok(Stored::Rejected);
    };
    if body.is_empty() || body.len() > TEXT_LIMIT {
        return Ok(Stored::Rejected);
    }
    if let Some(existing) = find(tx, key)? {
        if existing.outgoing != own || existing.body != *body {
            return Ok(Stored::Rejected);
        }
        return Ok(Stored::Yes);
    }
    let maximum: Option<u64> = tx
        .query_row(
            "SELECT lamport_max FROM conversation WHERE id=?1",
            params![conversation.0.as_slice()],
            |r| uint(r, 0),
        )
        .optional()
        .map_err(sql)?;
    if message.lamport
        > maximum
            .unwrap_or(0)
            .saturating_add(1_000_000)
            .min(i64::MAX as u64)
    {
        return Ok(Stored::Rejected);
    }
    let collision: bool = tx
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM message WHERE conversation=?1 AND lamport=?2 AND sender_install=?3 AND msg_id=?4)",
            params![conversation.0.as_slice(), lamport, sender_install.0.as_slice(), key.id.0.as_slice()],
            |r| r.get(0),
        )
        .map_err(sql)?;
    if collision {
        return Ok(Stored::Rejected);
    }
    // By whichever way it came: it does not wait for its contact any more.
    super::mailbox_store::stop_waiting(tx, key)?;
    // What another own device learned about this message before it came here (spec 6.4,
    // Review Focus 1): read by me (kind 1), or delivered (2) or read (3) by the peer.
    let ahead: Vec<(u8, i64)> = {
        let mut q = tx
            .prepare("SELECT kind,at_ms FROM mailbox_status_ahead WHERE conversation=?1 AND sender_peer=?2 AND msg_id=?3")
            .map_err(sql)?;
        q.query_map(
            params![
                conversation.0.as_slice(),
                sender_peer.0.as_slice(),
                key.id.0.as_slice()
            ],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .map_err(sql)?
        .collect::<Result<_, _>>()
        .map_err(sql)?
    };
    let at = |kinds: &[u8]| {
        ahead
            .iter()
            .filter(|(kind, _)| kinds.contains(kind))
            .map(|(_, at)| *at)
            .min()
    };
    // Read on another of my devices: stored seen, never counted unread.
    let seen = !own && (kind == ANSWER_KIND || at(&[1]).is_some());
    let values = params![
        conversation.0.as_slice(),
        sender_peer.0.as_slice(),
        sender_install.0.as_slice(),
        key.id.0.as_slice(),
        lamport,
        message.prev_hash.as_slice(),
        ct_hash.as_slice(),
        sent_at,
        now,
        body,
        if own { at(&[2, 3]) } else { None },
        if own { at(&[3]) } else { None },
        own || seen,
        kind
    ];
    if own {
        // Sent by this account (outgoing, outcome 1 = sent), seen, nothing to deliver from here;
        // delivered or read as far as the peer already said.
        tx.execute(
            "INSERT INTO message VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,1,1,?11,?12,?13,0,NULL,NULL,X'',?14)",
            values,
        )
        .map_err(sql)?;
    } else {
        ensure_conversation(tx, conversation, sender_peer)?;
        tx.execute(
            "INSERT INTO message VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,0,0,?9,NULL,?13,0,NULL,NULL,X'',?14)",
            values,
        )
        .map_err(sql)?;
    }
    if !ahead.is_empty() {
        tx.execute(
            // A withdrawal (kind 4) stays: it keeps a late handoff of the message out (Ruling 27).
            "DELETE FROM mailbox_status_ahead WHERE conversation=?1 AND sender_peer=?2 AND msg_id=?3 AND kind<>4",
            params![
                conversation.0.as_slice(),
                sender_peer.0.as_slice(),
                key.id.0.as_slice()
            ],
        )
        .map_err(sql)?;
    }
    tx.execute(
        "UPDATE conversation SET lamport_max=max(lamport_max,?2),unread=unread+?3 WHERE id=?1",
        params![conversation.0.as_slice(), lamport, i64::from(!own && !seen)],
    )
    .map_err(sql)?;
    touch(tx, &[key])?;
    // A generic push notification of the conversation ends when this text is notified, also
    // when it came read already (`notify_items`, Ruling R13).
    Ok(Stored::New)
}

/// A text another own device handed over as plaintext (M6 spec 6.3) because this device could
/// not open the logged ciphertext hashing to `ct_hash`. Stored under its logical key by the
/// rules `open_app` stores an opened text with (`store_text`: a copy of my own text as sent and
/// seen, the other account's as unread, what `mailbox_status_ahead` kept applied), and with the
/// ciphertext hash as its payload hash like every text received over MLS, and its `processed_ct`
/// row (codec 2). Nothing else `open_app` writes: no log entry, no receipt now (the peer has its
/// `Delivered` from the other device; a later Read follows spec 6.4). `peer` is the
/// conversation's other account. True when it was stored just now; false when it is here
/// already or not taken.
pub(super) fn store_plain(
    tx: &Transaction<'_>,
    identity: Identity,
    record: &PlainRecord,
    peer: PeerId,
    ct_hash: &[u8; 32],
    now: u64,
) -> R<bool> {
    let own = record.sender_peer == identity.peer;
    if record.kind != 1
        || record.sender_install == identity.installation
        || (!own && peer != record.sender_peer)
        || super::store::conversation_id(identity.peer, peer)? != record.conversation
    {
        return Ok(false);
    }
    // My other device's copy may be the first message of the conversation here.
    if own {
        ensure_conversation(tx, record.conversation, peer)?;
    }
    let message = ChatMessage {
        msg_id: record.msg_id,
        lamport: record.lamport,
        prev_hash: record.prev_hash,
        sent_at_ms: record.sent_at_ms,
        content: Content::Text {
            body: record.body.clone(),
        },
    };
    let stored = store_text(
        tx,
        record.sender_peer,
        record.sender_install,
        record.conversation,
        &message,
        TEXT_KIND,
        &record.body,
        ct_hash,
        integer(now)?,
        own,
    )?;
    if !matches!(stored, Stored::New) {
        return Ok(false);
    }
    // Ruling 24: the ciphertext counts as taken here (codec 2), as `open_app` would have
    // recorded it. The row is then a text received over MLS (`received_over_mls`), so a later
    // Read is sealed in the group or waits for one, never sent as an M4 receipt; and the same
    // ciphertext arriving again is answered as already processed.
    tx.execute(
        "INSERT OR IGNORE INTO processed_ct VALUES(2,?1,?2,?3,?4)",
        params![
            record.sender_peer.0.as_slice(),
            record.sender_install.0.as_slice(),
            ct_hash.as_slice(),
            integer(now)?
        ],
    )
    .map_err(sql)?;
    Ok(true)
}

// ---- test-hooks fixtures -------------------------------------------------------------------

/// Outbox row of one message, for fixture assertions.
#[cfg(all(feature = "test-hooks", debug_assertions))]
pub struct MlsOutbox {
    pub codec: Option<i64>,
    pub wire: Vec<u8>,
    pub reencrypts: u64,
    pub waiting_peer_update: bool,
    pub dispatch_state: u64,
    pub attempts: u64,
    /// `outbox.pushed`: the push decision of its first attempt is made (M7).
    pub pushed: bool,
}
/// MLS state of one conversation, for fixture assertions.
#[cfg(all(feature = "test-hooks", debug_assertions))]
pub struct MlsState {
    /// SHA-256 over every `mls_kv` row (key and value), in key order.
    pub kv_digest: [u8; 32],
    pub kv_rows: u64,
    /// `processed_ct` rows of received or own MLS ciphertexts (codecs 2 and 3).
    pub processed_mls: u64,
    /// Calls of the MLS `open` on this database's writer thread.
    pub open_calls: u64,
    pub group_epoch: Option<u64>,
    pub peer_mls: Option<bool>,
    pub group_id: Option<Vec<u8>>,
    pub first_commit_hash: Option<[u8; 32]>,
    pub last_commit_hash: Option<[u8; 32]>,
    pub own_commit_unacked: Option<bool>,
    pub rejoin_count: Option<u32>,
    /// Installations holding a leaf in the stored group.
    pub members: Vec<InstallationId>,
    /// Equal on two devices only when they share the same branch of the same epoch.
    pub epoch_authenticator: Option<Vec<u8>>,
    /// Queued deliveries of the conversation: recipient, kind (1 Commit, 2 Welcome), epoch.
    pub deliveries: Vec<(InstallationId, u8, u64)>,
    /// Held Commits/Welcomes of the conversation.
    pub holds: u64,
    /// The peer account spoke MLS here (`mls_peer`, kept across group drops and rejoins).
    pub peer_spoke: bool,
}

#[cfg(all(feature = "test-hooks", debug_assertions))]
pub(super) fn fixture_outbox_cap(cap: Option<u64>) {
    OUTBOX_CAP.with(|c| c.set(cap));
}

#[cfg(all(feature = "test-hooks", debug_assertions))]
pub(super) fn fixture_promote(c: &Connection, key: MessageKey) -> R<()> {
    let changed = c
        .execute(
            // Rows are enqueued awaiting encryption already; this only clears a test wire.
            "UPDATE outbox SET codec=3,wire=X'' WHERE conversation=?1 AND sender_peer=?2 AND sender_install=?3 AND msg_id=?4 AND codec=3",
            params![key.conversation.0.as_slice(), key.sender.0.as_slice(), key.installation.0.as_slice(), key.id.0.as_slice()],
        )
        .map_err(sql)?;
    if changed == 1 { Ok(()) } else { Err(missing()) }
}

#[cfg(all(feature = "test-hooks", debug_assertions))]
pub(super) fn fixture_outbox(c: &Connection, key: MessageKey) -> R<MlsOutbox> {
    let row = c
        .query_row(
            "SELECT codec,wire,reencrypts,waiting_peer_update,dispatch_state,attempts,pushed FROM outbox WHERE conversation=?1 AND sender_peer=?2 AND sender_install=?3 AND msg_id=?4",
            params![key.conversation.0.as_slice(), key.sender.0.as_slice(), key.installation.0.as_slice(), key.id.0.as_slice()],
            |r| Ok(MlsOutbox {
                codec: Some(r.get(0)?),
                wire: r.get(1)?,
                reencrypts: uint(r, 2)?,
                waiting_peer_update: r.get(3)?,
                dispatch_state: uint(r, 4)?,
                attempts: uint(r, 5)?,
                pushed: r.get(6)?,
            }),
        )
        .optional()
        .map_err(sql)?;
    Ok(row.unwrap_or(MlsOutbox {
        codec: None,
        wire: Vec::new(),
        reencrypts: 0,
        waiting_peer_update: false,
        dispatch_state: 0,
        attempts: 0,
        pushed: false,
    }))
}

#[cfg(all(feature = "test-hooks", debug_assertions))]
pub(super) fn fixture_state(c: &Connection, conversation: ConversationId) -> R<MlsState> {
    let mut digest = Sha256::new();
    let mut rows = 0u64;
    {
        let mut q = c
            .prepare("SELECT key,value FROM mls_kv ORDER BY key")
            .map_err(sql)?;
        let mut cursor = q.query([]).map_err(sql)?;
        while let Some(row) = cursor.next().map_err(sql)? {
            let (key, value): (Vec<u8>, Vec<u8>) =
                (row.get(0).map_err(sql)?, row.get(1).map_err(sql)?);
            digest.update((key.len() as u64).to_be_bytes());
            digest.update(&key);
            digest.update((value.len() as u64).to_be_bytes());
            digest.update(&value);
            rows += 1;
        }
    }
    let processed_mls: u64 = c
        .query_row(
            "SELECT count(*) FROM processed_ct WHERE codec IN (2,3)",
            [],
            |r| uint(r, 0),
        )
        .map_err(sql)?;
    type Group = (u64, bool, Vec<u8>, [u8; 32], Option<Vec<u8>>, bool, u64);
    let group: Option<Group> = c
        .query_row(
            "SELECT epoch,peer_mls,group_id,first_commit_hash,last_commit_hash,own_commit_unacked,rejoin_count FROM mls_conversation WHERE conversation=?1",
            params![conversation.0.as_slice()],
            |r| {
                Ok((
                    uint(r, 0)?,
                    r.get(1)?,
                    r.get(2)?,
                    bytes(r, 3)?,
                    r.get(4)?,
                    r.get(5)?,
                    uint(r, 6)?,
                ))
            },
        )
        .optional()
        .map_err(sql)?;
    let (members, epoch_authenticator) = match &group {
        Some(g) => {
            let provider = MlsProvider::new(KvStore::load(c, conversation.0)?);
            (
                crate::mls::membership::group_installations(&provider, &g.2)?,
                Some(crate::mls::membership::epoch_authenticator(
                    &provider, &g.2,
                )?),
            )
        }
        None => (Vec::new(), None),
    };
    let deliveries = c
        .prepare("SELECT recipient_install,kind,epoch FROM mls_delivery WHERE conversation=?1 ORDER BY recipient_install,epoch,kind")
        .map_err(sql)?
        .query_map(params![conversation.0.as_slice()], |r| {
            Ok((InstallationId(bytes(r, 0)?), r.get(1)?, uint(r, 2)?))
        })
        .map_err(sql)?
        .collect::<Result<Vec<_>, _>>()
        .map_err(sql)?;
    let holds = c
        .query_row(
            "SELECT count(*) FROM mls_hold WHERE conversation=?1",
            params![conversation.0.as_slice()],
            |r| uint(r, 0),
        )
        .map_err(sql)?;
    Ok(MlsState {
        kv_digest: digest.finalize().into(),
        kv_rows: rows,
        processed_mls,
        open_calls: OPEN_CALLS.with(|n| n.get()),
        group_epoch: group.as_ref().map(|g| g.0),
        peer_mls: group.as_ref().map(|g| g.1),
        group_id: group.as_ref().map(|g| g.2.clone()),
        first_commit_hash: group.as_ref().map(|g| g.3),
        last_commit_hash: group
            .as_ref()
            .and_then(|g| g.4.clone())
            .and_then(|h| h.try_into().ok()),
        own_commit_unacked: group.as_ref().map(|g| g.5),
        rejoin_count: group.as_ref().map(|g| g.6 as u32),
        members,
        epoch_authenticator,
        deliveries,
        holds,
        peer_spoke: c
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM mls_peer WHERE conversation=?1)",
                params![conversation.0.as_slice()],
                |r| r.get(0),
            )
            .map_err(sql)?,
    })
}

/// Test-only: seals a content other than a text or a receipt of this device in the
/// conversation's group and returns the MLS ciphertext. Only the ratchet changes (no frame is
/// queued or logged).
#[cfg(all(feature = "test-hooks", debug_assertions))]
pub(super) fn fixture_seal_routing(
    c: &mut Connection,
    identity: Identity,
    local: &LocalAccount,
    conversation: ConversationId,
    content: Content,
    issued_at_ms: u64,
) -> R<MessageDbReply> {
    use crate::mls::payload::{push_handle_message, queue_ref_message};
    let message = match content {
        Content::PushHandle { handle } => {
            push_handle_message(identity.installation, issued_at_ms, handle)
        }
        Content::QueueRef(queue) => queue_ref_message(identity.installation, issued_at_ms, queue),
        content @ Content::GroupRead { .. } => ChatMessage {
            msg_id: MessageId([7; 16]),
            lamport: 0,
            prev_hash: [0; 32],
            sent_at_ms: issued_at_ms,
            content,
        },
        content @ (Content::GroupInvite { .. } | Content::GroupAnswer { .. }) => ChatMessage {
            msg_id: MessageId(u128::from(issued_at_ms).to_be_bytes()),
            lamport: 1,
            prev_hash: [0; 32],
            sent_at_ms: issued_at_ms,
            content,
        },
        _ => return Err(invalid()),
    };
    let tx = c.transaction().map_err(sql)?;
    let group = group_row(&tx, conversation)?.ok_or_else(missing)?;
    let provider = MlsProvider::new(KvStore::load_scope(&tx, conversation.0)?);
    let (signer, _) = signer_of(local);
    let ciphertext = group::seal(&provider, &signer, &group.group_id, &message)?;
    provider.storage().flush(&tx, conversation.0)?;
    finish(tx, NO_FAULT)?;
    Ok(MessageDbReply::Ciphertext(ciphertext))
}

/// Test-only: lets the next own Commit be made although the last one is unacknowledged.
#[cfg(all(feature = "test-hooks", debug_assertions))]
pub(super) fn fixture_clear_commit_flag(c: &Connection, conversation: ConversationId) -> R<()> {
    c.execute(
        "UPDATE mls_conversation SET own_commit_unacked=0 WHERE conversation=?1",
        params![conversation.0.as_slice()],
    )
    .map_err(sql)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::account::{
        PublishIntent, Secret32, derive_account, derive_device, local_account,
    };
    use crate::message::store::conversation_id;
    use crate::mls::identity::{MlsCredential, mls_signer};
    use openmls::prelude::{GroupId, MlsGroup, tls_codec::Serialize as _};

    fn database() -> Connection {
        let c = Connection::open_in_memory().unwrap();
        c.execute_batch("PRAGMA foreign_keys=ON;").unwrap();
        c.execute_batch(include_str!("../storage/schema.sql"))
            .unwrap();
        c
    }
    fn rows(c: &Connection) -> Vec<(Vec<u8>, Vec<u8>)> {
        c.prepare("SELECT key,value FROM mls_kv ORDER BY key")
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap()
    }
    fn count(c: &Connection, sql: &str) -> i64 {
        c.query_row(sql, [], |r| r.get(0)).unwrap()
    }
    fn account() -> LocalAccount {
        let keys = derive_account(&Secret32::from([2; 32])).unwrap();
        local_account(keys, PublishIntent::LocalCreate, 1).unwrap()
    }

    /// M7 spec 5.2: a `PushHandle` sealed by another device of this account is taken like any
    /// frame (processed, in the device log, acknowledged) but is no peer handle; one from the
    /// other account goes into `push_peer` under the leaf that sealed it.
    #[test]
    fn own_push_handle_is_not_stored_as_peer() {
        let device = |seed: u8| derive_device(Secret32::from([seed; 32])).unwrap();
        let (a1, b1, b2) = (device(1), device(2), device(3));
        let (a_peer, b_peer) = (PeerId([1; 32]), PeerId([2; 32]));
        let conversation = conversation_id(b_peer, a_peer).unwrap();
        let party = |peer: PeerId, device: &crate::account::DeviceKeys, c: &Connection| {
            (
                MlsProvider::new(KvStore::load(c, conversation.0).unwrap()),
                mls_signer(device),
                MlsCredential::issue(peer, device),
            )
        };
        let any = |_: &[u8], _: &[u8]| -> R<()> { Ok(()) };
        let (a_connection, mut b1_connection, b2_connection) = (database(), database(), database());
        let a = party(a_peer, &a1, &a_connection);
        let b = party(b_peer, &b1, &b1_connection);
        let b_other = party(b_peer, &b2, &b2_connection);
        let key_packages = [&b, &b_other]
            .map(|(p, signer, credential)| group::new_key_package(p, signer, credential).unwrap());
        let created =
            group::create_group(&a.0, &a.1, &a.2, conversation, &key_packages, &any).unwrap();
        let joined = group::join(&b.0, &created.welcome, &any).unwrap();
        group::join(&b_other.0, &created.welcome, &any).unwrap();
        {
            let tx = b1_connection.transaction().unwrap();
            tx.execute(
                "INSERT INTO conversation VALUES(?1,?2,0,?3,0,0,1)",
                params![
                    conversation.0.as_slice(),
                    a_peer.0.as_slice(),
                    [0u8; 32].as_slice()
                ],
            )
            .unwrap();
            b.0.storage().flush(&tx, conversation.0).unwrap();
            tx.execute(
                "INSERT INTO mls_conversation(conversation,group_id,first_commit_hash,epoch,own_commit_unacked,rejoin_count,rejoin_after_ms,peer_mls) VALUES(?1,?2,?3,?4,0,0,0,1)",
                params![
                    conversation.0.as_slice(),
                    joined.group_id,
                    created.first_commit_hash.as_slice(),
                    joined.epoch as i64
                ],
            )
            .unwrap();
            tx.commit().unwrap();
        }
        let identity = Identity {
            peer: b_peer,
            installation: b1.installation_id(),
        };
        let local = account();
        let open = |c: &mut Connection, from: OpenFrom, ciphertext: Vec<u8>| {
            open_app(
                c,
                identity,
                &local,
                &from,
                conversation,
                ciphertext,
                7,
                NO_FAULT,
            )
            .unwrap()
        };
        let handle = vec![0x42; 100];

        // From B2, a device of this account.
        let message =
            crate::mls::payload::push_handle_message(b2.installation_id(), 1, handle.clone());
        let ciphertext = group::seal(&b_other.0, &b_other.1, &created.group_id, &message).unwrap();
        let hash: [u8; 32] = Sha256::digest(&ciphertext).into();
        let own = OpenFrom {
            peer: b_peer,
            transport: Some(b2.installation_id()),
            allowed: vec![b1.installation_id(), b2.installation_id()],
            pull: None,
            queue_url: None,
            delivered_receipt: false,
        };
        let reply = open(&mut b1_connection, own, ciphertext);
        assert!(matches!(
            reply,
            MessageDbReply::Opened(MlsReply::Ack { ct_hash }) if ct_hash == hash
        ));
        assert_eq!(count(&b1_connection, "SELECT count(*) FROM push_peer"), 0);
        assert_eq!(count(&b1_connection, "SELECT count(*) FROM message"), 0);
        assert_eq!(
            count(
                &b1_connection,
                "SELECT count(*) FROM processed_ct WHERE codec=2"
            ),
            1
        );
        assert_eq!(
            count(&b1_connection, "SELECT count(*) FROM mailbox_store"),
            1
        );

        // From A1, the other account: kept for A1's leaf.
        let message =
            crate::mls::payload::push_handle_message(a1.installation_id(), 1, handle.clone());
        let ciphertext = group::seal(&a.0, &a.1, &created.group_id, &message).unwrap();
        let hash: [u8; 32] = Sha256::digest(&ciphertext).into();
        let peer = OpenFrom {
            peer: a_peer,
            transport: Some(a1.installation_id()),
            allowed: vec![a1.installation_id()],
            pull: None,
            queue_url: None,
            delivered_receipt: false,
        };
        let reply = open(&mut b1_connection, peer, ciphertext);
        assert!(matches!(
            reply,
            MessageDbReply::OpenedPushHandle {
                reply: MlsReply::Ack { ct_hash },
                conversation: c,
                installation,
            } if ct_hash == hash && c == conversation && installation == a1.installation_id()
        ));
        let stored: (Vec<u8>, Vec<u8>, Option<Vec<u8>>, i64, i64) = b1_connection
            .query_row(
                "SELECT conversation,installation,handle,sent_at_ms,received_at_ms FROM push_peer",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
            )
            .unwrap();
        assert_eq!(
            stored,
            (
                conversation.0.to_vec(),
                a1.installation_id().0.to_vec(),
                Some(handle),
                1,
                7
            )
        );
        assert_eq!(count(&b1_connection, "SELECT count(*) FROM message"), 0);
        assert_eq!(
            count(&b1_connection, "SELECT count(*) FROM mailbox_store"),
            2
        );
    }

    /// An authenticated application message whose plaintext is not a `ChatMessage` (Ruling 8):
    /// nothing is stored, but the ratchet moved and the sender is told it arrived, and a repeat
    /// is recognised before it can fail as a replay.
    #[test]
    fn undecodable_plaintext_advances_the_ratchet_and_is_acknowledged() {
        let (a_device, b_device) = (
            derive_device(Secret32::from([1; 32])).unwrap(),
            derive_device(Secret32::from([2; 32])).unwrap(),
        );
        let (a_peer, b_peer) = (PeerId([1; 32]), PeerId([2; 32]));
        let conversation = conversation_id(b_peer, a_peer).unwrap();
        let (a_signer, a_credential) = (
            mls_signer(&a_device),
            MlsCredential::issue(a_peer, &a_device),
        );
        let (b_signer, b_credential) = (
            mls_signer(&b_device),
            MlsCredential::issue(b_peer, &b_device),
        );
        let any = |_: &[u8], _: &[u8]| -> R<()> { Ok(()) };

        let a_connection = database();
        let mut b_connection = database();
        let a = MlsProvider::new(KvStore::load(&a_connection, conversation.0).unwrap());
        let b = MlsProvider::new(KvStore::load(&b_connection, conversation.0).unwrap());
        let key_package = group::new_key_package(&b, &b_signer, &b_credential).unwrap();
        let created = group::create_group(
            &a,
            &a_signer,
            &a_credential,
            conversation,
            &[key_package],
            &any,
        )
        .unwrap();
        let joined = group::join(&b, &created.welcome, &any).unwrap();
        {
            let tx = b_connection.transaction().unwrap();
            tx.execute(
                "INSERT INTO conversation VALUES(?1,?2,0,?3,0,0,1)",
                params![
                    conversation.0.as_slice(),
                    a_peer.0.as_slice(),
                    [0u8; 32].as_slice()
                ],
            )
            .unwrap();
            b.storage().flush(&tx, conversation.0).unwrap();
            tx.execute(
                "INSERT INTO mls_conversation(conversation,group_id,first_commit_hash,epoch,own_commit_unacked,rejoin_count,rejoin_after_ms,peer_mls) VALUES(?1,?2,?3,?4,0,0,0,1)",
                params![
                    conversation.0.as_slice(),
                    joined.group_id,
                    created.first_commit_hash.as_slice(),
                    joined.epoch as i64
                ],
            )
            .unwrap();
            tx.commit().unwrap();
        }

        let mut group = MlsGroup::load(a.storage(), &GroupId::from_slice(&created.group_id))
            .unwrap()
            .unwrap();
        let ciphertext = group
            .create_message(&a, &a_signer, b"this is not a chat message")
            .unwrap()
            .tls_serialize_detached()
            .unwrap();
        let before = rows(&b_connection);
        let identity = Identity {
            peer: b_peer,
            installation: b_device.installation_id(),
        };
        let local = account();
        let open = |c: &mut Connection, ciphertext: &[u8]| {
            open_app(
                c,
                identity,
                &local,
                &OpenFrom {
                    peer: a_peer,
                    transport: Some(a_device.installation_id()),
                    allowed: vec![a_device.installation_id()],
                    pull: None,
                    queue_url: None,
                    delivered_receipt: false,
                },
                conversation,
                ciphertext.to_vec(),
                5,
                NO_FAULT,
            )
            .unwrap()
        };

        let reply = open(&mut b_connection, &ciphertext);
        assert!(matches!(
            reply,
            MessageDbReply::Opened(MlsReply::Ack { .. })
        ));
        assert_eq!(count(&b_connection, "SELECT count(*) FROM message"), 0);
        assert_eq!(
            count(
                &b_connection,
                "SELECT count(*) FROM processed_ct WHERE codec=2"
            ),
            1
        );
        let after = rows(&b_connection);
        assert_ne!(after, before, "the ratchet must have moved");

        let reply = open(&mut b_connection, &ciphertext);
        assert!(matches!(
            reply,
            MessageDbReply::Opened(MlsReply::Ack { .. })
        ));
        assert_eq!(rows(&b_connection), after);

        // A content that a later app sends is `Custom` here, as an invite is for an M8 app
        // (`payload`): nothing is shown, and the conversation goes on.
        let meta = "INSERT INTO storage_meta VALUES(1,10,zeroblob(16),X'',NULL,1,0)";
        b_connection.execute_batch(meta).unwrap();
        let mut message = |id: u8, content: Content| {
            let message = ChatMessage {
                msg_id: MessageId([id; 16]),
                lamport: u64::from(id),
                prev_hash: [0; 32],
                sent_at_ms: 1,
                content,
            };
            let sealed = group::seal(&a, &a_signer, &created.group_id, &message).unwrap();
            open(&mut b_connection, &sealed)
        };
        let custom = Content::Custom {
            kind: 99,
            data: vec![1; 300],
        };
        let reply = message(1, custom);
        assert!(matches!(
            reply,
            MessageDbReply::Opened(MlsReply::Ack { .. })
        ));
        message(2, Content::Text {
            body: "hello".into(),
        });
        assert_eq!(count(&b_connection, "SELECT count(*) FROM message"), 1);
    }
}
