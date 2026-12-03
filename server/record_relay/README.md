# record_relay

The record relay (spec `docs/superpowers/specs/2026-11-29-first-publish-design.md`
section 4.1 C). A phone whose own DHT view is bad (a new install, a network
whose routers do not answer) publishes and looks up pkarr records here over
HTTP; the relay does it on its own server-mode DHT node, which keeps a warm
routing table. It keeps no state: every record lives on the DHT.

It listens on plain HTTP, on localhost by default. TLS belongs to the reverse
proxy: Caddy routes `/pkarr/*` here with the prefix removed, on the push
proxy's domain. The DHT node listens on UDP 6881 on every address.

## Build and run

```sh
cargo build --locked -p record_relay --release
# binary: target/release/record_relay
```

The server (the push proxy's 1 GB VM) takes the binary from CI: the
`push-proxy` job of every `ci` run uploads `record_relay-x86_64-linux` next to
the other two servers, built on Ubuntu 24.04 for x86_64. Download it from a
green run of `main` and copy it over:

```sh
gh run download <run-id> -n record_relay-x86_64-linux -D record_relay-bin
scp record_relay-bin/record_relay ubuntu@<server>:/tmp/record_relay
```

The push proxy's [`deploy/setup.sh`](../push_proxy/deploy/setup.sh) sets up all
three servers on the VM: the binary, the user `record-relay`, the systemd unit
below, the `/pkarr/*` route in the Caddyfile (in the
[queue server README](../queue_server/README.md#caddy)) and UDP 6881 in the VM
firewall. The Oracle Cloud security list (the VCN's ingress rules, outside the
VM) must also allow UDP 6881 from anywhere; the script cannot do that. Change
the unit here and in the script together. The script's last check fails
unless `https://<domain>/pkarr/check` answers `400`: only the relay answers a
key that is not one with `400`, so that proves Caddy routes `/pkarr/*` here.

Configuration is environment variables only. Errors name the variable, never
its value.

| Variable | Meaning |
|---|---|
| `RELAY_LISTEN` | HTTP listen address, default `127.0.0.1:8789` |
| `RELAY_DHT_PORT` | UDP port of the DHT node, default 6881 |
| `RELAY_TRUST_PROXY` | `1` only behind the reverse proxy: the per-client limit then uses the last `X-Forwarded-For` entry. Unset or `0`: the TCP peer |

## systemd

`/etc/systemd/system/record_relay.service`:

```ini
[Unit]
Description=ChatProject record relay
After=network-online.target
Wants=network-online.target

[Service]
User=record-relay
Group=record-relay
Environment=RELAY_LISTEN=127.0.0.1:8789
Environment=RELAY_DHT_PORT=6881
Environment=RELAY_TRUST_PROXY=1
ExecStart=/usr/local/bin/record_relay
Restart=on-failure
RestartSec=2
# The DHT node's stores are bounded by mainline (1,000 mutable and 1,000 immutable values,
# 2,000 info hashes of up to 500 peers); bodies are at most 1104 B.
MemoryMax=128M
MemorySwapMax=0
# The relay writes nothing; let it write nothing.
ProtectSystem=strict
ProtectHome=true
PrivateTmp=true
PrivateDevices=true
NoNewPrivileges=true
ProtectKernelTunables=true
ProtectKernelModules=true
ProtectControlGroups=true
RestrictAddressFamilies=AF_INET AF_INET6 AF_UNIX
LockPersonality=true
MemoryDenyWriteExecute=true

[Install]
WantedBy=multi-user.target
```

```sh
journalctl -u record_relay -f   # the request lines
```

A restart loses the in-memory rate buckets and the DHT routing table, which
the node fills again from mainline's default bootstrap nodes.

## HTTP

The contract of a pkarr relay. `<z32>` is the record's public key in
z-base-32, exactly 52 characters.

| Request | Answers |
|---|---|
| `PUT /<z32>`, body `SignedPacket::to_relay_payload()` (signature, seq, DNS packet) | `200` stored on at least one DHT node; `400` key, signature or format wrong (the packet must be signed by the key in the path); `413` body over 1104 B; `429`; `502` the DHT did not store it (no node, an older seq than the DHT holds, 7 s passed, or 64 requests were already waiting on the DHT) |
| `GET /<z32>` | `200` with the most recent packet's payload; `400` key wrong; `404` the nodes that answered hold none; `429`; `502` the DHT did not answer within 7 s, or 64 requests were already waiting on the DHT |

The same packet put again is `200` again and changes nothing. The client
trusts the relay no more than one DHT node: it checks every packet's
signature and seq itself.

## Limits and log

- 30 requests a minute, burst 10, per client (an IPv4 address or an IPv6 /64),
  `PUT` and `GET` together, taken before the body is read. Buckets are in
  memory and start full after a restart.
- Each request ends within 7 s, before the client's own 8 s limit. A `GET`
  whose full query is still running at 7 s answers the first packet it found.
- At most 64 requests waiting on the DHT at once across all clients
  (`MAX_DHT_CALLS`); one more is `502` at once.
- At most 1,024 open connections (`http_guard`'s default); one more is closed
  at once.

The log (stderr) has time, method, status and elapsed ms per request. Never a
key, packet, path or IP.

## Tests

```sh
cargo test --locked -p record_relay
```

`tests/relay.rs` drives the router in memory against 30 local DHT nodes
(`mainline::Testnet`), and against a DHT whose only node never answers.
