// whispera-relay: the Whispera Link E2E relay on Workers + Durable Objects.
//
// | Method | Path | Auth |
// | --- | --- | --- |
// | GET | /v1/health | none |
// | POST | /v1/relay/send | WL1 device |
// | GET | /v1/relay/messages | WL1 device (long poll with `wait`, max 30 s) |
// | POST | /v1/relay/ack | WL1 device |
// | GET | /v1/relay/stream | WL1 device (SSE) |
// | GET | /v1/relay/ws | WL1 device (WebSocket upgrade, hibernatable) |
// | POST | /admin/v1/devices | WLADM1 HMAC (origin -> Worker device sync) |
//
// Host devices (record role "host") are usable only while the origin syncs host_allowed: true
// (the account is on its host-owner allowlist). Otherwise they get 403 forbidden as callers and
// look like unknown recipients, and their sockets are closed with 4403.
//
// Wire-compatible with whispera-server's relay routes; the registry, account auth, APNs and
// /v1/notify stay on the origin.

import { adminVerify } from "./admin";
import type { Env } from "./env";
import { nowS, skewOf } from "./env";
import { type ErrorCode, errorBody, errorResponse, statusOf } from "./errors";
import { CTX_DEVICE, CTX_NONCE } from "./relay";
import { type DeviceRecord, hostBlocked, isDeviceRecord, lookupDevice, putDevice, RegistryUnavailable } from "./registry";
import { importLinkKey, isValidDeviceId, isValidNonce, signedHeadersFrom, verifyRequest } from "./wl1";

export { AccountRelay } from "./relay";

const VERSION = "0.1.0";
/** Same message as the origin's 403 for a host whose account is not an allowlisted host owner. */
const HOST_REFUSED = "this host device's account is not allowed to own host devices";
/** Largest accepted request body (a 64 KiB ciphertext is ~87 KiB of base64 JSON). */
const MAX_BODY_BYTES = 256 * 1024;
const RELAY_ROUTES: Record<string, string> = {
  "/v1/relay/send": "POST",
  "/v1/relay/messages": "GET",
  "/v1/relay/ack": "POST",
  "/v1/relay/stream": "GET",
  "/v1/relay/ws": "GET",
};

export default {
  async fetch(request: Request, env: Env): Promise<Response> {
    const url = new URL(request.url);
    try {
      if (url.pathname === "/v1/health" && request.method === "GET") {
        return Response.json({ ok: true, service: "whispera-relay", version: VERSION, protocol: 1, server_time: nowS(), apns: "origin" });
      }
      if (url.pathname === "/admin/v1/devices" && request.method === "POST") {
        return await adminDevices(request, url, env);
      }
      const method = RELAY_ROUTES[url.pathname];
      if (!method) return errorResponse("not_found");
      if (request.method !== method) return new Response(null, { status: 405, headers: { allow: method } });
      return await relay(request, url, env);
    } catch (e) {
      console.error(JSON.stringify({ msg: "unhandled", path: url.pathname, error: String(e) }));
      return errorResponse("internal");
    }
  },
} satisfies ExportedHandler<Env>;

function fail(code: ErrorCode, message?: string): Response {
  return Response.json(errorBody(code, message, nowS()), { status: statusOf(code) });
}

async function readBody(request: Request): Promise<Uint8Array | null> {
  const declared = Number(request.headers.get("content-length") ?? "0");
  if (declared > MAX_BODY_BYTES) return null;
  if (!request.body) return new Uint8Array();
  const reader = request.body.getReader();
  const chunks: Uint8Array[] = [];
  let total = 0;
  for (;;) {
    const { done, value } = await reader.read();
    if (done) break;
    total += value.byteLength;
    if (total > MAX_BODY_BYTES) {
      await reader.cancel();
      return null;
    }
    chunks.push(value);
  }
  const out = new Uint8Array(total);
  let off = 0;
  for (const c of chunks) {
    out.set(c, off);
    off += c.byteLength;
  }
  return out;
}

/** WL1 verification in the Worker (lookup -> revoked -> nonce format -> skew + signature), replay check in the DO. */
async function relay(request: Request, url: URL, env: Env): Promise<Response> {
  const h = signedHeadersFrom(request.headers);
  if (!h) return fail("auth_missing");
  if (!isValidDeviceId(h.deviceId)) return fail("auth_unknown_device");
  let device: DeviceRecord | null;
  try {
    device = await lookupDevice(env, h.deviceId);
  } catch (e) {
    if (e instanceof RegistryUnavailable) {
      console.warn(JSON.stringify({ msg: "registry unavailable", device: h.deviceId, error: e.message }));
      return fail("auth_unavailable", "device registry temporarily unavailable");
    }
    throw e;
  }
  if (!device) return fail("auth_unknown_device");
  if (device.revoked_at !== null) return fail("auth_revoked");
  if (hostBlocked(device)) return fail("forbidden", HOST_REFUSED);
  if (!isValidNonce(h.nonce)) return fail("auth_bad_signature");
  const body = await readBody(request);
  if (body === null) return fail("payload_too_large", "request body too large");
  const key = await importLinkKey(device.link_pub);
  if (!key) return fail("internal");
  const target = url.pathname + url.search;
  const verdict = await verifyRequest(key, h, request.method, target, body, nowS(), skewOf(env));
  if (verdict !== "ok") return fail(verdict);

  const headers = new Headers(request.headers);
  headers.set(CTX_DEVICE, JSON.stringify(device));
  headers.set(CTX_NONCE, h.nonce);
  const forwarded = new Request(request.url, {
    method: request.method,
    headers,
    body: request.method === "GET" ? undefined : body,
  });
  return env.RELAY.getByName(device.account_id).fetch(forwarded);
}

/** Origin -> Worker registry sync: write KV, push revocations straight to the account DO. */
async function adminDevices(request: Request, url: URL, env: Env): Promise<Response> {
  const body = await readBody(request);
  if (body === null) return fail("payload_too_large");
  if (!(await adminVerify(env.RELAY_ADMIN_HMAC, request.method, url.pathname + url.search, request.headers, body, nowS()))) {
    return fail("forbidden", "bad admin signature");
  }
  let parsed: unknown;
  try {
    parsed = JSON.parse(new TextDecoder().decode(body));
  } catch {
    return fail("bad_request", "invalid JSON body");
  }
  const devices = (parsed as { devices?: unknown }).devices;
  if (!Array.isArray(devices) || devices.length > 100 || !devices.every(isDeviceRecord)) {
    return fail("bad_request", "devices must be an array of at most 100 device records");
  }
  for (const d of devices) {
    if (!isValidDeviceId(d.device_id)) return fail("bad_request", "invalid device_id");
  }
  for (const d of devices) {
    await putDevice(env, d);
    const stub = env.RELAY.getByName(d.account_id);
    if (d.revoked_at !== null && d.revoked_at !== undefined) await stub.revoke(d.device_id, d.revoked_at);
    else if (hostBlocked(d)) await stub.suspend(d.device_id);
    else await stub.forget(d.device_id);
  }
  return Response.json({ ok: true, stored: devices.length });
}
