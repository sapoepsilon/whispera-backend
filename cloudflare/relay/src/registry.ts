// Device registry lookups. The origin owns the registry; it pushes every change to
// POST /admin/v1/devices (written to KV here) and answers GET /internal/v1/devices/{id}
// on a KV miss. KV is eventually consistent (~60 s), so revocations are also pushed
// straight to the account Durable Object.

import { adminSign, HDR_ADMIN_SIG, HDR_ADMIN_TS } from "./admin";
import type { Env } from "./env";
import { nowS } from "./env";

export interface DeviceRecord {
  device_id: string;
  account_id: string;
  platform: string;
  link_pub: string;
  revoked_at: number | null;
  /** "host" for a host device; absent for an ordinary one. */
  role?: string | null;
  /** Hosts only: whether the account is on the origin's host-owner allowlist (recomputed on every sync). */
  host_allowed?: boolean;
}

/** A host device whose account may not own hosts: refused as a caller, unknown as a recipient. */
export function hostBlocked(rec: DeviceRecord): boolean {
  return rec.role === "host" && rec.host_allowed !== true;
}

export class RegistryUnavailable extends Error {}

const kvKey = (id: string) => `dev:${id}`;
/** Positive entries self-heal after a day; negatives (unknown ids) expire at KV's minimum TTL. */
const POSITIVE_TTL_S = 24 * 3600;
const NEGATIVE_TTL_S = 60;

export function isDeviceRecord(v: unknown): v is DeviceRecord {
  if (typeof v !== "object" || v === null) return false;
  const r = v as Record<string, unknown>;
  return (
    typeof r.device_id === "string" &&
    typeof r.account_id === "string" &&
    r.account_id.length > 0 &&
    typeof r.platform === "string" &&
    typeof r.link_pub === "string" &&
    (r.revoked_at === null || r.revoked_at === undefined || typeof r.revoked_at === "number") &&
    (r.role === null || r.role === undefined || typeof r.role === "string") &&
    (r.host_allowed === undefined || typeof r.host_allowed === "boolean")
  );
}

export async function putDevice(env: Env, rec: DeviceRecord): Promise<void> {
  const clean: DeviceRecord = {
    device_id: rec.device_id,
    account_id: rec.account_id,
    platform: rec.platform,
    link_pub: rec.link_pub,
    revoked_at: rec.revoked_at ?? null,
  };
  if (rec.role) {
    clean.role = rec.role;
    clean.host_allowed = rec.host_allowed === true;
  }
  await env.DEVICES.put(kvKey(rec.device_id), JSON.stringify(clean), { expirationTtl: POSITIVE_TTL_S });
}

/** Signed request to the origin's /internal/v1 API (WLADM1 + optional Cloudflare Access service token). */
export async function originFetch(env: Env, method: string, path: string, body?: unknown): Promise<Response> {
  if (!env.ORIGIN_URL || !env.RELAY_ADMIN_HMAC) throw new RegistryUnavailable("origin not configured");
  const bytes = body === undefined ? new Uint8Array() : new TextEncoder().encode(JSON.stringify(body));
  const ts = String(nowS());
  const headers = new Headers({
    [HDR_ADMIN_TS]: ts,
    [HDR_ADMIN_SIG]: await adminSign(env.RELAY_ADMIN_HMAC, method, path, ts, bytes),
  });
  if (body !== undefined) headers.set("content-type", "application/json");
  if (env.CF_ACCESS_CLIENT_ID && env.CF_ACCESS_CLIENT_SECRET) {
    headers.set("CF-Access-Client-Id", env.CF_ACCESS_CLIENT_ID);
    headers.set("CF-Access-Client-Secret", env.CF_ACCESS_CLIENT_SECRET);
  }
  const base = env.ORIGIN_URL.replace(/\/+$/, "");
  return fetch(base + path, { method, headers, body: body === undefined ? undefined : bytes });
}

/**
 * KV first, then the origin. Returns null for an unknown device; throws RegistryUnavailable
 * when the registry cannot answer (origin down), so callers report 503, not "unknown".
 */
export async function lookupDevice(env: Env, id: string): Promise<DeviceRecord | null> {
  const cached = await env.DEVICES.get<DeviceRecord | { missing: true }>(kvKey(id), "json");
  if (cached) return "missing" in cached ? null : cached;
  if (!env.ORIGIN_URL) return null;
  let res: Response;
  try {
    res = await originFetch(env, "GET", `/internal/v1/devices/${encodeURIComponent(id)}`);
  } catch (e) {
    throw new RegistryUnavailable(String(e));
  }
  if (res.status === 404) {
    await res.body?.cancel();
    await env.DEVICES.put(kvKey(id), JSON.stringify({ missing: true }), { expirationTtl: NEGATIVE_TTL_S });
    return null;
  }
  if (!res.ok) {
    await res.body?.cancel();
    throw new RegistryUnavailable(`origin ${res.status}`);
  }
  let rec: unknown;
  try {
    rec = await res.json();
  } catch {
    throw new RegistryUnavailable("origin sent a non-JSON device record");
  }
  if (!isDeviceRecord(rec) || rec.device_id !== id) throw new RegistryUnavailable("bad origin record");
  await putDevice(env, rec);
  return rec;
}
