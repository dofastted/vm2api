#!/usr/bin/env bash
# Verify that the distributed Compose command initializes an empty PGDATA
# and accepts connections on each supported tuning path.
set -euo pipefail
root="$(cd "$(dirname "$0")/../.." && pwd)"
dir="$(mktemp -d)"
export COMPOSE_PROJECT_NAME="vm2api-pg-smoke-$$" VM2API_PG_CONTAINER_NAME="vm2api-pg-smoke-$$"
export POSTGRES_USER=fixture POSTGRES_DB=fixture POSTGRES_PASSWORD=fixture REDIS_PASSWORD=fixture VM2API_PG_PORT=0
unset COMPOSE_FILE PG_WAL_COMPRESSION PG_IO_METHOD PG_IO_WORKERS
cp "$root/docker-compose.yml" "$dir/"
cd "$dir"
touch .env
cleanup() { docker compose down -v >/dev/null; rm -rf "$dir"; }
trap cleanup EXIT
for ver in 14 15 18; do
  export VM2API_PG_IMAGE="postgres:$ver-alpine"
  docker compose up -d --wait --wait-timeout 60 postgres
  result="$(docker compose exec -T postgres psql -X -U fixture -d fixture -Atqc \
    "SELECT current_setting('server_version_num')::int / 10000, current_setting('wal_compression'), current_setting('io_workers', true)")"
  case "$ver:$result" in
    '14:14|on|'|'15:15|lz4|'|'18:18|lz4|4') ;;
    *) echo "Unexpected settings: $result" >&2; exit 1 ;;
  esac
  echo "PASS: $result"
  docker compose down -v
done
