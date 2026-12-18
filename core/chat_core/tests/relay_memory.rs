#![cfg(all(feature = "test-hooks", debug_assertions))]
// The shared harness carries helpers these tests do not use.
#![allow(dead_code, unused_imports)]
//! Relay memory. A device that dials a device of a contact, or of its own account, keeps the
//! relay that session runs through in its database, as an invite would name it: HTTPS and a host
//! name, never an IP. After a restart, its first dial to that device goes through that relay at
//! once, with no address lookup to wait for. An account this device does not keep gets nothing
//! stored, and deleting a contact deletes what was stored for its devices.
//!
//! Every device here is on a relay with no route to the others, and the local network has no
//! address lookup unless a test adds one: a dial by bare id finds a device only through a relay
//! it is given.
include!("support/mls_messaging.rs");
include!("support/local_relay.rs");

/// A third account and its device.
const C: u8 = 3;
const C1: u8 = 15;

/// The endpoint ids of the clients a relay admitted, in order. The relay handshake proves each
/// one before the relay admits it.
#[derive(Debug, Default)]
struct Admitted(std::sync::Mutex<Vec<iroh::EndpointId>>);

impl iroh_relay::server::AccessControl for Admitted {
    async fn on_connect(
        &self,
        request: &iroh_relay::server::ClientRequest,
    ) -> iroh_relay::server::Access {
        self.0.lock().unwrap().push(request.endpoint_id());
        iroh_relay::server::Access::Allow
    }
}

impl Admitted {
    fn ids(&self) -> Vec<iroh::EndpointId> {
        self.0.lock().unwrap().clone()
    }
    fn clear(&self) {
        self.0.lock().unwrap().clear();
    }
}

/// The datagrams a relay dropped, as their recipient was not connected to it.
fn dropped(relay: &LocalRelay) -> u64 {
    relay._server.metrics().server.send_packets_dropped.get()
}

fn endpoint(seed: u8) -> iroh::EndpointId {
    iroh::EndpointId::from_bytes(&transport(seed)).unwrap()
}

/// Two relays as `local_relay` runs one, with one certificate between them, so a device homed on
/// either can reach the other too. Each comes with the clients it admitted.
async fn local_relays() -> ((LocalRelay, Arc<Admitted>), (LocalRelay, Arc<Admitted>)) {
    use iroh_relay::server::{CertConfig, RelayConfig, Server, ServerConfig, TlsConfig};
    let loopback = std::net::Ipv4Addr::LOCALHOST;
    let (roots, server_config) = iroh_relay::server::testing::self_signed_tls_certs_and_config();
    let mut relays = Vec::new();
    for _ in 0..2 {
        let admitted = Arc::new(Admitted::default());
        let mut relay = RelayConfig::new((loopback, 0));
        let cert = CertConfig::Manual {
            server_config: server_config.clone(),
        };
        relay.tls = Some(TlsConfig::new((loopback, 0), cert));
        relay.access = admitted.clone();
        let mut config = ServerConfig::default();
        config.relay = Some(relay);
        let server = Server::spawn(config).await.unwrap();
        let port = server.https_addr().unwrap().port();
        let url: iroh::RelayUrl = format!("https://localhost:{port}").parse().unwrap();
        chat_core::transport::trust_local_relay_for_test(
            url.clone(),
            iroh::tls::CaTlsConfig::custom_roots(roots.clone()),
        );
        relays.push((
            LocalRelay {
                _server: server,
                url,
            },
            admitted,
        ));
    }
    let second = relays.pop().unwrap();
    (relays.pop().unwrap(), second)
}

/// Starts a core of account `seed` on an existing data directory with `relay` as its home relay,
/// as `start_as` does with none. With `lookup` (a device's ticket), its endpoint has an address
/// lookup that finds that device at that ticket's address once the returned sender sends `true`.
async fn start_on(
    seed: u8,
    dir: tempfile::TempDir,
    backend: Arc<Backend>,
    relay: &iroh::RelayUrl,
    lookup: Option<&str>,
) -> (Fixture, Option<tokio::sync::watch::Sender<bool>>) {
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
    network.configure_local(Some(relay.clone())).await.unwrap();
    let release = lookup.map(|ticket| network.address_lookup_for_test(ticket).unwrap());
    let clock = Arc::new(FakeClock::new(NOW, 0));
    let account = slot
        .open_account_with_services(support::protector(), services(backend, clock.clone()))
        .unwrap();
    lifecycle_idle_handle(&account).await;
    account.snapshot().await.unwrap();
    let f = Fixture {
        _sql: sql_store::Store::from_fixture(account.storage_test_fixture()),
        _dir: dir,
        slot,
        bus,
        events,
        account,
        peer: peer_of(seed),
        clock,
    };
    online(&f).await;
    (f, release)
}

/// The ticket `f`'s network shows: its endpoint at its home relay.
async fn ticket(f: &Fixture) -> String {
    let NetworkReply::Info(info) = f
        .slot
        .network()
        .unwrap()
        .execute(NetworkOp::Info)
        .await
        .unwrap()
    else {
        panic!()
    };
    info.ticket.unwrap()
}

fn transport(seed: u8) -> [u8; 32] {
    derive_device(Secret32::from([seed; 32]))
        .unwrap()
        .transport_public_key()
}

/// The relays `f` stored, by transport key.
async fn stored(f: &Fixture) -> Vec<([u8; 32], String)> {
    f.account
        .storage_test_fixture()
        .device_relays()
        .await
        .unwrap()
}

/// How many device relays `f` wrote since its core started.
fn relay_writes(f: &Fixture) -> u64 {
    f.account
        .storage_test_fixture()
        .message_timing()
        .get("RelaySeen")
        .map_or(0, |timing| timing[0])
}

/// How many times `f` read its stored relays since its core started.
fn relay_reads(f: &Fixture) -> u64 {
    f.account
        .storage_test_fixture()
        .message_timing()
        .get("Relays")
        .map_or(0, |timing| timing[0])
}

/// `f`'s account is open: no lifecycle failed and it is not locked.
async fn open(f: &Fixture) -> bool {
    let view = f.account.snapshot().await.unwrap();
    f.account.lifecycle_status() == 0
        && view.phase != chat_core::account::AccountPhase::Locked
        && view.lock_error.is_none()
}

/// A1 and B1, both on `relay`. A has B as a contact from B's invite, whose introduction A1 holds,
/// so B never has A and nothing on B1 dials A1. A1 has a session with B1 that it dialed through
/// the relay the invite named.
async fn reached(relay: &iroh::RelayUrl) -> (Fixture, Fixture, Arc<Backend>) {
    let (ra, rb) = (record(A, &[A1], 0), record(B, &[B1], 0));
    let net = backend(&[(A, ra.clone()), (B, rb.clone())]);
    let a1 = Fixture::on_relay(A, A1, &ra, net.clone(), relay).await;
    let b1 = Fixture::on_relay(B, B1, &rb, net.clone(), relay).await;
    a1.account.intro_test_hold(true).await.unwrap();
    befriend(&a1, &b1).await;
    a1.account.connect_account(b1.peer).await.unwrap();
    (a1, b1, net)
}

/// After a restart A1 has no route to B1, no invite naming its relay, and no address lookup. The
/// relay it stored for B1 when it last reached it finds B1 at once. What it stored is the URL an
/// invite would carry, a host name and no IP, written once: the dial after the restart reached B1
/// on the same relay and wrote nothing.
#[tokio::test]
async fn after_a_restart_a_contact_device_is_dialed_through_its_stored_relay() {
    let relay = local_relay().await;
    let (a1, b1, net) = reached(&relay.url).await;
    let expected = vec![(transport(B1), relay.url.to_string())];
    settle!([&a1, &b1], stored(&a1).await == expected);
    assert!(relay.url.host_str().unwrap().parse::<std::net::IpAddr>().is_err());
    assert_eq!(relay_writes(&a1), 1);

    let (a1, _) = start_on(A, stop(a1), net.clone(), &relay.url, None).await;
    tokio::time::timeout(Duration::from_secs(10), a1.account.connect_account(b1.peer))
        .await
        .expect("the dial waited for an address lookup")
        .expect("B1 was not reached through its stored relay");
    assert_eq!(stored(&a1).await, expected);
    assert_eq!(relay_writes(&a1), 0);
}

/// The control of the test above: the same restart with the stored row deleted first. With no
/// stored relay, no invite and no address lookup, A1 has no way to B1, and its dial does not reach
/// it in the same wait.
#[tokio::test]
async fn after_a_restart_without_a_stored_relay_a_contact_device_is_not_reached() {
    let relay = local_relay().await;
    let (a1, b1, net) = reached(&relay.url).await;
    settle!([&a1, &b1], !stored(&a1).await.is_empty());
    a1.account.storage_test_fixture().drop_device_relays().await.unwrap();

    let (a1, _) = start_on(A, stop(a1), net.clone(), &relay.url, None).await;
    assert_eq!(stored(&a1).await, vec![]);
    let dial =
        tokio::time::timeout(Duration::from_secs(10), a1.account.connect_account(b1.peer)).await;
    assert!(!matches!(dial, Ok(Ok(_))), "B1 was reached with no stored relay");
}

/// B1 moved to another relay while A1 was off; the one A1 stored for it still runs, without B1.
/// A1's dial goes there first, does not reach B1, and is not refused for it: once the address
/// lookup answers with B1's new relay, the dial reaches B1 through that one, and A1 stores it in
/// place of the old one with one write. The stale relay sees the dial: it admits A1, by its
/// endpoint id, only once A1 dials, and drops what A1 sends it for B1.
#[tokio::test]
async fn a_stale_stored_relay_leaves_the_dial_to_the_address_lookup() {
    let ((old, old_admitted), (new, _)) = local_relays().await;
    let (a1, b1, net) = reached(&old.url).await;
    settle!([&a1, &b1], stored(&a1).await == vec![(transport(B1), old.url.to_string())]);
    let a_dir = stop(a1);
    let (b1, _) = start_on(B, stop(b1), net.clone(), &new.url, None).await;
    let b_ticket = ticket(&b1).await;
    old_admitted.clear();
    let dropped_before = dropped(&old);
    let (a1, release) = start_on(A, a_dir, net.clone(), &new.url, Some(&b_ticket)).await;
    assert_eq!(old_admitted.ids(), vec![], "A1 went to the stale relay before it dialed");

    let account = a1.account.clone();
    let peer = b1.peer;
    let connect = tokio::spawn(async move { account.connect_account(peer).await });
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert!(!connect.is_finished(), "the dial ended before the address lookup answered");
    // The stale relay admitted A1, by the endpoint id its handshake proves, and dropped what A1
    // sent it for B1, which is not on it.
    assert_eq!(old_admitted.ids(), vec![endpoint(A1)]);
    assert!(dropped(&old) > dropped_before, "the stale relay got nothing for B1");
    release.unwrap().send(true).unwrap();
    tokio::time::timeout(Duration::from_secs(10), connect)
        .await
        .expect("the dial did not end once the lookup answered")
        .unwrap()
        .expect("the stale relay made the dial fail");
    settle!([&a1, &b1], stored(&a1).await == vec![(transport(B1), new.url.to_string())]);
    assert_eq!(relay_writes(&a1), 1);
}

/// A1 and B1 are homed on two relays. A1 dials B1 through B1's relay, named by B's invite, and
/// stores that relay for B1, not its own. After a restart, with the address lookup held, A1's
/// dial reaches B1 through the relay it stored: that relay admits A1 only once A1 dials.
#[tokio::test]
async fn a_device_stores_the_relay_of_the_device_it_dialed_not_its_own() {
    let ((mine, _), (theirs, theirs_admitted)) = local_relays().await;
    let (ra, rb) = (record(A, &[A1], 0), record(B, &[B1], 0));
    let net = backend(&[(A, ra.clone()), (B, rb.clone())]);
    let a1 = Fixture::on_relay(A, A1, &ra, net.clone(), &mine.url).await;
    let b1 = Fixture::on_relay(B, B1, &rb, net.clone(), &theirs.url).await;
    a1.account.intro_test_hold(true).await.unwrap();
    befriend(&a1, &b1).await;
    a1.account.connect_account(b1.peer).await.unwrap();
    settle!([&a1, &b1], !stored(&a1).await.is_empty());
    assert_eq!(stored(&a1).await, vec![(transport(B1), theirs.url.to_string())]);

    let b_ticket = ticket(&b1).await;
    let a_dir = stop(a1);
    theirs_admitted.clear();
    let (a1, _held) = start_on(A, a_dir, net.clone(), &mine.url, Some(&b_ticket)).await;
    assert_eq!(theirs_admitted.ids(), vec![]);
    tokio::time::timeout(Duration::from_secs(10), a1.account.connect_account(b1.peer))
        .await
        .expect("the dial waited for the address lookup")
        .expect("B1 was not reached through its stored relay");
    assert_eq!(relay_writes(&a1), 0);
    // B1's relay, the one stored, is the one A1's dial went to.
    assert_eq!(theirs_admitted.ids(), vec![endpoint(A1)]);
}

/// Deleting a contact deletes the relays stored for its devices with it, and they stay deleted
/// after a restart.
#[tokio::test]
async fn deleting_a_contact_deletes_its_stored_relays() {
    let relay = local_relay().await;
    let (a1, b1, net) = reached(&relay.url).await;
    settle!([&a1, &b1], !stored(&a1).await.is_empty());
    a1.account.delete_contact(b1.peer).await.unwrap();
    assert_eq!(stored(&a1).await, vec![]);
    let (a1, _) = start_on(A, stop(a1), net.clone(), &relay.url, None).await;
    assert_eq!(stored(&a1).await, vec![]);
}

/// The stored relays are a cache: nothing else is kept in them, and the next session this device
/// dials writes a lost row again. A write of one that fails leaves the account open, and its
/// session with B1 up.
#[tokio::test]
async fn a_failed_relay_write_leaves_the_account_open() {
    let relay = local_relay().await;
    let (ra, rb) = (record(A, &[A1], 0), record(B, &[B1], 0));
    let net = backend(&[(A, ra.clone()), (B, rb.clone())]);
    let a1 = Fixture::on_relay(A, A1, &ra, net.clone(), &relay.url).await;
    let b1 = Fixture::on_relay(B, B1, &rb, net.clone(), &relay.url).await;
    a1.account.intro_test_hold(true).await.unwrap();
    befriend(&a1, &b1).await;
    let storage = a1.account.storage_test_fixture();
    storage.device_relay_write_fault(true).await.unwrap();
    a1.account.connect_account(b1.peer).await.unwrap();
    settle!([&a1, &b1], relay_writes(&a1) == 1);
    storage.device_relay_write_fault(false).await.unwrap();
    // The failed write's reply reaches the account a moment after the write is counted.
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert_eq!(stored(&a1).await, vec![]);
    assert!(open(&a1).await, "a failed relay write locked the account");
    a1.account.connect_account(b1.peer).await.unwrap();
}

/// A read of the stored relays that fails, after a resume, leaves the account open: the dials go
/// on without them, as they did before any was stored.
#[tokio::test]
async fn a_failed_relay_read_leaves_the_account_open() {
    let relay = local_relay().await;
    let (a1, b1, _net) = reached(&relay.url).await;
    settle!([&a1, &b1], !stored(&a1).await.is_empty());
    let storage = a1.account.storage_test_fixture();
    storage.device_relay_read_fault(true).await.unwrap();
    let reads = relay_reads(&a1);
    a1.account.request_suspend();
    lifecycle_idle_handle(&a1.account).await;
    a1.account.request_resume();
    lifecycle_idle_handle(&a1.account).await;
    settle!([&a1, &b1], relay_reads(&a1) == reads + 1);
    storage.device_relay_read_fault(false).await.unwrap();
    // The failed read's reply reaches the account a moment after the read is counted.
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert!(open(&a1).await, "a failed relay read locked the account");
}

/// A1 dials C1, a device of an account that is no contact, as it dials B1, a contact's. Only
/// B1's relay is stored.
#[tokio::test]
async fn an_account_this_device_does_not_keep_gets_no_stored_relay() {
    let relay = local_relay().await;
    let (ra, rb, rc) = (record(A, &[A1], 0), record(B, &[B1], 0), record(C, &[C1], 0));
    let net = backend(&[(A, ra.clone()), (B, rb.clone()), (C, rc.clone())]);
    let a1 = Fixture::on_relay(A, A1, &ra, net.clone(), &relay.url).await;
    let b1 = Fixture::on_relay(B, B1, &rb, net.clone(), &relay.url).await;
    let c1 = Fixture::on_relay(C, C1, &rc, net.clone(), &relay.url).await;
    a1.account.intro_test_hold(true).await.unwrap();
    a1.route(&c1).await;
    a1.account.connect_account(c1.peer).await.unwrap();
    befriend(&a1, &b1).await;
    a1.account.connect_account(b1.peer).await.unwrap();
    settle!([&a1, &b1, &c1], !stored(&a1).await.is_empty());
    assert_eq!(stored(&a1).await, vec![(transport(B1), relay.url.to_string())]);
}
