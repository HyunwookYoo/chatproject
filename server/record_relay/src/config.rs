//! Configuration from environment variables only.
//!
//! | Variable | Meaning |
//! |---|---|
//! | `RELAY_LISTEN` | HTTP listen address, default `127.0.0.1:8789` (plain HTTP; TLS is the reverse proxy's job) |
//! | `RELAY_DHT_PORT` | UDP port of the server-mode DHT node, default 6881 |
//! | `RELAY_TRUST_PROXY` | `1`: the per-client limit uses the last `X-Forwarded-For` entry (set only behind Caddy, which appends the real peer). Unset or `0`: the TCP peer |
//!
//! Errors name the variable, never its value.

use std::fmt;
use std::net::SocketAddr;

const DEFAULT_LISTEN: &str = "127.0.0.1:8789";
const DEFAULT_DHT_PORT: u16 = 6881;

#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Config {
    pub listen: SocketAddr,
    pub dht_port: u16,
    pub trust_proxy: bool,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ConfigError {
    Invalid(&'static str),
}

impl fmt::Display for ConfigError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ConfigError::Invalid(name) => write!(f, "{name} is invalid"),
        }
    }
}

impl std::error::Error for ConfigError {}

impl Config {
    pub fn from_env() -> Result<Self, ConfigError> {
        Self::from_lookup(|name| std::env::var(name).ok())
    }

    /// `from_env` with the variables read through `get`.
    pub fn from_lookup(get: impl Fn(&str) -> Option<String>) -> Result<Self, ConfigError> {
        let listen = get("RELAY_LISTEN")
            .unwrap_or_else(|| DEFAULT_LISTEN.to_owned())
            .parse()
            .map_err(|_| ConfigError::Invalid("RELAY_LISTEN"))?;
        let dht_port = match get("RELAY_DHT_PORT") {
            None => DEFAULT_DHT_PORT,
            Some(v) => match v.parse() {
                Ok(port) if port != 0 => port,
                _ => return Err(ConfigError::Invalid("RELAY_DHT_PORT")),
            },
        };
        let trust_proxy = match get("RELAY_TRUST_PROXY").as_deref() {
            None | Some("0") => false,
            Some("1") => true,
            Some(_) => return Err(ConfigError::Invalid("RELAY_TRUST_PROXY")),
        };
        Ok(Config {
            listen,
            dht_port,
            trust_proxy,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn load(vars: &[(&str, &str)]) -> Result<Config, ConfigError> {
        let map: HashMap<String, String> = vars
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect();
        Config::from_lookup(|name| map.get(name).cloned())
    }

    #[test]
    fn empty_config_uses_defaults() {
        let c = load(&[]).unwrap();
        assert_eq!(c.listen, "127.0.0.1:8789".parse().unwrap());
        assert_eq!(c.dht_port, 6881);
        assert!(!c.trust_proxy);
    }

    #[test]
    fn values_are_read() {
        let c = load(&[
            ("RELAY_LISTEN", "0.0.0.0:9000"),
            ("RELAY_DHT_PORT", "16881"),
            ("RELAY_TRUST_PROXY", "1"),
        ])
        .unwrap();
        assert_eq!(c.listen, "0.0.0.0:9000".parse().unwrap());
        assert_eq!(c.dht_port, 16881);
        assert!(c.trust_proxy);
    }

    #[test]
    fn bad_values_name_the_variable_only() {
        for (name, value) in [
            ("RELAY_LISTEN", "nowhere:1"),
            ("RELAY_DHT_PORT", "0"),
            ("RELAY_DHT_PORT", "65536"),
            ("RELAY_DHT_PORT", "udp"),
            ("RELAY_TRUST_PROXY", "yes"),
        ] {
            let err = load(&[(name, value)]).unwrap_err();
            assert_eq!(err, ConfigError::Invalid(name));
            assert!(!err.to_string().contains(value));
        }
    }
}
