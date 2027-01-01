#![cfg(all(feature = "test-hooks", debug_assertions))]
use chat_core::account::{
    AccountHandle, AccountPhase, AccountServices, FlowId, Lookup, PairDirection, PairPhase,
    PairTestStop, PeerId, PublicationState, RecordBackend, RecordFuture, Secret32, StoreId, TxId, clock::FakeClock,
    storage::KeyProtector,
};
use chat_core::{CoreConfig, CoreError, CoreSlot, ErrorCode, EventBus, NetworkOp, NetworkReply};
use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex},
    time::Duration,
};
const NOW: u64 = 1_800_000_000;
#[derive(Default)]
struct Protector {
    deleted: std::sync::atomic::AtomicUsize,
}
impl KeyProtector for Protector {
    fn protect(&self, _: StoreId, s: &Secret32) -> Result<Vec<u8>, CoreError> {
        Ok(s.as_bytes().to_vec())
    }
    fn unprotect(&self, _: StoreId, b: &[u8]) -> Result<Secret32, CoreError> {
        Ok(Secret32::from(<[u8; 32]>::try_from(b).unwrap()))
    }
    fn delete(&self, _: StoreId) -> Result<(), CoreError> {
        self.deleted
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Ok(())
    }
}
#[derive(Default)]
struct Backend {
    packets: Mutex<BTreeMap<PeerId, pkarr::SignedPacket>>,
    offline: std::sync::atomic::AtomicBool,
    hold_publish: std::sync::atomic::AtomicBool,
    published: std::sync::atomic::AtomicUsize,
    lookups: std::sync::atomic::AtomicUsize,
    /// The number of the one lookup that gets no answer; 0 for none.
    unanswered: std::sync::atomic::AtomicUsize,
    /// The number of the one lookup that hangs; 0 for none.
    stalled: std::sync::atomic::AtomicUsize,
    /// The number of the one lookup that finds this older list.
    older: Mutex<Option<(usize, pkarr::SignedPacket)>>,
    /// Every put is refused: the network holds a more recent record.
    refuse_publish: std::sync::atomic::AtomicBool,
    /// The next put is stored and gets no answer.
    stores_unanswered: std::sync::atomic::AtomicBool,
    publication_packets: Mutex<Vec<Vec<u8>>>,
}
impl RecordBackend for Backend {
    fn lookup(&self, p: PeerId) -> RecordFuture<'_, Lookup> {
        Box::pin(async move {
            let number = 1 + self
                .lookups
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            if number == self.stalled.load(std::sync::atomic::Ordering::SeqCst) {
                std::future::pending::<()>().await;
            }
            if let Some((at, packet)) = &*self.older.lock().unwrap()
                && *at == number
            {
                return Ok(Lookup::Found(packet.clone()));
            }
            if self.offline.load(std::sync::atomic::Ordering::SeqCst)
                || number == self.unanswered.load(std::sync::atomic::Ordering::SeqCst)
            {
                return Err(CoreError::new(
                    chat_core::ErrorCode::RecordUnavailable,
                    "offline fixture",
                ));
            }
            Ok(self
                .packets
                .lock()
                .unwrap()
                .get(&p)
                .cloned()
                .map(Lookup::Found)
                .unwrap_or(Lookup::CompletedAbsent))
        })
    }
    fn publish<'a>(&'a self, p: &'a pkarr::SignedPacket) -> RecordFuture<'a, ()> {
        Box::pin(async move {
            if self.refuse_publish.load(std::sync::atomic::Ordering::SeqCst) {
                return Err(CoreError::new(
                    chat_core::ErrorCode::RecordConflict,
                    "a more recent record",
                ));
            }
            if self.hold_publish.load(std::sync::atomic::Ordering::SeqCst) {
                return Err(CoreError::new(
                    chat_core::ErrorCode::RecordUnavailable,
                    "publish blocked",
                ));
            }
            self.published
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            self.publication_packets
                .lock()
                .unwrap()
                .push(p.as_bytes().to_vec());
            self.packets
                .lock()
                .unwrap()
                .insert(PeerId(p.as_bytes()[..32].try_into().unwrap()), p.clone());
            if self.stores_unanswered.swap(false, std::sync::atomic::Ordering::SeqCst) {
                return Err(CoreError::new(chat_core::ErrorCode::RecordUnavailable, "no answer"));
            }
            Ok(())
        })
    }
}
struct Fixture {
    _sql: sql_store::Store,
    _dir: tempfile::TempDir,
    slot: CoreSlot,
    a: AccountHandle,
    clock: Arc<FakeClock>,
    protector: Arc<Protector>,
    backend: Arc<dyn RecordBackend>,
}
#[tokio::test]
async fn fixture_drop_closes_sql_before_owned_tempdir() {
    let fixture = Fixture::new(false, Arc::new(Backend::default())).await;
    let path = fixture._dir.path().canonicalize().unwrap();
    let old_storage = fixture.a.storage_test_fixture();
    let fixture = fixture.restart().await;
    assert_eq!(old_storage.live_connections(), 0);
    let storage = fixture.a.storage_test_fixture();
    drop(fixture);
    sql_store::assert_closed_and_removed(path, storage);
}
impl Fixture {
    async fn restart(self) -> Self {
        self.restart_edit(|_| {}).await
    }
    async fn restart_edit(
        self,
        edit: impl FnOnce(&mut sql_store::Store),
    ) -> Self {
        let Self {
            _sql,
            _dir,
            slot,
            a,
            clock,
            protector,
            backend,
        } = self;
        drop(a);
        drop(slot);
        drop(_sql);
        let mut store = sql_store::Store::open(_dir.path(), protector.clone()).unwrap();
        edit(&mut store);
        drop(store);
        let slot = CoreSlot::new();
        slot.start(
            CoreConfig {
                data_dir: _dir.path().into(),
            },
            &EventBus::new(),
        )
        .unwrap();
        slot.network().unwrap().configure_local(None).await.unwrap();
        let a = slot
            .open_account_with_services(
                protector.clone(),
                AccountServices::new(backend.clone(), clock.clone()),
            )
            .unwrap();
        settled(&a).await;
        Self {
            _sql: sql_store::Store::from_fixture(a.storage_test_fixture()),
            _dir,
            slot,
            a,
            clock,
            protector,
            backend,
        }
    }
    async fn new(existing: bool, backend: Arc<dyn RecordBackend>) -> Self {
        Self::with_clock(existing, backend, Arc::new(FakeClock::new(NOW, 0))).await
    }
    async fn with_clock(
        existing: bool,
        backend: Arc<dyn RecordBackend>,
        clock: Arc<FakeClock>,
    ) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let slot = CoreSlot::new();
        slot.start(
            CoreConfig {
                data_dir: dir.path().into(),
            },
            &EventBus::new(),
        )
        .unwrap();
        slot.network().unwrap().configure_local(None).await.unwrap();
        let protector = Arc::new(Protector::default());
        let a = slot
            .open_account_with_services(
                protector.clone(),
                AccountServices::new(backend.clone(), clock.clone()),
            )
            .unwrap();
        tokio::time::timeout(Duration::from_secs(10), async {
            while a.lifecycle_status() == 1 {
                tokio::task::yield_now().await
            }
        })
        .await
        .unwrap();
        assert_eq!(a.lifecycle_status(), 0);
        if existing {
            let d = a.begin_create().await.unwrap();
            let answers = d.positions.map(|p| d.words[usize::from(p - 1)].clone());
            a.confirm_create(d.flow, answers).await.unwrap();
        }
        Self {
            _sql: sql_store::Store::from_fixture(a.storage_test_fixture()),
            _dir: dir,
            slot,
            a,
            clock,
            protector,
            backend,
        }
    }
    async fn route_to(&self, other: &Self) {
        let NetworkReply::Info(i) = other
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
            .account_target_for_test(i.ticket.unwrap())
            .await
            .unwrap();
    }
}
async fn settled(a: &AccountHandle) {
    tokio::time::timeout(Duration::from_secs(10), async {
        while a.lifecycle_status() == 1 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert_eq!(a.lifecycle_status(), 0);
}
async fn fresh(e: &Fixture, n: &Fixture, tx: Option<TxId>) -> FlowId {
    let d =
        n.a.pair_begin(PairDirection::NewDisplays, tx)
            .await
            .unwrap();
    e.route_to(n).await;
    e.a.pair_scan(d.qr.clone()).await.unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        while n
            .a
            .pair_view()
            .await
            .unwrap()
            .is_none_or(|v| v.sas.is_none())
        {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    d.flow
}
/// Both sides confirm the code, and the existing device has seen the new one's confirmation
/// (`AwaitingApproval`), which `pair_approve` requires: a fixed sleep alone lost that race on a
/// loaded runner.
async fn confirm_wait(e: &Fixture, n: &Fixture, flow: FlowId) {
    confirmations(e, n, flow).await;
    tokio::time::timeout(Duration::from_secs(5), async {
        while e
            .a
            .pair_view()
            .await
            .unwrap()
            .is_none_or(|v| v.phase != PairPhase::AwaitingApproval)
        {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    tokio::time::sleep(Duration::from_millis(80)).await;
}
async fn active(n: &Fixture) {
    tokio::time::timeout(Duration::from_secs(8), async {
        loop {
            if n.a.snapshot().await.unwrap().phase == AccountPhase::Active {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
}
async fn pending(n: &Fixture) {
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if n.a.snapshot().await.unwrap().phase == AccountPhase::PendingImport {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
}
async fn connected(direction: PairDirection) -> (Fixture, Fixture, FlowId, String) {
    let backend = Arc::new(Backend::default());
    let e = Fixture::new(true, backend.clone()).await;
    let n = Fixture::new(false, backend).await;
    let (owner, scanner) = if direction == PairDirection::NewDisplays {
        (&n, &e)
    } else {
        (&e, &n)
    };
    let d = owner.a.pair_begin(direction, None).await.unwrap();
    scanner.route_to(owner).await;
    assert_eq!(scanner.a.pair_scan(d.qr.clone()).await.unwrap(), d.flow);
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            if owner
                .a
                .pair_view()
                .await
                .unwrap()
                .is_some_and(|v| v.sas.is_some())
            {
                break;
            }
            tokio::task::yield_now().await
        }
    })
    .await
    .unwrap();
    (e, n, d.flow, d.qr.clone())
}
async fn confirmations(e: &Fixture, n: &Fixture, f: FlowId) {
    e.a.pair_confirm_code(f, true).await.unwrap();
    n.a.pair_confirm_code(f, true).await.unwrap();
}
async fn approve(e: &Fixture, f: FlowId) {
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if e.a.pair_approve(f).await.is_ok() {
                break;
            }
            tokio::task::yield_now().await
        }
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn durable_transfer_activates_exact_candidate() {
    let (e, n, flow, _) = connected(PairDirection::NewDisplays).await;
    let candidate = n.a.snapshot().await.unwrap().installation.unwrap();
    let peer = e.a.snapshot().await.unwrap().public_peer_id.unwrap();
    confirmations(&e, &n, flow).await;
    approve(&e, flow).await;
    let result = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let view = n.a.snapshot().await.unwrap();
            if view.phase == chat_core::account::AccountPhase::Active {
                assert_eq!(view.pair_resumes.len(), 1);
                assert_eq!(view.pair_resumes[0].role, chat_core::account::PairRole::New);
                assert_eq!(view.installation, Some(candidate));
                assert_eq!(view.public_peer_id, Some(peer));
                assert_eq!(view.publication.accepted.unwrap().devices.len(), 2);
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await;
    assert!(
        result.is_ok(),
        "durable receipt and observed membership must activate the same candidate"
    );
}

#[tokio::test]
async fn completed_history_releases_pending_quota_and_retains_exact_resume() {
    let backend = Arc::new(Backend::default());
    let mut e = Fixture::new(true, backend.clone()).await;
    let first = Fixture::new(false, backend.clone()).await;
    let flow = fresh(&e, &first, None).await;
    confirm_wait(&e, &first, flow).await;
    e.a.pair_approve(flow).await.unwrap();
    active(&first).await;
    let tx = first.a.snapshot().await.unwrap().pair_resumes[0].transaction;
    e.a.pair_cancel(flow).await.unwrap();
    first.a.pair_cancel(flow).await.unwrap();
    for cycle in 1..33 {
        eprintln!("retained_history_cycle={cycle}");
        let n = Fixture::new(false, backend.clone()).await;
        let flow = fresh(&e, &n, None).await;
        confirm_wait(&e, &n, flow).await;
        let started = std::time::Instant::now();
        e.a.pair_approve(flow).await.unwrap_or_else(|error| panic!("cycle {cycle}: {error}"));
        eprintln!("retained_history_cycle={cycle} stage=approved elapsed_ms={}", started.elapsed().as_millis());
        phase(&e.a, PairPhase::Observed).await;
        let peer = e.a.snapshot().await.unwrap().public_peer_id.unwrap();
        // Not waited for here, 32 times: the new device's own next look.
        n.a.refresh_record(peer).await.unwrap();
        active(&n).await;
        eprintln!("retained_history_cycle={cycle} stage=active elapsed_ms={}", started.elapsed().as_millis());
        let target = n.a.snapshot().await.unwrap().installation.unwrap();
        e.a.pair_cancel(flow).await.unwrap();
        n.a.pair_cancel(flow).await.unwrap();
        e.a.revoke_device(target).await.unwrap();
        e.a.refresh_record(peer).await.unwrap();
        assert!(e.a.snapshot().await.unwrap().pending_pair_transactions.is_empty());
    }
    e = e.restart().await;
    assert!(e.a.snapshot().await.unwrap().disclosure_possible);
    let flow = fresh(&e, &first, Some(tx)).await;
    confirm_wait(&e, &first, flow).await;
    e.a.pair_approve(flow).await.unwrap();
    assert_eq!(first.a.snapshot().await.unwrap().pair_resumes[0].transaction, tx);
}

#[tokio::test]
async fn failed_disclosure_commit_sends_zero() {
    let (e, n, f, _) = connected(PairDirection::NewDisplays).await;
    confirm_wait(&e, &n, f).await;
    e.a.storage_test_fixture().fault(chat_core::storage_fixture::CommitFault::BeforeCommit).await;
    assert!(e.a.pair_approve(f).await.is_err());
    assert_eq!(e.a.pair_test_bytes().await.unwrap().0, 0);
    assert_eq!(n.a.pair_test_bytes().await.unwrap().1, 0);
    assert_eq!(n.a.snapshot().await.unwrap().phase, AccountPhase::Candidate);
    assert_eq!(e.a.snapshot().await.unwrap().phase, AccountPhase::Locked);
    let e = e.restart().await;
    assert!(!e.a.snapshot().await.unwrap().disclosure_possible);
}

#[tokio::test]
async fn ack_only_after_durable_import() {
    let (e, n, f, _) = connected(PairDirection::NewDisplays).await;
    confirm_wait(&e, &n, f).await;
    // Pin commits; real import commits but its acknowledgement is uncertain.
    n.a.storage_test_fixture().fault_after_commits(2, chat_core::storage_fixture::CommitFault::AfterCommit).await;
    e.a.pair_approve(f).await.unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        while n.a.snapshot().await.unwrap().phase != AccountPhase::Locked {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert_eq!(n.a.pair_test_bytes().await.unwrap().1, 0);
    assert!(e.a.snapshot().await.unwrap().disclosure_possible);
    let n = n.restart().await;
    assert_eq!(
        n.a.snapshot().await.unwrap().phase,
        AccountPhase::PendingImport
    );
    assert!(n.a.contacts().await.is_err());
}

#[tokio::test]
async fn resume_same_pins_fresh_approval_only() {
    let (e, n, f, _) = connected(PairDirection::NewDisplays).await;
    confirm_wait(&e, &n, f).await;
    n.a.pair_test_stop(PairTestStop::NAfterImport)
        .await
        .unwrap();
    e.a.pair_approve(f).await.unwrap();
    pending(&n).await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(n.a.pair_test_bytes().await.unwrap().1, 0);
    let tx = n.a.snapshot().await.unwrap().pending_pair_transactions[0];
    let e = e.restart().await;
    let n = n.restart().await;
    assert!(e.a.snapshot().await.unwrap().disclosure_possible);
    for (fixture, role) in [(&e, chat_core::account::PairRole::Existing), (&n, chat_core::account::PairRole::New)] {
        let view = fixture.a.snapshot().await.unwrap();
        assert!(view.pair_resumes.iter().any(|resume| resume.transaction == tx && resume.role == role));
    }
    let new_flow = fresh(&e, &n, Some(tx)).await;
    assert_ne!(new_flow, f);
    assert!(e.a.pair_approve(f).await.is_err());
    assert!(e.a.pair_approve(new_flow).await.is_err());
    assert_eq!(e.a.pair_test_bytes().await.unwrap().0, 0);
    confirm_wait(&e, &n, new_flow).await;
    assert_eq!(e.a.pair_test_bytes().await.unwrap().0, 0);
    e.a.pair_approve(new_flow).await.unwrap();
    active(&n).await;
    assert_eq!(
        n.a.snapshot()
            .await
            .unwrap()
            .publication
            .accepted
            .unwrap()
            .devices
            .len(),
        2
    );
}

#[tokio::test]
async fn unpublished_resume_has_transaction_rights_only() {
    let backend = Arc::new(Backend::default());
    let e = Fixture::new(true, backend.clone()).await;
    let n = Fixture::new(false, backend.clone()).await;
    let f = fresh(&e, &n, None).await;
    confirm_wait(&e, &n, f).await;
    backend
        .hold_publish
        .store(true, std::sync::atomic::Ordering::SeqCst);
    e.a.pair_approve(f).await.unwrap();
    pending(&n).await;
    let peer = e.a.snapshot().await.unwrap().public_peer_id.unwrap();
    assert!(n.a.connect_account(peer).await.is_err());
    assert!(n.a.create_invite(None).await.is_err());
    assert!(n.a.contacts().await.is_err());
    assert!(n.a.begin_create().await.is_err());
    assert!(
        n.a.pair_begin(PairDirection::ExistingDisplays, None)
            .await
            .is_err()
    );
    assert!(
        n.a.revoke_device(e.a.snapshot().await.unwrap().installation.unwrap())
            .await
            .is_err()
    );
    assert_ne!(n.a.snapshot().await.unwrap().phase, AccountPhase::Active);
}

#[tokio::test]
async fn discard_pending_then_phrase_recovery() {
    use std::sync::atomic::Ordering::SeqCst;
    let (e, n, f, _) = connected(PairDirection::NewDisplays).await;
    confirm_wait(&e, &n, f).await;
    n.a.pair_test_stop(PairTestStop::NAfterImport)
        .await
        .unwrap();
    e.a.pair_approve(f).await.unwrap();
    pending(&n).await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    let old = n.a.snapshot().await.unwrap().installation.unwrap();
    let guard = std::fs::read(n._dir.path().join("store.id")).unwrap();
    let keys = std::fs::read(n._dir.path().join("db.keys")).unwrap();
    n.a.storage_test_fixture().fault(chat_core::storage_fixture::CommitFault::WriteDenied).await;
    assert!(n.a.discard_pending_import().await.is_err());
    assert_eq!(n.a.retry_open().await.unwrap_err().code, chat_core::ErrorCode::StorageLocked);
    assert_eq!(n.a.snapshot().await.unwrap().phase, AccountPhase::Locked);
    assert!(n.a.begin_create().await.is_err());
    // Reconcile the SQL failure before explicitly retrying the never-active discard.
    n.a.storage_test_fixture().handle.resume().await.unwrap();
    n.a.discard_pending_import().await.unwrap();
    assert_eq!(
        n.a.snapshot().await.unwrap().phase,
        AccountPhase::Unconfigured
    );
    assert_eq!(n.protector.deleted.load(SeqCst), 0);
    assert_eq!(std::fs::read(n._dir.path().join("store.id")).unwrap(), guard);
    assert_eq!(std::fs::read(n._dir.path().join("db.keys")).unwrap(), keys);
    for path in ["key.wrap", "account.bin"] {
        assert!(!n._dir.path().join(path).exists());
    }
    assert!(
        n.slot
            .network()
            .unwrap()
            .execute(NetworkOp::Start)
            .await
            .is_err()
    );
    let words = chat_core::account::encode_recovery(&Secret32::from([17; 32])).unwrap();
    n.a.recover(words, true).await.unwrap();
    assert_ne!(n.a.snapshot().await.unwrap().installation, Some(old));
    assert!(e.a.snapshot().await.unwrap().disclosure_possible);
    assert!(n.a.discard_pending_import().await.is_err());
}

#[tokio::test]
async fn already_published_no_duplicate_add() {
    let backend = Arc::new(Backend::default());
    let e = Fixture::new(true, backend.clone()).await;
    let n = Fixture::new(false, backend.clone()).await;
    let f = fresh(&e, &n, None).await;
    confirm_wait(&e, &n, f).await;
    e.a.pair_approve(f).await.unwrap();
    active(&n).await;
    let tx = n.a.pair_view().await.unwrap().unwrap().transaction.unwrap();
    let count = backend.published.load(std::sync::atomic::Ordering::SeqCst);
    let e = e.restart().await;
    let n = n.restart().await;
    let f = fresh(&e, &n, Some(tx)).await;
    confirm_wait(&e, &n, f).await;
    e.a.pair_approve(f).await.unwrap();
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(
        n.a.snapshot()
            .await
            .unwrap()
            .publication
            .accepted
            .unwrap()
            .devices
            .len(),
        2
    );
    assert_eq!(
        backend.published.load(std::sync::atomic::Ordering::SeqCst),
        count
    );
    assert!(n.a.discard_pending_import().await.is_err());
}

fn field(input: &[u8], index: usize) -> &[u8] {
    let mut d = minicbor::Decoder::new(input);
    assert!(d.array().unwrap().unwrap() > index as u64);
    for _ in 0..index {
        d.skip().unwrap();
    }
    let start = d.position();
    d.skip().unwrap();
    &input[start..d.position()]
}
fn byte_field(input: &[u8], index: usize) -> &[u8] {
    minicbor::Decoder::new(field(input, index)).bytes().unwrap()
}
fn number_field(input: &[u8], index: usize) -> u64 {
    minicbor::Decoder::new(field(input, index)).u64().unwrap()
}
#[derive(Default)]
struct DiskBoundary {
    tag: u64,
    tx: Option<TxId>,
    stage: Option<u64>,
    receipt: bool,
    add: bool,
    payload_hash: Option<[u8; 32]>,
    pin: Option<[[u8; 32]; 3]>,
    publication: Option<[u8; 32]>,
}
impl DiskBoundary {
    fn read(store: &mut sql_store::Store) -> Self {
        use sha2::{Digest, Sha256};
        let stored = store.load().unwrap().unwrap();
        let raw = &stored.payload;
        let mut out = Self {
            tag: number_field(raw, 1),
            ..Default::default()
        };
        match out.tag {
            0 => {}
            2 => {
                out.pin = Some(std::array::from_fn(|i| {
                    byte_field(field(raw, 4), i).try_into().unwrap()
                }));
                out.tx = Some(TxId(byte_field(raw, 5).try_into().unwrap()));
                out.payload_hash = Some(byte_field(raw, 6).try_into().unwrap());
            }
            3 => {
                out.pin = Some(std::array::from_fn(|i| {
                    byte_field(field(raw, 4), i).try_into().unwrap()
                }));
                let payload = byte_field(raw, 5);
                out.tx = Some(TxId(byte_field(payload, 1).try_into().unwrap()));
                out.payload_hash = Some(Sha256::digest(payload).into());
                out.receipt = !byte_field(raw, 6).is_empty();
            }
            1 => {
                let pairs = byte_field(raw, 10);
                let list = field(pairs, 1);
                if minicbor::Decoder::new(list).array().unwrap().unwrap() > 0 {
                    let t = byte_field(list, 0);
                    out.tx = Some(TxId(byte_field(t, 1).try_into().unwrap()));
                    out.pin = Some(std::array::from_fn(|i| {
                        byte_field(t, i + 2).try_into().unwrap()
                    }));
                    out.stage = Some(number_field(t, 8));
                    out.receipt = field(t, 9) != [0xf6];
                    out.payload_hash = Some(Sha256::digest(byte_field(t, 5)).into());
                    if field(t, 10) != [0xf6] {
                        out.publication = Some(byte_field(t, 10).try_into().unwrap());
                    }
                }
                if field(pairs, 2) != [0xf6] {
                    let origin = byte_field(pairs, 2);
                    out.tx = Some(TxId(byte_field(origin, 1).try_into().unwrap()));
                    out.payload_hash = Some(byte_field(origin, 6).try_into().unwrap());
                    out.receipt = true;
                    out.pin = Some(std::array::from_fn(|i| {
                        byte_field(field(origin, 2), i).try_into().unwrap()
                    }));
                }
                let records = byte_field(raw, 7);
                let pending = field(records, 8);
                let count = minicbor::Decoder::new(pending).array().unwrap().unwrap();
                for i in 0..count {
                    let intent = field(pending, i as usize);
                    if number_field(intent, 2) == 5 {
                        out.add = true;
                        assert_eq!(number_field(intent, 3), 0);
                        let hash: [u8; 32] = Sha256::digest(byte_field(intent, 0)).into();
                        assert_eq!(out.publication, Some(hash));
                    }
                }
            }
            _ => panic!("unexpected stored state"),
        }
        out
    }
}
async fn reached(a: &AccountHandle, stop: PairTestStop) {
    tokio::time::timeout(Duration::from_secs(5), async {
        while a.pair_test_reached().await.unwrap() != Some(stop) {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the exact configured production boundary must be reached");
}
async fn existing_offer(e: &Fixture, n: &Fixture, tx: TxId) -> FlowId {
    let display =
        e.a.pair_begin(PairDirection::ExistingDisplays, Some(tx))
            .await
            .unwrap();
    n.route_to(e).await;
    n.a.pair_scan(display.qr.clone()).await.unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        while e
            .a
            .pair_view()
            .await
            .unwrap()
            .is_none_or(|v| v.sas.is_none())
        {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    display.flow
}
#[tokio::test]
async fn crash_boundaries_reload_durable_history() {
    for stop in [
        PairTestStop::EBeforeDisclosure,
        PairTestStop::EAfterDisclosure,
        PairTestStop::EAfterFirstChunk,
        PairTestStop::NBeforeImport,
        PairTestStop::NAfterImport,
        PairTestStop::NAfterAck,
        PairTestStop::EBeforeReceipt,
        PairTestStop::EAfterReceipt,
        PairTestStop::EBeforePublish,
        PairTestStop::EAfterPublish,
    ] {
        let backend = Arc::new(Backend::default());
        let e = Fixture::new(true, backend.clone()).await;
        let n = Fixture::new(false, backend.clone()).await;
        let existing = e.a.snapshot().await.unwrap();
        let peer = existing.public_peer_id.unwrap();
        let epin = [
            peer.0,
            existing.installation.unwrap().0,
            existing.devices[0].transport_public_key,
        ];
        let installation = n.a.prepare_candidate().await.unwrap().installation_id;
        let f = fresh(&e, &n, None).await;
        confirm_wait(&e, &n, f).await;
        let new = matches!(
            stop,
            PairTestStop::NBeforeImport | PairTestStop::NAfterImport | PairTestStop::NAfterAck
        );
        let stopping = if new { &n.a } else { &e.a };
        stopping.pair_test_stop(stop).await.unwrap();
        let approval = e.a.pair_approve(f).await;
        if matches!(
            stop,
            PairTestStop::EBeforeDisclosure
                | PairTestStop::EAfterDisclosure
                | PairTestStop::EAfterFirstChunk
        ) {
            assert!(approval.is_err());
        } else {
            assert!(approval.is_ok());
        }
        reached(stopping, stop).await;
        let sent = e.a.pair_test_bytes().await.unwrap().0;
        let ack = n.a.pair_test_bytes().await.unwrap().1;
        if matches!(
            stop,
            PairTestStop::EBeforeDisclosure | PairTestStop::EAfterDisclosure
        ) {
            assert_eq!(sent, 0, "{stop:?}");
        } else {
            assert!(sent > 0, "{stop:?}");
        }
        if matches!(
            stop,
            PairTestStop::EBeforeDisclosure
                | PairTestStop::EAfterDisclosure
                | PairTestStop::NBeforeImport
                | PairTestStop::NAfterImport
        ) {
            assert_eq!(ack, 0, "{stop:?}");
        }
        if matches!(
            stop,
            PairTestStop::NAfterAck
                | PairTestStop::EBeforeReceipt
                | PairTestStop::EAfterReceipt
                | PairTestStop::EBeforePublish
                | PairTestStop::EAfterPublish
        ) {
            assert!(ack > 0, "{stop:?}");
        }
        let published = backend.published.load(std::sync::atomic::Ordering::SeqCst);
        if stop == PairTestStop::EAfterPublish {
            assert_eq!(published, 2);
        } else if stop != PairTestStop::NAfterAck {
            assert_eq!(published, 1, "{stop:?}");
        }
        // Freeze possible existing Add retries while reading the actual files.
        backend
            .hold_publish
            .store(true, std::sync::atomic::Ordering::SeqCst);
        let mut ed = DiskBoundary::default();
        let e = e.restart_edit(|store| ed = DiskBoundary::read(store)).await;
        let mut nd = DiskBoundary::default();
        let n = n.restart_edit(|store| nd = DiskBoundary::read(store)).await;
        assert_eq!(ed.tag, 1);
        if ed.tx.is_some() {
            assert_eq!(ed.pin, Some(epin));
        }
        assert_eq!(
            ed.tx.is_some(),
            stop != PairTestStop::EBeforeDisclosure,
            "{stop:?}"
        );
        if matches!(
            stop,
            PairTestStop::EBeforeDisclosure | PairTestStop::EAfterDisclosure
        ) {
            assert_eq!(nd.tag, 0);
        }
        // A successful local first-chunk write is not proof that N received
        // even the envelope before E closed. N's durable pin is required at
        // NBeforeImport and checked for exact equality whenever it exists.
        if stop == PairTestStop::EAfterPublish {
            assert!(matches!(nd.tag, 1 | 3));
            assert!(nd.receipt);
        }
        if stop == PairTestStop::NBeforeImport {
            assert_eq!(nd.tag, 2);
            assert!(!nd.receipt);
        }
        if matches!(
            stop,
            PairTestStop::NAfterImport
                | PairTestStop::NAfterAck
                | PairTestStop::EBeforeReceipt
                | PairTestStop::EAfterReceipt
                | PairTestStop::EBeforePublish
        ) {
            assert_eq!(nd.tag, 3, "{stop:?}");
            assert!(nd.receipt);
        }
        if matches!(
            stop,
            PairTestStop::EAfterDisclosure
                | PairTestStop::EAfterFirstChunk
                | PairTestStop::NBeforeImport
                | PairTestStop::NAfterImport
                | PairTestStop::EBeforeReceipt
        ) {
            assert_eq!(ed.stage, Some(0));
            assert!(!ed.receipt);
            assert!(!ed.add);
            assert!(ed.publication.is_none());
        }
        if stop == PairTestStop::EAfterReceipt {
            assert_eq!(ed.stage, Some(1));
            assert!(ed.receipt);
            assert!(!ed.add);
            assert!(ed.publication.is_none());
        }
        if stop == PairTestStop::EBeforePublish {
            assert_eq!(ed.stage, Some(2));
            assert!(ed.receipt);
            assert!(ed.add);
            assert!(ed.publication.is_some());
        }
        if stop == PairTestStop::EAfterPublish {
            assert_eq!(ed.stage, Some(3));
            assert!(ed.receipt);
            assert!(!ed.add);
            assert!(ed.publication.is_some());
        }
        if nd.tag != 0 {
            assert_eq!(nd.tx, ed.tx);
            assert_eq!(nd.payload_hash, ed.payload_hash);
            assert_eq!(nd.pin, Some(epin));
        }
        assert!(e.a.pair_view().await.unwrap().is_none());
        assert!(n.a.pair_view().await.unwrap().is_none());
        // The table now also proves reconciliation for every reached boundary.
        backend
            .hold_publish
            .store(false, std::sync::atomic::Ordering::SeqCst);
        let fresh_flow = if let Some(tx) = ed.tx {
            existing_offer(&e, &n, tx).await
        } else {
            fresh(&e, &n, None).await
        };
        assert_ne!(fresh_flow, f);
        assert!(e.a.pair_approve(f).await.is_err());
        assert!(e.a.pair_approve(fresh_flow).await.is_err());
        assert_eq!(e.a.pair_test_bytes().await.unwrap().0, 0);
        confirm_wait(&e, &n, fresh_flow).await;
        assert_eq!(e.a.pair_test_bytes().await.unwrap().0, 0);
        e.a.pair_approve(fresh_flow).await.unwrap();
        active(&n).await;
        let view = n.a.snapshot().await.unwrap();
        assert_eq!(view.installation, Some(installation));
        assert_eq!(view.publication.accepted.unwrap().devices.len(), 2);
        if let Some(tx) = ed.tx {
            assert_eq!(
                n.a.pair_view().await.unwrap().unwrap().transaction,
                Some(tx)
            );
        }
        {
            let packets = backend.publication_packets.lock().unwrap();
            let unique: std::collections::BTreeSet<_> = packets.iter().collect();
            assert_eq!(
                unique.len(),
                2,
                "no new Add packet on {stop:?} reconciliation"
            );
        }
        let n = n
            .restart_edit(|store| {
                let final_disk = DiskBoundary::read(store);
                assert_eq!(final_disk.tag, 1);
                assert!(final_disk.receipt);
                if ed.tx.is_some() {
                    assert_eq!(final_disk.tx, ed.tx);
                    assert_eq!(final_disk.payload_hash, ed.payload_hash);
                }
            })
            .await;
        assert!(n.a.pair_view().await.unwrap().is_none());
    }
}

#[tokio::test]
async fn changed_payload_or_candidate_rejected() {
    use minicbor::{Decoder, Encoder};
    use zeroize::Zeroizing;
    fn fields(input: &[u8]) -> Vec<Zeroizing<Vec<u8>>> {
        let mut d = Decoder::new(input);
        let n = d.array().unwrap().unwrap();
        (0..n)
            .map(|_| {
                let start = d.position();
                d.skip().unwrap();
                Zeroizing::new(input[start..d.position()].to_vec())
            })
            .collect()
    }
    fn array(parts: &[Zeroizing<Vec<u8>>]) -> Zeroizing<Vec<u8>> {
        let mut e = Encoder::new(Vec::with_capacity(4 * 1024 * 1024));
        e.array(parts.len() as u64).unwrap();
        for p in parts {
            e.writer_mut().extend_from_slice(p);
        }
        Zeroizing::new(e.into_writer())
    }
    fn bytes(input: &[u8]) -> Zeroizing<Vec<u8>> {
        let mut e = Encoder::new(Vec::with_capacity(input.len() + 8));
        e.bytes(input).unwrap();
        Zeroizing::new(e.into_writer())
    }
    let (e, n, f, _) = connected(PairDirection::NewDisplays).await;
    confirm_wait(&e, &n, f).await;
    n.a.pair_test_stop(PairTestStop::NAfterImport)
        .await
        .unwrap();
    e.a.pair_approve(f).await.unwrap();
    pending(&n).await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    let tx = n.a.snapshot().await.unwrap().pending_pair_transactions[0];
    let other = Fixture::new(false, e.backend.clone()).await;
    assert!(
        other
            .a
            .pair_begin(PairDirection::NewDisplays, Some(tx))
            .await
            .is_err()
    );
    let e = e
        .restart_edit(|store| {
            let mut saved = store.load().unwrap().unwrap();
            let mut active = fields(&saved.payload);
            let mut pair = fields(Decoder::new(&active[10]).bytes().unwrap());
            let mut transactions = fields(&pair[1]);
            let mut transaction = fields(Decoder::new(&transactions[0]).bytes().unwrap());
            let mut payload = fields(Decoder::new(&transaction[5]).bytes().unwrap());
            let mut contact = Encoder::new(Vec::new());
            contact
                .array(1)
                .unwrap()
                .array(4)
                .unwrap()
                .bytes(&[9; 32])
                .unwrap()
                .str("changed contact")
                .unwrap()
                .u8(0)
                .unwrap()
                .null()
                .unwrap();
            payload[6] = Zeroizing::new(contact.into_writer());
            transaction[5] = bytes(&array(&payload));
            transactions[0] = bytes(&array(&transaction));
            pair[1] = array(&transactions);
            active[10] = bytes(&array(&pair));
            saved.payload = array(&active);
            store.commit(&saved).unwrap();
        })
        .await;
    let n = n.restart().await;
    let f = fresh(&e, &n, Some(tx)).await;
    confirm_wait(&e, &n, f).await;
    e.a.pair_approve(f).await.unwrap();
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(n.a.pair_view().await.unwrap().is_none());
    assert_eq!(n.a.pair_test_bytes().await.unwrap().1, 0);
    assert_eq!(
        n.a.snapshot().await.unwrap().phase,
        AccountPhase::PendingImport
    );
}

#[tokio::test]
async fn discard_recovery_concurrent_suspend_never_reopens_endpoint() {
    let backend = Arc::new(Backend::default());
    let n = Fixture::new(false, backend).await;
    n.a.prepare_candidate().await.unwrap();
    n.a.discard_pending_import().await.unwrap();
    let held = n.slot.network().unwrap().hold_next_bind_for_test();
    let account = n.a.clone();
    let recovery = tokio::spawn(async move {
        account
            .recover(
                chat_core::account::encode_recovery(&Secret32::from([18; 32])).unwrap(),
                true,
            )
            .await
    });
    tokio::time::sleep(Duration::from_millis(80)).await;
    n.a.request_suspend();
    held.notify_waiters();
    assert!(recovery.await.unwrap().is_err());
    settled(&n.a).await;
    assert_eq!(n.a.snapshot().await.unwrap().phase, AccountPhase::Locked);
    let NetworkReply::Info(info) = n
        .slot
        .network()
        .unwrap()
        .execute(NetworkOp::Info)
        .await
        .unwrap()
    else {
        panic!()
    };
    assert_eq!(info.state, chat_core::NetworkState::Stopped);
    assert!(
        n.slot
            .network()
            .unwrap()
            .execute(NetworkOp::Start)
            .await
            .is_err()
    );
}

#[tokio::test]
async fn disclosure_before_first_frame_resumes_same_tx_from_existing_display() {
    let (e, n, f, _) = connected(PairDirection::NewDisplays).await;
    let candidate = n.a.snapshot().await.unwrap().installation;
    confirm_wait(&e, &n, f).await;
    e.a.pair_test_stop(PairTestStop::EAfterDisclosure)
        .await
        .unwrap();
    assert!(e.a.pair_approve(f).await.is_err());
    assert_eq!(e.a.pair_test_bytes().await.unwrap().0, 0);
    let tx = e.a.snapshot().await.unwrap().pending_pair_transactions[0];
    let e = e.restart().await;
    let n = n.restart().await;
    assert_eq!(n.a.snapshot().await.unwrap().phase, AccountPhase::Candidate);
    assert!(
        n.a.pair_begin(PairDirection::NewDisplays, Some(tx))
            .await
            .is_err()
    );
    let qr =
        e.a.pair_begin(PairDirection::ExistingDisplays, Some(tx))
            .await
            .unwrap();
    n.route_to(&e).await;
    n.a.pair_scan(qr.qr.clone()).await.unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        while e
            .a
            .pair_view()
            .await
            .unwrap()
            .is_none_or(|v| v.sas.is_none())
        {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert_ne!(qr.flow, f);
    assert!(e.a.pair_approve(qr.flow).await.is_err());
    assert_eq!(e.a.pair_test_bytes().await.unwrap().0, 0);
    confirm_wait(&e, &n, qr.flow).await;
    assert_eq!(e.a.pair_test_bytes().await.unwrap().0, 0);
    e.a.pair_approve(qr.flow).await.unwrap();
    active(&n).await;
    assert_eq!(n.a.snapshot().await.unwrap().installation, candidate);
    assert_eq!(
        n.a.pair_view().await.unwrap().unwrap().transaction,
        Some(tx)
    );
    assert_eq!(
        n.a.snapshot()
            .await
            .unwrap()
            .publication
            .accepted
            .unwrap()
            .devices
            .len(),
        2
    );
}

#[tokio::test]
async fn thousand_contacts_cross_multiple_real_noise_chunks_without_device_trust() {
    let backend = Arc::new(Backend::default());
    let e = Fixture::new(true, backend.clone()).await;
    let own = e.a.snapshot().await.unwrap().public_peer_id.unwrap();
    let e = e
        .restart_edit(|store| {
            let mut saved = store.load().unwrap().unwrap();
            let mut d = minicbor::Decoder::new(&saved.payload);
            assert_eq!(d.array().unwrap(), Some(11));
            for _ in 0..9 {
                d.skip().unwrap();
            }
            let start = d.position();
            d.skip().unwrap();
            let suffix = saved.payload[d.position()..].to_vec();
            let mut contacts = minicbor::Encoder::new(Vec::with_capacity(128 * 1024));
            contacts.array(1000).unwrap();
            for index in 0u16..1000 {
                let mut peer = [0; 32];
                peer[..2].copy_from_slice(&index.to_be_bytes());
                contacts
                    .array(6)
                    .unwrap()
                    .bytes(&peer)
                    .unwrap()
                    .str(&"a".repeat(64))
                    .unwrap()
                    .u8(1)
                    .unwrap()
                    .bytes(&chat_core::account::safety_digest(own, PeerId(peer)))
                    .unwrap()
                    .null()
                    .unwrap()
                    .u8(0)
                    .unwrap();
            }
            let mut plain = zeroize::Zeroizing::new(Vec::with_capacity(4 * 1024 * 1024));
            plain.extend_from_slice(&saved.payload[..start]);
            minicbor::Encoder::new(&mut *plain)
                .bytes(&contacts.into_writer())
                .unwrap();
            plain.extend_from_slice(&suffix);
            saved.payload = plain;
            store.commit(&saved).unwrap();
        })
        .await;
    let n = Fixture::new(false, backend).await;
    let f = fresh(&e, &n, None).await;
    confirm_wait(&e, &n, f).await;
    e.a.pair_approve(f).await.unwrap();
    active(&n).await;
    let contacts = n.a.contacts().await.unwrap();
    assert_eq!(contacts.len(), 1000);
    assert!(
        contacts
            .iter()
            .all(|c| c.alias.len() == 64 && c.verified && c.device_unverified && !c.new_device)
    );
    assert!(e.a.pair_test_bytes().await.unwrap().0 > 16 * 1024);
    assert!(n.a.pair_test_bytes().await.unwrap().1 > 0);
}

#[tokio::test]
async fn authority_rechecked_after_disclosure_store_commit_before_first_byte() {
    let (e, n, f, _) = connected(PairDirection::NewDisplays).await;
    confirm_wait(&e, &n, f).await;
    e.a.storage_test_fixture().clock_after_commits(1, e.clock.clone(), NOW - 301).await;
    assert!(e.a.pair_approve(f).await.is_err());
    assert_eq!(e.a.pair_test_bytes().await.unwrap().0, 0);
    assert!(e.a.snapshot().await.unwrap().disclosure_possible);
}

#[tokio::test]
async fn cancel_and_timeout_preserve_durable_disclosure_warning() {
    for timeout in [false, true] {
        let backend = Arc::new(Backend::default());
        let e = Fixture::new(true, backend.clone()).await;
        let n = Fixture::new(false, backend.clone()).await;
        let f = fresh(&e, &n, None).await;
        confirm_wait(&e, &n, f).await;
        backend
            .hold_publish
            .store(true, std::sync::atomic::Ordering::SeqCst);
        e.a.pair_approve(f).await.unwrap();
        if timeout {
            e.clock.advance_monotonic_ms(60_001);
            assert!(e.a.pair_view().await.unwrap().is_none());
        } else {
            e.a.pair_cancel(f).await.unwrap();
        }
        assert!(e.a.snapshot().await.unwrap().disclosure_possible);
        let e = e.restart().await;
        assert!(e.a.snapshot().await.unwrap().disclosure_possible);
        assert_eq!(
            e.a.snapshot()
                .await
                .unwrap()
                .pending_pair_transactions
                .len(),
            1
        );
    }
}

async fn unpublished_pair() -> (Fixture, Fixture, Arc<Backend>, FlowId) {
    let backend = Arc::new(Backend::default());
    let e = Fixture::new(true, backend.clone()).await;
    let n = Fixture::new(false, backend.clone()).await;
    let f = fresh(&e, &n, None).await;
    confirm_wait(&e, &n, f).await;
    backend
        .hold_publish
        .store(true, std::sync::atomic::Ordering::SeqCst);
    e.a.pair_approve(f).await.unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        while e.a.snapshot().await.unwrap().publication.pending_count != 1
            || n.a.pair_test_bytes().await.unwrap().1 == 0
        {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    n.a.pair_cancel(f).await.unwrap();
    (e, n, backend, f)
}
#[tokio::test]
async fn activation_commit_clock_change_is_error_and_reload_never_claims_active() {
    use std::sync::atomic::Ordering::SeqCst;
    let (e, n, b, _) = unpublished_pair().await;
    let peer = e.a.snapshot().await.unwrap().public_peer_id.unwrap();
    // Before the list is out: the new device looks for it by itself.
    n.a.storage_test_fixture().clock_after_commits(1, n.clock.clone(), NOW - 301).await;
    b.hold_publish.store(false, SeqCst);
    e.a.refresh_record(peer).await.unwrap();
    e.a.refresh_record(peer).await.unwrap();
    assert!(
        n.a.refresh_record(peer).await.is_err(),
        "time-invalid activation commit must not report success"
    );
    assert_eq!(n.a.snapshot().await.unwrap().phase, AccountPhase::Locked);
    assert!(n.a.pair_view().await.is_err());
    assert!(n.a.create_invite(None).await.is_err());
    let n = n
        .restart_edit(|store| {
            let stored = store.load().unwrap().unwrap();
            let mut d = minicbor::Decoder::new(&stored.payload);
            assert_eq!(d.array().unwrap(), Some(11));
            assert_eq!(d.u8().unwrap(), 1);
            assert_eq!(d.u8().unwrap(), 1);
        })
        .await;
    let view = n.a.snapshot().await.unwrap();
    assert_ne!(view.phase, AccountPhase::Active);
    assert_eq!(
        view.publication.state,
        chat_core::account::PublicationState::LocalBlocked
    );
    assert!(n.a.pair_view().await.unwrap().is_none());
    assert!(n.a.connect_account(peer).await.is_err());
    assert!(
        n.a.revoke_device(e.a.snapshot().await.unwrap().installation.unwrap())
            .await
            .is_err()
    );
    assert!(n.a.discard_pending_import().await.is_err());
    n.clock.set_unix_seconds(NOW);
    n.a.refresh_record(peer).await.unwrap();
    n.a.refresh_record(peer).await.unwrap();
    assert_eq!(n.a.snapshot().await.unwrap().phase, AccountPhase::Active);
}
#[tokio::test]
async fn resume_key_transition_cancellation_returns_no_display_or_session() {
    let (_e, n, _b, _) = unpublished_pair().await;
    let tx = n.a.snapshot().await.unwrap().pending_pair_transactions[0];
    let (entered, release) = n
        .slot
        .network()
        .unwrap()
        .hold_next_key_transition_for_test();
    let a = n.a.clone();
    let begin =
        tokio::spawn(async move { a.pair_begin(PairDirection::NewDisplays, Some(tx)).await });
    tokio::time::timeout(Duration::from_secs(5), entered)
        .await
        .unwrap()
        .unwrap();
    n.a.request_suspend();
    let _ = release.send(());
    assert!(
        begin.await.unwrap().is_err(),
        "cancelled resume must not return a QR"
    );
    settled(&n.a).await;
    assert!(n.a.snapshot().await.unwrap().pair.is_none());
    assert_eq!(n.a.snapshot().await.unwrap().phase, AccountPhase::Locked);
    n.a.request_resume();
    settled(&n.a).await;
    assert!(n.a.pair_view().await.unwrap().is_none());
}

/// Two devices at the approval: both codes are confirmed.
async fn linking() -> (Fixture, Fixture, Arc<Backend>, FlowId) {
    let backend = Arc::new(Backend::default());
    let e = Fixture::new(true, backend.clone()).await;
    let n = Fixture::new(false, backend.clone()).await;
    let f = fresh(&e, &n, None).await;
    confirm_wait(&e, &n, f).await;
    (e, n, backend, f)
}
async fn phase(a: &AccountHandle, wanted: PairPhase) {
    tokio::time::timeout(Duration::from_secs(20), async {
        while a.pair_view().await.unwrap().is_none_or(|v| v.phase != wanted) {
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("never {wanted:?}"));
}
/// Both devices finish with no call that asks for it.
async fn finished(e: &Fixture, n: &Fixture) {
    tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            let (ev, nv) = (e.a.snapshot().await.unwrap(), n.a.snapshot().await.unwrap());
            if nv.phase == AccountPhase::Active && ev.pending_pair_transactions.is_empty() {
                assert!(ev.devices.iter().any(|d| Some(d.installation_id) == nv.installation));
                assert_eq!(nv.devices, ev.devices);
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the link finishes by itself");
}

#[tokio::test]
async fn a_cancel_after_completion_harms_neither_side() {
    for by_existing in [true, false] {
        let (e, n, _, f) = linking().await;
        // The new device has to look for the list, which takes a second.
        e.a.pair_test_list(vec![]).await.unwrap();
        e.a.pair_approve(f).await.unwrap();
        phase(&e.a, PairPhase::Observed).await;
        assert_eq!(n.a.snapshot().await.unwrap().phase, AccountPhase::PendingImport);
        let by = if by_existing { &e } else { &n };
        by.a.pair_cancel(f).await.unwrap();
        // The connection stays: a new device of an older version finishes only while it lives.
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(e.a.pair_view().await.unwrap().is_some());
        assert!(n.a.pair_view().await.unwrap().is_some());
        finished(&e, &n).await;
        by.a.pair_cancel(f).await.unwrap();
        finished(&e, &n).await;
    }
}

/// An existing device that closes the connection itself: an app from before this rule, or one
/// that is gone.
#[tokio::test]
async fn a_new_device_finishes_after_the_connection_ended() {
    let (e, n, _, f) = linking().await;
    e.a.pair_test_list(vec![]).await.unwrap();
    e.a.pair_approve(f).await.unwrap();
    phase(&e.a, PairPhase::Observed).await;
    e.a.request_suspend();
    settled(&e.a).await;
    tokio::time::timeout(Duration::from_secs(5), async {
        while n.a.pair_view().await.unwrap().is_some() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert_eq!(n.a.snapshot().await.unwrap().phase, AccountPhase::PendingImport);
    active(&n).await;
}

#[tokio::test]
async fn a_new_device_finishes_after_a_restart() {
    use std::sync::atomic::Ordering::SeqCst;
    let (e, n, b, f) = linking().await;
    b.hold_publish.store(true, SeqCst);
    e.a.pair_approve(f).await.unwrap();
    phase(&e.a, PairPhase::PublishPending).await;
    n.a.request_suspend();
    settled(&n.a).await;
    b.hold_publish.store(false, SeqCst);
    tokio::time::timeout(Duration::from_secs(20), async {
        while !e.a.snapshot().await.unwrap().pending_pair_transactions.is_empty() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    let n = n.restart().await;
    finished(&e, &n).await;
}

/// The network takes no put for a while after the receipt. Both sides keep trying, also when the
/// session has ended meanwhile.
#[tokio::test]
async fn a_late_first_publish_finishes_both_devices() {
    use std::sync::atomic::Ordering::SeqCst;
    for session_ends in [false, true] {
        let (e, n, b, f) = linking().await;
        b.hold_publish.store(true, SeqCst);
        e.a.pair_approve(f).await.unwrap();
        phase(&e.a, PairPhase::PublishPending).await;
        assert_eq!(n.a.snapshot().await.unwrap().phase, AccountPhase::PendingImport);
        if session_ends {
            e.clock.advance_monotonic_ms(60_001);
            assert!(e.a.pair_view().await.unwrap().is_none());
        }
        b.hold_publish.store(false, SeqCst);
        if !session_ends {
            phase(&e.a, PairPhase::Observed).await;
        }
        finished(&e, &n).await;
    }
}

/// The existing device's own lookup right after the receipt gets no answer: the list with the new
/// device is made and published once a later one does.
#[tokio::test]
async fn a_receipt_without_a_list_is_published_by_the_next_attempt() {
    let (e, n, b, f) = linking().await;
    no_answer_after_receipt(&b);
    e.a.pair_approve(f).await.unwrap();
    phase(&e.a, PairPhase::ReceiptVerified).await;
    finished(&e, &n).await;
}

#[tokio::test]
async fn a_finished_session_does_not_block_the_next_link() {
    let (e, n, b, f) = linking().await;
    e.a.pair_approve(f).await.unwrap();
    phase(&e.a, PairPhase::Observed).await;
    let third = Fixture::new(false, b.clone()).await;
    let next = fresh(&e, &third, None).await;
    assert_ne!(next, f);
    e.a.pair_cancel(f).await.unwrap();
    assert_eq!(e.a.pair_view().await.unwrap().unwrap().flow, next);
    // A session that still has something to do is not replaced.
    assert_eq!(
        e.a.pair_begin(PairDirection::ExistingDisplays, None).await.map(|_| ()).unwrap_err().code,
        chat_core::ErrorCode::Busy
    );
    confirm_wait(&e, &third, next).await;
    e.a.pair_approve(next).await.unwrap();
    all_active(&[&n, &third]).await;
}

/// Every one of these devices becomes active with no call that asks for it.
async fn all_active(devices: &[&Fixture]) {
    for device in devices {
        tokio::time::timeout(Duration::from_secs(20), async {
            while device.a.snapshot().await.unwrap().phase != AccountPhase::Active {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("every new device finishes");
    }
}
/// The lookup right after the receipt of the link that is approved next gets no answer.
fn no_answer_after_receipt(b: &Backend) {
    use std::sync::atomic::Ordering::SeqCst;
    // The approval looks up once, and the receipt once more.
    b.unanswered.store(b.lookups.load(SeqCst) + 2, SeqCst);
}

#[tokio::test]
async fn a_stored_receipt_is_shown_before_the_network_answers() {
    use std::sync::atomic::Ordering::SeqCst;
    let (e, _n, b, f) = linking().await;
    b.stalled.store(b.lookups.load(SeqCst) + 2, SeqCst);
    e.a.pair_approve(f).await.unwrap();
    tokio::time::timeout(Duration::from_secs(5), phase(&e.a, PairPhase::ReceiptVerified))
        .await
        .expect("the view does not wait for the lookup");
}

/// The lookup after the receipt finds the list from before a renewal. The receipt waits for a
/// lookup that confirms the list: nothing is made from the older one.
#[tokio::test]
async fn a_receipt_survives_an_older_list() {
    use std::sync::atomic::Ordering::SeqCst;
    let b = Arc::new(Backend::default());
    let e = Fixture::new(true, b.clone()).await;
    let peer = e.a.snapshot().await.unwrap().public_peer_id.unwrap();
    let older = b.packets.lock().unwrap()[&peer].clone();
    let n = Fixture::new(false, b.clone()).await;
    for device in [&e, &n] {
        device.clock.set_unix_seconds(NOW + 86_400);
    }
    e.a.refresh_record(peer).await.unwrap();
    e.a.refresh_record(peer).await.unwrap();
    assert_ne!(b.packets.lock().unwrap()[&peer].as_bytes(), older.as_bytes());
    let f = fresh(&e, &n, None).await;
    confirm_wait(&e, &n, f).await;
    let at = b.lookups.load(SeqCst) + 2;
    *b.older.lock().unwrap() = Some((at, older));
    e.a.pair_approve(f).await.unwrap();
    phase(&e.a, PairPhase::ReceiptVerified).await;
    while b.lookups.load(SeqCst) < at {
        tokio::task::yield_now().await;
    }
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(e.a.snapshot().await.unwrap().publication.pending_count, 0);
    assert_eq!(e.a.pair_view().await.unwrap().unwrap().phase, PairPhase::ReceiptVerified);
    finished(&e, &n).await;
}

/// A third device is linked before the receipt of the second one was looked at again.
#[tokio::test]
async fn a_receipt_survives_the_next_link() {
    let (e, n, b, f) = linking().await;
    no_answer_after_receipt(&b);
    e.a.pair_approve(f).await.unwrap();
    phase(&e.a, PairPhase::ReceiptVerified).await;
    let third = Fixture::new(false, b.clone()).await;
    let next = fresh(&e, &third, None).await;
    confirm_wait(&e, &third, next).await;
    e.a.pair_approve(next).await.unwrap();
    all_active(&[&n, &third]).await;
    assert_eq!(e.a.snapshot().await.unwrap().devices.len(), 3);
}

/// The list changed after the first receipt, so that link can never finish. The next one does.
#[tokio::test]
async fn a_link_that_cannot_finish_does_not_block_the_next() {
    let (e, first, b, f) = linking().await;
    e.a.pair_approve(f).await.unwrap();
    finished(&e, &first).await;
    let second = Fixture::new(false, b.clone()).await;
    let f = fresh(&e, &second, None).await;
    confirm_wait(&e, &second, f).await;
    e.a.pair_test_stop(PairTestStop::EAfterReceipt).await.unwrap();
    e.a.pair_approve(f).await.unwrap();
    reached(&e.a, PairTestStop::EAfterReceipt).await;
    let stuck = e.a.snapshot().await.unwrap().pending_pair_transactions;
    let target = first.a.snapshot().await.unwrap().installation.unwrap();
    let peer = e.a.snapshot().await.unwrap().public_peer_id.unwrap();
    e.a.revoke_device(target).await.unwrap();
    e.a.refresh_record(peer).await.unwrap();
    assert_eq!(e.a.snapshot().await.unwrap().devices.len(), 1);
    let third = Fixture::new(false, b.clone()).await;
    let f = fresh(&e, &third, None).await;
    confirm_wait(&e, &third, f).await;
    no_answer_after_receipt(&b);
    e.a.pair_approve(f).await.unwrap();
    all_active(&[&third]).await;
    // A list with other devices than the approved one is not extended.
    assert_eq!(second.a.snapshot().await.unwrap().phase, AccountPhase::PendingImport);
    assert_eq!(e.a.snapshot().await.unwrap().pending_pair_transactions, stuck);
}

/// The existing device renews its list a day after the approval, before the new device is in it.
/// The devices are the same, so the approval holds: with the stored receipt, and for a resume.
#[tokio::test]
async fn a_renewed_list_still_takes_the_new_device() {
    for received in [true, false] {
        let (e, n, _, f) = linking().await;
        let stop = if received { PairTestStop::EAfterReceipt } else { PairTestStop::EBeforeReceipt };
        e.a.pair_test_stop(stop).await.unwrap();
        e.a.pair_approve(f).await.unwrap();
        reached(&e.a, stop).await;
        let before = e.a.snapshot().await.unwrap();
        let tx = before.pending_pair_transactions[0];
        for device in [&e, &n] {
            device.clock.set_unix_seconds(NOW + 86_400);
        }
        let e = e.restart().await;
        if !received {
            let peer = before.public_peer_id.unwrap();
            e.a.refresh_record(peer).await.unwrap();
            e.a.refresh_record(peer).await.unwrap();
            let renewed = e.a.snapshot().await.unwrap().publication;
            assert_ne!(renewed.accepted_hash, before.publication.accepted_hash);
            // Also after the renewal was stored and loaded.
            let e = e.restart().await;
            let f = fresh(&e, &n, Some(tx)).await;
            confirm_wait(&e, &n, f).await;
            e.a.pair_approve(f).await.unwrap();
            finished(&e, &n).await;
        } else {
            finished(&e, &n).await;
        }
    }
}

/// The network refuses the list with the new device. The transfer is over all the same: the
/// session stays, so the screen is told what happened.
#[tokio::test]
async fn a_refused_list_keeps_the_finished_session() {
    let (e, _n, b, f) = linking().await;
    b.refuse_publish.store(true, std::sync::atomic::Ordering::SeqCst);
    e.a.pair_approve(f).await.unwrap();
    tokio::time::timeout(Duration::from_secs(10), async {
        while e.a.snapshot().await.unwrap().publication.state
            != chat_core::account::PublicationState::Conflict
        {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    let view = e.a.snapshot().await.unwrap();
    assert_eq!(view.phase, AccountPhase::Conflict);
    let pair = view.pair.expect("the finished session is kept");
    assert_eq!((pair.flow, pair.phase), (f, PairPhase::PublishPending));
}

/// A broken frame still ends the channel after the transfer. The link does not need it any more.
#[tokio::test]
async fn a_bad_frame_after_the_transfer_ends_only_the_channel() {
    let (e, n, b, f) = linking().await;
    b.hold_publish.store(true, std::sync::atomic::Ordering::SeqCst);
    e.a.pair_approve(f).await.unwrap();
    phase(&e.a, PairPhase::PublishPending).await;
    // Together more than the fixture channel takes: the second one is an error.
    for _ in 0..2 {
        e.a.pair_fixture_send(f, vec![7; 16_000]).await.unwrap();
    }
    for device in [&n, &e] {
        tokio::time::timeout(Duration::from_secs(5), async {
            while device.a.pair_view().await.unwrap().is_some() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("the channel ends");
    }
    b.hold_publish.store(false, std::sync::atomic::Ordering::SeqCst);
    finished(&e, &n).await;
}

/// A pending import whose list waits: `older` is a list from before the one it was linked with,
/// and only the new device is running.
async fn import_with_older_list() -> (Fixture, Fixture, Arc<Backend>, pkarr::SignedPacket) {
    use std::sync::atomic::Ordering::SeqCst;
    let (e, first, b, f) = linking().await;
    let peer = e.a.snapshot().await.unwrap().public_peer_id.unwrap();
    let older = b.packets.lock().unwrap()[&peer].clone();
    e.a.pair_approve(f).await.unwrap();
    finished(&e, &first).await;
    first.a.request_suspend();
    settled(&first.a).await;
    let n = Fixture::new(false, b.clone()).await;
    let f = fresh(&e, &n, None).await;
    confirm_wait(&e, &n, f).await;
    b.hold_publish.store(true, SeqCst);
    e.a.pair_approve(f).await.unwrap();
    phase(&e.a, PairPhase::PublishPending).await;
    e.a.request_suspend();
    settled(&e.a).await;
    (e, n, b, older)
}
/// The existing device runs again and publishes the list with the new device.
async fn publish_waiting(e: &Fixture, b: &Backend) {
    b.hold_publish.store(false, std::sync::atomic::Ordering::SeqCst);
    e.a.request_resume();
    settled(&e.a).await;
    tokio::time::timeout(Duration::from_secs(30), async {
        while !e.a.snapshot().await.unwrap().pending_pair_transactions.is_empty() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
}

/// A lookup that returns a list from before the one the new device was linked with says "not
/// there yet": it is no conflict, and the link finishes once the real list is found.
#[tokio::test]
async fn an_older_list_is_not_there_yet() {
    for restarted in [false, true] {
        let (e, mut n, b, older) = import_with_older_list().await;
        let peer = e.a.snapshot().await.unwrap().public_peer_id;
        let peer = peer.or(n.a.snapshot().await.unwrap().public_peer_id).unwrap();
        let accepted = n.a.snapshot().await.unwrap().publication.accepted_hash;
        assert!(accepted.is_some());
        let newer = b.packets.lock().unwrap().insert(peer, older).unwrap();
        if restarted {
            n = n.restart().await;
        }
        let answered = n.a.refresh_record(peer).await.unwrap_err().code;
        assert_eq!(answered, chat_core::ErrorCode::AccountRestricted);
        let view = n.a.snapshot().await.unwrap();
        assert_eq!(view.phase, AccountPhase::PendingImport);
        assert_ne!(view.publication.state, chat_core::account::PublicationState::Conflict);
        assert!(view.publication.conflict.is_none());
        assert_eq!(view.publication.accepted_hash, accepted, "the newer list stays the accepted one");
        b.packets.lock().unwrap().insert(peer, newer);
        publish_waiting(&e, &b).await;
        finished(&e, &n).await;
    }
}

/// Earlier versions kept an older list as a conflict, and then every later one in its place, the
/// right one too. Such an import is linked at the next lookup.
#[tokio::test]
async fn an_import_stuck_in_a_saved_conflict_heals() {
    /// `input` with some of its fields replaced.
    fn replaced(input: &[u8], fields: &[(usize, Vec<u8>)]) -> zeroize::Zeroizing<Vec<u8>> {
        let count = minicbor::Decoder::new(input).array().unwrap().unwrap();
        let mut e = minicbor::Encoder::new(Vec::new());
        e.array(count).unwrap();
        for index in 0..count as usize {
            let new = fields.iter().find(|f| f.0 == index).map(|f| f.1.as_slice());
            e.writer_mut().extend_from_slice(new.unwrap_or_else(|| field(input, index)));
        }
        zeroize::Zeroizing::new(e.into_writer())
    }
    fn cbor(value: impl minicbor::Encode<()>) -> Vec<u8> {
        minicbor::to_vec(value).unwrap()
    }
    fn blob(value: &[u8]) -> Vec<u8> {
        cbor(minicbor::bytes::ByteVec::from(value.to_vec()))
    }
    for saved_right_list in [false, true] {
        let (e, n, b, older) = import_with_older_list().await;
        n.a.request_suspend();
        settled(&n.a).await;
        publish_waiting(&e, &b).await;
        let peer = e.a.snapshot().await.unwrap().public_peer_id.unwrap();
        let right = b.packets.lock().unwrap()[&peer].clone();
        let saved = if saved_right_list { right } else { older };
        let n = n
            .restart_edit(|store| {
                let mut stored = store.load().unwrap().unwrap();
                let records = byte_field(&stored.payload, 7).to_vec();
                let seen = number_field(&records, 3).max(saved.timestamp().as_u64());
                let records = replaced(
                    &records,
                    &[(2, cbor(3u8)), (3, cbor(seen)), (6, blob(saved.as_bytes()))],
                );
                stored.payload = replaced(&stored.payload, &[(7, blob(&records))]);
                store.commit(&stored).unwrap();
            })
            .await;
        finished(&e, &n).await;
        assert!(n.a.snapshot().await.unwrap().publication.conflict.is_none());
    }
}

/// Another device revokes the one that gave the keys, before the list with the new device is out.
#[tokio::test]
async fn a_revoked_existing_device_ends_the_wait() {
    use std::sync::atomic::Ordering::SeqCst;
    let (e, other, b, f) = linking().await;
    e.a.pair_approve(f).await.unwrap();
    finished(&e, &other).await;
    let n = Fixture::new(false, b.clone()).await;
    let f = fresh(&e, &n, None).await;
    confirm_wait(&e, &n, f).await;
    b.hold_publish.store(true, SeqCst);
    e.a.pair_approve(f).await.unwrap();
    phase(&e.a, PairPhase::PublishPending).await;
    let view = e.a.snapshot().await.unwrap();
    let peer = view.public_peer_id.unwrap();
    e.a.request_suspend();
    settled(&e.a).await;
    b.hold_publish.store(false, SeqCst);
    other.a.revoke_device(view.installation.unwrap()).await.unwrap();
    other.a.refresh_record(peer).await.unwrap();
    assert_eq!(other.a.snapshot().await.unwrap().devices.len(), 1);
    other.a.request_suspend();
    settled(&other.a).await;
    let restricted = chat_core::ErrorCode::AccountRestricted;
    assert_eq!(n.a.refresh_record(peer).await.unwrap_err().code, restricted);
    let before = b.lookups.load(SeqCst);
    assert_eq!(n.a.refresh_record(peer).await.unwrap_err().code, restricted);
    let n = n.restart().await;
    assert_eq!(n.a.snapshot().await.unwrap().phase, AccountPhase::PendingImport);
    assert_eq!(b.lookups.load(SeqCst), before, "nothing is left to find");
}

/// The account was recovered elsewhere meanwhile: its list has another generation, which the
/// imported keys do not belong to. The new device shows the conflict and stops looking.
#[tokio::test]
async fn another_generation_ends_the_wait() {
    use std::sync::atomic::Ordering::SeqCst;
    let b = Arc::new(Backend::default());
    let words = || chat_core::account::encode_recovery(&Secret32::from([23; 32])).unwrap();
    let e = Fixture::new(false, b.clone()).await;
    e.a.recover(words(), true).await.unwrap();
    let n = Fixture::new(false, b.clone()).await;
    let f = fresh(&e, &n, None).await;
    confirm_wait(&e, &n, f).await;
    b.hold_publish.store(true, SeqCst);
    e.a.pair_approve(f).await.unwrap();
    phase(&e.a, PairPhase::PublishPending).await;
    e.a.request_suspend();
    settled(&e.a).await;
    let before = b.lookups.load(SeqCst);
    tokio::time::timeout(Duration::from_secs(15), async {
        while b.lookups.load(SeqCst) == before {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("it looks while it can finish");
    b.hold_publish.store(false, SeqCst);
    let other = Fixture::new(false, b.clone()).await;
    other.a.recover(words(), true).await.unwrap();
    let peer = other.a.snapshot().await.unwrap().public_peer_id.unwrap();
    other.a.refresh_record(peer).await.unwrap();
    other.a.request_suspend();
    settled(&other.a).await;
    let conflict = chat_core::ErrorCode::RecordConflict;
    assert_eq!(n.a.refresh_record(peer).await.unwrap_err().code, conflict);
    let before = b.lookups.load(SeqCst);
    // The schedule takes the same way as this command.
    assert_eq!(n.a.refresh_record(peer).await.unwrap_err().code, conflict);
    let n = n.restart().await;
    let view = n.a.snapshot().await.unwrap();
    assert_eq!(view.phase, AccountPhase::PendingImport);
    assert_eq!(view.publication.state, chat_core::account::PublicationState::Conflict);
    assert_eq!(b.lookups.load(SeqCst), before, "nothing is left to find");
}

#[path = "support/sql_account_store.rs"]
mod sql_store;

/// The network as the existing device sees it: after a number of lookups it answers `answer`
/// to all others. The new device keeps the plain `Backend`.
struct Answers {
    net: Arc<Backend>,
    then: Mutex<Option<(usize, Option<pkarr::SignedPacket>)>>,
    /// So many lookups get no answer before `then` takes over.
    unanswered: std::sync::atomic::AtomicUsize,
    /// How many lookups `then` answered.
    given: std::sync::atomic::AtomicUsize,
}
impl Answers {
    fn after(&self, lookups: usize, answer: Option<pkarr::SignedPacket>) {
        *self.then.lock().unwrap() = Some((lookups, answer));
    }
}
impl RecordBackend for Answers {
    fn lookup(&self, p: PeerId) -> RecordFuture<'_, Lookup> {
        use std::sync::atomic::Ordering::SeqCst;
        match &mut *self.then.lock().unwrap() {
            Some((0, _)) if self.unanswered.load(SeqCst) > 0 => {
                self.unanswered.fetch_sub(1, SeqCst);
                let code = chat_core::ErrorCode::RecordUnavailable;
                return Box::pin(async move { Err(CoreError::new(code, "no answer")) });
            }
            Some((0, answer)) => {
                self.given.fetch_add(1, SeqCst);
                let answer = answer.clone();
                return Box::pin(async { Ok(answer.map_or(Lookup::CompletedAbsent, Lookup::Found)) });
            }
            Some((left, _)) => *left -= 1,
            None => {}
        }
        self.net.lookup(p)
    }
    fn publish<'a>(&'a self, p: &'a pkarr::SignedPacket) -> RecordFuture<'a, ()> {
        self.net.publish(p)
    }
}
/// An account whose record was renewed once, a device to link, and the older copy.
async fn renewed() -> (Fixture, Fixture, Arc<Answers>, pkarr::SignedPacket) {
    let net = Arc::new(Backend::default());
    let seen = Arc::new(Answers {
        net: net.clone(),
        then: Mutex::default(),
        unanswered: Default::default(),
        given: Default::default(),
    });
    let e = Fixture::new(true, seen.clone()).await;
    let n = Fixture::new(false, net).await;
    for f in [&e, &n] {
        f.clock.set_unix_seconds(NOW + 24 * 3600);
    }
    let peer = e.a.snapshot().await.unwrap().public_peer_id.unwrap();
    let older = seen.net.packets.lock().unwrap()[&peer].clone();
    for _ in 0..2 {
        e.a.refresh_record(peer).await.unwrap();
    }
    assert_eq!(packets(&seen.net).len(), 2);
    (e, n, seen, older)
}
/// The different packets put so far, oldest first.
fn packets(net: &Backend) -> Vec<Vec<u8>> {
    let mut all = net.publication_packets.lock().unwrap().clone();
    let mut seen = std::collections::BTreeSet::new();
    all.retain(|p| seen.insert(p.clone()));
    all
}
/// The lookup after the receipt gets no answer `unanswered` times, and then finds an older copy or
/// nothing. No list goes out, and the link finishes by itself once a lookup finds the record.
async fn waits_for_the_record(unanswered: usize, older: bool) {
    use std::sync::atomic::Ordering::SeqCst;
    let (e, n, seen, copy) = renewed().await;
    let flow = fresh(&e, &n, None).await;
    confirm_wait(&e, &n, flow).await;
    seen.unanswered.store(unanswered, SeqCst);
    // The approval finds the record, the lookups after the receipt do not.
    seen.after(1, older.then_some(copy));
    e.a.pair_approve(flow).await.unwrap();
    tokio::time::timeout(Duration::from_secs(10), async {
        while seen.given.load(SeqCst) == 0 {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the receipt is looked at again");
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(packets(&seen.net).len(), 2, "older={older}: no list went out");
    assert_eq!(e.a.snapshot().await.unwrap().publication.pending_count, 0, "older={older}");
    assert_eq!(e.a.pair_view().await.unwrap().unwrap().phase, PairPhase::ReceiptVerified);

    *seen.then.lock().unwrap() = None;
    all_active(&[&n]).await;
    assert_eq!(packets(&seen.net).len(), 3, "older={older}");
}

/// A device is added only to a list that the lookup confirmed.
#[tokio::test]
async fn a_device_is_added_only_to_a_confirmed_list() {
    for older in [true, false] {
        waits_for_the_record(0, older).await;
    }
}

/// No answer, then nothing, then the record: a waiting link does not stall on the way.
#[tokio::test]
async fn a_waiting_link_finishes_when_the_record_is_found_again() {
    waits_for_the_record(1, false).await;
}

/// A list change that is already signed goes on without a confirmed list: it was made on one.
#[tokio::test]
async fn a_staged_add_goes_on_when_the_lookup_finds_nothing() {
    let (e, n, seen, _) = renewed().await;
    let flow = fresh(&e, &n, None).await;
    confirm_wait(&e, &n, flow).await;
    e.a.pair_test_stop(PairTestStop::EBeforePublish).await.unwrap();
    // The approval and the lookup after the receipt find the record, no later lookup does.
    seen.after(2, None);
    e.a.pair_approve(flow).await.unwrap();
    reached(&e.a, PairTestStop::EBeforePublish).await;
    let tx = e.a.snapshot().await.unwrap().pending_pair_transactions[0];
    let flow = existing_offer(&e, &n, tx).await;
    confirm_wait(&e, &n, flow).await;
    e.a.pair_approve(flow).await.unwrap();
    active(&n).await;
    assert_ne!(e.a.pair_view().await.unwrap().unwrap().phase, PairPhase::Observed);
    assert_eq!(packets(&seen.net).len(), 3, "the add is signed once");
}

/// `e` links `n` and sees it in the list.
async fn link(e: &Fixture, n: &Fixture) {
    let flow = fresh(e, n, None).await;
    confirm_wait(e, n, flow).await;
    e.a.pair_approve(flow).await.unwrap();
    active(n).await;
    refresh(e).await.unwrap();
    e.a.pair_cancel(flow).await.unwrap();
}
/// `e` adds `n`, which finds itself in the list. `e` does not find that list, and is then off for
/// longer than a record lasts, while the others renew the list.
async fn off_after_a_missed_add(e: Fixture, seen: &Answers, n: &Fixture, others: &[&Fixture]) -> Fixture {
    let flow = fresh(&e, n, None).await;
    confirm_wait(&e, n, flow).await;
    // The approval and the lookup after the receipt find the record, no later lookup does.
    seen.after(2, None);
    e.a.pair_approve(flow).await.unwrap();
    active(n).await;
    for f in others {
        confirm_list(f).await.unwrap();
    }
    for day in 2..=9 {
        for f in [&[n], others].concat() {
            f.clock.set_unix_seconds(NOW + day * 24 * 3600);
            for _ in 0..2 {
                refresh(f).await.unwrap();
            }
        }
    }
    e.clock.set_unix_seconds(NOW + 9 * 24 * 3600 + 60);
    e.restart().await
}
async fn refresh(f: &Fixture) -> Result<(), ErrorCode> {
    let peer = f.a.snapshot().await.unwrap().public_peer_id.unwrap();
    f.a.refresh_record(peer).await.map_err(|e| e.code)
}
/// The person confirms the list that another device changed.
async fn confirm_list(f: &Fixture) -> Result<(), ErrorCode> {
    assert_eq!(refresh(f).await, Err(ErrorCode::RecordConflict));
    let hash = f.a.snapshot().await.unwrap().publication.conflict_hash.unwrap();
    f.a.confirm_record_conflict(hash).await.map_err(|e| e.code)?;
    refresh(f).await
}
/// The state of the list, and how many devices it names.
async fn list(f: &Fixture) -> (PublicationState, usize) {
    let list = f.a.snapshot().await.unwrap().publication;
    (list.state, list.accepted.unwrap().devices.len())
}

/// The person recovers the account while the network does not give the old list, which it does
/// later. Every way out was refused then. The press replaces that list too, also over a restart, and
/// the old device sees that it is out.
#[tokio::test]
async fn a_recovery_that_found_the_old_list_too_late_gets_out_by_a_press() {
    let net = Arc::new(Backend::default());
    let words = || chat_core::account::encode_recovery(&Secret32::from([23; 32])).unwrap();
    let old = Fixture::new(false, net.clone()).await;
    old.a.recover(words(), true).await.unwrap();
    refresh(&old).await.unwrap();
    let installation = old.a.snapshot().await.unwrap().installation.unwrap();
    let peer = old.a.snapshot().await.unwrap().public_peer_id.unwrap();
    let old_list = net.packets.lock().unwrap().remove(&peer).unwrap();

    let new = Fixture::new(false, net.clone()).await;
    new.a.recover(words(), true).await.unwrap();
    net.packets.lock().unwrap().insert(peer, old_list);
    assert_eq!(refresh(&new).await, Err(ErrorCode::RecordConflict));
    let view = new.a.snapshot().await.unwrap();
    assert_eq!(view.phase, AccountPhase::Conflict);
    assert!(view.publication.can_replace_conflict);
    assert_eq!(new.a.recover(words(), true).await.unwrap_err().code, ErrorCode::AccountExists);
    assert!(new.a.pair_begin(PairDirection::NewDisplays, None).await.is_err());

    let shown = view.publication.conflict_hash.unwrap();
    new.a.confirm_record_conflict(shown).await.unwrap();
    let new = new.restart().await;
    refresh(&new).await.unwrap();
    let view = new.a.snapshot().await.unwrap();
    assert_eq!(view.phase, AccountPhase::Active);
    assert_eq!(list(&new).await, (PublicationState::Observed, 1));
    let revoked: Vec<_> = view.publication.tombstones.iter().map(|t| t.target_installation).collect();
    assert_eq!(revoked, [installation]);

    assert_eq!(refresh(&old).await, Err(ErrorCode::RecordConflict));
    let view = old.a.snapshot().await.unwrap();
    assert_eq!(view.phase, AccountPhase::Conflict);
    assert!(!view.publication.can_replace_conflict);
}

/// Only this device was in the list, so nobody revoked anything: the add is signed again, and the
/// new device, which was active all the time, stays in the list.
#[tokio::test]
async fn an_expired_add_to_a_list_of_one_keeps_the_new_device() {
    let (e, n, seen, _) = renewed().await;
    let e = off_after_a_missed_add(e, &seen, &n, &[]).await;
    refresh(&e).await.unwrap();
    *seen.then.lock().unwrap() = None;
    for f in [&e, &n] {
        f.clock.set_unix_seconds(NOW + 9 * 24 * 3600 + 120);
        refresh(f).await.unwrap();
        assert_eq!(list(f).await, (PublicationState::Observed, 2));
    }
}

/// Another device in the list may have revoked one meanwhile: the add is dropped. The new device
/// renewed the list since, so its list stays the newer one, and the person confirms it. Once the new
/// device is taken out, only a new installation of it can be linked again.
#[tokio::test]
async fn an_expired_add_to_a_longer_list_is_dropped() {
    let (e, third, seen, _) = renewed().await;
    link(&e, &third).await;
    let n = Fixture::with_clock(false, seen.net.clone(), Arc::new(FakeClock::new(NOW + 24 * 3600, 0))).await;
    let e = off_after_a_missed_add(e, &seen, &n, &[&third]).await;
    refresh(&e).await.unwrap();
    *seen.then.lock().unwrap() = None;
    refresh(&e).await.unwrap();
    assert_eq!(list(&e).await, (PublicationState::Observed, 2));

    for f in [&n, &third] {
        f.clock.set_unix_seconds(NOW + 9 * 24 * 3600 + 120);
    }
    for f in [&n, &third] {
        refresh(f).await.unwrap();
        assert_eq!(list(f).await, (PublicationState::Observed, 3));
    }
    assert_eq!(confirm_list(&e).await, Ok(()));
    assert_eq!(list(&e).await, (PublicationState::Observed, 3));

    e.a.revoke_device(n.a.snapshot().await.unwrap().installation.unwrap()).await.unwrap();
    refresh(&e).await.unwrap();
    assert_eq!(confirm_list(&n).await, Err(ErrorCode::AccountRestricted));
    assert_eq!(confirm_list(&third).await, Ok(()));
    assert!(n.a.discard_pending_import().await.is_err());
    assert!(n.a.pair_begin(PairDirection::NewDisplays, None).await.is_err());

    for f in [&third, &e] {
        refresh(f).await.unwrap();
        assert_eq!(list(f).await, (PublicationState::Observed, 2));
    }
    let clock = Arc::new(FakeClock::new(NOW + 9 * 24 * 3600 + 120, 0));
    let again = Fixture::with_clock(false, seen.net.clone(), clock).await;
    link(&e, &again).await;
    assert_eq!(list(&e).await, (PublicationState::Observed, 3));
}

/// The same, but the add never reached the network, so the new device waits: the person discards
/// that and links it again.
#[tokio::test]
async fn a_device_whose_add_expired_is_linked_again() {
    let (e, third, seen, _) = renewed().await;
    link(&e, &third).await;
    let n = Fixture::with_clock(false, seen.net.clone(), Arc::new(FakeClock::new(NOW + 24 * 3600, 0))).await;
    let hold = &seen.net.hold_publish;
    let flow = fresh(&e, &n, None).await;
    confirm_wait(&e, &n, flow).await;
    hold.store(true, std::sync::atomic::Ordering::SeqCst);
    e.a.pair_test_stop(PairTestStop::EBeforePublish).await.unwrap();
    e.a.pair_approve(flow).await.unwrap();
    reached(&e.a, PairTestStop::EBeforePublish).await;
    seen.after(0, None);
    for f in [&e, &n] {
        f.clock.set_unix_seconds(NOW + 10 * 24 * 3600);
    }
    hold.store(false, std::sync::atomic::Ordering::SeqCst);
    let peer = e.a.snapshot().await.unwrap().public_peer_id.unwrap();
    e.a.refresh_record(peer).await.unwrap();
    *seen.then.lock().unwrap() = None;
    e.a.refresh_record(peer).await.unwrap();
    let list = e.a.snapshot().await.unwrap().publication;
    assert_eq!((list.pending_count, list.accepted.unwrap().devices.len()), (0, 2));

    n.a.discard_pending_import().await.unwrap();
    let flow = fresh(&e, &n, None).await;
    confirm_wait(&e, &n, flow).await;
    e.a.pair_approve(flow).await.unwrap();
    active(&n).await;
    assert_eq!(n.a.snapshot().await.unwrap().publication.accepted.unwrap().devices.len(), 3);
}

/// The list has the device already: a second receipt changes nothing, so it needs no lookup.
#[tokio::test]
async fn a_device_in_the_list_is_observed_when_the_lookup_finds_nothing() {
    let (e, n, seen, _) = renewed().await;
    let flow = fresh(&e, &n, None).await;
    confirm_wait(&e, &n, flow).await;
    e.a.pair_approve(flow).await.unwrap();
    active(&n).await;
    let tx = n.a.pair_view().await.unwrap().unwrap().transaction.unwrap();
    let (e, n) = (e.restart().await, n.restart().await);
    let flow = fresh(&e, &n, Some(tx)).await;
    confirm_wait(&e, &n, flow).await;
    seen.after(0, None);
    e.a.pair_approve(flow).await.unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        while e.a.pair_view().await.unwrap().unwrap().phase != PairPhase::Observed {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert_eq!(packets(&seen.net).len(), 3);
}

/// The network as a device sees it whose DHT client has just started: the first `silent` lookups
/// find nothing, or get no answer at all if `hangs`, though the list is there.
struct Cold {
    net: Arc<Backend>,
    silent: std::sync::atomic::AtomicUsize,
    hangs: bool,
}
impl Cold {
    fn new(net: &Arc<Backend>, silent: usize, hangs: bool) -> Arc<Self> {
        Arc::new(Self { net: net.clone(), silent: silent.into(), hangs })
    }
}
impl RecordBackend for Cold {
    fn lookup(&self, p: PeerId) -> RecordFuture<'_, Lookup> {
        use std::sync::atomic::Ordering::SeqCst;
        let silent = self.silent.fetch_update(SeqCst, SeqCst, |left| left.checked_sub(1)).is_ok();
        match (silent, self.hangs) {
            (true, true) => Box::pin(std::future::pending()),
            (true, false) => Box::pin(async { Ok(Lookup::CompletedAbsent) }),
            _ => self.net.lookup(p),
        }
    }
    fn publish<'a>(&'a self, p: &'a pkarr::SignedPacket) -> RecordFuture<'a, ()> {
        self.net.publish(p)
    }
}
const DIRECTIONS: [PairDirection; 2] = [PairDirection::NewDisplays, PairDirection::ExistingDisplays];
/// The two devices reach each other over a new QR. An error if the new device refuses the other.
async fn meet(
    direction: PairDirection,
    e: &Fixture,
    n: &Fixture,
    tx: Option<TxId>,
) -> Result<FlowId, ErrorCode> {
    let (owner, scanner) = if direction == PairDirection::NewDisplays { (n, e) } else { (e, n) };
    let d = owner.a.pair_begin(direction, tx).await.unwrap();
    scanner.route_to(owner).await;
    scanner.a.pair_scan(d.qr.clone()).await.map_err(|error| error.code)?;
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            // The existing device sees the code before the new one has checked it.
            let scanned = scanner.a.pair_view().await.unwrap();
            if scanned.is_none() {
                return Err(ErrorCode::AuthFailed);
            }
            if owner.a.pair_view().await.unwrap().is_some_and(|v| v.sas.is_some()) {
                return Ok(d.flow);
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the new device accepts or refuses")
}
async fn approved(e: &Fixture, n: &Fixture, flow: FlowId) {
    confirm_wait(e, n, flow).await;
    e.a.pair_approve(flow).await.unwrap();
}

/// No lookup of the new device finds the list, or gets an answer. The existing device hands it over.
#[tokio::test]
async fn a_device_links_though_no_lookup_finds_the_list() {
    for direction in DIRECTIONS {
        for hangs in [false, true] {
            let net = Arc::new(Backend::default());
            let e = Fixture::new(true, net.clone()).await;
            let n = Fixture::new(false, Cold::new(&net, usize::MAX, hangs)).await;
            let started = std::time::Instant::now();
            let flow = meet(direction, &e, &n, None).await.unwrap();
            let met = started.elapsed();
            approved(&e, &n, flow).await;
            let started = std::time::Instant::now();
            finished(&e, &n).await;
            eprintln!("{direction:?} hangs={hangs}: code after {met:?}, active after {:?}", started.elapsed());
            assert!(started.elapsed() < Duration::from_secs(3), "no wait for the lookups");
        }
    }
}

#[tokio::test]
async fn a_device_links_when_its_first_lookups_find_nothing() {
    for silent in 1..=4 {
        let net = Arc::new(Backend::default());
        let e = Fixture::new(true, net.clone()).await;
        let n = Fixture::new(false, Cold::new(&net, silent, false)).await;
        let flow = meet(PairDirection::ExistingDisplays, &e, &n, None).await.unwrap();
        approved(&e, &n, flow).await;
        finished(&e, &n).await;
    }
}

/// A link that broke off before or after the import goes on with a new QR.
#[tokio::test]
async fn a_broken_off_link_resumes_though_no_lookup_finds_the_list() {
    for direction in DIRECTIONS {
        for stop in [PairTestStop::NBeforeImport, PairTestStop::NAfterImport] {
            let net = Arc::new(Backend::default());
            let e = Fixture::new(true, net.clone()).await;
            let n = Fixture::new(false, Cold::new(&net, usize::MAX, false)).await;
            let flow = meet(direction, &e, &n, None).await.unwrap();
            n.a.pair_test_stop(stop).await.unwrap();
            approved(&e, &n, flow).await;
            reached(&n.a, stop).await;
            let tx = n.a.snapshot().await.unwrap().pending_pair_transactions[0];
            tokio::time::timeout(Duration::from_secs(5), async {
                while e.a.pair_view().await.unwrap().is_some() {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            })
            .await
            .unwrap();
            let flow = meet(direction, &e, &n, Some(tx)).await.unwrap();
            approved(&e, &n, flow).await;
            finished(&e, &n).await;
        }
    }
}

/// The connection ended before the list with the new device went out. A resumed link hands it over.
#[tokio::test]
async fn a_resumed_link_hands_over_a_list_that_is_out_already() {
    use std::sync::atomic::Ordering::SeqCst;
    for direction in DIRECTIONS {
        let net = Arc::new(Backend::default());
        let e = Fixture::new(true, net.clone()).await;
        let n = Fixture::new(false, Cold::new(&net, usize::MAX, false)).await;
        let flow = meet(direction, &e, &n, None).await.unwrap();
        net.hold_publish.store(true, SeqCst);
        approved(&e, &n, flow).await;
        phase(&e.a, PairPhase::PublishPending).await;
        let tx = n.a.snapshot().await.unwrap().pending_pair_transactions[0];
        n.a.request_suspend();
        settled(&n.a).await;
        net.hold_publish.store(false, SeqCst);
        tokio::time::timeout(Duration::from_secs(20), async {
            while !e.a.snapshot().await.unwrap().pending_pair_transactions.is_empty() {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .unwrap();
        n.a.request_resume();
        settled(&n.a).await;
        assert_eq!(n.a.snapshot().await.unwrap().phase, AccountPhase::PendingImport);
        let flow = meet(direction, &e, &n, Some(tx)).await.unwrap();
        approved(&e, &n, flow).await;
        finished(&e, &n).await;
    }
}

/// The put got no answer but is stored. The list goes over once the next lookup shows that.
#[tokio::test]
async fn a_list_whose_put_got_no_answer_is_handed_over() {
    use std::sync::atomic::Ordering::SeqCst;
    let net = Arc::new(Backend::default());
    let e = Fixture::new(true, net.clone()).await;
    let n = Fixture::new(false, Cold::new(&net, usize::MAX, false)).await;
    let flow = meet(PairDirection::ExistingDisplays, &e, &n, None).await.unwrap();
    net.stores_unanswered.store(true, SeqCst);
    approved(&e, &n, flow).await;
    finished(&e, &n).await;
}

/// An account with a known key, and a new device that no lookup helps.
async fn known_account() -> (chat_core::account::AccountKeys, Arc<Backend>, Fixture, Fixture) {
    use chat_core::account::{derive_account, encode_recovery};
    let net = Arc::new(Backend::default());
    let e = Fixture::new(false, net.clone()).await;
    let entropy = Secret32::from([42; 32]);
    e.a.recover(encode_recovery(&entropy).unwrap(), true).await.unwrap();
    let keys = derive_account(&entropy).unwrap();
    e.a.refresh_record(keys.peer_id()).await.unwrap();
    let n = Fixture::new(false, Cold::new(&net, usize::MAX, false)).await;
    (keys, net, e, n)
}

#[tokio::test]
async fn a_handed_list_passes_the_checks_of_one_from_a_lookup() {
    use chat_core::account::{IdentityRecord, InstallationId, derive_account, record_packet};
    const DAY: u64 = 24 * 3600;
    let (keys, _, e, n) = known_account().await;
    let good = e.a.snapshot().await.unwrap().publication.accepted.unwrap();
    let signed = |record: &IdentityRecord, seconds: u64| {
        record_packet(&keys, record, seconds * 1_000_000).unwrap().as_bytes().to_vec()
    };
    let expired = IdentityRecord { issued_at: NOW - 8 * DAY, expires_at: NOW - DAY, ..good.clone() };
    let early = IdentityRecord { issued_at: NOW + 301, expires_at: NOW + DAY, ..good.clone() };
    let mut without = good.clone();
    without.devices[0].installation_id = InstallationId([9; 32]);
    let mut other_transport = good.clone();
    other_transport.devices[0].transport_public_key = [9; 32];
    let mut other_kind = good.clone();
    other_kind.devices[0].kind = chat_core::account::DeviceKind::Mobile;
    let stranger = derive_account(&Secret32::from([43; 32])).unwrap();
    let mut forged = signed(&good, NOW);
    forged[40] ^= 1;
    for (name, list) in [
        ("none", vec![]),
        ("expired", signed(&expired, NOW - 8 * DAY)),
        ("from the future", signed(&early, NOW)),
        ("seq from the future", signed(&good, NOW + 301)),
        ("without the device", signed(&without, NOW)),
        ("with another transport key", signed(&other_transport, NOW)),
        ("with another kind", signed(&other_kind, NOW)),
        ("of another account", record_packet(&stranger, &good, NOW * 1_000_000).unwrap().as_bytes().to_vec()),
        ("with a bad signature", forged),
        ("too long", vec![7; 1001]),
        ("no list at all", b"no list".to_vec()),
    ] {
        e.a.pair_test_list(list).await.unwrap();
        for direction in DIRECTIONS {
            assert!(meet(direction, &e, &n, None).await.is_err(), "a list {name}");
            assert_eq!(n.a.snapshot().await.unwrap().phase, AccountPhase::Candidate, "a list {name}");
            for f in [&e, &n] {
                if let Some(pair) = f.a.pair_view().await.unwrap() {
                    f.a.pair_cancel(pair.flow).await.unwrap();
                }
            }
        }
    }
    e.a.pair_test_list(signed(&good, NOW)).await.unwrap();
    meet(PairDirection::ExistingDisplays, &e, &n, None).await.unwrap();
}

/// What the lookup finds decides, whatever the other device hands over.
#[tokio::test]
async fn a_list_that_the_lookup_finds_decides() {
    use chat_core::account::{InstallationId, record_packet};
    let (keys, net, e, _) = known_account().await;
    let good = e.a.snapshot().await.unwrap().publication.accepted.unwrap();
    let mut without = good.clone();
    without.devices[0].installation_id = InstallationId([9; 32]);
    let found = Arc::new(Backend::default());
    let n = Fixture::new(false, found.clone()).await;
    for (name, seconds) in [("newer", NOW + 60), ("older", NOW - 60)] {
        let list = record_packet(&keys, &without, seconds * 1_000_000).unwrap();
        found.packets.lock().unwrap().insert(keys.peer_id(), list);
        for direction in DIRECTIONS {
            assert!(meet(direction, &e, &n, None).await.is_err(), "a {name} list without the device");
            for f in [&e, &n] {
                if let Some(pair) = f.a.pair_view().await.unwrap() {
                    f.a.pair_cancel(pair.flow).await.unwrap();
                }
            }
        }
    }
    let good = net.packets.lock().unwrap()[&keys.peer_id()].clone();
    found.packets.lock().unwrap().insert(keys.peer_id(), good);
    meet(PairDirection::ExistingDisplays, &e, &n, None).await.unwrap();
}

/// An existing device of an older version hands nothing over. Its link goes as it did.
#[tokio::test]
async fn an_older_existing_device_links_as_before() {
    for direction in DIRECTIONS {
        let net = Arc::new(Backend::default());
        let e = Fixture::new(true, net.clone()).await;
        let n = Fixture::new(false, net).await;
        e.a.pair_test_list(vec![]).await.unwrap();
        let flow = meet(direction, &e, &n, None).await.unwrap();
        approved(&e, &n, flow).await;
        finished(&e, &n).await;
    }
}

/// The new device never saw itself in the list, and was taken out of it since. Its lookup at the
/// resume finds that, so the list from before, which the other device still has, does not count.
#[tokio::test]
async fn a_handed_list_older_than_the_one_found_at_the_resume_does_not_count() {
    use chat_core::account::record_packet;
    /// Finds nothing, but for one lookup.
    #[derive(Default)]
    struct Once(Mutex<Option<pkarr::SignedPacket>>);
    impl RecordBackend for Once {
        fn lookup(&self, _: PeerId) -> RecordFuture<'_, Lookup> {
            let found = self.0.lock().unwrap().take();
            Box::pin(async { Ok(found.map_or(Lookup::CompletedAbsent, Lookup::Found)) })
        }
        fn publish<'a>(&'a self, _: &'a pkarr::SignedPacket) -> RecordFuture<'a, ()> {
            Box::pin(async { Ok(()) })
        }
    }
    let (keys, net, e, _) = known_account().await;
    let alone = e.a.snapshot().await.unwrap().publication.accepted.unwrap();
    let seen = Arc::new(Once::default());
    let n = Fixture::new(false, seen.clone()).await;
    let flow = meet(PairDirection::ExistingDisplays, &e, &n, None).await.unwrap();
    e.a.pair_test_list(vec![]).await.unwrap();
    approved(&e, &n, flow).await;
    phase(&e.a, PairPhase::Observed).await;
    let tx = n.a.snapshot().await.unwrap().pending_pair_transactions[0];
    n.a.request_suspend();
    settled(&n.a).await;
    n.a.request_resume();
    settled(&n.a).await;

    let both = net.packets.lock().unwrap()[&keys.peer_id()].as_bytes().to_vec();
    e.a.pair_test_list(both).await.unwrap();
    let newer = record_packet(&keys, &alone, (NOW + 60) * 1_000_000).unwrap();
    *seen.0.lock().unwrap() = Some(newer.clone());
    let flow = meet(PairDirection::ExistingDisplays, &e, &n, Some(tx)).await.unwrap();
    assert!(seen.0.lock().unwrap().is_none(), "a lookup found the newer list");
    approved(&e, &n, flow).await;
    phase(&e.a, PairPhase::Observed).await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(n.a.snapshot().await.unwrap().phase, AccountPhase::PendingImport);
}

/// A bad list after the import changes nothing: the new device goes on looking.
#[tokio::test]
async fn a_bad_list_after_the_import_is_dropped() {
    let (e, n, _, flow) = linking().await;
    e.a.pair_test_list(b"no list".to_vec()).await.unwrap();
    e.a.pair_approve(flow).await.unwrap();
    finished(&e, &n).await;
    assert!(n.a.pair_view().await.unwrap().is_some(), "the channel stays");
}
