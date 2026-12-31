#!/usr/bin/env bash
set -euo pipefail

dir="${VM2API_DIR:-/opt/vm2api}"
unit="${VM2API_SYSTEMD_UNIT:-vm2api.service}"
cmd="" prev="" rehearsal=0 needs_script=0
for arg in "$@"; do
  [ "$prev" != --dir ] || dir="$arg"
  prev="$arg"
  case "$arg" in
    --rollback) cmd=db-rollback ;;
    --status) cmd=db-status ;;
    --dry-run|--check-deps|--preflight) rehearsal=1 ;;
    --pg-runtime|--sqlite|--truncate|--skip-debug|--skip-disk-check|--mode|--auto-pull) needs_script=1 ;;
  esac
done

if [ "$cmd" = db-rollback ] && [ "$rehearsal" = 1 ]; then
  echo "--rollback 没有预演模式，去掉 --dry-run / --check-deps / --preflight 后再执行（未做任何改动）" >&2
  exit 1
fi
if [ "$rehearsal" = 1 ] || [ "$needs_script" = 1 ]; then
  [ "$cmd" = db-status ] || cmd=db-migrate
fi

dropin="${VM2API_SYSTEMD_DROPIN_DIR:-/etc/systemd/system/${unit}.d}/20-postgres.conf"
on_pg() {
  grep -qsE "^(Environment=)?(VM2API_DB_DRIVER=[\"']?postgres|(VM2API_)?DATABASE_URL=.)" \
    "$dir/.env" "$dir/.env.postgres" "$dropin"
}
unmigrated() { { [ -f "$dir/data/kin.db" ] || [ -f "$dir/.local/arm64/data/kin.db" ]; } && ! on_pg; }
is_systemd_host() {
  [ ! -f "$dir/bluegreen/active" ] && command -v systemctl >/dev/null 2>&1 &&
    { systemctl is-active --quiet "$unit" 2>/dev/null || systemctl is-enabled --quiet "$unit" 2>/dev/null; } &&
    ! { command -v docker >/dev/null 2>&1 && docker ps --format '{{.Names}}' 2>/dev/null | grep -qx vm2api; }
}

case "$cmd" in
  db-rollback|db-status) set -- --dir "$dir" ;;
  db-migrate) ;;
  *)
    if is_systemd_host; then
      if unmigrated; then cmd=db-migrate; else cmd=db-status; set -- --dir "$dir"; fi
    elif [ -f "$dir/docker-compose.yml" ]; then
      cmd=upgrade
      if unmigrated; then set -- --auto-migrate "$@"; else set -- --db postgres "$@"; fi
    elif unmigrated; then
      cmd=db-migrate
    else
      cmd=install
      set -- --db postgres "$@"
    fi
    ;;
esac

installer="$(dirname "${BASH_SOURCE[0]:-/nonexistent/x}")/install.sh"
if [ ! -f "$installer" ]; then
  installer="$(mktemp)"
  trap 'rm -f "$installer"' EXIT
  curl -fsSL --proto '=https' --proto-redir '=https' --connect-timeout 10 --max-time 60 \
    "https://raw.githubusercontent.com/${VM2API_GITHUB_REPO:-dofastted/vm2api}/main/deploy/install.sh" -o "$installer"
fi
bash "$installer" "$cmd" "$@"
