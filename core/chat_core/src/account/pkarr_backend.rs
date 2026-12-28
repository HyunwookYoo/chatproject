use std::{
    collections::HashSet,
    future::Future,
    io::Write,
    pin::Pin,
    sync::{Arc, Mutex, MutexGuard, PoisonError},
};

use pkarr::{
    Client, ClientBuilder, PublicKey, ResolvePolicy, SignedPacket,
    errors::{PublishError, ResolveError},
};

use super::{PeerId, clock::Clock, diagnostics::emit, record::check_packet_size};
use crate::{CoreError, ErrorCode};

/// A publish acknowledged by fewer nodes is not findable by a lookup of the closest nodes.
pub const MIN_STORED_NODES: u32 = 5;
/// The shortest time between two client builds; one bootstrap took 2.4 s on the device.
pub const RENEW_MIN_INTERVAL_MS: u64 = 30_000;

pub type RecordFuture<'a, T> = Pin<Box<dyn Future<Output = Result<T, CoreError>> + Send + 'a>>;

#[derive(Debug, Clone)]
pub enum Lookup {
    Found(SignedPacket),
    /// Best-effort completed lookup, never proof of global absence.
    CompletedAbsent,
}

pub trait RecordBackend: Send + Sync {
    fn lookup(&self, peer: PeerId) -> RecordFuture<'_, Lookup>;
    fn publish<'a>(&'a self, packet: &'a SignedPacket) -> RecordFuture<'a, ()>;
}

type Build = Box<dyn Fn() -> Result<Client, CoreError> + Send + Sync>;

/// A DHT-only pkarr client that counts a publish only when enough nodes stored it, and
/// replaces a client whose last call failed (a small routing table never repairs itself).
pub struct PkarrBackend {
    build: Build,
    clock: Arc<dyn Clock>,
    state: Mutex<DhtState>,
    /// Held through a publish: mainline refuses a second put of a key while one is out
    /// (`ConflictRisk`), and pkarr reports that as `NotMostRecent`, a conflict no node answered.
    publishing: tokio::sync::Mutex<()>,
}

struct DhtState {
    client: Client,
    /// The last call on `client` that ended (or was dropped) ended well.
    healthy: bool,
    built_at_ms: u64,
    /// Which client a call used; a call on a replaced client does not set `healthy`.
    builds: u32,
    /// Signatures of packets published on fewer than `MIN_STORED_NODES`. Finding one again is
    /// not an observation.
    weak: HashSet<[u8; 64]>,
}

impl PkarrBackend {
    /// Starts a DHT-only client. Construction may open a UDP socket.
    pub fn new(clock: Arc<dyn Clock>) -> Result<Self, CoreError> {
        Self::build_with(
            Box::new(|| dht_client(Client::builder().no_relays().cache_size(0))),
            clock,
        )
    }

    /// Every build reads `bootstrap` again, so a test can move the device to another network.
    #[cfg(any(test, all(feature = "test-hooks", debug_assertions)))]
    pub fn with_bootstrap(
        bootstrap: Arc<Mutex<Vec<String>>>,
        clock: Arc<dyn Clock>,
    ) -> Result<Self, CoreError> {
        Self::build_with(
            Box::new(move || {
                let nodes = bootstrap
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .iter()
                    .filter_map(|node| node.parse().ok())
                    .collect();
                dht_client(
                    Client::builder()
                        .no_default_network()
                        .cache_size(0)
                        .dht(|config| {
                            config.bootstrap = Some(nodes);
                            config.bind_address = Some(std::net::Ipv4Addr::LOCALHOST);
                            config.port = Some(0);
                            config
                        }),
                )
            }),
            clock,
        )
    }

    fn build_with(build: Build, clock: Arc<dyn Clock>) -> Result<Self, CoreError> {
        let state = DhtState {
            client: build()?,
            healthy: false,
            built_at_ms: clock.monotonic_ms(),
            builds: 1,
            weak: HashSet::new(),
        };
        Ok(Self {
            build,
            clock,
            state: Mutex::new(state),
            publishing: tokio::sync::Mutex::new(()),
        })
    }

    /// The packet is now stored strongly elsewhere (a relay accepted it).
    pub(crate) fn forget_weak(&self, packet: &SignedPacket) {
        self.state().weak.remove(&packet.signature().to_bytes());
    }

    #[cfg(test)]
    fn builds(&self) -> u32 {
        self.state().builds
    }

    #[cfg(test)]
    fn healthy(&self) -> bool {
        self.state().healthy
    }

    fn state(&self) -> MutexGuard<'_, DhtState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Replaces an unhealthy client at most once per `RENEW_MIN_INTERVAL_MS`. Returns the client
    /// and the call that reports its result.
    fn begin(&self) -> (Client, Call<'_>) {
        let mut state = self.state();
        let now = self.clock.monotonic_ms();
        if !state.healthy && now.saturating_sub(state.built_at_ms) >= RENEW_MIN_INTERVAL_MS {
            // A failed build keeps the old client and waits a full interval again.
            state.built_at_ms = now;
            if let Ok(client) = (self.build)() {
                state.client = client;
                state.builds += 1;
                emit(&mut std::io::stderr().lock(), format_args!("account_dht client renewed"));
            }
        }
        let call = Call {
            backend: self,
            build: state.builds,
            healthy: false,
        };
        (state.client.clone(), call)
    }
}

/// One call on one client. It sets `healthy` when it ends, as unhealthy unless `finish` said
/// otherwise, so a call dropped before it ends counts as a failed one.
struct Call<'a> {
    backend: &'a PkarrBackend,
    build: u32,
    healthy: bool,
}

impl Call<'_> {
    fn finish(mut self, healthy: bool) {
        self.healthy = healthy;
    }
}

impl Drop for Call<'_> {
    fn drop(&mut self) {
        let mut state = self.backend.state();
        if state.builds == self.build {
            state.healthy = self.healthy;
        }
    }
}

impl RecordBackend for PkarrBackend {
    fn lookup(&self, peer: PeerId) -> RecordFuture<'_, Lookup> {
        Box::pin(async move {
            let key = PublicKey::try_from(&peer.0)
                .map_err(|_| CoreError::new(ErrorCode::AuthFailed, "invalid account public key"))?;
            let (client, call) = self.begin();
            emit(&mut std::io::stderr().lock(), format_args!("account_dht lookup started"));
            let result =
                match resolve_result(client.resolve(&key, ResolvePolicy::NetworkOnly).await) {
                    Ok(Lookup::Found(packet))
                        if self.state().weak.contains(&packet.signature().to_bytes()) =>
                    {
                        Err(CoreError::new(
                            ErrorCode::RecordUnavailable,
                            "account DHT lookup found a weak publication",
                        ))
                    }
                    result => result,
                };
            call.finish(result.is_ok());
            result
        })
    }

    fn publish<'a>(&'a self, packet: &'a SignedPacket) -> RecordFuture<'a, ()> {
        Box::pin(async move {
            check_packet_size(packet)?;
            let _one = self.publishing.lock().await;
            let (client, call) = self.begin();
            emit(&mut std::io::stderr().lock(), format_args!("account_dht publish started"));
            let stored = client.publish(packet).await;
            log_publish(&stored, &mut std::io::stderr().lock());
            let result = match stored {
                Ok(count) => {
                    let strength = publish_strength(count);
                    let signature = packet.signature().to_bytes();
                    let mut state = self.state();
                    if strength.is_ok() {
                        state.weak.remove(&signature);
                    } else {
                        state.weak.insert(signature);
                    }
                    strength
                }
                Err(error) => Err(publish_error(error)),
            };
            call.finish(result.is_ok());
            result
        })
    }
}

fn dht_client(builder: &mut ClientBuilder) -> Result<Client, CoreError> {
    builder
        .build()
        .map_err(|_| CoreError::new(ErrorCode::RecordUnavailable, "account DHT unavailable"))
}

fn publish_strength(count: pkarr::StoredNodeCount) -> Result<(), CoreError> {
    if count < MIN_STORED_NODES {
        return Err(CoreError::new(
            ErrorCode::RecordUnavailable,
            "account DHT publication reached too few nodes",
        ));
    }
    Ok(())
}

fn resolve_result(result: Result<SignedPacket, ResolveError>) -> Result<Lookup, CoreError> {
    log_lookup(&result, &mut std::io::stderr().lock());
    match result {
        Ok(packet) => Ok(Lookup::Found(packet)),
        Err(ResolveError::NotFound) => Ok(Lookup::CompletedAbsent),
        Err(_) => Err(CoreError::new(
            ErrorCode::RecordUnavailable,
            "account DHT lookup failed",
        )),
    }
}

fn publish_error(error: PublishError) -> CoreError {
    let code = match error {
        PublishError::NotMostRecent => ErrorCode::RecordConflict,
        _ => ErrorCode::RecordUnavailable,
    };
    CoreError::new(code, "account DHT publication failed")
}

fn log_publish(result: &Result<pkarr::StoredNodeCount, PublishError>, output: &mut impl Write) {
    let outcome = match result {
        Ok(count) => {
            let strength = if *count < MIN_STORED_NODES {
                "weak"
            } else {
                "stored"
            };
            emit(
                output,
                format_args!("account_dht publish outcome={strength} stored_nodes={count}"),
            );
            return;
        }
        Err(PublishError::NoDhtNodesQueried) => "no_nodes_queried",
        Err(PublishError::NoResponses) => "no_responses",
        Err(PublishError::UnexpectedResponses) => "unexpected_responses",
        Err(PublishError::NotMostRecent) => "not_most_recent",
        Err(PublishError::Rejected { .. }) => "rejected",
    };
    emit(output, format_args!("account_dht publish outcome={outcome}"));
}

fn log_lookup(result: &Result<SignedPacket, ResolveError>, output: &mut impl Write) {
    let outcome = match result {
        Ok(_) => "found",
        Err(ResolveError::NotFound) => "not_found",
        Err(ResolveError::NoDhtNodesQueried) => "no_nodes_queried",
        Err(ResolveError::NoResponses) => "no_responses",
        Err(ResolveError::NoUsableResponses) => "no_usable_responses",
        Err(ResolveError::UnexpectedResponses) => "unexpected_responses",
        Err(ResolveError::InvalidSignedPacket { .. }) => "invalid_signed_packet",
    };
    emit(output, format_args!("account_dht lookup outcome={outcome}"));
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::account::{clock::FakeClock, diagnostics};
    use pkarr::errors::{PublishError, ResolveError};

    /// `line` reached the `log` facade at `info` under the diagnostics target.
    fn assert_logged(line: &str) {
        let logged = diagnostics::logged();
        assert!(
            logged.contains(&(log::Level::Info, "chat_account".to_owned(), line.to_owned())),
            "{line} not in {logged:?}"
        );
    }

    #[test]
    fn backend_diagnostics_preserve_store_count_and_redact_publish_errors() {
        diagnostics::logged();
        for (count, outcome) in [
            (0, "weak"),
            (1, "weak"),
            (4, "weak"),
            (5, "stored"),
            (20, "stored"),
        ] {
            let mut output = Vec::new();
            log_publish(&Ok(count), &mut output);
            assert_eq!(
                String::from_utf8(output).unwrap(),
                format!("account_dht publish outcome={outcome} stored_nodes={count}\n")
            );
            assert_logged(&format!(
                "account_dht publish outcome={outcome} stored_nodes={count}"
            ));
        }
        for (error, expected) in [
            (PublishError::NoDhtNodesQueried, "no_nodes_queried"),
            (PublishError::NoResponses, "no_responses"),
            (PublishError::UnexpectedResponses, "unexpected_responses"),
            (PublishError::NotMostRecent, "not_most_recent"),
            (
                PublishError::Rejected {
                    code: 7634521,
                    description: "private-rejection-marker".into(),
                },
                "rejected",
            ),
        ] {
            let mut output = Vec::new();
            log_publish(&Err(error), &mut output);
            assert_eq!(
                String::from_utf8(output).unwrap(),
                format!("account_dht publish outcome={expected}\n")
            );
            assert_logged(&format!("account_dht publish outcome={expected}"));
        }
    }

    #[test]
    fn backend_diagnostics_redact_lookup_packets_and_error_payloads() {
        diagnostics::logged();
        let packet = SignedPacket::builder()
            .txt(
                "_account".try_into().unwrap(),
                "private-packet-marker".try_into().unwrap(),
                30,
            )
            .sign(&pkarr::Keypair::from_secret_key(&[7; 32]))
            .unwrap();
        let mut output = Vec::new();
        log_lookup(&Ok(packet), &mut output);
        assert_eq!(
            String::from_utf8(output).unwrap(),
            "account_dht lookup outcome=found\n"
        );
        assert_logged("account_dht lookup outcome=found");
        for (error, expected) in [
            (ResolveError::NotFound, "not_found"),
            (ResolveError::NoDhtNodesQueried, "no_nodes_queried"),
            (ResolveError::NoResponses, "no_responses"),
            (ResolveError::NoUsableResponses, "no_usable_responses"),
            (ResolveError::UnexpectedResponses, "unexpected_responses"),
            (
                ResolveError::InvalidSignedPacket { seq: 7634521 },
                "invalid_signed_packet",
            ),
        ] {
            let mut output = Vec::new();
            log_lookup(&Err(error), &mut output);
            assert_eq!(
                String::from_utf8(output).unwrap(),
                format!("account_dht lookup outcome={expected}\n")
            );
            assert_logged(&format!("account_dht lookup outcome={expected}"));
        }
    }

    #[test]
    fn backend_diagnostics_ignore_output_failure() {
        struct Closed;
        impl Write for Closed {
            fn write(&mut self, _: &[u8]) -> std::io::Result<usize> {
                Err(std::io::ErrorKind::BrokenPipe.into())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        log_publish(&Ok(1), &mut Closed);
        log_publish(&Err(PublishError::NoResponses), &mut Closed);
        log_lookup(&Err(ResolveError::NoResponses), &mut Closed);
    }

    struct FakeBackend(std::sync::Mutex<Option<Result<SignedPacket, ResolveError>>>);

    impl RecordBackend for FakeBackend {
        fn lookup(&self, _peer: PeerId) -> RecordFuture<'_, Lookup> {
            let result = self.0.lock().unwrap().take().unwrap();
            Box::pin(async move { resolve_result(result) })
        }
        fn publish<'a>(&'a self, _packet: &'a SignedPacket) -> RecordFuture<'a, ()> {
            Box::pin(async {
                Err(CoreError::new(
                    ErrorCode::RecordUnavailable,
                    "fixture publication unavailable",
                ))
            })
        }
    }

    async fn inject(result: Result<SignedPacket, ResolveError>) -> Result<Lookup, CoreError> {
        let backend: Box<dyn RecordBackend> =
            Box::new(FakeBackend(std::sync::Mutex::new(Some(result))));
        backend.lookup(PeerId([0; 32])).await
    }

    #[tokio::test]
    async fn only_not_found_means_completed_absent() {
        assert!(matches!(
            inject(Err(ResolveError::NotFound)).await,
            Ok(Lookup::CompletedAbsent)
        ));
        for error in [
            ResolveError::NoDhtNodesQueried,
            ResolveError::NoResponses,
            ResolveError::NoUsableResponses,
            ResolveError::InvalidSignedPacket { seq: 1 },
            ResolveError::UnexpectedResponses,
        ] {
            assert_eq!(
                inject(Err(error)).await.unwrap_err().code,
                ErrorCode::RecordUnavailable
            );
        }
        let packet = SignedPacket::builder()
            .sign(&pkarr::Keypair::from_secret_key(&[7; 32]))
            .unwrap();
        let expected = packet.as_bytes().clone();
        let Lookup::Found(found) = inject(Ok(packet)).await.unwrap() else {
            panic!("found record lost");
        };
        assert_eq!(found.as_bytes(), &expected);
    }

    #[test]
    fn publish_failures_are_never_success() {
        assert_eq!(
            publish_error(PublishError::NotMostRecent).code,
            ErrorCode::RecordConflict
        );
        for error in [
            PublishError::NoDhtNodesQueried,
            PublishError::NoResponses,
            PublishError::UnexpectedResponses,
            PublishError::Rejected {
                code: 1,
                description: "fixture".into(),
            },
        ] {
            assert_eq!(publish_error(error).code, ErrorCode::RecordUnavailable);
        }
    }

    #[tokio::test]
    async fn network_only_never_falls_back_to_fresh_or_expired_cache() {
        use pkarr::{Cache, Timestamp};
        let kp = pkarr::Keypair::from_secret_key(&[7; 32]);
        for last_seen in [Timestamp::now(), Timestamp::from(0)] {
            let mut packet = SignedPacket::builder()
                .txt(
                    "_account".try_into().unwrap(),
                    "cached".try_into().unwrap(),
                    86400,
                )
                .timestamp(Timestamp::from(900))
                .sign(&kp)
                .unwrap();
            packet.set_last_seen(&last_seen);
            let cache = std::sync::Arc::new(pkarr::InMemoryCache::new(
                std::num::NonZeroUsize::new(10).unwrap(),
            ));
            cache.put(&pkarr::CacheKey::from(&kp.public_key()), &packet);
            let client = Client::builder()
                .no_default_network()
                .dht(|config| {
                    config.bootstrap = Some(vec![]);
                    config.bind_address = Some(std::net::Ipv4Addr::LOCALHOST);
                    config.port = Some(0);
                    config
                })
                .cache(cache)
                .build()
                .unwrap();
            let backend =
                PkarrBackend::build_with(Box::new(move || Ok(client.clone())), fake_clock())
                    .unwrap();
            let result = tokio::time::timeout(
                std::time::Duration::from_secs(5),
                backend.lookup(PeerId(kp.public_key().to_bytes())),
            )
            .await
            .unwrap();
            assert_eq!(result.unwrap_err().code, ErrorCode::RecordUnavailable);
        }
    }

    fn fake_clock() -> Arc<FakeClock> {
        Arc::new(FakeClock::new(1_700_000_000, 0))
    }

    fn packet(seed: u8) -> SignedPacket {
        SignedPacket::builder()
            .txt(
                "_account".try_into().unwrap(),
                "first-publish".try_into().unwrap(),
                30,
            )
            .sign(&pkarr::Keypair::from_secret_key(&[seed; 32]))
            .unwrap()
    }

    fn owner(packet: &SignedPacket) -> PeerId {
        PeerId(packet.public_key().to_bytes())
    }

    /// A bound socket that never answers: the router net that gave `responders=0` on the device.
    fn silent() -> (std::net::UdpSocket, Vec<String>) {
        let socket = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        let address = socket.local_addr().unwrap().to_string();
        (socket, vec![address])
    }

    /// A testnet whose nodes never sit idle. mainline reads its socket with a 50 ms timeout
    /// (`rpc/socket.rs` `READ_TIMEOUT`), and on Windows a datagram that reaches a socket as that
    /// timeout fires is lost, so a loaded runner loses requests sent to idle nodes. A datagram
    /// every 10 ms keeps each node's read from timing out. mainline drops it as invalid bencode.
    pub(crate) struct Net {
        net: mainline::Testnet,
        stop: Arc<std::sync::atomic::AtomicBool>,
        nudger: Option<std::thread::JoinHandle<()>>,
    }

    impl std::ops::Deref for Net {
        type Target = mainline::Testnet;

        fn deref(&self) -> &mainline::Testnet {
            &self.net
        }
    }

    impl Drop for Net {
        fn drop(&mut self) {
            self.stop.store(true, std::sync::atomic::Ordering::Relaxed);
            if let Some(nudger) = self.nudger.take() {
                let _ = nudger.join();
            }
        }
    }

    pub(crate) fn awake(nodes: usize) -> Net {
        let net = mainline::Testnet::builder(nodes).build().unwrap();
        let addresses: Vec<std::net::SocketAddr> =
            net.bootstrap.iter().map(|a| a.parse().unwrap()).collect();
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let nudger = std::thread::spawn({
            let stop = stop.clone();
            move || {
                let socket = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
                while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                    for address in &addresses {
                        let _ = socket.send_to(b"x", address);
                    }
                    std::thread::sleep(std::time::Duration::from_millis(10));
                }
            }
        });
        Net {
            net,
            stop,
            nudger: Some(nudger),
        }
    }

    /// The most nodes a publish can reach and still be weak.
    pub(crate) fn tiny() -> Net {
        awake(MIN_STORED_NODES as usize - 1)
    }

    pub(crate) const WEAK_PUBLISHED: &str = "account DHT publication reached too few nodes";
    pub(crate) const WEAK_FOUND: &str = "account DHT lookup found a weak publication";

    fn healthy_net() -> Net {
        awake(30)
    }

    fn on(bootstrap: &[String]) -> (PkarrBackend, Arc<Mutex<Vec<String>>>, Arc<FakeClock>) {
        let list = Arc::new(Mutex::new(bootstrap.to_vec()));
        let clock = fake_clock();
        let backend = PkarrBackend::with_bootstrap(list.clone(), clock.clone()).unwrap();
        (backend, list, clock)
    }

    async fn within<T>(call: impl Future<Output = T>) -> T {
        tokio::time::timeout(std::time::Duration::from_secs(30), call)
            .await
            .expect("DHT call did not end")
    }

    #[test]
    fn stored_count_below_five_is_unavailable() {
        for n in [0, 1, 4] {
            assert_eq!(
                publish_strength(n).unwrap_err().code,
                ErrorCode::RecordUnavailable
            );
        }
        for n in [5, 20] {
            assert!(publish_strength(n).is_ok());
        }
    }

    #[tokio::test]
    async fn tiny_testnet_publish_is_weak_and_its_packet_is_not_found() {
        let net = tiny();
        let (backend, _, _) = on(&net.bootstrap);
        let packet = packet(11);
        let published = within(backend.publish(&packet)).await;
        assert_eq!(published.unwrap_err().detail, WEAK_PUBLISHED);
        let found = within(backend.lookup(owner(&packet))).await;
        assert_eq!(found.unwrap_err().detail, WEAK_FOUND);
        assert!(!backend.healthy());
        // The nodes do hold it: once forgotten (a relay accepted it), the same answer is Found.
        backend.forget_weak(&packet);
        let Lookup::Found(found) = within(backend.lookup(owner(&packet))).await.unwrap() else {
            panic!("the forgotten packet was not found");
        };
        assert_eq!(found.as_bytes(), packet.as_bytes());
    }

    #[tokio::test]
    async fn healthy_testnet_publish_is_strong_and_found() {
        let net = healthy_net();
        let (backend, _, _) = on(&net.bootstrap);
        assert!(!backend.healthy(), "an untried client is not healthy");
        let packet = packet(12);
        within(backend.publish(&packet)).await.unwrap();
        let Lookup::Found(found) = within(backend.lookup(owner(&packet))).await.unwrap() else {
            panic!("strong publish not found");
        };
        assert_eq!(found.as_bytes(), packet.as_bytes());
        assert!(backend.healthy());
        assert_eq!(backend.builds(), 1);
    }

    const RENEW_CHILD: &str = "CHAT_CORE_PKARR_RENEW_CHILD";

    #[test]
    fn unhealthy_call_renews_client_once_per_interval() {
        if std::env::var_os(RENEW_CHILD).is_some() {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap()
                .block_on(async {
                    let (_socket, bootstrap) = silent();
                    let (backend, _, clock) = on(&bootstrap);
                    let peer = owner(&packet(13));
                    let lookup = within(backend.lookup(peer)).await;
                    assert_eq!(lookup.unwrap_err().code, ErrorCode::RecordUnavailable);
                    assert_eq!(backend.builds(), 1, "the first client is 0 s old");
                    clock.advance_monotonic_ms(RENEW_MIN_INTERVAL_MS);
                    assert!(within(backend.lookup(peer)).await.is_err());
                    assert_eq!(backend.builds(), 2);
                    assert!(within(backend.lookup(peer)).await.is_err());
                    assert_eq!(backend.builds(), 2, "renewed 0 s ago");
                    clock.advance_monotonic_ms(RENEW_MIN_INTERVAL_MS);
                    assert!(within(backend.lookup(peer)).await.is_err());
                    assert_eq!(backend.builds(), 3);
                });
            return;
        }
        let output = crate::account::storage::ownership::child::output(
            std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "account::pkarr_backend::tests::unhealthy_call_renews_client_once_per_interval",
                    "--nocapture",
                ])
                .env(RENEW_CHILD, "1"),
        );
        let stderr = String::from_utf8_lossy(&output.stderr).replace("\r\n", "\n");
        assert!(output.status.success(), "child failed: {stderr}");
        assert_eq!(
            stderr
                .lines()
                .filter(|line| *line == "account_dht client renewed")
                .count(),
            2,
            "{stderr}"
        );
    }

    #[tokio::test]
    async fn a_dropped_call_counts_as_unhealthy() {
        let net = healthy_net();
        let (backend, list, clock) = on(&net.bootstrap);
        let peer = owner(&packet(14));
        assert!(matches!(
            within(backend.lookup(peer)).await,
            Ok(Lookup::CompletedAbsent)
        ));
        assert!(backend.healthy());
        let (_socket, dead) = silent();
        *list.lock().unwrap() = dead;
        let mut call = backend.lookup(peer);
        let pending =
            std::future::poll_fn(|cx| std::task::Poll::Ready(call.as_mut().poll(cx).is_pending()))
                .await;
        assert!(pending);
        drop(call);
        assert!(!backend.healthy());
        clock.advance_monotonic_ms(RENEW_MIN_INTERVAL_MS);
        assert!(within(backend.lookup(peer)).await.is_err());
        assert_eq!(backend.builds(), 2);
    }

    #[tokio::test]
    async fn overlapping_calls_keep_a_healthy_client() {
        let net = healthy_net();
        let (backend, _, clock) = on(&net.bootstrap);
        let peer = owner(&packet(16));
        assert!(within(backend.lookup(peer)).await.is_ok());
        assert!(backend.healthy());
        clock.advance_monotonic_ms(RENEW_MIN_INTERVAL_MS);
        let mut first = backend.lookup(peer);
        let pending =
            std::future::poll_fn(|cx| std::task::Poll::Ready(first.as_mut().poll(cx).is_pending()))
                .await;
        assert!(pending);
        assert!(backend.healthy(), "a running call is not a failed one");
        assert!(within(backend.lookup(peer)).await.is_ok());
        assert!(backend.healthy());
        assert_eq!(backend.builds(), 1, "a healthy client is never replaced");
        assert!(within(first).await.is_ok());
        assert!(backend.healthy());
        assert_eq!(backend.builds(), 1);
    }

    fn packet_at(seed: u8, seq: u64) -> SignedPacket {
        SignedPacket::builder()
            .txt(
                "_account".try_into().unwrap(),
                format!("seq-{seq}").as_str().try_into().unwrap(),
                30,
            )
            .timestamp(pkarr::Timestamp::from(seq))
            .sign(&pkarr::Keypair::from_secret_key(&[seed; 32]))
            .unwrap()
    }

    /// The keep-alive put of my record: the same signed packet again is stored again, and an
    /// older one after a newer is the network's `RecordConflict` (mainline `rpc/server.rs`
    /// 345-358, `rpc/put_query.rs` 120-129).
    #[tokio::test]
    async fn the_same_packet_again_is_stored_and_an_older_one_is_a_conflict() {
        let net = healthy_net();
        let (backend, _, _) = on(&net.bootstrap);
        let old = packet_at(17, 1_000);
        within(backend.publish(&old)).await.unwrap();
        within(backend.publish(&old)).await.unwrap();
        within(backend.publish(&packet_at(17, 2_000))).await.unwrap();
        assert_eq!(
            within(backend.publish(&old)).await.unwrap_err().code,
            ErrorCode::RecordConflict
        );
    }

    /// mainline refuses a second put of one key while one is out (`rpc.rs` 288-311,
    /// `ConflictRisk`), and pkarr reports that as `NotMostRecent`: a publish that overlaps
    /// another must wait for it, not come back as a conflict the network never answered.
    #[tokio::test]
    async fn overlapping_publishes_of_one_key_both_store() {
        let net = healthy_net();
        let (backend, _, _) = on(&net.bootstrap);
        let (older, newer) = (packet_at(18, 1_000), packet_at(18, 2_000));
        let mut first = backend.publish(&older);
        let pending =
            std::future::poll_fn(|cx| std::task::Poll::Ready(first.as_mut().poll(cx).is_pending()))
                .await;
        assert!(pending);
        let (first, second) = tokio::join!(within(first), within(backend.publish(&newer)));
        first.unwrap();
        second.unwrap();
        let Lookup::Found(found) = within(backend.lookup(owner(&newer))).await.unwrap() else {
            panic!("the newer packet was not found");
        };
        assert_eq!(found.as_bytes(), newer.as_bytes());
    }

    #[tokio::test]
    async fn strong_publish_clears_weak_memory() {
        let small = tiny();
        let (backend, list, clock) = on(&small.bootstrap);
        let packet = packet(15);
        assert_eq!(
            within(backend.publish(&packet)).await.unwrap_err().detail,
            WEAK_PUBLISHED
        );
        let net = healthy_net();
        *list.lock().unwrap() = net.bootstrap.clone();
        clock.advance_monotonic_ms(RENEW_MIN_INTERVAL_MS);
        within(backend.publish(&packet)).await.unwrap();
        assert_eq!(backend.builds(), 2);
        let Lookup::Found(found) = within(backend.lookup(owner(&packet))).await.unwrap() else {
            panic!("strong publish not found");
        };
        assert_eq!(found.as_bytes(), packet.as_bytes());
    }
}
