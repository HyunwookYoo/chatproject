//! The relay's HTTP contract through the real router, on local DHT nodes.

use std::net::SocketAddr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use axum::Router;
use axum::body::{Body, Bytes};
use axum::extract::ConnectInfo;
use axum::http::{Request, StatusCode};
use http_body_util::BodyExt;
use pkarr::dht::{DhtClient, DhtConfig};
use pkarr::{Keypair, SignedPacket};
use record_relay::{MAX_RELAY_BODY, Relay, router};
use tower::ServiceExt;

const PEER: [u8; 4] = [192, 0, 2, 10];

fn dht_on(bootstrap: &[String]) -> DhtClient {
    let mut config = DhtConfig::default();
    config.bootstrap = Some(bootstrap.iter().map(|a| a.parse().unwrap()).collect());
    // Not the default 0.0.0.0:6881: on Windows a testnet node on 127.0.0.1:6881 takes its replies.
    config.bind_address = Some(std::net::Ipv4Addr::LOCALHOST);
    config.port = Some(0);
    DhtClient::build(config).unwrap()
}

/// 30 seeded nodes: every publish and lookup reaches its closest nodes.
fn healthy() -> mainline::Testnet {
    mainline::Testnet::builder(30).build().unwrap()
}

fn packet(seed: u8) -> SignedPacket {
    SignedPacket::builder()
        .txt(
            "_account".try_into().unwrap(),
            "first-publish".try_into().unwrap(),
            30,
        )
        .sign(&Keypair::from_secret_key(&[seed; 32]))
        .unwrap()
}

async fn call_from(
    app: &Router,
    peer: [u8; 4],
    method: &str,
    path: &str,
    body: impl Into<Body>,
) -> (StatusCode, Bytes) {
    let mut request = Request::builder()
        .method(method)
        .uri(path)
        .body(body.into())
        .unwrap();
    request
        .extensions_mut()
        .insert(ConnectInfo(SocketAddr::from((peer, 40_000))));
    let response = app.clone().oneshot(request).await.unwrap();
    let status = response.status();
    (
        status,
        response.into_body().collect().await.unwrap().to_bytes(),
    )
}

async fn put(app: &Router, key: &str, body: impl Into<Body>) -> StatusCode {
    call_from(app, PEER, "PUT", &format!("/{key}"), body)
        .await
        .0
}

async fn get(app: &Router, key: &str) -> (StatusCode, Bytes) {
    call_from(app, PEER, "GET", &format!("/{key}"), Body::empty()).await
}

#[tokio::test]
async fn put_then_get_returns_the_same_payload() {
    let net = healthy();
    let app = router(dht_on(&net.bootstrap));
    let packet = packet(1);
    let key = packet.public_key().to_z32();
    assert_eq!(
        put(&app, &key, packet.to_relay_payload()).await,
        StatusCode::OK
    );
    let (status, body) = get(&app, &key).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, packet.to_relay_payload());
}

#[tokio::test]
async fn the_same_packet_put_again_is_200_and_still_found() {
    let net = healthy();
    let app = router(dht_on(&net.bootstrap));
    let packet = packet(2);
    let key = packet.public_key().to_z32();
    for _ in 0..3 {
        assert_eq!(
            put(&app, &key, packet.to_relay_payload()).await,
            StatusCode::OK
        );
    }
    assert_eq!(get(&app, &key).await.1, packet.to_relay_payload());
}

#[tokio::test]
async fn put_with_a_bad_signature_is_400_and_stores_nothing() {
    let net = healthy();
    let app = router(dht_on(&net.bootstrap));
    let packet = packet(3);
    let key = packet.public_key().to_z32();
    let mut payload = packet.to_relay_payload().to_vec();
    // The payload starts with the 64-byte signature.
    payload[0] ^= 1;
    assert_eq!(put(&app, &key, payload).await, StatusCode::BAD_REQUEST);
    assert_eq!(get(&app, &key).await.0, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn put_under_another_key_is_400() {
    let net = healthy();
    let app = router(dht_on(&net.bootstrap));
    let signed = packet(4);
    let other = packet(5).public_key().to_z32();
    assert_eq!(
        put(&app, &other, signed.to_relay_payload()).await,
        StatusCode::BAD_REQUEST
    );
    assert_eq!(get(&app, &other).await.0, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn get_unknown_key_is_404() {
    let net = healthy();
    let app = router(dht_on(&net.bootstrap));
    let (status, body) = get(&app, &packet(6).public_key().to_z32()).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert!(body.is_empty());
}

#[tokio::test]
async fn oversize_body_is_413() {
    let app = router(dht_on(&[]));
    let key = packet(7).public_key().to_z32();
    assert_eq!(
        put(&app, &key, vec![0u8; MAX_RELAY_BODY + 1]).await,
        StatusCode::PAYLOAD_TOO_LARGE
    );
    // At the bound the body is read, and is not a signed packet.
    assert_eq!(
        put(&app, &key, vec![0u8; MAX_RELAY_BODY]).await,
        StatusCode::BAD_REQUEST
    );
}

#[tokio::test]
async fn malformed_key_is_400() {
    let app = router(dht_on(&[]));
    let payload = packet(8).to_relay_payload();
    let valid = packet(8).public_key().to_z32();
    assert_eq!(valid.len(), 52);
    for key in [
        "abc".to_owned(),
        // 53 characters.
        format!("{valid}y"),
        // 52 characters, but `0`, `l`, `v` and `2` are not in z-base-32.
        format!("0l{}", &valid[2..]),
        // Not even a key's 52 characters: a URL the lenient parser would take.
        format!("pk:{valid}"),
    ] {
        assert_eq!(
            get(&app, &key).await.0,
            StatusCode::BAD_REQUEST,
            "GET {key}"
        );
        assert_eq!(
            put(&app, &key, payload.clone()).await,
            StatusCode::BAD_REQUEST,
            "PUT {key}"
        );
    }
}

#[tokio::test]
async fn dht_without_answering_nodes_is_502() {
    // A bound socket that never answers.
    let silent = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
    let app = router(dht_on(&[silent.local_addr().unwrap().to_string()]));
    let packet = packet(9);
    let key = packet.public_key().to_z32();
    assert_eq!(
        put(&app, &key, packet.to_relay_payload()).await,
        StatusCode::BAD_GATEWAY
    );
    assert_eq!(get(&app, &key).await.0, StatusCode::BAD_GATEWAY);
}

#[tokio::test]
async fn a_full_relay_answers_502_at_once() {
    // One DHT call at a time, and the first never ends early: its only node never answers.
    let silent = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
    let mut relay = Relay::new(dht_on(&[silent.local_addr().unwrap().to_string()]));
    relay.max_dht_calls = 1;
    let app = relay.router();
    let path = format!("/{}", packet(11).public_key().to_z32());
    let first = tokio::spawn({
        let app = app.clone();
        let path = path.clone();
        async move { call_from(&app, PEER, "GET", &path, Body::empty()).await.0 }
    });
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    // Another client: the cap is across clients, not per client.
    let started = std::time::Instant::now();
    let (status, _) = call_from(&app, [192, 0, 2, 11], "GET", &path, Body::empty()).await;
    assert_eq!(status, StatusCode::BAD_GATEWAY);
    // A call that reached the silent node would wait at least its 2 s request timeout.
    assert!(
        started.elapsed() < std::time::Duration::from_secs(1),
        "{:?}",
        started.elapsed()
    );
    assert_eq!(first.await.unwrap(), StatusCode::BAD_GATEWAY);
}

#[tokio::test]
async fn one_dht_call_at_a_time_serves_calls_in_turn() {
    let net = healthy();
    let mut relay = Relay::new(dht_on(&net.bootstrap));
    relay.max_dht_calls = 1;
    let app = relay.router();
    let packet = packet(12);
    let key = packet.public_key().to_z32();
    assert_eq!(
        put(&app, &key, packet.to_relay_payload()).await,
        StatusCode::OK
    );
    for _ in 0..2 {
        assert_eq!(get(&app, &key).await.0, StatusCode::OK);
    }
}

fn fake_clock(relay: &mut Relay) -> Arc<AtomicU64> {
    let now = Arc::new(AtomicU64::new(1_800_000_000_000));
    let read = now.clone();
    relay.clock = Arc::new(move || read.load(Ordering::SeqCst));
    now
}

#[tokio::test]
async fn thirty_first_request_in_a_minute_is_429() {
    let mut relay = Relay::new(dht_on(&[]));
    let now = fake_clock(&mut relay);
    let app = relay.router();
    // Requests the limit counts, without a DHT call behind them.
    let request = |peer| call_from(&app, peer, "GET", "/abc", Body::empty());
    // A burst of 10, then one more every 2 s: 30 requests within 40 s.
    for _ in 0..10 {
        assert_eq!(request(PEER).await.0, StatusCode::BAD_REQUEST);
    }
    assert_eq!(request(PEER).await.0, StatusCode::TOO_MANY_REQUESTS);
    for _ in 0..20 {
        now.fetch_add(2_000, Ordering::SeqCst);
        assert_eq!(request(PEER).await.0, StatusCode::BAD_REQUEST);
    }
    assert_eq!(request(PEER).await.0, StatusCode::TOO_MANY_REQUESTS);
    // The limit is per client.
    assert_eq!(request([192, 0, 2, 11]).await.0, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn behind_the_proxy_the_limit_is_per_forwarded_client() {
    let mut relay = Relay::new(dht_on(&[]));
    relay.trust_proxy = true;
    fake_clock(&mut relay);
    let app = relay.router();
    let from = |client: &'static str| {
        let mut request = Request::get("/abc")
            .header("x-forwarded-for", client)
            .body(Body::empty())
            .unwrap();
        request
            .extensions_mut()
            .insert(ConnectInfo(SocketAddr::from(([127, 0, 0, 1], 40_000))));
        let app = app.clone();
        async move { app.oneshot(request).await.unwrap().status() }
    };
    for _ in 0..10 {
        assert_eq!(from("198.51.100.1").await, StatusCode::BAD_REQUEST);
    }
    assert_eq!(from("198.51.100.1").await, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(from("198.51.100.2").await, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn log_lines_hold_method_status_and_time_only() {
    let net = healthy();
    let mut relay = Relay::new(dht_on(&net.bootstrap));
    let lines = Arc::new(Mutex::new(Vec::<String>::new()));
    let sink = lines.clone();
    relay.log = Arc::new(move |line| sink.lock().unwrap().push(line.to_owned()));
    let app = relay.router();
    let packet = packet(10);
    let key = packet.public_key().to_z32();
    assert_eq!(
        put(&app, &key, packet.to_relay_payload()).await,
        StatusCode::OK
    );
    assert_eq!(get(&app, &key).await.0, StatusCode::OK);
    assert_eq!(get(&app, "abc").await.0, StatusCode::BAD_REQUEST);

    let lines = lines.lock().unwrap().clone();
    assert_eq!(lines.len(), 3, "{lines:?}");
    for (line, (method, status)) in lines.iter().zip([("PUT", 200), ("GET", 200), ("GET", 400)]) {
        assert!(
            line.contains(&format!("method={method} status={status} ms=")),
            "{line}"
        );
        assert!(!line.contains(&key) && !line.contains("abc"), "{line}");
        assert!(!line.contains("192.0.2"), "{line}");
    }
}
