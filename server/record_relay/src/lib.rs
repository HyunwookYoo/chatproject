//! Record relay (first-publish spec 4.1 C): publishes and resolves pkarr
//! records on the DHT over HTTP, for a phone whose own DHT view is bad. The
//! relay trusts nothing it is sent: a `PUT` body must be signed by the key in
//! its path, and the client checks every answer's signature again.

mod app;
mod config;
mod limit;
mod log;

pub use app::{Clock, MAX_DHT_CALLS, MAX_RELAY_BODY, Relay, router};
pub use config::{Config, ConfigError};
pub use limit::Limits;
pub use log::{LogSink, stderr_sink};
