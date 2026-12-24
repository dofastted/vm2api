#!/usr/bin/env bash
#
# vm2api 生产级数据库替换 / 切换脚本（SQLite → PostgreSQL + 可选 Redis 缓存）
#
# 安全保证：
#   1. 绝不碰运行中的 kin-* 槽容器、vms/ 槽目录或设备授权文件；只操作控制面与数据库。
#   2. 停服前完成全部依赖检查/补装、端口冲突检测、目标库连通性探针、迁移镜像/Node依赖校验，
#      任何前置条件不满足都在零停机状态下中止。
#   3. 切换前自动执行 SQLite WAL checkpoint 并留存完整备份（含 .env / systemd 配置），永不删除原 kin.db。
#   4. 迁移过程全表流式写入 + 行数/金额/Token 精确校验（--verify）+ 仪表盘聚合预热（--rollup）。
#   5. 失败时仅在原 SQLite 与完整备份核对通过后自动回滚；--rollback 使用相同保护。
#
# 支持模式：
#   - Docker Compose 部署（默认，内置本地 postgres:18-alpine + redis:8-alpine 或对接外部云 PG/Redis）
#   - 蓝绿 Docker 部署（自动识别 bluegreen/active）
#   - 宿主机 systemd 部署（如 /opt/vm2api + vm2api.service，写入 drop-in 20-postgres.conf；
#     自动校验/补装 Node 依赖 pg/ioredis，并支持本地 Docker PG 或宿主机原生 postgresql/redis-server）
#
# 用法：
#   sudo bash deploy/replace-db-to-pg.sh [选项]
#   sudo bash deploy/replace-db-to-pg.sh --check-deps
#   sudo bash deploy/replace-db-to-pg.sh --dry-run
#   sudo bash deploy/replace-db-to-pg.sh --database-url postgresql://user:pass@host:5432/vm2api?sslmode=require
#   sudo bash deploy/replace-db-to-pg.sh --rollback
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
PG_RUNTIME="auto"         # auto | docker | native
SERVICE_NAME="vm2api"
SYSTEMD_UNIT="${VM2API_SYSTEMD_UNIT:-vm2api.service}"
SQLITE_PATH=""
DATABASE_URL_ARG=""
REDIS_URL_ARG=""
PG_HOST="127.0.0.1"
PG_PORT=""
PG_PORT_EXPLICIT=0
PG_USER=""
PG_DB=""
PG_PASSWORD=""
REDIS_HOST="127.0.0.1"
REDIS_PORT=""
REDIS_PORT_EXPLICIT=0
REDIS_PASSWORD=""
LOCAL_DATA=0
PG_DATA_DIR_ARG=""
REDIS_DATA_DIR_ARG=""
EXTERNAL_PG=0
NO_REDIS=0
AUTO_INSTALL_DEPS=1
USE_PGDG_PG18="${VM2API_PGDG_PG18:-0}"
AUTO_CATCHUP=1
SQLITE_LAST_TAG="${VM2API_SQLITE_LAST_TAG:-v1.5.160}"
PG_ONLY_MIN_VERSION="${VM2API_PG_ONLY_MIN_VERSION:-2.0.0}"
TARGET_IMAGE_TAG_ARG=""
NEED_SQLITE_CATCHUP=0
GEMINI_PG_ENV_FILE="${VM2API_GEMINI_PG_ENV_FILE:-/etc/vm2api/gemini-postgres.env}"
GEMINI_PG_SCHEMA="${VM2API_GEMINI_PG_SCHEMA:-craggemini}"
GEMINI_PG_USER="${VM2API_GEMINI_PG_USER:-craggemini_runtime}"
GEMINI_PG_PASSWORD="${VM2API_GEMINI_PG_PASSWORD:-}"
GEMINI_PG_SYNCED=0
CHECK_DEPS_ONLY=0
PREFLIGHT_ONLY=0
AUTO_PULL=0
TRUNCATE_TARGET=0
SKIP_DEBUG=0
SKIP_DISK_CHECK=0
DRY_RUN=0
ASSUME_YES=0
DO_ROLLBACK=0
DO_STATUS=0

usage() {
  cat <<EOF
用法: $(basename "$0") [选项]

作用:
  将现有 vm2api 数据库从 SQLite 平滑替换为 PostgreSQL（并启用 L1 + 可选 Redis L2 缓存）。
  停服前自动补齐缺失的 PG/Node/客户端依赖并验证目标库连通性；不中断任何运行中的 kin-* 槽位容器。

模式选项:
  --dir PATH                 vm2api 安装目录（默认: ${INSTALL_DIR}）
  --mode auto|docker|systemd 部署方式（默认: auto 自动识别）
  --pg-runtime auto|docker|native 本地 PG/Redis 运行方式（默认: auto；无 Docker 的 systemd 宿主自动选 native）
  --sqlite PATH              源 SQLite 路径（默认: <dir>/data/kin.db）

数据库/缓存目标:
  --database-url URL         使用外部/云端 PostgreSQL 连接串（自动跳过本地 PG）
  --redis-url URL            使用外部/云端 Redis 连接串（自动跳过本地 Redis）
  --pg-port PORT             本地 PostgreSQL 监听端口（仅 127.0.0.1，默认: 5432，冲突自动顺延）
  --redis-port PORT          本地 Redis 监听端口（仅 127.0.0.1，默认: 6379，冲突自动顺延）
  --local-data               使用宿主机目录挂载 PG/Redis 数据（启用 docker-compose.local.yml）
  --pg-data-dir PATH         指定本地 PG 数据目录（隐含 --local-data）
  --redis-data-dir PATH      指定本地 Redis 数据目录（隐含 --local-data）
  --no-redis                 不启用 Redis L2，仅启用 L1 + PG LISTEN/NOTIFY 缓存
  --pgdg-pg18                原生 apt 模式添加 PGDG 官方源安装 postgresql-18（或设 VM2API_PGDG_PG18=1）

依赖与迁移控制:
  --install-deps             自动安装缺失的宿主/PG/Node 依赖（默认开启）
  --no-install-deps          禁用自动安装依赖，缺失时仅报错提示
  --check-deps               仅检查依赖与环境就绪情况，不修改配置、不停止服务
  --preflight                零停机 SQLite 完整性/表结构/约束隐患预扫与目标库权限检测
  --auto-catchup             检测到旧版 SQLite (<084) 时，停服备份后自动用 SQLITE_LAST_TAG 离线追平（默认开启）
  --no-auto-catchup          禁用旧版 SQLite 自动离线追平，低于 084 时直接中止
  --sqlite-last-tag TAG      指定离线追平与回滚使用的最终 SQLite 兼容版 tag（默认: ${SQLITE_LAST_TAG}）
  --target-image-tag TAG     迁移校验通过后再切换 .env 的 VM2API_IMAGE_TAG（由 install.sh Migrate-Before-Boot 传入）
  --auto-pull                Docker 模式下若镜像版本过旧缺少迁移脚本，自动执行 compose pull
  --truncate                 导入前清空目标 PostgreSQL 表（用于干净重跑）
  --skip-debug               跳过超大 request_log_debug 调试正文表
  --skip-disk-check          跳过剩余磁盘空间检查
  --dry-run                  仅执行全量预检并打印切换计划，不停止服务、不写数据
  --yes, -y                  非交互模式，自动确认
  --status                   查看当前数据库引擎、容器与迁移状态
  --rollback                 核实最新迁移备份与原库后，回滚 SQLite 配置并重启控制面
  -h, --help                 显示本帮助
EOF
}

while [ $# -gt 0 ]; do
  case "$1" in
    --dir) INSTALL_DIR="$2"; shift 2 ;;
    --mode) DEPLOY_MODE="$2"; shift 2 ;;
    --pg-runtime) PG_RUNTIME="$2"; shift 2 ;;
    --sqlite) SQLITE_PATH="$2"; shift 2 ;;
    --database-url) DATABASE_URL_ARG="$2"; EXTERNAL_PG=1; shift 2 ;;
    --redis-url) REDIS_URL_ARG="$2"; shift 2 ;;
    --pg-port) PG_PORT="$2"; PG_PORT_EXPLICIT=1; shift 2 ;;
    --redis-port) REDIS_PORT="$2"; REDIS_PORT_EXPLICIT=1; shift 2 ;;
    --local-data) LOCAL_DATA=1; shift ;;
    --pg-data-dir) PG_DATA_DIR_ARG="$2"; LOCAL_DATA=1; shift 2 ;;
    --redis-data-dir) REDIS_DATA_DIR_ARG="$2"; LOCAL_DATA=1; shift 2 ;;
    --no-redis) NO_REDIS=1; shift ;;
    --pgdg-pg18) USE_PGDG_PG18=1; shift ;;
    --install-deps) AUTO_INSTALL_DEPS=1; shift ;;
    --no-install-deps) AUTO_INSTALL_DEPS=0; shift ;;
    --check-deps) CHECK_DEPS_ONLY=1; shift ;;
    --preflight) PREFLIGHT_ONLY=1; shift ;;
    --auto-catchup) AUTO_CATCHUP=1; shift ;;
    --no-auto-catchup) AUTO_CATCHUP=0; shift ;;
    --sqlite-last-tag) SQLITE_LAST_TAG="$2"; shift 2 ;;
    --target-image-tag) TARGET_IMAGE_TAG_ARG="$2"; shift 2 ;;
    --auto-pull) AUTO_PULL=1; shift ;;
    --truncate) TRUNCATE_TARGET=1; shift ;;
    --skip-debug) SKIP_DEBUG=1; shift ;;
    --skip-disk-check) SKIP_DISK_CHECK=1; shift ;;
    --dry-run) DRY_RUN=1; shift ;;
    --yes|-y) ASSUME_YES=1; shift ;;
    --rollback) DO_ROLLBACK=1; shift ;;
    --status) DO_STATUS=1; shift ;;
    -h|--help) usage; exit 0 ;;
    *) err "未知参数: $1"; usage; exit 1 ;;
  esac
done

case "$DEPLOY_MODE" in
  auto|docker|systemd) ;;
  *) err "无效 --mode: ${DEPLOY_MODE}（仅支持 auto | docker | systemd）"; exit 1 ;;
esac

case "$PG_RUNTIME" in
  auto|docker|native) ;;
  *) err "无效 --pg-runtime: ${PG_RUNTIME}（仅支持 auto | docker | native）"; exit 1 ;;
esac

ENV_FILE="${INSTALL_DIR}/.env"
SYSTEMD_PG_ENV_FILE="${INSTALL_DIR}/.env.postgres"
SYSTEMD_DROPIN_DIR="${VM2API_SYSTEMD_DROPIN_DIR:-/etc/systemd/system/${SYSTEMD_UNIT}.d}"
SYSTEMD_DROPIN_FILE="${SYSTEMD_DROPIN_DIR}/20-postgres.conf"
SCRIPT_DIR=""
if [ -n "${BASH_SOURCE[0]:-}" ] && [ -f "${BASH_SOURCE[0]}" ]; then
  SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
fi

detect_host_arch() {
  case "$(uname -m 2>/dev/null || echo amd64)" in
    aarch64|arm64) echo "arm64" ;;
    *) echo "amd64" ;;
  esac
}

url_encode() {
  local raw="$1"
  if command -v python3 >/dev/null 2>&1; then
    python3 -c 'import sys, urllib.parse; print(urllib.parse.quote(sys.argv[1], safe=""), end="")' "$raw"
  elif command -v node >/dev/null 2>&1; then
    node -e 'process.stdout.write(encodeURIComponent(process.argv[1]))' "$raw"
  else
    printf '%s' "$raw"
  fi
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

gen_secret() {
  if command -v openssl >/dev/null 2>&1; then
    openssl rand -hex 24
  elif command -v python3 >/dev/null 2>&1; then
    python3 -c 'import secrets; print(secrets.token_hex(24))'
  else
    head -c 24 /dev/urandom | od -An -tx1 | tr -d ' \n'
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

# /health is answered by kin-gateway itself; with KIN_CONTROL_PLANE=node the panel routes go to
# the hosted Node child, which may still be binding its port (502 node_control_plane_unreachable,
# or 503 while it starts). Any other status, 401 included, means the panel is serving (#4513).
wait_panel_ready() {
  local port="$1" tries="${2:-45}" code=""
  for _ in $(seq 1 "$tries"); do
    code="$(curl -sS --noproxy '*' -m 3 -o /dev/null -w '%{http_code}' "http://127.0.0.1:${port}/api/panel/version" 2>/dev/null || true)"
    case "$code" in
      '' | 000 | 502 | 503) ;;
      *) return 0 ;;
    esac
    sleep 2
  done
  err "面板就绪超时 (http://127.0.0.1:${port}/api/panel/version，最后状态 ${code:-000})"
  return 1
}

resolve_api_key() {
  local mode="${1:-}" key=""
  if [ "$mode" = "systemd" ]; then
    # Prefer live systemd unit/drop-in keys before falling back to a possibly stale .env file.
    key="$(systemd_env_get VM2API_API_KEY)"
    if [ -z "$key" ]; then
      key="$(systemd_env_get KIN_API_KEY)"
    fi
    if [ -z "$key" ]; then
      key="$(env_get VM2API_API_KEY "$SYSTEMD_PG_ENV_FILE")"
    fi
    if [ -z "$key" ]; then
      key="$(env_get KIN_API_KEY "$SYSTEMD_PG_ENV_FILE")"
    fi
  fi
  if [ -z "$key" ]; then
    key="$(env_get VM2API_API_KEY "$ENV_FILE")"
  fi
  if [ -z "$key" ]; then
    key="$(env_get KIN_API_KEY "$ENV_FILE")"
  fi
  printf '%s' "$key"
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

ensure_compose_file_includes() {
  local extra="$1" cur
  [ -f "${INSTALL_DIR}/${extra}" ] || return 0
  cur="$(env_get COMPOSE_FILE)"
  if [ -z "$cur" ]; then
    env_set COMPOSE_FILE "docker-compose.yml:${extra}"
  elif ! printf ':%s:' "$cur" | grep -Fq ":${extra}:"; then
    env_set COMPOSE_FILE "${cur}:${extra}"
  fi
}

has_docker_compose() {
  command -v docker >/dev/null 2>&1 && { docker compose version >/dev/null 2>&1 || command -v docker-compose >/dev/null 2>&1; }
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

migrator_compose_cmd() {
  if [ -n "$TARGET_IMAGE_TAG_ARG" ]; then
    VM2API_IMAGE_TAG="$TARGET_IMAGE_TAG_ARG" compose_cmd "$@"
  else
    compose_cmd "$@"
  fi
}

compose_has_service() {
  local svc="$1"
  [ -f "${INSTALL_DIR}/docker-compose.yml" ] && grep -qE "^[[:space:]]+${svc}:" "${INSTALL_DIR}/docker-compose.yml"
}

detect_pkg_mgr() {
  if command -v apt-get >/dev/null 2>&1; then
    echo "apt"
  elif command -v dnf >/dev/null 2>&1; then
    echo "dnf"
  elif command -v yum >/dev/null 2>&1; then
    echo "yum"
  elif command -v apk >/dev/null 2>&1; then
    echo "apk"
  else
    echo ""
  fi
}

APT_UPDATED=0
install_os_pkgs() {
  local mgr
  mgr="$(detect_pkg_mgr)"
  if [ $# -eq 0 ]; then
    return 0
  fi
  if [ "$AUTO_INSTALL_DEPS" != 1 ]; then
    err "缺少系统依赖软件包: $*（已启用 --no-install-deps，请手动安装后重试）"
    return 1
  fi
  if [ "$(id -u)" -ne 0 ]; then
    err "需要 root 权限自动安装缺失依赖: $*（请使用 sudo 运行或手动安装）"
    return 1
  fi
  case "$mgr" in
    apt)
      if [ "$APT_UPDATED" = 0 ]; then
        DEBIAN_FRONTEND=noninteractive apt-get update -qq
        APT_UPDATED=1
      fi
      info "安装缺失系统依赖 (apt): $*"
      DEBIAN_FRONTEND=noninteractive apt-get install -y --no-install-recommends "$@"
      ;;
    dnf)
      info "安装缺失系统依赖 (dnf): $*"
      dnf install -y "$@"
      ;;
    yum)
      info "安装缺失系统依赖 (yum): $*"
      yum install -y "$@"
      ;;
    apk)
      info "安装缺失系统依赖 (apk): $*"
      apk add --no-cache "$@"
      ;;
    *)
      err "无法识别包管理器，请手动安装缺失依赖: $*"
      return 1
      ;;
  esac
}

install_os_pkg_best_effort() {
  local pkg="$1" mgr
  [ "$AUTO_INSTALL_DEPS" = 1 ] || return 0
  [ "$(id -u)" -eq 0 ] || return 0
  mgr="$(detect_pkg_mgr)"
  case "$mgr" in
    apt)
      if [ "$APT_UPDATED" = 0 ]; then
        DEBIAN_FRONTEND=noninteractive apt-get update -qq || return 0
        APT_UPDATED=1
      fi
      DEBIAN_FRONTEND=noninteractive apt-get install -y --no-install-recommends "$pkg" >/dev/null 2>&1 || true
      ;;
    dnf) dnf install -y "$pkg" >/dev/null 2>&1 || true ;;
    yum) yum install -y "$pkg" >/dev/null 2>&1 || true ;;
    apk) apk add --no-cache "$pkg" >/dev/null 2>&1 || true ;;
  esac
}

ensure_docker_runtime() {
  local mgr
  mgr="$(detect_pkg_mgr)"
  if ! command -v docker >/dev/null 2>&1; then
    if [ "$AUTO_INSTALL_DEPS" != 1 ]; then
      err "未安装 Docker（请安装 Docker Engine + Compose 插件，或移除 --no-install-deps 自动安装）"
      return 1
    fi
    if [ "$(id -u)" -ne 0 ]; then
      err "需要 root 权限安装 Docker（请使用 sudo 运行）"
      return 1
    fi
    info "未检测到 Docker，正在自动安装 Docker Engine 与 Compose 插件..."
    case "$mgr" in
      apt)
        install_os_pkgs ca-certificates curl gnupg || return 1
        if ! (curl -fsSL https://get.docker.com | sh); then
          install_os_pkgs docker.io docker-compose-v2 || install_os_pkgs docker.io docker-compose || return 1
        fi
        ;;
      dnf|yum)
        install_os_pkgs ca-certificates curl || return 1
        if ! (curl -fsSL https://get.docker.com | sh); then
          install_os_pkgs docker docker-compose-plugin || return 1
        fi
        ;;
      apk)
        install_os_pkgs docker docker-cli-compose || return 1
        ;;
      *)
        err "请先手动安装 Docker Engine >= 20.10 与 docker compose"
        return 1
        ;;
    esac
  fi

  if ! docker compose version >/dev/null 2>&1 && ! command -v docker-compose >/dev/null 2>&1; then
    info "未检测到 Docker Compose 插件，尝试自动补装..."
    case "$mgr" in
      apt) install_os_pkgs docker-compose-plugin || install_os_pkgs docker-compose-v2 || install_os_pkgs docker-compose || return 1 ;;
      dnf|yum) install_os_pkgs docker-compose-plugin || install_os_pkgs docker-compose || return 1 ;;
      apk) install_os_pkgs docker-cli-compose || return 1 ;;
      *) err "缺少 Docker Compose（docker compose / docker-compose）"; return 1 ;;
    esac
  fi

  if ! docker info >/dev/null 2>&1; then
    if command -v systemctl >/dev/null 2>&1 && [ "$(id -u)" -eq 0 ]; then
      info "启动 Docker 服务..."
      systemctl enable --now docker >/dev/null 2>&1 || systemctl start docker >/dev/null 2>&1 || true
    fi
  fi
  if ! docker info >/dev/null 2>&1; then
    err "Docker 守护进程未运行或无权访问 /var/run/docker.sock"
    return 1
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

resolve_pg_runtime() {
  local mode="$1"
  if [ "$EXTERNAL_PG" = 1 ]; then
    echo "external"
    return
  fi
  if [ "$PG_RUNTIME" != "auto" ]; then
    echo "$PG_RUNTIME"
    return
  fi
  if [ "$mode" = "systemd" ] && ! command -v docker >/dev/null 2>&1; then
    echo "native"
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

is_local_port_in_use() {
  local port="$1"
  if command -v ss >/dev/null 2>&1; then
    ss -ltnH "sport = :${port}" 2>/dev/null | grep -q . && return 0
  fi
  if command -v python3 >/dev/null 2>&1; then
    python3 -c "import socket,sys
s=socket.socket(socket.AF_INET,socket.SOCK_STREAM)
s.settimeout(0.3)
rc=s.connect_ex(('127.0.0.1',int(sys.argv[1])))
s.close()
sys.exit(0 if rc==0 else 1)" "$port" 2>/dev/null && return 0
  fi
  return 1
}

container_owns_local_port() {
  local cname="$1" port="$2"
  command -v docker >/dev/null 2>&1 || return 1
  docker ps --filter "name=^/${cname}$" --format '{{.Ports}}' 2>/dev/null | grep -qE "127\.0\.0\.1:${port}->|:${port}->"
}

resolve_safe_local_port() {
  local label="$1" desired="$2" explicit="$3" own_container="$4" scan_start="$5" scan_end="$6" runtime="$7"
  if ! is_local_port_in_use "$desired"; then
    echo "$desired"
    return 0
  fi
  if [ "$runtime" = "docker" ] && container_owns_local_port "$own_container" "$desired"; then
    echo "$desired"
    return 0
  fi
  if [ "$runtime" = "native" ]; then
    # Native PostgreSQL/Redis services intentionally bind their own standard port.
    echo "$desired"
    return 0
  fi
  if [ "$explicit" = 1 ]; then
    err "${label} 指定端口 127.0.0.1:${desired} 已被本机其他服务占用，请换用空闲端口或释放该端口后重试"
    return 1
  fi
  local p
  for p in $(seq "$scan_start" "$scan_end"); do
    if ! is_local_port_in_use "$p"; then
      warn "${label} 默认端口 127.0.0.1:${desired} 已被本机其他服务占用，自动改用空闲端口 ${p}" >&2
      echo "$p"
      return 0
    fi
  done
  err "${label} 端口 ${desired} 及备用区间 ${scan_start}-${scan_end} 均被占用，请用 --pg-port / --redis-port 指定空闲端口"
  return 1
}

resolve_exact_container_id() {
  local svc="$1" fallback_name="$2" cid=""
  if compose_has_service "$svc" && has_docker_compose; then
    cid="$(compose_cmd ps -q "$svc" 2>/dev/null | head -n1 || true)"
  fi
  if [ -z "$cid" ]; then
    cid="$(docker ps -q --filter "name=^/${fallback_name}$" 2>/dev/null | head -n1 || true)"
  fi
  echo "$cid"
}

node_supports_sqlite() {
  command -v node >/dev/null 2>&1 && node -e "import('node:sqlite').then(()=>process.exit(0)).catch(()=>process.exit(1))" 2>/dev/null
}

host_has_pg_npm_deps() {
  command -v node >/dev/null 2>&1 && (
    cd "$INSTALL_DIR" 2>/dev/null \
      && node -e "Promise.all([import('pg'), import('ioredis')]).then(()=>process.exit(0)).catch(()=>process.exit(1))" 2>/dev/null
  )
}

# The legacy/ paths in this script serve installs that still run v2.0.253 or older code. Delete
# them together with the script once SQLite migration (SQLITE_MIGRATE_TAG) is unsupported.
resolve_host_migrator_script() {
  if [ -f "${INSTALL_DIR}/legacy/scripts/migrate-sqlite-to-pg.mjs" ]; then
    printf '%s\n' "${INSTALL_DIR}/legacy/scripts/migrate-sqlite-to-pg.mjs"
  else
    printf '%s\n' "${INSTALL_DIR}/scripts/migrate-sqlite-to-pg.mjs"
  fi
}

resolve_host_pg_module() {
  local rel="$1"
  if [ -f "${INSTALL_DIR}/legacy/node/src/lib/db/pg/${rel}" ]; then
    printf '%s\n' "${INSTALL_DIR}/legacy/node/src/lib/db/pg/${rel}"
  else
    printf '%s\n' "${INSTALL_DIR}/src/lib/db/pg/${rel}"
  fi
}

ensure_host_migrator_script() {
  local target
  target="$(resolve_host_migrator_script)"
  if [ ! -f "$target" ]; then
    if [ -n "$SCRIPT_DIR" ] && [ -f "${SCRIPT_DIR}/../legacy/scripts/migrate-sqlite-to-pg.mjs" ]; then
      target="${INSTALL_DIR}/legacy/scripts/migrate-sqlite-to-pg.mjs"
      mkdir -p "${INSTALL_DIR}/legacy/scripts"
      cp -f "${SCRIPT_DIR}/../legacy/scripts/migrate-sqlite-to-pg.mjs" "$target"
      ok "已同步迁移脚本至 ${target}"
    elif [ -n "$SCRIPT_DIR" ] && [ -f "${SCRIPT_DIR}/../scripts/migrate-sqlite-to-pg.mjs" ]; then
      mkdir -p "${INSTALL_DIR}/scripts"
      cp -f "${SCRIPT_DIR}/../scripts/migrate-sqlite-to-pg.mjs" "$target"
      ok "已同步迁移脚本至 ${target}"
    elif [ "$AUTO_INSTALL_DEPS" = 1 ] && command -v curl >/dev/null 2>&1; then
      local ref="main" ver=""
      if [ -f "${INSTALL_DIR}/VERSION" ]; then
        ver="$(tr -d '[:space:]' <"${INSTALL_DIR}/VERSION" 2>/dev/null || true)"
        [ -n "$ver" ] && ref="v${ver#v}"
      fi
      target="${INSTALL_DIR}/legacy/scripts/migrate-sqlite-to-pg.mjs"
      mkdir -p "${INSTALL_DIR}/legacy/scripts"
      info "缺少 ${target}，正在自动获取 legacy/scripts/migrate-sqlite-to-pg.mjs (${ref})..."
      if ! curl -fsSL --proto '=https' --proto-redir '=https' --connect-timeout 10 --max-time 60 \
        "https://raw.githubusercontent.com/${GITHUB_REPO}/${ref}/legacy/scripts/migrate-sqlite-to-pg.mjs" -o "${target}.new"; then
        rm -f "${target}.new"
        target="${INSTALL_DIR}/scripts/migrate-sqlite-to-pg.mjs"
        mkdir -p "${INSTALL_DIR}/scripts"
        if ! curl -fsSL --proto '=https' --proto-redir '=https' --connect-timeout 10 --max-time 60 \
          "https://raw.githubusercontent.com/${GITHUB_REPO}/${ref}/scripts/migrate-sqlite-to-pg.mjs" -o "${target}.new"; then
          rm -f "${target}.new"
          # Releases after the Node removal ship no migrator: fall back to the last tag that does.
          curl -fsSL --proto '=https' --proto-redir '=https' --connect-timeout 10 --max-time 60 \
            "https://raw.githubusercontent.com/${GITHUB_REPO}/v2.0.251/legacy/scripts/migrate-sqlite-to-pg.mjs" -o "${target}.new" || {
              rm -f "${target}.new"
              err "无法自动获取 ${target}，请手动同步最新 migrate-sqlite-to-pg.mjs 后重试（控制面尚未停止）"
              return 1
            }
        fi
      fi
      mv -f "${target}.new" "$target"
      ok "已自动补齐迁移脚本: ${target}"
    else
      err "缺少迁移脚本 ${target}（请先从 v2.0.251 同步 legacy/scripts/migrate-sqlite-to-pg.mjs 或移除 --no-install-deps 自动获取；控制面尚未停止）"
      return 1
    fi
  fi
  if ! node --check "$target" >/dev/null 2>&1; then
    err "迁移脚本语法检查失败: ${target}"
    return 1
  fi
}

verify_pg_sync_rpc_safety() {
  local sync_file pool_file
  sync_file="$(resolve_host_pg_module pg-sync-db.mjs)"
  pool_file="$(resolve_host_pg_module pg-pool.mjs)"
  if [ -f "$sync_file" ]; then
    if ! grep -q 'PG_SYNC_PROTOCOL_ERROR' "$sync_file" 2>/dev/null; then
      err "当前 ${INSTALL_DIR} 的 PostgreSQL 同步桥接层（${sync_file}）缺少 #1905 RPC 关联修复（>= v1.4.227），在 Atomics.wait 虚假唤醒或超时后会发生永久查询错位！"
      err "控制面尚未停止（零停机中止）。请先将控制面升级至 >= v1.4.227 再切换 PostgreSQL。"
      return 1
    fi
    return 0
  fi
  if [ -f "$pool_file" ]; then
    return 0
  fi
  err "当前 ${INSTALL_DIR} 缺少 PostgreSQL 运行时模块（pg-pool.mjs 或含 #1905 修复的 pg-sync-db.mjs）。请先升级至 >= v1.4.227 再切换 PostgreSQL。"
  return 1
}

verify_pg_migrator_ready() {
  verify_pg_sync_rpc_safety
}

ensure_host_node_pg_deps() {
  local mode="$1"
  if [ "$mode" = "systemd" ]; then
    local cfg_file
    cfg_file="$(resolve_host_pg_module config.mjs)"
    if [ ! -f "$cfg_file" ]; then
      err "当前 ${INSTALL_DIR} 代码版本尚未包含 PostgreSQL 模块（缺少 ${cfg_file}）。请先升级至支持 PostgreSQL 的版本再执行迁移！"
      return 1
    fi
    verify_pg_sync_rpc_safety || return 1
  fi

  if ! command -v node >/dev/null 2>&1; then
    err "宿主机未安装 Node.js（systemd / 本机模式需要 Node.js >= 22.5 以支持 node:sqlite 与 pg/ioredis）"
    return 1
  fi
  if ! node_supports_sqlite; then
    err "宿主机 Node.js 版本过低（当前 $(node -v 2>/dev/null || echo unknown)），迁移脚本需要 Node.js >= 22.5（内置 node:sqlite）"
    return 1
  fi

  ensure_host_migrator_script || return 1

  if ! host_has_pg_npm_deps; then
    if [ ! -f "${INSTALL_DIR}/package.json" ]; then
      err "${INSTALL_DIR} 缺少 package.json，无法安装 pg / ioredis 依赖"
      return 1
    fi
    if [ "$AUTO_INSTALL_DEPS" != 1 ]; then
      err "宿主机缺少 Node PostgreSQL/Redis 依赖（pg / ioredis）。请执行: cd ${INSTALL_DIR} && npm ci --omit=dev"
      return 1
    fi
    if ! command -v npm >/dev/null 2>&1; then
      err "缺少 npm，无法自动补装 pg / ioredis；请先安装 npm 或手动执行 npm ci --omit=dev"
      return 1
    fi
    info "检测到 ${INSTALL_DIR} 缺少 PostgreSQL/Redis Node 依赖（pg / ioredis），正在自动安装..."
    if [ -f "${INSTALL_DIR}/package-lock.json" ]; then
      (cd "$INSTALL_DIR" && npm ci --omit=dev --no-audit --no-fund)
    else
      (cd "$INSTALL_DIR" && npm install --omit=dev --no-audit --no-fund)
    fi
    if ! host_has_pg_npm_deps; then
      err "自动安装后仍无法加载 pg 或 ioredis，请检查 ${INSTALL_DIR}/node_modules 与网络"
      return 1
    fi
    ok "已自动补装并验证 Node 依赖（pg + ioredis + node:sqlite）"
  else
    ok "Node 运行时与 PG/Redis 依赖（pg + ioredis + node:sqlite）已就绪"
  fi
}

verify_docker_migrator_image() {
  local probe_js="import fs from 'node:fs'; const mig = ['/opt/vm2api/legacy/scripts/migrate-sqlite-to-pg.mjs', '/opt/vm2api/scripts/migrate-sqlite-to-pg.mjs'].find((p) => fs.existsSync(p)); if (!mig) process.exit(2); const syncPath = ['/opt/vm2api/legacy/node/src/lib/db/pg/pg-sync-db.mjs', '/opt/vm2api/src/lib/db/pg/pg-sync-db.mjs'].find((p) => fs.existsSync(p)); const poolPath = ['/opt/vm2api/legacy/node/src/lib/db/pg/pg-pool.mjs', '/opt/vm2api/src/lib/db/pg/pg-pool.mjs'].find((p) => fs.existsSync(p)); if (syncPath) { if (!fs.readFileSync(syncPath, 'utf8').includes('PG_SYNC_PROTOCOL_ERROR')) process.exit(3); } else if (!poolPath) { process.exit(2); } await import('pg'); await import('ioredis'); await import('node:sqlite');"
  info "校验 Docker 控制面镜像是否包含 PG 驱动（pg/ioredis）、迁移脚本及安全门禁..."
  local rc=0
  migrator_compose_cmd run --rm --no-deps --entrypoint node "$SERVICE_NAME" -e "$probe_js" >/dev/null 2>&1 || rc=$?
  if [ "$rc" = 0 ]; then
    ok "Docker 控制面镜像 PG 迁移依赖与安全门禁校验通过"
    return 0
  fi
  if [ "$AUTO_PULL" = 1 ]; then
    warn "本地控制面镜像版本过旧（退出码 ${rc}：缺少 PG 依赖或安全门禁），尝试自动拉取最新镜像..."
    migrator_compose_cmd pull "$SERVICE_NAME"
    rc=0
    migrator_compose_cmd run --rm --no-deps --entrypoint node "$SERVICE_NAME" -e "$probe_js" >/dev/null 2>&1 || rc=$?
    if [ "$rc" = 0 ]; then
      ok "拉取新镜像后 PG 迁移依赖与安全门禁校验通过"
      return 0
    fi
  fi
  if [ "$rc" = 3 ]; then
    err "当前控制面镜像仍含旧版 PgSyncDb（缺少 #1905 RPC 关联修复，存在虚假唤醒/超时后永久查询错位风险）！"
  else
    err "当前控制面镜像版本过旧，缺少 PostgreSQL 依赖（pg / ioredis）或 /opt/vm2api/scripts/migrate-sqlite-to-pg.mjs！"
  fi
  err "控制面尚未停止（零停机中止）。请先升级控制面至 >= v1.4.227 后再迁移："
  info "  sudo bash ${INSTALL_DIR}/deploy/install.sh upgrade --auto-migrate"
  info "  或先执行: sudo bash ${INSTALL_DIR}/deploy/install.sh upgrade && sudo bash ${INSTALL_DIR}/deploy/replace-db-to-pg.sh"
  return 1
}

ensure_base_host_deps() {
  local mgr
  mgr="$(detect_pkg_mgr)"
  local -a missing_pkgs=()

  if ! command -v curl >/dev/null 2>&1; then missing_pkgs+=(curl); fi
  if ! command -v openssl >/dev/null 2>&1; then missing_pkgs+=(openssl); fi
  if ! command -v python3 >/dev/null 2>&1; then missing_pkgs+=(python3); fi
  if ! command -v psql >/dev/null 2>&1 || ! command -v pg_dump >/dev/null 2>&1 || ! command -v pg_isready >/dev/null 2>&1; then
    case "$mgr" in
      apt|apk) missing_pkgs+=(postgresql-client) ;;
      dnf|yum) missing_pkgs+=(postgresql) ;;
      *) missing_pkgs+=(postgresql-client) ;;
    esac
  fi

  if [ "${#missing_pkgs[@]}" -gt 0 ]; then
    install_os_pkgs "${missing_pkgs[@]}" || return 1
  fi

  # Optional redis-cli for Redis readiness & ops diagnostics (non-fatal if repo lacks it)
  if [ "$NO_REDIS" = 0 ] && ! command -v redis-cli >/dev/null 2>&1; then
    case "$mgr" in
      apt) install_os_pkg_best_effort redis-tools ;;
      dnf|yum|apk) install_os_pkg_best_effort redis ;;
    esac
  fi
  ok "宿主机基础与 PostgreSQL 客户端依赖（curl/openssl/python3/psql/pg_dump/pg_isready）已就绪"
}

# --- Native PG/Redis tuning helpers (begin) ---
resolve_pgdg_apt_codename() {
  local os_release="${1:-/etc/os-release}"
  [ -r "$os_release" ] || return 1
  local os_id="" codename="" line key val
  while IFS= read -r line || [ -n "$line" ]; do
    line="${line%$'\r'}"
    case "$line" in
      ID=*|VERSION_CODENAME=*)
        key="${line%%=*}"
        val="${line#*=}"
        val="${val#\"}"
        val="${val%\"}"
        val="${val#\'}"
        val="${val%\'}"
        if [ "$key" = "ID" ]; then
          os_id="$val"
        else
          codename="$val"
        fi
        ;;
    esac
  done < "$os_release"
  case "$os_id" in
    debian|ubuntu) ;;
    *) return 1 ;;
  esac
  if [[ "$codename" =~ ^[a-z0-9-]+$ ]]; then
    printf '%s\n' "$codename"
    return 0
  fi
  return 1
}

setup_pgdg_pg18_apt_repo() {
  local os_release="${1:-/etc/os-release}"
  local codename
  if ! codename="$(resolve_pgdg_apt_codename "$os_release")"; then
    warn "当前系统非 Debian/Ubuntu 或缺少 VERSION_CODENAME，跳过 PGDG PG18 源配置，回退系统默认源"
    return 1
  fi
  if grep -qs 'apt\.postgresql\.org/pub/repos/apt' /etc/apt/sources.list.d/pgdg.list /etc/apt/sources.list.d/pgdg.sources 2>/dev/null; then
    info "检测到已配置 PGDG apt 源 (${codename}-pgdg)"
    return 0
  fi
  install_os_pkgs ca-certificates curl || return 1
  local key_dir="/usr/share/postgresql-common/pgdg"
  local key_file="${key_dir}/apt.postgresql.org.asc"
  local list_file="/etc/apt/sources.list.d/pgdg.list"
  install -d -m 0755 "$key_dir"
  info "配置 PGDG 官方源 (${codename}-pgdg) 以安装 postgresql-18..."
  curl -fsSL https://www.postgresql.org/media/keys/ACCC4CF8.asc -o "${key_file}.tmp" || {
    rm -f "${key_file}.tmp"
    warn "下载 PGDG 公钥失败，回退系统默认源"
    return 1
  }
  chmod 0644 "${key_file}.tmp"
  mv -f "${key_file}.tmp" "$key_file"
  printf 'deb [signed-by=%s] https://apt.postgresql.org/pub/repos/apt %s-pgdg main\n' \
    "$key_file" "$codename" > "${list_file}.tmp"
  chmod 0644 "${list_file}.tmp"
  mv -f "${list_file}.tmp" "$list_file"
  APT_UPDATED=0
  ok "PGDG apt 源已写入 ${list_file}"
}

detect_host_mem_gb() {
  local meminfo="${1:-/proc/meminfo}"
  if [[ "${VM2API_HOST_MEM_GB:-}" =~ ^[0-9]+$ ]] && [ "${VM2API_HOST_MEM_GB}" -gt 0 ]; then
    printf '%s\n' "$VM2API_HOST_MEM_GB"
    return 0
  fi
  local kb=""
  if [ -r "$meminfo" ]; then
    kb="$(awk '/^MemTotal:/ { print $2; exit }' "$meminfo" 2>/dev/null || true)"
  fi
  if [[ "$kb" =~ ^[0-9]+$ ]] && [ "$kb" -gt 0 ]; then
    local gb=$(( (kb + 524288) / 1048576 ))
    [ "$gb" -lt 1 ] && gb=1
    printf '%s\n' "$gb"
    return 0
  fi
  printf '4\n'
}

resolve_native_memory_tier() {
  local mem_gb="${1:-4}"
  if ! [[ "$mem_gb" =~ ^[0-9]+$ ]] || [ "$mem_gb" -le 0 ]; then
    mem_gb=4
  fi
  if [ "$mem_gb" -le 6 ]; then
    TIER_PG_SHARED_BUFFERS="256MB"
    TIER_PG_EFFECTIVE_CACHE_SIZE="768MB"
    TIER_PG_WORK_MEM="8MB"
    TIER_PG_MAINTENANCE_WORK_MEM="128MB"
    TIER_PG_MAX_WAL_SIZE="1GB"
    TIER_PG_IO_WORKERS="2"
    TIER_REDIS_MAXMEMORY="256mb"
  elif [ "$mem_gb" -le 11 ]; then
    TIER_PG_SHARED_BUFFERS="512MB"
    TIER_PG_EFFECTIVE_CACHE_SIZE="2GB"
    TIER_PG_WORK_MEM="16MB"
    TIER_PG_MAINTENANCE_WORK_MEM="256MB"
    TIER_PG_MAX_WAL_SIZE="2GB"
    TIER_PG_IO_WORKERS="4"
    TIER_REDIS_MAXMEMORY="512mb"
  elif [ "$mem_gb" -le 24 ]; then
    TIER_PG_SHARED_BUFFERS="1GB"
    TIER_PG_EFFECTIVE_CACHE_SIZE="4GB"
    TIER_PG_WORK_MEM="16MB"
    TIER_PG_MAINTENANCE_WORK_MEM="256MB"
    TIER_PG_MAX_WAL_SIZE="2GB"
    TIER_PG_IO_WORKERS="4"
    TIER_REDIS_MAXMEMORY="512mb"
  else
    TIER_PG_SHARED_BUFFERS="2GB"
    TIER_PG_EFFECTIVE_CACHE_SIZE="8GB"
    TIER_PG_WORK_MEM="16MB"
    TIER_PG_MAINTENANCE_WORK_MEM="512MB"
    TIER_PG_MAX_WAL_SIZE="4GB"
    TIER_PG_IO_WORKERS="6"
    TIER_REDIS_MAXMEMORY="1gb"
  fi
}

detect_pg_wal_compression() {
  local pg_major="${1:-}"
  local pg_cfg_bin="${2:-}"
  if [ -n "${PG_WAL_COMPRESSION:-}" ]; then
    printf '%s\n' "$PG_WAL_COMPRESSION"
    return 0
  fi
  if [ -z "$pg_cfg_bin" ]; then
    if [ -n "$pg_major" ] && [ -x "/usr/lib/postgresql/${pg_major}/bin/pg_config" ]; then
      pg_cfg_bin="/usr/lib/postgresql/${pg_major}/bin/pg_config"
    else
      pg_cfg_bin="$(command -v pg_config 2>/dev/null || true)"
    fi
  fi
  if [ -n "$pg_cfg_bin" ] && [ -x "$pg_cfg_bin" ]; then
    local cfg_flags=""
    cfg_flags="$("$pg_cfg_bin" --configure 2>/dev/null || true)"
    if printf '%s' "$cfg_flags" | grep -q -- '--with-lz4'; then
      printf 'lz4\n'
      return 0
    fi
  fi
  printf 'pglz\n'
}

render_native_pg_conf() {
  local pg_major="${1:-18}"
  local pg_port="${2:-5432}"
  local wal_comp="${3:-pglz}"
  local mem_gb="${4:-$(detect_host_mem_gb)}"
  local enable_pgss="${5:-1}"
  resolve_native_memory_tier "$mem_gb"

  local max_conn="${PG_MAX_CONNECTIONS:-200}"
  local shared_buf="${PG_SHARED_BUFFERS:-$TIER_PG_SHARED_BUFFERS}"
  local eff_cache="${PG_EFFECTIVE_CACHE_SIZE:-$TIER_PG_EFFECTIVE_CACHE_SIZE}"
  local work_mem="${PG_WORK_MEM:-$TIER_PG_WORK_MEM}"
  local maint_mem="${PG_MAINTENANCE_WORK_MEM:-$TIER_PG_MAINTENANCE_WORK_MEM}"
  local wal_buf="${PG_WAL_BUFFERS:-16MB}"
  local ckpt_target="${PG_CHECKPOINT_COMPLETION_TARGET:-0.9}"
  local max_wal="${PG_MAX_WAL_SIZE:-$TIER_PG_MAX_WAL_SIZE}"
  local idle_tx_ms="${PG_IDLE_IN_TX_TIMEOUT_MS:-60000}"
  local rand_cost="${PG_RANDOM_PAGE_COST:-1.1}"
  local slow_ms="${PG_LOG_MIN_DURATION_MS:-200}"
  local av_insert="${PG_AUTOVACUUM_INSERT_SCALE_FACTOR:-0.05}"
  local io_method="${PG_IO_METHOD:-worker}"
  local io_workers="${PG_IO_WORKERS:-$TIER_PG_IO_WORKERS}"

  cat <<EOF
# Managed by vm2api deploy/replace-db-to-pg.sh (host_mem_gb=${mem_gb}, pg_major=${pg_major})
listen_addresses = '127.0.0.1'
port = ${pg_port}
max_connections = ${max_conn}
shared_buffers = '${shared_buf}'
effective_cache_size = '${eff_cache}'
work_mem = '${work_mem}'
maintenance_work_mem = '${maint_mem}'
wal_buffers = '${wal_buf}'
wal_compression = '${wal_comp}'
checkpoint_completion_target = ${ckpt_target}
max_wal_size = '${max_wal}'
idle_in_transaction_session_timeout = ${idle_tx_ms}
random_page_cost = ${rand_cost}
log_min_duration_statement = ${slow_ms}
autovacuum_vacuum_insert_scale_factor = ${av_insert}
EOF
  if [ "$enable_pgss" = "1" ]; then
    cat <<'EOF'
shared_preload_libraries = 'pg_stat_statements'
pg_stat_statements.max = 5000
pg_stat_statements.track = 'top'
EOF
  fi
  if [[ "$pg_major" =~ ^[0-9]+$ ]] && [ "$pg_major" -ge 18 ]; then
    cat <<EOF
# PostgreSQL 18 async I/O (default 'worker' for broad kernel/seccomp safety)
io_method = '${io_method}'
io_workers = ${io_workers}
EOF
  fi
}

render_native_redis_conf() {
  local redis_port="${1:-6379}"
  local redis_password="${2:-}"
  local mem_gb="${3:-$(detect_host_mem_gb)}"
  resolve_native_memory_tier "$mem_gb"

  local redis_bind="${REDIS_BIND:-127.0.0.1 ::1}"
  local redis_maxmem="${REDIS_MAXMEMORY:-$TIER_REDIS_MAXMEMORY}"
  local redis_policy="${REDIS_MAXMEMORY_POLICY:-volatile-lru}"
  local esc_pass="${redis_password//\\/\\\\}"
  esc_pass="${esc_pass//\"/\\\"}"

  cat <<EOF
# Managed by vm2api deploy/replace-db-to-pg.sh (host_mem_gb=${mem_gb})
# Compatible with Redis 7.0+ / Redis 8 / Valkey 8 classic command subset
bind ${redis_bind}
protected-mode yes
port ${redis_port}
requirepass "${esc_pass}"
appendonly yes
appendfsync everysec
auto-aof-rewrite-percentage 100
maxmemory ${redis_maxmem}
maxmemory-policy ${redis_policy}
EOF
}
# --- Native PG/Redis tuning helpers (end) ---

apply_native_pg_conf() {
  local pg_port="$1"
  local pg_conf_dir="" pg_major=""

  if [ -d /etc/postgresql ]; then
    if [ "$USE_PGDG_PG18" = 1 ] && [ -f /etc/postgresql/18/main/postgresql.conf ]; then
      pg_conf_dir="/etc/postgresql/18/main"
      pg_major="18"
    else
      local ver_dir ver
      while IFS= read -r ver; do
        [ -n "$ver" ] || continue
        if [ -f "/etc/postgresql/${ver}/main/postgresql.conf" ]; then
          pg_conf_dir="/etc/postgresql/${ver}/main"
          pg_major="$ver"
          break
        fi
        for ver_dir in "/etc/postgresql/${ver}"/*; do
          if [ -f "${ver_dir}/postgresql.conf" ]; then
            pg_conf_dir="$ver_dir"
            pg_major="$ver"
            break 2
          fi
        done
      done < <(find /etc/postgresql -mindepth 1 -maxdepth 1 -type d -printf '%f\n' 2>/dev/null | grep -E '^[0-9]+$' | sort -rn)
    fi
  fi

  if [ -z "$pg_conf_dir" ]; then
    local candidate
    for candidate in /var/lib/pgsql/data /var/lib/postgresql/data; do
      if [ -f "${candidate}/postgresql.conf" ]; then
        pg_conf_dir="$candidate"
        if [ -r "${candidate}/PG_VERSION" ]; then
          pg_major="$(tr -dc '0-9' < "${candidate}/PG_VERSION" | head -c 4)"
        fi
        break
      fi
    done
  fi

  if [ -z "$pg_conf_dir" ]; then
    warn "未找到原生 PostgreSQL postgresql.conf，跳过 99-vm2api.conf 调优 drop-in 下发"
    return 1
  fi
  if [ -z "$pg_major" ] && command -v postgres >/dev/null 2>&1; then
    pg_major="$(postgres -V 2>/dev/null | grep -oE '[0-9]+' | head -n1 || true)"
  fi
  pg_major="${pg_major:-16}"

  local mem_gb wal_comp enable_pgss=1 pg_cfg_bin="" pkglibdir=""
  mem_gb="$(detect_host_mem_gb)"
  wal_comp="$(detect_pg_wal_compression "$pg_major")"
  if [ -x "/usr/lib/postgresql/${pg_major}/bin/pg_config" ]; then
    pg_cfg_bin="/usr/lib/postgresql/${pg_major}/bin/pg_config"
  else
    pg_cfg_bin="$(command -v pg_config 2>/dev/null || true)"
  fi
  if [ -n "$pg_cfg_bin" ] && [ -x "$pg_cfg_bin" ]; then
    pkglibdir="$("$pg_cfg_bin" --pkglibdir 2>/dev/null || true)"
    if [ -n "$pkglibdir" ] && [ ! -f "${pkglibdir}/pg_stat_statements.so" ]; then
      enable_pgss=0
      warn "未检测到 ${pkglibdir}/pg_stat_statements.so，跳过 shared_preload_libraries = 'pg_stat_statements'"
    fi
  elif [ -d "/usr/lib/postgresql/${pg_major}/lib" ] && [ ! -f "/usr/lib/postgresql/${pg_major}/lib/pg_stat_statements.so" ]; then
    enable_pgss=0
    warn "未检测到 /usr/lib/postgresql/${pg_major}/lib/pg_stat_statements.so，跳过 pg_stat_statements 预加载"
  fi

  local conf_d="${pg_conf_dir}/conf.d"
  local dropin="${conf_d}/99-vm2api.conf"
  local main_conf="${pg_conf_dir}/postgresql.conf"
  mkdir -p "$conf_d"
  render_native_pg_conf "$pg_major" "$pg_port" "$wal_comp" "$mem_gb" "$enable_pgss" > "${dropin}.tmp"
  chmod 0644 "${dropin}.tmp"
  if id postgres >/dev/null 2>&1; then
    chown postgres:postgres "$conf_d" "${dropin}.tmp" 2>/dev/null || true
  fi
  mv -f "${dropin}.tmp" "$dropin"

  if ! grep -Eq "^[[:space:]]*include_dir[[:space:]]*=[[:space:]]*'conf\\.d'" "$main_conf" 2>/dev/null; then
    printf "\ninclude_dir = 'conf.d'\n" >> "$main_conf"
  fi
  info "已下发原生 PostgreSQL ${pg_major} 调优 drop-in: ${dropin} (mem=${mem_gb}GB, wal_compression=${wal_comp}, port=${pg_port})"
  return 0
}

apply_native_redis_conf() {
  local redis_port="$1"
  local redis_password="$2"
  local main_conf="" candidate
  for candidate in /etc/redis/redis.conf /etc/redis.conf /etc/valkey/valkey.conf; do
    if [ -f "$candidate" ]; then
      main_conf="$candidate"
      break
    fi
  done
  if [ -z "$main_conf" ]; then
    warn "未找到原生 Redis/Valkey 主配置文件，跳过 vm2api.conf drop-in 下发"
    return 1
  fi
  local dropin_dir dropin mem_gb svc_group=""
  dropin_dir="$(dirname "$main_conf")"
  dropin="${dropin_dir}/vm2api.conf"
  mem_gb="$(detect_host_mem_gb)"
  (
    umask 077
    render_native_redis_conf "$redis_port" "$redis_password" "$mem_gb" > "${dropin}.tmp"
  )
  if getent group redis >/dev/null 2>&1; then
    svc_group="redis"
  elif getent group valkey >/dev/null 2>&1; then
    svc_group="valkey"
  fi
  if [ -n "$svc_group" ]; then
    chown "root:${svc_group}" "${dropin}.tmp" 2>/dev/null || true
    chmod 0640 "${dropin}.tmp"
  else
    chmod 0600 "${dropin}.tmp"
  fi
  mv -f "${dropin}.tmp" "$dropin"

  if ! grep -Eq "^[[:space:]]*include[[:space:]]+${dropin}[[:space:]]*$" "$main_conf" 2>/dev/null; then
    printf '\ninclude %s\n' "$dropin" >> "$main_conf"
  fi
  info "已下发原生 Redis 调优 drop-in: ${dropin} (mem=${mem_gb}GB, port=${redis_port}, policy=${REDIS_MAXMEMORY_POLICY:-volatile-lru})"
  return 0
}

ensure_native_pg_redis_deps() {
  local mgr
  mgr="$(detect_pkg_mgr)"
  local -a native_pkgs=()

  if [ "$USE_PGDG_PG18" = 1 ] && [ "$mgr" = "apt" ] && [ ! -x /usr/lib/postgresql/18/bin/postgres ]; then
    if [ "$AUTO_INSTALL_DEPS" != 1 ]; then
      err "缺少 postgresql-18（已启用 --no-install-deps，请手动配置 PGDG 源安装 postgresql-18）"
      return 1
    fi
    if [ "$(id -u)" -ne 0 ]; then
      err "配置 PGDG PG18 源并安装 postgresql-18 需要 root 权限（请使用 sudo 运行）"
      return 1
    fi
    if setup_pgdg_pg18_apt_repo; then
      native_pkgs+=(postgresql-18 postgresql-client-18)
    elif ! command -v postgres >/dev/null 2>&1 && ! [ -d /etc/postgresql ] && ! command -v initdb >/dev/null 2>&1; then
      native_pkgs+=(postgresql postgresql-client)
    fi
  elif ! command -v postgres >/dev/null 2>&1 && ! [ -d /etc/postgresql ] && ! command -v initdb >/dev/null 2>&1; then
    case "$mgr" in
      apt) native_pkgs+=(postgresql postgresql-client) ;;
      dnf|yum) native_pkgs+=(postgresql-server postgresql) ;;
      apk) native_pkgs+=(postgresql postgresql-client) ;;
      *) err "请先手动安装系统 PostgreSQL 服务"; return 1 ;;
    esac
  fi

  if [ "$NO_REDIS" = 0 ] && [ -z "$REDIS_URL_ARG" ] && ! command -v redis-server >/dev/null 2>&1 && ! command -v valkey-server >/dev/null 2>&1; then
    case "$mgr" in
      apt) native_pkgs+=(redis-server) ;;
      dnf|yum|apk) native_pkgs+=(redis) ;;
      *) warn "未检测到 redis-server，将降级为 L1 + PG LISTEN/NOTIFY" ;;
    esac
  fi

  if [ "${#native_pkgs[@]}" -gt 0 ]; then
    install_os_pkgs "${native_pkgs[@]}" || return 1
  fi
  ok "宿主机原生 PostgreSQL / Redis 服务包已就绪"
}

provision_native_pg_redis() {
  if [ "$(id -u)" -ne 0 ]; then
    err "原生 PostgreSQL/Redis 初始化需要 root 权限（请使用 sudo 运行）"
    return 1
  fi
  # RHEL/CentOS style initdb if cluster not initialized yet
  if command -v postgresql-setup >/dev/null 2>&1 && [ ! -f /var/lib/pgsql/data/PG_VERSION ]; then
    postgresql-setup --initdb || true
  fi
  local pg_conf_applied=0
  if apply_native_pg_conf "$PG_PORT"; then
    pg_conf_applied=1
  fi
  if command -v systemctl >/dev/null 2>&1; then
    systemctl enable postgresql >/dev/null 2>&1 || true
    if [ "$pg_conf_applied" = 1 ]; then
      systemctl restart postgresql
    else
      systemctl start postgresql
    fi
  elif command -v service >/dev/null 2>&1; then
    if [ "$pg_conf_applied" = 1 ]; then
      service postgresql restart
    else
      service postgresql start
    fi
  fi

  local pg_ready=0
  for _ in $(seq 1 30); do
    if pg_isready -h 127.0.0.1 -p "$PG_PORT" >/dev/null 2>&1; then
      pg_ready=1
      break
    fi
    sleep 1
  done
  if [ "$pg_ready" != 1 ]; then
    err "宿主机原生 PostgreSQL 未在 127.0.0.1:${PG_PORT} 就绪，请检查 systemctl status postgresql"
    return 1
  fi

  info "初始化原生 PostgreSQL 角色与数据库 (${PG_USER} / ${PG_DB} on port ${PG_PORT})..."
  local esc_user esc_db esc_pass
  esc_user="${PG_USER//\'/\'\'}"
  esc_db="${PG_DB//\'/\'\'}"
  esc_pass="${PG_PASSWORD//\'/\'\'}"
  su - postgres -c "psql -p \"${PG_PORT}\" -v ON_ERROR_STOP=1" <<SQL >/dev/null
DO \$\$
BEGIN
  IF NOT EXISTS (SELECT 1 FROM pg_roles WHERE rolname = '${esc_user}') THEN
    EXECUTE format('CREATE ROLE %I LOGIN PASSWORD %L', '${esc_user}', '${esc_pass}');
  ELSE
    EXECUTE format('ALTER ROLE %I WITH LOGIN PASSWORD %L', '${esc_user}', '${esc_pass}');
  END IF;
END
\$\$;
SQL
  if ! su - postgres -c "psql -p \"${PG_PORT}\" -tAc \"SELECT 1 FROM pg_database WHERE datname='${esc_db}'\"" | grep -qx 1; then
    su - postgres -c "createdb -p \"${PG_PORT}\" -O \"${PG_USER}\" \"${PG_DB}\""
  fi
  # PostgreSQL 15+ revokes CREATE on schema public from PUBLIC; ensure role owns DB & public schema.
  su - postgres -c "psql -p \"${PG_PORT}\" -d \"${PG_DB}\" -v ON_ERROR_STOP=1" <<SQL >/dev/null
ALTER DATABASE "${PG_DB}" OWNER TO "${PG_USER}";
GRANT ALL ON SCHEMA public TO "${PG_USER}";
ALTER SCHEMA public OWNER TO "${PG_USER}";
SQL
  ok "宿主机原生 PostgreSQL 角色与数据库已就绪"

  if [ "$NO_REDIS" = 0 ] && [ -z "$REDIS_URL_ARG" ] && { command -v redis-server >/dev/null 2>&1 || command -v valkey-server >/dev/null 2>&1; }; then
    if [ -z "$REDIS_PASSWORD" ]; then
      REDIS_PASSWORD="$(gen_secret)"
      env_set REDIS_PASSWORD "$REDIS_PASSWORD"
    fi
    TARGET_REDIS_URL="redis://:$(url_encode "$REDIS_PASSWORD")@127.0.0.1:${REDIS_PORT}/0"
    local redis_conf_applied=0
    if apply_native_redis_conf "$REDIS_PORT" "$REDIS_PASSWORD"; then
      redis_conf_applied=1
    fi
    if command -v systemctl >/dev/null 2>&1; then
      local rsvc=""
      for rsvc in redis-server redis valkey-server; do
        if systemctl cat "${rsvc}.service" >/dev/null 2>&1; then
          systemctl enable "$rsvc" >/dev/null 2>&1 || true
          if [ "$redis_conf_applied" = 1 ]; then
            systemctl restart "$rsvc" >/dev/null 2>&1 || true
          else
            systemctl start "$rsvc" >/dev/null 2>&1 || true
          fi
          break
        fi
      done
    elif command -v service >/dev/null 2>&1; then
      if [ "$redis_conf_applied" = 1 ]; then
        service redis-server restart >/dev/null 2>&1 || service redis restart >/dev/null 2>&1 || true
      else
        service redis-server start >/dev/null 2>&1 || service redis start >/dev/null 2>&1 || true
      fi
    fi

    local redis_cli_bin=""
    if command -v redis-cli >/dev/null 2>&1; then
      redis_cli_bin="redis-cli"
    elif command -v valkey-cli >/dev/null 2>&1; then
      redis_cli_bin="valkey-cli"
    fi
    local redis_ok=0
    if [ -n "$redis_cli_bin" ]; then
      if [ "$redis_conf_applied" = 1 ]; then
        for _ in $(seq 1 10); do
          if "$redis_cli_bin" -h 127.0.0.1 -p "$REDIS_PORT" -a "$REDIS_PASSWORD" --no-auth-warning ping 2>/dev/null | grep -qx PONG; then
            redis_ok=1
            break
          fi
          sleep 1
        done
        if [ "$redis_ok" = 1 ]; then
          ok "宿主机原生 Redis (127.0.0.1:${REDIS_PORT}) 已就绪（已启用 requirepass / AOF / ${REDIS_MAXMEMORY_POLICY:-volatile-lru}）"
        else
          warn "宿主机原生 Redis 认证探活未通过，请检查 redis 服务日志（vm2api 启动时将按需降级为 L1 + PG LISTEN/NOTIFY）"
        fi
      elif "$redis_cli_bin" -h 127.0.0.1 -p "$REDIS_PORT" ping 2>/dev/null | grep -qx PONG; then
        warn "未写入 Redis drop-in，沿用宿主机现有无密码本地 Redis (127.0.0.1:${REDIS_PORT})"
        REDIS_PASSWORD=""
        TARGET_REDIS_URL="redis://127.0.0.1:${REDIS_PORT}/0"
        ok "宿主机原生 Redis (127.0.0.1:${REDIS_PORT}) 已就绪"
      fi
    fi
  fi
}

probe_pg_connectivity() {
  local dsn="$1" runner="$2"
  info "验证目标 PostgreSQL 连通性与读写权限..."
  if command -v psql >/dev/null 2>&1; then
    if PGCONNECT_TIMEOUT=10 psql "$dsn" -v ON_ERROR_STOP=1 -tAc "SELECT current_database(), current_user, version();" >/dev/null 2>&1; then
      ok "PostgreSQL 连通性验证通过（psql SELECT 1）"
      return 0
    fi
  fi
  local probe_js="import pg from 'pg'; const c = new pg.Client({ connectionString: process.env.PROBE_DSN, connectionTimeoutMillis: 10000, ssl: /sslmode=(require|verify)/i.test(process.env.PROBE_DSN) ? { rejectUnauthorized: false } : false }); await c.connect(); await c.query('SELECT 1'); await c.end();"
  if [ "$runner" = "host" ]; then
    if (cd "$INSTALL_DIR" && PROBE_DSN="$dsn" node -e "$probe_js") >/dev/null 2>&1; then
      ok "PostgreSQL 连通性验证通过（Node pg SELECT 1）"
      return 0
    fi
  elif [ "$runner" = "docker" ]; then
    if compose_cmd run --rm --no-deps -e PROBE_DSN="$dsn" --entrypoint node "$SERVICE_NAME" -e "$probe_js" >/dev/null 2>&1; then
      ok "PostgreSQL 连通性验证通过（容器 Node pg SELECT 1）"
      return 0
    fi
  fi
  err "无法连接目标 PostgreSQL！请检查 --database-url、密码、防火墙/白名单或 sslmode 配置。"
  return 1
}

probe_redis_connectivity() {
  local rurl="$1" runner="$2"
  [ -n "$rurl" ] || return 0
  info "验证目标 Redis 连通性..."
  if command -v redis-cli >/dev/null 2>&1; then
    if redis-cli -u "$rurl" --no-auth-warning ping 2>/dev/null | grep -qx PONG; then
      ok "Redis 连通性验证通过（PONG）"
      return 0
    fi
  fi
  local probe_js="import Redis from 'ioredis'; const r = new Redis(process.env.PROBE_REDIS, { connectTimeout: 5000, maxRetriesPerRequest: 1 }); try { const res = await r.ping(); if (res !== 'PONG') process.exit(1); } finally { r.disconnect(); }"
  if [ "$runner" = "host" ]; then
    if (cd "$INSTALL_DIR" && PROBE_REDIS="$rurl" node -e "$probe_js") >/dev/null 2>&1; then
      ok "Redis 连通性验证通过（Node ioredis PONG）"
      return 0
    fi
  elif [ "$runner" = "docker" ]; then
    if compose_cmd run --rm --no-deps -e PROBE_REDIS="$rurl" --entrypoint node "$SERVICE_NAME" -e "$probe_js" >/dev/null 2>&1; then
      ok "Redis 连通性验证通过（容器 ioredis PONG）"
      return 0
    fi
  fi
  warn "Redis 暂不可达（vm2api 启动时会自动 fail-open 降级至 L1 + PG LISTEN/NOTIFY，不阻断 PG 迁移）"
  return 0
}

stop_control_plane() {
  local mode="$1" bg_active="$2"
  if [ "$mode" = "systemd" ]; then
    systemctl stop "$SYSTEMD_UNIT"
  elif [ -n "$bg_active" ]; then
    docker stop -t 60 "${SERVICE_NAME}-${bg_active}" 2>/dev/null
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
      bash "${INSTALL_DIR}/deploy/bluegreen/bg-deploy.sh" --restart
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

run_sqlite_preflight() {
  local runner="$1" sqlite_file="$2" dsn="${3:-}" allow_catchup="${4:-0}"
  info "执行零停机 SQLite 表结构与约束预检（--preflight）..."
  local -a extra=()
  [ -n "$dsn" ] && extra+=(--pg-url "$dsn")
  local raw_out="" rc=0
  if [ "$runner" = "host" ]; then
    raw_out="$(node "$(resolve_host_migrator_script)" \
      --sqlite "$sqlite_file" \
      --preflight \
      --json \
      "${extra[@]}" 2>&1)" || rc=$?
  else
    local default_sqlite="$(resolve_host_data_dir)/kin.db"
    if [ "$sqlite_file" = "$default_sqlite" ]; then
      raw_out="$(migrator_compose_cmd run --rm --no-deps --entrypoint sh "$SERVICE_NAME" -c \
        'm=/opt/vm2api/legacy/scripts/migrate-sqlite-to-pg.mjs; [ -f "$m" ] || m=/opt/vm2api/scripts/migrate-sqlite-to-pg.mjs; exec node "$m" "$@"' \
        -- \
        --sqlite /opt/vm2api/data/kin.db \
        --preflight \
        --json \
        "${extra[@]}" 2>&1)" || rc=$?
    else
      local src_dir src_base
      src_dir="$(cd "$(dirname "$sqlite_file")" && pwd)"
      src_base="$(basename "$sqlite_file")"
      raw_out="$(migrator_compose_cmd run --rm --no-deps \
        -v "${src_dir}:/tmp/vm2api-migrate-src:ro" \
        --entrypoint sh "$SERVICE_NAME" -c \
        'm=/opt/vm2api/legacy/scripts/migrate-sqlite-to-pg.mjs; [ -f "$m" ] || m=/opt/vm2api/scripts/migrate-sqlite-to-pg.mjs; exec node "$m" "$@"' \
        -- \
        --sqlite "/tmp/vm2api-migrate-src/${src_base}" \
        --preflight \
        --json \
        "${extra[@]}" 2>&1)" || rc=$?
    fi
  fi
  if [ "$rc" = 0 ]; then
    ok "SQLite 表结构、完整性与约束预检通过"
    return 0
  fi
  if [ "$allow_catchup" = 1 ] && [ "$AUTO_CATCHUP" = 1 ] && command -v python3 >/dev/null 2>&1; then
    local catchup_only=""
    catchup_only="$(printf '%s' "$raw_out" | python3 -c '
import json, sys
text = sys.stdin.read()
start = text.find("{")
if start == -1:
    print("no")
    raise SystemExit(0)
try:
    data = json.loads(text[start:])
except Exception:
    print("no")
    raise SystemExit(0)
issues = data.get("blockingIssues") or []
if data.get("needsSchemaCatchup") and issues and all(str(x).startswith("SQLITE_SCHEMA_OUTDATED:") for x in issues):
    print("yes")
else:
    print("no")
' 2>/dev/null || echo "no")"
    if [ "$catchup_only" = "yes" ]; then
      NEED_SQLITE_CATCHUP=1
      warn "检测到存量 SQLite 版本低于迁移最低基线，将在 Phase 1 停服并备份后自动使用 ${SQLITE_LAST_TAG} 执行离线追平"
      return 0
    fi
  fi
  printf '%s\n' "$raw_out" >&2
  return "$rc"
}

flush_sqlite_wal() {
  local sqlite_file="$1" runner="$2"
  [ -f "${sqlite_file}-wal" ] || return 0
  if node_supports_sqlite; then
    node -e "import { DatabaseSync } from 'node:sqlite'; const db = new DatabaseSync(process.argv[1]); db.exec('PRAGMA wal_checkpoint(TRUNCATE)'); db.close();" "$sqlite_file" 2>/dev/null || true
    return 0
  fi
  if [ "$runner" = "docker" ] && command -v docker >/dev/null 2>&1; then
    local src_dir src_base
    src_dir="$(cd "$(dirname "$sqlite_file")" && pwd)"
    src_base="$(basename "$sqlite_file")"
    migrator_compose_cmd run --rm --no-deps \
      -v "${src_dir}:/tmp/vm2api-wal-flush" \
      --entrypoint node "$SERVICE_NAME" \
      -e "import { DatabaseSync } from 'node:sqlite'; const db = new DatabaseSync('/tmp/vm2api-wal-flush/' + process.argv[1]); db.exec('PRAGMA wal_checkpoint(TRUNCATE)'); db.close();" \
      "$src_base" 2>/dev/null || true
  fi
}

run_offline_sqlite_catchup() {
  local sqlite_file="$1" backup_dir="$2" runner="$3" mode="$4"
  local pre_dir="${backup_dir}/pre-catchup"
  mkdir -p "$pre_dir"
  cp -a "$sqlite_file" "${pre_dir}/kin.db"
  [ -f "${sqlite_file}-wal" ] && cp -a "${sqlite_file}-wal" "${pre_dir}/kin.db-wal" || true
  [ -f "${sqlite_file}-shm" ] && cp -a "${sqlite_file}-shm" "${pre_dir}/kin.db-shm" || true
  chmod 600 "${pre_dir}/kin.db"* 2>/dev/null || true
  ok "已保存离线追平前原始快照: ${pre_dir}/"

  local orig_uid="" orig_gid=""
  orig_uid="$(stat -c '%u' "$sqlite_file" 2>/dev/null || true)"
  orig_gid="$(stat -c '%g' "$sqlite_file" 2>/dev/null || true)"

  if [ "$runner" = "host" ] && [ -d "${INSTALL_DIR}/src/lib/db/migrations" ] && [ -f "${INSTALL_DIR}/src/lib/db/database.mjs" ] && node_supports_sqlite; then
    info "使用本地 ${INSTALL_DIR} SQLite 迁移器执行离线追平..."
    (
      cd "$INSTALL_DIR"
      node --input-type=module -e "
        import { createDatabase } from './src/lib/db/database.mjs';
        const db = createDatabase({ dbPath: process.argv[1] });
        db.exec('PRAGMA wal_checkpoint(TRUNCATE)');
        db.exec('PRAGMA journal_mode = DELETE');
        db.close();
      " "$sqlite_file"
    )
  else
    local host_arch image_repo catchup_tag catchup_image src_dir src_base
    host_arch="$(detect_host_arch)"
    image_repo="$(env_get VM2API_IMAGE)"
    image_repo="${image_repo:-ghcr.io/${GITHUB_REPO}}"
    catchup_tag="$(sqlite_last_image_tag_for_arch "$SQLITE_LAST_TAG")"
    catchup_image="${image_repo}:${catchup_tag}"
    src_dir="$(cd "$(dirname "$sqlite_file")" && pwd)"
    src_base="$(basename "$sqlite_file")"
    info "使用钉选过渡镜像 ${catchup_image}（linux/${host_arch}）执行离线 SQLite 追平与 WAL 收口..."
    env -u DOCKER_DEFAULT_PLATFORM docker pull --platform "linux/${host_arch}" "$catchup_image" >/dev/null 2>&1 || true
    env -u DOCKER_DEFAULT_PLATFORM docker run --rm --platform "linux/${host_arch}" \
      -v "${src_dir}:/tmp/vm2api-catchup" \
      --entrypoint node "$catchup_image" \
      --input-type=module -e "
        import { createDatabase } from '/opt/vm2api/src/lib/db/database.mjs';
        const db = createDatabase({ dbPath: '/tmp/vm2api-catchup/' + process.argv[1] });
        db.exec('PRAGMA wal_checkpoint(TRUNCATE)');
        db.exec('PRAGMA journal_mode = DELETE');
        db.close();
      " "$src_base"
  fi

  if [ "$mode" = "systemd" ] && [ -n "$orig_uid" ] && [ -n "$orig_gid" ] && [ "$orig_uid" != "0" ]; then
    chown "${orig_uid}:${orig_gid}" "$sqlite_file" 2>/dev/null || true
    [ -f "${sqlite_file}-wal" ] && chown "${orig_uid}:${orig_gid}" "${sqlite_file}-wal" 2>/dev/null || true
    [ -f "${sqlite_file}-shm" ] && chown "${orig_uid}:${orig_gid}" "${sqlite_file}-shm" 2>/dev/null || true
  fi
  ok "离线 SQLite 追平与 WAL 收口完成"
}

sync_gemini_postgres_env() {
  local dsn="$1" backup_dir="$2"
  [ "$(uname -s 2>/dev/null || echo Linux)" = "Linux" ] || return 0
  [ "$(detect_host_arch)" = "amd64" ] || return 0
  command -v systemctl >/dev/null 2>&1 || return 0
  if ! systemctl cat vm2api-gemini.service >/dev/null 2>&1 && [ ! -f /etc/systemd/system/vm2api-gemini.service ]; then
    return 0
  fi

  # Guard: never overwrite symlink or hand-managed gemini-postgres.env
  if [ -L "$GEMINI_PG_ENV_FILE" ]; then
    warn "检测到 ${GEMINI_PG_ENV_FILE} 为软链，跳过自动同步以保护手工配置"
    return 0
  fi
  local existing_ns=""
  if [ -f "$GEMINI_PG_ENV_FILE" ]; then
    local first_line=""
    first_line="$(head -n1 "$GEMINI_PG_ENV_FILE" 2>/dev/null || true)"
    if [[ "$first_line" != "# Managed by vm2api"* ]]; then
      warn "检测到手工维护的 ${GEMINI_PG_ENV_FILE}（首行非 '# Managed by vm2api'），保持不变"
      return 0
    fi
    existing_ns="$(grep -E '^CRAGGEMINI_PG_NAMESPACE=' "$GEMINI_PG_ENV_FILE" 2>/dev/null | tail -n1 || true)"
    mkdir -p "$backup_dir"
    cp -a "$GEMINI_PG_ENV_FILE" "${backup_dir}/gemini-postgres.env.bak"
    chmod 600 "${backup_dir}/gemini-postgres.env.bak" || true
  fi

  # Cloud PG enforcing hostssl/TLS: _PgUnixRelay does plain TCP relay until v2.0.x TLS termination lands.
  if printf '%s' "$dsn" | grep -qiE '(^|[?&])sslmode=(require|verify-ca|verify-full)([&]|$)'; then
    warn "目标 PG DSN 启用了强制 TLS（sslmode=require/verify-*）；当前 Gemini _PgUnixRelay 暂不支持云 PG TLS 终结，已跳过写入 ${GEMINI_PG_ENV_FILE}"
    return 0
  fi

  if ! command -v psql >/dev/null 2>&1; then
    warn "缺少 psql，无法探测 PG 版本并初始化 ${GEMINI_PG_SCHEMA} schema，跳过写入 ${GEMINI_PG_ENV_FILE}"
    return 0
  fi

  local ver_num=""
  ver_num="$(psql "$dsn" -Atqc 'SHOW server_version_num;' 2>/dev/null | tr -d '[:space:]' || true)"
  if ! [[ "$ver_num" =~ ^[0-9]+$ ]] || [ "$ver_num" -lt 180000 ]; then
    warn "目标 PostgreSQL 版本 (${ver_num:-unknown}) 低于 PG 18（180000），CRAGGemini 需要 PG18+，已跳过同步 ${GEMINI_PG_ENV_FILE}"
    return 0
  fi

  if ! [[ "$GEMINI_PG_SCHEMA" =~ ^[a-zA-Z_][a-zA-Z0-9_]*$ ]]; then
    warn "无效 CRAGGemini schema 名称 (${GEMINI_PG_SCHEMA})，跳过同步 ${GEMINI_PG_ENV_FILE}"
    return 0
  fi

  if ! [[ "$GEMINI_PG_USER" =~ ^[a-zA-Z_][a-zA-Z0-9_]*$ ]]; then
    warn "无效 CRAGGemini PG 角色名 (${GEMINI_PG_USER})，跳过同步 ${GEMINI_PG_ENV_FILE}"
    return 0
  fi

  if ! command -v python3 >/dev/null 2>&1; then
    warn "缺少 python3，无法安全构造最小权限 CRAGGemini PG DSN，跳过同步 ${GEMINI_PG_ENV_FILE}"
    return 0
  fi

  local main_pg_user="" target_db=""
  read -r main_pg_user target_db < <(python3 - "$dsn" <<'PY'
import sys
from urllib.parse import unquote, urlsplit
parts = urlsplit(sys.argv[1])
user = unquote(parts.username or "")
db = unquote((parts.path or "").lstrip("/"))
print(f"{user} {db}")
PY
)
  if [ -z "$target_db" ] || ! [[ "$target_db" =~ ^[a-zA-Z0-9_.-]+$ ]]; then
    warn "无法解析目标 PG 数据库名称，跳过同步 ${GEMINI_PG_ENV_FILE}"
    return 0
  fi
  if [ -n "$main_pg_user" ] && [ "$GEMINI_PG_USER" = "$main_pg_user" ]; then
    warn "安全门禁：CRAGGemini PG 角色 (${GEMINI_PG_USER}) 禁止复用主库高权限角色 (${main_pg_user})，已跳过同步 ${GEMINI_PG_ENV_FILE}"
    return 0
  fi

  local gemini_pg_pass="$GEMINI_PG_PASSWORD"
  if [ -z "$gemini_pg_pass" ] && [ -f "$GEMINI_PG_ENV_FILE" ] && [ ! -L "$GEMINI_PG_ENV_FILE" ]; then
    gemini_pg_pass="$(python3 - "$GEMINI_PG_ENV_FILE" "$GEMINI_PG_USER" <<'PY'
import sys
from urllib.parse import unquote, urlsplit
env_path, want_user = sys.argv[1], sys.argv[2]
try:
    for line in open(env_path, encoding="utf-8", errors="ignore"):
        line = line.strip()
        if line.startswith("CRAGGEMINI_PG_URL="):
            raw = line.split("=", 1)[1].strip().strip('"').strip("'")
            p = urlsplit(raw)
            if unquote(p.username or "") == want_user and p.password:
                print(unquote(p.password), end="")
                break
except OSError:
    pass
PY
)"
  fi
  if [ -z "$gemini_pg_pass" ]; then
    gemini_pg_pass="$(gen_secret)"
  fi

  local esc_guser esc_gpass esc_gschema esc_gdb
  esc_guser="${GEMINI_PG_USER//\'/\'\'}"
  esc_gpass="${gemini_pg_pass//\'/\'\'}"
  esc_gschema="${GEMINI_PG_SCHEMA//\'/\'\'}"
  esc_gdb="${target_db//\'/\'\'}"

  local provision_sql
  provision_sql="$(cat <<SQL
DO \$\$
BEGIN
  IF NOT EXISTS (SELECT 1 FROM pg_roles WHERE rolname = '${esc_guser}') THEN
    EXECUTE format('CREATE ROLE %I NOSUPERUSER NOCREATEDB NOCREATEROLE NOINHERIT NOREPLICATION LOGIN PASSWORD %L', '${esc_guser}', '${esc_gpass}');
  ELSE
    EXECUTE format('ALTER ROLE %I WITH NOSUPERUSER NOCREATEDB NOCREATEROLE NOINHERIT NOREPLICATION LOGIN PASSWORD %L', '${esc_guser}', '${esc_gpass}');
  END IF;
END
\$\$;
CREATE SCHEMA IF NOT EXISTS "${GEMINI_PG_SCHEMA}";
ALTER SCHEMA "${GEMINI_PG_SCHEMA}" OWNER TO "${GEMINI_PG_USER}";
REVOKE ALL ON DATABASE "${target_db}" FROM "${GEMINI_PG_USER}";
GRANT CONNECT ON DATABASE "${target_db}" TO "${GEMINI_PG_USER}";
REVOKE ALL ON SCHEMA public FROM PUBLIC;
REVOKE ALL ON SCHEMA public FROM "${GEMINI_PG_USER}";
REVOKE ALL ON ALL TABLES IN SCHEMA public FROM "${GEMINI_PG_USER}";
REVOKE ALL ON ALL SEQUENCES IN SCHEMA public FROM "${GEMINI_PG_USER}";
REVOKE ALL ON ALL FUNCTIONS IN SCHEMA public FROM "${GEMINI_PG_USER}";
ALTER DEFAULT PRIVILEGES IN SCHEMA public REVOKE ALL ON TABLES FROM "${GEMINI_PG_USER}";
ALTER DEFAULT PRIVILEGES IN SCHEMA public REVOKE ALL ON SEQUENCES FROM "${GEMINI_PG_USER}";
ALTER DEFAULT PRIVILEGES IN SCHEMA public REVOKE ALL ON FUNCTIONS FROM "${GEMINI_PG_USER}";
REVOKE ALL ON SCHEMA "${GEMINI_PG_SCHEMA}" FROM PUBLIC;
GRANT USAGE, CREATE ON SCHEMA "${GEMINI_PG_SCHEMA}" TO "${GEMINI_PG_USER}";
GRANT ALL ON ALL TABLES IN SCHEMA "${GEMINI_PG_SCHEMA}" TO "${GEMINI_PG_USER}";
GRANT ALL ON ALL SEQUENCES IN SCHEMA "${GEMINI_PG_SCHEMA}" TO "${GEMINI_PG_USER}";
ALTER ROLE "${GEMINI_PG_USER}" IN DATABASE "${target_db}" SET search_path = "${GEMINI_PG_SCHEMA}";
SQL
)"

  # Provision dedicated least-privilege role scoped exclusively to ${GEMINI_PG_SCHEMA}.
  # Never fall back to writing the high-privilege main vm2api PG_USER into gemini-postgres.env.
  local provisioned=0
  if [ "$EXTERNAL_PG" = 0 ] && [ "${PG_RUNTIME:-}" = "native" ] && id postgres >/dev/null 2>&1; then
    if printf '%s\n' "$provision_sql" | su - postgres -c "psql -p \"${PG_PORT}\" -d \"${target_db}\" -v ON_ERROR_STOP=1" >/dev/null 2>&1; then
      provisioned=1
    fi
  fi
  if [ "$provisioned" = 0 ]; then
    if printf '%s\n' "$provision_sql" | psql "$dsn" -v ON_ERROR_STOP=1 >/dev/null 2>&1; then
      provisioned=1
    fi
  fi
  if [ "$provisioned" != 1 ]; then
    warn "目标 PG 账号无法创建最小权限 CRAGGemini 角色 (${GEMINI_PG_USER}) 或回收 public schema 权限；安全门禁禁止将主库高权限 DSN 写入 ${GEMINI_PG_ENV_FILE}，已跳过同步。请用 DBA 账号手工创建仅限 ${GEMINI_PG_SCHEMA} schema 的最小权限角色后配置 ${GEMINI_PG_ENV_FILE}。"
    return 0
  fi

  local gemini_dsn=""
  gemini_dsn="$(python3 - "$dsn" "$GEMINI_PG_SCHEMA" "$GEMINI_PG_USER" "$gemini_pg_pass" <<'PY'
import sys
from urllib.parse import parse_qsl, quote, urlencode, urlsplit, urlunsplit
dsn, schema, guser, gpass = sys.argv[1], sys.argv[2], sys.argv[3], sys.argv[4]
parts = urlsplit(dsn)
host = parts.hostname or "127.0.0.1"
if ":" in host and not host.startswith("["):
    host = f"[{host}]"
hostport = f"{host}:{parts.port}" if parts.port is not None else host
netloc = f"{quote(guser, safe='-._~')}:{quote(gpass, safe='-._~')}@{hostport}"
q = [(k, v) for k, v in parse_qsl(parts.query, keep_blank_values=True) if k != 'options']
q.append(('options', f'-c search_path={schema}'))
print(urlunsplit((parts.scheme, netloc, parts.path, urlencode(q), parts.fragment)), end='')
PY
)"

  # Verify least-privilege enforcement on the newly provisioned role before writing env file.
  local priv_check=""
  priv_check="$(psql "$gemini_dsn" -Atqc "SELECT current_user, has_schema_privilege(current_user, 'public', 'USAGE'), has_schema_privilege(current_user, 'public', 'CREATE'), has_schema_privilege(current_user, '${esc_gschema}', 'CREATE');" 2>/dev/null | tr -d '[:space:]' || true)"
  if [ "$priv_check" != "${GEMINI_PG_USER}|f|f|t" ]; then
    warn "最小权限角色自检未通过（expected=${GEMINI_PG_USER}|f|f|t, actual=${priv_check:-empty}），拒绝写入 ${GEMINI_PG_ENV_FILE}"
    return 0
  fi

  mkdir -p "$(dirname "$GEMINI_PG_ENV_FILE")"
  local tmp_env=""
  tmp_env="$(mktemp "${GEMINI_PG_ENV_FILE}.XXXXXX")"
  {
    printf '# Managed by vm2api (%s)\n' "$STAMP"
    printf 'CRAGGEMINI_PG_URL=%s\n' "$gemini_dsn"
    [ -n "$existing_ns" ] && printf '%s\n' "$existing_ns"
  } >"$tmp_env"
  chown 0:0 "$tmp_env" 2>/dev/null || true
  chmod 0600 "$tmp_env"
  mv -f "$tmp_env" "$GEMINI_PG_ENV_FILE"
  GEMINI_PG_SYNCED=1
  ok "已同步 Gemini Host PG18 最小权限配置（role=${GEMINI_PG_USER}, schema=${GEMINI_PG_SCHEMA}, public=revoked）: ${GEMINI_PG_ENV_FILE}"

  if systemctl is-active --quiet vm2api-gemini.service 2>/dev/null; then
    systemctl restart vm2api-gemini.service || warn "重启 vm2api-gemini.service 失败，请手动执行 systemctl restart vm2api-gemini.service"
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

snapshot_rollback_metadata() {
  local backup_dir="$1" mode="$2"
  local meta="${backup_dir}/pre-migrate-meta.env"
  local prev_tag="" prev_git_sha="" rollback_tag="" running_img=""
  prev_tag="$(env_get VM2API_IMAGE_TAG)"
  if [ -f "${INSTALL_DIR}/VERSION" ]; then
    cp -f "${INSTALL_DIR}/VERSION" "${backup_dir}/VERSION.bak"
  fi
  if [ -f "${INSTALL_DIR}/docker-compose.yml" ]; then
    cp -f "${INSTALL_DIR}/docker-compose.yml" "${backup_dir}/docker-compose.yml.bak"
  fi
  if [ -e "${INSTALL_DIR}/.git" ] && command -v git >/dev/null 2>&1; then
    prev_git_sha="$(git -C "$INSTALL_DIR" rev-parse HEAD 2>/dev/null || true)"
  fi
  if [ "$mode" = "docker" ] && command -v docker >/dev/null 2>&1; then
    running_img="$(docker inspect --format '{{.Image}}' "$SERVICE_NAME" 2>/dev/null || true)"
    if [ -n "$running_img" ]; then
      if docker tag "$running_img" vm2api:pre-pg-rollback >/dev/null 2>&1; then
        rollback_tag="vm2api:pre-pg-rollback"
      fi
    fi
  fi
  {
    printf 'PREV_IMAGE_TAG=%s\n' "$prev_tag"
    printf 'PREV_GIT_SHA=%s\n' "$prev_git_sha"
    printf 'ROLLBACK_IMAGE_TAG=%s\n' "$rollback_tag"
  } >"$meta"
  chmod 600 "$meta" || true
}

record_rollback_sqlite() {
  realpath -e -- "$1" >"$2/sqlite-source-path" &&
    stat -Lc '%d:%i' -- "$1" >"$2/sqlite-source-id" || return 1
  case "$1" in
    /*) printf '%s\n' "$1" ;;
    *) printf '%s/%s\n' "$PWD" "$1" ;;
  esac >"$2/sqlite-source-input-path"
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
  [ ! -s "$paths" ] || xargs -0 git -C "$INSTALL_DIR" --literal-pathspecs diff --quiet "$current" "$prev" -- <"$paths" || {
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

cleanup_on_failure() {
  local status=$?
  trap - EXIT
  if [ "$status" = 0 ] || [ "$MIGRATION_COMMITTED" = 1 ]; then return; fi
  err "迁移未完成，检查是否可安全恢复原 SQLite 配置..."
  if ! stop_control_plane "$MODE" "$BG_ACTIVE"; then
    err "无法停止控制面，未恢复配置；请检查 ${MIGRATION_BACKUP_DIR}"
    return 1
  fi
  if ! verify_rollback_sqlite "$MIGRATION_BACKUP_DIR" ||
     ! rollback_git_checkout "$MIGRATION_BACKUP_DIR" apply; then
    err "无法核实原数据库或 Git 状态，控制面保持停止；请检查 ${MIGRATION_BACKUP_DIR}"
    return 1
  fi
  restore_rollback_configuration "$MIGRATION_BACKUP_DIR" "$MODE" "$GEMINI_PG_SYNCED" || return 1
  start_control_plane "$MODE" "$BG_ACTIVE" 1 || {
    err "原 SQLite 控制面恢复失败；请检查 ${MIGRATION_BACKUP_DIR}"; return 1;
  }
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

do_rollback() {
  local mode latest_backup_dir port bg_active
  BACKUP_ROOT="$(resolve_host_data_dir)/backups"
  mode="$(detect_mode)"
  bg_active="$(detect_bluegreen_active)"
  latest_backup_dir="$(select_rollback_backup)" || return 1
  verify_rollback_sqlite "$latest_backup_dir" || return 1
  rollback_git_checkout "$latest_backup_dir" verify || return 1
  info "开始回滚到 SQLite（模式=${mode}${bg_active:+/bluegreen:${bg_active}}，保留 PostgreSQL 数据以便排障）..."

  stop_control_plane "$mode" "$bg_active" || {
    err "无法停止控制面，配置保持不变"; return 1;
  }
  # Recheck after stopping: another writer may have changed the source since preflight.
  if ! verify_rollback_sqlite "$latest_backup_dir" ||
     ! rollback_git_checkout "$latest_backup_dir" apply; then
    err "回滚检查失败，配置保持不变、控制面保持停止，请人工检查后恢复服务"
    return 1
  fi
  restore_rollback_configuration "$latest_backup_dir" "$mode" || return 1

  # Rollback to SQLite must NEVER depend on PG/Redis containers.
  start_control_plane "$mode" "$bg_active" 1

  port="$(resolve_control_plane_port "$mode")"
  for _ in $(seq 1 30); do
    if curl -fsS --noproxy '*' "http://127.0.0.1:${port}/health" >/dev/null 2>&1; then
      ok "回滚完成，控制面已切回 SQLite 并通过健康检查！(http://127.0.0.1:${port}/health)"
      exit 0
    fi
    sleep 2
  done
  err "回滚后控制面探活超时 (http://127.0.0.1:${port}/health)，请检查日志"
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

HOST_DATA_DIR="$(resolve_host_data_dir)"
BACKUP_ROOT="${HOST_DATA_DIR}/backups"
MODE="$(detect_mode)"
BG_ACTIVE="$(detect_bluegreen_active)"
RESOLVED_PG_RUNTIME="$(resolve_pg_runtime "$MODE")"
SRC_SQLITE="$(resolve_sqlite_path "$MODE")"
STAMP="$(date -u +%Y%m%dT%H%M%SZ)"
MIGRATION_BACKUP_DIR="${BACKUP_ROOT}/pre-pg-migration-${STAMP}"

info "部署模式: ${MODE}${BG_ACTIVE:+ (bluegreen:${BG_ACTIVE})} | PG 运行方式: ${RESOLVED_PG_RUNTIME} | 安装目录: ${INSTALL_DIR}"

# ---------------------------------------------------------------------------
# Phase 0: Complete Dependency Preflight & Auto-Install (ZERO downtime)
# ---------------------------------------------------------------------------
ensure_base_host_deps

if [ "$RESOLVED_PG_RUNTIME" = "docker" ] || [ "$MODE" = "docker" ]; then
  ensure_docker_runtime
elif [ "$RESOLVED_PG_RUNTIME" = "native" ]; then
  ensure_native_pg_redis_deps
fi

# Releases after v2.0.253 ship no Node and cannot migrate SQLite. Every route into a migration
# (install.sh, install-pg.sh, db-migrate, older installers that fetched this script) passes here,
# before anything is stopped or changed. Nothing jumps to v2.0.251 on its own.
refuse_node_free_target() {
  local install="curl -sSL https://raw.githubusercontent.com/${GITHUB_REPO}/main/deploy/install.sh | sudo bash -s --"
  err "$1不含 Node，不能直接迁移 SQLite（控制面没有停止，数据库和镜像标签没有改动）。请分两步："
  info "  1) $2"
  info "  2) 迁移完成后: $install upgrade"
  exit 1
}

if [ "$MODE" = "systemd" ]; then
  if [ ! -f "$(resolve_host_pg_module config.mjs)" ]; then
    refuse_node_free_target "${INSTALL_DIR} 里的代码" \
      "把代码切到 v2.0.251，按该版本的 docs/POSTGRES_MIGRATION.md 完成迁移"
  fi
elif migrator_compose_cmd run --rm --no-deps -T --entrypoint sh "$SERVICE_NAME" -c \
  '[ ! -f /opt/vm2api/image-bin/node-free ] || echo vm2api-node-free' 2>/dev/null </dev/null |
  grep -qx vm2api-node-free; then
  refuse_node_free_target "目标控制面镜像" \
    "curl -sSL https://raw.githubusercontent.com/${GITHUB_REPO}/main/deploy/install.sh | sudo bash -s -- upgrade --migrate-pg --version v2.0.251"
fi

# Determine migrator runner (host Node vs Docker image) BEFORE stopping anything!
MIGRATOR_RUNNER=""
if [ "$MODE" = "systemd" ]; then
  ensure_host_node_pg_deps "$MODE"
  MIGRATOR_RUNNER="host"
elif [ -f "$(resolve_host_migrator_script)" ] && [ -f "$(resolve_host_pg_module config.mjs)" ] && node_supports_sqlite; then
  if host_has_pg_npm_deps; then
    MIGRATOR_RUNNER="host"
    ok "将使用宿主机 Node 运行时（pg + ioredis + node:sqlite 已就绪）"
  elif [ -f "${INSTALL_DIR}/package.json" ] && [ "$AUTO_INSTALL_DEPS" = 1 ] && command -v npm >/dev/null 2>&1 && ! [ -f "${INSTALL_DIR}/docker-compose.yml" ]; then
    ensure_host_node_pg_deps "$MODE"
    MIGRATOR_RUNNER="host"
  else
    verify_docker_migrator_image
    MIGRATOR_RUNNER="docker"
  fi
else
  verify_docker_migrator_image
  MIGRATOR_RUNNER="docker"
fi

if [ "$CHECK_DEPS_ONLY" = 1 ]; then
  echo ""
  ok "全部依赖检查通过！（模式=${MODE}，PG运行方式=${RESOLVED_PG_RUNTIME}，迁移执行器=${MIGRATOR_RUNNER}）"
  exit 0
fi

info "源 SQLite: ${SRC_SQLITE}"
if [ ! -f "$SRC_SQLITE" ]; then
  err "找不到源 SQLite 文件: ${SRC_SQLITE}"
  exit 1
fi

SRC_SIZE_BYTES="$(stat -c '%s' "$SRC_SQLITE" 2>/dev/null || stat -f '%z' "$SRC_SQLITE" 2>/dev/null || echo 0)"
SRC_SIZE_MB="$((SRC_SIZE_BYTES / 1048576))"
info "源 SQLite 大小: ${SRC_SIZE_MB} MiB"

if [ "$SKIP_DISK_CHECK" = 0 ]; then
  DISK_CHECK_DIR="${HOST_DATA_DIR}"
  [ -d "$DISK_CHECK_DIR" ] || DISK_CHECK_DIR="${INSTALL_DIR}"
  [ -d "$DISK_CHECK_DIR" ] || DISK_CHECK_DIR="$(dirname "$SRC_SQLITE")"
  AVAIL_KB="$(df -Pk "$DISK_CHECK_DIR" 2>/dev/null | awk 'NR==2{print $4}' || echo 0)"
  AVAIL_MB="$((AVAIL_KB / 1024))"
  NEED_MB="$((SRC_SIZE_MB * 2 + 512))"
  if [ "$EXTERNAL_PG" = 1 ]; then
    NEED_MB="$((SRC_SIZE_MB + 256))"
  fi
  info "目标磁盘可用空间: ${AVAIL_MB} MiB（建议至少 ${NEED_MB} MiB）"
  if [ "$AVAIL_MB" -lt "$NEED_MB" ]; then
    err "磁盘空间不足（剩余 ${AVAIL_MB} MiB < 建议 ${NEED_MB} MiB）。清理空间或传 --skip-disk-check 强制继续。"
    exit 1
  fi
fi

# Resolve PostgreSQL & Redis target credentials, ports (with conflict detection), and DSNs
PG_CONTAINER_NAME="$(env_get VM2API_PG_CONTAINER_NAME)"
PG_CONTAINER_NAME="${PG_CONTAINER_NAME:-vm2api-postgres}"
REDIS_CONTAINER_NAME="$(env_get VM2API_REDIS_CONTAINER_NAME)"
REDIS_CONTAINER_NAME="${REDIS_CONTAINER_NAME:-vm2api-redis}"
REDIS_STATE_CONTAINER_NAME="$(env_get VM2API_REDIS_STATE_CONTAINER_NAME)"
REDIS_STATE_CONTAINER_NAME="${REDIS_STATE_CONTAINER_NAME:-vm2api-redis-state}"
REDIS_STATE_DISABLED_FLAG="$(env_get VM2API_REDIS_STATE_DISABLED)"

if [ "$EXTERNAL_PG" = 1 ]; then
  TARGET_DSN="$DATABASE_URL_ARG"
  info "目标 PostgreSQL: 外部/云端数据库（跳过本地 PG）"
else
  if [ -z "$PG_PORT" ]; then
    PG_PORT="$(env_get VM2API_PG_PORT)"
  fi
  PG_PORT="${PG_PORT:-5432}"
  PG_PORT="$(resolve_safe_local_port "PostgreSQL" "$PG_PORT" "$PG_PORT_EXPLICIT" "$PG_CONTAINER_NAME" 5433 5460 "$RESOLVED_PG_RUNTIME")"
  PG_USER="$(env_get POSTGRES_USER)"
  PG_USER="${PG_USER:-vm2api}"
  PG_DB="$(env_get POSTGRES_DB)"
  PG_DB="${PG_DB:-vm2api}"
  PG_PASSWORD="$(env_get POSTGRES_PASSWORD)"
  if [ -z "$PG_PASSWORD" ]; then
    PG_PASSWORD="$(gen_secret)"
  fi
  TARGET_DSN="postgresql://$(url_encode "$PG_USER"):$(url_encode "$PG_PASSWORD")@127.0.0.1:${PG_PORT}/$(url_encode "$PG_DB")?sslmode=disable"
  info "目标 PostgreSQL: 本地(${RESOLVED_PG_RUNTIME}) 127.0.0.1:${PG_PORT}/${PG_DB}"
fi

if [ "$NO_REDIS" = 1 ]; then
  TARGET_REDIS_URL=""
  info "目标缓存: L1 + PostgreSQL LISTEN/NOTIFY（已禁用 Redis）"
elif [ -n "$REDIS_URL_ARG" ]; then
  TARGET_REDIS_URL="$REDIS_URL_ARG"
  info "目标缓存: L1 + 外部 Redis"
else
  if [ -z "$REDIS_PORT" ]; then
    REDIS_PORT="$(env_get VM2API_REDIS_PORT)"
  fi
  REDIS_PORT="${REDIS_PORT:-6379}"
  REDIS_PORT="$(resolve_safe_local_port "Redis" "$REDIS_PORT" "$REDIS_PORT_EXPLICIT" "$REDIS_CONTAINER_NAME" 6380 6409 "$RESOLVED_PG_RUNTIME")"
  REDIS_PASSWORD="$(env_get REDIS_PASSWORD)"
  if [ -z "$REDIS_PASSWORD" ]; then
    REDIS_PASSWORD="$(gen_secret)"
  fi
  TARGET_REDIS_URL="redis://:$(url_encode "$REDIS_PASSWORD")@127.0.0.1:${REDIS_PORT}/0"
  REDIS_STATE_PORT=""
  if [ "$RESOLVED_PG_RUNTIME" = "docker" ] && [ "$REDIS_STATE_DISABLED_FLAG" != "1" ] && [ "$REDIS_STATE_DISABLED_FLAG" != "true" ]; then
    REDIS_STATE_PORT="$(env_get VM2API_REDIS_STATE_PORT)"
    REDIS_STATE_PORT="${REDIS_STATE_PORT:-6380}"
    if [ "$REDIS_STATE_PORT" = "$REDIS_PORT" ]; then
      REDIS_STATE_PORT="6381"
    fi
    REDIS_STATE_PORT="$(resolve_safe_local_port "Redis-State" "$REDIS_STATE_PORT" 0 "$REDIS_STATE_CONTAINER_NAME" 6380 6409 "$RESOLVED_PG_RUNTIME")"
    info "目标缓存: L1 + 本地(docker) 双 Redis（cache 127.0.0.1:${REDIS_PORT}, state 127.0.0.1:${REDIS_STATE_PORT}）"
  else
    info "目标缓存: L1 + 本地(${RESOLVED_PG_RUNTIME}) Redis 127.0.0.1:${REDIS_PORT}"
  fi
fi

# External target pre-flight probe + zero-downtime SQLite schema/hazard preflight BEFORE stopping control plane
if [ "$EXTERNAL_PG" = 1 ]; then
  probe_pg_connectivity "$TARGET_DSN" "$MIGRATOR_RUNNER"
  run_sqlite_preflight "$MIGRATOR_RUNNER" "$SRC_SQLITE" "$TARGET_DSN" 1
else
  run_sqlite_preflight "$MIGRATOR_RUNNER" "$SRC_SQLITE" "" 1
fi
if [ -n "$REDIS_URL_ARG" ] && [ "$NO_REDIS" = 0 ]; then
  probe_redis_connectivity "$TARGET_REDIS_URL" "$MIGRATOR_RUNNER"
fi

if [ "$PREFLIGHT_ONLY" = 1 ]; then
  echo ""
  ok "[PREFLIGHT] 零停机 SQLite 结构/约束与依赖预检全部通过！"
  exit 0
fi

if [ "$DRY_RUN" = 1 ]; then
  local_redis_note=""
  [ "$NO_REDIS" = 1 ] && local_redis_note="（无 Redis）"
  echo ""
  ok "[DRY-RUN] 全部依赖、SQLite 预扫与预检通过！拟执行步骤："
  echo "  1. 备份 ${SRC_SQLITE} 及 .env 到 ${MIGRATION_BACKUP_DIR}"
  echo "  2. 准备并校验 PostgreSQL（${RESOLVED_PG_RUNTIME}）${local_redis_note}"
  echo "  3. 仅停止控制面（${MODE}${BG_ACTIVE:+/bluegreen:${BG_ACTIVE}}），保持全部 kin-* 槽位运行"
  echo "  4. 使用 ${MIGRATOR_RUNNER} 执行器流式迁移全部表并运行 --verify + --rollup"
  echo "  5. 切换配置为 VM2API_DB_DRIVER=postgres 并重启控制面验证 http://127.0.0.1:$(resolve_control_plane_port "$MODE")/health 与 /api/panel/database/metrics"
  exit 0
fi

if [ "$ASSUME_YES" != 1 ] && [ -e /dev/tty ]; then
  echo ""
  warn "即将短暂停机控制面以完成一致性数据迁移（运行中的 kin-* 槽位不受影响）。"
  printf "确认继续切换至 PostgreSQL？[y/N] " >/dev/tty
  read -r ans </dev/tty || true
  case "$ans" in
    y|Y|yes|YES) ;;
    *) info "已取消"; exit 0 ;;
  esac
fi

mkdir -p "$BACKUP_ROOT"
mkdir -m 700 "$MIGRATION_BACKUP_DIR"
: >"${MIGRATION_BACKUP_DIR}/snapshot-incomplete"
chmod 700 "$MIGRATION_BACKUP_DIR" || true

# Persist PG/Redis credentials into .env BEFORE starting local PG/Redis
if [ -f "$ENV_FILE" ]; then
  cp -f "$ENV_FILE" "${MIGRATION_BACKUP_DIR}/.env.bak"
  chmod 600 "${MIGRATION_BACKUP_DIR}/.env.bak" || true
else
  : >"${MIGRATION_BACKUP_DIR}/.env.absent"
fi
snapshot_rollback_metadata "$MIGRATION_BACKUP_DIR" "$MODE"
if [ "$EXTERNAL_PG" = 0 ]; then
  env_set POSTGRES_USER "$PG_USER"
  env_set POSTGRES_PASSWORD "$PG_PASSWORD"
  env_set POSTGRES_DB "$PG_DB"
  env_set VM2API_PG_PORT "$PG_PORT"
fi
if [ "$NO_REDIS" = 0 ] && [ -z "$REDIS_URL_ARG" ]; then
  env_set REDIS_PASSWORD "$REDIS_PASSWORD"
  env_set VM2API_REDIS_PORT "$REDIS_PORT"
  if [ -n "${REDIS_STATE_PORT:-}" ]; then
    env_set VM2API_REDIS_STATE_PORT "$REDIS_STATE_PORT"
  fi
fi
if [ "$LOCAL_DATA" = 1 ]; then
  if [ -n "$PG_DATA_DIR_ARG" ]; then
    env_set VM2API_PG_DATA_DIR "$PG_DATA_DIR_ARG"
  elif [ "$HOST_DATA_DIR" != "${INSTALL_DIR}/data" ] && [ -z "$(env_get VM2API_PG_DATA_DIR)" ]; then
    env_set VM2API_PG_DATA_DIR "./.local/arm64/data/postgres"
  fi
  if [ -n "$REDIS_DATA_DIR_ARG" ]; then
    env_set VM2API_REDIS_DATA_DIR "$REDIS_DATA_DIR_ARG"
    if [ -n "${REDIS_STATE_PORT:-}" ] && [ -z "$(env_get VM2API_REDIS_STATE_DATA_DIR)" ]; then
      env_set VM2API_REDIS_STATE_DATA_DIR "${REDIS_DATA_DIR_ARG%/}-state"
    fi
  elif [ "$HOST_DATA_DIR" != "${INSTALL_DIR}/data" ] && [ -z "$(env_get VM2API_REDIS_DATA_DIR)" ]; then
    env_set VM2API_REDIS_DATA_DIR "./.local/arm64/data/redis"
    if [ -n "${REDIS_STATE_PORT:-}" ] && [ -z "$(env_get VM2API_REDIS_STATE_DATA_DIR)" ]; then
      env_set VM2API_REDIS_STATE_DATA_DIR "./.local/arm64/data/redis-state"
    fi
  fi
  if [ "$RESOLVED_PG_RUNTIME" = "docker" ]; then
    ensure_compose_file_includes "docker-compose.local.yml"
  fi
fi

# Start local PostgreSQL (+ optional Redis) and verify readiness BEFORE stopping control plane!
start_local_pg_redis() {
  if [ "$RESOLVED_PG_RUNTIME" = "native" ]; then
    provision_native_pg_redis
    return 0
  fi

  local pg_cid="" redis_cid="" pg_ready=0 redis_ready=0
  if [ "$EXTERNAL_PG" = 0 ]; then
    info "启动本地 PostgreSQL 容器 (${PG_CONTAINER_NAME} on 127.0.0.1:${PG_PORT})..."
    if compose_has_service postgres; then
      compose_cmd pull postgres >/dev/null 2>&1 || true
      compose_cmd up -d postgres
    else
      local need_create_pg=0
      if ! docker ps -a --format '{{.Names}}' | grep -qx "$PG_CONTAINER_NAME"; then
        need_create_pg=1
      else
        local pg_running pg_mapped_port
        pg_running="$(docker inspect -f '{{.State.Running}}' "$PG_CONTAINER_NAME" 2>/dev/null || echo false)"
        pg_mapped_port="$(docker inspect -f '{{(index (index .HostConfig.PortBindings "5432/tcp") 0).HostPort}}' "$PG_CONTAINER_NAME" 2>/dev/null || true)"
        if [ "$pg_running" != "true" ] && [ -n "$pg_mapped_port" ] && [ "$pg_mapped_port" != "$PG_PORT" ]; then
          warn "已停止的容器 ${PG_CONTAINER_NAME} 端口映射(${pg_mapped_port})与目标端口(${PG_PORT})不一致，重建容器（保留数据目录）..."
          docker rm "$PG_CONTAINER_NAME" >/dev/null
          need_create_pg=1
        fi
      fi
      if [ "$need_create_pg" = 1 ]; then
        local pg_host_dir="${PG_DATA_DIR_ARG:-${HOST_DATA_DIR}/postgres}"
        mkdir -p "$pg_host_dir"
        env -u DOCKER_DEFAULT_PLATFORM docker run -d --name "$PG_CONTAINER_NAME" --restart unless-stopped \
          --shm-size "${PG_SHM_SIZE:-256mb}" \
          -e POSTGRES_USER="$PG_USER" \
          -e POSTGRES_PASSWORD="$PG_PASSWORD" \
          -e POSTGRES_DB="$PG_DB" \
          -e PGDATA=/var/lib/postgresql/data \
          -p "127.0.0.1:${PG_PORT}:5432" \
          -v "${pg_host_dir}:/var/lib/postgresql/data" \
          --health-cmd "pg_isready -U ${PG_USER} -d ${PG_DB}" \
          --health-interval 5s --health-timeout 5s --health-retries 12 \
          postgres:18-alpine \
          -c max_connections="${PG_MAX_CONNECTIONS:-200}" \
          -c shared_buffers="${PG_SHARED_BUFFERS:-256MB}" \
          -c effective_cache_size="${PG_EFFECTIVE_CACHE_SIZE:-768MB}" \
          -c work_mem="${PG_WORK_MEM:-16MB}" \
          -c maintenance_work_mem="${PG_MAINTENANCE_WORK_MEM:-128MB}" \
          -c wal_buffers="${PG_WAL_BUFFERS:-16MB}" \
          -c wal_compression="${PG_WAL_COMPRESSION:-lz4}" \
          -c checkpoint_completion_target="${PG_CHECKPOINT_COMPLETION_TARGET:-0.9}" \
          -c max_wal_size="${PG_MAX_WAL_SIZE:-1GB}" \
          -c idle_in_transaction_session_timeout="${PG_IDLE_IN_TX_TIMEOUT_MS:-60000}" \
          -c random_page_cost="${PG_RANDOM_PAGE_COST:-1.1}" \
          -c io_method="${PG_IO_METHOD:-worker}" \
          -c io_workers="${PG_IO_WORKERS:-4}" \
          -c log_min_duration_statement="${PG_LOG_MIN_DURATION_MS:-200}" \
          -c autovacuum_vacuum_insert_scale_factor="${PG_AUTOVACUUM_INSERT_SCALE_FACTOR:-0.05}" \
          -c shared_preload_libraries=pg_stat_statements \
          -c pg_stat_statements.max=5000 \
          -c pg_stat_statements.track=top
      else
        docker start "$PG_CONTAINER_NAME" >/dev/null
      fi
    fi

    info "等待 PostgreSQL 就绪..."
    for _ in $(seq 1 45); do
      pg_cid="$(resolve_exact_container_id postgres "$PG_CONTAINER_NAME")"
      if [ -n "$pg_cid" ] && docker exec "$pg_cid" pg_isready -U "$PG_USER" -d "$PG_DB" >/dev/null 2>&1; then
        pg_ready=1
        break
      fi
      sleep 2
    done
    if [ "$pg_ready" != 1 ]; then
      err "本地 PostgreSQL 容器在 90 秒内未就绪！（控制面尚未停止，零停机中止）"
      [ -n "$pg_cid" ] && docker logs --tail 30 "$pg_cid" >&2 || true
      exit 1
    fi
    ok "本地 PostgreSQL 容器已就绪"
  fi

  if [ "$NO_REDIS" = 0 ] && [ -z "$REDIS_URL_ARG" ]; then
    info "启动本地 Redis 容器 (${REDIS_CONTAINER_NAME} on 127.0.0.1:${REDIS_PORT})..."
    if compose_has_service redis; then
      compose_cmd pull redis >/dev/null 2>&1 || true
      compose_cmd up -d redis
    else
      local need_create_redis=0
      if ! docker ps -a --format '{{.Names}}' | grep -qx "$REDIS_CONTAINER_NAME"; then
        need_create_redis=1
      else
        local r_running r_mapped_port
        r_running="$(docker inspect -f '{{.State.Running}}' "$REDIS_CONTAINER_NAME" 2>/dev/null || echo false)"
        r_mapped_port="$(docker inspect -f '{{(index (index .HostConfig.PortBindings "6379/tcp") 0).HostPort}}' "$REDIS_CONTAINER_NAME" 2>/dev/null || true)"
        if [ "$r_running" != "true" ] && [ -n "$r_mapped_port" ] && [ "$r_mapped_port" != "$REDIS_PORT" ]; then
          warn "已停止的容器 ${REDIS_CONTAINER_NAME} 端口映射(${r_mapped_port})与目标端口(${REDIS_PORT})不一致，重建容器（保留数据目录）..."
          docker rm "$REDIS_CONTAINER_NAME" >/dev/null
          need_create_redis=1
        fi
      fi
      if [ "$need_create_redis" = 1 ]; then
        local redis_host_dir="${REDIS_DATA_DIR_ARG:-${HOST_DATA_DIR}/redis}"
        mkdir -p "$redis_host_dir"
        env -u DOCKER_DEFAULT_PLATFORM docker run -d --name "$REDIS_CONTAINER_NAME" --restart unless-stopped \
          -p "127.0.0.1:${REDIS_PORT}:6379" \
          -v "${redis_host_dir}:/data" \
          --health-cmd "redis-cli -a \"${REDIS_PASSWORD}\" --no-auth-warning ping | grep -q PONG" \
          --health-interval 5s --health-timeout 5s --health-retries 10 \
          redis:8-alpine redis-server --appendonly "${REDIS_CACHE_APPENDONLY:-no}" --maxmemory "${REDIS_MAXMEMORY:-256mb}" --maxmemory-policy "${REDIS_MAXMEMORY_POLICY:-volatile-lru}" --requirepass "$REDIS_PASSWORD"
      else
        docker start "$REDIS_CONTAINER_NAME" >/dev/null
      fi
    fi

    for _ in $(seq 1 25); do
      redis_cid="$(resolve_exact_container_id redis "$REDIS_CONTAINER_NAME")"
      if [ -n "$redis_cid" ] && docker exec "$redis_cid" redis-cli -a "$REDIS_PASSWORD" --no-auth-warning ping 2>/dev/null | grep -qx PONG; then
        redis_ready=1
        break
      fi
      sleep 1
    done
    if [ "$redis_ready" = 1 ]; then
      ok "本地 Redis 容器已就绪（PONG）"
    else
      warn "本地 Redis 容器探活超时（vm2api 启动时将自动降级为 L1 + PG LISTEN/NOTIFY）"
      [ -n "$redis_cid" ] && docker logs --tail 15 "$redis_cid" >&2 || true
    fi

    if [ -n "${REDIS_STATE_PORT:-}" ]; then
      local redis_state_cid="" redis_state_ready=0
      info "启动本地 Redis-State 容器 (${REDIS_STATE_CONTAINER_NAME} on 127.0.0.1:${REDIS_STATE_PORT})..."
      if compose_has_service redis-state; then
        compose_cmd pull redis-state >/dev/null 2>&1 || true
        compose_cmd up -d redis-state
      else
        local need_create_redis_state=0
        if ! docker ps -a --format '{{.Names}}' | grep -qx "$REDIS_STATE_CONTAINER_NAME"; then
          need_create_redis_state=1
        else
          local rs_running rs_mapped_port
          rs_running="$(docker inspect -f '{{.State.Running}}' "$REDIS_STATE_CONTAINER_NAME" 2>/dev/null || echo false)"
          rs_mapped_port="$(docker inspect -f '{{(index (index .HostConfig.PortBindings "6379/tcp") 0).HostPort}}' "$REDIS_STATE_CONTAINER_NAME" 2>/dev/null || true)"
          if [ "$rs_running" != "true" ] && [ -n "$rs_mapped_port" ] && [ "$rs_mapped_port" != "$REDIS_STATE_PORT" ]; then
            warn "已停止的容器 ${REDIS_STATE_CONTAINER_NAME} 端口映射(${rs_mapped_port})与目标端口(${REDIS_STATE_PORT})不一致，重建容器（保留数据目录）..."
            docker rm "$REDIS_STATE_CONTAINER_NAME" >/dev/null
            need_create_redis_state=1
          fi
        fi
        if [ "$need_create_redis_state" = 1 ]; then
          local redis_state_host_dir
          redis_state_host_dir="$(env_get VM2API_REDIS_STATE_DATA_DIR)"
          redis_state_host_dir="${redis_state_host_dir:-${HOST_DATA_DIR}/redis-state}"
          mkdir -p "$redis_state_host_dir"
          env -u DOCKER_DEFAULT_PLATFORM docker run -d --name "$REDIS_STATE_CONTAINER_NAME" --restart unless-stopped \
            -p "127.0.0.1:${REDIS_STATE_PORT}:6379" \
            -v "${redis_state_host_dir}:/data" \
            --health-cmd "redis-cli -a \"${REDIS_PASSWORD}\" --no-auth-warning ping | grep -q PONG" \
            --health-interval 5s --health-timeout 5s --health-retries 10 \
            redis:8-alpine redis-server --appendonly yes --maxmemory "${REDIS_STATE_MAXMEMORY:-256mb}" --maxmemory-policy "noeviction" --requirepass "$REDIS_PASSWORD"
        else
          docker start "$REDIS_STATE_CONTAINER_NAME" >/dev/null
        fi
      fi

      for _ in $(seq 1 25); do
        redis_state_cid="$(resolve_exact_container_id redis-state "$REDIS_STATE_CONTAINER_NAME")"
        if [ -n "$redis_state_cid" ] && docker exec "$redis_state_cid" redis-cli -a "$REDIS_PASSWORD" --no-auth-warning ping 2>/dev/null | grep -qx PONG; then
          redis_state_ready=1
          break
        fi
        sleep 1
      done
      if [ "$redis_state_ready" = 1 ]; then
        ok "本地 Redis-State 容器已就绪（PONG）"
      else
        warn "本地 Redis-State 容器探活超时（将自动回退复用主 Redis）"
        [ -n "$redis_state_cid" ] && docker logs --tail 15 "$redis_state_cid" >&2 || true
      fi
    fi
  fi
}

if [ "$EXTERNAL_PG" = 0 ] || { [ "$NO_REDIS" = 0 ] && [ -z "$REDIS_URL_ARG" ]; }; then
  start_local_pg_redis
fi

# Verify end-to-end local PG authentication & SQL query BEFORE stopping live control plane!
# (External PG was already probed above prior to confirmation.)
if [ "$EXTERNAL_PG" = 0 ]; then
  probe_pg_connectivity "$TARGET_DSN" "$MIGRATOR_RUNNER"
fi

# ---------------------------------------------------------------------------
# Phase 1: Stop control plane cleanly (short cutover window; kin-* untouched)
# ---------------------------------------------------------------------------
info "停止 vm2api 控制面（保留全部 kin-* 槽位继续运行）..."
stop_control_plane "$MODE" "$BG_ACTIVE"

# One EXIT trap also covers explicit exits and failures inside functions.
MIGRATION_COMMITTED=0
trap cleanup_on_failure EXIT

# Flush WAL cleanly if present so backup snapshot is self-contained (works even on Docker-only hosts)
flush_sqlite_wal "$SRC_SQLITE" "$MIGRATOR_RUNNER"

# Offline SQLite catch-up for legacy schemas (< 084) before streaming migration
if [ "$NEED_SQLITE_CATCHUP" = 1 ]; then
  run_offline_sqlite_catchup "$SRC_SQLITE" "$MIGRATION_BACKUP_DIR" "$MIGRATOR_RUNNER" "$MODE"
  run_sqlite_preflight "$MIGRATOR_RUNNER" "$SRC_SQLITE" "$([ "$EXTERNAL_PG" = 1 ] && echo "$TARGET_DSN" || true)" 0
fi

# Consistent SQLite backup snapshot (copy db + wal + shm)
info "备份原 SQLite 数据库到 ${MIGRATION_BACKUP_DIR}/ ..."
cp -a "$SRC_SQLITE" "${MIGRATION_BACKUP_DIR}/kin.db"
[ ! -f "${SRC_SQLITE}-wal" ] || cp -a "${SRC_SQLITE}-wal" "${MIGRATION_BACKUP_DIR}/kin.db-wal"
[ ! -f "${SRC_SQLITE}-shm" ] || cp -a "${SRC_SQLITE}-shm" "${MIGRATION_BACKUP_DIR}/kin.db-shm"
chmod 600 "${MIGRATION_BACKUP_DIR}/kin.db"* 2>/dev/null || true
record_rollback_sqlite "$SRC_SQLITE" "$MIGRATION_BACKUP_DIR"
rm -f "${MIGRATION_BACKUP_DIR}/snapshot-incomplete"
ok "原 SQLite 备份完成"

# ---------------------------------------------------------------------------
# Phase 2: Streaming full migration + --verify + --rollup
# ---------------------------------------------------------------------------
MIGRATE_FLAGS=(--verify --rollup)
[ "$TRUNCATE_TARGET" = 1 ] && MIGRATE_FLAGS+=(--truncate)
[ "$SKIP_DEBUG" = 1 ] && MIGRATE_FLAGS+=(--skip-debug)

info "执行流式全量迁移与一致性校验（执行器=${MIGRATOR_RUNNER}）..."
if [ "$MIGRATOR_RUNNER" = "host" ]; then
  node "$(resolve_host_migrator_script)" \
    --sqlite "$SRC_SQLITE" \
    --pg-url "$TARGET_DSN" \
    "${MIGRATE_FLAGS[@]}"
else
  # Docker image-only install: honor custom --sqlite path via read-only bind mount
  DEFAULT_SQLITE="${HOST_DATA_DIR}/kin.db"
  if [ "$SRC_SQLITE" = "$DEFAULT_SQLITE" ]; then
    migrator_compose_cmd run --rm --no-deps --entrypoint sh "$SERVICE_NAME" -c \
      'm=/opt/vm2api/legacy/scripts/migrate-sqlite-to-pg.mjs; [ -f "$m" ] || m=/opt/vm2api/scripts/migrate-sqlite-to-pg.mjs; exec node "$m" "$@"' \
      -- \
      --sqlite /opt/vm2api/data/kin.db \
      --pg-url "$TARGET_DSN" \
      "${MIGRATE_FLAGS[@]}"
  else
    SRC_DIR="$(cd "$(dirname "$SRC_SQLITE")" && pwd)"
    SRC_BASE="$(basename "$SRC_SQLITE")"
    migrator_compose_cmd run --rm --no-deps \
      -v "${SRC_DIR}:/tmp/vm2api-migrate-src:ro" \
      --entrypoint sh "$SERVICE_NAME" -c \
      'm=/opt/vm2api/legacy/scripts/migrate-sqlite-to-pg.mjs; [ -f "$m" ] || m=/opt/vm2api/scripts/migrate-sqlite-to-pg.mjs; exec node "$m" "$@"' \
      -- \
      --sqlite "/tmp/vm2api-migrate-src/${SRC_BASE}" \
      --pg-url "$TARGET_DSN" \
      "${MIGRATE_FLAGS[@]}"
  fi
fi
ok "数据迁移与一致性校验通过（0 差异）"

# ---------------------------------------------------------------------------
# Phase 3: Atomic config switch & restart
# ---------------------------------------------------------------------------
info "更新运行配置为 PostgreSQL..."
env_set VM2API_DB_DRIVER postgres
env_set DATABASE_URL "$TARGET_DSN"
if [ -n "$TARGET_REDIS_URL" ]; then
  env_set REDIS_URL "$TARGET_REDIS_URL"
  env_set VM2API_REDIS_DISABLED 0
else
  env_set VM2API_REDIS_DISABLED 1
fi
if [ -n "$TARGET_IMAGE_TAG_ARG" ]; then
  env_set VM2API_IMAGE_TAG "$TARGET_IMAGE_TAG_ARG"
fi
if [ -f "$ENV_FILE" ] && grep -q '^VM2API_LEGACY_SQLITE_PIN=' "$ENV_FILE" 2>/dev/null; then
  sed -i '/^VM2API_LEGACY_SQLITE_PIN=/d' "$ENV_FILE" 2>/dev/null || true
fi

USE_NO_DEPS=0
if [ "$EXTERNAL_PG" = 1 ] || [ "$NO_REDIS" = 1 ] || [ -n "$REDIS_URL_ARG" ] || [ "$RESOLVED_PG_RUNTIME" = "native" ] || ! compose_has_service postgres; then
  USE_NO_DEPS=1
fi

if [ "$MODE" = "systemd" ]; then
  # Write credentials to a 0600 EnvironmentFile rather than inline Environment= lines:
  # avoids systemd %-specifier expansion on URL-encoded passwords and hides secrets from `systemctl cat`.
  local_tmp_pg_env="$(mktemp "${SYSTEMD_PG_ENV_FILE}.XXXXXX")"
  {
    printf '# Managed by deploy/replace-db-to-pg.sh (%s)\n' "$STAMP"
    printf 'VM2API_DB_DRIVER=postgres\n'
    printf 'DATABASE_URL=%s\n' "$TARGET_DSN"
    if [ -n "$TARGET_REDIS_URL" ]; then
      printf 'REDIS_URL=%s\n' "$TARGET_REDIS_URL"
      if [ -n "${REDIS_STATE_PORT:-}" ]; then
        printf 'REDIS_STATE_URL=redis://:%s@127.0.0.1:%s/0\n' "$(url_encode "$REDIS_PASSWORD")" "$REDIS_STATE_PORT"
      fi
      printf 'VM2API_REDIS_DISABLED=0\n'
    else
      printf 'VM2API_REDIS_DISABLED=1\n'
    fi
  } >"$local_tmp_pg_env"
  chmod 600 "$local_tmp_pg_env"
  mv -f "$local_tmp_pg_env" "$SYSTEMD_PG_ENV_FILE"

  mkdir -p "$SYSTEMD_DROPIN_DIR"
  {
    printf '# Managed by deploy/replace-db-to-pg.sh (%s)\n' "$STAMP"
    if [ "$EXTERNAL_PG" = 0 ]; then
      printf '[Unit]\n'
      if [ "$RESOLVED_PG_RUNTIME" = "docker" ]; then
        printf 'After=docker.service\n'
      else
        printf 'After=postgresql.service redis-server.service\n'
      fi
    fi
    printf '[Service]\n'
    printf 'EnvironmentFile=%s\n' "$SYSTEMD_PG_ENV_FILE"
  } >"$SYSTEMD_DROPIN_FILE"
  chmod 644 "$SYSTEMD_DROPIN_FILE"
  systemctl daemon-reload
fi

start_control_plane "$MODE" "$BG_ACTIVE" "$USE_NO_DEPS"

# ---------------------------------------------------------------------------
# Phase 4: Verify live /health and /api/panel/database/metrics
# ---------------------------------------------------------------------------
PORT_VAL="$(resolve_control_plane_port "$MODE")"
info "等待控制面就绪 (http://127.0.0.1:${PORT_VAL}/health)..."
HEALTH_OK=0
for _ in $(seq 1 45); do
  if curl -fsS --noproxy '*' "http://127.0.0.1:${PORT_VAL}/health" >/dev/null 2>&1; then
    HEALTH_OK=1
    break
  fi
  sleep 2
done
if [ "$HEALTH_OK" != 1 ]; then
  err "控制面健康检查超时 (http://127.0.0.1:${PORT_VAL}/health)"
  false
fi
wait_panel_ready "$PORT_VAL"

API_KEY_VAL="$(resolve_api_key "$MODE")"
if [ -n "$API_KEY_VAL" ]; then
  METRICS_JSON="$(curl -fsS --noproxy '*' -H "Authorization: Bearer ${API_KEY_VAL}" "http://127.0.0.1:${PORT_VAL}/api/panel/database/metrics" 2>/dev/null || true)"
  if [ -z "$METRICS_JSON" ]; then
    err "无法获取 /api/panel/database/metrics 以验证 PostgreSQL 引擎状态"
    false
  fi
  if command -v python3 >/dev/null 2>&1; then
    printf '%s' "$METRICS_JSON" | python3 -c '
import json, sys
d = json.load(sys.stdin).get("data") or {}
db = d.get("database") or {}
cache = d.get("cache") or {}
print("已验证运行引擎: engine=%s ok=%s pg_version=%s cache_mode=%s" % (db.get("engine"), db.get("ok"), db.get("pg_version"), cache.get("mode")))
if db.get("engine") != "postgres" or not db.get("ok"):
    raise SystemExit(1)
'
  elif command -v node >/dev/null 2>&1; then
    printf '%s' "$METRICS_JSON" | node -e '
const d = (JSON.parse(require("node:fs").readFileSync(0, "utf8")).data) || {};
const db = d.database || {};
const cache = d.cache || {};
console.log(`已验证运行引擎: engine=${db.engine} ok=${db.ok} pg_version=${db.pg_version} cache_mode=${cache.mode}`);
if (db.engine !== "postgres" || !db.ok) process.exit(1);
'
  fi
fi

sync_gemini_postgres_env "$TARGET_DSN" "$MIGRATION_BACKUP_DIR"

MIGRATION_COMMITTED=1
trap - EXIT
echo ""
ok "PostgreSQL 替换切换全部完成！"
info "原 SQLite 备份保留在: ${MIGRATION_BACKUP_DIR}/"
info "如需回滚到 SQLite:   sudo bash ${INSTALL_DIR}/deploy/replace-db-to-pg.sh --rollback"
