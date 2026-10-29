// WLADM1: the HMAC-SHA256 channel between the origin (whispera-server on CT158) and this Worker,
// keyed by the RELAY_ADMIN_HMAC secret. Both directions sign the same canonical string.

import { hex, sha256Hex } from "./wl1";

export const HDR_ADMIN_TS = "x-wl-admin-timestamp";
export const HDR_ADMIN_SIG = "x-wl-admin-signature";
const enc = new TextEncoder();

export async function adminCanonical(method: string, target: string, ts: string, body: Uint8Array): Promise<string> {
  return `WLADM1\n${method.toUpperCase()}\n${target}\n${ts}\n${await sha256Hex(body)}`;
}

async function hmacKey(secret: string): Promise<CryptoKey> {
  return crypto.subtle.importKey("raw", enc.encode(secret), { name: "HMAC", hash: "SHA-256" }, false, ["sign"]);
}

export async function adminSign(secret: string, method: string, target: string, ts: string, body: Uint8Array): Promise<string> {
  const mac = await crypto.subtle.sign("HMAC", await hmacKey(secret), enc.encode(await adminCanonical(method, target, ts, body)));
  return hex(mac);
}

/** Constant-time check of the admin headers; ±skewS seconds. */
export async function adminVerify(
  secret: string | undefined,
  method: string,
  target: string,
  headers: Headers,
  body: Uint8Array,
  nowS: number,
  skewS = 60,
): Promise<boolean> {
  if (!secret) return false;
  const ts = headers.get(HDR_ADMIN_TS);
  const sig = headers.get(HDR_ADMIN_SIG);
  if (!ts || !sig || !/^[0-9]{1,18}$/.test(ts) || Math.abs(nowS - Number(ts)) > skewS) return false;
  const expected = enc.encode(await adminSign(secret, method, target, ts, body));
  const got = enc.encode(sig.toLowerCase());
  if (expected.byteLength !== got.byteLength) return false;
  return crypto.subtle.timingSafeEqual(expected, got);
}
