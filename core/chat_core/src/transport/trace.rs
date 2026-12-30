//! Test hooks: a public-safe timing trace of each transport connection attempt, read by the e2e
//! harness (`network_trace`). Only fixed kinds, counts and milliseconds: never an address, an
//! endpoint id, a key or a ticket.
use iroh::{Endpoint, EndpointAddr, Watcher, endpoint::Connection};
use serde_json::{Value, json};
use std::{
    collections::VecDeque,
    net::IpAddr,
    sync::Mutex,
    time::{Duration, Instant},
};

/// The newest attempts kept.
const LIMIT: usize = 32;
/// The newest connections followed while they stay open.
const LIVE_LIMIT: usize = 16;
/// An outgoing handshake still running this long notes what the endpoint knows of the remote
/// then (account dials end at 8 s, session dials at 10 s).
const STALL: Duration = Duration::from_secs(7);

pub(crate) struct Trace {
    created: Instant,
    inner: Mutex<Inner>,
}
#[derive(Default)]
struct Inner {
    dials: VecDeque<Value>,
    binds: u64,
    bind_ms_max: u64,
    online_ms_max: u64,
    relay_drops: u64,
    seq: u64,
    /// Connections of successful attempts (their `seq`), while open: their path now.
    live: VecDeque<(u64, Instant, iroh::endpoint::WeakConnectionHandle)>,
}
impl Default for Trace {
    fn default() -> Self {
        Self { created: Instant::now(), inner: Mutex::default() }
    }
}
fn ms(duration: Duration) -> u64 {
    u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
}
fn alpn_kind(alpn: &[u8]) -> &'static str {
    if alpn == super::frame::ALPN {
        "session"
    } else if alpn == crate::account::auth::ALPN {
        "auth"
    } else if alpn == crate::account::pair::ALPN {
        "pair"
    } else {
        "other"
    }
}
fn relay_up(endpoint: &Endpoint) -> bool {
    endpoint.home_relay_status().get().iter().any(|status| status.is_connected())
}
/// The endpoint's bytes so far: sent over IP, sent over the relay, received over IP, received
/// over the relay (all connections of the endpoint).
fn bytes(endpoint: &Endpoint) -> [u64; 4] {
    let m = &endpoint.metrics().socket;
    [
        m.send_ipv4.get() + m.send_ipv6.get(),
        m.send_relay.get(),
        m.recv_data_ipv4.get() + m.recv_data_ipv6.get(),
        m.recv_data_relay.get(),
    ]
}
const BYTES: [&str; 4] = ["ip_out", "relay_out", "ip_in", "relay_in"];
fn from_kind(addr: &iroh::endpoint::IncomingAddr) -> &'static str {
    match addr {
        iroh::endpoint::IncomingAddr::Ip(_) => "ip",
        iroh::endpoint::IncomingAddr::Relay { .. } => "relay",
        _ => "none",
    }
}
/// How many of the remote's IP and relay addresses an open path of some connection uses now.
async fn active(endpoint: &Endpoint, id: iroh::EndpointId) -> (usize, usize) {
    let Some(info) = endpoint.remote_info(id).await else { return (0, 0) };
    let open: Vec<_> = info
        .addrs()
        .filter(|a| matches!(a.usage(), iroh::endpoint::TransportAddrUsage::Active))
        .map(|a| a.addr().is_ip())
        .collect();
    (open.iter().filter(|ip| **ip).count(), open.iter().filter(|ip| !**ip).count())
}
/// The selected path kind, path counts, RTT and datagram counts of `connection` now.
fn paths(connection: &Connection, record: &mut Value) {
    let paths = connection.paths();
    let selected = paths.iter().find(|path| path.is_selected());
    record["path"] = match &selected {
        Some(path) if path.is_ip() => "ip",
        Some(_) => "relay",
        None => "none",
    }
    .into();
    record["rtt_ms"] = selected.map(|path| ms(path.rtt())).into();
    record["paths_ip"] = paths.iter().filter(|path| path.is_ip()).count().into();
    record["paths_relay"] = paths.iter().filter(|path| path.is_relay()).count().into();
    let stats = connection.stats();
    record["tx"] = stats.udp_tx.datagrams.into();
    record["rx"] = stats.udp_rx.datagrams.into();
    record["lost"] = stats.lost_packets.into();
}
impl Trace {
    pub(crate) fn snapshot(&self) -> Value {
        let mut inner = self.inner.lock().unwrap();
        inner.live.retain(|(_, _, weak)| {
            weak.upgrade().is_some_and(|c| c.close_reason().is_none())
        });
        let live: Vec<Value> = inner
            .live
            .iter()
            .filter_map(|(seq, since, weak)| {
                let connection = weak.upgrade()?;
                let stats = connection.stats();
                let mut record = json!({
                    "seq": seq,
                    "age_ms": ms(since.elapsed()),
                    // Path checks sent, and answers that came. Probes for NAT traversal count too, and
                    // many of those get none in a good connection: compare with a run that passed.
                    "checks_out": stats.frame_tx.path_challenge,
                    "checks_answered": stats.frame_rx.path_response,
                });
                paths(&connection, &mut record);
                Some(record)
            })
            .collect();
        json!({
            "live": live,
            "endpoint": {
                "binds": inner.binds,
                "bind_ms_max": inner.bind_ms_max,
                "online_ms_max": inner.online_ms_max,
                "relay_drops": inner.relay_drops,
            },
            "dials": inner.dials.iter().cloned().collect::<Vec<_>>(),
        })
    }
    /// One endpoint bind: how long the socket bind took, and the bind until the home relay
    /// was connected (equal when no relay is configured).
    pub(crate) fn bound(&self, bind: Duration, online: Duration) {
        let mut inner = self.inner.lock().unwrap();
        inner.binds += 1;
        inner.bind_ms_max = inner.bind_ms_max.max(ms(bind));
        inner.online_ms_max = inner.online_ms_max.max(ms(online));
    }
    /// Counts each loss of every home relay connection until `endpoint` closes.
    pub(crate) async fn watch_relay(&self, endpoint: Endpoint) {
        use futures_util::StreamExt;
        let mut statuses = endpoint.home_relay_status().stream();
        let mut was_up = false;
        while let Some(statuses) = statuses.next().await {
            let up = statuses.iter().any(|status| status.is_connected());
            if was_up && !up {
                self.inner.lock().unwrap().relay_drops += 1;
            }
            was_up = up;
        }
    }
    fn attempt(&self, endpoint: &Endpoint, incoming: bool) -> Attempt<'_> {
        let seq = {
            let mut inner = self.inner.lock().unwrap();
            inner.seq += 1;
            inner.seq
        };
        Attempt {
            seq,
            trace: self,
            started: Instant::now(),
            endpoint: endpoint.clone(),
            bytes: bytes(endpoint),
            record: json!({
                "seq": seq,
                "at_ms": ms(self.created.elapsed()),
                "alpn": "other",
                "incoming": incoming,
                "outcome": "dropped",
                "relay_up": relay_up(endpoint),
                "target_relays": null,
                "target_ips": null,
                "target_own_ips": null,
                "prior_ip": null,
                "prior_relay": null,
                "stall_ip": null,
                "stall_relay": null,
                "from": "none",
                "stall_from": "none",
                "ip_out": null,
                "relay_out": null,
                "ip_in": null,
                "relay_in": null,
                "resolve_ms": null,
                "handshake_ms": null,
                "total_ms": 0,
                "path": "none",
                "paths_ip": 0,
                "paths_relay": 0,
                "rtt_ms": null,
                "tx": null,
                "rx": null,
                "lost": null,
            }),
        }
    }
    /// `endpoint.connect`, timed. An attempt dropped by its caller's deadline is kept as
    /// `dropped` with the phases it reached.
    pub(crate) async fn connect(
        &self,
        endpoint: &Endpoint,
        target: EndpointAddr,
        alpn: &[u8],
    ) -> Result<Connection, ()> {
        let mut attempt = self.attempt(endpoint, false);
        attempt.record["alpn"] = alpn_kind(alpn).into();
        let own: Vec<IpAddr> = endpoint.addr().ip_addrs().map(|a| a.ip()).collect();
        attempt.record["target_relays"] = target.relay_urls().count().into();
        attempt.record["target_ips"] = target.ip_addrs().count().into();
        attempt.record["target_own_ips"] =
            target.ip_addrs().filter(|a| own.contains(&a.ip())).count().into();
        let id = target.id;
        let (ip, relay) = active(endpoint, id).await;
        attempt.record["prior_ip"] = ip.into();
        attempt.record["prior_relay"] = relay.into();
        let connecting = endpoint.connect_with_opts(target, alpn, Default::default()).await;
        attempt.record["resolve_ms"] = ms(attempt.started.elapsed()).into();
        let resolved = Instant::now();
        let result = match connecting {
            Ok(connecting) => {
                tokio::pin!(connecting);
                let stall = tokio::time::sleep_until((attempt.started + STALL).into());
                tokio::pin!(stall);
                let mut stalled = false;
                loop {
                    tokio::select! {
                        result = &mut connecting => break result.map_err(|_| ()),
                        _ = &mut stall, if !stalled => {
                            stalled = true;
                            let (ip, relay) = active(endpoint, id).await;
                            attempt.record["stall_ip"] = ip.into();
                            attempt.record["stall_relay"] = relay.into();
                        }
                    }
                }
            }
            Err(_) => Err(()),
        };
        match &result {
            Ok(connection) => attempt.connected(connection, resolved),
            Err(()) => attempt.record["outcome"] = "failed".into(),
        }
        result
    }
    /// An incoming attempt, timed from `accept` until the handshake completed, with the path
    /// kind its first packet came over and, if still running at 7 s, the path kind then.
    pub(crate) async fn accept(
        &self,
        endpoint: &Endpoint,
        incoming: iroh::endpoint::Incoming,
    ) -> Result<Connection, ()> {
        let mut attempt = self.attempt(endpoint, true);
        let started = attempt.started;
        attempt.record["from"] = from_kind(&incoming.remote_addr()).into();
        let result = match incoming.accept() {
            Ok(accepting) => {
                tokio::pin!(accepting);
                let stall = tokio::time::sleep_until((started + STALL).into());
                tokio::pin!(stall);
                let mut stalled = false;
                loop {
                    tokio::select! {
                        result = &mut accepting => break result.map_err(|_| ()),
                        _ = &mut stall, if !stalled => {
                            stalled = true;
                            attempt.record["stall_from"] = from_kind(&accepting.remote_addr()).into();
                        }
                    }
                }
            }
            Err(_) => Err(()),
        };
        match &result {
            Ok(connection) => {
                attempt.record["alpn"] = alpn_kind(connection.alpn()).into();
                attempt.connected(connection, started);
            }
            Err(()) => attempt.record["outcome"] = "failed".into(),
        }
        result
    }
}
struct Attempt<'a> {
    seq: u64,
    trace: &'a Trace,
    started: Instant,
    endpoint: Endpoint,
    bytes: [u64; 4],
    record: Value,
}
impl Attempt<'_> {
    fn connected(&mut self, connection: &Connection, handshake: Instant) {
        self.record["outcome"] = "ok".into();
        self.record["handshake_ms"] = ms(handshake.elapsed()).into();
        paths(connection, &mut self.record);
        let mut inner = self.trace.inner.lock().unwrap();
        if inner.live.len() == LIVE_LIMIT {
            inner.live.pop_front();
        }
        inner.live.push_back((self.seq, Instant::now(), connection.weak_handle()));
    }
}
impl Drop for Attempt<'_> {
    fn drop(&mut self) {
        self.record["total_ms"] = ms(self.started.elapsed()).into();
        let now = bytes(&self.endpoint);
        for ((key, then), now) in BYTES.iter().zip(self.bytes).zip(now) {
            self.record[*key] = now.saturating_sub(then).into();
        }
        let mut inner = self.trace.inner.lock().unwrap();
        if inner.dials.len() == LIMIT {
            inner.dials.pop_front();
        }
        inner.dials.push_back(self.record.take());
    }
}
