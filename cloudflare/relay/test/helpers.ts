import { env, SELF } from "cloudflare:test";
import type { DeviceRecord } from "../src/registry";

const enc = new TextEncoder();

export function b64(bytes: Uint8Array): string {
  let s = "";
  for (const b of bytes) s += String.fromCharCode(b);
  return btoa(s);
}

function randomBase32(n: number): string {
  const alpha = "abcdefghijklmnopqrstuvwxyz234567";
  const r = crypto.getRandomValues(new Uint8Array(n));
  return Array.from(r, (x) => alpha[x & 31]).join("");
}

export const newDeviceId = () => `dev_${randomBase32(24)}`;
export const newAccountId = () => `acc_${randomBase32(24)}`;
export function newNonce(): string {
  return b64(crypto.getRandomValues(new Uint8Array(16))).replace(/\+/g, "-").replace(/\//g, "_").replace(/=+$/, "");
}

function p1363ToDer(sig: Uint8Array): Uint8Array {
  const int = (b: Uint8Array) => {
    let i = 0;
    while (i < b.length - 1 && b[i] === 0) i++;
    let v = b.subarray(i);
    if (v[0] & 0x80) v = Uint8Array.of(0, ...v);
    return Uint8Array.of(0x02, v.length, ...v);
  };
  const r = int(sig.subarray(0, 32));
  const s = int(sig.subarray(32));
  return Uint8Array.of(0x30, r.length + s.length, ...r, ...s);
}

async function sha256Hex(b: Uint8Array): Promise<string> {
  return Array.from(new Uint8Array(await crypto.subtle.digest("SHA-256", b)), (x) => x.toString(16).padStart(2, "0")).join("");
}

export interface TestDevice {
  rec: DeviceRecord;
  key: CryptoKeyPair;
}

export async function makeDevice(
  accountId: string,
  platform = "ios",
  opts: { store?: boolean; role?: string; hostAllowed?: boolean } = {},
): Promise<TestDevice> {
  const key = (await crypto.subtle.generateKey({ name: "ECDSA", namedCurve: "P-256" }, true, ["sign", "verify"])) as CryptoKeyPair;
  const raw = new Uint8Array((await crypto.subtle.exportKey("raw", key.publicKey)) as ArrayBuffer);
  const rec: DeviceRecord = { device_id: newDeviceId(), account_id: accountId, platform, link_pub: b64(raw), revoked_at: null };
  if (opts.role !== undefined) rec.role = opts.role;
  if (opts.hostAllowed !== undefined) rec.host_allowed = opts.hostAllowed;
  if (opts.store !== false) await env.DEVICES.put(`dev:${rec.device_id}`, JSON.stringify(rec));
  return { rec, key };
}

export async function signHeaders(
  d: TestDevice,
  method: string,
  target: string,
  body: Uint8Array = new Uint8Array(),
  opts: { ts?: number; nonce?: string; deviceId?: string } = {},
): Promise<Record<string, string>> {
  const ts = String(opts.ts ?? Math.floor(Date.now() / 1000));
  const nonce = opts.nonce ?? newNonce();
  const deviceId = opts.deviceId ?? d.rec.device_id;
  const sts = `WL1\n${method}\n${target}\n${await sha256Hex(body)}\n${ts}\n${nonce}\n${deviceId}`;
  const sig = new Uint8Array(await crypto.subtle.sign({ name: "ECDSA", hash: "SHA-256" }, d.key.privateKey, enc.encode(sts)));
  return {
    "X-WL-Device": deviceId,
    "X-WL-Timestamp": ts,
    "X-WL-Nonce": nonce,
    "X-WL-Signature": b64(p1363ToDer(sig)),
  };
}

export async function call(
  d: TestDevice,
  method: "GET" | "POST",
  target: string,
  json?: unknown,
  opts: { ts?: number; nonce?: string; headers?: Record<string, string> } = {},
): Promise<Response> {
  const body = json === undefined ? new Uint8Array() : enc.encode(JSON.stringify(json));
  const headers = { ...(await signHeaders(d, method, target, body, opts)), ...(opts.headers ?? {}) };
  if (json !== undefined) headers["content-type"] = "application/json";
  return SELF.fetch(`https://relay.test${target}`, { method, headers, body: json === undefined ? undefined : body });
}

export const blob = (n = 16) => b64(new Uint8Array(n).fill(7));

export async function openSocket(d: TestDevice, after = 0): Promise<{ ws: WebSocket; frames: Record<string, unknown>[]; next: () => Promise<Record<string, unknown>> }> {
  const target = `/v1/relay/ws?after=${after}`;
  const res = await SELF.fetch(`https://relay.test${target}`, { headers: { ...(await signHeaders(d, "GET", target)), Upgrade: "websocket" } });
  if (res.status !== 101 || !res.webSocket) throw new Error(`upgrade failed: ${res.status} ${await res.text()}`);
  const ws = res.webSocket;
  const frames: Record<string, unknown>[] = [];
  const waiters: ((f: Record<string, unknown>) => void)[] = [];
  ws.addEventListener("message", (e) => {
    const f = typeof e.data === "string" && e.data !== "pong" ? (JSON.parse(e.data) as Record<string, unknown>) : { raw: e.data };
    const w = waiters.shift();
    if (w) w(f);
    else frames.push(f);
  });
  ws.accept();
  const next = () =>
    new Promise<Record<string, unknown>>((resolve, reject) => {
      const f = frames.shift();
      if (f) return resolve(f);
      const t = setTimeout(() => reject(new Error("no frame within 3 s")), 3000);
      waiters.push((x) => {
        clearTimeout(t);
        resolve(x);
      });
    });
  return { ws, frames, next };
}
