import { env, evictDurableObject, runDurableObjectAlarm, runInDurableObject, SELF } from "cloudflare:test";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { adminSign } from "../src/admin";
import type { AccountRelay } from "../src/relay";
import { blob, call, makeDevice, newAccountId, newDeviceId, newNonce, openSocket, signHeaders, type TestDevice } from "./helpers";

type Json = Record<string, any>;
const enc = new TextEncoder();

interface OriginCall {
  method: string;
  path: string;
  body: string;
  headers: Headers;
}

/** Stubs the origin (https://origin.test); everything else is a test bug. */
const defaultOrigin = (c: OriginCall) =>
  c.path.startsWith("/internal/v1/devices/") ? new Response(null, { status: 404 }) : new Response(null, { status: 204 });

function stubOrigin(handler: (c: OriginCall) => Response | Promise<Response> = defaultOrigin) {
  const calls: OriginCall[] = [];
  vi.stubGlobal("fetch", async (input: RequestInfo | URL, init?: RequestInit) => {
    const req = new Request(input, init);
    const url = new URL(req.url);
    if (url.origin !== "https://origin.test") throw new Error(`unexpected fetch ${req.url}`);
    const c = { method: req.method, path: url.pathname, body: await req.text(), headers: req.headers };
    calls.push(c);
    return handler(c);
  });
  return calls;
}

async function pair(platformA = "macos", platformB = "ios"): Promise<[TestDevice, TestDevice, string]> {
  const acct = newAccountId();
  return [await makeDevice(acct, platformA), await makeDevice(acct, platformB), acct];
}

async function admin(body: unknown, opts: { secret?: string; ts?: number } = {}): Promise<Response> {
  const bytes = enc.encode(JSON.stringify(body));
  const ts = String(opts.ts ?? Math.floor(Date.now() / 1000));
  const sig = await adminSign(opts.secret ?? "test-secret", "POST", "/admin/v1/devices", ts, bytes);
  return SELF.fetch("https://relay.test/admin/v1/devices", {
    method: "POST",
    headers: { "x-wl-admin-timestamp": ts, "x-wl-admin-signature": sig, "content-type": "application/json" },
    body: bytes,
  });
}

let origin: OriginCall[];
beforeEach(() => {
  origin = stubOrigin();
});
afterEach(() => {
  vi.unstubAllGlobals();
});

describe("health", () => {
  it("is unauthenticated", async () => {
    const r = await SELF.fetch("https://relay.test/v1/health");
    expect(r.status).toBe(200);
    expect(((await r.json()) as Json).service).toBe("whispera-relay");
  });
});

describe("WL1 auth", () => {
  it("accepts a valid signature", async () => {
    const [a] = await pair();
    const r = await call(a, "GET", "/v1/relay/messages?after=0");
    expect(r.status).toBe(200);
    expect(await r.json()).toEqual({ messages: [] });
  });

  it("refuses missing headers, bad signature, wrong body, wrong target", async () => {
    const [a, b] = await pair();
    let r = await SELF.fetch("https://relay.test/v1/relay/messages");
    expect(r.status).toBe(401);
    expect(((await r.json()) as Json).error.code).toBe("auth_missing");

    // b's id signed with a's key.
    const forged = await signHeaders(a, "GET", "/v1/relay/messages", undefined, { deviceId: b.rec.device_id });
    r = await SELF.fetch("https://relay.test/v1/relay/messages", { headers: forged });
    expect(r.status).toBe(401);
    expect(((await r.json()) as Json).error).toMatchObject({ code: "auth_bad_signature", type: "auth_error" });

    const h = await signHeaders(a, "POST", "/v1/relay/ack", enc.encode('{"up_to_seq":1}'));
    r = await SELF.fetch("https://relay.test/v1/relay/ack", { method: "POST", headers: h, body: '{"up_to_seq":2}' });
    expect(((await r.json()) as Json).error.code).toBe("auth_bad_signature");

    const h2 = await signHeaders(a, "GET", "/v1/relay/messages?after=0");
    r = await SELF.fetch("https://relay.test/v1/relay/messages?after=1", { headers: h2 });
    expect(((await r.json()) as Json).error.code).toBe("auth_bad_signature");

    const h3 = await signHeaders(a, "GET", "/v1/relay/messages", undefined, { nonce: "short" });
    r = await SELF.fetch("https://relay.test/v1/relay/messages", { headers: h3 });
    expect(((await r.json()) as Json).error.code).toBe("auth_bad_signature");
  });

  it("refuses clock skew beyond 60 s and reports server_time", async () => {
    const [a] = await pair();
    const now = Math.floor(Date.now() / 1000);
    expect((await call(a, "GET", "/v1/relay/messages", undefined, { ts: now - 59 })).status).toBe(200);
    const r = await call(a, "GET", "/v1/relay/messages", undefined, { ts: now - 120 });
    expect(r.status).toBe(401);
    const e = ((await r.json()) as Json).error;
    expect(e.code).toBe("auth_clock_skew");
    expect(Math.abs(e.server_time - now)).toBeLessThan(5);
  });

  it("refuses a replayed nonce (same signed bytes twice)", async () => {
    const [a] = await pair();
    const h = await signHeaders(a, "GET", "/v1/relay/messages");
    expect((await SELF.fetch("https://relay.test/v1/relay/messages", { headers: h })).status).toBe(200);
    const r = await SELF.fetch("https://relay.test/v1/relay/messages", { headers: h });
    expect(r.status).toBe(401);
    expect(((await r.json()) as Json).error.code).toBe("auth_replay");
  });

  it("a forged request does not burn the nonce", async () => {
    const [a, b] = await pair();
    const nonce = newNonce();
    const forged = await signHeaders(a, "GET", "/v1/relay/messages", undefined, { deviceId: b.rec.device_id, nonce });
    await SELF.fetch("https://relay.test/v1/relay/messages", { headers: forged });
    expect((await call(b, "GET", "/v1/relay/messages", undefined, { nonce })).status).toBe(200);
  });

  it("refuses unknown and revoked devices", async () => {
    const acct = newAccountId();
    const ghost = await makeDevice(acct, "ios", { store: false });
    origin = stubOrigin(() => Response.json({ error: { code: "not_found" } }, { status: 404 }));
    let r = await call(ghost, "GET", "/v1/relay/messages");
    expect(((await r.json()) as Json).error.code).toBe("auth_unknown_device");

    const revoked = await makeDevice(acct, "ios", { store: false });
    await env.DEVICES.put(`dev:${revoked.rec.device_id}`, JSON.stringify({ ...revoked.rec, revoked_at: 1 }));
    r = await call(revoked, "GET", "/v1/relay/messages");
    expect(((await r.json()) as Json).error.code).toBe("auth_revoked");
  });

  it("405 on the wrong method, 404 on unknown paths", async () => {
    expect((await SELF.fetch("https://relay.test/v1/relay/send")).status).toBe(405);
    expect((await SELF.fetch("https://relay.test/v1/devices")).status).toBe(404);
  });
});

describe("KV miss -> origin lookup", () => {
  it("fetches the record from the origin, signed, and caches it in KV", async () => {
    const acct = newAccountId();
    const d = await makeDevice(acct, "ios", { store: false });
    origin = stubOrigin((c) => (c.path === `/internal/v1/devices/${d.rec.device_id}` ? Response.json(d.rec) : new Response(null, { status: 204 })));
    expect((await call(d, "GET", "/v1/relay/messages")).status).toBe(200);
    const lookups = origin.filter((c) => c.path.startsWith("/internal/v1/devices/"));
    expect(lookups).toHaveLength(1);
    expect(lookups[0].headers.get("x-wl-admin-signature")).toMatch(/^[0-9a-f]{64}$/);
    expect(await env.DEVICES.get(`dev:${d.rec.device_id}`, "json")).toEqual(d.rec);
    expect((await call(d, "GET", "/v1/relay/messages")).status).toBe(200);
    expect(origin.filter((c) => c.path.startsWith("/internal/v1/devices/"))).toHaveLength(1);
  });

  it("caches a 404 briefly (no origin flood) and reports unknown device", async () => {
    const d = await makeDevice(newAccountId(), "ios", { store: false });
    origin = stubOrigin(() => new Response(null, { status: 404 }));
    await call(d, "GET", "/v1/relay/messages");
    const r = await call(d, "GET", "/v1/relay/messages");
    expect(((await r.json()) as Json).error.code).toBe("auth_unknown_device");
    expect(origin).toHaveLength(1);
  });

  it("origin down -> 503 auth_unavailable, not unknown_device", async () => {
    const d = await makeDevice(newAccountId(), "ios", { store: false });
    origin = stubOrigin(() => new Response("bad gateway", { status: 502 }));
    const r = await call(d, "GET", "/v1/relay/messages");
    expect(r.status).toBe(503);
    expect(((await r.json()) as Json).error.code).toBe("auth_unavailable");
  });

  it("resolves an uncached recipient on send through the origin", async () => {
    const [a] = await pair();
    const b = await makeDevice(a.rec.account_id, "ios", { store: false });
    origin = stubOrigin((c) => (c.path.endsWith(b.rec.device_id) ? Response.json(b.rec) : new Response(null, { status: 204 })));
    const r = await call(a, "POST", "/v1/relay/send", { to: b.rec.device_id, ciphertext: "AAEC" });
    expect(r.status).toBe(201);
  });
});

describe("mailbox: send / fetch / ack / caps", () => {
  it("round-trips, clamps TTL and enforces caps like crates/relay", async () => {
    const [a, b] = await pair();
    const now = Math.floor(Date.now() / 1000);
    let r = await call(a, "POST", "/v1/relay/send", { to: b.rec.device_id, ciphertext: "AAEC" });
    expect(r.status).toBe(201);
    const s1 = (await r.json()) as Json;
    expect(s1.expires_at - now).toBeGreaterThanOrEqual(24 * 3600 - 2);
    r = await call(a, "POST", "/v1/relay/send", { to: b.rec.device_id, ciphertext: "AAEC", ttl_s: 10_000_000 });
    expect(((await r.json()) as Json).expires_at - now).toBeLessThanOrEqual(7 * 24 * 3600 + 2);

    const err = async (body: Json) => ((await (await call(a, "POST", "/v1/relay/send", body)).json()) as Json).error;
    expect((await err({ to: b.rec.device_id, ciphertext: "not base64!" })).code).toBe("bad_request");
    expect((await err({ to: b.rec.device_id, ciphertext: "" })).code).toBe("bad_request");
    expect((await err({ to: b.rec.device_id, ciphertext: "AAEC", ttl_s: 0 })).code).toBe("bad_request");
    expect((await err({ to: a.rec.device_id, ciphertext: "AAEC" })).message).toBe("cannot send to yourself");
    expect((await err({ to: "dev_nobody", ciphertext: "AAEC" })).code).toBe("not_found");
    expect((await err({ to: b.rec.device_id, ciphertext: blob(64 * 1024 + 1) })).code).toBe("payload_too_large");
    const bad = await call(a, "POST", "/v1/relay/send", { nope: 1 });
    expect(bad.status).toBe(400);

    r = await call(b, "GET", "/v1/relay/messages?after=0");
    const msgs = ((await r.json()) as Json).messages as Json[];
    expect(msgs).toHaveLength(2);
    expect(msgs[0]).toMatchObject({ from: a.rec.device_id, ciphertext: "AAEC" });
    expect(Object.keys(msgs[0]).sort()).toEqual(["ciphertext", "created_at", "expires_at", "from", "seq"]);
    r = await call(b, "GET", `/v1/relay/messages?after=${msgs[0].seq}`);
    expect(((await r.json()) as Json).messages).toHaveLength(1);
    r = await call(b, "GET", "/v1/relay/messages?after=0&limit=1");
    expect(((await r.json()) as Json).messages).toHaveLength(1);

    r = await call(b, "POST", "/v1/relay/ack", { up_to_seq: msgs[1].seq });
    expect(await r.json()).toEqual({ deleted: 2 });
    r = await call(b, "GET", "/v1/relay/messages");
    expect(((await r.json()) as Json).messages).toEqual([]);
  });

  it("mailbox_full at 1000 messages per recipient", async () => {
    const [a, b] = await pair();
    const stub = env.RELAY.getByName(a.rec.account_id);
    await runInDurableObject(stub, (_i: AccountRelay, state) => {
      const exp = Math.floor(Date.now() / 1000) + 3600;
      for (let i = 0; i < 1000; i++) {
        state.storage.sql.exec(
          "INSERT INTO mailbox (recipient, sender, ciphertext, size, created_at, expires_at) VALUES (?, ?, 'AAEC', 3, 0, ?)",
          b.rec.device_id,
          a.rec.device_id,
          exp,
        );
      }
    });
    const r = await call(a, "POST", "/v1/relay/send", { to: b.rec.device_id, ciphertext: "AAEC" });
    expect(r.status).toBe(429);
    expect(((await r.json()) as Json).error.code).toBe("mailbox_full");
  });

  it("expired messages are invisible and purged by the alarm", async () => {
    const [a, b] = await pair();
    await call(a, "POST", "/v1/relay/send", { to: b.rec.device_id, ciphertext: "AAEC", ttl_s: 30 });
    const stub = env.RELAY.getByName(a.rec.account_id);
    await runInDurableObject(stub, (_i: AccountRelay, state) => {
      state.storage.sql.exec("UPDATE mailbox SET expires_at = ?", Math.floor(Date.now() / 1000) - 1);
    });
    const r = await call(b, "GET", "/v1/relay/messages");
    expect(((await r.json()) as Json).messages).toEqual([]);
    expect(await runDurableObjectAlarm(stub)).toBe(true);
    const left = await runInDurableObject(stub, (_i: AccountRelay, state) => state.storage.sql.exec("SELECT COUNT(*) AS n FROM mailbox").one().n);
    expect(left).toBe(0);
  });

  it("long poll returns as soon as mail arrives", async () => {
    const [a, b] = await pair();
    const started = Date.now();
    const poll = call(b, "GET", "/v1/relay/messages?after=0&wait=10");
    await new Promise((r) => setTimeout(r, 200));
    await call(a, "POST", "/v1/relay/send", { to: b.rec.device_id, ciphertext: "AAEC" });
    const res = await poll;
    expect(((await res.json()) as Json).messages).toHaveLength(1);
    expect(Date.now() - started).toBeLessThan(5000);
  });

  it("long poll times out empty", async () => {
    const [, b] = await pair();
    const started = Date.now();
    const res = await call(b, "GET", "/v1/relay/messages?wait=1");
    expect(await res.json()).toEqual({ messages: [] });
    expect(Date.now() - started).toBeGreaterThanOrEqual(900);
  });

  it("SSE stream delivers the backlog then live messages", async () => {
    const [a, b] = await pair();
    await call(a, "POST", "/v1/relay/send", { to: b.rec.device_id, ciphertext: "AAEC" });
    const res = await call(b, "GET", "/v1/relay/stream?after=0");
    expect(res.headers.get("content-type")).toBe("text/event-stream");
    const reader = res.body!.getReader();
    const dec = new TextDecoder();
    let text = "";
    const readUntil = async (n: number) => {
      while ((text.match(/event: message/g) ?? []).length < n) {
        const { value, done } = await reader.read();
        if (done) break;
        text += dec.decode(value);
      }
    };
    await readUntil(1);
    await call(a, "POST", "/v1/relay/send", { to: b.rec.device_id, ciphertext: "AAAA" });
    await readUntil(2);
    await reader.cancel();
    const events = text.split("\n\n").filter((e) => e.startsWith("event: message"));
    expect(events).toHaveLength(2);
    expect(events[0]).toMatch(/^event: message\nid: \d+\ndata: \{/);
    expect(JSON.parse(events[1].split("data: ")[1]).ciphertext).toBe("AAAA");
  });
});

describe("cross-account isolation", () => {
  it("cannot send to, or read, another account's device", async () => {
    const [a, b] = await pair();
    const [x] = await pair();
    let r = await call(x, "POST", "/v1/relay/send", { to: b.rec.device_id, ciphertext: "AAEC" });
    expect(r.status).toBe(404);
    expect(((await r.json()) as Json).error.code).toBe("not_found");
    await call(a, "POST", "/v1/relay/send", { to: b.rec.device_id, ciphertext: "AAEC" });
    r = await call(x, "GET", "/v1/relay/messages");
    expect(((await r.json()) as Json).messages).toEqual([]);
    // The other account's DO never even saw b's mailbox.
    const other = await runInDurableObject(env.RELAY.getByName(x.rec.account_id), (_i: AccountRelay, s) =>
      s.storage.sql.exec("SELECT COUNT(*) AS n FROM mailbox").one().n,
    );
    expect(other).toBe(0);
  });

  it("does not cache another account's records in this account's DO", async () => {
    const [a] = await pair();
    const [y] = await pair();
    await call(a, "POST", "/v1/relay/send", { to: y.rec.device_id, ciphertext: "AAEC" });
    const cached = await runInDurableObject(env.RELAY.getByName(a.rec.account_id), (_i: AccountRelay, s) =>
      s.storage.sql.exec("SELECT COUNT(*) AS n FROM devices WHERE device = ?", y.rec.device_id).one().n,
    );
    expect(cached).toBe(0);
  });
});

describe("WebSocket", () => {
  it("refuses an unsigned or replayed upgrade with an HTTP error", async () => {
    const [a] = await pair();
    let r = await SELF.fetch("https://relay.test/v1/relay/ws?after=0", { headers: { Upgrade: "websocket" } });
    expect(r.status).toBe(401);
    const h = await signHeaders(a, "GET", "/v1/relay/ws?after=0");
    await SELF.fetch("https://relay.test/v1/relay/ws?after=0", { headers: { ...h, Upgrade: "websocket" } });
    r = await SELF.fetch("https://relay.test/v1/relay/ws?after=0", { headers: { ...h, Upgrade: "websocket" } });
    expect(((await r.json()) as Json).error.code).toBe("auth_replay");
  });

  it("delivers backlog, live HTTP sends, in-socket sends and acks", async () => {
    const [mac, phone] = await pair();
    await call(phone, "POST", "/v1/relay/send", { to: mac.rec.device_id, ciphertext: "AAEC" });
    const m = await openSocket(mac);
    const backlog = await m.next();
    expect(backlog).toMatchObject({ t: "msg", from: phone.rec.device_id, ciphertext: "AAEC" });

    await call(phone, "POST", "/v1/relay/send", { to: mac.rec.device_id, ciphertext: "AAAA" });
    const live = await m.next();
    expect(live).toMatchObject({ t: "msg", ciphertext: "AAAA" });

    m.ws.send(JSON.stringify({ t: "send", id: "c1", to: phone.rec.device_id, ciphertext: "AQID", ttl_s: 120 }));
    const sent = await m.next();
    expect(sent).toMatchObject({ t: "sent", id: "c1" });
    const r = await call(phone, "GET", "/v1/relay/messages");
    expect(((await r.json()) as Json).messages[0]).toMatchObject({ from: mac.rec.device_id, ciphertext: "AQID", seq: sent.seq });

    m.ws.send(JSON.stringify({ t: "send", id: "c2", to: newDeviceId(), ciphertext: "AQID" }));
    expect(await m.next()).toMatchObject({ t: "err", id: "c2", code: "not_found" });
    m.ws.send("{not json");
    expect(await m.next()).toMatchObject({ t: "err", code: "bad_request" });

    m.ws.send(JSON.stringify({ t: "ack", up_to: live.seq }));
    expect(await m.next()).toEqual({ t: "acked", up_to: live.seq, deleted: 2 });
    m.ws.close(1000, "bye");
  });

  it("answers ping with pong without waking the object", async () => {
    const [mac] = await pair();
    const m = await openSocket(mac);
    m.ws.send("ping");
    expect(await m.next()).toEqual({ raw: "pong" });
    m.ws.close(1000);
  });

  it("survives hibernation: attachment and delivery work after eviction", async () => {
    const [mac, phone] = await pair();
    const m = await openSocket(mac);
    const stub = env.RELAY.getByName(mac.rec.account_id);
    await evictDurableObject(stub); // webSockets: "hibernate" by default
    // A frame wakes a fresh instance, which recovers the sender from the serialized attachment.
    m.ws.send(JSON.stringify({ t: "send", id: "h1", to: phone.rec.device_id, ciphertext: "AQID" }));
    expect(await m.next()).toMatchObject({ t: "sent", id: "h1" });
    await evictDurableObject(stub);
    // An HTTP send to a fresh instance still finds the hibernated socket by its tag.
    await call(phone, "POST", "/v1/relay/send", { to: mac.rec.device_id, ciphertext: "AAEC" });
    expect(await m.next()).toMatchObject({ t: "msg", from: phone.rec.device_id });
    const n = await runInDurableObject(stub, (_i: AccountRelay, s) => s.getWebSockets(mac.rec.device_id).length);
    expect(n).toBe(1);
    m.ws.close(1000);
  });

  it("an origin revocation closes the socket with 4401 and refuses the device", async () => {
    const [mac, phone] = await pair();
    const m = await openSocket(mac);
    const closed = new Promise<CloseEvent>((r) => m.ws.addEventListener("close", (e) => r(e as CloseEvent)));
    const res = await admin({ devices: [{ ...mac.rec, revoked_at: Math.floor(Date.now() / 1000) }] });
    expect(res.status).toBe(200);
    expect((await closed).code).toBe(4401);
    // KV now says revoked, and the DO refuses it even if KV were stale.
    await env.DEVICES.put(`dev:${mac.rec.device_id}`, JSON.stringify(mac.rec));
    const r = await call(mac, "GET", "/v1/relay/messages");
    expect(((await r.json()) as Json).error.code).toBe("auth_revoked");
    const s = await call(phone, "POST", "/v1/relay/send", { to: mac.rec.device_id, ciphertext: "AAEC" });
    expect(s.status).toBe(404);
  });

  it("revocation ends a pending long poll with auth_revoked", async () => {
    const [mac] = await pair();
    const poll = call(mac, "GET", "/v1/relay/messages?wait=10");
    await new Promise((r) => setTimeout(r, 200));
    await admin({ devices: [{ ...mac.rec, revoked_at: 1 }] });
    const r = await poll;
    expect(((await r.json()) as Json).error.code).toBe("auth_revoked");
  });
});

describe("host devices", () => {
  const ct = "AAEC";
  /** status + body of a send, for "looks exactly like an unknown recipient" checks. */
  async function sendResult(from: TestDevice, to: string): Promise<[number, unknown]> {
    const r = await call(from, "POST", "/v1/relay/send", { to, ciphertext: ct });
    return [r.status, await r.json()];
  }

  it("an allowed host relays with its account's devices", async () => {
    const acct = newAccountId();
    const host = await makeDevice(acct, "linux", { role: "host", hostAllowed: true });
    const phone = await makeDevice(acct, "ios");
    expect((await sendResult(phone, host.rec.device_id))[0]).toBe(201);
    const r = await call(host, "GET", "/v1/relay/messages");
    expect(r.status).toBe(200);
    expect(((await r.json()) as Json).messages[0]).toMatchObject({ from: phone.rec.device_id, ciphertext: ct });
    expect((await sendResult(host, phone.rec.device_id))[0]).toBe(201);
  });

  it("a host without host_allowed: true is forbidden and looks unknown as a recipient", async () => {
    for (const hostAllowed of [false, undefined]) {
      const acct = newAccountId();
      const host = await makeDevice(acct, "linux", { role: "host", hostAllowed });
      const phone = await makeDevice(acct, "ios");
      const r = await call(host, "GET", "/v1/relay/messages");
      expect(r.status).toBe(403);
      expect(((await r.json()) as Json).error.code).toBe("forbidden");
      const [s, body] = await sendResult(phone, host.rec.device_id);
      expect(s).toBe(404);
      expect([s, body]).toEqual(await sendResult(phone, newDeviceId()));
    }
  });

  it("another account's host looks exactly like an unknown recipient", async () => {
    const host = await makeDevice(newAccountId(), "linux", { role: "host", hostAllowed: true });
    const [x] = await pair();
    const [s, body] = await sendResult(x, host.rec.device_id);
    expect(s).toBe(404);
    expect([s, body]).toEqual(await sendResult(x, newDeviceId()));
  });

  it("an origin sync with host_allowed: false closes sockets with 4403 and refuses the host until re-allowed", async () => {
    const acct = newAccountId();
    const host = await makeDevice(acct, "linux", { role: "host", hostAllowed: true });
    const phone = await makeDevice(acct, "ios");
    await sendResult(phone, host.rec.device_id);
    const m = await openSocket(host);
    expect(await m.next()).toMatchObject({ t: "msg" });
    const closed = new Promise<CloseEvent>((r) => m.ws.addEventListener("close", (e) => r(e as CloseEvent)));
    const res = await admin({ devices: [{ ...host.rec, host_allowed: false }] });
    expect(res.status).toBe(200);
    expect((await closed).code).toBe(4403);
    expect(await env.DEVICES.get(`dev:${host.rec.device_id}`, "json")).toMatchObject({ role: "host", host_allowed: false });
    // The DO refuses it even if KV were stale.
    await env.DEVICES.put(`dev:${host.rec.device_id}`, JSON.stringify(host.rec));
    const r = await call(host, "GET", "/v1/relay/messages");
    expect(r.status).toBe(403);
    expect(((await r.json()) as Json).error.code).toBe("forbidden");
    const [s, body] = await sendResult(phone, host.rec.device_id);
    expect([s, body]).toEqual(await sendResult(phone, newDeviceId()));
    // Re-allowed: works again and the queued mail survived.
    await admin({ devices: [{ ...host.rec, host_allowed: true }] });
    const again = await call(host, "GET", "/v1/relay/messages");
    expect(again.status).toBe(200);
    expect(((await again.json()) as Json).messages).toHaveLength(1);
  });

  it("a host suspension ends a pending long poll with forbidden", async () => {
    const host = await makeDevice(newAccountId(), "linux", { role: "host", hostAllowed: true });
    const poll = call(host, "GET", "/v1/relay/messages?wait=10");
    await new Promise((r) => setTimeout(r, 200));
    await admin({ devices: [{ ...host.rec, host_allowed: false }] });
    const r = await poll;
    expect(((await r.json()) as Json).error.code).toBe("forbidden");
  });

  it("admin sync keeps role and host_allowed and validates their types", async () => {
    const rec = { device_id: newDeviceId(), account_id: newAccountId(), platform: "linux", link_pub: "BAAA", revoked_at: null, role: "host", host_allowed: true };
    expect((await admin({ devices: [rec] })).status).toBe(200);
    expect(await env.DEVICES.get(`dev:${rec.device_id}`, "json")).toEqual(rec);
    expect((await admin({ devices: [{ ...rec, host_allowed: "yes" }] })).status).toBe(400);
    expect((await admin({ devices: [{ ...rec, role: 1 }] })).status).toBe(400);
  });
});

describe("admin sync", () => {
  it("rejects bad or stale signatures", async () => {
    expect((await admin({ devices: [] }, { secret: "wrong" })).status).toBe(403);
    expect((await admin({ devices: [] }, { ts: Math.floor(Date.now() / 1000) - 300 })).status).toBe(403);
    const r = await SELF.fetch("https://relay.test/admin/v1/devices", { method: "POST", body: "{}" });
    expect(r.status).toBe(403);
  });

  it("stores device records in KV and validates them", async () => {
    const acct = newAccountId();
    const rec = { device_id: newDeviceId(), account_id: acct, platform: "ios", link_pub: "BAAA", revoked_at: null };
    const r = await admin({ devices: [rec] });
    expect(await r.json()).toEqual({ ok: true, stored: 1 });
    expect(await env.DEVICES.get(`dev:${rec.device_id}`, "json")).toEqual(rec);
    expect((await admin({ devices: [{ ...rec, account_id: 5 }] })).status).toBe(400);
    expect((await admin({ devices: new Array(101).fill(rec) })).status).toBe(400);
  });
});

describe("push hooks to the origin", () => {
  it("posts Mac presence (HMAC-signed) on socket open and from the alarm heartbeat", async () => {
    const [mac] = await pair();
    const m = await openSocket(mac);
    await new Promise((r) => setTimeout(r, 50));
    const hits = () =>
      origin.filter((c) => c.path === "/internal/v1/relay/presence" && JSON.parse(c.body).device_id === mac.rec.device_id);
    expect(hits().length).toBeGreaterThanOrEqual(1);
    expect(JSON.parse(hits()[0].body)).toMatchObject({ device_id: mac.rec.device_id });
    expect(hits()[0].headers.get("x-wl-admin-signature")).toMatch(/^[0-9a-f]{64}$/);
    const before = hits().length;
    expect(await runDurableObjectAlarm(env.RELAY.getByName(mac.rec.account_id))).toBe(true);
    expect(hits().length).toBe(before + 1);
    m.ws.close(1000);
  });

  it("asks the origin to wake an offline phone once per minute (WAKE_ON_QUEUE)", async () => {
    const [mac, phone] = await pair();
    await call(mac, "POST", "/v1/relay/send", { to: phone.rec.device_id, ciphertext: "AAEC" });
    await call(mac, "POST", "/v1/relay/send", { to: phone.rec.device_id, ciphertext: "AAEC" });
    await new Promise((r) => setTimeout(r, 50));
    const wakes = origin.filter((c) => c.path === "/internal/v1/relay/wake");
    expect(wakes).toHaveLength(1);
    expect(JSON.parse(wakes[0].body)).toEqual({ device_id: phone.rec.device_id, from: mac.rec.device_id });
  });

  it("does not wake a phone that has a socket open", async () => {
    const [mac, phone] = await pair();
    const p = await openSocket(phone);
    await call(mac, "POST", "/v1/relay/send", { to: phone.rec.device_id, ciphertext: "AAEC" });
    expect(await p.next()).toMatchObject({ t: "msg" });
    expect(origin.filter((c) => c.path === "/internal/v1/relay/wake")).toHaveLength(0);
    p.ws.close(1000);
  });
});
