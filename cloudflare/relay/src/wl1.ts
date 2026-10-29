// WL1 request authentication (PROTOCOL §4), the same rules as crates/proto/src/sign.rs.
// Signature verification is pure and runs in the Worker; the replay cache lives in the
// account Durable Object, which is single-threaded and consistent.

export const HDR_DEVICE = "x-wl-device";
export const HDR_TIMESTAMP = "x-wl-timestamp";
export const HDR_NONCE = "x-wl-nonce";
export const HDR_SIGNATURE = "x-wl-signature";
export const DEFAULT_CLOCK_SKEW_S = 60;

const enc = new TextEncoder();

export function hex(bytes: ArrayBuffer | Uint8Array): string {
  const b = bytes instanceof Uint8Array ? bytes : new Uint8Array(bytes);
  let out = "";
  for (const x of b) out += x.toString(16).padStart(2, "0");
  return out;
}

export async function sha256Hex(data: Uint8Array | string): Promise<string> {
  const bytes = typeof data === "string" ? enc.encode(data) : data;
  return hex(await crypto.subtle.digest("SHA-256", bytes));
}

export async function stringToSign(
  method: string,
  target: string,
  body: Uint8Array,
  timestamp: string,
  nonce: string,
  deviceId: string,
): Promise<string> {
  return `WL1\n${method.toUpperCase()}\n${target}\n${await sha256Hex(body)}\n${timestamp}\n${nonce}\n${deviceId}`;
}

export function isValidDeviceId(s: string): boolean {
  return /^dev_[a-z2-7]{24}$/.test(s);
}

export function isValidNonce(s: string): boolean {
  return /^[A-Za-z0-9_-]{22}$/.test(s);
}

/** Decimal Unix seconds, ASCII digits only with an optional leading `-` (sign.rs parse_timestamp). */
export function parseTimestamp(s: string): number | null {
  if (!/^-?[0-9]{1,18}$/.test(s)) return null;
  const n = Number(s);
  return Number.isFinite(n) ? n : null;
}

/** Strict RFC 4648 standard base64 (padding required, no whitespace), like Rust's STANDARD engine. */
export function decodeBase64Strict(s: string): Uint8Array | null {
  if (s.length % 4 !== 0 || !/^[A-Za-z0-9+/]*={0,2}$/.test(s)) return null;
  try {
    const bin = atob(s);
    const out = new Uint8Array(bin.length);
    for (let i = 0; i < bin.length; i++) out[i] = bin.charCodeAt(i);
    return out;
  } catch {
    return null;
  }
}

/** ASN.1 DER ECDSA signature -> 64-byte r||s (WebCrypto's IEEE P1363 form). Null if malformed. */
export function derToP1363(der: Uint8Array): Uint8Array | null {
  let i = 0;
  const readLen = (): number | null => {
    if (i >= der.length) return null;
    const first = der[i++];
    if (first < 0x80) return first;
    if (first !== 0x81 || i >= der.length) return null;
    const l = der[i++];
    return l >= 0x80 ? l : null;
  };
  if (der[i++] !== 0x30) return null;
  const seqLen = readLen();
  if (seqLen === null || i + seqLen !== der.length) return null;
  const out = new Uint8Array(64);
  for (let part = 0; part < 2; part++) {
    if (der[i++] !== 0x02) return null;
    const len = readLen();
    if (len === null || len === 0 || i + len > der.length) return null;
    let int = der.subarray(i, i + len);
    i += len;
    if (int[0] & 0x80) return null; // negative
    while (int.length > 1 && int[0] === 0) int = int.subarray(1);
    if (int.length > 32) return null;
    out.set(int, part * 32 + (32 - int.length));
  }
  return i === der.length ? out : null;
}

const keyCache = new Map<string, CryptoKey>();

/** Imports an X9.63 (uncompressed 04||X||Y) P-256 public key, standard base64. Derived and immutable, so cached per isolate. */
export async function importLinkKey(x963b64: string): Promise<CryptoKey | null> {
  const hit = keyCache.get(x963b64);
  if (hit) return hit;
  const raw = decodeBase64Strict(x963b64);
  if (!raw || raw.length !== 65 || raw[0] !== 0x04) return null;
  try {
    const key = await crypto.subtle.importKey("raw", raw, { name: "ECDSA", namedCurve: "P-256" }, false, ["verify"]);
    if (keyCache.size > 1000) keyCache.clear();
    keyCache.set(x963b64, key);
    return key;
  } catch {
    return null;
  }
}

/** Verify a DER/base64 ECDSA P-256 SHA-256 signature over `msg`. High-S is accepted. Never throws. */
export async function verifyDerB64(key: CryptoKey, msg: string, sigB64: string): Promise<boolean> {
  const der = decodeBase64Strict(sigB64.trim());
  if (!der) return false;
  const p1363 = derToP1363(der);
  if (!p1363) return false;
  try {
    return await crypto.subtle.verify({ name: "ECDSA", hash: "SHA-256" }, key, p1363, enc.encode(msg));
  } catch {
    return false;
  }
}

export interface SignedHeaders {
  deviceId: string;
  timestamp: string;
  nonce: string;
  signature: string;
}

export function signedHeadersFrom(h: Headers): SignedHeaders | null {
  const deviceId = h.get(HDR_DEVICE);
  const timestamp = h.get(HDR_TIMESTAMP);
  const nonce = h.get(HDR_NONCE);
  const signature = h.get(HDR_SIGNATURE);
  if (deviceId === null || timestamp === null || nonce === null || signature === null) return null;
  return { deviceId, timestamp, nonce, signature };
}

export type VerifyResult = "ok" | "auth_clock_skew" | "auth_bad_signature";

/** Skew then signature (sign.rs verify_request). Unparsable timestamps are a clock-skew error. */
export async function verifyRequest(
  key: CryptoKey,
  h: SignedHeaders,
  method: string,
  target: string,
  body: Uint8Array,
  nowS: number,
  skewS: number,
): Promise<VerifyResult> {
  const ts = parseTimestamp(h.timestamp);
  if (ts === null || Math.abs(nowS - ts) > skewS) return "auth_clock_skew";
  const sts = await stringToSign(method, target, body, h.timestamp, h.nonce, h.deviceId);
  return (await verifyDerB64(key, sts, h.signature)) ? "ok" : "auth_bad_signature";
}
