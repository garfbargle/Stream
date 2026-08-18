# Security

## Identities

Every device (host or client) generates a long-lived Ed25519 keypair on first run. `DeviceId = BLAKE3(public key)`. The seed lives in platform-secure storage:

| Platform | Store |
|---|---|
| macOS | Keychain (`keyring`) |
| Windows | Credential Manager |
| Linux | Secret Service; 0600 file fallback for headless hosts |
| Android | 32-byte seed wrapped by a non-exportable Android Keystore AES-256-GCM key (`SecureSeedStore.kt`) |

The same seed deterministically yields the device's X25519 static key (standard Ed25519→X25519 conversion), so a paired Ed25519 identity is sufficient to authenticate the Noise handshake — no second keypair to manage or attack.

## Pairing

The six-digit code is a *one-shot authentication input*, never a credential:

* ~20 bits of entropy, CSPRNG, uniform (rejection sampling).
* Expires in 180 s; destroyed on first claim; one open code per host.
* Claims are rate-limited per client device (5 failures/min) — and each claim consumes the code, so guessing races the legitimate device at ≤1 try per code.
* The key exchange is **SPAKE2** (Ed25519 group) over `code ‖ session_id`. A PAKE matters here: with a naive PSK handshake, anyone observing the transcript — including the pairing service — could brute-force 10⁶ codes offline. With SPAKE2, a wrong guess yields a random group element; the only oracle is the single online AEAD-open, which the service's single-use rule limits to one guess per pairing.
* Identity boxes are AEAD-encrypted under the PAKE key and *signed* over `BLAKE3("stream-pair-v1" ‖ session_id ‖ K)`, binding the long-term identity to this exact transaction (no identity misbinding / unknown-key-share).
* The host optionally requires a local approval click before releasing its identity.
* The pairing service relays opaque `PairMsg` bytes; it learns who paired with whom (metadata) but cannot read or forge identities.

## Sessions

* Noise `XX_25519_ChaChaPoly_BLAKE2s` on a dedicated, never-encrypted Handshake channel; static keys = device identities; prologue = signaling session id + protocol version. Keeping it off Control means no channel ever switches from plaintext to ciphertext mid-stream, which removes a class of races where a frame could be sealed or interpreted with the wrong key state.
* Both sides verify the peer's Noise static against the *paired* identity (constant-time). An unpaired or revoked device fails the handshake; the host additionally refuses offers from unpaired device ids before any connection is attempted.
* Forward secrecy: fresh ephemerals per session; compromise of a device key later does not decrypt recorded sessions.
* Replay: per-channel AEAD sequence numbers (strict for streams, 1024-window for datagrams); handshake transcripts bound to single-use session ids.
* Key schedule: Noise split keys → HKDF-SHA256 per channel per direction; AAD carries the channel id, so ciphertext cannot be cross-played between channels.

## Relay

The relay speaks TLS (its own certificate — pinned in dev, WebPKI in production) but is **outside the trust boundary for session content**: everything it forwards is Noise-encrypted between host and client with keys it never sees. It verifies short-lived (60 s) Ed25519 `RelayGrant`s issued by the API's service key: `{session, device, role, exp}`. It learns routing metadata (who talks to whom, when, how much) and nothing else.

Direct links use unauthenticated ephemeral TLS certificates deliberately — authenticating them would add a CA dependency without adding security, because Noise already authenticates both ends against pinned pairing identities. A MITM on the QUIC layer cannot complete the Noise handshake.

## Service authentication

No passwords. Every API call carries `DeviceAuth`: an Ed25519 signature over `(public key, timestamp, nonce)`; the API checks ±60 s freshness and rejects nonce reuse. Device identity is the principal; pairing rows `(client, host)` gate signaling.

## Revocation

Revoking a device on the host: deletes it from the host's paired store (future handshakes fail identity verification), kills any live session, and tells the API to drop the pairing row (future signaling refused). Independently, a client can forget a host. Re-access requires a fresh pairing code.

## Threat model

| Threat | Defense |
|---|---|
| Compromised relay | Sees only Noise ciphertext + metadata; cannot join sessions (no device identity), cannot forge grants (service key), cannot MITM (identity pinning). |
| Stolen pairing code | Attacker must claim before the real device (60 s–180 s window, one shot); host shows the claiming device's name and (by default) requires local approval; code useless after claim. |
| Replay attack | Signaling: single-use session ids + DeviceAuth nonces. Session: AEAD sequence numbers + handshake prologue binding. |
| Unauthorized client | Host answers offers only for devices in its paired store; Noise verifies the identity cryptographically before any capture starts. |
| Stolen client device | Holds real credentials — mitigations: host-side revocation (one click), visible session indicator on the host, OS keystore protection at rest (Android Keystore / Keychain). |
| Hostile local network | Everything is E2E-encrypted; direct-link TLS MITM fails at Noise; QUIC address validation limits amplification. |
| MITM during pairing | Requires the code (SPAKE2) *and* the session id; service-level MITM is the one-guess online attack above. |
| Compromised service | Worst case: refuses service, learns metadata, and can relay a pairing only if it also guesses the code in one try. It cannot decrypt sessions or impersonate paired devices. Pairing trust ultimately rests on the code the user physically reads off the host screen. |

## What we never do

* No public VNC port, no VNC passwords, no reusable numeric credentials.
* No desktop contents, keystrokes, or clipboard data in logs or telemetry (`stream-diagnostics` carries numbers only).
* No silent pairing: a code must be displayed physically on the host.
