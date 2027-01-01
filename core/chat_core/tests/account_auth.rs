#![cfg(all(feature = "test-hooks", debug_assertions))]
use chat_core::account::{
    AccountHandle, AccountServices, AccountView, DeviceKind, Generation, IdentityRecord, Lookup,
    PeerId, PublicationState, RecordBackend, RecordDevice, RecordFuture, Secret32, StoreId,
    clock::FakeClock,
    derive_account, derive_device, record_packet, sign_cert,
    storage::{KeyProtector, Store, StoredPlaintext},
};
use chat_core::{
    CoreConfig, CoreError, CoreEvent, CoreSlot, ErrorCode, EventBus, EventSink, NetworkOp,
    NetworkReply,
};
use hkdf::Hkdf;
use pkarr::SignedPacket;
use sha2::Sha256;
use std::{
    collections::BTreeMap,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};
use zeroize::Zeroizing;
#[allow(dead_code)]
#[path = "support/account_store.rs"]
mod support;
#[path = "support/online.rs"]
mod online;
const NOW: u64 = 1_800_000_000;
#[derive(Default)]
struct Backend {
    packets: Mutex<BTreeMap<PeerId, SignedPacket>>,
    offline: AtomicBool,
    capture: Mutex<Option<(Vec<chat_core::storage_fixture::Handle>, chat_core::account::InstallationId)>>,
    observed: Mutex<Vec<Vec<chat_core::account::RevokeIntent>>>,
    publish_error: Mutex<Option<ErrorCode>>,
    publishes: Mutex<Vec<SignedPacket>>,
    hold: Mutex<Option<Arc<Held>>>,
    /// The peers looked up, in order.
    lookups: Mutex<Vec<PeerId>>,
    /// What every lookup finds, whatever was put since.
    stale: Mutex<Option<SignedPacket>>,
}
/// Lookups of `peer`'s record notify `entered`, then wait until `release` is notified.
struct Held {
    peer: PeerId,
    entered: tokio::sync::Notify,
    release: tokio::sync::Notify,
}
impl RecordBackend for Backend {
    fn lookup(&self, peer: PeerId) -> RecordFuture<'_, Lookup> {
        self.lookups.lock().unwrap().push(peer);
        Box::pin(async move {
            let held = self
                .hold
                .lock()
                .unwrap()
                .clone()
                .filter(|held| held.peer == peer);
            if let Some(held) = held {
                held.entered.notify_one();
                held.release.notified().await;
            }
            if self.offline.load(Ordering::SeqCst) {
                return Err(CoreError::new(
                    ErrorCode::RecordUnavailable,
                    "offline fixture",
                ));
            }
            if let Some(stale) = self.stale.lock().unwrap().clone() {
                return Ok(Lookup::Found(stale));
            }
            Ok(self
                .packets
                .lock()
                .unwrap()
                .get(&peer)
                .cloned()
                .map(Lookup::Found)
                .unwrap_or(Lookup::CompletedAbsent))
        })
    }
    fn publish<'a>(&'a self, packet: &'a SignedPacket) -> RecordFuture<'a, ()> {
        Box::pin(async move {
            self.publishes.lock().unwrap().push(packet.clone());
            if let Some(code) = *self.publish_error.lock().unwrap() {
                return Err(CoreError::new(code, "injected publish failure"));
            }
            let capture = self.capture.lock().unwrap().clone();
            if let Some((handles, target)) = capture {
                let mut observed = Vec::new();
                for handle in handles {
                    observed.push(durable_tombstones(&handle).await);
                }
                assert!(
                    observed.iter().all(|intents| intents
                        .iter()
                        .any(|intent| intent.target_installation == target)),
                    "public mutation preceded durable receipt"
                );
                *self.observed.lock().unwrap() = observed;
            }
            let peer = PeerId(packet.as_bytes()[..32].try_into().unwrap());
            self.packets.lock().unwrap().insert(peer, packet.clone());
            Ok(())
        })
    }
}
#[derive(Default)]
struct Events(Mutex<Vec<CoreEvent>>);
impl EventSink for Events {
    fn send(&self, event: CoreEvent) -> bool {
        self.0.lock().unwrap().push(event);
        true
    }
}
struct Fixture {
    // Rust drops fields in declaration order; join SQL stop before TempDir cleanup.
    _sql: sql_store::Store,
    _dir: tempfile::TempDir,
    slot: CoreSlot,
    account: AccountHandle,
    peer: PeerId,
    clock: Arc<FakeClock>,
    events: Arc<Events>,
}
fn packet(
    account_seed: u8,
    device_seeds: &[u8],
    generation: u8,
    issued: u64,
    expires: u64,
    sequence: u64,
) -> SignedPacket {
    let keys = derive_account(&Secret32::from([account_seed; 32])).unwrap();
    let mut devices: Vec<_> = device_seeds
        .iter()
        .map(|seed| {
            let d = derive_device(Secret32::from([*seed; 32])).unwrap();
            RecordDevice {
                installation_id: d.installation_id(),
                transport_public_key: d.transport_public_key(),
                kind: DeviceKind::Desktop,
            }
        })
        .collect();
    devices.sort_by_key(|d| d.installation_id);
    record_packet(
        &keys,
        &IdentityRecord {
            generation: Generation([generation; 16]),
            issued_at: issued,
            expires_at: expires,
            devices,
        },
        sequence,
    )
    .unwrap()
}
impl Fixture {
    async fn new(seed: u8, device_seed: u8, signed: &SignedPacket, backend: Arc<Backend>) -> Self {
        Self::with_protector(seed, device_seed, signed, backend, support::protector()).await
    }
    async fn with_protector(
        seed: u8,
        device_seed: u8,
        signed: &SignedPacket,
        backend: Arc<Backend>,
        protector: Arc<dyn KeyProtector>,
    ) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let keys = derive_account(&Secret32::from([seed; 32])).unwrap();
        let peer = keys.peer_id();
        let device = derive_device(Secret32::from([device_seed; 32])).unwrap();
        let cert = sign_cert(&keys, &device, DeviceKind::Desktop, NOW).unwrap();
        let record = chat_core::account::parse_record(signed, peer, NOW).unwrap();
        let seq = u64::from_be_bytes(signed.as_bytes()[96..104].try_into().unwrap());
        let mut records = minicbor::Encoder::new(Vec::new());
        records
            .array(9)
            .unwrap()
            .u8(1)
            .unwrap()
            .bytes(&record.generation.0)
            .unwrap()
            .u8(2)
            .unwrap()
            .u64(seq)
            .unwrap()
            .u64(seq)
            .unwrap()
            .bytes(signed.as_bytes())
            .unwrap()
            .null()
            .unwrap()
            .array(0)
            .unwrap()
            .array(0)
            .unwrap();
        let mut identity = Zeroizing::new([0; 32]);
        Hkdf::<Sha256>::new(Some(b"ChatProject/account-keys/v1"), &[seed; 32])
            .expand(b"identity-ed25519", &mut *identity)
            .unwrap();
        let mut payload = minicbor::Encoder::new(Vec::new());
        payload
            .array(11)
            .unwrap()
            .u8(1)
            .unwrap()
            .u8(1)
            .unwrap()
            .bytes(&*identity)
            .unwrap()
            .bytes(&[device_seed; 32])
            .unwrap()
            .bytes(&cert.to_bytes())
            .unwrap()
            .u64(1)
            .unwrap()
            .u8(0)
            .unwrap()
            .bytes(&records.into_writer())
            .unwrap()
            .bytes(&[0x80])
            .unwrap()
            .bytes(&[0x80])
            .unwrap()
            .bytes(&[0x83,1,0x80,0xf6])
            .unwrap();
        {
            let mut store = Store::open(dir.path(), protector.clone()).unwrap();
            store
                .commit(&StoredPlaintext {
                    installation: device.installation_id().0,
                    payload: Zeroizing::new(payload.into_writer()),
                })
                .unwrap();
        }
        let slot = CoreSlot::new();
        let bus = EventBus::new();
        let events = Arc::new(Events::default());
        bus.subscribe(events.clone());
        slot.start(
            CoreConfig {
                data_dir: dir.path().into(),
            },
            &bus,
        )
        .unwrap();
        let network = slot.network().unwrap();
        network.configure_local(None).await.unwrap();
        let clock = Arc::new(FakeClock::new(NOW, 0));
        let account = slot
            .open_account_with_services(protector, AccountServices::new(backend, clock.clone()))
            .unwrap();
        tokio::time::timeout(Duration::from_secs(10), async {
            while account.lifecycle_status() == 1 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        assert_eq!(account.lifecycle_status(), 0);
        account.snapshot().await.unwrap();
        online::go_online(&network).await;
        Self {
            _sql: sql_store::Store::from_fixture(account.storage_test_fixture()),
            _dir: dir,
            slot,
            account,
            peer,
            clock,
            events,
        }
    }
    async fn route(&self, other: &Self) {
        let NetworkReply::Info(info) = other
            .slot
            .network()
            .unwrap()
            .execute(NetworkOp::Info)
            .await
            .unwrap()
        else {
            panic!()
        };
        self.slot
            .network()
            .unwrap()
            .account_target_for_test(info.ticket.unwrap())
            .await
            .unwrap();
    }
    async fn view(&self) -> AccountView {
        self.account.snapshot().await.unwrap()
    }
}
async fn pair() -> (Fixture, Fixture, Arc<Backend>) {
    pair_with(packet(1, &[11], 1, NOW, NOW + 600, NOW * 1_000_000)).await
}
/// `pair` with A's record `a`.
async fn pair_with(a: SignedPacket) -> (Fixture, Fixture, Arc<Backend>) {
    let b = packet(2, &[12], 2, NOW, NOW + 600, NOW * 1_000_000);
    let backend = Arc::new(Backend {
        packets: Mutex::new(BTreeMap::new()),
        offline: AtomicBool::new(false),
        capture: Mutex::new(None),
        observed: Mutex::new(vec![]),
        ..Default::default()
    });
    for (seed, p) in [(1, a.clone()), (2, b.clone())] {
        backend.packets.lock().unwrap().insert(
            derive_account(&Secret32::from([seed; 32]))
                .unwrap()
                .peer_id(),
            p,
        );
    }
    let a = Fixture::new(1, 11, &a, backend.clone()).await;
    let b = Fixture::new(2, 12, &b, backend.clone()).await;
    a.route(&b).await;
    b.route(&a).await;
    (a, b, backend)
}
#[tokio::test]
async fn fixture_drop_closes_sql_before_owned_tempdir_with_capture_handles() {
    let signed = packet(4, &[31], 4, NOW, NOW + 600, NOW * 1_000_000);
    let backend = Arc::new(Backend::default());
    let fixture = Fixture::new(4, 31, &signed, backend.clone()).await;
    let path = fixture._dir.path().canonicalize().unwrap();
    let storage = fixture.account.storage_test_fixture();
    let installation = fixture.view().await.installation.unwrap();
    *backend.capture.lock().unwrap() = Some((
        vec![storage.handle.clone()],
        installation,
    ));
    drop(fixture);
    let observed = (storage.live_connections(), path.exists());
    if observed.1 {
        // RED cleanup owns only this exact TempDir; never scan/delete other roots.
        storage.close().await;
        let resolved = path.canonicalize().unwrap();
        let temp_root = std::env::temp_dir().canonicalize().unwrap();
        assert!(resolved == path && resolved.starts_with(&temp_root) && resolved != temp_root);
        std::fs::remove_dir_all(resolved).unwrap();
    }
    assert_eq!(observed, (0, false), "fixture SQL/root outlived its owner");
}
#[tokio::test]
async fn valid_cert_actual_endpoint_installation_proof_required() {
    let (a, b, _) = pair().await;
    a.account.connect_account(b.peer).await.unwrap();
    assert!(
        a.events
            .0
            .lock()
            .unwrap()
            .iter()
            .any(|e| matches!(e, CoreEvent::AccountAuthChanged { ready: true, .. }))
    );
}

#[tokio::test]
async fn handshake_changed_signed_record_restricts_live_grant_durably() {
    for fail_store in [false, true] {
    let own = packet(1, &[11], 1, NOW, NOW + 600, NOW * 1_000_000);
    let old = packet(2, &[12, 13], 2, NOW, NOW + 600, NOW * 1_000_000);
    let changed = packet(2, &[13], 2, NOW + 1, NOW + 601, (NOW + 1) * 1_000_000);
    let backend = Arc::new(Backend::default());
    let newer = Arc::new(Backend::default());
    let ap = derive_account(&Secret32::from([1; 32])).unwrap().peer_id();
    let bp = derive_account(&Secret32::from([2; 32])).unwrap().peer_id();
    for (target, remote) in [(&backend, &old), (&newer, &changed)] {
        target.packets.lock().unwrap().insert(ap, own.clone());
        target.packets.lock().unwrap().insert(bp, remote.clone());
    }
    let a = Fixture::new(1, 11, &own, backend.clone()).await;
    let b = Fixture::new(2, 12, &old, backend.clone()).await;
    let c = Fixture::new(2, 13, &changed, newer).await;
    a.route(&b).await;
    b.route(&a).await;
    c.route(&a).await;
    a.account.connect_account(bp).await.unwrap();
    backend.offline.store(true, Ordering::SeqCst);
    if fail_store { a.account.storage_test_fixture().fault(chat_core::storage_fixture::CommitFault::BeforeCommit).await; }
    assert!(c.account.connect_account(ap).await.is_err());
    a.account.snapshot().await.unwrap();
    assert!(a.events.0.lock().unwrap().iter().any(|e| matches!(e, CoreEvent::AccountAuthChanged { ready: false, .. })), "signed handshake evidence did not restrict old grant");
    if fail_store {
        assert_eq!(a.view().await.phase, chat_core::account::AccountPhase::Locked);
        assert!(a.account.connect_account(bp).await.is_err());
    } else {
        reload(&a).await;
        assert!(a.account.connect_account(bp).await.is_err(), "removed device authorized via stale cache after restart");
    }
    }
}
#[tokio::test]
async fn cached_unexpired_allows_new_proof_but_not_mutation() {
    let (a, b, backend) = pair().await;
    // B keeps A's record past a session only for a contact.
    b.account.contact_test_add(a.peer).await.unwrap();
    a.account.connect_account(b.peer).await.unwrap();
    backend.offline.store(true, Ordering::SeqCst);
    // `connect_account` dials only devices without a ready session: close B's for a new proof.
    let ib = b.view().await.installation.unwrap();
    a.account.mls_test_close_session(ib).await.unwrap();
    a.account.connect_account(b.peer).await.unwrap();
    assert!(
        a.events
            .0
            .lock()
            .unwrap()
            .iter()
            .any(|e| matches!(e, CoreEvent::AccountCacheUsed { .. }))
    );
    assert!(a.view().await.remote_records.iter().any(|r| r.peer == b.peer && r.cached), "cache provenance missing from coherent snapshot");
    backend.offline.store(false, Ordering::SeqCst);
    a.account.refresh_record(b.peer).await.unwrap();
    assert!(a.view().await.remote_records.iter().all(|r| !r.cached), "fresh lookup retained stale cache warning");
    let local = (a.view().await).installation.unwrap();
    assert!(b.account.revoke_device(local).await.is_err());
}
#[tokio::test]
async fn expiry_restricts_then_new_proof() {
    let (a, b, backend) = pair().await;
    a.account.connect_account(b.peer).await.unwrap();
    a.clock.set_unix_seconds(NOW + 600);
    b.clock.set_unix_seconds(NOW + 600);
    assert!(a.account.connect_account(b.peer).await.is_err());
    let restricted = || {
        a.events
            .0
            .lock()
            .unwrap()
            .iter()
            .filter(|e| matches!(e, CoreEvent::AccountAuthChanged { ready: false, .. }))
            .count()
    };
    let count = restricted();
    assert!(count > 0);
    a.clock.set_unix_seconds(NOW);
    assert!(a.account.connect_account(PeerId([0; 32])).await.is_err());
    a.clock.set_unix_seconds(NOW + 600);
    assert!(a.account.connect_account(b.peer).await.is_err());
    assert_eq!(
        restricted(),
        count,
        "clock rollback must not resurrect a grant without proof"
    );
    backend.packets.lock().unwrap().remove(&a.peer);
    backend.packets.lock().unwrap().remove(&b.peer);
    a.account.refresh_record(a.peer).await.unwrap();
    a.account.refresh_record(a.peer).await.unwrap();
    b.account.refresh_record(b.peer).await.unwrap();
    b.account.refresh_record(b.peer).await.unwrap();
    a.account.connect_account(b.peer).await.unwrap();
}
#[tokio::test]
async fn removal_generation_conflict_invalidates_existing_grants() {
    let (a, b, backend) = pair().await;
    a.account.connect_account(b.peer).await.unwrap();
    backend.packets.lock().unwrap().insert(
        b.peer,
        packet(2, &[12], 8, NOW + 1, NOW + 601, (NOW + 1) * 1_000_000),
    );
    assert!(a.account.refresh_record(b.peer).await.is_err());
    assert!(a.account.connect_account(b.peer).await.is_err());
    assert!(
        a.events
            .0
            .lock()
            .unwrap()
            .iter()
            .any(|e| matches!(e, CoreEvent::AccountAuthChanged { ready: false, .. }))
    );
}
#[tokio::test]
async fn own_removal_stops_account_activity() {
    let (a, b, backend) = pair().await;
    a.account.connect_account(b.peer).await.unwrap();
    backend.packets.lock().unwrap().insert(
        a.peer,
        packet(1, &[19], 1, NOW + 1, NOW + 601, (NOW + 1) * 1_000_000),
    );
    assert!(a.account.refresh_record(a.peer).await.is_err());
    assert!(a.account.connect_account(b.peer).await.is_err());
}

async fn durable_snapshot(handle: &chat_core::storage_fixture::Handle) -> StoredPlaintext {
    handle.load_account().await.unwrap().unwrap()
}
async fn durable_tombstones(handle: &chat_core::storage_fixture::Handle) -> Vec<chat_core::account::RevokeIntent> {
    tombstones(durable_snapshot(handle).await)
}
fn tombstones(state: StoredPlaintext) -> Vec<chat_core::account::RevokeIntent> {
    let mut d = minicbor::Decoder::new(&state.payload);
    assert_eq!(d.array().unwrap(), Some(11));
    for _ in 0..7 {
        d.skip().unwrap();
    }
    let mut records = minicbor::Decoder::new(d.bytes().unwrap());
    // The device that took the notice has a mark too.
    assert!(matches!(records.array().unwrap(), Some(9 | 10)));
    for _ in 0..7 {
        records.skip().unwrap();
    }
    let count = records.array().unwrap().unwrap();
    (0..count)
        .map(|_| chat_core::account::RevokeIntent::from_bytes(records.bytes().unwrap()).unwrap())
        .collect()
}
#[tokio::test]
async fn real_revoke_closes_target_then_confirms_remaining_peer_before_public_mutation() {
    let signed = packet(3, &[21, 22, 23], 3, NOW, NOW + 600, NOW * 1_000_000);
    let peer = derive_account(&Secret32::from([3; 32])).unwrap().peer_id();
    let backend = Arc::new(Backend {
        packets: Mutex::new(BTreeMap::from([(peer, signed.clone())])),
        offline: AtomicBool::new(false),
        capture: Mutex::new(None),
        observed: Mutex::new(vec![]),
        ..Default::default()
    });
    let a = Fixture::new(3, 21, &signed, backend.clone()).await;
    let b = Fixture::new(3, 22, &signed, backend.clone()).await;
    let c = Fixture::new(3, 23, &signed, backend.clone()).await;
    // The three are devices of one account: B's own-device sync (M6) would use its store too.
    b.account.mailbox_test_hold(true).await.unwrap();
    b.route(&a).await;
    b.route(&c).await;
    c.route(&a).await;
    c.route(&b).await;
    a.route(&b).await;
    a.route(&c).await;
    // Connect both peers to the owner explicitly via test-local address selection.
    b.account.connect_account(peer).await.unwrap();
    c.account.connect_account(peer).await.unwrap();
    a.account.connect_account(peer).await.unwrap();
    let target = c.view().await.installation.unwrap();
    *backend.capture.lock().unwrap() =
        Some((vec![a.account.storage_test_fixture().handle, b.account.storage_test_fixture().handle], target));
    // The capacity check below must see B persisting the revoke, not B's own upkeep reading
    // its store: hold B's message scheduler and Commit/Welcome deliveries, then let B run the
    // upkeep tick its new sessions call for (a changed session set reads the group list) and
    // wait for it to end (the wake runs before the next command). B is then idle.
    b.account.message_test_hold_scheduler(true).await.unwrap();
    b.account.mls_test_hold_delivery(true).await.unwrap();
    b.clock.advance_monotonic_ms(0);
    b.account.mls_test_sent_frames().await.unwrap();
    let sql = b.account.storage_test_fixture();
    let pause = sql.pause().await;
    pause.wait_entered().await;
    let owner = a.account.clone();
    let revoke = tokio::spawn(async move { owner.revoke_device(target).await });
    tokio::time::timeout(Duration::from_secs(5), async {
        while sql.remaining_capacity() == 32 { tokio::task::yield_now().await; }
    }).await.unwrap();
    assert!(a.events.0.lock().unwrap().iter().any(|event| matches!(event,
        CoreEvent::AccountAuthChanged { installation_id, ready: false, .. }
        if installation_id == &target.to_string())), "receiver persistence started before sender closed the target");
    assert!(!revoke.is_finished());
    pause.release();
    revoke.await.unwrap().unwrap();
    assert_eq!(backend.observed.lock().unwrap().len(), 2);
    assert_eq!(a.view().await.publication.pending_notifications.len(), 0);
    assert_eq!(
        durable_tombstones(&b.account.storage_test_fixture().handle).await[0].target_installation,
        target
    );
    assert!(a.events.0.lock().unwrap().iter().any(|event|matches!(event,CoreEvent::AccountAuthChanged{installation_id,ready:false,..} if installation_id==&target.to_string())));
}
fn derive_seed(seed: u8, salt: &[u8], label: &[u8]) -> [u8; 32] {
    let mut out = [0; 32];
    Hkdf::<Sha256>::new(Some(salt), &[seed; 32])
        .expand(label, &mut out)
        .unwrap();
    out
}
fn control(kind: u8, payload: &[u8]) -> Vec<u8> {
    let mut e = minicbor::Encoder::new(Vec::new());
    e.array(3).unwrap().u8(1).unwrap().u8(kind).unwrap();
    if kind == 0 {
        let mut bytes = e.into_writer();
        bytes.extend(payload);
        bytes
    } else {
        e.bytes(payload).unwrap();
        e.into_writer()
    }
}
async fn send_control(send: &mut iroh::endpoint::SendStream, body: &[u8]) {
    send.write_all(&(body.len() as u32).to_be_bytes())
        .await
        .unwrap();
    send.write_all(body).await.unwrap();
}
async fn read_control(recv: &mut iroh::endpoint::RecvStream) -> Vec<u8> {
    let mut len = [0; 4];
    recv.read_exact(&mut len).await.unwrap();
    let n = u32::from_be_bytes(len) as usize;
    assert!(n <= 65536);
    let mut body = vec![0; n];
    recv.read_exact(&mut body).await.unwrap();
    body
}
fn hello_parts(
    bytes: &[u8],
) -> (
    PeerId,
    Generation,
    chat_core::account::InstallationCert,
    [u8; 32],
) {
    let mut d = minicbor::Decoder::new(bytes);
    assert_eq!(d.array().unwrap(), Some(3));
    assert_eq!(d.u8().unwrap(), 1);
    assert_eq!(d.u8().unwrap(), 0);
    assert_eq!(d.array().unwrap(), Some(5));
    assert_eq!(d.u8().unwrap(), 1);
    let peer = PeerId(d.bytes().unwrap().try_into().unwrap());
    let generation = Generation(d.bytes().unwrap().try_into().unwrap());
    let begin = d.position();
    d.skip().unwrap();
    let cert =
        chat_core::account::InstallationCert::from_bytes(&bytes[begin..d.position()]).unwrap();
    let nonce = d.bytes().unwrap().try_into().unwrap();
    (peer, generation, cert, nonce)
}
#[tokio::test]
async fn replay_other_connection_role_nonce_rejected() {
    use ed25519_dalek::{Signer, SigningKey};
    for mode in ["replay", "role", "nonce", "identity_key", "endpoint", "record_signature", "record_malformed"] {
        let a_packet = packet(1, &[11], 1, NOW, NOW + 600, NOW * 1_000_000);
        let b_packet = packet(2, &[12], 2, NOW, NOW + 600, NOW * 1_000_000);
        let a_peer = derive_account(&Secret32::from([1; 32])).unwrap().peer_id();
        let b_keys = derive_account(&Secret32::from([2; 32])).unwrap();
        let b_peer = b_keys.peer_id();
        let backend = Arc::new(Backend {
            packets: Mutex::new(BTreeMap::from([
                (a_peer, a_packet.clone()),
                (b_peer, b_packet.clone()),
            ])),
            offline: AtomicBool::new(false),
            capture: Mutex::new(None),
            observed: Mutex::new(vec![]),
            ..Default::default()
        });
        let a = Fixture::new(1, 11, &a_packet, backend).await;
        let raw = iroh::Endpoint::builder(iroh::endpoint::presets::Minimal)
            .secret_key(iroh::SecretKey::from_bytes(&derive_seed(
                12,
                b"ChatProject/device-keys/v1",
                b"transport-ed25519",
            )))
            .relay_mode(iroh::RelayMode::Disabled)
            .alpns(vec![b"chatproject/account/1".to_vec()])
            .bind()
            .await
            .unwrap();
        let addresses = raw.bound_sockets().into_iter().map(|mut socket| {
            if socket.ip().is_unspecified() {
                socket.set_ip(if socket.is_ipv4() {
                    std::net::Ipv4Addr::LOCALHOST.into()
                } else {
                    std::net::Ipv6Addr::LOCALHOST.into()
                });
            }
            iroh::TransportAddr::Ip(socket)
        });
        let ticket = iroh_tickets::endpoint::EndpointTicket::new(iroh::EndpointAddr::from_parts(
            raw.id(),
            addresses,
        ))
        .to_string();
        a.slot
            .network()
            .unwrap()
            .account_target_for_test(ticket)
            .await
            .unwrap();
        let b_device = derive_device(Secret32::from(
            [if mode == "endpoint" { 13 } else { 12 }; 32],
        ))
        .unwrap();
        let cert = sign_cert(&b_keys, &b_device, DeviceKind::Desktop, NOW).unwrap();
        let endpoint = raw.clone();
        let task = tokio::spawn(async move {
            let mut previous = None;
            let mut connections = vec![];
            for attempt in 0..if mode == "replay" { 2 } else { 1 } {
                let conn = endpoint.accept().await.unwrap().await.unwrap();
                let (mut send, mut recv) = conn.accept_bi().await.unwrap();
                let hello = read_control(&mut recv).await;
                let mut remote = hello_parts(&hello);
                let own_nonce = [44; 32];
                let mut e = minicbor::Encoder::new(Vec::new());
                e.array(5)
                    .unwrap()
                    .u8(1)
                    .unwrap()
                    .bytes(&b_peer.0)
                    .unwrap()
                    .bytes(&[2; 16])
                    .unwrap();
                let mut own = e.into_writer();
                own.extend(cert.to_bytes());
                minicbor::Encoder::new(&mut own).bytes(&own_nonce).unwrap();
                send_control(&mut send, &control(0, &own)).await;
                if mode == "endpoint" {
                    connections.push(conn);
                    break;
                }
                let _ = read_control(&mut recv).await;
                if mode.starts_with("record_") {
                    let mut invalid = b_packet.as_bytes().to_vec();
                    if mode == "record_signature" { invalid[32] ^= 1; } else { invalid.truncate(20); }
                    send_control(&mut send, &control(2, &invalid)).await;
                    connections.push(conn);
                    break;
                }
                send_control(&mut send, &control(2, b_packet.as_bytes())).await;
                if mode == "nonce" {
                    remote.3[0] ^= 1;
                }
                let own = (b_peer, Generation([2; 16]), cert.clone(), own_nonce);
                let roles = if mode == "role" {
                    [&own, &remote]
                } else {
                    [&remote, &own]
                };
                let mut e = minicbor::Encoder::new(Vec::new());
                e.array(3).unwrap().u8(1).unwrap();
                for (p, g, c, n) in roles {
                    e.array(6)
                        .unwrap()
                        .bytes(&p.0)
                        .unwrap()
                        .bytes(&c.transport_public_key)
                        .unwrap()
                        .bytes(&c.installation_id.0)
                        .unwrap()
                        .bytes(&c.hash())
                        .unwrap()
                        .bytes(&g.0)
                        .unwrap()
                        .bytes(n)
                        .unwrap();
                }
                let context = e.into_writer();
                let mut exporter = [0; 32];
                conn.export_keying_material(
                    &mut exporter,
                    b"ChatProject/account-exporter/v1",
                    &context,
                )
                .unwrap();
                let mut message = b"ChatProject/account-auth/v1".to_vec();
                message.extend(context);
                message.extend(exporter);
                let key = if mode == "identity_key" {
                    derive_seed(2, b"ChatProject/account-keys/v1", b"identity-ed25519")
                } else {
                    derive_seed(12, b"ChatProject/device-keys/v1", b"installation-ed25519")
                };
                let sig = if attempt == 1 {
                    previous.unwrap()
                } else {
                    SigningKey::from_bytes(&key).sign(&message).to_bytes()
                };
                previous = Some(sig);
                let _ = read_control(&mut recv).await;
                send_control(&mut send, &control(1, &sig)).await;
                let _ = send.finish();
                connections.push(conn);
            }
            connections
        });
        if mode == "replay" {
            a.account.connect_account(b_peer).await.unwrap();
            // `connect_account` dials only devices without a ready session: close B's so the
            // next one makes a second proof.
            let ib = derive_device(Secret32::from([12; 32])).unwrap().installation_id();
            a.account.mls_test_close_session(ib).await.unwrap();
        }
        assert!(
            a.account.connect_account(b_peer).await.is_err(),
            "accepted {mode}"
        );
        task.await.unwrap();
        assert!(a.view().await.remote_records.iter().all(|r| r.conflict.is_none()), "invalid evidence poisoned {mode}");
        raw.close().await;
    }
}

#[tokio::test]
async fn remote_high_water_conflict_survives_store_reload() {
    let (a, b, backend) = pair().await;
    a.account.connect_account(b.peer).await.unwrap();
    let old = backend
        .packets
        .lock()
        .unwrap()
        .get(&b.peer)
        .unwrap()
        .clone();
    backend.packets.lock().unwrap().insert(
        b.peer,
        packet(2, &[12], 9, NOW + 1, NOW + 601, (NOW + 1) * 1_000_000),
    );
    assert!(a.account.refresh_record(b.peer).await.is_err());
    a.account.request_suspend();
    tokio::time::timeout(Duration::from_secs(10), async {
        while a.account.lifecycle_status() == 1 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    backend.packets.lock().unwrap().insert(b.peer, old);
    a.account.request_resume();
    tokio::time::timeout(Duration::from_secs(10), async {
        while a.account.lifecycle_status() == 1 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    a.account.snapshot().await.unwrap();
    assert!(a.account.connect_account(b.peer).await.is_err());
}

#[tokio::test]
async fn explicit_remote_review_recovers_membership_and_generation_without_old_device() {
    for generation in [2, 9] {
        let (a, b, backend) = pair().await;
        let invite = b.account.create_invite(Some("peer".into())).await.unwrap();
        a.account.accept_invite(invite, "peer".into(), None).await.unwrap();
        a.account.confirm_safety(b.peer, chat_core::account::safety_digest(a.peer, b.peer)).await.unwrap();
        a.account.connect_account(b.peer).await.unwrap();
        let old = backend.packets.lock().unwrap().get(&b.peer).unwrap().clone();
        let next = packet(2, &[13], generation, NOW + 1, NOW + 601, (NOW + 1) * 1_000_000);
        backend.packets.lock().unwrap().insert(b.peer, next.clone());
        // Only another generation is for the user to look at.
        let asks = generation != 2;
        assert_eq!(a.account.refresh_record(b.peer).await.is_err(), asks);
        reload(&a).await;
        let hash = chat_core::account::record_hash(&next);
        let view = a.view().await;
        let conflict = view.remote_records.iter().find(|r| r.peer == b.peer).unwrap();
        assert_eq!(conflict.conflict_hash, asks.then_some(hash));
        if asks {
            assert_eq!(conflict.conflict.as_ref().unwrap().generation, Generation([generation; 16]));
            a.account.confirm_remote_record(b.peer, hash).await.unwrap();
        }
        assert!(a.account.contacts().await.unwrap()[0].device_unverified);
        a.slot.network().unwrap().execute(NetworkOp::Start).await.unwrap();
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                if let NetworkReply::Info(info) = a.slot.network().unwrap().execute(NetworkOp::Info).await.unwrap()
                    && info.ticket.is_some() { break; }
                tokio::task::yield_now().await;
            }
        }).await.unwrap();
        let c = Fixture::new(2, 13, &next, backend.clone()).await;
        a.route(&c).await;
        c.route(&a).await;
        a.account.connect_account(b.peer).await.unwrap();
        let contact = a.account.contacts().await.unwrap().remove(0);
        assert!(contact.verified && contact.new_device && !contact.device_unverified);
        backend.packets.lock().unwrap().insert(b.peer, old.clone());
        a.account.refresh_record(b.peer).await.unwrap();
        assert!(a.account.confirm_remote_record(b.peer, chat_core::account::record_hash(&old)).await.is_err());
        backend.packets.lock().unwrap().insert(b.peer, next.clone());
        a.account.refresh_record(b.peer).await.unwrap();
        a.account.confirm_remote_record(b.peer, hash).await.unwrap();
        let newest = packet(2, &[14], generation, NOW + 2, NOW + 602, (NOW + 2) * 1_000_000);
        backend.packets.lock().unwrap().insert(b.peer, newest);
        assert!(a.account.confirm_remote_record(b.peer, hash).await.is_err());
        backend.offline.store(true, Ordering::SeqCst);
        assert!(a.account.connect_account(b.peer).await.is_err());
        assert!(b.account.connect_account(a.peer).await.is_err());
    }
}

#[tokio::test]
async fn remote_review_rejects_absent_expired_future_and_preserves_floor() {
    for mode in ["absent", "expired", "future"] {
        let (a, b, backend) = pair().await;
        a.account.connect_account(b.peer).await.unwrap();
        let next = packet(2, &[13], 9, NOW + 1, NOW + 601, (NOW + 1) * 1_000_000);
        backend.packets.lock().unwrap().insert(b.peer, next.clone());
        assert!(a.account.refresh_record(b.peer).await.is_err());
        let hash = chat_core::account::record_hash(&next);
        match mode {
            "absent" => { backend.packets.lock().unwrap().remove(&b.peer); }
            "expired" => a.clock.set_unix_seconds(NOW + 602),
            _ => { backend.packets.lock().unwrap().insert(b.peer, packet(2, &[13], 9, NOW + 600, NOW + 1200, (NOW + 600) * 1_000_000)); }
        }
        assert!(a.account.confirm_remote_record(b.peer, hash).await.is_err(), "accepted {mode}");
        backend.offline.store(true, Ordering::SeqCst);
        assert!(a.account.connect_account(b.peer).await.is_err());
        assert!(a.view().await.remote_records.iter().any(|r| r.peer == b.peer && r.conflict.is_some()));
    }
}
#[tokio::test]
async fn previous_array8_9_and10_snapshots_are_rejected_without_file_mutation() {
    for field_count in [8, 9, 10] {
        let (a, _b, _backend) = pair().await;
        a.account.request_suspend();
        tokio::time::timeout(Duration::from_secs(10), async {
            while a.account.lifecycle_status() == 1 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        let path = a._dir.path().to_path_buf();
        drop(a.account);
        drop(a.slot);
        drop(a._sql);
        let mut store = sql_store::Store::open(&path, support::protector()).unwrap();
        let mut state = store.load().unwrap().unwrap();
        let mut d = minicbor::Decoder::new(&state.payload);
        d.array().unwrap();
        for _ in 0..field_count {
            d.skip().unwrap();
        }
        let end = d.position();
        state.payload.truncate(end);
        state.payload[0] = 0x80 + field_count;
        drop(store);
        let legacy = tempfile::tempdir().unwrap();
        let path = legacy.path().to_owned();
        Store::open(&path, support::protector()).unwrap().commit(&state).unwrap();
        let before = std::fs::read(path.join("account.bin")).unwrap();
        let slot = CoreSlot::new();
        slot.start(
            CoreConfig {
                data_dir: path.clone(),
            },
            &EventBus::new(),
        )
        .unwrap();
        slot.network().unwrap().configure_local(None).await.unwrap();
        let backend = Arc::new(Backend {
            packets: Mutex::new(BTreeMap::new()),
            offline: AtomicBool::new(true),
            capture: Mutex::new(None),
            observed: Mutex::new(vec![]),
            ..Default::default()
        });
        assert!(
            slot.open_account_with_services(
                support::protector(),
                AccountServices::new(backend, Arc::new(FakeClock::new(NOW, 0)))
            )
            .is_err()
        );
        assert_eq!(std::fs::read(path.join("account.bin")).unwrap(), before);
    }
}
#[tokio::test]
async fn lifecycle_suspend_invalidates_ready_event_and_cancels_account_work() {
    let (a, b, _) = pair().await;
    a.account.connect_account(b.peer).await.unwrap();
    a.account.request_suspend();
    tokio::time::timeout(Duration::from_secs(10), async {
        while a.account.lifecycle_status() == 1 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert!(a.account.connect_account(b.peer).await.is_err());
    assert!(
        a.events
            .0
            .lock()
            .unwrap()
            .iter()
            .any(|e| matches!(e, CoreEvent::AccountAuthChanged { ready: false, .. }))
    );
}
#[tokio::test]
async fn expired_session_accepts_public_record_sync_without_mutation_or_grant() {
    let signed = packet(4, &[31, 32], 4, NOW, NOW + 600, NOW * 1_000_000);
    let peer = derive_account(&Secret32::from([4; 32])).unwrap().peer_id();
    let backend = Arc::new(Backend {
        packets: Mutex::new(BTreeMap::from([(peer, signed.clone())])),
        offline: AtomicBool::new(false),
        capture: Mutex::new(None),
        observed: Mutex::new(vec![]),
        ..Default::default()
    });
    let a = Fixture::new(4, 31, &signed, backend.clone()).await;
    let b = Fixture::new(4, 32, &signed, backend.clone()).await;
    a.route(&b).await;
    b.route(&a).await;
    a.account.connect_account(peer).await.unwrap();
    // Expire an established session: local connect completion does not prove
    // the remote proof, grant installation and reader have completed.
    tokio::time::timeout(Duration::from_secs(5), async {
        for fixture in [&a, &b] {
            while !fixture.events.0.lock().unwrap().iter().any(|event| matches!(event,
                CoreEvent::AccountAuthChanged { ready: true, .. })) {
                tokio::task::yield_now().await;
            }
        }
    }).await.unwrap();
    a.clock.set_unix_seconds(NOW + 600);
    b.clock.set_unix_seconds(NOW + 600);
    backend.packets.lock().unwrap().remove(&peer);
    a.account.refresh_record(peer).await.unwrap();
    a.account.refresh_record(peer).await.unwrap();
    let expected = a.view().await.publication.accepted_hash;
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let view = b.view().await;
            if view.publication.accepted_hash == expected {
                assert_eq!(view.publication.pending_count, 0);
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert!(matches!(
        b.events
            .0
            .lock()
            .unwrap()
            .iter()
            .rev()
            .find(|e| matches!(e, CoreEvent::AccountAuthChanged { .. })),
        Some(CoreEvent::AccountAuthChanged { ready: false, .. })
    ));
    a.account.connect_account(peer).await.unwrap();
}

/// A lost phone found no record of its account, so it signed the list from before the revoke again.
/// It dials the PC with that, which has a session with the tablet.
#[tokio::test]
async fn an_own_record_with_a_revoked_device_is_no_conflict() {
    let network = |signed: &SignedPacket| {
        let peer = PeerId(signed.as_bytes()[..32].try_into().unwrap());
        Arc::new(Backend {
            packets: Mutex::new(BTreeMap::from([(peer, signed.clone())])),
            ..Default::default()
        })
    };
    let all = packet(4, &[31, 32, 33], 4, NOW, NOW + 600, NOW * 1_000_000);
    let backend = network(&all);
    let pc = Fixture::new(4, 31, &all, backend.clone()).await;
    let tablet = Fixture::new(4, 32, &all, backend).await;
    let (peer, target) = (pc.peer, derive_device(Secret32::from([33; 32])).unwrap());
    pc.route(&tablet).await;
    tablet.route(&pc).await;
    pc.account.connect_account(peer).await.unwrap();
    pc.account.revoke_device(target.installation_id()).await.unwrap();
    pc.account.refresh_record(peer).await.unwrap();
    let before = pc.view().await.publication;
    // The PC sends the new list on the session. A tablet that still shows the old one is refused.
    tokio::time::timeout(Duration::from_secs(5), async {
        while tablet.view().await.publication.accepted_hash != before.accepted_hash {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    pc.account.connect_account(peer).await.unwrap();
    let tablet_id = tablet.view().await.installation.unwrap();
    let sessions = async || {
        let (_, sessions) = pc.account.mls_test_sessions().await.unwrap();
        sessions.into_iter().map(|session| session.0).collect::<Vec<_>>()
    };
    assert_eq!(sessions().await, [tablet_id]);

    let dial = async |device: u8, devices: &[u8], later: u64| {
        let at = NOW + later;
        let signed = packet(4, devices, 4, at, at + 600, at * 1_000_000);
        shows(&pc, 4, device, &signed).await;
        pc.view().await.publication
    };
    for later in 100..103 {
        let after = dial(33, &[31, 32, 33], later).await;
        assert!(after == before, "the PC took the old list for news");
        assert_eq!(sessions().await, [tablet_id]);
    }
    // Nobody revoked this one. Whose it is, only the user can tell.
    let after = dial(34, &[31, 32, 34], 110).await;
    assert_eq!(after.state, chat_core::account::PublicationState::Conflict);
    assert!(after.conflict_hash.is_some() && after.observed_seq > before.observed_seq);
}

/// The tablet has a session with the PC and did not get the revoke of the phone. So it renews the
/// long list, and sends that on the session.
#[tokio::test]
async fn a_renewed_list_from_a_device_that_missed_the_revoke_is_no_conflict() {
    let all = packet(4, &[31, 32, 33], 4, NOW, NOW + 600, NOW * 1_000_000);
    let peer = derive_account(&Secret32::from([4; 32])).unwrap().peer_id();
    let backend = Arc::new(Backend {
        packets: Mutex::new(BTreeMap::from([(peer, all.clone())])),
        ..Default::default()
    });
    let pc = Fixture::new(4, 31, &all, backend).await;
    let (_tablet, conn) = raw_peer(&pc, 4, 32, all.clone()).await;
    let phone = derive_device(Secret32::from([33; 32])).unwrap().installation_id();
    let revoke = async {
        let (_send, mut recv) = conn.accept_bi().await.unwrap();
        // It is lost on the way: nobody answers.
        read_control(&mut recv).await;
    };
    let (revoked, ()) = tokio::join!(pc.account.revoke_device(phone), revoke);
    // The list went out without the answer.
    revoked.unwrap();
    assert_eq!(pc.view().await.publication.pending_notifications.len(), 1);
    let before = pc.view().await.publication;
    let tombstones = durable_tombstones(&pc.account.storage_test_fixture().handle).await;
    assert_eq!(tombstones[0].target_installation, phone);
    let (_, sessions) = pc.account.mls_test_sessions().await.unwrap();
    assert_eq!(sessions.len(), 1);

    let renewed = packet(4, &[31, 32, 33], 4, NOW + 100, NOW + 700, (NOW + 100) * 1_000_000);
    let (mut send, mut recv) = conn.open_bi().await.unwrap();
    send_control(&mut send, &control(2, renewed.as_bytes())).await;
    // It gets the PC's own record for it.
    let accepted = control(2, all.as_bytes());
    let answer = tokio::time::timeout(Duration::from_secs(10), read_control(&mut recv)).await;
    assert_eq!(answer.unwrap(), accepted);
    assert!(pc.view().await.publication == before, "the PC took the long list for news");
    assert_eq!(pc.account.mls_test_sessions().await.unwrap().1, sessions);
    assert!(conn.close_reason().is_none());

    // The notice comes again with the next look, before the list that it finds.
    let answers = async {
        // The PC also asks for what the tablet has (kind 18), which gets no answer here.
        let mut asked = vec![];
        loop {
            let (mut send, mut recv) = conn.accept_bi().await.unwrap();
            let body = read_control(&mut recv).await;
            if body == tombstones[0].to_frame()[4..] {
                send_control(&mut send, &body).await;
                break;
            }
            assert_eq!(body[2], 18, "the list came before the notice");
            asked.push((send, recv));
        }
        loop {
            let (send, mut recv) = conn.accept_bi().await.unwrap();
            let body = read_control(&mut recv).await;
            if body[2] == 2 {
                break body;
            }
            asked.push((send, recv));
        }
    };
    let (found, list) = tokio::join!(pc.account.refresh_record(peer), answers);
    found.unwrap();
    assert!(list == control(2, list_for(&pc, 4, 33).await.as_bytes()));
    let view = pc.view().await.publication;
    assert_eq!((view.state, view.pending_count), (chat_core::account::PublicationState::Observed, 0));
}

#[tokio::test]
/// A notice that the receiver could not store does not count as taken, also after a restart. It holds up
/// no put.
async fn receiver_store_failure_keeps_real_notification_pending_and_the_list_goes_out() {
    let signed = packet(5, &[41, 42, 43], 5, NOW, NOW + 600, NOW * 1_000_000);
    let peer = derive_account(&Secret32::from([5; 32])).unwrap().peer_id();
    let backend = Arc::new(Backend {
        packets: Mutex::new(BTreeMap::from([(peer, signed.clone())])),
        offline: AtomicBool::new(false),
        capture: Mutex::new(None),
        observed: Mutex::new(vec![]),
        ..Default::default()
    });
    let mut seeds = [41, 42, 43];
    seeds.sort_by_key(|seed| {
        derive_device(Secret32::from([*seed; 32]))
            .unwrap()
            .installation_id()
    });
    let a = Fixture::new(5, seeds[0], &signed, backend.clone()).await;
    let b = Fixture::new(5, seeds[1], &signed, backend.clone()).await;
    let c = Fixture::new(5, seeds[2], &signed, backend.clone()).await;
    a.route(&b).await;
    a.route(&c).await;
    b.route(&a).await;
    b.route(&c).await;
    c.route(&a).await;
    c.route(&b).await;
    b.account.connect_account(peer).await.unwrap();
    c.account.connect_account(peer).await.unwrap();
    a.account.connect_account(peer).await.unwrap();
    b.account.storage_test_fixture().fault(chat_core::storage_fixture::CommitFault::BeforeCommit).await;
    // The lookups go on finding the old list.
    *backend.stale.lock().unwrap() = Some(signed.clone());
    let target = c.view().await.installation.unwrap();
    a.account.revoke_device(target).await.unwrap();
    // The new list is out.
    let list = backend.packets.lock().unwrap()[&peer].clone();
    let list = chat_core::account::parse_record(&list, peer, NOW).unwrap();
    assert!(list.devices.len() == 2 && list.devices.iter().all(|d| d.installation_id != target));
    assert_eq!(a.view().await.publication.pending_notifications.len(), 1);
    assert_eq!(durable_tombstones(&a.account.storage_test_fixture().handle).await.len(), 1);
    assert_eq!(b.account.lifecycle_status(), 2);
    assert_eq!(tombstones(sql_store::snapshot_closed(b._dir.path(), support::protector(), &b.account.storage_test_fixture())).len(), 0);
    // A receiver that could not commit closes. Retrying must not silently
    // replace the original expected recipient with today's empty registry.
    a.account.refresh_record(peer).await.unwrap();
    assert_eq!(backend.publishes.lock().unwrap().len(), 2);
    assert_eq!(a.view().await.publication.pending_notifications.len(), 1);
    a.account.request_suspend();
    tokio::time::timeout(Duration::from_secs(10), async {
        while a.account.lifecycle_status() == 1 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    a.account.request_resume();
    tokio::time::timeout(Duration::from_secs(10), async {
        while a.account.lifecycle_status() == 1 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    a.account.snapshot().await.unwrap();
    a.account.refresh_record(peer).await.unwrap();
    assert_eq!(a.view().await.publication.pending_notifications.len(), 1);
    // A lookup finds the new list. B learns of it by that from now on.
    *backend.stale.lock().unwrap() = None;
    a.account.refresh_record(peer).await.unwrap();
    let view = a.view().await.publication;
    assert_eq!((view.state, view.pending_count), (chat_core::account::PublicationState::Observed, 0));
}
#[tokio::test]
async fn future_remote_observation_never_becomes_cache_authority_after_clock_catchup() {
    let (a, b, backend) = pair().await;
    a.account.connect_account(b.peer).await.unwrap();
    backend.packets.lock().unwrap().insert(
        b.peer,
        packet(2, &[12], 2, NOW + 600, NOW + 1200, (NOW + 600) * 1_000_000),
    );
    assert!(a.account.refresh_record(b.peer).await.is_err());
    a.clock.set_unix_seconds(NOW + 600);
    backend.offline.store(true, Ordering::SeqCst);
    assert!(a.account.refresh_record(b.peer).await.is_err());
}

/// A device that the PC revoked gets the signed list without it, and nothing else. It is blocked at once,
/// whatever it does.
#[tokio::test]
async fn a_revoked_device_gets_the_new_list_and_nothing_else() {
    for seen in [false, true] {
        let all = packet(4, &[31, 33], 4, NOW, NOW + 600, NOW * 1_000_000);
        let keys = derive_account(&Secret32::from([4; 32])).unwrap();
        let peer = keys.peer_id();
        let backend = Arc::new(Backend {
            packets: Mutex::new(BTreeMap::from([(peer, all.clone())])),
            ..Default::default()
        });
        let pc = Fixture::new(4, 31, &all, backend.clone()).await;
        let (endpoint, conn) = raw_peer(&pc, 4, 33, all.clone()).await;
        let phone = derive_device(Secret32::from([33; 32])).unwrap();
        // The phone holds its session and answers nothing, also not what the PC asks at the start.
        while tokio::time::timeout(Duration::from_millis(500), conn.accept_bi()).await.is_ok_and(|s| s.is_ok()) {}
        let start = tokio::time::Instant::now();
        pc.account.revoke_device(phone.installation_id()).await.unwrap();
        assert!(start.elapsed() < Duration::from_secs(2), "{:?}", start.elapsed());
        let (_, sessions) = pc.account.mls_test_sessions().await.unwrap();
        assert!(sessions.is_empty());
        assert!(closed_by_peer(&conn.accept_bi().await.expect_err("it was sent something")));
        // The PC dials it once to show it the list, and that dial gives it no more than its own would.
        let cert = sign_cert(&keys, &phone, DeviceKind::Desktop, NOW).unwrap();
        let hello = raw_hello(peer, Generation([4; 16]), &cert, &[88; 32]);
        let told = tokio::time::timeout(Duration::from_secs(5), endpoint.accept()).await;
        let told = told.expect("the PC did not dial").unwrap().await.unwrap();
        let (mut send, mut recv) = told.accept_bi().await.unwrap();
        read_control(&mut recv).await;
        send_control(&mut send, &control(0, &hello)).await;
        let list = read_control(&mut recv).await;
        send_control(&mut send, &control(2, all.as_bytes())).await;
        let rest = tokio::time::timeout(Duration::from_secs(10), recv.read_to_end(64)).await;
        assert!(rest.unwrap().is_ok_and(|rest| rest.is_empty()), "it got more than the list");
        assert!(closed_by_peer(&told.closed().await));
        drop((conn, told, endpoint));
        if seen {
            pc.account.refresh_record(peer).await.unwrap();
        }
        let new = backend.packets.lock().unwrap()[&peer].clone();
        assert_ne!(new.as_bytes(), all.as_bytes());
        assert!(list == control(2, new.as_bytes()), "the dial showed another list");
        let before = pc.view().await.publication;

        // It shows the list of before (also before it reads anything), one that it renewed, one that it
        // made up, the new one that it just got, or none at all.
        let at = NOW + 50;
        let renewed = packet(4, &[31, 33], 4, at, at + 600, NOW * 1_000_000 + 50);
        let made_up = packet(4, &[31, 33], 4, at, at + 600, (at + 100) * 1_000_000);
        let old = || Some(all.clone());
        let echo = Some(new.clone());
        for (first, shown) in [(true, old()), (false, old()), (false, Some(renewed)), (false, Some(made_up)), (false, echo), (false, None)] {
            let (_endpoint, conn) = silent_from(&pc, 33).await;
            let (mut send, mut recv) = conn.open_bi().await.unwrap();
            send_control(&mut send, &control(0, &hello)).await;
            if first {
                send_control(&mut send, &control(2, all.as_bytes())).await;
                tokio::time::sleep(Duration::from_millis(300)).await;
            }
            let (shown_peer, ..) = hello_parts(&read_control(&mut recv).await);
            assert_eq!(shown_peer, peer);
            let list = read_control(&mut recv).await;
            assert!(list == control(2, new.as_bytes()), "it got another list");
            // The PC answers others while this one is silent.
            let view = tokio::time::timeout(Duration::from_secs(1), pc.view()).await;
            assert!(view.unwrap().publication == before);
            let Some(shown) = shown else { continue };
            if !first {
                send_control(&mut send, &control(2, shown.as_bytes())).await;
            }
            let rest = tokio::time::timeout(Duration::from_secs(10), recv.read_to_end(64)).await;
            assert!(rest.unwrap().is_ok_and(|rest| rest.is_empty()), "it got more than the list");
            assert!(closed_by_peer(&conn.closed().await));
            assert!(pc.view().await.publication == before);
        }
        assert!(pc.account.mls_test_sessions().await.unwrap().1.is_empty());
    }
}

/// The PC's own new list, shown back, is no sign that the network has it: the PC goes on putting it.
#[tokio::test]
async fn a_list_that_is_only_shown_is_still_put() {
    for (case, shower) in [("revoked", 33), ("own", 34), ("own session", 34), ("own before the notice", 34)] {
        let all = packet(4, &[31, 33, 34], 4, NOW, NOW + 600, NOW * 1_000_000);
        let peer = derive_account(&Secret32::from([4; 32])).unwrap().peer_id();
        let backend = Arc::new(Backend {
            packets: Mutex::new(BTreeMap::from([(peer, all.clone())])),
            ..Default::default()
        });
        let pc = Fixture::new(4, 31, &all, backend.clone()).await;
        // This device does not answer the notice, which is still to be sent again.
        let before_notice = case == "own before the notice";
        let silent = if before_notice { Some(raw_peer(&pc, 4, 34, all.clone()).await) } else { None };
        *backend.publish_error.lock().unwrap() = Some(ErrorCode::RecordUnavailable);
        let phone = derive_device(Secret32::from([33; 32])).unwrap();
        assert!(pc.account.revoke_device(phone.installation_id()).await.is_err());
        drop(silent);
        let new = list_for(&pc, 4, 33).await;
        assert_ne!(new.as_bytes(), all.as_bytes());

        if case == "own session" {
            let (_endpoint, conn) = raw_peer(&pc, 4, shower, all.clone()).await;
            let (mut send, mut recv) = conn.open_bi().await.unwrap();
            send_control(&mut send, &control(2, new.as_bytes())).await;
            read_control(&mut recv).await;
        } else if case == "revoked" {
            shows(&pc, 4, shower, &new).await;
        } else {
            // It goes away in the middle of the handshake.
            let before = pc.view().await.publication.observed_seq;
            let keys = derive_account(&Secret32::from([4; 32])).unwrap();
            let tablet = derive_device(Secret32::from([shower; 32])).unwrap();
            let cert = sign_cert(&keys, &tablet, DeviceKind::Desktop, NOW).unwrap();
            let (_endpoint, conn) = silent_from(&pc, shower).await;
            let (mut send, mut recv) = conn.open_bi().await.unwrap();
            send_control(&mut send, &control(0, &raw_hello(peer, Generation([4; 16]), &cert, &[88; 32]))).await;
            read_control(&mut recv).await;
            read_control(&mut recv).await;
            send_control(&mut send, &control(2, new.as_bytes())).await;
            read_control(&mut recv).await;
            conn.close(0u32.into(), b"");
            settle(async || pc.view().await.publication.observed_seq != before).await;
        }
        let view = pc.view().await.publication;
        assert!(view.conflict.is_none(), "{case}");
        // The phone is no device that the PC listens to.
        let taken = view.accepted.unwrap().devices.iter().all(|d| d.installation_id != phone.installation_id());
        assert_eq!(taken, shower == 34, "{case}");
        assert_eq!((view.state, view.pending_count), (PublicationState::Pending, 1), "{case}");
        assert_eq!(view.pending_notifications.len(), usize::from(before_notice), "{case}");

        *backend.publish_error.lock().unwrap() = None;
        pc.account.refresh_record(peer).await.unwrap();
        assert!(backend.packets.lock().unwrap()[&peer].as_bytes() == new.as_bytes(), "{case}");
        assert_eq!(pc.view().await.publication.state, PublicationState::Pending, "{case}");
        pc.account.refresh_record(peer).await.unwrap();
        let view = pc.view().await.publication;
        assert_eq!((view.state, view.pending_count), (PublicationState::Observed, 0), "{case}");
    }
}
/// The tablet took the phone out of the list too. It shows its renewal to the PC, whose own list is not out
/// yet, and the connection breaks. That is no answer to a list, so the PC has nothing to ask.
#[tokio::test]
async fn a_dial_that_breaks_after_the_list_makes_no_conflict() {
    let all = packet(4, &[31, 33, 34], 4, NOW, NOW + 600, NOW * 1_000_000);
    let keys = derive_account(&Secret32::from([4; 32])).unwrap();
    let peer = keys.peer_id();
    let backend = Arc::new(Backend {
        packets: Mutex::new(BTreeMap::from([(peer, all.clone())])),
        ..Default::default()
    });
    let pc = Fixture::new(4, 31, &all, backend.clone()).await;
    *backend.publish_error.lock().unwrap() = Some(ErrorCode::RecordUnavailable);
    let phone = derive_device(Secret32::from([33; 32])).unwrap();
    assert!(pc.account.revoke_device(phone.installation_id()).await.is_err());
    let before = pc.view().await.publication;

    let tablet = raw_endpoint(&pc, 34).await;
    let device = derive_device(Secret32::from([34; 32])).unwrap();
    let cert = sign_cert(&keys, &device, DeviceKind::Desktop, NOW).unwrap();
    pc.account.mailbox_sync_now().await.unwrap();
    let dialed = tokio::time::timeout(Duration::from_secs(10), tablet.accept()).await;
    let conn = dialed.expect("the PC did not dial").unwrap().await.unwrap();
    let (mut send, mut recv) = conn.accept_bi().await.unwrap();
    read_control(&mut recv).await;
    send_control(&mut send, &control(0, &raw_hello(peer, Generation([4; 16]), &cert, &[88; 32]))).await;
    read_control(&mut recv).await;
    let at = NOW + 200;
    let renewal = packet(4, &[31, 34], 4, at, at + 600, at * 1_000_000);
    send_control(&mut send, &control(2, renewal.as_bytes())).await;
    // The PC took the list for a renewal, and gives its proof.
    read_control(&mut recv).await;
    let (settled, _) = pc.account.mls_test_sessions().await.unwrap();
    conn.close(0u32.into(), b"");
    settle(async || pc.account.mls_test_sessions().await.unwrap().0 > settled).await;
    assert!(pc.view().await.publication == before);
}
async fn settle(done: impl AsyncFn() -> bool) {
    let work = async {
        while !done().await {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    };
    tokio::time::timeout(Duration::from_secs(5), work).await.expect("it did not settle");
}
/// The list that a device gets when it says hello.
async fn list_for(to: &Fixture, seed: u8, device_seed: u8) -> SignedPacket {
    let keys = derive_account(&Secret32::from([seed; 32])).unwrap();
    let device = derive_device(Secret32::from([device_seed; 32])).unwrap();
    let cert = sign_cert(&keys, &device, DeviceKind::Desktop, NOW).unwrap();
    let (_endpoint, conn) = silent_from(to, device_seed).await;
    let (mut send, mut recv) = conn.open_bi().await.unwrap();
    let hello = raw_hello(keys.peer_id(), Generation([seed; 16]), &cert, &[88; 32]);
    send_control(&mut send, &control(0, &hello)).await;
    read_control(&mut recv).await;
    let list = read_control(&mut recv).await;
    let mut d = minicbor::Decoder::new(&list);
    assert_eq!((d.array().unwrap(), d.u8().unwrap(), d.u8().unwrap()), (Some(3), 1, 2));
    // pkarr puts the time of its last look before the packet.
    SignedPacket::deserialize(&[&[0; 8], d.bytes().unwrap()].concat()).unwrap()
}

/// A device dials with this record, and stays until it is refused.
async fn shows(to: &Fixture, seed: u8, device_seed: u8, signed: &SignedPacket) {
    let keys = derive_account(&Secret32::from([seed; 32])).unwrap();
    let device = derive_device(Secret32::from([device_seed; 32])).unwrap();
    let cert = sign_cert(&keys, &device, DeviceKind::Desktop, NOW).unwrap();
    let record = chat_core::account::parse_record(signed, keys.peer_id(), NOW).unwrap();
    let (_endpoint, conn) = silent_from(to, device_seed).await;
    let (mut send, mut recv) = conn.open_bi().await.unwrap();
    let hello = raw_hello(keys.peer_id(), record.generation, &cert, &[88; 32]);
    send_control(&mut send, &control(0, &hello)).await;
    read_control(&mut recv).await;
    send_control(&mut send, &control(2, signed.as_bytes())).await;
    let end = tokio::time::timeout(Duration::from_secs(10), conn.closed()).await;
    assert!(closed_by_peer(&end.expect("it was not refused")));
}
fn raw_hello(
    peer: PeerId,
    generation: Generation,
    cert: &chat_core::account::InstallationCert,
    nonce: &[u8; 32],
) -> Vec<u8> {
    let mut e = minicbor::Encoder::new(Vec::new());
    e.array(5)
        .unwrap()
        .u8(1)
        .unwrap()
        .bytes(&peer.0)
        .unwrap()
        .bytes(&generation.0)
        .unwrap();
    let mut hello = e.into_writer();
    hello.extend(cert.to_bytes());
    minicbor::Encoder::new(&mut hello).bytes(nonce).unwrap();
    hello
}
/// The endpoint of a device that `receiver` can dial.
async fn raw_endpoint(receiver: &Fixture, device_seed: u8) -> iroh::Endpoint {
    let endpoint = iroh::Endpoint::builder(iroh::endpoint::presets::Minimal)
        .secret_key(iroh::SecretKey::from_bytes(&derive_seed(
            device_seed,
            b"ChatProject/device-keys/v1",
            b"transport-ed25519",
        )))
        .relay_mode(iroh::RelayMode::Disabled)
        .alpns(vec![b"chatproject/account/1".to_vec()])
        .bind()
        .await
        .unwrap();
    let addresses = endpoint.bound_sockets().into_iter().map(|mut socket| {
        if socket.ip().is_unspecified() {
            socket.set_ip(if socket.is_ipv4() {
                std::net::Ipv4Addr::LOCALHOST.into()
            } else {
                std::net::Ipv6Addr::LOCALHOST.into()
            });
        }
        iroh::TransportAddr::Ip(socket)
    });
    let ticket = iroh_tickets::endpoint::EndpointTicket::new(iroh::EndpointAddr::from_parts(
        endpoint.id(),
        addresses,
    ))
    .to_string();
    receiver
        .slot
        .network()
        .unwrap()
        .account_target_for_test(ticket)
        .await
        .unwrap();
    endpoint
}
// A separately owned loopback installation performs the actual exporter proof,
// then can exercise controls a normal revoked target is deliberately not sent.
async fn raw_peer(
    receiver: &Fixture,
    seed: u8,
    device_seed: u8,
    signed: SignedPacket,
) -> (iroh::Endpoint, iroh::endpoint::Connection) {
    use ed25519_dalek::{Signer, SigningKey};
    let keys = derive_account(&Secret32::from([seed; 32])).unwrap();
    let device = derive_device(Secret32::from([device_seed; 32])).unwrap();
    let cert = sign_cert(&keys, &device, DeviceKind::Desktop, NOW).unwrap();
    let peer = keys.peer_id();
    let record = chat_core::account::parse_record(&signed, peer, NOW).unwrap();
    let endpoint = raw_endpoint(receiver, device_seed).await;
    let raw = endpoint.clone();
    let task = tokio::spawn(async move {
        let conn = raw.accept().await.unwrap().await.unwrap();
        let (mut send, mut recv) = conn.accept_bi().await.unwrap();
        let remote = hello_parts(&read_control(&mut recv).await);
        let nonce = [87; 32];
        let hello = raw_hello(peer, record.generation, &cert, &nonce);
        send_control(&mut send, &control(0, &hello)).await;
        let _ = read_control(&mut recv).await;
        send_control(&mut send, &control(2, signed.as_bytes())).await;
        let own = (peer, record.generation, cert, nonce);
        let mut e = minicbor::Encoder::new(Vec::new());
        e.array(3).unwrap().u8(1).unwrap();
        for (p, g, c, n) in [&remote, &own] {
            e.array(6)
                .unwrap()
                .bytes(&p.0)
                .unwrap()
                .bytes(&c.transport_public_key)
                .unwrap()
                .bytes(&c.installation_id.0)
                .unwrap()
                .bytes(&c.hash())
                .unwrap()
                .bytes(&g.0)
                .unwrap()
                .bytes(n)
                .unwrap();
        }
        let context = e.into_writer();
        let mut exporter = [0; 32];
        conn.export_keying_material(&mut exporter, b"ChatProject/account-exporter/v1", &context)
            .unwrap();
        let mut message = b"ChatProject/account-auth/v1".to_vec();
        message.extend(context);
        message.extend(exporter);
        let sig = SigningKey::from_bytes(&derive_seed(
            device_seed,
            b"ChatProject/device-keys/v1",
            b"installation-ed25519",
        ))
        .sign(&message)
        .to_bytes();
        let _ = read_control(&mut recv).await;
        send_control(&mut send, &control(1, &sig)).await;
        send.finish().unwrap();
        conn
    });
    receiver.account.connect_account(peer).await.unwrap();
    (endpoint, task.await.unwrap())
}
fn signed_revoke(
    seed: u8,
    signed: &SignedPacket,
    target_seed: u8,
) -> chat_core::account::RevokeIntent {
    use ed25519_dalek::{Signer, SigningKey};
    let peer = derive_account(&Secret32::from([seed; 32]))
        .unwrap()
        .peer_id();
    let record = chat_core::account::parse_record(signed, peer, NOW).unwrap();
    let target = derive_device(Secret32::from([target_seed; 32])).unwrap();
    let mut e = minicbor::Encoder::new(Vec::new());
    e.array(8)
        .unwrap()
        .u8(1)
        .unwrap()
        .bytes(&peer.0)
        .unwrap()
        .bytes(&record.generation.0)
        .unwrap()
        .bytes(&chat_core::account::record_hash(signed))
        .unwrap()
        .bytes(&target.installation_id().0)
        .unwrap()
        .bytes(&target.transport_public_key())
        .unwrap()
        .bytes(&[88; 16])
        .unwrap()
        .u64(NOW)
        .unwrap();
    let unsigned = e.into_writer();
    let mut message = b"ChatProject/revoke/v1".to_vec();
    message.push(1);
    message.extend(&unsigned);
    let sig = SigningKey::from_bytes(&derive_seed(
        seed,
        b"ChatProject/account-keys/v1",
        b"identity-ed25519",
    ))
    .sign(&message)
    .to_bytes();
    let mut bytes = unsigned;
    bytes[0] = 0x89;
    minicbor::Encoder::new(&mut bytes).bytes(&sig).unwrap();
    let intent = chat_core::account::RevokeIntent::from_bytes(&bytes).unwrap();
    intent.verify(peer).unwrap();
    intent
}
async fn reload(fixture: &Fixture) {
    for suspend in [true, false] {
        if suspend {
            fixture.account.request_suspend();
        } else {
            fixture.account.request_resume();
        }
        tokio::time::timeout(Duration::from_secs(10), async {
            while fixture.account.lifecycle_status() == 1 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
    }
    fixture.account.snapshot().await.unwrap();
}
#[tokio::test]
async fn received_revoke_holds_ready_packet_after_reload() {
    received_revoke_with_pending(false).await;
}
#[tokio::test]
async fn received_own_removal_stops_ready_publication_after_reload() {
    received_revoke_with_pending(true).await;
}
async fn received_revoke_with_pending(removes_receiver: bool) {
    let signed = packet(6, &[51, 52, 53], 6, NEARLY_DUE, NOW + 600, NEARLY_DUE * 1_000_000);
    let peer = derive_account(&Secret32::from([6; 32])).unwrap().peer_id();
    let backend = Arc::new(Backend {
        packets: Mutex::new(BTreeMap::from([(peer, signed.clone())])),
        ..Default::default()
    });
    let receiver = Fixture::new(6, 51, &signed, backend.clone()).await;
    let (raw, conn) = raw_peer(&receiver, 6, 52, signed.clone()).await;
    backend.packets.lock().unwrap().remove(&peer);
    *backend.publish_error.lock().unwrap() = Some(ErrorCode::RecordUnavailable);
    receiver.clock.advance_seconds(120);
    assert!(receiver.account.refresh_record(peer).await.is_err());
    assert_eq!(receiver.view().await.publication.pending_count, 1);
    assert_eq!(backend.publishes.lock().unwrap().len(), 1);
    backend.packets.lock().unwrap().insert(peer, signed.clone());
    let intent = signed_revoke(6, &signed, if removes_receiver { 51 } else { 53 });
    let frame = intent.to_frame();
    let (mut send, mut recv) = conn.open_bi().await.unwrap();
    send.write_all(&frame).await.unwrap();
    send.finish().unwrap();
    if removes_receiver {
        tokio::time::timeout(Duration::from_secs(5), conn.closed())
            .await
            .unwrap();
    } else {
        assert_eq!(read_control(&mut recv).await, frame[4..]);
    }
    assert_eq!(durable_tombstones(&receiver.account.storage_test_fixture().handle).await, vec![intent]);
    backend.publishes.lock().unwrap().clear();
    *backend.publish_error.lock().unwrap() = None;
    for absent in [false, true] {
        if absent {
            backend.packets.lock().unwrap().remove(&peer);
        }
        let _ = receiver.account.refresh_record(peer).await;
        assert!(
            backend.publishes.lock().unwrap().is_empty(),
            "stale Ready packet published after received revoke (own={removes_receiver}, absent={absent})"
        );
    }
    reload(&receiver).await;
    let _ = receiver.account.refresh_record(peer).await;
    assert!(
        backend.publishes.lock().unwrap().is_empty(),
        "reload forgot publication restriction"
    );
    assert_eq!(receiver.view().await.publication.pending_count, 1);
    raw.close().await;
}

#[tokio::test]
async fn publish_conflict_without_signed_evidence_closes_and_denies_account_grants() {
    let (a, b, backend) =
        pair_with(packet(1, &[11, 12], 1, NEARLY_DUE, NOW + 600, NEARLY_DUE * 1_000_000)).await;
    a.account.connect_account(b.peer).await.unwrap();
    *backend.publish_error.lock().unwrap() = Some(ErrorCode::RecordConflict);
    // A change of the list: a refused renewal is no conflict.
    let mut others = a.view().await.devices.into_iter().map(|d| d.installation_id);
    let own = a.view().await.installation;
    let other = others.find(|id| Some(*id) != own).unwrap();
    assert_eq!(
        a.account.revoke_device(other).await.unwrap_err().code,
        ErrorCode::RecordConflict
    );
    let accepted = backend.packets.lock().unwrap().remove(&a.peer).unwrap();
    let view = a.view().await;
    assert_eq!(
        view.publication.state,
        chat_core::account::PublicationState::Conflict
    );
    assert!(view.publication.conflict.is_none());
    assert!(
        a.events
            .0
            .lock()
            .unwrap()
            .iter()
            .any(|e| matches!(e, CoreEvent::AccountAuthChanged { ready: false, .. })),
        "known publish conflict retained the active grant"
    );
    tokio::time::timeout(Duration::from_secs(5), async {
        while !b
            .events
            .0
            .lock()
            .unwrap()
            .iter()
            .any(|e| matches!(e, CoreEvent::AccountAuthChanged { ready: false, .. }))
        {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("conflicted connection was not closed");
    assert!(a.account.connect_account(b.peer).await.is_err());
    backend.offline.store(true, Ordering::SeqCst);
    assert!(a.account.refresh_record(a.peer).await.is_err());
    assert!(a.account.connect_account(b.peer).await.is_err());
    assert_eq!(
        a.view().await.publication.state,
        chat_core::account::PublicationState::Conflict
    );
    backend.offline.store(false, Ordering::SeqCst);
    backend.packets.lock().unwrap().insert(a.peer, accepted);
    a.clock.set_unix_seconds(NEARLY_DUE - 600);
    assert!(a.account.refresh_record(a.peer).await.is_err());
    assert_eq!(
        a.view().await.publication.state,
        chat_core::account::PublicationState::Conflict,
        "clock-only rejection erased known publication conflict"
    );
    a.clock.set_unix_seconds(NOW);
    *backend.publish_error.lock().unwrap() = None;
    // Another device list: a renewal of the accepted list would be taken, not held.
    let competing = packet(1, &[11, 13], 1, NOW + 1, NOW + 601, (NOW + 1) * 1_000_000);
    backend
        .packets
        .lock()
        .unwrap()
        .insert(a.peer, competing.clone());
    assert!(a.account.refresh_record(a.peer).await.is_err());
    a.account
        .confirm_record_conflict(chat_core::account::record_hash(&competing))
        .await
        .unwrap();
    a.account.refresh_record(a.peer).await.unwrap();
    a.account.connect_account(b.peer).await.unwrap();
}

/// A renewal the network refuses as not the most recent, with no signed record to show for it: the
/// record is looked up again soon (the first fast delay), once. That lookup finds the accepted record
/// again, its renewal is refused again, and no fast lookups follow; the hourly wait applies. It is no
/// conflict: the accepted record is still good.
#[tokio::test]
async fn a_refused_renewal_is_looked_up_again_soon_once() {
    use chat_core::account::PublicationState;
    let signed = packet(1, &[11], 1, NEARLY_DUE, NOW + 600, NEARLY_DUE * 1_000_000);
    let peer = derive_account(&Secret32::from([1; 32])).unwrap().peer_id();
    let backend = Arc::new(Backend {
        packets: Mutex::new(BTreeMap::from([(peer, signed.clone())])),
        ..Default::default()
    });
    let a = Fixture::new(1, 11, &signed, backend.clone()).await;
    *backend.publish_error.lock().unwrap() = Some(ErrorCode::RecordConflict);
    a.clock.advance_seconds(120);
    assert_eq!(
        a.account.refresh_record(peer).await.unwrap_err().code,
        ErrorCode::RecordUnavailable
    );
    let lookups = || backend.lookups.lock().unwrap().iter().filter(|p| **p == peer).count();
    let refused = lookups();
    tokio::time::timeout(Duration::from_secs(5), async {
        while lookups() == refused {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("no lookup soon after the refused renewal");
    tokio::time::sleep(Duration::from_secs(6)).await;
    assert_eq!(lookups(), refused + 1, "one lookup, not a run of fast ones");
    assert_eq!(backend.publishes.lock().unwrap().len(), 2, "one put for each look");
    let publication = a.view().await.publication;
    assert_eq!((publication.state, publication.pending_count), (PublicationState::LocalBlocked, 0));
    assert!(publication.conflict.is_none());
    assert!(publication.progress.unwrap().next_at >= NOW + 120 + 3000, "the next look is seldom");
}

/// A renewal the network refused as not the most recent: the lookup soon after finds another device's
/// renewal of the accepted list at a higher seq, takes it, and the account is Active again with no
/// user action. The sessions go on meanwhile.
#[tokio::test]
async fn a_refused_renewal_yields_to_another_devices_renewal() {
    use chat_core::account::{AccountPhase, PublicationState, record_hash};
    let (a, b, backend) =
        pair_with(packet(1, &[11], 1, NEARLY_DUE, NOW + 600, NEARLY_DUE * 1_000_000)).await;
    a.account.connect_account(b.peer).await.unwrap();
    *backend.publish_error.lock().unwrap() = Some(ErrorCode::RecordConflict);
    a.clock.advance_seconds(120);
    assert_eq!(
        a.account.refresh_record(a.peer).await.unwrap_err().code,
        ErrorCode::RecordUnavailable
    );
    assert_eq!(a.view().await.phase, AccountPhase::LocalReady);
    let published = backend.publishes.lock().unwrap().len();
    let renewal = packet(1, &[11], 1, NOW + 121, NOW + 721, (NOW + 121) * 1_000_000);
    backend.packets.lock().unwrap().insert(a.peer, renewal.clone());
    *backend.publish_error.lock().unwrap() = None;
    let view = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let view = a.view().await;
            if view.phase != AccountPhase::LocalReady {
                return view;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("the renewal was not found");
    let ended = |e: &CoreEvent| matches!(e, CoreEvent::AccountAuthChanged { ready: false, .. });
    assert!(!a.events.0.lock().unwrap().iter().any(ended));
    assert_eq!(view.phase, AccountPhase::Active);
    assert_eq!(view.publication.state, PublicationState::Observed);
    assert_eq!(view.publication.accepted_hash, Some(record_hash(&renewal)));
    assert!(view.publication.conflict.is_none());
    assert_eq!(view.publication.pending_count, 0);
    assert_eq!(backend.publishes.lock().unwrap().len(), published, "nothing put");
    a.account.connect_account(b.peer).await.unwrap();
}

/// Issued a minute short of the renewal age (`RENEW_AFTER_SECONDS`, 23 h) at `NOW`: two minutes
/// on, a refresh renews a record issued then, unexpired, and no hourly keep-alive is due yet.
const NEARLY_DUE: u64 = NOW - 23 * 3600 + 60;

async fn durable_remote(receiver: &Fixture, peer: PeerId) -> Option<(Vec<u8>, u64)> {
    let state = durable_snapshot(&receiver.account.storage_test_fixture().handle).await;
    let mut d = minicbor::Decoder::new(&state.payload);
    assert_eq!(d.array().unwrap(), Some(11));
    for _ in 0..8 {
        d.skip().unwrap();
    }
    let mut cache = minicbor::Decoder::new(d.bytes().unwrap());
    for _ in 0..cache.array().unwrap().unwrap() {
        assert_eq!(cache.array().unwrap(), Some(4));
        let id = cache.bytes().unwrap();
        let packet = cache.bytes().unwrap().to_vec();
        let floor = cache.u64().unwrap();
        cache.skip().unwrap();
        if id == peer.0 {
            return Some((packet, floor));
        }
    }
    None
}
#[tokio::test]
async fn different_accounts_exchange_expired_public_records_durably_before_fresh_proof() {
    let (a, b, backend) = pair().await;
    // Only a known account's record is kept in account state.
    a.account.contact_test_add(b.peer).await.unwrap();
    b.account.contact_test_add(a.peer).await.unwrap();
    a.account.connect_account(b.peer).await.unwrap();
    let ready = |fixture: &Fixture| {
        fixture
            .events
            .0
            .lock()
            .unwrap()
            .iter()
            .filter(|e| matches!(e, CoreEvent::AccountAuthChanged { ready: true, .. }))
            .count()
    };
    // The renewals below travel over this session. A's connect returns once A installed it;
    // B installs its side in its own actor turn, which on a loaded runner can come after the
    // clocks move, and then B rightly refuses the expired proof and closes the session.
    tokio::time::timeout(Duration::from_secs(10), async {
        while ready(&b) == 0 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("B never installed its side of the session");
    let before = (ready(&a), ready(&b));
    a.clock.set_unix_seconds(NOW + 600);
    b.clock.set_unix_seconds(NOW + 600);
    assert!(a.account.connect_account(b.peer).await.is_err());
    assert!(b.account.connect_account(a.peer).await.is_err());
    backend.packets.lock().unwrap().remove(&a.peer);
    backend.packets.lock().unwrap().remove(&b.peer);
    a.account.refresh_record(a.peer).await.unwrap();
    a.account.refresh_record(a.peer).await.unwrap();
    let renewed_a = backend.packets.lock().unwrap()[&a.peer].clone();
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            if durable_remote(&b, a.peer).await
                .is_some_and(|(bytes, _)| bytes.as_slice() == renewed_a.as_bytes().as_ref())
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("different-account public renewal never reached durable remote cache");
    b.account.refresh_record(b.peer).await.unwrap();
    b.account.refresh_record(b.peer).await.unwrap();
    let renewed_b = backend.packets.lock().unwrap()[&b.peer].clone();
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            if durable_remote(&a, b.peer).await
                .is_some_and(|(bytes, _)| bytes.as_slice() == renewed_b.as_bytes().as_ref())
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("reverse public renewal never reached durable remote cache");
    for (receiver, peer, packet) in [(&a, b.peer, &renewed_b), (&b, a.peer, &renewed_a)] {
        let (bytes, floor) = durable_remote(receiver, peer).await.unwrap();
        assert_eq!(bytes.as_slice(), packet.as_bytes().as_ref());
        assert_eq!(
            floor,
            u64::from_be_bytes(packet.as_bytes()[96..104].try_into().unwrap())
        );
        assert_eq!(receiver.view().await.publication.pending_count, 0);
    }
    assert_eq!(
        (ready(&a), ready(&b)),
        before,
        "public-only exchange granted authority"
    );
    assert_eq!(
        backend.publishes.lock().unwrap().len(),
        2,
        "remote observation allocated a mutation"
    );
    backend.offline.store(true, Ordering::SeqCst);
    a.account.connect_account(b.peer).await.unwrap();
    assert_eq!(ready(&a), before.0 + 1, "new proof did not grant readiness");
}

#[tokio::test]
async fn cross_account_public_controls_bind_peer_and_preserve_observation_floor() {
    for mode in ["rollback", "future", "wrong_peer"] {
        let own = packet(1, &[11], 1, NOW, NOW + 600, NOW * 1_000_000);
        let remote = packet(2, &[12], 2, NOW, NOW + 600, NOW * 1_000_000);
        let a_peer = derive_account(&Secret32::from([1; 32])).unwrap().peer_id();
        let b_peer = derive_account(&Secret32::from([2; 32])).unwrap().peer_id();
        let backend = Arc::new(Backend {
            packets: Mutex::new(BTreeMap::from([
                (a_peer, own.clone()),
                (b_peer, remote.clone()),
            ])),
            ..Default::default()
        });
        let a = Fixture::new(1, 11, &own, backend).await;
        let (raw, conn) = raw_peer(&a, 2, 12, remote.clone()).await;
        let renewal = packet(2, &[12], 2, NOW + 1, NOW + 601, (NOW + 1) * 1_000_000);
        let (mut send, mut recv) = conn.open_bi().await.unwrap();
        send_control(&mut send, &control(2, renewal.as_bytes())).await;
        send.finish().unwrap();
        let _ = read_control(&mut recv).await;
        let unexpected = match mode {
            "rollback" => remote,
            "future" => packet(2, &[12], 2, NOW + 600, NOW + 1200, (NOW + 600) * 1_000_000),
            _ => own,
        };
        let (mut send, _recv) = conn.open_bi().await.unwrap();
        send_control(&mut send, &control(2, unexpected.as_bytes())).await;
        send.finish().unwrap();
        if mode == "rollback" {
            // An older record says nothing, so the session goes on and takes the next one.
            let (mut send, mut recv) = conn.open_bi().await.unwrap();
            send_control(&mut send, &control(2, renewal.as_bytes())).await;
            send.finish().unwrap();
            let _ = read_control(&mut recv).await;
            assert!(conn.close_reason().is_none());
        } else {
            tokio::time::timeout(Duration::from_secs(5), conn.closed())
                .await
                .unwrap();
        }
        let (accepted, floor) = durable_remote(&a, b_peer).await.unwrap();
        assert_eq!(accepted.as_slice(), renewal.as_bytes().as_ref());
        let expected_floor = if mode == "future" {
            (NOW + 600) * 1_000_000
        } else {
            (NOW + 1) * 1_000_000
        };
        assert_eq!(
            floor, expected_floor,
            "public control lost {mode} observation policy"
        );
        assert!(durable_remote(&a, a_peer).await.is_none());
        raw.close().await;
    }
}
/// A device that shows an older record connects under the accepted one, also if its own has expired by
/// this clock. What it shows gives nothing: an expired accepted record lets nobody in.
#[tokio::test]
async fn an_older_expired_record_neither_ends_nor_gives_a_session() {
    let own = packet(1, &[11], 1, NOW, NOW + 900, NOW * 1_000_000);
    let current = packet(2, &[12], 2, NOW, NOW + 600, NOW * 1_000_000);
    let older = packet(2, &[12, 13], 2, NOW - 600, NOW + 60, (NOW - 600) * 1_000_000);
    let peer = derive_account(&Secret32::from([2; 32])).unwrap().peer_id();
    let backend = Arc::new(Backend::default());
    for (seed, signed) in [(1, &own), (2, &current)] {
        let peer = derive_account(&Secret32::from([seed; 32])).unwrap().peer_id();
        backend.packets.lock().unwrap().insert(peer, signed.clone());
    }
    let a = Fixture::new(1, 11, &own, backend).await;
    a.account.contact_test_add(peer).await.unwrap();
    a.account.refresh_record(peer).await.unwrap();
    a.clock.set_unix_seconds(NOW + 60);
    let (raw, conn) = raw_peer(&a, 2, 12, older.clone()).await;
    assert!(conn.close_reason().is_none());
    let (accepted, floor) = durable_remote(&a, peer).await.unwrap();
    assert_eq!(accepted.as_slice(), current.as_bytes().as_ref());
    assert_eq!(floor, NOW * 1_000_000);
    assert!(a.view().await.remote_records.iter().all(|r| r.conflict_hash.is_none()));
    raw.close().await;
}

#[tokio::test]
async fn contact_device_status_requires_live_fresh_proof_and_preserves_safety() {
    let (a, b, backend) = pair().await;
    let old_packet = packet(2, &[13], 2, NOW, NOW + 600, NOW * 1_000_000);
    let isolated = Arc::new(Backend::default());
    isolated
        .packets
        .lock()
        .unwrap()
        .insert(b.peer, old_packet.clone());
    let old = Fixture::new(2, 13, &old_packet, isolated).await;
    let invite = old
        .account
        .create_invite(Some("untrusted claim".into()))
        .await
        .unwrap();
    // The introduction to the stale device would end once B's record is looked up, and adding
    // the invite again would renew it: the views compared below would differ by `introducing`.
    a.account.intro_test_hold(true).await.unwrap();
    let contact = a
        .account
        .accept_invite(invite.clone(), "local".into(), None)
        .await
        .unwrap();
    assert!(contact.device_unverified);
    assert!(!contact.verified);
    assert!(!contact.new_device);
    let digest = chat_core::account::safety_digest(a.peer, b.peer);
    a.account.confirm_safety(b.peer, digest).await.unwrap();
    // Fresh proof must resolve current public record, not trust the stale invite endpoint.
    a.account.connect_account(b.peer).await.unwrap();
    let contact = a.account.contacts().await.unwrap().remove(0);
    assert!(!contact.device_unverified);
    // It is the first list of this contact, so nothing in it is news.
    assert!(!contact.new_device);
    assert!(contact.verified);
    assert_eq!(contact.alias, "local");
    let duplicate = a
        .account
        .accept_invite(invite, "overwrite".into(), None)
        .await
        .unwrap();
    assert_eq!(duplicate, contact);
    reload(&a).await;
    let offline = a.account.contacts().await.unwrap().remove(0);
    assert!(offline.device_unverified);
    assert!(!offline.new_device);
    assert!(offline.verified);

    let c_packet = packet(3, &[14], 3, NOW, NOW + 600, NOW * 1_000_000);
    let c_peer = derive_account(&Secret32::from([3; 32])).unwrap().peer_id();
    backend
        .packets
        .lock()
        .unwrap()
        .insert(c_peer, c_packet.clone());
    let c = Fixture::new(3, 14, &c_packet, backend).await;
    let different = a
        .account
        .accept_invite(c.account.create_invite(None).await.unwrap(), "other".into(), None)
        .await
        .unwrap();
    assert!(!different.verified);
    assert!(different.device_unverified);
    assert!(!different.new_device);
    assert_ne!(chat_core::account::safety_digest(a.peer, c.peer), digest);
}
#[tokio::test]
async fn invited_current_installation_proof_does_not_report_new_device() {
    let (a, b, _) = pair().await;
    a.account
        .accept_invite(b.account.create_invite(None).await.unwrap(), "b".into(), None)
        .await
        .unwrap();
    a.account.connect_account(b.peer).await.unwrap();
    let contact = a.account.contacts().await.unwrap().remove(0);
    assert!(!contact.device_unverified);
    assert!(!contact.new_device);
    assert!(!contact.verified);
    b.clock.set_unix_seconds(NOW + 601);
    a.clock.set_unix_seconds(NOW + 601);
    assert!(a.account.contacts().await.unwrap()[0].device_unverified);
}

/// A and B as `pair` makes them, but each with its own record network, so what A's holds back
/// leaves B's lookups alone. Returns A's.
async fn apart() -> (Fixture, Fixture, Arc<Backend>) {
    let (a, b, a_backend, _) = apart_backends().await;
    (a, b, a_backend)
}
/// As `apart`, returning A's record network and B's.
async fn apart_backends() -> (Fixture, Fixture, Arc<Backend>, Arc<Backend>) {
    let packets = [
        (1, packet(1, &[11], 1, NOW, NOW + 600, NOW * 1_000_000)),
        (2, packet(2, &[12], 2, NOW, NOW + 600, NOW * 1_000_000)),
    ];
    let backend = || {
        let backend = Arc::new(Backend::default());
        for (seed, p) in &packets {
            let peer = derive_account(&Secret32::from([*seed; 32]))
                .unwrap()
                .peer_id();
            backend.packets.lock().unwrap().insert(peer, p.clone());
        }
        backend
    };
    let (a_backend, b_backend) = (backend(), backend());
    let a = Fixture::new(1, 11, &packets[0].1, a_backend.clone()).await;
    let b = Fixture::new(2, 12, &packets[1].1, b_backend.clone()).await;
    a.route(&b).await;
    b.route(&a).await;
    (a, b, a_backend, b_backend)
}
/// A connection to `to` with the account ALPN, from an endpoint of no account, that sends
/// nothing.
async fn silent(to: &Fixture) -> (iroh::Endpoint, iroh::endpoint::Connection) {
    silent_with(to, None).await
}
/// As `silent`, from the endpoint of the device with seed `device_seed` (its transport key).
async fn silent_from(to: &Fixture, device_seed: u8) -> (iroh::Endpoint, iroh::endpoint::Connection) {
    let key = derive_seed(device_seed, b"ChatProject/device-keys/v1", b"transport-ed25519");
    silent_with(to, Some(iroh::SecretKey::from_bytes(&key))).await
}
async fn silent_with(
    to: &Fixture,
    key: Option<iroh::SecretKey>,
) -> (iroh::Endpoint, iroh::endpoint::Connection) {
    let NetworkReply::Info(info) = to
        .slot
        .network()
        .unwrap()
        .execute(NetworkOp::Info)
        .await
        .unwrap()
    else {
        panic!()
    };
    let ticket: iroh_tickets::endpoint::EndpointTicket = info.ticket.unwrap().parse().unwrap();
    let mut builder = iroh::Endpoint::builder(iroh::endpoint::presets::Minimal);
    if let Some(key) = key {
        builder = builder.secret_key(key);
    }
    let endpoint = builder
        .relay_mode(iroh::RelayMode::Disabled)
        .bind()
        .await
        .unwrap();
    let conn = endpoint
        .connect(ticket.endpoint_addr().clone(), b"chatproject/account/1")
        .await
        .unwrap();
    (endpoint, conn)
}
/// For about a second, a snapshot and a conversation list each answer within 2 s.
async fn reads_answer(account: &AccountHandle) {
    for _ in 0..5 {
        tokio::time::timeout(Duration::from_secs(2), account.snapshot())
            .await
            .expect("a snapshot waited on the network")
            .unwrap();
        tokio::time::timeout(
            Duration::from_secs(2),
            account.messages().list_conversations(None, 50),
        )
        .await
        .expect("a conversation list waited on the network")
        .unwrap();
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
}
/// Waits up to 5 s for `of` to report a ready session with a device of `peer`.
async fn ready_with(of: &Fixture, peer: PeerId) {
    let peer = peer.to_string();
    let ready = |e: &CoreEvent| match e {
        CoreEvent::AccountAuthChanged { peer_id, ready, .. } => *ready && *peer_id == peer,
        _ => false,
    };
    tokio::time::timeout(Duration::from_secs(5), async {
        while !of.events.0.lock().unwrap().iter().any(ready) {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("no ready session with the peer");
}
/// The account does not wait for the peer of a connection that came in: one with the account
/// ALPN that sends nothing leaves reads answering.
#[tokio::test]
async fn silent_incoming_connection_leaves_reads_answering() {
    let (a, _b, _) = pair().await;
    let (_endpoint, _conn) = silent(&a).await;
    reads_answer(&a.account).await;
}
/// The account does not wait for the lookup of an incoming peer's record: reads answer while it
/// is out, and once it returns the peer authenticates.
#[tokio::test]
async fn held_incoming_lookup_leaves_reads_answering() {
    let (a, b, backend) = apart().await;
    let held = Arc::new(Held {
        peer: b.peer,
        entered: Default::default(),
        release: Default::default(),
    });
    *backend.hold.lock().unwrap() = Some(held.clone());
    let connect = tokio::spawn({
        let account = b.account.clone();
        let peer = a.peer;
        async move { account.connect_account(peer).await }
    });
    tokio::time::timeout(Duration::from_secs(5), held.entered.notified())
        .await
        .expect("A did not look up B's record");
    reads_answer(&a.account).await;
    *backend.hold.lock().unwrap() = None;
    held.release.notify_one();
    tokio::time::timeout(Duration::from_secs(5), connect)
        .await
        .expect("B did not authenticate once the lookup returned")
        .unwrap()
        .unwrap();
    ready_with(&a, b.peer).await;
}
/// Whether the other end closed the connection. It sends its reason. Soon after that it forgets the
/// connection and answers a late packet with a reset, and one that is read before the reason was
/// reported takes its place.
fn closed_by_peer(reason: &iroh::endpoint::ConnectionError) -> bool {
    use iroh::endpoint::ConnectionError::{ApplicationClosed, Reset};
    matches!(reason, ApplicationClosed(_) | Reset)
}
/// Incoming handshakes that have not authenticated are capped at 8: a contact still
/// authenticates beside silent connections up to the cap (4 from endpoints of no account, the
/// rest from devices of another contact), one over it is closed at once, and the handshake's
/// time limit closes each silent one and frees its slot.
#[tokio::test]
async fn incoming_handshakes_are_capped_and_time_limited() {
    let (a, b, backend) = pair().await;
    // Contact C's devices may take the slots the endpoints of no account leave.
    let c_peer = derive_account(&Secret32::from([3; 32])).unwrap().peer_id();
    let c_packet = packet(3, &[13, 14, 15, 16, 17], 3, NOW, NOW + 600, NOW * 1_000_000);
    backend.packets.lock().unwrap().insert(c_peer, c_packet);
    for peer in [b.peer, c_peer] {
        a.account.contact_test_add(peer).await.unwrap();
        a.account.refresh_record(peer).await.unwrap();
    }
    let mut silent_ones = vec![];
    for _ in 0..4 {
        silent_ones.push(silent(&a).await);
    }
    for seed in [13, 14, 15] {
        silent_ones.push(silent_from(&a, seed).await);
    }
    tokio::time::timeout(Duration::from_secs(5), b.account.connect_account(a.peer))
        .await
        .expect("B waited behind silent connections")
        .unwrap();
    ready_with(&a, b.peer).await;
    silent_ones.push(silent_from(&a, 16).await);
    let (_endpoint, over) = silent_from(&a, 17).await;
    let closed = tokio::time::timeout(Duration::from_secs(2), over.closed())
        .await
        .expect("a connection over the cap stayed open");
    assert!(closed_by_peer(&closed), "{closed:?}");
    assert!(
        silent_ones
            .iter()
            .all(|(_, conn)| conn.close_reason().is_none()),
        "a connection within the cap was closed"
    );
    tokio::time::timeout(Duration::from_secs(30), async {
        for (_, conn) in &silent_ones {
            let closed = conn.closed().await;
            assert!(closed_by_peer(&closed), "{closed:?}");
        }
    })
    .await
    .expect("a silent connection outlived the handshake time limit");
    let installation = a.view().await.installation.unwrap();
    b.account
        .mls_test_close_session(installation)
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(5), b.account.connect_account(a.peer))
        .await
        .expect("B found no free slot after the time limit")
        .unwrap();
}
/// Waits up to 5 s for `of` to report `peer`'s session no longer ready.
async fn ended_with(of: &Fixture, peer: PeerId) {
    let peer = peer.to_string();
    let ended = |e: &CoreEvent| match e {
        CoreEvent::AccountAuthChanged { peer_id, ready, .. } => !*ready && *peer_id == peer,
        _ => false,
    };
    tokio::time::timeout(Duration::from_secs(5), async {
        while !of.events.0.lock().unwrap().iter().any(ended) {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("the session with the peer did not end");
}
/// An account that is neither this one, a contact nor the peer of a conversation authenticates
/// as before, but nothing of it goes into this account's state: not while its session is up,
/// not after it ends, and not after a restart.
#[tokio::test]
async fn stranger_session_leaves_no_record() {
    let (a, b, _) = pair().await;
    b.account.connect_account(a.peer).await.unwrap();
    ready_with(&a, b.peer).await;
    assert_eq!(durable_remote(&a, b.peer).await, None, "stored while the session was up");
    assert!(a.view().await.remote_records.is_empty());

    let installation = a.view().await.installation.unwrap();
    b.account.mls_test_close_session(installation).await.unwrap();
    ended_with(&a, b.peer).await;
    assert_eq!(durable_remote(&a, b.peer).await, None, "stored once the session ended");
    reload(&a).await;
    assert_eq!(durable_remote(&a, b.peer).await, None, "stored after a restart");
    assert!(a.view().await.remote_records.is_empty());
}
/// A handshake that fails after A looked up the record of an account that is not known (it does
/// not list the device that came in) leaves that record out of A's state, before and after a
/// restart.
#[tokio::test]
async fn failed_stranger_handshake_leaves_no_record() {
    let (a, b, a_backend) = apart().await;
    let other_device = packet(2, &[13], 2, NOW, NOW + 600, NOW * 1_000_000);
    a_backend.packets.lock().unwrap().insert(b.peer, other_device);
    assert!(b.account.connect_account(a.peer).await.is_err());
    // A has ended the handshake, after taking what its exchange showed.
    tokio::time::timeout(Duration::from_secs(5), async {
        while a.account.mls_test_sessions().await.unwrap().0 == 0 {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("A never ended the handshake");
    assert_eq!(durable_remote(&a, b.peer).await, None, "stored by a failed handshake");
    reload(&a).await;
    assert_eq!(durable_remote(&a, b.peer).await, None, "stored after a restart");
    assert!(a.view().await.remote_records.is_empty());
}
/// A record held for an account that is not known (here one this device looked up itself) is
/// dropped when the account loads; a contact's stays.
#[tokio::test]
async fn record_of_account_not_known_is_dropped_at_load() {
    let (a, b, backend) = pair().await;
    let c_packet = packet(3, &[14], 3, NOW, NOW + 600, NOW * 1_000_000);
    let c_peer = derive_account(&Secret32::from([3; 32])).unwrap().peer_id();
    backend.packets.lock().unwrap().insert(c_peer, c_packet.clone());
    a.account.contact_test_add(c_peer).await.unwrap();
    for peer in [b.peer, c_peer] {
        a.account.refresh_record(peer).await.unwrap();
        assert!(durable_remote(&a, peer).await.is_some());
    }

    reload(&a).await;
    assert_eq!(durable_remote(&a, b.peer).await, None, "kept a record of no known account");
    let (kept, _) = durable_remote(&a, c_peer).await.expect("dropped a contact's record");
    assert_eq!(kept.as_slice(), c_packet.as_bytes().as_ref());
    let listed: Vec<PeerId> = a.view().await.remote_records.iter().map(|r| r.peer).collect();
    assert_eq!(listed, vec![c_peer]);
}
/// Connections from no device of a known account hold at most half of the incoming handshake
/// slots: eight silent ones leave room for a contact's device, which authenticates beside them,
/// and the four over their share are closed at once.
#[tokio::test]
async fn strangers_leave_handshake_slots_for_known_devices() {
    let (a, b, _) = pair().await;
    a.account.contact_test_add(b.peer).await.unwrap();
    a.account.refresh_record(b.peer).await.unwrap();
    let mut silent_ones = vec![];
    for _ in 0..8 {
        silent_ones.push(silent(&a).await);
    }
    tokio::time::timeout(Duration::from_secs(5), b.account.connect_account(a.peer))
        .await
        .expect("B waited behind silent connections")
        .expect("B found no slot beside silent connections");
    ready_with(&a, b.peer).await;
    tokio::time::sleep(Duration::from_secs(2)).await;
    let closed: Vec<_> = silent_ones
        .iter()
        .filter_map(|(_, conn)| conn.close_reason())
        .collect();
    assert_eq!(closed.len(), 4, "{closed:?}");
    assert!(closed.iter().all(closed_by_peer), "{closed:?}");
}
/// A (device 11), and B's device 12 as a raw peer with a session A dialed (`raw_peer`), and B's
/// record.
async fn raw_session() -> (Fixture, iroh::Endpoint, iroh::endpoint::Connection, SignedPacket) {
    let own = packet(1, &[11], 1, NOW, NOW + 600, NOW * 1_000_000);
    let remote = packet(2, &[12], 2, NOW, NOW + 600, NOW * 1_000_000);
    let backend = Arc::new(Backend::default());
    for (seed, p) in [(1, &own), (2, &remote)] {
        let peer = derive_account(&Secret32::from([seed; 32])).unwrap().peer_id();
        backend.packets.lock().unwrap().insert(peer, p.clone());
    }
    let a = Fixture::new(1, 11, &own, backend).await;
    let (raw, conn) = raw_peer(&a, 2, 12, remote.clone()).await;
    (a, raw, conn, remote)
}
/// Holds A's actor in a read that waits for A's store, then opens connections to A until its
/// input channel is full: the transport refuses one with "account busy". The actor goes on once
/// the pause is released.
async fn hold_full(
    a: &Fixture,
) -> (chat_core::storage_fixture::Pause, Vec<(iroh::Endpoint, iroh::endpoint::Connection)>) {
    use iroh::endpoint::ConnectionError::ApplicationClosed;
    let pause = a.account.storage_test_fixture().pause().await;
    pause.wait_entered().await;
    let account = a.account.clone();
    tokio::spawn(async move { account.messages().list_conversations(None, 50).await });
    let mut queued = vec![];
    for _ in 0..40 {
        queued.push(silent(a).await);
    }
    let busy = |conn: &iroh::endpoint::Connection| {
        matches!(conn.close_reason(), Some(ApplicationClosed(close)) if close.reason.as_ref() == b"account busy")
    };
    tokio::time::timeout(Duration::from_secs(5), async {
        while !queued.iter().any(|(_, conn)| busy(conn)) {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("A's input channel never filled");
    (pause, queued)
}
/// A busy account does not close a healthy session: with A's actor held and its input channel
/// full, a control frame from B waits, is answered once the actor goes on, and the session
/// still carries frames after it.
#[tokio::test]
async fn full_queue_waits_to_answer_a_peer_frame() {
    let (a, _raw, conn, remote) = raw_session().await;
    let (pause, _queued) = hold_full(&a).await;
    let (mut send, mut recv) = conn.open_bi().await.unwrap();
    send_control(&mut send, &control(2, remote.as_bytes())).await;
    send.finish().unwrap();
    assert!(
        tokio::time::timeout(Duration::from_secs(1), conn.closed()).await.is_err(),
        "a full queue closed the session: {:?}",
        conn.close_reason()
    );
    pause.release();
    tokio::time::timeout(Duration::from_secs(5), read_control(&mut recv))
        .await
        .expect("the frame was not answered once the actor went on");
    let (mut send, mut recv) = conn.open_bi().await.unwrap();
    send_control(&mut send, &control(2, remote.as_bytes())).await;
    send.finish().unwrap();
    tokio::time::timeout(Duration::from_secs(5), read_control(&mut recv))
        .await
        .expect("the session stopped answering");
    assert!(conn.close_reason().is_none(), "{:?}", conn.close_reason());
}
/// A session that ends while A's actor is held and its input channel full is reported closed
/// once the actor goes on.
#[tokio::test]
async fn session_ended_while_queue_full_is_reported_closed() {
    let (a, _raw, conn, _) = raw_session().await;
    let b_peer = derive_account(&Secret32::from([2; 32])).unwrap().peer_id();
    ready_with(&a, b_peer).await;
    let (pause, _queued) = hold_full(&a).await;
    conn.close(0u32.into(), b"done");
    // Time for A's side of the session to see the close while the channel is full.
    tokio::time::sleep(Duration::from_millis(500)).await;
    pause.release();
    ended_with(&a, b_peer).await;
}
/// A connect spawned on its own, so the test reads A while it is out.
fn connect_out(
    from: &Fixture,
    to: PeerId,
) -> tokio::task::JoinHandle<Result<(), CoreError>> {
    let account = from.account.clone();
    tokio::spawn(async move { account.connect_account(to).await })
}
/// The account does not wait for the lookup a connect starts: reads answer while A's record
/// network holds the lookup of B's record, and once it returns the connect ends as before, with
/// a ready session with B.
#[tokio::test]
async fn held_connect_lookup_leaves_reads_answering() {
    let (a, b, a_backend) = apart().await;
    let held = Arc::new(Held {
        peer: b.peer,
        entered: Default::default(),
        release: Default::default(),
    });
    *a_backend.hold.lock().unwrap() = Some(held.clone());
    let connect = connect_out(&a, b.peer);
    tokio::time::timeout(Duration::from_secs(5), held.entered.notified())
        .await
        .expect("A did not look up B's record");
    reads_answer(&a.account).await;
    assert!(!connect.is_finished(), "the connect ended while the lookup was held");
    *a_backend.hold.lock().unwrap() = None;
    held.release.notify_one();
    tokio::time::timeout(Duration::from_secs(10), connect)
        .await
        .expect("the connect did not end once the lookup returned")
        .unwrap()
        .unwrap();
    ready_with(&a, b.peer).await;
}
/// The account does not wait for the dial and exchange a connect starts: B answers A's dial only
/// once B's own lookup of A's record returns, which B's record network holds. Reads on A answer
/// meanwhile, and once B answers the connect ends as before.
#[tokio::test]
async fn held_connect_dial_leaves_reads_answering() {
    let (a, b, _, b_backend) = apart_backends().await;
    let held = Arc::new(Held {
        peer: a.peer,
        entered: Default::default(),
        release: Default::default(),
    });
    *b_backend.hold.lock().unwrap() = Some(held.clone());
    let connect = connect_out(&a, b.peer);
    tokio::time::timeout(Duration::from_secs(5), held.entered.notified())
        .await
        .expect("A's dial did not reach B");
    reads_answer(&a.account).await;
    assert!(!connect.is_finished(), "the connect ended while B held its answer");
    *b_backend.hold.lock().unwrap() = None;
    held.release.notify_one();
    tokio::time::timeout(Duration::from_secs(10), connect)
        .await
        .expect("the connect did not end once B answered")
        .unwrap()
        .unwrap();
    ready_with(&a, b.peer).await;
}

#[path = "support/sql_account_store.rs"]
mod sql_store;
