/** base64url without padding, as `DeviceAuth::to_header` produces. */

export function decodeBase64Url(s: string): Uint8Array {
  const t = s.trim();
  if (!/^[A-Za-z0-9_-]*$/.test(t)) throw new Error("not base64url");
  // atob wants standard alphabet and padding.
  const padded = t.replaceAll("-", "+").replaceAll("_", "/") + "=".repeat((4 - (t.length % 4)) % 4);
  const raw = atob(padded);
  const out = new Uint8Array(raw.length);
  for (let i = 0; i < raw.length; i++) out[i] = raw.charCodeAt(i);
  return out;
}

export function toHex(b: Uint8Array): string {
  let s = "";
  for (const x of b) s += x.toString(16).padStart(2, "0");
  return s;
}

export function fromHex(s: string): Uint8Array {
  if (s.length % 2 !== 0 || !/^[0-9a-fA-F]*$/.test(s)) throw new Error("not hex");
  const out = new Uint8Array(s.length / 2);
  for (let i = 0; i < out.length; i++) out[i] = parseInt(s.slice(i * 2, i * 2 + 2), 16);
  return out;
}
