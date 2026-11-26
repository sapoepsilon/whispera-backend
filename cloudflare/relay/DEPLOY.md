# whispera-relay: deploy runbook (owner steps)

The Whispera Link E2E relay on Cloudflare Workers + Durable Objects (one `AccountRelay` DO per
account), wire-compatible with `whispera-server`'s `/v1/relay/*` routes plus a hibernatable
WebSocket at `/v1/relay/ws`. The device registry, account auth, `/v1/notify` and APNs stay on the
origin (CT158, `https://api.mansurov.dev`). Contract: Worker <-> origin traffic is signed with the
`WLADM1` HMAC (`RELAY_ADMIN_HMAC`); see `src/admin.ts` and `crates/server/src/relay_edge.rs`.

Nothing here has been deployed, no DNS record exists, and no secret has been created. Every step
below is for the owner. Never paste secret values into chat, tickets or commit messages.

## 0. Before you start

- Merge `feat/cloudflare-relay` (backend) once reviewed; it sits on `feat/push-events`.
- Local checks:
  ```sh
  cd cloudflare/relay
  npm ci
  npm run typecheck
  npm test                     # Vitest in workerd (@cloudflare/vitest-plugin)
  WHISPERA_COMPONENTS_PATH=/path/to/whispera-components bash interop/run.sh   # local origin + wrangler dev + Swift client
  npx wrangler deploy --dry-run --outdir /tmp/relay-dryrun
  ```

## 1. Account, plan, login

1. `npx wrangler login` on the Mac that deploys (opens the browser as you). Do not create an
   account-wide API token for agents.
2. `npx wrangler whoami` and confirm the account is the one that holds the `mansurov.dev` zone and
   the `whispera-api` tunnel.
3. Dashboard -> Workers & Pages -> Plans: enable **Workers Paid** ($5/month). Check the current
   pricing page first: the main meters are Worker requests, DO requests (incoming WebSocket
   messages billed 20:1), DO duration (hibernated sockets cost almost nothing; an open HTTP long
   poll keeps the object awake, so the WebSocket path is the cheap one) and SQLite rows.

## 2. KV namespace for the device cache

```sh
npx wrangler kv namespace create whispera-relay-devices
```
Paste the printed `id` into `wrangler.jsonc` in place of `REPLACE_WITH_KV_NAMESPACE_ID` and
commit it. (Deploying with the placeholder fails, which is intended.)

## 3. Shared admin HMAC (`RELAY_ADMIN_HMAC`)

One random value of at least 32 bytes, held in three places: the Worker secret, a 0600 file on
CT158, and Bitwarden Secrets Manager (not the `mail` project).

```sh
umask 077
openssl rand -hex 32 | tr -d '\n' > /tmp/relay-admin.hmac
npx wrangler secret put RELAY_ADMIN_HMAC < /tmp/relay-admin.hmac
bws-save RELAY_ADMIN_HMAC < /tmp/relay-admin.hmac      # Touch ID; or store it in BWS by hand
scp /tmp/relay-admin.hmac root@<CT158>:/etc/whispera/relay-admin.hmac
ssh root@<CT158> 'chown root:whispera /etc/whispera/relay-admin.hmac && chmod 0640 /etc/whispera/relay-admin.hmac'
rm -P /tmp/relay-admin.hmac
```
`whispera-server.service` runs as `User=whispera` / `Group=whispera`, so the group needs read.

## 4. Cloudflare Access in front of the origin's `/internal/*`

The Worker calls `https://api.mansurov.dev/internal/v1/...` (device lookup on a KV miss, Mac
presence, optional phone wake). Those routes check the HMAC anyway; Access keeps them off the
public internet.

1. Zero Trust -> Access -> Service credentials -> Service Tokens -> create `whispera-relay-worker`.
   Copy the Client ID and Client Secret once.
2. Zero Trust -> Access -> Applications -> Add -> Self-hosted: domain `api.mansurov.dev`, path
   `internal/`. Policy: action **Service Auth**, include **Service Token** `whispera-relay-worker`.
3. Worker secrets (paste each at the prompt, then store both in BWS):
   ```sh
   npx wrangler secret put CF_ACCESS_CLIENT_ID
   npx wrangler secret put CF_ACCESS_CLIENT_SECRET
   ```
4. Check: `curl -i https://api.mansurov.dev/internal/v1/devices/dev_aaaaaaaaaaaaaaaaaaaaaaaa`
   must be refused by Access (403 or a redirect to the Access login), not reach the origin.

## 5. Deploy the Worker on `relay.mansurov.dev`

`wrangler.jsonc` declares `routes: [{ pattern: "relay.mansurov.dev", custom_domain: true }]`,
`workers_dev: false`, `preview_urls: false`. Deploying creates the DNS record and certificate for
the custom domain.

```sh
npx wrangler deploy
curl -s https://relay.mansurov.dev/v1/health        # {"ok":true,"service":"whispera-relay",...}
npx wrangler tail whispera-relay --format pretty    # leave running during the next steps
```
Nothing uses the relay yet: no client is told about it.

## 6. Origin: shadow mode (registry sync only)

On CT158, add to `/etc/whispera/whispera.env` (names already in `deploy/homelab/whispera.env.template`):
```sh
WHISPERA_RELAY_EDGE_ADMIN_URL=https://relay.mansurov.dev
RELAY_ADMIN_HMAC_FILE=/etc/whispera/relay-admin.hmac
# WHISPERA_RELAY_EDGE_PUBLIC_URL stays unset: relay_url is not advertised yet.
```
Deploy the `feat/cloudflare-relay` build of `whispera-server` and restart it. Check:
- origin log: `edge relay ... internal_routes=true device_webhook=true` and
  `edge device full sync done devices=N` (N = all devices, revoked included);
- `wrangler tail`: `POST /admin/v1/devices 200`;
- `curl -s https://api.mansurov.dev/v1/health` has **no** `relay_url` yet.

Smoke test against the edge with a test account: `LinkHelper/e2e/account-pairing.sh` and the iOS
`MacLinkPhoneE2EUITests`, with the clients pointed at an origin that advertises the relay (a
staging origin with `WHISPERA_RELAY_EDGE_PUBLIC_URL` set), or `interop/run.sh` adapted to the
real hostnames.

## 7. Ship the clients

Clients only use the edge when the origin's `/v1/health` advertises `relay_url`; without it they
behave exactly as today. Ship the Mac helper first (always-on side), then iOS. Both branches pin
an unpushed whispera-components commit: push `whispera-components` `feat/cloudflare-relay` first.

## 8. Cutover

```sh
# CT158 /etc/whispera/whispera.env
WHISPERA_RELAY_EDGE_PUBLIC_URL=https://relay.mansurov.dev
```
Restart `whispera-server`. Clients pick up `relay_url` on their next health fetch: relay calls go to
the edge (WebSocket preferred, HTTP long poll fallback), registry/notify stay on the origin, and
while `relay_url` is advertised every device drains **both** mailboxes (senders fall back to the
origin on pre-delivery errors). The flag is global, not per account.

Watch for a day: `wrangler tail`, Workers & Pages -> whispera-relay metrics (errors, DO duration),
origin logs for `/internal/v1/relay/presence` (one per Mac per minute while connected) and the
`mac.unreachable` tick still behaving.

Optional: `WAKE_ON_QUEUE` (`wrangler.jsonc` vars) set to `"true"` makes the Worker ask the origin for
a content-free push when mail is queued for a phone with no open socket (at most once a minute per
phone). Off by default because the clients already call `/v1/notify` themselves.

## 9. Rollback

- **Stop advertising the relay** (the normal rollback): remove or comment out
  `WHISPERA_RELAY_EDGE_PUBLIC_URL` on CT158 and restart `whispera-server`. Clients see no
  `relay_url` and go back to the HTTP relay on the origin, which never stopped running. No DNS
  change. Edge mailbox contents are short-lived (`api_*` frames TTL 120 s; offers and
  confirmations are re-sent on the next sync), so nothing needs migrating; leave the Worker up so
  in-flight edge mail can still be drained by clients that have not refreshed yet.
- **Bad Worker version**: `npx wrangler rollback` (or `wrangler versions list` + `wrangler rollback <id>`).
- **Turn the whole thing off**: also unset `WHISPERA_RELAY_EDGE_ADMIN_URL` and
  `RELAY_ADMIN_HMAC_FILE` (disables the webhook and `/internal/v1/*`), then `npx wrangler delete`
  if you want the Worker and its custom domain gone.

## 10. Retire the origin relay

After 7 days (max TTL) with no `/v1/relay/*` traffic in the origin logs, the HTTP relay on CT158 can
be removed in a later change.

## Reference

| Name | Kind | Where |
| --- | --- | --- |
| `RELAY_ADMIN_HMAC` | secret | Worker (`wrangler secret put`), CT158 file via `RELAY_ADMIN_HMAC_FILE`, BWS |
| `CF_ACCESS_CLIENT_ID`, `CF_ACCESS_CLIENT_SECRET` | secret | Worker, BWS |
| `ORIGIN_URL` | var | `wrangler.jsonc` (`https://api.mansurov.dev`) |
| `WAKE_ON_QUEUE` | var | `wrangler.jsonc` (`"false"`) |
| `CLOCK_SKEW_S` | var | `wrangler.jsonc` (`"60"`) |
| `DEVICES` | KV | device cache `dev:<id>` -> `{device_id, account_id, platform, link_pub, revoked_at, role?, host_allowed?}` (hosts only: `role: "host"`; usable only while the origin syncs `host_allowed: true`) |
| `RELAY` | DO | `AccountRelay`, SQLite, migration tag `v1` |
| `WHISPERA_RELAY_EDGE_ADMIN_URL` | origin env | enables the device webhook (with the HMAC) |
| `WHISPERA_RELAY_EDGE_PUBLIC_URL` | origin env | advertises `relay_url` (the cutover switch) |
