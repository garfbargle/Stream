/**
 * Device authentication, the Rust `stream_crypto::token::DeviceAuth` verified
 * in TypeScript.
 *
 * A device proves it holds its identity key on every request: no accounts, no
 * bearer secrets, nothing to leak from this service's storage. The header is
 * `Authorization: Device <base64url(cbor(DeviceAuth))>`, and the device id —
 * the principal everything else is keyed by — is BLAKE3 of the public key,
 * so it cannot be asserted, only derived.
 *
 * Replay is *not* handled here: the signature and freshness checks are pure,
 * so they run in the Worker, while the nonce cache has to be single-threaded
 * state and lives in the Hub. Both are required; see `Hub.authenticate`.
 */

import { ed25519 } from "@noble/curves/ed25519";
import { blake3 } from "@noble/hashes/blake3";
import { decodeBase64Url, toHex } from "./base64";
import { decode } from "./cbor";

/** Must match `token::AUTH_CONTEXT`. */
const AUTH_CONTEXT = new TextEncoder().encode("stream-device-auth-v1");
/** Must match the `skew_secs` the Rust service passes to `DeviceAuth::verify`. */
export const MAX_SKEW_SECS = 60;

export interface Authenticated {
  /** BLAKE3(public key), hex. The principal. */
  deviceId: string;
  publicKey: Uint8Array;
  nonce: Uint8Array;
  ts: number;
}

export class AuthError extends Error {}

/**
 * The message `DeviceAuth` signs: context ‖ public ‖ ts (little-endian u64) ‖
 * nonce. Byte-for-byte identical to `token::auth_msg`; the fixtures pin it.
 */
function signedMessage(publicKey: Uint8Array, ts: number, nonce: Uint8Array): Uint8Array {
  const out = new Uint8Array(AUTH_CONTEXT.length + 32 + 8 + 16);
  out.set(AUTH_CONTEXT, 0);
  out.set(publicKey, AUTH_CONTEXT.length);
  const view = new DataView(out.buffer, AUTH_CONTEXT.length + 32, 8);
  view.setBigUint64(0, BigInt(ts), true);
  out.set(nonce, AUTH_CONTEXT.length + 40);
  return out;
}

export function deviceIdOf(publicKey: Uint8Array): string {
  return toHex(blake3(publicKey));
}

/**
 * Verify an `Authorization` header. `nowSecs` is injected so tests can pin it
 * and so the freshness window is testable at its edges.
 */
export function authenticate(header: string | null, nowSecs: number): Authenticated {
  if (!header) throw new AuthError("missing Authorization header");
  const [scheme, ...rest] = header.trim().split(/\s+/);
  if (scheme !== "Device" || rest.length !== 1) throw new AuthError("expected `Device <token>`");

  let value;
  try {
    value = decode(decodeBase64Url(rest[0]!));
  } catch {
    throw new AuthError("malformed authentication token");
  }

  if (!value || typeof value !== "object" || Array.isArray(value) || value instanceof Uint8Array) {
    throw new AuthError("malformed authentication token");
  }
  const publicKey = value["public"];
  const ts = value["ts"];
  const nonce = value["nonce"];
  const sig = value["sig"];
  if (
    !(publicKey instanceof Uint8Array) || publicKey.length !== 32 ||
    typeof ts !== "number" ||
    !(nonce instanceof Uint8Array) || nonce.length !== 16 ||
    !(sig instanceof Uint8Array) || sig.length !== 64
  ) {
    throw new AuthError("malformed authentication token");
  }

  // Freshness before signature: it is the cheaper check, and a stale token is
  // the more common failure (a phone with a wrong clock).
  if (Math.abs(ts - nowSecs) > MAX_SKEW_SECS) {
    throw new AuthError("authentication token is not fresh — check the device clock");
  }
  let ok: boolean;
  try {
    ok = ed25519.verify(sig, signedMessage(publicKey, ts, nonce), publicKey);
  } catch {
    ok = false;
  }
  if (!ok) throw new AuthError("bad signature");

  return { deviceId: deviceIdOf(publicKey), publicKey, nonce, ts };
}
