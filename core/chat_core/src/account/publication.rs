//! Durable publication policy. All effects are committed by the account actor.
use super::{
    DeviceKind, Generation, IdentityRecord, InstallationId, Lookup, PeerId, PublishIntent,
    RecordBackend, RecordDevice, RecordRoutes, RevocationNotifier, RevokeIntent,
    clock::{Clock, SystemClock},
    record::parse_stored_record,
    record_hash, record_packet,
    storage::schema::LocalAccount,
    wire,
};
use crate::{CoreError, ErrorCode};
use minicbor::{Decoder, Encoder, data::Type};
use pkarr::SignedPacket;
#[cfg(any(test, all(feature = "test-hooks", debug_assertions)))]
use std::cmp::Ordering;
use std::sync::{Arc, atomic::AtomicBool};

/// A refresh of my observed record renews it once it was issued this long ago.
pub(crate) const RENEW_AFTER_SECONDS: u64 = 23 * 3600;
/// A change of the list goes at least this far above every seq seen: more than a renewal of the list
/// before it gains in 57 days.
const CHANGE_STEP: u64 = 5_000_000;
/// So many devices that went out are kept. An account has five at most.
const MAX_GONE: usize = 16;

pub struct AccountServices {
    pub(crate) backend: Option<Arc<dyn RecordBackend>>,
    pub(crate) clock: Arc<dyn Clock>,
    pub(crate) notifier: Option<Arc<dyn RevocationNotifier>>,
    /// The push proxy used for any configured address instead of `HttpPushProxy` (tests).
    pub(crate) push: Option<Arc<dyn crate::push::PushProxy>>,
    /// The queue server used for any configured address instead of `HttpQueueServer` (tests).
    pub(crate) queue: Option<Arc<dyn crate::queue::QueueServer>>,
    /// The account actor updates this before the first record request and on changes.
    pub(crate) record_relay_disabled: Arc<AtomicBool>,
}
impl AccountServices {
    /// Local bridge/storage fixture only. It never constructs a production backend.
    #[cfg(all(feature = "test-hooks", debug_assertions))]
    pub fn offline_for_test() -> Self {
        struct Offline;
        impl RecordBackend for Offline {
            fn lookup(&self, _: PeerId) -> super::RecordFuture<'_, Lookup> {
                Box::pin(async { Err(CoreError::new(crate::ErrorCode::RecordUnavailable, "Offline fixture")) })
            }
            fn publish<'a>(&'a self, _: &'a SignedPacket) -> super::RecordFuture<'a, ()> {
                Box::pin(async { Err(CoreError::new(crate::ErrorCode::RecordUnavailable, "Offline fixture")) })
            }
        }
        Self::new(Arc::new(Offline), Arc::new(super::clock::FakeClock::new(SystemClock::default().unix_seconds(), 0)))
    }

    #[cfg(all(feature = "test-hooks", debug_assertions))]
    pub fn new(backend: Arc<dyn RecordBackend>, clock: Arc<dyn Clock>) -> Self {
        Self {
            backend: Some(backend),
            clock,
            notifier: None,
            push: None,
            queue: None,
            record_relay_disabled: Arc::default(),
        }
    }
    #[cfg(all(feature = "test-hooks", debug_assertions))]
    pub fn with_notifier(mut self, notifier: Arc<dyn RevocationNotifier>) -> Self {
        self.notifier = Some(notifier);
        self
    }
    /// The push proxy every configured proxy address reaches (a test's in-memory proxy).
    #[cfg(all(feature = "test-hooks", debug_assertions))]
    pub fn with_push_proxy(mut self, proxy: Arc<dyn crate::push::PushProxy>) -> Self {
        self.push = Some(proxy);
        self
    }
    /// The queue server every configured queue address reaches (a test's in-memory server).
    #[cfg(all(feature = "test-hooks", debug_assertions))]
    pub fn with_queue_server(mut self, server: Arc<dyn crate::queue::QueueServer>) -> Self {
        self.queue = Some(server);
        self
    }
    pub(crate) fn production() -> Self {
        Self {
            backend: None,
            clock: Arc::new(SystemClock::default()),
            notifier: None,
            push: None,
            queue: None,
            record_relay_disabled: Arc::default(),
        }
    }
    /// The relay opt-out flag a test's own `RecordRoutes` shares with the account.
    #[cfg(all(feature = "test-hooks", debug_assertions))]
    pub fn with_record_relay_disabled(mut self, record_relay_disabled: Arc<AtomicBool>) -> Self {
        self.record_relay_disabled = record_relay_disabled;
        self
    }
    pub(crate) fn backend(&mut self) -> Result<Arc<dyn RecordBackend>, CoreError> {
        if self.backend.is_none() {
            self.backend = Some(Arc::new(RecordRoutes::new(
                self.clock.clone(),
                self.record_relay_disabled.clone(),
            )?));
        }
        Ok(self.backend.as_ref().unwrap().clone())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum PublicationState {
    LocalBlocked,
    Pending,
    Observed,
    Conflict,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum PublishStep {
    /// No attempt of this streak has finished yet.
    Trying,
    /// The last attempt stored the packet; the confirming lookup is next.
    Checking,
    /// The last attempt ended `RecordUnavailable` or `NetworkTimeout`.
    NoAnswer,
}
/// How the unobserved streak of my own record is going. Runtime only, never stored.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct PublishProgress {
    pub step: PublishStep,
    /// The first attempt of this streak (unix seconds, this process).
    pub since: u64,
    pub attempts: u32,
    /// The next automatic attempt (unix seconds).
    pub next_at: u64,
}
/// A device that went out of the account without the person taking it out on this device.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct GoneDevice {
    pub installation_id: InstallationId,
    pub kind: DeviceKind,
    /// When this device learned of it (unix seconds).
    pub at: u64,
}
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct PublicationView {
    /// Actor-computed presentation hint; the command rechecks every guard.
    pub can_republish_accepted: bool,
    /// The same kind of hint: a confirm of the conflict makes my waiting recovery replace that
    /// list too (`RecordState::can_replace`).
    pub can_replace_conflict: bool,
    /// The account took this device out, as far as it knows: the person can ask to erase the
    /// account here. The erase looks the list up again (`RecordState::leaves_out`).
    pub left_out: bool,
    pub state: PublicationState,
    pub generation: Option<Generation>,
    pub observed_seq: u64,
    pub allocated_seq: u64,
    pub accepted_hash: Option<[u8; 32]>,
    pub accepted: Option<IdentityRecord>,
    pub conflict_hash: Option<[u8; 32]>,
    pub conflict: Option<IdentityRecord>,
    pub tombstones: Vec<RevokeIntent>,
    pub pending_count: usize,
    pub pending_notifications: Vec<RevokeIntent>,
    /// The devices that went out, each until the person closes its mark, the last one at the end.
    pub gone: Vec<GoneDevice>,
    /// Set by the account actor while my record is not yet observed.
    pub progress: Option<PublishProgress>,
}
impl Default for PublicationView {
    fn default() -> Self {
        Self {
            can_republish_accepted: false,
            can_replace_conflict: false,
            left_out: false,
            state: PublicationState::LocalBlocked,
            generation: None,
            observed_seq: 0,
            allocated_seq: 0,
            accepted_hash: None,
            accepted: None,
            conflict_hash: None,
            conflict: None,
            tombstones: vec![],
            pending_count: 0,
            pending_notifications: vec![],
            gone: vec![],
            progress: None,
        }
    }
}

#[derive(Clone)]
pub(crate) struct SignedRecord {
    pub(crate) packet: SignedPacket,
    pub(crate) record: IdentityRecord,
    pub(crate) hash: [u8; 32],
    pub(crate) seq: u64,
    /// The last lookup of my record found this one. In memory only (`RecordState::confirmed_base`).
    confirmed: bool,
}
impl SignedRecord {
    pub(crate) fn new(packet: SignedPacket, peer: PeerId) -> Result<Self, CoreError> {
        let record = parse_stored_record(&packet, peer)?;
        let seq = u64::from_be_bytes(packet.as_bytes()[96..104].try_into().unwrap());
        Ok(Self {
            hash: record_hash(&packet),
            packet,
            record,
            seq,
            confirmed: false,
        })
    }
    pub(crate) fn decode(bytes: &[u8], peer: PeerId) -> Result<Self, CoreError> {
        if !(104..=1000).contains(&bytes.len()) {
            return Err(wire::invalid());
        }
        // pkarr deserialize prepends a local last_seen timestamp and does not
        // verify signatures; strict verification is mandatory immediately after.
        let mut serialized = vec![0; 8];
        serialized.extend_from_slice(bytes);
        Self::new(
            SignedPacket::deserialize(&serialized).map_err(|_| wire::invalid())?,
            peer,
        )
    }
    pub(crate) fn current(&self, now: u64) -> bool {
        now.checked_add(300)
            .and_then(|n| n.checked_mul(1_000_000))
            .is_some_and(|max| self.seq <= max && self.record.issued_at <= now + 300)
    }
}
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum PacketOperation {
    First,
    Replacement,
    Renew,
    Revoke,
    Resolve,
    Add,
}
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum PacketStatus {
    Ready,
    AwaitingNotification,
    Held,
}
pub(crate) type Recipient = (InstallationId, [u8; 32]);
#[derive(Clone)]
pub(crate) struct PacketIntent {
    pub(crate) signed: SignedRecord,
    pub(crate) base_hash: Option<[u8; 32]>,
    pub(crate) operation: PacketOperation,
    pub(crate) status: PacketStatus,
    pub(crate) revoke_nonce: Option<[u8; 16]>,
    pub(crate) recipients: Option<Vec<Recipient>>,
}
#[derive(Clone)]
pub(crate) struct RecordState {
    pub(crate) generation: Generation,
    pub(crate) accepted: Option<SignedRecord>,
    pub(crate) conflict: Option<SignedRecord>,
    pub(crate) observed_seq: u64,
    pub(crate) allocated_seq: u64,
    pub(crate) tombstones: Vec<RevokeIntent>,
    pub(crate) pending: Vec<PacketIntent>,
    pub(crate) state: PublicationState,
    /// `PublicationView::gone`, at most `MAX_GONE`.
    pub(crate) gone: Vec<GoneDevice>,
    /// `conflict` took the place of a question that left out a device which it names (`ask`). Only the
    /// person ends it. It says nothing without a conflict.
    pub(crate) brings_back: bool,
}
/// Why a lookup was held (stderr, tests and harness builds only: never in a release).
#[cfg(any(test, all(feature = "test-hooks", debug_assertions)))]
struct OwnRecordComparison {
    retained_before: bool,
    accepted_present: bool,
    accepted_hash_equal: bool,
    seq_vs_observed_at_hold: Ordering,
    seq_vs_allocated_at_hold: Ordering,
    generation_equal: bool,
    devices_equal_to_accepted: bool,
    pending_hash_match: bool,
    pending_ready_hash_match: bool,
    time_valid: bool,
    expired: bool,
}
#[derive(Clone, Copy)]
pub(crate) enum Action {
    Refresh,
    Revoke(InstallationId),
    Confirm([u8; 32]),
}
fn blocked() -> CoreError {
    CoreError::new(
        ErrorCode::AccountRestricted,
        "Account publication requires a valid clock and current membership",
    )
}
fn conflict() -> CoreError {
    CoreError::new(
        ErrorCode::RecordConflict,
        "Device list changed; confirm the current list",
    )
}
fn full() -> CoreError {
    CoreError::new(ErrorCode::StorageFull, "Account publication limit reached")
}

impl RecordState {
    /// The accepted record as the base of a new list. Every add and revoke is staged on this: a
    /// lookup that finds nothing, an older copy, or no answer confirms no list (M3 5.1).
    fn confirmed_base(&self) -> Result<&SignedRecord, CoreError> {
        let base = self.accepted.as_ref().ok_or_else(blocked)?;
        if !base.confirmed {
            return Err(CoreError::new(
                ErrorCode::RecordUnavailable,
                "The last lookup did not find the accepted record",
            ));
        }
        Ok(base)
    }
    /// A lookup of my record came back: until `reconcile` takes what it found, it confirms nothing.
    pub(crate) fn unconfirm(&mut self) {
        if let Some(accepted) = &mut self.accepted {
            accepted.confirmed = false;
        }
    }
    pub(crate) fn stage_add(
        &mut self,
        local: &LocalAccount,
        cert: &super::InstallationCert,
        base_hash: [u8; 32],
        generation: Generation,
        now: u64,
    ) -> Result<[u8; 32], CoreError> {
        let base = self.accepted.as_ref().ok_or_else(blocked)?;
        if self.conflict.is_some()
            || self.state == PublicationState::Conflict
            || !base.current(now)
            || base.record.is_expired(now)
            || !self.owns(&base.record, local)
            || self.removed(local)
            || base.record.generation != generation
        {
            return Err(blocked());
        }
        if base.record.devices.iter().any(|d| {
            d.installation_id == cert.installation_id
                && d.transport_public_key == cert.transport_public_key
                && d.kind == cert.kind
        }) {
            return Ok(base.hash);
        }
        let base = self.confirmed_base()?;
        if base.hash != base_hash || !self.pending.is_empty() {
            return Err(conflict());
        }
        if base.record.devices.len() >= 5 {
            return Err(CoreError::new(
                ErrorCode::DeviceLimit,
                "Device limit reached",
            ));
        }
        if local.pairs.unfinished() + self.pending.len() >= 32 {
            return Err(full());
        }
        let mut record = base.record.clone();
        record.devices.push(super::RecordDevice {
            installation_id: cert.installation_id,
            transport_public_key: cert.transport_public_key,
            kind: cert.kind,
        });
        record.devices.sort_by_key(|d| d.installation_id);
        self.allocate(local, record, PacketOperation::Add, None, now)?;
        Ok(self.pending.last().unwrap().signed.hash)
    }
    pub(crate) fn new() -> Result<Self, CoreError> {
        let mut generation = [0; 16];
        getrandom::fill(&mut generation).map_err(|_| wire::invalid())?;
        Ok(Self {
            generation: Generation(generation),
            accepted: None,
            conflict: None,
            observed_seq: 0,
            allocated_seq: 0,
            tombstones: vec![],
            pending: vec![],
            state: PublicationState::LocalBlocked,
            gone: vec![],
            brings_back: false,
        })
    }
    pub(crate) fn view(&self) -> PublicationView {
        PublicationView {
            can_republish_accepted: false,
            can_replace_conflict: false,
            left_out: false,
            state: self.state,
            generation: Some(self.generation),
            observed_seq: self.observed_seq,
            allocated_seq: self.allocated_seq,
            accepted_hash: self.accepted.as_ref().map(|r| r.hash),
            accepted: self.accepted.as_ref().map(|r| r.record.clone()),
            conflict_hash: self.conflict.as_ref().map(|r| r.hash),
            conflict: self.conflict.as_ref().map(|r| r.record.clone()),
            tombstones: self.tombstones.clone(),
            pending_count: self.pending.len(),
            pending_notifications: self
                .pending
                .iter()
                .filter(|p| p.status != PacketStatus::Ready)
                .filter_map(|p| {
                    self.tombstones
                        .iter()
                        .find(|t| Some(t.nonce) == p.revoke_nonce)
                        .cloned()
                })
                .collect(),
            gone: self.gone.clone(),
            progress: None,
        }
    }
    pub(crate) fn removed(&self, local: &LocalAccount) -> bool {
        self.tombstones.iter().any(|t| {
            t.target_installation == local.device.installation_id()
                || t.target_transport == local.device.transport_public_key()
        })
    }
    /// Whether this device revoked the one with `cert`.
    pub(crate) fn has_revoked(&self, cert: &super::InstallationCert) -> bool {
        self.tombstones.iter().any(|t| {
            t.target_installation == cert.installation_id
                || t.target_transport == cert.transport_public_key
        })
    }
    /// The list that a device which this one revoked is shown: the signed one without it, also before
    /// a lookup found that.
    pub(crate) fn without_revoked(&self) -> Option<&SignedRecord> {
        let waiting = self.pending.iter().filter(|p| p.status != PacketStatus::Held);
        let mut signed = self.accepted.iter().chain(waiting.map(|p| &p.signed));
        signed
            .find(|s| !self.lists_revoked(&s.record))
            .or(self.accepted.as_ref())
    }
    pub(crate) fn can_publish(&self, record: &IdentityRecord, local: &LocalAccount) -> bool {
        self.owns(record, local) && !self.lists_revoked(record)
    }
    pub(crate) fn lists_revoked(&self, record: &IdentityRecord) -> bool {
        record.devices.iter().any(|d| {
            self.tombstones.iter().any(|t| {
                t.target_installation == d.installation_id
                    || t.target_transport == d.transport_public_key
            })
        })
    }
    /// `found` is my account's current list, it leaves this device out, and this device may not
    /// replace it: the account here may be erased (2026-12-31 spec 2).
    pub(crate) fn leaves_out(&self, found: &SignedRecord, local: &LocalAccount, now: u64) -> bool {
        // A waiting recovery replaces the list it accepted, and one that has not looked yet
        // replaces the list it finds.
        let mine_to_replace = local.intent == PublishIntent::Replacement
            && self.allocated_seq == 0
            || self.accepted.as_ref().is_some_and(|a| a.record.generation == found.record.generation)
                && self.pending.iter().any(|p| p.operation == PacketOperation::Replacement);
        // Two lists can have one seq. Then neither is the newer one.
        self.accepted.as_ref().is_some_and(|a| a.seq < found.seq || a.hash == found.hash)
            && !mine_to_replace
            && found.seq >= self.observed_seq
            && found.current(now)
            && !found.record.is_expired(now)
            && !self.lists_revoked(&found.record)
            && !found.record.devices.iter().any(|d| {
                d.installation_id == local.device.installation_id()
                    || d.transport_public_key == local.device.transport_public_key()
            })
    }
    pub(crate) fn restrict_pending(&mut self, local: &LocalAccount) {
        let mut held = false;
        for index in 0..self.pending.len() {
            if !self.can_publish(&self.pending[index].signed.record, local) {
                self.pending[index].status = PacketStatus::Held;
                held = true;
            }
        }
        if held && self.state != PublicationState::Conflict {
            self.state = PublicationState::LocalBlocked;
        }
    }
    /// `found` has the authority of my record `base` as this device holds it (Rulings R28, R30,
    /// R35): see `same_shape`, with the devices this device revoked left out of `base`.
    pub(crate) fn same_shape(&self, found: &SignedRecord, base: &SignedRecord) -> bool {
        same_shape(found, base, &self.tombstones)
    }
    /// `pending` says nothing beyond the accepted record: it renews that, or is that (`accept_own`).
    fn changes_nothing(&self, pending: &PacketIntent) -> bool {
        pending.operation == PacketOperation::Renew
            || self.accepted.as_ref().is_some_and(|a| a.hash == pending.signed.hash)
    }
    /// Nothing of mine waits but renewals of the accepted record, ready to put. A renewal
    /// carries no change to the list, so one that another device's renewal overtakes is
    /// dropped, not held. One the network refused does not count here (`only_refused_renewals`).
    fn only_renewals_pending(&self) -> bool {
        self.pending
            .iter()
            .all(|p| self.changes_nothing(p) && p.status == PacketStatus::Ready)
    }
    /// All that waits of mine is renewals the network refused as not the most recent: held, in
    /// Conflict, with no signed record behind it. Only until `drop_refused_renewals`, but earlier
    /// versions saved it.
    fn only_refused_renewals(&self) -> bool {
        self.state == PublicationState::Conflict
            && !self.pending.is_empty()
            && self
                .pending
                .iter()
                .all(|p| self.changes_nothing(p) && p.status == PacketStatus::Held)
    }
    /// Drops renewals that the network refused, and the Conflict that they left. Whether it did. They
    /// carry no change, and the accepted record is as good as after a lookup without an answer: the
    /// device goes on with it, and signs it again at the next look (M3 5.1).
    pub(crate) fn drop_refused_renewals(&mut self) -> bool {
        let refused = self.conflict.is_none() && self.only_refused_renewals();
        if refused {
            self.pending.clear();
            self.state = PublicationState::LocalBlocked;
        }
        refused
    }
    /// Another of my devices renewed the accepted record: no change of mine is pending
    /// (`only_renewals_pending`, or `only_refused_renewals`) and `found` renews the accepted
    /// record (`renews_accepted`). The same rule whether it came with that device's
    /// authentication, from a dial of it, or from a lookup (Ruling R28: a lookup used to hold
    /// it as a list conflict). Whoever takes it drops the renewals of its own that wait.
    pub(crate) fn is_renewal(&self, found: &SignedRecord, now: u64) -> bool {
        (self.only_renewals_pending() || self.only_refused_renewals())
            && self.renews_accepted(found, now)
    }
    /// `found` is the accepted list without one or more of the other devices: another device of mine
    /// took them out, and there is nothing to decide here (M3 5.1). It names this device, adds and
    /// changes none, and has none that this device revoked. What waits of mine is a renewal, or a
    /// revoke that `found` has in it already. It is older than `found` too, or says the same: else the
    /// network may have it, and it would bring a device back.
    fn only_leaves_out(&self, found: &SignedRecord, local: &LocalAccount, now: u64) -> bool {
        let fits = |p: &PacketIntent| {
            (self.changes_nothing(p)
                || matches!(p.operation, PacketOperation::Revoke | PacketOperation::Resolve))
                && (p.signed.seq < found.seq || p.signed.record.devices == found.record.devices)
        };
        found.seq >= self.observed_seq
            && found.current(now)
            && !found.record.is_expired(now)
            && self.can_publish(&found.record, local)
            && self.accepted.as_ref().is_some_and(|accepted| {
                let before = &accepted.record;
                accepted.seq < found.seq
                    && before.generation == found.record.generation
                    && found.record.devices.len() < before.devices.len()
                    && found.record.devices.iter().all(|d| before.devices.contains(d))
            })
            && self.pending.iter().all(fits)
    }
    /// The list that waits as a question left out a device of mine which `found` names again. Both are
    /// signed by the account key: one of them comes from the device that is out. A question from before
    /// the accepted list says nothing (`is_history`).
    fn returns_to(&self, found: &SignedRecord) -> bool {
        let (Some(held), Some(accepted)) = (&self.conflict, &self.accepted) else {
            return false;
        };
        let held_out = |d| found.record.devices.contains(d) && !held.record.devices.contains(d);
        !self.is_history(held) && accepted.record.devices.iter().any(held_out)
    }
    /// Asks the person about `found`, unless the question that waits is about a newer list. Only the
    /// newest list can be confirmed, so it takes the place of an older one, but not what that said about
    /// a lost device.
    pub(crate) fn ask(&mut self, found: SignedRecord) {
        self.observed_seq = self.observed_seq.max(found.seq);
        if self.conflict.as_ref().is_none_or(|c| found.seq >= c.seq) {
            self.brings_back = self.conflict.is_some() && self.brings_back || self.returns_to(&found);
            self.conflict = Some(found);
        }
        for pending in &mut self.pending {
            pending.status = PacketStatus::Held;
        }
        self.state = PublicationState::Conflict;
    }
    /// Takes `found` without a question if it `only_leaves_out`. An older question about a list of this
    /// generation ends with that, unless `found` brings back a device that the question left out
    /// (`returns_to`, `brings_back`). None for every other list. A question about another generation
    /// stays, and is the error: the account was restored, and `found` is from before that.
    pub(crate) fn take_shorter(
        &mut self,
        found: &SignedRecord,
        local: &LocalAccount,
        now: u64,
    ) -> Option<Result<(), CoreError>> {
        if !self.only_leaves_out(found, local, now) {
            return None;
        }
        if self.conflict.as_ref().is_some_and(|c| c.record.generation != self.generation) {
            return Some(Err(conflict()));
        }
        if self.conflict.is_some() && self.brings_back || self.returns_to(found) {
            return None;
        }
        self.observed_seq = found.seq;
        self.accepted = Some(found.clone());
        self.conflict = None;
        self.pending.clear();
        self.state = PublicationState::Observed;
        Some(Ok(()))
    }
    /// No conflict is held, and `found` is current, newer than anything observed, and of the
    /// accepted shape (`same_shape`).
    fn renews_accepted(&self, found: &SignedRecord, now: u64) -> bool {
        self.conflict.is_none()
            && found.seq > self.observed_seq
            && found.current(now)
            && self
                .accepted
                .as_ref()
                .is_some_and(|accepted| self.same_shape(found, accepted))
    }
    /// `found` is history: its seq is lower than that of my accepted record, or it is that record
    /// itself after a higher seq was seen. It is never a conflict and gives no authority, whatever
    /// it lists (M3 5.1). My next packet goes above every seq seen.
    pub(crate) fn is_history(&self, found: &SignedRecord) -> bool {
        self.accepted.as_ref().is_some_and(|accepted| {
            found.seq < accepted.seq
                || found.hash == accepted.hash && accepted.seq < self.observed_seq
        })
    }
    /// `found` is a later copy of the list that my waiting recovery replaces: that list is known,
    /// `found` has its generation and is from before the replacement. Another generation is
    /// another recovery, or this one (M3 5.1).
    fn is_replaced(&self, found: &SignedRecord, now: u64) -> bool {
        let ([pending], Some(replaced)) = (self.pending.as_slice(), &self.accepted) else {
            return false;
        };
        pending.operation == PacketOperation::Replacement
            && found.current(now)
            && found.record.generation == replaced.record.generation
            && found.record.generation != self.generation
            && replaced.seq < found.seq
            && (self.observed_seq..pending.signed.seq).contains(&found.seq)
    }
    /// Takes `found` (`is_replaced`) as the base of the replacement that waits.
    fn take_replaced(
        &mut self,
        found: SignedRecord,
        local: &LocalAccount,
        now: u64,
    ) -> Result<(), CoreError> {
        self.observed_seq = found.seq;
        self.accepted = Some(found);
        self.revoke_replaced(local, now)
    }
    /// `found` is the accepted list as it was before my revoke that waits, renewed by a device that does
    /// not know of the revoke: the same devices, so nothing that the person has to look at (M3 5.1).
    fn renews_before_revoke(&self, found: &SignedRecord, now: u64) -> bool {
        matches!(self.pending.as_slice(), [p] if p.revoke_nonce.is_some())
            && found.current(now)
            && found.seq >= self.observed_seq
            && self.accepted.as_ref().is_some_and(|a| a.seq < found.seq && same_shape(found, a, &[]))
    }
    /// Takes `found` (`renews_before_revoke`) as the base of the revoke that waits, which is signed again
    /// if it is not above that.
    fn take_before_revoke(
        &mut self,
        found: SignedRecord,
        local: &LocalAccount,
        now: u64,
    ) -> Result<(), CoreError> {
        let old = self.clone();
        self.observed_seq = found.seq;
        self.accepted = Some(found);
        if self.pending[0].signed.seq <= self.observed_seq
            && let Err(error) = self.sign_revoke_again(local, now)
        {
            *self = old;
            return Err(error);
        }
        Ok(())
    }
    /// Signs my only waiting packet, a revoke, again above every seq seen.
    fn sign_revoke_again(&mut self, local: &LocalAccount, now: u64) -> Result<(), CoreError> {
        let mine = self.pending.remove(0);
        let record = mine.signed.record.clone();
        if let Err(error) = self.allocate(local, record, mine.operation, mine.revoke_nonce, now) {
            self.pending.push(mine);
            return Err(error);
        }
        self.pending[0].recipients = mine.recipients;
        Ok(())
    }
    /// The person can have my waiting recovery replace the conflicting list `found` too: the
    /// recovery signed its replacement before it found a list to replace. `found` may as well be
    /// another recovery of the account, so nothing but a confirm does this (M3 5.1).
    pub(crate) fn can_replace(&self, found: &SignedRecord, now: u64) -> bool {
        matches!(self.pending.as_slice(), [p] if p.operation == PacketOperation::Replacement)
            && self.accepted.is_none()
            && found.record.generation != self.generation
            && found.current(now)
    }
    /// Takes `found` (`can_replace`) as the list that my recovery replaces, and signs the
    /// replacement again above every seq seen.
    fn replace_too(
        &mut self,
        found: SignedRecord,
        local: &LocalAccount,
        now: u64,
    ) -> Result<(), CoreError> {
        let old = self.clone();
        self.accepted = Some(found);
        self.conflict = None;
        self.pending.clear();
        let record = self.first_record(local);
        let signed = self
            .allocate(local, record, PacketOperation::Replacement, None, now)
            .and_then(|()| self.revoke_replaced(local, now));
        if signed.is_err() {
            *self = old;
        }
        signed
    }
    /// The person confirmed that the devices of the accepted record, which a recovery replaces,
    /// are out. This device is never one of them, by its installation or by its transport key: a
    /// list may name that key under any installation, and a revoke of it would lock this device
    /// out for good (`removed`).
    fn revoke_replaced(&mut self, local: &LocalAccount, now: u64) -> Result<(), CoreError> {
        let Some(old) = &self.accepted else {
            return Ok(());
        };
        for device in &old.record.devices {
            let id = device.installation_id;
            if id != local.device.installation_id()
                && device.transport_public_key != local.device.transport_public_key()
                && !self.tombstones.iter().any(|t| t.target_installation == id)
            {
                let generation = old.record.generation;
                let revoke = RevokeIntent::sign(&local.keys, generation, old.hash, device, now)?;
                self.tombstones.push(revoke);
            }
        }
        Ok(())
    }
    /// Ends a held conflict that is none (`is_history`, `is_replaced`, `renews_before_revoke`,
    /// `only_leaves_out`), as earlier versions saved it. What was held with it goes out as it was
    /// signed, so a packet that the network had refused is refused again. Refused renewals that an
    /// earlier version held in Conflict are dropped.
    pub(crate) fn drop_old_conflict(
        &mut self,
        local: &LocalAccount,
        now: u64,
    ) -> Result<(), CoreError> {
        let Some(held) = self.conflict.clone() else {
            self.drop_refused_renewals();
            return Ok(());
        };
        if self.is_replaced(&held, now) {
            self.take_replaced(held, local, now)?;
        } else if self.renews_before_revoke(&held, now) {
            self.take_before_revoke(held, local, now)?;
        } else if let Some(taken) = self.take_shorter(&held, local, now) {
            taken?;
        } else if !self.is_history(&held) {
            return Ok(());
        }
        self.conflict = None;
        for pending in &mut self.pending {
            pending.status = if pending.revoke_nonce.is_some() {
                PacketStatus::AwaitingNotification
            } else {
                PacketStatus::Ready
            };
        }
        self.state = PublicationState::LocalBlocked;
        self.restrict_pending(local);
        Ok(())
    }
    /// Ruling R30: another of my devices shows, as its authentication evidence, an older record
    /// of the accepted shape (`same_shape`, lower seq) — it has not observed a renewal this
    /// device took already. Stale: ignored, never a conflict. For any older record see
    /// `is_history`.
    pub(crate) fn is_stale_renewal(&self, found: &SignedRecord) -> bool {
        self.conflict.is_none()
            && self
                .accepted
                .as_ref()
                .is_some_and(|accepted| found.seq < accepted.seq && self.same_shape(found, accepted))
    }
    /// Takes my own record `signed`, which a device showed, as the accepted one when it is my exact
    /// pending packet or a renewal (`is_renewal`), current and not older than anything observed; true
    /// when it did. Never sets a conflict: the caller decides what any other record means. My packet
    /// still waits after it, for its notice and its put: that a device has it is no sign that the
    /// network does.
    pub(crate) fn accept_own(&mut self, signed: &SignedRecord, now: u64) -> bool {
        let exact = self
            .pending
            .iter()
            .any(|p| p.signed.hash == signed.hash && p.status != PacketStatus::Held);
        if !(self.conflict.is_none()
            && signed.seq >= self.observed_seq
            && (exact || self.is_renewal(signed, now))
            && signed.current(now))
        {
            return false;
        }
        self.observed_seq = signed.seq;
        self.accepted = Some(signed.clone());
        if !exact {
            self.pending.clear();
        }
        self.state = if self.pending.is_empty() {
            PublicationState::Observed
        } else {
            PublicationState::Pending
        };
        true
    }
    /// The person can take the conflicting list as it is, without a lookup that finds it: it is signed
    /// with my account key and is the newest that this device saw, it lists this device and none that
    /// this device revoked, and no change of mine waits that would have to follow it (M3 5.1).
    fn can_take_held(&self, local: &LocalAccount, now: u64) -> bool {
        self.conflict.as_ref().is_some_and(|held| {
            held.seq >= self.observed_seq
                && self.accepted.as_ref().is_some_and(|a| a.seq < held.seq)
                && held.current(now)
                && !held.record.is_expired(now)
                && self.can_publish(&held.record, local)
        }) && self.pending.iter().all(|p| self.changes_nothing(p))
    }
    /// Marks the devices that the accepted list has lost since `before`. This device knows of no
    /// revoke of them: its own needs no mark, and a notice made one.
    pub(crate) fn mark_left_out(&mut self, before: &Self, local: &LocalAccount, now: u64) {
        let (Some(before), Some(accepted)) = (&before.accepted, &self.accepted) else {
            return;
        };
        // With another key it is another device.
        let lists = |left: &RecordDevice| {
            accepted.record.devices.iter().any(|d| {
                d.installation_id == left.installation_id
                    && d.transport_public_key == left.transport_public_key
            })
        };
        let left: Vec<_> = before
            .record
            .devices
            .iter()
            .filter(|d| {
                let id = d.installation_id;
                id != local.device.installation_id()
                    && !lists(d)
                    && !self.tombstones.iter().any(|t| t.target_installation == id)
            })
            .cloned()
            .collect();
        for device in &left {
            self.mark_gone(device, now);
        }
    }
    /// Marks `device` as gone since `now`, until the person closes that. The oldest mark gives way.
    pub(crate) fn mark_gone(&mut self, device: &RecordDevice, now: u64) {
        self.gone.retain(|g| g.installation_id != device.installation_id);
        if self.gone.len() == MAX_GONE {
            self.gone.remove(0);
        }
        self.gone.push(GoneDevice {
            installation_id: device.installation_id,
            kind: device.kind,
            at: now,
        });
    }
    fn owns(&self, record: &IdentityRecord, local: &LocalAccount) -> bool {
        record.generation == self.generation
            && record.devices.iter().any(|d| {
                d.installation_id == local.device.installation_id()
                    && d.transport_public_key == local.device.transport_public_key()
            })
            && !self.removed(local)
    }
    fn hold(&mut self, found: SignedRecord, now: u64) -> CoreError {
        // Only the diagnostic below reads the time.
        let _ = now;
        #[cfg(any(test, all(feature = "test-hooks", debug_assertions)))]
        {
            use std::io::Write;
            // Hold-entry facts: the future guard in reconcile may already have
            // raised observed_seq. This is not a pre-reconcile snapshot.
            let comparison = OwnRecordComparison {
                retained_before: self.conflict.is_some(),
                accepted_present: self.accepted.is_some(),
                accepted_hash_equal: self.accepted.as_ref().is_some_and(|a| a.hash == found.hash),
                seq_vs_observed_at_hold: found.seq.cmp(&self.observed_seq),
                seq_vs_allocated_at_hold: found.seq.cmp(&self.allocated_seq),
                generation_equal: found.record.generation == self.generation,
                devices_equal_to_accepted: self.accepted.as_ref().is_some_and(|a| a.record.devices == found.record.devices),
                pending_hash_match: self.pending.iter().any(|p| p.signed.hash == found.hash),
                pending_ready_hash_match: self.pending.iter().any(|p| p.signed.hash == found.hash && p.status == PacketStatus::Ready),
                time_valid: found.current(now),
                expired: found.record.is_expired(now),
            };
            let _ = writeln!(
                std::io::stderr().lock(),
                "own_publication hold retained_before={} accepted_present={} accepted_hash_equal={} seq_vs_observed_at_hold={:?} seq_vs_allocated_at_hold={:?} generation_equal={} devices_equal_to_accepted={} pending_hash_match={} pending_ready_hash_match={} time_valid={} expired={}",
                comparison.retained_before, comparison.accepted_present, comparison.accepted_hash_equal,
                comparison.seq_vs_observed_at_hold, comparison.seq_vs_allocated_at_hold,
                comparison.generation_equal, comparison.devices_equal_to_accepted,
                comparison.pending_hash_match, comparison.pending_ready_hash_match,
                comparison.time_valid, comparison.expired,
            );
            let _ = writeln!(
                std::io::stderr().lock(),
                "own_publication retained_context accepted_meets_observed_floor={} accepted_meets_allocated_floor={} retained_older_than_accepted={} retained_membership_equal_accepted={} accepted_current_unexpired={} accepted_generation_equal_local={} pending_empty={}",
                self.accepted.as_ref().is_some_and(|a| a.seq >= self.observed_seq),
                self.accepted.as_ref().is_some_and(|a| a.seq >= self.allocated_seq),
                self.conflict.as_ref().zip(self.accepted.as_ref()).is_some_and(|(c, a)| c.seq < a.seq),
                self.conflict.as_ref().zip(self.accepted.as_ref()).is_some_and(|(c, a)| {
                    c.record.generation == a.record.generation && c.record.devices == a.record.devices
                }),
                self.accepted.as_ref().is_some_and(|a| a.current(now) && !a.record.is_expired(now)),
                self.accepted.as_ref().is_some_and(|a| a.record.generation == self.generation),
                self.pending.is_empty(),
            );
        }
        self.ask(found);
        conflict()
    }
    /// The seq of my next packet. `renews`: it lists what this record lists, so it says nothing new and
    /// stays below every change made since. Its seq grows by a microsecond a second, from the last
    /// change on, whoever renewed the list in between. A change takes the clock (M3 5.1).
    fn sequence(&self, now: u64, renews: Option<&SignedRecord>) -> Result<u64, CoreError> {
        let (from, step) = match renews {
            Some(base) => {
                let since = now.saturating_sub(base.record.issued_at);
                (base.seq.checked_add(since), 1)
            }
            // The second of the clock keeps two devices that change the list this soon apart.
            None => (now.checked_mul(1_000_000), CHANGE_STEP + now % 1_000_000),
        };
        let max = now
            .checked_add(300)
            .and_then(|n| n.checked_mul(1_000_000))
            .ok_or_else(blocked)?;
        let seen = self.observed_seq.max(self.allocated_seq);
        let next = seen.checked_add(1).ok_or_else(blocked)?;
        // The step stops a second below the limit: many changes in a short time are still possible.
        let stepped = seen.saturating_add(step).min(max - 1_000_000).max(next);
        let seq = from.ok_or_else(blocked)?.max(stepped);
        if now == 0 || seq > i64::MAX as u64 || seq > max {
            return Err(blocked());
        }
        Ok(seq)
    }
    fn allocate(
        &mut self,
        local: &LocalAccount,
        mut record: IdentityRecord,
        operation: PacketOperation,
        revoke_nonce: Option<[u8; 16]>,
        now: u64,
    ) -> Result<(), CoreError> {
        if self.pending.len() + local.pairs.unfinished() >= 32 {
            return Err(full());
        }
        record.issued_at = now;
        record.expires_at = now
            .checked_add(super::RECORD_LIFETIME_SECONDS)
            .ok_or_else(blocked)?;
        record.devices.retain(|d| {
            !self.tombstones.iter().any(|t| {
                t.target_installation == d.installation_id
                    || t.target_transport == d.transport_public_key
            })
        });
        if !self.owns(&record, local) {
            return Err(blocked());
        }
        // A renewal that leaves out a device this device revoked is a change too.
        let renews = self.accepted.as_ref().filter(|accepted| {
            operation == PacketOperation::Renew && accepted.record.devices == record.devices
        });
        let seq = self.sequence(now, renews)?;
        let signed = SignedRecord::new(
            record_packet(&local.keys, &record, seq)?,
            local.keys.peer_id(),
        )?;
        self.pending.push(PacketIntent {
            signed,
            base_hash: self.accepted.as_ref().map(|r| r.hash),
            operation,
            status: if revoke_nonce.is_some() {
                PacketStatus::AwaitingNotification
            } else {
                PacketStatus::Ready
            },
            revoke_nonce,
            recipients: None,
        });
        self.allocated_seq = seq;
        self.state = PublicationState::Pending;
        Ok(())
    }
    /// Stage only. Caller persists this entire state before delivering or publishing.
    pub(crate) fn reconcile(
        &mut self,
        lookup: Lookup,
        local: &LocalAccount,
        now: u64,
        action: Action,
    ) -> Result<(), CoreError> {
        if let Action::Revoke(target) = action
            && target == local.device.installation_id()
        {
            return Err(blocked());
        }
        let found = match lookup {
            Lookup::CompletedAbsent => None,
            Lookup::Found(packet) => Some(SignedRecord::new(packet, local.keys.peer_id())?),
        };
        let absent = found.is_none();
        if absent && matches!(action, Action::Revoke(_)) {
            return Err(blocked());
        }
        // Before its first allocation, confirmed recovery has no local list
        // authority to compete with. Future evidence still requires a fresh,
        // currently usable lookup before consuming that initial consent.
        let initial_replacement = local.intent == PublishIntent::Replacement
            && self.accepted.is_none()
            && self.pending.is_empty()
            && self.allocated_seq == 0
            && self.state == PublicationState::LocalBlocked;
        if let Some(found) = &found
            && !found.current(now)
        {
            self.observed_seq = self.observed_seq.max(found.seq);
            let known = self.accepted.as_ref().is_some_and(|a| a.hash == found.hash)
                || self.pending.iter().any(|p| p.signed.hash == found.hash);
            if !known {
                // Time policy cannot erase a competing signed base or release
                // its dependent work on a later absence/clock correction.
                self.hold(found.clone(), now);
                if initial_replacement {
                    self.state = PublicationState::LocalBlocked;
                }
            } else if self.conflict.is_none() && self.state != PublicationState::Conflict {
                // Local rollback alone must not invent a competing packet.
                self.state = PublicationState::LocalBlocked;
            }
            return Err(blocked());
        }
        if initial_replacement && self.conflict.is_some() {
            if !matches!(action, Action::Refresh)
                || found
                    .as_ref()
                    .is_none_or(|record| record.seq < self.observed_seq)
            {
                return Err(blocked());
            }
            self.conflict = None;
        }
        if let Action::Confirm(hash) = action {
            if self.conflict.as_ref().map(|r| r.hash) != Some(hash) {
                return Err(conflict());
            }
            if found.as_ref().is_none_or(|f| self.conflict.as_ref().is_some_and(|c| f.seq < c.seq))
                && self.can_take_held(local, now)
            {
                self.accepted = self.conflict.take();
                self.pending.clear();
                self.state = PublicationState::Pending;
                return Ok(());
            }
            let Some(found) = found else {
                return Err(if self.conflict.as_ref().is_some_and(|c| self.can_replace(c, now)) {
                    CoreError::new(
                        ErrorCode::RecordUnavailable,
                        "The lookup did not find the list to replace",
                    )
                } else {
                    conflict()
                });
            };
            if found.hash != hash {
                return Err(self.hold(found, now));
            }
            if self.can_replace(&found, now) {
                return self.replace_too(found, local, now);
            }
            if !self.owns(&found.record, local)
                || found.record.is_expired(now)
                || found.seq < self.observed_seq
            {
                return Err(blocked());
            }
            // Confirmation explicitly supersedes held packets, never tombstones.
            // Revoke notification must still complete before the rebased packet.
            let notification = self.pending.iter().find_map(|p| p.revoke_nonce);
            let recipients = self
                .pending
                .iter()
                .find(|p| p.revoke_nonce == notification)
                .and_then(|p| p.recipients.clone());
            let old = self.clone();
            self.accepted = Some(found.clone());
            self.conflict = None;
            self.pending.clear();
            if let Err(error) = self.allocate(
                local,
                found.record,
                PacketOperation::Resolve,
                notification,
                now,
            ) {
                *self = old;
                return Err(error);
            }
            self.pending.last_mut().unwrap().recipients = recipients;
            return Ok(());
        }
        // The lookup found the accepted record itself: the network holds it.
        let mut holds_accepted = false;
        if let Some(found) = found {
            // Taken, it is the accepted record below.
            if let Some(taken) = self.take_shorter(&found, local, now) {
                taken?;
            }
            // It may still have a notice to send. Those who missed that learn of the revoke by the list.
            let exact = self
                .pending
                .iter()
                .position(|p| p.signed.hash == found.hash && p.status != PacketStatus::Held);
            if self.conflict.is_some() {
                return Err(self.hold(found, now));
            }
            if found.seq < self.observed_seq {
                return Err(self.hold(found, now));
            }
            if let Some(index) = exact {
                self.observed_seq = self.observed_seq.max(found.seq);
                self.accepted = Some(found);
                self.pending.remove(index);
                self.state = PublicationState::Observed;
            } else if self.accepted.as_ref().is_some_and(|a| a.hash == found.hash) {
                self.observed_seq = self.observed_seq.max(found.seq);
                holds_accepted = true;
            } else if self.is_renewal(&found, now) {
                self.observed_seq = found.seq;
                self.accepted = Some(found);
                self.pending.clear();
                self.state = PublicationState::Observed;
            } else if self.accepted.is_none()
                && self.pending.is_empty()
                && local.intent == PublishIntent::Replacement
            {
                self.observed_seq = self.observed_seq.max(found.seq);
                self.accepted = Some(found);
            } else if self.is_replaced(&found, now) {
                self.take_replaced(found, local, now)?;
            } else if self.renews_before_revoke(&found, now) {
                self.take_before_revoke(found, local, now)?;
            } else {
                return Err(self.hold(found, now));
            }
            // Each branch above leaves the found record as the accepted one.
            self.accepted.as_mut().unwrap().confirmed = true;
        } else if self.conflict.is_some() {
            #[cfg(any(test, all(feature = "test-hooks", debug_assertions)))]
            {
                use std::io::Write;
                let _ = writeln!(std::io::stderr().lock(), "own_publication hold lookup_present=false retained_before=true");
            }
            return Err(conflict());
        }

        if let Action::Revoke(target) = action {
            if self
                .tombstones
                .iter()
                .any(|t| t.target_installation == target)
            {
                return Ok(());
            }
            if self.tombstones.len() >= 256 || self.pending.len() >= 32 {
                return Err(full());
            }
            if !self.pending.is_empty() {
                return Err(conflict());
            }
            let base = self.confirmed_base()?;
            if !base.current(now)
                || base.record.is_expired(now)
                || !self.owns(&base.record, local)
                || base.record.devices.len() < 2
            {
                return Err(blocked());
            }
            let target = base
                .record
                .devices
                .iter()
                .find(|d| d.installation_id == target)
                .ok_or_else(blocked)?;
            let revoke = RevokeIntent::sign(&local.keys, self.generation, base.hash, target, now)?;
            let record = base.record.clone();
            let nonce = revoke.nonce;
            self.tombstones.push(revoke);
            if let Err(error) =
                self.allocate(local, record, PacketOperation::Revoke, Some(nonce), now)
            {
                self.tombstones.pop();
                return Err(error);
            }
            return Ok(());
        }
        if !self.pending.is_empty() {
            // The network refused my revoke, or it lists a device that another one of mine revoked since.
            // This lookup shows no list to ask the person about, so nobody but this device can go on.
            if matches!(self.pending.as_slice(), [p] if p.revoke_nonce.is_some() && p.status == PacketStatus::Held) {
                self.sign_revoke_again(local, now)?;
            }
            if self.pending.iter().any(|p| p.status == PacketStatus::Held) {
                return Err(conflict());
            }
            if self.pending.iter().any(|p| !p.signed.current(now)) {
                self.state = PublicationState::LocalBlocked;
                return Err(blocked());
            }
            if self.pending.iter().any(|p| p.signed.record.is_expired(now)) {
                // A completed lookup has reconciled the same base (or absence).
                // Renew only the already-approved exact membership, at a new seq.
                let old = self.clone();
                // Another device in the list may have changed it since.
                let drop_add = self.confirmed_base().is_err()
                    && self.accepted.as_ref().is_some_and(|a| a.record.devices.len() > 1);
                let pending = std::mem::take(&mut self.pending);
                if pending.iter().any(|p| p.operation == PacketOperation::Replacement) {
                    // Signed again above whatever happened meanwhile, the replacement would pass for
                    // newer than a list that the person was not asked about, such as the answer of
                    // another recovery. That one is a new question (`can_replace`). A lookup that found
                    // the base says nothing either: the base is as old as this packet, so expired.
                    self.accepted = None;
                }
                for intent in pending {
                    if intent.operation == PacketOperation::Add && drop_add {
                        // A new signature is a new add. The accepted list goes on below, and the
                        // person links the device again.
                        continue;
                    }
                    if let Err(error) = self.allocate(
                        local,
                        intent.signed.record,
                        intent.operation,
                        intent.revoke_nonce,
                        now,
                    ) {
                        *self = old;
                        return Err(error);
                    }
                    self.pending.last_mut().unwrap().recipients = intent.recipients;
                }
            }
            if !self.pending.is_empty() {
                self.state = PublicationState::Pending;
                return Ok(());
            }
        }
        let (record, operation) = if let Some(base) = &self.accepted {
            if self.owns(&base.record, local) {
                if !base.current(now) {
                    self.state = PublicationState::LocalBlocked;
                    return Err(blocked());
                }
                // Nothing to put. A record an unanswered lookup left blocked is observed
                // again once the network shows it holds it; that is no reason to renew.
                if !absent
                    && now < base.record.issued_at.saturating_add(RENEW_AFTER_SECONDS)
                    && (holds_accepted || self.state == PublicationState::Observed)
                {
                    self.state = PublicationState::Observed;
                    return Ok(());
                }
                (base.record.clone(), PacketOperation::Renew)
            } else if local.intent == PublishIntent::Replacement && self.allocated_seq == 0 {
                (self.first_record(local), PacketOperation::Replacement)
            } else {
                self.state = PublicationState::LocalBlocked;
                return Err(blocked());
            }
        } else {
            (
                self.first_record(local),
                if local.intent == PublishIntent::Replacement {
                    PacketOperation::Replacement
                } else {
                    PacketOperation::First
                },
            )
        };
        let result = self.allocate(local, record, operation, None, now);
        if result.is_err() {
            self.state = PublicationState::LocalBlocked;
        } else if operation == PacketOperation::Replacement {
            self.revoke_replaced(local, now)?;
        }
        result
    }
    fn first_record(&self, local: &LocalAccount) -> IdentityRecord {
        IdentityRecord {
            generation: self.generation,
            issued_at: 0,
            expires_at: 1,
            devices: vec![RecordDevice {
                installation_id: local.device.installation_id(),
                transport_public_key: local.device.transport_public_key(),
                kind: local.cert.kind,
            }],
        }
    }

    pub(crate) fn encode(&self) -> Vec<u8> {
        let mut e = Encoder::new(Vec::new());
        // The marks and `brings_back` came later. Without them the data is what an older version wrote.
        let brings_back = self.conflict.is_some() && self.brings_back;
        let fields = if brings_back {
            11
        } else if self.gone.is_empty() {
            9
        } else {
            10
        };
        e.array(fields)
            .unwrap()
            .u8(1)
            .unwrap()
            .bytes(&self.generation.0)
            .unwrap()
            .u8(self.state as u8)
            .unwrap()
            .u64(self.observed_seq)
            .unwrap()
            .u64(self.allocated_seq)
            .unwrap();
        for record in [&self.accepted, &self.conflict] {
            if let Some(record) = record {
                e.bytes(record.packet.as_bytes()).unwrap();
            } else {
                e.null().unwrap();
            }
        }
        e.array(self.tombstones.len() as u64).unwrap();
        for intent in &self.tombstones {
            e.bytes(&intent.to_bytes()).unwrap();
        }
        e.array(self.pending.len() as u64).unwrap();
        for intent in &self.pending {
            e.array(6)
                .unwrap()
                .bytes(intent.signed.packet.as_bytes())
                .unwrap();
            if let Some(hash) = intent.base_hash {
                e.bytes(&hash).unwrap();
            } else {
                e.null().unwrap();
            }
            e.u8(intent.operation as u8)
                .unwrap()
                .u8(intent.status as u8)
                .unwrap();
            if let Some(nonce) = intent.revoke_nonce {
                e.bytes(&nonce).unwrap();
            } else {
                e.null().unwrap();
            }
            if let Some(recipients) = &intent.recipients {
                e.array(recipients.len() as u64).unwrap();
                for (installation, transport) in recipients {
                    e.array(2)
                        .unwrap()
                        .bytes(&installation.0)
                        .unwrap()
                        .bytes(transport)
                        .unwrap();
                }
            } else {
                e.null().unwrap();
            }
        }
        if fields > 9 {
            e.array(self.gone.len() as u64).unwrap();
            for device in &self.gone {
                e.array(3).unwrap().bytes(&device.installation_id.0).unwrap();
                wire::put_kind(&mut e, device.kind);
                e.u64(device.at).unwrap();
            }
        }
        if brings_back {
            e.bool(true).unwrap();
        }
        e.into_writer()
    }
    pub(crate) fn decode(input: &[u8], peer: PeerId) -> Result<Self, CoreError> {
        if input.len() > 128 * 1024 {
            return Err(wire::invalid());
        }
        let mut d = Decoder::new(input);
        let fields = bounded_array(&mut d, 11)?;
        if fields < 9 || wire::uint(&mut d)? != 1 {
            return Err(wire::invalid());
        }
        let generation = Generation(wire::bytes(&mut d)?);
        let state = match wire::uint(&mut d)? {
            0 => PublicationState::LocalBlocked,
            1 => PublicationState::Pending,
            2 => PublicationState::Observed,
            3 => PublicationState::Conflict,
            _ => return Err(wire::invalid()),
        };
        let observed_seq = wire::uint(&mut d)?;
        let allocated_seq = wire::uint(&mut d)?;
        if observed_seq > i64::MAX as u64 || allocated_seq > i64::MAX as u64 {
            return Err(wire::invalid());
        }
        let mut read_record = || -> Result<Option<SignedRecord>, CoreError> {
            if d.datatype().map_err(|_| wire::invalid())? == Type::Null {
                d.null().map_err(|_| wire::invalid())?;
                Ok(None)
            } else {
                Ok(Some(SignedRecord::decode(
                    d.bytes().map_err(|_| wire::invalid())?,
                    peer,
                )?))
            }
        };
        let accepted = read_record()?;
        let conflict = read_record()?;
        if accepted
            .iter()
            .chain(conflict.iter())
            .any(|r| r.seq > observed_seq)
        {
            return Err(wire::invalid());
        }
        let count = bounded_array(&mut d, 256)?;
        let mut tombstones = Vec::with_capacity(count);
        for _ in 0..count {
            let intent = RevokeIntent::from_bytes(d.bytes().map_err(|_| wire::invalid())?)?;
            intent.verify(peer)?;
            if tombstones.iter().any(|t: &RevokeIntent| {
                t.target_installation == intent.target_installation || t.nonce == intent.nonce
            }) {
                return Err(wire::invalid());
            }
            tombstones.push(intent);
        }
        let count = bounded_array(&mut d, 32)?;
        let mut pending = Vec::with_capacity(count);
        for _ in 0..count {
            wire::array(&mut d, 6)?;
            let signed = SignedRecord::decode(d.bytes().map_err(|_| wire::invalid())?, peer)?;
            if signed.seq > allocated_seq
                || signed.record.generation != generation
                || pending
                    .iter()
                    .any(|p: &PacketIntent| p.signed.seq == signed.seq)
            {
                return Err(wire::invalid());
            }
            let base_hash = optional_bytes(&mut d)?;
            let operation = match wire::uint(&mut d)? {
                0 => PacketOperation::First,
                1 => PacketOperation::Replacement,
                2 => PacketOperation::Renew,
                3 => PacketOperation::Revoke,
                4 => PacketOperation::Resolve,
                5 => PacketOperation::Add,
                _ => return Err(wire::invalid()),
            };
            let status = match wire::uint(&mut d)? {
                0 => PacketStatus::Ready,
                1 => PacketStatus::AwaitingNotification,
                2 => PacketStatus::Held,
                _ => return Err(wire::invalid()),
            };
            let revoke_nonce = optional_bytes(&mut d)?;
            if revoke_nonce.is_some_and(|nonce| !tombstones.iter().any(|t| t.nonce == nonce))
                || (status == PacketStatus::AwaitingNotification && revoke_nonce.is_none())
            {
                return Err(wire::invalid());
            }
            let recipients = if d.datatype().map_err(|_| wire::invalid())? == Type::Null {
                d.null().map_err(|_| wire::invalid())?;
                None
            } else {
                let count = bounded_array(&mut d, 4)?;
                let target = tombstones
                    .iter()
                    .find(|t| Some(t.nonce) == revoke_nonce)
                    .ok_or_else(wire::invalid)?;
                let mut recipients: Vec<Recipient> = Vec::with_capacity(count);
                for _ in 0..count {
                    wire::array(&mut d, 2)?;
                    let recipient = (InstallationId(wire::bytes(&mut d)?), wire::bytes(&mut d)?);
                    if recipient.0 == target.target_installation
                        || recipient.1 == target.target_transport
                        || recipients.last().is_some_and(|last| *last >= recipient)
                        || recipients
                            .iter()
                            .any(|r| r.0 == recipient.0 || r.1 == recipient.1)
                    {
                        return Err(wire::invalid());
                    }
                    recipients.push(recipient);
                }
                Some(recipients)
            };
            pending.push(PacketIntent {
                signed,
                base_hash,
                operation,
                status,
                revoke_nonce,
                recipients,
            });
        }
        let mut gone: Vec<GoneDevice> = vec![];
        if fields > 9 {
            for _ in 0..bounded_array(&mut d, MAX_GONE as u64)? {
                wire::array(&mut d, 3)?;
                let device = GoneDevice {
                    installation_id: InstallationId(wire::bytes(&mut d)?),
                    kind: wire::kind(&mut d)?,
                    at: wire::uint(&mut d)?,
                };
                if gone.iter().any(|g| g.installation_id == device.installation_id) {
                    return Err(wire::invalid());
                }
                gone.push(device);
            }
        }
        let brings_back = fields > 10 && d.bool().map_err(|_| wire::invalid())?;
        let result = Self {
            generation,
            accepted,
            conflict,
            observed_seq,
            allocated_seq,
            tombstones,
            pending,
            state,
            gone,
            brings_back,
        };
        wire::canonical(input, &result.encode())?;
        Ok(result)
    }
}
fn bounded_array(d: &mut Decoder<'_>, max: u64) -> Result<usize, CoreError> {
    let count = d
        .array()
        .map_err(|_| wire::invalid())?
        .ok_or_else(wire::invalid)?;
    if count > max {
        return Err(wire::invalid());
    }
    Ok(count as usize)
}
fn optional_bytes<const N: usize>(d: &mut Decoder<'_>) -> Result<Option<[u8; N]>, CoreError> {
    if d.datatype().map_err(|_| wire::invalid())? == Type::Null {
        d.null().map_err(|_| wire::invalid())?;
        Ok(None)
    } else {
        Ok(Some(wire::bytes(d)?))
    }
}
/// The one "same authority" rule for two signed packets of one account (Rulings R28, R30,
/// R35): the same generation, and `found` lists exactly `base`'s devices less those revoked in
/// `tombstones` (pass none for another account). Seq, issue and expiry times may differ; what
/// a different seq means is for the caller.
pub(crate) fn same_shape(found: &SignedRecord, base: &SignedRecord, tombstones: &[RevokeIntent]) -> bool {
    found.record.generation == base.record.generation
        && found.record.devices
            == base
                .record
                .devices
                .iter()
                .filter(|d| {
                    !tombstones.iter().any(|t| {
                        t.target_installation == d.installation_id
                            || t.target_transport == d.transport_public_key
                    })
                })
                .cloned()
                .collect::<Vec<_>>()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::account::storage::ownership::child;
    use crate::account::{Secret32, derive_account, recovery};
    fn local() -> LocalAccount {
        recovery::local_account(
            derive_account(&Secret32::from([1; 32])).unwrap(),
            PublishIntent::LocalCreate,
            1,
        )
        .unwrap()
    }

    const OWN_CHILD: &str = "CHAT_CORE_OWN_PUBLICATION_FIXTURE";
    const OWN_TEST: &str = "account::publication::tests::own_publication_diagnostic_preserves_reconcile_outcomes";

    // Missing hold diagnostics, using pre-reconcile rather than hold-entry
    // sequence facts, or changing reconciliation outcomes must fail this test.
    #[test]
    fn own_publication_diagnostic_preserves_reconcile_outcomes() {
        if let Ok(case) = std::env::var(OWN_CHILD) {
            const SEQ: u64 = 1_000_000_000;
            let mut local = local();
            local.device = super::super::derive_device(Secret32::from([7; 32])).unwrap();
            local.cert = super::super::sign_cert(&local.keys, &local.device, super::super::DeviceKind::Desktop, 1000).unwrap();
            let mut records = local.records.clone();
            records.generation = Generation([1; 16]);
            let mut record = records.first_record(&local);
            record.issued_at = 1000;
            record.expires_at = 1600;
            let signed = |record: &IdentityRecord, seq| {
                SignedRecord::new(record_packet(&local.keys, record, seq).unwrap(), local.keys.peer_id()).unwrap()
            };
            let accepted = signed(&record, SEQ);
            records.accepted = Some(accepted.clone());
            records.observed_seq = SEQ;
            records.allocated_seq = SEQ;
            records.state = PublicationState::Observed;
            let mut found = accepted.clone();
            match case.as_str() {
                "accepted" | "retained" | "retained_absent" => {}
                "retained_stale" | "retained_changed_generation" | "retained_changed_devices" => {
                    let mut retained_record = record.clone();
                    retained_record.expires_at = 1602;
                    if case == "retained_changed_generation" { retained_record.generation = Generation([2; 16]); }
                    if case == "retained_changed_devices" { retained_record.devices[0].kind = super::super::DeviceKind::Mobile; }
                    records.conflict = Some(signed(&retained_record, SEQ - 1));
                    records.state = PublicationState::Conflict;
                }
                "accepted_expired" | "accepted_future" | "accepted_other_generation" => {
                    let mut accepted_record = record.clone();
                    match case.as_str() {
                        "accepted_expired" => { accepted_record.issued_at = 400; accepted_record.expires_at = 1000; }
                        "accepted_future" => { accepted_record.issued_at = 1600; accepted_record.expires_at = 2200; }
                        "accepted_other_generation" => accepted_record.generation = Generation([2; 16]),
                        _ => unreachable!(),
                    }
                    records.accepted = Some(signed(&accepted_record, SEQ));
                    found = signed(&record, SEQ - 1);
                }
                "stale" => found = signed(&record, SEQ - 1),
                "later_unknown" => {
                    record.generation = Generation([2; 16]);
                    record.devices[0].transport_public_key = [8; 32];
                    found = signed(&record, SEQ + 1);
                }
                "pending_held" | "pending_ready" | "retained_pending_ready" => {
                    record.expires_at = 1601;
                    found = signed(&record, SEQ + 1);
                    records.pending.push(PacketIntent {
                        signed: found.clone(),
                        base_hash: Some(accepted.hash),
                        operation: PacketOperation::Renew,
                        status: if case == "pending_held" { PacketStatus::Held } else { PacketStatus::Ready },
                        revoke_nonce: None,
                        recipients: None,
                    });
                    records.allocated_seq = SEQ + 1;
                    records.state = PublicationState::Pending;
                }
                "future" => {
                    record.issued_at = 1600;
                    record.expires_at = 2200;
                    found = signed(&record, SEQ + 600_000_000);
                }
                "unaccepted" => {
                    records.accepted = None;
                    records.observed_seq = 0;
                    records.allocated_seq = 0;
                    records.state = PublicationState::LocalBlocked;
                }
                "expired" => {
                    record.issued_at = 400;
                    record.expires_at = 1000;
                    found = signed(&record, SEQ - 1);
                }
                _ => panic!("unknown own-publication child fixture"),
            }
            if matches!(case.as_str(), "retained" | "retained_absent" | "retained_pending_ready") {
                record.expires_at = 1602;
                records.conflict = Some(signed(&record, SEQ + 2));
                records.observed_seq = SEQ + 2;
                records.state = PublicationState::Conflict;
            }
            let mut expected = records.clone();
            match case.as_str() {
                "accepted" | "retained_absent" => {}
                "pending_ready" => {
                    expected.accepted = Some(found.clone());
                    expected.observed_seq = SEQ + 1;
                    expected.pending.clear();
                    expected.state = PublicationState::Observed;
                }
                "retained" | "retained_pending_ready" => {
                    for intent in &mut expected.pending { intent.status = PacketStatus::Held; }
                }
                _ => {
                    expected.conflict = Some(found.clone());
                    expected.state = PublicationState::Conflict;
                    expected.observed_seq = match case.as_str() {
                        "later_unknown" | "pending_held" => SEQ + 1,
                        "future" => SEQ + 600_000_000,
                        _ => SEQ,
                    };
                }
            }
            if std::env::var_os("CHAT_CORE_OWN_PUBLICATION_CLOSED_STDERR").is_some() {
                use std::io::Read;
                std::io::stdin().read_exact(&mut [0]).unwrap();
            }
            let lookup = if case == "retained_absent" { Lookup::CompletedAbsent } else { Lookup::Found(found.packet) };
            let result = records.reconcile(lookup, &local, 1000, Action::Refresh);
            if matches!(case.as_str(), "accepted" | "pending_ready") {
                result.unwrap();
            } else {
                let error = result.unwrap_err();
                if case == "future" {
                    assert_eq!(error.code, ErrorCode::AccountRestricted);
                    assert_eq!(error.detail, "Account publication requires a valid clock and current membership");
                } else {
                    assert_eq!(error.code, ErrorCode::RecordConflict);
                    assert_eq!(error.detail, "Device list changed; confirm the current list");
                }
            }
            assert_eq!(records.encode(), expected.encode(), "reconcile changed the original outcome for {case}");
            assert_eq!(RecordState::decode(&records.encode(), local.keys.peer_id()).unwrap().encode(), expected.encode());
            return;
        }

        let cases = [
            ("accepted", ""),
            ("stale", "retained_before=false accepted_present=true accepted_hash_equal=false seq_vs_observed_at_hold=Less seq_vs_allocated_at_hold=Less generation_equal=true devices_equal_to_accepted=true pending_hash_match=false pending_ready_hash_match=false time_valid=true expired=false"),
            ("later_unknown", "retained_before=false accepted_present=true accepted_hash_equal=false seq_vs_observed_at_hold=Greater seq_vs_allocated_at_hold=Greater generation_equal=false devices_equal_to_accepted=false pending_hash_match=false pending_ready_hash_match=false time_valid=true expired=false"),
            ("retained", "retained_before=true accepted_present=true accepted_hash_equal=true seq_vs_observed_at_hold=Less seq_vs_allocated_at_hold=Equal generation_equal=true devices_equal_to_accepted=true pending_hash_match=false pending_ready_hash_match=false time_valid=true expired=false"),
            ("retained_stale", "retained_before=true accepted_present=true accepted_hash_equal=true seq_vs_observed_at_hold=Equal seq_vs_allocated_at_hold=Equal generation_equal=true devices_equal_to_accepted=true pending_hash_match=false pending_ready_hash_match=false time_valid=true expired=false"),
            ("retained_changed_generation", "retained_before=true accepted_present=true accepted_hash_equal=true seq_vs_observed_at_hold=Equal seq_vs_allocated_at_hold=Equal generation_equal=true devices_equal_to_accepted=true pending_hash_match=false pending_ready_hash_match=false time_valid=true expired=false"),
            ("retained_changed_devices", "retained_before=true accepted_present=true accepted_hash_equal=true seq_vs_observed_at_hold=Equal seq_vs_allocated_at_hold=Equal generation_equal=true devices_equal_to_accepted=true pending_hash_match=false pending_ready_hash_match=false time_valid=true expired=false"),
            ("pending_held", "retained_before=false accepted_present=true accepted_hash_equal=false seq_vs_observed_at_hold=Greater seq_vs_allocated_at_hold=Equal generation_equal=true devices_equal_to_accepted=true pending_hash_match=true pending_ready_hash_match=false time_valid=true expired=false"),
            ("pending_ready", ""),
            ("retained_pending_ready", "retained_before=true accepted_present=true accepted_hash_equal=false seq_vs_observed_at_hold=Less seq_vs_allocated_at_hold=Equal generation_equal=true devices_equal_to_accepted=true pending_hash_match=true pending_ready_hash_match=true time_valid=true expired=false"),
            ("future", "retained_before=false accepted_present=true accepted_hash_equal=false seq_vs_observed_at_hold=Equal seq_vs_allocated_at_hold=Greater generation_equal=true devices_equal_to_accepted=true pending_hash_match=false pending_ready_hash_match=false time_valid=false expired=false"),
            ("unaccepted", "retained_before=false accepted_present=false accepted_hash_equal=false seq_vs_observed_at_hold=Greater seq_vs_allocated_at_hold=Greater generation_equal=true devices_equal_to_accepted=false pending_hash_match=false pending_ready_hash_match=false time_valid=true expired=false"),
            ("expired", "retained_before=false accepted_present=true accepted_hash_equal=false seq_vs_observed_at_hold=Less seq_vs_allocated_at_hold=Less generation_equal=true devices_equal_to_accepted=true pending_hash_match=false pending_ready_hash_match=false time_valid=true expired=true"),
            ("accepted_expired", "retained_before=false accepted_present=true accepted_hash_equal=false seq_vs_observed_at_hold=Less seq_vs_allocated_at_hold=Less generation_equal=true devices_equal_to_accepted=true pending_hash_match=false pending_ready_hash_match=false time_valid=true expired=false"),
            ("accepted_future", "retained_before=false accepted_present=true accepted_hash_equal=false seq_vs_observed_at_hold=Less seq_vs_allocated_at_hold=Less generation_equal=true devices_equal_to_accepted=true pending_hash_match=false pending_ready_hash_match=false time_valid=true expired=false"),
            ("accepted_other_generation", "retained_before=false accepted_present=true accepted_hash_equal=false seq_vs_observed_at_hold=Less seq_vs_allocated_at_hold=Less generation_equal=true devices_equal_to_accepted=true pending_hash_match=false pending_ready_hash_match=false time_valid=true expired=false"),
            ("retained_absent", "lookup_present=false retained_before=true"),
        ];
        for (case, facts) in cases {
            let output = child::output(std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", OWN_TEST, "--nocapture"])
                .env(OWN_CHILD, case));
            assert!(output.status.success(), "child {case} failed: {}", String::from_utf8_lossy(&output.stderr));
            let stderr = String::from_utf8(output.stderr).unwrap().replace("\r\n", "\n");
            let context = match case {
                "accepted" | "pending_ready" | "retained_absent" => "",
                "stale" | "later_unknown" | "expired" => "accepted_meets_observed_floor=true accepted_meets_allocated_floor=true retained_older_than_accepted=false retained_membership_equal_accepted=false accepted_current_unexpired=true accepted_generation_equal_local=true pending_empty=true",
                "retained" => "accepted_meets_observed_floor=false accepted_meets_allocated_floor=true retained_older_than_accepted=false retained_membership_equal_accepted=true accepted_current_unexpired=true accepted_generation_equal_local=true pending_empty=true",
                "retained_stale" => "accepted_meets_observed_floor=true accepted_meets_allocated_floor=true retained_older_than_accepted=true retained_membership_equal_accepted=true accepted_current_unexpired=true accepted_generation_equal_local=true pending_empty=true",
                "retained_changed_generation" | "retained_changed_devices" => "accepted_meets_observed_floor=true accepted_meets_allocated_floor=true retained_older_than_accepted=true retained_membership_equal_accepted=false accepted_current_unexpired=true accepted_generation_equal_local=true pending_empty=true",
                "pending_held" => "accepted_meets_observed_floor=true accepted_meets_allocated_floor=false retained_older_than_accepted=false retained_membership_equal_accepted=false accepted_current_unexpired=true accepted_generation_equal_local=true pending_empty=false",
                "retained_pending_ready" => "accepted_meets_observed_floor=false accepted_meets_allocated_floor=false retained_older_than_accepted=false retained_membership_equal_accepted=true accepted_current_unexpired=true accepted_generation_equal_local=true pending_empty=false",
                "future" => "accepted_meets_observed_floor=false accepted_meets_allocated_floor=true retained_older_than_accepted=false retained_membership_equal_accepted=false accepted_current_unexpired=true accepted_generation_equal_local=true pending_empty=true",
                "unaccepted" => "accepted_meets_observed_floor=false accepted_meets_allocated_floor=false retained_older_than_accepted=false retained_membership_equal_accepted=false accepted_current_unexpired=false accepted_generation_equal_local=false pending_empty=true",
                "accepted_expired" | "accepted_future" => "accepted_meets_observed_floor=true accepted_meets_allocated_floor=true retained_older_than_accepted=false retained_membership_equal_accepted=false accepted_current_unexpired=false accepted_generation_equal_local=true pending_empty=true",
                "accepted_other_generation" => "accepted_meets_observed_floor=true accepted_meets_allocated_floor=true retained_older_than_accepted=false retained_membership_equal_accepted=false accepted_current_unexpired=true accepted_generation_equal_local=false pending_empty=true",
                _ => unreachable!(),
            };
            let mut expected = if facts.is_empty() { String::new() } else { format!("own_publication hold {facts}\n") };
            if !context.is_empty() { expected.push_str(&format!("own_publication retained_context {context}\n")); }
            // Exact whitelist admits no private fixture data, record/packet,
            // identifiers, raw sequence/time values, or arbitrary error text.
            assert_eq!(stderr, expected, "own-publication diagnostic for {case}");
        }
    }

    #[test]
    fn own_publication_diagnostic_ignores_closed_stderr() {
        use std::io::Write;
        use std::process::Stdio;
        let _spawning = child::spawning();
        let mut child = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", OWN_TEST, "--nocapture"])
            .env(OWN_CHILD, "stale")
            .env("CHAT_CORE_OWN_PUBLICATION_CLOSED_STDERR", "true")
            .stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped())
            .spawn().unwrap();
        drop(child.stderr.take().unwrap());
        child.stdin.take().unwrap().write_all(&[1]).unwrap();
        let output = child.wait_with_output().unwrap();
        assert!(output.status.success(), "closed stderr changed reconcile outcome: {}", String::from_utf8_lossy(&output.stdout));
    }
    #[test]
    fn durable_notification_recipients_are_bounded_canonical_and_survive_renew_rebase() {
        let local = local();
        let mut records = local.records.clone();
        let mut base = records.first_record(&local);
        let target = RecordDevice {
            installation_id: InstallationId([4; 32]),
            transport_public_key: [5; 32],
            kind: local.cert.kind,
        };
        base.devices.push(target.clone());
        base.devices.sort_by_key(|d| d.installation_id);
        base.issued_at = 1000;
        base.expires_at = 2000;
        let packet = record_packet(&local.keys, &base, 1_000_000_000).unwrap();
        records.accepted = Some(SignedRecord::new(packet.clone(), local.keys.peer_id()).unwrap());
        records.observed_seq = 1_000_000_000;
        records
            .reconcile(
                Lookup::Found(packet),
                &local,
                1000,
                Action::Revoke(target.installation_id),
            )
            .unwrap();
        let expected = vec![(InstallationId([8; 32]), [9; 32])];
        for recipients in [None, Some(vec![]), Some(expected.clone())] {
            records.pending[0].recipients = recipients.clone();
            let restored = RecordState::decode(&records.encode(), local.keys.peer_id()).unwrap();
            assert_eq!(restored.pending[0].recipients, recipients);
        }
        for invalid in [
            vec![expected[0], expected[0]],
            vec![(InstallationId([10; 32]), [11; 32]), expected[0]],
            vec![(target.installation_id, target.transport_public_key)],
            (10..15)
                .map(|i| (InstallationId([i; 32]), [i; 32]))
                .collect(),
        ] {
            let mut invalid_state = records.clone();
            invalid_state.pending[0].recipients = Some(invalid);
            assert!(RecordState::decode(&invalid_state.encode(), local.keys.peer_id()).is_err());
        }
        let expiry = records.pending[0].signed.record.expires_at;
        records
            .reconcile(Lookup::CompletedAbsent, &local, expiry, Action::Refresh)
            .unwrap();
        assert_eq!(records.pending[0].recipients, Some(expected.clone()));
        // So does the base renewed by a device that does not know of the revoke, above my packet or below.
        base.issued_at = expiry;
        base.expires_at = expiry + 600;
        for (above, held) in [(false, false), (true, false), (false, true), (true, true)] {
            let mut records = records.clone();
            let mine = records.pending[0].signed.clone();
            let seq = if above { mine.seq + 1 } else { mine.seq - 1 };
            let renewal = record_packet(&local.keys, &base, seq).unwrap();
            if held {
                // As an app from before 2027-01-01 saved it.
                records.hold(SignedRecord::new(renewal.clone(), local.keys.peer_id()).unwrap(), expiry);
                records = RecordState::decode(&records.encode(), local.keys.peer_id()).unwrap();
                records.drop_old_conflict(&local, expiry).unwrap();
            } else {
                records.reconcile(Lookup::Found(renewal.clone()), &local, expiry, Action::Refresh).unwrap();
            }
            assert!(records.conflict.is_none() && records.pending.len() == 1);
            assert_eq!(records.accepted.as_ref().unwrap().hash, record_hash(&renewal));
            let next = &records.pending[0];
            assert!(next.signed.seq > seq && next.signed.record.devices == mine.record.devices);
            assert_eq!(next.signed.hash == mine.hash, !above);
            assert!(next.status == PacketStatus::AwaitingNotification && next.recipients == Some(expected.clone()));
        }
        // Explicit resolution retains the required receipts even though the
        // changed authority can prevent them from being fulfilled automatically.
        // Another device in the list is news, which only the person can judge.
        base.devices.push(RecordDevice {
            installation_id: InstallationId([12; 32]),
            transport_public_key: [13; 32],
            kind: local.cert.kind,
        });
        base.devices.sort_by_key(|d| d.installation_id);
        let conflict = record_packet(&local.keys, &base, (expiry + 1) * 1_000_000).unwrap();
        let hash = record_hash(&conflict);
        assert!(
            records
                .reconcile(
                    Lookup::Found(conflict.clone()),
                    &local,
                    expiry,
                    Action::Refresh
                )
                .is_err()
        );
        records
            .reconcile(
                Lookup::Found(conflict),
                &local,
                expiry,
                Action::Confirm(hash),
            )
            .unwrap();
        assert_eq!(records.pending[0].recipients, Some(expected));
        assert!(RecordState::decode(&records.encode(), local.keys.peer_id()).is_ok());
    }
    /// However a revoke came to be held: unless a lookup shows another list, which is a question, the next
    /// one signs it again above everything seen.
    #[test]
    fn a_held_revoke_is_signed_again_or_becomes_a_question() {
        let local = local();
        let peer = local.keys.peer_id();
        let device = |n: u8| RecordDevice {
            installation_id: InstallationId([n; 32]),
            transport_public_key: [n + 100; 32],
            kind: local.cert.kind,
        };
        let (phone, tablet) = (device(4), device(5));
        let mut base = local.records.first_record(&local);
        base.devices.extend([phone.clone(), tablet.clone()]);
        base.devices.sort_by_key(|d| d.installation_id);
        (base.issued_at, base.expires_at) = (1000, 9000);
        let list = |record: &IdentityRecord, seq| record_packet(&local.keys, record, seq).unwrap();
        let old = list(&base, 1_000_000_000);
        let mut records = local.records.clone();
        records.accepted = Some(SignedRecord::new(old.clone(), peer).unwrap());
        records.observed_seq = 1_000_000_000;
        let revoke = Action::Revoke(phone.installation_id);
        records.reconcile(Lookup::Found(old.clone()), &local, 1000, revoke).unwrap();
        records.pending[0].recipients = Some(vec![(tablet.installation_id, tablet.transport_public_key)]);
        let first = records.pending[0].signed.seq;

        // As the actor does when the network refuses a put.
        let refuse = |records: &mut RecordState| {
            records.pending[0].status = PacketStatus::Held;
            records.state = PublicationState::Conflict;
            assert!(!records.drop_refused_renewals());
        };
        let above = list(&base, first + 9_000_000);
        let below = list(&base, first + 9_000_001);
        let looks = [Lookup::CompletedAbsent, Lookup::Found(above), Lookup::Found(below), Lookup::Found(old)];
        // The last one is older than the accepted list by then. The actor makes an absence of that.
        let mut now = 1001;
        for (n, look) in looks.into_iter().enumerate() {
            let look = if n == 3 { Lookup::CompletedAbsent } else { look };
            // Refused twice, with a restart in between.
            for _ in 0..2 {
                refuse(&mut records);
                let before = records.pending[0].clone();
                records = RecordState::decode(&records.encode(), peer).unwrap();
                now += 1;
                records.drop_old_conflict(&local, now).unwrap();
                records.reconcile(look.clone(), &local, now, Action::Refresh).unwrap();
                let next = &records.pending[0];
                assert!(records.conflict.is_none() && records.state == PublicationState::Pending, "{n}");
                assert!(next.status == PacketStatus::AwaitingNotification && next.recipients == before.recipients);
                assert!(next.signed.seq > before.signed.seq.max(records.observed_seq), "{n}");
                assert!(next.signed.record.devices == before.signed.record.devices);
            }
        }

        // The tablet is revoked by another device of mine. The packet that lists it is held.
        let hash = records.accepted.as_ref().unwrap().hash;
        let mut both = records.clone();
        both.tombstones.push(RevokeIntent::sign(&local.keys, both.generation, hash, &tablet, now).unwrap());
        both.restrict_pending(&local);
        assert!(both.pending[0].status == PacketStatus::Held);
        both.reconcile(Lookup::CompletedAbsent, &local, now, Action::Refresh).unwrap();
        let devices = &both.pending[0].signed.record.devices;
        assert!(devices.len() == 1 && devices[0].installation_id == local.device.installation_id());

        // No room for a higher number now: nothing is lost, and the next look goes on.
        refuse(&mut records);
        let mut full = records.clone();
        full.observed_seq = (now + 300) * 1_000_000;
        let before = full.encode();
        assert!(full.reconcile(Lookup::CompletedAbsent, &local, now, Action::Refresh).is_err());
        assert!(full.encode() == before);
        full.reconcile(Lookup::CompletedAbsent, &local, now + 1, Action::Refresh).unwrap();

        // A list with another device is for the person.
        base.devices.push(device(6));
        base.devices.sort_by_key(|d| d.installation_id);
        let other = list(&base, records.pending[0].signed.seq + 1);
        assert!(records.reconcile(Lookup::Found(other.clone()), &local, now, Action::Refresh).is_err());
        assert!(records.conflict.as_ref().unwrap().hash == record_hash(&other));
        assert!(records.pending[0].status == PacketStatus::Held);
    }
    #[test]
    fn received_tombstone_holds_exact_packet_without_losing_receipt_obligation() {
        let local = local();
        let mut records = local.records.clone();
        let mut base = records.first_record(&local);
        let target = RecordDevice {
            installation_id: InstallationId([4; 32]),
            transport_public_key: [5; 32],
            kind: local.cert.kind,
        };
        let removed = RecordDevice {
            installation_id: InstallationId([8; 32]),
            transport_public_key: [9; 32],
            kind: local.cert.kind,
        };
        base.devices.extend([target.clone(), removed.clone()]);
        base.devices.sort_by_key(|d| d.installation_id);
        base.issued_at = 1000;
        base.expires_at = 2000;
        let packet = record_packet(&local.keys, &base, 1_000_000_000).unwrap();
        records.accepted = Some(SignedRecord::new(packet.clone(), local.keys.peer_id()).unwrap());
        records.observed_seq = 1_000_000_000;
        records
            .reconcile(
                Lookup::Found(packet.clone()),
                &local,
                1000,
                Action::Revoke(target.installation_id),
            )
            .unwrap();
        records.pending[0].recipients = Some(vec![(
            removed.installation_id,
            removed.transport_public_key,
        )]);
        let before = records.pending[0].clone();
        records.tombstones.push(
            RevokeIntent::sign(
                &local.keys,
                records.generation,
                record_hash(&packet),
                &removed,
                1000,
            )
            .unwrap(),
        );
        records.restrict_pending(&local);
        assert!(records.pending[0].status == PacketStatus::Held);
        let restored = RecordState::decode(&records.encode(), local.keys.peer_id()).unwrap();
        assert_eq!(
            restored.pending[0].signed.packet.as_bytes(),
            before.signed.packet.as_bytes()
        );
        assert_eq!(restored.pending[0].signed.seq, before.signed.seq);
        assert_eq!(restored.pending[0].recipients, before.recipients);
        assert_eq!(restored.pending[0].revoke_nonce, before.revoke_nonce);
        assert_eq!(restored.view().pending_notifications.len(), 1);
    }
    #[test]
    fn future_competitor_preserves_tombstone_and_holds_notification_in_snapshot() {
        let local = local();
        let mut records = local.records.clone();
        let mut base = records.first_record(&local);
        let target = RecordDevice {
            installation_id: InstallationId([4; 32]),
            transport_public_key: [5; 32],
            kind: local.cert.kind,
        };
        base.devices.push(target.clone());
        base.devices.sort_by_key(|device| device.installation_id);
        base.issued_at = 1000;
        base.expires_at = 2000;
        let packet = record_packet(&local.keys, &base, 1_000_000_000).unwrap();
        records.accepted = Some(SignedRecord::new(packet.clone(), local.keys.peer_id()).unwrap());
        records.observed_seq = 1_000_000_000;
        records.state = PublicationState::Observed;
        records
            .reconcile(
                Lookup::Found(packet),
                &local,
                1000,
                Action::Revoke(target.installation_id),
            )
            .unwrap();
        let tombstones = records.tombstones.clone();
        let allocated = records.allocated_seq;
        base.generation = Generation([9; 16]);
        base.issued_at = 1600;
        let future = record_packet(&local.keys, &base, 1_600_000_000).unwrap();
        assert_eq!(
            records
                .reconcile(Lookup::Found(future), &local, 1000, Action::Refresh)
                .unwrap_err()
                .code,
            ErrorCode::AccountRestricted
        );
        let mut restored = RecordState::decode(&records.encode(), local.keys.peer_id()).unwrap();
        assert!(
            restored
                .pending
                .iter()
                .all(|intent| intent.status == PacketStatus::Held)
        );
        assert_eq!(restored.tombstones, tombstones);
        assert_eq!(restored.view().pending_notifications, tombstones);
        assert_eq!(
            restored
                .reconcile(Lookup::CompletedAbsent, &local, 1600, Action::Refresh)
                .unwrap_err()
                .code,
            ErrorCode::RecordConflict
        );
        assert_eq!(restored.allocated_seq, allocated);
        assert_eq!(restored.tombstones, tombstones);
    }
    /// Another device's renewal shown at authentication, while a packet of mine waits: my own
    /// renewal is dropped for it, and a change to the list is not (it stays, and a lookup that
    /// finds the renewal holds it as before).
    #[test]
    fn a_waiting_renewal_yields_to_another_renewal_and_a_waiting_change_does_not() {
        let local = local();
        let mut records = local.records.clone();
        let mut record = records.first_record(&local);
        record.issued_at = 1000;
        record.expires_at = 2000;
        let signed = |record: &IdentityRecord, seq| {
            SignedRecord::new(record_packet(&local.keys, record, seq).unwrap(), local.keys.peer_id()).unwrap()
        };
        records.accepted = Some(signed(&record, 1_000_000_000));
        records.observed_seq = 1_000_000_000;
        records.allocated_seq = 1_000_000_000;
        records.state = PublicationState::Observed;
        let mut other = record.clone();
        other.issued_at = 1002;
        other.expires_at = 2002;
        let renewal = signed(&other, 1_002_000_000);

        let mut renewing = records.clone();
        renewing
            .allocate(&local, record.clone(), PacketOperation::Renew, None, 1001)
            .unwrap();
        assert!(renewing.accept_own(&renewal, 1003));
        assert!(renewing.pending.is_empty());
        assert_eq!(renewing.state, PublicationState::Observed);
        assert_eq!(renewing.accepted.as_ref().unwrap().hash, renewal.hash);

        let mut changing = records.clone();
        changing
            .allocate(&local, record, PacketOperation::Add, None, 1001)
            .unwrap();
        let before = changing.encode();
        assert!(!changing.accept_own(&renewal, 1003));
        assert_eq!(changing.encode(), before);
        assert_eq!(
            changing
                .reconcile(Lookup::Found(renewal.packet.clone()), &local, 1003, Action::Refresh)
                .unwrap_err()
                .code,
            ErrorCode::RecordConflict
        );
        assert_eq!(changing.pending.len(), 1);
    }
    /// My own change, shown back, is accepted and still waits for its put. It changes nothing more, so
    /// another device's renewal of it takes its place, shown or found.
    #[test]
    fn a_change_that_was_shown_back_waits_until_a_lookup_finds_it_or_a_renewal_of_it() {
        let local = local();
        let mut records = local.records.clone();
        let mut record = records.first_record(&local);
        record.issued_at = 1000;
        record.expires_at = 2000;
        let signed = |record: &IdentityRecord, seq| {
            SignedRecord::new(record_packet(&local.keys, record, seq).unwrap(), local.keys.peer_id()).unwrap()
        };
        records.accepted = Some(signed(&record, 1_000_000_000));
        records.observed_seq = 1_000_000_000;
        records.allocated_seq = 1_000_000_000;
        records.allocate(&local, record, PacketOperation::Add, None, 1001).unwrap();
        let mine = records.pending[0].signed.clone();
        assert!(records.accept_own(&mine, 1003));
        assert!(records.accepted.as_ref().unwrap().hash == mine.hash && records.confirmed_base().is_err());
        assert_eq!((records.pending.len(), records.state), (1, PublicationState::Pending));
        let restored = RecordState::decode(&records.encode(), local.keys.peer_id()).unwrap();
        assert!(restored.encode() == records.encode());

        let mut other = mine.record.clone();
        (other.issued_at, other.expires_at) = (1002, 2002);
        let renewal = signed(&other, mine.seq + 1);
        for (case, found) in [("mine", &mine), ("renewal", &renewal), ("renewal shown", &renewal)] {
            let mut records = records.clone();
            if case == "renewal shown" {
                assert!(records.accept_own(found, 1003));
            } else {
                let found = Lookup::Found(found.packet.clone());
                records.reconcile(found, &local, 1003, Action::Refresh).unwrap();
            }
            assert!(records.accepted.as_ref().unwrap().hash == found.hash, "{case}");
            assert_eq!((records.pending.len(), records.state), (0, PublicationState::Observed), "{case}");
        }
        // The network has it although the notice is still out: the packet has nothing left to do.
        let mut noticed = records.clone();
        noticed.pending[0].status = PacketStatus::AwaitingNotification;
        let found = Lookup::Found(mine.packet.clone());
        noticed.reconcile(found, &local, 1003, Action::Refresh).unwrap();
        assert_eq!((noticed.pending.len(), noticed.state), (0, PublicationState::Observed));
        // The network refuses it: another device put a newer one.
        records.pending[0].status = PacketStatus::Held;
        records.state = PublicationState::Conflict;
        assert!(records.drop_refused_renewals());
        assert!(records.pending.is_empty());
    }
    /// A renewal of mine the network refused (held, in Conflict, no signed record behind it)
    /// yields to another device's renewal shown at authentication, as it does to one a lookup
    /// finds. A refused change to the list does not.
    #[test]
    fn a_refused_renewal_yields_to_a_renewal_shown_at_authentication() {
        let local = local();
        let mut records = local.records.clone();
        let mut record = records.first_record(&local);
        record.issued_at = 1000;
        record.expires_at = 2000;
        let signed = |record: &IdentityRecord, seq| {
            SignedRecord::new(record_packet(&local.keys, record, seq).unwrap(), local.keys.peer_id()).unwrap()
        };
        records.accepted = Some(signed(&record, 1_000_000_000));
        records.observed_seq = 1_000_000_000;
        records.allocated_seq = 1_000_000_000;
        let mut other = record.clone();
        other.issued_at = 1002;
        other.expires_at = 2002;
        let renewal = signed(&other, 1_002_000_000);
        let refused = |operation| {
            let mut refused = records.clone();
            refused.allocate(&local, record.clone(), operation, None, 1001).unwrap();
            refused.pending[0].status = PacketStatus::Held;
            refused.state = PublicationState::Conflict;
            refused
        };

        let mut renewing = refused(PacketOperation::Renew);
        assert!(renewing.accept_own(&renewal, 1003));
        assert!(renewing.pending.is_empty());
        assert_eq!(renewing.state, PublicationState::Observed);
        assert_eq!(renewing.accepted.as_ref().unwrap().hash, renewal.hash);

        let mut changing = refused(PacketOperation::Add);
        let before = changing.encode();
        assert!(!changing.accept_own(&renewal, 1003));
        assert_eq!(changing.encode(), before);
    }
    #[test]
    fn a_recovery_revokes_the_devices_that_it_replaces() {
        let mut local = local();
        local.intent = PublishIntent::Replacement;
        let peer = local.keys.peer_id();
        let old = IdentityRecord {
            generation: Generation([9; 16]),
            issued_at: 900,
            expires_at: 2000,
            devices: [4, 5]
                .map(|n| RecordDevice {
                    installation_id: InstallationId([n; 32]),
                    transport_public_key: [n + 10; 32],
                    kind: local.cert.kind,
                })
                .to_vec(),
        };
        let packet = record_packet(&local.keys, &old, 900_000_000).unwrap();
        let base = SignedRecord::new(packet.clone(), peer).unwrap();
        let mut records = local.records.clone();
        records
            .reconcile(Lookup::Found(packet), &local, 1000, Action::Refresh)
            .unwrap();

        let revoked: Vec<_> = records.tombstones.iter().map(|t| t.target_installation).collect();
        assert_eq!(revoked, [4, 5].map(|n| InstallationId([n; 32])));
        for revoke in &records.tombstones {
            revoke.verify(peer).unwrap();
            assert_eq!((revoke.generation, revoke.base_hash), (old.generation, base.hash));
        }
        // The recovery goes on as it does when the old record is not found.
        let mut blind = local.records.clone();
        blind
            .reconcile(Lookup::CompletedAbsent, &local, 1000, Action::Refresh)
            .unwrap();
        assert!(blind.tombstones.is_empty());
        for records in [&records, &blind] {
            let [replacement] = &records.pending[..] else {
                panic!("one packet waits");
            };
            assert!(replacement.status == PacketStatus::Ready);
            assert!(records.can_publish(&replacement.signed.record, &local));
        }
        assert_eq!(records.pending[0].signed.record, blind.pending[0].signed.record);
        let mut records = RecordState::decode(&records.encode(), peer).unwrap();
        let new = records.pending[0].signed.packet.clone();
        records
            .reconcile(Lookup::Found(new), &local, 1000, Action::Refresh)
            .unwrap();
        assert_eq!(records.state, PublicationState::Observed);
        assert_eq!(records.tombstones.len(), 2);
    }
    #[test]
    fn tombstone_256_and_pending_32_preserve_old_state() {
        let local = local();
        let mut records = local.records.clone();
        let record = records.first_record(&local);
        for _ in 0..32 {
            records
                .allocate(&local, record.clone(), PacketOperation::Renew, None, 1000)
                .unwrap();
        }
        let before = records.encode();
        assert_eq!(
            records
                .allocate(&local, record, PacketOperation::Renew, None, 1000)
                .unwrap_err()
                .code,
            ErrorCode::StorageFull
        );
        assert_eq!(records.encode(), before);
        assert!(RecordState::decode(&before, local.keys.peer_id()).is_ok());
        records.pending.push(records.pending[0].clone());
        assert!(RecordState::decode(&records.encode(), local.keys.peer_id()).is_err());

        let mut records = local.records.clone();
        let mut record = records.first_record(&local);
        let target = RecordDevice {
            installation_id: InstallationId([4; 32]),
            transport_public_key: [5; 32],
            kind: local.cert.kind,
        };
        record.devices.push(target.clone());
        record.devices.sort_by_key(|d| d.installation_id);
        record.issued_at = 1000;
        record.expires_at = 2000;
        let packet = record_packet(&local.keys, &record, 1_000_000_000).unwrap();
        records.accepted = Some(SignedRecord::new(packet.clone(), local.keys.peer_id()).unwrap());
        records.observed_seq = 1_000_000_000;
        for i in 0..256 {
            let mut target = target.clone();
            target.installation_id = InstallationId([0; 32]);
            target.installation_id.0[..2].copy_from_slice(&(i as u16).to_be_bytes());
            records.tombstones.push(
                RevokeIntent::sign(&local.keys, records.generation, [0; 32], &target, 1000)
                    .unwrap(),
            );
        }
        let before = records.encode();
        assert_eq!(
            records
                .reconcile(
                    Lookup::Found(packet),
                    &local,
                    1000,
                    Action::Revoke(target.installation_id)
                )
                .unwrap_err()
                .code,
            ErrorCode::StorageFull
        );
        assert_eq!(records.encode(), before);
        assert!(RecordState::decode(&before, local.keys.peer_id()).is_ok());
        records.tombstones.push(records.tombstones[0].clone());
        assert!(RecordState::decode(&records.encode(), local.keys.peer_id()).is_err());
    }
    #[test]
    fn high_water_overflow_and_invalid_clock_preserve_allocations() {
        let local = local();
        for now in [0, u64::MAX] {
            let mut records = local.records.clone();
            let before = records.encode();
            assert_eq!(
                records
                    .allocate(
                        &local,
                        records.first_record(&local),
                        PacketOperation::First,
                        None,
                        now
                    )
                    .unwrap_err()
                    .code,
                ErrorCode::AccountRestricted
            );
            assert_eq!(records.encode(), before);
        }
        let mut records = local.records.clone();
        records.observed_seq = i64::MAX as u64;
        assert_eq!(
            records.sequence(1000, None).unwrap_err().code,
            ErrorCode::AccountRestricted
        );
        assert_eq!(records.allocated_seq, 0);
    }
    #[test]
    fn absence_is_only_a_renewal_base_not_revoke_authorization() {
        let local = local();
        let mut records = local.records.clone();
        let mut record = records.first_record(&local);
        let target = RecordDevice {
            installation_id: InstallationId([4; 32]),
            transport_public_key: [5; 32],
            kind: local.cert.kind,
        };
        record.devices.push(target.clone());
        record.devices.sort_by_key(|d| d.installation_id);
        record.issued_at = 1000;
        record.expires_at = 2000;
        records.accepted = Some(
            SignedRecord::new(
                record_packet(&local.keys, &record, 1_000_000_000).unwrap(),
                local.keys.peer_id(),
            )
            .unwrap(),
        );
        records.observed_seq = 1_000_000_000;
        assert_eq!(
            records
                .reconcile(
                    Lookup::CompletedAbsent,
                    &local,
                    1000,
                    Action::Revoke(target.installation_id)
                )
                .unwrap_err()
                .code,
            ErrorCode::AccountRestricted
        );
        assert!(records.tombstones.is_empty());
    }

    #[test]
    fn record_state_view_has_no_progress() {
        assert_eq!(RecordState::new().unwrap().view().progress, None);
        assert_eq!(PublicationView::default().progress, None);
    }
}
