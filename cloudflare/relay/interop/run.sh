#!/usr/bin/env bash
# Wire-compatibility proof: a local whispera-server origin + `wrangler dev` relay, driven by the
# shipping WhisperaLink Swift client (RelayClient / WL1 SignedHeaders / SealedEnvelope).
#
#   WHISPERA_COMPONENTS_PATH=/path/to/whispera-components bash interop/run.sh
#   EDGE_CLIENT=1 WHISPERA_COMPONENTS_PATH=/path/to/whispera-components(feat/cloudflare-relay) bash interop/run.sh
#
# Everything is local and throwaway: a fresh SQLite db, a fresh KV/DO state dir, two static test
# account tokens and a random admin HMAC generated for this run only (never a real secret).
set -euo pipefail
HERE="$(cd "$(dirname "$0")" && pwd)"
RELAY_DIR="$(cd "$HERE/.." && pwd)"
REPO="$(cd "$RELAY_DIR/../.." && pwd)"
ORIGIN_PORT="${ORIGIN_PORT:-28080}"
EDGE_PORT="${EDGE_PORT:-28787}"
WORK="$(mktemp -d "${TMPDIR:-/tmp}/relay-interop.XXXXXX")"
LOG_ORIGIN="$WORK/origin.log"
LOG_EDGE="$WORK/edge.log"
pids=()
cleanup() {
  for p in "${pids[@]:-}"; do
    [ -n "$p" ] || continue
    pkill -P "$p" 2>/dev/null || true
    kill "$p" 2>/dev/null || true
  done
  wait 2>/dev/null || true
}
trap cleanup EXIT

for port in "$ORIGIN_PORT" "$EDGE_PORT"; do
  if curl -s -o /dev/null "http://127.0.0.1:$port/"; then echo "port $port is already in use"; exit 1; fi
done

sha() { printf '%s' "$1" | shasum -a 256 | cut -d' ' -f1; }
TOKEN_A="interop-alice-$(openssl rand -hex 8)"
TOKEN_B="interop-bob-$(openssl rand -hex 8)"
openssl rand -hex 32 | tr -d '\n' > "$WORK/admin.hmac"
chmod 600 "$WORK/admin.hmac"
printf 'RELAY_ADMIN_HMAC=%s\n' "$(cat "$WORK/admin.hmac")" > "$WORK/edge.env"
chmod 600 "$WORK/edge.env"

echo "== building origin (whispera-server)"
(cd "$REPO" && cargo build -q -p whispera-server --bin whispera-server)

echo "== starting edge: wrangler dev on :$EDGE_PORT"
(cd "$RELAY_DIR" && npx wrangler dev --ip 127.0.0.1 --port "$EDGE_PORT" --env-file "$WORK/edge.env" \
  --var "ORIGIN_URL:http://127.0.0.1:$ORIGIN_PORT" --persist-to "$WORK/state" --show-interactive-dev-session=false \
  >"$LOG_EDGE" 2>&1) &
pids+=($!)
disown 2>/dev/null || true
for _ in $(seq 1 120); do curl -sf "http://127.0.0.1:$EDGE_PORT/v1/health" >/dev/null && break; sleep 0.5; done
curl -sf "http://127.0.0.1:$EDGE_PORT/v1/health" >/dev/null || { cat "$LOG_EDGE"; exit 1; }

echo "== starting origin on :$ORIGIN_PORT (relay_edge -> edge)"
WHISPERA_LISTEN="127.0.0.1:$ORIGIN_PORT" \
WHISPERA_DATABASE_URL="sqlite://$WORK/origin.db?mode=rwc" \
WHISPERA_STATIC_TOKENS="alice:$(sha "$TOKEN_A"),bob:$(sha "$TOKEN_B")" \
WHISPERA_RELAY_EDGE_PUBLIC_URL="http://127.0.0.1:$EDGE_PORT" \
WHISPERA_RELAY_EDGE_ADMIN_URL="http://127.0.0.1:$EDGE_PORT" \
RELAY_ADMIN_HMAC_FILE="$WORK/admin.hmac" \
RUST_LOG="${RUST_LOG:-info}" \
  "$REPO/target/debug/whispera-server" >"$LOG_ORIGIN" 2>&1 &
pids+=($!)
for _ in $(seq 1 60); do curl -sf "http://127.0.0.1:$ORIGIN_PORT/v1/health" >/dev/null && break; sleep 0.5; done
curl -sf "http://127.0.0.1:$ORIGIN_PORT/v1/health" >/dev/null || { tail -20 "$LOG_ORIGIN"; exit 1; }
echo "origin /v1/health: $(curl -sf "http://127.0.0.1:$ORIGIN_PORT/v1/health")"

echo "== swift interop client"
(cd "$HERE/swift" && swift run -q RelayInterop "http://127.0.0.1:$ORIGIN_PORT" "http://127.0.0.1:$EDGE_PORT" "$TOKEN_A" "$TOKEN_B")

if [ "${EDGE_CLIENT:-0}" = 1 ]; then
  echo "== swift edge-aware client (relay_url, RelayMailbox WebSocket, dual drain, fallback)"
  (cd "$HERE/swift-edge" && swift run -q EdgeClientInterop "http://127.0.0.1:$ORIGIN_PORT" "http://127.0.0.1:$EDGE_PORT" "$TOKEN_A")
fi

echo "== presence hook: Mac last_seen_at recorded on the origin by the edge"
sqlite3 "$WORK/origin.db" "SELECT id, platform, last_seen_at FROM devices WHERE platform = 'macos';"
seen=$(sqlite3 "$WORK/origin.db" "SELECT COUNT(*) FROM devices WHERE platform = 'macos' AND last_seen_at IS NOT NULL;")
[ "$seen" -ge 1 ] || { echo "FAIL presence hook never reached the origin"; exit 1; }
echo "PASS edge -> origin /internal/v1/relay/presence (WLADM1) updated last_seen_at"
grep -c "POST /internal/v1/relay/presence\|/admin/v1/devices" "$LOG_EDGE" | xargs echo "edge log lines for admin/presence traffic:"
echo "logs: $WORK"
