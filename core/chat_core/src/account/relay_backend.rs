//! The record relay (first-publish spec 4.1 C) over HTTPS: `GET <base>/<z32>` and
//! `PUT <base>/<z32>` with `SignedPacket::to_relay_payload()`, on its own HTTPS client
//! (`push::client::https_client`). The relay is trusted no more than one DHT node: a packet it returns must be signed by the key
//! asked for.
use std::time::Duration;

use pkarr::{PublicKey, SignedPacket};
use reqwest::{RequestBuilder, StatusCode, Url};

use super::{
    Lookup, PeerId, RecordBackend, RecordFuture, diagnostics::emit, record::check_packet_size,
};
use crate::push::client::https_client;
use crate::{CoreError, ErrorCode};

/// The client's limit per relay request (spec 5), inside `service()`'s 10 s.
const REQUEST_LIMIT: Duration = Duration::from_secs(8);
/// The relay's body limit (spec 5); a longer answer is not a packet.
const MAX_RELAY_BODY: usize = 1104;

pub(crate) struct RelayBackend {
    root: Url,
    /// The base's path without its trailing `/`; the key follows it.
    prefix: String,
    client: reqwest::Client,
}

impl RelayBackend {
    /// A client for the relay at `base`: `https://`, or in debug builds also `http://`.
    pub(crate) fn new(base: &str) -> Result<Self, CoreError> {
        let release = !cfg!(debug_assertions);
        let invalid = || CoreError::new(ErrorCode::InvalidConfig, "relay_url");
        crate::push::check_scheme(base, !release).map_err(|_| invalid())?;
        let root = Url::parse(base).map_err(|_| invalid())?;
        if root.cannot_be_a_base() || root.query().is_some() || root.fragment().is_some() {
            return Err(invalid());
        }
        let prefix = root.path().trim_end_matches('/').to_owned();
        Ok(Self {
            root,
            prefix,
            client: https_client(release)?,
        })
    }

    fn url(&self, key: &PublicKey) -> Url {
        let mut url = self.root.clone();
        url.set_path(&format!("{}/{}", self.prefix, key.to_z32()));
        url
    }
}

impl RecordBackend for RelayBackend {
    fn lookup(&self, peer: PeerId) -> RecordFuture<'_, Lookup> {
        Box::pin(async move {
            let key = PublicKey::try_from(&peer.0)
                .map_err(|_| CoreError::new(ErrorCode::AuthFailed, "invalid account public key"))?;
            let result = match exchange(self.client.get(self.url(&key))).await {
                Some((StatusCode::OK, body)) => {
                    SignedPacket::from_relay_payload(&key, &body.into())
                        .map(Lookup::Found)
                        .map_err(|_| unavailable())
                }
                Some((StatusCode::NOT_FOUND, _)) => Ok(Lookup::CompletedAbsent),
                _ => Err(unavailable()),
            };
            let outcome = match &result {
                Ok(Lookup::Found(_)) => "found",
                Ok(Lookup::CompletedAbsent) => "absent",
                Err(_) => "unavailable",
            };
            emit(
                &mut std::io::stderr().lock(),
                format_args!("account_relay lookup outcome={outcome}"),
            );
            result
        })
    }

    fn publish<'a>(&'a self, packet: &'a SignedPacket) -> RecordFuture<'a, ()> {
        Box::pin(async move {
            check_packet_size(packet)?;
            let request = self
                .client
                .put(self.url(&packet.public_key()))
                .body(packet.to_relay_payload());
            let stored = matches!(exchange(request).await, Some((StatusCode::OK, _)));
            let outcome = if stored { "stored" } else { "unavailable" };
            emit(
                &mut std::io::stderr().lock(),
                format_args!("account_relay publish outcome={outcome}"),
            );
            stored.then_some(()).ok_or_else(unavailable)
        })
    }
}

/// The status and body of one request, or `None` when it failed, took over `REQUEST_LIMIT` or
/// answered more than `MAX_RELAY_BODY` bytes.
async fn exchange(request: RequestBuilder) -> Option<(StatusCode, Vec<u8>)> {
    let work = async {
        let mut response = request.send().await.ok()?;
        let status = response.status();
        let mut body = Vec::new();
        while let Some(chunk) = response.chunk().await.ok()? {
            if body.len().saturating_add(chunk.len()) > MAX_RELAY_BODY {
                return None;
            }
            body.extend_from_slice(&chunk);
        }
        Some((status, body))
    };
    tokio::time::timeout(REQUEST_LIMIT, work)
        .await
        .ok()
        .flatten()
}

fn unavailable() -> CoreError {
    CoreError::new(
        ErrorCode::RecordUnavailable,
        "account record relay unavailable",
    )
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use axum::{Router, http::StatusCode, routing::any};
    use pkarr::SignedPacket;

    use super::*;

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

    /// `app` on 127.0.0.1 under `/pkarr`; the relay base the client gets.
    async fn serve(app: Router) -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}/pkarr", listener.local_addr().unwrap());
        tokio::spawn(async move {
            axum::serve(listener, Router::new().nest("/pkarr", app))
                .await
                .unwrap()
        });
        base
    }

    /// A relay that answers every `/<z32>` with `status` and `body`.
    async fn answering(status: StatusCode, body: Vec<u8>) -> RelayBackend {
        let app = Router::new().route(
            "/{key}",
            any(move || {
                let body = body.clone();
                async move { (status, body) }
            }),
        );
        RelayBackend::new(&serve(app).await).unwrap()
    }

    #[tokio::test]
    async fn relay_payload_for_another_key_is_unavailable() {
        let signed = packet(1);
        let relay = answering(StatusCode::OK, signed.to_relay_payload().to_vec()).await;
        let Lookup::Found(found) = relay.lookup(owner(&signed)).await.unwrap() else {
            panic!("the signer's own packet was not found");
        };
        assert_eq!(found.as_bytes(), signed.as_bytes());
        let other = owner(&packet(2));
        assert_eq!(
            relay.lookup(other).await.unwrap_err().code,
            ErrorCode::RecordUnavailable
        );
    }

    #[tokio::test]
    async fn relay_404_is_completed_absent_and_5xx_is_unavailable() {
        crate::account::diagnostics::logged();
        let peer = owner(&packet(3));
        let absent = answering(StatusCode::NOT_FOUND, Vec::new()).await;
        assert!(matches!(
            absent.lookup(peer).await,
            Ok(Lookup::CompletedAbsent)
        ));
        for status in [
            StatusCode::BAD_GATEWAY,
            StatusCode::INTERNAL_SERVER_ERROR,
            StatusCode::TOO_MANY_REQUESTS,
            StatusCode::BAD_REQUEST,
        ] {
            let relay = answering(status, Vec::new()).await;
            assert_eq!(
                relay.lookup(peer).await.unwrap_err().code,
                ErrorCode::RecordUnavailable,
                "{status}"
            );
            assert_eq!(
                relay.publish(&packet(3)).await.unwrap_err().code,
                ErrorCode::RecordUnavailable,
                "{status}"
            );
        }
        let stored = answering(StatusCode::OK, Vec::new()).await;
        stored.publish(&packet(3)).await.unwrap();
        let logged = crate::account::diagnostics::logged();
        for line in [
            "account_relay lookup outcome=absent",
            "account_relay lookup outcome=unavailable",
        ] {
            assert!(
                logged.contains(&(log::Level::Info, "chat_account".to_owned(), line.to_owned())),
                "{line} not in {logged:?}"
            );
        }
    }

    #[tokio::test]
    async fn an_oversize_answer_is_unavailable() {
        let signed = packet(4);
        let mut body = signed.to_relay_payload().to_vec();
        body.resize(MAX_RELAY_BODY + 1, 0);
        let relay = answering(StatusCode::OK, body).await;
        assert_eq!(
            relay.lookup(owner(&signed)).await.unwrap_err().code,
            ErrorCode::RecordUnavailable
        );
    }

    #[tokio::test]
    async fn a_relay_that_never_answers_is_unavailable_within_its_limit() {
        let app = Router::new().route("/{key}", any(std::future::pending::<StatusCode>));
        let relay = RelayBackend::new(&serve(app).await).unwrap();
        let started = Instant::now();
        assert_eq!(
            relay.lookup(owner(&packet(5))).await.unwrap_err().code,
            ErrorCode::RecordUnavailable
        );
        assert!(
            started.elapsed() < Duration::from_secs(9),
            "{:?}",
            started.elapsed()
        );
    }

    #[tokio::test]
    async fn the_real_relay_stores_and_finds_a_packet() {
        let net = mainline::Testnet::builder(30).build().unwrap();
        let mut config = pkarr::dht::DhtConfig::default();
        config.bootstrap = Some(net.bootstrap.iter().map(|a| a.parse().unwrap()).collect());
        let app = record_relay::router(pkarr::dht::DhtClient::build(config).unwrap());
        let relay = RelayBackend::new(&serve(app).await).unwrap();
        let signed = packet(6);
        // A loaded runner can miss a local node's reply within its 2 s, and the relay then
        // answers 502: each step gets a few tries. What is tested is the answer once it comes.
        let lookup = async || {
            for _ in 0..2 {
                if let Ok(answer) = relay.lookup(owner(&signed)).await {
                    return answer;
                }
            }
            relay.lookup(owner(&signed)).await.unwrap()
        };
        assert!(matches!(lookup().await, Lookup::CompletedAbsent));
        let mut published = relay.publish(&signed).await;
        for _ in 0..2 {
            if published.is_ok() {
                break;
            }
            published = relay.publish(&signed).await;
        }
        published.unwrap();
        let Lookup::Found(found) = lookup().await else {
            panic!("the relay did not find what it stored");
        };
        assert_eq!(found.as_bytes(), signed.as_bytes());
    }

    #[test]
    fn answers_are_read_up_to_the_relay_body_limit() {
        assert_eq!(MAX_RELAY_BODY, record_relay::MAX_RELAY_BODY);
    }
}
