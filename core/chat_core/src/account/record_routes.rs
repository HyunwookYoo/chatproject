//! The production record backend (first-publish spec 4.1 C, U2): the DHT, and the record relay
//! only after a DHT call failed with `RecordUnavailable`, in that same call, and never in the queue
//! mode "never" (M8 spec 5.3): the relay is the queue server's.
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

use pkarr::SignedPacket;

#[cfg(feature = "push-http")]
use super::relay_backend::RelayBackend;
use super::{Lookup, PeerId, PkarrBackend, RecordBackend, RecordFuture, clock::Clock};
use crate::{CoreError, ErrorCode};

pub struct RecordRoutes {
    dht: PkarrBackend,
    /// `None`: a build without a queue address or without `push-http` (`chat_nse`).
    relay: Option<Arc<dyn RecordBackend>>,
    /// The account's queue mode is "never", read at each fallback: it changes at runtime.
    queue_never: Arc<AtomicBool>,
}

impl RecordRoutes {
    /// The DHT, and this build's relay if it has one.
    pub(crate) fn new(
        clock: Arc<dyn Clock>,
        queue_never: Arc<AtomicBool>,
    ) -> Result<Self, CoreError> {
        #[cfg(feature = "push-http")]
        let relay = relay_url()
            .and_then(|url| RelayBackend::new(&url).ok())
            .map(|relay| Arc::new(relay) as Arc<dyn RecordBackend>);
        #[cfg(not(feature = "push-http"))]
        let relay = None;
        Ok(Self {
            dht: PkarrBackend::new(clock)?,
            relay,
            queue_never,
        })
    }

    /// `dht` and the relay at `relay_base` (an `http://` base in tests), or none.
    #[cfg(all(feature = "test-hooks", debug_assertions, feature = "push-http"))]
    pub fn for_test(
        dht: PkarrBackend,
        relay_base: Option<String>,
        queue_never: Arc<AtomicBool>,
    ) -> Result<Self, CoreError> {
        let relay = match relay_base {
            Some(base) => Some(Arc::new(RelayBackend::new(&base)?) as Arc<dyn RecordBackend>),
            None => None,
        };
        Ok(Self {
            dht,
            relay,
            queue_never,
        })
    }

    fn relay(&self) -> Option<&dyn RecordBackend> {
        self.relay
            .as_deref()
            .filter(|_| !self.queue_never.load(Ordering::Relaxed))
    }
}

impl RecordBackend for RecordRoutes {
    fn lookup(&self, peer: PeerId) -> RecordFuture<'_, Lookup> {
        Box::pin(async move {
            match (self.dht.lookup(peer).await, self.relay()) {
                (Err(error), Some(relay)) if falls_back(&error) => {
                    relay.lookup(peer).await.or(Err(error))
                }
                (dht, _) => dht,
            }
        })
    }

    fn publish<'a>(&'a self, packet: &'a SignedPacket) -> RecordFuture<'a, ()> {
        Box::pin(async move {
            match (self.dht.publish(packet).await, self.relay()) {
                (Err(error), Some(relay)) if falls_back(&error) => {
                    relay.publish(packet).await.map_err(|_| error)?;
                    // Stored strongly elsewhere: the DHT finding it again is an observation (A2).
                    self.dht.forget_weak(packet);
                    Ok(())
                }
                (dht, _) => dht,
            }
        })
    }
}

/// Whether a failed DHT call goes on to the relay: only when the DHT could not answer. A conflict
/// or a refused key is the record's own answer, and the relay must not cover it.
fn falls_back(error: &CoreError) -> bool {
    error.code == ErrorCode::RecordUnavailable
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
            queue_never: Arc::default(),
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

    /// Starts `call` and checks the DHT has not answered it yet: the relay's requests by then.
    async fn seen_while_the_dht_runs<T>(
        call: &mut RecordFuture<'_, T>,
        relay: &FakeRelay,
    ) -> usize {
        let pending =
            std::future::poll_fn(|cx| std::task::Poll::Ready(call.as_mut().poll(cx).is_pending()))
                .await;
        assert!(pending, "the DHT answered at once");
        relay.requests()
    }

    #[tokio::test]
    async fn a_dht_call_that_succeeds_sends_nothing_to_the_relay() {
        let net = healthy();
        let relay = FakeRelay::new(None, true);
        // A fresh process: its first call has no earlier DHT answer behind it.
        let routes = routes(dht(&net.bootstrap), &relay);
        let packet = packet_at(SEED, 1_000);
        assert!(matches!(
            within(routes.lookup(owner(&packet))).await,
            Ok(Lookup::CompletedAbsent)
        ));
        within(routes.publish(&packet)).await.unwrap();
        assert_eq!(
            found(within(routes.lookup(owner(&packet))).await).as_bytes(),
            packet.as_bytes()
        );
        assert_eq!(relay.requests(), 0, "the relay saw a call the DHT answered");
    }

    #[tokio::test]
    async fn a_failed_dht_lookup_asks_the_relay_after_it_and_takes_its_found() {
        let (_socket, dead) = dead();
        let held = packet_at(SEED + 1, 1_000);
        let relay = FakeRelay::new(Some(held.clone()), true);
        let routes = routes(dht(&dead), &relay);
        let mut lookup = routes.lookup(owner(&held));
        assert_eq!(seen_while_the_dht_runs(&mut lookup, &relay).await, 0);
        assert_eq!(found(within(lookup).await).as_bytes(), held.as_bytes());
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
            queue_never: Arc::default(),
        };
        assert_eq!(
            within(no_relay.lookup(peer)).await.unwrap_err().code,
            ErrorCode::RecordUnavailable
        );
    }

    #[tokio::test]
    async fn a_weak_publish_goes_to_the_relay_after_it_and_clears_weak_memory() {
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
        let relay = FakeRelay::new(None, true);
        let routes_stored = routes(dht(&tiny.bootstrap), &relay);
        let mut publish = routes_stored.publish(&stored);
        assert_eq!(seen_while_the_dht_runs(&mut publish, &relay).await, 0);
        within(publish).await.unwrap();
        assert_eq!(relay.requests(), 1);
        let mut answer = Err(CoreError::new(ErrorCode::RecordUnavailable, "not asked"));
        for _ in 0..3 {
            answer = within(routes_stored.dht.lookup(owner(&stored))).await;
            if answer.is_ok() {
                break;
            }
        }
        assert_eq!(found(answer).as_bytes(), stored.as_bytes());
    }

    #[tokio::test]
    async fn a_publish_conflict_stays_a_conflict_and_skips_the_relay() {
        let net = healthy();
        let relay = FakeRelay::new(None, true); // a relay that would answer 200
        let routes = routes(dht(&net.bootstrap), &relay);
        within(routes.publish(&packet_at(SEED + 8, 2_000)))
            .await
            .unwrap();
        // An older packet of the same key: pkarr refuses it as NotMostRecent (pkarr-8.1.0 client_impl.rs:217-225).
        let older = within(routes.publish(&packet_at(SEED + 8, 1_000))).await;
        assert_eq!(older.unwrap_err().code, ErrorCode::RecordConflict);
        assert_eq!(relay.requests(), 0);
    }

    #[tokio::test]
    async fn a_lookup_error_other_than_unavailable_skips_the_relay() {
        let (_socket, dead) = dead();
        let relay = FakeRelay::new(Some(packet_at(SEED + 9, 1_000)), true);
        let routes = routes(dht(&dead), &relay);
        let invalid = (0..=u8::MAX)
            .map(|b| [b; 32])
            .find(|k| pkarr::PublicKey::try_from(k).is_err())
            .expect("some [b; 32] is not a curve point");
        assert_eq!(
            within(routes.lookup(PeerId(invalid)))
                .await
                .unwrap_err()
                .code,
            ErrorCode::AuthFailed
        );
        assert_eq!(relay.requests(), 0);
    }

    #[tokio::test]
    async fn the_mode_never_keeps_failed_dht_calls_off_the_relay_until_it_changes() {
        let (_socket, dead) = dead();
        let held = packet_at(SEED + 10, 1_000);
        let relay = FakeRelay::new(Some(held.clone()), true);
        let never = Arc::new(AtomicBool::new(true));
        let routes = RecordRoutes {
            dht: dht(&dead),
            relay: Some(relay.clone()),
            queue_never: never.clone(),
        };
        assert_eq!(
            within(routes.lookup(owner(&held))).await.unwrap_err().code,
            ErrorCode::RecordUnavailable
        );
        assert_eq!(
            within(routes.publish(&held)).await.unwrap_err().code,
            ErrorCode::RecordUnavailable
        );
        assert_eq!(
            relay.requests(),
            0,
            "the relay saw a call in the mode never"
        );
        never.store(false, Ordering::Relaxed);
        assert_eq!(
            found(within(routes.lookup(owner(&held))).await).as_bytes(),
            held.as_bytes()
        );
        assert_eq!(relay.requests(), 1);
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
