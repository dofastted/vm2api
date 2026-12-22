#!/bin/sh
set -eu

ROOT="${KIN_PROJECT_ROOT:-/opt/vm2api}"
IMAGE_BIN="/opt/vm2api/image-bin"
mkdir -p "$ROOT/data"
# Modes:
#   (default)  leader boot: take the data-dir lock, refresh shared binaries, exec the server.
#   standby    KIN_STANDBY=1 without its activation marker: a blue/green standby boots next to the
#              leader. It neither locks nor touches shared files; the server takes the lock when it
#              is activated and calls `vm2api-entrypoint sync` once the old controller has exited.
#   sync       refresh shared binaries only (caller already holds the lock); prints WRAP_CHANGED=0|1.
MODE="${1:-run}"
STANDBY=0
if [ "$MODE" = run ] && [ "${KIN_STANDBY:-}" = 1 ]; then
  if [ -z "${KIN_STANDBY_ACTIVE_FILE:-}" ] || [ ! -f "$KIN_STANDBY_ACTIVE_FILE" ]; then
    STANDBY=1
  fi
fi
# A blue/green install (an activation marker exists) runs only through deploy/bluegreen/bg-deploy.sh.
# A container started the single-container way (plain `docker compose up -d`) would contend with the
# active colour for the lock and the shared files, so it refuses to start.
if [ "$MODE" = run ] && [ "${KIN_STANDBY:-}" != 1 ]; then
  for marker in "$ROOT"/data/run/bg-active-*; do
    [ -e "$marker" ] || continue
    echo "vm2api_bluegreen_install: this install runs blue/green ($(basename "$marker")); deploy with deploy/bluegreen/bg-deploy.sh, not docker compose up." >&2
    echo "vm2api_bluegreen_install: to go back to a single container, see docs/BLUEGREEN.md (rollback)." >&2
    exit 78
  done
fi
if [ "$MODE" = run ] && [ "$STANDBY" = 0 ]; then
  # Match the Node startup lock before replacing any shared binaries or configuration.
  exec 9<"$ROOT/data"
  flock -n -E 75 9 || {
    rc=$?
    if [ "$rc" = 75 ]; then
      echo 'vm2api_control_plane_already_running: stop the other controller first' >&2
    fi
    exit "$rc"
  }
fi
mkdir -p "$ROOT/vms" "$ROOT/bin"

# 镜像安装没有仓库 checkout：把镜像内默认配置补进被 bind-mount 覆盖的 config（兼容旧宿主 src/config）。
# claude-code-spec.json 是随版本发行的只读协议规范，升级时必须原子覆盖；其余运维配置保留已有文件。
sync_config_dir() {
  cfg_dir="$1"
  for f in /opt/vm2api/image-config/*; do
    [ -f "$f" ] || continue
    base="$(basename "$f")"
    dest="$cfg_dir/$base"
    if [ "$base" = "claude-code-spec.json" ]; then
      if [ "$STANDBY" = 0 ]; then
        cp "$f" "$dest.new"
        mv -f "$dest.new" "$dest"
      fi
    else
      [ -f "$dest" ] || cp "$f" "$dest"
    fi
  done
}
mkdir -p "$ROOT/config"
if [ -d /opt/vm2api/image-config ]; then
  sync_config_dir "$ROOT/config"
  if [ -d "$ROOT/src/config" ]; then
    sync_config_dir "$ROOT/src/config"
  fi
fi

# Tier-2 protocol-spec.json overrides Tier-3 embedded claude-code-spec.json.
# Refresh it monotonically from image-config when absent or <= release claude_version
# so upgrades (e.g. 2.1.348 -> 2.1.354) are never masked by a stale Tier-2 file,
# while any strictly newer cloud-pushed spec stays intact.
sync_crag_protocol_spec() {
  [ "$STANDBY" = 0 ] || return 0
  img_spec="/opt/vm2api/image-config/claude-code-spec.json"
  [ -f "$img_spec" ] || return 0
  dest="$ROOT/share/crag/kernels/v2/protocol-spec.json"
  mkdir -p "$(dirname "$dest")"
  if [ -f "$dest" ]; then
    if cmp -s "$img_spec" "$dest"; then
      return 0
    fi
    if command -v python3 >/dev/null 2>&1; then
      should_update="$(python3 -c '
import json, re, sys
def parse_ver(path):
    try:
        with open(path, "r", encoding="utf-8") as fh:
            v = str(json.load(fh).get("claude_version") or "").strip()
        m = re.match(r"^(\d+)\.(\d+)\.(\d+)", v)
        return tuple(int(x) for x in m.groups()) if m else None
    except Exception:
        return None
src_v = parse_ver(sys.argv[1])
dst_v = parse_ver(sys.argv[2])
if src_v is None:
    print("0")
elif dst_v is None or src_v >= dst_v:
    print("1")
else:
    print("0")
' "$img_spec" "$dest" 2>/dev/null || echo 0)"
      [ "$should_update" = 1 ] || return 0
    fi
  fi
  cp "$img_spec" "$dest.new"
  chmod 644 "$dest.new"
  mv -f "$dest.new" "$dest"
}
sync_crag_protocol_spec

# ARM64 主机的 amd64 兼容组件依赖宿主 qemu-x86_64 binfmt handler。
# 静态 amd64 kin-worker 无参数时以 2 退出；shell 返回 126/127 表示无法执行 x86 程序。
# 只提示不阻塞：面板仍要能打开。
X86_PROBE="${KIN_X86_PROBE_BIN:-/opt/vm2api/cluster-bin-amd64/kin-worker}"
if [ "$(uname -m)" = aarch64 ] && [ -f "$X86_PROBE" ]; then
  probe_rc=0
  "$X86_PROBE" >/dev/null 2>&1 || probe_rc=$?
  if [ "$probe_rc" -eq 126 ] || [ "$probe_rc" -eq 127 ]; then
    echo "vm2api: 宿主缺少 qemu-x86_64 binfmt handler，amd64 slot 将无法启动。" >&2
    echo "vm2api: 在宿主执行 python3 deploy/prepare-arm64.py（详见 docs/ARM64.md）。" >&2
  fi
fi

# No seeded vm-01. A fresh fleet is empty. Seeding an active placeholder made
# the only slot undeletable: DELETE refuses the active VM, and the next start
# would recreate the files.

ensure_bin() {
  name="$1"
  dest="$ROOT/bin/$name"
  src="$IMAGE_BIN/$name"
  if [ ! -f "$src" ]; then
    if [ -f "$dest" ]; then
      chmod 755 "$dest" || true
    fi
    return 0
  fi
  tmp="$dest.new"
  cp "$src" "$tmp"
  chmod 755 "$tmp"
  mv -f "$tmp" "$dest"
}

env_lc() {
  printf '%s' "${1:-}" | tr -d '[:space:]' | tr '[:upper:]' '[:lower:]'
}

# True when any setting brings Node back (legacy pure Node, or kin-gateway hosting a Node child):
# KIN_LEGACY_NODE=1, KIN_GATEWAY_ENABLED off (0/false/no), KIN_CONTROL_PLANE=node, any KIN_ROUTE_OWNER_<GROUP>=node,
# KIN_SCHEDULER_TOPOLOGY_OWNER=node, or a narrowed dataplane (KIN_RUST_DATAPLANE_MODE other than
# all, e.g. off, or KIN_RUST_DATAPLANE_PLATFORMS other than all), which hands inference to Node.
node_fallback_requested() {
  case "$(env_lc "${KIN_LEGACY_NODE:-}")" in 1|true|yes) return 0 ;; esac
  case "$(env_lc "${KIN_GATEWAY_ENABLED:-}")" in 0|false|no) return 0 ;; esac
  [ "$(env_lc "${KIN_CONTROL_PLANE:-}")" = node ] && return 0
  [ "$(env_lc "${KIN_SCHEDULER_TOPOLOGY_OWNER:-}")" = node ] && return 0
  if env | grep -Eq '^KIN_ROUTE_OWNER_[^=]+=[[:space:]]*[Nn][Oo][Dd][Ee][[:space:]]*$'; then
    return 0
  fi
  dp_platforms="$(env_lc "${KIN_RUST_DATAPLANE_PLATFORMS:-}")"
  if [ -n "$dp_platforms" ]; then
    case "$dp_platforms" in all|'*') return 1 ;; esac
    return 0
  fi
  case "$(env_lc "${KIN_RUST_DATAPLANE_MODE:-}")" in ''|all|'*') return 1 ;; esac
  return 0
}

sync_shared() {
  # Every image binary is refreshed, including the Node-only helpers, so a rollback to Node is a
  # restart away without a rebuild. kin-kernel is always required; kin-api-kernel and kin-scheduler
  # only when Node is back (the default pure-Rust kin-gateway runs no Node child and embeds the
  # scheduler).
  ensure_bin kin-kernel
  ensure_bin kin-proxy
  ensure_bin kin-egress
  ensure_bin kin-slot-gate
  ensure_bin kin-worker
  ensure_bin kin-api-kernel
  ensure_bin kin-redact
  ensure_bin kin-scheduler
  ensure_bin kin-gateway
  ensure_bin kin-codex-kernel
  ensure_bin kin-oauth-auth
  ensure_bin kin-computer
  KERNEL="${KIN_KERNEL_BIN:-$ROOT/bin/kin-kernel}"
  if [ ! -x "$KERNEL" ]; then
    echo "vm2api: $KERNEL missing or not executable after image-bin copy. Rebuild with docker compose build, or put linux amd64 Release files in $ROOT/bin." >&2
    exit 1
  fi
  if node_fallback_requested; then
    API_KERNEL="${KIN_API_KERNEL_BIN:-$ROOT/bin/kin-api-kernel}"
    if [ ! -x "$API_KERNEL" ]; then
      echo "vm2api: $API_KERNEL missing or not executable after image-bin copy, and the Node fallback is enabled. Rebuild the control-plane image so kin-api-kernel is staged in image-bin, or unset the Node fallback settings for the default pure-Rust gateway." >&2
      exit 1
    fi
    SCHEDULER="${KIN_SCHEDULER_BIN:-$ROOT/bin/kin-scheduler}"
    if [ ! -x "$SCHEDULER" ]; then
      echo "vm2api: $SCHEDULER missing or not executable after image-bin copy, and the Node fallback is enabled. Rebuild the control-plane image so kin-scheduler is staged in image-bin, or unset the Node fallback settings for the default pure-Rust gateway." >&2
      exit 1
    fi
  fi
  mkdir -p "$ROOT/share/wrap-cli"
  WRAP_CHANGED=0
  if [ -d /opt/vm2api/image-wrap-cli ]; then
    # 首装先整目录落地（glibc239 / SAMPLE.json），再由下面的循环按内容覆盖可执行文件。
    if [ ! -f "$ROOT/share/wrap-cli/cli-node" ]; then
      cp -a /opt/vm2api/image-wrap-cli/. "$ROOT/share/wrap-cli/"
      WRAP_CHANGED=1
    fi
    # cli-node 也随镜像覆盖：只在缺失时复制会让升级用户一直留着旧 ELF（#120 baseline 换不进去）。
    for name in kin-kernel.bin kin-kernel cli-node cc-node; do
      src="/opt/vm2api/image-wrap-cli/$name"
      dest="$ROOT/share/wrap-cli/$name"
      if [ -f "$src" ]; then
        if [ ! -f "$dest" ] || ! cmp -s "$src" "$dest"; then
          WRAP_CHANGED=1
        fi
        cp "$src" "$dest.new"
        chmod 755 "$dest.new"
        mv -f "$dest.new" "$dest"
      fi
    done
  fi
  # The crag kernel no longer comes from a repo checkout; refresh it from the image like the wrap ELFs.
  if [ -f /opt/vm2api/image-crag/kin-kernel ]; then
    mkdir -p "$ROOT/share/crag"
    dest="$ROOT/share/crag/kin-kernel"
    if [ ! -f "$dest" ] || ! cmp -s /opt/vm2api/image-crag/kin-kernel "$dest"; then
      cp /opt/vm2api/image-crag/kin-kernel "$dest.new"
      chmod 755 "$dest.new"
      mv -f "$dest.new" "$dest"
      WRAP_CHANGED=1
    fi
  fi
  # Bind-mounted share starts empty on first boot, and upgrades may ship a newer
  # signed CRAG + native Claude Code package for the same issuer.
  GW_CLI="${KIN_GATEWAY_BIN:-$ROOT/bin/kin-gateway}"
  if [ ! -x "$GW_CLI" ] && [ -x "$IMAGE_BIN/kin-gateway" ]; then
    GW_CLI="$IMAGE_BIN/kin-gateway"
  fi
  SEED_CRAG_OUT="$("$GW_CLI" seed-crag "$ROOT" /opt/vm2api/image-crag)"
  printf '%s\n' "$SEED_CRAG_OUT"
  case "$SEED_CRAG_OUT" in
    *'"changed":true'*|*'"seeded":true'*|*'"upgraded":true'*|*'"store_changed":true'*)
      WRAP_CHANGED=1
      ;;
  esac
}

WRAP_CHANGED=0
if [ "$STANDBY" = 0 ]; then
  sync_shared
fi
if [ "$MODE" = sync ]; then
  echo "WRAP_CHANGED=$WRAP_CHANGED"
  exit 0
fi

if [ ! -S /var/run/docker.sock ]; then
  echo "vm2api: /var/run/docker.sock not mounted; slot create/start will fail." >&2
else
  if [ "$STANDBY" = 1 ] && [ -x "$IMAGE_BIN/kin-gateway" ] && [ "${KIN_GATEWAY_BIN:-$ROOT/bin/kin-gateway}" = "$ROOT/bin/kin-gateway" ]; then
    GW_CLI="$IMAGE_BIN/kin-gateway"
  else
    GW_CLI="${KIN_GATEWAY_BIN:-$ROOT/bin/kin-gateway}"
    if [ ! -x "$GW_CLI" ] && [ -x "$IMAGE_BIN/kin-gateway" ]; then
      GW_CLI="$IMAGE_BIN/kin-gateway"
    fi
  fi
  if [ -x "$GW_CLI" ]; then
    # 只拉预构建客体镜像；拉不到不阻塞启动，建槽时再兜底构建。
    "$GW_CLI" pull-os --pull-only ubuntu || true
  elif [ -f /opt/vm2api/docker/kin-os/build.mjs ]; then
    # 只拉预构建客体镜像；拉不到不阻塞启动，建槽时再兜底构建。
    node /opt/vm2api/docker/kin-os/build.mjs --pull-only ubuntu || true
  fi
fi

env_get_file() {
  name="$1"
  file="$2"
  [ -f "$file" ] || return 0
  grep -E "^${name}=" "$file" 2>/dev/null | tail -n1 | cut -d= -f2- | tr -d "'" | tr -d '"' | tr -d '\r'
}

env_upsert_if_empty() {
  name="$1"
  value="$2"
  file="$3"
  [ -n "$file" ] || return 0
  if [ -f "$file" ]; then
    current="$(env_get_file "$name" "$file")"
    if [ -n "$current" ]; then
      return 0
    fi
    if grep -qE "^${name}=" "$file"; then
      sed -i "s|^${name}=.*|${name}=${value}|" "$file"
    else
      printf '%s=%s\n' "$name" "$value" >>"$file"
    fi
  fi
}

rand_hex() {
  if command -v openssl >/dev/null 2>&1; then
    openssl rand -hex 32
  else
    python3 -c 'import secrets; print(secrets.token_hex(32))'
  fi
}

ENVF="${ROOT}/.env"
if [ -z "${VM2API_ADMIN_USER:-}" ]; then
  VM2API_ADMIN_USER=admin
  export VM2API_ADMIN_USER
  env_upsert_if_empty VM2API_ADMIN_USER admin "$ENVF"
fi
if [ -z "${VM2API_ADMIN_PASSWORD:-}" ]; then
  # Never seed a publicly known password on a panel that may be bound to 0.0.0.0 (#4436).
  # A generated password is only safe if the operator can read it back afterwards, so it must
  # land in a file that survives this container. Under the one-click installer $ENVF is the
  # host's .env (written before the container starts); under a hand-written docker compose
  # the host .env is only injected through env_file and no such file exists in here — a
  # generated password would then live in this process alone and change on every restart,
  # locking the operator out. Refuse to start instead and say exactly what to set.
  if [ -f "$ENVF" ] && [ -w "$ENVF" ]; then
    VM2API_ADMIN_PASSWORD="$(rand_hex | cut -c1-32)"
    export VM2API_ADMIN_PASSWORD
    env_upsert_if_empty VM2API_ADMIN_PASSWORD "$VM2API_ADMIN_PASSWORD" "$ENVF"
    echo "vm2api: VM2API_ADMIN_PASSWORD was empty; generated a unique admin password." >&2
    echo "vm2api: read it with: grep '^VM2API_ADMIN_PASSWORD=' ${ENVF}" >&2
  else
    echo "vm2api: VM2API_ADMIN_PASSWORD is empty and ${ENVF} is not writable from this" >&2
    echo "vm2api: container, so a generated password could not be read back and would change" >&2
    echo "vm2api: on every restart. Set VM2API_ADMIN_PASSWORD in the .env on the host (the" >&2
    echo "vm2api: file docker compose passes through env_file) and start again. Pick your own" >&2
    echo "vm2api: value, for example: openssl rand -hex 16" >&2
    exit 1
  fi
fi
if [ -z "${VM2API_API_KEY:-}" ] && [ -z "${KIN_API_KEY:-}" ]; then
  VM2API_API_KEY="$(rand_hex)"
  export VM2API_API_KEY
  env_upsert_if_empty VM2API_API_KEY "$VM2API_API_KEY" "$ENVF"
  echo "vm2api: generated VM2API_API_KEY (empty in env)." >&2
fi
if [ -z "${VM2API_DB_SECRET:-}" ] && [ -z "${KIN_DB_SECRET:-}" ]; then
  VM2API_DB_SECRET="$(rand_hex)"
  export VM2API_DB_SECRET
  env_upsert_if_empty VM2API_DB_SECRET "$VM2API_DB_SECRET" "$ENVF"
fi

if [ "$STANDBY" = 0 ]; then
  export VM2API_BOOTSTRAP_LOCK_FD=9 VM2API_BOOTSTRAP_WRAP_CHANGED="$WRAP_CHANGED"
fi

# Fail-closed SQLite retirement guard (v2.0.0+ is PostgreSQL 18 only):
# 1. Explicit VM2API_DB_DRIVER=sqlite in env or .env is rejected immediately (exit 78).
# 2. Unmigrated legacy SQLite database file (data/kin.db or .local/arm64/data/kin.db) with
#    no explicit PG config in env/.env is rejected instead of booting an empty PG instance.
ENV_DB_DRIVER="$(env_get_file VM2API_DB_DRIVER "$ENVF")"
EFF_DB_DRIVER="$(printf '%s' "${VM2API_DB_DRIVER:-${ENV_DB_DRIVER:-postgres}}" | tr '[:upper:]' '[:lower:]')"
LEGACY_SQLITE_FILE=""
if [ -f "${ROOT}/data/kin.db" ]; then
  LEGACY_SQLITE_FILE="${ROOT}/data/kin.db"
elif [ -f "${ROOT}/.local/arm64/data/kin.db" ]; then
  LEGACY_SQLITE_FILE="${ROOT}/.local/arm64/data/kin.db"
fi

fail_sqlite_retired() {
  echo "vm2api: ERROR: $1" >&2
  echo "vm2api: SQLite runtime was removed in v2.0.0. Choose one of the following options:" >&2
  echo "  1) Migrate to PostgreSQL 18 + Redis 8 (recommended):" >&2
  echo "     curl -fsSL https://raw.githubusercontent.com/dofastted/vm2api/main/deploy/install.sh | sudo bash -s -- upgrade --migrate-pg" >&2
  echo "  2) Stay pinned on the last SQLite release (SQLITE_LAST_TAG):" >&2
  echo "     curl -fsSL https://raw.githubusercontent.com/dofastted/vm2api/main/deploy/install.sh | sudo bash -s -- upgrade --keep-sqlite" >&2
  exit 78
}

if [ "$EFF_DB_DRIVER" = "sqlite" ] || [ "$EFF_DB_DRIVER" = "sqlite3" ]; then
  fail_sqlite_retired "VM2API_DB_DRIVER=${EFF_DB_DRIVER} is no longer supported."
fi

if [ -n "$LEGACY_SQLITE_FILE" ]; then
  EXPLICIT_PG=0
  if [ "$EFF_DB_DRIVER" = "postgres" ] && [ -n "${ENV_DB_DRIVER:-}" ]; then
    EXPLICIT_PG=1
  elif [ "${VM2API_DB_DRIVER:-}" = "postgres" ] && [ -n "${DATABASE_URL:-}${VM2API_DATABASE_URL:-}" ]; then
    EXPLICIT_PG=1
  elif [ -n "${DATABASE_URL:-}" ] || [ -n "${VM2API_DATABASE_URL:-}" ] \
    || [ -n "$(env_get_file DATABASE_URL "$ENVF")" ] \
    || [ -n "$(env_get_file VM2API_DATABASE_URL "$ENVF")" ]; then
    EXPLICIT_PG=1
  fi
  if [ "$EXPLICIT_PG" != 1 ]; then
    fail_sqlite_retired "unmigrated SQLite database detected (${LEGACY_SQLITE_FILE}) with no explicit PostgreSQL configuration in .env."
  fi
fi

# Wait briefly for PostgreSQL readiness so cold container boots never race PG init
if [ -n "${DATABASE_URL:-}" ] || [ -n "${VM2API_DATABASE_URL:-}" ] || [ -n "${DATABASE_HOST:-}" ] || [ -n "${PGHOST:-}" ]; then
  if command -v pg_isready >/dev/null 2>&1; then
    pg_url="${VM2API_DATABASE_URL:-${DATABASE_URL:-}}"
    pg_ready=0
    if [ -n "$pg_url" ]; then
      i=0
      while [ "$i" -lt 25 ]; do
        if pg_isready -d "$pg_url" >/dev/null 2>&1; then
          pg_ready=1
          break
        fi
        i=$((i + 1))
        sleep 1
      done
    else
      pg_host="${DATABASE_HOST:-${PGHOST:-127.0.0.1}}"
      pg_port="${DATABASE_PORT:-${PGPORT:-5432}}"
      pg_user="${DATABASE_USER:-${PGUSER:-vm2api}}"
      i=0
      while [ "$i" -lt 25 ]; do
        if pg_isready -h "$pg_host" -p "$pg_port" -U "$pg_user" >/dev/null 2>&1; then
          pg_ready=1
          break
        fi
        i=$((i + 1))
        sleep 1
      done
    fi
    if [ "$pg_ready" != 1 ]; then
      echo "vm2api: PostgreSQL not ready after 25s pre-wait; continuing to control-plane startup." >&2
    fi
  fi
fi

GATEWAY_ENABLED=0
# PID 1 defaults to the Rust kin-gateway as a single pure-Rust process with no Node child: it
# serves the whole inference dataplane (KIN_RUST_DATAPLANE_MODE / KIN_RUST_DATAPLANE_PLATFORMS
# unset = all), every control-plane route (KIN_CONTROL_PLANE unset = rust) and owns the scheduler
# topology; an unknown route gets a 404. Rollback is one restart: KIN_CONTROL_PLANE=node (or
# KIN_ROUTE_OWNER_<GROUP>=node, or a narrowed dataplane) gives the whole control plane and other
# to hosted Node. The legacy pure-Node escape hatch wins over every other setting: KIN_LEGACY_NODE=1 or
# an explicit KIN_GATEWAY_ENABLED=0.
LEGACY_NODE=0
case "${KIN_LEGACY_NODE:-}" in
  1|true|TRUE|yes|YES) LEGACY_NODE=1 ;;
esac
case "${KIN_GATEWAY_ENABLED:-}" in
  0|false|FALSE|no|NO) LEGACY_NODE=1 ;;
esac
if [ "$LEGACY_NODE" = 0 ]; then
  GATEWAY_ENABLED=1
fi

cd /opt/vm2api
if [ "$GATEWAY_ENABLED" = 1 ]; then
  if [ "$STANDBY" = 1 ] && [ -x "$IMAGE_BIN/kin-gateway" ] && [ "${KIN_GATEWAY_BIN:-$ROOT/bin/kin-gateway}" = "$ROOT/bin/kin-gateway" ]; then
    GATEWAY="$IMAGE_BIN/kin-gateway"
  else
    GATEWAY="${KIN_GATEWAY_BIN:-$ROOT/bin/kin-gateway}"
    if [ ! -x "$GATEWAY" ] && [ -x "$IMAGE_BIN/kin-gateway" ]; then
      GATEWAY="$IMAGE_BIN/kin-gateway"
    fi
  fi
  if [ ! -x "$GATEWAY" ]; then
    echo "vm2api: $GATEWAY missing or not executable (kin-gateway is the default PID 1). Rebuild the control-plane image so kin-gateway is staged in image-bin, or set KIN_LEGACY_NODE=1 to start the legacy pure-Node control plane." >&2
    exit 1
  fi
  # In-process scheduling, billing and inventory projection contend on two glibc arenas.
  # Keep a finite cap even on large hosts and respect an operator's explicit limit.
  if node_fallback_requested; then
    : "${MALLOC_ARENA_MAX:=2}"
  else
    : "${MALLOC_ARENA_MAX:=16}"
  fi
  export MALLOC_ARENA_MAX
  exec "$GATEWAY"
fi
# Legacy pure Node: no gateway owns the scheduler topology, so an inherited
# KIN_SCHEDULER_TOPOLOGY_OWNER=rust must not make Node back off.
unset KIN_SCHEDULER_TOPOLOGY_OWNER
echo "vm2api: legacy pure-Node control plane (KIN_LEGACY_NODE=1 or KIN_GATEWAY_ENABLED=0). \
Panel endpoints for plugins, aggregated risk logs, live usage logs, computer specs, computer databases, \
Gemini onboarding progress and retries, editing dynamic risk rules, manually blocking devices and sessions, \
and API key scope previews return 404. Unblocking devices and sessions remains available. \
Without the Rust dataplane, Google AI Plan status reports supported=false and other Google AI Plan panel endpoints return 404. \
To restore full Rust, remove KIN_LEGACY_NODE, KIN_GATEWAY_ENABLED=0, KIN_CONTROL_PLANE=node and all KIN_ROUTE_OWNER_*=node settings, \
unset KIN_RUST_DATAPLANE_MODE and KIN_RUST_DATAPLANE_PLATFORMS, then recreate the container to reload .env." >&2
exec node legacy/node/src/server.mjs
