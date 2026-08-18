# Services

Two processes. Neither can read session content.

## `stream-api` — control plane

Devices, pairing mailbox, presence, signaling. State lives in one JSON file plus
in-memory maps for things that describe live connections.

```bash
cargo run -p stream-api -- \
  --bind 0.0.0.0:8080 \
  --data-dir ./data \
  --relay-addr <public-relay-host>:4443 \
  --relay-server-name stream-relay \
  --relay-cert ./relay-certs/cert.der   # development pinning only
```

On first run it creates `./data/service.key`, the Ed25519 identity that signs
relay grants, and logs its public key. Endpoints are documented in
[docs/service-api.md](../docs/service-api.md).

## `stream-relay` — opaque forwarder

Verifies service-signed grants, pairs the two roles of a session, then copies
QUIC streams and datagrams between them. One inbound stream becomes one outbound
stream with its own task, so channel independence survives the relay.

```bash
cargo run -p stream-relay -- \
  --bind 0.0.0.0:4443 \
  --service-key-file ./data/service.key \
  --self-signed-dir ./relay-certs
```

In production give it a real certificate and only the public key:

```bash
cargo run -p stream-relay -- \
  --cert /etc/ssl/relay.pem --key /etc/ssl/relay.key \
  --service-public <base64url-from-api-startup-log>
```

Limits: `--max-sessions-per-device` (default 8) and `--session-byte-quota`
(default unlimited).

## Tests

```bash
cargo test -p stream-api -p stream-relay
```
