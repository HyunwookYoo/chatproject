//! Relay memory: the relay each device this account keeps was last reached through
//! (`message::relay_store`), so the first dial to it after a restart goes there at once. Read
//! back after each lifecycle that loaded the account, and written when a session this device
//! dialed runs through a relay other than the one stored for its device. Both run in spawned
//! tasks whose results come back as `RelayEvent`s. The rows are a cache that sessions rebuild,
//! so a failed read or write leaves out what it could not read or write and locks nothing.
//!
//! The relay is learned only from a session this device dialed: iroh names a path by the relay
//! that carries it, and the dialer sends to the relay its peer is homed on. A session that came
//! in is carried by the relay the dialer sent to, which is this device's own.
use super::*;
use crate::account::connection::Input;
use crate::message::relay_store;
use crate::message::store::{MessageDbOp, MessageDbReply};
use iroh::{EndpointId, RelayUrl, TransportAddr};
use std::collections::{BTreeMap, BTreeSet};

/// A relay read or write came back.
pub(crate) enum RelayEvent {
    /// The stored relays, by transport key, read under the ticket.
    Loaded(u64, Result<Vec<([u8; 32], String)>, CoreError>),
    /// The relay of a device written (`true`), or not as no device this account keeps (`false`).
    Stored(EndpointId, RelayUrl, Result<bool, CoreError>),
}

/// The relay among `paths` (a session's open paths), if an invite could carry it
/// (`invite::relay_hint`: HTTPS and a host name, never an IP).
fn session_relay(paths: impl IntoIterator<Item = TransportAddr>) -> Option<RelayUrl> {
    let relay = paths.into_iter().find_map(|path| match path {
        TransportAddr::Relay(url) => Some(url),
        _ => None,
    });
    crate::account::invite::relay_hint(relay)?.parse().ok()
}

impl Manager {
    /// The transport keys of the devices `state` keeps (`relay_store::kept`).
    fn relays_kept(&self, state: Option<&AccountState>) -> BTreeSet<[u8; 32]> {
        match state {
            Some(AccountState::Active(local)) => {
                relay_store::kept(local, |peer| self.may_share_group(peer)).collect()
            }
            _ => BTreeSet::new(),
        }
    }

    /// Reads the stored relays back, after a lifecycle that loaded the account.
    pub(super) fn relays_load(&mut self) {
        let (Ok(request), Ok(repo)) = (self.ready(), self.message_repo()) else {
            return;
        };
        let input = self.auth.send.clone();
        tokio::spawn(async move {
            let result = repo.operation(MessageDbOp::Relays).await.and_then(|reply| match reply {
                MessageDbReply::Relays(rows) => Ok(rows),
                _ => Err(unavailable(ErrorCode::InvalidMessage)),
            });
            let _ = input
                .send(Input::Relay(RelayEvent::Loaded(request.ticket, result)))
                .await;
        });
    }

    /// A session this device dialed is up: if it runs through another relay than the one stored
    /// for its device, and this account keeps that device, the relay is stored.
    pub(super) fn relay_seen(&mut self, conn: &iroh::endpoint::Connection) {
        let id = conn.remote_id();
        let paths = conn.paths();
        let Some(relay) = session_relay(paths.iter().map(|path| path.remote_addr().clone()))
        else {
            return;
        };
        if self.auth.relays.get(&id) == Some(&relay) {
            return;
        }
        let (Ok(_), Ok(local), Ok(repo)) = (self.ready(), self.local(), self.message_repo()) else {
            return;
        };
        let shares = |peer| self.may_share_group(peer);
        if !relay_store::kept(local, shares).any(|key| key == *id.as_bytes()) {
            return;
        }
        self.auth.relays.insert(id, relay.clone());
        self.relays_publish();
        let input = self.auth.send.clone();
        let op = MessageDbOp::RelaySeen(*id.as_bytes(), relay.to_string());
        tokio::spawn(async move {
            let result = repo.operation(op).await.and_then(|reply| match reply {
                MessageDbReply::RelayStored(stored) => Ok(stored),
                _ => Err(unavailable(ErrorCode::InvalidMessage)),
            });
            let _ = input
                .send(Input::Relay(RelayEvent::Stored(id, relay, result)))
                .await;
        });
    }

    pub(super) fn relay_event(&mut self, event: RelayEvent) {
        match event {
            RelayEvent::Loaded(ticket, result) => {
                let Ok(request) = self.ready() else {
                    return;
                };
                if request.ticket != ticket {
                    return;
                }
                // A failed read leaves the dials to the address lookup, as before any row was
                // stored; the next operation on account or message data reports a broken database.
                let mut relays: BTreeMap<EndpointId, RelayUrl> = result
                    .unwrap_or_default()
                    .into_iter()
                    .filter_map(|(key, relay)| {
                        Some((EndpointId::from_bytes(&key).ok()?, relay.parse().ok()?))
                    })
                    .collect();
                // A relay learned since this read went out is newer than the row it read.
                relays.append(&mut self.auth.relays);
                let keep = self.relays_kept(self.state.as_ref());
                relays.retain(|id, _| keep.contains(id.as_bytes()));
                self.auth.relays = relays;
                self.relays_publish();
            }
            RelayEvent::Stored(id, relay, result) => {
                // Not stored: the next session with the device writes it again. A failed write
                // is not reported: nothing depends on the row.
                if !matches!(result, Ok(true)) && self.auth.relays.get(&id) == Some(&relay) {
                    self.auth.relays.remove(&id);
                    self.relays_publish();
                }
            }
        }
    }

    /// `state` was committed: the relays of devices it no longer keeps are gone with that commit
    /// (`relay_store::prune`), and go here too.
    pub(super) fn relays_committed(&mut self, state: &AccountState) {
        let keep = self.relays_kept(Some(state));
        let before = self.auth.relays.len();
        self.auth.relays.retain(|id, _| keep.contains(id.as_bytes()));
        if self.auth.relays.len() != before {
            self.relays_publish();
        }
    }

    /// The transport dials each device by its stored relay from now on.
    fn relays_publish(&self) {
        self.shared.network.stored_relays(self.auth.relays.clone());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn relay(url: &str) -> TransportAddr {
        TransportAddr::Relay(url.parse().unwrap())
    }

    #[test]
    fn a_session_relay_is_kept_only_as_an_https_host_name() {
        let direct = TransportAddr::Ip("203.0.113.7:4433".parse().unwrap());
        let host = |paths: Vec<TransportAddr>| session_relay(paths).map(|url| url.to_string());
        assert_eq!(
            host(vec![direct.clone(), relay("https://aps1-1.relay.n0.iroh.link./")]),
            Some("https://aps1-1.relay.n0.iroh.link./".into())
        );
        assert_eq!(
            host(vec![relay("https://localhost:4443")]),
            Some("https://localhost:4443/".into())
        );
        for refused in [
            vec![],
            vec![direct],
            vec![relay("https://203.0.113.7/")],
            vec![relay("https://[2001:db8::1]:443/")],
            vec![relay("http://relay.example/")],
        ] {
            assert_eq!(host(refused.clone()), None, "{refused:?}");
        }
    }

    /// The relay a session names is the one the peer's device is homed on, so the peer picks it.
    /// Every one `session_relay` takes is a row `device_relay` holds (its CHECK: `https://`, 9 to
    /// 256 bytes) and reads back as the same URL, so no relay a contact picks makes the write
    /// fail: at the 256-byte bound, with a trailing dot, a port, upper case, a non-ASCII or
    /// punycode host, a query.
    #[test]
    fn every_relay_a_session_names_is_a_row_the_table_holds() {
        let c = rusqlite::Connection::open_in_memory().unwrap();
        c.execute_batch(include_str!("../../storage/schema.sql")).unwrap();
        // "https://relay.example/" and a path that brings the URL to `len` bytes.
        let long = |len: usize| format!("https://relay.example/{}", "p".repeat(len - 22));
        let labels = |len: usize| {
            let host = vec!["a".repeat(49); 5].join(".");
            format!("https://{}/", &host[..len - 9])
        };
        let mut urls: Vec<String> = [
            "https://a",
            "HTTPS://RELAY.EXAMPLE/",
            "https://relay.example./",
            "https://relay.example:4443/",
            "https://relay.example:443/",
            "https://릴레이.example/",
            "https://xn--ox6bz9h1ra.example/",
            "https://relay.example/경로?x=y z",
        ]
        .map(String::from)
        .into();
        urls.extend((250..=258).flat_map(|len| [long(len), labels(len)]));
        urls.push(format!("https://{}.example/", "릴".repeat(300)));
        let mut kept = Vec::new();
        for (n, url) in urls.iter().enumerate() {
            let Some(taken) = session_relay(vec![relay(url)]) else {
                continue;
            };
            let (key, row) = ([n as u8; 32], taken.to_string());
            c.execute("INSERT INTO device_relay VALUES(?1,?2)", rusqlite::params![key.as_slice(), row])
                .unwrap_or_else(|e| panic!("{url} as {row}: {e}"));
            let read: String = c
                .query_row("SELECT relay FROM device_relay WHERE transport=?1", [key.as_slice()], |r| r.get(0))
                .unwrap();
            assert_eq!(read.parse::<RelayUrl>().unwrap(), taken, "{url}");
            kept.push(row.len());
        }
        // Only the URLs past 256 bytes, and the non-ASCII host whose punycode is, were refused.
        assert_eq!(kept.len(), urls.len() - 2 * 2 - 1, "{kept:?}");
        assert_eq!(kept.iter().max(), Some(&256));
    }
}
