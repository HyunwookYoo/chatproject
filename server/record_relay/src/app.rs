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

use crate::limit::{Limiter, Limits};
use crate::log::{LogSink, Logger};

/// The largest `PUT` body (spec 5).
pub const MAX_RELAY_BODY: usize = 1104;

/// A public key in z-base-32. Only this length is a key here: pkarr's own
/// parser also takes longer strings (URLs, `pk:` names).
const Z32_KEY_LEN: usize = 52;

/// The client gives up on the relay after 8 s (spec 5); a DHT call past that
/// helps no one.
const DHT_TIMEOUT: Duration = Duration::from_secs(8);

/// A `PUT` stored on at least this many nodes is `200` (spec 4.1 C).
const MIN_STORED_NODES: u32 = 1;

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
            .with_state(self.dht)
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
async fn publish(State(dht): State<DhtClient>, Path(key): Path<String>, body: Bytes) -> StatusCode {
    let Some(key) = parse_key(&key) else {
        return StatusCode::BAD_REQUEST;
    };
    let Ok(packet) = SignedPacket::from_relay_payload(&key, &body) else {
        return StatusCode::BAD_REQUEST;
    };
    match tokio::time::timeout(DHT_TIMEOUT, dht.publish(&packet)).await {
        Ok(Ok(stored)) if stored >= MIN_STORED_NODES => StatusCode::OK,
        _ => StatusCode::BAD_GATEWAY,
    }
}

/// `200` with the most recent packet's payload; `404` when the nodes that
/// answered hold none; `502` for anything else.
async fn lookup(State(dht): State<DhtClient>, Path(key): Path<String>) -> Response {
    let Some(key) = parse_key(&key) else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    let resolve = async { dht.resolve(&key, None).await.complete().await.most_recent };
    match tokio::time::timeout(DHT_TIMEOUT, resolve).await {
        Ok(Ok(packet)) => packet.to_relay_payload().into_response(),
        Ok(Err(ResolveError::NotFound)) => StatusCode::NOT_FOUND.into_response(),
        _ => StatusCode::BAD_GATEWAY.into_response(),
    }
}
