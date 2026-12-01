//! `record_relay`: plain HTTP on `RELAY_LISTEN` and a server-mode DHT node on
//! UDP `RELAY_DHT_PORT`; TLS is the reverse proxy's job. Configuration: see
//! `Config` and README.md.

use std::process::ExitCode;

use http_guard::{ServeLimits, serve};
use pkarr::dht::{DhtClient, DhtConfig};
use record_relay::{Config, Relay};

#[tokio::main]
async fn main() -> ExitCode {
    let config = match Config::from_env() {
        Ok(config) => config,
        Err(e) => {
            eprintln!("record_relay: {e}");
            return ExitCode::FAILURE;
        }
    };
    let mut dht_config = DhtConfig::default();
    dht_config.server_mode = true;
    dht_config.port = Some(config.dht_port);
    let dht = match DhtClient::build(dht_config) {
        Ok(dht) => dht,
        Err(e) => {
            eprintln!(
                "record_relay: cannot open the DHT on UDP {}: {e}",
                config.dht_port
            );
            return ExitCode::FAILURE;
        }
    };
    let listener = match tokio::net::TcpListener::bind(config.listen).await {
        Ok(listener) => listener,
        Err(e) => {
            eprintln!("record_relay: cannot listen on {}: {e}", config.listen);
            return ExitCode::FAILURE;
        }
    };
    let mut relay = Relay::new(dht);
    relay.trust_proxy = config.trust_proxy;
    // Bodies are at most 1104 B, so the default connection cap bounds memory well below the
    // unit's MemoryMax.
    serve(listener, relay.router(), ServeLimits::default()).await;
    ExitCode::SUCCESS
}
