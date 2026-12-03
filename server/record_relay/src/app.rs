//! `PUT /{z32}` and `GET /{z32}`: the HTTP contract of a pkarr relay, on this
//! server's own DHT node.

use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use axum::body::Bytes;
use axum::extract::{DefaultBodyLimit, Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Router, middleware};
use pkarr::dht::{DhtClient, ResolveError};
use pkarr::{PublicKey, SignedPacket};
use tokio::sync::Semaphore;
use tokio::time::Instant;

use crate::limit::{Limiter, Limits};
use crate::log::{LogSink, Logger};

/// The largest `PUT` body (spec 5).
pub const MAX_RELAY_BODY: usize = 1104;

/// A public key in z-base-32. Only this length is a key here: pkarr's own
/// parser also takes longer strings (URLs, `pk:` names).
const Z32_KEY_LEN: usize = 52;

/// The client gives up on the relay after 8 s (spec 5): every answer leaves
/// within 7 s, so it still reaches the client.
const DHT_BUDGET: Duration = Duration::from_secs(7);

/// A `PUT` stored on at least this many nodes is `200` (spec 4.1 C). Not
/// chat_core's `MIN_STORED_NODES`: that is the phone's own DHT publish.
const STORED_NODES_FOR_OK: u32 = 1;

/// DHT calls in flight across all clients; a request past it is `502` at once.
pub const MAX_DHT_CALLS: usize = 64;

/// Milliseconds since the Unix epoch.
pub type Clock = Arc<dyn Fn() -> u64 + Send + Sync>;

/// The relay and what it runs with. [`Relay::new`] has the production
/// defaults but `trust_proxy`, which [`crate::Config`] sets.
pub struct Relay {
    pub dht: DhtClient,
    pub limits: Limits,
    pub clock: Clock,
    /// See [`crate::Config`] `RELAY_TRUST_PROXY`.
    pub trust_proxy: bool,
    pub log: LogSink,
    /// [`MAX_DHT_CALLS`] by default.
    pub max_dht_calls: usize,
}

/// The DHT node and its free call slots, shared by every request.
#[derive(Clone)]
struct Dht {
    client: DhtClient,
    calls: Arc<Semaphore>,
}

impl Relay {
    /// System clock, spec limits, peer-address IPs, log to stderr.
    pub fn new(dht: DhtClient) -> Self {
        Relay {
            dht,
            limits: Limits::default(),
            clock: Arc::new(system_clock_ms),
            trust_proxy: false,
            log: crate::log::stderr_sink(),
            max_dht_calls: MAX_DHT_CALLS,
        }
    }

    pub fn router(self) -> Router {
        let limiter = Arc::new(Limiter::new(
            &self.limits,
            self.clock.clone(),
            self.trust_proxy,
        ));
        let logger = Arc::new(Logger {
            clock: self.clock,
            sink: self.log,
        });
        Router::new()
            .route("/{key}", get(lookup).put(publish))
            .with_state(Dht {
                client: self.dht,
                calls: Arc::new(Semaphore::new(self.max_dht_calls)),
            })
            .layer(DefaultBodyLimit::max(MAX_RELAY_BODY))
            .layer(middleware::from_fn_with_state(
                limiter,
                crate::limit::limit_request,
            ))
            .layer(middleware::from_fn_with_state(
                logger,
                crate::log::log_request,
            ))
    }
}

/// [`Relay::new`]'s router.
pub fn router(dht: DhtClient) -> Router {
    Relay::new(dht).router()
}

fn system_clock_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

fn parse_key(segment: &str) -> Option<PublicKey> {
    if segment.len() != Z32_KEY_LEN {
        return None;
    }
    PublicKey::try_from(segment).ok()
}

/// `200` once at least one node stored it; `400` for a key, signature or
/// format the packet fails; `502` for anything the DHT did not do.
async fn publish(State(dht): State<Dht>, Path(key): Path<String>, body: Bytes) -> StatusCode {
    let Some(key) = parse_key(&key) else {
        return StatusCode::BAD_REQUEST;
    };
    let Ok(packet) = SignedPacket::from_relay_payload(&key, &body) else {
        return StatusCode::BAD_REQUEST;
    };
    let Ok(_slot) = dht.calls.try_acquire() else {
        return StatusCode::BAD_GATEWAY;
    };
    match tokio::time::timeout(DHT_BUDGET, dht.client.publish(&packet)).await {
        Ok(Ok(stored)) if stored >= STORED_NODES_FOR_OK => StatusCode::OK,
        _ => StatusCode::BAD_GATEWAY,
    }
}

/// `200` with the most recent packet's payload; `404` when the nodes that
/// answered hold none; `502` for anything else.
async fn lookup(State(dht): State<Dht>, Path(key): Path<String>) -> Response {
    let Some(key) = parse_key(&key) else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    let Ok(_slot) = dht.calls.try_acquire() else {
        return StatusCode::BAD_GATEWAY.into_response();
    };
    let deadline = Instant::now() + DHT_BUDGET;
    let Ok(response) = tokio::time::timeout_at(deadline, dht.client.resolve(&key, None)).await
    else {
        return StatusCode::BAD_GATEWAY.into_response();
    };
    let first = response.first().cloned();
    let complete = async { response.complete().await.most_recent };
    match latest(first, complete, deadline).await {
        Some(Ok(packet)) => packet.to_relay_payload().into_response(),
        Some(Err(ResolveError::NotFound)) => StatusCode::NOT_FOUND.into_response(),
        _ => StatusCode::BAD_GATEWAY.into_response(),
    }
}

/// The full query's answer if it ends by `deadline`, else the first packet the
/// query found. A failed full query also keeps that first packet. `None`:
/// nothing by `deadline`.
async fn latest(
    first: Option<SignedPacket>,
    complete: impl Future<Output = Result<SignedPacket, ResolveError>>,
    deadline: Instant,
) -> Option<Result<SignedPacket, ResolveError>> {
    match tokio::time::timeout_at(deadline, complete).await {
        Ok(Err(error)) => Some(first.ok_or(error)),
        Ok(found) => Some(found),
        Err(_) => first.map(Ok),
    }
}

#[cfg(test)]
mod tests {
    use std::future::{pending, ready};

    use pkarr::Keypair;

    use super::*;

    fn packet(seed: u8) -> SignedPacket {
        SignedPacket::builder()
            .sign(&Keypair::from_secret_key(&[seed; 32]))
            .unwrap()
    }

    fn soon() -> Instant {
        Instant::now() + Duration::from_millis(200)
    }

    #[tokio::test]
    async fn a_slow_full_query_still_answers_the_first_packet_in_time() {
        let first = packet(1);
        let started = Instant::now();
        let found = latest(Some(first.clone()), pending(), soon()).await;
        assert_eq!(found, Some(Ok(first)));
        assert!(started.elapsed() < Duration::from_secs(1));
    }

    #[tokio::test]
    async fn the_full_query_wins_when_it_ends_in_time() {
        let newer = packet(2);
        assert_eq!(
            latest(Some(packet(1)), ready(Ok(newer.clone())), soon()).await,
            Some(Ok(newer))
        );
        assert_eq!(
            latest(None, ready(Err(ResolveError::NotFound)), soon()).await,
            Some(Err(ResolveError::NotFound))
        );
        // A full query that fails keeps the packet it had already found.
        let first = packet(3);
        assert_eq!(
            latest(
                Some(first.clone()),
                ready(Err(ResolveError::NoNodesResponded)),
                soon()
            )
            .await,
            Some(Ok(first))
        );
    }

    #[tokio::test]
    async fn nothing_found_in_time_is_no_answer() {
        assert_eq!(latest(None, pending(), soon()).await, None);
    }
}
