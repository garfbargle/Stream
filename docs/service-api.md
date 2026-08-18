# Service API (control plane)

One deployable, `services/api` (axum + SQLite), with modules `device`, `pairing`, `presence`, `signaling`. `services/relay` is a separate QUIC process that only verifies `RelayGrant`s. Devices talk to the API over HTTPS + WebSocket; nothing here ever sees session payloads.

## Authentication

Every device request carries `Authorization: Device <base64url(cbor(DeviceAuth))>` (see `stream_crypto::token::DeviceAuth`): Ed25519 signature over a fresh timestamp+nonce. The API verifies signature, ±60 s freshness, and rejects nonce reuse (nonce cache, 5 min). The `DeviceId` = BLAKE3(pubkey) is the principal. No accounts are required for the first vertical slice; an optional account layer can later *own* device ids without changing anything below.

## Device

| Method | Path | Body → Reply |
|---|---|---|
| POST | `/v1/devices/register` | `{name, platform, kind: "host"\|"client", version}` → `{device_id}` (idempotent upsert) |
| GET | `/v1/devices/me` | → device record |
| DELETE | `/v1/devices/me` | unregister |

## Pairing (mailbox)

| Method | Path | Body → Reply |
|---|---|---|
| POST | `/v1/pair/start` (host) | `{}` → `{session_id (hex16), code ("483910"), expires_in_secs}` |
| POST | `/v1/pair/claim` (client) | `{code}` → `{session_id, host: {device_id, name, platform}}` — code destroyed on success; 404 unknown/expired, 429 rate-limited |
| WS | `/v1/pair/{session_id}/ws?role=host\|client` | binary frames = `PairMsg` CBOR, relayed verbatim to the other role. Server closes both sockets when either sends `Done`/`Abort` or on expiry. |
| DELETE | `/v1/pair/{session_id}` | cancel |

The API only checks that the WS device is the session's host / claimant. It never parses `PairMsg` beyond the enum tag needed to know when to tear down.

## Presence

Hosts hold a WebSocket `GET /v1/presence/ws`. Text frames JSON:

```
host → api : {"t":"hello","name":..,"platform":..,"caps":{...},"candidates":{"addrs":[...]}}
host → api : {"t":"ping"}                         every 20 s
api → host  : {"t":"pong","reflexive":"1.2.3.4:5000"}   (observed UDP addr comes from the relay STUN-lite; here we return the WS peer IP)
api → host  : {"t":"offer", ...}                   (see signaling)
```

Presence state per host: `online` while the socket is open, else `offline`; `last_seen`. Clients poll `GET /v1/computers` → list of paired hosts with `{device_id, name, platform, online, last_seen, caps}`. Pairing records ownership: the API stores `(client_id, host_id)` rows written when the pairing WS observes `Done` (the API is *told* the pairing succeeded by both sockets sending `Done`; the cryptographic pairing is between the devices).

`GET /v1/computers` also accepts long-poll `?wait=25` returning early on presence change.

## Signaling

Client wants to connect to host H:

```
POST /v1/sessions        {host: H, candidates: {addrs:[..]}}
  → {session_id, relay: {addr, server_name, cert_pin_der?}, grant: <RelayGrant cbor b64>,
     host_candidates: {addrs:[..], reflexive}, }        (202 if host offline → 409)
```

The API pushes to the host's presence socket:

```
{"t":"offer","session_id":..,"client":{device_id,name,platform},
 "candidates":{...},"relay":{addr,server_name,cert_pin_der?},"grant":"<b64 cbor>"}
```

The host answers on the presence socket:

```
{"t":"answer","session_id":..,"accept":true,"candidates":{"addrs":[..],"reflexive":..}}
```

The client learns the host answer via `GET /v1/sessions/{id}?wait=10` (long-poll) → `{state:"answered"|"pending"|"rejected", host_candidates}`. Both sides then race `transport::direct::punch` (2 s) against `transport::relay::attach`; whichever link completes first is used, direct preferred if it lands within 1.5 s of relay.

Authorization: the API only creates a session if `(client, host)` is a paired row and the host is online. The relay grant is signed with the service identity (`RelayGrant::issue`); host and client each get their own grant (`role`) for the same `session_id`, expiring in 60 s.

The relay's public key is served at `GET /v1/relay/info` → `{addr, server_name, cert_pin_der (b64, dev only), service_public (b64)}`.

## Relay (`services/relay`)

QUIC, ALPN `stream-relay/1`. First bidi stream from a peer: `[u16 len][RelayGrant cbor]`; relay verifies against the service public key and expiry, replies `0x01`. When both roles for a session are attached, sends `0x02` to both, then:

* every uni stream A opens → relay opens a uni stream to B and copies bytes (streams are independent; per-stream copy tasks; the first byte is passed through untouched — the relay does not care that it is a channel id).
* every datagram from A → sent to B (dropped if B's datagram buffer is full — never queued).
* connection close on either side closes the other; a re-attach with a fresh grant creates a new pairing.

Limits: per-session byte counters, per-device concurrent session cap, idle timeout 30 s. The relay never decrypts and needs no database.

## Errors

JSON `{error: "code", message}` with conventional HTTP statuses. Unknown fields are ignored everywhere.
