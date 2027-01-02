//! The device log (spec 5.1, 5.2): every kind 17 frame this device accepted or sent, in the
//! order it processed them, for its other devices to pull. Entries are written inside the
//! transaction that accepted or sealed the frame, so a rolled-back message leaves no entry and a
//! committed one always has its entry.
//!
//! Each other own device has a cursor here (`mailbox_cursor`: the first seq it has not taken)
//! and this device keeps how far it took each of theirs (`mailbox_pull`). Entries every cursor
//! has passed, and entries older than `MAILBOX_RETENTION_MS`, are pruned.
//!
//! As a mailbox (spec 7), this device also keeps the ciphertexts its other devices handed over
//! (`mailbox_handoff`) with their retry state; how each attempt ended goes into the log as a
//! note for the device that handed it over.
//!
//! The mailbox role itself (`mailbox_local`: set on this device; `mailbox_device`: what my other
//! devices announced, and when this device last saw each; `mailbox_uptime`: this device's up
//! periods while it is a mailbox) is kept here too (spec 8.4), with the M8 queue setting and
//! this device's qualification (`queue_local`, M8 spec 5).
use super::mls_group::{group_members, group_row, sql};
use super::mls_store::{Fault, finish, store_plain};
use super::scheduler::retry_delay_capped;
use super::store::{
    Identity, MessageDbReply, bytes, conversation_id, integer, invalid, touch, uint,
};
use super::types::{ConversationId, MessageId, MessageKey};
use crate::CoreError;
use crate::account::{InstallationId, PeerId, contacts::Contact};
use crate::mailbox::{
    MAILBOX_MAX_DELAY_MS, MAILBOX_RETENTION_MS, PAGE_MAX_ENTRIES, UPTIME_GAP_MS, UPTIME_WINDOW_MS,
    verdict::{MailboxFact, QueueMode},
    wire::{
        EntryBody, HandoffEntry, LogEntry, MAX_ENTRY_BODY, PlainRecord, decode_note, note_body,
        page,
    },
};
use crate::mls::{membership, wire::MlsFrame};
use rusqlite::{Connection, OptionalExtension, Transaction, params};
use sha2::{Digest, Sha256};

type R<T> = Result<T, CoreError>;

/// `mailbox_store.kind`.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum EntryKind {
    /// A kind 17 frame inner body.
    Frame = 1,
    Delivered = 2,
    HandoffStop = 3,
    HandoffWithdraw = 4,
}

pub(crate) struct NewEntry<'a> {
    pub conversation: ConversationId,
    pub sender_peer: PeerId,
    /// The device that originally sent it (its MLS leaf), not the session it came over.
    pub sender_install: InstallationId,
    pub kind: EntryKind,
    /// The message of an App Text, or the one a note is about.
    pub msg_id: Option<MessageId>,
    pub body: &'a [u8],
    pub now: u64,
}

/// Ruling 35: text `key` of the other account, stored just now from `holder`'s log, waits to be
/// notified with the end of that pull. Written in the transaction that stores it, so a device
/// that dies first still notifies it (`take_notify`, after it starts again).
pub(super) fn mark_notify(tx: &Transaction, key: MessageKey, holder: InstallationId) -> R<()> {
    tx.execute(
        "INSERT OR IGNORE INTO mailbox_notify VALUES(?1,?2,?3,?4,?5)",
        params![
            key.conversation.0.as_slice(),
            key.sender.0.as_slice(),
            key.installation.0.as_slice(),
            key.id.0.as_slice(),
            holder.0.as_slice()
        ],
    )
    .map_err(sql)?;
    Ok(())
}

/// Whether the message of row `n` of `mailbox_notify` is here. Without it the row does not wait to be
/// notified, but for a contact (`wait_for_contact`).
const HERE: &str = "EXISTS(SELECT 1 FROM message m WHERE m.conversation=n.conversation AND m.sender_peer=n.sender_peer AND m.sender_install=n.sender_install AND m.msg_id=n.msg_id)";

/// Text `key`, which `holder`'s log has and this device not, waits for its conversation's other
/// account to become a contact here: a `mailbox_notify` row without its message. The last holder
/// that had it is the one to ask.
fn wait_for_contact(tx: &Transaction, key: MessageKey, holder: InstallationId) -> R<()> {
    if held_text(tx, key)?.is_some() {
        return Ok(());
    }
    tx.execute(
        "INSERT INTO mailbox_notify VALUES(?1,?2,?3,?4,?5) ON CONFLICT DO UPDATE SET holder=excluded.holder",
        params![
            key.conversation.0.as_slice(),
            key.sender.0.as_slice(),
            key.installation.0.as_slice(),
            key.id.0.as_slice(),
            holder.0.as_slice()
        ],
    )
    .map_err(sql)?;
    Ok(())
}

/// Text `key` does not wait for its contact any more (`wait_for_contact`).
pub(super) fn stop_waiting(tx: &Transaction, key: MessageKey) -> R<()> {
    tx.execute(
        &format!("DELETE FROM mailbox_notify AS n WHERE conversation=?1 AND sender_peer=?2 AND sender_install=?3 AND msg_id=?4 AND NOT {HERE}"),
        params![
            key.conversation.0.as_slice(),
            key.sender.0.as_slice(),
            key.installation.0.as_slice(),
            key.id.0.as_slice()
        ],
    )
    .map_err(sql)?;
    Ok(())
}

/// The first `PAGE_MAX_ENTRIES` texts of `holder`'s log that waited for a contact who is here now.
fn met(
    c: &Connection,
    identity: Identity,
    contacts: &[Contact],
    holder: InstallationId,
) -> R<Vec<MessageKey>> {
    let mut q = c
        .prepare(&format!("SELECT conversation,sender_peer,sender_install,msg_id FROM mailbox_notify n WHERE holder=?1 AND NOT {HERE} ORDER BY rowid"))
        .map_err(sql)?;
    let mut waiting: Vec<MessageKey> = q
        .query_map(params![holder.0.as_slice()], |r| {
            Ok(MessageKey {
                conversation: ConversationId(bytes(r, 0)?),
                sender: PeerId(bytes(r, 1)?),
                installation: InstallationId(bytes(r, 2)?),
                id: MessageId(bytes(r, 3)?),
            })
        })
        .map_err(sql)?
        .collect::<Result<_, _>>()
        .map_err(sql)?;
    if !waiting.is_empty() {
        let met: std::collections::BTreeSet<ConversationId> = contacts
            .iter()
            .filter_map(|contact| conversation_id(identity.peer, contact.peer).ok())
            .collect();
        waiting.retain(|key| met.contains(&key.conversation));
        waiting.truncate(PAGE_MAX_ENTRIES);
    }
    Ok(waiting)
}

/// The marked texts of `holder`'s pulls (`None`: of every holder but `running`'s), unmarked;
/// returns the notification for them (those still unread, per conversation) and for `read`.
fn take_notify(
    tx: &Transaction,
    contacts: &[Contact],
    holder: Option<InstallationId>,
    running: &[InstallationId],
    read: &[ConversationId],
) -> R<Vec<crate::event::NotifyItem>> {
    let mut q = tx
        .prepare(&format!("SELECT conversation,sender_peer,sender_install,msg_id,holder FROM mailbox_notify n WHERE {HERE}"))
        .map_err(sql)?;
    let marked: Vec<(MessageKey, InstallationId)> = q
        .query_map([], |r| {
            Ok((
                MessageKey {
                    conversation: ConversationId(bytes::<32>(r, 0)?),
                    sender: PeerId(bytes::<32>(r, 1)?),
                    installation: InstallationId(bytes::<32>(r, 2)?),
                    id: MessageId(bytes::<16>(r, 3)?),
                },
                InstallationId(bytes::<32>(r, 4)?),
            ))
        })
        .map_err(sql)?
        .collect::<Result<_, _>>()
        .map_err(sql)?;
    drop(q);
    let keys: Vec<MessageKey> = marked
        .into_iter()
        .filter(|(_, from)| holder.map_or(!running.contains(from), |h| h == *from))
        .map(|(key, _)| key)
        .collect();
    for key in &keys {
        tx.execute(
            "DELETE FROM mailbox_notify WHERE conversation=?1 AND sender_peer=?2 AND sender_install=?3 AND msg_id=?4",
            params![
                key.conversation.0.as_slice(),
                key.sender.0.as_slice(),
                key.installation.0.as_slice(),
                key.id.0.as_slice()
            ],
        )
        .map_err(sql)?;
    }
    super::store::notify_items(tx, contacts, &keys, read)
}

/// Appends one entry; `None` when the same body is already logged, or when it is too large to
/// travel in one `SyncResp` page (`MAX_ENTRY_BODY`), which kind 17 frames never are.
pub(crate) fn record(tx: &Transaction, entry: &NewEntry) -> R<Option<u64>> {
    if entry.body.len() > MAX_ENTRY_BODY {
        return Ok(None);
    }
    let hash: [u8; 32] = Sha256::digest(entry.body).into();
    let added = tx
        .execute(
            "INSERT INTO mailbox_store(conversation,sender_peer,sender_install,kind,msg_id,hash,body,recorded_at_ms) VALUES(?1,?2,?3,?4,?5,?6,?7,?8) ON CONFLICT(hash) DO NOTHING",
            params![
                entry.conversation.0.as_slice(),
                entry.sender_peer.0.as_slice(),
                entry.sender_install.0.as_slice(),
                entry.kind as i64,
                entry.msg_id.as_ref().map(|id| id.0.as_slice()),
                hash.as_slice(),
                entry.body,
                integer(entry.now)?
            ],
        )
        .map_err(sql)?;
    Ok((added > 0).then(|| tx.last_insert_rowid() as u64))
}

/// Logs a kind 17 frame (its inner body) that this device accepted or sent.
pub(super) fn record_frame(
    tx: &Transaction,
    sender_peer: PeerId,
    sender_install: InstallationId,
    msg_id: Option<MessageId>,
    frame: &MlsFrame,
    now: u64,
) -> R<Option<u64>> {
    let conversation = match frame {
        MlsFrame::App { conversation, .. }
        | MlsFrame::Commit { conversation, .. }
        | MlsFrame::Welcome { conversation, .. } => *conversation,
        _ => return Err(invalid()),
    };
    record(
        tx,
        &NewEntry {
            conversation,
            sender_peer,
            sender_install,
            kind: EntryKind::Frame,
            msg_id,
            body: &frame.inner(),
            now,
        },
    )
}

/// Logs a note (`Delivered`, `HandoffStop`, `HandoffWithdraw`) about message `msg_id` that
/// `sender_install` of `sender_peer` sent.
pub(super) fn record_note(
    tx: &Transaction,
    conversation: ConversationId,
    sender_peer: PeerId,
    sender_install: InstallationId,
    body: &EntryBody,
    now: u64,
) -> R<Option<u64>> {
    let (kind, msg_id) = match body {
        EntryBody::Delivered { msg_id, .. } => (EntryKind::Delivered, *msg_id),
        EntryBody::HandoffStop { msg_id, .. } => (EntryKind::HandoffStop, *msg_id),
        EntryBody::HandoffWithdraw { msg_id } => (EntryKind::HandoffWithdraw, *msg_id),
        EntryBody::Frame(_) => return Err(invalid()),
    };
    let bytes = note_body(body).ok_or_else(invalid)?;
    record(
        tx,
        &NewEntry {
            conversation,
            sender_peer,
            sender_install,
            kind,
            msg_id: Some(msg_id),
            body: &bytes,
            now,
        },
    )
}

/// Log, cursor and retention operations, each one SQL transaction.
pub(crate) enum MailboxDbOp {
    /// The page another own device `puller` asked for with `SyncReq { since_seq }`. A device
    /// with no cursor yet starts at the head (Ruling 4); the caller has checked that it is one
    /// of this account's devices and not revoked.
    Page {
        puller: InstallationId,
        since_seq: u64,
        now: u64,
    },
    /// This device processed `holder`'s log up to `next_seq` (exclusive).
    Pulled {
        holder: InstallationId,
        next_seq: u64,
    },
    /// Where the next pull from the holder starts.
    PullFrom(InstallationId),
    /// The account's other devices that read the log: those in its list, and one that is approved and
    /// not in the list yet (`log_readers`). New ones get a cursor at the head, the others lose everything
    /// kept for them; then the log is pruned.
    Devices {
        others: Vec<InstallationId>,
        now: u64,
    },
    /// Drops what every cursor passed and what is older than the retention (now).
    Prune(u64),
    /// A note pulled from another own device's log, applied (and logged here) at `now`. `own`:
    /// this account's current devices, whose queued `QueueRef` frames a peer's delivery leaves.
    ApplyNote {
        entry: LogEntry,
        own: Vec<InstallationId>,
        now: u64,
    },
    /// The plaintext record of entry `seq` of this device's log, for another own device that
    /// could not open it (spec 6.3; the caller checked the device): only an App Text entry
    /// whose message is still here has one.
    Plain { seq: u64 },
    /// `wait_for_contact`.
    Wait {
        key: MessageKey,
        holder: InstallationId,
    },
    /// `stop_waiting`.
    StopWaiting(MessageKey),
    /// `met`, of this holder.
    Met(InstallationId),
    /// This text, for another own device that asks for it by its key.
    Text(MessageKey),
    /// A plaintext record another own device handed over for an entry of its log this device
    /// could not open, whose ciphertext hashes to `ct_hash`; `peer` is the conversation's other
    /// account. Stored like an opened text (with its `processed_ct` row), without log entry or
    /// receipt; a text of the other account is marked for the notification of the pull from
    /// `holder` (Ruling 35). `seen`: it was read there.
    StorePlain {
        record: Box<PlainRecord>,
        peer: PeerId,
        ct_hash: [u8; 32],
        seen: bool,
        holder: InstallationId,
        now: u64,
    },
    /// Ruling 35: the texts pulls stored and marked for notification (those from `holder`'s
    /// log; with `None`, those of every holder but `running`'s), taken in one transaction: the
    /// marks go, and the reply is what to notify of them (`notify_items`, with the conversations
    /// of `read` found read on another own device).
    TakeNotify {
        holder: Option<InstallationId>,
        running: Vec<InstallationId>,
        read: Vec<ConversationId>,
    },
    /// This account's devices recorded as mailboxes (`mailbox_device.mailbox = 1`), the only
    /// ones unsent ciphertexts are handed to (spec 7, Ruling 12).
    Mailboxes,
    /// The conversations where this device has messages in the outbox, to be sealed
    /// (`SealPending`) before a handoff.
    Unsent,
    /// The sealed ciphertexts (codec 2) of this device's messages that are not delivered,
    /// cancelled, failed or waiting for the peer's update, in send order (spec 7).
    HandoffRows,
    /// Ciphertexts own device `origin` handed over, each due at `now`; none while this device is
    /// not a mailbox (`Disabled`). Another ciphertext of a
    /// message already here replaces the one kept (its attempts start over); the same one again
    /// changes nothing. Not taken (Ruling 27): entries whose conversation is not this account's
    /// with `peer`, and messages already settled here — withdrawn (cancelled by the origin),
    /// or delivered or read (this device's copy, or a status kept for a copy not here yet).
    TakeHandoff {
        origin: InstallationId,
        entries: Vec<HandoffEntry>,
        now: u64,
    },
    /// Handed-off ciphertexts due at `now` (at most `HANDOFF_DUE_MAX`).
    HandoffDue(u64),
    /// A session with `peer` is ready: its handed-off ciphertexts are due at `now`.
    HandoffWake { peer: PeerId, now: u64 },
    /// Those of `devices` that are out of the group for which `origin` sealed what it handed over for
    /// message `msg_id`. None of them if this device does not have the group as new as that.
    HandoffOut {
        origin: InstallationId,
        conversation: ConversationId,
        msg_id: MessageId,
        devices: Vec<InstallationId>,
    },
    /// How the attempt of the ciphertext hashing to `ct_hash` that `origin` handed over for
    /// message `msg_id` ended; `now` is scheduler time, `wall` the time notes carry.
    HandoffResult {
        origin: InstallationId,
        conversation: ConversationId,
        msg_id: MessageId,
        ct_hash: [u8; 32],
        outcome: HandoffOutcome,
        now: u64,
        wall: u64,
    },
    /// This device's mailbox setting and its uptime over the 7 days before `now` (wall time).
    Local { now: u64 },
    /// Sets (or clears) this device's mailbox role.
    SetEnabled(bool),
    /// The first-link screen (spec 8.1) was shown.
    FirstLinkShown,
    /// Own device `installation` announced at `at` whether it is a mailbox, its own-device
    /// push handle (M7 spec 5.2; `None`: it has none) and whether it qualifies (M8 spec 5.2); it
    /// was seen then. `Fact` is what was recorded of it before (`None`: nothing).
    Announced {
        installation: InstallationId,
        mailbox: bool,
        handle: Option<Vec<u8>>,
        qualified: bool,
        at: u64,
    },
    /// Own device `installation` was seen at `at` (an authenticated session, M8 spec 5.1 rule
    /// 3). Only a recorded device is written. `Fact` is what was recorded of it before.
    Seen {
        installation: InstallationId,
        at: u64,
    },
    /// What the verdict is worked out from at `now` (wall time): `Queue`. On the hourly run
    /// (`hourly`: my devices with a ready session), first, in the same transaction, a last-seen
    /// time ahead of `now` becomes `now` (the wall clock went back: a mailbox that goes dark
    /// then still drops out 24 hours later), and those devices are seen now (spec 5.1 rule 3:
    /// a session that stays open is a sighting).
    QueueFacts {
        now: u64,
        hourly: Option<Vec<InstallationId>>,
    },
    /// The verdict was worked out at `at` (wall time), with this device's qualification when
    /// that was worked out again (`None`: kept). `Count(1)` when the qualification was written.
    Judged { qualified: Option<bool>, at: u64 },
    /// Sets the server queue setting (M8 spec 5.3).
    SetQueueMode(QueueMode),
    ServiceSettings,
    SetServiceSettings(ServiceSettings),
    /// e2e m8: this device's uptime records become `permille` of the 7-day window up, the
    /// earliest one starting `recorded_ms` before `now` (wall time). Refused when that does not
    /// fit (more up than recorded).
    #[cfg(all(feature = "test-hooks", debug_assertions))]
    SeedUptime {
        permille: u32,
        recorded_ms: u64,
        now: u64,
    },
    /// This device is up as a mailbox at `now` (wall time): the last period goes on if it ended
    /// at most `UPTIME_GAP_MS` before, otherwise a new one starts; periods that ended more than
    /// `UPTIME_WINDOW_MS` before are dropped.
    Uptime { now: u64 },
}
impl MailboxDbOp {
    pub(crate) fn writes(&self) -> bool {
        !matches!(
            self,
            Self::PullFrom(_)
                | Self::Plain { .. }
                | Self::Met(_)
                | Self::Text(_)
                | Self::Mailboxes
                | Self::Unsent
                | Self::HandoffRows
                | Self::HandoffDue(_)
                | Self::HandoffOut { .. }
                | Self::Local { .. }
                | Self::QueueFacts { hourly: None, .. }
                | Self::ServiceSettings
        )
    }
}

/// How one attempt of a handed-off ciphertext ended.
pub(crate) enum HandoffOutcome {
    /// The recipient `receiver` stored it: the row goes, and a `Delivered` note tells the origin.
    Acked { receiver: InstallationId },
    /// The recipient has the group and could not open it: it is not tried again, and a
    /// `HandoffStop` note tells the origin, which alone re-encrypts.
    Stop { class: u8, epoch: u64 },
    /// No answer, `Busy`, no session, or not in the group yet: tried again after the back-off
    /// (capped at 30 s).
    Retry,
    /// Not in the group, or without this contact, after many tries: a message is tried again as
    /// before, and anything else after `REFUSED_RETRY_MS`. That is a push handle or queue address, or a
    /// text whose message did not come from the origin's log yet. This device cannot tell which.
    Refused,
}

/// How long a ciphertext waits that a device without its group or this contact refused many times, while
/// its message is not here. It ends with the row, which is pruned.
const REFUSED_RETRY_MS: u64 = 3_600_000;
/// Most handed-off ciphertexts one `HandoffDue` returns.
pub(crate) const HANDOFF_DUE_MAX: usize = 32;
/// `mailbox_handoff.next_retry_at_ms` of a ciphertext the recipient could not open: never due
/// again, kept so the same ciphertext handed over again is not tried again (until the origin
/// hands over a new one, or the row is pruned).
pub(super) const STOPPED: i64 = i64::MAX;

pub struct MailboxPage {
    /// In `seq` order, as many as one `SyncResp` carries.
    pub entries: Vec<LogEntry>,
    /// Last entry's seq + 1, or (no entries) where the request was moved up to.
    pub next_seq: u64,
    pub more: bool,
}

/// A text this device has, as another own device needs it to store it.
pub(crate) struct HeldText {
    pub record: PlainRecord,
    pub payload_hash: [u8; 32],
    /// It is read here, and this device shares what is read.
    pub seen: bool,
}

pub(crate) enum MailboxDbReply {
    Page(MailboxPage),
    Since(u64),
    /// Log entries pruned.
    Count(u64),
    Plain(Option<PlainRecord>),
    Met(Vec<MessageKey>),
    Text(Option<HeldText>),
    /// The handed-over text was stored just now (false: already here, or not taken).
    Stored(bool),
    Installations(Vec<InstallationId>),
    Conversations(Vec<ConversationId>),
    Handoff(Vec<HandoffEntry>),
    /// Due handed-off ciphertexts with the device that handed each over, and when the next of
    /// the others is due (`None`: none is).
    HandoffDue {
        jobs: Vec<(InstallationId, HandoffEntry)>,
        next: Option<u64>,
    },
    /// `mailbox_local` and the uptime over the 7-day window, per mille of it.
    Local {
        enabled: bool,
        first_link_shown: bool,
        uptime_7d_permille: u32,
    },
    /// This device is not a mailbox: the handoff was not taken.
    Disabled,
    /// What was recorded of one of my devices before a write (`None`: nothing).
    Fact(Option<MailboxFact>),
    Queue(QueueFacts),
    ServiceSettings(ServiceSettings),
    Notify(Vec<crate::event::NotifyItem>),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ServiceSettings {
    pub record_relay: bool,
    pub connection_relay: bool,
    pub push_send: bool,
    pub share_read: bool,
}

impl Default for ServiceSettings {
    fn default() -> Self {
        Self {
            record_relay: true,
            connection_relay: true,
            push_send: true,
            share_read: false,
        }
    }
}

/// What a device works the verdict out from (M8 spec 5.1), read in one go.
pub(crate) struct QueueFacts {
    pub mode: QueueMode,
    /// This device is set as a mailbox.
    pub enabled: bool,
    /// This device's qualification as last worked out (`queue_local.qualified`).
    pub qualified: bool,
    pub uptime_7d_permille: u32,
    /// From the start of the earliest uptime record to now (0: none). Periods are recorded
    /// only while the role is on, so this is time recorded since the role was on.
    pub recorded_ms: u64,
    /// What my other devices announced, by installation.
    pub devices: Vec<MailboxFact>,
}

pub(super) fn mailbox_op(
    c: &mut Connection,
    identity: Identity,
    contacts: &[Contact],
    op: MailboxDbOp,
    fault: Fault,
) -> R<MessageDbReply> {
    let reply = match op {
        MailboxDbOp::Page {
            puller,
            since_seq,
            now,
        } => {
            let tx = c.transaction().map_err(sql)?;
            let page = serve_page(&tx, puller, since_seq, now)?;
            finish(tx, fault)?;
            MailboxDbReply::Page(page)
        }
        MailboxDbOp::Pulled { holder, next_seq } => {
            let tx = c.transaction().map_err(sql)?;
            tx.execute(
                "INSERT INTO mailbox_pull VALUES(?1,?2) ON CONFLICT(installation) DO UPDATE SET since_seq=max(since_seq,excluded.since_seq)",
                params![holder.0.as_slice(), integer(next_seq)?],
            )
            .map_err(sql)?;
            let since = pulled_since(&tx, holder)?;
            finish(tx, fault)?;
            MailboxDbReply::Since(since)
        }
        MailboxDbOp::PullFrom(holder) => MailboxDbReply::Since(pulled_since(c, holder)?),
        MailboxDbOp::Devices { others, now } => {
            // This device never pulls from itself.
            let others: Vec<InstallationId> = others
                .into_iter()
                .filter(|i| *i != identity.installation)
                .collect();
            let tx = c.transaction().map_err(sql)?;
            let head = high_water(&tx)? + 1;
            for device in &others {
                tx.execute(
                    "INSERT INTO mailbox_cursor VALUES(?1,?2) ON CONFLICT(installation) DO NOTHING",
                    params![device.0.as_slice(), integer(head)?],
                )
                .map_err(sql)?;
                tx.execute(
                    "INSERT INTO mailbox_pull VALUES(?1,0) ON CONFLICT(installation) DO NOTHING",
                    params![device.0.as_slice()],
                )
                .map_err(sql)?;
            }
            let known: Vec<[u8; 32]> = {
                let mut q = tx
                    .prepare("SELECT installation FROM mailbox_cursor UNION SELECT installation FROM mailbox_pull UNION SELECT installation FROM mailbox_device UNION SELECT origin_install FROM mailbox_handoff UNION SELECT installation FROM history_give UNION SELECT installation FROM history_take")
                    .map_err(sql)?;
                q.query_map([], |r| bytes::<32>(r, 0))
                    .map_err(sql)?
                    .collect::<Result<_, _>>()
                    .map_err(sql)?
            };
            for revoked in known
                .iter()
                .filter(|i| !others.contains(&InstallationId(**i)))
            {
                for statement in [
                    "DELETE FROM mailbox_cursor WHERE installation=?1",
                    "DELETE FROM mailbox_pull WHERE installation=?1",
                    "DELETE FROM mailbox_device WHERE installation=?1",
                    "DELETE FROM mailbox_handoff WHERE origin_install=?1",
                    &format!("DELETE FROM mailbox_notify AS n WHERE holder=?1 AND NOT {HERE}"),
                    "DELETE FROM history_give WHERE installation=?1",
                    "DELETE FROM history_skip WHERE installation=?1",
                    "DELETE FROM history_take WHERE installation=?1",
                    "DELETE FROM history_head WHERE installation=?1",
                    "DELETE FROM history_start WHERE from_install=?1",
                ] {
                    tx.execute(statement, params![revoked.as_slice()])
                        .map_err(sql)?;
                }
            }
            let pruned = prune(&tx, now)?;
            finish(tx, fault)?;
            MailboxDbReply::Count(pruned)
        }
        MailboxDbOp::ApplyNote { entry, own, now } => {
            let tx = c.transaction().map_err(sql)?;
            let changed = apply_note(&tx, identity, &entry, &own, now)?;
            finish(tx, fault)?;
            MailboxDbReply::Count(changed)
        }
        MailboxDbOp::Prune(now) => {
            let tx = c.transaction().map_err(sql)?;
            let pruned = prune(&tx, now)?;
            finish(tx, fault)?;
            MailboxDbReply::Count(pruned)
        }
        MailboxDbOp::Plain { seq } => MailboxDbReply::Plain(plain_record(c, seq)?),
        MailboxDbOp::Wait { key, holder } => {
            let tx = c.transaction().map_err(sql)?;
            wait_for_contact(&tx, key, holder)?;
            finish(tx, fault)?;
            MailboxDbReply::Count(0)
        }
        MailboxDbOp::StopWaiting(key) => {
            let tx = c.transaction().map_err(sql)?;
            stop_waiting(&tx, key)?;
            finish(tx, fault)?;
            MailboxDbReply::Count(0)
        }
        MailboxDbOp::Met(holder) => MailboxDbReply::Met(met(c, identity, contacts, holder)?),
        MailboxDbOp::Text(key) => MailboxDbReply::Text(held_text(c, key)?),
        MailboxDbOp::StorePlain {
            record,
            peer,
            ct_hash,
            seen,
            holder,
            now,
        } => {
            let tx = c.transaction().map_err(sql)?;
            if seen && record.sender_peer != identity.peer {
                // What the `Read` receipt of the other device would leave here.
                tx.execute(
                    "INSERT OR IGNORE INTO mailbox_status_ahead VALUES(?1,?2,?3,1,?4)",
                    params![
                        record.conversation.0.as_slice(),
                        record.sender_peer.0.as_slice(),
                        record.msg_id.0.as_slice(),
                        integer(now)?
                    ],
                )
                .map_err(sql)?;
            }
            let stored = store_plain(&tx, identity, &record, peer, &ct_hash, now)?;
            if stored && record.sender_peer != identity.peer {
                let key = MessageKey {
                    conversation: record.conversation,
                    sender: record.sender_peer,
                    installation: record.sender_install,
                    id: record.msg_id,
                };
                mark_notify(&tx, key, holder)?;
            }
            finish(tx, fault)?;
            MailboxDbReply::Stored(stored)
        }
        MailboxDbOp::TakeNotify {
            holder,
            running,
            read,
        } => {
            let tx = c.transaction().map_err(sql)?;
            let items = take_notify(&tx, contacts, holder, &running, &read)?;
            finish(tx, fault)?;
            MailboxDbReply::Notify(items)
        }
        MailboxDbOp::Mailboxes => MailboxDbReply::Installations(
            column(c, "SELECT installation FROM mailbox_device WHERE mailbox=1 ORDER BY installation", [])?
                .into_iter()
                .map(InstallationId)
                .collect(),
        ),
        MailboxDbOp::Unsent => MailboxDbReply::Conversations(
            column(
                c,
                "SELECT DISTINCT conversation FROM outbox WHERE sender_peer=?1 AND sender_install=?2 AND codec IN (2,3)",
                params![identity.peer.0.as_slice(), identity.installation.0.as_slice()],
            )?
            .into_iter()
            .map(ConversationId)
            .collect(),
        ),
        MailboxDbOp::HandoffRows => MailboxDbReply::Handoff(handoff_rows(c, identity)?),
        MailboxDbOp::TakeHandoff {
            origin,
            entries,
            now,
        } => {
            let tx = c.transaction().map_err(sql)?;
            if !mailbox_enabled(&tx)? {
                return Ok(MessageDbReply::Mailbox(MailboxDbReply::Disabled));
            }
            let mut taken = 0;
            for entry in entries {
                if conversation_id(identity.peer, entry.peer).ok() != Some(entry.conversation)
                    || settled(&tx, identity, origin, entry.conversation, entry.msg_id)?
                {
                    continue;
                }
                taken += tx
                    .execute(
                        "INSERT INTO mailbox_handoff VALUES(?1,?2,?3,?4,?5,0,?6,?6) ON CONFLICT(origin_install,conversation,msg_id) DO UPDATE SET peer=excluded.peer,ciphertext=excluded.ciphertext,attempts=0,next_retry_at_ms=excluded.next_retry_at_ms,received_at_ms=excluded.received_at_ms WHERE ciphertext<>excluded.ciphertext",
                        params![
                            origin.0.as_slice(),
                            entry.conversation.0.as_slice(),
                            entry.msg_id.0.as_slice(),
                            entry.peer.0.as_slice(),
                            entry.ciphertext,
                            integer(now)?
                        ],
                    )
                    .map_err(sql)? as u64;
            }
            finish(tx, fault)?;
            MailboxDbReply::Count(taken)
        }
        MailboxDbOp::HandoffDue(now) => handoff_due(c, now)?,
        MailboxDbOp::HandoffWake { peer, now } => {
            let tx = c.transaction().map_err(sql)?;
            let woken = tx
                .execute(
                    "UPDATE mailbox_handoff SET next_retry_at_ms=?2 WHERE peer=?1 AND next_retry_at_ms>?2 AND next_retry_at_ms<?3",
                    params![peer.0.as_slice(), integer(now)?, STOPPED],
                )
                .map_err(sql)?;
            finish(tx, fault)?;
            MailboxDbReply::Count(woken as u64)
        }
        MailboxDbOp::HandoffOut {
            origin,
            conversation,
            msg_id,
            devices,
        } => MailboxDbReply::Installations(handoff_out(c, (origin, conversation, msg_id), devices)?),
        MailboxDbOp::HandoffResult {
            origin,
            conversation,
            msg_id,
            ct_hash,
            outcome,
            now,
            wall,
        } => {
            let tx = c.transaction().map_err(sql)?;
            let changed = handoff_result(
                &tx,
                identity,
                (origin, conversation, msg_id),
                ct_hash,
                outcome,
                now,
                wall,
            )?;
            finish(tx, fault)?;
            MailboxDbReply::Count(changed)
        }
        MailboxDbOp::Local { now } => {
            let (enabled, first_link_shown) = c
                .query_row(
                    "SELECT enabled,first_link_shown FROM mailbox_local WHERE singleton=1",
                    [],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .map_err(sql)?;
            MailboxDbReply::Local {
                enabled,
                first_link_shown,
                uptime_7d_permille: uptime_permille(c, now)?,
            }
        }
        MailboxDbOp::SetEnabled(enabled) => {
            let tx = c.transaction().map_err(sql)?;
            tx.execute(
                "UPDATE mailbox_local SET enabled=?1 WHERE singleton=1",
                params![enabled],
            )
            .map_err(sql)?;
            finish(tx, fault)?;
            MailboxDbReply::Count(1)
        }
        MailboxDbOp::FirstLinkShown => {
            let tx = c.transaction().map_err(sql)?;
            tx.execute(
                "UPDATE mailbox_local SET first_link_shown=1 WHERE singleton=1",
                [],
            )
            .map_err(sql)?;
            finish(tx, fault)?;
            MailboxDbReply::Count(1)
        }
        MailboxDbOp::Announced {
            installation,
            mailbox,
            handle,
            qualified,
            at,
        } => {
            let tx = c.transaction().map_err(sql)?;
            let before = device_fact(&tx, installation)?;
            tx.execute(
                "INSERT INTO mailbox_device(installation,mailbox,announced_at_ms,qualified,last_seen_ms) VALUES(?1,?2,?3,?4,?3) ON CONFLICT(installation) DO UPDATE SET mailbox=excluded.mailbox,announced_at_ms=excluded.announced_at_ms,qualified=excluded.qualified,last_seen_ms=excluded.last_seen_ms",
                params![installation.0.as_slice(), mailbox, integer(at)?, qualified],
            )
            .map_err(sql)?;
            super::push_store::store_own_handle(&tx, installation, handle.as_deref())?;
            finish(tx, fault)?;
            MailboxDbReply::Fact(before)
        }
        MailboxDbOp::Seen { installation, at } => {
            let tx = c.transaction().map_err(sql)?;
            let before = device_fact(&tx, installation)?;
            see(&tx, installation, at)?;
            finish(tx, fault)?;
            MailboxDbReply::Fact(before)
        }
        MailboxDbOp::QueueFacts { now, hourly: None } => {
            MailboxDbReply::Queue(queue_facts(c, now)?)
        }
        MailboxDbOp::QueueFacts {
            now,
            hourly: Some(sessions),
        } => {
            let tx = c.transaction().map_err(sql)?;
            mark_seen(&tx, &sessions, now)?;
            let facts = queue_facts(&tx, now)?;
            finish(tx, fault)?;
            MailboxDbReply::Queue(facts)
        }
        MailboxDbOp::Judged { qualified, at } => {
            let tx = c.transaction().map_err(sql)?;
            let changed = match qualified {
                Some(qualified) => set_qualified(&tx, qualified, at)?,
                None => false,
            };
            tx.execute(
                "UPDATE queue_local SET verdict_at_ms=?1 WHERE id=1",
                params![integer(at)?],
            )
            .map_err(sql)?;
            finish(tx, fault)?;
            MailboxDbReply::Count(u64::from(changed))
        }
        MailboxDbOp::ServiceSettings => MailboxDbReply::ServiceSettings(
            c.query_row(
                "SELECT record_relay,connection_relay,push_send,share_read FROM service_local WHERE id=1",
                [],
                |r| {
                    Ok(ServiceSettings {
                        record_relay: r.get(0)?,
                        connection_relay: r.get(1)?,
                        push_send: r.get(2)?,
                        share_read: r.get(3)?,
                    })
                },
            )
            .map_err(sql)?,
        ),
        MailboxDbOp::SetServiceSettings(settings) => {
            let tx = c.transaction().map_err(sql)?;
            let changed = tx
                .execute(
                    "UPDATE service_local SET record_relay=?1,connection_relay=?2,push_send=?3,share_read=?4 WHERE id=1",
                    params![
                        settings.record_relay,
                        settings.connection_relay,
                        settings.push_send,
                        settings.share_read
                    ],
                )
                .map_err(sql)?;
            if changed != 1 {
                return Err(invalid());
            }
            if !settings.share_read {
                // Read superseded Delivered. Keep the delivery obligation and its backoff.
                tx.execute_batch(
                    "UPDATE OR IGNORE receipt_job SET kind=1 WHERE kind=2;
                     DELETE FROM receipt_job WHERE kind=2;
                     DELETE FROM mls_receipt WHERE kind=2;",
                )
                .map_err(sql)?;
                // Nor are the groups told what the person has read so far.
                tx.execute(
                    "DELETE FROM group_read WHERE person=?1",
                    params![identity.peer.0.as_slice()],
                )
                .map_err(sql)?;
            }
            finish(tx, fault)?;
            MailboxDbReply::Count(1)
        }
        MailboxDbOp::SetQueueMode(mode) => {
            let tx = c.transaction().map_err(sql)?;
            tx.execute(
                "UPDATE queue_local SET mode=?1 WHERE id=1",
                params![mode_code(mode)],
            )
            .map_err(sql)?;
            finish(tx, fault)?;
            MailboxDbReply::Count(1)
        }
        #[cfg(all(feature = "test-hooks", debug_assertions))]
        MailboxDbOp::SeedUptime {
            permille,
            recorded_ms,
            now,
        } => {
            let up = u64::from(permille) * (UPTIME_WINDOW_MS / 1000);
            if permille > 1000 || up > recorded_ms || recorded_ms > now {
                return Err(invalid());
            }
            let tx = c.transaction().map_err(sql)?;
            tx.execute("DELETE FROM mailbox_uptime", []).map_err(sql)?;
            tx.execute(
                "INSERT INTO mailbox_uptime VALUES(?1,?2)",
                params![integer(now - up)?, integer(now)?],
            )
            .map_err(sql)?;
            // The earliest record: a moment `recorded_ms` ago (none if it is the one above).
            tx.execute(
                "INSERT OR IGNORE INTO mailbox_uptime VALUES(?1,?1)",
                params![integer(now - recorded_ms)?],
            )
            .map_err(sql)?;
            finish(tx, fault)?;
            MailboxDbReply::Count(1)
        }
        MailboxDbOp::Uptime { now } => {
            let tx = c.transaction().map_err(sql)?;
            record_uptime(&tx, now)?;
            finish(tx, fault)?;
            MailboxDbReply::Count(1)
        }
    };
    Ok(MessageDbReply::Mailbox(reply))
}

/// This device is set as a mailbox (`mailbox_local.enabled`).
pub(super) fn mailbox_enabled(c: &Connection) -> R<bool> {
    c.query_row(
        "SELECT enabled FROM mailbox_local WHERE singleton=1",
        [],
        |r| r.get(0),
    )
    .map_err(sql)
}

fn record_uptime(tx: &Transaction, now: u64) -> R<()> {
    tx.execute(
        "DELETE FROM mailbox_uptime WHERE ended_at_ms<?1",
        params![integer(now.saturating_sub(UPTIME_WINDOW_MS))?],
    )
    .map_err(sql)?;
    let last: Option<(i64, u64)> = tx
        .query_row(
            "SELECT started_at_ms,ended_at_ms FROM mailbox_uptime ORDER BY started_at_ms DESC LIMIT 1",
            [],
            |r| Ok((r.get(0)?, uint(r, 1)?)),
        )
        .optional()
        .map_err(sql)?;
    match last {
        Some((started, ended)) if now >= ended && now - ended <= UPTIME_GAP_MS => {
            tx.execute(
                "UPDATE mailbox_uptime SET ended_at_ms=?2 WHERE started_at_ms=?1",
                params![started, integer(now)?],
            )
            .map_err(sql)?;
        }
        // The wall clock went back: this time is counted already.
        Some((_, ended)) if now < ended => {}
        _ => {
            tx.execute(
                "INSERT OR IGNORE INTO mailbox_uptime VALUES(?1,?1)",
                params![integer(now)?],
            )
            .map_err(sql)?;
        }
    }
    Ok(())
}

const FACT: &str = "SELECT installation,mailbox,qualified,last_seen_ms FROM mailbox_device";

fn fact_row(r: &rusqlite::Row) -> rusqlite::Result<MailboxFact> {
    let seen: Option<i64> = r.get(3)?;
    Ok(MailboxFact {
        installation: InstallationId(bytes(r, 0)?),
        mailbox: r.get(1)?,
        qualified: r.get(2)?,
        last_seen_ms: seen
            .map(u64::try_from)
            .transpose()
            .map_err(|_| rusqlite::Error::InvalidQuery)?,
    })
}

/// What is recorded of my device `installation` (`None`: nothing).
fn device_fact(c: &Connection, installation: InstallationId) -> R<Option<MailboxFact>> {
    c.query_row(
        &format!("{FACT} WHERE installation=?1"),
        params![installation.0.as_slice()],
        fact_row,
    )
    .optional()
    .map_err(sql)
}

/// Reads `mailbox_local`, `queue_local`, the uptime records' sum and start (both through the
/// `started_at_ms` key) and `mailbox_device` (at most one row per device of the account).
fn queue_facts(c: &Connection, now: u64) -> R<QueueFacts> {
    let (mode, qualified): (i64, bool) = c
        .query_row(
            "SELECT mode,qualified FROM queue_local WHERE id=1",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .map_err(sql)?;
    let earliest: Option<i64> = c
        .query_row("SELECT min(started_at_ms) FROM mailbox_uptime", [], |r| {
            r.get(0)
        })
        .map_err(sql)?;
    let recorded_ms = earliest
        .and_then(|e| u64::try_from(e).ok())
        .map_or(0, |e| now.saturating_sub(e));
    let devices = c
        .prepare(&format!("{FACT} ORDER BY installation"))
        .map_err(sql)?
        .query_map([], fact_row)
        .map_err(sql)?
        .collect::<Result<_, _>>()
        .map_err(sql)?;
    Ok(QueueFacts {
        mode: queue_mode(mode)?,
        enabled: mailbox_enabled(c)?,
        qualified,
        uptime_7d_permille: uptime_permille(c, now)?,
        recorded_ms,
        devices,
    })
}

/// The hourly last-seen upkeep at `now`: a time ahead of `now` becomes `now`, then `sessions`
/// are seen now. Both match at most one `mailbox_device` row per device of the account, and
/// with no session and no clock gone back they change none.
fn mark_seen(tx: &Transaction, sessions: &[InstallationId], now: u64) -> R<()> {
    tx.execute(
        "UPDATE mailbox_device SET last_seen_ms=?1 WHERE last_seen_ms>?1",
        params![integer(now)?],
    )
    .map_err(sql)?;
    for &installation in sessions {
        see(tx, installation, now)?;
    }
    Ok(())
}

/// My device `installation` was seen at `at` (only a recorded device is written).
fn see(tx: &Transaction, installation: InstallationId, at: u64) -> R<()> {
    tx.execute(
        "UPDATE mailbox_device SET last_seen_ms=?2 WHERE installation=?1",
        params![installation.0.as_slice(), integer(at)?],
    )
    .map_err(sql)?;
    Ok(())
}

/// `queue_local.mode`: 0 auto, 1 always, 2 never.
fn queue_mode(code: i64) -> R<QueueMode> {
    match code {
        0 => Ok(QueueMode::Auto),
        1 => Ok(QueueMode::Always),
        2 => Ok(QueueMode::Never),
        _ => Err(invalid()),
    }
}
fn mode_code(mode: QueueMode) -> i64 {
    match mode {
        QueueMode::Auto => 0,
        QueueMode::Always => 1,
        QueueMode::Never => 2,
    }
}

/// Writes this device's qualification worked out at `at`. `queue_local.qualified_at_ms` is when
/// the value last changed: set with the first value worked out (never NULL after that), moved
/// only when the value changes. Returns whether the row was written.
fn set_qualified(tx: &Transaction, qualified: bool, at: u64) -> R<bool> {
    let changed = tx
        .execute(
            "UPDATE queue_local SET qualified=?1,qualified_at_ms=?2 WHERE id=1 AND (qualified<>?1 OR qualified_at_ms IS NULL)",
            params![qualified, integer(at)?],
        )
        .map_err(sql)?;
    Ok(changed > 0)
}

/// The time up within the 7 days before `now`, per mille of them.
fn uptime_permille(c: &Connection, now: u64) -> R<u32> {
    let from = now.saturating_sub(UPTIME_WINDOW_MS);
    let up: u64 = c
        .query_row(
            "SELECT coalesce(sum(min(ended_at_ms,?1)-max(started_at_ms,?2)),0) FROM mailbox_uptime WHERE ended_at_ms>?2 AND started_at_ms<?1",
            params![integer(now)?, integer(from)?],
            |r| uint(r, 0),
        )
        .map_err(sql)?;
    Ok((up.saturating_mul(1000) / UPTIME_WINDOW_MS).min(1000) as u32)
}

/// Whether this device already knows message `msg_id` that `origin` sent in `conversation` to be
/// done with: withdrawn by the origin, or delivered or read (Ruling 27).
fn settled(
    tx: &Transaction,
    identity: Identity,
    origin: InstallationId,
    conversation: ConversationId,
    msg_id: MessageId,
) -> R<bool> {
    tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM mailbox_status_ahead WHERE conversation=?1 AND sender_peer=?2 AND msg_id=?4 AND kind IN (2,3,4)) OR EXISTS(SELECT 1 FROM message WHERE conversation=?1 AND sender_peer=?2 AND sender_install=?3 AND msg_id=?4 AND outgoing=1 AND (delivered_at_ms IS NOT NULL OR read_at_ms IS NOT NULL))",
        params![
            conversation.0.as_slice(),
            identity.peer.0.as_slice(),
            origin.0.as_slice(),
            msg_id.0.as_slice()
        ],
        |r| r.get(0),
    )
    .map_err(sql)
}

/// The 32-byte values of the first column of `query`.
fn column(c: &Connection, query: &str, values: impl rusqlite::Params) -> R<Vec<[u8; 32]>> {
    let mut q = c.prepare(query).map_err(sql)?;
    q.query_map(values, |r| bytes::<32>(r, 0))
        .map_err(sql)?
        .collect::<Result<_, _>>()
        .map_err(sql)
}

fn handoff_rows(c: &Connection, identity: Identity) -> R<Vec<HandoffEntry>> {
    let mut q = c
        .prepare("SELECT o.conversation,v.peer,o.msg_id,o.wire FROM outbox o JOIN message m USING(conversation,sender_peer,sender_install,msg_id) JOIN conversation v ON v.id=o.conversation WHERE o.sender_peer=?1 AND o.sender_install=?2 AND o.codec=2 AND o.waiting_peer_update=0 AND m.outgoing=1 AND m.delivered_at_ms IS NULL AND m.cancel_requested=0 AND m.outcome<>3 ORDER BY m.lamport,o.msg_id")
        .map_err(sql)?;
    let rows = q
        .query_map(
            params![
                identity.peer.0.as_slice(),
                identity.installation.0.as_slice()
            ],
            |r| {
                Ok((
                    bytes::<32>(r, 0)?,
                    bytes::<32>(r, 1)?,
                    bytes::<16>(r, 2)?,
                    r.get::<_, Vec<u8>>(3)?,
                ))
            },
        )
        .map_err(sql)?
        .collect::<Result<Vec<_>, _>>()
        .map_err(sql)?;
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

fn handoff_due(c: &Connection, now: u64) -> R<MailboxDbReply> {
    let jobs: Vec<(InstallationId, HandoffEntry)> = {
        let mut q = c
            .prepare("SELECT origin_install,conversation,msg_id,peer,ciphertext FROM mailbox_handoff WHERE next_retry_at_ms<=?1 ORDER BY next_retry_at_ms LIMIT ?2")
            .map_err(sql)?;
        q.query_map(params![integer(now)?, HANDOFF_DUE_MAX as i64], |r| {
            Ok((
                InstallationId(bytes(r, 0)?),
                HandoffEntry {
                    conversation: ConversationId(bytes(r, 1)?),
                    msg_id: MessageId(bytes(r, 2)?),
                    peer: PeerId(bytes(r, 3)?),
                    ciphertext: r.get(4)?,
                },
            ))
        })
        .map_err(sql)?
        .collect::<Result<_, _>>()
        .map_err(sql)?
    };
    let next = if jobs.len() == HANDOFF_DUE_MAX {
        Some(now)
    } else {
        c.query_row(
            "SELECT min(next_retry_at_ms) FROM mailbox_handoff WHERE next_retry_at_ms>?1 AND next_retry_at_ms<?2",
            params![integer(now)?, STOPPED],
            |r| r.get::<_, Option<i64>>(0),
        )
        .map_err(sql)?
        .map(|at| at as u64)
    };
    Ok(MailboxDbReply::HandoffDue { jobs, next })
}

/// `MailboxDbOp::HandoffOut`.
fn handoff_out(
    c: &Connection,
    (origin, conversation, msg_id): (InstallationId, ConversationId, MessageId),
    mut devices: Vec<InstallationId>,
) -> R<Vec<InstallationId>> {
    let sealed: Option<Vec<u8>> = c
        .query_row(
            "SELECT ciphertext FROM mailbox_handoff WHERE origin_install=?1 AND conversation=?2 AND msg_id=?3",
            params![origin.0.as_slice(), conversation.0.as_slice(), msg_id.0.as_slice()],
            |r| r.get(0),
        )
        .optional()
        .map_err(sql)?;
    let (Some(sealed), Some(group)) = (sealed, group_row(c, conversation)?) else {
        return Ok(Vec::new());
    };
    if membership::message_group_id(&sealed) != Some(group.group_id)
        || membership::message_epoch(&sealed).is_none_or(|epoch| epoch > group.epoch)
    {
        return Ok(Vec::new());
    }
    let members = group_members(c, conversation)?;
    devices.retain(|device| !members.contains(device));
    Ok(devices)
}

/// Spec 7: an `Ack` delivers the message (whichever ciphertext of it was acked) and is noted
/// for the origin; a decrypt failure of the ciphertext kept stops it and is noted for the
/// origin; anything else backs it off. A result about a ciphertext the origin replaced since
/// changes nothing else. Returns the rows changed.
fn handoff_result(
    tx: &Transaction,
    identity: Identity,
    (origin, conversation, msg_id): (InstallationId, ConversationId, MessageId),
    ct_hash: [u8; 32],
    outcome: HandoffOutcome,
    now: u64,
    wall: u64,
) -> R<u64> {
    let key = params![
        origin.0.as_slice(),
        conversation.0.as_slice(),
        msg_id.0.as_slice()
    ];
    let kept: Option<(Vec<u8>, u64)> = tx
        .query_row(
            "SELECT ciphertext,attempts FROM mailbox_handoff WHERE origin_install=?1 AND conversation=?2 AND msg_id=?3",
            key,
            |r| Ok((r.get(0)?, uint(r, 1)?)),
        )
        .optional()
        .map_err(sql)?;
    let attempts = match kept {
        Some((ciphertext, attempts)) if Sha256::digest(&ciphertext).as_slice() == ct_hash => {
            attempts
        }
        _ if matches!(outcome, HandoffOutcome::Acked { .. }) => 0,
        // Replaced (or gone) meanwhile: the result is of a ciphertext nobody tries any more.
        _ => return Ok(0),
    };
    let note = |body: EntryBody| -> R<()> {
        record_note(tx, conversation, identity.peer, origin, &body, wall).map(|_| ())
    };
    match outcome {
        HandoffOutcome::Acked { receiver } => {
            let body = EntryBody::Delivered {
                msg_id,
                receiver,
                at_ms: wall,
            };
            let entry = LogEntry {
                seq: 0,
                conversation,
                sender_peer: identity.peer,
                sender_install: origin,
                recorded_at_ms: wall,
                body: body.clone(),
            };
            // This device's copy of the message is delivered too (that also drops the row);
            // the note is logged even if the copy already was, for the origin.
            let changed = apply_note(tx, identity, &entry, &[], wall)?;
            note(body)?;
            Ok(changed)
        }
        HandoffOutcome::Stop { class, epoch } => {
            tx.execute(
                "UPDATE mailbox_handoff SET next_retry_at_ms=?4 WHERE origin_install=?1 AND conversation=?2 AND msg_id=?3",
                params![origin.0.as_slice(), conversation.0.as_slice(), msg_id.0.as_slice(), STOPPED],
            )
            .map_err(sql)?;
            note(EntryBody::HandoffStop {
                msg_id,
                class,
                epoch,
            })?;
            Ok(1)
        }
        HandoffOutcome::Retry | HandoffOutcome::Refused => {
            let attempts = attempts.saturating_add(1).min(u64::from(u32::MAX));
            let rare = matches!(outcome, HandoffOutcome::Refused)
                && !has_message(tx, identity, origin, conversation, msg_id)?;
            let wait = if rare {
                REFUSED_RETRY_MS
            } else {
                retry_delay_capped(attempts, MAILBOX_MAX_DELAY_MS)
            };
            let next = now.saturating_add(wait);
            tx.execute(
                "UPDATE mailbox_handoff SET attempts=?4,next_retry_at_ms=?5 WHERE origin_install=?1 AND conversation=?2 AND msg_id=?3",
                params![
                    origin.0.as_slice(),
                    conversation.0.as_slice(),
                    msg_id.0.as_slice(),
                    integer(attempts)?,
                    integer(next)?
                ],
            )
            .map_err(sql)?;
            Ok(1)
        }
    }
}

/// The largest seq ever handed out (`AUTOINCREMENT` never reuses one, even after the log was
/// pruned empty); 0 before the first entry.
pub(super) fn high_water(c: &Connection) -> R<u64> {
    c.query_row(
        "SELECT seq FROM sqlite_sequence WHERE name='mailbox_store'",
        [],
        |r| uint(r, 0),
    )
    .optional()
    .map_err(sql)
    .map(Option::unwrap_or_default)
}

fn pulled_since(c: &Connection, holder: InstallationId) -> R<u64> {
    c.query_row(
        "SELECT since_seq FROM mailbox_pull WHERE installation=?1",
        params![holder.0.as_slice()],
        |r| uint(r, 0),
    )
    .optional()
    .map_err(sql)
    .map(Option::unwrap_or_default)
}

fn serve_page(
    tx: &Transaction,
    puller: InstallationId,
    since_seq: u64,
    now: u64,
) -> R<MailboxPage> {
    let cursor: Option<u64> = tx
        .query_row(
            "SELECT next_seq FROM mailbox_cursor WHERE installation=?1",
            params![puller.0.as_slice()],
            |r| uint(r, 0),
        )
        .optional()
        .map_err(sql)?;
    let Some(cursor) = cursor else {
        // An own device whose link this device has not seen yet: it starts at the head, the
        // way `Devices` starts it.
        let head = high_water(tx)? + 1;
        tx.execute(
            "INSERT INTO mailbox_cursor VALUES(?1,?2)",
            params![puller.0.as_slice(), integer(head)?],
        )
        .map_err(sql)?;
        return Ok(MailboxPage {
            entries: Vec::new(),
            next_seq: head,
            more: false,
        });
    };
    // Nothing below the cursor is served again, and nothing below the oldest kept entry exists
    // any more (retention may have passed this cursor): the page starts at the larger.
    let oldest: Option<i64> = tx
        .query_row("SELECT min(seq) FROM mailbox_store", [], |r| r.get(0))
        .map_err(sql)?;
    let oldest = match oldest {
        Some(seq) => u64::try_from(seq).map_err(|_| invalid())?,
        // Pruned empty: the next entry is the first there is.
        None => high_water(tx)? + 1,
    };
    let from = since_seq.max(cursor).max(oldest);
    let rows: Vec<LogEntry> = {
        let mut q = tx
            .prepare("SELECT seq,conversation,sender_peer,sender_install,kind,body,recorded_at_ms FROM mailbox_store WHERE seq>=?1 ORDER BY seq LIMIT ?2")
            .map_err(sql)?;
        q.query_map(
            params![integer(from)?, PAGE_MAX_ENTRIES as i64 + 1],
            |r| {
                Ok((
                    uint(r, 0)?,
                    bytes::<32>(r, 1)?,
                    bytes::<32>(r, 2)?,
                    bytes::<32>(r, 3)?,
                    uint(r, 4)?,
                    r.get::<_, Vec<u8>>(5)?,
                    uint(r, 6)?,
                ))
            },
        )
        .map_err(sql)?
        .filter_map(|row| {
            let (seq, conversation, peer, install, kind, body, at) = match row {
                Ok(row) => row,
                Err(error) => return Some(Err(sql(error))),
            };
            let body = if kind == EntryKind::Frame as u64 {
                EntryBody::Frame(body)
            } else {
                // A note row this version cannot read back is skipped rather than holding
                // up every entry after it.
                decode_note(kind, &body).ok()?
            };
            Some(Ok(LogEntry {
                seq,
                conversation: ConversationId(conversation),
                sender_peer: PeerId(peer),
                sender_install: InstallationId(install),
                recorded_at_ms: at,
                body,
            }))
        })
        .collect::<R<_>>()?
    };
    let (entries, more) = page(rows.into_iter());
    let next_seq = entries.last().map_or(from, |e| e.seq + 1);
    // `since_seq` says the puller has everything before it.
    if since_seq > cursor {
        tx.execute(
            "UPDATE mailbox_cursor SET next_seq=?2 WHERE installation=?1",
            params![puller.0.as_slice(), integer(since_seq)?],
        )
        .map_err(sql)?;
        prune(tx, now)?;
    }
    Ok(MailboxPage {
        entries,
        next_seq,
        more,
    })
}

/// Whether message `msg_id` that `origin` of this account sent is here.
fn has_message(
    tx: &Transaction,
    identity: Identity,
    origin: InstallationId,
    conversation: ConversationId,
    msg_id: MessageId,
) -> R<bool> {
    tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM message WHERE conversation=?1 AND sender_peer=?2 AND sender_install=?3 AND msg_id=?4)",
        params![
            conversation.0.as_slice(),
            identity.peer.0.as_slice(),
            origin.0.as_slice(),
            msg_id.0.as_slice()
        ],
        |r| r.get(0),
    )
    .map_err(sql)
}

/// A note pulled from another own device's log (spec 6.4, 7). `Delivered`: the message of this
/// account it names is delivered (never undone; `Read` stays), and this device's own outbox row
/// of it is done; a message not here yet keeps the delivery in `mailbox_status_ahead` for when it
/// comes. What changed something here is logged here too, so a third own device gets it from
/// this one; a repeat changes nothing and is not logged again. A ciphertext of the message handed
/// over to this device is not tried any more. `HandoffWithdraw` (Ruling 26: the origin cancelled
/// the message) drops the ciphertext of it the origin handed over to this device, if any, and is
/// kept in `mailbox_status_ahead` (kind 4) so a handoff of it that comes later is refused
/// (Ruling 27); it is not logged again. `HandoffStop` is the origin's alone to act on (the account actor does,
/// Ruling 1): nothing here. Returns the rows changed (messages, or the withdrawn ciphertext).
fn apply_note(
    tx: &Transaction,
    identity: Identity,
    entry: &LogEntry,
    own: &[InstallationId],
    now: u64,
) -> R<u64> {
    // Only this account's own sent messages have a delivery or a withdrawal to learn.
    if entry.sender_peer != identity.peer {
        return Ok(0);
    }
    let (msg_id, at_ms) = match entry.body {
        EntryBody::Delivered { msg_id, at_ms, .. } => (msg_id, at_ms),
        EntryBody::HandoffWithdraw { msg_id } => {
            // Remembered, so a handoff of it arriving after this note is not taken (Ruling 27).
            tx.execute(
                "INSERT OR IGNORE INTO mailbox_status_ahead VALUES(?1,?2,?3,4,?4)",
                params![
                    entry.conversation.0.as_slice(),
                    entry.sender_peer.0.as_slice(),
                    msg_id.0.as_slice(),
                    integer(now)?
                ],
            )
            .map_err(sql)?;
            return drop_handoff(tx, entry.sender_install, entry.conversation, msg_id);
        }
        _ => return Ok(0),
    };
    drop_handoff(tx, entry.sender_install, entry.conversation, msg_id)?;
    // This device's routing frame, handed over and delivered: no longer queued for the peer.
    if entry.sender_install == identity.installation {
        super::push_store::drop_delivered(tx, entry.conversation, msg_id, own)?;
    }
    let key = params![
        entry.conversation.0.as_slice(),
        entry.sender_peer.0.as_slice(),
        entry.sender_install.0.as_slice(),
        msg_id.0.as_slice()
    ];
    let exists: bool = tx
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM message WHERE conversation=?1 AND sender_peer=?2 AND sender_install=?3 AND msg_id=?4 AND outgoing=1)",
            key,
            |r| r.get(0),
        )
        .map_err(sql)?;
    let (changed, new) = if exists {
        let changed = tx
            .execute(
                "UPDATE message SET delivered_at_ms=?5 WHERE conversation=?1 AND sender_peer=?2 AND sender_install=?3 AND msg_id=?4 AND outgoing=1 AND delivered_at_ms IS NULL",
                params![
                    entry.conversation.0.as_slice(),
                    entry.sender_peer.0.as_slice(),
                    entry.sender_install.0.as_slice(),
                    msg_id.0.as_slice(),
                    integer(at_ms)?
                ],
            )
            .map_err(sql)?;
        // This device's own message, delivered by another device it was handed to.
        if entry.sender_install == identity.installation {
            tx.execute(
                "DELETE FROM outbox WHERE conversation=?1 AND sender_peer=?2 AND sender_install=?3 AND msg_id=?4",
                key,
            )
            .map_err(sql)?;
        }
        if changed > 0 {
            let key = MessageKey {
                conversation: entry.conversation,
                sender: entry.sender_peer,
                installation: entry.sender_install,
                id: msg_id,
            };
            touch(tx, &[key])?;
        }
        (changed as u64, changed > 0)
    } else {
        let ahead = tx
            .execute(
                "INSERT OR IGNORE INTO mailbox_status_ahead VALUES(?1,?2,?3,2,?4)",
                params![
                    entry.conversation.0.as_slice(),
                    entry.sender_peer.0.as_slice(),
                    msg_id.0.as_slice(),
                    integer(at_ms)?
                ],
            )
            .map_err(sql)?;
        (0, ahead > 0)
    };
    if new {
        record_note(
            tx,
            entry.conversation,
            entry.sender_peer,
            entry.sender_install,
            &entry.body,
            now,
        )?;
    }
    Ok(changed)
}

/// Deletes the ciphertext of message `msg_id` that `origin` handed over to this device; rows
/// deleted.
fn drop_handoff(
    tx: &Transaction,
    origin: InstallationId,
    conversation: ConversationId,
    msg_id: MessageId,
) -> R<u64> {
    tx.execute(
        "DELETE FROM mailbox_handoff WHERE origin_install=?1 AND conversation=?2 AND msg_id=?3",
        params![
            origin.0.as_slice(),
            conversation.0.as_slice(),
            msg_id.0.as_slice()
        ],
    )
    .map(|n| n as u64)
    .map_err(sql)
}

/// The text logged as entry `seq`, from its message row: `None` for any other entry, an entry no
/// longer kept, or a message no longer here (its conversation was deleted). An invite and its
/// answer are not handed over like this: a device before M9 would show their row as a text.
fn plain_record(c: &Connection, seq: u64) -> R<Option<PlainRecord>> {
    let Some(key) = c
        .query_row(
            "SELECT conversation,sender_peer,sender_install,msg_id FROM mailbox_store WHERE seq=?1 AND kind=1 AND msg_id IS NOT NULL",
            params![integer(seq)?],
            |r| {
                Ok(MessageKey {
                    conversation: ConversationId(bytes(r, 0)?),
                    sender: PeerId(bytes(r, 1)?),
                    installation: InstallationId(bytes(r, 2)?),
                    id: MessageId(bytes(r, 3)?),
                })
            },
        )
        .optional()
        .map_err(sql)?
    else {
        return Ok(None);
    };
    Ok(held_text(c, key)?.map(|text| text.record))
}

fn held_text(c: &Connection, key: MessageKey) -> R<Option<HeldText>> {
    c.query_row(
        "SELECT lamport,prev_hash,sent_at_ms,body,payload_hash,seen_local AND (SELECT share_read FROM service_local WHERE id=1) FROM message WHERE conversation=?1 AND sender_peer=?2 AND sender_install=?3 AND msg_id=?4 AND kind=1",
        params![
            key.conversation.0.as_slice(),
            key.sender.0.as_slice(),
            key.installation.0.as_slice(),
            key.id.0.as_slice()
        ],
        |r| {
            Ok(HeldText {
                record: PlainRecord {
                    conversation: key.conversation,
                    sender_peer: key.sender,
                    sender_install: key.installation,
                    msg_id: key.id,
                    lamport: uint(r, 0)?,
                    prev_hash: bytes(r, 1)?,
                    sent_at_ms: uint(r, 2)?,
                    kind: 1,
                    body: r.get(3)?,
                },
                payload_hash: bytes(r, 4)?,
                seen: r.get(5)?,
            })
        },
    )
    .optional()
    .map_err(sql)
}

/// Spec 5.2: an entry goes once every (not revoked) other device's cursor passed it, or when it
/// is older than the retention; with no other device nothing holds it. A text that a device was
/// sent a copy of stays until that one is decided (`push_store::open_frame`). Notes waiting for their
/// message and handed-off ciphertexts go after the same 30 days.
fn prune(tx: &Transaction, now: u64) -> R<u64> {
    let before = integer(now.saturating_sub(MAILBOX_RETENTION_MS))?;
    let pruned = tx
        .execute(
            "DELETE FROM mailbox_store WHERE (seq<coalesce((SELECT min(next_seq) FROM mailbox_cursor),9223372036854775807) OR recorded_at_ms<?1) AND NOT EXISTS(SELECT 1 FROM group_unpushed u WHERE u.conversation=mailbox_store.conversation AND u.msg_id=mailbox_store.msg_id)",
            params![before],
        )
        .map_err(sql)?;
    tx.execute(
        "DELETE FROM mailbox_status_ahead WHERE at_ms<?1",
        params![before],
    )
    .map_err(sql)?;
    tx.execute(
        "DELETE FROM mailbox_handoff WHERE received_at_ms<?1",
        params![before],
    )
    .map_err(sql)?;
    Ok(pruned as u64)
}

// ---- test-hooks fixtures -------------------------------------------------------------------

/// One `mailbox_store` row, for fixture assertions.
#[cfg(all(feature = "test-hooks", debug_assertions))]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MailboxRow {
    pub seq: u64,
    pub conversation: ConversationId,
    pub sender_peer: PeerId,
    pub sender_install: InstallationId,
    pub kind: u8,
    pub msg_id: Option<MessageId>,
    pub body: Vec<u8>,
    pub recorded_at_ms: u64,
}

/// The log and what is kept per other device, for fixture assertions.
#[cfg(all(feature = "test-hooks", debug_assertions))]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MailboxState {
    pub entries: Vec<MailboxRow>,
    /// `(installation, next_seq)`, by installation.
    pub cursors: Vec<(InstallationId, u64)>,
    /// `(installation, since_seq)`, by installation.
    pub pulls: Vec<(InstallationId, u64)>,
    pub devices: u64,
    pub handoffs: u64,
    pub status_ahead: u64,
    /// The `mailbox_handoff` rows, by origin, conversation and message.
    pub handoff_rows: Vec<HandoffRow>,
    /// `mailbox_device` as `(installation, mailbox)`, by installation.
    pub device_rows: Vec<(InstallationId, bool)>,
    /// `mailbox_uptime` as `(started_at_ms, ended_at_ms)`, oldest first.
    pub uptime: Vec<(u64, u64)>,
    /// `mailbox_device` as `(installation, qualified, last_seen_ms)`, by installation (M8).
    pub seen_rows: Vec<(InstallationId, bool, Option<u64>)>,
    /// `queue_local` as `(mode, qualified, qualified_at_ms, verdict_at_ms)` (M8).
    pub queue_local: (QueueMode, bool, Option<u64>, Option<u64>),
}

/// One `mailbox_handoff` row, for fixture assertions.
#[cfg(all(feature = "test-hooks", debug_assertions))]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HandoffRow {
    pub origin: InstallationId,
    pub conversation: ConversationId,
    pub msg_id: MessageId,
    pub peer: PeerId,
    pub ciphertext: Vec<u8>,
    pub attempts: u64,
    /// `i64::MAX` once the recipient could not open it.
    pub next_retry_at_ms: u64,
}

#[cfg(all(feature = "test-hooks", debug_assertions))]
pub(super) fn fixture_state(c: &Connection) -> R<MailboxState> {
    let entries = {
        let mut q = c
            .prepare("SELECT seq,conversation,sender_peer,sender_install,kind,msg_id,body,recorded_at_ms FROM mailbox_store ORDER BY seq")
            .map_err(sql)?;
        q.query_map([], |r| {
            Ok(MailboxRow {
                seq: uint(r, 0)?,
                conversation: ConversationId(bytes(r, 1)?),
                sender_peer: PeerId(bytes(r, 2)?),
                sender_install: InstallationId(bytes(r, 3)?),
                kind: uint(r, 4)? as u8,
                msg_id: r
                    .get::<_, Option<Vec<u8>>>(5)?
                    .map(|id| MessageId(id.try_into().unwrap())),
                body: r.get(6)?,
                recorded_at_ms: uint(r, 7)?,
            })
        })
        .map_err(sql)?
        .collect::<Result<_, _>>()
        .map_err(sql)?
    };
    let pairs = |table: &str, column: &str| -> R<Vec<(InstallationId, u64)>> {
        let mut q = c
            .prepare(&format!(
                "SELECT installation,{column} FROM {table} ORDER BY installation"
            ))
            .map_err(sql)?;
        q.query_map([], |r| Ok((InstallationId(bytes(r, 0)?), uint(r, 1)?)))
            .map_err(sql)?
            .collect::<Result<_, _>>()
            .map_err(sql)
    };
    let count = |table: &str| -> R<u64> {
        c.query_row(&format!("SELECT count(*) FROM {table}"), [], |r| uint(r, 0))
            .map_err(sql)
    };
    let handoff_rows = {
        let mut q = c
            .prepare("SELECT origin_install,conversation,msg_id,peer,ciphertext,attempts,next_retry_at_ms FROM mailbox_handoff ORDER BY origin_install,conversation,msg_id")
            .map_err(sql)?;
        q.query_map([], |r| {
            Ok(HandoffRow {
                origin: InstallationId(bytes(r, 0)?),
                conversation: ConversationId(bytes(r, 1)?),
                msg_id: MessageId(bytes(r, 2)?),
                peer: PeerId(bytes(r, 3)?),
                ciphertext: r.get(4)?,
                attempts: uint(r, 5)?,
                next_retry_at_ms: uint(r, 6)?,
            })
        })
        .map_err(sql)?
        .collect::<Result<_, _>>()
        .map_err(sql)?
    };
    let device_rows = {
        let mut q = c
            .prepare("SELECT installation,mailbox FROM mailbox_device ORDER BY installation")
            .map_err(sql)?;
        q.query_map([], |r| Ok((InstallationId(bytes(r, 0)?), r.get(1)?)))
            .map_err(sql)?
            .collect::<Result<_, _>>()
            .map_err(sql)?
    };
    let uptime = {
        let mut q = c
            .prepare("SELECT started_at_ms,ended_at_ms FROM mailbox_uptime ORDER BY started_at_ms")
            .map_err(sql)?;
        q.query_map([], |r| Ok((uint(r, 0)?, uint(r, 1)?)))
            .map_err(sql)?
            .collect::<Result<_, _>>()
            .map_err(sql)?
    };
    let optional = |r: &rusqlite::Row, n| -> rusqlite::Result<Option<u64>> {
        let value: Option<i64> = r.get(n)?;
        value
            .map(u64::try_from)
            .transpose()
            .map_err(|_| rusqlite::Error::InvalidQuery)
    };
    let seen_rows = {
        let mut q = c
            .prepare("SELECT installation,qualified,last_seen_ms FROM mailbox_device ORDER BY installation")
            .map_err(sql)?;
        q.query_map([], |r| {
            Ok((InstallationId(bytes(r, 0)?), r.get(1)?, optional(r, 2)?))
        })
        .map_err(sql)?
        .collect::<Result<_, _>>()
        .map_err(sql)?
    };
    let (mode, qualified, qualified_at, verdict_at) = c
        .query_row(
            "SELECT mode,qualified,qualified_at_ms,verdict_at_ms FROM queue_local WHERE id=1",
            [],
            |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get(1)?,
                    optional(r, 2)?,
                    optional(r, 3)?,
                ))
            },
        )
        .map_err(sql)?;
    Ok(MailboxState {
        seen_rows,
        queue_local: (queue_mode(mode)?, qualified, qualified_at, verdict_at),
        entries,
        cursors: pairs("mailbox_cursor", "next_seq")?,
        pulls: pairs("mailbox_pull", "since_seq")?,
        devices: count("mailbox_device")?,
        handoffs: count("mailbox_handoff")?,
        status_ahead: count("mailbox_status_ahead")?,
        handoff_rows,
        device_rows,
        uptime,
    })
}

/// Records `installation` as a mailbox device (or not) at `at`, the way its `Announce` does, for
/// tests that need it recorded at a precise moment.
#[cfg(all(feature = "test-hooks", debug_assertions))]
pub(super) fn fixture_mark(
    c: &Connection,
    installation: InstallationId,
    mailbox: bool,
    at: u64,
) -> R<()> {
    c.execute(
        "INSERT INTO mailbox_device(installation,mailbox,announced_at_ms) VALUES(?1,?2,?3) ON CONFLICT(installation) DO UPDATE SET mailbox=excluded.mailbox,announced_at_ms=excluded.announced_at_ms",
        params![installation.0.as_slice(), mailbox, integer(at)?],
    )
    .map_err(sql)?;
    Ok(())
}

/// Records a `Frame` entry with fixed ids and the given body.
#[cfg(all(feature = "test-hooks", debug_assertions))]
pub(super) fn fixture_record(c: &mut Connection, body: &[u8], now: u64) -> R<Option<u64>> {
    let ids = (
        ConversationId([1; 32]),
        PeerId([2; 32]),
        InstallationId([3; 32]),
    );
    fixture_record_as(c, ids, body, now)
}

/// Records a `Frame` entry of the given conversation, sender account and installation.
#[cfg(all(feature = "test-hooks", debug_assertions))]
pub(super) fn fixture_record_as(
    c: &mut Connection,
    (conversation, sender_peer, sender_install): (ConversationId, PeerId, InstallationId),
    body: &[u8],
    now: u64,
) -> R<Option<u64>> {
    let tx = c.transaction().map_err(sql)?;
    let seq = record(
        &tx,
        &NewEntry {
            conversation,
            sender_peer,
            sender_install,
            kind: EntryKind::Frame,
            msg_id: None,
            body,
            now,
        },
    )?;
    tx.commit().map_err(sql)?;
    Ok(seq)
}

/// A `mailbox_device` row and a `mailbox_handoff` row of `installation`, and one
/// `mailbox_status_ahead` row, all at `at`.
#[cfg(all(feature = "test-hooks", debug_assertions))]
pub(super) fn fixture_seed(c: &Connection, installation: InstallationId, at: u64) -> R<()> {
    let at = integer(at)?;
    let i = installation.0.as_slice();
    c.execute(
        "INSERT INTO mailbox_device(installation,mailbox,announced_at_ms) VALUES(?1,1,?2)",
        params![i, at],
    )
    .map_err(sql)?;
    c.execute(
        "INSERT INTO mailbox_handoff VALUES(?1,?2,?3,?4,x'01',0,?5,?5)",
        params![i, [1u8; 32].as_slice(), [2u8; 16].as_slice(), [4u8; 32].as_slice(), at],
    )
    .map_err(sql)?;
    c.execute(
        "INSERT INTO mailbox_status_ahead VALUES(?1,?2,?3,1,?4)",
        params![[1u8; 32].as_slice(), [4u8; 32].as_slice(), [2u8; 16].as_slice(), at],
    )
    .map_err(sql)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fresh() -> Connection {
        let c = Connection::open_in_memory().unwrap();
        c.execute_batch(include_str!("../storage/schema.sql"))
            .unwrap();
        c
    }
    /// With no other device of mine nothing holds an entry back. The text that a device was sent a
    /// copy of is pushed from its entry when no answer comes, also after a restart, which prunes.
    #[test]
    fn prune_keeps_the_ciphertext_of_an_open_copy() {
        let mut c = fresh();
        for id in [1u8, 2] {
            c.execute(
                "INSERT INTO mailbox_store(conversation,sender_peer,sender_install,kind,msg_id,hash,body,recorded_at_ms) VALUES(zeroblob(32),zeroblob(32),zeroblob(32),1,?1,?2,x'01',5)",
                params![[id; 16], [id; 32]],
            )
            .unwrap();
        }
        c.execute(
            "INSERT INTO group_unpushed VALUES(zeroblob(32),?1,zeroblob(32),zeroblob(32),5)",
            params![[1u8; 16]],
        )
        .unwrap();
        let mut left = || {
            let tx = c.transaction().unwrap();
            prune(&tx, 5).unwrap();
            let ids: Vec<Vec<u8>> = tx
                .prepare("SELECT msg_id FROM mailbox_store")
                .unwrap()
                .query_map([], |r| r.get(0))
                .unwrap()
                .collect::<Result<_, _>>()
                .unwrap();
            tx.execute("DELETE FROM group_unpushed", []).unwrap();
            tx.commit().unwrap();
            ids
        };
        assert_eq!(left(), [[1; 16]]);
        assert!(left().is_empty());
    }

    /// Refused many times, a ciphertext whose message is not here is tried once an hour, as it may be a
    /// text. With the message here, it is tried as often as before. It ends when it is pruned.
    #[test]
    fn refused_ciphertext_is_tried_each_hour_until_its_message_is_here() {
        let mut c = fresh();
        let me = Identity {
            peer: PeerId([1; 32]),
            installation: InstallationId([2; 32]),
        };
        let row = (InstallationId([3; 32]), ConversationId([4; 32]), MessageId([5; 16]));
        c.execute(
            "INSERT INTO mailbox_handoff VALUES(?1,?2,?3,zeroblob(32),x'01',300,0,5)",
            params![row.0.0.as_slice(), row.1.0.as_slice(), row.2.0.as_slice()],
        )
        .unwrap();
        let tx = c.transaction().unwrap();
        let refused = |now: u64| -> u64 {
            let hash = Sha256::digest([1]).into();
            handoff_result(&tx, me, row, hash, HandoffOutcome::Refused, now, 0).unwrap();
            let next = "SELECT next_retry_at_ms FROM mailbox_handoff";
            tx.query_row(next, [], |r| uint(r, 0)).unwrap() - now
        };
        assert_eq!(refused(10), 3_600_000);
        assert_eq!(refused(4_000_000), 3_600_000);
        tx.execute(
            "INSERT INTO conversation VALUES(?1,zeroblob(32),0,zeroblob(32),0,0,1)",
            params![row.1.0.as_slice()],
        )
        .unwrap();
        tx.execute(
            "INSERT INTO message(conversation,sender_peer,sender_install,msg_id,lamport,prev_hash,payload_hash,sent_at_ms,recv_at_ms,body,outgoing,outcome,seen_local,cancel_requested,attempted_receivers) VALUES(?1,?2,?3,?4,1,zeroblob(32),zeroblob(32),1,1,'text',1,0,1,0,x'')",
            params![row.1.0.as_slice(), me.peer.0.as_slice(), row.0.0.as_slice(), row.2.0.as_slice()],
        )
        .unwrap();
        assert_eq!(refused(8_000_000), MAILBOX_MAX_DELAY_MS);
        prune(&tx, MAILBOX_RETENTION_MS + 6).unwrap();
        assert_eq!(tx.query_row("SELECT count(*) FROM mailbox_handoff", [], |r| uint(r, 0)).unwrap(), 0);
    }

    #[test]
    fn service_permissions_round_trip_independently_of_queue_mode() {
        let mut c = fresh();
        let me = Identity {
            peer: PeerId([0; 32]),
            installation: InstallationId([0; 32]),
        };
        let mut run = |op| mailbox_op(&mut c, me, &[], op, super::super::mls_store::NO_FAULT).unwrap();
        let read = |reply| match reply {
            MessageDbReply::Mailbox(MailboxDbReply::ServiceSettings(settings)) => settings,
            _ => panic!("missing service settings"),
        };
        assert_eq!(
            read(run(MailboxDbOp::ServiceSettings)),
            ServiceSettings::default()
        );
        for settings in [
            ServiceSettings {
                record_relay: false,
                connection_relay: true,
                push_send: false,
                share_read: true,
            },
            ServiceSettings {
                record_relay: true,
                connection_relay: false,
                push_send: true,
                share_read: false,
            },
        ] {
            run(MailboxDbOp::SetServiceSettings(settings));
            run(MailboxDbOp::SetQueueMode(QueueMode::Never));
            assert_eq!(read(run(MailboxDbOp::ServiceSettings)), settings);
        }
    }

    #[test]
    fn what_waits_for_a_contact_goes_with_its_holder() {
        let mut c = fresh();
        let me = Identity {
            peer: PeerId([0; 32]),
            installation: InstallationId([0; 32]),
        };
        let devices = [1, 2].map(|n| InstallationId([n; 32]));
        let mut run =
            |op| mailbox_op(&mut c, me, &[], op, super::super::mls_store::NO_FAULT).unwrap();
        let now = 0;
        run(MailboxDbOp::Devices {
            others: devices.to_vec(),
            now,
        });
        for (n, holder) in [
            (1, devices[0]),
            (2, devices[1]),
            (3, devices[0]),
            (3, devices[1]),
        ] {
            let key = MessageKey {
                conversation: ConversationId([9; 32]),
                sender: PeerId([9; 32]),
                installation: InstallationId([9; 32]),
                id: MessageId([n; 16]),
            };
            run(MailboxDbOp::Wait { key, holder });
        }
        run(MailboxDbOp::Devices {
            others: devices[1..].to_vec(),
            now,
        });
        let left = c
            .prepare("SELECT msg_id FROM mailbox_notify ORDER BY msg_id")
            .unwrap()
            .query_map([], |r| bytes::<16>(r, 0))
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        assert_eq!(left, [[2; 16], [3; 16]]);
    }

    fn local(c: &Connection) -> (bool, Option<i64>) {
        c.query_row(
            "SELECT qualified,qualified_at_ms FROM queue_local WHERE id=1",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap()
    }

    /// `qualified_at_ms` is when `qualified` last changed: NULL only before the first value,
    /// kept while the value is worked out again the same, moved when it changes.
    #[test]
    fn qualified_at_pairs_with_qualified() {
        let mut c = fresh();
        assert_eq!(local(&c), (false, None));
        let mut write = |qualified, at| {
            let tx = c.transaction().unwrap();
            let wrote = set_qualified(&tx, qualified, at).unwrap();
            tx.commit().unwrap();
            wrote
        };
        assert!(write(false, 10), "the first value is written, even unchanged");
        assert!(!write(false, 20));
        assert!(write(true, 30));
        assert!(!write(true, 40));
        assert!(write(false, 50));
        assert_eq!(local(&c), (false, Some(50)));
    }

    /// The facts: `recorded_ms` from the earliest record, the qualification and mode as stored,
    /// and each recorded device with its qualification and last-seen time.
    #[test]
    fn queue_facts_read_what_the_verdict_needs() {
        let c = fresh();
        let day = 86_400_000;
        let now = 10 * day;
        let facts = queue_facts(&c, now).unwrap();
        assert_eq!(
            (facts.mode, facts.enabled, facts.qualified, facts.recorded_ms),
            (QueueMode::Auto, false, false, 0)
        );
        assert!(facts.devices.is_empty());
        c.execute_batch(&format!(
            "INSERT INTO mailbox_uptime VALUES({},{}); INSERT INTO mailbox_uptime VALUES({},{now});
             UPDATE queue_local SET mode=2;
             INSERT INTO mailbox_device VALUES(x'{}',1,5,1,7); INSERT INTO mailbox_device VALUES(x'{}',0,5,0,NULL);",
            now - 3 * day,
            now - 2 * day,
            now - day,
            "02".repeat(32),
            "01".repeat(32),
        ))
        .unwrap();
        let facts = queue_facts(&c, now).unwrap();
        assert_eq!(facts.mode, QueueMode::Never);
        assert_eq!(facts.recorded_ms, 3 * day);
        assert_eq!(facts.uptime_7d_permille, 2 * 1000 / 7);
        assert_eq!(
            facts.devices,
            [
                MailboxFact {
                    installation: InstallationId([1; 32]),
                    mailbox: false,
                    qualified: false,
                    last_seen_ms: None,
                },
                MailboxFact {
                    installation: InstallationId([2; 32]),
                    mailbox: true,
                    qualified: true,
                    last_seen_ms: Some(7),
                },
            ]
        );
        // The wall clock went back before the first record: nothing recorded.
        assert_eq!(queue_facts(&c, now - 4 * day).unwrap().recorded_ms, 0);
    }

    /// The hourly run: a last-seen time ahead of now (the wall clock went back) becomes now, so a
    /// mailbox that then goes dark drops out 24 hours later, not 24 hours plus the step; a device
    /// with a ready session is seen now; any other is kept. A plain read writes nothing.
    #[test]
    fn hourly_facts_clamp_and_see_sessions() {
        let mut c = fresh();
        let day = 86_400_000;
        let now = 10 * day;
        let (ahead, session, earlier) = (
            InstallationId([1; 32]),
            InstallationId([2; 32]),
            InstallationId([3; 32]),
        );
        for (i, seen) in [
            (ahead, now + 2 * day),
            (session, now - 3),
            (earlier, now - 5),
        ] {
            c.execute(
                "INSERT INTO mailbox_device VALUES(?1,1,5,1,?2)",
                params![i.0.as_slice(), integer(seen).unwrap()],
            )
            .unwrap();
        }
        let me = Identity {
            peer: PeerId([0; 32]),
            installation: InstallationId([0; 32]),
        };
        let facts = |c: &mut Connection, hourly| {
            let op = MailboxDbOp::QueueFacts { now, hourly };
            match mailbox_op(c, me, &[], op, super::super::mls_store::NO_FAULT).unwrap() {
                MessageDbReply::Mailbox(MailboxDbReply::Queue(facts)) => facts
                    .devices
                    .iter()
                    .map(|f| f.last_seen_ms.unwrap())
                    .collect::<Vec<_>>(),
                _ => panic!("not facts"),
            }
        };
        assert_eq!(facts(&mut c, None), [now + 2 * day, now - 3, now - 5]);
        assert_eq!(facts(&mut c, Some(vec![session])), [now, now, now - 5]);
    }
}
