import type { AccountRelay } from "./relay";

export interface Env {
  RELAY: DurableObjectNamespace<AccountRelay>;
  DEVICES: KVNamespace;
  /** Origin base URL for /internal/v1/* (e.g. https://api.mansurov.dev). Empty: no origin fallback. */
  ORIGIN_URL?: string;
  /** "true": content-free wake push (via the origin) when mail is queued for a device with no socket. */
  WAKE_ON_QUEUE?: string;
  /** Allowed WL1 clock skew in seconds (default 60). */
  CLOCK_SKEW_S?: string;
  // Secrets (wrangler secret put …), never in config.
  RELAY_ADMIN_HMAC?: string;
  CF_ACCESS_CLIENT_ID?: string;
  CF_ACCESS_CLIENT_SECRET?: string;
}

export function skewOf(env: Env): number {
  const n = Number(env.CLOCK_SKEW_S ?? "60");
  return Number.isFinite(n) && n > 0 ? n : 60;
}

export function nowS(): number {
  return Math.floor(Date.now() / 1000);
}
