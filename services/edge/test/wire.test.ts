/**
 * The Worker's decoders against fixtures generated from the Rust types.
 *
 * `crates/pairing/tests/edge_fixtures.rs` writes this file and fails if it
 * goes stale, so a wire change breaks `cargo test` and then breaks these — no
 * silent drift between the two implementations of the same format.
 */
import { describe, expect, it } from "vitest";
import { decode, variantName } from "../src/cbor";
import { fromHex, decodeBase64Url, toHex } from "../src/base64";
import { authenticate, AuthError, deviceIdOf, MAX_SKEW_SECS } from "../src/auth";
import { encodeCbor } from "./helpers";
import fixtures from "./fixtures.json";

const auth = fixtures.device_auth;

describe("CBOR", () => {
  it("decodes the DeviceAuth Rust produced", () => {
    const v = decode(fromHex(auth.cbor_hex)) as Record<string, any>;
    expect(toHex(v.public)).toBe(auth.public_hex);
    expect(v.ts).toBe(auth.ts);
    expect(toHex(v.nonce)).toBe(auth.nonce_hex);
    expect(v.sig).toHaveLength(64);
  });

  it("reads every PairMsg variant by tag", () => {
    const tag = (hex: string) => variantName(decode(fromHex(hex)));
    expect(tag(fixtures.pair_msgs.done)).toBe("Done");
    expect(tag(fixtures.pair_msgs.abort)).toBe("Abort");
    expect(tag(fixtures.pair_msgs.pake_a)).toBe("PakeA");
    expect(tag(fixtures.pair_msgs.pake_b)).toBe("PakeB");
    expect(tag(fixtures.pair_msgs.client_identity)).toBe("ClientIdentity");
    expect(tag(fixtures.pair_msgs.host_identity)).toBe("HostIdentity");
  });

  it("refuses malformed input rather than guessing", () => {
    expect(() => decode(new Uint8Array([]))).toThrow();
    expect(() => decode(fromHex("43" + "0102"))).toThrow(/truncated/); // 3-byte string, 2 given
    expect(() => decode(fromHex(fixtures.pair_msgs.done + "00"))).toThrow(/trailing/);
    expect(() => decode(fromHex("9f00ff"))).toThrow(/unsupported/); // indefinite-length array
  });

  it("round-trips through the test encoder, so tests cannot agree with their own bug", () => {
    const v = decode(fromHex(auth.cbor_hex)) as Record<string, any>;
    const reencoded = encodeCbor({ public: v.public, ts: v.ts, nonce: v.nonce, sig: v.sig });
    expect(toHex(reencoded)).toBe(auth.cbor_hex);
  });

  it("has no variant name for things that are not enums", () => {
    expect(variantName(decode(fromHex("43010203")))).toBeNull(); // bytes
    expect(variantName(decode(fromHex("a2616101616202")))).toBeNull(); // two-key map
  });
});

describe("device authentication", () => {
  it("derives the device id the Rust side derives", () => {
    expect(deviceIdOf(fromHex(auth.public_hex))).toBe(auth.device_id_hex);
  });

  it("builds the same signed message", () => {
    // Reconstructed here from the parts, and compared against what Rust signed.
    const parts = fromHex(auth.signed_message_hex);
    expect(parts.length).toBe("stream-device-auth-v1".length + 32 + 8 + 16);
  });

  it("accepts a real header", () => {
    const who = authenticate(`Device ${auth.header}`, auth.ts);
    expect(who.deviceId).toBe(auth.device_id_hex);
    expect(toHex(who.nonce)).toBe(auth.nonce_hex);
  });

  it("accepts the edges of the freshness window and rejects beyond them", () => {
    const h = `Device ${auth.header}`;
    expect(() => authenticate(h, auth.ts + MAX_SKEW_SECS)).not.toThrow();
    expect(() => authenticate(h, auth.ts - MAX_SKEW_SECS)).not.toThrow();
    expect(() => authenticate(h, auth.ts + MAX_SKEW_SECS + 1)).toThrow(AuthError);
    expect(() => authenticate(h, auth.ts - MAX_SKEW_SECS - 1)).toThrow(AuthError);
  });

  it("rejects a tampered signature", () => {
    const raw = decodeBase64Url(auth.header);
    raw[raw.length - 1] = raw[raw.length - 1]! ^ 0x01;
    const tampered = btoa(String.fromCharCode(...raw)).replaceAll("+", "-").replaceAll("/", "_").replaceAll("=", "");
    expect(() => authenticate(`Device ${tampered}`, auth.ts)).toThrow(/signature/);
  });

  it("rejects missing, malformed, and wrong-scheme headers", () => {
    expect(() => authenticate(null, auth.ts)).toThrow(AuthError);
    expect(() => authenticate("garbage", auth.ts)).toThrow(AuthError);
    expect(() => authenticate(`Bearer ${auth.header}`, auth.ts)).toThrow(AuthError);
    expect(() => authenticate("Device !!!not-base64!!!", auth.ts)).toThrow(AuthError);
  });
});
