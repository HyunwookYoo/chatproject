//! Own-device sync of the account actor (M6, spec 6.1–6.3, frame kind 18).
//!
//! Every device logs the kind 17 frames it accepted or sent (`message/mailbox_store.rs`). When a
//! session with another device of this account becomes ready (whichever side dialed), when that
//! device sends `Notify`, and on `mailbox_sync_now`, this device pulls the other's log from where
//! it stopped: one `SyncReq` per page, its entries processed in `seq` order through the M5
//! receive paths (`receive_app`, `mls_request`) under the device that originally sent them. The
//! holder's cursor (`Pulled`) moves only once a whole page is processed and stored; a page cut
//! short is pulled again, and what it stored already is filtered by `processed_ct`.
//!
//! An `App` entry this device cannot open (spec 6.3) is asked for as plaintext (`PlainReq`) once
//! its page is processed; the holder answers only a current device of this account. The record
//! is stored under the message's logical key, with no receipt; `NoPlain` (the holder no longer
//! has it) skips the entry. The page is done only when every such entry is resolved.
//!
//! An `App` entry of a conversation with somebody who is not a contact here yet (spec 6.5) is
//! asked for in the same way, but only the key of its text is kept. A pull that got to the end of
//! the log asks its holder (`TextReq`) for the texts whose contact is here by then, and a contact
//! that is added makes such a pull. What this device deleted as a contact is not asked for.
//!
//! The requests run in spawned tasks and come back as `Input::Mailbox`, like kind 17 requests:
//! both devices pull from each other at once, so an actor turn waiting on the other would wait
//! for a turn waiting on it. One pull per device at a time. A device that answered `Refused`, or
//! sent a page out of order, is not pulled from again over that session.
//!
//! Notifications (`CoreEvent::Notify`): a pull, once it ends, reports per conversation the texts
//! from the other account it stored that are still unread, and the conversations whose messages
//! it found read on another own device (spec 6.4: the app clears or updates their notification);
//! a text received directly, or my read sent directly, is reported on its own at once. Each
//! text a pull stores is marked for that in the transaction that stores it (Ruling 35), so what
//! a run stored and died before reporting is reported after it starts again: with the next pull
//! from that device that ends, or `RESTART_NOTIFY_MS` after the start.
//!
//! A pull that fails short of the end of the log (no answer, `Busy`, storage) is tried again
//! after a back-off, `PULL_RETRY_MIN_MS` doubling to `PULL_RETRY_MAX_MS` (final review I1).
//!
//! Outbox handoff (spec 7): when the app goes to the background (`mailbox_background`), and
//! once a session with another own device is ready and its pull is done, this device hands the
//! sealed ciphertexts of its undelivered messages to its mailbox devices (Ruling 12: only the
//! devices recorded as mailboxes). A mailbox retries each as it is (kind 17 `App` to the peer,
//! back-off capped at `MAILBOX_MAX_DELAY_MS`) and logs how it ended as a note for the origin:
//! `Delivered`, or `HandoffStop` when the peer could not open it, which the origin takes as its
//! own decrypt failure (only the origin re-encrypts). A peer without the group or
//! this contact is tried again. After `REFUSED_TRIES` refusals what is no message here (a push
//! handle, a queue address, or a text that this device only has the ciphertext of) goes once an
//! hour. The origin keeps retrying too; the peer drops the duplicate.
//!
//! The mailbox role (spec 8.4): a device set as a mailbox (`set_mailbox`) tells my other devices
//! with `Announce`, when it changes and on every session with one that becomes ready, again
//! until that device took it (one at a time per device), and never a contact. What they announce is recorded (`mailbox_device`): it is where handoffs go, which
//! of my devices `mailbox_sync_now` dials first, and what `ConnectionSnapshot::mailbox_ok`
//! reports. A mailbox takes handoffs only while it is one (what it took it tries until settled),
//! and records its uptime every `UPTIME_EVERY_MS`.
//!
//! The verdict (M8 spec 5): every `VERDICT_EVERY_MS`, a mailbox works out from its uptime
//! whether it qualifies, and every device works out from what it knows of my devices whether
//! the account has a qualified mailbox (`mailbox/verdict.rs`). The verdict is worked out again
//! sooner only when what it is made of changes: this device's role, or what a received
//! `Announce` or a session says of a device in a way that counts (`changes_verdict`). The
//! hourly run first sees again my devices whose session is still open, so a long session keeps
//! its device counted. A changed qualification is announced like a changed role.
mod retry;

use super::mls::{Origin, Via};
use super::*;
use crate::account::{
    auth,
    connection::{Input, Session},
};
use crate::history::wire::HistoryFrame;
use crate::mailbox::verdict::{
    self, MailboxFact, QueueMode, VERDICT_EVERY_MS, Verdict, changes_verdict, qualifies,
};
use crate::mailbox::wire::{
    EntryBody, HandoffEntry, LogEntry, MailboxFrame, MailboxReply, PlainRecord, handoff_batches,
};
use crate::message::{
    mailbox_store::{HandoffOutcome, MailboxDbOp, MailboxDbReply, QueueFacts},
    store::{MessageDbOp, MessageDbReply, conversation_id},
    types::{ConversationId, MessageId, MessageKey},
};
use crate::mls::group::{CLASS_FUTURE_EPOCH, CLASS_NO_GROUP};
use crate::mls::wire::{MlsFrame, MlsReply};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};

pub(super) const REQUEST_TIMEOUT: Duration = Duration::from_secs(5);
/// Another own device is told about new log entries at most this often. A `Notify` it did not
/// take (no answer, `Busy`, `Refused`) is sent again after this long, doubling with each such
/// answer in a row up to `PULL_RETRY_MAX_MS`.
const NOTIFY_GAP_MS: u64 = 200;
/// The log is pruned at least this often (Ruling 11), on every device.
const PRUNE_EVERY_MS: u64 = 3_600_000;
/// A peer without a session is dialed for the ciphertexts handed over for it at most this often.
const HANDOFF_DIAL_GAP_MS: u64 = 30_000;
/// A mailbox records that it is up this often.
const UPTIME_EVERY_MS: u64 = 60_000;
/// A pull that failed (no answer, `Busy`, storage) is tried again after this long, doubling
/// with each failure in a row up to `PULL_RETRY_MAX_MS`.
const PULL_RETRY_MIN_MS: u64 = 1_000;
const PULL_RETRY_MAX_MS: u64 = 30_000;
/// A connection that answers no pull and no `Notify` (`Runtime::unanswered`) is closed. The next one with the same
/// device not before this long, doubling up to `REDIAL_MAX_MS`: a slow device keeps its session.
const REDIAL_MIN_MS: u64 = 60_000;
const REDIAL_MAX_MS: u64 = 600_000;
/// Texts a run stored from another own device's log and died before notifying (Ruling 35) are
/// notified with the next pull from that device that ends, or this long after the start when no
/// pull from it runs by then.
const RESTART_NOTIFY_MS: u64 = 60_000;
/// An `Announce` my other device did not take (`Busy`, no answer) is sent again after a
/// back-off, `ANNOUNCE_RETRY_MIN_MS` doubling with each failure in a row up to
/// `ANNOUNCE_RETRY_MAX_MS`. An M6 device answers `Busy` to the four-field form it cannot read,
/// for as long as the session lasts: the cap keeps that to one `Announce` per 5 minutes.
const ANNOUNCE_RETRY_MIN_MS: u64 = 5_000;
const ANNOUNCE_RETRY_MAX_MS: u64 = 300_000;
/// A session whose pull was answered `Refused` or broke the order rules is not synced over for
/// `STOPPED_RETRY_MIN_MS`, doubling with each such stop in a row from the same device up to
/// `STOPPED_RETRY_MAX_MS`; then that device is pulled from again (user decision 2026-11-16: a
/// device that refused right after a join serves the new device a moment later).
const STOPPED_RETRY_MIN_MS: u64 = 5_000;
const STOPPED_RETRY_MAX_MS: u64 = 300_000;

/// What an `Announce` says: whether this device is a mailbox, its own-device push handle,
/// whether it qualifies.
type Told = (bool, Option<Vec<u8>>, bool);

/// A handed-off ciphertext's row: the device that handed it over, conversation, message.
type HandoffKey = (InstallationId, ConversationId, MessageId);

#[derive(Default)]
pub(crate) struct Runtime {
    /// Own devices to pull from at the next poll.
    due: BTreeSet<InstallationId>,
    /// Pulls running, by the device whose log is pulled.
    pulls: BTreeMap<InstallationId, Pull>,
    /// The lifecycle ticket and bound endpoint's epoch at the last poll, and my other
    /// devices ready then or lost while their pull is still running.
    ready: (u64, Option<u64>, BTreeSet<InstallationId>),
    /// Last back-off and pending timer, cleared after a complete pull.
    retry: BTreeMap<InstallationId, retry::Retry>,
    /// Per own device: when a connection may next be closed by `unanswered`, and that wait.
    redial: BTreeMap<InstallationId, (u64, u64)>,
    /// Connections (`stable_id`) this device stopped syncing over for now (`Refused`, or a page
    /// that broke the order rules): the device, and the scheduler time it is pulled from again.
    stopped: BTreeMap<usize, (InstallationId, u64)>,
    /// Per own device: the last wait of `stopped` (`STOPPED_RETRY_MIN_MS` doubling). Gone once a
    /// pull from it gets to the end.
    stop_delay: BTreeMap<InstallationId, u64>,
    /// The log's head (largest seq handed out) after the last storage operation.
    pub(super) head: u64,
    /// Per own device: the head it took from a `Notify`, and the next `Notify` to it.
    notified: BTreeMap<InstallationId, Notified>,
    /// The readers of the log last given to the store (`Devices`): also one that is not in the list yet.
    pub(super) devices: Option<Vec<InstallationId>>,
    /// Scheduler time of the next prune.
    prune_at: u64,
    /// Scheduler time the texts marked for notification by an earlier run are notified, those
    /// of holders no pull runs from then (`None`: not started; `u64::MAX`: done).
    restart_notify_at: Option<u64>,
    /// A session with another own device became ready: what is not delivered goes to the
    /// mailboxes among them once no pull runs (what a pull brings may settle some of it first).
    handoff_due: bool,
    /// Handed-off ciphertexts being tried now.
    sending: BTreeSet<HandoffKey>,
    /// Handed-off ciphertexts (SHA-256) a peer without their group, or without this contact, refused,
    /// and how often since the start.
    refused: BTreeMap<HandoffKey, ([u8; 32], u64)>,
    /// Scheduler time handed-off ciphertexts are next due (`None`: read the table to know;
    /// `u64::MAX`: none is).
    handoff_at: Option<u64>,
    /// Peers whose session became ready: what was handed over for them is due now.
    woken: BTreeSet<PeerId>,
    /// Per peer, when its devices were last dialed for what was handed over for it.
    dialed: BTreeMap<PeerId, u64>,
    /// This device is set as a mailbox (`None`: read at the next poll).
    enabled: Option<bool>,
    /// My devices recorded as mailboxes (`None`: read at the next poll).
    mailboxes: Option<BTreeSet<InstallationId>>,
    /// What each of my other devices took from this one's last `Announce` (whether this one is
    /// a mailbox, its own-device push handle), over its current session. A device whose entry
    /// differs from what holds now is told at the next poll, one `Announce` at a time, until it
    /// takes it: a lost or `Busy` answer is not the end (e2e m7 run 2).
    told: BTreeMap<InstallationId, Told>,
    /// Own devices an `Announce` is on its way to.
    telling: BTreeSet<InstallationId>,
    /// Own devices whose last `Announce` was not taken: the scheduler time they are told again,
    /// the back-off that wait was, and what that `Announce` said (a changed value is told at
    /// once, with the back-off from the start).
    tell_at: BTreeMap<InstallationId, (u64, u64, Told)>,
    /// Scheduler time this device, while a mailbox, next records that it is up.
    uptime_at: u64,
    /// This device's qualification as last worked out (`None`: not yet since the start).
    qualified: Option<bool>,
    /// The verdict as last worked out (`None`: work it out at the next poll).
    verdict: Option<Verdict>,
    /// Scheduler time the qualification and the verdict are next worked out.
    judge_at: u64,
    /// My devices with a session that became ready since the last poll (seen, spec 5.1).
    seen: BTreeSet<InstallationId>,
    /// Verdicts worked out since this core started.
    #[cfg(all(feature = "test-hooks", debug_assertions))]
    verdicts: u64,
    /// Each `Announce` sent: to which device, whether it said mailbox and qualified.
    #[cfg(all(feature = "test-hooks", debug_assertions))]
    announces: Vec<(InstallationId, bool, bool)>,
    /// The devices the last `mailbox_sync_now` dialed, in order.
    #[cfg(all(feature = "test-hooks", debug_assertions))]
    sync_dials: Vec<InstallationId>,
    /// Each handed-off ciphertext sent: scheduler time and SHA-256 of the ciphertext.
    #[cfg(all(feature = "test-hooks", debug_assertions))]
    handoff_sends: Vec<(u64, [u8; 32])>,
    /// After this many texts stored by pulls, processing stops as if the device died there.
    #[cfg(all(feature = "test-hooks", debug_assertions))]
    halt_after: Option<u64>,
    #[cfg(all(feature = "test-hooks", debug_assertions))]
    stored: u64,
    /// After this many pages stored by pulls, processing stops as if the device died there.
    #[cfg(all(feature = "test-hooks", debug_assertions))]
    halt_after_pages: Option<u64>,
    #[cfg(all(feature = "test-hooks", debug_assertions))]
    pages: u64,
    #[cfg(all(feature = "test-hooks", debug_assertions))]
    halted: bool,
    /// Entries skipped because their holder had no plaintext record for them (`NoPlain`).
    #[cfg(all(feature = "test-hooks", debug_assertions))]
    missing: u64,
    /// Notifications published with a new message, and those new messages summed.
    #[cfg(all(feature = "test-hooks", debug_assertions))]
    alerts: u64,
    #[cfg(all(feature = "test-hooks", debug_assertions))]
    alerted_messages: u64,
    /// Sync is paused: no upkeep, pulls or `Notify`, and requests are answered `Busy`.
    #[cfg(all(feature = "test-hooks", debug_assertions))]
    held: bool,
    /// Page requests still to fail as timed out, without being sent.
    #[cfg(all(feature = "test-hooks", debug_assertions))]
    fail_pulls: u32,
    #[cfg(all(feature = "test-hooks", debug_assertions))]
    pause_page: Option<oneshot::Sender<oneshot::Sender<()>>>,
    /// Page requests from my other devices still to answer `Refused`.
    #[cfg(all(feature = "test-hooks", debug_assertions))]
    refuse_pulls: u32,
    /// How sessions with my other devices came about and how pulls ended (e2e m7).
    #[cfg(all(feature = "test-hooks", debug_assertions))]
    trace: SyncTrace,
}

impl Runtime {
    /// The `Announce` saying `told` was not taken by `installation`: it is told again after a
    /// back-off twice the last one for the same value (`ANNOUNCE_RETRY_MIN_MS` the first time),
    /// at most `ANNOUNCE_RETRY_MAX_MS`.
    fn tell_later(&mut self, installation: InstallationId, told: Told, now: u64) {
        let delay = match self.tell_at.get(&installation) {
            Some((_, last, tried)) if *tried == told => {
                last.saturating_mul(2).min(ANNOUNCE_RETRY_MAX_MS)
            }
            _ => ANNOUNCE_RETRY_MIN_MS,
        };
        self.tell_at
            .insert(installation, (now.saturating_add(delay), delay, told));
    }
    pub(super) fn halted(&self) -> bool {
        #[cfg(all(feature = "test-hooks", debug_assertions))]
        {
            self.halted
        }
        #[cfg(not(all(feature = "test-hooks", debug_assertions)))]
        {
            false
        }
    }
    pub(super) fn held(&self) -> bool {
        #[cfg(all(feature = "test-hooks", debug_assertions))]
        {
            self.held
        }
        #[cfg(not(all(feature = "test-hooks", debug_assertions)))]
        {
            false
        }
    }
}

/// What another own device was told of this log's head.
#[derive(Default)]
struct Notified {
    /// The largest head it answered `Ok` to.
    told: u64,
    /// A `Notify` is on its way to it: no other is sent until it is answered.
    sending: bool,
    /// Scheduler time the next `Notify` may be sent.
    at: u64,
    /// The last wait after a `Notify` it did not take (0: its last answer was `Ok`).
    delay: u64,
}

struct Pull {
    /// The session's connection.
    conn: usize,
    /// Conversations whose messages this pull found read on another own device.
    read: BTreeSet<ConversationId>,
    /// Another pull was asked for while this one ran.
    again: bool,
}

/// The answer to one exchange of a running pull.
pub(crate) struct MailboxEvent {
    ticket: u64,
    holder: InstallationId,
    conn: usize,
    step: Step,
}

enum Step {
    /// The answer to `SyncReq { since_seq: since }`.
    Page {
        since: u64,
        /// The session's count of `unanswered` when it was sent.
        seen: u32,
        answer: Result<MailboxReply, ErrorCode>,
    },
    /// The answers to the `PlainReq`s for a processed page's unopened entries, in order, up to
    /// the first one that did not resolve its entry.
    Plain {
        page: Resolving,
        answers: Vec<Result<MailboxReply, ErrorCode>>,
    },
    /// The answers to the `TextReq`s for `asked`, in order, up to the first one that did not
    /// resolve its text.
    Texts {
        asked: Vec<MessageKey>,
        answers: Vec<Result<MailboxReply, ErrorCode>>,
    },
    /// The answer of my other device (the event's `holder`) to an `Announce` saying `told`.
    Announced {
        told: Told,
        answer: Result<MailboxReply, ErrorCode>,
    },
    /// The answer of my other device (the event's `holder`) to a `Notify` saying `head`.
    Notified {
        head: u64,
        /// As in `Page`.
        seen: u32,
        answer: Result<MailboxReply, ErrorCode>,
    },
    /// The answer of my other device to `asked` (`manager/history.rs`).
    History {
        asked: HistoryFrame,
        answer: Result<MailboxReply, ErrorCode>,
    },
    /// The answer of my other device about the contacts `asked` (`manager/names.rs`).
    Names {
        asked: BTreeSet<PeerId>,
        answer: Result<MailboxReply, ErrorCode>,
    },
    /// The peer's answer to one attempt of a handed-off ciphertext (`grant`: the session it
    /// went over; the event's `holder` is that session's device).
    Handoff {
        key: HandoffKey,
        ct_hash: [u8; 32],
        session: Box<Session>,
        answer: Result<MlsReply, ErrorCode>,
    },
}

impl MailboxEvent {
    pub(super) fn history(
        ticket: u64,
        session: &Session,
        asked: HistoryFrame,
        answer: Result<MailboxReply, ErrorCode>,
    ) -> Self {
        Self {
            ticket,
            holder: session.grant.installation,
            conn: session.conn.stable_id(),
            step: Step::History { asked, answer },
        }
    }
    pub(super) fn names(
        ticket: u64,
        session: &Session,
        asked: BTreeSet<PeerId>,
        answer: Result<MailboxReply, ErrorCode>,
    ) -> Self {
        Self {
            ticket,
            holder: session.grant.installation,
            conn: session.conn.stable_id(),
            step: Step::Names { asked, answer },
        }
    }
}

/// A processed page waiting for the plaintext records of the entries it could not open.
struct Resolving {
    next_seq: u64,
    more: bool,
    unopened: Vec<Unopened>,
}

/// What one processed page left.
pub(super) struct PullSummary {
    /// The `App` entries this device could not open (spec 6.3).
    pub unopened: Vec<Unopened>,
}

/// An `App` entry this device could not open: what its plaintext record must match.
pub(super) struct Unopened {
    seq: u64,
    conversation: ConversationId,
    sender_peer: PeerId,
    sender_install: InstallationId,
    /// SHA-256 of its ciphertext, the payload hash of the text it carries.
    ct_hash: [u8; 32],
}

impl Unopened {
    /// The holder's record is of the message this entry carries, as far as the entry tells.
    fn matches(&self, record: &PlainRecord) -> bool {
        record.conversation == self.conversation
            && record.sender_peer == self.sender_peer
            && record.sender_install == self.sender_install
    }
}

/// How a pull ended.
#[derive(Clone, Copy)]
enum Ended {
    /// At the end of the log.
    Done,
    /// Short of it, for now (no answer, `Busy`, storage, the session gone).
    Failed,
    /// No more over that session (`Refused`, a page out of order).
    Stopped,
}

/// What became of one log entry.
enum Entry {
    /// Processed: stored, applied, already known, or nothing this device can use.
    Taken,
    /// An `App` frame this device could not open.
    Unopened(Unopened),
}

/// One kind 18 request/response exchange on an authenticated session.
pub(super) async fn exchange(session: &Session, body: &[u8]) -> Result<MailboxReply, ErrorCode> {
    tokio::time::timeout(REQUEST_TIMEOUT, exchange_open(session, body))
        .await
        .unwrap_or(Err(ErrorCode::NetworkTimeout))
}
/// The same without a limit of time.
pub(super) async fn exchange_open(
    session: &Session,
    body: &[u8],
) -> Result<MailboxReply, ErrorCode> {
    if session.conn.close_reason().is_some() {
        return Err(ErrorCode::TransportFailed);
    }
    #[cfg(all(feature = "test-hooks", debug_assertions))]
    {
        use std::sync::atomic::Ordering::{AcqRel, Acquire};
        if session.lose.fetch_update(AcqRel, Acquire, |n| n.checked_sub(1)).is_ok() {
            session.conn.closed().await;
            return Err(ErrorCode::TransportFailed);
        }
    }
    let (mut send, mut recv) = session
        .conn
        .open_bi()
        .await
        .map_err(|_| ErrorCode::TransportFailed)?;
    auth::write_frame(&mut send, body)
        .await
        .map_err(|_| ErrorCode::TransportFailed)?;
    send.finish().map_err(|_| ErrorCode::TransportFailed)?;
    let reply = session
        .answer(&mut recv, 61_440)
        .await
        .map_err(|_| ErrorCode::PeerNotConnected)?;
    let inner =
        auth::payload(&reply, crate::mailbox::KIND).map_err(|_| ErrorCode::InvalidMessage)?;
    MailboxReply::decode(&inner).map_err(|_| ErrorCode::InvalidMessage)
}

/// A `SyncResp` keeps the page rules: entries in strictly ascending `seq`, none below the
/// request, `next_seq` past the last one; an empty page ends the log.
fn page_in_order(entries: &[LogEntry], since: u64, next_seq: u64, more: bool) -> bool {
    let mut floor = since;
    for entry in entries {
        if entry.seq < floor {
            return false;
        }
        let Some(next) = entry.seq.checked_add(1) else {
            return false;
        };
        floor = next;
    }
    if entries.is_empty() {
        !more && next_seq >= since
    } else {
        next_seq >= floor
    }
}

/// A storage failure that ends the request rather than being answered `Busy`.
pub(super) fn fatal(error: &CoreError) -> bool {
    matches!(
        error.code,
        ErrorCode::AccountRestricted | ErrorCode::StorageLocked
    )
}

/// This account's devices other than this one that are not revoked, sorted.
pub(super) fn other_devices(local: &LocalAccount) -> Option<Vec<InstallationId>> {
    let record = local.records.accepted.as_ref()?;
    let me = local.device.installation_id();
    let mut others: Vec<InstallationId> = record
        .record
        .devices
        .iter()
        .map(|d| d.installation_id)
        .filter(|i| {
            *i != me
                && !local
                    .records
                    .tombstones
                    .iter()
                    .any(|t| t.target_installation == *i)
        })
        .collect();
    others.sort();
    Some(others)
}

/// The devices that this one keeps its log for: `other_devices`, and each one that has this account's keys
/// and waits for the list with it, as long as that link can still be finished. Nothing goes to such a device
/// before the list has it (`mailbox_peer`).
fn log_readers(local: &LocalAccount) -> Option<Vec<InstallationId>> {
    use crate::account::pair::transaction::Stage;
    let mut readers = other_devices(local)?;
    let records = &local.records;
    let accepted = records.accepted.as_ref()?;
    for link in local.pairs.existing.iter().filter(|t| t.stage != Stage::Observed) {
        let Some(device) = link.receipt.as_ref().map(|r| r.installation) else { continue };
        let put = records.pending.iter().any(|p| Some(p.signed.hash) == link.publication);
        let revoked = records.tombstones.iter().any(|t| t.target_installation == device);
        if (put || link.approves(accepted)) && !revoked && !readers.contains(&device) {
            readers.push(device);
        }
    }
    readers.sort();
    Some(readers)
}

#[cfg(all(feature = "test-hooks", debug_assertions))]
pub(crate) enum MailboxTest {
    /// Sends one kind 18 request to `installation` and waits for the answer.
    Exchange(InstallationId, MailboxFrame),
    /// Stops all sync processing after this many texts stored by pulls.
    HaltAfter(u64),
    /// Stops all sync processing once pulls stored this many pages (their cursors moved).
    HaltAfterPages(u64),
    /// Pauses (or resumes) sync: no upkeep, pulls or `Notify`; requests answered `Busy`.
    Hold(bool),
    /// The next this many page requests of pulls fail as timed out, without being sent.
    FailPulls(u32),
    /// No answer comes any more on the sessions there are with this device.
    Mute(InstallationId),
    /// This many more requests get lost on the sessions there are with this device.
    Lose(InstallationId, u32),
    PausePage(oneshot::Sender<oneshot::Sender<()>>),
    /// The next this many page requests from my other devices are answered `Refused`.
    RefusePulls(u32),
    Counters,
    /// My other devices with a ready session now.
    OwnSessions,
    OwnConnections,
    /// The person calls these contacts so, as `rename_contact` in one commit.
    Rename(Vec<(PeerId, String)>),
    /// The requests about names sent since the start.
    NameAsks,
    /// Each read clear decided (M7 spec 7): my other devices with a ready session then, and the
    /// `read` items pushed.
    ReadClears,
    HandoffSends,
    Announces,
    SyncDials,
    SyncTrace,
    /// e2e m8: this device's uptime records become `permille` with `recorded_ms` recorded, and
    /// its qualification is worked out at the next poll.
    SeedUptime { permille: u32, recorded_ms: u64 },
    Verdicts,
}
#[cfg(all(feature = "test-hooks", debug_assertions))]
pub(crate) enum MailboxTestReply {
    Reply(MailboxReply),
    Done,
    Counters(MailboxCounters),
    Sends(Vec<(u64, [u8; 32])>),
    Announces(Vec<(InstallationId, bool, bool)>),
    Verdicts(u64),
    Sessions(Vec<InstallationId>),
    Connections(usize),
    NameAsks(Vec<(InstallationId, usize)>),
    ReadClears(Vec<(u32, u32)>),
    Dials(Vec<InstallationId>),
    Trace(SyncTrace),
}

/// Since this core started (e2e m7 `read_cleared`): dials of my other devices that came back
/// installed or failed, connections from them accepted or refused (each with the last failure's
/// code and, for an authentication refusal, the check that refused it: `auth::AuthCheck::name`),
/// and pulls started and how they ended.
#[cfg(all(feature = "test-hooks", debug_assertions))]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SyncTrace {
    pub dials_ok: u64,
    pub dials_failed: u64,
    pub dial_error: Option<ErrorCode>,
    pub dial_check: Option<&'static str>,
    pub accepts_ok: u64,
    pub accepts_failed: u64,
    pub accepts_superseded: u64,
    pub accept_error: Option<ErrorCode>,
    pub accept_check: Option<&'static str>,
    pub pulls: u64,
    pub pulls_done: u64,
    pub pulls_failed: u64,
    pub pulls_stopped: u64,
    /// Connections closed because pulls or `Notify`s got no answer (`Runtime::unanswered`).
    pub silent: u64,
    /// Why the last failed pull failed (`pull_failed`), and the code of the last request that
    /// failed.
    pub pull_failure: Option<&'static str>,
    pub pull_error: Option<ErrorCode>,
    /// How sessions with my other devices ended, read from the registry's trace when asked.
    pub own: crate::account::connection::SessionEnds,
}

#[cfg(all(feature = "test-hooks", debug_assertions))]
impl SyncTrace {
    fn accept(&mut self, result: &Result<(), CoreError>, close: &str, ready: bool) {
        match result {
            Ok(()) => self.accepts_ok += 1,
            // Only the interrupted wire exchange of a duplicate. Never suppress a specific
            // authentication refusal or infer readiness from the peer's close reason.
            Err(error) if ready && close == "peer_simultaneous_dial"
                && *error == crate::account::wire::invalid() =>
            {
                self.accepts_superseded += 1;
            }
            Err(error) => {
                self.accepts_failed += 1;
                self.accept_error = Some(error.code);
                self.accept_check = auth::AuthCheck::of(error).map(auth::AuthCheck::name);
            }
        }
    }
}

#[cfg(all(test, feature = "test-hooks", debug_assertions))]
#[test]
fn simultaneous_accept_requires_a_surviving_session_and_no_auth_refusal() {
    let mut trace = SyncTrace::default();
    let interrupted = Err(crate::account::wire::invalid());
    let duplicate = "peer_simultaneous_dial";
    trace.accept(&interrupted, duplicate, false);
    trace.accept(&interrupted, "peer_other", true);
    let refused = Err(CoreError::new(ErrorCode::AuthFailed, "account auth refused: proof"));
    trace.accept(&refused, duplicate, true);
    assert_eq!(trace.accepts_failed, 3);
    assert_eq!(trace.accept_check, Some("proof"));
    trace.accept(&interrupted, duplicate, true);
    assert_eq!(trace.accepts_failed, 3);
    assert_eq!(trace.accept_check, Some("proof"));
    assert_eq!(trace.accepts_ok, 0);
    assert_eq!(trace.accepts_superseded, 1);
}

/// What own-device sync counted since this core started (for the M6 results).
#[cfg(all(feature = "test-hooks", debug_assertions))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MailboxCounters {
    /// Entries this device could not open whose holder had no plaintext record (spec 6.3: the
    /// message is missing here). Unopened receipt entries are counted too: a receipt has no
    /// plaintext record.
    pub missing: u64,
    /// `CoreEvent::Notify` events published with at least one new message (an alerting
    /// notification; an update with no new message is not one).
    pub notifications: u64,
    /// The new messages of those events, summed (`NotifyItem::new_messages`).
    pub notified: u64,
}

#[cfg(all(feature = "test-hooks", debug_assertions))]
impl AccountHandle {
    async fn mailbox_test(&self, test: MailboxTest) -> Result<MailboxTestReply, CoreError> {
        self.send(|reply| Command::MailboxTest(test, reply)).await
    }
    /// Sends `frame` to `installation` (any account) over the ready session with it and returns
    /// the answer (5 s limit).
    pub async fn mailbox_test_exchange(
        &self,
        installation: InstallationId,
        frame: MailboxFrame,
    ) -> Result<MailboxReply, CoreError> {
        match self
            .mailbox_test(MailboxTest::Exchange(installation, frame))
            .await?
        {
            MailboxTestReply::Reply(reply) => Ok(reply),
            _ => unreachable!(),
        }
    }
    pub async fn mailbox_test_counters(&self) -> Result<MailboxCounters, CoreError> {
        match self.mailbox_test(MailboxTest::Counters).await? {
            MailboxTestReply::Counters(counters) => Ok(counters),
            _ => unreachable!(),
        }
    }
    /// A crash in the middle of a sync: once pulls stored `texts` texts, this core stops
    /// processing them (no cursor moves, no notification) until it is restarted.
    pub async fn mailbox_test_halt_after(&self, texts: u64) -> Result<(), CoreError> {
        self.mailbox_test(MailboxTest::HaltAfter(texts))
            .await
            .map(|_| ())
    }
    /// A crash between pages: once pulls stored `pages` pages (and moved their cursors), this
    /// core stops processing (no further page, no notification) until it is restarted.
    pub async fn mailbox_test_halt_after_pages(&self, pages: u64) -> Result<(), CoreError> {
        self.mailbox_test(MailboxTest::HaltAfterPages(pages))
            .await
            .map(|_| ())
    }
    /// Pauses own-device sync on this core (no storage work for it, requests answered
    /// `Busy`), or resumes it.
    pub async fn mailbox_test_hold(&self, hold: bool) -> Result<(), CoreError> {
        self.mailbox_test(MailboxTest::Hold(hold)).await.map(|_| ())
    }
    /// My other devices this core has a ready session with now.
    pub async fn mailbox_test_own_sessions(&self) -> Result<Vec<InstallationId>, CoreError> {
        match self.mailbox_test(MailboxTest::OwnSessions).await? {
            MailboxTestReply::Sessions(sessions) => Ok(sessions),
            _ => unreachable!(),
        }
    }
    /// The open connections with my other devices: two with one device after both dialed.
    pub async fn mailbox_test_own_connections(&self) -> Result<usize, CoreError> {
        match self.mailbox_test(MailboxTest::OwnConnections).await? {
            MailboxTestReply::Connections(count) => Ok(count),
            _ => unreachable!(),
        }
    }
    /// Renames all of these contacts at once.
    pub async fn contact_test_rename(&self, names: Vec<(PeerId, String)>) -> Result<(), CoreError> {
        self.mailbox_test(MailboxTest::Rename(names)).await.map(|_| ())
    }
    /// Each request about names this device sent, in order: to which device, about how many contacts.
    pub async fn contact_test_name_asks(&self) -> Result<Vec<(InstallationId, usize)>, CoreError> {
        match self.mailbox_test(MailboxTest::NameAsks).await? {
            MailboxTestReply::NameAsks(asks) => Ok(asks),
            _ => unreachable!(),
        }
    }
    /// Each read clear this core decided, in order: my other devices with a ready session at
    /// that moment, and the `read` items it pushed (M7 spec 7).
    pub async fn push_test_read_clears(&self) -> Result<Vec<(u32, u32)>, CoreError> {
        match self.mailbox_test(MailboxTest::ReadClears).await? {
            MailboxTestReply::ReadClears(clears) => Ok(clears),
            _ => unreachable!(),
        }
    }
    /// How sessions with my other devices came about and how pulls ended, since this core
    /// started.
    pub async fn mailbox_test_sync_trace(&self) -> Result<SyncTrace, CoreError> {
        match self.mailbox_test(MailboxTest::SyncTrace).await? {
            MailboxTestReply::Trace(trace) => Ok(trace),
            _ => unreachable!(),
        }
    }
    /// The next `requests` page requests of this core's pulls fail as a timeout would, without
    /// being sent.
    pub async fn mailbox_test_fail_pulls(&self, requests: u32) -> Result<(), CoreError> {
        self.mailbox_test(MailboxTest::FailPulls(requests))
            .await
            .map(|_| ())
    }
    /// The link with my device `installation` goes one way from now on: it stays open, and no
    /// answer comes over it. A new one works.
    pub async fn mailbox_test_mute(&self, installation: InstallationId) -> Result<(), CoreError> {
        self.mailbox_test(MailboxTest::Mute(installation)).await.map(|_| ())
    }
    /// The next `requests` mailbox requests to my device `installation` get lost on the link there is
    /// now, which stays open.
    pub async fn mailbox_test_lose(&self, installation: InstallationId, requests: u32) -> Result<(), CoreError> {
        self.mailbox_test(MailboxTest::Lose(installation, requests)).await.map(|_| ())
    }
    /// Hold the next page answer, or the plaintext answers for a page, before the actor sees it,
    /// until the returned sender is dropped.
    pub async fn mailbox_test_pause_page(
        &self,
    ) -> Result<oneshot::Receiver<oneshot::Sender<()>>, CoreError> {
        let (entered, waiting) = oneshot::channel();
        self.mailbox_test(MailboxTest::PausePage(entered)).await?;
        Ok(waiting)
    }
    /// The next `requests` page requests from my other devices are answered `Refused`.
    pub async fn mailbox_test_refuse_pulls(&self, requests: u32) -> Result<(), CoreError> {
        self.mailbox_test(MailboxTest::RefusePulls(requests))
            .await
            .map(|_| ())
    }
    /// Each attempt this device (as a mailbox) made of a handed-off ciphertext, in order: the
    /// scheduler time it was sent at and the SHA-256 of the ciphertext.
    pub async fn mailbox_test_handoff_sends(&self) -> Result<Vec<(u64, [u8; 32])>, CoreError> {
        match self.mailbox_test(MailboxTest::HandoffSends).await? {
            MailboxTestReply::Sends(sends) => Ok(sends),
            _ => unreachable!(),
        }
    }
    /// Each `Announce` this device sent, in order: to which device, whether it said it is a
    /// mailbox, and whether it said it qualifies.
    pub async fn mailbox_test_announces(
        &self,
    ) -> Result<Vec<(InstallationId, bool, bool)>, CoreError> {
        match self.mailbox_test(MailboxTest::Announces).await? {
            MailboxTestReply::Announces(announces) => Ok(announces),
            _ => unreachable!(),
        }
    }
    /// e2e m8: replaces this device's uptime records so that `permille` of the 7-day window is
    /// up, the earliest record starting `recorded_ms` ago; the qualification is worked out
    /// again at the next poll. Refused when more is up than recorded.
    pub async fn mailbox_test_seed_uptime(
        &self,
        permille: u32,
        recorded_ms: u64,
    ) -> Result<(), CoreError> {
        self.mailbox_test(MailboxTest::SeedUptime {
            permille,
            recorded_ms,
        })
        .await
        .map(|_| ())
    }
    /// How many verdicts this core worked out since it started.
    pub async fn mailbox_test_verdicts(&self) -> Result<u64, CoreError> {
        match self.mailbox_test(MailboxTest::Verdicts).await? {
            MailboxTestReply::Verdicts(n) => Ok(n),
            _ => unreachable!(),
        }
    }
    /// The devices the last `mailbox_sync_now` dialed, in the order it dialed them.
    pub async fn mailbox_test_sync_dials(&self) -> Result<Vec<InstallationId>, CoreError> {
        match self.mailbox_test(MailboxTest::SyncDials).await? {
            MailboxTestReply::Dials(dials) => Ok(dials),
            _ => unreachable!(),
        }
    }
}

impl Manager {
    #[cfg(all(feature = "test-hooks", debug_assertions))]
    pub(super) async fn mailbox_test(
        &mut self,
        test: MailboxTest,
    ) -> Result<MailboxTestReply, CoreError> {
        Ok(match test {
            MailboxTest::Exchange(installation, frame) => {
                // Test only: this actor waits on the answer.
                let session = self
                    .auth
                    .registry
                    .0
                    .lock()
                    .unwrap()
                    .iter()
                    .find(|s| {
                        s.ready
                            && s.grant.installation == installation
                            && s.conn.close_reason().is_none()
                    })
                    .cloned()
                    .ok_or_else(|| unavailable(ErrorCode::PeerNotConnected))?;
                let reply = exchange(&session, &frame.encode())
                    .await
                    .map_err(unavailable)?;
                MailboxTestReply::Reply(reply)
            }
            MailboxTest::HaltAfter(texts) => {
                let mailbox = &mut self.messages.mailbox;
                mailbox.halt_after = Some(texts);
                mailbox.halted = mailbox.stored >= texts;
                MailboxTestReply::Done
            }
            MailboxTest::HaltAfterPages(pages) => {
                self.messages.mailbox.halt_after_pages = Some(pages);
                MailboxTestReply::Done
            }
            MailboxTest::Hold(hold) => {
                self.messages.mailbox.held = hold;
                MailboxTestReply::Done
            }
            MailboxTest::PausePage(entered) => {
                self.messages.mailbox.pause_page = Some(entered);
                MailboxTestReply::Done
            }
            MailboxTest::Mute(installation) => {
                for session in self.own_sessions() {
                    if session.grant.installation == installation {
                        session.muted.store(true, std::sync::atomic::Ordering::Release);
                    }
                }
                MailboxTestReply::Done
            }
            MailboxTest::Lose(installation, requests) => {
                for session in self.own_sessions() {
                    if session.grant.installation == installation {
                        session.lose.store(requests, std::sync::atomic::Ordering::Release);
                    }
                }
                MailboxTestReply::Done
            }
            MailboxTest::FailPulls(requests) => {
                self.messages.mailbox.fail_pulls = requests;
                MailboxTestReply::Done
            }
            MailboxTest::RefusePulls(requests) => {
                self.messages.mailbox.refuse_pulls = requests;
                MailboxTestReply::Done
            }
            MailboxTest::SyncTrace => MailboxTestReply::Trace(SyncTrace {
                own: self.auth.registry.2.lock().unwrap().own,
                ..self.messages.mailbox.trace
            }),
            MailboxTest::Counters => MailboxTestReply::Counters(MailboxCounters {
                missing: self.messages.mailbox.missing,
                notifications: self.messages.mailbox.alerts,
                notified: self.messages.mailbox.alerted_messages,
            }),
            MailboxTest::HandoffSends => {
                MailboxTestReply::Sends(self.messages.mailbox.handoff_sends.clone())
            }
            MailboxTest::OwnSessions => MailboxTestReply::Sessions(
                self.own_sessions()
                    .iter()
                    .map(|s| s.grant.installation)
                    .collect(),
            ),
            MailboxTest::OwnConnections => {
                let own = self.local().map(|local| local.keys.peer_id()).ok();
                let sessions = self.auth.registry.0.lock().unwrap();
                let open = |s: &&Session| Some(s.grant.peer) == own && s.conn.close_reason().is_none();
                MailboxTestReply::Connections(sessions.iter().filter(open).count())
            }
            MailboxTest::Rename(names) => {
                self.rename_contacts(names).await?;
                MailboxTestReply::Done
            }
            MailboxTest::NameAsks => MailboxTestReply::NameAsks(self.messages.names.asks.clone()),
            MailboxTest::ReadClears => {
                MailboxTestReply::ReadClears(self.messages.push.read_clear_log.clone())
            }
            MailboxTest::Announces => {
                MailboxTestReply::Announces(self.messages.mailbox.announces.clone())
            }
            MailboxTest::SyncDials => {
                MailboxTestReply::Dials(self.messages.mailbox.sync_dials.clone())
            }
            MailboxTest::SeedUptime {
                permille,
                recorded_ms,
            } => {
                let request = self.ready()?;
                let op = MailboxDbOp::SeedUptime {
                    permille,
                    recorded_ms,
                    now: self.services.clock.wall_ms(),
                };
                self.mailbox_db(op, request).await?;
                self.messages.mailbox.judge_at = 0;
                MailboxTestReply::Done
            }
            MailboxTest::Verdicts => MailboxTestReply::Verdicts(self.messages.mailbox.verdicts),
        })
    }

    pub(super) async fn mailbox_db(
        &mut self,
        op: MailboxDbOp,
        request: Request,
    ) -> Result<MailboxDbReply, CoreError> {
        match self.message_db(MessageDbOp::Mailbox(op), request).await? {
            MessageDbReply::Mailbox(reply) => Ok(reply),
            _ => Err(unavailable(ErrorCode::InvalidMessage)),
        }
    }

    /// Ready, authorized sessions with this account's other (not revoked) devices, one each.
    pub(super) fn own_sessions(&self) -> Vec<Session> {
        let Ok(own) = self.local().map(|local| local.keys.peer_id()) else {
            return Vec::new();
        };
        self.mls_sessions()
            .into_iter()
            .filter(|s| s.grant.peer == own)
            .collect()
    }

    /// e2e m7: a dial of `peer`'s device came back, installed or not; counted for my devices.
    #[cfg(all(feature = "test-hooks", debug_assertions))]
    pub(super) fn trace_own_dial(&mut self, peer: PeerId, result: &Result<(), CoreError>) {
        if self.local().map(|local| local.keys.peer_id()).ok() != Some(peer) {
            return;
        }
        let trace = &mut self.messages.mailbox.trace;
        match result {
            Ok(()) => trace.dials_ok += 1,
            Err(error) => {
                trace.dials_failed += 1;
                trace.dial_error = Some(error.code);
                trace.dial_check = auth::AuthCheck::of(error).map(auth::AuthCheck::name);
            }
        }
    }

    /// e2e m7: a connection that came in was installed or refused; counted when its endpoint is
    /// one of my other devices.
    #[cfg(all(feature = "test-hooks", debug_assertions))]
    pub(super) fn trace_own_accept(
        &mut self,
        conn: &iroh::endpoint::Connection,
        result: &Result<(), CoreError>,
    ) {
        let remote = *conn.remote_id().as_bytes();
        let Ok(local) = self.local() else { return };
        let Some(device) = local.records.accepted.as_ref().and_then(|record| {
            record.record.devices.iter().find(|d| d.transport_public_key == remote)
        }) else { return };
        let ready = self.ready_session(local.keys.peer_id(), device.installation_id);
        self.messages.mailbox.trace.accept(result, crate::account::connection::close_name(conn), ready);
    }

    /// A session became ready (`install_grant`): with another own device, this device pulls its
    /// log; that device is still sent `Notify` for what it was not told, since it may not take
    /// this session as ready (the dial it lost to this device's own, which it closes); it is told
    /// whether this device is a mailbox (spec 8.4); then what this device has not delivered is
    /// handed over if it is a mailbox (spec 7). With another account, what was handed over to
    /// this device for it is due at once.
    pub(super) fn mailbox_session_ready(&mut self, grant: &auth::AuthGrant) {
        let Ok(local) = self.local() else { return };
        if grant.installation == local.device.installation_id() {
            return;
        }
        if grant.peer != local.keys.peer_id() {
            self.messages.mailbox.woken.insert(grant.peer);
            return;
        }
        let mailbox = &mut self.messages.mailbox;
        mailbox.schedule(grant.installation);
        // A new session: that device is told again whether this one is a mailbox.
        mailbox.told.remove(&grant.installation);
        mailbox.seen.insert(grant.installation);
        mailbox.tell_at.remove(&grant.installation);
        mailbox.handoff_due = true;
    }

    /// This device's mailbox setting and uptime (spec 8.4).
    pub(super) async fn mailbox_state(&mut self) -> Result<MailboxStateView, CoreError> {
        let request = self.ready()?;
        let op = MailboxDbOp::Local {
            now: self.services.clock.wall_ms(),
        };
        match self.mailbox_db(op, request).await? {
            MailboxDbReply::Local {
                enabled,
                first_link_shown,
                uptime_7d_permille,
            } => Ok(MailboxStateView {
                enabled,
                first_link_shown,
                uptime_7d_permille,
            }),
            _ => Err(unavailable(ErrorCode::InvalidMessage)),
        }
    }

    /// Sets this device's mailbox role; my other devices are told at the next poll (one
    /// without a session once its session is ready).
    pub(super) async fn set_mailbox(&mut self, enabled: bool) -> Result<(), CoreError> {
        let request = self.ready()?;
        self.mailbox_db(MailboxDbOp::SetEnabled(enabled), request)
            .await?;
        let mailbox = &mut self.messages.mailbox;
        mailbox.enabled = Some(enabled);
        // Up from now on: recorded at the next poll, and qualified (or not) again with it.
        mailbox.uptime_at = 0;
        mailbox.judge_at = 0;
        Ok(())
    }

    /// The server queue setting, the verdict and this device's uptime (M8 spec 5). The verdict
    /// is the one last worked out (worked out now if none is yet).
    pub(super) async fn queue_state(&mut self) -> Result<QueueStateView, CoreError> {
        let request = self.ready()?;
        let (verdict, facts) = match self.messages.mailbox.verdict {
            Some(verdict) => (verdict, self.queue_facts(None, request).await?),
            None => self.judge(request).await?,
        };
        Ok(QueueStateView {
            services: self.messages.services,
            queue_configured: self.queue_url().is_some(),
            record_relay_configured: cfg!(feature = "push-http") && crate::queue::BUILD_URL.is_some(),
            push_configured: self.push_configured(),
            mode: facts.mode,
            verdict,
            using_queue: self.queue_using(request).await?,
            uptime_7d_permille: facts.uptime_7d_permille,
        })
    }

    /// The verdict as last worked out (`None`: not yet since it last had to be worked out
    /// again), for the queues (`manager/queue/`) to follow.
    pub(super) fn mailbox_verdict(&self) -> Option<Verdict> {
        self.messages.mailbox.verdict
    }

    /// Sets the server queue setting (M8 spec 5.3). The verdict does not depend on it; the
    /// queues follow it at the next poll.
    pub(super) async fn set_queue_mode(&mut self, mode: QueueMode) -> Result<(), CoreError> {
        let request = self.ready()?;
        self.mailbox_db(MailboxDbOp::SetQueueMode(mode), request)
            .await?;
        self.queue_changed();
        Ok(())
    }

    pub(super) async fn load_service_settings(&mut self, request: Request) -> Result<(), CoreError> {
        let settings = if self.local().is_ok() {
            let op = MessageDbOp::Mailbox(MailboxDbOp::ServiceSettings);
            match self.message_repo()?.operation(op).await? {
                MessageDbReply::Mailbox(MailboxDbReply::ServiceSettings(settings)) => settings,
                _ => return Err(unavailable(ErrorCode::InvalidMessage)),
            }
        } else {
            ServiceSettings::default()
        };
        if !self.current(request) {
            return Err(unavailable(ErrorCode::StorageLocked));
        }
        self.apply_service_settings(settings).await
    }

    pub(super) async fn set_service_settings(&mut self, settings: ServiceSettings) -> Result<(), CoreError> {
        let request = self.ready()?;
        self.mailbox_db(MailboxDbOp::SetServiceSettings(settings), request).await?;
        self.apply_service_settings(settings).await
    }

    async fn apply_service_settings(&mut self, settings: ServiceSettings) -> Result<(), CoreError> {
        self.services.record_relay_disabled.store(!settings.record_relay, Ordering::Relaxed);
        if !settings.push_send {
            self.cancel_outgoing_push();
        } else if !settings.share_read {
            self.cancel_read_clear();
        }
        self.messages.services = settings;
        self.shared.network.set_connection_relay(settings.connection_relay).await
    }

    async fn queue_facts(
        &mut self,
        hourly: Option<Vec<InstallationId>>,
        request: Request,
    ) -> Result<QueueFacts, CoreError> {
        let op = MailboxDbOp::QueueFacts {
            now: self.services.clock.wall_ms(),
            hourly,
        };
        match self.mailbox_db(op, request).await? {
            MailboxDbReply::Queue(facts) => Ok(facts),
            _ => Err(unavailable(ErrorCode::InvalidMessage)),
        }
    }

    /// Works the verdict out (spec 5.1) from the stored facts, and first this device's
    /// qualification when it is due (`judge_at`: hourly, and after the role changed), when my
    /// devices with a ready session are also seen now (spec 5.1 rule 3). The result is stored;
    /// a changed qualification is announced at the next poll (`told`).
    async fn judge(&mut self, request: Request) -> Result<(Verdict, QueueFacts), CoreError> {
        let me = self.local()?.device.installation_id();
        let now = self.schedule_now();
        let wall = self.services.clock.wall_ms();
        let requalify = now >= self.messages.mailbox.judge_at;
        let hourly = requalify.then(|| {
            self.own_sessions()
                .iter()
                .map(|s| s.grant.installation)
                .collect()
        });
        let facts = self.queue_facts(hourly, request).await?;
        let qualified = if requalify {
            facts.enabled && qualifies(facts.uptime_7d_permille, facts.recorded_ms)
        } else {
            facts.qualified
        };
        let mine = MailboxFact {
            installation: me,
            mailbox: facts.enabled,
            qualified,
            last_seen_ms: None,
        };
        let verdict = verdict::verdict(&mine, &facts.devices, wall);
        let op = MailboxDbOp::Judged {
            qualified: requalify.then_some(qualified),
            at: wall,
        };
        self.mailbox_db(op, request).await?;
        self.bus
            .set_has_mailbox(matches!(verdict, Verdict::HasMailbox { .. }));
        let mailbox = &mut self.messages.mailbox;
        mailbox.qualified = Some(qualified);
        mailbox.verdict = Some(verdict);
        if requalify {
            mailbox.judge_at = now.saturating_add(VERDICT_EVERY_MS);
        }
        #[cfg(all(feature = "test-hooks", debug_assertions))]
        {
            mailbox.verdicts += 1;
        }
        Ok((verdict, facts))
    }

    pub(super) async fn mark_first_link_shown(&mut self) -> Result<(), CoreError> {
        let request = self.ready()?;
        self.mailbox_db(MailboxDbOp::FirstLinkShown, request)
            .await
            .map(|_| ())
    }

    /// Spec 8.4: tells another own device whether this one is a mailbox, with the own-device
    /// push handle (M7 spec 5.2), in a spawned task; its answer comes back as
    /// `Step::Announced`. Never a contact: the role is for my devices to know.
    fn announce(&mut self, session: Session, told: Told, ticket: u64) {
        if self.local().map(|local| local.keys.peer_id()).ok() != Some(session.grant.peer) {
            return;
        }
        let installation = session.grant.installation;
        #[cfg(all(feature = "test-hooks", debug_assertions))]
        self.messages
            .mailbox
            .announces
            .push((installation, told.0, told.2));
        self.messages.mailbox.telling.insert(installation);
        let body = MailboxFrame::Announce {
            mailbox: told.0,
            handle: told.1.clone(),
            qualified: told.2,
        }
        .encode();
        let mailbox = self.auth.send.clone();
        tokio::spawn(async move {
            let answer = exchange(&session, &body).await;
            let _ = mailbox
                .send(Input::Mailbox(MailboxEvent {
                    ticket,
                    holder: installation,
                    conn: session.conn.stable_id(),
                    step: Step::Announced { told, answer },
                }))
                .await;
        });
    }

    /// My other device's answer to an `Announce`: taken (`Ok`, or `Refused`: not mine any more;
    /// not sent again over this session until it changes), otherwise told again after a growing
    /// back-off (`tell_later`). An M6 device answers `Busy` to the four-field form it cannot
    /// decode, so it is asked at most every `ANNOUNCE_RETRY_MAX_MS` while the session lasts.
    fn announce_answered(
        &mut self,
        ticket: u64,
        installation: InstallationId,
        told: Told,
        answer: Result<MailboxReply, ErrorCode>,
    ) {
        self.messages.mailbox.telling.remove(&installation);
        if !self.ready().is_ok_and(|r| r.ticket == ticket) {
            return;
        }
        let now = self.schedule_now();
        let mailbox = &mut self.messages.mailbox;
        match answer {
            Ok(MailboxReply::Ok | MailboxReply::Refused) => {
                mailbox.tell_at.remove(&installation);
                mailbox.told.insert(installation, told);
            }
            _ => mailbox.tell_later(installation, told, now),
        }
    }

    /// My other device's answer to a `Notify` saying `head`: `Ok`, it was told `head`; anything
    /// else (no answer, `Busy`, `Refused`: it does not take the session as ready) is not taken,
    /// and it is told again after a back-off, `NOTIFY_GAP_MS` doubling with each such answer in
    /// a row up to `PULL_RETRY_MAX_MS`.
    fn notify_answered(
        &mut self,
        ticket: u64,
        (installation, conn): (InstallationId, usize),
        (head, seen): (u64, u32),
        answer: Result<MailboxReply, ErrorCode>,
    ) {
        let current = self.ready().is_ok_and(|r| r.ticket == ticket);
        let now = self.schedule_now();
        let Some(notified) = self.messages.mailbox.notified.get_mut(&installation) else {
            return;
        };
        notified.sending = false;
        if !current {
            return;
        }
        if let Ok(MailboxReply::Ok) = answer {
            notified.told = notified.told.max(head);
            notified.delay = 0;
        } else {
            notified.delay = notified
                .delay
                .saturating_mul(2)
                .clamp(NOTIFY_GAP_MS, PULL_RETRY_MAX_MS);
            notified.at = now.saturating_add(notified.delay);
            if let Err(ErrorCode::NetworkTimeout) = answer {
                self.unanswered(installation, conn, seen);
            }
        }
    }

    /// A pull from `holder` or a `Notify` to it timed out on connection `conn` (`Runtime::unanswered`).
    fn unanswered(&mut self, holder: InstallationId, conn: usize, seen: u32) {
        if let Some(session) = self.mls_session_for(holder)
            && session.conn.stable_id() == conn
        {
            let now = self.schedule_now();
            self.messages.mailbox.unanswered(&session, seen, now);
        }
    }

    /// The app goes to the background or exits (spec 7): hands what this device has not
    /// delivered to its mailbox devices now. Returns the rows handed over.
    pub(super) async fn mailbox_background(&mut self) -> Result<u32, CoreError> {
        self.messages.history.back = true;
        self.restrict_grants();
        let request = self.ready()?;
        if !self.local_authorized() {
            return Err(unavailable(ErrorCode::AccountRestricted));
        }
        self.hand_off(request).await
    }

    /// Spec 7: the sealed ciphertexts of this device's undelivered messages go to each mailbox
    /// device of this account with a ready session (Ruling 12: no other device), rows awaiting
    /// encryption sealed first. The sends run in a spawned task (Ruling 17) and their answers
    /// change nothing here: this device goes on retrying too. Returns the rows handed over (0
    /// without a mailbox session).
    async fn hand_off(&mut self, request: Request) -> Result<u32, CoreError> {
        let MailboxDbReply::Installations(mailboxes) =
            self.mailbox_db(MailboxDbOp::Mailboxes, request).await?
        else {
            return Err(unavailable(ErrorCode::InvalidMessage));
        };
        let stopped = &self.messages.mailbox.stopped;
        let targets: Vec<Session> = self
            .own_sessions()
            .into_iter()
            .filter(|s| {
                mailboxes.contains(&s.grant.installation)
                    && !stopped.contains_key(&s.conn.stable_id())
            })
            .collect();
        if targets.is_empty() {
            return Ok(0);
        }
        let MailboxDbReply::Conversations(unsent) =
            self.mailbox_db(MailboxDbOp::Unsent, request).await?
        else {
            return Err(unavailable(ErrorCode::InvalidMessage));
        };
        let now = self.schedule_now();
        let own = self.local()?.keys.peer_id();
        for conversation in unsent {
            // Without a group (or room in the queue) a row stays unsealed and is not handed over.
            let Some(peer) = self.conversation_peer(conversation, own) else { continue };
            if !self.may_give(peer) {
                continue;
            }
            // The mailbox may not know that a device is out, so it gets nothing that one could open. As in
            // `unreached`, a contact that is not connected is not waited for.
            self.take_out(conversation, peer, Some(super::mls::Wait::Connected), request).await;
            let seal = || MessageDbOp::SealPending(conversation, now);
            let _ = self.seal_in_group(conversation, peer, seal, request).await;
        }
        let MailboxDbReply::Handoff(mut entries) =
            self.mailbox_db(MailboxDbOp::HandoffRows, request).await?
        else {
            return Err(unavailable(ErrorCode::InvalidMessage));
        };
        // The mailbox may have a contact that this device deleted, and would give it all of this.
        entries.retain(|entry| self.may_give(entry.peer));
        // M7: a text handed over before its first attempt had a result is pushed now; the
        // mailbox never pushes (spec 6.1).
        self.push_handed_off(&entries, request).await;
        // M7: the queued `PushHandle` frames go along (one per conversation and frame), and
        // M8 `QueueRef`s, but not those only my own devices still wait for.
        let own = self.current_installations(self.local()?.keys.peer_id());
        if let MessageDbReply::Push(crate::message::push_store::PushDbReply::Handoff(push)) = self
            .message_db(
                MessageDbOp::Push(crate::message::push_store::PushDbOp::HandOff { own }),
                request,
            )
            .await?
        {
            entries.extend(push.into_iter().filter(|entry| self.may_give(entry.peer)));
        }
        let batches = handoff_batches(entries);
        let handed: usize = batches.iter().map(Vec::len).sum();
        let frames: Vec<_> = batches
            .into_iter()
            .map(|entries| MailboxFrame::Handoff { entries }.encode())
            .collect();
        for session in targets {
            let frames = frames.clone();
            tokio::spawn(async move {
                for body in frames {
                    if !matches!(exchange(&session, &body).await, Ok(MailboxReply::Ok)) {
                        break;
                    }
                }
            });
        }
        Ok(handed as u32)
    }

    /// The app came to the foreground: pulls from every connected own device, and dials each
    /// one without a session (not revoked), or has `poll_mailbox` dial it once the network is up;
    /// a dial that succeeds pulls when its session is ready.
    /// The dials run in spawned tasks (`start_dial`, Ruling 17): an own device that is off must
    /// not hold this actor for a dial timeout.
    pub(super) async fn mailbox_sync_now(&mut self) -> Result<(), CoreError> {
        self.messages.history.back = false;
        self.restrict_grants();
        let request = self.ready()?;
        if !self.local_authorized() {
            return Err(unavailable(ErrorCode::AccountRestricted));
        }
        let local = self.local()?;
        let own = local.keys.peer_id();
        let record = local
            .records
            .accepted
            .clone()
            .ok_or_else(|| unavailable(ErrorCode::AccountRestricted))?;
        let unconnected: Vec<InstallationId> = record
            .record
            .devices
            .iter()
            .map(|d| d.installation_id)
            .filter(|i| {
                self.dial_target(own, &record, *i).is_some() && !self.ready_session(own, *i)
            })
            .collect();
        let MailboxDbReply::Installations(mailboxes) =
            self.mailbox_db(MailboxDbOp::Mailboxes, request).await?
        else {
            return Err(unavailable(ErrorCode::InvalidMessage));
        };
        // Spec 8.4: my mailboxes first (they are the ones likely up), the rest in record order.
        let mut unconnected = unconnected;
        unconnected.sort_by_key(|i| !mailboxes.contains(i));
        #[cfg(all(feature = "test-hooks", debug_assertions))]
        {
            self.messages.mailbox.sync_dials = unconnected.clone();
        }
        let now = self.schedule_now();
        for installation in unconnected {
            // Not beside a dial still on its way: the later one replaces the session it makes.
            if self.messages.mls.dialing.contains(&(request.ticket, own, installation))
                || self.proof_dialing(own, installation)
            {
                continue;
            }
            // The app's foreground starts the network just before this, and it is not up yet:
            // a dial now could not run.
            if !self.shared.network.online() {
                self.messages.mailbox.dial_when_online(installation);
                continue;
            }
            // A dial that fails is dialed again by `poll_mailbox` once this back-off is over.
            if self.start_dial(own, installation, request) {
                self.messages.mailbox.back_off(installation, now);
            }
        }
        for session in self.own_sessions() {
            self.messages.mailbox.schedule(session.grant.installation);
        }
        Ok(())
    }

    /// A kind 18 request. Only a ready session with a current, other device of this account is
    /// served; any other gets `Refused`, and nothing is read or written for it.
    pub(super) async fn receive_mailbox(
        &mut self,
        conn: &iroh::endpoint::Connection,
        inner: &[u8],
        request: Request,
    ) -> Result<Vec<u8>, CoreError> {
        let Some(installation) = self.mailbox_peer(conn) else {
            return Ok(MailboxReply::Refused.encode().to_vec());
        };
        if self.messages.mailbox.held() {
            return Ok(MailboxReply::Busy.encode().to_vec());
        }
        #[cfg(all(feature = "test-hooks", debug_assertions))]
        if self.messages.mailbox.refuse_pulls > 0
            && matches!(MailboxFrame::decode(inner), Ok(MailboxFrame::SyncReq { .. }))
        {
            self.messages.mailbox.refuse_pulls -= 1;
            return Ok(MailboxReply::Refused.encode().to_vec());
        }
        let reply = match MailboxFrame::decode(inner) {
            Ok(MailboxFrame::SyncReq { since_seq }) => {
                let op = MailboxDbOp::Page {
                    puller: installation,
                    since_seq,
                    now: self.services.clock.wall_ms(),
                };
                match self.mailbox_db(op, request).await {
                    Ok(MailboxDbReply::Page(page)) => MailboxReply::SyncResp {
                        entries: page.entries,
                        next_seq: page.next_seq,
                        more: page.more,
                    },
                    Ok(_) => MailboxReply::Busy,
                    Err(error) if fatal(&error) => return Err(error),
                    Err(_) => MailboxReply::Busy,
                }
            }
            Ok(MailboxFrame::Notify { .. }) => {
                self.messages.mailbox.schedule(installation);
                MailboxReply::Ok
            }
            // Spec 6.3: a plaintext record leaves this device only for a current device of
            // this account, over its authenticated session; checked again right before the
            // read, so a revoke applied since the request came in is never passed.
            Ok(MailboxFrame::PlainReq { seq }) => {
                if self.mailbox_peer(conn) != Some(installation) {
                    return Ok(MailboxReply::Refused.encode().to_vec());
                }
                match self.mailbox_db(MailboxDbOp::Plain { seq }, request).await {
                    Ok(MailboxDbReply::Plain(Some(record))) => MailboxReply::Plain(record),
                    Ok(MailboxDbReply::Plain(None)) => MailboxReply::NoPlain,
                    Ok(_) => MailboxReply::Busy,
                    Err(error) if fatal(&error) => return Err(error),
                    Err(_) => MailboxReply::Busy,
                }
            }
            // As a `PlainReq`, for a text the asker found in this log before it had the contact.
            #[cfg(all(feature = "test-hooks", debug_assertions))]
            Ok(MailboxFrame::TextReq(_)) if self.is_m8_peer() => MailboxReply::Busy,
            Ok(MailboxFrame::TextReq(key)) => {
                if self.mailbox_peer(conn) != Some(installation) {
                    return Ok(MailboxReply::Refused.encode().to_vec());
                }
                match self.mailbox_db(MailboxDbOp::Text(key), request).await {
                    Ok(MailboxDbReply::Text(Some(text))) => MailboxReply::Text {
                        record: text.record,
                        payload_hash: text.payload_hash,
                        seen: text.seen,
                    },
                    Ok(MailboxDbReply::Text(None)) => MailboxReply::NoPlain,
                    Ok(_) => MailboxReply::Busy,
                    Err(error) if fatal(&error) => return Err(error),
                    Err(_) => MailboxReply::Busy,
                }
            }
            // Spec 7: ciphertexts this device retries, as they are, for the device that sent
            // them.
            Ok(MailboxFrame::Handoff { entries }) => {
                let op = MailboxDbOp::TakeHandoff {
                    origin: installation,
                    entries,
                    now: self.schedule_now(),
                };
                match self.mailbox_db(op, request).await {
                    // Not a mailbox (any more): `Busy`, not `Refused`, which would stop all sync
                    // with a device that is still mine. Its `Announce { mailbox: false }` (sent on
                    // the change and on every session) is what stops handoffs to it.
                    Ok(MailboxDbReply::Disabled) => MailboxReply::Busy,
                    Ok(_) => {
                        self.messages.mailbox.handoff_at = None;
                        MailboxReply::Ok
                    }
                    Err(error) if fatal(&error) => return Err(error),
                    Err(_) => MailboxReply::Busy,
                }
            }
            // Spec 8.4: whether that device is a mailbox, recorded for handoffs, dialing order
            // and `mailbox_ok`; M8 spec 5.1: whether it qualifies, and that it was seen now.
            Ok(MailboxFrame::Announce {
                mailbox,
                handle,
                qualified,
            }) => {
                let at = self.services.clock.wall_ms();
                let op = MailboxDbOp::Announced {
                    installation,
                    mailbox,
                    handle,
                    qualified,
                    at,
                };
                match self.mailbox_db(op, request).await {
                    Ok(MailboxDbReply::Fact(before)) => {
                        let after = MailboxFact {
                            installation,
                            mailbox,
                            qualified,
                            last_seen_ms: Some(at),
                        };
                        let runtime = &mut self.messages.mailbox;
                        runtime.mailboxes = None;
                        // A device that just became a mailbox gets what is not delivered.
                        if mailbox && !before.is_some_and(|b| b.mailbox) {
                            runtime.handoff_due = true;
                        }
                        // The same `Announce` again changes nothing the verdict is made of.
                        if changes_verdict(before.as_ref(), &after, at) {
                            runtime.verdict = None;
                        }
                        MailboxReply::Ok
                    }
                    Ok(_) => MailboxReply::Busy,
                    Err(error) if fatal(&error) => return Err(error),
                    Err(_) => MailboxReply::Busy,
                }
            }
            #[cfg(all(feature = "test-hooks", debug_assertions))]
            Ok(MailboxFrame::Names(_)) if self.is_m8_peer() => MailboxReply::Busy,
            Ok(MailboxFrame::Names(names)) => {
                self.receive_names(installation, names, request).await?
            }
            // As a device that does not know these answers.
            #[cfg(all(feature = "test-hooks", debug_assertions))]
            Ok(MailboxFrame::History(_)) if self.is_m8_peer() => MailboxReply::Busy,
            Ok(MailboxFrame::History(frame)) => {
                self.history_frame(conn, installation, frame, request)
                    .await?
            }
            // Anything undecodable: the asker tries later.
            Err(_) => MailboxReply::Busy,
        };
        // The device may have been revoked while the page was read: it gets nothing.
        if self.mailbox_peer(conn) != Some(installation) {
            return Ok(MailboxReply::Refused.encode().to_vec());
        }
        Ok(reply.encode().to_vec())
    }

    /// The installation of `conn` if it is a ready session with a current device of this account
    /// other than this one (global constraint: the only devices a log goes to).
    pub(super) fn mailbox_peer(&self, conn: &iroh::endpoint::Connection) -> Option<InstallationId> {
        let local = self.local().ok()?;
        let session = self
            .auth
            .registry
            .0
            .lock()
            .unwrap()
            .iter()
            .find(|s| s.conn.stable_id() == conn.stable_id())
            .cloned()?;
        (session.ready
            && conn.close_reason().is_none()
            && session.grant.peer == local.keys.peer_id()
            && session.grant.installation != local.device.installation_id()
            && self.grant_authorized(&session.grant))
        .then_some(session.grant.installation)
    }

    /// New devices get a cursor at the head, revoked ones lose theirs (also right after the account
    /// opens: `devices` starts empty).
    pub(super) async fn place_cursors(&mut self, request: Request) -> Result<(), CoreError> {
        let Some(others) = log_readers(self.local()?) else {
            return Ok(());
        };
        if self.messages.mailbox.devices.as_ref() == Some(&others) {
            return Ok(());
        }
        let op = MailboxDbOp::Devices {
            others: others.clone(),
            now: self.services.clock.wall_ms(),
        };
        self.mailbox_db(op, request).await?;
        let mailbox = &mut self.messages.mailbox;
        mailbox.devices = Some(others);
        // Revoked devices' announcements went with them, and with them what they counted
        // for in the verdict.
        mailbox.mailboxes = None;
        mailbox.verdict = None;
        Ok(())
    }

    /// One tick of own-device sync, with the message scheduler's poll: the device list and
    /// retention of the log, the mailbox role (uptime, `Announce` to newly ready own devices,
    /// `mailbox_ok`), due pulls, and `Notify` to devices behind this log's head.
    pub(super) async fn poll_mailbox(&mut self) {
        let (Ok(request), Ok(local)) = (self.ready(), self.local()) else {
            self.bus.set_mailbox_ok(false);
            self.bus.set_has_mailbox(false);
            return;
        };
        if self.messages.mailbox.halted() || self.messages.mailbox.held() {
            return;
        }
        let own = local.keys.peer_id();
        if self.place_cursors(request).await.is_err() {
            return;
        }
        let now = self.schedule_now();
        if now >= self.messages.mailbox.prune_at {
            let op = MailboxDbOp::Prune(self.services.clock.wall_ms());
            if self.mailbox_db(op, request).await.is_err() {
                return;
            }
            self.messages.mailbox.prune_at = now.saturating_add(PRUNE_EVERY_MS);
        }
        if self.mailbox_role(request).await.is_err() {
            return;
        }
        let epoch = self.shared.network.online_epoch();
        let sessions = self.own_sessions();
        let mailbox = &mut self.messages.mailbox;
        // A local network stop must not schedule a new retry for the sessions it closed (M7).
        let ready: BTreeSet<InstallationId> =
            sessions.iter().map(|s| s.grant.installation).collect();
        mailbox.observe_sessions(
            request.ticket,
            epoch,
            self.shared.network.online_epoch() == epoch,
            ready,
            |id| sessions.iter().any(|s| s.conn.stable_id() == id),
            now,
        );
        let usable: Vec<Session> = sessions
            .into_iter()
            .filter(|s| !mailbox.stopped.contains_key(&s.conn.stable_id()))
            .collect();
        let ok = mailbox
            .mailboxes
            .as_ref()
            .is_some_and(|m| usable.iter().any(|s| m.contains(&s.grant.installation)));
        let enabled = mailbox.enabled.unwrap_or(false);
        let qualified = mailbox.qualified;
        let want = (
            enabled,
            self.push_own_handle(),
            qualified.unwrap_or(false),
        );
        // Before `push_local` is read the own-device handle is not known: an `Announce` then
        // would say "none" and my other device would drop the handle it keeps. Nor is it sent
        // before the qualification is worked out.
        let loaded = self.push_loaded() && qualified.is_some();
        let now_tell = self.schedule_now();
        let mailbox = &self.messages.mailbox;
        let announce: Vec<Session> = usable
            .iter()
            .filter(|s| {
                let i = &s.grant.installation;
                loaded
                    && !mailbox.telling.contains(i)
                    && mailbox.told.get(i) != Some(&want)
                    && mailbox
                        .tell_at
                        .get(i)
                        .is_none_or(|(at, _, tried)| now_tell >= *at || *tried != want)
            })
            .cloned()
            .collect();
        self.bus.set_mailbox_ok(ok);
        for session in announce {
            self.announce(session, want.clone(), request.ticket);
        }
        let mailbox = &mut self.messages.mailbox;
        let mut offline = Vec::new();
        for installation in mailbox.take_due(now) {
            if let Some(session) = usable.iter().find(|s| s.grant.installation == installation) {
                let session = session.clone();
                if self.pull_from(session, request).await.is_err() {
                    // The other due devices are still pulled from.
                    self.messages.mailbox.back_off(installation, now);
                }
            } else if !self.ready_session(own, installation) {
                // While the network is off a dial could not run: the device stays due with its
                // back-off as it is, and is dialed once the network is up.
                if !self.shared.network.online() {
                    offline.push(installation);
                    continue;
                }
                // Nothing else dials it again: it is dialed each time its back-off is over until
                // a session is ready, which pulls. A session that just closed waits one back-off
                // first, so a device that keeps closing is not dialed at every poll. Not beside
                // a dial still on its way: the later one replaces the session it makes.
                let waited = self.messages.mailbox.waited(installation);
                let dialing = self.messages.mls.dialing.contains(&(request.ticket, own, installation))
                    || self.proof_dialing(own, installation);
                if !waited || dialing || self.start_dial(own, installation, request) {
                    self.messages.mailbox.back_off(installation, now);
                }
            }
        }
        self.messages.mailbox.due.extend(offline);
        // Ruling 35: what an earlier run stored from a log and did not notify before it died,
        // for holders no pull runs from now (a running one notifies it when it ends). A queue
        // fetch on its way runs under this device's own installation.
        let fetching = self
            .queue_fetching()
            .then(|| self.local().map(|l| l.device.installation_id()).ok())
            .flatten();
        let mailbox = &mut self.messages.mailbox;
        let at = *mailbox
            .restart_notify_at
            .get_or_insert(now.saturating_add(RESTART_NOTIFY_MS));
        if now >= at {
            let op = MailboxDbOp::TakeNotify {
                holder: None,
                // The group work notifies its own.
                running: (mailbox.pulls.keys().copied().chain(fetching))
                    .chain([crate::message::group_store::entries::NOTIFIER])
                    .collect(),
                read: Vec::new(),
            };
            if let Ok(MailboxDbReply::Notify(items)) = self.mailbox_db(op, request).await {
                self.messages.mailbox.restart_notify_at = Some(u64::MAX);
                self.publish_notify(items);
            }
        }
        let mailbox = &mut self.messages.mailbox;
        let head = mailbox.head;
        for session in &usable {
            let installation = session.grant.installation;
            let notified = mailbox.notified.entry(installation).or_default();
            if head <= notified.told || notified.sending || now < notified.at {
                continue;
            }
            notified.sending = true;
            notified.at = now.saturating_add(NOTIFY_GAP_MS);
            let body = MailboxFrame::Notify { head_seq: head }.encode();
            let session = session.clone();
            let send = self.auth.send.clone();
            let ticket = request.ticket;
            let seen = session.unanswered.load(std::sync::atomic::Ordering::Acquire);
            tokio::spawn(async move {
                let answer = exchange(&session, &body).await;
                let _ = send
                    .send(Input::Mailbox(MailboxEvent {
                        ticket,
                        holder: installation,
                        conn: session.conn.stable_id(),
                        step: Step::Notified { head, seen, answer },
                    }))
                    .await;
            });
        }
        let mailbox = &mut self.messages.mailbox;
        if mailbox.handoff_due && mailbox.pulls.is_empty() && mailbox.due.is_empty() {
            mailbox.handoff_due = false;
            let _ = self.hand_off(request).await;
        }
        self.poll_handoffs(request).await;
    }

    /// The mailbox role's upkeep (spec 8.4): this device's setting and my mailboxes are read
    /// when not known, and while this device is a mailbox it records every `UPTIME_EVERY_MS`
    /// that it is up. Then the verdict (M8 spec 5.1): my devices seen over a new session are
    /// recorded as seen now, and the verdict is worked out when it is due.
    async fn mailbox_role(&mut self, request: Request) -> Result<(), CoreError> {
        // Read before the wall clock: a clock that moves in between makes the next record early,
        // and never puts it off with the old time recorded.
        let now = self.schedule_now();
        let wall = self.services.clock.wall_ms();
        if self.messages.mailbox.enabled.is_none() {
            let MailboxDbReply::Local { enabled, .. } = self
                .mailbox_db(MailboxDbOp::Local { now: wall }, request)
                .await?
            else {
                return Err(unavailable(ErrorCode::InvalidMessage));
            };
            self.messages.mailbox.enabled = Some(enabled);
        }
        if self.messages.mailbox.mailboxes.is_none() {
            let MailboxDbReply::Installations(mailboxes) =
                self.mailbox_db(MailboxDbOp::Mailboxes, request).await?
            else {
                return Err(unavailable(ErrorCode::InvalidMessage));
            };
            self.messages.mailbox.mailboxes = Some(mailboxes.into_iter().collect());
        }
        let mailbox = &self.messages.mailbox;
        if mailbox.enabled == Some(true) && now >= mailbox.uptime_at {
            self.mailbox_db(MailboxDbOp::Uptime { now: wall }, request)
                .await?;
            self.messages.mailbox.uptime_at = now.saturating_add(UPTIME_EVERY_MS);
        }
        while let Some(installation) = self.messages.mailbox.seen.first().copied() {
            let op = MailboxDbOp::Seen {
                installation,
                at: wall,
            };
            let MailboxDbReply::Fact(before) = self.mailbox_db(op, request).await? else {
                return Err(unavailable(ErrorCode::InvalidMessage));
            };
            let mailbox = &mut self.messages.mailbox;
            mailbox.seen.remove(&installation);
            if let Some(before) = before {
                let after = MailboxFact {
                    last_seen_ms: Some(wall),
                    ..before
                };
                if changes_verdict(Some(&before), &after, wall) {
                    mailbox.verdict = None;
                }
            }
        }
        let mailbox = &self.messages.mailbox;
        if mailbox.verdict.is_none() || now >= mailbox.judge_at {
            self.judge(request).await?;
        }
        Ok(())
    }

    /// Spec 7, as a mailbox: each due handed-off ciphertext is sent as it is (kind 17 `App`) to
    /// its peer over a ready session, one attempt per ciphertext at a time, in a spawned task
    /// (Ruling 17). With no session the attempt counts as failed and the peer's devices are
    /// dialed (`start_dial`). A device that refuses texts is passed over while there is another
    /// one to ask (invite consent spec 13.6). The table is read only when something may be due.
    async fn poll_handoffs(&mut self, request: Request) {
        let now = self.schedule_now();
        let woken = std::mem::take(&mut self.messages.mailbox.woken);
        if self.messages.mailbox.handoff_at != Some(u64::MAX) {
            for peer in woken {
                let op = MailboxDbOp::HandoffWake { peer, now };
                if self.mailbox_db(op, request).await.is_err() {
                    return;
                }
                self.messages.mailbox.handoff_at = None;
            }
        }
        if self.messages.mailbox.handoff_at.is_some_and(|at| now < at) {
            return;
        }
        let Ok(MailboxDbReply::HandoffDue { jobs, next }) =
            self.mailbox_db(MailboxDbOp::HandoffDue(now), request).await
        else {
            return;
        };
        self.messages.mailbox.handoff_at = Some(next.unwrap_or(u64::MAX));
        for (origin, entry) in jobs {
            let key = (origin, entry.conversation, entry.msg_id);
            if self.messages.mailbox.sending.contains(&key) {
                continue;
            }
            let ct_hash: [u8; 32] = Sha256::digest(&entry.ciphertext).into();
            let others = self.refused_by(entry.peer, &[]);
            let out = self.handoff_out(key, entry.peer, request).await;
            let session = self
                .mls_sessions()
                .into_iter()
                .filter(|s| s.grant.peer == entry.peer && !out.contains(&s.grant.installation))
                .filter(|s| !others || !self.refuses_texts(s.grant.installation))
                .min_by_key(|s| self.outdated_now(s.grant.installation));
            let Some(session) = session else {
                self.dial_peer(entry.peer, now, request);
                // M8 spec 8.2: no device of the peer reached, so into their queues.
                self.queue_handed_off(key, entry.peer, &[], request).await;
                // One that was refused many times keeps its slow pace while the peer is away.
                let refused = self.messages.mailbox.refused.get(&key).is_some_and(|(hash, tries)| {
                    *hash == ct_hash && *tries >= super::push::REFUSED_TRIES
                });
                let op = MailboxDbOp::HandoffResult {
                    origin,
                    conversation: entry.conversation,
                    msg_id: entry.msg_id,
                    ct_hash,
                    outcome: if refused { HandoffOutcome::Refused } else { HandoffOutcome::Retry },
                    now,
                    wall: self.services.clock.wall_ms(),
                };
                // Backed off: when the next one is due is read again.
                self.messages.mailbox.handoff_at = None;
                if self.mailbox_db(op, request).await.is_err() {
                    return;
                }
                continue;
            };
            self.send_handoff(key, entry, ct_hash, session, request);
        }
    }

    /// The devices of `peer` that get nothing of what `key` names: they are in its list here, but another
    /// device took them out of the group, as its list is newer.
    async fn handoff_out(
        &mut self,
        (origin, conversation, msg_id): HandoffKey,
        peer: PeerId,
        request: Request,
    ) -> Vec<InstallationId> {
        let devices = self.current_installations(peer);
        let op = MailboxDbOp::HandoffOut {
            origin,
            conversation,
            msg_id,
            devices: devices.clone(),
        };
        match self.mailbox_db(op, request).await {
            Ok(MailboxDbReply::Installations(out)) => out,
            _ => devices,
        }
    }

    fn send_handoff(
        &mut self,
        key: HandoffKey,
        entry: HandoffEntry,
        ct_hash: [u8; 32],
        session: Session,
        request: Request,
    ) {
        self.messages.mailbox.sending.insert(key);
        let body = MlsFrame::App {
            conversation: entry.conversation,
            ciphertext: entry.ciphertext,
        }
        .encode();
        #[cfg(all(feature = "test-hooks", debug_assertions))]
        {
            let now = self.schedule_now();
            self.messages.mailbox.handoff_sends.push((now, ct_hash));
            self.messages.mls.frames.lock().unwrap().push(body.to_vec());
        }
        let mailbox = self.auth.send.clone();
        let ticket = request.ticket;
        let introducing = self.intro_pending(session.grant.peer);
        tokio::spawn(async move {
            let answer = match super::mls::exchange(&session, &body).await {
                // Not added yet while the introduction is on its way: no refusal.
                Ok(MlsReply::ContactRequired) if introducing => Ok(MlsReply::Busy),
                answer => answer,
            };
            let _ = mailbox
                .send(Input::Mailbox(MailboxEvent {
                    ticket,
                    holder: session.grant.installation,
                    conn: session.conn.stable_id(),
                    step: Step::Handoff {
                        key,
                        ct_hash,
                        session: Box::new(session),
                        answer,
                    },
                }))
                .await;
        });
    }

    /// A text handed off to this mailbox goes into the queues of the devices of `peer` its
    /// attempt did not reach, as its origin's own attempts put it (M8 spec 8.2), but not into that
    /// of a device that would drop it.
    async fn queue_handed_off(
        &mut self,
        (origin, conversation, msg_id): HandoffKey,
        peer: PeerId,
        reached: &[InstallationId],
        request: Request,
    ) {
        let Ok(local) = self.local() else {
            return;
        };
        let key = MessageKey {
            conversation,
            sender: local.keys.peer_id(),
            installation: origin,
            id: msg_id,
        };
        let mut reached = reached.to_vec();
        reached.extend(self.handoff_out((origin, conversation, msg_id), peer, request).await);
        let devices = self.current_installations(peer);
        reached.extend(devices.into_iter().filter(|i| self.drops_texts(*i)));
        let reach = super::messages::Reach {
            key,
            peer,
            receipt: false,
            reached,
            copied: Vec::new(),
        };
        self.queue_put(&reach, request).await;
    }

    /// Dials the devices of `peer` (as its record here lists them) that have no session, unless
    /// that was done within `HANDOFF_DIAL_GAP_MS` or `peer` is no contact; a session that comes up
    /// makes what was handed over for the peer due. As in `poll_handoffs`, not one that refuses
    /// texts while there is another.
    fn dial_peer(&mut self, peer: PeerId, now: u64, request: Request) {
        if !self.may_give(peer) {
            return;
        }
        let dialed = &mut self.messages.mailbox.dialed;
        if dialed
            .get(&peer)
            .is_some_and(|at| now < at.saturating_add(HANDOFF_DIAL_GAP_MS))
        {
            return;
        }
        dialed.insert(peer, now);
        let others = self.refused_by(peer, &[]);
        let Some(record) = self.local().ok().and_then(|local| {
            local
                .remote
                .iter()
                .find(|r| r.peer == peer)
                .map(|r| r.accepted.clone())
        }) else {
            return;
        };
        let targets: Vec<InstallationId> = record
            .record
            .devices
            .iter()
            .map(|d| d.installation_id)
            .filter(|i| {
                self.dial_target(peer, &record, *i).is_some()
                    && !self.ready_session(peer, *i)
                    && !(others && self.refuses_texts(*i))
            })
            .collect();
        for installation in targets {
            self.start_dial(peer, installation, request);
        }
    }

    /// How an attempt of a handed-off ciphertext ended (spec 7). Only an answer over a session
    /// still authorized speaks for the peer.
    async fn handoff_answered(
        &mut self,
        ticket: u64,
        (origin, conversation, msg_id): HandoffKey,
        ct_hash: [u8; 32],
        session: Session,
        answer: Result<MlsReply, ErrorCode>,
    ) {
        let grant = &session.grant;
        let mailbox = &mut self.messages.mailbox;
        mailbox.sending.remove(&(origin, conversation, msg_id));
        mailbox.handoff_at = None;
        let Some(request) = self.ready().ok().filter(|r| r.ticket == ticket) else {
            return;
        };
        let (mut next, mut no_group) = (false, false);
        let outcome = match answer {
            Ok(MlsReply::Ack { ct_hash: acked })
                if acked == ct_hash && self.grant_authorized(grant) =>
            {
                self.has_me(grant.installation);
                HandoffOutcome::Acked {
                    receiver: grant.installation,
                }
            }
            // The group's `Welcome` may still come, and the ciphertext opens then.
            Ok(MlsReply::DecryptFailed {
                class: CLASS_NO_GROUP,
                ..
            }) if self.grant_authorized(grant) => {
                no_group = true;
                self.handoff_refused((origin, conversation, msg_id), ct_hash)
            }
            Ok(MlsReply::DecryptFailed { class, epoch }) if self.grant_authorized(grant) => {
                // The device lacks a Commit, and the ciphertext opens once it has it.
                let behind = class == CLASS_FUTURE_EPOCH
                    && self.is_behind(conversation, epoch, request).await;
                if behind {
                    let (peer, device) = (grant.peer, grant.installation);
                    let _ = self.lacks_commit(conversation, peer, device, epoch, request).await;
                    no_group = true;
                    HandoffOutcome::Retry
                } else {
                    HandoffOutcome::Stop { class, epoch }
                }
            }
            Ok(MlsReply::ContactRequired)
                if self.grant_authorized(grant) && !self.intro_pending(grant.peer) =>
            {
                next = self.refused_by(grant.peer, &[grant.installation]);
                self.handoff_refused((origin, conversation, msg_id), ct_hash)
            }
            _ => HandoffOutcome::Retry,
        };
        // M8 spec 8.2: the peer's other devices get it in their queues, read before the result
        // is stored (an acknowledged text's row goes with it).
        let reached = match outcome {
            HandoffOutcome::Acked { receiver } => Some(vec![receiver]),
            // The next device is asked first.
            HandoffOutcome::Retry if next => None,
            // A device with another group would take it from its queue and drop it, and the same
            // frame is not put in twice.
            HandoffOutcome::Retry if no_group => None,
            HandoffOutcome::Retry => Some(Vec::new()),
            HandoffOutcome::Stop { .. } | HandoffOutcome::Refused => None,
        };
        if matches!(outcome, HandoffOutcome::Acked { .. } | HandoffOutcome::Stop { .. }) {
            let key = (origin, conversation, msg_id);
            self.messages.mailbox.refused.remove(&key);
        }
        if let Some(reached) = reached {
            let key = (origin, conversation, msg_id);
            self.queue_handed_off(key, grant.peer, &reached, request)
                .await;
        }
        let op = MailboxDbOp::HandoffResult {
            origin,
            conversation,
            msg_id,
            ct_hash,
            outcome,
            now: self.schedule_now(),
            wall: self.services.clock.wall_ms(),
        };
        let _ = self.mailbox_db(op, request).await;
        if next {
            // Now and not after the back-off, with the peer's next device.
            self.mailbox_wake(session.grant.peer);
        }
        self.passes_over(&session);
    }

    /// The peer refused a handed-off ciphertext, for want of its group or of this contact: counts it.
    fn handoff_refused(&mut self, key: HandoffKey, ct_hash: [u8; 32]) -> HandoffOutcome {
        let refused = self.messages.mailbox.refused.entry(key).or_insert((ct_hash, 0));
        if refused.0 != ct_hash {
            *refused = (ct_hash, 0);
        }
        refused.1 += 1;
        if refused.1 < super::push::REFUSED_TRIES {
            HandoffOutcome::Retry
        } else {
            HandoffOutcome::Refused
        }
    }

    /// What was handed over for `peer` is due, and its devices may be dialed at once.
    pub(super) fn mailbox_wake(&mut self, peer: PeerId) {
        self.messages.mailbox.woken.insert(peer);
        self.messages.mailbox.dialed.remove(&peer);
    }

    /// Ruling 1: a mailbox's `HandoffStop` about a message this device sent. Its peer could not
    /// open the ciphertext handed over, which is taken as this device's own `DecryptFailed`
    /// (M5 rules: re-encrypted here, counted against the cap of 3); the new ciphertext goes to
    /// the mailbox with the next handoff.
    async fn handoff_stopped(
        &mut self,
        conversation: ConversationId,
        msg_id: MessageId,
        (class, epoch): (u8, u64),
        request: Request,
    ) -> Result<(), CoreError> {
        let local = self.local()?;
        let own = local.keys.peer_id();
        let key = MessageKey {
            conversation,
            sender: own,
            installation: local.device.installation_id(),
            id: msg_id,
        };
        let Some(peer) = self.conversation_peer(conversation, own) else {
            return Ok(());
        };
        match self
            .after_decrypt_failed(key, peer, class, epoch, request)
            .await
        {
            Err(error) if fatal(&error) => Err(error),
            _ => Ok(()),
        }
    }

    /// Starts a pull of `holder`'s log from where this device stopped.
    pub(super) async fn pull_from(
        &mut self,
        holder: Session,
        request: Request,
    ) -> Result<(), CoreError> {
        let installation = holder.grant.installation;
        if self.messages.mailbox.pulls.contains_key(&installation) {
            self.messages.mailbox.schedule(installation);
            return Ok(());
        }
        let MailboxDbReply::Since(since) = self
            .mailbox_db(MailboxDbOp::PullFrom(installation), request)
            .await?
        else {
            return Err(unavailable(ErrorCode::InvalidMessage));
        };
        #[cfg(all(feature = "test-hooks", debug_assertions))]
        {
            self.messages.mailbox.trace.pulls += 1;
        }
        self.messages.mailbox.pulls.insert(
            installation,
            Pull {
                conn: holder.conn.stable_id(),
                read: BTreeSet::new(),
                again: false,
            },
        );
        self.request_page(&holder, since, request);
        Ok(())
    }

    fn request_page(&mut self, holder: &Session, since: u64, request: Request) {
        let body = MailboxFrame::SyncReq { since_seq: since }.encode();
        let mailbox = self.auth.send.clone();
        let session = holder.clone();
        let ticket = request.ticket;
        let seen = session.unanswered.load(std::sync::atomic::Ordering::Acquire);
        #[cfg(all(feature = "test-hooks", debug_assertions))]
        let fail = {
            let runtime = &mut self.messages.mailbox;
            let fail = runtime.fail_pulls > 0;
            runtime.fail_pulls = runtime.fail_pulls.saturating_sub(1);
            fail
        };
        #[cfg(not(all(feature = "test-hooks", debug_assertions)))]
        let fail = false;
        #[cfg(all(feature = "test-hooks", debug_assertions))]
        let pause = self.messages.mailbox.pause_page.take();
        tokio::spawn(async move {
            let answer = if fail {
                Err(ErrorCode::NetworkTimeout)
            } else {
                exchange(&session, &body).await
            };
            #[cfg(all(feature = "test-hooks", debug_assertions))]
            if let Some(entered) = pause {
                let (release, wait) = oneshot::channel();
                let _ = entered.send(release);
                let _ = wait.await;
            }
            let _ = mailbox
                .send(Input::Mailbox(MailboxEvent {
                    ticket,
                    holder: session.grant.installation,
                    conn: session.conn.stable_id(),
                    step: Step::Page { since, seen, answer },
                }))
                .await;
        });
    }

    /// A page (or the failure) of a running pull came back, or the plaintext records for what
    /// it could not open.
    pub(super) async fn mailbox_event(&mut self, event: MailboxEvent) {
        let MailboxEvent {
            ticket,
            holder,
            conn,
            step,
        } = event;
        let step = match step {
            Step::Announced { told, answer } => {
                self.announce_answered(ticket, holder, told, answer);
                return;
            }
            Step::Notified { head, seen, answer } => {
                self.notify_answered(ticket, (holder, conn), (head, seen), answer);
                return;
            }
            Step::History { asked, answer } => {
                self.history_answered(ticket, (holder, conn), asked, answer)
                    .await;
                return;
            }
            Step::Names { asked, answer } => {
                self.names_answered(ticket, (holder, conn), asked, answer).await;
                return;
            }
            Step::Handoff {
                key,
                ct_hash,
                session,
                answer,
            } => {
                self.handoff_answered(ticket, key, ct_hash, *session, answer)
                    .await;
                return;
            }
            step => step,
        };
        // Only the answer of the pull running over that session counts.
        if self
            .messages
            .mailbox
            .pulls
            .get(&holder)
            .is_none_or(|pull| pull.conn != conn)
        {
            return;
        }
        let Some(request) = self.ready().ok().filter(|r| r.ticket == ticket) else {
            self.messages.mailbox.pulls.remove(&holder);
            return;
        };
        let (next_seq, more) = match step {
            Step::Page { since, seen, answer } => {
                let (entries, next_seq, more) = match answer {
                    Ok(MailboxReply::SyncResp {
                        entries,
                        next_seq,
                        more,
                    }) if page_in_order(&entries, since, next_seq, more) => {
                        (entries, next_seq, more)
                    }
                    // Not now: asked again after a back-off.
                    Ok(MailboxReply::Busy) => {
                        self.pull_failed(holder, "busy", request).await;
                        return;
                    }
                    Err(code) => {
                        #[cfg(all(feature = "test-hooks", debug_assertions))]
                        {
                            self.messages.mailbox.trace.pull_error = Some(code);
                        }
                        if code == ErrorCode::NetworkTimeout {
                            self.unanswered(holder, conn, seen);
                        }
                        self.pull_failed(holder, "request", request).await;
                        return;
                    }
                    // `Refused`, or a page out of order: no syncing over this session for now.
                    Ok(_) => {
                        let now = self.schedule_now();
                        self.messages.mailbox.stop(conn, holder, now);
                        self.end_pull(holder, Ended::Stopped, request).await;
                        return;
                    }
                };
                let summary = self.pull_page(holder, entries, request).await;
                if self.messages.mailbox.halted() {
                    self.messages.mailbox.pulls.remove(&holder);
                    return;
                }
                let Ok(summary) = summary else {
                    self.pull_failed(holder, "entries", request).await;
                    return;
                };
                if !summary.unopened.is_empty() {
                    let page = Resolving {
                        next_seq,
                        more,
                        unopened: summary.unopened,
                    };
                    self.resolve_unopened(holder, conn, page, request).await;
                    return;
                }
                (next_seq, more)
            }
            Step::Plain { page, answers } => {
                if !self
                    .take_plain(holder, conn, &page.unopened, answers, request)
                    .await
                {
                    return;
                }
                (page.next_seq, page.more)
            }
            Step::Texts { asked, answers } => {
                self.take_texts(holder, conn, asked, answers, request).await;
                return;
            }
            Step::Handoff { .. }
            | Step::Announced { .. }
            | Step::Notified { .. }
            | Step::History { .. }
            | Step::Names { .. } => {
                unreachable!("taken above")
            }
        };
        let pulled = MailboxDbOp::Pulled { holder, next_seq };
        if self.mailbox_db(pulled, request).await.is_err() {
            self.pull_failed(holder, "storage", request).await;
            return;
        }
        #[cfg(all(feature = "test-hooks", debug_assertions))]
        {
            let mailbox = &mut self.messages.mailbox;
            mailbox.pages += 1;
            if mailbox.halt_after_pages.is_some_and(|n| mailbox.pages >= n) {
                mailbox.halted = true;
                mailbox.pulls.remove(&holder);
                return;
            }
        }
        if !more {
            self.ask_for_texts(holder, conn, request).await;
            return;
        }
        let session = self
            .own_sessions()
            .into_iter()
            .find(|s| s.conn.stable_id() == conn);
        match session {
            Some(session) => self.request_page(&session, next_seq, request),
            // The rest of the log over another session, if one comes.
            None => self.pull_failed(holder, "session_gone", request).await,
        }
    }

    /// The end of `holder`'s log: the pull is over once `holder` was asked for the texts of its log
    /// that waited for a contact who is here now.
    async fn ask_for_texts(&mut self, holder: InstallationId, conn: usize, request: Request) {
        let asked = match self.mailbox_db(MailboxDbOp::Met(holder), request).await {
            Ok(MailboxDbReply::Met(keys)) => keys,
            _ => {
                self.pull_failed(holder, "storage", request).await;
                return;
            }
        };
        let session = self
            .own_sessions()
            .into_iter()
            .find(|s| s.conn.stable_id() == conn);
        let (false, Some(session)) = (asked.is_empty(), session) else {
            self.end_pull(holder, Ended::Done, request).await;
            return;
        };
        let mailbox = self.auth.send.clone();
        let ticket = request.ticket;
        tokio::spawn(async move {
            let mut answers = Vec::new();
            for key in &asked {
                let body = MailboxFrame::TextReq(*key).encode();
                let answer = exchange(&session, &body).await;
                let resolved =
                    matches!(answer, Ok(MailboxReply::Text { .. } | MailboxReply::NoPlain));
                answers.push(answer);
                if !resolved {
                    break;
                }
            }
            let step = Step::Texts { asked, answers };
            let _ = mailbox
                .send(Input::Mailbox(MailboxEvent {
                    ticket,
                    holder,
                    conn,
                    step,
                }))
                .await;
        });
    }

    /// Stores what `holder` answered for `asked`. A text it does not have is not waited for any
    /// more.
    async fn take_texts(
        &mut self,
        holder: InstallationId,
        conn: usize,
        asked: Vec<MessageKey>,
        answers: Vec<Result<MailboxReply, ErrorCode>>,
        request: Request,
    ) {
        for (key, answer) in asked.into_iter().zip(answers) {
            let taken = match answer {
                Ok(MailboxReply::Text {
                    record,
                    payload_hash,
                    seen,
                }) if record.key() == key => {
                    self.store_plain(holder, record, payload_hash, seen, request)
                        .await
                }
                Ok(MailboxReply::Text { .. } | MailboxReply::NoPlain) => Ok(()),
                // An older device answers `Busy` each time: its texts wait for the next pull.
                Ok(_) => {
                    self.end_pull(holder, Ended::Done, request).await;
                    return;
                }
                Err(_) => {
                    self.pull_failed(holder, "request", request).await;
                    return;
                }
            };
            if self.messages.mailbox.halted() {
                self.messages.mailbox.pulls.remove(&holder);
                return;
            }
            // Taken or not, it is not asked for again.
            let stop = MailboxDbOp::StopWaiting(key);
            if taken.is_err() || self.mailbox_db(stop, request).await.is_err() {
                self.pull_failed(holder, "entries", request).await;
                return;
            }
        }
        self.ask_for_texts(holder, conn, request).await;
    }

    /// A contact was added: a pull brings what waited for it, from each device in reach that has
    /// some.
    pub(super) async fn mailbox_contact_added(&mut self, request: Request) {
        for session in self.own_sessions() {
            let holder = session.grant.installation;
            if let Ok(MailboxDbReply::Met(keys)) =
                self.mailbox_db(MailboxDbOp::Met(holder), request).await
                && !keys.is_empty()
            {
                self.messages.mailbox.schedule(holder);
            }
        }
    }

    /// Whether `conversation`, with a message of `sender`, is with somebody this device deleted as a
    /// contact.
    fn deleted_contact(&self, conversation: ConversationId, sender: PeerId) -> bool {
        self.local().is_ok_and(|local| {
            let own = local.keys.peer_id();
            local.removed.peers().any(|peer| {
                peer == sender || conversation_id(own, peer).ok() == Some(conversation)
            })
        })
    }

    /// Processes one page's entries in `seq` order. `Err` when an entry could not be processed
    /// for now (storage, authority): the page is pulled again later.
    pub(super) async fn pull_page(
        &mut self,
        holder: InstallationId,
        entries: Vec<LogEntry>,
        request: Request,
    ) -> Result<PullSummary, CoreError> {
        let own = self.local()?.device.installation_id();
        let mut unopened = Vec::new();
        for entry in entries {
            if self.messages.mailbox.halted() {
                break;
            }
            if let Entry::Unopened(entry) = self.pull_entry(holder, entry, own, request).await? {
                unopened.push(entry);
            }
        }
        Ok(PullSummary { unopened })
    }

    async fn pull_entry(
        &mut self,
        holder: InstallationId,
        entry: LogEntry,
        own: InstallationId,
        request: Request,
    ) -> Result<Entry, CoreError> {
        let LogEntry {
            seq,
            conversation,
            sender_peer,
            sender_install,
            recorded_at_ms,
            body,
        } = entry;
        // Notes are always processed, whoever logged them: a note about this device's own
        // message is how it learns what another device did with it.
        let inner = match body {
            EntryBody::Frame(inner) => inner,
            body @ (EntryBody::Delivered { .. } | EntryBody::HandoffWithdraw { .. }) => {
                let entry = LogEntry {
                    seq,
                    conversation,
                    sender_peer,
                    sender_install,
                    recorded_at_ms,
                    body,
                };
                let op = MailboxDbOp::ApplyNote {
                    entry,
                    own: self.current_installations(self.local()?.keys.peer_id()),
                    now: self.services.clock.wall_ms(),
                };
                return match self.mailbox_db(op, request).await {
                    Err(error) if error.code != ErrorCode::InvalidMessage => Err(error),
                    _ => Ok(Entry::Taken),
                };
            }
            // Only the device that sent the message acts on it (Ruling 1).
            EntryBody::HandoffStop {
                msg_id,
                class,
                epoch,
            } => {
                if sender_install == own && sender_peer == self.local()?.keys.peer_id() {
                    self.handoff_stopped(conversation, msg_id, (class, epoch), request)
                        .await?;
                }
                return Ok(Entry::Taken);
            }
        };
        // Ruling 1: a frame this device sent is in its own state already.
        if sender_install == own {
            return Ok(Entry::Taken);
        }
        let from = Origin {
            peer: sender_peer,
            installation: sender_install,
        };
        let via = Via::Mailbox { holder };
        let result = match MlsFrame::decode(&inner) {
            Ok(MlsFrame::App {
                conversation: id,
                ciphertext,
            }) if id == conversation => {
                let ct_hash: [u8; 32] = Sha256::digest(&ciphertext).into();
                // Whatever kept it from opening (no group: a Welcome or Commit this device did
                // not take from the log; an old or far-ahead state) or from being taken (its
                // leaf no longer a current device here), it goes to the plaintext hand-over.
                self.receive_app(from, id, ciphertext, &via, request)
                    .await
                    .map(|reply| match reply {
                        Some(MlsReply::ContactRequired)
                            if self.deleted_contact(conversation, sender_peer) =>
                        {
                            Entry::Taken
                        }
                        Some(MlsReply::DecryptFailed { .. } | MlsReply::ContactRequired) => {
                            Entry::Unopened(Unopened {
                                seq,
                                conversation,
                                sender_peer,
                                sender_install,
                                ct_hash,
                            })
                        }
                        _ => Entry::Taken,
                    })
            }
            Ok(
                frame @ (MlsFrame::Commit {
                    conversation: id, ..
                }
                | MlsFrame::Welcome {
                    conversation: id, ..
                }),
            ) if id == conversation => self
                .mls_request(from, frame, &via, request)
                .await
                .map(|_| Entry::Taken),
            // Nothing a log holds: nothing to do with it.
            _ => Ok(Entry::Taken),
        };
        match result {
            // An entry that can never be taken (it contradicts this device's state) does not
            // hold the log up.
            Err(error) if error.code == ErrorCode::InvalidMessage => Ok(Entry::Taken),
            result => result,
        }
    }

    /// The `App` entries of a page this device could not open (spec 6.3): the holder is asked
    /// for their plaintext records, one `PlainReq` after another in a spawned task (Ruling 17),
    /// and the answers come back as `Step::Plain`. Until every entry is resolved the page's
    /// cursor does not move (Ruling 5).
    async fn resolve_unopened(
        &mut self,
        holder: InstallationId,
        conn: usize,
        page: Resolving,
        request: Request,
    ) {
        let Some(session) = self
            .own_sessions()
            .into_iter()
            .find(|s| s.conn.stable_id() == conn)
        else {
            // The session is gone: the page is pulled again over the next one.
            self.pull_failed(holder, "session_gone", request).await;
            return;
        };
        let mailbox = self.auth.send.clone();
        let ticket = request.ticket;
        #[cfg(all(feature = "test-hooks", debug_assertions))]
        let pause = self.messages.mailbox.pause_page.take();
        tokio::spawn(async move {
            let mut answers = Vec::new();
            for entry in &page.unopened {
                let body = MailboxFrame::PlainReq { seq: entry.seq }.encode();
                let answer = exchange(&session, &body).await;
                let resolved = matches!(answer, Ok(MailboxReply::Plain(_) | MailboxReply::NoPlain));
                answers.push(answer);
                if !resolved {
                    break;
                }
            }
            #[cfg(all(feature = "test-hooks", debug_assertions))]
            if let Some(entered) = pause {
                let (release, wait) = oneshot::channel();
                let _ = entered.send(release);
                let _ = wait.await;
            }
            let _ = mailbox
                .send(Input::Mailbox(MailboxEvent {
                    ticket,
                    holder,
                    conn,
                    step: Step::Plain { page, answers },
                }))
                .await;
        });
    }

    /// Takes the holder's answers to the `PlainReq`s for `unopened`, in order: a record is
    /// stored, `NoPlain` skips its entry (the message is missing here). True when every entry
    /// was resolved so the page is done; otherwise the pull ended and the page is pulled again
    /// later (a failed request, storage), or no more over this session (`Refused`, a record
    /// of another message).
    async fn take_plain(
        &mut self,
        holder: InstallationId,
        conn: usize,
        unopened: &[Unopened],
        answers: Vec<Result<MailboxReply, ErrorCode>>,
        request: Request,
    ) -> bool {
        let complete = answers.len() == unopened.len();
        for (entry, answer) in unopened.iter().zip(answers) {
            match answer {
                Ok(MailboxReply::Plain(record)) if entry.matches(&record) => {
                    let stored = self
                        .store_plain(holder, record, entry.ct_hash, false, request)
                        .await;
                    if self.messages.mailbox.halted() {
                        self.messages.mailbox.pulls.remove(&holder);
                        return false;
                    }
                    if stored.is_err() {
                        self.pull_failed(holder, "entries", request).await;
                        return false;
                    }
                }
                Ok(MailboxReply::NoPlain) => {
                    #[cfg(all(feature = "test-hooks", debug_assertions))]
                    {
                        self.messages.mailbox.missing += 1;
                    }
                }
                // Not now: the page is pulled (and its entries asked for) again after a back-off.
                Ok(MailboxReply::Busy) => {
                    self.pull_failed(holder, "busy", request).await;
                    return false;
                }
                Err(_code) => {
                    #[cfg(all(feature = "test-hooks", debug_assertions))]
                    {
                        self.messages.mailbox.trace.pull_error = Some(_code);
                    }
                    self.pull_failed(holder, "request", request).await;
                    return false;
                }
                Ok(_) => {
                    let now = self.schedule_now();
                    self.messages.mailbox.stop(conn, holder, now);
                    self.end_pull(holder, Ended::Stopped, request).await;
                    return false;
                }
            }
        }
        if !complete {
            self.pull_failed(holder, "plain", request).await;
        }
        complete
    }

    /// Stores one handed-over plaintext record, of the text whose ciphertext hashes to `ct_hash`,
    /// in the conversation it belongs to here, under the rules its ciphertext would have been
    /// taken by (`receive_app`). A text from the other account stored just now is notified with
    /// the rest of the pull. Without the contact only its key is kept, and nothing of a contact
    /// deleted here.
    async fn store_plain(
        &mut self,
        holder: InstallationId,
        record: PlainRecord,
        ct_hash: [u8; 32],
        seen: bool,
        request: Request,
    ) -> Result<(), CoreError> {
        let key = record.key();
        let own = record.sender_peer == self.local()?.keys.peer_id();
        let Some(peer) = self
            .conversation_peer(record.conversation, record.sender_peer)
            .filter(|peer| own || *peer == record.sender_peer)
        else {
            // Deleted while the answer was on its way.
            if self.deleted_contact(key.conversation, key.sender) {
                return Ok(());
            }
            let op = MailboxDbOp::Wait { key, holder };
            return self.mailbox_db(op, request).await.map(|_| ());
        };
        let op = MailboxDbOp::StorePlain {
            record: Box::new(record),
            peer,
            ct_hash,
            seen,
            holder,
            now: self.services.clock.wall_ms(),
        };
        match self.mailbox_db(op, request).await {
            Ok(MailboxDbReply::Stored(true)) if !own => {
                let via = Via::Mailbox { holder };
                self.text_stored(key, &via, request).await;
                Ok(())
            }
            // A record that contradicts this device's state is not taken.
            Ok(_) => Ok(()),
            Err(error) if error.code == ErrorCode::InvalidMessage => Ok(()),
            Err(error) => Err(error),
        }
    }

    /// A text from the other account was stored just now: notified at once when it came
    /// directly, with the rest of its pull when it came from another own device's log (the
    /// storing transaction marked it for that, Ruling 35), with the rest of its fetch when it came
    /// from a server queue (marked the same way, under this device), and by the push's own
    /// processing when a push brought it (`push_received`, which knows whether it was read
    /// already).
    pub(super) async fn text_stored(&mut self, key: MessageKey, via: &Via, request: Request) {
        self.messages.group.text_stored();
        match via {
            Via::Direct(_) => self.notify(vec![key], Vec::new(), request).await,
            Via::Push | Via::Queue => {}
            Via::Mailbox { .. } => {
                #[cfg(all(feature = "test-hooks", debug_assertions))]
                {
                    let mailbox = &mut self.messages.mailbox;
                    mailbox.stored += 1;
                    if mailbox.halt_after.is_some_and(|n| mailbox.stored >= n) {
                        mailbox.halted = true;
                    }
                }
            }
        }
    }

    /// My `Read` receipt from another own device made messages of `conversation` read here:
    /// notified at once when it came directly, at the end of its pull when it came from a log.
    pub(super) async fn read_synced(
        &mut self,
        conversation: ConversationId,
        via: &Via,
        request: Request,
    ) {
        match via {
            Via::Direct(_) | Via::Push | Via::Queue => {
                self.notify(Vec::new(), vec![conversation], request).await
            }
            Via::Mailbox { holder, .. } => {
                if let Some(pull) = self.messages.mailbox.pulls.get_mut(holder) {
                    pull.read.insert(conversation);
                }
            }
        }
    }

    /// The pull from `holder` is over: what pulls from it stored and is still unread is
    /// notified, per conversation, in one event, with the conversations it found read
    /// elsewhere; also what a run that died before its pull ended stored (Ruling 35). A pull that
    /// failed is tried again after a back-off (final review I1: nothing else may come to pull
    /// again); one that got to the end of the log ends the back-off.
    /// A pull from `holder` failed for now (`reason`, a fixed name the e2e m6 facts note:
    /// busy, request, entries, storage, session_gone, plain); it is tried again after a back-off.
    async fn pull_failed(&mut self, holder: InstallationId, reason: &'static str, request: Request) {
        #[cfg(all(feature = "test-hooks", debug_assertions))]
        if self.messages.mailbox.pulls.contains_key(&holder) {
            self.messages.mailbox.trace.pull_failure = Some(reason);
        }
        #[cfg(not(all(feature = "test-hooks", debug_assertions)))]
        let _ = reason;
        self.end_pull(holder, Ended::Failed, request).await;
    }

    async fn end_pull(&mut self, holder: InstallationId, ended: Ended, request: Request) {
        let Some(pull) = self.messages.mailbox.pulls.remove(&holder) else {
            return;
        };
        let now = self.schedule_now();
        let mailbox = &mut self.messages.mailbox;
        let done = matches!(ended, Ended::Done);
        #[cfg(all(feature = "test-hooks", debug_assertions))]
        match ended {
            Ended::Done => mailbox.trace.pulls_done += 1,
            Ended::Failed => mailbox.trace.pulls_failed += 1,
            Ended::Stopped => mailbox.trace.pulls_stopped += 1,
        }
        mailbox.finish_pull(holder, ended, pull.again, now);
        let op = MailboxDbOp::TakeNotify {
            holder: Some(holder),
            running: Vec::new(),
            read: pull.read.into_iter().collect(),
        };
        // A failure leaves the marks for the next pull from it, or the next start.
        if let Ok(MailboxDbReply::Notify(items)) = self.mailbox_db(op, request).await {
            self.publish_notify(items);
        }
        if done {
            // A read clear push (M7 spec 7) waits for a sync to end.
            self.push_pull_done();
            self.history_pulled(holder, pull.conn);
        }
    }

    /// The texts a fetch from this device's server queues stored (marked under this device,
    /// like a pull's) are notified per conversation in one event (M8 spec 4: alerted once).
    pub(super) async fn notify_fetched(&mut self, request: Request) {
        let Ok(local) = self.local() else {
            return;
        };
        let op = MailboxDbOp::TakeNotify {
            holder: Some(local.device.installation_id()),
            running: Vec::new(),
            read: Vec::new(),
        };
        // A failure leaves the marks for the next fetch's end, or the next start.
        if let Ok(MailboxDbReply::Notify(items)) = self.mailbox_db(op, request).await {
            self.publish_notify(items);
        }
    }

    async fn notify(&mut self, keys: Vec<MessageKey>, read: Vec<ConversationId>, request: Request) {
        if let Ok(MessageDbReply::Notify(items)) = self
            .message_db(MessageDbOp::NotifyItems(keys, read), request)
            .await
        {
            self.publish_notify(items);
        }
    }

    pub(super) fn publish_notify(&mut self, mut items: Vec<crate::event::NotifyItem>) {
        if items.is_empty() {
            return;
        }
        // The alias, and a fetch for a wake push taking over its generic notification (M7).
        self.push_notify_items(&mut items);
        #[cfg(all(feature = "test-hooks", debug_assertions))]
        {
            let new: u64 = items.iter().map(|i| u64::from(i.new_messages)).sum();
            let mailbox = &mut self.messages.mailbox;
            mailbox.alerts += u64::from(new > 0);
            mailbox.alerted_messages += new;
        }
        self.bus.publish(crate::CoreEvent::Notify { items });
    }
}
