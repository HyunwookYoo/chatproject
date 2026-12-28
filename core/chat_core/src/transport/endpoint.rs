use super::frame::ALPN;
use crate::{CoreError, ErrorCode};
use iroh::address_lookup::{AddressLookup, EndpointData};
use iroh::{Endpoint, EndpointAddr, EndpointId, RelayMode, SecretKey};
use iroh_tickets::endpoint::EndpointTicket;
use std::collections::BTreeSet;
use std::sync::{Arc, Mutex};

/// What an address lookup answers.
type Found = futures_util::stream::BoxStream<
    'static,
    Result<iroh::address_lookup::Item, iroh::address_lookup::Error>,
>;

#[derive(Debug, Clone)]
pub enum NetworkProfile {
    Public,
    /// IP addresses only. Do not register the relay-only DHT lookup.
    Direct,
    #[cfg(any(test, all(feature = "test-hooks", debug_assertions)))]
    Local {
        relay: Option<iroh::RelayUrl>,
    },
}

/// The roots each local relay's TLS certificate is checked against, by relay URL: a test runs
/// its own relay for `https://localhost` with a certificate made for that run.
#[cfg(all(feature = "test-hooks", debug_assertions))]
static LOCAL_RELAY_ROOTS: std::sync::Mutex<Vec<(iroh::RelayUrl, iroh::tls::CaTlsConfig)>> =
    std::sync::Mutex::new(Vec::new());

/// Endpoints bound later with the local profile and `relay` check its certificate against
/// `roots` alone.
#[cfg(all(feature = "test-hooks", debug_assertions))]
pub fn trust_local_relay_for_test(relay: iroh::RelayUrl, roots: iroh::tls::CaTlsConfig) {
    LOCAL_RELAY_ROOTS.lock().unwrap().push((relay, roots));
}

/// Devices whose address nobody is asked for now (`NetworkHandle::dial_by_relay`).
#[derive(Debug, Default)]
pub(crate) struct Quiet {
    ids: Mutex<BTreeSet<EndpointId>>,
    /// Every device whose address was asked for, in order.
    #[cfg(all(feature = "test-hooks", debug_assertions))]
    pub(crate) asked: Mutex<Vec<EndpointId>>,
}
impl Quiet {
    /// Nobody is asked for `id`'s address until the answer is dropped.
    pub(crate) fn keep(&self, id: EndpointId) -> impl Drop + '_ {
        struct Kept<'a>(&'a Quiet, EndpointId);
        impl Drop for Kept<'_> {
            fn drop(&mut self) {
                self.0.ids.lock().unwrap().remove(&self.1);
            }
        }
        self.ids.lock().unwrap().insert(id);
        Kept(self, id)
    }
}
/// An address lookup that is not asked for the devices in `quiet`. A dial goes on without it as soon
/// as it has an address, so one that names a relay works (iroh 1.3.0
/// `RemotePathState::resolve_remote`).
#[derive(Debug)]
pub(crate) struct Asking<T> {
    pub(crate) lookup: T,
    pub(crate) quiet: Arc<Quiet>,
}
impl<T: AddressLookup> AddressLookup for Asking<T> {
    fn publish(&self, data: &EndpointData) {
        self.lookup.publish(data);
    }
    fn resolve(&self, id: EndpointId) -> Option<Found> {
        if self.quiet.ids.lock().unwrap().contains(&id) {
            return None;
        }
        #[cfg(all(feature = "test-hooks", debug_assertions))]
        self.quiet.asked.lock().unwrap().push(id);
        self.lookup.resolve(id)
    }
}
/// The endpoint finds addresses in the DHT from now on, and publishes its relay there.
pub(crate) fn add_dht_lookup(endpoint: &Endpoint, quiet: Arc<Quiet>) -> Result<(), CoreError> {
    let failed = || CoreError::new(ErrorCode::TransportFailed, "endpoint bind failed");
    let lookup = iroh_mainline_address_lookup::DhtAddressLookup::builder()
        .secret_key(endpoint.secret_key().clone())
        .addr_filter(iroh::address_lookup::AddrFilter::relay_only())
        .build()
        .map_err(|_| failed())?;
    let lookups = endpoint.address_lookup().map_err(|_| failed())?;
    lookups.add(Asking { lookup, quiet });
    Ok(())
}

/// An address lookup a test adds beside an endpoint's own (`NetworkHandle::address_lookup_for_test`):
/// a lookup of `addr`'s endpoint answers `addr` once `released` holds `true`; others find nothing.
#[cfg(all(feature = "test-hooks", debug_assertions))]
#[derive(Debug)]
pub(crate) struct TestLookup {
    pub(crate) addr: EndpointAddr,
    pub(crate) released: tokio::sync::watch::Receiver<bool>,
}
#[cfg(all(feature = "test-hooks", debug_assertions))]
impl AddressLookup for TestLookup {
    fn resolve(&self, id: EndpointId) -> Option<Found> {
        use futures_util::StreamExt;
        if id != self.addr.id {
            return None;
        }
        let (addr, mut released) = (self.addr.clone(), self.released.clone());
        Some(
            futures_util::stream::once(async move {
                let _ = released.wait_for(|released| *released).await;
                Ok(iroh::address_lookup::Item::new(addr.into(), "test", None))
            })
            .boxed(),
        )
    }
}

pub(crate) async fn bind_endpoint(
    profile: &NetworkProfile,
    key: SecretKey,
) -> Result<Endpoint, CoreError> {
    #[cfg(all(feature = "test-hooks", debug_assertions))]
    let loopback = test_loopback();
    #[cfg(not(all(feature = "test-hooks", debug_assertions)))]
    let loopback = None;
    bind_endpoint_on(profile, key, loopback).await
}

/// `CHAT_TEST_LOOPBACK`: an address in 127.0.0.0/8 that local endpoints of this process bind
/// alone. Copies of one test binary share device keys; given different addresses, a dial to
/// an old address of one copy's device cannot reach another copy's.
#[cfg(all(feature = "test-hooks", debug_assertions))]
fn test_loopback() -> Option<std::net::Ipv4Addr> {
    let value = std::env::var("CHAT_TEST_LOOPBACK").ok()?;
    match value.parse::<std::net::Ipv4Addr>() {
        Ok(ip) if ip.is_loopback() => Some(ip),
        _ => panic!("CHAT_TEST_LOOPBACK={value:?} is not an address in 127.0.0.0/8"),
    }
}

/// A local endpoint given `loopback` binds one IPv4 socket there and no other, so its
/// addresses and ticket name that address alone.
pub(crate) async fn bind_endpoint_on(
    profile: &NetworkProfile,
    key: SecretKey,
    loopback: Option<std::net::Ipv4Addr>,
) -> Result<Endpoint, CoreError> {
    let bind_failed = || CoreError::new(ErrorCode::TransportFailed, "endpoint bind failed");
    let builder = Endpoint::builder(iroh::endpoint::presets::Minimal)
        .secret_key(key)
        .alpns(vec![
            ALPN.to_vec(),
            crate::account::auth::ALPN.to_vec(),
            crate::account::pair::ALPN.to_vec(),
        ]);
    let builder = match profile {
        NetworkProfile::Direct => builder.relay_mode(RelayMode::Disabled),
        // The transport manager adds the DHT lookup (`add_dht_lookup`).
        NetworkProfile::Public => builder.relay_mode(RelayMode::Default),
        #[cfg(any(test, all(feature = "test-hooks", debug_assertions)))]
        NetworkProfile::Local { relay } => {
            let builder = builder.relay_mode(match relay {
                Some(url) => RelayMode::Custom(iroh::RelayMap::from_iter([url.clone()])),
                None => RelayMode::Disabled,
            });
            #[cfg(all(feature = "test-hooks", debug_assertions))]
            let roots = relay.as_ref().and_then(|url| {
                let trusted = LOCAL_RELAY_ROOTS.lock().unwrap();
                trusted.iter().find(|(u, _)| u == url).map(|(_, roots)| roots.clone())
            });
            #[cfg(all(feature = "test-hooks", debug_assertions))]
            let builder = match roots {
                Some(roots) => builder.ca_tls_config(roots),
                None => builder,
            };
            match loopback {
                Some(ip) => builder
                    .clear_ip_transports()
                    .bind_addr((ip, 0))
                    .map_err(|_| bind_failed())?,
                None => builder,
            }
        }
    };
    #[cfg(not(any(test, all(feature = "test-hooks", debug_assertions))))]
    let _ = loopback;
    builder.bind().await.map_err(|_| bind_failed())
}

pub(crate) fn endpoint_ticket(endpoint: &Endpoint, profile: &NetworkProfile) -> String {
    let addr = endpoint.addr();
    #[cfg(any(test, all(feature = "test-hooks", debug_assertions)))]
    let addr = match profile {
        NetworkProfile::Local { relay: None } => {
            let sockets = endpoint.bound_sockets().into_iter().map(|mut socket| {
                if socket.ip().is_unspecified() {
                    socket.set_ip(if socket.is_ipv4() {
                        std::net::Ipv4Addr::LOCALHOST.into()
                    } else {
                        std::net::Ipv6Addr::LOCALHOST.into()
                    });
                }
                iroh::TransportAddr::Ip(socket)
            });
            EndpointAddr::from_parts(endpoint.id(), sockets)
        }
        // The relay only, as public records carry (relay-only address lookup): a dial sends
        // its handshake to every direct address of a ticket at once, and an Android
        // emulator's user-mode NAT stalled those handshakes until the dial deadline. Direct
        // paths are still found after the handshake.
        NetworkProfile::Local { relay: Some(url) } => {
            EndpointAddr::from_parts(endpoint.id(), [iroh::TransportAddr::Relay(url.clone())])
        }
        NetworkProfile::Public | NetworkProfile::Direct => addr,
    };
    let _ = profile;
    EndpointTicket::new(addr).to_string()
}

pub(crate) fn parse_target(target: &str) -> Result<EndpointAddr, CoreError> {
    target
        .parse::<EndpointTicket>()
        .map(|ticket| ticket.endpoint_addr().clone())
        .or_else(|_| target.parse::<EndpointId>().map(EndpointAddr::from))
        .map_err(|_| CoreError::new(ErrorCode::InvalidPeerAddress, "invalid peer address"))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn ticket_and_id_parser_preserve_identity_and_reject_junk() {
        let key = SecretKey::generate();
        let addr = EndpointAddr::from_parts(
            key.public(),
            [iroh::TransportAddr::Ip("127.0.0.1:42000".parse().unwrap())],
        );
        let ticket = EndpointTicket::new(addr.clone()).to_string();
        assert_eq!(parse_target(&ticket).unwrap(), addr);
        assert_eq!(
            parse_target(&key.public().to_string()).unwrap().id,
            key.public()
        );
        for invalid in ["", "not-an-address", "http://127.0.0.1:42"] {
            assert_eq!(
                parse_target(invalid).unwrap_err().code,
                ErrorCode::InvalidPeerAddress
            );
        }
    }
    /// Task 18: with a relay configured, a local ticket names the relay only (as public
    /// records do), never the endpoint's direct addresses.
    #[tokio::test]
    async fn local_relay_ticket_names_only_the_relay() {
        let endpoint = bind_endpoint(&NetworkProfile::Local { relay: None }, SecretKey::generate())
            .await
            .unwrap();
        assert!(endpoint.addr().ip_addrs().count() > 0);
        let relay: iroh::RelayUrl = "http://127.0.0.1:3340".parse().unwrap();
        let profile = NetworkProfile::Local { relay: Some(relay.clone()) };
        let addr = parse_target(&endpoint_ticket(&endpoint, &profile)).unwrap();
        assert_eq!(addr.id, endpoint.id());
        assert_eq!(addr.relay_urls().collect::<Vec<_>>(), [&relay]);
        assert_eq!(addr.ip_addrs().count(), 0);
        endpoint.close().await;
    }
    /// Copies of one test binary given different loopback addresses cannot reach each other:
    /// a local ticket names the given address alone, at the port the endpoint answers on.
    /// Without one, it names the loopback addresses as before.
    #[tokio::test]
    async fn local_ticket_names_only_the_given_loopback() {
        let profile = NetworkProfile::Local { relay: None };
        let ip = std::net::Ipv4Addr::new(127, 0, 0, 9);
        let a = bind_endpoint_on(&profile, SecretKey::generate(), Some(ip))
            .await
            .unwrap();
        let b = bind_endpoint_on(&profile, SecretKey::generate(), Some(ip))
            .await
            .unwrap();
        let target = parse_target(&endpoint_ticket(&b, &profile)).unwrap();
        let ips: Vec<_> = target.ip_addrs().copied().collect();
        assert!(matches!(ips[..], [only] if only.ip() == ip), "{ips:?}");
        assert_eq!(target.relay_urls().count(), 0);
        let (outgoing, incoming) = tokio::join!(a.connect(target, ALPN), async {
            b.accept().await.unwrap().await.unwrap()
        });
        assert_eq!(outgoing.unwrap().remote_id(), b.id());
        assert_eq!(incoming.remote_id(), a.id());
        a.close().await;
        b.close().await;

        let endpoint = bind_endpoint_on(&profile, SecretKey::generate(), None)
            .await
            .unwrap();
        let addr = parse_target(&endpoint_ticket(&endpoint, &profile)).unwrap();
        assert!(addr.ip_addrs().any(|a| a.ip() == std::net::Ipv4Addr::LOCALHOST));
        assert!(addr.ip_addrs().all(|a| a.ip().is_loopback()));
        endpoint.close().await;
    }
}
