/// An iroh relay on 127.0.0.1 serving TLS with a certificate made for this run, and the URL a
/// device reaches it by: the name `localhost`, as an invite or a pairing QR may carry one (never
/// an IP). Endpoints bound on the local profile with that URL trust the certificate. The relay
/// stops when this is dropped.
struct LocalRelay {
    _server: iroh_relay::server::Server,
    url: iroh::RelayUrl,
}

async fn local_relay() -> LocalRelay {
    use iroh_relay::server::{CertConfig, RelayConfig, Server, ServerConfig, TlsConfig};
    let loopback = std::net::Ipv4Addr::LOCALHOST;
    let (roots, server_config) = iroh_relay::server::testing::self_signed_tls_certs_and_config();
    let mut relay = RelayConfig::new((loopback, 0));
    relay.tls = Some(TlsConfig::new((loopback, 0), CertConfig::Manual { server_config }));
    let mut config = ServerConfig::default();
    config.relay = Some(relay);
    let server = Server::spawn(config).await.unwrap();
    let port = server.https_addr().unwrap().port();
    let url: iroh::RelayUrl = format!("https://localhost:{port}").parse().unwrap();
    chat_core::transport::trust_local_relay_for_test(
        url.clone(),
        iroh::tls::CaTlsConfig::custom_roots(roots),
    );
    LocalRelay {
        _server: server,
        url,
    }
}
