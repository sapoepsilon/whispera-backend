// AccountRelay: one Durable Object per account (idFromName(account_id)).
//
// Holds the account's mailbox (opaque sealed blobs, per-recipient seq cursor), the WL1
// replay cache, revocations pushed by the origin, every device's hibernatable WebSocket,
// in-memory long-poll / SSE waiters, and Mac presence. Semantics mirror crates/relay and
// the HTTP handlers in crates/server/src/lib.rs.
//
// The Worker verifies WL1 signatures and resolves the calling device before forwarding;
// the DO is only reachable through the Worker, so the forwarded context is trusted.

import { DurableObject } from "cloudflare:workers";
import type { Env } from "./env";
import { nowS, skewOf } from "./env";
import { type ErrorCode, errorBody, RelayHttpError, statusOf } from "./errors";
import { type DeviceRecord, hostBlocked, lookupDevice, originFetch, RegistryUnavailable } from "./registry";
import { decodeBase64Strict, isValidDeviceId } from "./wl1";

export const LIMITS = {
  maxCiphertextBytes: 64 * 1024,
  defaultTtlS: 24 * 3600,
  maxTtlS: 7 * 24 * 3600,
  maxMessagesPerDevice: 1000,
  maxBytesPerDevice: 16 * 1024 * 1024,
  fetchLimit: 100,
  maxWaitS: 30,
};

/** Header carrying the verified caller (JSON DeviceRecord) from the Worker to the DO. */
export const CTX_DEVICE = "x-relay-device";
/** Header carrying the verified request's nonce, consumed here (replay cache). */
export const CTX_NONCE = "x-relay-nonce";

const ALARM_PERIOD_MS = 60_000;
const PRESENCE_INTERVAL_S = 60;
const WAKE_INTERVAL_S = 60;
const SSE_KEEPALIVE_MS = 15_000;
const DEVICE_CACHE_S = 300;
export const WS_CLOSE_REVOKED = 4401;
/** Close code for a host device whose account was removed from the host-owner allowlist. */
export const WS_CLOSE_FORBIDDEN = 4403;
const HOST_REFUSED = "this host device's account is not allowed to own host devices";

export interface RelayMessage {
  seq: number;
  from: string;
  ciphertext: string;
  expires_at: number;
  created_at: number;
}

interface SocketAttachment {
  deviceId: string;
  accountId: string;
  platform: string;
}

type Waiter = () => void;

export class AccountRelay extends DurableObject<Env> {
  private sql: SqlStorage;
  private waiters = new Map<string, Set<Waiter>>();
  private lastPresence = new Map<string, number>();
  private lastWake = new Map<string, number>();
  private alarmKnown = false;

  constructor(ctx: DurableObjectState, env: Env) {
    super(ctx, env);
    this.sql = ctx.storage.sql;
    ctx.blockConcurrencyWhile(async () => {
      this.sql.exec(`
        CREATE TABLE IF NOT EXISTS mailbox (
          seq INTEGER PRIMARY KEY AUTOINCREMENT,
          recipient TEXT NOT NULL,
          sender TEXT NOT NULL,
          ciphertext TEXT NOT NULL,
          size INTEGER NOT NULL,
          created_at INTEGER NOT NULL,
          expires_at INTEGER NOT NULL
        );
        CREATE INDEX IF NOT EXISTS mailbox_recipient ON mailbox (recipient, seq);
        CREATE INDEX IF NOT EXISTS mailbox_expiry ON mailbox (expires_at);
        CREATE TABLE IF NOT EXISTS nonces (
          device TEXT NOT NULL,
          nonce TEXT NOT NULL,
          exp INTEGER NOT NULL,
          PRIMARY KEY (device, nonce)
        ) WITHOUT ROWID;
        CREATE TABLE IF NOT EXISTS revoked (device TEXT PRIMARY KEY, at INTEGER NOT NULL) WITHOUT ROWID;
        CREATE TABLE IF NOT EXISTS suspended (device TEXT PRIMARY KEY) WITHOUT ROWID;
        CREATE TABLE IF NOT EXISTS devices (
          device TEXT PRIMARY KEY,
          record TEXT NOT NULL,
          fetched_at INTEGER NOT NULL
        ) WITHOUT ROWID;
      `);
    });
    // Keepalive pings never wake a hibernated object.
    ctx.setWebSocketAutoResponse(new WebSocketRequestResponsePair("ping", "pong"));
  }

  // ------------------------------------------------------------ entry points

  async fetch(request: Request): Promise<Response> {
    const url = new URL(request.url);
    try {
      const raw = request.headers.get(CTX_DEVICE);
      const nonce = request.headers.get(CTX_NONCE);
      if (!raw || !nonce) throw new RelayHttpError("internal", "missing relay context");
      const device = JSON.parse(raw) as DeviceRecord;
      const now = nowS();
      this.authorize(device, nonce, now);
      this.remember(device, now);
      this.markSeen(device, now);
      switch (url.pathname) {
        case "/v1/relay/send":
          return await this.httpSend(device, request, now);
        case "/v1/relay/messages":
          return await this.httpFetch(device, url);
        case "/v1/relay/ack":
          return await this.httpAck(device, request);
        case "/v1/relay/stream":
          return this.httpStream(device, url, request.headers);
        case "/v1/relay/ws":
          return this.wsUpgrade(device, url, request);
        default:
          throw new RelayHttpError("not_found");
      }
    } catch (e) {
      return toErrorResponse(e);
    }
  }

  /** Origin-pushed revocation (KV may lag): refuse the device and close its sockets. */
  async revoke(deviceId: string, at: number): Promise<number> {
    this.sql.exec("INSERT OR REPLACE INTO revoked (device, at) VALUES (?, ?)", deviceId, at);
    this.sql.exec("DELETE FROM devices WHERE device = ?", deviceId);
    this.sql.exec("DELETE FROM mailbox WHERE recipient = ?", deviceId);
    const sockets = this.ctx.getWebSockets(deviceId);
    for (const ws of sockets) {
      try {
        ws.close(WS_CLOSE_REVOKED, "auth_revoked");
      } catch {
        // already closing
      }
    }
    this.wake(deviceId);
    return sockets.length;
  }

  /** Drops a cached record so the next lookup goes back to KV/origin (device changed). */
  async forget(deviceId: string): Promise<void> {
    this.sql.exec("DELETE FROM devices WHERE device = ?", deviceId);
    this.sql.exec("DELETE FROM suspended WHERE device = ?", deviceId);
  }

  /**
   * Origin-pushed host suspension (its account left the host-owner allowlist; KV may lag):
   * refuse the device and close its sockets. Unlike revoke it keeps the mailbox, and a later
   * sync with host_allowed: true (forget) lifts it.
   */
  async suspend(deviceId: string): Promise<number> {
    this.sql.exec("INSERT OR REPLACE INTO suspended (device) VALUES (?)", deviceId);
    this.sql.exec("DELETE FROM devices WHERE device = ?", deviceId);
    const sockets = this.ctx.getWebSockets(deviceId);
    for (const ws of sockets) {
      try {
        ws.close(WS_CLOSE_FORBIDDEN, "forbidden");
      } catch {
        // already closing
      }
    }
    this.wake(deviceId);
    return sockets.length;
  }

  // ------------------------------------------------------------ auth + registry

  private isRevoked(deviceId: string): boolean {
    return this.sql.exec("SELECT 1 FROM revoked WHERE device = ?", deviceId).toArray().length > 0;
  }

  private isSuspended(deviceId: string): boolean {
    return this.sql.exec("SELECT 1 FROM suspended WHERE device = ?", deviceId).toArray().length > 0;
  }

  /** Revocation then the replay cache (sign.rs order: revoked before signature, replay last). */
  private authorize(device: DeviceRecord, nonce: string, now: number): void {
    if (device.revoked_at !== null || this.isRevoked(device.device_id)) throw new RelayHttpError("auth_revoked");
    if (hostBlocked(device) || this.isSuspended(device.device_id)) throw new RelayHttpError("forbidden", HOST_REFUSED);
    const skew = skewOf(this.env);
    const hit = this.sql
      .exec<{ exp: number }>("SELECT exp FROM nonces WHERE device = ? AND nonce = ?", device.device_id, nonce)
      .toArray()[0];
    if (hit && hit.exp > now) throw new RelayHttpError("auth_replay");
    // A timestamp is accepted for ±skew, so remember the nonce for 2×skew.
    this.sql.exec(
      "INSERT OR REPLACE INTO nonces (device, nonce, exp) VALUES (?, ?, ?)",
      device.device_id,
      nonce,
      now + 2 * skew + 1,
    );
    this.ensureAlarm();
  }

  private remember(device: DeviceRecord, now: number): void {
    this.sql.exec(
      "INSERT OR REPLACE INTO devices (device, record, fetched_at) VALUES (?, ?, ?)",
      device.device_id,
      JSON.stringify(device),
      now,
    );
  }

  /** A same-account, active recipient, or null (unknown, revoked and other-account look the same). */
  private async recipient(accountId: string, id: string, now: number): Promise<DeviceRecord | null> {
    if (!isValidDeviceId(id) || this.isRevoked(id) || this.isSuspended(id)) return null;
    const row = this.sql
      .exec<{ record: string; fetched_at: number }>("SELECT record, fetched_at FROM devices WHERE device = ?", id)
      .toArray()[0];
    let rec: DeviceRecord | null = null;
    if (row && now - row.fetched_at < DEVICE_CACHE_S) {
      rec = JSON.parse(row.record) as DeviceRecord;
    } else {
      try {
        rec = await lookupDevice(this.env, id);
      } catch (e) {
        if (e instanceof RegistryUnavailable) throw new RelayHttpError("auth_unavailable", "device registry temporarily unavailable");
        throw e;
      }
      // Only cache this account's devices: another account's ids never enter this object.
      if (rec && rec.account_id === accountId) this.remember(rec, now);
    }
    if (!rec || rec.account_id !== accountId || rec.revoked_at !== null || hostBlocked(rec)) return null;
    return rec;
  }

  // ------------------------------------------------------------ mailbox core

  /** crates/relay Relay::send, same validation order and errors. */
  async sendCore(
    sender: DeviceRecord,
    to: unknown,
    ciphertext: unknown,
    ttlS: unknown,
    now: number,
  ): Promise<{ seq: number; expires_at: number }> {
    if (typeof to !== "string" || typeof ciphertext !== "string") {
      throw new RelayHttpError("bad_request", "invalid JSON body: `to` and `ciphertext` must be strings");
    }
    if (ttlS !== undefined && ttlS !== null && (typeof ttlS !== "number" || !Number.isInteger(ttlS) || ttlS < 0 || ttlS > 0xffffffff)) {
      throw new RelayHttpError("bad_request", "invalid JSON body: ttl_s must be a non-negative integer");
    }
    if (ciphertext.length > Math.ceil(LIMITS.maxCiphertextBytes / 3) * 4 + 4) {
      throw new RelayHttpError("payload_too_large", "ciphertext too large");
    }
    const blob = decodeBase64Strict(ciphertext);
    if (!blob) throw new RelayHttpError("bad_request", "ciphertext must be standard base64");
    if (blob.length === 0) throw new RelayHttpError("bad_request", "ciphertext is empty");
    if (blob.length > LIMITS.maxCiphertextBytes) throw new RelayHttpError("payload_too_large", "ciphertext too large");
    let ttl: number;
    if (ttlS === 0) throw new RelayHttpError("bad_request", "ttl_s must be positive");
    else if (typeof ttlS === "number") ttl = Math.min(ttlS, LIMITS.maxTtlS);
    else ttl = LIMITS.defaultTtlS;
    if (to === sender.device_id) throw new RelayHttpError("bad_request", "cannot send to yourself");
    const rcpt = await this.recipient(sender.account_id, to, now);
    if (!rcpt) throw new RelayHttpError("not_found", "recipient not found");
    const usage = this.sql
      .exec<{ n: number; bytes: number }>(
        "SELECT COUNT(*) AS n, COALESCE(SUM(size), 0) AS bytes FROM mailbox WHERE recipient = ? AND expires_at > ?",
        rcpt.device_id,
        now,
      )
      .one();
    if (usage.n >= LIMITS.maxMessagesPerDevice || usage.bytes + blob.length > LIMITS.maxBytesPerDevice) {
      throw new RelayHttpError("mailbox_full", "recipient mailbox is full");
    }
    const expiresAt = now + ttl;
    const { seq } = this.sql
      .exec<{ seq: number }>(
        "INSERT INTO mailbox (recipient, sender, ciphertext, size, created_at, expires_at) VALUES (?, ?, ?, ?, ?, ?) RETURNING seq",
        rcpt.device_id,
        sender.device_id,
        ciphertext,
        blob.length,
        now,
        expiresAt,
      )
      .one();
    this.ensureAlarm();
    this.deliver(rcpt, { seq, from: sender.device_id, ciphertext, expires_at: expiresAt, created_at: now }, now);
    return { seq, expires_at: expiresAt };
  }

  private fetchRows(deviceId: string, after: number, limit: number, now: number): RelayMessage[] {
    return this.sql
      .exec<{ seq: number; sender: string; ciphertext: string; expires_at: number; created_at: number }>(
        "SELECT seq, sender, ciphertext, expires_at, created_at FROM mailbox WHERE recipient = ? AND seq > ? AND expires_at > ? ORDER BY seq LIMIT ?",
        deviceId,
        after,
        now,
        limit,
      )
      .toArray()
      .map((r) => ({ seq: r.seq, from: r.sender, ciphertext: r.ciphertext, expires_at: r.expires_at, created_at: r.created_at }));
  }

  private ackCore(deviceId: string, upTo: number): number {
    return this.sql.exec("DELETE FROM mailbox WHERE recipient = ? AND seq <= ?", deviceId, upTo).rowsWritten;
  }

  /** Push to open sockets, wake long-polls/streams, and optionally ask the origin to wake an offline phone. */
  private deliver(rcpt: DeviceRecord, m: RelayMessage, now: number): void {
    const sockets = this.ctx.getWebSockets(rcpt.device_id);
    const frame = JSON.stringify({ t: "msg", ...m });
    for (const ws of sockets) {
      try {
        ws.send(frame);
      } catch {
        // closing socket; the message stays queued until acked
      }
    }
    const listening = sockets.length > 0 || (this.waiters.get(rcpt.device_id)?.size ?? 0) > 0;
    this.wake(rcpt.device_id);
    if (!listening && this.env.WAKE_ON_QUEUE === "true" && rcpt.platform !== "macos") {
      const last = this.lastWake.get(rcpt.device_id) ?? 0;
      if (now - last >= WAKE_INTERVAL_S) {
        this.lastWake.set(rcpt.device_id, now);
        this.ctx.waitUntil(this.postOrigin("/internal/v1/relay/wake", { device_id: rcpt.device_id, from: m.from }));
      }
    }
  }

  private wake(deviceId: string): void {
    const set = this.waiters.get(deviceId);
    if (!set) return;
    this.waiters.delete(deviceId);
    for (const w of set) w();
  }

  /** Resolves on the next wake for `deviceId`, or after `ms`. Returns true if woken. */
  private waitFor(deviceId: string, ms: number, signal?: AbortSignal): Promise<boolean> {
    return new Promise((resolve) => {
      let set = this.waiters.get(deviceId);
      if (!set) {
        set = new Set();
        this.waiters.set(deviceId, set);
      }
      const finish = (woken: boolean) => {
        clearTimeout(timer);
        this.waiters.get(deviceId)?.delete(waiter);
        signal?.removeEventListener("abort", onAbort);
        resolve(woken);
      };
      const waiter = () => finish(true);
      const onAbort = () => finish(false);
      const timer = setTimeout(() => finish(false), ms);
      set.add(waiter);
      signal?.addEventListener("abort", onAbort);
    });
  }

  // ------------------------------------------------------------ HTTP handlers

  private async httpSend(device: DeviceRecord, request: Request, now: number): Promise<Response> {
    const req = parseJson(await request.arrayBuffer());
    const out = await this.sendCore(device, req.to, req.ciphertext, req.ttl_s, now);
    return Response.json(out, { status: 201 });
  }

  private async httpFetch(device: DeviceRecord, url: URL): Promise<Response> {
    const after = intParam(url, "after", 0);
    const limitRaw = url.searchParams.get("limit");
    const limit = limitRaw === null ? LIMITS.fetchLimit : clamp(intParam(url, "limit", 0), 1, LIMITS.fetchLimit);
    const wait = Math.min(Math.max(intParam(url, "wait", 0), 0), LIMITS.maxWaitS);
    if (intParam(url, "wait", 0) < 0) throw new RelayHttpError("bad_request", "wait must be non-negative");
    const deadline = Date.now() + wait * 1000;
    for (;;) {
      const messages = this.fetchRows(device.device_id, after, limit, nowS());
      if (messages.length > 0 || wait === 0) return Response.json({ messages });
      const left = deadline - Date.now();
      if (left <= 0) return Response.json({ messages: [] });
      const woken = await this.waitFor(device.device_id, left);
      if (!woken) return Response.json({ messages: [] });
      if (this.isRevoked(device.device_id)) throw new RelayHttpError("auth_revoked");
      if (this.isSuspended(device.device_id)) throw new RelayHttpError("forbidden", HOST_REFUSED);
    }
  }

  private async httpAck(device: DeviceRecord, request: Request): Promise<Response> {
    const req = parseJson(await request.arrayBuffer());
    if (typeof req.up_to_seq !== "number" || !Number.isInteger(req.up_to_seq)) {
      throw new RelayHttpError("bad_request", "invalid JSON body: up_to_seq must be an integer");
    }
    return Response.json({ deleted: this.ackCore(device.device_id, req.up_to_seq) });
  }

  /** SSE: one `message` event per relay message (`id` = seq); resume with ?after= or Last-Event-ID. */
  private httpStream(device: DeviceRecord, url: URL, headers: Headers): Response {
    const lastEvent = Number.parseInt(headers.get("last-event-id")?.trim() ?? "", 10);
    let cursor = url.searchParams.has("after") ? intParam(url, "after", 0) : Number.isFinite(lastEvent) ? lastEvent : 0;
    const { readable, writable } = new TransformStream<Uint8Array, Uint8Array>();
    const writer = writable.getWriter();
    const enc = new TextEncoder();
    const abort = new AbortController();
    const id = device.device_id;
    const pump = async () => {
      const keepalive = setInterval(() => {
        writer.write(enc.encode(":\n\n")).catch(() => abort.abort());
        if (device.platform === "macos") this.markSeen(device, nowS());
      }, SSE_KEEPALIVE_MS);
      try {
        for (;;) {
          if (this.isRevoked(id) || this.isSuspended(id)) break;
          const msgs = this.fetchRows(id, cursor, LIMITS.fetchLimit, nowS());
          for (const m of msgs) {
            await writer.write(enc.encode(`event: message\nid: ${m.seq}\ndata: ${JSON.stringify(m)}\n\n`));
            cursor = m.seq;
          }
          if (msgs.length === 0) {
            await this.waitFor(id, 60_000, abort.signal);
            if (abort.signal.aborted) break;
          }
        }
      } catch {
        // client went away
      } finally {
        clearInterval(keepalive);
        abort.abort();
        await writer.close().catch(() => {});
        if (device.platform === "macos") this.markSeen(device, nowS(), true);
      }
    };
    this.ctx.waitUntil(pump());
    return new Response(readable, {
      headers: { "content-type": "text/event-stream", "cache-control": "no-cache" },
    });
  }

  // ------------------------------------------------------------ WebSocket (hibernation API)

  private wsUpgrade(device: DeviceRecord, url: URL, request: Request): Response {
    if (request.headers.get("upgrade")?.toLowerCase() !== "websocket") {
      throw new RelayHttpError("bad_request", "expected a WebSocket upgrade");
    }
    const after = intParam(url, "after", 0);
    const pair = new WebSocketPair();
    const [client, server] = [pair[0], pair[1]];
    this.ctx.acceptWebSocket(server, [device.device_id]);
    const att: SocketAttachment = { deviceId: device.device_id, accountId: device.account_id, platform: device.platform };
    server.serializeAttachment(att);
    // Backlog first; SQL is synchronous so nothing can be inserted in between.
    for (const m of this.fetchRows(device.device_id, after, LIMITS.maxMessagesPerDevice, nowS())) {
      server.send(JSON.stringify({ t: "msg", ...m }));
    }
    if (device.platform === "macos") {
      this.markSeen(device, nowS(), true);
      this.ensureAlarm();
    }
    return new Response(null, { status: 101, webSocket: client });
  }

  async webSocketMessage(ws: WebSocket, data: string | ArrayBuffer): Promise<void> {
    const att = ws.deserializeAttachment() as SocketAttachment | null;
    if (!att) {
      ws.close(1011, "missing attachment");
      return;
    }
    const now = nowS();
    if (this.isRevoked(att.deviceId)) {
      ws.close(WS_CLOSE_REVOKED, "auth_revoked");
      return;
    }
    if (this.isSuspended(att.deviceId)) {
      ws.close(WS_CLOSE_FORBIDDEN, "forbidden");
      return;
    }
    let frame: Record<string, unknown>;
    try {
      if (typeof data !== "string") throw new Error("binary");
      frame = JSON.parse(data) as Record<string, unknown>;
      if (typeof frame !== "object" || frame === null) throw new Error("not an object");
    } catch {
      ws.send(JSON.stringify({ t: "err", code: "bad_request", message: "frames are JSON text" }));
      return;
    }
    const id = typeof frame.id === "string" ? frame.id.slice(0, 64) : undefined;
    try {
      switch (frame.t) {
        case "ack": {
          if (typeof frame.up_to !== "number" || !Number.isInteger(frame.up_to)) {
            throw new RelayHttpError("bad_request", "up_to must be an integer");
          }
          ws.send(JSON.stringify({ t: "acked", up_to: frame.up_to, deleted: this.ackCore(att.deviceId, frame.up_to) }));
          return;
        }
        case "send": {
          const sender = this.senderRecord(att);
          const out = await this.sendCore(sender, frame.to, frame.ciphertext, frame.ttl_s, now);
          ws.send(JSON.stringify({ t: "sent", id, seq: out.seq, expires_at: out.expires_at }));
          return;
        }
        default:
          throw new RelayHttpError("bad_request", "unknown frame type");
      }
    } catch (e) {
      const code: ErrorCode = e instanceof RelayHttpError ? e.code : "internal";
      const message = e instanceof RelayHttpError ? e.message : "internal error";
      ws.send(JSON.stringify({ t: "err", id, code, message }));
    }
  }

  async webSocketClose(ws: WebSocket, code: number, reason: string): Promise<void> {
    try {
      ws.close(code === 1005 || code === 1006 ? 1000 : code, reason);
    } catch {
      // already closed
    }
    this.socketGone(ws);
  }

  async webSocketError(ws: WebSocket): Promise<void> {
    this.socketGone(ws);
  }

  private socketGone(ws: WebSocket): void {
    const att = ws.deserializeAttachment() as SocketAttachment | null;
    if (att?.platform === "macos") {
      this.markSeen({ device_id: att.deviceId, account_id: att.accountId, platform: att.platform, link_pub: "", revoked_at: null }, nowS(), true);
    }
  }

  private senderRecord(att: SocketAttachment): DeviceRecord {
    return { device_id: att.deviceId, account_id: att.accountId, platform: att.platform, link_pub: "", revoked_at: null };
  }

  // ------------------------------------------------------------ presence, alarm

  /** Throttled "seen" for macOS devices, so the origin's mac.unreachable tick keeps working. */
  private markSeen(device: DeviceRecord, now: number, force = false): void {
    if (device.platform !== "macos" || !this.env.ORIGIN_URL) return;
    const last = this.lastPresence.get(device.device_id) ?? 0;
    if (!force && now - last < PRESENCE_INTERVAL_S) return;
    this.lastPresence.set(device.device_id, now);
    this.ctx.waitUntil(this.postOrigin("/internal/v1/relay/presence", { device_id: device.device_id, seen_at: now }));
  }

  private async postOrigin(path: string, body: unknown): Promise<void> {
    try {
      const res = await originFetch(this.env, "POST", path, body);
      await res.body?.cancel();
      if (!res.ok) console.warn(JSON.stringify({ msg: "origin hook refused", path, status: res.status }));
    } catch (e) {
      console.warn(JSON.stringify({ msg: "origin hook failed", path, error: String(e) }));
    }
  }

  private ensureAlarm(): void {
    if (this.alarmKnown) return;
    this.alarmKnown = true;
    this.ctx.waitUntil(
      (async () => {
        if ((await this.ctx.storage.getAlarm()) === null) await this.ctx.storage.setAlarm(Date.now() + ALARM_PERIOD_MS);
      })(),
    );
  }

  /** TTL purge, replay-cache purge, presence heartbeat for connected Macs; reschedules while there is work. */
  async alarm(): Promise<void> {
    const now = nowS();
    this.sql.exec("DELETE FROM mailbox WHERE expires_at <= ?", now);
    this.sql.exec("DELETE FROM nonces WHERE exp <= ?", now);
    this.sql.exec("DELETE FROM devices WHERE fetched_at <= ?", now - 7 * 24 * 3600);
    let macs = 0;
    const seen = new Set<string>();
    for (const ws of this.ctx.getWebSockets()) {
      const att = ws.deserializeAttachment() as SocketAttachment | null;
      if (att?.platform !== "macos" || seen.has(att.deviceId)) continue;
      seen.add(att.deviceId);
      macs++;
      this.lastPresence.set(att.deviceId, now);
      if (this.env.ORIGIN_URL) await this.postOrigin("/internal/v1/relay/presence", { device_id: att.deviceId, seen_at: now });
    }
    const pending = this.sql
      .exec<{ n: number }>("SELECT (SELECT COUNT(*) FROM mailbox) + (SELECT COUNT(*) FROM nonces) AS n")
      .one().n;
    if (pending > 0 || macs > 0) {
      await this.ctx.storage.setAlarm(Date.now() + ALARM_PERIOD_MS);
      this.alarmKnown = true;
    } else {
      this.alarmKnown = false;
    }
  }
}

// ------------------------------------------------------------ helpers

function parseJson(buf: ArrayBuffer): Record<string, unknown> {
  try {
    const v: unknown = JSON.parse(new TextDecoder().decode(buf));
    if (typeof v !== "object" || v === null || Array.isArray(v)) throw new Error("expected an object");
    return v as Record<string, unknown>;
  } catch (e) {
    throw new RelayHttpError("bad_request", `invalid JSON body: ${e instanceof Error ? e.message : String(e)}`);
  }
}

function intParam(url: URL, name: string, dflt: number): number {
  const v = url.searchParams.get(name);
  if (v === null) return dflt;
  if (!/^-?[0-9]{1,18}$/.test(v)) throw new RelayHttpError("bad_request", `invalid query parameter ${name}`);
  return Number(v);
}

function clamp(n: number, lo: number, hi: number): number {
  return Math.min(Math.max(n, lo), hi);
}

export function toErrorResponse(e: unknown): Response {
  if (e instanceof RelayHttpError) return Response.json(errorBody(e.code, e.message), { status: statusOf(e.code) });
  console.error(JSON.stringify({ msg: "relay internal error", error: String(e) }));
  return Response.json(errorBody("internal"), { status: 500 });
}
