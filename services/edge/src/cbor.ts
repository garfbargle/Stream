/**
 * Just enough CBOR to read what the devices send.
 *
 * The Worker never *writes* CBOR — the two things it decodes are the
 * `DeviceAuth` token in the Authorization header and the enum tag of a
 * `PairMsg` passing through the mailbox — so this is a decoder only, and a
 * deliberately small one: a general CBOR library is a lot of parsing surface
 * to expose to unauthenticated input for two known shapes.
 *
 * `ciborium` (the Rust side) emits definite-length items, structs as
 * text-keyed maps, and enum variants as either a bare string (unit variants)
 * or a single-entry map. Anything else here is a decode error rather than a
 * best guess. `services/edge/test/fixtures.json` is generated from the Rust
 * types and pins all of it.
 */

export type CborValue = number | bigint | Uint8Array | string | boolean | null | CborValue[] | { [key: string]: CborValue };

export class CborError extends Error {}

class Reader {
  private o = 0;
  constructor(private readonly b: Uint8Array) {}

  get offset(): number {
    return this.o;
  }

  private need(n: number): number {
    if (this.o + n > this.b.length) throw new CborError("truncated");
    const at = this.o;
    this.o += n;
    return at;
  }

  private u8(): number {
    return this.b[this.need(1)]!;
  }

  bytes(n: number): Uint8Array {
    return this.b.subarray(this.need(n), this.o);
  }

  /** The argument of a head byte: immediate, or 1/2/4/8 following bytes. */
  private argument(info: number): number | bigint {
    if (info < 24) return info;
    if (info === 24) return this.u8();
    if (info === 25) {
      const a = this.u8();
      return (a << 8) | this.u8();
    }
    if (info === 26) {
      const at = this.need(4);
      return (
        ((this.b[at]! << 24) >>> 0) + (this.b[at + 1]! << 16) + (this.b[at + 2]! << 8) + this.b[at + 3]!
      );
    }
    if (info === 27) {
      const at = this.need(8);
      let v = 0n;
      for (let i = 0; i < 8; i++) v = (v << 8n) | BigInt(this.b[at + i]!);
      // Only widen to bigint when the value genuinely needs it, so callers
      // handling ordinary numbers do not have to special-case every integer.
      return v <= BigInt(Number.MAX_SAFE_INTEGER) ? Number(v) : v;
    }
    // 28-30 are reserved; 31 is indefinite length, which ciborium never emits.
    throw new CborError(`unsupported length encoding ${info}`);
  }

  private count(info: number): number {
    const n = this.argument(info);
    if (typeof n !== "number") throw new CborError("length too large");
    return n;
  }

  value(depth = 0): CborValue {
    // Bounds recursion on hostile input; nothing real nests more than a few
    // levels (`Abort { reason }` is the deepest at two).
    if (depth > 16) throw new CborError("nested too deeply");
    const head = this.u8();
    const major = head >> 5;
    const info = head & 0x1f;
    switch (major) {
      case 0:
        return this.argument(info);
      case 1: {
        const n = this.argument(info);
        return typeof n === "bigint" ? -1n - n : -1 - n;
      }
      case 2:
        return this.bytes(this.count(info));
      case 3:
        return new TextDecoder("utf-8", { fatal: true, ignoreBOM: false }).decode(this.bytes(this.count(info)));
      case 4: {
        const n = this.count(info);
        const out: CborValue[] = [];
        for (let i = 0; i < n; i++) out.push(this.value(depth + 1));
        return out;
      }
      case 5: {
        const n = this.count(info);
        const out: { [key: string]: CborValue } = {};
        for (let i = 0; i < n; i++) {
          const k = this.value(depth + 1);
          if (typeof k !== "string") throw new CborError("only text map keys are supported");
          out[k] = this.value(depth + 1);
        }
        return out;
      }
      case 7:
        if (info === 20) return false;
        if (info === 21) return true;
        if (info === 22) return null;
        throw new CborError(`unsupported simple value ${info}`);
      default:
        throw new CborError(`unsupported major type ${major}`);
    }
  }
}

/** Decode one CBOR item. Trailing bytes are an error, not something to ignore. */
export function decode(bytes: Uint8Array): CborValue {
  const r = new Reader(bytes);
  const v = r.value();
  if (r.offset !== bytes.length) throw new CborError("trailing bytes after the top-level item");
  return v;
}

/**
 * The variant name of a `serde`-encoded enum: a bare string for a unit variant
 * (`Done`), or the single key of a one-entry map (`{ "Abort": {...} }`).
 * Returns null for anything that is not shaped like one.
 */
export function variantName(value: CborValue): string | null {
  if (typeof value === "string") return value;
  if (value && typeof value === "object" && !Array.isArray(value) && !(value instanceof Uint8Array)) {
    const keys = Object.keys(value);
    if (keys.length === 1) return keys[0]!;
  }
  return null;
}
