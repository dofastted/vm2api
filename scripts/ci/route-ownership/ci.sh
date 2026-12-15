#!/usr/bin/env bash
# Self-contained route-ownership gate: throwaway PG18 + Redis, Node migrations + one probe key,
# then probe contracts/routes.json against a real kin-gateway: default and all (the pure-Rust
# zero-Node gateway: every route on Rust, unregistered paths 404, Node never dialed) and node (the
# KIN_CONTROL_PLANE=node escape hatch forwards the control plane back to Node).
#   GATEWAY_BIN=/path/to/kin-gateway bash scripts/ci/route-ownership/ci.sh
# Needs docker, node (with dependencies installed) and python3.
set -euo pipefail
HERE=$(cd "$(dirname "$0")" && pwd); REPO=$(cd "$HERE/../../.." && pwd)
: "${GATEWAY_BIN:?path to a built kin-gateway}"
PG_PORT=${ROUTE_OWNERSHIP_PG_PORT:-15832}; REDIS_PORT=${ROUTE_OWNERSHIP_REDIS_PORT:-15833}
SUFFIX=$$; PG="route-ownership-pg-$SUFFIX"; RD="route-ownership-redis-$SUFFIX"
cleanup() { docker rm -f "$PG" "$RD" >/dev/null 2>&1 || true; }
trap cleanup EXIT
docker run -d --name "$PG" -p "127.0.0.1:$PG_PORT:5432" -e POSTGRES_PASSWORD=probe -e POSTGRES_USER=probe -e POSTGRES_DB=probe \
  -e PGDATA=/var/lib/postgresql/data/pgdata --tmpfs /var/lib/postgresql/data:rw,size=1g postgres:18-alpine >/dev/null
docker run -d --name "$RD" -p "127.0.0.1:$REDIS_PORT:6379" redis:8-alpine >/dev/null
for _ in $(seq 1 60); do
  docker exec "$PG" pg_isready -h 127.0.0.1 -p 5432 -U probe -d probe >/dev/null 2>&1 \
    && python3 -c "import socket; socket.create_connection(('127.0.0.1', $PG_PORT), 1).close()" >/dev/null 2>&1 \
    && break
  sleep 1
done
export DATABASE_URL="postgresql://probe:probe@127.0.0.1:$PG_PORT/probe" REDIS_URL="redis://127.0.0.1:$REDIS_PORT/0" GATEWAY_BIN
export PROBE_KEY="sk-route-ownership-$$" PROBE_SECRET="route-ownership-secret"
node "$HERE/seed.mjs"
rc=0
for mode in default all node; do
  echo "== route-ownership: $mode"
  bash "$HERE/run.sh" "$mode" --check || rc=1
done
exit "$rc"
