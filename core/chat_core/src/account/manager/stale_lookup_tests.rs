use super::*;
use crate::account::{
    AccountKeys, DeviceKind, Generation, IdentityRecord, Lookup, RecordBackend, RecordDevice,
    RecordFuture, RevocationNotifier, RevokeIntent, Secret32, StoreId,
    clock::FakeClock,
    connection::RemoteRecord,
    publication::{PacketIntent, PacketOperation, SignedRecord},
};
use std::sync::{
    Mutex,
    atomic::{AtomicBool, AtomicUsize},
};

const NOW: u64 = 1000;
const ACCEPTED_SEQ: u64 = 1_000_000_000;
const OLD_SEQ: u64 = 900_000_000;

struct Protector;
impl KeyProtector for Protector {
    fn protect(&self, _: StoreId, secret: &Secret32) -> Result<Vec<u8>, CoreError> {
        Ok(secret.as_bytes().iter().map(|b| b ^ 0xa7).collect())
    }
    fn unprotect(&self, _: StoreId, blob: &[u8]) -> Result<Secret32, CoreError> {
        Ok(Secret32::from(std::array::from_fn(|i| blob[i] ^ 0xa7)))
    }
    fn delete(&self, _: StoreId) -> Result<(), CoreError> {
        Ok(())
    }
}

struct Backend {
    lookup: Mutex<Option<pkarr::SignedPacket>>,
    /// How many lookups were made.
    lookups: AtomicUsize,
    published: AtomicUsize,
    published_bytes: Mutex<Vec<Vec<u8>>>,
    publish_error: Mutex<Option<ErrorCode>>,
    publish_hang: AtomicBool,
    clock_after_publish: Mutex<Option<(Arc<FakeClock>, u64)>>,
    lifecycle_after_publish: Mutex<Option<Arc<Shared>>>,
    notified: AtomicUsize,
    clock_after_lookup: Mutex<Option<(Arc<FakeClock>, u64)>>,
    unavailable: AtomicBool,
}
impl RecordBackend for Backend {
    fn lookup(&self, _: PeerId) -> RecordFuture<'_, Lookup> {
        self.lookups.fetch_add(1, Ordering::SeqCst);
        Box::pin(async {
            tokio::task::yield_now().await;
            if let Some((clock, time)) = self.clock_after_lookup.lock().unwrap().take() {
                clock.set_unix_seconds(time);
            }
            if self.unavailable.load(Ordering::SeqCst) {
                return Err(unavailable(ErrorCode::RecordUnavailable));
            }
            Ok(self
                .lookup
                .lock()
                .unwrap()
                .clone()
                .map_or(Lookup::CompletedAbsent, Lookup::Found))
        })
    }
    fn publish<'a>(&'a self, packet: &'a pkarr::SignedPacket) -> RecordFuture<'a, ()> {
        Box::pin(async {
            self.published.fetch_add(1, Ordering::SeqCst);
            self.published_bytes
                .lock()
                .unwrap()
                .push(packet.as_bytes().to_vec());
            tokio::task::yield_now().await;
            if let Some((clock, time)) = self.clock_after_publish.lock().unwrap().take() {
                clock.set_unix_seconds(time);
            }
            if let Some(shared) = self.lifecycle_after_publish.lock().unwrap().take() {
                shared.requests.send_modify(|request| {
                    request.ticket += 1;
                    request.suspend = true;
                });
            }
            if self.publish_hang.load(Ordering::SeqCst) {
                std::future::pending::<()>().await;
            }
            if let Some(code) = *self.publish_error.lock().unwrap() {
                return Err(unavailable(code));
            }
            Ok(())
        })
    }
}
impl RevocationNotifier for Backend {
    fn notify<'a>(&'a self, _: &'a RevokeIntent) -> RecordFuture<'a, ()> {
        Box::pin(async {
            self.notified.fetch_add(1, Ordering::SeqCst);
            Ok(())
        })
    }
}
#[derive(Default)]
struct Events(Mutex<Vec<crate::CoreEvent>>);
impl crate::EventSink for Events {
    fn send(&self, event: crate::CoreEvent) -> bool {
        self.0.lock().unwrap().push(event);
        true
    }
}

fn signed(keys: &AccountKeys, record: &IdentityRecord, seq: u64) -> SignedRecord {
    SignedRecord::new(
        crate::account::record_packet(keys, record, seq).unwrap(),
        keys.peer_id(),
    )
    .unwrap()
}
fn local_fixture(seed: u8) -> LocalAccount {
    let mut local = crate::account::recovery::local_account(
        crate::account::derive_account(&Secret32::from([seed; 32])).unwrap(),
        PublishIntent::LocalCreate,
        1,
    )
    .unwrap();
    let record = IdentityRecord {
        generation: Generation([seed; 16]),
        issued_at: 900,
        expires_at: 2000,
        devices: vec![RecordDevice {
            installation_id: local.device.installation_id(),
            transport_public_key: local.device.transport_public_key(),
            kind: DeviceKind::Desktop,
        }],
    };
    let accepted = signed(&local.keys, &record, ACCEPTED_SEQ);
    let unrelated = crate::account::derive_device(Secret32::from([seed + 20; 32])).unwrap();
    local.records = RecordState {
        generation: record.generation,
        accepted: Some(accepted.clone()),
        conflict: None,
        observed_seq: ACCEPTED_SEQ,
        allocated_seq: ACCEPTED_SEQ + 20,
        tombstones: vec![
            RevokeIntent::sign(
                &local.keys,
                record.generation,
                accepted.hash,
                &RecordDevice {
                    installation_id: unrelated.installation_id(),
                    transport_public_key: unrelated.transport_public_key(),
                    kind: DeviceKind::Desktop,
                },
                NOW,
            )
            .unwrap(),
        ],
        pending: vec![],
        state: PublicationState::Observed,
    };
    local
}

struct Harness {
    manager: Manager,
    backend: Arc<Backend>,
    clock: Arc<FakeClock>,
    events: Arc<Events>,
    _dir: tempfile::TempDir,
}
impl Harness {
    async fn new(local: LocalAccount, packet: Option<pkarr::SignedPacket>) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().to_owned();
        let (store, _) = tokio::task::spawn_blocking(move || {
            StorageHandle::open_blocking(root, Arc::new(Protector))
        })
        .await
        .unwrap()
        .unwrap();
        let bus = crate::EventBus::new();
        let events = Arc::new(Events::default());
        bus.subscribe(events.clone());
        // No endpoint is bound: these tests exercise the account/storage boundary only.
        let network = NetworkHandle::spawn(
            &tokio::runtime::Handle::current(),
            crate::transport::NetworkProfile::Public,
            bus.clone(),
        );
        let ticket = network.begin_account();
        store.invalidate(ticket);
        let request = Request {
            ticket,
            suspend: false,
        };
        let (requests, _) = watch::channel(request);
        let shared = Arc::new(Shared {
            store: store.clone(),
            network,
            requests,
            status: AtomicU64::new((ticket << 2) | 1),
            push: Default::default(),
            queue: Default::default(),
        });
        let backend = Arc::new(Backend {
            lookup: Mutex::new(packet),
            lookups: AtomicUsize::new(0),
            published: AtomicUsize::new(0),
            published_bytes: Mutex::new(vec![]),
            publish_error: Mutex::new(None),
            publish_hang: AtomicBool::new(false),
            clock_after_publish: Mutex::new(None),
            lifecycle_after_publish: Mutex::new(None),
            notified: AtomicUsize::new(0),
            clock_after_lookup: Mutex::new(None),
            unavailable: AtomicBool::new(false),
        });
        let clock = Arc::new(FakeClock::new(NOW, 0));
        let state = AccountState::Active(Box::new(local));
        store.resume().await.unwrap();
        store.commit_account(state.encode()).await.unwrap();
        let manager = Manager {
            messages: Default::default(),
            pair: Default::default(),
            auth: Default::default(),
            bus,
            store,
            state: Some(state),
            creation: None,
            cleanup_pending: false,
            revision: 1,
            public_revision: 0,
            last_public_view: None,
            lock_error: None,
            shared,
            services: AccountServices {
                backend: Some(backend.clone()),
                clock: clock.clone(),
                notifier: Some(backend.clone()),
                push: None,
                queue: None,
                record_relay_disabled: Default::default(),
            },
            publish_retry: Default::default(),
            next_publish: None,
            next_publish_at: 0,
            publishing: None,
            keeping: None,
            publish_queue: Default::default(),
        };
        Self {
            manager,
            backend,
            clock,
            events,
            _dir: dir,
        }
    }
    fn bytes(&self) -> Vec<u8> {
        self.manager
            .state
            .as_ref()
            .unwrap()
            .encode()
            .payload
            .to_vec()
    }
    /// A lookup of `peer`'s record taken as a Refresh or a connect takes it (`remote_lookup`).
    async fn remote_record(&mut self, peer: PeerId) -> Result<SignedRecord, CoreError> {
        let request = self.manager.ready()?;
        let lookup = self.backend.lookup(peer).await;
        self.manager
            .finish_remote_record(peer, lookup, request, true)
            .await
    }
    fn no_effects(&self) {
        assert_eq!(self.backend.published.load(Ordering::SeqCst), 0);
        assert_eq!(self.backend.notified.load(Ordering::SeqCst), 0);
    }
    async fn reload(&mut self) {
        self.manager.state = None;
        self.manager.store.suspend().await.unwrap();
        self.manager.store.resume().await.unwrap();
        let stored = self.manager.store.load_account().await.unwrap().unwrap();
        self.manager.state = Some(AccountState::decode(&stored).unwrap());
    }
}

#[tokio::test]
async fn stale_lookup_own_unavailable_preserves_durable_authority_and_tombstone() {
    let local = local_fixture(1);
    let old = signed(
        &local.keys,
        &local.records.accepted.as_ref().unwrap().record,
        OLD_SEQ,
    );
    let mut h = Harness::new(local, Some(old.packet.clone())).await;
    let before = h.bytes();
    let accepted = h.manager.local().unwrap().records.accepted.clone().unwrap();
    assert!(h.manager.local_authorized());
    // As after a lookup that finds nothing, the accepted packet is put again.
    h.manager.publication(Action::Refresh).await.unwrap();
    assert_eq!(
        *h.backend.published_bytes.lock().unwrap(),
        [accepted.packet.as_bytes().to_vec()]
    );
    assert_eq!(h.bytes(), before);
    assert_eq!(h.manager.revision, 1);
    assert!(h.manager.local_authorized());
    assert_eq!(h.backend.notified.load(Ordering::SeqCst), 0);
    h.reload().await;
    assert_eq!(h.bytes(), before);
    assert!(h.manager.local_authorized());
    assert_eq!(h.manager.local().unwrap().records.tombstones.len(), 1);
    // A privileged operation also requires a fresh lookup base.
    let target = h.manager.local().unwrap().records.tombstones[0].target_installation;
    assert_eq!(
        h.manager
            .publication(Action::Revoke(target))
            .await
            .unwrap_err()
            .code,
        ErrorCode::RecordUnavailable
    );
    assert_eq!(h.bytes(), before);
    assert_eq!(h.backend.published.load(Ordering::SeqCst), 1);
    assert_eq!(h.backend.notified.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn stale_lookup_remote_uses_cached_provenance_without_installing_grant() {
    let mut local = local_fixture(1);
    let remote = local_fixture(2);
    let accepted = remote.records.accepted.as_ref().unwrap().clone();
    let old = signed(&remote.keys, &accepted.record, OLD_SEQ);
    let peer = remote.keys.peer_id();
    local.remote.push(RemoteRecord {
        peer,
        accepted: accepted.clone(),
        floor: ACCEPTED_SEQ,
        conflict: None,
    });
    let mut h = Harness::new(local, Some(old.packet.clone())).await;
    let before = h.bytes();
    let result = h.remote_record(peer).await.unwrap();
    assert_eq!(result.hash, accepted.hash);
    assert_eq!(h.bytes(), before);
    assert!(h.manager.auth.cached_lookups.contains(&peer));
    assert!(
        h.manager.auth.registry.0.lock().unwrap().is_empty(),
        "lookup cannot install fresh-proof authority"
    );
    assert!(h.events.0.lock().unwrap().iter().any(|e| matches!(e, crate::CoreEvent::AccountCacheUsed { peer_id } if peer_id == &peer.to_string())));
    h.no_effects();
    h.reload().await;
    assert_eq!(h.bytes(), before);
    // The shared observer used by authenticated control finds nothing new in this packet either.
    let request = h.manager.ready().unwrap();
    h.manager.observe_remote(peer, old, request, true).await.unwrap();
    assert_eq!(h.bytes(), before);
}

#[tokio::test]
async fn stale_lookup_strict_candidate_matrix_preserves_conflict_paths() {
    // Every row of my own record must retain evidence rather than use the accepted cache, but for an
    // expired older copy, which is no evidence. Of a contact's record an equal seq must; a lower one
    // is no evidence, whatever it lists.
    for case in [
        "equal",
        "generation",
        "membership",
        "future",
        "expired",
        "above_accepted_below_floor",
    ] {
        let mut local = local_fixture(1);
        let mut record = local.records.accepted.as_ref().unwrap().record.clone();
        let mut seq = OLD_SEQ;
        match case {
            "equal" => {
                seq = ACCEPTED_SEQ;
                record.issued_at = 901;
            }
            "generation" => record.generation = Generation([9; 16]),
            "membership" => record.devices[0].kind = DeviceKind::Mobile,
            "future" => record.issued_at = 1400,
            "expired" => record.expires_at = NOW,
            "above_accepted_below_floor" => {
                seq = ACCEPTED_SEQ + 1;
                local.records.observed_seq = ACCEPTED_SEQ + 2;
            }
            _ => unreachable!(),
        }
        let candidate = signed(&local.keys, &record, seq);
        let mut h = Harness::new(local, Some(candidate.packet.clone())).await;
        let result = h.manager.publication(Action::Refresh).await;
        if case == "expired" {
            result.unwrap();
            assert!(h.manager.local().unwrap().records.conflict.is_none());
            assert!(h.manager.local_authorized());
        } else {
            assert_eq!(
                result.unwrap_err().code,
                if case == "future" {
                    ErrorCode::AccountRestricted
                } else {
                    ErrorCode::RecordConflict
                },
                "{case}"
            );
            assert_eq!(
                h.manager
                    .local()
                    .unwrap()
                    .records
                    .conflict
                    .as_ref()
                    .unwrap()
                    .hash,
                candidate.hash,
                "{case}"
            );
            assert!(!h.manager.local_authorized(), "{case}");
            h.no_effects();
        }

        let remote = local_fixture(2);
        let accepted = remote.records.accepted.as_ref().unwrap().clone();
        let mut record = accepted.record.clone();
        match case {
            "equal" => record.issued_at = 901,
            "generation" => record.generation = Generation([9; 16]),
            "membership" => record.devices[0].kind = DeviceKind::Mobile,
            "future" => record.issued_at = 1400,
            "expired" => record.expires_at = NOW,
            _ => {}
        }
        let candidate = signed(&remote.keys, &record, seq);
        let before = accepted.hash;
        let peer = remote.keys.peer_id();
        let mut local = local_fixture(1);
        let floor = if case == "above_accepted_below_floor" {
            ACCEPTED_SEQ + 2
        } else {
            ACCEPTED_SEQ
        };
        local.remote.push(RemoteRecord {
            peer,
            accepted,
            floor,
            conflict: None,
        });
        let mut h = Harness::new(local, Some(candidate.packet)).await;
        let result = h.remote_record(peer).await;
        let entry = &h.manager.local().unwrap().remote[0];
        if case == "above_accepted_below_floor" {
            // Newer, but something newer still was seen: no authority until that is found again.
            assert_eq!(result.err().unwrap().code, ErrorCode::AccountRestricted);
            assert_eq!(entry.accepted.hash, candidate.hash);
            assert!(entry.conflict.is_none());
            assert_eq!(entry.floor, floor);
            continue;
        }
        if case != "equal" {
            assert_eq!(result.unwrap().hash, before, "{case}");
            assert_eq!(entry.accepted.hash, before, "{case}");
            assert!(entry.conflict.is_none(), "{case}");
            assert_eq!(entry.floor, floor);
            assert!(h.manager.auth.cached_lookups.contains(&peer));
            h.no_effects();
            continue;
        }
        assert_eq!(result.err().unwrap().code, ErrorCode::RecordConflict, "{case}");
        assert_eq!(
            entry.conflict.as_ref().unwrap().hash,
            candidate.hash,
            "{case}"
        );
        assert_eq!(entry.floor, floor, "{case}");
        assert!(!h.manager.auth.cached_lookups.contains(&peer));
        h.no_effects();
    }
}

#[tokio::test]
async fn stale_lookup_ineligible_authority_keeps_own_strict_path() {
    for case in [
        "accepted_expired",
        "accepted_future",
        "higher_floor",
        "retained",
        "conflict_state",
        "pending",
        "current_tombstone",
    ] {
        let mut local = local_fixture(1);
        let mut accepted = local.records.accepted.as_ref().unwrap().record.clone();
        let candidate = signed(&local.keys, &accepted, OLD_SEQ);
        match case {
            "accepted_expired" => accepted.expires_at = NOW,
            "accepted_future" => accepted.issued_at = 1400,
            "higher_floor" => local.records.observed_seq = ACCEPTED_SEQ + 1,
            "retained" => {
                local.records.conflict = Some(candidate.clone());
                local.records.state = PublicationState::Conflict;
            }
            "conflict_state" => local.records.state = PublicationState::Conflict,
            "pending" => local.records.pending.push(PacketIntent {
                signed: local.records.accepted.as_ref().unwrap().clone(),
                base_hash: None,
                operation: PacketOperation::Renew,
                status: PacketStatus::Ready,
                revoke_nonce: None,
                recipients: None,
            }),
            "current_tombstone" => local.records.tombstones.push(
                RevokeIntent::sign(
                    &local.keys,
                    accepted.generation,
                    local.records.accepted.as_ref().unwrap().hash,
                    &accepted.devices[0],
                    NOW,
                )
                .unwrap(),
            ),
            _ => unreachable!(),
        }
        local.records.accepted = Some(signed(&local.keys, &accepted, ACCEPTED_SEQ));
        let mut h = Harness::new(local, Some(candidate.packet)).await;
        let before = h.bytes();
        let result = h.manager.publication(Action::Refresh).await.map_err(|e| e.code);
        assert_eq!(
            result,
            match case {
                "current_tombstone" | "accepted_future" => Err(ErrorCode::AccountRestricted),
                "higher_floor" => Err(ErrorCode::RecordConflict),
                // An older copy of the accepted record, handled as a lookup that finds nothing.
                _ => Ok(()),
            },
            "{case}"
        );
        if case == "current_tombstone" {
            assert_eq!(h.bytes(), before);
        } else {
            assert_eq!(
                h.manager.local().unwrap().records.conflict.is_some(),
                case == "higher_floor",
                "{case}"
            );
        }
        if case == "pending" {
            assert!(h.manager.local().unwrap().records.pending[0].status == PacketStatus::Ready);
        }
        if result.is_err() {
            h.no_effects();
        } else {
            assert_eq!(h.backend.published.load(Ordering::SeqCst), 1, "{case}");
        }
    }
}

#[tokio::test]
async fn stale_lookup_ineligible_remote_authority_keeps_strict_path() {
    for case in [
        "accepted_expired",
        "accepted_future",
        "higher_floor",
        "retained",
    ] {
        let remote = local_fixture(2);
        let mut accepted = remote.records.accepted.as_ref().unwrap().record.clone();
        let candidate = signed(&remote.keys, &accepted, OLD_SEQ);
        if case == "accepted_expired" {
            accepted.expires_at = NOW;
        }
        if case == "accepted_future" {
            accepted.issued_at = 1400;
        }
        let peer = remote.keys.peer_id();
        let mut local = local_fixture(1);
        local.remote.push(RemoteRecord {
            peer,
            accepted: signed(&remote.keys, &accepted, ACCEPTED_SEQ),
            floor: if case == "higher_floor" {
                ACCEPTED_SEQ + 1
            } else {
                ACCEPTED_SEQ
            },
            conflict: if case == "retained" {
                Some(candidate.clone())
            } else {
                None
            },
        });
        let accepted = local.remote[0].accepted.hash;
        let mut h = Harness::new(local, Some(candidate.packet)).await;
        let result = h.remote_record(peer).await.map(|r| r.hash).map_err(|e| e.code);
        assert_eq!(
            result,
            match case {
                // The held older copy is dropped, and the accepted record is still good.
                "retained" => Ok(accepted),
                // Nothing new, but no authority from a record that is not valid now.
                _ => Err(ErrorCode::AccountRestricted),
            },
            "{case}"
        );
        assert!(h.manager.local().unwrap().remote[0].conflict.is_none(), "{case}");
        assert_eq!(h.manager.auth.cached_lookups.contains(&peer), case == "retained", "{case}");
        h.no_effects();
    }
}

#[tokio::test]
async fn stale_lookup_invalid_account_or_signature_never_falls_back() {
    for bad_signature in [false, true] {
        let local = local_fixture(1);
        let remote = local_fixture(2);
        let peer = remote.keys.peer_id();
        let accepted = remote.records.accepted.as_ref().unwrap().clone();
        let valid = signed(
            &local.keys,
            &local.records.accepted.as_ref().unwrap().record,
            OLD_SEQ,
        )
        .packet;
        let invalid = if bad_signature {
            let mut serialized = vec![0; 8];
            serialized.extend_from_slice(valid.as_bytes());
            serialized[40] ^= 1;
            pkarr::SignedPacket::deserialize(&serialized).unwrap()
        } else {
            signed(&remote.keys, &accepted.record, OLD_SEQ).packet
        };
        let mut h = Harness::new(local, Some(invalid)).await;
        let before = h.bytes();
        assert_eq!(
            h.manager
                .publication(Action::Refresh)
                .await
                .unwrap_err()
                .code,
            ErrorCode::AuthFailed
        );
        assert_eq!(h.bytes(), before);
        h.no_effects();
        let mut local = local_fixture(1);
        local.remote.push(RemoteRecord {
            peer,
            accepted: accepted.clone(),
            floor: ACCEPTED_SEQ,
            conflict: None,
        });
        let packet = if bad_signature {
            let mut bytes = vec![0; 8];
            bytes.extend_from_slice(accepted.packet.as_bytes());
            bytes[40] ^= 1;
            pkarr::SignedPacket::deserialize(&bytes).unwrap()
        } else {
            valid
        };
        let mut h = Harness::new(local, Some(packet)).await;
        let before = h.bytes();
        assert_eq!(
            h.remote_record(peer).await.err().unwrap().code,
            ErrorCode::AuthFailed
        );
        assert_eq!(h.bytes(), before);
        assert!(!h.manager.auth.cached_lookups.contains(&peer));
        h.no_effects();
    }
}

#[tokio::test]
async fn stale_lookup_revalidates_time_after_lookup_await() {
    let local = local_fixture(1);
    let candidate = signed(
        &local.keys,
        &local.records.accepted.as_ref().unwrap().record,
        OLD_SEQ,
    );
    let mut h = Harness::new(local, Some(candidate.packet)).await;
    *h.backend.clock_after_lookup.lock().unwrap() = Some((h.clock.clone(), 2000));
    // The accepted record expired meanwhile: it is renewed, not put again as it was.
    h.manager.publication(Action::Refresh).await.unwrap();
    let records = &h.manager.local().unwrap().records;
    assert!(records.conflict.is_none());
    assert_eq!(records.pending[0].signed.record.issued_at, 2000);
    assert_eq!(
        *h.backend.published_bytes.lock().unwrap(),
        [records.pending[0].signed.packet.as_bytes().to_vec()]
    );
    assert!(!h.manager.local_authorized());
    let mut local = local_fixture(1);
    let remote = local_fixture(2);
    let accepted = remote.records.accepted.as_ref().unwrap().clone();
    let candidate = signed(&remote.keys, &accepted.record, OLD_SEQ);
    let peer = remote.keys.peer_id();
    local.remote.push(RemoteRecord {
        peer,
        accepted,
        floor: ACCEPTED_SEQ,
        conflict: None,
    });
    let mut h = Harness::new(local, Some(candidate.packet)).await;
    *h.backend.clock_after_lookup.lock().unwrap() = Some((h.clock.clone(), 2000));
    assert_eq!(
        h.remote_record(peer).await.err().unwrap().code,
        ErrorCode::AccountRestricted
    );
    assert!(h.manager.local().unwrap().remote[0].conflict.is_none());
    assert!(!h.manager.auth.cached_lookups.contains(&peer));
    h.no_effects();
}

#[tokio::test]
async fn stale_lookup_exact_accepted_and_completed_absence_keep_distinct_paths() {
    let local = local_fixture(1);
    let packet = local.records.accepted.as_ref().unwrap().packet.clone();
    let mut h = Harness::new(local, Some(packet.clone())).await;
    let before = h.bytes();
    h.manager.publication(Action::Refresh).await.unwrap();
    assert_eq!(h.bytes(), before);
    h.no_effects();
    h.backend.unavailable.store(true, Ordering::SeqCst);
    assert_eq!(
        h.manager
            .publication(Action::Refresh)
            .await
            .unwrap_err()
            .code,
        ErrorCode::RecordUnavailable
    );
    assert_eq!(
        h.manager.local().unwrap().records.state,
        PublicationState::LocalBlocked
    );
    assert_eq!(
        h.manager.local().unwrap().records.allocated_seq,
        ACCEPTED_SEQ + 20
    );
    h.no_effects();
    h.backend.unavailable.store(false, Ordering::SeqCst);
    *h.backend.lookup.lock().unwrap() = None;
    h.manager.publication(Action::Refresh).await.unwrap();
    assert_eq!(
        *h.backend.published_bytes.lock().unwrap(),
        [packet.as_bytes().to_vec()],
        "completed absence puts the accepted packet again"
    );
    assert_eq!(
        h.manager.local().unwrap().records.allocated_seq,
        ACCEPTED_SEQ + 20
    );
    assert_eq!(
        h.manager.local().unwrap().records.state,
        PublicationState::Observed
    );

    let mut local = local_fixture(1);
    let remote = local_fixture(2);
    let peer = remote.keys.peer_id();
    let accepted = remote.records.accepted.as_ref().unwrap().clone();
    local.remote.push(RemoteRecord {
        peer,
        accepted: accepted.clone(),
        floor: ACCEPTED_SEQ,
        conflict: None,
    });
    let mut h = Harness::new(local, Some(accepted.packet)).await;
    h.manager.auth.cached_lookups.insert(peer);
    h.remote_record(peer).await.unwrap();
    assert!(!h.manager.auth.cached_lookups.contains(&peer));
    *h.backend.lookup.lock().unwrap() = None;
    h.remote_record(peer).await.unwrap();
    assert!(h.manager.auth.cached_lookups.contains(&peer));
    h.no_effects();
}

#[tokio::test]
async fn stale_lookup_exact_ready_pending_keeps_acceptance_path() {
    let mut local = local_fixture(1);
    let pending = signed(
        &local.keys,
        &local.records.accepted.as_ref().unwrap().record,
        ACCEPTED_SEQ + 20,
    );
    local.records.pending.push(PacketIntent {
        signed: pending.clone(),
        base_hash: local.records.accepted.as_ref().map(|r| r.hash),
        operation: PacketOperation::Renew,
        status: PacketStatus::Ready,
        revoke_nonce: None,
        recipients: None,
    });
    local.records.state = PublicationState::Pending;
    let mut h = Harness::new(local, Some(pending.packet)).await;
    h.manager.publication(Action::Refresh).await.unwrap();
    let records = &h.manager.local().unwrap().records;
    assert_eq!(records.accepted.as_ref().unwrap().hash, pending.hash);
    assert_eq!(records.observed_seq, ACCEPTED_SEQ + 20);
    assert!(records.pending.is_empty());
    assert!(h.manager.local_authorized());
    h.no_effects();
}

/// What each way out of a conflict gives while the network returns the older packet:
/// [look again, confirm the found list, put the saved list again].
async fn ways_out(h: &mut Harness, old: [u8; 32], accepted: [u8; 32]) -> [Result<(), ErrorCode>; 3] {
    [
        h.manager.publication(Action::Refresh).await.map_err(|e| e.code),
        h.manager.publication(Action::Confirm(old)).await.map_err(|e| e.code),
        h.manager.republish_accepted_record(accepted).await.map_err(|e| e.code),
    ]
}

/// The only device renews its list, stays off for longer than a record lives, and its first
/// lookup returns the packet from before the renewal. Both list the same device.
#[tokio::test]
async fn an_older_packet_found_after_the_accepted_one_expired_is_no_conflict() {
    let mut local = local_fixture(1);
    local.records.tombstones.clear();
    local.records.allocated_seq = ACCEPTED_SEQ;
    let old = local.records.accepted.as_ref().unwrap().clone();
    let mut h = Harness::new(local, Some(old.packet.clone())).await;
    // A day on: the list is renewed, and the next lookup finds the renewal.
    let renewed = NOW + 24 * 3600;
    h.clock.set_unix_seconds(renewed);
    h.manager.publication(Action::Refresh).await.unwrap();
    let renewal = h.manager.local().unwrap().records.pending[0].signed.clone();
    *h.backend.lookup.lock().unwrap() = Some(renewal.packet.clone());
    h.manager.publication(Action::Refresh).await.unwrap();
    assert!(h.manager.local_authorized());
    // The device is off until the renewal has expired too.
    h.clock.set_unix_seconds(renewed + crate::account::RECORD_LIFETIME_SECONDS + 1);
    h.reload().await;
    *h.backend.lookup.lock().unwrap() = Some(old.packet.clone());

    let outcomes = ways_out(&mut h, old.hash, renewal.hash).await;

    let records = &h.manager.local().unwrap().records;
    assert!(
        records.state != PublicationState::Conflict && records.conflict.is_none(),
        "an older packet with the same device list is held as a conflict; \
         [refresh, confirm, republish] = {outcomes:?}"
    );
    // The unchanged list goes out as a new packet, and the device has its authority again.
    let sent = h.backend.published_bytes.lock().unwrap().last().unwrap().clone();
    let sent = SignedRecord::decode(&sent, h.manager.local().unwrap().keys.peer_id()).unwrap();
    assert!(sent.seq > renewal.seq);
    assert_eq!(sent.record.devices, renewal.record.devices);
    *h.backend.lookup.lock().unwrap() = Some(sent.packet);
    h.manager.publication(Action::Refresh).await.unwrap();
    assert!(h.manager.local_authorized());
}

/// A store that already holds such a conflict heals at its next lookup, without the person,
/// whether that lookup returns the older packet again or nothing.
#[tokio::test]
async fn a_saved_conflict_with_an_older_packet_of_the_same_list_heals_at_the_next_lookup() {
    for found in [true, false] {
        let mut local = local_fixture(1);
        local.records.tombstones.clear();
        local.records.allocated_seq = ACCEPTED_SEQ;
        let accepted = local.records.accepted.as_ref().unwrap().clone();
        let old = signed(&local.keys, &accepted.record, OLD_SEQ);
        local.records.conflict = Some(old.clone());
        local.records.state = PublicationState::Conflict;
        let mut h = Harness::new(local, found.then(|| old.packet.clone())).await;
        h.clock.set_unix_seconds(accepted.record.expires_at + 1);

        let outcomes = ways_out(&mut h, old.hash, accepted.hash).await;

        let sent = h.backend.published_bytes.lock().unwrap().last().cloned();
        let Some(sent) = sent else {
            panic!("no way out (found={found}); [refresh, confirm, republish] = {outcomes:?}");
        };
        let sent = SignedRecord::decode(&sent, h.manager.local().unwrap().keys.peer_id()).unwrap();
        assert!(sent.seq > accepted.seq);
        assert_eq!(sent.record.devices, accepted.record.devices);
        *h.backend.lookup.lock().unwrap() = Some(sent.packet);
        h.manager.publication(Action::Refresh).await.unwrap();
        assert!(h.manager.local_authorized());
    }
}

/// A saved conflict of that kind is dropped even when the lookup gets no answer, and a renewal
/// that was held with it goes out again as it was signed.
#[tokio::test]
async fn a_saved_conflict_with_an_older_packet_heals_when_a_lookup_gets_no_answer() {
    let mut local = local_fixture(1);
    local.records.tombstones.clear();
    let accepted = local.records.accepted.as_ref().unwrap().clone();
    let renewal = signed(&local.keys, &accepted.record, ACCEPTED_SEQ + 20);
    local.records.pending.push(PacketIntent {
        signed: renewal.clone(),
        base_hash: Some(accepted.hash),
        operation: PacketOperation::Renew,
        status: PacketStatus::Held,
        revoke_nonce: None,
        recipients: None,
    });
    local.records.conflict = Some(signed(&local.keys, &accepted.record, OLD_SEQ));
    local.records.state = PublicationState::Conflict;
    let mut h = Harness::new(local, None).await;
    h.backend.unavailable.store(true, Ordering::SeqCst);
    assert_eq!(
        h.manager.publication(Action::Refresh).await.unwrap_err().code,
        ErrorCode::RecordUnavailable
    );
    h.reload().await;
    let records = &h.manager.local().unwrap().records;
    assert!(records.conflict.is_none());
    assert_eq!(records.state, PublicationState::LocalBlocked);
    h.no_effects();
    h.backend.unavailable.store(false, Ordering::SeqCst);
    h.manager.publication(Action::Refresh).await.unwrap();
    assert_eq!(
        *h.backend.published_bytes.lock().unwrap(),
        [renewal.packet.as_bytes().to_vec()]
    );
    *h.backend.lookup.lock().unwrap() = Some(renewal.packet);
    h.manager.publication(Action::Refresh).await.unwrap();
    assert_eq!(h.manager.local().unwrap().records.state, PublicationState::Observed);
}

/// A real conflict stays, with its own evidence, whichever way an older copy of the accepted
/// record comes in after it.
#[tokio::test]
async fn an_older_packet_does_not_end_or_replace_another_conflict() {
    for case in ["membership", "generation", "equal", "add_waits"] {
        let mut local = local_fixture(1);
        local.records.tombstones.clear();
        let accepted = local.records.accepted.as_ref().unwrap().clone();
        let older = signed(&local.keys, &accepted.record, OLD_SEQ);
        let mut record = accepted.record.clone();
        let mut seq = OLD_SEQ - 1;
        match case {
            "membership" => record.devices[0].kind = DeviceKind::Mobile,
            "generation" => record.generation = Generation([9; 16]),
            "equal" => {
                record.issued_at += 1;
                seq = ACCEPTED_SEQ;
            }
            "add_waits" => local.records.pending.push(PacketIntent {
                signed: signed(&local.keys, &accepted.record, ACCEPTED_SEQ + 20),
                base_hash: Some(accepted.hash),
                operation: PacketOperation::Add,
                status: PacketStatus::Held,
                revoke_nonce: None,
                recipients: None,
            }),
            _ => unreachable!(),
        }
        let held = signed(&local.keys, &record, seq);
        local.records.conflict = Some(held.clone());
        local.records.state = PublicationState::Conflict;
        let mut h = Harness::new(local, Some(older.packet.clone())).await;
        for step in ["confirm", "authentication", "refresh", "refresh again"] {
            let result = match step {
                "confirm" => h.manager.publication(Action::Confirm(held.hash)).await,
                "authentication" => {
                    let request = h.manager.ready().unwrap();
                    h.manager.apply_record_change(&older, request).await
                }
                _ => h.manager.publication(Action::Refresh).await,
            };
            assert_eq!(result.unwrap_err().code, ErrorCode::RecordConflict, "{case} {step}");
            let records = &h.manager.local().unwrap().records;
            assert_eq!(records.state, PublicationState::Conflict, "{case} {step}");
            if case != "add_waits" {
                assert_eq!(records.conflict.as_ref().unwrap().hash, held.hash, "{case} {step}");
            }
            assert!(!h.manager.local_authorized(), "{case} {step}");
        }
        h.no_effects();
    }
}

/// This account with a contact's record: the peer, its accepted record, and an older copy of it.
fn contact_fixture() -> (LocalAccount, LocalAccount, SignedRecord, SignedRecord) {
    let mut local = local_fixture(1);
    let contact = local_fixture(2);
    let accepted = contact.records.accepted.as_ref().unwrap().clone();
    let older = signed(&contact.keys, &accepted.record, OLD_SEQ);
    local.remote.push(RemoteRecord {
        peer: contact.keys.peer_id(),
        accepted: accepted.clone(),
        floor: ACCEPTED_SEQ,
        conflict: None,
    });
    (local, contact, accepted, older)
}

/// A contact's older packet, found after its accepted record expired, is nothing new: no conflict,
/// and no authority from the expired record. The contact's next renewal is taken.
#[tokio::test]
async fn a_contacts_older_packet_found_after_the_accepted_one_expired_is_nothing_new() {
    let (local, contact, accepted, older) = contact_fixture();
    let peer = contact.keys.peer_id();
    let mut h = Harness::new(local, Some(older.packet)).await;
    h.clock.set_unix_seconds(2001);
    let before = h.bytes();
    let code = h.remote_record(peer).await.err().unwrap().code;
    let entry = &h.manager.local().unwrap().remote[0];
    assert!(entry.conflict.is_none(), "an older copy puts the contact in conflict: {code:?}");
    assert_eq!(code, ErrorCode::AccountRestricted, "an expired record gives no authority");
    assert_eq!(h.bytes(), before);
    assert!(!h.manager.auth.cached_lookups.contains(&peer));
    let mut record = accepted.record.clone();
    (record.issued_at, record.expires_at) = (2001, 3000);
    let renewal = signed(&contact.keys, &record, 2_001_000_000);
    *h.backend.lookup.lock().unwrap() = Some(renewal.packet.clone());
    assert_eq!(h.remote_record(peer).await.unwrap().hash, renewal.hash);
    h.no_effects();
}

/// A contact saved in such a conflict leaves it at the next lookup of its record, whatever that
/// lookup returns. An expired accepted record still gives no authority.
#[tokio::test]
async fn a_saved_contact_conflict_with_an_older_packet_heals_at_the_next_lookup() {
    for expired in [true, false] {
        for answer in ["older", "nothing", "none"] {
            let (mut local, contact, accepted, older) = contact_fixture();
            let peer = contact.keys.peer_id();
            local.remote[0].conflict = Some(older.clone());
            let packet = (answer == "older").then(|| older.packet.clone());
            let mut h = Harness::new(local, packet).await;
            h.backend.unavailable.store(answer == "none", Ordering::SeqCst);
            h.clock.set_unix_seconds(if expired { 2001 } else { NOW });
            let result = h.remote_record(peer).await.map(|r| r.hash).map_err(|e| e.code);
            h.reload().await;
            let entry = &h.manager.local().unwrap().remote[0];
            assert!(entry.conflict.is_none(), "{answer} expired={expired}: {result:?}");
            assert_eq!(entry.accepted.hash, accepted.hash);
            assert_eq!(entry.floor, ACCEPTED_SEQ);
            assert_eq!(
                result,
                if expired { Err(ErrorCode::AccountRestricted) } else { Ok(accepted.hash) },
                "{answer}"
            );
            // Without a fresh lookup, only as a cached record.
            assert_eq!(h.manager.auth.cached_lookups.contains(&peer), !expired);
            assert!(h.manager.auth.registry.0.lock().unwrap().is_empty());
            h.no_effects();
        }
    }
}

/// A contact's real conflict stays, with its own evidence, when an older copy of the accepted
/// record comes in after it, from a lookup or at authentication.
#[tokio::test]
async fn a_contacts_older_packet_does_not_end_or_replace_another_conflict() {
    for case in ["membership", "generation", "equal"] {
        let (mut local, contact, accepted, older) = contact_fixture();
        let peer = contact.keys.peer_id();
        let mut record = accepted.record.clone();
        match case {
            "membership" => record.devices[0].kind = DeviceKind::Mobile,
            "generation" => record.generation = Generation([9; 16]),
            "equal" => record.issued_at += 1,
            _ => unreachable!(),
        }
        let held = signed(&contact.keys, &record, ACCEPTED_SEQ);
        local.remote[0].conflict = Some(held.clone());
        let mut h = Harness::new(local, Some(older.packet.clone())).await;
        for step in ["authentication", "lookup", "lookup again"] {
            let result = if step == "authentication" {
                let request = h.manager.ready().unwrap();
                h.manager.observe_remote(peer, older.clone(), request, true).await
            } else {
                h.remote_record(peer).await.map(|_| ())
            };
            assert_eq!(result.unwrap_err().code, ErrorCode::RecordConflict, "{case} {step}");
            let entry = &h.manager.local().unwrap().remote[0];
            assert!(entry.conflict.as_ref().unwrap().hash == held.hash, "{case} {step}");
        }
        h.no_effects();
    }
}

#[path = "contact_list_tests.rs"]
mod contact_list_tests;

#[path = "retained_republish_tests.rs"]
mod retained_republish_tests;

#[path = "intro_tests.rs"]
mod intro_tests;
