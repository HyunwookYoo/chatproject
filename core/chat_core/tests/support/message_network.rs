use chat_core::account::{
    AccountHandle, AccountServices, AccountView, DeviceKind, Generation, IdentityRecord, Lookup,
    PeerId, RecordBackend, RecordDevice, RecordFuture, Secret32, StoreId,
    clock::FakeClock,
    derive_account, derive_device, record_packet, sign_cert,
    storage::{KeyProtector, Store, StoredPlaintext},
};
use chat_core::{
    CoreConfig, CoreError, CoreEvent, CoreSlot, ErrorCode, EventBus, EventSink, NetworkOp,
    NetworkReply, NetworkState,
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
#[path = "account_store.rs"]
mod support;
#[path = "online.rs"]
mod online;
const NOW: u64 = 1_800_000_000;
#[derive(Default)]
struct Backend {
    packets: Mutex<BTreeMap<PeerId, SignedPacket>>,
    offline: AtomicBool,
    publish_error: Mutex<Option<ErrorCode>>,
    /// How long a put takes.
    put_takes: Mutex<Duration>,
    publishes: Mutex<Vec<SignedPacket>>,
    lookup_holds: Mutex<BTreeMap<PeerId,Arc<tokio::sync::Notify>>>,
    lookup_starts: Mutex<Vec<PeerId>>,
    /// Every account that was looked up.
    looked_up: Mutex<Vec<PeerId>>,
    /// Lookups find nothing, whatever `packets` holds.
    misses: AtomicBool,
    /// A put below the number of the packet that is held is refused, as the nodes of the DHT do.
    keeps_newest: AtomicBool,
    /// The push proxy every core started on this backend reaches (M7 `push_network.rs`).
    push: Mutex<Option<Arc<dyn chat_core::push::PushProxy>>>,
    /// The queue server every core started on this backend reaches, as the core with this
    /// clock sees it (M8 `queue_network.rs`).
    queue: Mutex<Option<QueueAt>>,
}
type QueueAt = Arc<dyn Fn(&Arc<FakeClock>) -> Arc<dyn chat_core::queue::QueueServer> + Send + Sync>;
/// The services of a core on `backend`: its records, `clock`, and the backend's push proxy and
/// queue server.
fn services(backend: Arc<Backend>, clock: Arc<FakeClock>) -> AccountServices {
    AccountServices::new(backend.clone(), clock.clone())
        .with_push_proxy(Arc::new(BackendPush(backend.clone())))
        .with_queue_server(Arc::new(BackendQueue(backend, clock)))
}
/// Forwards each queue request to the server the backend holds at that time (none:
/// unreachable). A core sends none before `queue_configure` gives it an address.
struct BackendQueue(Arc<Backend>, Arc<FakeClock>);
impl BackendQueue {
    fn at(&self) -> Option<Arc<dyn chat_core::queue::QueueServer>> {
        let at = self.0.queue.lock().unwrap().clone()?;
        Some(at(&self.1))
    }
}
fn unreachable_queue() -> chat_core::queue::QueueFuture {
    Box::pin(async { Err(chat_core::queue::QueueError::Network) })
}
impl chat_core::queue::QueueServer for BackendQueue {
    fn create(&self, items: Vec<chat_core::queue::CreateItem>) -> chat_core::queue::QueueFuture {
        self.at()
            .map_or_else(unreachable_queue, |s| s.create(items))
    }
    fn send(&self, items: Vec<chat_core::queue::SendItem>) -> chat_core::queue::QueueFuture {
        self.at().map_or_else(unreachable_queue, |s| s.send(items))
    }
    fn recv(&self, items: Vec<chat_core::queue::RecvItem>) -> chat_core::queue::QueueFuture {
        self.at().map_or_else(unreachable_queue, |s| s.recv(items))
    }
    fn ack(&self, items: Vec<chat_core::queue::AckItem>) -> chat_core::queue::QueueFuture {
        self.at().map_or_else(unreachable_queue, |s| s.ack(items))
    }
    fn delete(&self, items: Vec<chat_core::queue::DeleteItem>) -> chat_core::queue::QueueFuture {
        self.at()
            .map_or_else(unreachable_queue, |s| s.delete(items))
    }
}
/// Forwards each push request to the proxy the backend holds at that time (none: unreachable).
/// A core sends none before `push_configure` gives it a proxy address.
struct BackendPush(Arc<Backend>);
impl chat_core::push::PushProxy for BackendPush {
    fn handle(
        &self,
        request: chat_core::push::HandleRequest,
    ) -> chat_core::push::PushFuture<chat_core::push::HandleResponse> {
        match self.0.push.lock().unwrap().clone() {
            Some(proxy) => proxy.handle(request),
            None => Box::pin(async { Err(chat_core::push::PushError::Network) }),
        }
    }
    fn push(
        &self,
        request: chat_core::push::PushRequest,
    ) -> chat_core::push::PushFuture<chat_core::push::PushResponse> {
        match self.0.push.lock().unwrap().clone() {
            Some(proxy) => proxy.push(request),
            None => Box::pin(async { Err(chat_core::push::PushError::Network) }),
        }
    }
}
impl RecordBackend for Backend {
    fn lookup(&self, peer: PeerId) -> RecordFuture<'_, Lookup> {
        Box::pin(async move {
            self.looked_up.lock().unwrap().push(peer);
            let hold=self.lookup_holds.lock().unwrap().get(&peer).cloned();
            if let Some(hold)=hold {
                self.lookup_starts.lock().unwrap().push(peer);
                hold.notified().await;
            }
            if self.offline.load(Ordering::SeqCst) {
                return Err(CoreError::new(
                    ErrorCode::RecordUnavailable,
                    "offline fixture",
                ));
            }
            if self.misses.load(Ordering::SeqCst) {
                return Ok(Lookup::CompletedAbsent);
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
            let takes = *self.put_takes.lock().unwrap();
            tokio::time::sleep(takes).await;
            if let Some(code) = *self.publish_error.lock().unwrap() {
                return Err(CoreError::new(code, "injected publish failure"));
            }
            let peer = PeerId(packet.as_bytes()[..32].try_into().unwrap());
            let mut packets = self.packets.lock().unwrap();
            if self.keeps_newest.load(Ordering::SeqCst)
                && packets.get(&peer).is_some_and(|held| held.timestamp() > packet.timestamp())
            {
                return Err(CoreError::new(ErrorCode::RecordConflict, "not the most recent"));
            }
            packets.insert(peer, packet.clone());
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
    #[allow(dead_code)]
    bus: EventBus,
    /// Every event this core published since it started.
    #[allow(dead_code)]
    events: Arc<Events>,
    account: AccountHandle,
    peer: PeerId,
    clock: Arc<FakeClock>,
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
        Self::with_protector(seed, device_seed, signed, backend, support::protector(), None).await
    }
    /// As `new`, with `relay` as the home relay, which the local profile has no address lookup
    /// beside: without a route (`route`) or a relay URL to dial by, no other device is found.
    #[allow(dead_code)] // Shared harness; only the relay hint tests use a relay.
    async fn on_relay(
        seed: u8,
        device_seed: u8,
        signed: &SignedPacket,
        backend: Arc<Backend>,
        relay: &iroh::RelayUrl,
    ) -> Self {
        let protector = support::protector();
        Self::with_protector(seed, device_seed, signed, backend, protector, Some(relay.clone()))
            .await
    }
    async fn with_protector(
        seed: u8,
        device_seed: u8,
        signed: &SignedPacket,
        backend: Arc<Backend>,
        protector: Arc<dyn KeyProtector>,
        relay: Option<iroh::RelayUrl>,
    ) -> Self {
        Self::seeded(seed, device_seed, signed, backend, protector, relay, 0).await
    }
    /// As `with_protector`, with `contacts` more contacts in the stored account, each with a
    /// current record (`storage_fixture::with_contacts`).
    async fn seeded(
        seed: u8,
        device_seed: u8,
        signed: &SignedPacket,
        backend: Arc<Backend>,
        protector: Arc<dyn KeyProtector>,
        relay: Option<iroh::RelayUrl>,
        contacts: u32,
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
            .bytes(&[0x83, 1, 0x80, 0xf6])
            .unwrap();
        {
            let mut stored = StoredPlaintext {
                installation: device.installation_id().0,
                payload: Zeroizing::new(payload.into_writer()),
            };
            if contacts > 0 {
                stored = chat_core::storage_fixture::with_contacts(&stored, contacts, NOW);
            }
            let mut store = Store::open(dir.path(), protector.clone()).unwrap();
            store.commit(&stored).unwrap();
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
        network.configure_local(relay).await.unwrap();
        let clock = Arc::new(FakeClock::new(NOW, 0));
        let account = slot
            .open_account_with_services(protector, services(backend, clock.clone()))
            .unwrap();
        // Like `go_online`: long, and it leaves the CPUs to the core that opens.
        tokio::time::timeout(Duration::from_secs(60), async {
            while account.lifecycle_status() == 1 {
                tokio::time::sleep(Duration::from_millis(5)).await;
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
            bus,
            events,
            account,
            peer,
            clock,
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
    #[allow(dead_code)] // Shared harness; only authentication tests inspect the account view.
    async fn view(&self) -> AccountView {
        self.account.snapshot().await.unwrap()
    }
    /// Every account this core announced as added through one of its invites, with the
    /// conversation and the alias it got, in order.
    #[allow(dead_code)] // Shared harness; only the invite-consent tests count these.
    fn introduced(&self) -> Vec<(PeerId, chat_core::ConversationId, String)> {
        self.events
            .0
            .lock()
            .unwrap()
            .iter()
            .filter_map(|event| match event {
                CoreEvent::ContactIntroduced {
                    peer,
                    conversation,
                    alias,
                } => Some((*peer, *conversation, alias.clone())),
                _ => None,
            })
            .collect()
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
    // The M4 network tests exercise the kind 16 protocol, which M5 keeps for M4 peers: both
    // cores are the M4-peer fixture (kind 16 only). M5 messaging is tested in `mls_*.rs`.
    a.account.message_test_m4_peer(true).await.unwrap();
    b.account.message_test_m4_peer(true).await.unwrap();
    a.route(&b).await;
    b.route(&a).await;
    (a, b, backend)
}

#[path = "sql_account_store.rs"]
mod sql_store;
use chat_core::storage_fixture::{BlockReason, DeliveryState, MessageId, MessageMutation};
async fn enqueue(a: &Fixture, b: &Fixture) -> chat_core::storage_fixture::MessageView {
    let messages = a.account.storage_test_fixture().messages().await.unwrap();
    let view = messages
        .enqueue(
            b.peer,
            MessageId([9; 16]),
            "private text".into(),
            NOW * 1000,
        )
        .await
        .unwrap();
    // The M4-peer fixture (`pair`) queues its plaintext frame with the text, as M4 did.
    messages.m4_encode(view.key).await.unwrap();
    view
}
#[allow(dead_code)]
async fn enable_read_sharing(reader: &Fixture) {
    let mut settings = reader.account.queue_state().await.unwrap().services;
    settings.share_read = true;
    reader.account.set_service_settings(settings).await.unwrap();
}

async fn contacts(a: &Fixture, b: &Fixture) {
    let invite = b.account.create_invite(None).await.unwrap();
    a.account
        .accept_invite(invite, "remote".into(), None)
        .await
        .unwrap();
}
