//! The per-client request limit (spec 5), on an in-memory token bucket that a
//! restart empties by design.

use std::net::{IpAddr, SocketAddr};
use std::sync::{Arc, Mutex, PoisonError};

use axum::extract::{ConnectInfo, Request, State};
use axum::http::StatusCode;
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use http_guard::{Buckets, client_ip, client_key};

use crate::app::Clock;

/// Requests per client (an IPv4 address or an IPv6 /64), `PUT` and `GET`
/// together. Over it: 429 before the body is read.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Limits {
    pub per_minute: u32,
    pub burst: u32,
}

impl Default for Limits {
    /// One account's first 78 s of retries is about 10 requests; a few
    /// devices behind one home NAT still fit (spec 5).
    fn default() -> Self {
        Limits {
            per_minute: 30,
            burst: 10,
        }
    }
}

pub(crate) struct Limiter {
    buckets: Mutex<Buckets<IpAddr>>,
    clock: Clock,
    trust_proxy: bool,
}

impl Limiter {
    pub(crate) fn new(limits: &Limits, clock: Clock, trust_proxy: bool) -> Self {
        Limiter {
            buckets: Mutex::new(Buckets::new(limits.per_minute, limits.burst)),
            clock,
            trust_proxy,
        }
    }
}

/// Middleware: every request takes a token from its client's bucket.
pub(crate) async fn limit_request(
    State(limiter): State<Arc<Limiter>>,
    request: Request,
    next: Next,
) -> Response {
    let peer = request
        .extensions()
        .get::<ConnectInfo<SocketAddr>>()
        .map(|ConnectInfo(addr)| *addr);
    let client = client_key(client_ip(peer, request.headers(), limiter.trust_proxy));
    let allowed = limiter
        .buckets
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .take(client, (limiter.clock)());
    if allowed {
        next.run(request).await
    } else {
        StatusCode::TOO_MANY_REQUESTS.into_response()
    }
}
