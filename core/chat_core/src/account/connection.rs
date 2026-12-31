//! Public record acceptance and authenticated connection IO; storage remains in Manager.
use super::{
    InstallationId, PeerId, RecordFuture, RevocationNotifier, RevokeIntent,
    auth::{self, AuthGrant},
    clock::Clock,
    publication::{Recipient, SignedRecord, same_shape},
    wire,
};
use crate::group::roster::rank;
use crate::{CoreError, ErrorCode};
use iroh::endpoint::{Connection, RecvStream};
use minicbor::{Decoder, Encoder, data::Type};
use std::{
    cmp::Ordering,
    collections::{BTreeMap, BTreeSet},
    sync::{Arc, Mutex, atomic::{AtomicBool, AtomicU32, Ordering as Atomic}},
    time::Duration,
};
use tokio::sync::{mpsc, oneshot};
use tokio_util::sync::CancellationToken;
/// Other accounts whose records the account state holds. As many as contacts, so that one always fits.
pub(crate) const MAX_REMOTE: usize = super::contacts::MAX_CONTACTS;
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct RemoteRecordView {
    pub peer: PeerId,
    pub accepted_generation: super::Generation,
    pub accepted_hash: [u8; 32],
    pub conflict_hash: Option<[u8; 32]>,
    pub conflict: Option<super::IdentityRecord>,
    /// `conflict` names a device of a contact that is out (`Contact::left`).
    pub conflict_returns: bool,
    /// Provenance of a current live proof, never authorization by itself.
    pub cached: bool,
}
#[derive(Clone)]
pub(crate) struct RemoteRecord {
    pub(crate) peer: PeerId,
    pub(crate) accepted: SignedRecord,
    pub(crate) floor: u64,
    pub(crate) conflict: Option<SignedRecord>,
}
struct RemoteRecordComparison {
    retained_before: bool,
    hash_equal: bool,
    seq_vs_accepted: Ordering,
    below_prior_floor: bool,
    generation_equal: bool,
    devices_equal: bool,
    time_valid: bool,
}
/// The devices of a contact that no list brings back by itself (spec 2026-12-28, 2).
#[derive(Clone, Default)]
pub(crate) struct Out {
    /// The groups know that this account revoked them.
    pub(crate) revoked: BTreeSet<InstallationId>,
    /// This app knows that they are out (`Contact::left`).
    pub(crate) left: BTreeSet<InstallationId>,
}
/// What another record of an account means beside the accepted one (spec 2026-12-28, 2).
enum News {
    /// It is the accepted one or an old one (`RemoteRecord::is_old`).
    Nothing,
    /// The newer list of the same generation, which counts whatever new devices it names.
    Newer,
    /// For the user to look at: another generation, a device that left, an equal seq, or a time that
    /// has not come yet.
    Question,
}
impl RemoteRecord {
    /// The entry of an account first seen with `found`, held back as a conflict unless current.
    pub(crate) fn first(peer: PeerId, found: SignedRecord, now: u64) -> Self {
        Self {
            peer,
            floor: found.seq,
            conflict: (!found.current(now)).then(|| found.clone()),
            accepted: found,
        }
    }
    /// `found` says nothing new: its seq is lower than the accepted one, or it names a device that is
    /// revoked. Not even the user brings that back.
    fn is_old(&self, found: &SignedRecord, out: &Out) -> bool {
        found.hash != self.accepted.hash
            && (found.seq < self.accepted.seq || lists(found, &out.revoked))
    }
    /// The accepted list is over, and `found` is that list signed again later. Its seq can be lower: a
    /// device with an app before 2026-12-31 renewed by the clock, and is gone (M3 5.1).
    fn goes_on(&self, found: &SignedRecord, now: u64, out: &Out) -> bool {
        self.accepted.record.is_expired(now)
            && !found.record.is_expired(now)
            && same_shape(found, &self.accepted, &[])
            && !lists(found, &out.revoked)
            && !lists(found, &out.left)
    }
    fn weigh(&self, found: &SignedRecord, now: u64, out: &Out) -> News {
        let goes_on = self.goes_on(found, now, out);
        if found.hash == self.accepted.hash || self.is_old(found, out) && !goes_on {
            News::Nothing
        } else if (found.seq > self.accepted.seq || goes_on)
            && self.continues(found)
            && !lists(found, &out.left)
            && found.current(now)
        {
            // Since a renewal can have a lower seq, a list with a higher one can be over earlier.
            if found.record.is_expired(now) && !self.accepted.record.is_expired(now) {
                return News::Nothing;
            }
            News::Newer
        } else {
            News::Question
        }
    }
    /// Whether `record` is of the accepted generation.
    fn continues(&self, record: &SignedRecord) -> bool {
        record.record.generation == self.accepted.record.generation
    }
    /// Whether `observe` takes `found` as the accepted record. A question that is newer stays, and so
    /// does one about another generation: the old device that goes on signing may be the lost one.
    pub(crate) fn takes(&self, found: &SignedRecord, now: u64, out: &Out) -> bool {
        let ends = |held: &SignedRecord| found.seq > held.seq && self.continues(held);
        matches!(self.weigh(found, now, out), News::Newer) && self.conflict.as_ref().is_none_or(ends)
    }
    fn accept(&mut self, found: SignedRecord) {
        self.floor = if found.seq < self.accepted.seq {
            found.seq
        } else {
            self.floor.max(found.seq)
        };
        self.accepted = found;
        self.conflict = None;
    }
    /// Drops a conflict over an old record (`is_old`). Whether it did. The floor that it raised goes
    /// with it, or the contact would be out of reach with nothing for the user to confirm.
    pub(crate) fn drop_old(&mut self, out: &Out) -> bool {
        let old = self.conflict.as_ref().is_some_and(|held| self.is_old(held, out));
        if old {
            self.conflict = None;
            self.floor = self.accepted.seq;
        }
        old
    }
    /// Ends a conflict that needs nobody: one over a list, as earlier versions held it, or one
    /// over a record whose time has come. Only beside an answer about the account (`observe`): what
    /// was held back does not count by the clock alone.
    fn settle(&mut self, now: u64, out: &Out) {
        let Some(held) = self.conflict.take_if(|held| held.current(now)) else {
            return;
        };
        match self.weigh(&held, now, out) {
            News::Nothing => self.floor = self.accepted.seq,
            News::Newer => self.accept(held),
            News::Question => self.conflict = Some(held),
        }
    }
    /// Takes a record of the account that a lookup found or one of its devices showed. An error as
    /// long as a question is held.
    pub(crate) fn observe(
        &mut self,
        found: SignedRecord,
        now: u64,
        out: &Out,
    ) -> Result<(), CoreError> {
        let comparison = RemoteRecordComparison {
            retained_before: self.conflict.is_some(),
            hash_equal: found.hash == self.accepted.hash,
            seq_vs_accepted: found.seq.cmp(&self.accepted.seq),
            below_prior_floor: found.seq < self.floor,
            generation_equal: found.record.generation == self.accepted.record.generation,
            devices_equal: found.record.devices == self.accepted.record.devices,
            time_valid: found.current(now),
        };
        self.settle(now, out);
        let takes_over = |held: &SignedRecord| {
            found.seq >= held.seq && (self.continues(held) || !self.continues(&found))
        };
        if self.takes(&found, now, out) {
            self.accept(found);
        } else if matches!(self.weigh(&found, now, out), News::Question)
            && self.conflict.as_ref().is_none_or(takes_over)
        {
            self.floor = self.floor.max(found.seq);
            self.conflict = Some(found);
        }
        if self.conflict.is_some() {
            return Err(conflict(comparison));
        }
        Ok(())
    }
    /// The record of a group member this account does not have as a contact, as the group keeps it.
    pub(crate) fn kept(peer: PeerId, found: SignedRecord) -> Self {
        Self {
            peer,
            floor: found.seq,
            conflict: None,
            accepted: found,
        }
    }
    /// Takes the record that counts (`rank`), whatever generation and devices it names: that is how
    /// a group picks the record of a member, and all member devices must agree on it. `revoked` are
    /// the devices that the groups know this person revoked. Nobody confirmed a safety number that a
    /// change could put in doubt. Whether that changed what is kept.
    pub(crate) fn follow(
        &mut self,
        found: SignedRecord,
        revoked: &BTreeSet<InstallationId>,
    ) -> bool {
        let newer = rank(&found, revoked) > rank(&self.accepted, revoked);
        if !newer && self.conflict.is_none() && self.floor == self.accepted.seq {
            return false;
        }
        if newer {
            self.accepted = found;
        }
        self.floor = self.accepted.seq;
        self.conflict = None;
        true
    }
}
fn lists(record: &SignedRecord, any: &BTreeSet<InstallationId>) -> bool {
    let mut devices = record.record.devices.iter();
    devices.any(|d| any.contains(&d.installation_id))
}
fn conflict(comparison: RemoteRecordComparison) -> CoreError {
    use std::io::Write;
    let _ = writeln!(
        std::io::stderr().lock(),
        "record_conflict remote_observation RemoteRecordComparison {{ retained_before: {}, hash_equal: {}, seq_vs_accepted: {:?}, below_prior_floor: {}, generation_equal: {}, devices_equal: {}, time_valid: {} }}",
        comparison.retained_before, comparison.hash_equal, comparison.seq_vs_accepted,
        comparison.below_prior_floor, comparison.generation_equal, comparison.devices_equal,
        comparison.time_valid,
    );
    CoreError::new(ErrorCode::RecordConflict, "Account record conflict")
}
pub(crate) fn encode_cache(cache: &[RemoteRecord]) -> Vec<u8> {
    let mut e = Encoder::new(Vec::new());
    e.array(cache.len() as u64).unwrap();
    for entry in cache {
        e.array(4)
            .unwrap()
            .bytes(&entry.peer.0)
            .unwrap()
            .bytes(entry.accepted.packet.as_bytes())
            .unwrap()
            .u64(entry.floor)
            .unwrap();
        if let Some(conflict) = &entry.conflict {
            e.bytes(conflict.packet.as_bytes()).unwrap();
        } else {
            e.null().unwrap();
        }
    }
    e.into_writer()
}
pub(crate) fn decode_cache(input: &[u8], own: PeerId) -> Result<Vec<RemoteRecord>, CoreError> {
    if input.len() > 2_100_000 {
        return Err(wire::invalid());
    }
    let mut d = Decoder::new(input);
    let count = d
        .array()
        .map_err(|_| wire::invalid())?
        .ok_or_else(wire::invalid)?;
    if count > MAX_REMOTE as u64 {
        return Err(wire::invalid());
    }
    let mut cache: Vec<RemoteRecord> = Vec::with_capacity(count as usize);
    for _ in 0..count {
        wire::array(&mut d, 4)?;
        let peer = PeerId(wire::bytes(&mut d)?);
        if peer == own || cache.last().is_some_and(|last| last.peer >= peer) {
            return Err(wire::invalid());
        }
        let accepted = SignedRecord::decode(d.bytes().map_err(|_| wire::invalid())?, peer)?;
        let floor = wire::uint(&mut d)?;
        let conflict = if d.datatype().map_err(|_| wire::invalid())? == Type::Null {
            d.null().map_err(|_| wire::invalid())?;
            None
        } else {
            Some(SignedRecord::decode(
                d.bytes().map_err(|_| wire::invalid())?,
                peer,
            )?)
        };
        if floor > i64::MAX as u64
            || accepted.seq > floor
            || conflict.as_ref().is_some_and(|r| r.seq > floor)
        {
            return Err(wire::invalid());
        }
        cache.push(RemoteRecord {
            peer,
            accepted,
            floor,
            conflict,
        });
    }
    wire::canonical(input, &encode_cache(&cache))?;
    Ok(cache)
}
pub(crate) struct Response {
    pub(crate) body:Vec<u8>,
    pub(crate) gate:Option<super::manager::messages::ResponseGate>,
}
pub(crate) enum Input {
    MessageAttempt(super::manager::messages::AttemptResult),
    MessageLookup(crate::message::types::MessageKey,u64,Result<super::Lookup,CoreError>),
    /// The lookup of my record for the publication that is out, and the ticket it ran under.
    PublicationLookup(u64, Result<super::Lookup, CoreError>),
    /// The put that keeps my accepted record in the DHT (`Manager::keep_alive`) and the ticket it
    /// ran under.
    KeepAlive(u64, Result<(), CoreError>),
    /// A lookup of another account's record that this device started
    /// (`Manager::start_remote_lookup`): the ticket it ran under, the account, and what for.
    RemoteLookup(u64, PeerId, LookupFor, Result<super::Lookup, CoreError>),
    MessageProof(super::manager::messages::ProofResult),
    Mls(super::manager::mls::MlsEvent),
    /// A page (or failure) of an own-device sync request (M6).
    Mailbox(super::manager::mailbox::MailboxEvent),
    /// A push proxy reply, or how a sent `PushHandle` frame ended (M7).
    Push(super::manager::push::PushEvent),
    /// The answer to a question of the group work (M9).
    Group(super::manager::group::GroupEvent),
    /// A queue server reply (M8).
    Queue(super::manager::queue::QueueEvent),
    /// A read or write of the relays stored for the devices this account keeps.
    Relay(super::manager::relays::RelayEvent),
    Incoming(Connection),
    /// The preface of an incoming handshake and, unless the peer is this account, the lookup
    /// of its record.
    IncomingLookup(
        Handshake,
        Result<(auth::Preface, Option<Result<super::Lookup, CoreError>>), CoreError>,
    ),
    /// The exchange of an incoming handshake with the account and installation its preface
    /// named, and the record the peer showed in it.
    IncomingProof(
        Handshake,
        (PeerId, super::InstallationId),
        Option<SignedRecord>,
        Result<AuthGrant, CoreError>,
    ),
    /// The device ended its session over a frame of this one (`STALE_PROOF`).
    StaleProof(PeerId, InstallationId),
    Control {
        connection: Connection,
        body: Vec<u8>,
        reply: oneshot::Sender<Result<Response, CoreError>>,
    },
    Closed(usize),
}
/// A connection that came in, while its handshake is out (`Manager::incoming`).
pub(crate) struct Handshake {
    pub(crate) conn: Connection,
    /// The lifecycle ticket it came in under.
    pub(crate) ticket: u64,
    /// When it must have authenticated by.
    pub(crate) deadline: tokio::time::Instant,
}
/// What a lookup of another account's record that this device started is for.
pub(crate) enum LookupFor {
    /// A Refresh of that account, answered with how the lookup was taken.
    Refresh(oneshot::Sender<Result<(), CoreError>>),
    /// The connect that is out (`Runtime::connecting`), which dials the account's devices next.
    Connect,
    /// Nothing more: a dial went ahead under the record this device holds, and the lookup out
    /// beside it is only taken (`Manager::stored_record`).
    Alongside,
}
/// The connect that is out (`Manager::connect`): the lookup of its account's record, then a
/// dial of each of its devices in turn.
pub(crate) struct Connecting {
    pub(crate) peer: PeerId,
    /// The lifecycle ticket it runs under.
    pub(crate) ticket: u64,
    pub(crate) reply: oneshot::Sender<Result<(), CoreError>>,
    /// The devices to connect, in the record's order, once the record is taken.
    pub(crate) devices: Vec<super::InstallationId>,
    /// How many of `devices` were tried.
    pub(crate) tried: usize,
    /// The device whose dial is out.
    pub(crate) dialing: Option<super::InstallationId>,
    /// The hash of the record that dial went out under.
    pub(crate) under: [u8; 32],
    /// Whether a device was dialed again under a renewal of the record it showed
    /// (`Manager::connect_dialed`), which happens once per connect.
    pub(crate) renewed: bool,
    /// The devices that were connected, even if that connection is gone by now.
    pub(crate) met: BTreeSet<super::InstallationId>,
    /// Whether those were gone through a second time (`Manager::connect_next`).
    pub(crate) again: bool,
    /// How the last device that failed ended.
    pub(crate) last: CoreError,
}
impl Connecting {
    pub(crate) fn new(
        peer: PeerId,
        ticket: u64,
        reply: oneshot::Sender<Result<(), CoreError>>,
    ) -> Self {
        Self {
            peer,
            ticket,
            reply,
            devices: Vec::new(),
            tried: 0,
            dialing: None,
            under: [0; 32],
            renewed: false,
            met: BTreeSet::new(),
            again: false,
            last: CoreError::new(ErrorCode::AccountRestricted, "Account operation unavailable"),
        }
    }
}
/// Closes a connection. If it is closed already, `close_reason` goes on saying how.
fn close_once(conn: &Connection, reason: &[u8]) {
    if conn.close_reason().is_none() {
        conn.close(0u32.into(), reason);
    }
}
/// Why a connection ends on which this device could not answer a request, or stopped.
const STREAM_ENDED: &[u8] = b"account stream ended";
/// What a request that was sent and got no answer means. `PeerNotConnected` if the other app ended
/// the connection as a released M4 app does over a request that it does not know, else
/// `TransportFailed`: a connection that was replaced or got lost, or whose proof was too old
/// (`STALE_PROOF`), says nothing of the other app.
pub(crate) fn unanswered(conn: &Connection) -> ErrorCode {
    use iroh::endpoint::ConnectionError::ApplicationClosed;
    match conn.close_reason() {
        Some(ApplicationClosed(close)) if close.reason == STREAM_ENDED => ErrorCode::PeerNotConnected,
        _ => ErrorCode::TransportFailed,
    }
}
/// Why a connection ends over a frame when its proof does not count any more, mostly because one of the
/// two accounts has a newer list. The other device may still take the session for a good one.
pub(crate) const STALE_PROOF: &[u8] = b"fresh account proof required";
fn is_refused_as_stale(conn: &Connection) -> bool {
    use iroh::endpoint::ConnectionError::ApplicationClosed;
    matches!(conn.close_reason(), Some(ApplicationClosed(close)) if close.reason == STALE_PROOF)
}
/// Why a connection ends that this device has no place for.
pub(crate) const NO_PLACE: &[u8] = b"account capacity";
#[derive(Clone)]
pub(crate) struct Session {
    pub(crate) conn: Connection,
    pub(crate) grant: AuthGrant,
    pub(crate) ready: bool,
    /// It carries kind 19 and nothing else, and is not `ready`. It is proven only by a contact's
    /// account record that the user did not confirm yet, or `refused`.
    pub(crate) group: bool,
    /// The other device said that it takes nothing 1:1 on it (`MlsReply::GroupsOnly`).
    pub(crate) refused: Arc<AtomicBool>,
    /// Pulls and `Notify`s in a row that got no answer on it, with no answer to another request since.
    /// Those that were out together count once.
    pub(crate) unanswered: Arc<AtomicU32>,
    /// Test: no answer comes on it any more.
    #[cfg(all(feature = "test-hooks", debug_assertions))]
    pub(crate) muted: Arc<AtomicBool>,
    /// Test: this many more mailbox requests over it get lost.
    #[cfg(all(feature = "test-hooks", debug_assertions))]
    pub(crate) lose: Arc<AtomicU32>,
    pub(crate) cached: bool,
}
impl Session {
    /// Whether nothing is under way on the session in the registry that this is. A request that is
    /// out and an answer that is being written each hold a clone of it.
    pub(crate) fn is_idle(&self) -> bool {
        Arc::strong_count(&self.refused) == 1
    }
    pub(crate) fn refuses(&self) -> bool {
        self.refused.load(Atomic::Acquire)
    }
    pub(crate) fn refuse(&self) {
        self.refused.store(true, Atomic::Release);
    }
    /// Reads the answer to a request.
    pub(crate) async fn answer(&self, recv: &mut RecvStream, max: usize) -> Result<Vec<u8>, CoreError> {
        #[cfg(all(feature = "test-hooks", debug_assertions))]
        if self.muted.load(Atomic::Acquire) {
            self.conn.closed().await;
            return Err(super::wire::invalid());
        }
        let answer = auth::read_frame(recv, max).await?;
        self.unanswered.store(0, Atomic::Release);
        Ok(answer)
    }
    pub(crate) fn device(&self) -> crate::group::DeviceId {
        crate::group::DeviceId {
            installation: self.grant.installation,
            peer: self.grant.peer,
        }
    }
}
#[derive(Clone, Default)]
pub(crate) struct Registry(
    pub(crate) Arc<Mutex<Vec<Session>>>,
    // Actor supplies only the durable expected set immediately before delivery.
    pub(crate) Arc<Mutex<BTreeMap<[u8; 16], Vec<Recipient>>>>,
    #[cfg(all(feature = "test-hooks", debug_assertions))] pub(crate) Arc<Mutex<SessionTrace>>,
);
/// How sessions ended since this core started (e2e facts), with my other devices and with other
/// accounts' devices apart.
#[cfg(all(feature = "test-hooks", debug_assertions))]
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct SessionTrace {
    pub(crate) own: SessionEnds,
    pub(crate) other: SessionEnds,
}
#[cfg(all(feature = "test-hooks", debug_assertions))]
impl SessionTrace {
    pub(crate) fn side(&mut self, own: bool) -> &mut SessionEnds {
        if own { &mut self.own } else { &mut self.other }
    }
}
/// Fixed names and counts only: `reader` loops that ended and why the last one did, the
/// `Input::Closed` notifications a full channel dropped (none since the reader waits for room;
/// the count stays for the e2e facts), sessions taken out of the registry and
/// how the last one went (`close_name`, `restricted` or `replaced`), and this side's dials
/// closed as the loser of a simultaneous dial.
#[cfg(all(feature = "test-hooks", debug_assertions))]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SessionEnds {
    pub reader_ends: u64,
    pub reader_end: Option<&'static str>,
    pub closed_lost: u64,
    pub removed: u64,
    pub removal: Option<&'static str>,
    pub simultaneous: u64,
}
#[cfg(all(feature = "test-hooks", debug_assertions))]
impl SessionEnds {
    pub(crate) fn remove(&mut self, how: &'static str) {
        self.removed += 1;
        self.removal = Some(how);
    }
}
/// How a connection ended, as a fixed name (e2e facts): by this side (`local`), by the peer
/// with one of this app's close reasons (`peer_*`) or another one (`peer_other`), an idle
/// timeout, a reset, or something else.
#[cfg(all(feature = "test-hooks", debug_assertions))]
pub(crate) fn close_name(conn: &Connection) -> &'static str {
    use iroh::endpoint::ConnectionError as E;
    const PEER: [(&[u8], &str); 8] = [
        (b"simultaneous dial", "peer_simultaneous_dial"),
        (STREAM_ENDED, "peer_stream_ended"),
        (STALE_PROOF, "peer_stale_proof"),
        (b"new account proof", "peer_new_proof"),
        (b"account restricted", "peer_restricted"),
        (b"account authentication failed", "peer_auth_failed"),
        (b"account record changed", "peer_record_changed"),
        (b"account stopped", "peer_stopped"),
    ];
    match conn.close_reason() {
        None => "open",
        Some(E::LocallyClosed) => "local",
        Some(E::TimedOut) => "timeout",
        Some(E::Reset) => "reset",
        Some(E::ApplicationClosed(close)) => PEER
            .iter()
            .find(|(reason, _)| close.reason.as_ref() == *reason)
            .map_or("peer_other", |(_, name)| name),
        Some(_) => "other",
    }
}
impl Registry {
    pub(crate) fn capture(
        &self,
        intent: &RevokeIntent,
        now: u64,
    ) -> Result<Vec<Recipient>, CoreError> {
        let mut recipients: Vec<_> = self
            .0
            .lock()
            .unwrap()
            .iter()
            .filter(|s| eligible(s, intent, now))
            .map(|s| (s.grant.installation, s.grant.transport))
            .collect();
        recipients.sort();
        recipients.dedup();
        if recipients.len() > 4 {
            return Err(wire::invalid());
        }
        Ok(recipients)
    }
    pub(crate) fn apply(
        &self,
        mut policy: impl FnMut(&Session) -> (bool, bool),
        #[cfg(all(feature = "test-hooks", debug_assertions))] own: Option<PeerId>,
    ) -> Vec<AuthGrant> {
        let mut removed = vec![];
        self.0.lock().unwrap().retain_mut(|session| {
            let (ready, close) = policy(session);
            if session.ready && (!ready || close || session.conn.close_reason().is_some()) {
                removed.push(session.grant.clone());
            }
            // Restriction is sticky: only a fresh proof may grant again.
            session.ready &= ready;
            if close || session.conn.close_reason().is_some() {
                #[cfg(all(feature = "test-hooks", debug_assertions))]
                self.2
                    .lock()
                    .unwrap()
                    .side(own == Some(session.grant.peer))
                    .remove(if close {
                        "restricted"
                    } else {
                        close_name(&session.conn)
                    });
                close_once(&session.conn, b"account restricted");
                false
            } else {
                true
            }
        });
        removed
    }
    pub(crate) fn sync_record(&self, record: &SignedRecord, cancel: CancellationToken) {
        let sessions: Vec<_> = self.0.lock().unwrap().iter().cloned().collect();
        let body = auth::envelope(2, record.packet.as_bytes());
        for session in sessions {
            let body = body.clone();
            let cancel = cancel.clone();
            tokio::spawn(async move {
                let work = async {
                    let (mut send, mut recv) =
                        session.conn.open_bi().await.map_err(|_| wire::invalid())?;
                    auth::write_frame(&mut send, &body).await?;
                    send.finish().map_err(|_| wire::invalid())?;
                    let _ = session.answer(&mut recv, 1100).await?;
                    Ok::<(), CoreError>(())
                };
                tokio::select! {biased;_=cancel.cancelled()=>{},_=tokio::time::timeout(Duration::from_secs(5),work)=>{}}
            });
        }
    }
}
fn eligible(s: &Session, intent: &RevokeIntent, now: u64) -> bool {
    s.ready
        && s.grant.peer == intent.peer_id
        && s.grant.installation != intent.target_installation
        && s.grant.transport != intent.target_transport
        && s.grant.generation == intent.generation
        && s.grant.record_hash == intent.base_hash
        && now < s.grant.expires_at
        && s.conn.close_reason().is_none()
}
pub(crate) struct Notifier {
    pub(crate) registry: Registry,
    pub(crate) clock: Arc<dyn Clock>,
}
impl RevocationNotifier for Notifier {
    fn notify<'a>(&'a self, intent: &'a RevokeIntent) -> RecordFuture<'a, ()> {
        Box::pin(async move {
            let expected = self
                .registry
                .1
                .lock()
                .unwrap()
                .get(&intent.nonce)
                .cloned()
                .ok_or_else(|| {
                    CoreError::new(
                        ErrorCode::RecordUnavailable,
                        "Recipients were not durably captured",
                    )
                })?;
            let recipients = {
                let sessions = self.registry.0.lock().unwrap();
                expected
                    .iter()
                    .map(|recipient| {
                        sessions
                            .iter()
                            .find(|s| {
                                (s.grant.installation, s.grant.transport) == *recipient
                                    && eligible(s, intent, self.clock.unix_seconds())
                            })
                            .cloned()
                            .ok_or_else(|| {
                                CoreError::new(
                                    ErrorCode::RecordUnavailable,
                                    "Expected account receipt unavailable",
                                )
                            })
                    })
                    .collect::<Result<Vec<_>, _>>()?
            };
            for session in recipients {
                let expected = intent.to_frame();
                let work = async {
                    let (mut send, mut recv) =
                        session.conn.open_bi().await.map_err(|_| wire::invalid())?;
                    send.write_all(&expected)
                        .await
                        .map_err(|_| wire::invalid())?;
                    let response = session.answer(&mut recv, 65536).await?;
                    if response != expected[4..]
                        || self.clock.unix_seconds() >= session.grant.expires_at
                        || session.conn.close_reason().is_some()
                        || !self.registry.0.lock().unwrap().iter().any(|s| {
                            s.conn.stable_id() == session.conn.stable_id()
                                && eligible(s, intent, self.clock.unix_seconds())
                        })
                    {
                        return Err(wire::invalid());
                    }
                    send.finish().map_err(|_| wire::invalid())?;
                    Ok(())
                };
                tokio::time::timeout(Duration::from_secs(5), work)
                    .await
                    .map_err(|_| {
                        CoreError::new(ErrorCode::NetworkTimeout, "Account receipt timeout")
                    })??;
            }
            Ok(())
        })
    }
}
pub(crate) fn reader(
    conn: Connection,
    (peer, installation): (PeerId, InstallationId),
    input: mpsc::Sender<Input>,
    cancel: CancellationToken,
    #[cfg(all(feature = "test-hooks", debug_assertions))] trace: Arc<Mutex<SessionTrace>>,
    #[cfg(all(feature = "test-hooks", debug_assertions))] own: bool,
) {
    tokio::spawn(async move {
        let end = loop {
            let accepted = tokio::select! {biased;_=cancel.cancelled()=>break "cancelled",result=conn.accept_bi()=>result};
            let Ok((mut send, mut recv)) = accepted else {
                break "peer_closed";
            };
            let work = async {
                let body = auth::read_frame(&mut recv, 65536)
                    .await
                    .map_err(|_| "read")?;
                let (reply, result) = oneshot::channel();
                // A full channel means a busy actor, not a bad peer: the frame waits for room
                // within the frame's time limit.
                input
                    .send(Input::Control {
                        connection: conn.clone(),
                        body,
                        reply,
                    })
                    .await
                    .map_err(|_| "reply")?;
                let response = result.await.map_err(|_| "reply")?.map_err(|_| "reply")?;
                #[cfg(all(feature="test-hooks",debug_assertions))]
                let mut response=response;
                #[cfg(all(feature="test-hooks",debug_assertions))]
                if let Some(gate)=&mut response.gate {gate.checkpoint().await;}
                if response.gate.as_ref().is_some_and(|gate| !gate.permits()) {
                    return Err("gate");
                }
                #[cfg(all(feature="test-hooks",debug_assertions))]
                if let Some(gate)=&response.gate {gate.write_started();}
                auth::write_frame(&mut send, &response.body)
                    .await
                    .map_err(|_| "write")?;
                send.finish().map_err(|_| "write")?;
                Ok::<(), &'static str>(())
            };
            match tokio::select! {biased;_=cancel.cancelled()=>break "cancelled",result=tokio::time::timeout(Duration::from_secs(10),work)=>result}
            {
                Ok(Ok(())) => {}
                // The other device waits no more. It would take an end now for one by an old app.
                Ok(Err("write")) if conn.close_reason().is_none() => {}
                Ok(Err(end)) => break end,
                Err(_) => break "timeout",
            }
        };
        // The response gate closes when the session lost its authority before the answer was written.
        close_once(&conn, if end == "gate" { STALE_PROOF } else { STREAM_ENDED });
        #[cfg(all(feature = "test-hooks", debug_assertions))]
        {
            let mut trace = trace.lock().unwrap();
            let ends = trace.side(own);
            ends.reader_ends += 1;
            ends.reader_end = Some(end);
        }
        let _ = input.send(Input::Closed(conn.stable_id())).await;
        if is_refused_as_stale(&conn) {
            let _ = input.send(Input::StaleProof(peer, installation)).await;
        }
    });
}
/// An incoming handshake out, from `Manager::incoming` until `Manager::incoming_ended`.
pub(crate) struct Slot {
    /// Its connection's `stable_id`.
    pub(crate) connection: usize,
    /// Whether the connection comes from a device of a known account (`Manager::known_device`).
    pub(crate) known: bool,
    /// The account its preface named, once read.
    pub(crate) peer: Option<PeerId>,
}
pub(crate) struct Runtime {
    pub(crate) cached_lookups: std::collections::BTreeSet<PeerId>,
    pub(crate) registry: Registry,
    pub(crate) input: mpsc::Receiver<Input>,
    pub(crate) send: mpsc::Sender<Input>,
    pub(crate) cancel: CancellationToken,
    pub(crate) handshakes: Vec<Slot>,
    /// The records of accounts that are not known (`Manager::known`), only while a handshake
    /// or session with one of their devices needs them (`Manager::prune_strangers`). They never
    /// go into account state unless the account becomes known.
    pub(crate) strangers: Vec<RemoteRecord>,
    /// The connect that is out, and the connects that came meanwhile, oldest first
    /// (`Manager::next_connect`).
    pub(crate) connecting: Option<Connecting>,
    pub(crate) connects: std::collections::VecDeque<Connecting>,
    /// The relay stored for each device this account keeps, as the database holds them but for
    /// a write still out (`Manager::relay_seen`); the transport dials by a copy.
    pub(crate) relays: BTreeMap<iroh::EndpointId, iroh::RelayUrl>,
}
impl Default for Runtime {
    fn default() -> Self {
        let (send, input) = mpsc::channel(32);
        Self {
            cached_lookups: Default::default(),
            registry: Registry::default(),
            input,
            send,
            cancel: CancellationToken::new(),
            handshakes: Vec::new(),
            strangers: Vec::new(),
            connecting: None,
            connects: Default::default(),
            relays: BTreeMap::new(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::account::storage::ownership::child;
    use crate::account::{
        DeviceKind, Generation, IdentityRecord, RecordDevice, Secret32, derive_account,
        derive_device, record_packet,
    };

    const NOW: u64 = 1_800_000_000;
    const SEQ: u64 = NOW * 1_000_000;
    const CHILD: &str = "CHAT_CORE_RECORD_CONFLICT_FIXTURE";

    fn signed(seq: u64, generation: u8, device: u8, issued: u64, expires: u64) -> SignedRecord {
        let keys = derive_account(&Secret32::from(*b"record-conflict-private-sentinel")).unwrap();
        let device = derive_device(Secret32::from([device; 32])).unwrap();
        let packet = record_packet(
            &keys,
            &IdentityRecord {
                generation: Generation([generation; 16]),
                issued_at: issued,
                expires_at: expires,
                devices: vec![RecordDevice {
                    installation_id: device.installation_id(),
                    transport_public_key: device.transport_public_key(),
                    kind: DeviceKind::Desktop,
                }],
            },
            seq,
        ).unwrap();
        SignedRecord::new(packet, keys.peer_id()).unwrap()
    }

    // Removing failure diagnostics, capturing retained state after mutation, or
    // accepting a rollback must fail this real-observer stderr/state regression.
    #[test]
    fn remote_record_failure_diagnostic_preserves_observation_policy() {
        if let Ok(case) = std::env::var(CHILD) {
            let retained = std::env::var("CHAT_CORE_RECORD_CONFLICT_RETAINED").unwrap() == "true";
            let accepted = signed(SEQ, 1, 7, NOW, NOW + 600);
            let mut remote = RemoteRecord {
                peer: PeerId(accepted.packet.as_bytes()[..32].try_into().unwrap()),
                accepted: accepted.clone(),
                floor: if case == "prior_floor" { SEQ + 2 } else { SEQ },
                conflict: retained.then(|| signed(SEQ, 2, 7, NOW, NOW + 600)),
            };
            let found = match case.as_str() {
                "exact" => accepted.clone(),
                "renewal" | "prior_floor" => signed(SEQ + 1, 1, 7, NOW, NOW + 601),
                "lower" => signed(SEQ - 1, 1, 7, NOW, NOW + 600),
                "equal" => signed(SEQ, 1, 7, NOW, NOW + 601),
                "generation" => signed(SEQ + 1, 2, 7, NOW, NOW + 600),
                "devices" => signed(SEQ + 1, 1, 8, NOW, NOW + 600),
                "future" => signed(SEQ + 600_000_000, 1, 7, NOW + 600, NOW + 1200),
                _ => panic!("unknown child fixture"),
            };
            if std::env::var_os("CHAT_CORE_RECORD_CONFLICT_CLOSED_STDERR").is_some() {
                use std::io::Read;
                // Parent closes the pipe reader before releasing observation.
                std::io::stdin().read_exact(&mut [0]).unwrap();
            }
            let result = remote.observe(found.clone(), NOW, &Out::default());
            // Only another record of the other generation counts beside the one that is held.
            let waits = retained && case != "generation";
            let taken = !waits && matches!(case.as_str(), "renewal" | "devices" | "prior_floor");
            let old = matches!(case.as_str(), "exact" | "lower");
            let succeeds = taken || old && !retained;
            if succeeds {
                result.unwrap();
                assert!(remote.conflict.is_none());
            } else {
                let error = result.unwrap_err();
                assert_eq!(error.code, ErrorCode::RecordConflict);
                assert_eq!(error.detail, "Account record conflict");
                let kept = if waits { signed(SEQ, 2, 7, NOW, NOW + 600) } else { found.clone() };
                assert_eq!(remote.conflict.as_ref().unwrap().packet.as_bytes(), kept.packet.as_bytes());
            }
            let expected_accepted = if taken { &found } else { &accepted };
            assert_eq!(remote.accepted.packet.as_bytes(), expected_accepted.packet.as_bytes());
            let expected_floor = match case.as_str() {
                "prior_floor" => SEQ + 2,
                _ if waits => SEQ,
                "renewal" | "generation" | "devices" => SEQ + 1,
                "future" => SEQ + 600_000_000,
                _ => SEQ,
            };
            assert_eq!(remote.floor, expected_floor);
            // A retained conflict must also survive durable cache encoding.
            let restored = decode_cache(&encode_cache(&[remote.clone()]), PeerId([0; 32])).unwrap();
            assert_eq!(encode_cache(&restored), encode_cache(&[remote]));
            return;
        }

        // These literal facts are hand-derived from the signed fixtures, before
        // observation mutates the floor or replaces retained conflict evidence.
        let cases = [
            ("exact", "true", "Equal", "false", "true", "true", "true"),
            ("renewal", "false", "Greater", "false", "true", "true", "true"),
            ("lower", "false", "Less", "true", "true", "true", "true"),
            ("equal", "false", "Equal", "false", "true", "true", "true"),
            ("generation", "false", "Greater", "false", "false", "true", "true"),
            ("devices", "false", "Greater", "false", "true", "false", "true"),
            ("future", "false", "Greater", "false", "true", "true", "false"),
            ("prior_floor", "false", "Greater", "true", "true", "true", "true"),
        ];
        for retained in [false, true] {
            for (case, hash, seq, below, generation, devices, time) in cases {
                let output = child::output(std::process::Command::new(std::env::current_exe().unwrap())
                    .args(["--exact", "account::connection::tests::remote_record_failure_diagnostic_preserves_observation_policy", "--nocapture"])
                    .env(CHILD, case)
                    .env("CHAT_CORE_RECORD_CONFLICT_RETAINED", retained.to_string()));
                assert!(output.status.success(), "child {case}/{retained} failed: {}", String::from_utf8_lossy(&output.stderr));
                let stderr = String::from_utf8(output.stderr).unwrap().replace("\r\n", "\n");
                let taken = !retained && matches!(case, "renewal" | "devices" | "prior_floor");
                let expected = if taken || !retained && matches!(case, "exact" | "lower") {
                    String::new()
                } else {
                    format!("record_conflict remote_observation RemoteRecordComparison {{ retained_before: {retained}, hash_equal: {hash}, seq_vs_accepted: {seq}, below_prior_floor: {below}, generation_equal: {generation}, devices_equal: {devices}, time_valid: {time} }}\n")
                };
                assert!(!stderr.contains("record-conflict-private-sentinel"));
                // Exact stderr equality permits no packet/key/hash/number or
                // other fixture material alongside the approved comparison facts.
                assert_eq!(stderr, expected, "diagnostic for {case}/{retained}");
            }
        }
    }

    #[test]
    fn remote_record_diagnostic_ignores_closed_stderr() {
        use std::io::Write;
        use std::process::Stdio;

        let _spawning = child::spawning();
        let mut child = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "account::connection::tests::remote_record_failure_diagnostic_preserves_observation_policy", "--nocapture"])
            .env(CHILD, "equal")
            .env("CHAT_CORE_RECORD_CONFLICT_RETAINED", "false")
            .env("CHAT_CORE_RECORD_CONFLICT_CLOSED_STDERR", "true")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn().unwrap();
        drop(child.stderr.take().unwrap());
        child.stdin.take().unwrap().write_all(&[1]).unwrap();
        let output = child.wait_with_output().unwrap();
        assert!(output.status.success(), "closed stderr changed the observer outcome: {}", String::from_utf8_lossy(&output.stdout));
    }
}
