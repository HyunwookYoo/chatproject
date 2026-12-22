#![cfg(all(feature = "test-hooks", debug_assertions))]
//! First publish (spec 2026-11-29 4.2, 4.3, 6): a new account on a record network that does not
//! answer says so and tries again within seconds, on its own, on its own `Refresh` and when the
//! network changes. Once observed it puts its record again about once an hour and looks it up
//! only when a put is refused or unanswered, at a renewal, a launch or a lifecycle resume.
use chat_core::account::{
    AccountHandle, AccountPhase, AccountServices, AccountView, Lookup, PeerId, PkarrBackend,
    PublishStep, QueueMode, RecordBackend, RecordFuture, RecordRoutes, Secret32, StoreId,
    clock::FakeClock, derive_account, encode_recovery, parse_record, record_hash, record_packet,
    storage::KeyProtector,
};
use chat_core::{CoreConfig, CoreError, CoreSlot, ErrorCode, EventBus};
use std::{
    net::UdpSocket,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::Duration,
};

const NOW: u64 = 1_800_000_000;

struct Protector;
impl KeyProtector for Protector {
    fn protect(&self, _: StoreId, s: &Secret32) -> Result<Vec<u8>, CoreError> {
        Ok(s.as_bytes().to_vec())
    }
    fn unprotect(&self, _: StoreId, b: &[u8]) -> Result<Secret32, CoreError> {
        Ok(Secret32::from(<[u8; 32]>::try_from(b).unwrap()))
    }
    fn delete(&self, _: StoreId) -> Result<(), CoreError> {
        Ok(())
    }
}

/// A bound socket that never answers: the router net that gave `responders=0` on the device.
fn dead() -> (UdpSocket, Vec<String>) {
    let socket = UdpSocket::bind("127.0.0.1:0").unwrap();
    let address = socket.local_addr().unwrap().to_string();
    (socket, vec![address])
}

/// One node: a publish is stored on fewer than `MIN_STORED_NODES`.
fn tiny() -> mainline::Testnet {
    mainline::Testnet::builder(1).seeded(false).build().unwrap()
}

fn healthy() -> mainline::Testnet {
    mainline::Testnet::builder(30).build().unwrap()
}

/// Counts the lookups and publishes the account makes and when each lookup starts and ends;
/// holds the next lookup while `hold` is armed.
struct Counting {
    inner: RecordRoutes,
    lookups: AtomicUsize,
    puts: AtomicUsize,
    hold: Mutex<Option<tokio::sync::oneshot::Receiver<()>>>,
    entered: tokio::sync::Notify,
    starts: Mutex<Vec<tokio::time::Instant>>,
    ends: Mutex<Vec<tokio::time::Instant>>,
}
impl RecordBackend for Counting {
    fn lookup(&self, peer: PeerId) -> RecordFuture<'_, Lookup> {
        self.lookups.fetch_add(1, Ordering::SeqCst);
        Box::pin(async move {
            self.starts
                .lock()
                .unwrap()
                .push(tokio::time::Instant::now());
            let hold = self.hold.lock().unwrap().take();
            if let Some(hold) = hold {
                self.entered.notify_one();
                let _ = hold.await;
            }
            let lookup = self.inner.lookup(peer).await;
            self.ends.lock().unwrap().push(tokio::time::Instant::now());
            lookup
        })
    }
    fn publish<'a>(&'a self, packet: &'a pkarr::SignedPacket) -> RecordFuture<'a, ()> {
        self.puts.fetch_add(1, Ordering::SeqCst);
        self.inner.publish(packet)
    }
}

struct Device {
    _dir: tempfile::TempDir,
    slot: CoreSlot,
    account: AccountHandle,
    clock: Arc<FakeClock>,
    /// The DHT nodes the production backend bootstraps from at its next client build.
    bootstrap: Arc<Mutex<Vec<String>>>,
    counting: Arc<Counting>,
}

/// A device that has just created an account on the DHT `bootstrap` names, with the record relay at
/// `relay` (an `http://` base) or none.
async fn created(bootstrap: Vec<String>, relay: Option<String>) -> Device {
    let d = opened(tempfile::tempdir().unwrap(), bootstrap, relay).await;
    let flow = d.account.begin_create().await.unwrap();
    let answers = flow
        .positions
        .map(|p| flow.words[usize::from(p - 1)].clone());
    d.account.confirm_create(flow.flow, answers).await.unwrap();
    d
}

/// The device whose storage is `dir`, launched on the DHT `bootstrap` names with the record relay
/// at `relay` or none, once its account has loaded.
async fn opened(dir: tempfile::TempDir, bootstrap: Vec<String>, relay: Option<String>) -> Device {
    let slot = CoreSlot::new();
    slot.start(
        CoreConfig {
            data_dir: dir.path().into(),
        },
        &EventBus::new(),
    )
    .unwrap();
    slot.network().unwrap().configure_local(None).await.unwrap();
    let clock = Arc::new(FakeClock::new(NOW, 0));
    let bootstrap = Arc::new(Mutex::new(bootstrap));
    let record_relay_disabled = Arc::new(AtomicBool::new(false));
    let counting = Arc::new(Counting {
        inner: RecordRoutes::for_test(
            PkarrBackend::with_bootstrap(bootstrap.clone(), clock.clone()).unwrap(),
            relay,
            record_relay_disabled.clone(),
        )
        .unwrap(),
        lookups: AtomicUsize::new(0),
        puts: AtomicUsize::new(0),
        hold: Mutex::new(None),
        entered: tokio::sync::Notify::new(),
        starts: Mutex::new(Vec::new()),
        ends: Mutex::new(Vec::new()),
    });
    let account = slot
        .open_account_with_services(
            Arc::new(Protector),
            AccountServices::new(counting.clone(), clock.clone()).with_record_relay_disabled(record_relay_disabled),
        )
        .unwrap();
    tokio::time::timeout(Duration::from_secs(10), async {
        while account.lifecycle_status() == 1 {
            tokio::task::yield_now().await
        }
    })
    .await
    .unwrap();
    Device {
        _dir: dir,
        slot,
        account,
        clock,
        bootstrap,
        counting,
    }
}

/// The record relay router on 127.0.0.1, its DHT on `net`: its base address and the number of
/// requests it has received.
async fn relay_on(net: &mainline::Testnet) -> (String, Arc<AtomicUsize>) {
    let mut config = pkarr::dht::DhtConfig::default();
    config.bootstrap = Some(net.bootstrap.iter().map(|a| a.parse().unwrap()).collect());
    // Not the default 0.0.0.0:6881: on Windows a testnet node on 127.0.0.1:6881 takes its replies.
    config.bind_address = Some(std::net::Ipv4Addr::LOCALHOST);
    config.port = Some(0);
    let mut relay = record_relay::Relay::new(pkarr::dht::DhtClient::build(config).unwrap());
    // Every test client is 127.0.0.1: one bucket, so no request limit here.
    relay.limits = record_relay::Limits {
        per_minute: 1_000_000,
        burst: 1_000_000,
    };
    let requests = Arc::new(AtomicUsize::new(0));
    let counted = requests.clone();
    let app = relay.router().layer(axum::middleware::from_fn(
        move |request, next: axum::middleware::Next| {
            counted.fetch_add(1, Ordering::SeqCst);
            next.run(request)
        },
    ));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (base, requests)
}

/// The first snapshot within `seconds` that `until` accepts.
async fn within(
    seconds: u64,
    account: &AccountHandle,
    until: impl Fn(&AccountView) -> bool,
) -> AccountView {
    tokio::time::timeout(Duration::from_secs(seconds), async {
        loop {
            let view = account.snapshot().await.unwrap();
            if until(&view) {
                return view;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .expect("the account did not get there in time")
}

fn no_answer(view: &AccountView) -> bool {
    view.publication
        .progress
        .is_some_and(|p| p.step == PublishStep::NoAnswer)
}

/// NoAnswer with the second fast delay or a later one ahead: the attempts the new endpoint's
/// first address notes start have run, so only the test's own signals start more.
fn settled(view: &AccountView) -> bool {
    no_answer(view) && view.publication.progress.unwrap().next_at >= NOW + 5
}

fn attempts(view: &AccountView) -> u32 {
    view.publication.progress.unwrap().attempts
}

#[tokio::test(flavor = "multi_thread")]
async fn fresh_account_on_a_dead_dht_says_no_answer_then_heals_on_address_change() {
    let net = healthy();
    let (_socket, dead) = dead();
    let d = created(dead, None).await;
    let view = within(10, &d.account, no_answer).await;
    assert_eq!(view.phase, AccountPhase::LocalReady);
    assert!(attempts(&view) >= 1);

    // The phone joins a network that reaches the DHT.
    *d.bootstrap.lock().unwrap() = net.bootstrap.clone();
    d.clock.advance_monotonic_ms(30_000);
    d.slot.network().unwrap().simulate_address_change();
    let view = within(10, &d.account, |v| v.phase == AccountPhase::Active).await;
    assert_eq!(view.publication.progress, None);
}

#[tokio::test(flavor = "multi_thread")]
async fn tiny_dht_never_makes_the_account_active() {
    let net = tiny();
    let d = created(net.bootstrap.clone(), None).await;
    for _ in 0..120 {
        let view = d.account.snapshot().await.unwrap();
        assert_ne!(view.phase, AccountPhase::Active);
        let step = view.publication.progress.expect("progress while unobserved").step;
        assert!(
            matches!(step, PublishStep::NoAnswer | PublishStep::Checking),
            "{step:?}"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn own_refresh_tries_now() {
    let (_socket, dead) = dead();
    let d = created(dead, None).await;
    let k = attempts(&within(20, &d.account, settled).await);
    let peer = d.account.snapshot().await.unwrap().public_peer_id.unwrap();
    let refreshed = tokio::time::timeout(Duration::from_secs(5), d.account.refresh_record(peer))
        .await
        .expect("own refresh did not try now");
    assert_eq!(refreshed.unwrap_err().code, ErrorCode::RecordUnavailable);
    let progress = d.account.snapshot().await.unwrap().publication.progress.unwrap();
    assert_eq!(progress.attempts, k + 1);
    assert_eq!(progress.next_at, NOW + 3, "the fast delays start again");
}

#[tokio::test(flavor = "multi_thread")]
async fn address_change_burst_runs_one_attempt() {
    let (_socket, dead) = dead();
    let d = created(dead, None).await;
    let k = attempts(&within(20, &d.account, settled).await);
    let network = d.slot.network().unwrap();
    for _ in 0..10 {
        network.simulate_address_change();
    }
    // A snapshot no longer waits for the attempt: read the count once it has ended.
    let view = within(10, &d.account, |v| attempts(v) > k).await;
    assert_eq!(attempts(&view), k + 1);
}

/// Spec 4.2 "시도 중에 온 신호": signals that arrive while an attempt runs start one more attempt
/// as soon as it ends, not after the fast delay, and only one however many arrived.
#[tokio::test(flavor = "multi_thread")]
async fn a_signal_during_an_attempt_runs_the_next_one_right_after_it_once() {
    let (_socket, dead) = dead();
    let d = created(dead, None).await;
    within(20, &d.account, settled).await;
    let (release, hold) = tokio::sync::oneshot::channel();
    *d.counting.hold.lock().unwrap() = Some(hold);
    let network = d.slot.network().unwrap();
    network.simulate_address_change();
    tokio::time::timeout(Duration::from_secs(5), d.counting.entered.notified())
        .await
        .expect("the signal did not start an attempt");
    let n = d.counting.starts.lock().unwrap().len();
    for _ in 0..3 {
        network.simulate_address_change();
    }
    release.send(()).unwrap();
    tokio::time::timeout(Duration::from_secs(15), async {
        while d.counting.ends.lock().unwrap().len() < n + 1 {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("the attempt after the held one did not end");
    let (held_end, next_start, next_end) = {
        let starts = d.counting.starts.lock().unwrap();
        let ends = d.counting.ends.lock().unwrap();
        (ends[n - 1], starts[n], ends[n])
    };
    let gap = next_start - held_end;
    assert!(
        gap < Duration::from_secs(1),
        "the next attempt waited {gap:?}; the fast delay alone is 3 s"
    );
    // The next fast delay is 3 s after `next_end`; anything before it is a second follow-up.
    tokio::time::sleep_until(next_end + Duration::from_millis(1_500)).await;
    assert_eq!(
        d.counting.starts.lock().unwrap().len(),
        n + 1,
        "the signals during the held attempt made one follow-up"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn address_change_on_an_observed_account_looks_nothing_up() {
    let net = healthy();
    let d = created(net.bootstrap.clone(), None).await;
    within(15, &d.account, |v| v.phase == AccountPhase::Active).await;
    let before = d.counting.lookups.load(Ordering::SeqCst);
    d.slot.network().unwrap().simulate_address_change();
    tokio::time::sleep(Duration::from_secs(30)).await;
    assert_eq!(d.counting.lookups.load(Ordering::SeqCst), before);
}

#[tokio::test(flavor = "multi_thread")]
async fn fresh_account_on_a_dead_dht_becomes_active_through_the_relay() {
    let net = healthy();
    let (relay, requests) = relay_on(&net).await;
    let (_socket, dead) = dead();
    let d = created(dead, Some(relay)).await;
    // No refresh and no address change: the relay alone gets it there.
    let view = within(10, &d.account, |v| v.phase == AccountPhase::Active).await;
    assert_eq!(view.publication.progress, None);
    assert!(
        requests.load(Ordering::SeqCst) >= 2,
        "a publish and a lookup"
    );
}

/// Before the first record call, restore the relay setting independently of queue use.
#[tokio::test(flavor = "multi_thread")]
async fn relay_opt_out_survives_restart_and_queue_changes() {
    let net = healthy();
    let (relay, requests) = relay_on(&net).await;
    let (_socket, dead) = dead();
    let d = created(dead.clone(), None).await;
    let mut settings = d.account.queue_state().await.unwrap().services;
    settings.record_relay = false;
    d.account.set_service_settings(settings).await.unwrap();
    let Device {
        _dir, slot, account, ..
    } = d;
    drop(account);
    drop(slot);

    let d = opened(_dir, dead, Some(relay)).await;
    let view = within(20, &d.account, |v| {
        settled(v) || v.phase == AccountPhase::Active
    })
    .await;
    assert_eq!(requests.load(Ordering::SeqCst), 0, "the relay saw a call");
    let peer = view.public_peer_id.unwrap();
    let refreshed = d.account.refresh_record(peer).await;
    assert_eq!(refreshed.unwrap_err().code, ErrorCode::RecordUnavailable);
    assert_eq!(requests.load(Ordering::SeqCst), 0, "the relay saw a call");

    d.account.set_queue_mode(QueueMode::Never).await.unwrap();
    assert!(!d.account.queue_state().await.unwrap().services.record_relay);
    settings.record_relay = true;
    d.account.set_service_settings(settings).await.unwrap();
    let _ = d.account.refresh_record(peer).await;
    let view = within(10, &d.account, |v| v.phase == AccountPhase::Active).await;
    assert_eq!(view.publication.progress, None);
    assert!(requests.load(Ordering::SeqCst) >= 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn relay_sees_nothing_while_the_dht_answers() {
    let net = healthy();
    let (relay, requests) = relay_on(&net).await;
    // A fresh process: from its very first record call on.
    let d = created(net.bootstrap.clone(), Some(relay)).await;
    let view = within(15, &d.account, |v| v.phase == AccountPhase::Active).await;
    let own = view.public_peer_id.unwrap();
    for _ in 0..2 {
        d.account.refresh_record(own).await.unwrap();
    }
    assert_eq!(requests.load(Ordering::SeqCst), 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn nudge_burst_inside_the_gap_adds_no_attempt() {
    let (_socket, dead) = dead();
    let d = created(dead, None).await;
    within(20, &d.account, settled).await; // next automatic attempt is >= 5 s away
    tokio::time::sleep(Duration::from_millis(3_200)).await;
    // Past the gap: the nudge tries now (dead DHT -> RecordUnavailable).
    let first = tokio::time::timeout(Duration::from_secs(5), d.account.nudge_record())
        .await
        .expect("a nudge after the gap tries now");
    assert_eq!(first.unwrap_err().code, ErrorCode::RecordUnavailable);
    let k = attempts(&d.account.snapshot().await.unwrap());
    let ended = tokio::time::Instant::now();
    for _ in 0..5 {
        let r = tokio::time::timeout(Duration::from_secs(1), d.account.nudge_record())
            .await
            .expect("a nudge inside the gap answers at once");
        assert!(r.is_ok());
    }
    assert_eq!(attempts(&d.account.snapshot().await.unwrap()), k);
    // The one attempt 3 s after `first` ended (about 2.2 s on a dead DHT), and no other before the next fast delay.
    tokio::time::sleep_until(ended + Duration::from_millis(6_500)).await;
    assert_eq!(attempts(&d.account.snapshot().await.unwrap()), k + 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn own_refresh_is_never_paced() {
    let (_socket, dead) = dead();
    let d = created(dead, None).await;
    let k = attempts(&within(20, &d.account, settled).await);
    let peer = d.account.snapshot().await.unwrap().public_peer_id.unwrap();
    for _ in 0..2 {
        let refreshed = tokio::time::timeout(Duration::from_secs(5), d.account.refresh_record(peer))
            .await
            .expect("own refresh did not try now");
        assert_eq!(refreshed.unwrap_err().code, ErrorCode::RecordUnavailable);
    }
    assert_eq!(attempts(&d.account.snapshot().await.unwrap()), k + 2);
}

/// The record network as a BEP 44 node keeps one item: a put of an older seq than the one held
/// is refused with `RecordConflict` (what `PkarrBackend` makes of mainline's `NotMostRecent`), the
/// same or a newer one is stored. Counts lookups and keeps every put; a test may drop the item.
#[derive(Default)]
struct Dht {
    held: Mutex<Option<pkarr::SignedPacket>>,
    lookups: AtomicUsize,
    puts: Mutex<Vec<pkarr::SignedPacket>>,
}
impl Dht {
    fn held(&self) -> Option<pkarr::SignedPacket> {
        self.held.lock().unwrap().clone()
    }
    fn lookups(&self) -> usize {
        self.lookups.load(Ordering::SeqCst)
    }
    fn puts(&self) -> Vec<pkarr::SignedPacket> {
        self.puts.lock().unwrap().clone()
    }
}
impl RecordBackend for Dht {
    fn lookup(&self, _: PeerId) -> RecordFuture<'_, Lookup> {
        self.lookups.fetch_add(1, Ordering::SeqCst);
        let held = self.held();
        Box::pin(async move { Ok(held.map_or(Lookup::CompletedAbsent, Lookup::Found)) })
    }
    fn publish<'a>(&'a self, packet: &'a pkarr::SignedPacket) -> RecordFuture<'a, ()> {
        self.puts.lock().unwrap().push(packet.clone());
        let mut held = self.held.lock().unwrap();
        let result = if held
            .as_ref()
            .is_some_and(|h| h.timestamp() > packet.timestamp())
        {
            Err(CoreError::new(ErrorCode::RecordConflict, "fixture holds a newer record"))
        } else {
            *held = Some(packet.clone());
            Ok(())
        };
        Box::pin(async move { result })
    }
}

/// The account of the all-zero recovery secret, whose keys a test can sign with.
fn keys() -> chat_core::account::AccountKeys {
    derive_account(&Secret32::from([0; 32])).unwrap()
}

struct Recovered {
    _dir: tempfile::TempDir,
    _slot: CoreSlot,
    account: AccountHandle,
    clock: Arc<FakeClock>,
}

/// A device that recovered the account of `keys` on `dht` and saw its record there (Active).
async fn recovered(dht: &Arc<Dht>) -> Recovered {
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
    let clock = Arc::new(FakeClock::new(NOW, 0));
    let account = slot
        .open_account_with_services(
            Arc::new(Protector),
            AccountServices::new(dht.clone(), clock.clone()),
        )
        .unwrap();
    tokio::time::timeout(Duration::from_secs(10), async {
        while account.lifecycle_status() == 1 {
            tokio::task::yield_now().await
        }
    })
    .await
    .unwrap();
    account
        .recover(encode_recovery(&Secret32::from([0; 32])).unwrap(), true)
        .await
        .unwrap();
    within(15, &account, |v| v.phase == AccountPhase::Active).await;
    Recovered {
        _dir: dir,
        _slot: slot,
        account,
        clock,
    }
}

/// Waits up to `seconds` for `done`, then fails with `what`.
async fn until(seconds: u64, what: &str, mut done: impl FnMut() -> bool) {
    tokio::time::timeout(Duration::from_secs(seconds), async {
        while !done() {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("{what}"));
}

/// Once observed, my record is put again 50 to 60 minutes after the last put, the same packet,
/// and never looked up: not on a minute of real time, not across hours of the device clock.
#[tokio::test(flavor = "multi_thread")]
async fn observed_record_is_put_again_hourly_and_never_looked_up() {
    let dht = Arc::new(Dht::default());
    let d = recovered(&dht).await;
    let accepted = dht.held().unwrap();
    let (lookups, puts) = (dht.lookups(), dht.puts().len());

    d.clock.advance_seconds(50 * 60 - 1);
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert_eq!(dht.puts().len(), puts, "put again before 50 minutes");
    // Six hours over more than a minute of real time.
    for (hour, step) in [10 * 60 + 1, 3600, 3600, 3600, 3600, 3600].into_iter().enumerate() {
        tokio::time::sleep(Duration::from_secs(11)).await;
        d.clock.advance_seconds(step);
        until(5, "the accepted packet was not put again within the hour", || {
            dht.puts().len() == puts + hour + 1
        })
        .await;
        assert_eq!(
            dht.puts().last().unwrap().as_bytes(),
            accepted.as_bytes(),
            "the put is the accepted packet"
        );
    }
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert_eq!(dht.puts().len(), puts + 6, "one put an hour");
    assert_eq!(dht.lookups(), lookups, "my record was looked up");
    assert_eq!(
        d.account.snapshot().await.unwrap().phase,
        AccountPhase::Active
    );
}

/// The nodes dropped my record: the next keep-alive put brings it back, with no lookup.
#[tokio::test(flavor = "multi_thread")]
async fn a_dropped_record_is_back_within_an_hour() {
    let dht = Arc::new(Dht::default());
    let d = recovered(&dht).await;
    let accepted = dht.held().unwrap();
    let lookups = dht.lookups();
    *dht.held.lock().unwrap() = None;
    d.clock.advance_seconds(3600);
    until(5, "the dropped record did not come back", || {
        dht.held().is_some_and(|h| h.as_bytes() == accepted.as_bytes())
    })
    .await;
    assert_eq!(dht.lookups(), lookups, "my record was looked up");
}

/// Another device of the account renewed the record: the keep-alive put of the older packet is
/// refused, the device looks its record up once and takes the renewal.
#[tokio::test(flavor = "multi_thread")]
async fn a_put_refused_for_a_newer_record_looks_up_and_takes_it() {
    let dht = Arc::new(Dht::default());
    let d = recovered(&dht).await;
    let keys = keys();
    let accepted = dht.held().unwrap();
    let mut record = parse_record(&accepted, keys.peer_id(), NOW).unwrap();
    record.issued_at = NOW + 1800;
    record.expires_at = NOW + 1800 + 604_800;
    let renewal = record_packet(&keys, &record, (NOW + 1800) * 1_000_000).unwrap();
    *dht.held.lock().unwrap() = Some(renewal.clone());
    let lookups = dht.lookups();
    d.clock.advance_seconds(3600);
    let view = within(10, &d.account, |v| {
        v.publication.accepted_hash == Some(record_hash(&renewal))
    })
    .await;
    assert_eq!(view.phase, AccountPhase::Active);
    assert_eq!(dht.lookups(), lookups + 1, "one lookup after the refused put");
    assert_eq!(dht.held().unwrap().as_bytes(), renewal.as_bytes());
}

/// The lookup also renewed my record 23 hours after it was issued; it still does, with one
/// lookup before the renewal and one to confirm it.
#[tokio::test(flavor = "multi_thread")]
async fn record_is_renewed_after_23_hours() {
    let dht = Arc::new(Dht::default());
    let d = recovered(&dht).await;
    let keys = keys();
    let accepted = dht.held().unwrap();
    let lookups = dht.lookups();
    d.clock.advance_seconds(23 * 3600);
    let view = within(15, &d.account, |v| {
        v.phase == AccountPhase::Active
            && v.publication.accepted_hash != Some(record_hash(&accepted))
    })
    .await;
    let renewed = dht.held().unwrap();
    assert_eq!(view.publication.accepted_hash, Some(record_hash(&renewed)));
    let record = parse_record(&renewed, keys.peer_id(), NOW + 23 * 3600).unwrap();
    assert_eq!(record.issued_at, NOW + 23 * 3600);
    assert_eq!(dht.lookups(), lookups + 2);
}

/// With the DHT answering, the keep-alive puts go to the DHT and the record relay sees nothing.
#[tokio::test(flavor = "multi_thread")]
async fn keep_alive_puts_leave_the_relay_alone_while_the_dht_answers() {
    let net = healthy();
    let (relay, requests) = relay_on(&net).await;
    let d = created(net.bootstrap.clone(), Some(relay)).await;
    within(15, &d.account, |v| v.phase == AccountPhase::Active).await;
    let (lookups, puts) = (
        d.counting.lookups.load(Ordering::SeqCst),
        d.counting.puts.load(Ordering::SeqCst),
    );
    for hour in 1..=3 {
        d.clock.advance_seconds(3600);
        until(10, "the accepted packet was not put again within the hour", || {
            d.counting.puts.load(Ordering::SeqCst) == puts + hour
        })
        .await;
    }
    assert_eq!(d.counting.lookups.load(Ordering::SeqCst), lookups);
    assert_eq!(requests.load(Ordering::SeqCst), 0, "the relay saw a call");
}

/// M8 spec 5.3: a keep-alive put that the DHT fails, and the attempt it hands over to, send the
/// record relay nothing when disabled.
#[tokio::test(flavor = "multi_thread")]
async fn a_failed_keep_alive_put_respects_relay_opt_out() {
    let (net, relay_net) = (healthy(), healthy());
    let (relay, requests) = relay_on(&relay_net).await;
    let d = created(net.bootstrap.clone(), Some(relay)).await;
    within(15, &d.account, |v| v.phase == AccountPhase::Active).await;
    let mut settings = d.account.queue_state().await.unwrap().services;
    settings.record_relay = false;
    d.account.set_service_settings(settings).await.unwrap();
    let (lookups, puts) = (
        d.counting.lookups.load(Ordering::SeqCst),
        d.counting.puts.load(Ordering::SeqCst),
    );
    // Dropping the testnet signals its workers asynchronously. Take over their UDP
    // ports before the put so neither a retiring node nor a later test can answer.
    let ports = net.bootstrap.clone();
    drop(net);
    let mut silent = Vec::new();
    until(5, "the testnet did not release its ports", || {
        while let Some(addr) = ports.get(silent.len()) {
            match UdpSocket::bind(addr) {
                Ok(socket) => silent.push(socket),
                Err(e) if e.kind() == std::io::ErrorKind::AddrInUse => return false,
                Err(e) => panic!("cannot bind {addr}: {e}"),
            }
        }
        true
    })
    .await;
    d.clock.advance_seconds(3600);
    until(10, "the keep-alive put was not made", || {
        d.counting.puts.load(Ordering::SeqCst) > puts
    })
    .await;
    until(30, "the failed put did not hand over to a lookup", || {
        d.counting.ends.lock().unwrap().len() > lookups
    })
    .await;
    within(10, &d.account, no_answer).await;
    assert_eq!(requests.load(Ordering::SeqCst), 0, "the relay saw a call");
}

#[tokio::test(flavor = "multi_thread")]
async fn nudge_on_an_observed_account_looks_nothing_up() {
    let net = healthy();
    let d = created(net.bootstrap.clone(), None).await;
    within(15, &d.account, |v| v.phase == AccountPhase::Active).await;
    let before = d.counting.lookups.load(Ordering::SeqCst);
    let nudged = tokio::time::timeout(Duration::from_secs(1), d.account.nudge_record())
        .await
        .expect("a nudge on an observed account answers at once");
    assert!(nudged.is_ok());
    tokio::time::sleep(Duration::from_secs(5)).await;
    assert_eq!(d.counting.lookups.load(Ordering::SeqCst), before);
}
