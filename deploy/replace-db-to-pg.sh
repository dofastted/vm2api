#!/usr/bin/env bash
#
# vm2api 的旧 SQLite 部署工具：查看状态、回滚到迁移前的 SQLite。
#
# 本版不含迁移器（v2.0.253 之后的版本没有 Node）。仍在用 SQLite 的部署分两步升级：
#   1. 先升到 v2.0.251 并迁移到 PostgreSQL（那一版用它自带的同名脚本）；
#   2. 再升到最新版。
# 除 --status / --rollback 以外的调用只打印这两步，不停服务、不改任何文件。
#
# 回滚的保证：只在原 SQLite 与迁移时的备份核对一致后才切回，不碰 kin-* 槽容器和 vms/。
#
# 用法：
#   sudo bash deploy/replace-db-to-pg.sh --status
#   sudo bash deploy/replace-db-to-pg.sh --rollback [--sqlite /实际路径/kin.db]
#
set -euo pipefail

if [ -z "${BASH_VERSION:-}" ]; then
  echo "请用 bash 运行本脚本" >&2
  exit 1
fi

RED='\033[0;31m'
GREEN='\033[0;32m'
YELLOW='\033[1;33m'
BLUE='\033[0;34m'
NC='\033[0m'

info() { echo -e "${BLUE}[PG迁移]${NC} $*"; }
ok() { echo -e "${GREEN}[成功]${NC} $*"; }
warn() { echo -e "${YELLOW}[警告]${NC} $*"; }
err() { echo -e "${RED}[错误]${NC} $*" >&2; }

GITHUB_REPO="${VM2API_GITHUB_REPO:-dofastted/vm2api}"
INSTALL_DIR="${VM2API_DIR:-/opt/vm2api}"
DEPLOY_MODE="auto"        # auto | docker | systemd
SERVICE_NAME="vm2api"
SYSTEMD_UNIT="${VM2API_SYSTEMD_UNIT:-vm2api.service}"
SQLITE_PATH=""
SQLITE_LAST_TAG="${VM2API_SQLITE_LAST_TAG:-v1.5.160}"
PG_ONLY_MIN_VERSION="${VM2API_PG_ONLY_MIN_VERSION:-2.0.0}"
GEMINI_PG_ENV_FILE="${VM2API_GEMINI_PG_ENV_FILE:-/etc/vm2api/gemini-postgres.env}"
DO_ROLLBACK=0
DO_STATUS=0

usage() {
  cat <<EOF
用法: $(basename "$0") --status | --rollback [选项]

  --status                   查看当前数据库引擎、SQLite 文件与容器状态
  --rollback                 核实最新迁移备份与原库后，回滚 SQLite 配置并重启控制面
  --dir PATH                 vm2api 安装目录（默认: ${INSTALL_DIR}）
  --mode auto|docker|systemd 部署方式（默认: auto 自动识别）
  --sqlite PATH              原 SQLite 路径（默认: 备份里记录的路径）
  --sqlite-last-tag TAG      回滚使用的最终 SQLite 兼容版（默认: ${SQLITE_LAST_TAG}）
  -h, --help                 显示本帮助

本版不能迁移 SQLite。其他调用只打印分两步升级的命令。
EOF
}

# Older installers and docs still pass the migration options. Accept them, values included, so the
# caller gets the two-step commands instead of "unknown option".
while [ $# -gt 0 ]; do
  case "$1" in
    --dir) INSTALL_DIR="$2"; shift 2 ;;
    --mode) DEPLOY_MODE="$2"; shift 2 ;;
    --sqlite) SQLITE_PATH="$2"; shift 2 ;;
    --sqlite-last-tag) SQLITE_LAST_TAG="$2"; shift 2 ;;
    --rollback) DO_ROLLBACK=1; shift ;;
    --status) DO_STATUS=1; shift ;;
    -h|--help) usage; exit 0 ;;
    --pg-runtime|--database-url|--redis-url|--pg-port|--redis-port|--pg-data-dir|--redis-data-dir|--target-image-tag)
      shift "$(($# > 1 ? 2 : 1))" ;;
    --local-data|--no-redis|--pgdg-pg18|--install-deps|--no-install-deps|--check-deps|--preflight|--auto-catchup|\
      --no-auto-catchup|--auto-pull|--truncate|--skip-debug|--skip-disk-check|--dry-run|--yes|-y)
      shift ;;
    *) err "未知参数: $1"; usage; exit 1 ;;
  esac
done

case "$DEPLOY_MODE" in
  auto|docker|systemd) ;;
  *) err "无效 --mode: ${DEPLOY_MODE}（仅支持 auto | docker | systemd）"; exit 1 ;;
esac

ENV_FILE="${INSTALL_DIR}/.env"
SYSTEMD_PG_ENV_FILE="${INSTALL_DIR}/.env.postgres"
SYSTEMD_DROPIN_DIR="${VM2API_SYSTEMD_DROPIN_DIR:-/etc/systemd/system/${SYSTEMD_UNIT}.d}"
SYSTEMD_DROPIN_FILE="${SYSTEMD_DROPIN_DIR}/20-postgres.conf"

detect_host_arch() {
  case "$(uname -m 2>/dev/null || echo amd64)" in
    aarch64|arm64) echo "arm64" ;;
    *) echo "amd64" ;;
  esac
}

semver_ge() {
  local a="${1#v}" b="${2#v}" a1 a2 a3 b1 b2 b3
  a="${a%%-*}"
  b="${b%%-*}"
  IFS=. read -r a1 a2 a3 <<<"$a"
  IFS=. read -r b1 b2 b3 <<<"$b"
  a1="${a1:-0}"; a2="${a2:-0}"; a3="${a3:-0}"
  b1="${b1:-0}"; b2="${b2:-0}"; b3="${b3:-0}"
  [[ "$a1" =~ ^[0-9]+$ ]] && [[ "$a2" =~ ^[0-9]+$ ]] && [[ "$a3" =~ ^[0-9]+$ ]] || return 1
  [[ "$b1" =~ ^[0-9]+$ ]] && [[ "$b2" =~ ^[0-9]+$ ]] && [[ "$b3" =~ ^[0-9]+$ ]] || return 1
  if [ "$a1" -gt "$b1" ]; then return 0; fi
  if [ "$a1" -lt "$b1" ]; then return 1; fi
  if [ "$a2" -gt "$b2" ]; then return 0; fi
  if [ "$a2" -lt "$b2" ]; then return 1; fi
  [ "$a3" -ge "$b3" ]
}

resolve_host_data_dir() {
  local cf
  cf="$(env_get COMPOSE_FILE)"
  if [ -n "$cf" ] && printf '%s' "$cf" | grep -Fq 'docker-compose.arm64.yml'; then
    echo "${INSTALL_DIR}/.local/arm64/data"
    return
  fi
  if [ -d "${INSTALL_DIR}/.git" ] && [ "$(detect_host_arch)" = "arm64" ]; then
    echo "${INSTALL_DIR}/.local/arm64/data"
    return
  fi
  echo "${INSTALL_DIR}/data"
}

sqlite_last_image_tag_for_arch() {
  local tag="${1:-$SQLITE_LAST_TAG}" arch
  tag="v${tag#v}"
  arch="$(detect_host_arch)"
  if [ "$arch" = "arm64" ]; then
    echo "${tag}-arm64"
  else
    echo "${tag}"
  fi
}

env_get() {
  local key="$1" file="${2:-$ENV_FILE}" line
  [ -f "$file" ] || return 0
  line="$(grep -E "^${key}=" "$file" 2>/dev/null | tail -n1 || true)"
  [ -n "$line" ] || return 0
  printf '%s' "$line" | cut -d= -f2- | tr -d "'" | tr -d '"' | tr -d '\r'
}

# Read an effective environment key from systemd unit + drop-ins (e.g. strangler.conf PORT=8788,
# KIN_API_KEY, KIN_DB_PATH) so systemd/overlay hosts do not depend on stale values in .env.
systemd_env_get() {
  local key="$1"
  command -v systemctl >/dev/null 2>&1 || return 0
  local env_line env_files_line
  env_line="$(systemctl show "$SYSTEMD_UNIT" --property=Environment --value 2>/dev/null || true)"
  env_files_line="$(systemctl show "$SYSTEMD_UNIT" --property=EnvironmentFiles --value 2>/dev/null || true)"
  if [ -z "$env_line" ] && [ -z "$env_files_line" ]; then
    return 0
  fi
  if command -v python3 >/dev/null 2>&1; then
    _SD_KEY="$key" _SD_ENV="$env_line" _SD_FILES="$env_files_line" python3 - <<'PY' 2>/dev/null || true
import os, re, shlex
target = os.environ["_SD_KEY"]
found = None
# EnvironmentFiles are applied before unit Environment= or in drop-in order; load files first.
for m in re.finditer(r"(\S+)\s+\(ignore_errors=", os.environ.get("_SD_FILES", "")):
    fp = m.group(1).lstrip("-")
    if not os.path.isfile(fp):
        continue
    try:
        with open(fp, encoding="utf-8", errors="ignore") as f:
            for raw in f:
                s = raw.strip()
                if not s or s.startswith("#") or "=" not in s:
                    continue
                k, v = s.split("=", 1)
                if k.strip() == target:
                    found = v.strip().strip("'\"")
    except OSError:
        pass
try:
    tokens = shlex.split(os.environ.get("_SD_ENV", ""))
except ValueError:
    tokens = os.environ.get("_SD_ENV", "").split()
for tok in tokens:
    if "=" in tok:
        k, v = tok.split("=", 1)
        if k == target:
            found = v
if found is not None:
    print(found, end="")
PY
    return 0
  fi
  local tok
  for tok in $env_line; do
    case "$tok" in
      "${key}="*) printf '%s' "${tok#*=}" ;;
    esac
  done
}

effective_env_get() {
  local key="$1" mode="${2:-}" val=""
  if [ "$mode" = "systemd" ]; then
    val="$(systemd_env_get "$key")"
    if [ -n "$val" ]; then
      printf '%s' "$val"
      return 0
    fi
    val="$(env_get "$key" "$SYSTEMD_PG_ENV_FILE")"
    if [ -n "$val" ]; then
      printf '%s' "$val"
      return 0
    fi
  fi
  env_get "$key" "$ENV_FILE"
}

resolve_control_plane_port() {
  local mode="${1:-}" port=""
  port="$(effective_env_get PORT "$mode")"
  printf '%s' "${port:-8787}"
}

# Literal, injection-safe env upsert (preserves &, |, ?, = in DATABASE_URL / REDIS_URL).
env_set() {
  local key="$1" val="$2" file="${3:-$ENV_FILE}" tmp
  touch "$file"
  chmod 600 "$file" 2>/dev/null || true
  tmp="$(mktemp "${file}.XXXXXX")"
  _VM2API_ENV_KEY="$key" _VM2API_ENV_VAL="$val" awk '
    BEGIN { key = ENVIRON["_VM2API_ENV_KEY"]; val = ENVIRON["_VM2API_ENV_VAL"]; done = 0 }
    {
      idx = index($0, "=")
      if (idx > 0 && substr($0, 1, idx - 1) == key) {
        print key "=" val
        done = 1
        next
      }
      print
    }
    END { if (!done) print key "=" val }
  ' "$file" >"$tmp"
  mv -f "$tmp" "$file"
  chmod 600 "$file" 2>/dev/null || true
}

compose_cmd() {
  if docker compose version >/dev/null 2>&1; then
    (cd "$INSTALL_DIR" && env -u DOCKER_DEFAULT_PLATFORM docker compose "$@")
  elif command -v docker-compose >/dev/null 2>&1; then
    (cd "$INSTALL_DIR" && env -u DOCKER_DEFAULT_PLATFORM docker-compose "$@")
  else
    err "未检测到 docker compose 或 docker-compose"
    exit 1
  fi
}

detect_bluegreen_active() {
  local bg_file="${INSTALL_DIR}/bluegreen/active" val=""
  if [ -f "$bg_file" ]; then
    val="$(tr -d '[:space:]' <"$bg_file" 2>/dev/null || true)"
    if [ "$val" = "blue" ] || [ "$val" = "green" ]; then
      echo "$val"
      return 0
    fi
  fi
  echo ""
}

detect_mode() {
  if [ "$DEPLOY_MODE" != "auto" ]; then
    echo "$DEPLOY_MODE"
    return
  fi
  if [ -n "$(detect_bluegreen_active)" ]; then
    echo "docker"
    return
  fi
  if command -v systemctl >/dev/null 2>&1 && { systemctl is-active --quiet "$SYSTEMD_UNIT" 2>/dev/null || systemctl is-enabled --quiet "$SYSTEMD_UNIT" 2>/dev/null; }; then
    if ! command -v docker >/dev/null 2>&1 || ! docker ps --format '{{.Names}}' 2>/dev/null | grep -qx "$SERVICE_NAME"; then
      echo "systemd"
      return
    fi
  fi
  if [ -f "${INSTALL_DIR}/docker-compose.yml" ] && command -v docker >/dev/null 2>&1; then
    echo "docker"
    return
  fi
  if command -v systemctl >/dev/null 2>&1 && systemctl cat "$SYSTEMD_UNIT" >/dev/null 2>&1; then
    echo "systemd"
    return
  fi
  echo "docker"
}

resolve_sqlite_path() {
  local mode="${1:-}"
  if [ -n "$SQLITE_PATH" ]; then
    echo "$SQLITE_PATH"
    return
  fi
  local from_env data_dir
  from_env="$(effective_env_get KIN_DB_PATH "$mode")"
  if [ -n "$from_env" ]; then
    echo "$from_env"
    return
  fi
  data_dir="$(effective_env_get KIN_DATA_DIR "$mode")"
  if [ -n "$data_dir" ]; then
    echo "${data_dir%/}/kin.db"
    return
  fi
  echo "$(resolve_host_data_dir)/kin.db"
}

resolve_host_pg_module() {
  local rel="$1"
  if [ -f "${INSTALL_DIR}/legacy/node/src/lib/db/pg/${rel}" ]; then
    printf '%s\n' "${INSTALL_DIR}/legacy/node/src/lib/db/pg/${rel}"
  else
    printf '%s\n' "${INSTALL_DIR}/src/lib/db/pg/${rel}"
  fi
}

# 做完才返回，Ctrl-C 和断开 SSH 都打断不了（与 bg-deploy.sh 的 uninterrupted 相同）。只用 trap '' 不够：
# docker 和 git 自己接管 Ctrl-C，所以放进单独的进程组。里面是子 shell：改的变量带不出来。
uninterrupted() {
  local rc=0
  # TTOU：终端开了 stty tostop 时，别的进程组往终端写会被挂起
  trap '' INT TERM HUP PIPE TTOU
  set -m
  { set +m; { "$@" 2>&1 >&3 3>&- | relay >&2; } 3>&1 | relay; } </dev/null &
  set +m
  wait $! || rc=$?
  # PIPE 仍然忽略：后面还有结果要写
  trap - INT TERM HUP TTOU
  return "$rc"
}
relay() { cat 2>/dev/null || cat >/dev/null; }

# 同一个安装目录同时只能有一次改动，bg-deploy.sh 锁的也是这个目录（不能锁 data/，运行中的控制面锁着它）。
# 锁跟着描述符 9 走：uninterrupted 里的命令继承它，外层没了也占着，进程都结束后自动释放。
lock_install() {
  local rc=0
  if ! command -v flock >/dev/null 2>&1; then
    warn "系统里没有 flock，无法阻止同时执行两次部署或回滚，继续回滚"
    return 0
  fi
  # 打开失败也返回 1，换成 2，和 flock 的“已被占用”分开
  { exec 9<"$INSTALL_DIR"; } 2>/dev/null || rc=2
  [ "$rc" != 0 ] || flock -n 9 || rc=$?
  case "$rc" in
    0) ;;
    1)
      err "已有一次部署、重启、续切、初始化或回滚还没做完，这次什么都没有改。按过 Ctrl-C 或断开过 SSH，它也会继续做完。看进度：
  - bash $(printf '%q' "$INSTALL_DIR")/deploy/replace-db-to-pg.sh --status（蓝绿另有 deploy/bluegreen/bg-deploy.sh --status）
  - 蓝绿部署日志 deploy.log（默认在 ${INSTALL_DIR}/bluegreen/）
  - 回滚日志：${BACKUP_ROOT}/ 下最新的 rollback-*"
      return 1
      ;;
    *) warn "没能锁住 ${INSTALL_DIR}，无法阻止同时执行两次部署或回滚，继续回滚" ;;
  esac
}
# git 可能留下常驻进程（core.fsmonitor），不能让它占着锁
git() { command git "$@" 9>&-; }

# 断开 SSH 后回滚仍会做完，结果要能事后查到，所以写进 data/backups/ 下的日志。写不了不影响回滚。
ROLLBACK_LOG=""
open_rollback_log() {
  # mktemp 建的文件只有属主能读写
  if ROLLBACK_LOG="$(mktemp "${BACKUP_ROOT}/rollback-$(date -u +%Y%m%dT%H%M%SZ).log.XXXXXX" 2>/dev/null)"; then
    info "回滚日志: ${ROLLBACK_LOG}"
  else
    ROLLBACK_LOG=""
    warn "没能在 ${BACKUP_ROOT} 建立回滚日志，继续回滚"
  fi
}
note() {
  [ -z "$ROLLBACK_LOG" ] || { printf '%s %s\n' "$(date -u +%FT%TZ)" "$*" >>"$ROLLBACK_LOG"; } 2>/dev/null || true
}
# 先写日志再写终端：终端可能已经断了
say() { # say <info|ok|warn|err> <message>
  note "$2"
  "$1" "$2" || true
}
logged() { { "$@" 2>&1 >&3 3>&- | record >&2; } 3>&1 | record; }
record() {
  local line
  while IFS= read -r line || [ -n "$line" ]; do
    note "$line"
    printf '%s\n' "$line" || true
  done
}

# 回滚只停当前颜色。另一个颜色还在运行时会继续写 PostgreSQL，bg-deploy.sh --restart 也会因为它拒绝启动。
# 停它可能切断没跑完的请求，它也可能已经是主控，所以不代为决定，停服前就拒绝。
require_other_color_stopped() {
  local other=blue c state bg="${INSTALL_DIR}/deploy/bluegreen/bg-deploy.sh"
  [ "$1" != blue ] || other=green
  c="${SERVICE_NAME}-${other}"
  state="$(docker inspect -f '{{.State.Running}}' "$c" 2>&1)" || true
  case "$state" in
    false | *"o such object"* | *"o such container"*) return 0 ;;
    true)
      err "$c 还在运行，未回滚，服务和配置没有改动。先执行 $bg --status，看 ${other} 那一行，处理完再重新回滚：
  - http=down 或 role=draining：在排空上次部署前的请求，最长 1 小时，等它退出。bluegreen/deploy.log 末尾有 FAILED 时，先照它的提示做。
    不想等就执行 docker stop -t 20 $c，会断开剩下的请求。v2.0.282 及更早的版本不认第二次停止信号，会被强杀，没跑完的请求可能漏扣。
  - role=leader：它已经是主控，只是流量没切过去，不会自己退出。先修好 haproxy，执行 $bg --cutover $1 ${other}，再等 $1 退出。
  - role=standby：上次部署中断留下的，没有接班，也不会自己退出。执行 docker stop -t 20 $c，它没有在处理请求。"
      ;;
    *) err "无法确认 $c 是否还在运行，未回滚，服务和配置没有改动: ${state}" ;;
  esac
  return 1
}

# 蓝绿默认等请求最长 1 小时。第一次信号让请求继续跑，第二次让网关马上结算剩余请求再退出，
# 60 秒内不退出才强杀（与 bg-deploy.sh 的 stop_for_restart 相同）。
# 停不掉，或等待期间按了 Ctrl-C（等于取消回滚）时返回非 0，并让原容器重新运行。
# 返回后信号一直是忽略的：停好之后不能再被打断，由 do_rollback 的 uninterrupted 接着做完。
stop_bluegreen() {
  local c="$1" i rc=0 before cancelled=0
  before="$(docker inspect -f '{{.State.StartedAt}}' "$c" 2>/dev/null)" || true
  trap 'cancelled=1' INT TERM HUP
  # 自己退出的容器不能被重启策略拉起来
  docker update --restart=no "$c" >/dev/null 2>&1 || true
  docker kill --signal=TERM "$c" >/dev/null 2>&1 || true
  for ((i = 0; i < 40; i++)); do
    [ "$cancelled" = 0 ] || break
    [ "$(docker inspect -f '{{.State.Running}}' "$c" 2>/dev/null)" = true ] || break
    sleep 1
  done
  if [ "$cancelled" = 0 ]; then
    docker stop -t 20 "$c" >/dev/null 2>&1 || rc=$?
  fi
  # 已停的容器不会因此启动；之后无论谁启动它，策略都在
  [ "$rc$cancelled" != 00 ] || docker update --restart=unless-stopped "$c" >/dev/null 2>&1 || true
  # PIPE：输出接了 `| tee` 时，Ctrl-C 会先结束 tee
  trap '' INT TERM HUP PIPE
  [ "$cancelled" = 0 ] || rc=130
  if [ "$rc" != 0 ]; then
    STOP_FAILURE="无法停止控制面，数据库和配置没有改动"
    [ "$rc" != 130 ] || STOP_FAILURE="已取消回滚，数据库和配置没有改动"
    info "回滚中止，正在重新启动控制面 $c ..."
    if start_bluegreen_again "$c" "$before"; then
      STOP_FAILURE+="；控制面 $c 已重新启动"
    else
      STOP_FAILURE+="；但控制面 $c 没能重新启动，服务现在不可用，请执行 docker start $c"
    fi
  fi
  return "$rc"
}

# 停止信号已经发出，原容器迟早会退出，要重新启动它。Docker 命令可能先于容器结束，这时 docker start
# 什么都不做却返回 0，所以只认“在运行，而且启动时间变了”（与 bg-deploy.sh 的 start_again 相同）。
start_bluegreen_again() {
  local c="$1" before="$2" i run retry=0 rc=1
  for ((i = 0; i < 90; i++)); do
    run="$(docker inspect -f '{{.State.Running}} {{.State.StartedAt}}' "$c" 2>/dev/null)" || run=""
    # 停之前没读到启动时间：第一次读到的（在运行或已经停了）就当作停之前的
    [[ -n "$before" || -z "$run" ]] || before="${run#* }"
    if [ -z "$run" ]; then
      # 容器已经不在了，等也没用。连不上后台时的 no such file or directory 不算
      [[ "$(docker inspect "$c" 2>&1)" != *"o such "@(object|container)* ]] || break
    elif [[ "$run" == false* ]]; then
      docker start "$c" >/dev/null 2>&1 || true
    elif [ "$run" = "true $before" ]; then
      if ((i >= retry)); then
        docker restart -t 20 "$c" >/dev/null 2>&1 || true
        retry=$((i + 45))
      fi
    else
      rc=0
      break
    fi
    sleep 1
  done
  docker update --restart=unless-stopped "$c" >/dev/null 2>&1 ||
    docker update --restart=unless-stopped "$c" >/dev/null 2>&1 ||
    warn "没能恢复 $c 的重启策略，请执行 docker update --restart=unless-stopped $c"
  return "$rc"
}

stop_control_plane() {
  local mode="$1" bg_active="$2"
  if [ "$mode" = "systemd" ]; then
    systemctl stop "$SYSTEMD_UNIT"
  elif [ -n "$bg_active" ]; then
    stop_bluegreen "${SERVICE_NAME}-${bg_active}"
  else
    compose_cmd stop "$SERVICE_NAME" 2>/dev/null || docker stop "$SERVICE_NAME" 2>/dev/null
  fi
}

start_control_plane() {
  local mode="$1" bg_active="$2" use_no_deps="${3:-0}"
  if [ "$mode" = "systemd" ]; then
    systemctl start "$SYSTEMD_UNIT"
  elif [ -n "$bg_active" ]; then
    if [ -x "${INSTALL_DIR}/deploy/bluegreen/bg-deploy.sh" ]; then
      # 锁已经在手里，由它沿用
      VM2API_DEPLOY_LOCKED=1 bash "${INSTALL_DIR}/deploy/bluegreen/bg-deploy.sh" --restart
    else
      docker start "${SERVICE_NAME}-${bg_active}"
    fi
  else
    if [ "$use_no_deps" = 1 ]; then
      compose_cmd up -d --no-deps --force-recreate "$SERVICE_NAME"
    else
      compose_cmd up -d --force-recreate "$SERVICE_NAME"
    fi
  fi
}

restore_gemini_postgres_env() {
  local backup_dir="${1:-}"
  [ "$(uname -s 2>/dev/null || echo Linux)" = "Linux" ] || return 0
  command -v systemctl >/dev/null 2>&1 || return 0
  local changed=0
  if [ -n "$backup_dir" ] && [ -f "${backup_dir}/gemini-postgres.env.bak" ]; then
    cp -f "${backup_dir}/gemini-postgres.env.bak" "$GEMINI_PG_ENV_FILE"
    chown 0:0 "$GEMINI_PG_ENV_FILE" 2>/dev/null || true
    chmod 0600 "$GEMINI_PG_ENV_FILE" || true
    changed=1
    ok "已还原 ${GEMINI_PG_ENV_FILE}"
  elif [ -f "$GEMINI_PG_ENV_FILE" ] && [ ! -L "$GEMINI_PG_ENV_FILE" ]; then
    local first_line=""
    first_line="$(head -n1 "$GEMINI_PG_ENV_FILE" 2>/dev/null || true)"
    if [[ "$first_line" == "# Managed by vm2api"* ]]; then
      rm -f "$GEMINI_PG_ENV_FILE"
      changed=1
      ok "已清理托管的 ${GEMINI_PG_ENV_FILE}"
    fi
  fi
  if [ "$changed" = 1 ] && systemctl is-active --quiet vm2api-gemini.service 2>/dev/null; then
    systemctl restart vm2api-gemini.service 2>/dev/null || true
  fi
}

# Do not resolve away a link before checking it: a later checkout may repoint
# an intermediate directory even though the final resolved file is unchanged.
require_plain_rollback_path() {
  local remaining="$1" prefix="" component
  case "$remaining" in /*) ;; *) remaining="$PWD/$remaining" ;; esac
  while [ -n "$remaining" ]; do
    component="${remaining%%/*}"
    if [ "$remaining" = "$component" ]; then remaining=""; else remaining="${remaining#*/}"; fi
    [ -n "$component" ] || continue
    prefix="$prefix/$component"
    if [ -L "$prefix" ]; then
      err "回滚路径经过软链，无法安全自动恢复: ${prefix}"
      return 1
    fi
  done
}

select_rollback_backup() {
  local -a candidates=("$BACKUP_ROOT"/pre-pg-migration-*)
  local i candidate
  for ((i=${#candidates[@]}-1; i>=0; i--)); do
    candidate="${candidates[i]}"
    [ -d "$candidate" ] || continue
    # Never fall back to an older attempt: it may describe a different database.
    if [ -L "$candidate" ] || [ -e "$candidate/snapshot-incomplete" ] ||
       [ ! -f "$candidate/kin.db" ] || [ ! -f "$candidate/pre-migrate-meta.env" ] ||
       { [ ! -f "$candidate/.env.bak" ] && [ ! -f "$candidate/.env.absent" ]; }; then
      err "最近一次迁移备份不完整，未回滚；请检查 ${candidate}"
      return 1
    fi
    printf '%s\n' "$candidate"
    return 0
  done
  err "没有可核实的迁移备份，控制面和配置保持不变"
  return 1
}

verify_rollback_sqlite() {
  local saved="$1" actual recorded identity suffix input
  require_plain_rollback_path "$ENV_FILE" || return 1
  if [ -e "$saved/snapshot-incomplete" ] || [ -d "$saved/pre-catchup" ] ||
     [ ! -f "$saved/pre-migrate-meta.env" ] ||
     { [ ! -f "$saved/.env.bak" ] && [ ! -f "$saved/.env.absent" ]; }; then
    err "备份未完成或执行过离线 schema 追平，无法安全自动回退；请人工核实 ${saved}"
    return 1
  fi
  if [ -e "$saved/sqlite-source-path" ] || [ -e "$saved/sqlite-source-id" ]; then
    recorded="$(cat "$saved/sqlite-source-path")" || return 1
    actual="${SQLITE_PATH:-$recorded}"
    identity="$(cat "$saved/sqlite-source-id")" || return 1
    [ -n "$recorded" ] && [ -n "$identity" ] || return 1
    if [ -f "$saved/sqlite-source-input-path" ]; then
      input="$(cat "$saved/sqlite-source-input-path")" || return 1
      require_plain_rollback_path "$input" || return 1
      [ "$(realpath -e -- "$input")" = "$recorded" ] || return 1
    fi
  else
    [ -n "$SQLITE_PATH" ] || {
      err "旧备份未记录原 SQLite 路径；请核实服务挂载并显式传入 --sqlite PATH"; return 1;
    }
    actual="$SQLITE_PATH"
    recorded=""
    identity=""
  fi
  require_plain_rollback_path "$actual" || return 1
  [ -f "$actual" ] && [ ! -L "$actual" ] && [ -s "$actual" ] || {
    err "原 SQLite 不存在、为空或为软链，未切库: ${actual}"; return 1;
  }
  actual="$(realpath -e -- "$actual")" || return 1
  if [ -n "$recorded" ] && { [ "$recorded" != "$actual" ] || [ "$identity" != "$(stat -Lc '%d:%i' -- "$actual")" ]; }; then
    err "原 SQLite 路径或文件身份已改变，未切库"; return 1
  fi
  cmp -s -n 16 -- "$actual" <(printf 'SQLite format 3\000') || {
    err "原数据库不是有效的 SQLite 文件，未切库"; return 1;
  }
  # SHM is a rebuildable index; DB and WAL contain the durable data. A 0-byte WAL holds no frames,
  # and a read-only open of the database leaves one behind, so it counts as no WAL.
  for suffix in '' -wal; do
    if [ -n "$suffix" ] &&
      [ ! -L "$actual$suffix" ] && { [ -f "$actual$suffix" ] || [ ! -e "$actual$suffix" ]; } && [ ! -s "$actual$suffix" ] &&
      [ ! -L "$saved/kin.db$suffix" ] && { [ -f "$saved/kin.db$suffix" ] || [ ! -e "$saved/kin.db$suffix" ]; } && [ ! -s "$saved/kin.db$suffix" ]; then
      continue
    fi
    if [ -e "$actual$suffix" ] || [ -L "$actual$suffix" ] || [ -e "$saved/kin.db$suffix" ] || [ -L "$saved/kin.db$suffix" ]; then
      [ -f "$actual$suffix" ] && [ ! -L "$actual$suffix" ] &&
        [ -f "$saved/kin.db$suffix" ] && [ ! -L "$saved/kin.db$suffix" ] &&
        cmp -s -- "$actual$suffix" "$saved/kin.db$suffix" || {
          err "原 SQLite 或 WAL 与备份不一致，未切库；请检查 ${saved}"; return 1;
        }
    fi
  done
  ROLLBACK_SQLITE="$actual"
}

rollback_staged_checkout_safe() (
  local current="$1" prev="$2" paths
  paths="$(mktemp)" || return 1
  trap 'rm -f -- "$paths"' EXIT
  git -C "$INSTALL_DIR" diff --cached --no-renames --name-only -z "$current" -- >"$paths" || return 1
  [ ! -s "$paths" ] || xargs -0 git -C "$INSTALL_DIR" --literal-pathspecs diff --quiet "$current" "$prev" -- <"$paths" 9>&- || {
    err "检出原提交会覆盖或消耗已暂存的修改，未回滚"; return 1;
  }
)

rollback_git_checkout() {
  local backup_dir="$1" action="$2" prev current path root
  prev="$(env_get PREV_GIT_SHA "$backup_dir/pre-migrate-meta.env")"
  [ -n "$prev" ] || return 0
  [ -e "$INSTALL_DIR/.git" ] && command -v git >/dev/null || return 1
  current="$(git -C "$INSTALL_DIR" rev-parse --verify HEAD)" || return 1
  prev="$(git -C "$INSTALL_DIR" rev-parse --verify --end-of-options "${prev}^{commit}")" || return 1
  root="$(git -C "$INSTALL_DIR" rev-parse --show-toplevel)" || return 1
  # Restoring metadata must not silently discard subsequent operator edits.
  for path in VERSION docker-compose.yml; do
    if [ -f "$backup_dir/$path.bak" ] && ! cmp -s -- "$backup_dir/$path.bak" "$INSTALL_DIR/$path"; then
      git -C "$INSTALL_DIR" diff --quiet HEAD -- "$path" &&
        git -C "$INSTALL_DIR" diff --cached --quiet HEAD -- "$path" || {
        err "${path} 有本地修改，未回滚"; return 1;
      }
    fi
  done
  [ "$current" != "$prev" ] || return 0
  # A checkout can silently consume staged changes that match the old commit.
  rollback_staged_checkout_safe "$current" "$prev" || return 1
  git -C "$INSTALL_DIR" diff --quiet "$current" "$prev" -- .env .env.postgres || {
    err "检出原提交会修改环境配置，未回滚"; return 1;
  }
  for path in "$ENV_FILE" "$ROLLBACK_SQLITE" "$ROLLBACK_SQLITE-wal" "$ROLLBACK_SQLITE-shm"; do
    path="$(realpath -m -- "$path")" || return 1
    case "$path" in
      "$root"/*)
        git -C "$root" --literal-pathspecs diff --quiet "$current" "$prev" -- "${path#"$root"/}" || {
          err "检出原提交会修改数据库或环境配置，未回滚: ${path}"; return 1;
        }
        # An ignored database will not appear in git diff. Reject any target
        # commit that replaces one of its parent directories with a file/link.
        path="${path%/*}"
        while [[ "$path" == "$root"/* ]]; do
          local entry
          entry="$(git -C "$root" --literal-pathspecs ls-tree "$prev" -- "${path#"$root"/}")" || return 1
          case "$entry" in
            ''|040000*) ;;
            *) err "检出原提交会替换数据库或环境文件的父目录: ${path}"; return 1 ;;
          esac
          path="${path%/*}"
        done ;;
    esac
  done
  git -C "$INSTALL_DIR" read-tree --dry-run -m -u "$current" "$prev" || return 1
  if [ "$action" = apply ]; then
    git -C "$INSTALL_DIR" checkout --no-overwrite-ignore --detach "$prev" || return 1
  fi
}

restore_rollback_metadata() {
  local backup_dir="$1"
  # The caller checks out the old commit first; restore saved files afterwards.
  if [ -f "${backup_dir}/VERSION.bak" ]; then
    cp -f "${backup_dir}/VERSION.bak" "${INSTALL_DIR}/VERSION" || return 1
  fi
  if [ -f "${backup_dir}/docker-compose.yml.bak" ]; then
    cp -f "${backup_dir}/docker-compose.yml.bak" "${INSTALL_DIR}/docker-compose.yml" || return 1
  fi
  # Guard against restarting a PG-only image with VM2API_DB_DRIVER=sqlite
  local cur_tag=""
  cur_tag="$(env_get VM2API_IMAGE_TAG)"
  if [ -n "$cur_tag" ] && semver_ge "$cur_tag" "$PG_ONLY_MIN_VERSION"; then
    local safe_tag=""
    safe_tag="$(sqlite_last_image_tag_for_arch "$SQLITE_LAST_TAG")"
    env_set VM2API_IMAGE_TAG "$safe_tag" || return 1
    warn "回滚目标镜像 ${cur_tag} >= v${PG_ONLY_MIN_VERSION}（不支持 SQLite），已自动切回最终 SQLite 兼容版镜像 ${safe_tag}"
  fi
}

restore_rollback_configuration() {
  local backup_dir="$1" mode="$2" restore_gemini="${3:-1}"
  if [ -f "$backup_dir/.env.bak" ]; then
    cp -f "$backup_dir/.env.bak" "$ENV_FILE" || return 1
    chmod 600 "$ENV_FILE" || return 1
  elif [ -f "$backup_dir/.env.absent" ]; then
    rm -f "$ENV_FILE" || return 1
  else
    err "原环境配置备份缺失，未恢复配置"; return 1
  fi
  env_set VM2API_DB_DRIVER sqlite || return 1
  restore_rollback_metadata "$backup_dir" || return 1
  if [ "$mode" = systemd ]; then
    rm -f "$SYSTEMD_DROPIN_FILE" "$SYSTEMD_PG_ENV_FILE" || return 1
    systemctl daemon-reload || return 1
  fi
  if [ "$restore_gemini" = 1 ]; then
    restore_gemini_postgres_env "$backup_dir"
  fi
}

show_status() {
  local mode port driver bg_active sqlite_file
  mode="$(detect_mode)"
  bg_active="$(detect_bluegreen_active)"
  port="$(resolve_control_plane_port "$mode")"
  driver="$(effective_env_get VM2API_DB_DRIVER "$mode")"
  sqlite_file="$(resolve_sqlite_path "$mode")"
  echo "安装目录:   ${INSTALL_DIR}"
  echo "部署模式:   ${mode}${bg_active:+ (bluegreen:${bg_active})}"
  echo "DB 驱动:    ${driver:-auto}"
  echo "SQLite 文件: ${sqlite_file} ($([ -f "$sqlite_file" ] && ls -lh "$sqlite_file" | awk '{print $5}' || echo '不存在'))"
  echo "宿主依赖:   psql=$(command -v psql >/dev/null 2>&1 && echo ok || echo missing) pg_dump=$(command -v pg_dump >/dev/null 2>&1 && echo ok || echo missing) docker=$(command -v docker >/dev/null 2>&1 && echo ok || echo missing) node=$(command -v node >/dev/null 2>&1 && node -v || echo missing)"
  local status_sync status_pool
  status_sync="$(resolve_host_pg_module pg-sync-db.mjs)"
  status_pool="$(resolve_host_pg_module pg-pool.mjs)"
  if [ -f "$status_sync" ]; then
    if grep -q 'PG_SYNC_PROTOCOL_ERROR' "$status_sync" 2>/dev/null; then
      echo "PG 同步桥:  safe (已含 #1905 RPC 关联与虚假唤醒修复)"
    else
      echo "PG 同步桥:  UNSAFE (缺少 #1905 修复，请立即升级控制面至 >= v1.4.227)"
    fi
  elif [ -f "$status_pool" ]; then
    echo "PG 驱动:    native-async (纯异步 PG18 运行时)"
  fi
  if [ -f "$SYSTEMD_DROPIN_FILE" ]; then
    echo "Systemd PG: ${SYSTEMD_DROPIN_FILE} (已启用${SYSTEMD_PG_ENV_FILE:+, env=${SYSTEMD_PG_ENV_FILE}})"
  fi
  if command -v docker >/dev/null 2>&1; then
    docker ps -a --filter "name=vm2api" --format "容器:       {{.Names}}  {{.Status}}  {{.Ports}}" 2>/dev/null || true
  fi
  if curl -fsS --noproxy '*' "http://127.0.0.1:${port}/health" >/dev/null 2>&1; then
    echo "控制面探活: ok (http://127.0.0.1:${port}/health)"
  else
    echo "控制面探活: down (http://127.0.0.1:${port}/health)"
  fi
}

stop_for_rollback() {
  stop_control_plane "$mode" "$bg_active" || {
    err "${STOP_FAILURE:-无法停止控制面，配置保持不变；请用 --status 确认服务是否在运行}"; return 1;
  }
}

# 停好之后失败时写明怎么恢复服务。stopped：配置没改，启动原来的；switched：配置已切好，按新配置启动
start_command() { # start_command <stopped|switched>
  local dir
  dir="$(printf '%q' "$INSTALL_DIR")"
  if [ "$mode" = systemd ]; then
    echo "systemctl start $SYSTEMD_UNIT"
  elif [ -n "$bg_active" ]; then
    if [ "$1" = stopped ]; then echo "docker start ${SERVICE_NAME}-${bg_active}"; else echo "bash $dir/deploy/bluegreen/bg-deploy.sh --restart"; fi
  elif [ "$1" = stopped ]; then
    echo "cd $dir && docker compose start $SERVICE_NAME"
  else
    echo "cd $dir && docker compose up -d --no-deps --force-recreate $SERVICE_NAME"
  fi
}

# 从停好到重新启动。被打断时选做完，不退回：SQLite 已核对与备份一致，配置照备份重放；
# 而切换前的配置没有另存，切到一半没有东西可退。
switch_to_sqlite() {
  local rc=0
  logged switch_configuration || return 1
  # Rollback to SQLite must NEVER depend on PG/Redis containers.
  # 输出不进日志：compose 读不懂 .env 时会把那一行原样打印出来，里面可能是密钥
  ( start_control_plane "$mode" "$bg_active" 1 ) || rc=$?
  [ "$rc" = 0 ] || say err "启动控制面失败（退出码 ${rc}），服务可能停着。配置已切到 SQLite。启动命令的报错只打印在终端；排除原因后执行: $(start_command switched)"
  return "$rc"
}

switch_configuration() {
  local script head
  [ -n "$bg_active" ] || stop_for_rollback || return 1
  # Recheck after stopping: another writer may have changed the source since preflight.
  if ! verify_rollback_sqlite "$latest_backup_dir" ||
     ! rollback_git_checkout "$latest_backup_dir" apply; then
    err "回滚检查失败，配置保持不变，控制面已停止。要恢复原来的服务，执行: $(start_command stopped)"
    return 1
  fi
  restore_rollback_configuration "$latest_backup_dir" "$mode" || {
    script="$(printf '%q' "${INSTALL_DIR}/deploy/replace-db-to-pg.sh")"
    err "恢复配置失败，控制面已停止，配置可能只切了一半。排除上面的原因后重新执行回滚: bash $script --dir $(printf '%q' "$INSTALL_DIR")${SQLITE_PATH:+ --sqlite $(printf '%q' "$SQLITE_PATH")} --rollback"
    head="$(git -C "$INSTALL_DIR" rev-parse HEAD 2>/dev/null)" || head=""
    [ "$head" = "$head_before" ] ||
      err "源码已检出到旧提交，先取回本脚本: git -C $(printf '%q' "$INSTALL_DIR") show ${head_before}:deploy/replace-db-to-pg.sh > /tmp/replace-db-to-pg.sh，再用它执行上面的命令"
    return 1
  }
}

do_rollback() {
  local mode latest_backup_dir port bg_active head_before
  BACKUP_ROOT="$(resolve_host_data_dir)/backups"
  lock_install || return 1
  mode="$(detect_mode)"
  bg_active="$(detect_bluegreen_active)"
  [ "$mode" != systemd ] || bg_active=""
  latest_backup_dir="$(select_rollback_backup)" || return 1
  verify_rollback_sqlite "$latest_backup_dir" || return 1
  rollback_git_checkout "$latest_backup_dir" verify || return 1
  [ -z "$bg_active" ] || require_other_color_stopped "$bg_active" || return 1
  head_before="$(git -C "$INSTALL_DIR" rev-parse HEAD 2>/dev/null)" || head_before=""
  open_rollback_log
  say info "开始回滚到 SQLite（模式=${mode}${bg_active:+/bluegreen:${bg_active}}，保留 PostgreSQL 数据以便排障）..."

  # 蓝绿等容器退出期间按 Ctrl-C 还能取消，所以这一步在外面
  [ -z "$bg_active" ] || stop_for_rollback || { note "${STOP_FAILURE:-}"; return 1; }
  uninterrupted switch_to_sqlite

  port="$(resolve_control_plane_port "$mode")"
  for _ in $(seq 1 30); do
    if curl -fsS --noproxy '*' "http://127.0.0.1:${port}/health" >/dev/null 2>&1; then
      say ok "回滚完成，控制面已切回 SQLite 并通过健康检查！(http://127.0.0.1:${port}/health)"
      exit 0
    fi
    sleep 2
  done
  say err "配置已切到 SQLite，控制面已启动，但探活超时 (http://127.0.0.1:${port}/health)，请检查控制面日志"
  exit 1
}

if [ "$DO_STATUS" = 1 ]; then
  show_status
  exit 0
fi

if [ "$DO_ROLLBACK" = 1 ]; then
  do_rollback
  exit 0
fi

install="curl -sSL https://raw.githubusercontent.com/${GITHUB_REPO}/main/deploy/install.sh | sudo bash -s --"
err "本版不含 Node，不能直接迁移 SQLite（控制面没有停止，数据库和镜像标签没有改动）。请分两步："
# A systemd install runs from a checkout and has no compose file for the installer to upgrade.
if [ "$(detect_mode)" = systemd ]; then
  info "  1) 把代码切到 v2.0.251，按该版本的 docs/POSTGRES_MIGRATION.md 完成迁移"
else
  info "  1) $install upgrade --migrate-pg --version v2.0.251"
fi
info "  2) 迁移完成后: $install upgrade"
exit 1
