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

## Pairing

Two flows, differing only in which side issues the code. Both end in the same
mailbox running the same `PairMsg` transaction, because the PAKE roles are
fixed by device kind rather than by who issued the code.

### Host code — the host shows six digits, the client claims them

| Method | Path | Body → Reply |
|---|---|---|
| POST | `/v1/pair/start` (host) | `{}` → `{session_id (hex16), code ("483910"), expires_in_secs}` |
| POST | `/v1/pair/claim` (client) | `{code}` → `{session_id, host: {device_id, name, platform}}` — code destroyed on success; 404 unknown/expired, 429 rate-limited |
| DELETE | `/v1/pair/{session_id}` | cancel |

### Enrollment — the client issues a code, the host claims it

For a phone that owns no computers yet: there is no host to read a code off,
so the phone issues one and it travels inside the host's install command.

| Method | Path | Body → Reply |
|---|---|---|
| POST | `/v1/enroll/start` (client) | `{}` → `{enroll_id, code, expires_in_secs, install: {unix, windows}}` |
| GET | `/v1/enroll/{enroll_id}?wait=25` (client) | → `{state: "waiting"\|"claimed"\|"expired", session_id?, host?}` — long-polls, returning early on the claim |
| POST | `/v1/enroll/claim` (host) | `{code}` → `{session_id, client: {device_id, name, platform}}` |
| DELETE | `/v1/enroll/{enroll_id}` (client) | cancel, voiding the command still on screen |

The code is 10 Crockford base32 symbols (~50 bits), not six digits, and lives
for 30 minutes rather than 180 seconds. Nobody retypes it under time pressure —
it is copied as part of a command — so it is sized for entropy, and that
entropy is what makes the wider window safe: an install has to have time to
download. `install.unix` is composed by the *service*, because the app ships
through a store and cannot be re-released to follow a change of installer host.
`install.windows` is null until a Windows capture backend exists.

The host summary in the status reply is self-reported registration data, shown
so the waiting UI can name the machine. It is not an authorization: the PAKE
that follows decides whether the pairing stands.

### The mailbox, shared by both flows

| Method | Path | |
|---|---|---|
| WS | `/v1/pair/{session_id}/ws?role=host\|client` | binary frames = `PairMsg` CBOR, relayed verbatim to the other role. Server closes both sockets when either sends `Done`/`Abort` or on expiry. |

The API only checks that the WS device holds that role in that session — a role
whose device is not yet known authorizes nobody — and never parses `PairMsg`
beyond the enum tag needed to know when to tear down. Each side's `Done` is
recorded against the *session*, not its socket: a peer that finishes hangs up
immediately, and a flag kept on its socket would be gone before the other side
answered.

A code cannot be claimed from the wrong side, and a device cannot claim its own
code. Both are reported as "unknown code" so probing reveals nothing.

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
  → {session_id, relay: {addr, server_name, cert_pin_der?} | null,
     grant: <RelayGrant cbor b64> | null}               (409 if host offline)
```

`relay` and `grant` are null together where the deployment has no relay, and
peers then go direct or not at all. They are absent rather than a placeholder
address on purpose: a peer must be able to tell "there is no relay" from "the
relay is down", or it spends its connect budget dialling a fiction.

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

## Deployments

`services/api` (axum + SQLite) is the reference implementation and where the
protocol is tested against real Rust peers. `services/edge` serves the same
protocol from a Cloudflare Worker with one Durable Object, and is what
`stream.c0di.com` runs; it additionally serves `GET /i` (the host installer)
and `GET /dl/<target>` (redirects to the published `stream-hostd` build), the
two things a computer needs before it has an identity at all.

Having two implementations of one protocol is a drift risk, so the formats both
parse are pinned by fixtures generated from the Rust types:
`cargo test -p stream-pairing --test edge_fixtures` fails the moment the wire
changes, and the Worker's tests decode those same bytes. Beyond that,
`cargo test -p stream-hostcore --test vertical_slice -- --ignored live` enrolls
a real host through a real deployment.

The edge deployment has no relay: `/v1/relay/info` is 404 there, and its `pong`
carries no reflexive address, because its presence socket is TCP and the UDP
port a host punches from is not visible on it.

## Relay (`services/relay`)

QUIC, ALPN `stream-relay/1`. First bidi stream from a peer: `[u16 len][RelayGrant cbor]`; relay verifies against the service public key and expiry, replies `0x01`. When both roles for a session are attached, sends `0x02` to both, then:

* every uni stream A opens → relay opens a uni stream to B and copies bytes (streams are independent; per-stream copy tasks; the first byte is passed through untouched — the relay does not care that it is a channel id).
* every datagram from A → sent to B (dropped if B's datagram buffer is full — never queued).
* connection close on either side closes the other; a re-attach with a fresh grant creates a new pairing.

Limits: per-session byte counters, per-device concurrent session cap, idle timeout 30 s. The relay never decrypts and needs no database.

## Errors

JSON `{error: "code", message}` with conventional HTTP statuses. Unknown fields are ignored everywhere.
