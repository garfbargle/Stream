/**
 * Test-side halves of the wire: signing `DeviceAuth` tokens and encoding the
 * CBOR the Worker only ever decodes.
 *
 * `test/wire.test.ts` proves the decoder against fixtures generated from the
 * Rust types; this encoder is checked against those same fixtures, so a test
 * cannot pass by agreeing with a bug in itself.
 */
import { ed25519 } from "@noble/curves/ed25519";
import { blake3 } from "@noble/hashes/blake3";
import { SELF } from "cloudflare:test";

const AUTH_CONTEXT = new TextEncoder().encode("stream-device-auth-v1");

// ------------------------------------------------------------------- CBOR

function head(major: number, n: number): number[] {
  if (n < 24) return [(major << 5) | n];
  if (n < 0x100) return [(major << 5) | 24, n];
  if (n < 0x10000) return [(major << 5) | 25, n >> 8, n & 0xff];
  return [(major << 5) | 26, (n >>> 24) & 0xff, (n >>> 16) & 0xff, (n >>> 8) & 0xff, n & 0xff];
}

export function encodeCbor(v: unknown): Uint8Array {
  const out: number[] = [];
  const write = (value: unknown): void => {
    if (value instanceof Uint8Array) {
      out.push(...head(2, value.length), ...value);
    } else if (typeof value === "string") {
      const b = new TextEncoder().encode(value);
      out.push(...head(3, b.length), ...b);
    } else if (typeof value === "number") {
      if (!Number.isInteger(value) || value < 0) throw new Error("only non-negative integers");
      out.push(...head(0, value));
    } else if (Array.isArray(value)) {
      out.push(...head(4, value.length));
      value.forEach(write);
    } else if (value && typeof value === "object") {
      const entries = Object.entries(value);
      out.push(...head(5, entries.length));
      for (const [k, x] of entries) {
        write(k);
        write(x);
      }
    } else {
      throw new Error(`cannot encode ${typeof value}`);
    }
  };
  write(v);
  return new Uint8Array(out);
}

function toBase64Url(b: Uint8Array): string {
  let s = "";
  for (const x of b) s += String.fromCharCode(x);
  return btoa(s).replaceAll("+", "-").replaceAll("/", "_").replaceAll("=", "");
}

// --------------------------------------------------------------- identities

export class Device {
  readonly publicKey: Uint8Array;
  readonly deviceId: string;

  constructor(private readonly seed: Uint8Array) {
    this.publicKey = ed25519.getPublicKey(seed);
    this.deviceId = hex(blake3(this.publicKey));
  }

  static fromSeed(byte: number): Device {
    return new Device(new Uint8Array(32).fill(byte));
  }

  /** A fresh signed token. Each call draws a new nonce, as a real device does. */
  header(tsSecs = Math.floor(Date.now() / 1000)): string {
    const nonce = crypto.getRandomValues(new Uint8Array(16));
    const msg = new Uint8Array(AUTH_CONTEXT.length + 32 + 8 + 16);
    msg.set(AUTH_CONTEXT, 0);
    msg.set(this.publicKey, AUTH_CONTEXT.length);
    new DataView(msg.buffer, AUTH_CONTEXT.length + 32, 8).setBigUint64(0, BigInt(tsSecs), true);
    msg.set(nonce, AUTH_CONTEXT.length + 40);
    const sig = ed25519.sign(msg, this.seed);
    return `Device ${toBase64Url(encodeCbor({ public: this.publicKey, ts: tsSecs, nonce, sig }))}`;
  }
}

// ----------------------------------------------------------------- requests

const ORIGIN = "https://stream.test";

export async function api(
  device: Device,
  method: string,
  path: string,
  body?: unknown,
): Promise<{ status: number; body: any }> {
  const res = await SELF.fetch(`${ORIGIN}${path}`, {
    method,
    headers: {
      authorization: device.header(),
      ...(body === undefined ? {} : { "content-type": "application/json" }),
    },
    ...(body === undefined ? {} : { body: JSON.stringify(body) }),
  });
  const text = await res.text();
  return { status: res.status, body: text ? JSON.parse(text) : null };
}

export async function register(device: Device, name: string, kind: "host" | "client"): Promise<void> {
  const r = await api(device, "POST", "/v1/devices/register", { name, platform: "test", kind, version: "0.1.0" });
  if (r.status !== 200) throw new Error(`register failed: ${r.status} ${JSON.stringify(r.body)}`);
}

/** Open an authenticated WebSocket against the Worker. */
export async function socket(device: Device, path: string): Promise<WebSocket> {
  const res = await SELF.fetch(`${ORIGIN}${path}`, {
    headers: { upgrade: "websocket", authorization: device.header() },
  });
  if (!res.webSocket) throw new Error(`no websocket: ${res.status} ${await res.text()}`);
  // The JS WebSocket API hands binary frames over as Blobs by default; the
  // Rust clients get bytes. Ask for bytes here so tests compare like for like.
  res.webSocket.binaryType = "arraybuffer";
  res.webSocket.accept();
  return res.webSocket;
}

/** The next message, or a rejection if none arrives in time. */
export function nextMessage(ws: WebSocket, ms = 2000): Promise<string | ArrayBuffer> {
  return new Promise((resolve, reject) => {
    const timer = setTimeout(() => reject(new Error("timed out waiting for a message")), ms);
    ws.addEventListener(
      "message",
      (e: MessageEvent) => {
        clearTimeout(timer);
        const data = e.data as string | ArrayBuffer | Blob;
        // Normalize regardless of binaryType, so a harness default cannot make
        // a passing relay look like it delivered nothing. Not an async handler:
        // workerd warns that it would ignore the returned promise.
        if (data instanceof Blob) data.arrayBuffer().then(resolve, reject);
        else resolve(data);
      },
      { once: true },
    );
  });
}

export function hex(b: Uint8Array): string {
  let s = "";
  for (const x of b) s += x.toString(16).padStart(2, "0");
  return s;
}

export function fromHex(s: string): Uint8Array {
  const out = new Uint8Array(s.length / 2);
  for (let i = 0; i < out.length; i++) out[i] = parseInt(s.slice(i * 2, i * 2 + 2), 16);
  return out;
}
