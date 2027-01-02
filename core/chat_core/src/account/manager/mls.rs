//! The MLS group lifecycle protocol of the account actor (spec 4.4-4.6, frame kind 17).
//!
//! * `ensure_group` first asks the connected devices of the peer and of this account whether
//!   the conversation has a group. If one says yes this device sends it a `JoinRequest` with a
//!   new KeyPackage and waits for the Welcome; otherwise it collects KeyPackages from those
//!   devices and creates the group.
//! * A device that gets a message of a group it is not in waits 30 s for the Welcome of whoever
//!   added it, and then asks for the group in the same way (`poll_outside`, M9 spec 16). One whose
//!   Welcome does not open asks at once.
//! * `sync_members` keeps the group in step with both accounts' device lists: one own Commit at
//!   a time, queued in `mls_delivery` for every other member installation (and a Welcome for
//!   every added one) until each of them acknowledges it.
//! * A received Commit or Welcome is applied, settled as a fork or a second group, or held while
//!   a device is missing from a cached record and that record is looked up again.
//! * A fork deeper than the one stored epoch drops the group and rejoins it, rate limited.
//!
//! Every MLS change is one storage-writer operation (`message/mls_group.rs`), a single SQL
//! transaction. Requests to other devices run in spawned tasks and report back through the
//! actor mailbox (`Input::Mls`), so neither a transaction nor an actor turn waits on a peer.
//!
//! A Welcome does not carry the first-Commit hash that `mls_conversation` keeps and that picks
//! the winner between two groups. A device takes it from a `GroupInfo` reply of the installation
//! that sends the Welcome: after its own `GroupQuery` (the join path) it has it already; for a
//! Welcome it did not ask for (the creator added it) it answers `Busy`, queries the sender, and
//! joins on the sender's next delivery attempt.
use super::*;
use crate::account::{
    Lookup, auth,
    connection::{Input, Session, unanswered},
};
use crate::message::mls_group::{
    Committed, DELIVER_COMMIT, DELIVER_WELCOME, Delivery, DueDelivery, Giving, GroupOp, GroupReply,
    KEY_PACKAGES_PER_OWN_DEVICE, Outcome, OwnWelcome, Plan,
};
use crate::message::store::{MessageDbOp, MessageDbReply, OpenFrom, conversation_id};
use crate::message::types::{BlockReason, ConversationId, MessageKey};
use crate::message::wire::{Frame, RejectReason};
use crate::mls::{
    group::{
        CLASS_FUTURE_EPOCH, CLASS_NO_GROUP, CLASS_OTHER, CLASS_OUT_OF_ORDER, inspect_key_package,
        is_welcome_for,
    },
    identity::{MlsCredential, verify_leaf},
    wire::{MlsFrame, MlsReply},
};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet, VecDeque};

/// How long a sent `JoinRequest` waits for its Welcome before the device asks again.
const JOIN_WAIT_MS: u64 = 10_000;
/// Pause before asking again when no device could help.
const RETRY_MS: u64 = 2_000;
/// How long the `Welcome` of whoever added this device may take before it asks another device.
/// After each question that brought none it waits twice as long, up to `WELCOME_WAIT_MAX_MS`.
const WELCOME_WAIT_MS: u64 = 30_000;
const WELCOME_WAIT_MAX_MS: u64 = 300_000;
/// Pause between two lookups of one account for the holds waiting on it.
pub(super) const LOOKUP_RETRY_MS: u64 = 30_000;
/// Pause before planning again while the own Commit is unacknowledged.
const SYNC_RETRY_MS: u64 = 1_000;
/// A removal and an answer to a `JoinRequest` wait this long at most for the acknowledgement of the last own
/// Commit: a request that is lost (`REQUEST_TIMEOUT`) goes again meanwhile. Who could answer may be off or gone.
const ANSWER_WAIT_MS: u64 = 10_000;
/// A device that the contact revoked is left this long to the Commits of the contact's own devices, once one
/// of them is connected, and `ANSWER_WAIT_MS` at most. They may have two on their way, and one made here
/// would be a fork of two steps.
const THEIR_COMMIT_WAIT_MS: u64 = 2_000;
/// A recipient of a queued Commit/Welcome without a session is dialed at most this often.
pub(super) const DIAL_RETRY_MS: u64 = 30_000;
/// Limit for one such dial and its handshake.
const DIAL_TIMEOUT: Duration = Duration::from_secs(10);
/// The queued deliveries are looked through for recipients to dial at most this often.
const DIAL_CHECK_MS: u64 = 1_000;
const REQUEST_TIMEOUT: Duration = Duration::from_secs(5);
const LOOKUP_TIMEOUT: Duration = Duration::from_secs(10);
/// How often an empty `mls_hold` is looked at again (rows can be written outside this actor).
const HOLD_CHECK_MS: u64 = 30_000;
/// A conversation that keeps answering class 2 (a Commit it will never get) this long rejoins.
const MISSING_REJOIN_MS: u64 = 30_000;
/// It lets nobody into its group meanwhile, for this long at most: the attempt of the Commit that makes it
/// rejoin comes 31 to 63 s after the first one.
const MISSING_BUSY_MS: u64 = 90_000;
/// A contact's device that lacks a Commit has this long to get it from the device that made it. Then
/// this device makes another one, which tells it to rejoin (`lacks_commit`).
const COMMIT_WAIT_MS: u64 = 30_000;
/// An account that refused kind 17 (an M4 app) is not asked again for this long, doubling up to
/// `OUTDATED_MAX_MS`, unless its record changes.
const OUTDATED_RETRY_MS: u64 = 300_000;
const OUTDATED_MAX_MS: u64 = 3_600_000;
/// A KeyPackageRequest from one installation is answered at most once per this long (`Busy`
/// otherwise), and at most `KEY_PACKAGES_PER_ASKER` KeyPackages handed to it are kept; minting
/// another deletes its oldest. The store keeps at most `KEY_PACKAGES_TOTAL` in all.
const KEY_PACKAGE_GAP_MS: u64 = 1_000;
const KEY_PACKAGES_PER_ASKER: usize = 4;
/// Another device of this account asks once for each chat when this one is new. It may hold
/// `KEY_PACKAGES_PER_OWN_DEVICE` that no Welcome has used. The oldest gives way once it is this old: its
/// Welcome waits `WELCOME_HOLD_MS`, and longer on a bad connection.
const OWN_KEY_PACKAGE_MS: u64 = 120_000;
/// A device moves a conversation's group to a new epoch on its own (an empty Commit, C1) at
/// most this many times per `RECOVERY_WINDOW_MS`, so a sender cannot make it spin Commits.
const RECOVERY_LIMIT: usize = 4;
const RECOVERY_WINDOW_MS: u64 = 3_600_000;
/// The conversation argument of group operations that are not about one conversation.
const NO_CONVERSATION: ConversationId = ConversationId([0; 32]);

/// Where `ensure_group` stands for a conversation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GroupState {
    /// The group exists on this device.
    Ready,
    /// A `JoinRequest` was accepted; the Welcome has not arrived yet.
    Joining,
    /// Asking, collecting KeyPackages, or no device to ask is connected.
    WaitingForPeer,
}

enum Phase {
    Querying {
        peer: PeerId,
        waiting: BTreeSet<InstallationId>,
        /// The answering installation with the smallest first-Commit hash.
        found: Option<(InstallationId, [u8; 32])>,
        asked: Vec<InstallationId>,
    },
    Collecting {
        peer: PeerId,
        waiting: BTreeSet<InstallationId>,
        key_packages: Vec<Vec<u8>>,
        /// The peer account's installations asked; whether one of them sent a KeyPackage, and
        /// which answered `ContactRequired` (they have not added this account).
        peer_devices: BTreeSet<InstallationId>,
        peer_answered: bool,
        peer_refused: Vec<InstallationId>,
        /// An introduction to the peer was pending when the requests went out.
        introducing: bool,
    },
    Joining {
        since: u64,
    },
    Idle {
        until: u64,
    },
}

/// A conversation from which something came that this device cannot open, as it has no group there:
/// somebody added it, and the `Welcome` is not here yet, or was of no use.
struct Outside {
    peer: PeerId,
    /// When it asks who has the group (scheduler time).
    ask_at: u64,
    /// How often it asked.
    asks: u32,
    /// The last time, nobody said that they have the group.
    nobody: bool,
}

impl Outside {
    fn new(peer: PeerId, ask_at: u64) -> Self {
        Self { peer, ask_at, asks: 0, nobody: false }
    }
    /// It asked at `now`, and asks again after a pause if it is still without the group then.
    fn asked(&mut self, now: u64, nobody: bool) {
        self.asks = self.asks.saturating_add(1);
        let wait = WELCOME_WAIT_MS << self.asks.min(4);
        self.ask_at = now.saturating_add(wait.min(WELCOME_WAIT_MAX_MS));
        self.nobody = nobody;
    }
}

/// First-Commit hashes that a device told, each for one Welcome from it. That device may have another group
/// by the next one.
#[derive(Default)]
struct Known {
    /// For the Welcome with the SHA-256 that comes first here.
    welcome: Option<([u8; 32], [u8; 32])>,
    /// For the answer to the last `JoinRequest`: made for the KeyPackage in `join_key_packages`.
    join: Option<[u8; 32]>,
}

/// KeyPackages being collected for one `sync_members` Commit.
struct Collect {
    peer: PeerId,
    waiting: BTreeSet<InstallationId>,
    key_packages: Vec<Vec<u8>>,
    remove: Vec<InstallationId>,
    /// A device gave no KeyPackage that can be used.
    missed: bool,
}

/// What this device's next Commit in a conversation waits for (`held_up`).
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Wait {
    /// The acknowledgement of its last one.
    Answer,
    /// The contact's own Commits.
    Contact,
    /// The same, with one of the contact's devices connected.
    Connected,
}

#[derive(Default)]
pub(crate) struct Runtime {
    /// Conversations that need a group; every poll drives `ensure_group` until it is ready.
    wanted: BTreeMap<ConversationId, PeerId>,
    outside: BTreeMap<ConversationId, Outside>,
    /// By conversation: a device took a Welcome, so the copies of texts that it could not open go again
    /// (`copy_until_joined`). Kept while one waits, and gone with the contact, which gets none then.
    pub(super) joined: BTreeMap<ConversationId, tokio::sync::watch::Sender<()>>,
    phases: BTreeMap<ConversationId, Phase>,
    /// First-Commit hashes from `GroupInfo` replies, by conversation and answering installation.
    known: BTreeMap<(ConversationId, InstallationId), Known>,
    learning: BTreeSet<(ConversationId, InstallationId)>,
    /// Hash of the Welcome each conversation's group was joined with, to tell a resent Welcome
    /// from a competing one for the same epoch.
    joined_with: BTreeMap<ConversationId, [u8; 32]>,
    /// Conversations to compare with the device lists, not before the given time.
    sync: BTreeMap<ConversationId, (PeerId, u64)>,
    collecting: BTreeMap<ConversationId, Collect>,
    /// Since when something waits before this device makes its next Commit (`held_up`), and in which epoch.
    held_up: BTreeMap<(ConversationId, Wait), (u64, Option<u64>)>,
    /// How many times a conversation was left with a present device that is not in yet, since the
    /// device lists or the sessions changed.
    missed: BTreeMap<ConversationId, u64>,
    /// The lifecycle ticket that the requests in `phases` and `collecting` went out under. An answer
    /// that comes after it is dropped.
    ticket: u64,
    /// One delivery per recipient of a conversation at a time, in epoch order.
    pub(super) inflight: BTreeSet<(ConversationId, InstallationId)>,
    /// When each recipient of a queued delivery without a session was last dialed (or found not
    /// to be dialed), within `DIAL_RETRY_MS`.
    dials: BTreeMap<InstallationId, u64>,
    /// When each device last refused a frame under an old proof (`prove_again`), within `DIAL_RETRY_MS`.
    proving: BTreeMap<InstallationId, u64>,
    /// Lifecycle, account and device of each outstanding dial, once per attempt.
    pub(super) dialing: Vec<(u64, PeerId, InstallationId)>,
    /// Scheduler time from which `dial_unreachable` may read the queue again.
    dial_check_at: u64,
    /// `(rejoin_count, rejoin_after_ms)` of a conversation that left its group to rejoin, for
    /// the group it joins or creates next.
    rejoins: BTreeMap<ConversationId, (u32, u64)>,
    /// Earliest next lookup per account with holds.
    pub(super) lookups: BTreeMap<PeerId, u64>,
    /// Accounts whose lookup is running in a spawned task.
    looking: BTreeSet<PeerId>,
    /// `mls_hold` was found empty at this (scheduler) time; checked again after
    /// `HOLD_CHECK_MS` or as soon as something is held.
    no_holds_since: Option<u64>,
    /// Records or sessions changed since holds were last tried without a lookup.
    recheck: bool,
    /// Conversations answering class 2 (a Commit missing here): since when, and at which epoch.
    missing: BTreeMap<ConversationId, (u64, u64)>,
    /// Contacts' devices that lack a Commit which is not queued here (`lacks_commit`).
    lacking: BTreeMap<(ConversationId, InstallationId), Lacking>,
    /// Hash of the device lists and ready sessions seen by the last poll.
    fingerprint: Option<[u8; 32]>,
    /// Accounts that refused kind 17 like an M4 app: they answered the M4 `Reject
    /// (UnsupportedVersion)`, or, with no sign of MLS ever, closed the connection as that app
    /// does (`unanswered`). Messages for them wait for the update (`waiting_peer_update`), and
    /// they are not asked again before the back-off ends or their record changes.
    pub(super) outdated: BTreeMap<InstallationId, Outdated>,
    /// Installations of other accounts that answered or sent a kind 17 request properly (this
    /// run); with `mls_peer` the evidence that an installation speaks MLS, so a stream it closed
    /// is not taken for a refusal. Kept per installation: one account can run an M4 app on one
    /// device and M5 on another.
    pub(super) spoke: BTreeSet<InstallationId>,
    /// When this device last moved each conversation's group to a new epoch on its own (C1),
    /// within `RECOVERY_WINDOW_MS`.
    recoveries: BTreeMap<ConversationId, Vec<u64>>,
    /// The KeyPackage sent with each conversation's last `JoinRequest`: deleted when the device
    /// asks again (it is not going to be used), so a join that keeps failing keeps one.
    join_key_packages: BTreeMap<ConversationId, Vec<u8>>,
    /// KeyPackages handed to each asking installation (oldest first) and when it got them.
    issued: BTreeMap<InstallationId, VecDeque<(Vec<u8>, u64)>>,
    #[cfg(all(feature = "test-hooks", debug_assertions))]
    pub(super) hold_delivery: bool,
    /// While true, the answers to this device's group setup requests (`GroupQuery`, and
    /// `KeyPackageRequest`), and to the dial of a connect, wait in `held_answers` until it is
    /// false again.
    #[cfg(all(feature = "test-hooks", debug_assertions))]
    hold_answers: bool,
    /// The same for the answers to Welcomes that go on their own, not ahead of a text.
    #[cfg(all(feature = "test-hooks", debug_assertions))]
    hold_welcomes: bool,
    /// Test: the answers to copies of texts wait while it is locked, which `hold_copies` does.
    #[cfg(all(feature = "test-hooks", debug_assertions))]
    pub(super) copies: Arc<tokio::sync::Mutex<()>>,
    #[cfg(all(feature = "test-hooks", debug_assertions))]
    hold_copies: Option<tokio::sync::OwnedMutexGuard<()>>,
    #[cfg(all(feature = "test-hooks", debug_assertions))]
    held_answers: Vec<MlsEvent>,
    /// What this device answers a `KeyPackageRequest` with, instead of a KeyPackage of its own.
    #[cfg(all(feature = "test-hooks", debug_assertions))]
    key_package_answer: Option<MlsReply>,
    /// While true, this device answers every `JoinRequest` with `Busy`.
    #[cfg(all(feature = "test-hooks", debug_assertions))]
    refuse_joins: bool,
    /// The M4-peer fixture: this core behaves like a released M4 app (kind 16 only).
    #[cfg(all(feature = "test-hooks", debug_assertions))]
    pub(super) m4_peer: bool,
    /// The M4-peer fixture closes the connection on a kind 17 frame (what a released M4 app
    /// really does) instead of answering `Reject(UnsupportedVersion)`.
    #[cfg(all(feature = "test-hooks", debug_assertions))]
    m4_close: bool,
    /// Every kind 16/17 request frame this actor sent (group requests and message attempts).
    #[cfg(all(feature = "test-hooks", debug_assertions))]
    pub(super) frames: Arc<std::sync::Mutex<Vec<Vec<u8>>>>,
    /// The recipient and label of every kind 17 request frame this actor sent.
    #[cfg(all(feature = "test-hooks", debug_assertions))]
    sent: Vec<(InstallationId, String)>,
    #[cfg(all(feature = "test-hooks", debug_assertions))]
    held: u64,
    #[cfg(all(feature = "test-hooks", debug_assertions))]
    rejoined: u64,
    #[cfg(all(feature = "test-hooks", debug_assertions))]
    recovered: u64,
    /// While true, the dials `start_dial` spawns wait before they connect.
    #[cfg(all(feature = "test-hooks", debug_assertions))]
    dial_hold: tokio::sync::watch::Sender<bool>,
    /// Whom `mls_test_bar` keeps out.
    #[cfg(all(feature = "test-hooks", debug_assertions))]
    pub(super) barred: BTreeSet<InstallationId>,
    /// How many connections this actor finished with: results of the dials `start_dial`
    /// spawned, and accepted ones.
    #[cfg(all(feature = "test-hooks", debug_assertions))]
    pub(super) settled: u64,
}

/// A contact's device that lacks a Commit which is not queued here.
#[derive(Clone, Copy)]
struct Lacking {
    peer: PeerId,
    /// Its epoch, and since when it is known to be there.
    epoch: u64,
    since: u64,
    /// `COMMIT_WAIT_MS` is over, and what waits for the device was sent again to see whether it still is.
    asked: bool,
}

/// Back-off of an installation that refused kind 17.
#[derive(Clone, Copy)]
pub(crate) struct Outdated {
    /// Its account.
    peer: PeerId,
    until: u64,
    backoff: u64,
    /// Its account's accepted record when it refused; a newer one may come with an updated app.
    record: Option<[u8; 32]>,
    /// A newer record this account was already asked once about within the back-off: a record
    /// change buys one request, never repeated ones.
    asked: Option<[u8; 32]>,
}

/// Who a received Welcome is from (`welcome_peer`).
enum WelcomeFrom {
    /// The conversation's peer, a local contact (or this account's device, for that contact).
    Contact(PeerId),
    /// A device of this account, for a conversation with someone who is not a contact.
    OwnDevice,
}

#[derive(Clone, Copy)]
pub(super) enum Task {
    Query {
        conversation: ConversationId,
        installation: InstallationId,
    },
    KeyPackage {
        conversation: ConversationId,
        installation: InstallationId,
        sync: bool,
    },
    Join {
        conversation: ConversationId,
    },
    Learn {
        conversation: ConversationId,
        installation: InstallationId,
        /// SHA-256 of the Welcome it is for.
        welcome: [u8; 32],
    },
    Deliver {
        conversation: ConversationId,
        recipient: InstallationId,
        kind: u8,
        epoch: u64,
    },
    /// A record lookup for the holds waiting on `peer`.
    Lookup {
        peer: PeerId,
    },
    /// A spawned dial of `installation` (`spawn_dial`).
    Dial {
        installation: InstallationId,
        what: DialFor,
    },
    /// The pending introduction to `peer`'s inviting installation (`manager/intro.rs`), with
    /// its nonce: the answer is for that introduction only.
    Intro {
        peer: PeerId,
        nonce: [u8; 16],
    },
}

/// The relay that a member's device names in its card.
pub(super) struct CardRelay {
    pub(super) url: iroh::RelayUrl,
    /// Nobody is asked for another address of the device.
    pub(super) only: bool,
}
/// What a dial is for.
#[derive(Clone, Copy)]
pub(super) enum DialFor {
    /// The connect that is out, whose answer goes back to it (`connect_dialed`).
    Connect,
    /// A session that groups want (`manager/group/connect.rs`).
    Group,
    Other,
}

/// A dial of another device that authenticated, ready to be installed.
type DialedAccount = (
    iroh::endpoint::Connection,
    auth::AuthGrant,
    Option<Box<crate::account::publication::SignedRecord>>,
);
enum Answer {
    Reply(Result<MlsReply, ErrorCode>),
    Lookup(Result<Lookup, CoreError>),
    /// A dial run outside the actor (`spawn_dial`): the record the device showed in the exchange,
    /// if it got that far, and the connection and grant, with my own record the grant was made
    /// on when my other device showed a renewal of it this device has not taken yet (Ruling R35).
    Dial(
        Option<Box<crate::account::publication::SignedRecord>>,
        Result<DialedAccount, CoreError>,
    ),
}

/// Who made a received kind 17 request: the account and installation that sent it (its MLS
/// sender), which for an entry of another own device's log (M6) is not the session's device.
/// An `App` it carries may have been sealed by any current device of that account (M6 spec 7).
#[derive(Clone, Copy)]
pub(super) struct Origin {
    pub peer: PeerId,
    pub installation: InstallationId,
}

/// How a received kind 17 request reached this device.
pub(super) enum Via {
    /// Over an authenticated session with the device that sent it; it waits for the answer.
    Direct(Box<Session>),
    /// Own device `holder`'s log (M6 sync): nobody waits for an answer, and nothing is sent to the
    /// original sender.
    Mailbox { holder: InstallationId },
    /// A push (M7 spec 5.3): no device carried it, nobody waits for an answer, and nothing is
    /// sent to the sender (it learns of the delivery from its next direct attempt).
    Push,
    /// An entry of one of this device's server queues (M8 spec 6.4), from the device it names
    /// (`queue::QueueEntry`, a hint the frame's own checks bind): nobody waits for an answer,
    /// and a text it stores is notified when the fetch ends (`manager/queue/fetch.rs`).
    Queue,
}

/// What opening one received application ciphertext did.
pub(super) struct Received {
    /// The answer to its sender: `None` when it carried a text M4 would refuse.
    pub reply: Option<MlsReply>,
    /// The text it carried, and whether that was stored just now.
    pub text: Option<(MessageKey, bool)>,
}

/// The answer to one kind 17 request, or one record lookup, this actor started.
pub(crate) struct MlsEvent {
    ticket: u64,
    /// The account of the device that answered (the looked-up account for a lookup).
    peer: PeerId,
    /// The device that answered (none for a lookup).
    installation: Option<InstallationId>,
    task: Task,
    answer: Answer,
}

/// One request/response exchange on an authenticated session. A released M4 app answers any
/// kind 17 request with its kind 16 `Reject(UnsupportedVersion)`: `UnsupportedMessageVersion`.
pub(super) async fn exchange(session: &Session, body: &[u8]) -> Result<MlsReply, ErrorCode> {
    let work = async {
        if session.conn.close_reason().is_some() {
            return Err(ErrorCode::TransportFailed);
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
        let Ok(reply) = session.answer(&mut recv, 61_440).await else {
            return Err(unanswered(&session.conn));
        };
        if refused(session, &reply) {
            return Ok(MlsReply::GroupsOnly);
        }
        if let Ok(inner) = auth::payload(&reply, 16) {
            return Err(match crate::message::wire::decode(&inner) {
                Ok(Frame::Reject(RejectReason::UnsupportedVersion)) => {
                    ErrorCode::UnsupportedMessageVersion
                }
                _ => ErrorCode::InvalidMessage,
            });
        }
        let inner = auth::payload(&reply, 17).map_err(|_| ErrorCode::InvalidMessage)?;
        MlsReply::decode(&inner).map_err(|_| ErrorCode::InvalidMessage)
    };
    tokio::time::timeout(REQUEST_TIMEOUT, work)
        .await
        .unwrap_or(Err(ErrorCode::NetworkTimeout))
}

/// Whether the answer to a 1:1 request says that the session is for groups only, which its other
/// clones know from now on.
pub(super) fn refused(session: &Session, reply: &[u8]) -> bool {
    let inner = auth::payload(reply, 17);
    let refused = inner.is_ok_and(|i| MlsReply::decode(&i) == Ok(MlsReply::GroupsOnly));
    if refused {
        session.refuse();
    }
    refused
}

fn sha256(bytes: &[u8]) -> [u8; 32] {
    Sha256::digest(bytes).into()
}

/// Whether a conversation may get another self-made epoch (C1) at `now`: fewer than
/// `RECOVERY_LIMIT` in the last `RECOVERY_WINDOW_MS`. `recent` keeps only those.
fn recovery_allowed(recent: &mut Vec<u64>, now: u64) -> bool {
    recent.retain(|at| now.saturating_sub(*at) < RECOVERY_WINDOW_MS);
    recent.len() < RECOVERY_LIMIT
}

/// What a Commit/Welcome delivery attempt's answer means for its queued row.
pub(super) fn delivery_outcome(result: &Result<MlsReply, ErrorCode>) -> Delivery {
    match result {
        Ok(MlsReply::Ack { .. }) => Delivery::Acked,
        // An earlier Commit is still on its way to the recipient: send this again.
        Ok(MlsReply::DecryptFailed {
            class: CLASS_FUTURE_EPOCH,
            ..
        }) => Delivery::Retry,
        // Refused, or settled as a fork on the other side: resending cannot help.
        Ok(MlsReply::DecryptFailed { .. }) => Delivery::Settled,
        _ => Delivery::Retry,
    }
}

/// `delivery_outcome` of the Commit or Welcome (`kind`) that leads to `epoch`. A recipient that
/// refuses a Commit and is at that very epoch has another one for it, which won.
pub(super) fn group_delivery_outcome(
    kind: u8,
    epoch: u64,
    result: &Result<MlsReply, ErrorCode>,
) -> Delivery {
    match result {
        Ok(MlsReply::DecryptFailed {
            class: CLASS_OTHER,
            epoch: at,
        }) if kind == DELIVER_COMMIT && *at == epoch => Delivery::Lost,
        result => delivery_outcome(result),
    }
}

/// What a sent kind 17 frame is, for the test hook: the op, and for Commits and application
/// messages the MLS content type inside.
#[cfg(all(feature = "test-hooks", debug_assertions))]
fn label(body: &[u8]) -> String {
    use crate::mls::membership::content_kind;
    let Some(frame) = auth::payload(body, 17)
        .ok()
        .and_then(|inner| MlsFrame::decode(&inner).ok())
    else {
        return "unknown".into();
    };
    match frame {
        MlsFrame::App { ciphertext, .. } => format!("app:{}", content_kind(&ciphertext)),
        MlsFrame::GroupQuery { .. } => "group_query".into(),
        MlsFrame::KeyPackageRequest => "key_package_request".into(),
        MlsFrame::JoinRequest { .. } => "join_request".into(),
        MlsFrame::Commit { commit, .. } => format!("commit:{}", content_kind(&commit)),
        MlsFrame::Welcome { .. } => "welcome".into(),
        MlsFrame::ContactIntro { .. } => "contact_intro".into(),
        MlsFrame::GroupsQuery => "groups_query".into(),
    }
}

#[cfg(all(feature = "test-hooks", debug_assertions))]
pub(crate) enum MlsTest {
    Ensure(PeerId),
    Rejoin(PeerId),
    HoldDelivery(bool),
    HoldAnswers(bool),
    HoldWelcomes(bool),
    HoldCopies(bool),
    HeldGone,
    Dialing(InstallationId),
    AnswerKeyPackages(Option<MlsReply>),
    RefuseJoins(bool),
    Sent,
    SentTo(InstallationId),
    CloseSession(InstallationId),
    Bar(InstallationId, bool),
    Held,
    Rejoined,
    Recovered,
    Query(PeerId),
    AskKeyPackage(PeerId),
    M4Peer(bool),
    M4Close(bool),
    Frames,
    /// A complete kind 17 envelope to an installation.
    Exchange(InstallationId, Vec<u8>),
    /// An `Exchange` of the introduction an invite (and a name) makes.
    Intro(String, Option<String>),
    IntroHold(bool),
    HoldDials(bool),
    Dial(PeerId, InstallationId),
    Sessions,
}
#[cfg(all(feature = "test-hooks", debug_assertions))]
pub(crate) enum MlsTestReply {
    State(GroupState),
    Reply(MlsReply),
    Allowed(bool),
    Done,
    Sent(Vec<String>),
    Count(u64),
    Answers(Vec<(InstallationId, bool)>),
    Frames(Vec<Vec<u8>>),
    Sessions(u64, Vec<(InstallationId, bool)>),
}

#[cfg(all(feature = "test-hooks", debug_assertions))]
impl AccountHandle {
    async fn mls_test(&self, test: MlsTest) -> Result<MlsTestReply, CoreError> {
        self.send(|reply| Command::Mls(test, reply)).await
    }
    /// What `ensure_group` reports for the conversation with `peer` (and it keeps driving it).
    pub async fn mls_test_ensure_group(&self, peer: PeerId) -> Result<GroupState, CoreError> {
        match self.mls_test(MlsTest::Ensure(peer)).await? {
            MlsTestReply::State(state) => Ok(state),
            _ => unreachable!(),
        }
    }
    /// Leaves the conversation's group to rejoin it; false when the rate limit refuses.
    pub async fn mls_test_rejoin(&self, peer: PeerId) -> Result<bool, CoreError> {
        match self.mls_test(MlsTest::Rejoin(peer)).await? {
            MlsTestReply::Allowed(allowed) => Ok(allowed),
            _ => unreachable!(),
        }
    }
    /// Stops (or restarts) sending queued Commits and Welcomes.
    pub async fn mls_test_hold_delivery(&self, hold: bool) -> Result<(), CoreError> {
        self.mls_test(MlsTest::HoldDelivery(hold)).await.map(|_| ())
    }
    /// As `mls_test_hold_answers`, for the answers to Welcomes that go on their own.
    pub async fn mls_test_hold_welcomes(&self, hold: bool) -> Result<(), CoreError> {
        self.mls_test(MlsTest::HoldWelcomes(hold)).await.map(|_| ())
    }
    /// The same for the answers to copies of texts.
    pub async fn mls_test_hold_copies(&self, hold: bool) -> Result<(), CoreError> {
        self.mls_test(MlsTest::HoldCopies(hold)).await.map(|_| ())
    }
    /// Holds the answers to this device's group setup requests (`GroupQuery`, and
    /// `KeyPackageRequest`) and to the dial of a connect, or handles the held ones and stops holding.
    pub async fn mls_test_hold_answers(&self, hold: bool) -> Result<(), CoreError> {
        self.mls_test(MlsTest::HoldAnswers(hold)).await.map(|_| ())
    }
    /// Whether a connection that a dial brought is gone while the answer of the dial is held.
    pub async fn mls_test_held_gone(&self) -> Result<bool, CoreError> {
        match self.mls_test(MlsTest::HeldGone).await? {
            MlsTestReply::Allowed(gone) => Ok(gone),
            _ => unreachable!(),
        }
    }
    /// Whether a dial of `installation` is out, held or not.
    pub async fn mls_test_is_dialing(&self, installation: InstallationId) -> Result<bool, CoreError> {
        match self.mls_test(MlsTest::Dialing(installation)).await? {
            MlsTestReply::Allowed(dialing) => Ok(dialing),
            _ => unreachable!(),
        }
    }
    /// Answers every `KeyPackageRequest` with this, or as usual again.
    pub async fn mls_test_answer_key_packages(
        &self,
        answer: Option<MlsReply>,
    ) -> Result<(), CoreError> {
        self.mls_test(MlsTest::AnswerKeyPackages(answer))
            .await
            .map(|_| ())
    }
    /// While `refuse` is true, this device answers every `JoinRequest` with `Busy`.
    pub async fn mls_test_refuse_joins(&self, refuse: bool) -> Result<(), CoreError> {
        self.mls_test(MlsTest::RefuseJoins(refuse)).await.map(|_| ())
    }
    /// Every kind 17 frame this actor sent, as `op` or `op:content type`.
    pub async fn mls_test_sent_frames(&self) -> Result<Vec<String>, CoreError> {
        match self.mls_test(MlsTest::Sent).await? {
            MlsTestReply::Sent(sent) => Ok(sent),
            _ => unreachable!(),
        }
    }
    /// Every kind 17 frame this actor sent to `installation`, as `op` or `op:content type`.
    pub async fn mls_test_sent_frames_to(
        &self,
        installation: InstallationId,
    ) -> Result<Vec<String>, CoreError> {
        match self.mls_test(MlsTest::SentTo(installation)).await? {
            MlsTestReply::Sent(sent) => Ok(sent),
            _ => unreachable!(),
        }
    }
    /// Closes this device's sessions with `installation` (both ends see the connection close).
    pub async fn mls_test_close_session(
        &self,
        installation: InstallationId,
    ) -> Result<(), CoreError> {
        self.mls_test(MlsTest::CloseSession(installation))
            .await
            .map(|_| ())
    }
    /// While `bar`, no connection with `installation` becomes a session, whoever dialed it and
    /// however far it is by now. Sessions that are there stay.
    pub async fn mls_test_bar(
        &self,
        installation: InstallationId,
        bar: bool,
    ) -> Result<(), CoreError> {
        self.mls_test(MlsTest::Bar(installation, bar))
            .await
            .map(|_| ())
    }
    /// How many received Commits/Welcomes were held for a missing device.
    pub async fn mls_test_held_total(&self) -> Result<u64, CoreError> {
        match self.mls_test(MlsTest::Held).await? {
            MlsTestReply::Count(count) => Ok(count),
            _ => unreachable!(),
        }
    }
    /// How many rejoins this actor started (any cause).
    pub async fn mls_test_rejoin_total(&self) -> Result<u64, CoreError> {
        match self.mls_test(MlsTest::Rejoined).await? {
            MlsTestReply::Count(count) => Ok(count),
            _ => unreachable!(),
        }
    }
    /// Sends a `KeyPackageRequest` to every connected device of `peer` and waits for each (5 s
    /// limit each): installation, got a KeyPackage.
    pub async fn mls_test_ask_key_package(
        &self,
        peer: PeerId,
    ) -> Result<Vec<(InstallationId, bool)>, CoreError> {
        match self.mls_test(MlsTest::AskKeyPackage(peer)).await? {
            MlsTestReply::Answers(answers) => Ok(answers),
            _ => unreachable!(),
        }
    }
    /// How many times this actor moved a group to a new epoch on its own (C1).
    pub async fn mls_test_recovery_total(&self) -> Result<u64, CoreError> {
        match self.mls_test(MlsTest::Recovered).await? {
            MlsTestReply::Count(count) => Ok(count),
            _ => unreachable!(),
        }
    }
    /// Sends a `GroupQuery` for the conversation with `peer` to every connected device of the
    /// peer and of this account and waits for each (5 s limit each): installation, has a group.
    pub async fn mls_test_query(
        &self,
        peer: PeerId,
    ) -> Result<Vec<(InstallationId, bool)>, CoreError> {
        match self.mls_test(MlsTest::Query(peer)).await? {
            MlsTestReply::Answers(answers) => Ok(answers),
            _ => unreachable!(),
        }
    }
    /// The M4-peer fixture: from now on this core behaves like a released M4 app. It sends its
    /// queued texts as kind 16 plaintext frames, answers every kind 17 request with the M4
    /// `Reject(UnsupportedVersion)`, and keeps no MLS group. `false` is the update to M5.
    pub async fn message_test_m4_peer(&self, m4: bool) -> Result<(), CoreError> {
        self.mls_test(MlsTest::M4Peer(m4)).await.map(|_| ())
    }
    /// The M4-peer fixture as a released M4 app really answers kind 17: it closes the
    /// connection (the frame is no account frame it knows).
    pub async fn message_test_m4_peer_closing(&self, m4: bool) -> Result<(), CoreError> {
        self.mls_test(MlsTest::M4Close(m4)).await.map(|_| ())
    }
    /// Every kind 16/17 request frame this core sent so far (complete envelopes).
    pub async fn message_test_sent_frames(&self) -> Result<Vec<Vec<u8>>, CoreError> {
        match self.mls_test(MlsTest::Frames).await? {
            MlsTestReply::Frames(frames) => Ok(frames),
            _ => unreachable!(),
        }
    }
    /// Sends `frame` as is to `installation` (any account) over the ready session with it and
    /// returns the answer; a kind 16 refusal is its error code.
    pub async fn mls_test_exchange(
        &self,
        installation: InstallationId,
        frame: MlsFrame,
    ) -> Result<MlsReply, CoreError> {
        self.mls_test_exchange_bytes(installation, frame.encode().to_vec())
            .await
    }
    /// `mls_test_exchange` of an envelope that this version may not be able to make.
    pub async fn mls_test_exchange_bytes(
        &self,
        installation: InstallationId,
        body: Vec<u8>,
    ) -> Result<MlsReply, CoreError> {
        match self.mls_test(MlsTest::Exchange(installation, body)).await? {
            MlsTestReply::Reply(reply) => Ok(reply),
            _ => unreachable!(),
        }
    }
    /// Sends the introduction `invite` makes (its nonce, and `name`) to the installation that
    /// issued it, over the ready session with it, and returns the answer.
    pub async fn intro_test_send(
        &self,
        invite: String,
        name: Option<String>,
    ) -> Result<MlsReply, CoreError> {
        match self.mls_test(MlsTest::Intro(invite, name)).await? {
            MlsTestReply::Reply(reply) => Ok(reply),
            _ => unreachable!(),
        }
    }
    /// While true this core neither sends its pending introductions nor waits for them: a text
    /// to a peer that refused is held as before invite consent. The introductions stay stored.
    pub async fn intro_test_hold(&self, hold: bool) -> Result<(), CoreError> {
        self.mls_test(MlsTest::IntroHold(hold)).await.map(|_| ())
    }
    /// Holds the dials this core spawns (`start_dial`) before they connect, or lets them go.
    pub async fn mls_test_hold_dials(&self, hold: bool) -> Result<(), CoreError> {
        self.mls_test(MlsTest::HoldDials(hold)).await.map(|_| ())
    }
    /// Spawns a dial of `peer`'s device `installation` (`start_dial`); false when there is no
    /// record to dial it under.
    pub async fn mls_test_dial(
        &self,
        peer: PeerId,
        installation: InstallationId,
    ) -> Result<bool, CoreError> {
        match self.mls_test(MlsTest::Dial(peer, installation)).await? {
            MlsTestReply::Allowed(started) => Ok(started),
            _ => unreachable!(),
        }
    }
    /// How many connections this core finished with so far (results of the dials it spawned,
    /// and connections it accepted), and its live ready sessions: with which installation, and
    /// whether this device dialed it.
    pub async fn mls_test_sessions(&self) -> Result<(u64, Vec<(InstallationId, bool)>), CoreError> {
        match self.mls_test(MlsTest::Sessions).await? {
            MlsTestReply::Sessions(settled, sessions) => Ok((settled, sessions)),
            _ => unreachable!(),
        }
    }
}

impl Manager {
    #[cfg(all(feature = "test-hooks", debug_assertions))]
    pub(super) async fn mls_test(&mut self, test: MlsTest) -> Result<MlsTestReply, CoreError> {
        let own = self.local()?.keys.peer_id();
        Ok(match test {
            MlsTest::Ensure(peer) => {
                MlsTestReply::State(self.ensure_group(conversation_id(own, peer)?, peer).await?)
            }
            MlsTest::Rejoin(peer) => {
                let request = self.ready()?;
                let conversation = conversation_id(own, peer)?;
                MlsTestReply::Allowed(self.rejoin(conversation, peer, request).await?)
            }
            MlsTest::HoldDelivery(hold) => {
                self.messages.mls.hold_delivery = hold;
                MlsTestReply::Done
            }
            MlsTest::HoldCopies(hold) => {
                let mls = &mut self.messages.mls;
                mls.hold_copies = hold.then(|| mls.copies.clone().try_lock_owned().unwrap());
                MlsTestReply::Done
            }
            MlsTest::HoldAnswers(hold) | MlsTest::HoldWelcomes(hold) => {
                let mls = &mut self.messages.mls;
                match test {
                    MlsTest::HoldWelcomes(_) => mls.hold_welcomes = hold,
                    _ => mls.hold_answers = hold,
                }
                if !hold {
                    for event in std::mem::take(&mut self.messages.mls.held_answers) {
                        self.mls_event(event).await;
                    }
                }
                MlsTestReply::Done
            }
            MlsTest::HeldGone => {
                let held = &self.messages.mls.held_answers;
                MlsTestReply::Allowed(held.iter().any(|event| {
                    matches!(&event.answer, Answer::Dial(_, Ok((conn, ..))) if conn.close_reason().is_some())
                }))
            }
            MlsTest::Dialing(installation) => {
                let mut dialing = self.messages.mls.dialing.iter();
                MlsTestReply::Allowed(dialing.any(|dial| dial.2 == installation))
            }
            MlsTest::AnswerKeyPackages(answer) => {
                self.messages.mls.key_package_answer = answer;
                MlsTestReply::Done
            }
            MlsTest::RefuseJoins(refuse) => {
                self.messages.mls.refuse_joins = refuse;
                MlsTestReply::Done
            }
            MlsTest::Sent => MlsTestReply::Sent(
                self.messages
                    .mls
                    .sent
                    .iter()
                    .map(|(_, label)| label.clone())
                    .collect(),
            ),
            MlsTest::SentTo(installation) => MlsTestReply::Sent(
                self.messages
                    .mls
                    .sent
                    .iter()
                    .filter(|(to, _)| *to == installation)
                    .map(|(_, label)| label.clone())
                    .collect(),
            ),
            MlsTest::Bar(installation, bar) => {
                let barred = &mut self.messages.mls.barred;
                if bar {
                    barred.insert(installation);
                } else {
                    barred.remove(&installation);
                }
                MlsTestReply::Done
            }
            MlsTest::CloseSession(installation) => {
                for session in self.auth.registry.0.lock().unwrap().iter() {
                    if session.grant.installation == installation {
                        session.conn.close(0u32.into(), b"test close");
                    }
                }
                MlsTestReply::Done
            }
            MlsTest::M4Peer(m4) => {
                self.messages.mls.m4_peer = m4;
                self.messages.mls.m4_close = false;
                MlsTestReply::Done
            }
            MlsTest::M4Close(m4) => {
                self.messages.mls.m4_peer = m4;
                self.messages.mls.m4_close = m4;
                MlsTestReply::Done
            }
            MlsTest::Frames => {
                MlsTestReply::Frames(self.messages.mls.frames.lock().unwrap().clone())
            }
            MlsTest::Exchange(installation, body) => self.test_exchange(installation, &body).await?,
            MlsTest::Intro(invite, name) => {
                let now = self.services.clock.unix_seconds();
                let (preview, nonce) = crate::account::invite::parse_with_nonce(&invite, now)?;
                let frame = MlsFrame::ContactIntro { nonce, name };
                self.test_exchange(preview.issuing_cert.installation_id, &frame.encode())
                    .await?
            }
            MlsTest::IntroHold(hold) => {
                self.messages.intro.held = hold;
                MlsTestReply::Done
            }
            MlsTest::Held => MlsTestReply::Count(self.messages.mls.held),
            MlsTest::Rejoined => MlsTestReply::Count(self.messages.mls.rejoined),
            MlsTest::Recovered => MlsTestReply::Count(self.messages.mls.recovered),
            MlsTest::HoldDials(hold) => {
                self.messages.mls.dial_hold.send_replace(hold);
                MlsTestReply::Done
            }
            MlsTest::Dial(peer, installation) => {
                let request = self.ready()?;
                // The record of a member without a leaf may be only in the group.
                let what = DialFor::Group;
                let started = self.start_dial(peer, installation, request)
                    || self.follows_group_record(peer)
                        && self.spawn_dial(peer, installation, request, what, None);
                MlsTestReply::Allowed(started)
            }
            MlsTest::Sessions => MlsTestReply::Sessions(
                self.messages.mls.settled,
                self.auth
                    .registry
                    .0
                    .lock()
                    .unwrap()
                    .iter()
                    .filter(|s| s.ready && s.conn.close_reason().is_none())
                    .map(|s| (s.grant.installation, s.conn.side().is_client()))
                    .collect(),
            ),
            MlsTest::AskKeyPackage(peer) => {
                // Test only: this actor waits on the answers.
                let body = MlsFrame::KeyPackageRequest.encode().to_vec();
                let mut answers = Vec::new();
                for session in self.mls_sessions() {
                    if session.grant.peer == peer {
                        let got =
                            matches!(exchange(&session, &body).await, Ok(MlsReply::KeyPackage(_)));
                        answers.push((session.grant.installation, got));
                    }
                }
                MlsTestReply::Answers(answers)
            }
            MlsTest::Query(peer) => {
                // Test only: this actor waits on the answers (the devices asked do not).
                let conversation = conversation_id(own, peer)?;
                let body = MlsFrame::GroupQuery { conversation }.encode().to_vec();
                let mut answers = Vec::new();
                for session in self.mls_sessions() {
                    if session.grant.peer != peer && session.grant.peer != own {
                        continue;
                    }
                    if let Ok(MlsReply::GroupInfo { exists, .. }) = exchange(&session, &body).await
                    {
                        answers.push((session.grant.installation, exists));
                    }
                }
                MlsTestReply::Answers(answers)
            }
        })
    }

    /// Test only: this actor waits on the answer.
    #[cfg(all(feature = "test-hooks", debug_assertions))]
    async fn test_exchange(
        &self,
        installation: InstallationId,
        body: &[u8],
    ) -> Result<MlsTestReply, CoreError> {
        let session = self
            .ready_sessions()
            .into_iter()
            .find(|s| s.grant.installation == installation)
            .ok_or_else(|| unavailable(ErrorCode::PeerNotConnected))?;
        let reply = exchange(&session, body).await.map_err(unavailable)?;
        Ok(MlsTestReply::Reply(reply))
    }

    async fn group_db(
        &mut self,
        conversation: ConversationId,
        op: GroupOp,
        request: Request,
    ) -> Result<GroupReply, CoreError> {
        let gives = matches!(
            op,
            GroupOp::Create { .. }
                | GroupOp::Join { .. }
                | GroupOp::ApplyCommit { .. }
                | GroupOp::JoinRequest { .. }
                | GroupOp::Commit { .. }
                | GroupOp::Reprocess { .. }
        );
        match self
            .message_db(MessageDbOp::MlsGroupOp(conversation, op), request)
            .await?
        {
            MessageDbReply::Group(reply) => {
                if gives {
                    self.push_deliver_soon();
                }
                Ok(reply)
            }
            _ => Err(unavailable(ErrorCode::InvalidMessage)),
        }
    }
    /// Whether what needs a Commit now still waits. A Commit made too soon could end in a fork of two steps,
    /// which only a rejoin settles. The wait ends some time after its first call in an epoch.
    async fn held_up(&mut self, conversation: ConversationId, wait: Wait, request: Request) -> bool {
        let epoch = self.group_epoch(conversation, request).await.ok().flatten();
        let now = self.schedule_now();
        let held_up = self.messages.mls.held_up.entry((conversation, wait)).or_insert((now, epoch));
        if held_up.1 != epoch {
            *held_up = (now, epoch);
        }
        let limit = if wait == Wait::Connected { THEIR_COMMIT_WAIT_MS } else { ANSWER_WAIT_MS };
        now.saturating_sub(held_up.0) < limit
    }

    /// Whether what `plan` needs waits: for an acknowledgement of this device's last Commit, or for the
    /// contact's own Commits.
    async fn plan_waits(
        &mut self,
        conversation: ConversationId,
        plan: &Plan,
        request: Request,
    ) -> bool {
        if plan.unacked {
            return self.held_up(conversation, Wait::Answer, request).await;
        }
        if plan.remove.is_empty() || plan.theirs.is_empty() {
            return false;
        }
        // While a Commit is missing here, one made here helps nobody: this device is about to rejoin.
        let connected = plan.theirs.iter().any(|device| self.mls_session_for(*device).is_some());
        self.lacks_one(conversation)
            || self.held_up(conversation, Wait::Contact, request).await
                && (!connected || self.held_up(conversation, Wait::Connected, request).await)
    }

    /// Whether a Commit is missing here. Only for a while: the Commit's sender may be gone.
    fn lacks_one(&self, conversation: ConversationId) -> bool {
        let since = self.messages.mls.missing.get(&conversation).map(|(since, _)| *since);
        since.is_some_and(|since| self.schedule_now().saturating_sub(since) < MISSING_BUSY_MS)
    }

    fn giving(&self) -> Giving {
        Giving {
            queue_url: self.queue_url(),
            wall: self.services.clock.wall_ms(),
        }
    }

    /// Whether `peer`'s devices are given and asked anything 1:1: my own, and those of a contact. A
    /// deleted contact's are not, until it is added again (invite consent spec 13.4).
    pub(super) fn may_give(&self, peer: PeerId) -> bool {
        self.local().is_ok_and(|local| local.keys.peer_id() == peer) || self.is_contact(peer)
    }

    /// The sessions of `ready_sessions` that 1:1 work goes over (`may_give`).
    pub(super) fn mls_sessions(&self) -> Vec<Session> {
        let mut sessions = self.ready_sessions();
        sessions.retain(|s| self.may_give(s.grant.peer));
        sessions
    }

    /// Ready, currently authorized sessions to other installations, one per installation.
    fn ready_sessions(&self) -> Vec<Session> {
        let Ok(local) = self.local() else {
            return Vec::new();
        };
        let own = local.device.installation_id();
        let candidates: Vec<Session> = self
            .auth
            .registry
            .0
            .lock()
            .unwrap()
            .iter()
            .filter(|s| s.ready && s.grant.installation != own && s.conn.close_reason().is_none())
            .cloned()
            .collect();
        let mut seen = BTreeSet::new();
        candidates
            .into_iter()
            .filter(|s| self.grant_authorized(&s.grant) && seen.insert(s.grant.installation))
            .collect()
    }
    pub(super) fn mls_session_for(&self, installation: InstallationId) -> Option<Session> {
        self.mls_sessions()
            .into_iter()
            .find(|s| s.grant.installation == installation)
    }

    pub(super) fn launch(
        &mut self,
        session: &Session,
        body: Vec<u8>,
        task: Task,
        request: Request,
    ) {
        #[cfg(all(feature = "test-hooks", debug_assertions))]
        {
            self.messages
                .mls
                .sent
                .push((session.grant.installation, label(&body)));
            self.messages.mls.frames.lock().unwrap().push(body.clone());
        }
        let mailbox = self.auth.send.clone();
        let session = session.clone();
        let ticket = request.ticket;
        tokio::spawn(async move {
            let answer = Answer::Reply(exchange(&session, &body).await);
            let _ = mailbox
                .send(Input::Mls(MlsEvent {
                    ticket,
                    peer: session.grant.peer,
                    installation: Some(session.grant.installation),
                    task,
                    answer,
                }))
                .await;
        });
    }

    /// Records how the Commits/Welcomes sent ahead of an application message ended (the
    /// message attempt carried them over its session, `manager/messages.rs`).
    pub(super) async fn settle_ahead(
        &mut self,
        deliveries: Vec<(DueDelivery, Delivery)>,
        request: Request,
    ) -> Result<(), CoreError> {
        for (delivery, outcome) in deliveries {
            self.delivery_done(
                delivery.conversation,
                delivery.recipient,
                delivery.kind,
                delivery.epoch,
                outcome,
                request,
            )
            .await?;
        }
        Ok(())
    }

    /// Records how a queued Commit or Welcome ended. An acknowledged `Welcome` means the
    /// recipient has the group now: the routing frames it could not open before go at once.
    async fn delivery_done(
        &mut self,
        conversation: ConversationId,
        recipient: InstallationId,
        kind: u8,
        epoch: u64,
        outcome: Delivery,
        request: Request,
    ) -> Result<(), CoreError> {
        let joined = kind == DELIVER_WELCOME && matches!(outcome, Delivery::Acked);
        // The Commit that won comes from its maker. Until then the lost one stays queued, and if that
        // goes on for `MISSING_REJOIN_MS`, this device rejoins as with any missing Commit.
        let lost = outcome == Delivery::Lost
            && self.group_epoch(conversation, request).await? == Some(epoch);
        let outcome = if lost { Delivery::Retry } else { outcome };
        let now = self.schedule_now();
        let op = GroupOp::Delivered {
            recipient,
            kind,
            epoch,
            outcome,
            present: self.mls_sessions().iter().map(|s| s.grant.installation).collect(),
            now,
        };
        self.group_db(conversation, op, request).await?;
        if joined {
            if let Some(waiting) = self.messages.mls.joined.get(&conversation) {
                waiting.send_replace(());
            }
            self.push_joined(conversation, recipient, request).await?;
        }
        let Some(peer) = self.conversation_peer(conversation, self.local()?.keys.peer_id()) else {
            return Ok(());
        };
        // A text that `lacks_commit` held back, or that came before its Welcome, opens now.
        if joined && self.messages.mls.lacking.remove(&(conversation, recipient)).is_some() {
            self.wake_peer(peer, request).await?;
        }
        // Not if this device took the one that won while the answer was on its way.
        if lost && self.may_be_forked(conversation, recipient, epoch, request).await? {
            self.note_missing(conversation, peer, epoch, request).await;
        }
        Ok(())
    }

    /// The epoch of the conversation's group on this device, if it has one.
    pub(super) async fn group_epoch(
        &mut self,
        conversation: ConversationId,
        request: Request,
    ) -> Result<Option<u64>, CoreError> {
        match self.group_db(conversation, GroupOp::Info, request).await? {
            GroupReply::Info(info) => Ok(info.map(|info| info.epoch)),
            _ => Err(unavailable(ErrorCode::InvalidMessage)),
        }
    }

    /// The installations holding a leaf in the conversation's group on this device.
    pub(super) async fn group_members(
        &mut self,
        conversation: ConversationId,
        request: Request,
    ) -> Result<Vec<InstallationId>, CoreError> {
        match self
            .group_db(conversation, GroupOp::Members, request)
            .await?
        {
            GroupReply::Members(members) => Ok(members),
            _ => Err(unavailable(ErrorCode::InvalidMessage)),
        }
    }

    /// Whether installation `installation` of account `peer` shows it speaks MLS, so a stream
    /// it closed is no M4 refusal: it answered or sent a kind 17 request this run (`spoke`), it
    /// ever spoke MLS here (`mls_peer`), or it holds a leaf in our group with the account.
    /// Looked up in the account's 1:1 conversation with this one, whatever request was refused.
    /// Only for this decision: the downgrade guard reads `mls_peer` alone.
    pub(super) async fn peer_speaks_mls(
        &mut self,
        peer: PeerId,
        installation: InstallationId,
        request: Request,
    ) -> Result<bool, CoreError> {
        if self.messages.mls.spoke.contains(&installation) {
            return Ok(true);
        }
        let conversation = conversation_id(self.local()?.keys.peer_id(), peer)?;
        match self
            .group_db(
                conversation,
                GroupOp::PeerSpokeMls {
                    mark: false,
                    installation,
                },
                request,
            )
            .await?
        {
            GroupReply::Flag(spoke) => Ok(spoke),
            _ => Err(unavailable(ErrorCode::InvalidMessage)),
        }
    }

    /// The account's accepted record hash on this device.
    fn record_of(&self, peer: PeerId) -> Option<[u8; 32]> {
        self.local().ok().and_then(|local| {
            local
                .remote
                .iter()
                .find(|r| r.peer == peer)
                .map(|r| r.accepted.hash)
        })
    }

    /// The installation refused kind 17: not asked again before the back-off (doubling from
    /// `OUTDATED_RETRY_MS`) ends. A second refusal under the same record within one back-off
    /// does not extend it; a refusal under a newer record (the one re-query a record change
    /// allows) keeps that record and starts a new, doubled back-off. The account's other
    /// installations are not affected.
    pub(super) fn mark_outdated(&mut self, peer: PeerId, installation: InstallationId) {
        let now = self.schedule_now();
        let record = self.record_of(peer);
        let backoff = match self.messages.mls.outdated.get(&installation) {
            Some(o) if now < o.until && o.record == record => return,
            Some(o) => o.backoff.saturating_mul(2).min(OUTDATED_MAX_MS),
            None => OUTDATED_RETRY_MS,
        };
        self.messages.mls.outdated.insert(
            installation,
            Outdated {
                peer,
                until: now.saturating_add(backoff),
                backoff,
                record,
                asked: None,
            },
        );
    }

    /// Whether kind 17 requests to `installation` wait now: it refused within its back-off,
    /// and its account's record is the one it refused under, or a newer one it was already
    /// asked about once.
    pub(super) fn outdated_now(&self, installation: InstallationId) -> bool {
        let Some(outdated) = self.messages.mls.outdated.get(&installation) else {
            return false;
        };
        let record = self.record_of(outdated.peer);
        self.schedule_now() < outdated.until
            && (record == outdated.record || (record.is_some() && record == outdated.asked))
    }

    /// Whether the account's messages wait for its update: an installation of it refused kind
    /// 17, and no ready session reaches one that has not.
    pub(super) fn account_outdated(&self, peer: PeerId) -> bool {
        self.messages.mls.outdated.values().any(|o| o.peer == peer)
            && !self
                .mls_sessions()
                .iter()
                .any(|s| s.grant.peer == peer && !self.outdated_now(s.grant.installation))
    }

    /// A kind 17 request goes to an installation that refused before (its back-off ended, or
    /// its record changed): that record's one request is spent.
    fn note_requery(&mut self, installation: InstallationId) {
        let Some(peer) = self
            .messages
            .mls
            .outdated
            .get(&installation)
            .map(|o| o.peer)
        else {
            return;
        };
        let record = self.record_of(peer);
        if let Some(outdated) = self.messages.mls.outdated.get_mut(&installation) {
            outdated.asked = record;
        }
    }

    /// The installation answered or sent kind 17 properly: it runs M5. If it was not asked until
    /// now, its account's conversation is looked at again.
    pub(super) fn speaks_mls(&mut self, installation: InstallationId) {
        self.messages.mls.spoke.insert(installation);
        if let Some(outdated) = self.messages.mls.outdated.remove(&installation)
            && let Ok(local) = self.local()
            && let Ok(conversation) = conversation_id(local.keys.peer_id(), outdated.peer)
        {
            let sync = &mut self.messages.mls.sync;
            sync.insert(conversation, (outdated.peer, 0));
        }
    }

    /// Queued Commits/Welcomes of the conversation for `recipient`, to send ahead of an
    /// application message (none while delivery is held in tests).
    pub(super) async fn deliveries_ahead(
        &mut self,
        conversation: ConversationId,
        recipient: InstallationId,
        request: Request,
    ) -> Result<Vec<DueDelivery>, CoreError> {
        #[cfg(all(feature = "test-hooks", debug_assertions))]
        if self.messages.mls.hold_delivery {
            return Ok(Vec::new());
        }
        match self
            .group_db(conversation, GroupOp::Pending { recipient, now: self.schedule_now() }, request)
            .await?
        {
            GroupReply::Due(rows) => Ok(rows),
            _ => Err(unavailable(ErrorCode::InvalidMessage)),
        }
    }

    /// The peer of a conversation a request may concern: the sending account itself when it is
    /// a contact, or, for this account's other devices, the contact the conversation is with.
    pub(super) fn conversation_peer(&self, conversation: ConversationId, sender: PeerId) -> Option<PeerId> {
        let local = self.local().ok()?;
        let own = local.keys.peer_id();
        if sender == own {
            local
                .contacts
                .iter()
                .map(|c| c.peer)
                .find(|peer| conversation_id(own, *peer).ok() == Some(conversation))
        } else {
            (local.contacts.iter().any(|c| c.peer == sender)
                && conversation_id(own, sender).ok() == Some(conversation))
            .then_some(sender)
        }
    }

    /// The peer of a conversation whose Commit `sender` hands over: as `conversation_peer`, and also
    /// somebody who is no contact now while the group is kept (the record stays with it). Without its
    /// Commits this device could not go on in that group once the contact is added again.
    fn commit_peer(&self, conversation: ConversationId, sender: PeerId) -> Option<PeerId> {
        self.conversation_peer(conversation, sender).or_else(|| {
            let local = self.local().ok()?;
            let own = local.keys.peer_id();
            let mut kept = local.remote.iter().map(|r| r.peer);
            kept.find(|peer| {
                (sender == own || sender == *peer)
                    && conversation_id(own, *peer).ok() == Some(conversation)
            })
        })
    }

    /// Whether a Welcome for `conversation` from `sender` may be joined, and who it is from: a
    /// local contact (the contact rule of every other request), or, spec 4.4a, one of this
    /// account's own devices, whose Welcome may also bring in a conversation with someone who is
    /// not a contact yet (`own_welcome_peer` decides that). A Welcome from the other account's
    /// devices without a contact is answered `ContactRequired`.
    fn welcome_peer(&self, conversation: ConversationId, sender: PeerId) -> Option<WelcomeFrom> {
        if let Some(peer) = self.conversation_peer(conversation, sender) {
            return Some(WelcomeFrom::Contact(peer));
        }
        let own = self.local().ok()?.keys.peer_id();
        (sender == own).then_some(WelcomeFrom::OwnDevice)
    }

    /// Spec 4.4a: a Welcome from this account's own device for a conversation with an account
    /// that is not a contact. Vetted first (nothing kept; the sending device is a leaf checked
    /// against this account's record, every peer leaf against the peer's record), then the
    /// contact is added (empty alias, no safety verification, no known device). The join comes
    /// after this: a crash in between leaves a contact without a group, which the sender's
    /// resent Welcome (unacknowledged, KeyPackage unused) joins through the contact rule; the
    /// other order could leave a group whose peer's messages this device refuses. `Err(reply)`
    /// is what the sender gets instead.
    async fn own_welcome_peer(
        &mut self,
        conversation: ConversationId,
        welcome: &[u8],
        sender_install: InstallationId,
        request: Request,
    ) -> Result<Result<PeerId, MlsReply>, CoreError> {
        let op = GroupOp::OwnWelcome {
            sender_install,
            welcome: welcome.to_vec(),
        };
        let GroupReply::OwnWelcome(vetted) = self.group_db(conversation, op, request).await? else {
            return Ok(Err(MlsReply::Busy));
        };
        let peer = match vetted {
            OwnWelcome::Refused => return Ok(Err(MlsReply::ContactRequired)),
            OwnWelcome::Held(lookup) => {
                // The record is looked up in a spawned task; the sender's next attempt is vetted
                // with it.
                self.look_up(lookup, request);
                return Ok(Err(MlsReply::Busy));
            }
            OwnWelcome::Peer(peer) => peer,
        };
        let local = self.local()?;
        if !local.contacts.iter().any(|c| c.peer == peer) {
            // Deleted on this device: only adding it by hand brings it back (spec 13.3).
            if local.removed.contains(peer)
                || local.contacts.len() >= crate::account::contacts::MAX_CONTACTS
            {
                return Ok(Err(MlsReply::ContactRequired));
            }
            let contact = crate::account::contacts::Contact {
                peer,
                alias: String::new(),
                verified_digest: None,
                known_installation: None,
                new_device: false,
                intro: None,
                left: Vec::new(),
                named_at: 0,
            };
            self.add_contact(contact, None, request).await?;
        }
        Ok(Ok(peer))
    }

    /// The accounts this device has a conversation with a group with.
    pub(super) async fn group_peers(&mut self, request: Request) -> Result<Vec<PeerId>, CoreError> {
        match self.group_db(NO_CONVERSATION, GroupOp::Groups, request).await? {
            GroupReply::Groups(groups) => Ok(groups.into_iter().map(|(_, peer)| peer).collect()),
            _ => Err(unavailable(ErrorCode::InvalidMessage)),
        }
    }

    fn mls_trusted(&self, sender: PeerId) -> bool {
        self.local().is_ok_and(|local| {
            sender == local.keys.peer_id() || local.contacts.iter().any(|c| c.peer == sender)
        })
    }

    /// Makes sure the conversation has a group, or starts getting one (spec 4.4): ask first,
    /// join what exists, create only when nobody has one.
    pub(super) async fn ensure_group(
        &mut self,
        conversation: ConversationId,
        peer: PeerId,
    ) -> Result<GroupState, CoreError> {
        let request = self.ready()?;
        if let GroupReply::Info(Some(_)) =
            self.group_db(conversation, GroupOp::Info, request).await?
        {
            self.messages.mls.wanted.remove(&conversation);
            self.messages.mls.phases.remove(&conversation);
            return Ok(GroupState::Ready);
        }
        self.messages.mls.wanted.insert(conversation, peer);
        self.look_for_group(conversation, peer, request)
    }

    /// Asks the present devices of both accounts who has the conversation's group. `queried` joins
    /// it there, or creates one if none has it and the conversation is `wanted`. Nobody is asked while
    /// `peer` is no contact.
    fn look_for_group(
        &mut self,
        conversation: ConversationId,
        peer: PeerId,
        request: Request,
    ) -> Result<GroupState, CoreError> {
        if !self.may_give(peer) {
            return Ok(GroupState::WaitingForPeer);
        }
        let now = self.schedule_now();
        match self.messages.mls.phases.get(&conversation) {
            Some(Phase::Joining { since }) if now < since.saturating_add(JOIN_WAIT_MS) => {
                return Ok(GroupState::Joining);
            }
            Some(Phase::Idle { until }) if now < *until => return Ok(GroupState::WaitingForPeer),
            Some(Phase::Querying { .. } | Phase::Collecting { .. }) => {
                return Ok(GroupState::WaitingForPeer);
            }
            _ => {}
        }
        let own = self.local()?.keys.peer_id();
        // An account that refused kind 17 is not asked again before its back-off ends.
        let sessions: Vec<Session> = self
            .mls_sessions()
            .into_iter()
            .filter(|s| {
                (s.grant.peer == peer || s.grant.peer == own)
                    && !self.outdated_now(s.grant.installation)
            })
            .collect();
        if sessions.is_empty() {
            self.messages.mls.phases.insert(
                conversation,
                Phase::Idle {
                    until: now.saturating_add(RETRY_MS),
                },
            );
            return Ok(GroupState::WaitingForPeer);
        }
        for session in &sessions {
            self.note_requery(session.grant.installation);
        }
        let asked: Vec<InstallationId> = sessions.iter().map(|s| s.grant.installation).collect();
        self.messages.mls.phases.insert(
            conversation,
            Phase::Querying {
                peer,
                waiting: asked.iter().copied().collect(),
                found: None,
                asked,
            },
        );
        let body = MlsFrame::GroupQuery { conversation }.encode().to_vec();
        for session in &sessions {
            let task = Task::Query {
                conversation,
                installation: session.grant.installation,
            };
            self.launch(session, body.clone(), task, request);
        }
        Ok(GroupState::WaitingForPeer)
    }

    /// The `Welcome`s that did not come in time: whoever has the group is asked for one (M9 spec
    /// 16). A group is not created for that.
    fn poll_outside(&mut self, request: Request) -> Result<(), CoreError> {
        let now = self.schedule_now();
        let due = self.messages.mls.outside.iter().filter(|(_, o)| o.ask_at <= now);
        let due: Vec<_> = due.map(|(conversation, o)| (*conversation, o.peer)).collect();
        for (conversation, peer) in due {
            self.look_for_group(conversation, peer, request)?;
        }
        Ok(())
    }

    /// The conversation stops getting a group or members: it is not driven again, answers to the
    /// requests still out find nothing to continue, and no copy of a text waits for a device to join.
    pub(super) fn stop_group_setup(&mut self, conversation: ConversationId) {
        self.messages.mls.collecting.remove(&conversation);
        self.messages.mls.sync.remove(&conversation);
        self.messages.mls.wanted.remove(&conversation);
        self.messages.mls.outside.remove(&conversation);
        self.messages.mls.phases.remove(&conversation);
        self.messages.mls.joined.remove(&conversation);
    }

    /// Drops the conversation's group if no device of `peer` has taken it: each one's Welcome
    /// is still queued.
    pub(super) async fn drop_unjoined_group(
        &mut self,
        conversation: ConversationId,
        peer: PeerId,
        request: Request,
    ) -> Result<(), CoreError> {
        self.group_db(conversation, GroupOp::DropUnjoined { peer }, request)
            .await
            .map(|_| ())
    }

    /// The user retried a text of the conversation: a group setup that is backing off asks
    /// again at the text's next attempt instead of after the back-off.
    pub(super) fn retry_group_now(&mut self, conversation: ConversationId) {
        if matches!(
            self.messages.mls.phases.get(&conversation),
            Some(Phase::Idle { .. })
        ) {
            self.messages.mls.phases.remove(&conversation);
        }
    }

    fn idle(&mut self, conversation: ConversationId) {
        self.idle_for(conversation, RETRY_MS);
    }

    fn idle_for(&mut self, conversation: ConversationId, pause: u64) {
        let until = self.schedule_now().saturating_add(pause);
        self.messages
            .mls
            .phases
            .insert(conversation, Phase::Idle { until });
    }

    async fn queried(
        &mut self,
        conversation: ConversationId,
        installation: InstallationId,
        result: Result<MlsReply, ErrorCode>,
        request: Request,
    ) -> Result<(), CoreError> {
        let mls = &mut self.messages.mls;
        let Some(Phase::Querying { waiting, found, .. }) = mls.phases.get_mut(&conversation) else {
            return Ok(());
        };
        waiting.remove(&installation);
        if let Ok(MlsReply::GroupInfo {
            exists: true,
            first_commit_hash,
            ..
        }) = result
            && found.is_none_or(|(_, best)| first_commit_hash < best)
        {
            *found = Some((installation, first_commit_hash));
        }
        if !waiting.is_empty() {
            return Ok(());
        }
        let Some(Phase::Querying {
            peer, found, asked, ..
        }) = mls.phases.remove(&conversation)
        else {
            return Ok(());
        };
        if let Some((via, first_commit_hash)) = found {
            // Join the group that exists (the smaller first-Commit hash if two answered).
            let Some(session) = self.mls_session_for(via) else {
                self.idle(conversation);
                return Ok(());
            };
            // The KeyPackage of an earlier JoinRequest that led nowhere goes.
            let replace = self
                .messages
                .mls
                .join_key_packages
                .remove(&conversation)
                .into_iter()
                .collect();
            let GroupReply::KeyPackage(key_package) = self
                .group_db(NO_CONVERSATION, GroupOp::NewKeyPackage { replace }, request)
                .await?
            else {
                self.idle(conversation);
                return Ok(());
            };
            let mls = &mut self.messages.mls;
            mls.join_key_packages.insert(conversation, key_package.clone());
            mls.known.entry((conversation, via)).or_default().join = Some(first_commit_hash);
            let since = self.schedule_now();
            self.messages
                .mls
                .phases
                .insert(conversation, Phase::Joining { since });
            if let Some(outside) = self.messages.mls.outside.get_mut(&conversation) {
                outside.asked(since, false);
            }
            let body = MlsFrame::JoinRequest {
                conversation,
                key_package,
            }
            .encode()
            .to_vec();
            self.launch(&session, body, Task::Join { conversation }, request);
            return Ok(());
        }
        // Nobody has a group, or the answer got lost. If there is nothing to seal, it asks again later.
        if !self.messages.mls.wanted.contains_key(&conversation) {
            let now = self.schedule_now();
            if let Some(outside) = self.messages.mls.outside.get_mut(&conversation) {
                outside.asked(now, true);
            }
            return Ok(());
        }
        // Collect KeyPackages from every device that answered and create it.
        let sessions: Vec<Session> = asked
            .iter()
            .filter_map(|installation| self.mls_session_for(*installation))
            .filter(|s| !self.outdated_now(s.grant.installation))
            .collect();
        if sessions.is_empty() {
            self.idle(conversation);
            return Ok(());
        }
        let introducing = self.intro_pending(peer);
        self.messages.mls.phases.insert(
            conversation,
            Phase::Collecting {
                peer,
                waiting: sessions.iter().map(|s| s.grant.installation).collect(),
                key_packages: Vec::new(),
                peer_devices: sessions
                    .iter()
                    .filter(|s| s.grant.peer == peer)
                    .map(|s| s.grant.installation)
                    .collect(),
                peer_answered: false,
                peer_refused: Vec::new(),
                introducing,
            },
        );
        let body = MlsFrame::KeyPackageRequest.encode().to_vec();
        for session in &sessions {
            let task = Task::KeyPackage {
                conversation,
                installation: session.grant.installation,
                sync: false,
            };
            self.launch(session, body.clone(), task, request);
        }
        Ok(())
    }

    async fn collected(
        &mut self,
        conversation: ConversationId,
        installation: InstallationId,
        result: Result<MlsReply, ErrorCode>,
        request: Request,
    ) -> Result<(), CoreError> {
        let peer = match self.messages.mls.phases.get(&conversation) {
            Some(Phase::Collecting { peer, .. }) => *peer,
            _ => return Ok(()),
        };
        // Two KeyPackages of one device would make the whole group fail.
        let own = matches!(&result, Ok(MlsReply::KeyPackage(bytes))
            if self.is_key_package_of(bytes, peer, installation));
        let Some(Phase::Collecting {
            waiting,
            key_packages,
            peer_devices,
            peer_answered,
            peer_refused,
            ..
        }) = self.messages.mls.phases.get_mut(&conversation)
        else {
            return Ok(());
        };
        waiting.remove(&installation);
        let of_peer = peer_devices.contains(&installation);
        match result {
            Ok(MlsReply::KeyPackage(bytes)) if own => {
                key_packages.push(bytes);
                *peer_answered |= of_peer;
            }
            Ok(MlsReply::ContactRequired) if of_peer => peer_refused.push(installation),
            _ => {}
        }
        if !waiting.is_empty() {
            return Ok(());
        }
        let Some(Phase::Collecting {
            peer,
            key_packages,
            peer_answered,
            peer_refused,
            introducing,
            ..
        }) = self.messages.mls.phases.remove(&conversation)
        else {
            return Ok(());
        };
        if !peer_refused.is_empty() && !peer_answered {
            // Not added yet while this account's introduction is on its way (invite consent spec
            // 9.3): the texts wait for it. One answered while these requests were out may have
            // reached the peer after them: the setup asks again soon.
            if self.intro_pending(peer) {
                self.idle_for(conversation, crate::account::intro::INTRO_WAIT_MS);
                return Ok(());
            }
            if introducing {
                self.idle(conversation);
                return Ok(());
            }
            // Another device of the peer may have added it: the setup goes on once a text's next
            // attempt has reached that one.
            if self.refused_by(peer, &peer_refused) {
                self.messages.mls.wanted.remove(&conversation);
                return Ok(());
            }
            // The peer has not added this account: M4's contact hold (spec 3, 4.4a). Nothing is
            // asked again; the texts waiting for the group stay held until the user's retry.
            match self
                .message_db(
                    MessageDbOp::BlockPending(conversation, BlockReason::ContactRequired),
                    request,
                )
                .await
            {
                Ok(_) => {
                    self.messages.mls.wanted.remove(&conversation);
                }
                Err(_) => self.idle(conversation),
            }
            return Ok(());
        }
        if key_packages.is_empty() {
            self.idle(conversation);
            return Ok(());
        }
        let rejoin = self.messages.mls.rejoins.get(&conversation).copied();
        let now = self.schedule_now();
        let op = GroupOp::Create {
            peer,
            members: key_packages,
            rejoin,
            now,
            giving: self.giving(),
        };
        match self.group_db(conversation, op, request).await {
            Ok(_) => self.after_group(conversation, peer, request).await,
            // A Welcome made the group in the meantime.
            Err(error) if error.code == ErrorCode::Busy => {}
            Err(_) => self.idle(conversation),
        }
        Ok(())
    }

    /// The conversation got a group (created or joined): stop asking, compare it with the
    /// device lists, and seal what waited for it (including what was sent unacknowledged in a
    /// group this device left).
    async fn after_group(&mut self, conversation: ConversationId, peer: PeerId, request: Request) {
        let mls = &mut self.messages.mls;
        mls.phases.remove(&conversation);
        mls.wanted.remove(&conversation);
        mls.outside.remove(&conversation);
        mls.rejoins.remove(&conversation);
        mls.sync.insert(conversation, (peer, 0));
        // A conversation with a group gets its queue at the next poll (spec 6.3).
        self.queue_changed();
        self.push_seal_soon();
        // The last check of the push handles found no group here, and the next one is up to an hour
        // away. It asks only for a handle that is missing or old.
        self.push_renew_soon();
        // Rows that backed off while waiting for the group become due at this time.
        let now = self.schedule_now();
        let _ = self
            .seal_in_group(conversation, peer, || MessageDbOp::SealPending(conversation, now), request)
            .await;
    }

    /// Compares the group with both accounts' device lists and commits the difference (spec
    /// 4.5): devices it can reach now are added with fresh KeyPackages, devices no longer listed
    /// are removed. While the own previous Commit is unacknowledged no device is added, and a removal waits
    /// (`held_up`). No Commit is made while `peer` is no contact: it would not get it.
    pub(super) async fn sync_members(
        &mut self,
        conversation: ConversationId,
        peer: PeerId,
        request: Request,
    ) {
        if !self.may_give(peer) {
            self.messages.mls.sync.remove(&conversation);
            return;
        }
        let plan = match self
            .group_db(conversation, GroupOp::Plan { peer }, request)
            .await
        {
            Ok(GroupReply::Plan(Some(plan))) => plan,
            _ => {
                self.messages.mls.sync.remove(&conversation);
                return;
            }
        };
        let needed = !plan.add.is_empty() || !plan.remove.is_empty();
        let waits = needed && self.plan_waits(conversation, &plan, request).await;
        if plan.unacked || waits {
            let at = self.schedule_now().saturating_add(SYNC_RETRY_MS);
            self.messages.mls.sync.insert(conversation, (peer, at));
            if !waits && !plan.remove.is_empty() {
                self.commit_members(conversation, peer, Vec::new(), plan.remove, request)
                    .await;
            }
            return;
        }
        self.messages.mls.sync.remove(&conversation);
        // One that refused kind 17 is asked when something changes, and else when its back-off ends.
        let again = self.messages.mls.missed.contains_key(&conversation);
        let sessions = plan.add.iter().filter_map(|i| self.mls_session_for(*i));
        let (waiting, sessions): (Vec<Session>, Vec<Session>) =
            sessions.partition(|s| again && self.outdated_now(s.grant.installation));
        let outdated = &self.messages.mls.outdated;
        let ends = waiting.iter().filter_map(|s| outdated.get(&s.grant.installation));
        if let Some(until) = ends.map(|o| o.until).min() {
            self.messages.mls.sync.insert(conversation, (peer, until));
        }
        if sessions.is_empty() {
            if !plan.remove.is_empty() {
                self.commit_members(conversation, peer, Vec::new(), plan.remove, request)
                    .await;
            }
            return;
        }
        self.messages.mls.collecting.insert(
            conversation,
            Collect {
                peer,
                waiting: sessions.iter().map(|s| s.grant.installation).collect(),
                key_packages: Vec::new(),
                remove: plan.remove,
                missed: false,
            },
        );
        let body = MlsFrame::KeyPackageRequest.encode().to_vec();
        for session in &sessions {
            let task = Task::KeyPackage {
                conversation,
                installation: session.grant.installation,
                sync: true,
            };
            self.launch(session, body.clone(), task, request);
        }
    }

    async fn sync_collected(
        &mut self,
        conversation: ConversationId,
        installation: InstallationId,
        result: Result<MlsReply, ErrorCode>,
        request: Request,
    ) {
        let Some(peer) = self.messages.mls.collecting.get(&conversation).map(|c| c.peer) else {
            return;
        };
        let key_package = match result {
            Ok(MlsReply::KeyPackage(bytes)) if self.is_key_package_of(&bytes, peer, installation) => {
                Some(bytes)
            }
            _ => None,
        };
        let missed = key_package.is_none();
        let Some(collect) = self.messages.mls.collecting.get_mut(&conversation) else {
            return;
        };
        collect.waiting.remove(&installation);
        collect.missed |= missed;
        collect.key_packages.extend(key_package);
        if !collect.waiting.is_empty() {
            return;
        }
        let Some(Collect {
            peer,
            key_packages,
            remove,
            missed,
            ..
        }) = self.messages.mls.collecting.remove(&conversation)
        else {
            return;
        };
        if missed {
            self.sync_again(conversation, peer);
        }
        if !key_packages.is_empty() || !remove.is_empty() {
            self.commit_members(conversation, peer, key_packages, remove, request)
                .await;
        }
    }

    /// The group still differs from the device lists: looked at again after 1 s, doubling up to
    /// 5 min as long as that goes on.
    fn sync_again(&mut self, conversation: ConversationId, peer: PeerId) {
        let now = self.schedule_now();
        let mls = &mut self.messages.mls;
        let missed = mls.missed.entry(conversation).or_default();
        *missed += 1;
        let at = now.saturating_add(crate::message::scheduler::retry_delay(*missed));
        mls.sync.insert(conversation, (peer, at));
    }

    /// Whether `bytes` is a KeyPackage of the device that was asked for it. One that names another
    /// device would leave the asked one out, and it would be asked for ever.
    fn is_key_package_of(&self, bytes: &[u8], peer: PeerId, installation: InstallationId) -> bool {
        let Some(account) = self.recipient_account(peer, installation) else {
            return false;
        };
        let (Ok(info), Some(record)) = (inspect_key_package(bytes), self.held_record(account)) else {
            return false;
        };
        verify_leaf(&info.credential, &info.signature_key, account, &record.record)
            .is_ok_and(|named| named == installation)
    }

    async fn commit_members(
        &mut self,
        conversation: ConversationId,
        peer: PeerId,
        add: Vec<Vec<u8>>,
        remove: Vec<InstallationId>,
        request: Request,
    ) {
        let now = self.schedule_now();
        let removes = !remove.is_empty();
        let op = GroupOp::Commit {
            peer,
            waits: !add.is_empty(),
            add,
            remove,
            now,
            giving: self.giving(),
        };
        match self.group_db(conversation, op, request).await {
            Ok(GroupReply::Committed(Committed::Busy)) => {
                let at = now.saturating_add(SYNC_RETRY_MS);
                self.messages.mls.sync.insert(conversation, (peer, at));
            }
            Ok(GroupReply::Committed(Committed::Held(lookup))) => self.note_hold(lookup),
            // The texts that waited for it.
            Ok(_) if removes => {
                self.seal_waiting(conversation, request).await;
            }
            Ok(_) => {}
            Err(_) => self.sync_again(conversation, peer),
        }
    }

    async fn seal_waiting(&mut self, conversation: ConversationId, request: Request) {
        let op = MessageDbOp::SealPending(conversation, self.schedule_now());
        let _ = self.message_db(op, request).await;
    }

    /// Takes the devices that are in no list out of the group, without waiting for the KeyPackages of those
    /// that are to come in. False if there is none, or it still waits (`plan_waits`). `wait` leaves it to the
    /// contact first: `Contact` always, `Connected` if one of its devices is connected.
    pub(super) async fn take_out(
        &mut self,
        conversation: ConversationId,
        peer: PeerId,
        wait: Option<Wait>,
        request: Request,
    ) -> bool {
        let Ok(GroupReply::Plan(Some(mut plan))) =
            self.group_db(conversation, GroupOp::Plan { peer }, request).await
        else {
            return false;
        };
        let connected = || plan.theirs.iter().any(|device| self.mls_session_for(*device).is_some());
        if wait.is_none() || wait == Some(Wait::Connected) && !connected() {
            plan.theirs.clear();
        }
        if plan.remove.is_empty() || self.plan_waits(conversation, &plan, request).await {
            return false;
        }
        self.commit_members(conversation, peer, Vec::new(), plan.remove, request)
            .await;
        true
    }

    /// `op` seals in the conversation's group. If it finds a device there that has to go, that one goes
    /// first. Without a group, or while the removal has to wait, the reply is `NeedGroup`.
    pub(super) async fn seal_in_group(
        &mut self,
        conversation: ConversationId,
        peer: PeerId,
        op: impl Fn() -> MessageDbOp,
        request: Request,
    ) -> Result<MessageDbReply, CoreError> {
        let reply = self.message_db(op(), request).await?;
        if matches!(reply, MessageDbReply::NeedGroup(_))
            && self.take_out(conversation, peer, Some(Wait::Contact), request).await
        {
            return self.message_db(op(), request).await;
        }
        Ok(reply)
    }

    /// `peer` was added as a contact. Their conversation may still have the group from before it was
    /// deleted. A device revoked since leaves that group before any text is sealed in it, and the
    /// routing frames held back are sealed again for the present epoch. If the removal has to wait for an
    /// answer (`plan_waits`), they are sealed with that device still in the group.
    pub(super) async fn resume_group(&mut self, peer: PeerId, request: Request) {
        let Ok(own) = self.local().map(|local| local.keys.peer_id()) else {
            return;
        };
        let Ok(conversation) = conversation_id(own, peer) else {
            return;
        };
        self.messages.mls.sync.insert(conversation, (peer, 0));
        self.take_out(conversation, peer, None, request).await;
        let op = GroupOp::GiveAgain {
            peer,
            now: self.schedule_now(),
            giving: self.giving(),
        };
        let _ = self.group_db(conversation, op, request).await;
        self.push_seal_soon();
        self.push_deliver_soon();
    }

    /// Leaves the conversation's group to rejoin it (spec 4.6), when the rate limit allows
    /// (checked in the store with the up-to-date count, Ruling 15). The unacknowledged sent
    /// messages wait for the next group; `ensure_group` starts asking right away.
    pub(super) async fn rejoin(
        &mut self,
        conversation: ConversationId,
        peer: PeerId,
        request: Request,
    ) -> Result<bool, CoreError> {
        let now = self.services.clock.wall_ms();
        let GroupReply::Rejoin(Some(counters)) = self
            .group_db(conversation, GroupOp::Rejoin { now }, request)
            .await?
        else {
            return Ok(false);
        };
        let mls = &mut self.messages.mls;
        mls.rejoins.insert(conversation, counters);
        mls.phases.remove(&conversation);
        mls.collecting.remove(&conversation);
        mls.missed.remove(&conversation);
        mls.sync.remove(&conversation);
        mls.joined_with.remove(&conversation);
        mls.missing.remove(&conversation);
        mls.lacking.retain(|(id, _), _| *id != conversation);
        mls.known.retain(|(id, _), _| *id != conversation);
        #[cfg(all(feature = "test-hooks", debug_assertions))]
        {
            mls.rejoined += 1;
        }
        self.ensure_group(conversation, peer).await?;
        Ok(true)
    }

    /// Something was held for `_lookup`'s record; the next poll looks it up unless a lookup of
    /// that account ran within `LOOKUP_RETRY_MS`.
    fn note_hold(&mut self, _lookup: PeerId) {
        let mls = &mut self.messages.mls;
        mls.no_holds_since = None;
        #[cfg(all(feature = "test-hooks", debug_assertions))]
        {
            mls.held += 1;
        }
    }

    /// A received Commit was answered class 2 at `epoch`: a Commit is missing here. If that has
    /// gone on for `MISSING_REJOIN_MS` without this device moving on, it will not arrive (it was
    /// dropped as unknown, or settled elsewhere) and the device rejoins (spec 4.6), subject to
    /// the rejoin limit.
    async fn note_missing(
        &mut self,
        conversation: ConversationId,
        peer: PeerId,
        epoch: u64,
        request: Request,
    ) {
        let now = self.schedule_now();
        let since = match self.messages.mls.missing.get(&conversation) {
            Some((since, at)) if *at == epoch => *since,
            _ => {
                self.messages.mls.missing.insert(conversation, (now, epoch));
                now
            }
        };
        if now.saturating_sub(since) >= MISSING_REJOIN_MS {
            self.messages.mls.missing.remove(&conversation);
            let _ = self.rejoin(conversation, peer, request).await;
        }
    }

    /// `device` of the contact `peer` could not open a text, being at `epoch`: whether it lacks a
    /// Commit that is not queued for it here, so that the text has to wait. The device that made the
    /// Commit may be off, or may have deleted the contact. If this lasts for `COMMIT_WAIT_MS`, this
    /// device makes a Commit of its own. That one is queued, `device` cannot apply it, and rejoins
    /// (`note_missing` there).
    pub(super) async fn lacks_commit(
        &mut self,
        conversation: ConversationId,
        peer: PeerId,
        device: InstallationId,
        epoch: u64,
        request: Request,
    ) -> Result<bool, CoreError> {
        let queued = GroupOp::Pending { recipient: device, now: self.schedule_now() };
        if !self.is_behind(conversation, epoch, request).await
            || !matches!(
                self.group_db(conversation, queued, request).await?,
                GroupReply::Due(rows) if rows.is_empty()
            )
        {
            return Ok(false);
        }
        let now = self.schedule_now();
        let found = Lacking { peer, epoch, since: now, asked: false };
        let lacking = self.messages.mls.lacking.entry((conversation, device)).or_insert(found);
        if lacking.epoch != epoch {
            *lacking = found;
        }
        if now.saturating_sub(lacking.since) >= COMMIT_WAIT_MS {
            // The other devices may be off for long, and this one has to let `device` in.
            self.new_epoch(conversation, peer, false, request).await?;
        }
        Ok(true)
    }

    /// `device` of the contact `peer` has no group for a text. If its Welcome waits here
    /// (`mls_group::WELCOME_HOLD_MS`), the text goes when it has joined.
    pub(super) async fn note_welcome_waits(
        &mut self,
        conversation: ConversationId,
        peer: PeerId,
        device: InstallationId,
        request: Request,
    ) -> Result<(), CoreError> {
        let now = self.schedule_now();
        let mut queued = [0, 0];
        for (count, at) in queued.iter_mut().zip([now, i64::MAX as u64]) {
            let op = GroupOp::Pending { recipient: device, now: at };
            if let GroupReply::Due(rows) = self.group_db(conversation, op, request).await? {
                *count = rows.len();
            }
        }
        if queued[0] == 0 && queued[1] > 0 {
            let found = Lacking { peer, epoch: 0, since: now, asked: false };
            self.messages.mls.lacking.entry((conversation, device)).or_insert(found);
        }
        Ok(())
    }

    /// Whether a device at `epoch` of the conversation's group is behind this one.
    pub(super) async fn is_behind(
        &mut self,
        conversation: ConversationId,
        epoch: u64,
        request: Request,
    ) -> bool {
        let own = self.group_epoch(conversation, request).await;
        own.is_ok_and(|own| own.is_some_and(|own| epoch < own))
    }

    /// What waits for a device in `lacking` goes again as soon as `COMMIT_WAIT_MS` is over: its back-off
    /// may be twice that by then.
    async fn poll_lacking(&mut self, request: Request) {
        let now = self.schedule_now();
        let due = self.messages.mls.lacking.values_mut().filter(|lacking| {
            !lacking.asked && now.saturating_sub(lacking.since) >= COMMIT_WAIT_MS
        });
        let due: Vec<_> = due
            .map(|lacking| {
                lacking.asked = true;
                lacking.peer
            })
            .collect();
        for peer in due {
            let _ = self.wake_peer(peer, request).await;
        }
    }

    /// `device` opened a text.
    pub(super) fn lacks_nothing(&mut self, conversation: ConversationId, device: InstallationId) {
        self.messages.mls.lacking.remove(&(conversation, device));
    }

    /// Whether what `device` seals in this device's present `epoch` may be of another branch: it has not
    /// taken the Commit of this device that led there.
    async fn may_be_forked(
        &mut self,
        conversation: ConversationId,
        device: InstallationId,
        epoch: u64,
        request: Request,
    ) -> Result<bool, CoreError> {
        let op = GroupOp::Pending { recipient: device, now: self.schedule_now() };
        Ok(matches!(
            self.group_db(conversation, op, request).await?,
            GroupReply::Due(rows)
                if rows.iter().any(|row| row.kind == DELIVER_COMMIT && row.epoch == epoch)
        ))
    }

    async fn after_outcome(
        &mut self,
        conversation: ConversationId,
        peer: PeerId,
        outcome: Outcome,
        request: Request,
    ) {
        match outcome {
            Outcome::Joined => self.after_group(conversation, peer, request).await,
            // A lost fork: the changes the losing Commit carried may still be needed.
            // The winning one may have taken out a device that a text waits for, as in `Ack`.
            Outcome::Adopted => {
                self.messages.mls.sync.insert(conversation, (peer, 0));
                self.seal_waiting(conversation, request).await;
            }
            Outcome::Rejoin { .. } => {
                let _ = self.rejoin(conversation, peer, request).await;
            }
            Outcome::Held(_) => self.messages.mls.no_holds_since = None,
            // It may have taken out a device that a text waits for.
            Outcome::Ack => self.seal_waiting(conversation, request).await,
            // A Welcome that does not open here, as its KeyPackage is gone. Its sender takes this device
            // for a member and sends no other, so this device asks for one. More of them do not make it
            // ask sooner.
            Outcome::Failed { class: CLASS_OTHER, epoch: 0 }
                if matches!(self.group_epoch(conversation, request).await, Ok(None)) =>
            {
                let since = Outside::new(peer, self.schedule_now());
                self.messages.mls.outside.entry(conversation).or_insert(since);
            }
            Outcome::Failed { .. } | Outcome::Removed | Outcome::Later => {}
        }
    }

    /// Looks up `peer`'s record, once in `LOOKUP_RETRY_MS` at most.
    fn look_up(&mut self, peer: PeerId, request: Request) {
        let now = self.schedule_now();
        let mls = &mut self.messages.mls;
        if mls.lookups.get(&peer).is_none_or(|at| now >= *at) && !mls.looking.contains(&peer) {
            mls.lookups.insert(peer, now.saturating_add(LOOKUP_RETRY_MS));
            self.start_lookup(peer, request);
        }
    }

    /// Starts a lookup of `peer`'s record in a spawned task (the actor never waits on the
    /// network); the answer comes back as `Task::Lookup`.
    pub(super) fn start_lookup(&mut self, peer: PeerId, request: Request) {
        let Ok(backend) = self.services.backend() else {
            return;
        };
        if !self.messages.mls.looking.insert(peer) {
            return;
        }
        let mailbox = self.auth.send.clone();
        let ticket = request.ticket;
        tokio::spawn(async move {
            let lookup = tokio::time::timeout(LOOKUP_TIMEOUT, backend.lookup(peer))
                .await
                .unwrap_or_else(|_| Err(unavailable(ErrorCode::RecordUnavailable)));
            let _ = mailbox
                .send(Input::Mls(MlsEvent {
                    ticket,
                    peer,
                    installation: None,
                    task: Task::Lookup { peer },
                    answer: Answer::Lookup(lookup),
                }))
                .await;
        });
    }

    /// A lookup for holds came back. A fresh list (found and accepted unchanged or newer; for
    /// this account, found and equal to the accepted record) settles the holds: what is still
    /// unknown is dropped. A failed lookup, an absent record, an older copy, a conflict, or a
    /// newer own record not accepted yet keeps them for the next try or record change.
    async fn looked_up(
        &mut self,
        peer: PeerId,
        lookup: Result<Lookup, CoreError>,
        request: Request,
    ) {
        let Ok(local) = self.local() else { return };
        let fresh = if peer == local.keys.peer_id() {
            match (&lookup, local.records.accepted.as_ref()) {
                (Ok(Lookup::Found(packet)), Some(accepted)) => {
                    crate::account::publication::SignedRecord::new(packet.clone(), peer)
                        .is_ok_and(|found| found.hash == accepted.hash)
                }
                _ => false,
            }
        } else {
            let found = matches!(lookup, Ok(Lookup::Found(_)));
            self.finish_remote_record(peer, lookup, request, true)
                .await
                .is_ok()
                && found
                && !self.auth.cached_lookups.contains(&peer)
        };
        self.reprocess(peer, fresh, request).await;
    }

    /// Holds waiting on an account's record (spec 4.2): it is looked up again (at most every
    /// `LOOKUP_RETRY_MS`, in a spawned task) and the holds processed with the new list; what
    /// is still unknown after a successful lookup is dropped. While the record cannot be
    /// fetched or is in conflict the holds stay, and they are tried again whenever the records
    /// change.
    async fn poll_holds(&mut self, request: Request) {
        let now = self.schedule_now();
        if self
            .messages
            .mls
            .no_holds_since
            .is_some_and(|since| now < since.saturating_add(HOLD_CHECK_MS))
        {
            return;
        }
        let peers = match self
            .group_db(NO_CONVERSATION, GroupOp::HoldPeers, request)
            .await
        {
            Ok(GroupReply::Peers(peers)) => peers,
            _ => return,
        };
        let recheck = std::mem::take(&mut self.messages.mls.recheck);
        if peers.is_empty() {
            self.messages.mls.no_holds_since = Some(now);
            return;
        }
        for peer in peers {
            self.look_up(peer, request);
            if recheck {
                self.reprocess(peer, false, request).await;
            }
        }
    }

    async fn reprocess(&mut self, lookup: PeerId, drop_unknown: bool, request: Request) {
        let now = self.schedule_now();
        let op = GroupOp::Reprocess {
            lookup,
            drop_unknown,
            now,
            giving: self.giving(),
        };
        let Ok(GroupReply::Reprocessed(settled)) =
            self.group_db(NO_CONVERSATION, op, request).await
        else {
            return;
        };
        for (conversation, peer, outcome) in settled {
            self.after_outcome(conversation, peer, outcome, request)
                .await;
        }
    }

    /// Sends due Commits/Welcomes over ready sessions, one per recipient of a conversation at a
    /// time and in epoch order. Only rows of recipients with a ready session are read, so a
    /// recipient without one waits (no attempt counted) and never holds others back; it is
    /// dialed instead (`dial_unreachable`).
    async fn poll_deliveries(&mut self, request: Request) {
        #[cfg(all(feature = "test-hooks", debug_assertions))]
        if self.messages.mls.hold_delivery {
            return;
        }
        let sessions = self.mls_sessions();
        let now = self.schedule_now();
        self.deliver_due(&sessions, now, request).await;
        self.dial_unreachable(&sessions, now, request).await;
    }

    async fn deliver_due(&mut self, sessions: &[Session], now: u64, request: Request) {
        if sessions.is_empty() {
            return;
        }
        let recipients = sessions.iter().map(|s| s.grant.installation).collect();
        let Ok(GroupReply::Due(rows)) = self
            .group_db(
                NO_CONVERSATION,
                GroupOp::DueDeliveries { now, recipients },
                request,
            )
            .await
        else {
            return;
        };
        for row in rows {
            if self
                .messages
                .mls
                .inflight
                .contains(&(row.conversation, row.recipient))
            {
                continue;
            }
            let Some(session) = sessions
                .iter()
                .find(|s| s.grant.installation == row.recipient)
            else {
                continue;
            };
            self.messages
                .mls
                .inflight
                .insert((row.conversation, row.recipient));
            let task = Task::Deliver {
                conversation: row.conversation,
                recipient: row.recipient,
                kind: row.kind,
                epoch: row.epoch,
            };
            self.launch(session, row.body, task, request);
        }
    }

    /// Dials one recipient of a due delivery that has no session (spec 10.1): a device in this
    /// account's record (not a revoked one), or else in the conversation peer's record; any
    /// other recipient is not dialed. The queue is read at most once per `DIAL_CHECK_MS` (not
    /// every tick), one dial is started per read, and one per installation within
    /// `DIAL_RETRY_MS`. No lookup: the record this device holds is used, and a stale record or
    /// one with a conflict pending is left to the hold and record-review flows (no dial). The
    /// dial and handshake run in a spawned task; `dialed` installs the session.
    async fn dial_unreachable(&mut self, sessions: &[Session], now: u64, request: Request) {
        if now < self.messages.mls.dial_check_at {
            return;
        }
        self.messages.mls.dial_check_at = now.saturating_add(DIAL_CHECK_MS);
        self.messages
            .mls
            .dials
            .retain(|_, at| now < at.saturating_add(DIAL_RETRY_MS));
        let Ok(GroupReply::Unreachable(rows)) = self
            .group_db(NO_CONVERSATION, GroupOp::UnreachableDue { now }, request)
            .await
        else {
            return;
        };
        let rows: Vec<_> = rows
            .into_iter()
            .filter(|(_, to)| {
                !sessions.iter().any(|s| s.grant.installation == *to)
                    && !self.messages.mls.dials.contains_key(to)
            })
            .collect();
        if rows.is_empty() {
            return;
        }
        let Ok(GroupReply::Groups(groups)) = self
            .group_db(NO_CONVERSATION, GroupOp::Groups, request)
            .await
        else {
            return;
        };
        for (conversation, recipient) in rows {
            if self.messages.mls.dials.contains_key(&recipient) {
                continue;
            }
            self.messages.mls.dials.insert(recipient, now);
            let Some(peer) = groups
                .iter()
                .find(|(c, _)| *c == conversation)
                .and_then(|(_, peer)| self.recipient_account(*peer, recipient))
            else {
                continue;
            };
            if self.start_dial(peer, recipient, request) {
                return;
            }
        }
    }

    /// Spawns the dial of `peer`'s device `installation` under the record this device holds;
    /// false when an explicit connect is dialing it, it refuses 1:1 on the session it has, or there is
    /// no record to dial it under.
    pub(super) fn start_dial(
        &mut self,
        peer: PeerId,
        installation: InstallationId,
        request: Request,
    ) -> bool {
        // Background retries (e.g. handoff to a restarted device) keep their own cadence.
        if self.auth.connecting.as_ref().is_some_and(|c| {
            c.ticket == request.ticket && c.peer == peer && c.dialing == Some(installation)
        }) || self.is_refused_by(installation)
        {
            return false;
        }
        self.spawn_dial(peer, installation, request, DialFor::Other, None)
    }

    /// The device refused a frame because this one's proof is too old. It gets a new one at once, but only
    /// one in `DIAL_RETRY_MS`: a device that goes on refusing is dialed at the pace of what is due for it.
    /// Nobody else than my devices and those of a contact brings a dial by that.
    pub(in crate::account::manager) async fn prove_again(
        &mut self,
        peer: PeerId,
        installation: InstallationId,
    ) {
        let Ok(request) = self.ready() else { return };
        let own = self.local().is_ok_and(|local| local.keys.peer_id() == peer);
        if !own && !self.is_contact(peer) {
            return;
        }
        let now = self.schedule_now();
        let proving = &mut self.messages.mls.proving;
        proving.retain(|_, at| now < at.saturating_add(DIAL_RETRY_MS));
        if proving.contains_key(&installation) {
            return;
        }
        proving.insert(installation, now);
        if self.mls_session_for(installation).is_some() {
            self.proven_again(peer, installation);
            let _ = self.wake_peer(peer, request).await;
        } else {
            self.start_dial(peer, installation, request);
        }
    }
    /// A session with the device is up. If an old proof ended the last one (`prove_again`), the group that
    /// a text to `peer` waits for is asked for again without the pause after a failure.
    pub(in crate::account::manager) fn proven_again(
        &mut self,
        peer: PeerId,
        installation: InstallationId,
    ) {
        let now = self.schedule_now();
        let mls = &mut self.messages.mls;
        let refused_at = mls.proving.get(&installation);
        if refused_at.is_some_and(|at| now < at.saturating_add(DIAL_RETRY_MS)) {
            let wanted = &mls.wanted;
            mls.phases.retain(|conversation, phase| {
                !matches!(phase, Phase::Idle { .. }) || wanted.get(conversation) != Some(&peer)
            });
        }
    }

    /// `start_dial`, whatever the dial is for, and by `relay` if there is one.
    pub(super) fn spawn_dial(
        &mut self,
        peer: PeerId,
        installation: InstallationId,
        request: Request,
        what: DialFor,
        relay: Option<CardRelay>,
    ) -> bool {
        if !self.local_authorized() {
            return false;
        }
        let follow = matches!(what, DialFor::Group);
        let record = if follow { self.member_record(peer) } else { self.held_record(peer) };
        let Some(record) = record.filter(|_| follow || !self.is_out(peer, installation)) else {
            return false;
        };
        let Some(id) = self
            .dial_target(peer, &record, installation)
            .and_then(|key| iroh::EndpointId::from_bytes(&key).ok())
        else {
            return false;
        };
        let Some(AccountState::Active(local)) = self.copy_state() else {
            return false;
        };
        let only = relay.as_ref().is_some_and(|card| card.only);
        // A dial without a relay gets the one of the last session by itself (`account_target`).
        let last = relay.is_some().then(|| self.auth.relays.get(&id).cloned());
        let relays = relay.map(|card| card.url).into_iter().chain(last.flatten());
        let to = relays.fold(iroh::EndpointAddr::from(id), iroh::EndpointAddr::with_relay_url);
        let follow = follow.then(|| self.revoked_of(peer));
        let shared = self.shared.clone();
        let clock = self.services.clock.clone();
        let cancel = self.auth.cancel.child_token();
        let mailbox = self.auth.send.clone();
        let ticket = request.ticket;
        #[cfg(all(feature = "test-hooks", debug_assertions))]
        let mut hold = self.messages.mls.dial_hold.subscribe();
        tokio::spawn(async move {
            #[cfg(all(feature = "test-hooks", debug_assertions))]
            tokio::select! {biased;
                _ = cancel.cancelled() => {},
                _ = hold.wait_for(|held| !*held) => {},
            }
            let mut conn = None;
            let mut evidence = None;
            let work = async {
                if !super::messages::acquisition_current(&shared, ticket) {
                    return Err(unavailable(ErrorCode::StorageLocked));
                }
                let connected = if only {
                    shared.network.dial_by_relay(to).await?
                } else {
                    shared.network.dial_account(to).await?
                };
                conn = Some(connected.clone());
                if !super::messages::acquisition_current(&shared, ticket) {
                    return Err(unavailable(ErrorCode::StorageLocked));
                }
                // A device presenting a newer record than this one fails the handshake. The
                // record it showed is not observed here: record changes belong to the lookup
                // and record-review flows. One exception (Ruling R35): my other device's
                // renewal of my record, which the grant was made on; the actor takes it only
                // as a renewal (`dialed`). A connect observes what it showed, as it always did
                // (`connect_dialed`).
                let grant = auth::authenticate(
                    connected.clone(),
                    peer,
                    &local,
                    &record,
                    &*clock,
                    &mut evidence,
                    None,
                    follow.as_ref(),
                )
                .await?;
                let renewal = evidence
                    .clone()
                    .filter(|e| grant.record_hash != record.hash && e.hash == grant.record_hash)
                    .map(Box::new);
                Ok((connected, grant, renewal))
            };
            let result = tokio::select! {biased;
                _ = cancel.cancelled() => Err(unavailable(ErrorCode::StorageLocked)),
                result = tokio::time::timeout(DIAL_TIMEOUT, work) =>
                    result.unwrap_or_else(|_| Err(unavailable(ErrorCode::NetworkTimeout))),
            };
            if result.is_err()
                && let Some(conn) = &conn
            {
                conn.close(0u32.into(), b"account authentication failed");
            }
            let _ = mailbox
                .send(Input::Mls(MlsEvent {
                    ticket,
                    peer,
                    installation: None,
                    task: Task::Dial { installation, what },
                    answer: Answer::Dial(evidence.map(Box::new), result),
                }))
                .await;
        });
        self.messages.mls.dialing.push((ticket, peer, installation));
        true
    }

    /// `peer`'s record as this device holds it, if it is fit to authenticate with: current, not
    /// expired and (another account's) without a conflict pending.
    pub(super) fn held_record(
        &self,
        peer: PeerId,
    ) -> Option<crate::account::publication::SignedRecord> {
        let local = self.local().ok()?;
        let record = if peer == local.keys.peer_id() {
            local.records.accepted.clone()?
        } else {
            let remote = local.remote.iter().find(|r| r.peer == peer)?;
            if remote.conflict.is_some() || remote.accepted.seq < remote.floor {
                return None;
            }
            remote.accepted.clone()
        };
        let now = self.services.clock.unix_seconds();
        (record.current(now) && !record.record.is_expired(now)).then_some(record)
    }

    /// A spawned dial came back: the session is installed (checked again here, as for
    /// `connect_account`).
    async fn dialed(&mut self, peer: PeerId, dialed: Result<DialedAccount, CoreError>) {
        #[cfg(all(feature = "test-hooks", debug_assertions))]
        {
            self.messages.mls.settled += 1;
        }
        let installed = match dialed {
            Ok((conn, grant, renewal)) => {
                // Ruling R35: the grant is on my other device's renewal of my record. Taken
                // here only if it is one (my exact pending packet, or `is_renewal`); anything
                // else is left to the lookup flows and the grant then fails as before.
                if let Some(signed) = renewal {
                    self.take_own_renewal(&signed).await;
                }
                self.install_grant(conn, grant, None).await
            }
            Err(error) => Err(error),
        };
        #[cfg(all(feature = "test-hooks", debug_assertions))]
        self.trace_own_dial(peer, &installed);
        #[cfg(not(all(feature = "test-hooks", debug_assertions)))]
        let _ = (peer, installed);
    }

    /// The dial of the connect that is out came back (`connect_next`): the record the device
    /// showed is observed, as a connect's dials always did, the session installed, and the next
    /// device dialed. One whose connect a new lifecycle ticket ended is dropped.
    async fn connect_dialed(
        &mut self,
        ticket: u64,
        peer: PeerId,
        installation: InstallationId,
        evidence: Option<Box<crate::account::publication::SignedRecord>>,
        dialed: Result<DialedAccount, CoreError>,
    ) {
        if !self.auth.connecting.as_ref().is_some_and(|c| {
            c.ticket == ticket && c.peer == peer && c.dialing == Some(installation)
        }) {
            return;
        }
        let observed = match evidence {
            Some(signed) => match self.ready() {
                Ok(request) => self.observe_auth_record(peer, *signed, request, true).await,
                Err(error) => Err(error),
            },
            None => Ok(()),
        };
        let mut met = false;
        let result = match (observed, dialed) {
            (Err(error), Ok((conn, ..))) => {
                conn.close(0u32.into(), b"account record changed");
                Err(error)
            }
            (Ok(()), Ok((conn, grant, _))) => {
                let installed = self.install_grant(conn.clone(), grant, None).await;
                met = installed.is_ok()
                    && (self.ready_session(peer, installation) || conn.close_reason().is_some());
                installed
            }
            (Err(error), Err(_)) | (Ok(()), Err(error)) => Err(error),
        };
        // A connect dials under the record this device holds, which may be older than the one
        // the account shows now: when the record held changed since the dial went out (the
        // renewal the device showed, or the lookup beside it) and still lists the device, it
        // is dialed again under that one, once per connect.
        let renewed = result.is_err()
            && self.auth.connecting.as_ref().is_some_and(|c| {
                !c.renewed
                    && self.held_record(peer).is_some_and(|r| {
                        r.hash != c.under
                            && r.record.devices.iter().any(|d| d.installation_id == installation)
                    })
            });
        if let Some(c) = self.auth.connecting.as_mut() {
            c.dialing = None;
            c.met.extend(met.then_some(installation));
            if renewed {
                c.renewed = true;
                c.tried -= 1;
            }
            if let Err(error) = result {
                c.last = error;
            }
        }
        self.connect_next();
    }

    /// Takes my own record `signed` that my other device showed while this one dialed it, by
    /// the same acceptance as `apply_record_change` (`RecordState::accept_own`); anything else
    /// is left as it is (never a conflict on the dial path).
    async fn take_own_renewal(&mut self, signed: &crate::account::publication::SignedRecord) {
        let (Ok(request), Ok(local)) = (self.ready(), self.local()) else {
            return;
        };
        let mut records = local.records.clone();
        if records.accept_own(signed, self.services.clock.unix_seconds()) {
            let _ = self.commit_records(records, request).await;
        }
    }

    /// The account to dial `recipient` under: this one if its record lists the device (none if
    /// this account revoked it), else the conversation's `peer` if its record lists it (none if it
    /// is out, or `peer` is no contact).
    pub(super) fn recipient_account(
        &self,
        peer: PeerId,
        recipient: InstallationId,
    ) -> Option<PeerId> {
        let local = self.local().ok()?;
        let lists = |record: &crate::account::publication::SignedRecord| {
            record
                .record
                .devices
                .iter()
                .any(|d| d.installation_id == recipient)
        };
        if local.records.accepted.as_ref().is_some_and(lists) {
            let revoked = local
                .records
                .tombstones
                .iter()
                .any(|t| t.target_installation == recipient);
            return (!revoked).then(|| local.keys.peer_id());
        }
        local
            .remote
            .iter()
            .find(|r| r.peer == peer)
            .filter(|r| lists(&r.accepted) && !self.is_out(peer, recipient) && self.may_give(peer))
            .map(|_| peer)
    }

    /// The current devices of `peer` as this device holds its record: those its accepted
    /// record lists, without the ones of a contact that are out, and for this account without the ones it
    /// revoked (by installation or transport key, as the group's leaf vetting drops them).
    pub(super) fn current_installations(&self, peer: PeerId) -> Vec<InstallationId> {
        let Ok(local) = self.local() else {
            return Vec::new();
        };
        let record = if peer == local.keys.peer_id() {
            local.records.accepted.as_ref()
        } else {
            local
                .remote
                .iter()
                .find(|r| r.peer == peer)
                .map(|r| &r.accepted)
        };
        let Some(record) = record else {
            return Vec::new();
        };
        let own = peer == local.keys.peer_id();
        record
            .record
            .devices
            .iter()
            .filter(|d| {
                !own || !local.records.tombstones.iter().any(|t| {
                    t.target_installation == d.installation_id
                        || t.target_transport == d.transport_public_key
                })
            })
            .map(|d| d.installation_id)
            .filter(|installation| !self.is_out(peer, *installation))
            .collect()
    }

    fn mls_fingerprint(&self) -> [u8; 32] {
        let mut hash = Sha256::new();
        if let Ok(local) = self.local() {
            if let Some(accepted) = &local.records.accepted {
                hash.update(accepted.hash);
            }
            for tombstone in &local.records.tombstones {
                hash.update(tombstone.target_installation.0);
            }
            for remote in &local.remote {
                hash.update(remote.peer.0);
                hash.update(remote.accepted.hash);
            }
            for out in local.contacts.iter().flat_map(|c| &c.left) {
                hash.update(out.0);
            }
        }
        let mut sessions: Vec<([u8; 32], [u8; 32])> = self
            .mls_sessions()
            .iter()
            .map(|s| (s.grant.peer.0, s.grant.installation.0))
            .collect();
        sessions.sort();
        for (peer, installation) in sessions {
            hash.update(peer);
            hash.update(installation);
        }
        hash.finalize().into()
    }

    /// One tick of group upkeep, run with the message scheduler's poll.
    pub(super) async fn poll_mls(&mut self) {
        let Ok(request) = self.ready() else { return };
        if self.local().is_err() {
            return;
        }
        // The M4-peer fixture keeps no group.
        #[cfg(all(feature = "test-hooks", debug_assertions))]
        if self.messages.mls.m4_peer {
            return;
        }
        // The answers to what an earlier lifecycle asked never come.
        let mls = &mut self.messages.mls;
        if mls.ticket != request.ticket {
            mls.ticket = request.ticket;
            for (conversation, asked) in std::mem::take(&mut mls.collecting) {
                mls.sync.insert(conversation, (asked.peer, 0));
            }
            mls.phases
                .retain(|_, p| !matches!(p, Phase::Querying { .. } | Phase::Collecting { .. }));
        }
        // A changed device list or a new session may change who belongs in each group.
        let fingerprint = self.mls_fingerprint();
        if self.messages.mls.fingerprint != Some(fingerprint) {
            self.messages.mls.fingerprint = Some(fingerprint);
            self.messages.mls.recheck = true;
            self.messages.mls.missed.clear();
            if let Ok(GroupReply::Groups(groups)) = self
                .group_db(NO_CONVERSATION, GroupOp::Groups, request)
                .await
            {
                for (conversation, peer) in groups {
                    self.messages.mls.sync.insert(conversation, (peer, 0));
                }
            }
        }
        let wanted: Vec<(ConversationId, PeerId)> = self
            .messages
            .mls
            .wanted
            .iter()
            .map(|(conversation, peer)| (*conversation, *peer))
            .collect();
        for (conversation, peer) in wanted {
            if self.ensure_group(conversation, peer).await.is_err() {
                return;
            }
        }
        if self.poll_outside(request).is_err() {
            return;
        }
        let now = self.schedule_now();
        let due: Vec<(ConversationId, PeerId)> = self
            .messages
            .mls
            .sync
            .iter()
            .filter(|(conversation, (_, at))| {
                *at <= now && !self.messages.mls.collecting.contains_key(conversation)
            })
            .map(|(conversation, (peer, _))| (*conversation, *peer))
            .collect();
        for (conversation, peer) in due {
            self.sync_members(conversation, peer, request).await;
        }
        self.poll_holds(request).await;
        self.poll_lacking(request).await;
        self.poll_deliveries(request).await;
    }

    pub(super) async fn mls_event(&mut self, event: MlsEvent) {
        #[cfg(all(feature = "test-hooks", debug_assertions))]
        if self.messages.mls.hold_answers
            && matches!(
                event.task,
                Task::Query { .. }
                    | Task::Learn { .. }
                    | Task::KeyPackage { .. }
                    | Task::Dial { what: DialFor::Connect, .. }
            )
            || self.messages.mls.hold_welcomes
                && matches!(event.task, Task::Deliver { kind: DELIVER_WELCOME, .. })
        {
            self.messages.mls.held_answers.push(event);
            return;
        }
        let MlsEvent {
            ticket,
            peer: answered,
            installation,
            task,
            answer,
        } = event;
        // A device answering a kind 17 request with the M4 refusal has not updated yet; so has
        // one that closed the connection as that app does, if its account never showed MLS. Any
        // proper answer from the account means it has updated. Every other failure says nothing
        // of the app.
        let own = self.local().ok().map(|local| local.keys.peer_id());
        if let Some(installation) = installation {
            match (&answer, Some(answered) != own) {
                (Answer::Reply(Err(ErrorCode::UnsupportedMessageVersion)), true) => {
                    self.mark_outdated(answered, installation);
                }
                (Answer::Reply(Err(ErrorCode::PeerNotConnected)), true) => {
                    if let Some(request) = self.ready().ok().filter(|r| r.ticket == ticket)
                        && let Ok(false) =
                            self.peer_speaks_mls(answered, installation, request).await
                    {
                        self.mark_outdated(answered, installation);
                    }
                }
                (Answer::Reply(Ok(reply)), true) => {
                    if matches!(reply, MlsReply::KeyPackage(_) | MlsReply::Ack { .. }) {
                        self.has_me(installation);
                    }
                    self.speaks_mls(installation);
                }
                _ => {}
            }
        }
        match task {
            Task::Lookup { peer } => {
                self.messages.mls.looking.remove(&peer);
            }
            Task::Deliver {
                conversation,
                recipient,
                ..
            } => {
                self.messages
                    .mls
                    .inflight
                    .remove(&(conversation, recipient));
            }
            Task::Learn {
                conversation,
                installation,
                ..
            } => {
                self.messages
                    .mls
                    .learning
                    .remove(&(conversation, installation));
            }
            Task::Intro { peer, nonce } => self.intro_sent(peer, nonce),
            Task::Dial { installation, what } => {
                let dialing = &mut self.messages.mls.dialing;
                if let Some(at) = dialing.iter().position(|d| *d == (ticket, answered, installation)) {
                    dialing.swap_remove(at);
                }
                let Answer::Dial(evidence, dialed) = answer else { return };
                // An explicit dial must answer its caller even if the account changed.
                if let DialFor::Connect = what {
                    return self.connect_dialed(ticket, answered, installation, evidence, dialed).await;
                }
                if let Some(request) = self.ready().ok().filter(|r| r.ticket == ticket) {
                    if let DialFor::Group = what {
                        let dialed = dialed.map(|(conn, grant, _)| (conn, grant));
                        self.member_dialed(answered, installation, evidence, dialed, request)
                            .await;
                    } else {
                        // Another list of an own device counts as if that device had dialed
                        // (`incoming_proof`). One that a broken connection left behind does not.
                        if dialed.as_ref().is_err_and(|e| auth::AuthCheck::Record.refused(e))
                            && let Some(signed) = evidence
                            && self.local().is_ok_and(|local| local.keys.peer_id() == answered)
                        {
                            let _ = self.apply_record_change(&signed, request).await;
                        }
                        self.dialed(answered, dialed).await;
                    }
                }
                // A connect waiting on this dial rechecks readiness and authorization before
                // trying the device itself. A lifecycle change cancels the connect separately.
                if self.auth.connecting.as_ref().is_some_and(|c| {
                    c.ticket == ticket && c.peer == answered && c.dialing.is_none()
                        && c.devices.get(c.tried) == Some(&installation)
                }) {
                    self.connect_next();
                }
                return;
            }
            _ => {}
        }
        let Some(request) = self.ready().ok().filter(|r| r.ticket == ticket) else {
            return;
        };
        match (task, answer) {
            (Task::Lookup { peer }, Answer::Lookup(lookup)) => {
                let found = matches!(lookup, Ok(Lookup::Found(_)));
                let (answered, before) = (lookup.is_ok(), self.good_record(peer));
                self.looked_up(peer, lookup, request).await;
                self.member_looked_up(peer, answered, before);
                self.intro_looked_up(peer, found, request).await;
            }
            (task, Answer::Reply(result)) => {
                let _ = self.mls_answer(task, result, request).await;
            }
            (_, Answer::Lookup(_) | Answer::Dial(..)) => {}
        }
    }

    async fn mls_answer(
        &mut self,
        task: Task,
        result: Result<MlsReply, ErrorCode>,
        request: Request,
    ) -> Result<(), CoreError> {
        match task {
            Task::Query {
                conversation,
                installation,
            } => {
                self.queried(conversation, installation, result, request)
                    .await
            }
            Task::KeyPackage {
                conversation,
                installation,
                sync: false,
            } => {
                self.collected(conversation, installation, result, request)
                    .await
            }
            Task::KeyPackage {
                conversation,
                installation,
                sync: true,
            } => {
                self.sync_collected(conversation, installation, result, request)
                    .await;
                Ok(())
            }
            Task::Join { conversation } => {
                if !matches!(result, Ok(MlsReply::Accepted))
                    && matches!(
                        self.messages.mls.phases.get(&conversation),
                        Some(Phase::Joining { .. })
                    )
                {
                    self.idle(conversation);
                }
                Ok(())
            }
            Task::Learn {
                conversation,
                installation,
                welcome,
            } => {
                if let Ok(MlsReply::GroupInfo {
                    exists: true,
                    first_commit_hash,
                    ..
                }) = result
                {
                    let known = self.messages.mls.known.entry((conversation, installation));
                    known.or_default().welcome = Some((welcome, first_commit_hash));
                }
                Ok(())
            }
            Task::Deliver {
                conversation,
                recipient,
                kind,
                epoch,
            } => {
                let outcome = group_delivery_outcome(kind, epoch, &result);
                self.delivery_done(conversation, recipient, kind, epoch, outcome, request)
                    .await
            }
            Task::Intro { peer, nonce } => {
                self.intro_answered(peer, nonce, result, request).await;
                Ok(())
            }
            Task::Lookup { .. } | Task::Dial { .. } => Ok(()),
        }
    }

    /// A kind 17 request from an authenticated session. Only authority failures close the
    /// stream; anything else is answered (`Busy` when this device cannot act on it now).
    pub(super) async fn receive_mls(
        &mut self,
        conn: &iroh::endpoint::Connection,
        inner: &[u8],
        request: Request,
    ) -> Result<Vec<u8>, CoreError> {
        let session = self.message_session(conn, request)?;
        // The M4-peer fixture answers like a released M4 app.
        #[cfg(all(feature = "test-hooks", debug_assertions))]
        if self.messages.mls.m4_peer {
            // A released M4 app takes kind 17 for no account frame it knows: the error ends
            // the stream reader, which closes the connection.
            if self.messages.mls.m4_close {
                return Err(unavailable(ErrorCode::InvalidMessage));
            }
            return Ok(Frame::Reject(RejectReason::UnsupportedVersion)
                .envelope()
                .to_vec());
        }
        let from = Origin {
            peer: session.grant.peer,
            installation: session.grant.installation,
        };
        let via = Via::Direct(Box::new(session));
        let reply = match MlsFrame::decode(inner) {
            Ok(MlsFrame::App {
                conversation,
                ciphertext,
            }) => match self
                .receive_app(from, conversation, ciphertext, &via, request)
                .await
            {
                Ok(Some(reply)) => reply,
                // A text M4 would refuse: the M4 refusal, which the sender takes as final.
                Ok(None) => {
                    self.message_session(conn, request)?;
                    return Ok(Frame::Reject(RejectReason::InvalidMessage)
                        .envelope()
                        .to_vec());
                }
                Err(error)
                    if matches!(
                        error.code,
                        ErrorCode::AccountRestricted | ErrorCode::StorageLocked
                    ) =>
                {
                    return Err(error);
                }
                Err(_) => MlsReply::Busy,
            },
            // Only here: the session proves who introduces itself (`mls_request` refuses others).
            Ok(MlsFrame::ContactIntro { nonce, name }) => {
                self.receive_intro(from, nonce, name, request).await
            }
            Ok(frame) => match self.mls_request(from, frame, &via, request).await {
                Ok(reply) => reply,
                Err(error)
                    if matches!(
                        error.code,
                        ErrorCode::AccountRestricted | ErrorCode::StorageLocked
                    ) =>
                {
                    return Err(error);
                }
                Err(_) => MlsReply::Busy,
            },
            Err(_) => MlsReply::DecryptFailed {
                class: CLASS_OTHER,
                epoch: 0,
            },
        };
        self.message_session(conn, request)?;
        Ok(reply.encode().to_vec())
    }

    /// A kind 17 request other than `App`, made by `from`. Authority (contact rule, member
    /// leaves) is decided by `from`, however it came; what needs the session (asking the sender
    /// back) runs only `Via::Direct`.
    pub(super) async fn mls_request(
        &mut self,
        from: Origin,
        frame: MlsFrame,
        via: &Via,
        request: Request,
    ) -> Result<MlsReply, CoreError> {
        let sender = from.peer;
        let now = self.schedule_now();
        // An authenticated kind 17 request from another account shows it speaks MLS (for the
        // M4-refusal decision only; the downgrade guard needs an accepted App/Commit/Welcome).
        if self
            .local()
            .is_ok_and(|local| local.keys.peer_id() != sender)
        {
            self.speaks_mls(from.installation);
        }
        Ok(match frame {
            MlsFrame::GroupQuery { conversation } => {
                if self.conversation_peer(conversation, sender).is_none() {
                    return Ok(MlsReply::ContactRequired);
                }
                match self.group_db(conversation, GroupOp::Info, request).await? {
                    GroupReply::Info(Some(info)) => MlsReply::GroupInfo {
                        exists: true,
                        epoch: info.epoch,
                        first_commit_hash: info.first_commit_hash,
                    },
                    _ => MlsReply::GroupInfo {
                        exists: false,
                        epoch: 0,
                        first_commit_hash: [0; 32],
                    },
                }
            }
            MlsFrame::KeyPackageRequest => {
                if !self.mls_trusted(sender) {
                    return Ok(MlsReply::ContactRequired);
                }
                #[cfg(all(feature = "test-hooks", debug_assertions))]
                if let Some(answer) = &self.messages.mls.key_package_answer {
                    return Ok(answer.clone());
                }
                // Each KeyPackage keeps private keys here until it is used: an installation gets
                // at most one per `KEY_PACKAGE_GAP_MS`, and only its newest few are kept. An own device
                // gets many at once, and an unused one goes only after `OWN_KEY_PACKAGE_MS`.
                let asker = from.installation;
                let own = self.local()?.keys.peer_id() == sender
                    && self.current_installations(sender).contains(&asker);
                let mut handed = self.messages.mls.issued.get(&asker).cloned().unwrap_or_default();
                if own && handed.len() >= KEY_PACKAGES_PER_OWN_DEVICE {
                    let all = handed.iter().map(|(bytes, _)| bytes.clone()).collect();
                    let op = GroupOp::UnusedKeyPackages(all);
                    if let GroupReply::KeyPackages(unused) = self.group_db(NO_CONVERSATION, op, request).await? {
                        handed.retain(|(bytes, _)| unused.contains(bytes));
                    }
                }
                let (most, again) = if own {
                    let oldest = handed.front().filter(|_| handed.len() >= KEY_PACKAGES_PER_OWN_DEVICE);
                    (KEY_PACKAGES_PER_OWN_DEVICE, oldest.map(|(_, at)| at.saturating_add(OWN_KEY_PACKAGE_MS)))
                } else {
                    (KEY_PACKAGES_PER_ASKER, handed.back().map(|(_, at)| at.saturating_add(KEY_PACKAGE_GAP_MS)))
                };
                if again.is_some_and(|again| now < again) {
                    return Ok(MlsReply::Busy);
                }
                let mut replace = Vec::new();
                while handed.len() >= most {
                    replace.extend(handed.pop_front().map(|(bytes, _)| bytes));
                }
                match self
                    .group_db(NO_CONVERSATION, GroupOp::NewKeyPackage { replace }, request)
                    .await?
                {
                    GroupReply::KeyPackage(bytes) => {
                        handed.push_back((bytes.clone(), now));
                        self.messages.mls.issued.insert(asker, handed);
                        MlsReply::KeyPackage(bytes)
                    }
                    _ => MlsReply::Busy,
                }
            }
            MlsFrame::JoinRequest {
                conversation,
                key_package,
            } => {
                let Some(peer) = self.conversation_peer(conversation, sender) else {
                    return Ok(MlsReply::ContactRequired);
                };
                #[cfg(all(feature = "test-hooks", debug_assertions))]
                if self.messages.mls.refuse_joins {
                    return Ok(MlsReply::Busy);
                }
                // Only the asking device itself is added, and only with its own KeyPackage;
                // its leaf is then checked against its account's current record.
                let asker = inspect_key_package(&key_package)
                    .ok()
                    .and_then(|info| MlsCredential::decode(&info.credential).ok());
                if !asker.is_some_and(|credential| {
                    credential.peer == sender && credential.installation == from.installation
                }) {
                    return Ok(MlsReply::Busy);
                }
                // A device of the contact that asks may have done so because of a list that is not here yet:
                // it refuses a Welcome to a group with a device that its account revoked.
                if sender == peer {
                    self.look_up(peer, request);
                }
                // A Commit is missing here too, and the asker would be let in on a branch that this
                // device is about to leave.
                if self.lacks_one(conversation) {
                    return Ok(MlsReply::Busy);
                }
                let waits = self.held_up(conversation, Wait::Answer, request).await;
                let begun = self.messages.mls.held_up.get(&(conversation, Wait::Answer));
                // A device that rejoins still has its old leaf: it is replaced in one Commit. A
                // device missing from its account's record is held and looked up (spec 4.2).
                let op = GroupOp::JoinRequest {
                    peer,
                    sender_peer: sender,
                    key_package,
                    waits,
                    since: begun.filter(|_| waits).map_or(now, |begun| begun.0),
                    now,
                    giving: self.giving(),
                };
                match self.group_db(conversation, op, request).await? {
                    GroupReply::Committed(Committed::Done { .. }) => {
                        self.queue_welcome_later();
                        MlsReply::Accepted
                    }
                    GroupReply::Committed(Committed::Held(lookup)) => {
                        self.note_hold(lookup);
                        MlsReply::Busy
                    }
                    _ => MlsReply::Busy,
                }
            }
            MlsFrame::Commit {
                conversation,
                epoch,
                commit,
            } => {
                let Some(peer) = self.commit_peer(conversation, sender) else {
                    return Ok(MlsReply::DecryptFailed {
                        class: CLASS_OTHER,
                        epoch: 0,
                    });
                };
                let ct_hash = sha256(&commit);
                // Ruling 25: a logged (or queued) Commit that cannot be vetted because the
                // peer's record is not here is held and the record looked up (as for a missing
                // device), so the log or queue behind it goes on.
                let logged =
                    matches!(via, Via::Mailbox { .. } | Via::Queue).then(|| commit.clone());
                let op = GroupOp::ApplyCommit {
                    peer,
                    sender_peer: sender,
                    epoch,
                    commit,
                    now,
                    giving: self.giving(),
                };
                let result = match (self.group_db(conversation, op, request).await, logged) {
                    (Err(error), Some(commit)) if error.code == ErrorCode::RecordUnavailable => {
                        let op = GroupOp::HoldCommit {
                            peer,
                            sender_peer: sender,
                            epoch,
                            commit,
                            now,
                        };
                        self.group_db(conversation, op, request).await
                    }
                    (result, _) => result,
                };
                let GroupReply::Outcome(outcome) = result? else {
                    return Ok(MlsReply::Busy);
                };
                match outcome {
                    Outcome::Held(lookup) => self.note_hold(lookup),
                    Outcome::Failed {
                        class: CLASS_FUTURE_EPOCH,
                        epoch,
                    } => self.note_missing(conversation, peer, epoch, request).await,
                    Outcome::Failed { .. } => {}
                    // This device moved on: nothing is missing any more.
                    _ => {
                        self.messages.mls.missing.remove(&conversation);
                        // A device that this Commit lets in may ask here too, and its wait has begun.
                        self.held_up(conversation, Wait::Answer, request).await;
                    }
                }
                if sender == peer && matches!(outcome, Outcome::Ack | Outcome::Adopted) {
                    self.peer_spoke(conversation, from.installation, request)
                        .await?;
                }
                let reply = match outcome {
                    // Both have a Commit for that epoch, and this device holds the one that won back.
                    // The other device keeps its group until it gets it.
                    Outcome::Failed { class: CLASS_OTHER, epoch: at }
                        if at == epoch && !self.may_give(sender) =>
                    {
                        MlsReply::Busy
                    }
                    Outcome::Failed { class, epoch } => MlsReply::DecryptFailed { class, epoch },
                    Outcome::Rejoin { epoch } => MlsReply::DecryptFailed {
                        class: CLASS_OTHER,
                        epoch,
                    },
                    Outcome::Later => MlsReply::Busy,
                    // Applied, already applied, settled as a fork in its favour, or held (kept
                    // durably in `mls_hold`).
                    _ => MlsReply::Ack { ct_hash },
                };
                self.after_outcome(conversation, peer, outcome, request)
                    .await;
                reply
            }
            MlsFrame::Welcome {
                conversation,
                welcome,
                sender_install,
            } => {
                let Some(welcome_from) = self.welcome_peer(conversation, sender) else {
                    return Ok(MlsReply::ContactRequired);
                };
                if sender_install != from.installation {
                    return Ok(MlsReply::Busy);
                }
                let ct_hash = sha256(&welcome);
                // The Welcome this device joined with, sent again because the sender never
                // took the first answer: it is settled already.
                if self.messages.mls.joined_with.get(&conversation) == Some(&ct_hash) {
                    return Ok(MlsReply::Ack { ct_hash });
                }
                let mls = &mut self.messages.mls;
                // The log has a Welcome before its maker lets it go (`mls_group::WELCOME_HOLD_MS`).
                let logged = matches!(via, Via::Mailbox { .. });
                let asked_for = |key_package: &Vec<u8>| !logged && is_welcome_for(&welcome, key_package);
                let known = mls.known.get(&(conversation, sender_install));
                let known = known.and_then(|known| match known.welcome {
                    Some((of, hash)) if of == ct_hash => Some(hash),
                    _ => known.join.filter(|_| mls.join_key_packages.get(&conversation).is_some_and(asked_for)),
                });
                let Some(first_commit_hash) = known else {
                    // Learn the group's first-Commit hash from the sender; its next attempt
                    // is joined. A logged Welcome has no sender to ask: the sender's own
                    // delivery of it is joined instead.
                    if let Via::Direct(session) = via
                        && self
                            .messages
                            .mls
                            .learning
                            .insert((conversation, sender_install))
                    {
                        let body = MlsFrame::GroupQuery { conversation }.encode().to_vec();
                        let task = Task::Learn {
                            conversation,
                            installation: sender_install,
                            welcome: ct_hash,
                        };
                        self.launch(session, body, task, request);
                    }
                    return Ok(MlsReply::Busy);
                };
                let peer = match welcome_from {
                    WelcomeFrom::Contact(peer) => peer,
                    WelcomeFrom::OwnDevice => match self
                        .own_welcome_peer(conversation, &welcome, sender_install, request)
                        .await?
                    {
                        Ok(peer) => peer,
                        Err(reply) => return Ok(reply),
                    },
                };
                // A new device of mine may not know the contact's devices yet. The sender's next attempt is
                // joined with them.
                if !self.local()?.remote.iter().any(|r| r.peer == peer) {
                    self.look_up(peer, request);
                    return Ok(MlsReply::Busy);
                }
                let op = GroupOp::Join {
                    peer,
                    sender_peer: sender,
                    sender_install,
                    welcome,
                    first_commit_hash,
                    rejoin: self.messages.mls.rejoins.get(&conversation).copied(),
                    joined_with: self.messages.mls.joined_with.get(&conversation).copied(),
                    now,
                    giving: self.giving(),
                };
                let GroupReply::Outcome(outcome) = self.group_db(conversation, op, request).await?
                else {
                    return Ok(MlsReply::Busy);
                };
                // Until here the Welcome may come again, and the hash is good for it.
                self.messages.mls.known.remove(&(conversation, sender_install));
                match outcome {
                    Outcome::Held(lookup) => self.note_hold(lookup),
                    Outcome::Joined => {
                        let mls = &mut self.messages.mls;
                        mls.joined_with.insert(conversation, ct_hash);
                        mls.missing.remove(&conversation);
                        // Its KeyPackage (if this join was asked for) is used now.
                        mls.join_key_packages.remove(&conversation);
                    }
                    _ => {}
                }
                if sender == peer && matches!(outcome, Outcome::Ack | Outcome::Joined) {
                    self.peer_spoke(conversation, from.installation, request)
                        .await?;
                }
                self.after_outcome(conversation, peer, outcome, request)
                    .await;
                match outcome {
                    // Switching groups is not allowed yet (rejoin limit): send it again later.
                    Outcome::Later => MlsReply::Busy,
                    // Settled here, joined or not: the sender stops resending it.
                    _ => MlsReply::Ack { ct_hash },
                }
            }
            // Answered by `receive_app`.
            MlsFrame::App { .. } => MlsReply::Busy,
            // Only a direct session proves who introduces itself; any other path changes nothing.
            MlsFrame::ContactIntro { .. } => MlsReply::Busy,
            #[cfg(all(feature = "test-hooks", debug_assertions))]
            MlsFrame::GroupsQuery if self.is_m8_peer() => MlsReply::DecryptFailed {
                class: CLASS_OTHER,
                epoch: 0,
            },
            MlsFrame::GroupsQuery => MlsReply::GroupsSpoken,
        })
    }

    /// C1: an application message of the current `epoch` came from a sender whose ratchet is more
    /// than `MAX_FORWARD` generations past this device's view of it (it sent that many to other
    /// devices of this account). No resend in this epoch can be opened here, so this device makes
    /// an empty Commit (a path update) through the own-Commit path: queued for every member like
    /// any Commit, refused while an own Commit is unacknowledged (one in flight at most), and
    /// rate limited (`RECOVERY_LIMIT` per `RECOVERY_WINDOW_MS`). The sender is told a Commit is
    /// on its way (class 2 with the new epoch): it waits for it and seals the message again in
    /// that epoch without spending its re-encryption budget. When no epoch can be made now, the
    /// answer is the plain out-of-order failure.
    async fn move_epoch(
        &mut self,
        conversation: ConversationId,
        peer: PeerId,
        epoch: u64,
        request: Request,
    ) -> Result<MlsReply, CoreError> {
        Ok(match self.new_epoch(conversation, peer, true, request).await? {
            Some(moved) if moved > epoch => MlsReply::DecryptFailed {
                class: CLASS_FUTURE_EPOCH,
                epoch: moved,
            },
            _ => MlsReply::DecryptFailed {
                class: CLASS_OUT_OF_ORDER,
                epoch,
            },
        })
    }

    /// An empty Commit of this device (`GroupOp::Update`), if one can be made now, at most
    /// `RECOVERY_LIMIT` per `RECOVERY_WINDOW_MS`. Returns the epoch it leads to.
    async fn new_epoch(
        &mut self,
        conversation: ConversationId,
        peer: PeerId,
        confirmed: bool,
        request: Request,
    ) -> Result<Option<u64>, CoreError> {
        let now = self.schedule_now();
        let recent = self
            .messages
            .mls
            .recoveries
            .entry(conversation)
            .or_default();
        if !recovery_allowed(recent, now) {
            return Ok(None);
        }
        match self
            .group_db(conversation, GroupOp::Update { peer, confirmed, now }, request)
            .await?
        {
            GroupReply::Committed(Committed::Done { epoch }) => {
                let mls = &mut self.messages.mls;
                mls.recoveries.entry(conversation).or_default().push(now);
                #[cfg(all(feature = "test-hooks", debug_assertions))]
                {
                    mls.recovered += 1;
                }
                Ok(Some(epoch))
            }
            _ => Ok(None),
        }
    }

    /// An installation of the conversation's peer account just spoke MLS (an accepted Commit or
    /// Welcome): kept for the downgrade guard (`mls_peer`, never cleared) and as evidence it
    /// is no M4 app.
    async fn peer_spoke(
        &mut self,
        conversation: ConversationId,
        installation: InstallationId,
        request: Request,
    ) -> Result<(), CoreError> {
        self.speaks_mls(installation);
        let op = GroupOp::PeerSpokeMls {
            mark: true,
            installation,
        };
        self.group_db(conversation, op, request).await.map(|_| ())
    }

    /// A received application message (spec 5.2): opened and stored in one transaction. Its MLS
    /// sender may be any current device of `from`'s account, not only the one that carried it
    /// (M6 spec 7: a mailbox hands it over as is); that leaf is its sender. `None` when it
    /// carried a text M4
    /// would refuse (nothing stored; the ratchet still moved). A text from the other account
    /// stored just now is notified: at once `Via::Direct`, with the rest of the sync
    /// `Via::Mailbox`; so is my read on another own device.
    pub(super) async fn receive_app(
        &mut self,
        from: Origin,
        conversation: ConversationId,
        ciphertext: Vec<u8>,
        via: &Via,
        request: Request,
    ) -> Result<Option<MlsReply>, CoreError> {
        self.open_received(
            from.peer,
            Some(from.installation),
            conversation,
            ciphertext,
            via,
            request,
        )
        .await
        .map(|received| received.reply)
    }

    /// `receive_app` of a ciphertext from `sender`'s account carried by its device `carrier`, or
    /// by no device (`None`: a push or a queue entry); tells which text it carried too.
    pub(super) async fn open_received(
        &mut self,
        sender: PeerId,
        carrier: Option<InstallationId>,
        conversation: ConversationId,
        ciphertext: Vec<u8>,
        via: &Via,
        request: Request,
    ) -> Result<Received, CoreError> {
        let answer = |reply| Received { reply, text: None };
        // Application messages come from the conversation's peer account, or (spec 5.3) are a
        // copy of what another device of this account sent in a conversation with a contact.
        let own = sender == self.local()?.keys.peer_id();
        let Some(peer) = self
            .conversation_peer(conversation, sender)
            .filter(|peer| own || *peer == sender)
        else {
            return Ok(answer(Some(MlsReply::ContactRequired)));
        };
        let open = OpenFrom {
            peer: sender,
            transport: carrier,
            allowed: self.current_installations(sender),
            // A queue entry is marked under this device, for the notification at the fetch's end.
            pull: match via {
                Via::Mailbox { holder, .. } => Some(*holder),
                Via::Queue => Some(self.local()?.device.installation_id()),
                Via::Direct(_) | Via::Push => None,
            },
            queue_url: self.queue_url(),
            delivered_receipt: matches!(via, Via::Queue),
        };
        let op = MessageDbOp::OpenApp(
            open,
            conversation,
            ciphertext,
            self.services.clock.wall_ms(),
        );
        let result = self.message_db(op, request).await;
        if result.is_ok()
            && !own
            && let Some(carrier) = carrier
        {
            self.speaks_mls(carrier);
            // What another own device logged may be older than the refusal.
            if matches!(via, Via::Direct(_)) {
                self.has_me(carrier);
            }
        }
        match result {
            Ok(MessageDbReply::Opened(reply)) => {
                // With another group (epoch 1 or later) the smaller first Commit decides who joins.
                let outside =
                    matches!(reply, MlsReply::DecryptFailed { class: CLASS_NO_GROUP, epoch: 0 });
                // The sender keeps it until both are on one branch again.
                if let (MlsReply::DecryptFailed { class: CLASS_OTHER, epoch }, Via::Direct(from)) =
                    (&reply, via)
                    && self
                        .may_be_forked(conversation, from.grant.installation, *epoch, request)
                        .await?
                {
                    return Ok(answer(Some(MlsReply::Busy)));
                }
                // A log may be older than this device, and may bring the `Welcome` further on.
                if outside && matches!(via, Via::Direct(_)) {
                    let ask_at = self.schedule_now().saturating_add(WELCOME_WAIT_MS);
                    let outside = self.messages.mls.outside.entry(conversation);
                    let outside = outside.or_insert(Outside::new(peer, ask_at));
                    // Its sender has the group, so the pause of a question to others does not count.
                    if outside.nobody {
                        *outside = Outside::new(peer, ask_at.min(outside.ask_at));
                    }
                }
                Ok(answer(Some(reply)))
            }
            Ok(MessageDbReply::OpenedText(reply, key, new)) => {
                // The keyed response checkpoint of tests: the Ack that stores this text.
                #[cfg(all(feature = "test-hooks", debug_assertions))]
                if matches!(via, Via::Direct(_)) {
                    self.messages.ack_key = Some(key);
                }
                if new {
                    self.text_stored(key, via, request).await;
                }
                Ok(Received {
                    reply: Some(reply),
                    text: Some((key, new)),
                })
            }
            Ok(MessageDbReply::OpenedAnswer {
                reply,
                key,
                answered,
            }) => {
                self.text_stored(key, via, request).await;
                self.group_answered(key.sender, answered, request).await;
                Ok(Received {
                    reply: Some(reply),
                    text: Some((key, true)),
                })
            }
            // My read on another own device: shown here as read, its notification cleared.
            Ok(MessageDbReply::OpenedRead(reply, conversation)) => {
                self.read_synced(conversation, via, request).await;
                Ok(answer(Some(reply)))
            }
            // A peer device's push handle went into `push_peer` (M7 spec 5.2): nothing to show.
            Ok(MessageDbReply::OpenedPushHandle { reply, .. }) => Ok(answer(Some(reply))),
            Ok(MessageDbReply::Rejected) => Ok(answer(None)),
            // Sealed by a device of the account that is not current here. Directly or by push:
            // refused, whoever carries it. From another own device's log (final review I3): that
            // device took it while the leaf was current (it was a member of the group the
            // message opened in), so it is not taken from the ciphertext but goes to the
            // plaintext hand-over (spec 6.3), not skipped.
            Ok(MessageDbReply::NotCurrent) => match via {
                Via::Direct(_) | Via::Push | Via::Queue => Ok(answer(None)),
                Via::Mailbox { .. } => Ok(answer(Some(MlsReply::DecryptFailed {
                    class: CLASS_OTHER,
                    epoch: 0,
                }))),
            },
            Ok(MessageDbReply::FarAhead { epoch }) => match via {
                Via::Direct(_) => Ok(answer(Some(
                    self.move_epoch(conversation, peer, epoch, request).await?,
                ))),
                // No sender waits to seal it again in a new epoch: it is not opened here.
                Via::Mailbox { .. } | Via::Push | Via::Queue => {
                    Ok(answer(Some(MlsReply::DecryptFailed {
                        class: CLASS_OUT_OF_ORDER,
                        epoch,
                    })))
                }
            },
            Ok(_) => Err(unavailable(ErrorCode::InvalidMessage)),
            // The MLS sender is not the authenticated device, or the message conflicts.
            Err(error)
                if matches!(
                    error.code,
                    ErrorCode::InvalidMessage | ErrorCode::MessageConflict
                ) =>
            {
                Ok(answer(None))
            }
            Err(error) => Err(error),
        }
    }
}

#[cfg(test)]
mod recovery_tests {
    use super::*;

    #[test]
    fn self_made_epochs_are_limited_per_hour() {
        let mut recent = Vec::new();
        for n in 0..RECOVERY_LIMIT as u64 {
            assert!(recovery_allowed(&mut recent, 1_000 + n));
            recent.push(1_000 + n);
        }
        assert!(!recovery_allowed(&mut recent, 2_000));
        assert!(!recovery_allowed(
            &mut recent,
            1_000 + RECOVERY_WINDOW_MS - 1
        ));
        // The oldest one leaves the window: one more is allowed.
        assert!(recovery_allowed(&mut recent, 1_000 + RECOVERY_WINDOW_MS));
        assert_eq!(recent.len(), RECOVERY_LIMIT - 1);
    }
}
