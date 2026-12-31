#!/usr/bin/env bash
#
# vm2api 一键安装 / 更新
# 更新流程：
#   查 GitHub Release → 停服务 → 换版本 → 保留配置 → 拉起。
#
# 安装:
#   curl -sSL https://raw.githubusercontent.com/dofastted/vm2api/main/deploy/install.sh | sudo bash
# 更新:
#   curl -sSL https://raw.githubusercontent.com/dofastted/vm2api/main/deploy/install.sh | sudo bash -s -- upgrade
# 检查:
#   sudo bash /opt/vm2api/deploy/install.sh check
#
set -euo pipefail

if [ -z "${BASH_VERSION:-}" ]; then
  echo "请用 bash 运行（需要 bash 4+）" >&2
  exit 1
fi

RED='\033[0;31m'
GREEN='\033[0;32m'
YELLOW='\033[1;33m'
BLUE='\033[0;34m'
CYAN='\033[0;36m'
NC='\033[0m'

GITHUB_REPO="${VM2API_GITHUB_REPO:-dofastted/vm2api}"
SQLITE_LAST_TAG="${VM2API_SQLITE_LAST_TAG:-v1.5.160}"
PG_ONLY_MIN_VERSION="${VM2API_PG_ONLY_MIN_VERSION:-2.0.0}"
# Releases after LAST_NODE_RELEASE ship no Node, so they cannot run the SQLite migrator: an
# unmigrated host migrates at SQLITE_MIGRATE_TAG first, then upgrades.
LAST_NODE_RELEASE="v2.0.253"
SQLITE_MIGRATE_TAG="v2.0.251"
INSTALL_DIR="${VM2API_DIR:-/opt/vm2api}"
SERVICE_NAME="vm2api"
DEFAULT_PORT="${PORT:-8787}"
TARGET_VERSION=""
CRAG_TARGET_VERSION=""
DEFAULT_CLAUDE_CODE_VERSION="2.1.354"
ASSUME_YES=0
NO_START=0
SYNC_WRAP=1
FROM_SOURCE=0
DEFAULT_ADMIN_USER="admin"
# The old factory credential (#4436): only ever matched to rotate it away, never written.
LEGACY_PUBLIC_PASSWORD="123456"
WROTE_GENERATED_PASSWORD=0
HOST_ARCH=""
REQUESTED_ARCH=""
GEMINI_PAYLOAD_SOURCE=""
PREV_IMAGE_TAG=""
DB_DRIVER_ARG=""
DATABASE_URL_ARG=""
REDIS_URL_ARG=""
NO_REDIS=0
PG_PORT_ARG=""
REDIS_PORT_ARG=""
LOCAL_DATA=0
PG_DATA_DIR_ARG=""
REDIS_DATA_DIR_ARG=""
AUTO_MIGRATE=0
MIGRATE_PG_EXPLICIT=0
KEEP_SQLITE=0
AUTO_INSTALL_DEPS=1
PG_PORT_EXPLICIT=0
REDIS_PORT_EXPLICIT=0
APT_UPDATED=0
RECONCILE_DRY_RUN=0
RECONCILE_PULL_CRAG=0
RECONCILE_RECREATE_OUTDATED=0
RECONCILE_COMPONENTS=""
MAINTAIN_APPLY=0
MAINTAIN_JSON=0
MAINTAIN_IDS=""
MAINTAIN_CONCURRENCY=""
MAINTAIN_DISK_WARN_PCT=""
MAINTAIN_NO_RESIZE=0
MAINTAIN_STRICT=0
MAINTAIN_OFFLINE=0

info() { echo -e "${BLUE}[信息]${NC} $*"; }
ok() { echo -e "${GREEN}[成功]${NC} $*"; }
warn() { echo -e "${YELLOW}[警告]${NC} $*"; }
err() { echo -e "${RED}[错误]${NC} $*" >&2; }

# Open it: without a controlling terminal /dev/tty still exists with rw bits, only open() fails.
is_interactive() {
  (: <>/dev/tty) 2>/dev/null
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
  local mode="${1:-}" cf arch
  cf="$(env_get COMPOSE_FILE)"
  if [ -n "$cf" ] && printf '%s' "$cf" | grep -Fq 'docker-compose.arm64.yml'; then
    echo "${INSTALL_DIR}/.local/arm64/data"
    return
  fi
  arch="${HOST_ARCH:-}"
  if [ -z "$arch" ]; then
    case "$(uname -m 2>/dev/null || echo amd64)" in
      aarch64|arm64) arch="arm64" ;;
      *) arch="amd64" ;;
    esac
  fi
  if [ "$arch" = "arm64" ] && { [ "$mode" = "source" ] || [ -e "${INSTALL_DIR}/.git" ]; }; then
    echo "${INSTALL_DIR}/.local/arm64/data"
    return
  fi
  echo "${INSTALL_DIR}/data"
}

# The SQLite file on the host: the one .env's KIN_DB_PATH names, else data/kin.db. KIN_DB_PATH reaches
# the container through env_file and is a path inside it (old releases ran in /opt/vm2api). KIN_DATA_DIR
# in .env does not reach the container, because every release's compose file sets it.
resolve_host_sqlite_file() {
  local data_dir path
  data_dir="$(resolve_host_data_dir "${1:-}")"
  path="$(env_get KIN_DB_PATH)"
  case "$path" in
    "") ;;
    /opt/vm2api/*) path="${data_dir%/data}/${path#/opt/vm2api/}" ;;
    /*) ;;
    *) path="${data_dir%/data}/${path#./}" ;;
  esac
  if [ -n "$path" ] && [ -f "$path" ]; then
    echo "$path"
  else
    echo "${data_dir}/kin.db"
  fi
}

# For messages: the file found on the host and the KIN_DB_PATH that names it.
sqlite_db_label() {
  local db custom
  db="$(resolve_host_sqlite_file "${1:-}")"
  custom="$(env_get KIN_DB_PATH)"
  [ -f "$db" ] || db=""
  echo "${db}${custom:+${db:+，}KIN_DB_PATH=${custom}}"
}

has_unmigrated_sqlite() {
  local mode="${1:-}" driver
  driver="$(env_get VM2API_DB_DRIVER)"
  if [ ! -f "$(resolve_host_sqlite_file "$mode")" ]; then
    # Still configured for SQLite, at a KIN_DB_PATH the host cannot see.
    { [ "$driver" = sqlite ] || [ "$driver" = sqlite3 ]; } && [ -n "$(env_get KIN_DB_PATH)" ] || return 1
  fi
  if [ "$driver" = "postgres" ]; then
    return 1
  fi
  if [ -n "$(env_get DATABASE_URL)" ] || [ -n "$(env_get VM2API_DATABASE_URL)" ]; then
    return 1
  fi
  return 0
}

need_root() {
  if [ "$(id -u)" -ne 0 ]; then
    err "请用 root 运行：curl ... | sudo bash   或   sudo bash deploy/install.sh $*"
    exit 1
  fi
}

usage() {
  cat <<EOF
用法: $(basename "$0") [命令] [选项]

命令:
  install              安装到 ${INSTALL_DIR}（自动获取本机 CRAG，amd64 另准备 Gemini 宿主环境）
  upgrade | update     升级控制面、CRAG 和已启用的 Gemini 宿主（保留 .env / vms / data）
  crag-update          独立更新 CRAG V2 包及全部既有 CRAG 副本，不切换槽位内核
  crag-os-sync         校验并下发 crag-debian13 KVM OS 资产（share/os/crag-debian13）
  fleet-reconcile      声明式核对与热更新集群 CRAG / 遥测（默认不重建容器）
  vm-maintain | maintain 统一巡检与修复 VM 状态、配置漂移与磁盘容量（默认 --dry-run 仅预览）
  prepare-native       仅准备 Docker CRAG 的宿主 AppArmor userns 权限
  prepare-crag-host    仅准备 CRAG 订阅宿主 ID，不重启服务
  prepare-gemini       准备 Gemini 宿主环境并启动服务（amd64；CRAGGemini 内核订阅后在面板下载安装）
  prepare-deps         检查并自动补装宿主基础/Docker/PostgreSQL 客户端依赖
  check                对比当前版本与最新 Release，打印 changelog
  changelog            打印本地 CHANGELOG.md
  status               当前版本、容器、数据库引擎、探活
  db-migrate           本版不能迁移 SQLite，只打印两步升级命令（调用 replace-db-to-pg.sh）
  db-status            查看当前数据库引擎、PG/Redis 容器与迁移状态
  db-rollback          一键回滚回原 SQLite 配置并重启控制面
  uninstall            停控制面（默认保留 .env / vms / data）

选项:
  --version vX.Y.Z     指定 tag（可带 -amd64 / -arm64 后缀，须与宿主架构一致）
  --crag-version TAG   指定 CRAG Release：vX.Y.Z 或 payload-YYYY.MM.DD-crag-X.Y.Z[-legacy]（省略为最新正式版）
  --gemini-payload-source DIR  已解包的本地 Gemini 签名载荷目录（Linux amd64）
  --dir PATH           安装目录（默认 ${INSTALL_DIR}）
  --db postgres|sqlite 指定数据库引擎（全新安装默认 postgres；升级存量 SQLite 默认保留 sqlite）
  --database-url URL   使用外部/云端 PostgreSQL 连接串（自动跳过本地 PG 容器）
  --redis-url URL      使用外部/云端 Redis 连接串（自动跳过本地 Redis 容器）
  --no-redis           禁用 Redis L2 缓存，仅用 L1 + PG LISTEN/NOTIFY（不启本地 Redis 容器）
  --pg-port PORT       本地 PostgreSQL 监听端口（仅 127.0.0.1，默认 5432，冲突自动顺延）
  --redis-port PORT    本地 Redis 监听端口（仅 127.0.0.1，默认 6379，冲突自动顺延）
  --local-data         启用 docker-compose.local.yml 将 PG/Redis 持久化到宿主机目录
  --pg-data-dir DIR    指定本地 PG 数据目录（隐含 --local-data）
  --redis-data-dir DIR 指定本地 Redis 数据目录（隐含 --local-data）
  --migrate-pg         升级存量 SQLite 部署时，先通过 Migrate-Before-Boot 无损迁移至 PG18 + Redis 8 再切版本（--auto-migrate 等价）
  --auto-migrate       --migrate-pg 别名
  --keep-sqlite        升级存量 SQLite 部署时保持 SQLite（锁定在最终兼容版 ${SQLITE_LAST_TAG}，暂不升入 PG-only 版本）
  --no-install-deps    不自动安装缺失的系统依赖，仅检查并报错
  --yes                非交互
  --no-start           只拉代码，不启动控制面或准备 Gemini
  --no-sync-wrap       跳过 CRAG 获取及槽内 kernel 检查、调度与同步
  --from-source        clone 仓库并在本机构建镜像（默认拉预构建镜像）
  --dry-run            仅预览 fleet-reconcile / vm-maintain 计划，不做任何修改（vm-maintain 默认行为）
  --apply              vm-maintain 执行实际修复（批量迁移、状态对齐、离线磁盘扩容等）
  --json               vm-maintain 输出纯 JSON 报告
  --ids LIST           vm-maintain 仅处理指定 VM ID（逗号分隔，如 vm-01,vm-02）
  --pull-crag          fleet-reconcile / vm-maintain 前先拉取 CRAG 发行包（可配 --crag-version / --crag-tag）
  --crag-tag TAG       vm-maintain / fleet-reconcile 指定 CRAG 版本标签（--crag-version 别名）
  --recreate-outdated  fleet-reconcile / vm-maintain 允许停机重建镜像过期或配置漂移的槽位
  --components LIST    组件子集（fleet-reconcile: crag,telemetry；vm-maintain: inventory,config,disk,runtime,circuit,crag,telemetry）
  --concurrency N      vm-maintain 滚动并发度（1-8，默认 2）
  --disk-warn-pct N    vm-maintain guest 磁盘告警/扩容阈值百分比（50-99，默认 80）
  --no-resize          vm-maintain --apply 时跳过离线磁盘扩容
  --strict             vm-maintain --dry-run 检测到漂移或告警时返回退出码 2
  --offline            vm-maintain 不经控制面 API 只修槽记录（不改磁盘和容器；控制面运行中不能配 --apply）
  -h, --help           帮助
EOF
}

# 架构后缀只用于核对宿主，版本号本身不带后缀：v1.2.3-arm64 → v1.2.3。
strip_arch_suffix() {
  local v="${1:-}"
  case "$v" in
    *-amd64|*-x86_64|*-arm64|*-aarch64) echo "${v%-*}" ;;
    *) echo "$v" ;;
  esac
}

suffix_arch() {
  case "${1:-}" in
    *-amd64|*-x86_64) echo amd64 ;;
    *-arm64|*-aarch64) echo arm64 ;;
    *) echo "" ;;
  esac
}

normalize_tag() {
  local v
  v="$(strip_arch_suffix "${1:-}")"
  v="${v#v}"
  if [ -z "$v" ]; then
    echo ""
    return
  fi
  echo "v${v}"
}

version_of_tag() {
  echo "${1#v}"
}

# uname / Docker / Node 的写法统一成 Docker 架构名；不支持时为空。
arch_of() {
  case "$(printf '%s' "${1:-}" | tr '[:upper:]' '[:lower:]')" in
    x86_64|amd64|x64) echo amd64 ;;
    aarch64|arm64) echo arm64 ;;
    *) echo "" ;;
  esac
}

resolve_host_arch() {
  local machine
  machine="$(uname -m)"
  HOST_ARCH="$(arch_of "$machine")"
  if [ -z "$HOST_ARCH" ]; then
    err "不支持的宿主架构 ${machine}；只支持 x86_64 (amd64) 与 aarch64 (arm64)"
    exit 1
  fi
  if [ -n "$REQUESTED_ARCH" ] && [ "$REQUESTED_ARCH" != "$HOST_ARCH" ]; then
    err "--version 后缀 -${REQUESTED_ARCH} 与宿主架构 ${HOST_ARCH} 不符"
    exit 1
  fi
}

# amd64 用多架构 tag（与旧安装一致）；arm64 固定单架构镜像，
# 平台不匹配时报错，不会悄悄换成 amd64 控制面。
image_tag_for() {
  if [ "$HOST_ARCH" = arm64 ]; then
    echo "${1}-arm64"
  else
    echo "$1"
  fi
}

local_version() {
  if [ -f "${INSTALL_DIR}/VERSION" ]; then
    tr -d '[:space:]' <"${INSTALL_DIR}/VERSION"
    return
  fi
  echo "not_installed"
}

# 宿主的 DOCKER_DEFAULT_PLATFORM 只该影响槽位；控制面镜像按宿主架构选择，
# ARM64 上若带着 linux/amd64 去拉 -arm64 镜像会直接失败。槽位平台由控制面镜像自己设置。
compose() {
  if docker compose version >/dev/null 2>&1; then
    env -u DOCKER_DEFAULT_PLATFORM docker compose "$@"
  elif command -v docker-compose >/dev/null 2>&1; then
    env -u DOCKER_DEFAULT_PLATFORM docker-compose "$@"
  else
    err "需要 Docker Compose（docker compose 或 docker-compose）"
    exit 1
  fi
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

install_host_pkgs() {
  local mgr
  mgr="$(detect_pkg_mgr)"
  [ $# -gt 0 ] || return 0
  if [ "$AUTO_INSTALL_DEPS" != 1 ]; then
    err "缺少宿主依赖软件包: $*（已启用 --no-install-deps，请手动安装后重试）"
    return 1
  fi
  if [ "$(id -u)" -ne 0 ]; then
    err "自动安装依赖需要 root 权限: $*"
    return 1
  fi
  case "$mgr" in
    apt)
      if [ "$APT_UPDATED" = 0 ]; then
        DEBIAN_FRONTEND=noninteractive apt-get update -qq
        APT_UPDATED=1
      fi
      info "自动安装宿主依赖 (apt): $*"
      DEBIAN_FRONTEND=noninteractive apt-get install -y --no-install-recommends "$@"
      ;;
    dnf)
      info "自动安装宿主依赖 (dnf): $*"
      dnf install -y "$@"
      ;;
    yum)
      info "自动安装宿主依赖 (yum): $*"
      yum install -y "$@"
      ;;
    apk)
      info "自动安装宿主依赖 (apk): $*"
      apk add --no-cache "$@"
      ;;
    *)
      err "未识别系统包管理器，请手动安装: $*"
      return 1
      ;;
  esac
}

ensure_host_dependencies() {
  local mgr
  mgr="$(detect_pkg_mgr)"
  local -a missing_pkgs=()

  command -v git >/dev/null 2>&1 || missing_pkgs+=(git)
  command -v curl >/dev/null 2>&1 || missing_pkgs+=(curl)
  command -v python3 >/dev/null 2>&1 || missing_pkgs+=(python3)
  command -v openssl >/dev/null 2>&1 || missing_pkgs+=(openssl)
  if ! command -v psql >/dev/null 2>&1 || ! command -v pg_dump >/dev/null 2>&1 || ! command -v pg_isready >/dev/null 2>&1; then
    case "$mgr" in
      apt|apk) missing_pkgs+=(postgresql-client) ;;
      dnf|yum) missing_pkgs+=(postgresql) ;;
      *) missing_pkgs+=(postgresql-client) ;;
    esac
  fi

  if [ "${#missing_pkgs[@]}" -gt 0 ]; then
    if [ "$AUTO_INSTALL_DEPS" = 1 ] && [ "$(id -u)" -eq 0 ] && [ -n "$mgr" ]; then
      install_host_pkgs "${missing_pkgs[@]}" || exit 1
    else
      err "缺少依赖: ${missing_pkgs[*]}"
      info "Ubuntu/Debian: apt-get update && apt-get install -y git curl ca-certificates python3 openssl postgresql-client"
      exit 1
    fi
  fi

  # Optional redis-cli for Redis diagnostics (best-effort, non-fatal)
  if [ "$NO_REDIS" = 0 ] && ! command -v redis-cli >/dev/null 2>&1 && [ "$AUTO_INSTALL_DEPS" = 1 ] && [ "$(id -u)" -eq 0 ]; then
    case "$mgr" in
      apt)
        [ "$APT_UPDATED" = 1 ] || { DEBIAN_FRONTEND=noninteractive apt-get update -qq || true; APT_UPDATED=1; }
        DEBIAN_FRONTEND=noninteractive apt-get install -y --no-install-recommends redis-tools >/dev/null 2>&1 || true
        ;;
      dnf) dnf install -y redis >/dev/null 2>&1 || true ;;
      yum) yum install -y redis >/dev/null 2>&1 || true ;;
      apk) apk add --no-cache redis >/dev/null 2>&1 || true ;;
    esac
  fi

  if ! command -v docker >/dev/null 2>&1; then
    if [ "$AUTO_INSTALL_DEPS" = 1 ] && [ "$(id -u)" -eq 0 ] && [ -n "$mgr" ]; then
      info "未检测到 Docker，正在自动安装 Docker Engine 与 Compose 插件..."
      case "$mgr" in
        apt)
          install_host_pkgs ca-certificates curl gnupg || exit 1
          if ! (curl -fsSL https://get.docker.com | sh); then
            install_host_pkgs docker.io docker-compose-v2 || install_host_pkgs docker.io docker-compose || exit 1
          fi
          ;;
        dnf|yum)
          install_host_pkgs ca-certificates curl || exit 1
          if ! (curl -fsSL https://get.docker.com | sh); then
            install_host_pkgs docker docker-compose-plugin || exit 1
          fi
          ;;
        apk)
          install_host_pkgs docker docker-cli-compose || exit 1
          ;;
      esac
    else
      err "缺少依赖: docker"
      info "Ubuntu: apt-get update && apt-get install -y git curl ca-certificates docker.io"
      exit 1
    fi
  fi

  if ! docker compose version >/dev/null 2>&1 && ! command -v docker-compose >/dev/null 2>&1; then
    if [ "$AUTO_INSTALL_DEPS" = 1 ] && [ "$(id -u)" -eq 0 ] && [ -n "$mgr" ]; then
      info "未检测到 Docker Compose 插件，正在自动安装..."
      case "$mgr" in
        apt) install_host_pkgs docker-compose-plugin || install_host_pkgs docker-compose-v2 || install_host_pkgs docker-compose || exit 1 ;;
        dnf|yum) install_host_pkgs docker-compose-plugin || install_host_pkgs docker-compose || exit 1 ;;
        apk) install_host_pkgs docker-cli-compose || exit 1 ;;
      esac
    fi
  fi

  if ! docker info >/dev/null 2>&1 && command -v systemctl >/dev/null 2>&1 && [ "$(id -u)" -eq 0 ]; then
    systemctl enable --now docker >/dev/null 2>&1 || systemctl start docker >/dev/null 2>&1 || true
  fi
}

require_cmds() {
  ensure_host_dependencies
  local missing=()
  for c in git curl docker; do
    command -v "$c" >/dev/null 2>&1 || missing+=("$c")
  done
  if [ ${#missing[@]} -gt 0 ]; then
    err "缺少依赖: ${missing[*]}"
    info "Ubuntu: apt-get update && apt-get install -y git curl ca-certificates docker.io postgresql-client"
    exit 1
  fi
  if ! docker info >/dev/null 2>&1; then
    err "Docker 未运行，或当前用户不能访问 docker.sock"
    exit 1
  fi
  local server
  server="$(docker version --format '{{.Server.Version}}' 2>/dev/null || true)"
  if ! docker_version_ok "$server"; then
    err "Docker Engine ${server:-未知} 过旧：需要 ${MIN_DOCKER_VERSION} 或更新（多架构镜像与 --platform）"
    info "升级参见 https://docs.docker.com/engine/install/"
    exit 1
  fi
  compose version >/dev/null
}

MIN_DOCKER_VERSION=20.10
# 只比较主次版本；无法解析的版本号视为不满足。
docker_version_ok() {
  local major minor
  major="$(printf '%s' "$1" | cut -d. -f1)"
  minor="$(printf '%s' "$1" | cut -d. -f2)"
  case "$major$minor" in ''|*[!0-9]*) return 1 ;; esac
  [ "$major" -gt 20 ] || { [ "$major" -eq 20 ] && [ "$minor" -ge 10 ]; }
}

github_api() {
  local url="$1"
  local args=(-fsSL --connect-timeout 10 --max-time 30
    -H "Accept: application/vnd.github+json"
    -H "User-Agent: vm2api-installer"
    -H "X-GitHub-Api-Version: 2022-11-28")
  if [ -n "${GITHUB_TOKEN:-}${VM2API_GITHUB_TOKEN:-}" ]; then
    args+=(-H "Authorization: Bearer ${GITHUB_TOKEN:-$VM2API_GITHUB_TOKEN}")
  fi
  curl "${args[@]}" "$url"
}

latest_release_tag() {
  local json tag
  json="$(github_api "https://api.github.com/repos/${GITHUB_REPO}/releases/latest" 2>/dev/null || true)"
  tag="$(printf '%s' "$json" | sed -n 's/.*"tag_name":[[:space:]]*"\([^"]*\)".*/\1/p' | head -n1)"
  if [ -n "$tag" ]; then
    normalize_tag "$tag"
    return
  fi
  tag="$(git ls-remote --tags --refs "https://github.com/${GITHUB_REPO}.git" 2>/dev/null \
    | awk -F/ '{print $NF}' | grep -E '^v[0-9]+\.[0-9]+\.[0-9]+$' | sort -t. -k1,1 -k2,2n -k3,3n | tail -n1 || true)"
  if [ -z "$tag" ]; then
    err "拿不到 GitHub 最新 Release。可设 GITHUB_TOKEN，或指定 --version vX.Y.Z"
    exit 1
  fi
  echo "$tag"
}

release_notes() {
  local tag="$1"
  github_api "https://api.github.com/repos/${GITHUB_REPO}/releases/tags/${tag}" 2>/dev/null \
    | python3 -c 'import json,sys
try:
    d=json.load(sys.stdin)
    print((d.get("body") or "").strip())
except Exception:
    pass' 2>/dev/null || true
}

print_changelog_slice() {
  local file="$1"
  local from_ver="$2"
  local to_ver="$3"
  if [ ! -f "$file" ]; then
    return
  fi
  python3 - "$file" "$from_ver" "$to_ver" <<'PY'
import re, sys
path, current, target = sys.argv[1], sys.argv[2].lstrip("v"), sys.argv[3].lstrip("v")
text = open(path, encoding="utf-8").read()
chunks = re.split(r"^## ", text, flags=re.M)[1:]
def ver(h):
    m = re.match(r"v?(\d+\.\d+\.\d+)", h)
    return m.group(1) if m else None
def tup(v):
    if not v: return (0,0,0)
    return tuple(int(x) for x in v.split(".")[:3])
cur, tgt = tup(current), tup(target)
shown = 0
for chunk in chunks:
    heading, _, body = chunk.partition("\n")
    heading = heading.strip()
    v = ver(heading)
    if not v or v == "unreleased":
        continue
    tv = tup(v)
    if tv > cur and tv <= tgt:
        print(f"## {heading.strip()}")
        print(body.strip())
        print()
        shown += 1
if shown == 0:
    sys.exit(0)
PY
}


gen_secret() {
  if command -v openssl >/dev/null 2>&1; then
    openssl rand -hex 32
    return
  fi
  python3 -c 'import secrets; print(secrets.token_hex(32))'
}

env_get() {
  local name="$1"
  local envf="${2:-${INSTALL_DIR}/.env}"
  local line
  [ -f "$envf" ] || return 0
  line="$(grep -E "^${name}=" "$envf" 2>/dev/null | tail -n1 || true)"
  [ -n "$line" ] || return 0
  printf '%s' "$line" | cut -d= -f2- | tr -d "'" | tr -d '"' | tr -d '\r'
}

env_set() {
  local name="$1"
  local value="$2"
  local envf="${3:-${INSTALL_DIR}/.env}"
  local tmp
  if [ -L "$envf" ]; then
    [ -f "$envf" ] || { err "无效 .env 链接: $envf"; return 1; }
    envf="$(readlink -f -- "$envf")" || return 1
  fi
  touch "$envf"
  tmp="$(mktemp "${envf}.XXXXXX")"
  _VM2API_ENV_KEY="$name" _VM2API_ENV_VAL="$value" awk '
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
  ' "$envf" >"$tmp"
  mv -f "$tmp" "$envf"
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

# 写入目标镜像 tag 前记下原值；pull 失败时还原，避免 .env 指向不存在的镜像。
set_image_tag() {
  PREV_IMAGE_TAG="$(env_get VM2API_IMAGE_TAG)"
  env_set VM2API_IMAGE_TAG "$(image_tag_for "$1")"
}

restore_image_tag() {
  local failed
  failed="$(env_get VM2API_IMAGE_TAG)"
  if [ -n "$PREV_IMAGE_TAG" ] && [ "$PREV_IMAGE_TAG" != "$failed" ]; then
    env_set VM2API_IMAGE_TAG "$PREV_IMAGE_TAG"
    warn "已把 .env 的 VM2API_IMAGE_TAG 从 ${failed} 还原为 ${PREV_IMAGE_TAG}，当前运行的控制面不受影响"
  fi
}

env_set_if_empty() {
  local name="$1"
  local value="$2"
  if [ -z "$(env_get "$name")" ]; then
    env_set "$name" "$value"
    return 0
  fi
  return 1
}

ensure_git_safe() {
  if [ -e "${INSTALL_DIR}/.git" ]; then
    git config --global --add safe.directory "${INSTALL_DIR}" 2>/dev/null || true
  fi
}

guide_changelog_error() {
  echo ""
  warn "错误类型 1：构建找不到 CHANGELOG.md"
  echo "  识别: COPY VERSION CHANGELOG.md ./  或  \"/CHANGELOG.md\": not found"
  echo "  原因: .dockerignore 的 *.md 把 CHANGELOG.md 挡在构建上下文外（v1.2.7）。"
  echo "  在 ${INSTALL_DIR} 执行:"
  echo "    grep -q '!CHANGELOG.md' .dockerignore || echo '!CHANGELOG.md' >> .dockerignore"
  echo "    docker compose up -d --build"
  echo "  或一键升到已修复版本:"
  echo "    curl -sSL https://raw.githubusercontent.com/${GITHUB_REPO}/main/deploy/install.sh | sudo bash -s -- upgrade"
  echo ""
}

guide_auth_error() {
  local port
  port="$(env_get PORT)"
  port="${port:-$DEFAULT_PORT}"
  echo ""
  warn "错误类型 2：管理台 Missing credentials / 鉴权失效"
  echo "  识别: 总览「加载失败」或 toast「鉴权失效，请重新登录」"
  echo "  处理: 打开登录页，不要直接进总览"
  echo "    http://127.0.0.1:${port}/cc#/login"
  echo "  账号: ${DEFAULT_ADMIN_USER}，密码见:"
  echo "    grep '^VM2API_ADMIN_PASSWORD=' ${INSTALL_DIR}/.env"
  echo ""
}

# Compose's environment overrides HOST from env_file. Ask the running container.
panel_base_url() {
  local port="${1:-$DEFAULT_PORT}" container host
  container="$(control_container)"
  host="$(docker inspect --format '{{if .State.Running}}{{range .Config.Env}}{{if eq (index (split . "=") 0) "HOST"}}{{.}}{{end}}{{end}}{{end}}' \
    "$container" 2>/dev/null || true)"
  host="${host#HOST=}"
  host="${host#"${host%%[![:space:]]*}"}"
  host="${host%"${host##*[![:space:]]}"}"
  case "$host" in
    ''|0.0.0.0|::|'[::]') host=127.0.0.1 ;;
    '['*']') ;;
    *:*) host="[$host]" ;;
  esac
  printf 'http://%s:%s\n' "$host" "$port"
}

print_login_banner() {
  local base
  base="$(panel_base_url "$(env_get PORT)")"
  echo ""
  info "管理台登录: ${base}/cc#/login"
  info "探活:       curl -sS --noproxy '*' ${base}/health"
  info "管理台账号: ${DEFAULT_ADMIN_USER}"
  if [ "${WROTE_GENERATED_PASSWORD:-0}" = 1 ]; then
    info "本次已生成随机密码（未打印到终端或日志）"
  fi
  info "管理台密码见 ${INSTALL_DIR}/.env 的 VM2API_ADMIN_PASSWORD"
  info "若总览报鉴权失效: 先打开上面的登录页"
}

ensure_build_context() {
  local changelog="${INSTALL_DIR}/CHANGELOG.md"
  local version="${INSTALL_DIR}/VERSION"
  if [ ! -f "$version" ]; then
    err "缺少 ${version}。控制面镜像无法构建。"
    guide_changelog_error
    exit 1
  fi
  if [ ! -f "$changelog" ]; then
    err "缺少 ${changelog}。Docker 会报 COPY CHANGELOG.md not found。"
    guide_changelog_error
    exit 1
  fi
}

build_source_images() (
  cd "$INSTALL_DIR" || return 1
  ensure_build_context
  local ignore=Dockerfile.dockerignore
  [ "$HOST_ARCH" != arm64 ] || ignore=deploy/Dockerfile.arm64-control.dockerignore
  # Work around old release contexts for this build without editing tracked
  # .dockerignore or overwriting an operator's Dockerfile-specific rules.
  if [ -f "${ignore%.dockerignore}" ] && [ -f .dockerignore ] && grep -Fqx '*.md' .dockerignore &&
     ! grep -Fqx '!CHANGELOG.md' .dockerignore && [ ! -e "$ignore" ] && [ ! -L "$ignore" ]; then
    (set -C; : > "$ignore") || return 1
    trap 'rm -f -- "$ignore"' EXIT
    cat .dockerignore > "$ignore" || return 1
    printf '\n!CHANGELOG.md\n' >> "$ignore" || return 1
  fi
  compose build "$@"
)

ensure_env() {
  local mode="${1:-}"
  local envf="${INSTALL_DIR}/.env"
  local host_data_dir sqlite_db
  if [ ! -f "$envf" ]; then
    local example="${INSTALL_DIR}/.env.example"
    if [ ! -f "$example" ]; then
      err "没有 .env.example，无法生成 .env"
      exit 1
    fi
    cp "$example" "$envf"
  fi
  chmod 600 "$envf" || true
  env_set_if_empty VM2API_ADMIN_USER "$DEFAULT_ADMIN_USER" || true
  # Generate a unique admin password instead of the publicly known default (#4436).
  # Only empty fields are filled; an existing password is never overwritten, and the
  # generated value is not echoed to the terminal or logs — it lives in the 0600 .env.
  if env_set_if_empty VM2API_ADMIN_PASSWORD "$(gen_secret | cut -c1-32)"; then
    WROTE_GENERATED_PASSWORD=1
    ok "已生成管理台随机密码（只填空，已有密码未改）"
  elif [ "$(env_get VM2API_ADMIN_PASSWORD)" = "$LEGACY_PUBLIC_PASSWORD" ]; then
    # The panel no longer accepts the public factory password (#4436). Rotate it here so a
    # one-click upgrade does not lock the operator out: the panel's startup recovery then
    # moves the stored admin hash onto this value. Only this exact legacy value is replaced.
    env_set VM2API_ADMIN_PASSWORD "$(gen_secret | cut -c1-32)"
    WROTE_GENERATED_PASSWORD=1
    warn "管理台仍在使用公开的出厂密码，已换成随机密码（面板启动时自动同步到账号）"
  else
    info "保留已有管理台密码"
  fi
  env_set_if_empty VM2API_API_KEY "$(gen_secret)" || true
  env_set_if_empty VM2API_DB_SECRET "$(gen_secret)" || true
  env_set_if_empty POSTGRES_USER "vm2api" || true
  env_set_if_empty POSTGRES_DB "vm2api" || true
  env_set_if_empty POSTGRES_PASSWORD "$(gen_secret)" || true
  env_set_if_empty VM2API_PG_PORT "5432" || true
  env_set_if_empty REDIS_PASSWORD "$(gen_secret)" || true
  env_set_if_empty VM2API_REDIS_PORT "6379" || true
  env_set_if_empty VM2API_REDIS_STATE_PORT "6380" || true

  host_data_dir="$(resolve_host_data_dir "$mode")"
  sqlite_db="$(resolve_host_sqlite_file "$mode")"

  # Apply explicit PostgreSQL / Redis CLI overrides when provided.
  # When upgrading an existing unmigrated SQLite install with --auto-migrate/--migrate-pg, defer writing
  # DATABASE_URL / REDIS_URL until replace-db-to-pg.sh backs up .env and completes data cutover.
  local defer_pg_cutover=0
  if [ "$AUTO_MIGRATE" = 1 ] && [ -f "$sqlite_db" ] && [ "$(env_get VM2API_DB_DRIVER)" != "postgres" ]; then
    defer_pg_cutover=1
  fi

  if [ "$defer_pg_cutover" = 0 ]; then
    if [ -n "$PG_PORT_ARG" ]; then
      env_set VM2API_PG_PORT "$PG_PORT_ARG"
    fi
    if [ -n "$REDIS_PORT_ARG" ]; then
      env_set VM2API_REDIS_PORT "$REDIS_PORT_ARG"
    fi
    if [ -n "$DATABASE_URL_ARG" ]; then
      env_set DATABASE_URL "$DATABASE_URL_ARG"
      if [ -z "$DB_DRIVER_ARG" ] && [ ! -f "$sqlite_db" ]; then
        DB_DRIVER_ARG="postgres"
      fi
    fi
    if [ "$NO_REDIS" = 1 ]; then
      env_set VM2API_REDIS_DISABLED "1"
    elif [ -n "$REDIS_URL_ARG" ]; then
      env_set REDIS_URL "$REDIS_URL_ARG"
      env_set VM2API_REDIS_DISABLED "0"
    fi
    if [ "$LOCAL_DATA" = 1 ]; then
      if [ -n "$PG_DATA_DIR_ARG" ]; then
        env_set VM2API_PG_DATA_DIR "$PG_DATA_DIR_ARG"
      elif [ "$host_data_dir" != "${INSTALL_DIR}/data" ] && [ -z "$(env_get VM2API_PG_DATA_DIR)" ]; then
        env_set VM2API_PG_DATA_DIR "./.local/arm64/data/postgres"
      fi
      if [ -n "$REDIS_DATA_DIR_ARG" ]; then
        env_set VM2API_REDIS_DATA_DIR "$REDIS_DATA_DIR_ARG"
        if [ -z "$(env_get VM2API_REDIS_STATE_DATA_DIR)" ]; then
          env_set VM2API_REDIS_STATE_DATA_DIR "${REDIS_DATA_DIR_ARG%/}-state"
        fi
      elif [ "$host_data_dir" != "${INSTALL_DIR}/data" ] && [ -z "$(env_get VM2API_REDIS_DATA_DIR)" ]; then
        env_set VM2API_REDIS_DATA_DIR "./.local/arm64/data/redis"
        if [ -z "$(env_get VM2API_REDIS_STATE_DATA_DIR)" ]; then
          env_set VM2API_REDIS_STATE_DATA_DIR "./.local/arm64/data/redis-state"
        fi
      fi
      ensure_compose_file_includes "docker-compose.local.yml"
    fi
  fi

  # 升级保护：若检测到既有 SQLite (kin.db) 且 .env 尚未声明 VM2API_DB_DRIVER / DATABASE_URL，
  # 先保持 sqlite 防止误启空 PG 库，待运维执行 db-migrate / --migrate-pg 完成迁移切换。
  if [ "$defer_pg_cutover" = 1 ]; then
    env_set VM2API_DB_DRIVER "sqlite"
    info "检测到既有 SQLite (${sqlite_db})，将执行 Migrate-Before-Boot 无缝迁移切换至 PostgreSQL 18 + Redis 8"
  elif [ -n "$DB_DRIVER_ARG" ]; then
    if [ "$DB_DRIVER_ARG" = "postgres" ] && [ -f "$sqlite_db" ] && [ "$(env_get VM2API_DB_DRIVER)" != "postgres" ]; then
      env_set VM2API_DB_DRIVER "sqlite"
      warn "检测到既有 SQLite (${sqlite_db})，暂保持 sqlite 防止误启空 PG 库；请分两步迁移到 PostgreSQL："
      sqlite_migrate_steps
    else
      env_set VM2API_DB_DRIVER "$DB_DRIVER_ARG"
    fi
  elif [ -z "$(env_get VM2API_DB_DRIVER)" ]; then
    if [ -f "$sqlite_db" ] && [ -z "$(env_get DATABASE_URL)" ] && [ -z "$(env_get VM2API_DATABASE_URL)" ]; then
      env_set VM2API_DB_DRIVER "sqlite"
      warn "检测到已有 SQLite 数据库 (${sqlite_db})，暂保持 VM2API_DB_DRIVER=sqlite 以防数据切换丢失"
      info "请分两步迁移到 PostgreSQL："
      sqlite_migrate_steps
    else
      env_set VM2API_DB_DRIVER "postgres"
    fi
  fi
  chmod 600 "$envf" || true
}

wait_health() {
  local base url i
  base="$(panel_base_url "$(env_get PORT)")"
  url="${base}/health"
  info "等待控制面 ${url}"
  for i in $(seq 1 45); do
    if curl -fsS --noproxy '*' "$url" >/dev/null 2>&1; then
      ok "探活通过"
      wait_panel_ready "$base"
      return
    fi
    sleep 2
  done
  warn "探活超时。看日志: docker logs $(control_container)"
  return 1
}

# /health is answered by kin-gateway itself. With KIN_CONTROL_PLANE=node the panel routes go to
# the hosted Node child, which may still be binding its port: the gateway then answers 502
# (node_control_plane_unreachable) or 503 while it starts. Any other status, 401 included, means
# the panel is serving, so the slot refresh and panel calls that follow do not race it (#4513).
wait_panel_ready() {
  local url="$1/api/panel/version" code i
  for i in $(seq 1 45); do
    code="$(curl -sS --noproxy '*' -m 3 -o /dev/null -w '%{http_code}' "$url" 2>/dev/null || true)"
    case "$code" in
      '' | 000 | 502 | 503) ;;
      *)
        [ "$i" = 1 ] || ok "面板就绪"
        return 0
        ;;
    esac
    [ "$i" = 1 ] && info "等待面板就绪 ${url}"
    sleep 2
  done
  warn "面板就绪超时（最后状态 ${code:-000}）。看日志: docker logs $(control_container)"
  return 1
}

read_env_key() {
  local name="$1"
  grep -E "^${name}=" "${INSTALL_DIR}/.env" 2>/dev/null | tail -n1 | cut -d= -f2- | tr -d "'" | tr -d '"'
}

pause_schedulable_slots() {
  local key="$1" base="$2" response
  info "暂停可调度槽，等待在途请求"
  response="$(curl -fsS --noproxy '*' -X POST "${base}/api/panel/vms/schedule/hold" \
    -H "Authorization: Bearer ${key}" \
    -H "Content-Type: application/json" \
    -d '{"reason":"kernel_update"}')" || return 1
  printf '%s' "$response" | python3 -c 'import json, sys
d = json.load(sys.stdin)
r = d.get("data") or {}
paused = int(r.get("paused") or 0)
inflight = int(r.get("inflight") or 0)
print(f"schedule hold: paused={paused} inflight={inflight}")
raise SystemExit(0 if d.get("ok") else 1)'
}

resume_schedulable_slots() {
  local key="$1" base="$2" response
  response="$(curl -fsS --noproxy '*' -X POST "${base}/api/panel/vms/schedule/resume" \
    -H "Authorization: Bearer ${key}" \
    -H "Content-Type: application/json" \
    -d '{"reason":"kernel_update"}')" || return 1
  printf '%s' "$response" | python3 -c 'import json, sys
d = json.load(sys.stdin)
r = d.get("data") or {}
restored = int(r.get("restored") or 0)
print(f"schedule resume: restored={restored}")
raise SystemExit(0 if d.get("ok") else 1)'
}

sync_wrap_cli() {
  local key base response probe
  key="$(read_env_key VM2API_API_KEY || true)"
  key="${key:-$(read_env_key KIN_API_KEY || true)}"
  base="$(panel_base_url "$(read_env_key PORT)")"
  if [ -z "$key" ]; then
    warn "没有 VM2API_API_KEY，跳过 wrap-cli/sync。可稍后："
    echo "  curl -sS --noproxy '*' -X POST ${base}/api/panel/wrap-cli/sync -H \"Authorization: Bearer \$VM2API_API_KEY\" -H 'Content-Type: application/json' -d '{\"restart\":true}'"
    return 1
  fi
  info "检查本机槽和集群槽的 kernel、cli-node 是否变化"
  response="$(curl -fsS --noproxy '*' -X POST "${base}/api/panel/wrap-cli/sync" \
    -H "Authorization: Bearer ${key}" \
    -H "Content-Type: application/json" \
    -d '{"restart":false}')" || return 1
  probe="$(printf '%s' "$response" | python3 -c 'import json, sys
d = json.load(sys.stdin)
r = d.get("data") or {}
failed = int(r.get("failed_count") or 0)
total = int(r.get("total") or 0)
changed = int(r.get("changed_count") or 0)
print(f"wrap-cli/check: changed={changed}/{total}, failed={failed}", file=sys.stderr)
if not d.get("ok") or failed:
    raise SystemExit(2)
print("1" if changed else "0")')" || return 1
  if [ "$probe" != "1" ]; then
    ok "槽内二进制未变化，跳过停调度和重启"
    return 0
  fi
  pause_schedulable_slots "$key" "$base" || { resume_schedulable_slots "$key" "$base" || true; return 1; }
  info "二进制已变化，更新本机槽并重建变化的集群槽镜像"
  response="$(curl -fsS --noproxy '*' -X POST "${base}/api/panel/wrap-cli/sync" \
    -H "Authorization: Bearer ${key}" \
    -H "Content-Type: application/json" \
    -d '{"restart":true}')" || { resume_schedulable_slots "$key" "$base" || true; return 1; }
  resume_schedulable_slots "$key" "$base" || return 1
  printf '%s' "$response" | python3 -c 'import json, sys
d = json.load(sys.stdin)
r = d.get("data") or {}
failed = int(r.get("failed_count") or 0)
total = int(r.get("total") or 0)
ok = int(r.get("ok_count") or 0)
print(f"wrap-cli/sync: {ok}/{total}, failed={failed}")
raise SystemExit(0 if d.get("ok") and failed == 0 else 1)'
  ok "本机槽和集群槽二进制已更新"
}

RAW_BASE="https://raw.githubusercontent.com/${GITHUB_REPO}"

# 有 .git 就是源码安装（本机构建），否则是镜像安装（只拉预构建镜像）。
install_mode() {
  if [ -e "${INSTALL_DIR}/.git" ]; then
    echo source
  else
    echo image
  fi
}

fetch_file() {
  local tag="$1" rel="$2" dest="$3" optional="${4:-0}"
  if curl -fsSL --connect-timeout 10 --max-time 60 "${RAW_BASE}/${tag}/${rel}" -o "${dest}.new"; then
    mv -f "${dest}.new" "$dest"
    return 0
  fi
  rm -f "${dest}.new"
  if [ "$optional" = 1 ]; then
    return 0
  fi
  err "下载失败: ${RAW_BASE}/${tag}/${rel}"
  exit 1
}

# Everything fetch_release_files and the image upgrade path write before the first container
# changes. An abort puts them back, so VERSION and `check` keep describing what is running.
IMAGE_UPGRADE_FILES="VERSION CHANGELOG.md .env .env.example
  docker-compose.yml docker-compose.yml.bak docker-compose.local.yml docker-compose.local.yml.upstream
  deploy/install.sh deploy/install-pg.sh deploy/replace-db-to-pg.sh deploy/payload.json deploy/prepare-arm64.py
  config/claude-code-spec.json
  scripts/migrate-sqlite-to-pg.mjs legacy/scripts/migrate-sqlite-to-pg.mjs
  deploy/bluegreen/bg-deploy.sh deploy/bluegreen/bg-deploy.sh.bak
  deploy/bluegreen/compose.bluegreen.yml deploy/bluegreen/compose.bluegreen.yml.bak
  deploy/bluegreen/migration-guard.mjs deploy/bluegreen/migration-guard.mjs.bak
  deploy/bluegreen/haproxy.cfg.example"

image_upgrade_begin() {
  local f
  IMAGE_UPGRADE_SNAPSHOT="$(mktemp -d)" || return 1
  chmod 700 "$IMAGE_UPGRADE_SNAPSHOT"
  for f in $IMAGE_UPGRADE_FILES; do
    [ -f "$INSTALL_DIR/$f" ] || continue
    mkdir -p "$IMAGE_UPGRADE_SNAPSHOT/$(dirname "$f")" &&
      cp -pL "$INSTALL_DIR/$f" "$IMAGE_UPGRADE_SNAPSHOT/$f" || { err "无法备份 $f"; return 1; }
  done
  trap image_upgrade_finish EXIT
}

image_upgrade_finish() {
  local status=$? f saved restored=1
  trap - EXIT
  if [ "$status" != 0 ]; then
    for f in $IMAGE_UPGRADE_FILES; do
      [ "$f" != .env ] || [ "${IMAGE_UPGRADE_MIGRATING:-0}" != 1 ] || continue
      saved="$IMAGE_UPGRADE_SNAPSHOT/$f"
      if [ ! -f "$saved" ]; then
        rm -f "$INSTALL_DIR/$f" || restored=0
      elif ! cmp -s "$saved" "$INSTALL_DIR/$f"; then
        if [ -L "$INSTALL_DIR/$f" ]; then
          cp -p "$saved" "$INSTALL_DIR/$f" || restored=0
        else
          # Rename into place: this script may be the file being restored.
          cp -p "$saved" "$INSTALL_DIR/$f.restore" && mv -f "$INSTALL_DIR/$f.restore" "$INSTALL_DIR/$f" || restored=0
        fi
      fi
    done
    if [ "$restored" = 1 ]; then
      warn "升级已中止，部署文件已还原，当前版本仍是 $(local_version)"
    else
      err "升级已中止，部分部署文件未能还原；备份保留在 ${IMAGE_UPGRADE_SNAPSHOT}"
      return "$status"
    fi
  fi
  rm -rf "$IMAGE_UPGRADE_SNAPSHOT"
  IMAGE_UPGRADE_SNAPSHOT=""
  return "$status"
}

# Call once containers may have changed: from here on the target release stays in place.
image_upgrade_commit() {
  [ -n "${IMAGE_UPGRADE_SNAPSHOT:-}" ] || return 0
  trap - EXIT
  rm -rf "$IMAGE_UPGRADE_SNAPSHOT"
  IMAGE_UPGRADE_SNAPSHOT=""
}

# Blue/green scripts belong to the release: the overlay has to match the image bg-deploy.sh
# starts. Operator settings live in bluegreen/ and /etc/haproxy and are never written here.
fetch_bluegreen_kit() {
  local tag="$1" dir="${INSTALL_DIR}/deploy/bluegreen" name file
  [ -d "$dir" ] || [ -f "${INSTALL_DIR}/bluegreen/active" ] || return 0
  # Older releases ship only part of the kit or none of it; leave what is there.
  semver_ge "$tag" v1.4.203 || return 0
  mkdir -p "$dir"
  for name in bg-deploy.sh compose.bluegreen.yml migration-guard.mjs; do
    file="${dir}/${name}"
    fetch_file "$tag" "deploy/bluegreen/${name}" "${file}.upstream"
    if [ -f "$file" ] && ! cmp -s "$file" "${file}.upstream"; then
      cp -p "$file" "${file}.bak"
      warn "deploy/bluegreen/${name} 已换成 ${tag} 的版本（原文件备份为 ${name}.bak）"
    fi
    mv -f "${file}.upstream" "$file"
    [ "$name" != bg-deploy.sh ] || chmod +x "$file"
  done
  # A template the operator may have edited in place: only supply it when missing.
  [ -f "${dir}/haproxy.cfg.example" ] ||
    fetch_file "$tag" deploy/bluegreen/haproxy.cfg.example "${dir}/haproxy.cfg.example"
}

# 镜像安装：只落部署文件，不 clone 仓库，不在本机构建。
fetch_release_files() {
  local tag="$1"
  mkdir -p "${INSTALL_DIR}/deploy" "${INSTALL_DIR}/scripts" "${INSTALL_DIR}/config"
  info "下载部署文件 ${tag} → ${INSTALL_DIR}"
  if [ -f "${INSTALL_DIR}/docker-compose.yml" ]; then
    fetch_file "$tag" docker-compose.yml "${INSTALL_DIR}/docker-compose.yml.upstream"
    if cmp -s "${INSTALL_DIR}/docker-compose.yml" "${INSTALL_DIR}/docker-compose.yml.upstream"; then
      rm -f "${INSTALL_DIR}/docker-compose.yml.upstream"
    else
      cp -f "${INSTALL_DIR}/docker-compose.yml" "${INSTALL_DIR}/docker-compose.yml.bak"
      mv -f "${INSTALL_DIR}/docker-compose.yml.upstream" "${INSTALL_DIR}/docker-compose.yml"
      warn "docker-compose.yml 已更新（原文件已备份至 docker-compose.yml.bak）；自定义覆盖请使用 docker-compose.override.yml"
    fi
  else
    fetch_file "$tag" docker-compose.yml "${INSTALL_DIR}/docker-compose.yml"
  fi
  if [ -f "${INSTALL_DIR}/docker-compose.local.yml" ]; then
    fetch_file "$tag" docker-compose.local.yml "${INSTALL_DIR}/docker-compose.local.yml.upstream" 1
    info "保留现有 docker-compose.local.yml（上游参考已保存到 docker-compose.local.yml.upstream）"
  else
    fetch_file "$tag" docker-compose.local.yml "${INSTALL_DIR}/docker-compose.local.yml" 1
  fi
  fetch_file "$tag" .env.example "${INSTALL_DIR}/.env.example"
  fetch_file "$tag" VERSION "${INSTALL_DIR}/VERSION"
  fetch_file "$tag" CHANGELOG.md "${INSTALL_DIR}/CHANGELOG.md" 1
  fetch_file "$tag" deploy/install.sh "${INSTALL_DIR}/deploy/install.sh" 1
  fetch_file "$tag" deploy/install-pg.sh "${INSTALL_DIR}/deploy/install-pg.sh" 1
  fetch_file "$tag" deploy/replace-db-to-pg.sh "${INSTALL_DIR}/deploy/replace-db-to-pg.sh" 1
  # Delete with LAST_NODE_RELEASE and replace-db-to-pg.sh once SQLITE_MIGRATE_TAG is unsupported.
  # Only releases with Node ship the SQLite migrator.
  if semver_ge "$LAST_NODE_RELEASE" "$tag"; then
    mkdir -p "${INSTALL_DIR}/legacy/scripts"
    fetch_file "$tag" legacy/scripts/migrate-sqlite-to-pg.mjs "${INSTALL_DIR}/legacy/scripts/migrate-sqlite-to-pg.mjs" 1
    if [ ! -f "${INSTALL_DIR}/legacy/scripts/migrate-sqlite-to-pg.mjs" ]; then
      fetch_file "$tag" scripts/migrate-sqlite-to-pg.mjs "${INSTALL_DIR}/scripts/migrate-sqlite-to-pg.mjs" 1
    fi
  fi
  fetch_file "$tag" deploy/payload.json "${INSTALL_DIR}/deploy/payload.json" 1
  fetch_file "$tag" config/claude-code-spec.json "${INSTALL_DIR}/config/claude-code-spec.json" 1
  chmod +x "${INSTALL_DIR}/deploy/install.sh" "${INSTALL_DIR}/deploy/install-pg.sh" "${INSTALL_DIR}/deploy/replace-db-to-pg.sh" 2>/dev/null || true
  if [ "$HOST_ARCH" = arm64 ]; then
    fetch_file "$tag" deploy/prepare-arm64.py "${INSTALL_DIR}/deploy/prepare-arm64.py" 1
    if [ ! -f "${INSTALL_DIR}/deploy/prepare-arm64.py" ]; then
      err "${tag} 没有 ARM64 发布（缺 deploy/prepare-arm64.py）。请选择带 ARM64 镜像的版本。"
      exit 1
    fi
  fi
  fetch_bluegreen_kit "$tag"
  mkdir -p "${INSTALL_DIR}/vms" "${INSTALL_DIR}/data" "${INSTALL_DIR}/bin" \
    "${INSTALL_DIR}/share" "${INSTALL_DIR}/store" "${INSTALL_DIR}/config"
}

fetch_gemini_host_file() {
  local tag="$1" mode="$2" file="$3" dest="$4" status
  mkdir -p -- "${dest%/*}" || return 1
  if [ "$mode" = source ]; then
    [ -e "${INSTALL_DIR}/${file}" ] || return 44
    cp -- "${INSTALL_DIR}/${file}" "$dest"
  else
    status="$(curl -sSL --proto '=https' --proto-redir '=https' --connect-timeout 10 --max-time 60 -w '%{http_code}' \
      "${RAW_BASE}/${tag}/${file}" -o "$dest")" || return 1
    case "$status" in
      200) return 0 ;;
      404) return 44 ;;
      *) err "Gemini 部署文件 ${file} 下载失败（HTTP ${status}）"; return 1 ;;
    esac
  fi
}

gemini_node_supported() {
  command -v node >/dev/null && node -e 'process.exit(typeof require("node:util").parseArgs === "function" ? 0 : 1)'
}

prepare_gemini_dependencies() {
  local -a packages=()
  command -v python3 >/dev/null || packages+=(python3)
  command -v ip >/dev/null || packages+=(iproute2)
  command -v nft >/dev/null || packages+=(nftables)
  command -v setpriv >/dev/null || packages+=(util-linux)
  command -v openvt >/dev/null || packages+=(kbd)
  command -v bwrap >/dev/null || packages+=(bubblewrap)
  command -v curl >/dev/null || packages+=(curl)
  if [ "${#packages[@]}" -gt 0 ]; then
    if [ "$AUTO_INSTALL_DEPS" != 1 ]; then
      err "Gemini 缺少宿主依赖: ${packages[*]}（已启用 --no-install-deps，请手动安装）"
      return 1
    fi
    if ! command -v apt-get >/dev/null; then
      err "Gemini 缺少宿主依赖: ${packages[*]}；请先安装对应软件包"
      return 1
    fi
    info "安装 Gemini 宿主依赖: ${packages[*]}"
    if ! DEBIAN_FRONTEND=noninteractive apt-get update ||
      ! DEBIAN_FRONTEND=noninteractive apt-get install -y --no-install-recommends "${packages[@]}"; then
      err "Gemini 宿主依赖安装失败，请检查 apt 源后重试 prepare-gemini"
      return 1
    fi
  fi
}

gemini_apparmor_userns_restricted() {
  local root="${1:-/}" enabled restricted enabled_val restricted_val
  enabled="${root%/}/sys/module/apparmor/parameters/enabled"
  restricted="${root%/}/proc/sys/kernel/apparmor_restrict_unprivileged_userns"
  [ -f "$enabled" ] && [ -f "$restricted" ] || return 1
  enabled_val="$(tr -d '[:space:]' < "$enabled" 2>/dev/null)" || return 1
  restricted_val="$(tr -d '[:space:]' < "$restricted" 2>/dev/null)" || return 1
  case "$enabled_val" in
    Y|1|yes) ;;
    *) return 1 ;;
  esac
  [ "$restricted_val" = "1" ]
}

check_gemini_unit_apparmor_profile() {
  local unit_path="${1:-/etc/systemd/system/vm2api-gemini.service}"
  local line trimmed val live_profile
  if [ -L "$unit_path" ]; then
    err "拒绝覆盖符号链接形式的 Gemini unit 文件: $unit_path"
    return 1
  fi
  if [ -e "$unit_path" ]; then
    if [ ! -f "$unit_path" ]; then
      err "拒绝覆盖非常规文件的 Gemini unit: $unit_path"
      return 1
    fi
    while IFS= read -r line || [ -n "$line" ]; do
      trimmed="${line#"${line%%[![:space:]]*}"}"
      trimmed="${trimmed%"${trimmed##*[![:space:]]}"}"
      case "$trimmed" in
        ""|\#*|";"*) continue ;;
        AppArmorProfile=*)
          val="${trimmed#AppArmorProfile=}"
          val="${val#"${val%%[![:space:]]*}"}"
          val="${val%"${val##*[![:space:]]}"}"
          if [ "$val" != "vm2api-gemini" ]; then
            err "检测到管理员自定义的 AppArmorProfile=${val}，拒绝覆盖: $unit_path"
            return 1
          fi
          ;;
      esac
    done < "$unit_path"
  fi
  if command -v systemctl >/dev/null; then
    live_profile="$(systemctl show --property=AppArmorProfile --value vm2api-gemini.service 2>/dev/null || true)"
    live_profile="${live_profile#"${live_profile%%[![:space:]]*}"}"
    live_profile="${live_profile%"${live_profile##*[![:space:]]}"}"
    if [ -n "$live_profile" ] && [ "$live_profile" != "vm2api-gemini" ]; then
      err "检测到管理员自定义的 AppArmorProfile=${live_profile}，拒绝覆盖"
      return 1
    fi
  fi
  return 0
}

render_gemini_unit_apparmor() {
  local unit_file="$1" tmp line trimmed section="" has_unit=0 has_service=0
  local has_after=0 has_requires=0 has_profile=0 val
  [ -f "$unit_file" ] && [ ! -L "$unit_file" ] || { err "Gemini unit 模板文件无效: $unit_file"; return 1; }
  while IFS= read -r line || [ -n "$line" ]; do
    trimmed="${line#"${line%%[![:space:]]*}"}"
    trimmed="${trimmed%"${trimmed##*[![:space:]]}"}"
    case "$trimmed" in
      \[Unit\]) section="Unit"; has_unit=1; continue ;;
      \[Service\]) section="Service"; has_service=1; continue ;;
      \[*\]) section="Other"; continue ;;
      ""|\#*|";"*) continue ;;
    esac
    if [ "$section" = "Unit" ]; then
      case "$trimmed" in
        After=*)
          case " ${trimmed#After=} " in *" apparmor.service "*) has_after=1 ;; esac
          ;;
        Requires=*)
          case " ${trimmed#Requires=} " in *" apparmor.service "*) has_requires=1 ;; esac
          ;;
      esac
    elif [ "$section" = "Service" ]; then
      case "$trimmed" in
        AppArmorProfile=*)
          val="${trimmed#AppArmorProfile=}"
          val="${val#"${val%%[![:space:]]*}"}"
          val="${val%"${val##*[![:space:]]}"}"
          if [ "$val" != "vm2api-gemini" ]; then
            err "检测到自定义 AppArmorProfile=${val}，拒绝覆盖: $unit_file"
            return 1
          fi
          has_profile=1
          ;;
      esac
    elif [[ "$trimmed" == AppArmorProfile=* ]]; then
      err "检测到非常规位置的 AppArmorProfile 配置，拒绝覆盖: $unit_file"
      return 1
    fi
  done < "$unit_file"
  if [ "$has_unit" != 1 ] || [ "$has_service" != 1 ]; then
    err "Gemini unit 缺少 [Unit] 或 [Service] 段: $unit_file"
    return 1
  fi
  if [ "$has_after" = 1 ] && [ "$has_requires" = 1 ] && [ "$has_profile" = 1 ]; then
    return 0
  fi
  tmp="$(mktemp "${unit_file}.XXXXXX")" || return 1
  section=""
  local emitted_unit=0 emitted_service=0 blanks=0
  {
    while IFS= read -r line || [ -n "$line" ]; do
      trimmed="${line#"${line%%[![:space:]]*}"}"
      trimmed="${trimmed%"${trimmed##*[![:space:]]}"}"
      if [ -z "$trimmed" ]; then
        blanks=$((blanks + 1))
        continue
      fi
      case "$trimmed" in
        \[*\])
          if [ "$section" = "Unit" ] && [ "$emitted_unit" = 0 ]; then
            [ "$has_after" = 1 ] || printf '%s\n' 'After=apparmor.service'
            [ "$has_requires" = 1 ] || printf '%s\n' 'Requires=apparmor.service'
            emitted_unit=1
          elif [ "$section" = "Service" ] && [ "$emitted_service" = 0 ]; then
            [ "$has_profile" = 1 ] || printf '%s\n' 'AppArmorProfile=vm2api-gemini'
            emitted_service=1
          fi
          while [ "$blanks" -gt 0 ]; do
            printf '\n'
            blanks=$((blanks - 1))
          done
          case "$trimmed" in
            \[Unit\]) section="Unit" ;;
            \[Service\]) section="Service" ;;
            *) section="Other" ;;
          esac
          printf '%s\n' "$line"
          continue
          ;;
      esac
      while [ "$blanks" -gt 0 ]; do
        printf '\n'
        blanks=$((blanks - 1))
      done
      printf '%s\n' "$line"
    done < "$unit_file"
    if [ "$section" = "Unit" ] && [ "$emitted_unit" = 0 ]; then
      [ "$has_after" = 1 ] || printf '%s\n' 'After=apparmor.service'
      [ "$has_requires" = 1 ] || printf '%s\n' 'Requires=apparmor.service'
    elif [ "$section" = "Service" ] && [ "$emitted_service" = 0 ]; then
      [ "$has_profile" = 1 ] || printf '%s\n' 'AppArmorProfile=vm2api-gemini'
    fi
    while [ "$blanks" -gt 0 ]; do
      printf '\n'
      blanks=$((blanks - 1))
    done
  } > "$tmp" || { rm -f -- "$tmp"; return 1; }
  mv -f "$tmp" "$unit_file" || { rm -f -- "$tmp"; return 1; }
}

gemini_bwrap_userns_mediated() {
  local root="${1:-/}" staged profiles
  staged="${root%/}/etc/apparmor.d/bwrap-userns-restrict"
  [ -f "$staged" ] || return 1
  profiles="${root%/}/sys/kernel/security/apparmor/profiles"
  if [ -f "$profiles" ] && ! grep -Fq bwrap "$profiles" 2>/dev/null; then
    return 1
  fi
  return 0
}

install_gemini_managed_bwrap() {
  local root="${1:-/}" host_dir="${root%/}/usr/local/lib/vm2api-gemini"
  local entry="${host_dir}/exec/bwrap" source
  command -v install >/dev/null || { err "Gemini 沙箱需要 install(1)"; return 1; }
  source="$(command -v bwrap)" || { err "Gemini 沙箱需要 bubblewrap（bwrap）"; return 1; }
  install -d -m 755 "${host_dir}/exec" || return 1
  if ! install -m 755 -- "$source" "$entry"; then
    err "无法安装 Gemini 受管 bwrap 入口: $entry"
    return 1
  fi
  ok "Gemini 受管 bwrap 入口已同步: $entry"
  return 0
}

# Prepare a scoped, unattached AppArmor profile for vm2api-gemini.service when
# the host restricts unprivileged user namespaces (e.g. Ubuntu 24.04).
# Never modifies kernel sysctls or attaches globally to /usr/bin/bwrap.
prepare_gemini_apparmor() {
  local root="${1:-/}" unit_path="${2:-}" directory profile candidate marker load_state
  [ -n "$unit_path" ] || unit_path="${root%/}/etc/systemd/system/vm2api-gemini.service"
  gemini_apparmor_userns_restricted "$root" || return 0
  command -v apparmor_parser >/dev/null || { err "Gemini 沙箱需要 apparmor_parser（请安装 apparmor 后重试）"; return 1; }
  directory="${root%/}/etc/apparmor.d"
  [ -f "$directory/abi/4.0" ] || { err "Gemini 沙箱 userns 需要 AppArmor ABI 4.0（缺少 $directory/abi/4.0）"; return 1; }
  command -v systemctl >/dev/null || { err "Gemini AppArmor 准备需要 systemctl"; return 1; }
  load_state="$(systemctl show --property=LoadState --value apparmor.service 2>/dev/null || true)"
  load_state="${load_state#"${load_state%%[![:space:]]*}"}"
  load_state="${load_state%"${load_state##*[![:space:]]}"}"
  [ "$load_state" = loaded ] || { err "apparmor.service 未加载（LoadState=${load_state:-unknown}），无法持久化 vm2api-gemini profile"; return 1; }
  check_gemini_unit_apparmor_profile "$unit_path" || return 1
  profile="$directory/vm2api-gemini"
  marker='# Managed by vm2api Gemini host userns preparation.'
  if [ -L "$profile" ] || { [ -e "$profile" ] && { [ ! -f "$profile" ] || [ "$(head -n 1 "$profile")" != "$marker" ]; }; }; then
    err "拒绝覆盖非 vm2api 管理的 AppArmor profile: $profile"
    return 1
  fi
  local bwrap_rule=""
  if gemini_bwrap_userns_mediated "$root"; then
    install_gemini_managed_bwrap "$root" || return 1
    bwrap_rule='  /usr/local/lib/vm2api-gemini/exec/bwrap ix,'
  fi
  candidate="$(mktemp "$directory/.vm2api-gemini.XXXXXX")" || return 1
  if ! printf '%s\n' \
    "$marker" \
    'abi <abi/4.0>,' \
    'profile vm2api-gemini flags=(unconfined) {' \
    '  userns,' \
    ${bwrap_rule:+"$bwrap_rule"} \
    '}' > "$candidate" || ! chmod 644 "$candidate"; then
    rm -f -- "$candidate"
    return 1
  fi
  if ! apparmor_parser -Q -K "$candidate"; then
    rm -f -- "$candidate"
    err "Gemini AppArmor profile 检查失败: $profile"
    return 1
  fi
  if ! apparmor_parser -r -K "$candidate"; then
    rm -f -- "$candidate"
    err "Gemini AppArmor profile 加载失败: $profile"
    return 1
  fi
  if ! mv -f "$candidate" "$profile"; then
    rm -f -- "$candidate"
    return 1
  fi
  ok "Gemini AppArmor userns profile 已加载并保存: $profile"
}

GEMINI_DEFAULT_FETCH_FILES=(
  scripts/fetch-default-gemini.py
)

# Releases before the Python port run Node helpers from their own Gemini scripts.
# The fetched files of the target tag decide this, not its version number.
gemini_target_needs_node_payload() {
  ! grep -Fq 'install-payload' "$1/scripts/gemini_agy_patch.py"
}

gemini_target_needs_node_grant() {
  grep -Fq 'fetch-artifact-grant.mjs' "$1/scripts/fetch-default-gemini.py"
}

# Delete together with the other legacy/ fallbacks (see the note above ops_argv).
GEMINI_NODE_PAYLOAD_FILES=(
  legacy/scripts/install-gemini-payload.mjs
  legacy/node/src/lib/gemini/payload.mjs
)

require_gemini_node() {
  local may_install="$1"
  gemini_node_supported && return 0
  if [ "$may_install" = 1 ] && command -v apt-get >/dev/null; then
    DEBIAN_FRONTEND=noninteractive apt-get update &&
      DEBIAN_FRONTEND=noninteractive apt-get install -y --no-install-recommends nodejs &&
      gemini_node_supported && return 0
  fi
  err "目标版本的 Gemini 组件需要支持 parseArgs 的 Node.js（Ubuntu 24.04：apt-get install nodejs）"
  return 1
}

# Resolve the artifact-grant helper path required by the target tag's
# scripts/fetch-artifact-grant.mjs: current tags import legacy/node/src/lib/gemini/artifact-grant.mjs,
# pre-cleanup tags import src/lib/gemini/artifact-grant.mjs, and historical v2.0.0..v2.0.141 /
# v1.5.146..v1.5.160 tags import src/lib/admin/artifact-grant.mjs.
fetch_gemini_artifact_grant_module() {
  local tag="$1" mode="$2" root="$3" check_source_root="${4:-0}" rel="legacy/node/src/lib/gemini/artifact-grant.mjs"
  if [ -f "${root}/scripts/fetch-artifact-grant.mjs" ]; then
    if grep -Fq '../src/lib/admin/artifact-grant.mjs' "${root}/scripts/fetch-artifact-grant.mjs"; then
      rel="src/lib/admin/artifact-grant.mjs"
    elif grep -Fq '../src/lib/gemini/artifact-grant.mjs' "${root}/scripts/fetch-artifact-grant.mjs"; then
      rel="src/lib/gemini/artifact-grant.mjs"
    fi
  fi
  if [ "$mode" = source ] && [ "$check_source_root" = 1 ]; then
    python3 - "${INSTALL_DIR}/${rel}" <<'PY' || return 1
import stat, sys
from pathlib import Path
source = Path(sys.argv[1])
for path in (source, *source.parents):
    info = path.lstat()
    expected = stat.S_ISREG if path == source else stat.S_ISDIR
    if not expected(info.st_mode) or info.st_uid != 0 or info.st_mode & 0o022:
        raise SystemExit('Gemini maintenance source code must be root-owned and not writable by other users')
PY
  fi
  fetch_gemini_host_file "$tag" "$mode" "$rel" "${root}/${rel}" || return 1
  chmod 644 "${root}/${rel}" || return 1
}

prepare_gemini_maintenance() (
  local tag="$1" mode="$2" root=/usr/local/lib/vm2api-gemini-maintenance
  local state=/var/lib/vm2api-gemini config=/etc/vm2api/gemini-maintenance.json
  local unit=/etc/systemd/system/vm2api-gemini-maintenance.service file
  # Not local: the exit trap of this subshell needs them. Only the sync job tells failures
  # apart (SYNC_EXIT_CODES in gemini-maintenance.py).
  bundle="" sync_status=10
  trap 'status=$?
    if [ "$status" != 0 ]; then
      # Keep whatever the configuration already points at.
      if [ -n "$bundle" ] && ! grep -Fqs -- "$bundle" /etc/vm2api/gemini-maintenance.json; then rm -rf -- "$bundle"; fi
      if [ "${COMMAND:-}" = sync-gemini-maintenance ]; then exit "$sync_status"; fi
    fi' EXIT
  [[ "$tag" =~ ^v[0-9]+\.[0-9]+\.[0-9]+$ ]] || { err "Gemini 维护组件需要固定发行标签"; return 1; }
  command -v systemctl >/dev/null || { err "Gemini 维护组件需要 systemd"; return 1; }
  if ! command -v python3 >/dev/null; then
    command -v apt-get >/dev/null || { err "请先安装 python3"; return 1; }
    DEBIAN_FRONTEND=noninteractive apt-get update && DEBIAN_FRONTEND=noninteractive apt-get install -y --no-install-recommends python3 || return 1
  fi
  for file in "$INSTALL_DIR" "$root" "$root/scripts" "$root/bundles" "$state" /etc/vm2api; do
    if [ ! -e "$file" ] && [ ! -L "$file" ]; then
      install -d -m 755 "$file" || return 1
      [ "$file" != "$state" ] || chmod 711 "$file" || return 1
    fi
    python3 - "$file" <<'PY' || return 1
import os, stat, sys
from pathlib import Path
for path in (Path(sys.argv[1]), *Path(sys.argv[1]).parents):
    info = path.lstat()
    if not stat.S_ISDIR(info.st_mode) or info.st_uid != 0 or info.st_mode & 0o022:
        raise SystemExit("Gemini maintenance paths must be root-owned real directories")
PY
  done
  bundle="$(mktemp -d "${root}/bundles/bundle-${tag}.XXXXXX")" || return 1
  local -a files=(scripts/gemini-maintenance.py scripts/gemini_host_apparmor.py scripts/gemini_agy_patch.py deploy/gemini-maintenance.service.example
    config/capacity-defaults.json scripts/gemini-host.py scripts/gemini_host_account.py scripts/gemini_host_inference.py
    scripts/gemini_host_native.py scripts/gemini-host-egress.sh "${GEMINI_DEFAULT_FETCH_FILES[@]}"
    deploy/payload.json deploy/gemini-host.service.example)
  fetch_maintenance_file() {
    local file="$1"
    if [ "$mode" = source ]; then
      python3 - "${INSTALL_DIR}/${file}" <<'PY' || return 1
import stat, sys
from pathlib import Path
source = Path(sys.argv[1])
for path in (source, *source.parents):
    info = path.lstat()
    expected = stat.S_ISREG if path == source else stat.S_ISDIR
    if not expected(info.st_mode) or info.st_uid != 0 or info.st_mode & 0o022:
        raise SystemExit('Gemini maintenance source code must be root-owned and not writable by other users')
PY
    fi
    if ! fetch_gemini_host_file "$tag" "$mode" "$file" "${bundle}/${file}"; then
      err "当前发行版不含完整 Gemini 维护组件: $file"
      rm -rf -- "$bundle"
      return 1
    fi
    chmod 644 "${bundle}/${file}" || return 1
  }
  for file in "${files[@]}"; do
    fetch_maintenance_file "$file" || return 1
  done
  if gemini_target_needs_node_payload "$bundle"; then
    for file in "${GEMINI_NODE_PAYLOAD_FILES[@]}"; do
      fetch_maintenance_file "$file" || return 1
    done
  fi
  if gemini_target_needs_node_grant "$bundle"; then
    fetch_maintenance_file scripts/fetch-artifact-grant.mjs || return 1
    if ! fetch_gemini_artifact_grant_module "$tag" "$mode" "$bundle" 1; then
      err "当前发行版不含完整 Gemini 维护组件: artifact-grant.mjs"
      rm -rf -- "$bundle"
      return 1
    fi
  fi
  python3 - "$bundle" "$INSTALL_DIR" <<'PY' || return 1
import json, os, re, shutil, stat, subprocess, sys
from pathlib import Path
bundle, install = Path(sys.argv[1]), Path(sys.argv[2]).resolve(strict=True)
descriptor = json.loads((bundle / 'deploy/payload.json').read_bytes()).get('geminiDefaultLinuxAmd64')
tag = descriptor['tag'] if descriptor is not None else ''
match = re.fullmatch(r'payload-[0-9]{4}\.[0-9]{2}\.[0-9]{2}-gemini-([0-9]+\.[0-9]+\.[0-9]+(?:-[A-Za-z0-9.-]+)?)', tag)
if descriptor is not None and not match:
    raise SystemExit('Invalid pinned Gemini release')
safe_ver = re.compile(r'[A-Za-z0-9][A-Za-z0-9.-]{0,63}')
def trusted_agy(agy, directory):
    try:
        resolved = agy.resolve(strict=True)
        if not resolved.is_relative_to(directory.resolve(strict=True)):
            raise ValueError('symlink escapes expected directory')
        if not stat.S_ISREG(resolved.lstat().st_mode):
            raise ValueError('not a regular file')
        # Check both the link location and its target: either directory chain
        # could otherwise let another user replace the executable after checking.
        pending = [agy, resolved]
        checked = set()
        while pending:
            candidate = pending.pop()
            if candidate in checked:
                continue
            checked.add(candidate)
            info = candidate.lstat()
            if info.st_uid != 0:
                raise ValueError('path is not root-owned')
            if stat.S_ISLNK(info.st_mode):
                link = candidate.readlink()
                pending.append(link if link.is_absolute() else candidate.parent / link)
            elif info.st_mode & 0o022:
                raise ValueError('path is writable by group or others')
            elif not (stat.S_ISREG(info.st_mode) or stat.S_ISDIR(info.st_mode)):
                raise ValueError('not a regular file or directory')
            if candidate != candidate.parent:
                pending.append(candidate.parent)
        return resolved
    except (OSError, ValueError, RuntimeError) as exc:
        print(f'Gemini agy version unknown: {agy}: {exc}', file=sys.stderr)
        return None
def probe_cli_version():
    declared = (descriptor or {}).get('cli_version')
    if isinstance(declared, str) and safe_ver.fullmatch(declared):
        return declared
    for mpath in (install / 'share/gemini/current/manifest.json', Path('/usr/local/lib/vm2api-gemini/current/manifest.json'), bundle / 'manifest.json'):
        try:
            cand = json.loads(mpath.read_bytes()).get('cli_version')
            if isinstance(cand, str) and safe_ver.fullmatch(cand):
                return cand
        except (OSError, ValueError):
            pass
    host_root = Path('/usr/local/lib/vm2api-gemini')
    candidates = [(install / 'share/gemini/current/agy', install / 'share/gemini'), (host_root / 'current/agy', host_root)]
    defaults_root = Path('/usr/local/lib/vm2api-gemini/defaults')
    if defaults_root.is_dir():
        candidates.extend((p, defaults_root) for p in sorted(defaults_root.glob('*/agy'), key=lambda p: p.lstat().st_mtime, reverse=True))
    if which_agy := shutil.which('agy'):
        candidates.append((Path(which_agy), Path(which_agy).parent))
    for agy, directory in candidates:
        try:
            agy = trusted_agy(agy, directory)
            if agy is None or not os.access(agy, os.X_OK):
                continue
            with agy.open('rb') as fh:
                if fh.read(4) != b'\x7fELF':
                    continue
            res = subprocess.run([str(agy), '--version'], capture_output=True, text=True, timeout=3, env={'PATH': '/usr/bin:/bin', 'AGY_CLI_DISABLE_AUTO_UPDATE': 'true'})
            if res.returncode == 0 and res.stdout:
                first = res.stdout.strip().splitlines()[0].strip()
                if safe_ver.fullmatch(first):
                    return first
        except (OSError, subprocess.SubprocessError):
            pass
    return 'latest'
catalog = [{'id': tag, 'version': match[1], 'cli_version': probe_cli_version()}] if match else []
(bundle / 'catalog.json').write_text(json.dumps(catalog) + '\n')
(bundle / 'maintenance-config.json').write_text(json.dumps({'install_dir': str(install), 'bundle_dir': str(bundle)}) + '\n')
PY
  printf '%s\n' "${tag#v}" > "$bundle/VERSION" && printf '%s\n' "$GITHUB_REPO" > "$bundle/REPOSITORY" || return 1
  # Older releases have no --check.
  if grep -Fq -- '"--check"' "$bundle/scripts/gemini-maintenance.py" &&
    ! python3 -I "$bundle/scripts/gemini-maintenance.py" --config "$bundle/maintenance-config.json" --check; then
    err "下载的 Gemini 维护组件无法在本机启动，未改动现有组件"
    return 1
  fi
  sync -f "$bundle" || return 1

  # Everything is downloaded and checked; only the replacement below needs the locks. The shared
  # maintenance lock keeps other maintenance out without refusing requests, which take it shared
  # too; the stage lock keeps a second installer out.
  sync_status=11
  for file in "$state/maintenance-stage.lock" "$state/maintenance.lock"; do
    if [ ! -e "$file" ] && [ ! -L "$file" ]; then (umask 077; set -C; : > "$file") || return 1; fi
    [ ! -L "$file" ] && [ -f "$file" ] && [ "$(stat -c '%u:%a:%h' "$file")" = 0:600:1 ] || return 1
  done
  exec 8<>"$state/maintenance-stage.lock" 9<>"$state/maintenance.lock" || return 1
  flock -w 30 8 && flock -s -w 30 9 || { err "Gemini 正在维护，请稍后重试"; return 1; }
  if [ -e "$state/maintenance.pending" ] || [ -L "$state/maintenance.pending" ]; then
    err "Gemini 上次维护未完成；请先通过既有维护服务恢复，再更新维护组件"
    return 1
  fi
  sync_status=12
  for file in "$config" "$root/scripts/gemini-maintenance.py" "$root/scripts/gemini_host_apparmor.py" "$root/scripts/gemini_agy_patch.py" "$unit"; do
    if [ -e "$file" ] || [ -L "$file" ]; then
      [ ! -L "$file" ] && [ -f "$file" ] && [ "$(stat -c '%u:%h' "$file")" = 0:1 ] || { err "拒绝覆盖不受信的维护文件"; return 1; }
      local permissions
      permissions="$(stat -c %a "$file")" || return 1
      [ "$((0$permissions & 022))" -eq 0 ] || { err "拒绝覆盖可被其他用户写入的维护文件"; return 1; }
    fi
  done
  getent group vm2api >/dev/null || groupadd --system vm2api || return 1
  atomic_maintenance_file() {
    python3 - "$1" "$2" "$3" <<'PY'
import os, shutil, sys, tempfile
from pathlib import Path
source, target, mode = Path(sys.argv[1]), Path(sys.argv[2]), int(sys.argv[3], 8)
fd, temporary = tempfile.mkstemp(prefix='.' + target.name + '.', dir=target.parent)
try:
    with os.fdopen(fd, 'wb') as output, source.open('rb') as input_file:
        os.fchmod(output.fileno(), mode)
        shutil.copyfileobj(input_file, output)
        output.flush()
        os.fsync(output.fileno())
    os.replace(temporary, target)
    directory = os.open(target.parent, os.O_RDONLY | os.O_DIRECTORY)
    try:
        os.fsync(directory)
    finally:
        os.close(directory)
finally:
    Path(temporary).unlink(missing_ok=True)
PY
  }
  local backup was_active=0 was_enabled=0 restored=1
  backup="$(mktemp -d "$root/.bootstrap-backup.XXXXXX")" || return 1
  systemctl is-active --quiet vm2api-gemini-maintenance.service && was_active=1
  systemctl is-enabled --quiet vm2api-gemini-maintenance.service && was_enabled=1
  [ ! -f "$config" ] || install -m 600 "$config" "$backup/config.json" || return 1
  [ ! -f "$root/scripts/gemini-maintenance.py" ] || install -m 644 "$root/scripts/gemini-maintenance.py" "$backup/daemon.py" || return 1
  [ ! -f "$root/scripts/gemini_host_apparmor.py" ] || install -m 644 "$root/scripts/gemini_host_apparmor.py" "$backup/apparmor.py" || return 1
  [ ! -f "$root/scripts/gemini_agy_patch.py" ] || install -m 644 "$root/scripts/gemini_agy_patch.py" "$backup/agy_patch.py" || return 1
  [ ! -f "$unit" ] || install -m 644 "$unit" "$backup/service" || return 1
  # The configuration comes last: the daemon runs the bundle it names (run_configured_bundle), so
  # until then a reboot still starts the previous release.
  if atomic_maintenance_file "$bundle/scripts/gemini-maintenance.py" "$root/scripts/gemini-maintenance.py" 644 &&
    atomic_maintenance_file "$bundle/scripts/gemini_host_apparmor.py" "$root/scripts/gemini_host_apparmor.py" 644 &&
    atomic_maintenance_file "$bundle/scripts/gemini_agy_patch.py" "$root/scripts/gemini_agy_patch.py" 644 &&
    atomic_maintenance_file "$bundle/deploy/gemini-maintenance.service.example" "$unit" 644 &&
    atomic_maintenance_file "$bundle/maintenance-config.json" "$config" 600 &&
    systemctl daemon-reload && systemctl enable vm2api-gemini-maintenance.service && systemctl restart vm2api-gemini-maintenance.service; then
    ok "Gemini 维护服务已就绪，可在设置 → Gemini 维护 操作"
    return 0
  fi
  systemctl stop vm2api-gemini-maintenance.service || warn "无法停止未就绪的维护服务"
  if [ -f "$backup/config.json" ]; then atomic_maintenance_file "$backup/config.json" "$config" 600 || restored=0; else rm -f -- "$config" || restored=0; fi
  if [ -f "$backup/daemon.py" ]; then atomic_maintenance_file "$backup/daemon.py" "$root/scripts/gemini-maintenance.py" 644 || restored=0; else rm -f -- "$root/scripts/gemini-maintenance.py" || restored=0; fi
  if [ -f "$backup/apparmor.py" ]; then atomic_maintenance_file "$backup/apparmor.py" "$root/scripts/gemini_host_apparmor.py" 644 || restored=0; else rm -f -- "$root/scripts/gemini_host_apparmor.py" || restored=0; fi
  if [ -f "$backup/agy_patch.py" ]; then atomic_maintenance_file "$backup/agy_patch.py" "$root/scripts/gemini_agy_patch.py" 644 || restored=0; else rm -f -- "$root/scripts/gemini_agy_patch.py" || restored=0; fi
  if [ -f "$backup/service" ]; then atomic_maintenance_file "$backup/service" "$unit" 644 || restored=0; else rm -f -- "$unit" || restored=0; fi
  systemctl daemon-reload || restored=0
  [ "$was_enabled" = 1 ] || systemctl disable vm2api-gemini-maintenance.service || warn "无法恢复维护服务的启用状态"
  if [ "$restored" = 1 ] && [ "$was_active" = 1 ]; then
    systemctl restart vm2api-gemini-maintenance.service || warn "既有维护服务恢复失败，请检查 systemd 日志"
  fi
  [ "$restored" = 1 ] || sync_status=13
  err "Gemini 维护组件更新失败；恢复状态=${restored}，备份目录=${backup}"
  return 1
)

# $3: "install" (one-click install) and "required" (prepare-gemini) set the host up even without a
# package; an upgrade passes nothing and leaves a host that never had Gemini alone.
prepare_gemini_host() (
  local PATH=/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin
  local tag="$1" mode="$2"
  local manual_source="${GEMINI_PAYLOAD_SOURCE:-${VM2API_GEMINI_PAYLOAD_SOURCE:-$(env_get VM2API_GEMINI_PAYLOAD_SOURCE)}}"
  local source="$manual_source"
  if [ "$NO_START" = 1 ]; then
    info "--no-start：已跳过 Gemini 宿主服务和载荷准备"
    return 0
  fi
  if [ -z "$source" ] && { [ "$HOST_ARCH" != amd64 ] || [ "$(uname -s)" != Linux ]; }; then
    info "Gemini 宿主仅支持 Linux amd64，已跳过"
    return 0
  fi
  if [ "$HOST_ARCH" != amd64 ] || [ "$(uname -s)" != Linux ] ||
    { [ -n "$source" ] && [[ ! "$source" =~ ^/[A-Za-z0-9._/-]+$ ]]; } ||
    [[ ! "$INSTALL_DIR" =~ ^/[A-Za-z0-9._/-]+$ ]]; then
    err "Gemini 需要 Linux amd64，安装目录和签名载荷目录必须为不含空格的绝对路径"
    return 1
  fi
  prepare_gemini_maintenance "$tag" "$mode" || return 1

  local host_dir=/usr/local/lib/vm2api-gemini
  local defaults_dir="${host_dir}/defaults"
  local legacy_default_source="${defaults_dir}/0.3.0"
  local default_source="$legacy_default_source"
  local unit=/etc/systemd/system/vm2api-gemini.service
  local current="${INSTALL_DIR}/share/gemini/current"
  local existing_exec_start="" existing_public_key="" existing_egress=""
  if command -v systemctl >/dev/null; then
    existing_exec_start="$(systemctl show --property=ExecStart --value vm2api-gemini.service 2>/dev/null)" || existing_exec_start=""
  fi
  if [ -z "$existing_exec_start" ] && [ -f "$unit" ]; then
    existing_exec_start="$(grep -m1 -E '^[[:space:]]*ExecStart=' "$unit" 2>/dev/null | sed 's/^[[:space:]]*ExecStart=//')" || existing_exec_start=""
  fi
  if [ -n "$existing_exec_start" ]; then
    local source_pattern='(^|[[:space:]])--payload-source(=|[[:space:]]+)(/[A-Za-z0-9._/-]+)([[:space:]]|$)'
    local pubkey_pattern='(^|[[:space:]])--public-key(=|[[:space:]]+)(/[A-Za-z0-9._/-]+)([[:space:]]|$)'
    local egress_pattern='(^|[[:space:]])--egress(=|[[:space:]]+)(/[A-Za-z0-9._/-]+)([[:space:]]|$)'
    if [ -z "$source" ] && [[ "$existing_exec_start" =~ $source_pattern ]] &&
      [[ "${BASH_REMATCH[3]}" != "${defaults_dir}/"* ]]; then
      # Keep an external manual source supplied by an existing unit/drop-in without copying it into .env.
      source="${BASH_REMATCH[3]}"
    fi
    if [[ "$existing_exec_start" =~ $pubkey_pattern ]]; then
      existing_public_key="${BASH_REMATCH[3]}"
    fi
    if [[ "$existing_exec_start" =~ $egress_pattern ]]; then
      existing_egress="${BASH_REMATCH[3]}"
    fi
  fi
  if [ "$mode" != source ] && ! command -v curl >/dev/null; then
    err "Gemini 宿主机缺少 curl；请用包管理器安装 curl 后重试"
    return 1
  fi
  local installed=0 want_default=0 use_default=0 default_args="" staging file dependency status host_mode
  local has_manual_verifier=0
  if [ -e /etc/vm2api/gemini-release.json ] || [[ "$existing_exec_start" == *"--release-verifier"* ]]; then
    has_manual_verifier=1
  fi
  if [ -e "$current" ] || [ -L "$current" ]; then
    installed=1
    if [ -z "$source" ] && [ "$has_manual_verifier" = 0 ]; then
      # Recognize default installs created either by install.sh (defaults/0.3.0 or defaults/<digest>)
      # or by vm2api-gemini-maintenance (which writes defaults/<digest>/crag-license-public.pem).
      if { [ -f "${current}/manifest.json" ] && [ -f "${legacy_default_source}/manifest.json" ] &&
        cmp -s -- "${current}/manifest.json" "${legacy_default_source}/manifest.json"; } ||
        [[ "$existing_public_key" == "${defaults_dir}/"*"/crag-license-public.pem" ]] ||
        { [ -f "$unit" ] && grep -Eq -- "--default-public-key(=|[[:space:]]+)${defaults_dir}/[^[:space:]]+/gemini-ed25519\.pub([[:space:]]|\$)" "$unit"; } ||
        { [ -f "${current}/manifest.json" ] && grep -Fq '"family"' "${current}/manifest.json" &&
          grep -Fq '"crag"' "${current}/manifest.json" && grep -Fq '"encrypted"' "${current}/manifest.json"; }; then
        want_default=1
      fi
    fi
  elif [ -z "$source" ]; then
    want_default=1
  fi

  staging="$(mktemp -d)" || { err "无法创建 Gemini 临时目录"; return 1; }
  trap 'rm -rf -- "$staging"' EXIT
  if [ "$want_default" = 1 ]; then
    file=deploy/payload.json
    if fetch_gemini_host_file "$tag" "$mode" "$file" "${staging}/${file}"; then
      # Detect the marker on old releases without a host JSON interpreter.
      # The downloader validates the descriptor before using it.
      if grep -Fq '"geminiDefaultLinuxAmd64"' "${staging}/${file}"; then
        use_default=1
      fi
    else
      status=$?
      [ "$status" = 44 ] || { err "无法获取 ${tag} 的 ${file}；请检查网络或本地源码"; return 1; }
    fi
    if [ "$use_default" = 0 ]; then
      if [ "$installed" = 1 ]; then
        # Keep the installed payload and its trusted key; still refresh host scripts, unit and
        # maintenance so the host stays in step with the upgraded control plane.
        info "${tag} 不再提供 Gemini 默认载荷；保留已安装的载荷，只更新宿主服务"
      else
        info "CRAGGemini 内核需订阅后下载，本次只准备宿主环境（已有本地签名载荷可用 --gemini-payload-source DIR 指定）"
        if [ ! -f "$unit" ] && [ "${3:-}" != required ] &&
          { [ "${3:-}" != install ] || ! grep -Fq '"geminiPublicKeyPin"' "${staging}/${file}" 2>/dev/null; }; then
          info "本机未启用 Gemini 宿主服务，已跳过；需要时执行 prepare-gemini，或订阅后在面板「设置 → Google → 宿主」安装"
          return 0
        fi
      fi
    fi
  fi

  if ! command -v systemctl >/dev/null; then
    err "Gemini 宿主服务需要 systemd；请在支持 systemd 的 Linux 宿主机上执行"
    return 1
  fi
  if { [ "$mode" != source ] || [ "$use_default" = 1 ] || [ "$installed" = 1 ] || [ -n "$source" ]; } &&
    ! command -v curl >/dev/null; then
    err "Gemini 宿主机缺少 curl；请用包管理器安装 curl 后重试"
    return 1
  fi
  if ! systemctl show --property=Version --value >/dev/null; then
    err "Gemini 宿主服务需要正在运行的 systemd；请在 Linux 宿主机上执行，不要在控制面容器内执行"
    return 1
  fi
  if systemctl is-active --quiet gemini-host.service; then
    err "旧版 gemini-host.service 正在运行；请先迁移该服务，避免争用控制 socket"
    return 1
  fi
  local missing_dependencies=0
  if [ "$use_default" = 1 ]; then
    prepare_gemini_dependencies || return 1
  elif [ -n "${3:-}" ]; then
    # The service can wait for its package without them, and diagnosis names what is missing.
    prepare_gemini_dependencies || missing_dependencies=1
  fi
  if ! command -v python3 >/dev/null; then
    err "Gemini 需要 python3（Ubuntu 24.04：apt-get install python3）"
    return 1
  fi
  local use_apparmor=0
  if gemini_apparmor_userns_restricted /; then
    prepare_gemini_apparmor / "$unit" || return 1
    use_apparmor=1
  fi

  local -a files=(deploy/gemini-host.service.example config/capacity-defaults.json scripts/gemini-host.py scripts/gemini_host_apparmor.py scripts/gemini_agy_patch.py
    scripts/fetch-default-gemini.py scripts/gemini_host_account.py scripts/gemini_host_inference.py scripts/gemini_host_native.py
    scripts/gemini-host-egress.sh)
  for file in "${files[@]}"; do
    if ! fetch_gemini_host_file "$tag" "$mode" "$file" "${staging}/${file}"; then
      err "无法获取 ${tag} 的 Gemini 宿主服务文件: $file"
      return 1
    fi
  done
  if gemini_target_needs_node_payload "$staging"; then
    require_gemini_node "$use_default" || return 1
    for file in "${GEMINI_NODE_PAYLOAD_FILES[@]}"; do
      if ! fetch_gemini_host_file "$tag" "$mode" "$file" "${staging}/${file}"; then
        err "无法获取 ${tag} 的 Gemini 宿主服务文件: $file"
        return 1
      fi
      files+=("$file")
    done
  fi

  if [ ! -e "$host_dir" ] && [ ! -L "$host_dir" ]; then
    install -d -m 755 "$host_dir" || return 1
  fi
  if [ -L "$host_dir" ] || [ ! -d "$host_dir" ] || [ ! -O "$host_dir" ] ||
    ! host_mode="$(stat -c '%a' -- "$host_dir")" || [ "$((0$host_mode & 022))" -ne 0 ]; then
    err "Gemini 宿主目录必须由 root 拥有且不可由其他用户写入: ${host_dir}"
    return 1
  fi
  local host_egress="${host_dir}/bin/kin-egress"
  if [ -f "$host_egress" ] && [ ! -L "$host_egress" ] && [ ! -f "${staging}/deploy/payload.json" ] &&
    ! fetch_gemini_host_file "$tag" "$mode" deploy/payload.json "${staging}/deploy/payload.json"; then
    err "无法获取 ${tag} 的 deploy/payload.json；请检查网络或本地源码"
    return 1
  fi
  local default_manifest_sha="" default_pubkey_sha=""
  if [ "$use_default" = 1 ]; then
    for file in "${GEMINI_DEFAULT_FETCH_FILES[@]}"; do
      if [ ! -f "${staging}/${file}" ] && ! fetch_gemini_host_file "$tag" "$mode" "$file" "${staging}/${file}"; then
        err "${tag} 缺少 Gemini 默认载荷下载脚本或服务模板配置"
        return 1
      fi
    done
    if gemini_target_needs_node_grant "$staging"; then
      require_gemini_node "$use_default" || return 1
      if ! fetch_gemini_host_file "$tag" "$mode" scripts/fetch-artifact-grant.mjs "${staging}/scripts/fetch-artifact-grant.mjs" ||
        ! fetch_gemini_artifact_grant_module "$tag" "$mode" "$staging" 0; then
        err "${tag} 缺少 Gemini 默认载荷下载脚本或服务模板配置"
        return 1
      fi
    fi
    if ! grep -Fq '@DEFAULT_PAYLOAD_ARGS@' "${staging}/${files[0]}"; then
      err "${tag} 缺少 Gemini 默认载荷下载脚本或服务模板配置"
      return 1
    fi
    local pin_meta
    pin_meta="$(python3 - "${staging}/deploy/payload.json" <<'PY'
import json, re, sys
data = json.loads(open(sys.argv[1], encoding="utf-8").read())
d = data.get("geminiDefaultLinuxAmd64") or {}
assets = d.get("assets") or {}
m = (assets.get("manifest.json") or {}).get("sha256") or ""
p = (assets.get("crag-license-public.pem") or {}).get("sha256") or ""
hex64 = lambda v: v if isinstance(v, str) and re.fullmatch(r"[0-9a-f]{64}", v) else ""
print(hex64(m), hex64(p))
PY
    )" || pin_meta=""
    read -r default_manifest_sha default_pubkey_sha <<< "$pin_meta"
    # Verify that an existing CRAG installation actually trusts the pinned default issuer key
    # before treating it as default-managed; custom-signed payloads must never be overwritten.
    if [ "$installed" = 1 ] && [ -n "$default_pubkey_sha" ] &&
      [[ "$existing_public_key" != "${defaults_dir}/"*"/crag-license-public.pem" ]]; then
      local key_to_check=""
      if [ -n "$existing_public_key" ] && [ -f "$existing_public_key" ]; then
        key_to_check="$existing_public_key"
      elif [ -f "${current}/crag-license-public.pem" ]; then
        key_to_check="${current}/crag-license-public.pem"
      fi
      if [ -n "$key_to_check" ] && ! python3 - "$key_to_check" "$default_pubkey_sha" <<'PY'
import hashlib, sys
raise SystemExit(0 if hashlib.sha256(open(sys.argv[1], "rb").read()).hexdigest() == sys.argv[2] else 1)
PY
      then
        use_default=0
      fi
    fi
  fi
  local crag_data_dir="${INSTALL_DIR}/data"
  if [ ! -d "$crag_data_dir" ] && [ -d "${INSTALL_DIR}/src/data/crag-gemini-subscription" ]; then
    crag_data_dir="${INSTALL_DIR}/src/data"
  fi
  if [ -f "${INSTALL_DIR}/.env" ]; then
    local env_data_dir
    env_data_dir="$(grep -m1 '^KIN_DATA_DIR=' "${INSTALL_DIR}/.env" | cut -d= -f2- | tr -d '\r' | sed -e "s/^['\"]//" -e "s/['\"]$//")" || true
    if [[ "$env_data_dir" == /* && "$env_data_dir" != *[[:space:]\|]* ]]; then
      local env_data_clean="${env_data_dir%/}"
      if { [ "$env_data_clean" != "/opt/vm2api/data" ] || [ "$INSTALL_DIR" = "/opt/vm2api" ] || [ -d "/opt/vm2api/data/crag-gemini-subscription" ]; } &&
        { [ -d "$env_data_clean" ] || [ -d "$(dirname "$env_data_clean")" ]; }; then
        crag_data_dir="$env_data_clean"
      fi
    fi
  fi
  if [ "$use_default" = 1 ]; then
    # Use a content-addressed cache directory matching gemini-maintenance.py so upgrading to
    # a newer CRAGGemini release never collides with an earlier defaults/0.3.0 cache.
    if [ -n "$default_manifest_sha" ]; then
      default_source="${defaults_dir}/${default_manifest_sha}"
    fi
    if [ ! -e "${defaults_dir}" ] && [ ! -L "${defaults_dir}" ]; then
      install -d -m 700 "${defaults_dir}" || return 1
    fi
    local -a fetch_args=(--manifest "${staging}/deploy/payload.json" --dest "$default_source")
    if [ -d "${crag_data_dir}/crag-gemini-subscription" ] && grep -Fq -- '--subscription-dir' "${staging}/scripts/fetch-default-gemini.py"; then
      fetch_args+=(--subscription-dir "${crag_data_dir}/crag-gemini-subscription")
    fi
    if grep -Fq -- '--reuse-agy' "${staging}/scripts/fetch-default-gemini.py"; then
      local reuse_agy_candidate=""
      if [ -f "${current}/agy" ] && [ ! -L "${current}/agy" ]; then
        reuse_agy_candidate="${current}/agy"
      elif [ -f "${legacy_default_source}/agy" ] && [ ! -L "${legacy_default_source}/agy" ]; then
        reuse_agy_candidate="${legacy_default_source}/agy"
      fi
      if [ -n "$reuse_agy_candidate" ]; then
        fetch_args+=(--reuse-agy "$reuse_agy_candidate")
      fi
    fi
    if ! python3 -I "${staging}/scripts/fetch-default-gemini.py" "${fetch_args[@]}"; then
      err "无法准备 Gemini 默认签名载荷；请检查上述错误后重新执行 prepare-gemini"
      return 1
    fi
    if [ -f "${default_source}/crag-license-public.pem" ]; then
      default_args=""
    else
      default_args="--default-public-key ${default_source}/gemini-ed25519.pub --default-release-verifier ${default_source}/gemini-release.json"
    fi
    if [ -z "$source" ]; then
      source="$default_source"
    fi
  fi

  getent group vm2api >/dev/null || groupadd --system vm2api || return 1
  install -d -m 755 "${INSTALL_DIR}/share/gemini" || return 1
  for file in "${files[@]:1}"; do
    install -D -m 644 "${staging}/${file}" "${host_dir}/${file}" || return 1
  done
  local source_arg="${source:+--payload-source $source}"
  local public_key_path=/etc/vm2api/gemini-ed25519.pub
  if [ "$use_default" = 1 ] && [ -f "${default_source}/crag-license-public.pem" ]; then
    public_key_path="${default_source}/crag-license-public.pem"
  elif [ -n "$existing_public_key" ] && [ -f "$existing_public_key" ]; then
    public_key_path="$existing_public_key"
  fi
  # The unit keeps the exit helper it points at; the host copy itself is brought to this
  # release's pin below.
  local egress_path="${INSTALL_DIR}/bin/kin-egress"
  if [ "$existing_egress" = "$host_egress" ] && [ -x "$host_egress" ] && [ ! -L "$host_egress" ]; then
    egress_path="$host_egress"
  fi
  local crag_host_dir="${crag_data_dir}/crag-gemini-subscription/public"
  sed -e "s|@INSTALL_DIR@/data/crag-gemini-subscription/public|${crag_host_dir}|g" \
    -e "s|@INSTALL_DIR@/src/data/crag-gemini-subscription/public|${crag_host_dir}|g" \
    -e "s|--egress @INSTALL_DIR@/bin/kin-egress|--egress ${egress_path}|g" \
    -e "s|@INSTALL_DIR@|${INSTALL_DIR}|g" -e "s|@PAYLOAD_SOURCE_ARG@|${source_arg}|g" \
    -e "s|@DEFAULT_PAYLOAD_ARGS@|${default_args}|g" \
    -e "s|--public-key /etc/vm2api/gemini-ed25519.pub|--public-key ${public_key_path}|g" \
    "${staging}/${files[0]}" > "${staging}/vm2api-gemini.service" || return 1
  if [ "$use_apparmor" = 1 ]; then
    render_gemini_unit_apparmor "${staging}/vm2api-gemini.service" || return 1
  fi

  local -a agy_status_args=()
  if grep -Fq -- '--payload-manifest' "${staging}/scripts/gemini_agy_patch.py"; then
    agy_status_args=(--payload-manifest "${current}/manifest.json")
  fi

  sync_gemini_agy_for_payload() {
    local target_dir="$1" stop_service="${2:-0}" reuse_candidate="${3:-}"
    local manifest_file="${target_dir}/manifest.json" agy_file="${target_dir}/agy"
    local fetcher_script="${staging}/scripts/fetch-default-gemini.py"
    [ -f "$manifest_file" ] && [ ! -L "$manifest_file" ] || return 0
    [ -f "$fetcher_script" ] || return 0
    if grep -Fq -- '--payload-manifest' "$fetcher_script"; then
      local check_rc=0
      python3 -I "$fetcher_script" --agy-only --check-only \
        --payload-manifest "$manifest_file" --dest "$agy_file" >/dev/null || check_rc=$?
      if [ "$check_rc" -eq 0 ]; then
        return 0
      fi
      if [ "$check_rc" -ne 10 ]; then
        err "Antigravity CLI (agy) 与载荷清单校验失败，请检查 ${manifest_file}"
        return 1
      fi
      local staged_agy
      staged_agy="$(mktemp "${target_dir}/.agy-sync.XXXXXX")" || return 1
      local -a sync_args=(--agy-only --payload-manifest "$manifest_file" --dest "$staged_agy")
      if [ -n "$reuse_candidate" ] && [ -f "$reuse_candidate" ] && [ ! -L "$reuse_candidate" ]; then
        sync_args+=(--reuse-agy "$reuse_candidate")
      elif [ -f "$agy_file" ] && [ ! -L "$agy_file" ]; then
        sync_args+=(--reuse-agy "$agy_file")
      fi
      if ! python3 -I "$fetcher_script" "${sync_args[@]}"; then
        rm -f -- "$staged_agy"
        err "无法按载荷清单自动升级或验证 Antigravity CLI (agy)，已保留原文件"
        return 1
      fi
      if [ "$stop_service" = 1 ]; then
        systemctl stop vm2api-gemini.service 2>/dev/null || true
      fi
      if ! chmod 755 "$staged_agy" || ! mv -f -- "$staged_agy" "$agy_file"; then
        rm -f -- "$staged_agy"
        if [ "$stop_service" = 1 ]; then
          systemctl start vm2api-gemini.service 2>/dev/null || true
        fi
        err "无法原子替换 Antigravity CLI (agy)"
        return 1
      fi
      return 2
    fi
    return 0
  }

  # When an older payload is already installed in share/gemini/current, /install-payload
  # does not overwrite current. Stage-verify and atomically swap current when upgrading
  # from a newer default or explicit --gemini-payload-source, and auto-upgrade agy to
  # satisfy the payload manifest.
  local swapped_old="" swap_source="" swap_pubkey="$public_key_path"
  if [ "$use_default" = 1 ] && [ "$installed" = 1 ] && [ ! -L "$current" ] && [ -d "$current" ] &&
    { [ ! -f "${current}/manifest.json" ] || ! cmp -s -- "${current}/manifest.json" "${default_source}/manifest.json" ||
      [ ! -f "${current}/agy" ] || ! cmp -s -- "${current}/agy" "${default_source}/agy" ||
      ! python3 -I "${staging}/scripts/gemini_agy_patch.py" status --require-verified --path "${current}/agy" >/dev/null 2>&1; }; then
    swap_source="$default_source"
  elif [ -n "$GEMINI_PAYLOAD_SOURCE" ] && [ "$installed" = 1 ] && [ ! -L "$current" ] && [ -d "$current" ] &&
    [ -f "${GEMINI_PAYLOAD_SOURCE}/manifest.json" ] &&
    { [ ! -f "${current}/manifest.json" ] || ! cmp -s -- "${current}/manifest.json" "${GEMINI_PAYLOAD_SOURCE}/manifest.json" ||
      { [ -f "${GEMINI_PAYLOAD_SOURCE}/agy" ] && [ ! -L "${GEMINI_PAYLOAD_SOURCE}/agy" ] &&
        { [ ! -f "${current}/agy" ] ||
          ! python3 -I "${staging}/scripts/fetch-default-gemini.py" --agy-only --check-only \
            --payload-manifest "${GEMINI_PAYLOAD_SOURCE}/manifest.json" --dest "${current}/agy" >/dev/null 2>&1; }; }; }; then
    swap_source="$GEMINI_PAYLOAD_SOURCE"
    if [ ! -f "$swap_pubkey" ] && [ -f "${GEMINI_PAYLOAD_SOURCE}/crag-license-public.pem" ]; then
      swap_pubkey="${GEMINI_PAYLOAD_SOURCE}/crag-license-public.pem"
    fi
  fi

  if [ -n "$swap_source" ]; then
    if [ -e /var/lib/vm2api-gemini/maintenance.pending ] || [ -L /var/lib/vm2api-gemini/maintenance.pending ]; then
      err "Gemini 上次维护未完成；请先在面板恢复后再升级载荷"
      return 1
    fi
    local staged_payload
    staged_payload="$(mktemp -d "${INSTALL_DIR}/share/gemini/.prepare-payload.XXXXXX")" || return 1
    rmdir "$staged_payload" || return 1
    local -a installer=(python3 -I "${staging}/scripts/gemini_agy_patch.py" install-payload)
    if gemini_target_needs_node_payload "$staging"; then
      installer=(node "${staging}/legacy/scripts/install-gemini-payload.mjs")
    fi
    if ! "${installer[@]}" \
      --source "$swap_source" --public-key "$swap_pubkey" --dest "$staged_payload"; then
      rm -rf -- "$staged_payload"
      err "新版本 CRAGGemini 签名载荷校验失败，已保留现有版本"
      return 1
    fi
    local staged_sync_rc=0
    sync_gemini_agy_for_payload "$staged_payload" 0 "${current}/agy" || staged_sync_rc=$?
    if [ "$staged_sync_rc" -eq 1 ]; then
      rm -rf -- "$staged_payload"
      return 1
    fi
    systemctl stop vm2api-gemini.service 2>/dev/null || true
    if ! python3 - "$staged_payload" "$current" <<'PY'
import ctypes, os, sys
from pathlib import Path
src, dst = Path(sys.argv[1]), Path(sys.argv[2])
libc = ctypes.CDLL("libc.so.6", use_errno=True)
AT_FDCWD = -100
RENAME_EXCHANGE = 2
rc = libc.renameat2(AT_FDCWD, os.fsencode(src), AT_FDCWD, os.fsencode(dst), RENAME_EXCHANGE)
if rc != 0:
    bak = dst.parent / f".prepare-prev.{os.getpid()}"
    os.rename(dst, bak)
    try:
        os.rename(src, dst)
    except BaseException:
        os.rename(bak, dst)
        raise
    os.rename(bak, src)
PY
    then
      rm -rf -- "$staged_payload"
      systemctl start vm2api-gemini.service 2>/dev/null || true
      err "无法原子切换 CRAGGemini 签名载荷，已保留现有版本"
      return 1
    fi
    swapped_old="$staged_payload"
  elif [ "$installed" = 1 ] && [ ! -L "$current" ] && [ -d "$current" ]; then
    local agy_sync_rc=0
    sync_gemini_agy_for_payload "$current" 1 || agy_sync_rc=$?
    if [ "$agy_sync_rc" -eq 1 ]; then
      return 1
    elif [ "$agy_sync_rc" -eq 2 ]; then
      ok "已按当前载荷清单自动对齐 Antigravity CLI (agy)"
    elif [ -f "${current}/agy" ] && [ ! -L "${current}/agy" ]; then
      local agy_patch_rc=0
      python3 -I "${staging}/scripts/gemini_agy_patch.py" status --require-verified --path "${current}/agy" "${agy_status_args[@]}" >/dev/null 2>&1 || agy_patch_rc=$?
      if [ "$agy_patch_rc" -eq 1 ]; then
        local staged_agy
        staged_agy="$(mktemp "${current}/.agy-patch.XXXXXX")" || return 1
        if ! cp -p -- "${current}/agy" "$staged_agy" ||
          ! python3 -I "${staging}/scripts/gemini_agy_patch.py" patch --no-backup --path "$staged_agy" >/dev/null; then
          rm -f -- "$staged_agy"
          err "无法为已安装的旧版 Antigravity CLI (agy) 自动应用资格补丁，已保留原文件"
          return 1
        fi
        systemctl stop vm2api-gemini.service 2>/dev/null || true
        if ! chmod 755 "$staged_agy" || ! mv -f -- "$staged_agy" "${current}/agy"; then
          rm -f -- "$staged_agy"
          err "无法原子替换已打补丁的 Antigravity CLI (agy)"
          return 1
        fi
      fi
    fi
  fi

  # Bring the host copy of the exit helper to this release's pin, taking the bytes from the
  # install copy. Its previous file is kept beside it until the service has restarted.
  local egress_prev=""
  if [ -f "$host_egress" ] && [ ! -L "$host_egress" ]; then
    if [ -e /var/lib/vm2api-gemini/maintenance.pending ] || [ -L /var/lib/vm2api-gemini/maintenance.pending ]; then
      warn "Gemini 维护任务未完成；本次不更新宿主出口程序，请在面板恢复后重试 prepare-gemini"
    else
      local egress_rc=0
      python3 - "${staging}/deploy/payload.json" "${INSTALL_DIR}/bin/kin-egress" "$host_egress" <<'PY' || egress_rc=$?
import hashlib, json, os, sys, tempfile
payload, source, target = sys.argv[1:]
with open(payload, "rb") as handle:
    files = json.load(handle).get("files") or []
pins = [f for f in files if isinstance(f, dict)
        and f.get("path") == "bin/kin-egress" and f.get("asset") == "kin-egress"]
if len(pins) != 1:
    raise SystemExit(3)

def pinned(path):
    try:
        if os.path.islink(path):
            return None
        with open(path, "rb") as handle:
            data = handle.read()
    except OSError:
        return None
    ok = len(data) == pins[0].get("size") and hashlib.sha256(data).hexdigest() == pins[0].get("sha256")
    return data if ok else None

if pinned(target) is not None:
    os.chmod(target, 0o755)
    raise SystemExit(0)
data = pinned(source)
if data is None:
    raise SystemExit(3)
previous = target + ".prev"
if os.path.lexists(previous):
    os.unlink(previous)
fd, temporary = tempfile.mkstemp(prefix=".kin-egress.", dir=os.path.dirname(target))
try:
    with os.fdopen(fd, "wb") as handle:
        os.fchmod(handle.fileno(), 0o755)
        handle.write(data)
        handle.flush()
        os.fsync(handle.fileno())
    os.link(target, previous)
    os.replace(temporary, target)
finally:
    if os.path.lexists(temporary):
        os.unlink(temporary)
raise SystemExit(10)
PY
      case "$egress_rc" in
        0) ;;
        10) egress_prev="${host_egress}.prev" ;;
        3) warn "${INSTALL_DIR}/bin/kin-egress 与 ${tag} 的钉住值不符；保留 Gemini 宿主现有的出口程序；控制面换到新版本（蓝绿为 bg-deploy 接管）后请再执行 prepare-gemini" ;;
        *) err "无法更新 Gemini 宿主出口程序 ${host_egress}"; return 1 ;;
      esac
    fi
  fi

  rollback_swapped_prepare() {
    if [ -n "$swapped_old" ] && [ -d "$swapped_old" ]; then
      python3 - "$swapped_old" "$current" <<'PY' || true
import ctypes, os, sys
from pathlib import Path
old_dir, cur_dir = Path(sys.argv[1]), Path(sys.argv[2])
libc = ctypes.CDLL("libc.so.6", use_errno=True)
if libc.renameat2(-100, os.fsencode(old_dir), -100, os.fsencode(cur_dir), 2) != 0:
    bak = cur_dir.parent / f".prepare-rollback.{os.getpid()}"
    os.rename(cur_dir, bak)
    os.rename(old_dir, cur_dir)
    os.rename(bak, old_dir)
PY
      rm -rf -- "$swapped_old"
      swapped_old=""
    fi
    [ -z "$egress_prev" ] || mv -f -- "$egress_prev" "$host_egress" || true
    if [ -n "$unit_backup" ] && [ -f "$unit_backup" ]; then
      install -m 644 "$unit_backup" "$unit" || true
      systemctl daemon-reload || true
      systemctl restart vm2api-gemini.service || true
    elif [ -f "$unit" ]; then
      systemctl start vm2api-gemini.service 2>/dev/null || true
    fi
  }

  local unit_backup=""
  if { [ -n "$swapped_old" ] || [ -n "$egress_prev" ]; } && [ -f "$unit" ]; then
    unit_backup="${staging}/vm2api-gemini.service.prev"
    cp -p -- "$unit" "$unit_backup" || unit_backup=""
  fi
  if ! install -m 644 "${staging}/vm2api-gemini.service" "$unit"; then
    rollback_swapped_prepare
    return 1
  fi
  if ! (systemctl daemon-reload && systemctl enable vm2api-gemini.service && systemctl restart vm2api-gemini.service); then
    rollback_swapped_prepare
    err "Gemini 宿主服务未就绪，请检查 journalctl -u vm2api-gemini.service"
    return 1
  fi
  if [ -n "$swapped_old" ] && [ -d "$swapped_old" ]; then
    rm -rf -- "$swapped_old"
  fi
  if [ -n "$egress_prev" ]; then
    rm -f -- "$egress_prev"
    ok "Gemini 宿主出口程序已按 ${tag} 更新"
  fi

  if [ -n "$source" ] || [ "$installed" = 1 ]; then
    local result version activation
    result="$(curl -sS --noproxy '*' --max-time 45 --unix-socket /run/vm2api-gemini/control.sock \
      -H 'Content-Type: application/json' --data '{}' http://localhost/install-payload)" || {
      err "无法通过 Gemini 控制 socket 请求签名载荷初始化；请检查 journalctl -u vm2api-gemini.service"
      return 1
    }
    status="$(printf '%s' "$result" | python3 -I -c '
import json, re, sys
data = json.load(sys.stdin)
version = data.get("version")
if isinstance(version, str) and re.fullmatch(r"[0-9A-Za-z.-]+", version):
    print(version, "awaiting_redemption" if data.get("activation_required") is True else "installed")
else:
    code = data.get("code")
    if isinstance(code, str) and re.fullmatch(r"gemini_[a-z_]+", code):
        print(code, file=sys.stderr)
    sys.exit(1)
')" || { err "Gemini 签名载荷未就绪，请检查安装源、公钥和 journalctl -u vm2api-gemini.service"; return 1; }
    read -r version activation <<< "$status"
    if [ -n "$manual_source" ]; then
      env_set VM2API_GEMINI_PAYLOAD_SOURCE "$manual_source" || return 1
    fi
    if [ "$activation" = awaiting_redemption ]; then
      ok "Gemini 签名载荷 ${version} 已安装，尚待兑换；请在管理面板输入兑换码激活"
    else
      ok "Gemini 签名载荷 ${version} 已安装；CLI 出口状态请在面板检查"
    fi
    if [ "$installed" = 0 ] && [ -d "$current" ] && [ ! -L "$current" ]; then
      local post_sync_rc=0
      sync_gemini_agy_for_payload "$current" 1 || post_sync_rc=$?
      if [ "$post_sync_rc" -eq 1 ]; then
        return 1
      elif [ "$post_sync_rc" -eq 2 ]; then
        systemctl restart vm2api-gemini.service || {
          err "升级 Antigravity CLI (agy) 后重启 Gemini 宿主服务失败"
          return 1
        }
        ok "已按新装载荷清单自动对齐 Antigravity CLI (agy)"
      fi
    fi
    if [ -f "${current}/agy" ] && [ ! -L "${current}/agy" ]; then
      local agy_ok=1
      if ! python3 -I "${host_dir}/scripts/gemini_agy_patch.py" status --require-verified --path "${current}/agy" "${agy_status_args[@]}" >/dev/null 2>&1; then
        agy_ok=0
      elif [ -f "${current}/manifest.json" ] && [ ! -L "${current}/manifest.json" ] &&
        [ -f "${host_dir}/scripts/fetch-default-gemini.py" ] &&
        grep -Fq -- '--payload-manifest' "${host_dir}/scripts/fetch-default-gemini.py" &&
        ! python3 -I "${host_dir}/scripts/fetch-default-gemini.py" --agy-only --check-only \
          --payload-manifest "${current}/manifest.json" --dest "${current}/agy" >/dev/null 2>&1; then
        agy_ok=0
      fi
      if [ "$agy_ok" = 1 ]; then
        ok "Antigravity CLI (agy) 已按载荷要求验证通过"
      else
        err "Antigravity CLI (agy) 校验未通过，请检查 ${current}/agy 后重试 prepare-gemini"
        return 1
      fi
    fi
  else
    ok "Gemini 宿主服务已启动，等待安装 CRAGGemini 内核；订阅后在面板「设置 → Google → 宿主」下载安装（会同时装好 agy）"
  fi
  if [ "$missing_dependencies" = 1 ]; then
    warn "Gemini 宿主依赖未装齐，请按上面的提示补装；缺少时无法完成 Google 授权和推理"
  fi
)

# 从 COMPOSE_FILE 去掉源码 ARM64 override 段，保留其它 overlay；全去掉后只剩 docker-compose.yml。
compose_file_without_arm64_override() {
  local cf="$1" part base out=""
  local -a parts=()
  IFS=':' read -ra parts <<< "$cf"
  for part in "${parts[@]}"; do
    [ -z "$part" ] && continue
    base="${part##*/}"
    if [ "$base" = "docker-compose.arm64.yml" ]; then
      continue
    fi
    if [ -n "$out" ]; then
      out="${out}:"
    fi
    out="${out}${part}"
  done
  if [ -z "$out" ]; then
    echo "docker-compose.yml"
  else
    echo "$out"
  fi
}

# 安装目录写进 .env：面板一键更新的 helper 容器按它挂载宿主目录。
# 源码安装再写 COMPOSE_FILE，让裸 docker compose（包括面板更新）也按本机 checkout 构建：
# amd64 叠 docker-compose.build.yml（基础文件只拉镜像），ARM64 叠 arm64 override，
# 不会退回基础服务和 ./vms、./data。
prepare_arch_env() {
  local mode="$1"
  local cf new_cf
  env_set_if_empty VM2API_HOST_ROOT "${INSTALL_DIR}" || true
  if [ "$mode" = image ]; then
    # Prebuilt ghcr installs must not use the source-build ARM64 override (local image name).
    if [ "$HOST_ARCH" = arm64 ]; then
      cf="$(env_get COMPOSE_FILE)"
      if [ -n "$cf" ] && printf '%s' "$cf" | grep -Fq 'docker-compose.arm64.yml'; then
        new_cf="$(compose_file_without_arm64_override "$cf")"
        if [ "$new_cf" != "$cf" ]; then
          warn "预构建镜像安装不使用 docker-compose.arm64.yml（仅源码构建）；已从 COMPOSE_FILE 移除该项"
          env_set COMPOSE_FILE "$new_cf"
        fi
      fi
    fi
  elif [ "$HOST_ARCH" != arm64 ]; then
    env_set_if_empty COMPOSE_FILE "docker-compose.yml:docker-compose.build.yml" || true
  else
    if [ ! -f "${INSTALL_DIR}/docker-compose.arm64.yml" ]; then
      err "该版本没有 ARM64 部署文件 docker-compose.arm64.yml"
      exit 1
    fi
    env_set_if_empty COMPOSE_FILE "docker-compose.yml:docker-compose.arm64.yml" || true
  fi
  ensure_compose_file_includes "docker-compose.override.yml"
}

# 兼容旧版辅助程序及非 CRAG 槽位。
prepare_arm64_host() {
  local script="${INSTALL_DIR}/deploy/prepare-arm64.py"
  if [ "$HOST_ARCH" != arm64 ] || [ "$NO_START" = 1 ]; then
    return 0
  fi
  if ! command -v python3 >/dev/null 2>&1; then
    err "ARM64 需要 python3 来准备 QEMU：apt-get install -y python3"
    exit 1
  fi
  info "ARM64：为 amd64 兼容组件准备 x86_64 QEMU handler"
  if ! python3 "$script" || ! python3 "$script" --check; then
    err "QEMU 准备失败，按上方提示处理，详见 docs/ARM64.md"
    exit 1
  fi
}

normalize_crag_host_id() {
  local raw
  raw="$(printf '%s' "${1%$'\r'}" | tr '[:upper:]' '[:lower:]')"
  if ! [[ "$raw" =~ ^[0-9a-f]{32}$|^[0-9a-f]{8}(-[0-9a-f]{4}){3}-[0-9a-f]{12}$ ]]; then
    return 1
  fi
  raw="${raw//-/}"
  [[ "$raw" != 00000000000000000000000000000000 && "$raw" != ffffffffffffffffffffffffffffffff ]] || return 1
  printf '%s\n' "$raw"
}

prepare_crag_host() {
  local snapshot='./.local/crag-host-machine-id' configured source raw id temp
  configured="${VM2API_CRAG_HOST_ID_FILE:-$(env_get VM2API_CRAG_HOST_ID_FILE)}"
  if [ -n "$configured" ] && [ "$configured" != "$snapshot" ]; then return 0; fi
  case "$(uname -s)" in
    Linux)
      if [ -z "$configured" ]; then
        for source in /etc/machine-id /var/lib/dbus/machine-id; do
          [ -f "$source" ] && [ -r "$source" ] && normalize_crag_host_id "$(cat "$source")" >/dev/null || continue
          if [ "$source" != /etc/machine-id ]; then env_set VM2API_CRAG_HOST_ID_FILE "$source"; fi
          return 0
        done
      fi
      if [ -r /sys/class/dmi/id/product_uuid ] && raw="$(cat /sys/class/dmi/id/product_uuid)" && normalize_crag_host_id "$raw" >/dev/null; then
        :
      elif [ -r /sys/firmware/devicetree/base/serial-number ]; then
        raw="$(tr -d '\000' </sys/firmware/devicetree/base/serial-number | tr '[:upper:]' '[:lower:]')" || return 1
        if ! [[ "$raw" =~ ^[0-9a-f]{16,32}$ ]] || [[ "$raw" =~ ^(0+|f+)$ ]]; then
          err 'Linux 设备树序列号无效；请配置有效的宿主 ID 文件。'
          return 1
        fi
        raw="$(printf 'crag-host-arm-serial:%s' "$raw" | sha256sum | cut -c1-32)" || return 1
      else
        err '无法读取 Linux 宿主 ID；请配置有效的宿主 ID 文件。'
        return 1
      fi
      ;;
    Darwin)
      raw="$(ioreg -rd1 -c IOPlatformExpertDevice | awk -F '"' '$2 == "IOPlatformUUID" { print $4 }')" || return 1
      ;;
    *) err '无法读取此系统的宿主 ID；请配置有效的宿主 ID 文件。'; return 1 ;;
  esac
  id="$(normalize_crag_host_id "$raw")" || { err '读取到的宿主 ID 无效；未更改 CRAG 身份。'; return 1; }
  if [ -L "${INSTALL_DIR}/.local" ] || [ -L "${INSTALL_DIR}/${snapshot}" ]; then
    err 'CRAG 宿主 ID 不能由符号链接提供。'
    return 1
  fi
  if [ -e "${INSTALL_DIR}/${snapshot}" ]; then
    if [ ! -f "${INSTALL_DIR}/${snapshot}" ] || [ "$(cat "${INSTALL_DIR}/${snapshot}")" != "$id" ]; then
      err '本机宿主 ID 与已保存值不一致；未更改 CRAG 身份，请先恢复原宿主配置。'
      return 1
    fi
  else
    mkdir -p "${INSTALL_DIR}/.local" || return 1
    temp="$(mktemp "${INSTALL_DIR}/.local/.crag-host-machine-id.XXXXXX")" || return 1
    if ! printf '%s\n' "$id" >"$temp" || ! chmod 0644 "$temp" || ! ln "$temp" "${INSTALL_DIR}/${snapshot}"; then
      rm -f "$temp"
      err '无法保存 CRAG 宿主 ID 文件。'
      return 1
    fi
    rm -f "$temp"
  fi
  if [ -z "$configured" ]; then env_set VM2API_CRAG_HOST_ID_FILE "$snapshot"; fi
}

# Git may consume a staged edit that already matches the destination, even
# without --force. Refuse those paths so recovery can preserve the index.
source_staged_checkout_safe() (
  cd "$INSTALL_DIR" || return 1
  git diff --cached --name-only --no-renames -z HEAD -- |
    xargs -0 -r git --literal-pathspecs diff --quiet HEAD "$1" -- || {
      err "目标提交改动了已暂存文件，请先处理暂存区"
      return 1
    }
)

source_environment_checkout_safe() (
  cd "$INSTALL_DIR" || return 1
  # Follow every path component: comparing .env and its final target alone
  # misses a tracked symlink in the middle whose destination changes.
  python3 -I - "$1" <<'PYCODE'
import os, subprocess, sys
from collections import deque
from pathlib import Path
root = current = Path.cwd()
pending, inputs, hops = deque([".env"]), set(), 0
while pending:
    part = pending.popleft()
    if part == "..":
        current = current.parent
        continue
    current /= part
    if root in current.parents:
        inputs.add(os.fsencode(current.relative_to(root)))
    if current.is_symlink():
        hops += 1
        if hops > 40: sys.exit("Cannot resolve deployment .env")
        target = Path(os.readlink(current))
        current = Path(target.anchor) if target.is_absolute() else current.parent
        pending.extendleft(reversed(target.parts[1:] if target.is_absolute() else target.parts))
changed = subprocess.check_output(["git", "diff", "--no-renames", "--name-only", "-z", "HEAD", sys.argv[1], "--"])
if inputs.intersection(changed.split(b"\0")):
    sys.exit("The release changes the active .env or a link it uses; reconcile it before upgrading")
PYCODE
)

# Only the source preparation phase is reversible. Once container recreation
# or database migration starts, keep the selected code for manual recovery.
source_upgrade_begin() {
  [ -z "${SOURCE_UPGRADE_SNAPSHOT:-}" ] || return 0
  SOURCE_UPGRADE_SNAPSHOT="$(mktemp -d)" || return 1
  SOURCE_UPGRADE_READY=0
  trap source_upgrade_finish EXIT
  chmod 700 "$SOURCE_UPGRADE_SNAPSHOT"
  git -C "$INSTALL_DIR" rev-parse HEAD > "$SOURCE_UPGRADE_SNAPSHOT/head" || return 1
  git -C "$INSTALL_DIR" symbolic-ref -q --short HEAD > "$SOURCE_UPGRADE_SNAPSHOT/branch" || true
  if [ -e "$INSTALL_DIR/.env" ] || [ -L "$INSTALL_DIR/.env" ]; then
    [ -f "$INSTALL_DIR/.env" ] || { err "无法备份 .env"; return 1; }
    cp -pL "$INSTALL_DIR/.env" "$SOURCE_UPGRADE_SNAPSHOT/env" || return 1
    [ ! -L "$INSTALL_DIR/.env" ] || cp -a "$INSTALL_DIR/.env" "$SOURCE_UPGRADE_SNAPSHOT/env-link" || return 1
  fi
  SOURCE_UPGRADE_READY=1
}

# Tracked defaults that the panel rewrites at runtime. A plain checkout refuses to switch when the
# operator edited one of them and the release changed it too, so set the edit aside, let the checkout
# take the release version, then put the edit back (the loader merges new defaults over it).
OPERATOR_CONFIG_FILES='config/routing.json config/intercept-rules.json config/distill-rules.json src/config/routing.json src/config/intercept-rules.json src/config/distill-rules.json'

operator_config_target_path() {
  local f="$1" migrated
  case "$f" in
    src/config/*)
      migrated="config/${f#src/config/}"
      if [ ! -f "$INSTALL_DIR/$f" ] && [ -f "$INSTALL_DIR/$migrated" ]; then
        printf '%s' "$migrated"
        return 0
      fi
      ;;
  esac
  printf '%s' "$f"
}

operator_config_set_aside() {
  local f dir="$SOURCE_UPGRADE_SNAPSHOT/operator-config"
  for f in $OPERATOR_CONFIG_FILES; do
    [ -f "$INSTALL_DIR/$f" ] && ! git -C "$INSTALL_DIR" diff --quiet -- "$f" &&
      git -C "$INSTALL_DIR" diff --cached --quiet -- "$f" &&
      ! git -C "$INSTALL_DIR" diff --quiet "$1" "$2" -- "$f" || continue
    mkdir -p "$dir/${f%/*}" && cp -p "$INSTALL_DIR/$f" "$dir/$f" &&
      git -C "$INSTALL_DIR" checkout -- "$f" || return 1
  done
}

operator_config_put_back() {
  local f dest dir="$SOURCE_UPGRADE_SNAPSHOT/operator-config"
  for f in $OPERATOR_CONFIG_FILES; do
    [ -f "$dir/$f" ] || continue
    dest="$(operator_config_target_path "$f")"
    cp -p "$dir/$f" "$INSTALL_DIR/$dest" || return 1
    warn "保留了被运维修改的 $dest（新版本也改了它）"
  done
}

operator_config_reset_to_index() {
  local f dest dir="$SOURCE_UPGRADE_SNAPSHOT/operator-config"
  for f in $OPERATOR_CONFIG_FILES; do
    [ -f "$dir/$f" ] || continue
    dest="$(operator_config_target_path "$f")"
    git -C "$INSTALL_DIR" checkout -- "$dest" || return 1
  done
}

source_upgrade_finish() {
  local status=$? old branch current restored=1
  trap - EXIT
  if [ "$status" != 0 ] && [ "${SOURCE_UPGRADE_READY:-0}" = 1 ]; then
    old="$(cat "$SOURCE_UPGRADE_SNAPSHOT/head")"
    branch="$(cat "$SOURCE_UPGRADE_SNAPSHOT/branch")"
    current="$(git -C "$INSTALL_DIR" rev-parse HEAD)" || restored=0
    if [ "$current" != "$old" ] && [ "$current" != "${SOURCE_UPGRADE_TARGET:-}" ]; then restored=0; fi
    source_staged_checkout_safe "$old" && source_environment_checkout_safe "$old" || restored=0
    if [ "$restored" = 1 ] && [ "$current" != "$old" ]; then
      operator_config_reset_to_index || restored=0
    fi
    if [ "$restored" = 1 ]; then
      if [ -n "$branch" ]; then
        [ "$(git -C "$INSTALL_DIR" rev-parse "refs/heads/$branch")" = "$old" ] &&
          git -C "$INSTALL_DIR" checkout --no-overwrite-ignore "$branch" || restored=0
      else
        git -C "$INSTALL_DIR" checkout --no-overwrite-ignore --detach "$old" || restored=0
      fi
    fi
    if [ "$restored" = 1 ]; then operator_config_put_back || restored=0; fi
    if [ "$restored" = 1 ]; then
      if [ -L "$SOURCE_UPGRADE_SNAPSHOT/env-link" ]; then
        cp -aT --remove-destination "$SOURCE_UPGRADE_SNAPSHOT/env-link" "$INSTALL_DIR/.env" &&
          cp -p "$SOURCE_UPGRADE_SNAPSHOT/env" "$INSTALL_DIR/.env" || restored=0
      elif [ -f "$SOURCE_UPGRADE_SNAPSHOT/env" ]; then
        cp -aT --remove-destination "$SOURCE_UPGRADE_SNAPSHOT/env" "$INSTALL_DIR/.env" || restored=0
      else
        rm -f "$INSTALL_DIR/.env" || restored=0
      fi
    fi
    if [ "$restored" = 1 ]; then warn "已还原升级前的源码和 .env"
    else err "无法安全恢复源码，已保留快照 $SOURCE_UPGRADE_SNAPSHOT"; fi
  fi
  [ "$restored" != 1 ] || rm -rf "$SOURCE_UPGRADE_SNAPSHOT"
  exit "$status"
}

source_upgrade_commit() {
  [ -n "${SOURCE_UPGRADE_SNAPSHOT:-}" ] || return 0
  trap - EXIT
  rm -rf "$SOURCE_UPGRADE_SNAPSHOT"
  SOURCE_UPGRADE_SNAPSHOT=""
}

checkout_tag() {
  local tag="$1" commit
  [[ "$tag" =~ ^v[0-9]+\.[0-9]+\.[0-9]+([.-][a-zA-Z0-9]+)*$ ]] || { err "无效发行标签 $tag"; return 1; }
  cd "$INSTALL_DIR" || return 1
  [ -e .git ] || { err "$INSTALL_DIR 不是 git 仓库"; return 1; }
  ensure_git_safe
  source_upgrade_begin || return 1
  info "从 ${GITHUB_REPO} 获取 ${tag}"
  git fetch --no-tags "https://github.com/${GITHUB_REPO}.git" "refs/tags/${tag}" || return 1
  commit="$(git rev-parse --verify 'FETCH_HEAD^{commit}')" || return 1
  source_staged_checkout_safe "$commit" && source_environment_checkout_safe "$commit" || return 1
  # Protocol tables must match their release; do not carry locally edited specs.
  git diff --quiet -- config/claude-code-spec.json config/agy-acp-spec.json src/config/claude-code-spec.json src/config/agy-acp-spec.json &&
    git diff --cached --quiet -- config/claude-code-spec.json config/agy-acp-spec.json src/config/claude-code-spec.json src/config/agy-acp-spec.json || {
      err "协议配置有本地修改，请先处理后再升级"; return 1;
    }
  operator_config_set_aside "$(git rev-parse HEAD)" "$commit" || return 1
  git checkout --no-overwrite-ignore --detach "$commit" || return 1
  SOURCE_UPGRADE_TARGET="$commit"
  operator_config_put_back || return 1
}

fresh_clone() {
  local tag="$1"
  if [ -e "${INSTALL_DIR}/.git" ]; then
    info "已有仓库，改为升级路径"
    checkout_tag "$tag"
    return
  fi
  if [ -e "${INSTALL_DIR}" ] && [ -n "$(ls -A "${INSTALL_DIR}" 2>/dev/null || true)" ]; then
    err "${INSTALL_DIR} 已存在且不是 git 仓库"
    exit 1
  fi
  info "clone ${GITHUB_REPO} → ${INSTALL_DIR}"
  git clone --branch "$tag" --depth 1 "https://github.com/${GITHUB_REPO}.git" "${INSTALL_DIR}" \
    || git clone "https://github.com/${GITHUB_REPO}.git" "${INSTALL_DIR}"
  checkout_tag "$tag"
}

# Run on the Docker host, not inside the control-plane container. Ubuntu's
# userns policy restricts even apparmor=unconfined unless a named profile grants it.
prepare_docker_crag_apparmor() {
  local root="${1:-/}" enabled restricted directory profile candidate marker
  enabled="${root%/}/sys/module/apparmor/parameters/enabled"
  restricted="${root%/}/proc/sys/kernel/apparmor_restrict_unprivileged_userns"
  [ -f "$enabled" ] && [ "$(cat "$enabled")" = Y ] || return 0
  [ -f "$restricted" ] && [ "$(cat "$restricted")" = 1 ] || return 0
  command -v apparmor_parser >/dev/null || { err "安装 apparmor 后重试：缺少 apparmor_parser"; return 1; }
  directory="${root%/}/etc/apparmor.d"
  profile="$directory/vm2api-crag-docker"
  marker='# Managed by vm2api Docker native userns preparation.'
  [ -f "$directory/abi/4.0" ] || { err "CRAG userns 需要 AppArmor ABI 4.0"; return 1; }
  if [ -L "$profile" ] || { [ -e "$profile" ] && { [ ! -f "$profile" ] || [ "$(head -n 1 "$profile")" != "$marker" ]; }; }; then
    err "拒绝覆盖非 vm2api 管理的 AppArmor profile: $profile"
    return 1
  fi
  candidate="$(mktemp "$directory/.vm2api-crag-docker.XXXXXX")" || return 1
  printf '%s\n' "$marker" 'abi <abi/4.0>,' 'profile vm2api-crag-docker flags=(unconfined) {' '  userns,' '}' > "$candidate"
  chmod 644 "$candidate"
  # Fail before replacing persistent policy if parsing or loading is denied.
  # On failure retain the candidate for diagnosis; never disable the host sysctl.
  apparmor_parser -Q -K "$candidate" || { err "AppArmor profile 检查失败: $candidate"; return 1; }
  apparmor_parser -r -K "$candidate" || { err "AppArmor profile 加载失败: $candidate"; return 1; }
  mv -f "$candidate" "$profile" || return 1
  ok "Docker CRAG userns profile 已加载并保存: $profile"
}

url_points_to_local_host() {
  local raw="${1:-}" rest host
  [ -n "$raw" ] || return 1
  # Strip scheme://, optional userinfo@, and path/query
  rest="${raw#*://}"
  rest="${rest%%/*}"
  rest="${rest%%\?*}"
  rest="${rest##*@}"
  if [[ "$rest" == \[*\]:* ]]; then
    host="${rest#\[}"
    host="${host%%\]*}"
  elif [[ "$rest" == \[*\] ]]; then
    host="${rest#\[}"
    host="${host%\]}"
  else
    host="${rest%%:*}"
  fi
  host="$(printf '%s' "$host" | tr '[:upper:]' '[:lower:]')"
  case "$host" in
    127.0.0.1|localhost|::1) return 0 ;;
    *) return 1 ;;
  esac
}

need_local_pg() {
  local driver db_url db_host
  driver="$(env_get VM2API_DB_DRIVER)"
  if [ "$driver" = "sqlite" ] || [ "$driver" = "sqlite3" ]; then
    return 1
  fi
  db_url="$(env_get DATABASE_URL)"
  db_url="${db_url:-$(env_get VM2API_DATABASE_URL)}"
  if [ -n "$db_url" ] && ! url_points_to_local_host "$db_url"; then
    return 1
  fi
  db_host="$(env_get DATABASE_HOST)"
  if [ -n "$db_host" ] && [ "$db_host" != "127.0.0.1" ] && [ "$db_host" != "localhost" ] && [ "$db_host" != "::1" ]; then
    return 1
  fi
  return 0
}

need_local_redis() {
  local driver redis_disabled redis_url redis_host
  driver="$(env_get VM2API_DB_DRIVER)"
  if [ "$driver" = "sqlite" ] || [ "$driver" = "sqlite3" ]; then
    return 1
  fi
  redis_disabled="$(env_get VM2API_REDIS_DISABLED)"
  if [ "$redis_disabled" = "1" ] || [ "$redis_disabled" = "true" ]; then
    return 1
  fi
  redis_url="$(env_get REDIS_URL)"
  redis_url="${redis_url:-$(env_get VM2API_REDIS_URL)}"
  if [ -n "$redis_url" ] && ! url_points_to_local_host "$redis_url"; then
    return 1
  fi
  redis_host="$(env_get REDIS_HOST)"
  if [ -n "$redis_host" ] && [ "$redis_host" != "127.0.0.1" ] && [ "$redis_host" != "localhost" ] && [ "$redis_host" != "::1" ]; then
    return 1
  fi
  return 0
}

need_local_redis_state() {
  local driver redis_disabled state_disabled state_url state_host
  driver="$(env_get VM2API_DB_DRIVER)"
  if [ "$driver" = "sqlite" ] || [ "$driver" = "sqlite3" ]; then
    return 1
  fi
  redis_disabled="$(env_get VM2API_REDIS_DISABLED)"
  if [ "$redis_disabled" = "1" ] || [ "$redis_disabled" = "true" ]; then
    return 1
  fi
  state_disabled="$(env_get VM2API_REDIS_STATE_DISABLED)"
  if [ "$state_disabled" = "1" ] || [ "$state_disabled" = "true" ]; then
    return 1
  fi
  state_url="$(env_get REDIS_STATE_URL)"
  state_url="${state_url:-$(env_get VM2API_REDIS_STATE_URL)}"
  if [ -n "$state_url" ]; then
    url_points_to_local_host "$state_url" && return 0 || return 1
  fi
  state_host="$(env_get VM2API_REDIS_STATE_HOST)"
  if [ -n "$state_host" ]; then
    [ "$state_host" = "127.0.0.1" ] || [ "$state_host" = "localhost" ] || [ "$state_host" = "::1" ]
    return $?
  fi
  if ! need_local_redis; then
    return 1
  fi
  state_host="$(env_get REDIS_STATE_HOST)"
  if [ -n "$state_host" ] && [ "$state_host" != "127.0.0.1" ] && [ "$state_host" != "localhost" ] && [ "$state_host" != "::1" ]; then
    return 1
  fi
  return 0
}
is_local_port_busy() {
  local port="$1"
  if command -v ss >/dev/null 2>&1; then
    ss -ltnH "sport = :${port}" 2>/dev/null | grep -q . && return 0
  fi
  if command -v python3 >/dev/null 2>&1; then
    python3 -c 'import socket,sys
s=socket.socket(socket.AF_INET,socket.SOCK_STREAM)
s.settimeout(0.3)
rc=s.connect_ex(("127.0.0.1",int(sys.argv[1])))
s.close()
sys.exit(0 if rc==0 else 1)' "$port" 2>/dev/null && return 0
  fi
  return 1
}

container_owns_port() {
  local cname="$1" port="$2"
  command -v docker >/dev/null 2>&1 || return 1
  docker ps --filter "name=^/${cname}$" --format '{{.Ports}}' 2>/dev/null | grep -qE "127\.0\.0\.1:${port}->|:${port}->"
}

resolve_local_db_ports() {
  local want_pg="$1" want_redis="$2" want_redis_state="${3:-0}"
  # Only check real host ports when docker-compose.yml exists and Docker daemon is reachable.
  [ -f "${INSTALL_DIR}/docker-compose.yml" ] || return 0
  command -v docker >/dev/null 2>&1 && docker info >/dev/null 2>&1 || return 0

  if [ "$want_pg" = 1 ]; then
    local pg_port pg_cname p found=0
    pg_port="$(env_get VM2API_PG_PORT)"
    pg_port="${pg_port:-5432}"
    pg_cname="$(env_get VM2API_PG_CONTAINER_NAME)"
    pg_cname="${pg_cname:-vm2api-postgres}"
    if is_local_port_busy "$pg_port" && ! container_owns_port "$pg_cname" "$pg_port"; then
      if [ "$PG_PORT_EXPLICIT" = 1 ]; then
        err "PostgreSQL 指定端口 127.0.0.1:${pg_port} 已被本机其他服务占用，请更换 --pg-port"
        exit 1
      fi
      for p in $(seq 5433 5460); do
        if ! is_local_port_busy "$p"; then
          warn "PostgreSQL 默认端口 127.0.0.1:${pg_port} 已被其他服务占用，自动改用空闲端口 ${p}"
          env_set VM2API_PG_PORT "$p"
          found=1
          break
        fi
      done
      if [ "$found" != 1 ]; then
        err "PostgreSQL 端口 ${pg_port} 及 5433-5460 均被占用，请用 --pg-port 指定空闲端口"
        exit 1
      fi
    fi
  fi

  if [ "$want_redis" = 1 ]; then
    local r_port r_cname rs_pref p found=0
    r_port="$(env_get VM2API_REDIS_PORT)"
    r_port="${r_port:-6379}"
    rs_pref="$(env_get VM2API_REDIS_STATE_PORT)"
    rs_pref="${rs_pref:-6380}"
    r_cname="$(env_get VM2API_REDIS_CONTAINER_NAME)"
    r_cname="${r_cname:-vm2api-redis}"
    if is_local_port_busy "$r_port" && ! container_owns_port "$r_cname" "$r_port"; then
      if [ "$REDIS_PORT_EXPLICIT" = 1 ]; then
        err "Redis 指定端口 127.0.0.1:${r_port} 已被本机其他服务占用，请更换 --redis-port"
        exit 1
      fi
      for p in $(seq 6380 6409); do
        if [ "$want_redis_state" = 1 ] && [ "$p" = "$rs_pref" ]; then
          continue
        fi
        if ! is_local_port_busy "$p"; then
          warn "Redis 默认端口 127.0.0.1:${r_port} 已被其他服务占用，自动改用空闲端口 ${p}"
          env_set VM2API_REDIS_PORT "$p"
          r_port="$p"
          found=1
          break
        fi
      done
      if [ "$found" != 1 ]; then
        err "Redis 端口 ${r_port} 及 6380-6409 均被占用，请用 --redis-port 指定空闲端口"
        exit 1
      fi
    fi
  fi

  if [ "$want_redis_state" = 1 ]; then
    local r_cache_port rs_port rs_cname p found=0
    r_cache_port="$(env_get VM2API_REDIS_PORT)"
    r_cache_port="${r_cache_port:-6379}"
    rs_port="$(env_get VM2API_REDIS_STATE_PORT)"
    rs_port="${rs_port:-6380}"
    rs_cname="$(env_get VM2API_REDIS_STATE_CONTAINER_NAME)"
    rs_cname="${rs_cname:-vm2api-redis-state}"
    if [ "$rs_port" = "$r_cache_port" ] || { is_local_port_busy "$rs_port" && ! container_owns_port "$rs_cname" "$rs_port"; }; then
      for p in $(seq 6380 6409); do
        if [ "$p" != "$r_cache_port" ] && ! is_local_port_busy "$p"; then
          warn "Redis-State 端口 127.0.0.1:${rs_port} 冲突或被占用，自动改用空闲端口 ${p}"
          env_set VM2API_REDIS_STATE_PORT "$p"
          found=1
          break
        fi
      done
      if [ "$found" != 1 ]; then
        err "Redis-State 端口 ${rs_port} 及 6380-6409 均被占用，请释放空闲端口或配置 VM2API_REDIS_STATE_PORT"
        exit 1
      fi
    fi
  fi
}

wait_local_service_ready() {
  local svc="$1" cname cid i
  if [ "$svc" = "postgres" ]; then
    cname="$(env_get VM2API_PG_CONTAINER_NAME)"
    cname="${cname:-vm2api-postgres}"
    local pg_user pg_db
    pg_user="$(env_get POSTGRES_USER)"; pg_user="${pg_user:-vm2api}"
    pg_db="$(env_get POSTGRES_DB)"; pg_db="${pg_db:-vm2api}"
    for i in $(seq 1 45); do
      cid="$(compose ps -q postgres 2>/dev/null | head -n1 || true)"
      [ -n "$cid" ] || cid="$(docker ps -q --filter "name=^/${cname}$" 2>/dev/null | head -n1 || true)"
      if [ -n "$cid" ] && docker exec "$cid" pg_isready -U "$pg_user" -d "$pg_db" >/dev/null 2>&1; then
        ok "本地 PostgreSQL 容器已就绪"
        return 0
      fi
      sleep 2
    done
    err "本地 PostgreSQL 容器启动超时，请检查 docker logs ${cname}"
    return 1
  elif [ "$svc" = "redis" ]; then
    cname="$(env_get VM2API_REDIS_CONTAINER_NAME)"
    cname="${cname:-vm2api-redis}"
    local r_pass
    r_pass="$(env_get REDIS_PASSWORD)"
    for i in $(seq 1 25); do
      cid="$(compose ps -q redis 2>/dev/null | head -n1 || true)"
      [ -n "$cid" ] || cid="$(docker ps -q --filter "name=^/${cname}$" 2>/dev/null | head -n1 || true)"
      if [ -n "$cid" ] && docker exec "$cid" redis-cli -a "$r_pass" --no-auth-warning ping 2>/dev/null | grep -qx PONG; then
        ok "本地 Redis 容器已就绪"
        return 0
      fi
      sleep 1
    done
    warn "本地 Redis 容器探活超时（vm2api 将自动降级至 L1 + PG LISTEN/NOTIFY）"
    return 0
  elif [ "$svc" = "redis-state" ]; then
    cname="$(env_get VM2API_REDIS_STATE_CONTAINER_NAME)"
    cname="${cname:-vm2api-redis-state}"
    local rs_pass
    rs_pass="$(env_get REDIS_STATE_PASSWORD)"
    rs_pass="${rs_pass:-$(env_get REDIS_PASSWORD)}"
    for i in $(seq 1 25); do
      cid="$(compose ps -q redis-state 2>/dev/null | head -n1 || true)"
      [ -n "$cid" ] || cid="$(docker ps -q --filter "name=^/${cname}$" 2>/dev/null | head -n1 || true)"
      if [ -n "$cid" ] && docker exec "$cid" redis-cli -a "$rs_pass" --no-auth-warning ping 2>/dev/null | grep -qx PONG; then
        ok "本地 Redis-State 容器已就绪"
        return 0
      fi
      sleep 1
    done
    warn "本地 Redis-State 容器探活超时（将自动回退复用主 Redis）"
    return 0
  fi
}

verify_db_runtime() {
  local key base metrics
  key="$(env_get VM2API_API_KEY)"
  key="${key:-$(env_get KIN_API_KEY)}"
  [ -n "$key" ] || return 0
  command -v python3 >/dev/null 2>&1 || return 0
  base="$(panel_base_url "$(env_get PORT)")"
  metrics="$(curl -fsS --noproxy '*' -H "Authorization: Bearer ${key}" "${base}/api/panel/database/metrics" 2>/dev/null || true)"
  [ -n "$metrics" ] || return 0
  printf '%s' "$metrics" | python3 -c 'import json, sys
try:
    d = json.load(sys.stdin).get("data") or {}
    db = d.get("database") or {}
    cache = d.get("cache") or {}
    print("数据库状态: engine=%s ok=%s pg_version=%s cache_mode=%s" % (db.get("engine"), db.get("ok"), db.get("pg_version"), cache.get("mode")))
except Exception:
    pass' || true
}

start_stack() {
  local mode auto_sync_wrap local_pg=0 local_redis=0 local_redis_state=0
  mode="$(install_mode)"
  if [ "$NO_START" = 1 ]; then
    warn "--no-start：跳过 compose up"
    return
  fi
  prepare_crag_host || return 1
  prepare_docker_crag_apparmor || return 1
  cd "${INSTALL_DIR}"
  # Blue/green install: files are updated, but the controller is switched by bg-deploy.sh, not compose up.
  if [ -f bluegreen/active ]; then
    warn "蓝绿部署（bluegreen/active=$(cat bluegreen/active)）：文件已更新，跳过 compose up"
    info "切换到新版本：deploy/bluegreen/bg-deploy.sh（带新迁移时用 --restart），见 docs/BLUEGREEN.md"
    return
  fi
  need_local_pg && local_pg=1 || local_pg=0
  need_local_redis && local_redis=1 || local_redis=0
  need_local_redis_state && local_redis_state=1 || local_redis_state=0
  resolve_local_db_ports "$local_pg" "$local_redis" "$local_redis_state"

  auto_sync_wrap="${KIN_AUTO_SYNC_WRAP:-0}"
  if [ "$mode" = image ]; then
    local -a pull_services=()
    if [ "$local_pg" = 1 ] && [ "$local_redis" = 1 ] && [ "$local_redis_state" = 1 ]; then
      info "docker compose pull && up -d（拉预构建镜像 + 本地 PG/双 Redis，本机不构建）"
    else
      [ "$local_pg" = 1 ] && pull_services+=(postgres)
      [ "$local_redis" = 1 ] && pull_services+=(redis)
      [ "$local_redis_state" = 1 ] && pull_services+=(redis-state)
      pull_services+=("$SERVICE_NAME")
      info "docker compose pull ${pull_services[*]} && up -d（按需拉取镜像，跳过未启用的本地数据库/缓存服务）"
    fi
    if ! compose pull "${pull_services[@]}"; then
      if [ "$HOST_ARCH" = arm64 ]; then
        err "拉取 ARM64 控制面镜像失败：检查网络，并确认该版本已发布 $(env_get VM2API_IMAGE_TAG) 镜像。"
      else
        err "拉取控制面镜像失败。检查网络与 registry 可达性，或用 --from-source 走本机构建。"
      fi
      restore_image_tag
      exit 1
    fi
    if ! node_preflight; then
      restore_image_tag
      exit 1
    fi
    image_upgrade_commit
    if [ "$local_pg" = 1 ] && [ "$local_redis" = 1 ] && [ "$local_redis_state" = 1 ]; then
      if KIN_AUTO_SYNC_WRAP="$auto_sync_wrap" compose up -d; then
        wait_health || true
        verify_db_runtime || true
        refresh_slot_services
        return
      fi
    else
      if [ "$local_pg" = 1 ]; then
        compose up -d postgres && wait_local_service_ready postgres
      fi
      if [ "$local_redis" = 1 ]; then
        compose up -d redis && wait_local_service_ready redis
      fi
      if [ "$local_redis_state" = 1 ]; then
        compose up -d redis-state && wait_local_service_ready redis-state
      fi
      if KIN_AUTO_SYNC_WRAP="$auto_sync_wrap" compose up -d --no-deps "$SERVICE_NAME"; then
        wait_health || true
        verify_db_runtime || true
        refresh_slot_services
        return
      fi
    fi
    err "docker compose 失败。日志: docker logs $(control_container)"
    exit 1
  fi
  info "先构建源码镜像，成功后重建控制面"
  if [ "$local_pg" = 1 ] && [ "$local_redis" = 1 ] && [ "$local_redis_state" = 1 ]; then
    build_source_images || { err "源码镜像构建失败，未重建控制面"; return 1; }
  else
    build_source_images "$SERVICE_NAME" || { err "源码镜像构建失败，未重建控制面"; return 1; }
  fi
  node_preflight || return 1
  # A successful build ends the reversible preparation phase. Any subsequent
  # failure may have already changed a container, so retain the selected code.
  source_upgrade_commit
  local -a up_args=(up -d --no-build)
  if [ "$local_pg" != 1 ] || [ "$local_redis" != 1 ] || [ "$local_redis_state" != 1 ]; then
    if [ "$local_pg" = 1 ]; then compose up -d postgres && wait_local_service_ready postgres; fi
    if [ "$local_redis" = 1 ]; then compose up -d redis && wait_local_service_ready redis; fi
    if [ "$local_redis_state" = 1 ]; then compose up -d redis-state && wait_local_service_ready redis-state; fi
    up_args+=(--no-deps "$SERVICE_NAME")
  fi
  if KIN_AUTO_SYNC_WRAP="$auto_sync_wrap" compose "${up_args[@]}"; then
    wait_health || true
    verify_db_runtime || true
    refresh_slot_services
    return
  fi
  err "docker compose 失败；已保留构建版本，请核查运行容器后重试"
  return 1
}

# A target image without Node carries node-free. Ask it, with this deployment's environment,
# whether a setting still asks for Node, while the old control plane is still serving. Images
# that ship Node are not asked, and only the refusal (78) stops the upgrade.
NODE_PREFLIGHT='[ ! -f /opt/vm2api/image-bin/node-free ] || exec /opt/vm2api/image-bin/kin-gateway node-preflight'

node_preflight() {
  local rc=0
  (cd "${INSTALL_DIR}" && compose run --rm --no-deps -T --entrypoint sh "$SERVICE_NAME" -c "$NODE_PREFLIGHT" </dev/null) || rc=$?
  [ "$rc" != 78 ] || return 1
  [ "$rc" = 0 ] || warn "无法在目标镜像里检查旧 Node 设置（退出码 ${rc}），继续升级"
}

# Old-release compatibility: every legacy/ path left in this script is only used when the target
# tag or the installed image still has Node (v2.0.253 and older). Delete those branches once
# upgrades from and `--version` installs of those releases are no longer supported.
# The ops subcommands of kin-gateway replace the .mjs helpers. An older binary boots a whole
# gateway on an unknown word, so look for a marker in it instead of trying one. Images without
# the marker predate the removal of Node and legacy/, so their helpers are still there.
GATEWAY_CLI=/opt/vm2api/image-bin/kin-gateway
GATEWAY_CLI_PROBE="test -x ${GATEWAY_CLI} && LC_ALL=C grep -qaF KIN_UPDATE_CRAG_CORE_WAIT_MS ${GATEWAY_CLI}"

gateway_has_ops_cli() {
  docker exec "$1" sh -c "$GATEWAY_CLI_PROBE" >/dev/null 2>&1
}

# ops_argv <container> <name>: sets OPS to the command that runs the helper in that container.
ops_argv() {
  if gateway_has_ops_cli "$1"; then
    OPS=("$GATEWAY_CLI" "$2")
    return 0
  fi
  local script
  for script in "/opt/vm2api/legacy/scripts/$2.mjs" "/opt/vm2api/scripts/$2.mjs"; do
    if docker exec "$1" test -f "$script" >/dev/null 2>&1; then
      OPS=(node "$script")
      return 0
    fi
  done
  return 1
}

# The control plane to exec into: the active colour of a blue/green install, else the container
# Compose was told to name (VM2API_CONTAINER_NAME), else the service name. `compose` commands
# take the service name and must keep using SERVICE_NAME.
control_container() {
  local state="${BG_STATE_DIR:-${INSTALL_DIR}/bluegreen}" name
  if [ -f "${state}/active" ]; then
    name="$(cat "${state}/container" 2>/dev/null || true)"
    printf '%s\n' "${name:-${SERVICE_NAME}-$(cat "${state}/active")}"
  else
    name="${VM2API_CONTAINER_NAME:-$(env_get VM2API_CONTAINER_NAME)}"
    printf '%s\n' "${name:-$SERVICE_NAME}"
  fi
}

refresh_slot_services() {
  # The control-plane image carries the fresh slot payload. The running server
  # (the only process holding cluster links) syncs kernel/cli-node into local
  # slots, moves node slots onto a rebuilt slot image, then rebuilds this host's
  # exit helpers that run an older program (Go, or an earlier Rust build), one at a
  # time (each drops its connections once). A helper already current is not touched.
  # A failed switch fails the refresh: reporting the upgrade done would hide an
  # exit that no longer forwards.
  local -a OPS
  local container
  container="$(control_container)"
  if ! ops_argv "$container" fleet-services; then
    err "控制面缺少槽刷新脚本，不能确认槽内二进制已换到当前版本"
    exit 1
  elif ! docker exec "$container" "${OPS[@]}"; then
    err "槽内二进制刷新失败，见上方逐槽报告；失败的槽可能仍在跑旧的 cli-node，出口代理见报告中的 egress_refresh"
    exit 1
  fi
}

refresh_kvm_runner_images() {
  [ "$HOST_ARCH" = amd64 ] || return 0
  command -v docker >/dev/null 2>&1 || return 0
  local images="" img
  images="$(docker ps -a --filter 'label=kin.vm.runtime=kvm' --format '{{.Names}}' 2>/dev/null || true)" || true
  [ -n "$images" ] || return 0
  local -a pulled=()
  local cname already
  for cname in $images; do
    img="$(docker inspect --format '{{.Config.Image}}' "$cname" 2>/dev/null || true)" || true
    [ -n "$img" ] || continue
    case "$img" in
      sha256:*) continue ;;
    esac
    already=0
    for seen in "${pulled[@]:-}"; do
      if [ "$seen" = "$img" ]; then
        already=1
        break
      fi
    done
    [ "$already" = 1 ] && continue
    pulled+=("$img")
    info "拉取 KVM 槽基础镜像 ${img}（不主动重启运行中槽位）"
    docker pull "$img" || warn "拉取 ${img} 失败，保留本机缓存镜像"
  done
}

# crag-os-sync without a running control plane: a throwaway container of the same service.
# stdin is closed because `compose run` would read it, and under `curl | bash` that is this script.
compose_run_crag_os() {
  local -a opts=(run --rm --no-deps -T)
  [ -z "${VM2API_PAYLOAD_BASE_URL:-}" ] || opts+=(-e "VM2API_PAYLOAD_BASE_URL=${VM2API_PAYLOAD_BASE_URL}")
  (cd "${INSTALL_DIR}" && compose "${opts[@]}" --entrypoint "$1" "$SERVICE_NAME" "${@:2}" </dev/null)
}

# Deliberately not control_container: during a blue/green upgrade the running colour is still the
# old release. When no `vm2api` container runs, the compose run below uses the target image.
sync_crag_debian13_os() {
  [ -n "$HOST_ARCH" ] || resolve_host_arch
  if [ "$HOST_ARCH" != amd64 ]; then
    warn "crag-debian13 OS 资产当前仅支持 amd64，已跳过 ${HOST_ARCH}"
    return 0
  fi
  local -a runner=(docker exec)
  if [ -n "${VM2API_PAYLOAD_BASE_URL:-}" ]; then
    runner+=(-e "VM2API_PAYLOAD_BASE_URL=${VM2API_PAYLOAD_BASE_URL}")
  fi
  runner+=("$SERVICE_NAME")
  local -a cli=("$GATEWAY_CLI" crag-os-sync --dest=/opt/vm2api --manifest=/opt/vm2api/deploy/payload.json --if-pinned)
  local -a sync=()
  if command -v docker >/dev/null 2>&1 &&
    [ "$(docker inspect --format '{{.State.Running}}' "$SERVICE_NAME" 2>/dev/null || true)" = true ]; then
    if gateway_has_ops_cli "$SERVICE_NAME"; then
      sync=("${cli[@]}")
    elif docker exec "$SERVICE_NAME" test -f /opt/vm2api/scripts/fetch-payload.mjs >/dev/null 2>&1; then
      sync=(node /opt/vm2api/scripts/fetch-payload.mjs
        --dest /opt/vm2api --manifest /opt/vm2api/deploy/payload.json --crag-debian13 --if-pinned)
    fi
  fi
  if [ "${#sync[@]}" -eq 0 ] && [ -f "${INSTALL_DIR}/docker-compose.yml" ] &&
    (cd "${INSTALL_DIR}" && compose run --rm --no-deps -T --entrypoint sh "$SERVICE_NAME" -c "$GATEWAY_CLI_PROBE" </dev/null) >/dev/null 2>&1; then
    runner=(compose_run_crag_os)
    sync=("${cli[@]}")
  fi
  if [ "${#sync[@]}" -eq 0 ]; then
    err "控制面容器 ${SERVICE_NAME} 未运行，且无法用控制面镜像执行 crag-os-sync（镜像过旧或 docker compose run 失败）。请启动控制面后重试"
    return 1
  fi
  if "${runner[@]}" "${sync[@]}" --check >/dev/null 2>&1; then
    ok "crag-debian13 OS 资产已就绪"
    return 0
  fi
  info "下载并校验 crag-debian13 KVM OS 资产（share/os/crag-debian13）"
  "${runner[@]}" "${sync[@]}"
}

cmd_sync_crag_os() {
  need_root
  resolve_host_arch
  sync_crag_debian13_os
}

read_spec_claude_version() {
  local file="$1"
  [ -f "$file" ] || return 1
  if command -v python3 >/dev/null 2>&1; then
    python3 -c '
import json, sys
try:
    with open(sys.argv[1], "r", encoding="utf-8") as fh:
        data = json.load(fh)
    ver = str(data.get("claude_version") or "").strip()
    if ver:
        print(ver)
except Exception:
    sys.exit(1)
' "$file" 2>/dev/null
    return $?
  fi
  grep -m1 -oE '"claude_version"[[:space:]]*:[[:space:]]*"[0-9]+\.[0-9]+\.[0-9]+[^"]*"' "$file" 2>/dev/null \
    | sed -E 's/.*"([0-9]+\.[0-9]+\.[0-9]+[^"]*)"/\1/'
}

# Keep Tier-2 share/crag/kernels/v2/protocol-spec.json aligned with the release's
# config/claude-code-spec.json (monotonic: upgrades stale <= release specs such as
# 2.1.348 -> 2.1.354, while preserving any strictly newer cloud-pushed spec).
sync_crag_protocol_spec() {
  local src="" tmp_src="" dest="${INSTALL_DIR}/share/crag/kernels/v2/protocol-spec.json"
  local src_ver="" dst_ver="" tmp_dest="" container=""
  container="$(control_container)"
  if [ -f "${INSTALL_DIR}/config/claude-code-spec.json" ]; then
    src="${INSTALL_DIR}/config/claude-code-spec.json"
  elif [ -f "${INSTALL_DIR}/src/config/claude-code-spec.json" ]; then
    src="${INSTALL_DIR}/src/config/claude-code-spec.json"
  elif [ "$(docker inspect --format '{{.State.Running}}' "$container" 2>/dev/null || true)" = true ]; then
    tmp_src="$(mktemp "${INSTALL_DIR}/.claude-code-spec.XXXXXX")" || return 0
    if docker exec "$container" cat /opt/vm2api/image-config/claude-code-spec.json > "$tmp_src" 2>/dev/null \
      && [ -s "$tmp_src" ]; then
      src="$tmp_src"
    else
      rm -f "$tmp_src"
      return 0
    fi
  else
    return 0
  fi

  src_ver="$(read_spec_claude_version "$src" || true)"
  if [ -z "$src_ver" ]; then
    [ -n "$tmp_src" ] && rm -f "$tmp_src"
    return 0
  fi

  if [ -f "$dest" ]; then
    dst_ver="$(read_spec_claude_version "$dest" || true)"
    if [ -n "$dst_ver" ] && ! semver_ge "$src_ver" "$dst_ver"; then
      [ -n "$tmp_src" ] && rm -f "$tmp_src"
      return 0
    fi
    if cmp -s "$src" "$dest"; then
      [ -n "$tmp_src" ] && rm -f "$tmp_src"
      return 0
    fi
  fi

  mkdir -p "$(dirname "$dest")"
  tmp_dest="$(mktemp "${dest}.XXXXXX")" || { [ -n "$tmp_src" ] && rm -f "$tmp_src"; return 1; }
  cp "$src" "$tmp_dest"
  chmod 644 "$tmp_dest"
  mv -f "$tmp_dest" "$dest"
  [ -n "$tmp_src" ] && rm -f "$tmp_src"
  ok "Claude Code 协议基线已对齐 ${src_ver} (${dest})"
}

cmd_update_crag() {
  need_root
  if [ "$NO_START" = 1 ]; then
    err "crag-update 需要更新槽内运行二进制，不能与 --no-start 一起使用"
    return 1
  fi
  local container
  container="$(control_container)"
  if [ "$(docker inspect --format '{{.State.Running}}' "$container" 2>/dev/null || true)" != true ]; then
    err "控制面容器 ${container} 未运行，crag-update 无法离线执行。请启动控制面后重试"
    return 1
  fi
  local -a OPS
  if ! ops_argv "$container" update-crag; then
    err "控制面容器 ${container} 中没有 update-crag，请先升级控制面版本"
    return 1
  fi
  docker exec "$container" "${OPS[@]}" /opt/vm2api "$CRAG_TARGET_VERSION" || return $?
  sync_crag_protocol_spec
}

update_default_crag() {
  if [ "$HOST_ARCH" = arm64 ]; then
    if [ -z "$CRAG_TARGET_VERSION" ] && ! grep -Fq 'crag-v2-licensed-arm64.tar.gz' "${INSTALL_DIR}/deploy/payload.json" 2>/dev/null; then
      warn "当前版本缺少 crag-v2-licensed-arm64.tar.gz，请在「内核」页选择提供 Linux ARM64 原生包的 CRAG 版本"
      return 0
    fi
    cmd_update_crag
    return
  fi
  refresh_kvm_runner_images
  # The ~338 MB OS image is optional for the control plane: a failed download must not turn an
  # otherwise complete install/upgrade (the stack is already up) into a failure. KVM slots just
  # cannot start until it is synced, so say how to retry. The explicit `crag-os-sync` command
  # still reports the failure.
  sync_crag_debian13_os ||
    warn "crag-debian13 OS 资产同步失败：在同步完成前 KVM 槽位无法启动，请稍后运行 install.sh crag-os-sync 重试"
  local aligned_cc
  aligned_cc="$(read_spec_claude_version "${INSTALL_DIR}/config/claude-code-spec.json" || true)"
  aligned_cc="${aligned_cc:-$DEFAULT_CLAUDE_CODE_VERSION}"
  info "获取 CRAG ${CRAG_TARGET_VERSION:-最新正式版}（对齐 Claude Code ${aligned_cc}，保留槽位内核选择）"
  cmd_update_crag
}

cmd_fleet_reconcile() {
  need_root
  resolve_host_arch
  if [ "$RECONCILE_DRY_RUN" != 1 ]; then
    refresh_kvm_runner_images
  fi
  local container
  container="$(control_container)"
  if [ "$(docker inspect --format '{{.State.Running}}' "$container" 2>/dev/null || true)" != true ]; then
    err "控制面容器 ${container} 未运行，请先启动控制面后执行 fleet-reconcile"
    return 1
  fi
  local -a OPS
  if ! ops_argv "$container" fleet-services; then
    err "控制面容器 ${container} 中没有 fleet-services，请先升级控制面版本"
    return 1
  fi
  local -a args=("${OPS[@]}" /opt/vm2api --reconcile)
  [ "$RECONCILE_DRY_RUN" = 1 ] && args+=(--dry-run)
  [ "$RECONCILE_PULL_CRAG" = 1 ] && args+=(--pull-crag)
  [ "$RECONCILE_RECREATE_OUTDATED" = 1 ] && args+=(--recreate-outdated)
  [ -n "$CRAG_TARGET_VERSION" ] && args+=("--crag-tag=${CRAG_TARGET_VERSION}")
  [ -n "$RECONCILE_COMPONENTS" ] && args+=("--components=${RECONCILE_COMPONENTS}")
  docker exec "$container" "${args[@]}"
}

cmd_vm_maintain() {
  need_root
  resolve_host_arch
  if [ "$RECONCILE_DRY_RUN" = 1 ] && [ "$MAINTAIN_APPLY" = 1 ]; then
    err "--dry-run 与 --apply 不能同时使用"
    return 64
  fi
  if [ -n "$MAINTAIN_CONCURRENCY" ] && ! [[ "$MAINTAIN_CONCURRENCY" =~ ^[1-8]$ ]]; then
    err "--concurrency 需要 1-8 的整数（收到: ${MAINTAIN_CONCURRENCY}）"
    return 64
  fi
  if [ -n "$MAINTAIN_DISK_WARN_PCT" ] && ! [[ "$MAINTAIN_DISK_WARN_PCT" =~ ^[5-9][0-9]$ ]]; then
    err "--disk-warn-pct 需要 50-99 的整数（收到: ${MAINTAIN_DISK_WARN_PCT}）"
    return 64
  fi

  local mode="dry-run"
  [ "$MAINTAIN_APPLY" = 1 ] && mode="apply"
  local rc=0 container running=0
  local -a OPS
  container="$(control_container)"
  if [ "$(docker inspect --format '{{.State.Running}}' "$container" 2>/dev/null || true)" = true ]; then
    running=1
  fi
  # Only --offline writes slot records without the control plane, and never beside a running one.
  if [ "$MAINTAIN_OFFLINE" != 1 ] && [ "$running" != 1 ]; then
    err "控制面容器 ${container} 未运行，未做任何修改。请启动控制面后重跑；只修复槽记录时显式加 --offline（不改磁盘和容器）"
    return 1
  fi
  if [ "$MAINTAIN_OFFLINE" = 1 ] && [ "$running" = 1 ] && [ "$mode" = apply ]; then
    err "控制面容器 ${container} 正在运行，--offline --apply 会和它同时写槽记录；请去掉 --offline"
    return 1
  fi
  if [ "$mode" = "apply" ] && [ "$MAINTAIN_OFFLINE" != 1 ]; then
    if [ "$MAINTAIN_JSON" = 1 ]; then
      refresh_kvm_runner_images >&2
    else
      refresh_kvm_runner_images
    fi
  fi

  local -a args=("--${mode}")
  [ "$MAINTAIN_JSON" = 1 ] && args+=(--json)
  [ -n "$MAINTAIN_IDS" ] && args+=("--ids=${MAINTAIN_IDS}")
  [ -n "$RECONCILE_COMPONENTS" ] && args+=("--components=${RECONCILE_COMPONENTS}")
  [ -n "$MAINTAIN_CONCURRENCY" ] && args+=("--concurrency=${MAINTAIN_CONCURRENCY}")
  [ -n "$MAINTAIN_DISK_WARN_PCT" ] && args+=("--disk-warn-pct=${MAINTAIN_DISK_WARN_PCT}")
  [ "$MAINTAIN_NO_RESIZE" = 1 ] && args+=(--no-resize)
  [ "$RECONCILE_RECREATE_OUTDATED" = 1 ] && args+=(--recreate-outdated)
  [ "$RECONCILE_PULL_CRAG" = 1 ] && args+=(--pull-crag)
  [ -n "$CRAG_TARGET_VERSION" ] && args+=("--crag-tag=${CRAG_TARGET_VERSION}")
  [ "$MAINTAIN_STRICT" = 1 ] && args+=(--strict)
  [ "$MAINTAIN_OFFLINE" = 1 ] && args+=(--offline)

  if [ "$running" = 1 ]; then
    if ! ops_argv "$container" vm-maintain; then
      err "控制面容器 ${container} 中没有 vm-maintain，请先升级控制面版本"
      return 1
    fi
    docker exec "$container" "${OPS[@]}" /opt/vm2api "${args[@]}" || rc=$?
    return "$rc"
  fi

  # Offline with the control plane stopped: a throwaway container of the same service.
  if [ -f "${INSTALL_DIR}/docker-compose.yml" ] &&
    (cd "${INSTALL_DIR}" && compose run --rm --no-deps -T --entrypoint sh "$SERVICE_NAME" -c "$GATEWAY_CLI_PROBE") >/dev/null 2>&1; then
    (cd "${INSTALL_DIR}" && compose run --rm --no-deps -T --entrypoint "$GATEWAY_CLI" "$SERVICE_NAME" \
      vm-maintain /opt/vm2api "${args[@]}") || rc=$?
    return "$rc"
  fi

  err "无法离线执行 vm-maintain：控制面镜像里没有可用的工具（镜像过旧或 docker compose run 失败）"
  return 1
}

run_upgrade_vm_maintain() {
  if [ "$NO_START" = 1 ]; then
    warn "--no-start：控制面未启动，已跳过 VM 状态/配置/磁盘统一巡检修复"
    return 0
  fi
  if [ -f "${INSTALL_DIR}/bluegreen/active" ]; then
    warn "蓝绿部署（bluegreen/active=$(cat "${INSTALL_DIR}/bluegreen/active")）：尚未切换运行容器，跳过自动 VM 巡检修复；切换后可执行 vm-maintain --apply"
    return 0
  fi
  local container
  container="$(control_container)"
  if [ "$(docker inspect --format '{{.State.Running}}' "$container" 2>/dev/null || true)" != true ]; then
    err "控制面容器 ${container} 未运行，无法执行升级后 VM 统一巡检修复"
    return 1
  fi
  local -a OPS
  if ! ops_argv "$container" vm-maintain; then
    warn "当前控制面镜像未包含 vm-maintain，跳过自动 VM 巡检修复"
    return 0
  fi
  if [ "$SYNC_WRAP" != 1 ]; then
    refresh_kvm_runner_images
  fi
  info "执行升级后 VM 状态/配置漂移/磁盘统一巡检修复..."
  if ! docker exec "$container" "${OPS[@]}" /opt/vm2api --apply --components=inventory,config,disk,runtime,circuit; then
    err "升级后 VM 统一巡检修复失败，请检查上方逐项报告或手动执行: bash ${INSTALL_DIR}/deploy/install.sh vm-maintain --apply"
    return 1
  fi
  ok "VM 状态/配置/磁盘统一巡检修复完成"
}

print_banner() {
  echo ""
  echo -e "${CYAN}==============================================${NC}"
  echo -e "${CYAN}  vm2api${NC}"
  echo -e "${CYAN}==============================================${NC}"
}

cmd_install() {
  need_root
  require_cmds
  resolve_host_arch
  print_banner
  local tag mode
  tag="${TARGET_VERSION:-$(latest_release_tag)}"
  tag="$(normalize_tag "$tag")"
  info "目标版本 ${tag}（linux/${HOST_ARCH}）"
  if [ "$DB_DRIVER_ARG" = "sqlite" ] && semver_ge "$tag" "$PG_ONLY_MIN_VERSION"; then
    err "目标版本 ${tag} 仅支持 PostgreSQL 18 + Redis 8，不再支持 --db sqlite。"
    info "如需安装最终 SQLite 兼容版，请指定: --version ${SQLITE_LAST_TAG} --db sqlite"
    exit 1
  fi
  if [ "$FROM_SOURCE" = 1 ] || [ -e "${INSTALL_DIR}/.git" ]; then
    mode=source
    fresh_clone "$tag"
    ensure_git_safe
    ensure_env "$mode"
  else
    mode=image
    fetch_release_files "$tag"
    ensure_env "$mode"
    set_image_tag "$tag"
  fi
  prepare_arch_env "$mode"
  prepare_arm64_host
  start_stack
  if [ "$NO_START" = 0 ]; then
    prepare_gemini_host "$tag" "$mode" install || warn "Gemini 宿主服务未就绪；控制面继续安装，请修复后单独执行 prepare-gemini"
  fi
  if [ "$NO_START" = 0 ] && [ "$SYNC_WRAP" = 1 ]; then
    update_default_crag || { err "CRAG 二进制更新失败，安装未完成"; exit 1; }
    sync_wrap_cli || { err "槽内 wrap CLI / kernel 同步失败，安装未完成"; exit 1; }
  fi
  ok "安装完成  ${INSTALL_DIR}  @ $(local_version)"

  print_login_banner
  info "以后更新: curl -sSL https://raw.githubusercontent.com/${GITHUB_REPO}/main/deploy/install.sh | sudo bash -s -- upgrade"
}

sqlite_migrate_steps() {
  info "     curl -sSL https://raw.githubusercontent.com/${GITHUB_REPO}/main/deploy/install.sh | sudo bash -s -- upgrade --migrate-pg --version ${SQLITE_MIGRATE_TAG}"
  info "     完成后再执行: curl -sSL https://raw.githubusercontent.com/${GITHUB_REPO}/main/deploy/install.sh | sudo bash -s -- upgrade"
}

# A target without Node cannot migrate. Stop before anything changes and print the two steps.
reject_sqlite_migration_to() {
  err "目标版本 $1 已不含 Node，不能直接迁移 SQLite（未做任何改动）。请分两步："
  sqlite_migrate_steps
  exit 1
}

resolve_sqlite_upgrade_choice() {
  local target_tag="$1" mode="$2"
  UPGRADE_RESOLVED_TAG="$target_tag"
  UPGRADE_SQLITE_ACTION="normal"

  if ! has_unmigrated_sqlite "$mode"; then
    return 0
  fi

  if [ "$KEEP_SQLITE" = 1 ] && [ "$AUTO_MIGRATE" = 1 ]; then
    err "--keep-sqlite 与 --migrate-pg / --auto-migrate 不能同时使用"
    exit 1
  fi
  if [ "$KEEP_SQLITE" = 1 ] && [ "$DB_DRIVER_ARG" = "postgres" ]; then
    err "--keep-sqlite 与 --db postgres 不能同时使用"
    exit 1
  fi

  local bridge=0
  semver_ge "$LAST_NODE_RELEASE" "$target_tag" || bridge=1

  if [ "$AUTO_MIGRATE" = 1 ]; then
    [ "$bridge" = 0 ] || reject_sqlite_migration_to "$target_tag"
    UPGRADE_SQLITE_ACTION="migrate_pg"
    return 0
  fi

  if [ "$KEEP_SQLITE" = 1 ]; then
    if [ -n "$TARGET_VERSION" ] && semver_ge "$TARGET_VERSION" "$PG_ONLY_MIN_VERSION"; then
      err "目标版本 ${TARGET_VERSION} 仅支持 PostgreSQL 18 + Redis 8，无法与 --keep-sqlite 同用（如需保持 SQLite 请省略 --version 或指定 <= ${SQLITE_LAST_TAG}）"
      exit 1
    fi
    if semver_ge "$target_tag" "$PG_ONLY_MIN_VERSION"; then
      UPGRADE_RESOLVED_TAG="$SQLITE_LAST_TAG"
    fi
    UPGRADE_SQLITE_ACTION="keep_sqlite"
    return 0
  fi

  # When target is >= PG_ONLY_MIN_VERSION and host still runs SQLite, require an explicit choice
  if semver_ge "$target_tag" "$PG_ONLY_MIN_VERSION"; then
    if is_interactive; then
      echo ""
      warn "检测到当前实例仍在使用 SQLite（$(sqlite_db_label "$mode")），目标版本 ${target_tag} 仅支持 PostgreSQL 18 + Redis 8。"
      echo "请选择本次更新方式："
      if [ "$bridge" = 1 ]; then
        echo "  [1] 迁移到 PostgreSQL 18 + Redis 8（推荐；先升到 ${SQLITE_MIGRATE_TAG} 完成迁移，再升到 ${target_tag}，这里只给出命令）"
      else
        echo "  [1] 迁移到 PostgreSQL 18 + Redis 8 并升级到 ${target_tag}（推荐；不中断运行中的 kin-* 槽位，自动备份 kin.db）"
      fi
      echo "  [2] 保持 SQLite（锁定在最终 SQLite 兼容版 ${SQLITE_LAST_TAG}，日后可先升到 ${SQLITE_MIGRATE_TAG} 用 --migrate-pg 迁移）"
      local choice=""
      printf "请输入选项 [1/2]（默认 1）: " >/dev/tty
      read -r choice </dev/tty || choice=""
      case "$choice" in
        ""|1)
          [ "$bridge" = 0 ] || reject_sqlite_migration_to "$target_tag"
          AUTO_MIGRATE=1
          UPGRADE_SQLITE_ACTION="migrate_pg"
          return 0
          ;;
        2)
          KEEP_SQLITE=1
          UPGRADE_RESOLVED_TAG="$SQLITE_LAST_TAG"
          UPGRADE_SQLITE_ACTION="keep_sqlite"
          return 0
          ;;
        *)
          err "无效选项: ${choice}，已取消更新"
          exit 1
          ;;
      esac
    else
      err "检测到未迁移的 SQLite 数据库（$(sqlite_db_label "$mode")），而目标版本 ${target_tag} 仅支持 PostgreSQL 18 + Redis 8。"
      err "当前为非交互模式，已安全中止（未做任何改动）。请明确选择其一："
      info "  1) 迁移至 PG18 + Redis 8 并升级到 ${target_tag}（两步）:"
      sqlite_migrate_steps
      info "  2) 保持 SQLite（锁定在最终 SQLite 兼容版 ${SQLITE_LAST_TAG}）:"
      info "     curl -sSL https://raw.githubusercontent.com/${GITHUB_REPO}/main/deploy/install.sh | sudo bash -s -- upgrade --keep-sqlite"
      [ -z "$(env_get VM2API_LEGACY_SQLITE_PIN)" ] || info "之前选择过保持 SQLite，要继续保持请加 --keep-sqlite。"
      exit 1
    fi
  fi
}

# $@ = a psql command. t once a migration or a control plane has written here, f on a blank or bare schema.
pg_target_used() {
  local out
  out="$("$@" -tAc "select to_regclass('settings') is not null")" || return 1
  [ "$out" != f ] || { echo f; return 0; }
  [ "$out" = t ] || { echo "$out"; return 0; }
  "$@" -tAc "select exists(select 1 from settings) or exists(select 1 from users) or exists(select 1 from api_keys)"
}

# Step 1 does not empty PostgreSQL. Over a used database the released migrator overwrites groups,
# then fails with the control plane already stopped. Check before anything changes.
require_unused_pg_target() {
  local name user db names used="" started=0
  if [ -n "$DATABASE_URL_ARG" ]; then
    used="$(PGCONNECT_TIMEOUT=10 pg_target_used psql -X -w -d "$DATABASE_URL_ARG" 2>/dev/null)" && [[ $used == [tf] ]] ||
      { warn "查不了外部 PostgreSQL 里有没有旧数据，继续迁移；目标库非空时会在停服后失败"; return 0; }
  else
    name="$(env_get VM2API_PG_CONTAINER_NAME)"; name="${name:-vm2api-postgres}"
    user="$(env_get POSTGRES_USER)"; user="${user:-vm2api}"
    db="$(env_get POSTGRES_DB)"; db="${db:-vm2api}"
    names="$(docker ps -a --format '{{.Names}}')" || { err "查不出有没有 PostgreSQL 容器，已中止（未做任何改动）"; exit 1; }
    grep -qxF "$name" <<<"$names" || return 0
    if [ "$(docker inspect -f '{{.State.Running}}' "$name")" != true ] && docker start "$name" >/dev/null; then
      started=1
    fi
    for _ in $(seq 1 30); do
      docker exec "$name" pg_isready -q -h 127.0.0.1 -U "$user" >/dev/null 2>&1 && break
      sleep 2
    done
    used="$(pg_target_used docker exec "$name" psql -X -U "$user" -d "$db")" || used=""
    [ "$started" = 0 ] || docker stop "$name" >/dev/null || warn "${name} 原本是停着的，请手动停掉"
  fi
  [ "$used" != f ] || return 0
  [ "$used" = t ] || { err "查不出 ${name} 的数据库 ${db} 里有没有旧数据（原因见上），已中止（控制面未停，数据未改）"; exit 1; }
  err "PostgreSQL 里已有上次迁移或使用过的数据，直接迁移会失败。已中止（控制面未停，数据未改）"
  info "本机容器里的库：按「回滚到 SQLite 之后，想再次迁移」一节先改名保留旧库，再重跑本命令；外部数据库请换一个空库"
  info "  https://github.com/${GITHUB_REPO}/blob/main/docs/POSTGRES_MIGRATION.md"
  exit 1
}

cmd_upgrade() {
  need_root
  require_cmds
  resolve_host_arch
  print_banner
  if [ ! -f "${INSTALL_DIR}/docker-compose.yml" ]; then
    err "未安装。先: curl -sSL https://raw.githubusercontent.com/${GITHUB_REPO}/main/deploy/install.sh | sudo bash"
    exit 1
  fi
  local current tag mode target_image_tag
  current="$(local_version)"
  tag="${TARGET_VERSION:-$(latest_release_tag)}"
  tag="$(normalize_tag "$tag")"
  mode="$(install_mode)"

  resolve_sqlite_upgrade_choice "$tag" "$mode"
  tag="$UPGRADE_RESOLVED_TAG"
  # Both migration paths below: Migrate-Before-Boot, and migrate after a pre-2.0 upgrade.
  if [ "$UPGRADE_SQLITE_ACTION" = "migrate_pg" ] && [ "$NO_START" = 0 ]; then
    require_unused_pg_target
  fi

  info "当前 ${current}  →  目标 ${tag}（linux/${HOST_ARCH}）"
  if [ "v${current}" = "$tag" ]; then
    ok "已经是 ${tag}，仍会对齐镜像与部署文件"
  fi

  if [ "$UPGRADE_SQLITE_ACTION" = "migrate_pg" ] && [ "$NO_START" = 0 ] && semver_ge "$tag" "$PG_ONLY_MIN_VERSION"; then
    info "执行 Migrate-Before-Boot：先准备新版本资产并在停服窗口内完成 SQLite → PG18 + Redis 8 校验切换..."
    if [ "$mode" = source ]; then
      checkout_tag "$tag"
      ensure_git_safe
      ensure_env "$mode"
      prepare_arch_env "$mode"
      prepare_arm64_host
      build_source_images "$SERVICE_NAME"
      node_preflight || exit 1
    else
      image_upgrade_begin || exit 1
      fetch_release_files "$tag"
      ensure_env "$mode"
      prepare_arch_env "$mode"
      prepare_arm64_host
      target_image_tag="$(image_tag_for "$tag")"
      info "预拉取目标控制面镜像 (${target_image_tag})（旧控制面保持运行，暂不切换 .env）..."
      if ! (cd "${INSTALL_DIR}" && VM2API_IMAGE_TAG="$target_image_tag" compose pull "$SERVICE_NAME"); then
        err "拉取目标镜像 ${target_image_tag} 失败（原控制面未受影响）"
        exit 1
      fi
      VM2API_IMAGE_TAG="$target_image_tag" node_preflight || exit 1
    fi

    local -a margs=(--auto-catchup --sqlite-last-tag "$SQLITE_LAST_TAG")
    [ "$mode" = image ] && margs+=(--target-image-tag "$target_image_tag")
    [ -n "$DATABASE_URL_ARG" ] && margs+=(--database-url "$DATABASE_URL_ARG")
    [ -n "$REDIS_URL_ARG" ] && margs+=(--redis-url "$REDIS_URL_ARG")
    [ "$NO_REDIS" = 1 ] && margs+=(--no-redis)
    [ -n "$PG_PORT_ARG" ] && margs+=(--pg-port "$PG_PORT_ARG")
    [ -n "$REDIS_PORT_ARG" ] && margs+=(--redis-port "$REDIS_PORT_ARG")
    [ "$LOCAL_DATA" = 1 ] && margs+=(--local-data)
    [ -n "$PG_DATA_DIR_ARG" ] && margs+=(--pg-data-dir "$PG_DATA_DIR_ARG")
    [ -n "$REDIS_DATA_DIR_ARG" ] && margs+=(--redis-data-dir "$REDIS_DATA_DIR_ARG")
    [ "$AUTO_INSTALL_DEPS" = 0 ] && margs+=(--no-install-deps)
    [ "$ASSUME_YES" = 1 ] && margs+=(--yes)
    source_upgrade_commit
    IMAGE_UPGRADE_MIGRATING=1
    cmd_db_migrate "${margs[@]}"
    image_upgrade_commit
    prepare_gemini_host "$tag" "$mode" || warn "Gemini 宿主服务未就绪；控制面继续升级，请修复后单独执行 prepare-gemini"
    if [ "$SYNC_WRAP" = 1 ]; then
      update_default_crag || { err "CRAG 二进制更新失败，升级未完成"; exit 1; }
      sync_wrap_cli || { err "槽内 wrap CLI / kernel 同步失败，升级未完成"; exit 1; }
    else
      warn "--no-sync-wrap：已跳过槽内 CLI / kernel 同步"
    fi
    run_upgrade_vm_maintain || exit 1
    ok "已完成 SQLite → PostgreSQL 18 + Redis 8 迁移并更新到 $(local_version)"
    print_login_banner
    return 0
  fi

  if [ "$mode" = source ]; then
    checkout_tag "$tag"
    ensure_git_safe
    ensure_env "$mode"
  else
    image_upgrade_begin || exit 1
    fetch_release_files "$tag"
    ensure_env "$mode"
    set_image_tag "$tag"
  fi
  if [ "$UPGRADE_SQLITE_ACTION" = "keep_sqlite" ]; then
    env_set VM2API_DB_DRIVER "sqlite"
    env_set VM2API_LEGACY_SQLITE_PIN "$SQLITE_LAST_TAG"
    info "已保持 SQLite 模式并锁定在最终兼容版 ${tag}（VM2API_LEGACY_SQLITE_PIN=${SQLITE_LAST_TAG}）"
  fi
  prepare_arch_env "$mode"
  echo ""
  info "本版 changelog"
  print_changelog_slice "${INSTALL_DIR}/CHANGELOG.md" "$current" "$(version_of_tag "$tag")" || true
  local notes
  notes="$(release_notes "$tag" || true)"
  if [ -n "$notes" ]; then
    echo "$notes"
    echo ""
  fi
  prepare_arm64_host
  start_stack
  image_upgrade_commit
  if [ "$NO_START" = 0 ]; then
    prepare_gemini_host "$tag" "$mode" || warn "Gemini 宿主服务未就绪；控制面继续升级，请修复后单独执行 prepare-gemini"
  fi
  if [ "$NO_START" = 0 ] && [ "$SYNC_WRAP" = 1 ]; then
    update_default_crag || { err "CRAG 二进制更新失败，升级未完成"; exit 1; }
    sync_wrap_cli || { err "槽内 wrap CLI / kernel 同步失败，升级未完成"; exit 1; }
  elif [ "$NO_START" = 1 ]; then
    warn "--no-start：控制面未启动，已跳过槽内 CLI / kernel 同步"
  else
    warn "--no-sync-wrap：已跳过槽内 CLI / kernel 同步"
  fi
  if [ "$UPGRADE_SQLITE_ACTION" = "migrate_pg" ] && [ "$NO_START" = 0 ]; then
    info "升级已完成，开始执行 --migrate-pg / --auto-migrate（SQLite → PostgreSQL 18 无缝迁移）..."
    local -a margs=()
    [ -n "$DATABASE_URL_ARG" ] && margs+=(--database-url "$DATABASE_URL_ARG")
    [ -n "$REDIS_URL_ARG" ] && margs+=(--redis-url "$REDIS_URL_ARG")
    [ "$NO_REDIS" = 1 ] && margs+=(--no-redis)
    [ -n "$PG_PORT_ARG" ] && margs+=(--pg-port "$PG_PORT_ARG")
    [ -n "$REDIS_PORT_ARG" ] && margs+=(--redis-port "$REDIS_PORT_ARG")
    [ "$LOCAL_DATA" = 1 ] && margs+=(--local-data)
    [ -n "$PG_DATA_DIR_ARG" ] && margs+=(--pg-data-dir "$PG_DATA_DIR_ARG")
    [ -n "$REDIS_DATA_DIR_ARG" ] && margs+=(--redis-data-dir "$REDIS_DATA_DIR_ARG")
    [ "$AUTO_INSTALL_DEPS" = 0 ] && margs+=(--no-install-deps)
    [ "$ASSUME_YES" = 1 ] && margs+=(--yes)
    source_upgrade_commit
    cmd_db_migrate "${margs[@]}"
  fi
  run_upgrade_vm_maintain || exit 1
  if [ "$UPGRADE_SQLITE_ACTION" = "keep_sqlite" ]; then
    info "提示：未来任何时候可分两步迁移至 PG18 + Redis 8 并解锁后续版本："
    sqlite_migrate_steps
  fi
  ok "已更新到 $(local_version)"
  print_login_banner
}

cmd_check() {
  local current tag
  current="$(local_version)"
  tag="$(latest_release_tag)"
  echo "当前: ${current}"
  echo "最新: ${tag}"
  if [ "v${current}" = "$tag" ]; then
    ok "已是最新"
  else
    warn "有新版本 ${tag}"
    echo ""
    echo "一键更新:"
    echo "  curl -sSL https://raw.githubusercontent.com/${GITHUB_REPO}/main/deploy/install.sh | sudo bash -s -- upgrade"
    echo ""
    if [ -f "${INSTALL_DIR}/CHANGELOG.md" ]; then
      print_changelog_slice "${INSTALL_DIR}/CHANGELOG.md" "$current" "$(version_of_tag "$tag")" || true
    fi
    local notes
    notes="$(release_notes "$tag" || true)"
    if [ -n "$notes" ]; then
      echo "## ${tag} Release notes"
      echo "$notes"
    fi
  fi
}

cmd_changelog() {
  local file="${INSTALL_DIR}/CHANGELOG.md"
  if [ ! -f "$file" ]; then
    file="$(cd "$(dirname "$0")/.." && pwd)/CHANGELOG.md"
  fi
  if [ ! -f "$file" ]; then
    err "找不到 CHANGELOG.md"
    exit 1
  fi
  cat "$file"
}

cmd_status() {
  local current base
  current="$(local_version)"
  echo "目录:    ${INSTALL_DIR}"
  echo "版本:    ${current}"
  echo "架构:    $(arch_of "$(uname -m)" || true)  ($(uname -m))"
  if [ -f "${INSTALL_DIR}/.env" ] && [ -n "$(env_get VM2API_IMAGE_TAG)" ]; then
    echo "镜像:    $(env_get VM2API_IMAGE_TAG)"
  fi
  if [ -e "${INSTALL_DIR}/.git" ]; then
    echo "git:     $(git -C "${INSTALL_DIR}" describe --tags --always 2>/dev/null || echo unknown)"
  fi
  if [ -f "${INSTALL_DIR}/.env" ] && [ -n "$(env_get VM2API_DB_DRIVER)" ]; then
    echo "数据库:  $(env_get VM2API_DB_DRIVER)"
  fi
  local cc_spec_ver=""
  cc_spec_ver="$(read_spec_claude_version "${INSTALL_DIR}/share/crag/kernels/v2/protocol-spec.json" || read_spec_claude_version "${INSTALL_DIR}/config/claude-code-spec.json" || true)"
  if [ -n "$cc_spec_ver" ]; then
    echo "Claude:  ${cc_spec_ver}"
  fi
  if command -v docker >/dev/null 2>&1; then
    docker ps --filter "name=${SERVICE_NAME}" --format '容器:    {{.Names}}  {{.Status}}' || true
  fi
  base="$(panel_base_url "$(env_get PORT)")"
  if curl -fsS --noproxy '*' "${base}/health" >/dev/null 2>&1; then
    echo "探活:    ok  ${base}/health"
  else
    echo "探活:    down"
  fi
  if [ "$(arch_of "$(uname -m)" || true)" = arm64 ] && [ -f "${INSTALL_DIR}/deploy/prepare-arm64.py" ] \
    && command -v python3 >/dev/null 2>&1; then
    echo "ARM64 主机检测:"
    python3 "${INSTALL_DIR}/deploy/prepare-arm64.py" --check 2>&1 | sed 's/^/  /' || true
  fi
}

cmd_uninstall() {
  need_root
  print_banner
  if [ "$ASSUME_YES" != 1 ]; then
    if ! is_interactive; then
      err "没有终端，无法确认（未做任何改动）。确认要停止并删除控制面容器，请加 --yes"
      exit 1
    fi
    echo -n "停止并删除控制面容器，保留 .env / vms / data。继续? [y/N] " >/dev/tty
    read -r ans </dev/tty || true
    case "$ans" in
      y|Y|yes|YES) ;;
      *) info "已取消"; exit 0 ;;
    esac
  fi
  if [ -d "${INSTALL_DIR}" ]; then
    (cd "${INSTALL_DIR}" && compose down) || docker rm -f "${SERVICE_NAME}" 2>/dev/null || true
  fi
  ok "控制面已停。数据仍在 ${INSTALL_DIR}/{.env,vms,data}"
  info "若要整目录删除: rm -rf ${INSTALL_DIR}"
}

# curl | bash has no script of its own beside it, and the installed one may predate a rollback fix.
# Takes main's, like this installer. Anything short of a complete script leaves the installed one.
refresh_piped_rollback_script() {
  local script="${INSTALL_DIR}/deploy/replace-db-to-pg.sh"
  local next="${script}.next"
  [ -z "${BASH_SOURCE[0]:-}" ] || [ ! -f "${BASH_SOURCE[0]}" ] || return 0
  # A source checkout tracks this file: a changed copy stops rollback from checking out the old commit.
  [ "$(install_mode)" = image ] && [ -f "$script" ] || return 0
  # v2.0.0-v2.0.145 never recorded the source database identity. Their own rollback works; the
  # current one would refuse those backups, and db-rollback cannot pass --sqlite.
  grep -q 'sqlite-source-id' "$script" 2>/dev/null || return 0
  rm -f "$next" 2>/dev/null || true
  # The last check is the dispatch near the end of the file, so a cut-off copy cannot pass.
  if fetch_file main deploy/replace-db-to-pg.sh "$next" 1 2>/dev/null &&
    [ -s "$next" ] && bash -n "$next" 2>/dev/null && grep -q 'select_rollback_backup' "$next" &&
    grep -qx '  do_rollback' "$next" &&
    chmod +x "$next" 2>/dev/null && mv -f "$next" "$script" 2>/dev/null; then
    return 0
  fi
  rm -f "$next" "${next}.new" 2>/dev/null || true
  warn "没能取到 main 上的迁移脚本，改用本机已有的脚本" >&2
}

# $1 = rollback 时，curl | bash 会先换掉已装的旧脚本；迁移不传。
ensure_migrate_script() {
  local script="${INSTALL_DIR}/deploy/replace-db-to-pg.sh"
  local purpose="${1:-}" self_dir="" old_target=0
  # Only releases up to LAST_NODE_RELEASE can migrate SQLite, and they do it with their own script.
  if [ -n "$TARGET_VERSION" ] && semver_ge "$LAST_NODE_RELEASE" "$TARGET_VERSION"; then
    old_target=1
  fi
  if [ "$old_target" = 0 ] && [ -n "${BASH_SOURCE[0]:-}" ] && [ -f "${BASH_SOURCE[0]}" ]; then
    self_dir="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
    if [ -f "${self_dir}/replace-db-to-pg.sh" ]; then
      if [ "${self_dir}/replace-db-to-pg.sh" != "$script" ]; then
        mkdir -p "${INSTALL_DIR}/deploy"
        cp -f "${self_dir}/replace-db-to-pg.sh" "$script"
        chmod +x "$script" 2>/dev/null || true
      fi
      echo "$script"
      return 0
    fi
  fi
  [ "$purpose" != rollback ] || refresh_piped_rollback_script
  # Migrating needs a script that can migrate; db-status and db-rollback work with the current one too.
  local marker='verify_pg_migrator_ready'
  [ "$old_target" = 1 ] || marker='verify_pg_migrator_ready|select_rollback_backup'
  if [ -f "$script" ] && grep -qE "$marker" "$script" 2>/dev/null; then
    echo "$script"
    return 0
  fi
  local ref="${TARGET_VERSION:-main}"
  mkdir -p "${INSTALL_DIR}/deploy"
  info "未检测到可用的迁移脚本，正在自动获取 ${ref}/deploy/replace-db-to-pg.sh ..." >&2
  fetch_file "$ref" deploy/replace-db-to-pg.sh "$script" 0
  chmod +x "$script" 2>/dev/null || true
  echo "$script"
}

cmd_db_migrate() {
  need_root
  local has_dir=0 i=1
  while [ $i -le $# ]; do
    if [ "${!i}" = "--dir" ] && [ $((i + 1)) -le $# ]; then
      local next=$((i + 1))
      INSTALL_DIR="${!next}"
      has_dir=1
      break
    fi
    i=$((i + 1))
  done
  local script
  script="$(ensure_migrate_script)"
  if [ "$has_dir" = 1 ]; then
    bash "$script" "$@"
  else
    bash "$script" --dir "$INSTALL_DIR" "$@"
  fi
}

cmd_db_status() {
  local script="${INSTALL_DIR}/deploy/replace-db-to-pg.sh"
  if [ -f "$script" ]; then
    refresh_piped_rollback_script
    bash "$script" --dir "$INSTALL_DIR" --status
  else
    cmd_status
  fi
}

cmd_db_rollback() {
  need_root
  local script
  script="$(ensure_migrate_script rollback)"
  bash "$script" --dir "$INSTALL_DIR" --rollback
}

COMMAND="install"
EXTRA_ARGS=()
while [ $# -gt 0 ]; do
  case "$1" in
    install|upgrade|update|crag-update|crag-os-sync|fleet-reconcile|vm-maintain|maintain|prepare-native|prepare-crag-host|prepare-gemini|sync-gemini-maintenance|prepare-deps|check|changelog|status|db-migrate|db-status|db-rollback|uninstall)
      COMMAND="$1"
      shift
      if [ "$COMMAND" = "db-migrate" ]; then
        EXTRA_ARGS=("$@")
        break
      fi
      ;;
    --version)
      if [ $# -lt 2 ]; then
        err "--version 需要参数，例如 v1.2.3 或 v1.2.3-arm64"
        exit 1
      fi
      REQUESTED_ARCH="$(suffix_arch "$2")"
      TARGET_VERSION="$(normalize_tag "$2")"
      if ! [[ "$TARGET_VERSION" =~ ^v[0-9]+\.[0-9]+\.[0-9]+$ ]]; then
        err "无效版本 $2：格式 vX.Y.Z，可带 -amd64 / -arm64 后缀"
        exit 1
      fi
      shift 2
      ;;
    --crag-version)
      if [ $# -lt 2 ] || ! [[ "$2" =~ ^(v[0-9]+\.[0-9]+\.[0-9]+|payload-[0-9]{4}\.[0-9]{2}\.[0-9]{2}-crag-[0-9]+\.[0-9]+\.[0-9]+(-legacy)?)$ ]]; then
        err "--crag-version 需要 vX.Y.Z 或 payload-YYYY.MM.DD-crag-X.Y.Z[-legacy]"
        exit 1
      fi
      CRAG_TARGET_VERSION="$2"
      shift 2
      ;;
    --dir)
      INSTALL_DIR="$2"
      shift 2
      ;;
    --db)
      if [ $# -lt 2 ] || ! [[ "$2" =~ ^(postgres|sqlite)$ ]]; then
        err "--db 仅支持 postgres 或 sqlite"
        exit 1
      fi
      DB_DRIVER_ARG="$2"
      shift 2
      ;;
    --database-url)
      [ $# -ge 2 ] || { err "--database-url 需要 PostgreSQL 连接串"; exit 1; }
      DATABASE_URL_ARG="$2"
      shift 2
      ;;
    --redis-url)
      [ $# -ge 2 ] || { err "--redis-url 需要 Redis 连接串"; exit 1; }
      REDIS_URL_ARG="$2"
      shift 2
      ;;
    --no-redis)
      NO_REDIS=1
      shift
      ;;
    --pg-port)
      [ $# -ge 2 ] || { err "--pg-port 需要端口号"; exit 1; }
      PG_PORT_ARG="$2"
      PG_PORT_EXPLICIT=1
      shift 2
      ;;
    --redis-port)
      [ $# -ge 2 ] || { err "--redis-port 需要端口号"; exit 1; }
      REDIS_PORT_ARG="$2"
      REDIS_PORT_EXPLICIT=1
      shift 2
      ;;
    --local-data)
      LOCAL_DATA=1
      shift
      ;;
    --pg-data-dir)
      [ $# -ge 2 ] || { err "--pg-data-dir 需要路径"; exit 1; }
      PG_DATA_DIR_ARG="$2"
      LOCAL_DATA=1
      shift 2
      ;;
    --redis-data-dir)
      [ $# -ge 2 ] || { err "--redis-data-dir 需要路径"; exit 1; }
      REDIS_DATA_DIR_ARG="$2"
      LOCAL_DATA=1
      shift 2
      ;;
    --auto-migrate|--migrate-pg)
      AUTO_MIGRATE=1
      MIGRATE_PG_EXPLICIT=1
      shift
      ;;
    --keep-sqlite)
      KEEP_SQLITE=1
      shift
      ;;
    --no-install-deps)
      AUTO_INSTALL_DEPS=0
      shift
      ;;
    --gemini-payload-source)
      if [ "$#" -lt 2 ]; then
        err "--gemini-payload-source 需要本机已解包的签名载荷目录"
        exit 1
      fi
      GEMINI_PAYLOAD_SOURCE="$2"
      shift 2
      ;;
    --yes|-y)
      ASSUME_YES=1
      shift
      ;;
    --no-start)
      NO_START=1
      shift
      ;;
    --sync-wrap)
      SYNC_WRAP=1
      shift
      ;;
    --no-sync-wrap)
      SYNC_WRAP=0
      shift
      ;;
    --from-source)
      FROM_SOURCE=1
      shift
      ;;
    --dry-run)
      RECONCILE_DRY_RUN=1
      shift
      ;;
    --apply)
      MAINTAIN_APPLY=1
      shift
      ;;
    --json)
      MAINTAIN_JSON=1
      shift
      ;;
    --ids)
      [ $# -ge 2 ] && [ -n "$2" ] || { err "--ids 需要逗号分隔的 VM ID 列表"; exit 64; }
      MAINTAIN_IDS="$2"
      shift 2
      ;;
    --ids=*)
      MAINTAIN_IDS="${1#--ids=}"
      [ -n "$MAINTAIN_IDS" ] || { err "--ids 不能为空"; exit 64; }
      shift
      ;;
    --pull-crag)
      RECONCILE_PULL_CRAG=1
      shift
      ;;
    --crag-tag)
      [ $# -ge 2 ] && [ -n "$2" ] || { err "--crag-tag 需要版本标签"; exit 64; }
      CRAG_TARGET_VERSION="$2"
      shift 2
      ;;
    --crag-tag=*)
      CRAG_TARGET_VERSION="${1#--crag-tag=}"
      [ -n "$CRAG_TARGET_VERSION" ] || { err "--crag-tag 不能为空"; exit 64; }
      shift
      ;;
    --recreate-outdated)
      RECONCILE_RECREATE_OUTDATED=1
      shift
      ;;
    --components)
      [ $# -ge 2 ] && [ -n "$2" ] || { err "--components 需要逗号分隔的组件列表（如 crag,telemetry）"; exit 1; }
      RECONCILE_COMPONENTS="$2"
      shift 2
      ;;
    --components=*)
      RECONCILE_COMPONENTS="${1#--components=}"
      [ -n "$RECONCILE_COMPONENTS" ] || { err "--components 不能为空"; exit 64; }
      shift
      ;;
    --concurrency)
      [ $# -ge 2 ] && [ -n "$2" ] || { err "--concurrency 需要 1-8 的整数"; exit 64; }
      MAINTAIN_CONCURRENCY="$2"
      shift 2
      ;;
    --concurrency=*)
      MAINTAIN_CONCURRENCY="${1#--concurrency=}"
      [ -n "$MAINTAIN_CONCURRENCY" ] || { err "--concurrency 不能为空"; exit 64; }
      shift
      ;;
    --disk-warn-pct)
      [ $# -ge 2 ] && [ -n "$2" ] || { err "--disk-warn-pct 需要 50-99 的整数"; exit 64; }
      MAINTAIN_DISK_WARN_PCT="$2"
      shift 2
      ;;
    --disk-warn-pct=*)
      MAINTAIN_DISK_WARN_PCT="${1#--disk-warn-pct=}"
      [ -n "$MAINTAIN_DISK_WARN_PCT" ] || { err "--disk-warn-pct 不能为空"; exit 64; }
      shift
      ;;
    --no-resize)
      MAINTAIN_NO_RESIZE=1
      shift
      ;;
    --strict)
      MAINTAIN_STRICT=1
      shift
      ;;
    --offline)
      MAINTAIN_OFFLINE=1
      shift
      ;;
    -h|--help)
      usage
      exit 0
      ;;
    *)
      err "未知参数: $1"
      usage
      exit 1
      ;;
  esac
done

case "$COMMAND" in
  install) cmd_install ;;
  upgrade|update) cmd_upgrade ;;
  crag-update) cmd_update_crag ;;
  crag-os-sync) cmd_sync_crag_os ;;
  fleet-reconcile) cmd_fleet_reconcile ;;
  vm-maintain|maintain) cmd_vm_maintain ;;
  prepare-native) need_root; prepare_docker_crag_apparmor ;;
  prepare-crag-host)
    need_root
    [ -f "${INSTALL_DIR}/.env" ] || { err '请先创建控制面的 .env。'; exit 1; }
    prepare_crag_host
    ;;
  prepare-gemini)
    need_root
    resolve_host_arch
    if ! [[ "$(local_version)" =~ ^v?[0-9]+\.[0-9]+\.[0-9]+$ ]]; then
      err "请先安装 vm2api"
      exit 1
    fi
    prepare_gemini_host "$(normalize_tag "$(local_version)")" "$(install_mode)" required
    ;;
  # Run by the maintenance daemon as a systemd job; prepare-gemini is the manual way.
  sync-gemini-maintenance)
    need_root
    if [ -e "${INSTALL_DIR}/.git" ]; then
      err "源码安装请在宿主机更新源码后执行 prepare-gemini"
      exit 10
    fi
    # The daemon only ever installs official releases; no environment variable may change that.
    GITHUB_REPO=dofastted/vm2api
    RAW_BASE="https://raw.githubusercontent.com/${GITHUB_REPO}"
    prepare_gemini_maintenance "$TARGET_VERSION" image
    ;;
  prepare-deps) need_root; require_cmds; ok "全部宿主基础、Docker 与 PostgreSQL 客户端依赖已就绪" ;;
  check) cmd_check ;;
  changelog) cmd_changelog ;;
  status) cmd_status ;;
  db-migrate) cmd_db_migrate "${EXTRA_ARGS[@]}" ;;
  db-status) cmd_db_status ;;
  db-rollback) cmd_db_rollback ;;
  uninstall) cmd_uninstall ;;
  *) usage; exit 1 ;;
esac
