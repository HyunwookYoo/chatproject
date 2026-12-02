//! The production record backend (first-publish spec 4.1 C, U2): the DHT, and the record relay
//! only while the DHT is unhealthy.
use std::sync::Arc;

use pkarr::SignedPacket;

#[cfg(feature = "push-http")]
use super::relay_backend::RelayBackend;
use super::{Lookup, PeerId, PkarrBackend, RecordBackend, RecordFuture, clock::Clock};
use crate::CoreError;

pub struct RecordRoutes {
    dht: PkarrBackend,
    /// `None`: a build without a queue address or without `push-http` (`chat_nse`).
    relay: Option<Arc<dyn RecordBackend>>,
}

impl RecordRoutes {
    /// The DHT, and this build's relay if it has one.
    pub(crate) fn new(clock: Arc<dyn Clock>) -> Result<Self, CoreError> {
        #[cfg(feature = "push-http")]
        let relay = relay_url()
            .and_then(|url| RelayBackend::new(&url).ok())
            .map(|relay| Arc::new(relay) as Arc<dyn RecordBackend>);
        #[cfg(not(feature = "push-http"))]
        let relay = None;
        Ok(Self {
            dht: PkarrBackend::new(clock)?,
            relay,
        })
    }

    /// `dht` and the relay at `relay_base` (an `http://` base in tests), or none.
    #[cfg(all(feature = "test-hooks", debug_assertions, feature = "push-http"))]
    pub fn for_test(dht: PkarrBackend, relay_base: Option<String>) -> Result<Self, CoreError> {
        let relay = match relay_base {
            Some(base) => Some(Arc::new(RelayBackend::new(&base)?) as Arc<dyn RecordBackend>),
            None => None,
        };
        Ok(Self { dht, relay })
    }

    /// `call` on the DHT, and on the relay too: at once while the DHT is unhealthy, after it
    /// when the DHT call fails. The relay's result is `None` when it was not asked.
    async fn route<'a, T>(
        &'a self,
        call: impl Fn(&'a dyn RecordBackend) -> RecordFuture<'a, T>,
    ) -> (Result<T, CoreError>, Option<Result<T, CoreError>>) {
        let Some(relay) = self.relay.as_deref() else {
            return (call(&self.dht).await, None);
        };
        if !self.dht.healthy() {
            let (dht, relayed) = tokio::join!(call(&self.dht), call(relay));
            return (dht, Some(relayed));
        }
        let dht = call(&self.dht).await;
        if dht.is_ok() {
            return (dht, None);
        }
        (dht, Some(call(relay).await))
    }
}

impl RecordBackend for RecordRoutes {
    fn lookup(&self, peer: PeerId) -> RecordFuture<'_, Lookup> {
        Box::pin(async move {
            match self.route(|backend| backend.lookup(peer)).await {
                (dht, None) => dht,
                (dht, Some(relay)) => either_lookup(dht, relay),
            }
        })
    }

    fn publish<'a>(&'a self, packet: &'a SignedPacket) -> RecordFuture<'a, ()> {
        Box::pin(async move {
            let (dht, relay) = self.route(|backend| backend.publish(packet)).await;
            if let Some(Ok(())) = relay {
                // Stored strongly elsewhere: the DHT finding it again is an observation (A2).
                self.dht.forget_weak(packet);
                return Ok(());
            }
            dht
        })
    }
}

/// `Found` wins, the higher seq when both found; then `CompletedAbsent` when either side
/// completed; else the DHT's error.
fn either_lookup(
    dht: Result<Lookup, CoreError>,
    relay: Result<Lookup, CoreError>,
) -> Result<Lookup, CoreError> {
    match (dht, relay) {
        (Ok(Lookup::Found(a)), Ok(Lookup::Found(b))) => {
            Ok(Lookup::Found(if b.timestamp() > a.timestamp() {
                b
            } else {
                a
            }))
        }
        (Ok(Lookup::Found(packet)), _) | (_, Ok(Lookup::Found(packet))) => {
            Ok(Lookup::Found(packet))
        }
        (Ok(Lookup::CompletedAbsent), _) | (_, Ok(Lookup::CompletedAbsent)) => {
            Ok(Lookup::CompletedAbsent)
        }
        (Err(error), Err(_)) => Err(error),
    }
}

/// This build's relay: its queue server's address with `/pkarr`.
#[cfg(feature = "push-http")]
pub(crate) fn relay_url() -> Option<String> {
    relay_url_of(crate::queue::BUILD_URL)
}

#[cfg(feature = "push-http")]
fn relay_url_of(queue: Option<&str>) -> Option<String> {
    queue.map(|url| format!("{}/pkarr", url.trim_end_matches('/')))
}

#[cfg(test)]
mod tests {
    use std::sync::{
        Mutex,
        atomic::{AtomicUsize, Ordering},
    };
    use std::time::Duration;

    use pkarr::{Keypair, SignedPacket, Timestamp};

    use super::*;
    use crate::ErrorCode;
    use crate::account::clock::FakeClock;

    const SEED: u8 = 21;

    fn packet_at(seed: u8, seq: u64) -> SignedPacket {
        SignedPacket::builder()
            .txt(
                "_account".try_into().unwrap(),
                format!("seq-{seq}").as_str().try_into().unwrap(),
                30,
            )
            .timestamp(Timestamp::from(seq))
            .sign(&Keypair::from_secret_key(&[seed; 32]))
            .unwrap()
    }

    fn owner(packet: &SignedPacket) -> PeerId {
        PeerId(packet.public_key().to_bytes())
    }

    /// A relay that holds `held` (or nothing) and stores what it is sent when `stores`.
    struct FakeRelay {
        held: Option<SignedPacket>,
        stores: bool,
        requests: AtomicUsize,
    }

    impl FakeRelay {
        fn new(held: Option<SignedPacket>, stores: bool) -> Arc<Self> {
            Arc::new(Self {
                held,
                stores,
                requests: AtomicUsize::new(0),
            })
        }

        fn requests(&self) -> usize {
            self.requests.load(Ordering::SeqCst)
        }
    }

    impl RecordBackend for FakeRelay {
        fn lookup(&self, _: PeerId) -> RecordFuture<'_, Lookup> {
            self.requests.fetch_add(1, Ordering::SeqCst);
            let found = match &self.held {
                Some(packet) => Lookup::Found(packet.clone()),
                None => Lookup::CompletedAbsent,
            };
            Box::pin(async move { Ok(found) })
        }
        fn publish<'a>(&'a self, _: &'a SignedPacket) -> RecordFuture<'a, ()> {
            self.requests.fetch_add(1, Ordering::SeqCst);
            Box::pin(async move {
                if self.stores {
                    Ok(())
                } else {
                    Err(CoreError::new(
                        ErrorCode::RecordUnavailable,
                        "fixture relay",
                    ))
                }
            })
        }
    }

    fn dht(bootstrap: &[String]) -> PkarrBackend {
        PkarrBackend::with_bootstrap(
            Arc::new(Mutex::new(bootstrap.to_vec())),
            Arc::new(FakeClock::new(1_700_000_000, 0)),
        )
        .unwrap()
    }

    fn routes(dht: PkarrBackend, relay: &Arc<FakeRelay>) -> RecordRoutes {
        RecordRoutes {
            dht,
            relay: Some(relay.clone()),
        }
    }

    /// A bound socket that never answers.
    fn dead() -> (std::net::UdpSocket, Vec<String>) {
        let socket = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        let address = socket.local_addr().unwrap().to_string();
        (socket, vec![address])
    }

    fn healthy() -> mainline::Testnet {
        mainline::Testnet::builder(30).build().unwrap()
    }

    async fn within<T>(call: impl Future<Output = T>) -> T {
        tokio::time::timeout(Duration::from_secs(30), call)
            .await
            .expect("record call did not end")
    }

    fn found(lookup: Result<Lookup, CoreError>) -> SignedPacket {
        match lookup {
            Ok(Lookup::Found(packet)) => packet,
            other => panic!("not found: {other:?}"),
        }
    }

    #[tokio::test]
    async fn healthy_dht_sends_nothing_to_the_relay() {
        let net = healthy();
        let relay = FakeRelay::new(None, true);
        let routes = routes(dht(&net.bootstrap), &relay);
        let packet = packet_at(SEED, 1_000);
        // Before any DHT call has ended well, both paths run.
        within(routes.publish(&packet)).await.unwrap();
        assert_eq!(relay.requests(), 1);
        for _ in 0..2 {
            assert_eq!(
                found(within(routes.lookup(owner(&packet))).await).as_bytes(),
                packet.as_bytes()
            );
            within(routes.publish(&packet)).await.unwrap();
        }
        assert_eq!(
            relay.requests(),
            1,
            "the relay saw a call after the DHT was healthy"
        );
    }

    #[tokio::test]
    async fn a_failed_call_on_a_healthy_dht_asks_the_relay_after_it() {
        // One node: a lookup completes (healthy), a publish is always weak (a failed call).
        let tiny = mainline::Testnet::builder(1).seeded(false).build().unwrap();
        let relay = FakeRelay::new(None, true);
        let routes = routes(dht(&tiny.bootstrap), &relay);
        let packet = packet_at(SEED + 1, 1_000);
        assert!(matches!(
            within(routes.lookup(owner(&packet))).await,
            Ok(Lookup::CompletedAbsent)
        ));
        assert!(routes.dht.healthy());
        let before = relay.requests();
        within(routes.publish(&packet)).await.unwrap();
        assert_eq!(relay.requests(), before + 1);
    }

    #[tokio::test]
    async fn unhealthy_dht_asks_both_and_found_wins() {
        let (_socket, dead) = dead();
        let held = packet_at(SEED + 2, 1_000);
        let relay = FakeRelay::new(Some(held.clone()), true);
        let dead_dht = routes(dht(&dead), &relay);
        assert_eq!(
            found(within(dead_dht.lookup(owner(&held))).await).as_bytes(),
            held.as_bytes()
        );

        // Both find a packet: the higher seq wins, whichever side has it.
        let net = healthy();
        let older = packet_at(SEED + 3, 1_000);
        let newer = packet_at(SEED + 3, 2_000);
        within(dht(&net.bootstrap).publish(&older)).await.unwrap();
        let relay = FakeRelay::new(Some(newer.clone()), true);
        let both = routes(dht(&net.bootstrap), &relay);
        assert_eq!(
            found(within(both.lookup(owner(&older))).await).as_bytes(),
            newer.as_bytes()
        );
        assert_eq!(relay.requests(), 1);

        let older = packet_at(SEED + 4, 1_000);
        let newer = packet_at(SEED + 4, 2_000);
        within(dht(&net.bootstrap).publish(&newer)).await.unwrap();
        let relay = FakeRelay::new(Some(older), true);
        let both = routes(dht(&net.bootstrap), &relay);
        assert_eq!(
            found(within(both.lookup(owner(&newer))).await).as_bytes(),
            newer.as_bytes()
        );
        assert_eq!(relay.requests(), 1);
    }

    #[tokio::test]
    async fn nothing_found_is_absent_once_either_side_completed() {
        let (_socket, dead) = dead();
        let peer = owner(&packet_at(SEED + 5, 1_000));
        let relay = FakeRelay::new(None, true);
        assert!(matches!(
            within(routes(dht(&dead), &relay).lookup(peer)).await,
            Ok(Lookup::CompletedAbsent)
        ));
        // Neither side completed: unavailable, never absent.
        let no_relay = RecordRoutes {
            dht: dht(&dead),
            relay: None,
        };
        assert_eq!(
            within(no_relay.lookup(peer)).await.unwrap_err().code,
            ErrorCode::RecordUnavailable
        );
    }

    #[tokio::test]
    async fn relay_publish_clears_weak_memory() {
        // The relay refuses: the weak publish fails and its packet found again is no observation.
        let tiny = mainline::Testnet::builder(1).seeded(false).build().unwrap();
        let refused = packet_at(SEED + 6, 1_000);
        let routes_refused = routes(dht(&tiny.bootstrap), &FakeRelay::new(None, false));
        assert_eq!(
            within(routes_refused.publish(&refused))
                .await
                .unwrap_err()
                .code,
            ErrorCode::RecordUnavailable
        );
        assert_eq!(
            within(routes_refused.dht.lookup(owner(&refused)))
                .await
                .unwrap_err()
                .code,
            ErrorCode::RecordUnavailable
        );
        // The relay takes it: the publish succeeds and the DHT's own answer is an observation.
        // Its own node, and a few tries: a loaded runner can miss the one node's reply, but a
        // packet still remembered as weak is never Found.
        let tiny = mainline::Testnet::builder(1).seeded(false).build().unwrap();
        let stored = packet_at(SEED + 7, 1_000);
        let routes_stored = routes(dht(&tiny.bootstrap), &FakeRelay::new(None, true));
        within(routes_stored.publish(&stored)).await.unwrap();
        let mut answer = Err(CoreError::new(ErrorCode::RecordUnavailable, "not asked"));
        for _ in 0..3 {
            answer = within(routes_stored.dht.lookup(owner(&stored))).await;
            if answer.is_ok() {
                break;
            }
        }
        assert_eq!(found(answer).as_bytes(), stored.as_bytes());
    }

    #[test]
    fn relay_url_follows_the_queue_url() {
        assert_eq!(
            relay_url_of(Some("https://q.example/")).as_deref(),
            Some("https://q.example/pkarr")
        );
        assert_eq!(
            relay_url_of(Some("https://q.example")).as_deref(),
            Some("https://q.example/pkarr")
        );
        assert_eq!(relay_url_of(None), None);
    }
}
