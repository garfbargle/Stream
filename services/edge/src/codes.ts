/**
 * The two code spaces, mirroring `stream_pairing::code`.
 *
 * Both are generated with `crypto.getRandomValues`. The enrollment alphabet is
 * Crockford base32 — no I, L, O or U — so a code cannot contain a character
 * that reads as another one, and `parseEnrollCode` folds the confusable inputs
 * back before validating.
 */

const ENROLL_ALPHABET = "0123456789ABCDEFGHJKMNPQRSTVWXYZ";
export const ENROLL_LEN = 10;
export const PAIRING_LEN = 6;

export function generateEnrollCode(): string {
  const bytes = crypto.getRandomValues(new Uint8Array(ENROLL_LEN));
  // 32 symbols divides 256 evenly, so masking to 5 bits is unbiased.
  return Array.from(bytes, (b) => ENROLL_ALPHABET[b & 0x1f]!).join("");
}

export function parseEnrollCode(input: string): string | null {
  let out = "";
  for (const raw of input) {
    if (raw === "-" || raw === " " || raw === "_") continue;
    const c = raw.toUpperCase();
    const folded = c === "I" || c === "L" ? "1" : c === "O" ? "0" : c;
    if (!ENROLL_ALPHABET.includes(folded)) return null;
    if (out.length === ENROLL_LEN) return null;
    out += folded;
  }
  return out.length === ENROLL_LEN ? out : null;
}

/** Six digits, uniform. Rejection-sampled so no value is likelier than another. */
export function generatePairingCode(): string {
  const limit = 4294967296 - (4294967296 % 1_000_000);
  const buf = new Uint32Array(1);
  for (;;) {
    crypto.getRandomValues(buf);
    if (buf[0]! < limit) return String(buf[0]! % 1_000_000).padStart(PAIRING_LEN, "0");
  }
}

export function parsePairingCode(input: string): string | null {
  if (!/^[0-9 -]+$/.test(input)) return null;
  const digits = input.replace(/[^0-9]/g, "");
  return digits.length === PAIRING_LEN ? digits : null;
}
