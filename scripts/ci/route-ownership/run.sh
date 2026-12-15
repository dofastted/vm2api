#!/usr/bin/env bash
# Start node-stub + kin-gateway on loopback, probe contracts/routes.json, stop both.
#   run.sh <default|all|node> [--update]
# Needs: a built kin-gateway (GATEWAY_BIN), PG18 with the Node migrations applied, Redis, and one
# active api_keys row whose key_hash = HMAC-SHA256(PROBE_SECRET, PROBE_KEY).
set -euo pipefail
MODE=${1:?default|all|node}; shift || true
HERE=$(cd "$(dirname "$0")" && pwd); REPO=$(cd "$HERE/../../.." && pwd)
: "${GATEWAY_BIN:?path to kin-gateway}" "${DATABASE_URL:?}" "${REDIS_URL:?}" "${PROBE_KEY:?}" "${PROBE_SECRET:?}"
PORT=${PROBE_PORT:-18787}; NODE_PORT=${PROBE_NODE_PORT:-18788}; INTERNAL_TOKEN=route-ownership-probe
WORK=$(mktemp -d); mkdir -p "$WORK/src/config" "$WORK/data/run"; cp "$REPO"/src/config/*.json "$WORK/src/config/" 2>/dev/null || true
HITS="$WORK/node-stub.hits"
python3 "$HERE/node-stub.py" "$NODE_PORT" "$HITS" & STUB=$!
# default = no ownership env at all (the shipped default: pure Rust, zero Node, unknown routes 404);
# all = the explicit KIN_RUST_DATAPLANE_MODE=all override (same zero-Node gateway);
# node = the KIN_CONTROL_PLANE=node escape hatch: the control plane goes back to Node (node-stub here).
# KIN_GATEWAY_MANAGE_NODE=0 keeps the gateway from spawning a real Node child; node-stub stands in.
extra=()
case "$MODE" in
  default) ;;
  all) extra=(KIN_RUST_DATAPLANE_MODE=all) ;;
  node) extra=(KIN_CONTROL_PLANE=node) ;;
  *) echo "unknown mode $MODE" >&2; exit 2 ;;
esac
env -i PATH="$PATH" HOME="$HOME" KIN_PROJECT_ROOT="$WORK" KIN_DATA_DIR="$WORK/data" HOST=127.0.0.1 PORT="$PORT" \
  KIN_NODE_INTERNAL_PORT="$NODE_PORT" KIN_GATEWAY_MANAGE_NODE=0 DATABASE_URL="$DATABASE_URL" REDIS_URL="$REDIS_URL" \
  REDIS_STATE_URL="${REDIS_STATE_URL:-$REDIS_URL}" VM2API_API_KEY_HASH_SECRET="$PROBE_SECRET" KIN_SCHEDULER_TOKEN="$INTERNAL_TOKEN" ${extra[@]+"${extra[@]}"} "$GATEWAY_BIN" >"$WORK/gateway.log" 2>&1 & GW=$!
cleanup() { kill "$GW" "$STUB" 2>/dev/null || true; wait "$GW" "$STUB" 2>/dev/null || true; rm -rf "$WORK"; }
trap cleanup EXIT
for _ in $(seq 1 40); do curl -fs -o /dev/null --max-time 1 "http://127.0.0.1:$PORT/health" && break; kill -0 "$GW" 2>/dev/null || { cat "$WORK/gateway.log"; exit 1; }; sleep 1; done
rc=0
python3 "$HERE/probe.py" --mode "$MODE" --key "$PROBE_KEY" --base "http://127.0.0.1:$PORT" --internal-token "$INTERNAL_TOKEN" --check "$@" || rc=1
hits=$(cat "$HITS" 2>/dev/null || echo missing)
if [ "$MODE" = node ]; then
  # The escape hatch must really forward: node-stub answered the control plane and the unregistered probes.
  if [ "$hits" = missing ] || [ "$hits" -eq 0 ]; then echo "node-stub hits=$hits: KIN_CONTROL_PLANE=node did not forward to Node"; rc=1; else echo "node-stub hits=$hits (Node fallback forwarded)"; fi
else
  # Zero-Node: the gateway must never dial the Node address, not even for unregistered paths.
  if [ "$hits" != 0 ]; then echo "node-stub hits=$hits: zero-Node gateway dialed Node"; rc=1; else echo "node-stub hits=0 (zero-Node: Node never dialed)"; fi
fi
exit "$rc"
