#!/bin/sh
set -eu

ROOT=$1
PROJECT=$2
CONTAINER=$3
PREVIOUS_ID=$4
TAG=$5
ARCH=$6
shift 6
cd "$ROOT"

COMPOSE_FILE_LIST=''
for file do
  if [ -n "$COMPOSE_FILE_LIST" ]; then COMPOSE_FILE_LIST="$COMPOSE_FILE_LIST:"; fi
  COMPOSE_FILE_LIST="$COMPOSE_FILE_LIST$file"
done

DATA_DIR="data"
case ":$COMPOSE_FILE_LIST:" in
  *":$ROOT/docker-compose.arm64.yml:"*|*":docker-compose.arm64.yml:"*)
    DATA_DIR=".local/arm64/data"
    ;;
esac

semver_ge() {
  a="${1#v}"
  b="${2#v}"
  a="${a%%-*}"
  b="${b%%-*}"
  a1=$(printf '%s' "$a" | awk -F. '{print ($1+0)}')
  a2=$(printf '%s' "$a" | awk -F. '{print ($2+0)}')
  a3=$(printf '%s' "$a" | awk -F. '{print ($3+0)}')
  b1=$(printf '%s' "$b" | awk -F. '{print ($1+0)}')
  b2=$(printf '%s' "$b" | awk -F. '{print ($2+0)}')
  b3=$(printf '%s' "$b" | awk -F. '{print ($3+0)}')
  [ "$a1" -gt "$b1" ] && return 0
  [ "$a1" -lt "$b1" ] && return 1
  [ "$a2" -gt "$b2" ] && return 0
  [ "$a2" -lt "$b2" ] && return 1
  [ "$a3" -ge "$b3" ]
}

env_has_pg_config() {
  [ -f .env ] || return 1
  if grep -qE '^VM2API_DB_DRIVER=postgres([[:space:]]|$)' .env 2>/dev/null; then
    return 0
  fi
  if grep -qE '^(DATABASE_URL|VM2API_DATABASE_URL)=.+' .env 2>/dev/null; then
    return 0
  fi
  return 1
}

PG_ONLY_MIN_VERSION="${VM2API_PG_ONLY_MIN_VERSION:-2.0.0}"
SQLITE_LAST_TAG="${VM2API_SQLITE_LAST_TAG:-v1.5.160}"
if [ -f "$DATA_DIR/kin.db" ] && ! env_has_pg_config && semver_ge "$TAG" "$PG_ONLY_MIN_VERSION"; then
  echo "Refusing in-panel upgrade to $TAG on unmigrated SQLite ($DATA_DIR/kin.db)." >&2
  echo "Target $TAG requires PostgreSQL 18 + Redis 8. Run on the host instead:" >&2
  echo "  Migrate to PG18 + Redis 8, step 1: curl -sSL https://raw.githubusercontent.com/dofastted/vm2api/main/deploy/install.sh | sudo bash -s -- upgrade --migrate-pg --version v2.0.251" >&2
  echo "  step 2: curl -sSL https://raw.githubusercontent.com/dofastted/vm2api/main/deploy/install.sh | sudo bash -s -- upgrade" >&2
  echo "  Keep SQLite ($SQLITE_LAST_TAG): curl -sSL https://raw.githubusercontent.com/dofastted/vm2api/main/deploy/install.sh | sudo bash -s -- upgrade --keep-sqlite" >&2
  exit 78
fi

compose() {
  COMPOSE_FILE="$COMPOSE_FILE_LIST" env -u DOCKER_DEFAULT_PLATFORM docker compose \
    --project-directory "$ROOT" --project-name "$PROJECT" "$@"
}

GATEWAY_CLI=/opt/vm2api/image-bin/kin-gateway
has_ops_cli() {
  docker exec "$CONTAINER" sh -c "test -x $GATEWAY_CLI && LC_ALL=C grep -qaF KIN_UPDATE_CRAG_CORE_WAIT_MS $GATEWAY_CLI" >/dev/null 2>&1
}

NODE_PREFLIGHT='[ ! -f /opt/vm2api/image-bin/node-free ] || exec /opt/vm2api/image-bin/kin-gateway node-preflight'
node_preflight() {
  rc=0
  compose run --rm --no-deps -T --entrypoint sh vm2api -c "$NODE_PREFLIGHT" </dev/null || rc=$?
  [ "$rc" != 78 ] || exit 78
  [ "$rc" = 0 ] || echo "Could not check the target image for old Node settings (exit $rc); continuing" >&2
}

ops_script() {
  for script in "/opt/vm2api/legacy/scripts/$1.mjs" "/opt/vm2api/scripts/$1.mjs"; do
    if docker exec "$CONTAINER" test -f "$script" >/dev/null 2>&1; then
      echo "$script"
      return 0
    fi
  done
  return 1
}

ops_command() {
  if [ "$OPS_CLI" = yes ]; then
    echo "$GATEWAY_CLI $1"
  else
    script=$(ops_script "$1") || return 1
    echo "node $script"
  fi
}

probe() {
  if has_ops_cli; then
    docker exec "$CONTAINER" "$GATEWAY_CLI" upgrade-probe "$@"
  else
    node_probe "$@"
  fi
}

node_probe() {
  docker exec "$CONTAINER" node --input-type=module -e '
    const [mode, target, baseline = "[]"] = process.argv.slice(1)
    const port = process.env.PORT || "8787"
    const base = `http://127.0.0.1:${port}`
    const key = process.env.KIN_API_KEY || process.env.VM2API_API_KEY || ""
    const refill = Number(process.env.KIN_RATE_REFILL || 1)
    const interval = Number.isFinite(refill) && refill > 0 ? Math.min(30000, Math.ceil(1000 / refill)) : 1000
    const sleep = (ms) => new Promise((resolve) => setTimeout(resolve, ms))
    let nextRequestAt = 0

    async function json(path) {
      for (let attempt = 0; ; attempt++) {
        await sleep(Math.max(0, nextRequestAt - Date.now()))
        nextRequestAt = Date.now() + interval
        const res = await fetch(`${base}${path}`, {
          headers: { Authorization: `Bearer ${key}` },
          signal: AbortSignal.timeout(12000),
        })
        if (res.ok) {
          const body = await res.json()
          return body.data || body
        }
        const retryAfter = res.headers.get("retry-after")
        await res.body?.cancel()
        if (res.status !== 429 || attempt >= 3) throw new Error(`${path}: HTTP ${res.status}`)

        const retryMs = retryAfter === null ? 0 : /^\d+$/.test(retryAfter)
          ? Number(retryAfter) * 1000
          : Date.parse(retryAfter) - Date.now()
        const delay = Math.max(interval, 2000 * 2 ** attempt, Number.isFinite(retryMs) ? retryMs : 0)
        if (delay > 30000) throw new Error(`${path}: HTTP 429; Retry-After exceeds the 30s probe retry limit`)
        console.error(`${path}: HTTP 429; retrying in ${delay}ms`)
        nextRequestAt = Date.now() + delay
      }
    }
    function kernelHealthy(detail) {
      const kernel = detail.kernel
      const health = kernel?.codex_health || kernel?.rust_health || kernel?.go_health
      return health?.status === 200 && health.process_up !== false && health.healthy !== false
    }
    try {
      if (mode === "snapshot") {
        const list = await json("/api/panel/vms")
        const vms = Array.isArray(list) ? list : list.items
        if (!Array.isArray(vms)) throw new Error("Invalid slot list")
        const healthy = []
        for (const vm of vms.filter(vm => vm.status === "running")) {
          if (kernelHealthy(await json(`/api/panel/vms/${encodeURIComponent(vm.id)}`))) {
            healthy.push(vm.id)
          }
        }
        console.log(JSON.stringify(healthy))
      } else {
        const health = await fetch(`${base}/health`, { signal: AbortSignal.timeout(4000) })
        if (!health.ok) throw new Error(`Backend health: HTTP ${health.status}`)
        const version = await json("/api/panel/version")
        if (version.current_tag !== target) throw new Error(`Backend still at ${version.current_tag}`)
        for (const id of JSON.parse(baseline)) {
          if (!kernelHealthy(await json(`/api/panel/vms/${encodeURIComponent(id)}`))) {
            throw new Error(`Previously healthy slot ${id} failed kernel verification`)
          }
        }
      }
    } catch (error) {
      console.error(error.message)
      process.exit(1)
    }
  ' "$@"
}

source_staged_checkout_safe() (
  staged=$(mktemp) || return 1
  trap 'rm -f "$staged"' EXIT
  git diff --cached --name-only --no-renames -z "$1" -- > "$staged" || return 1
  [ ! -s "$staged" ] || xargs -0 git --literal-pathspecs diff --quiet "$1" "$2" -- < "$staged"
)

source_environment_checkout_safe() (
  dir=$(pwd -P); base=$dir; rest=.env; hops=0
  while [ -n "$rest" ]; do
    part=${rest%%/*}
    if [ "$part" = "$rest" ]; then rest=''; else rest=${rest#*/}; fi
    case "$part" in
      ''|.) continue ;;
      ..) [ "$dir" != "$base" ] || return 1; dir=${dir%/*}; continue ;;
    esac
    entry="$dir/$part"
    if [ -L "$entry" ]; then
      git --literal-pathspecs diff --quiet "$1" "$2" -- "$entry" || return 1
      hops=$((hops+1)); [ "$hops" -le 40 ] || return 1
      link=$(readlink -- "$entry" && printf '.') || return 1
      link=${link%?}
      link=${link%?}
      case "$link" in
        "$base"/*) dir=$base; link=${link#"$base"/} ;;
        "$base") dir=$base; link=. ;;
        /*) return 1 ;;
      esac
      rest="$link${rest:+/$rest}"
    elif [ -n "$rest" ]; then
      target=$(git --literal-pathspecs ls-tree "$2" -- "$entry") || return 1
      case "$target" in ''|'040000 '*) ;; *) return 1 ;; esac
      dir=$entry
    else
      git --literal-pathspecs diff --quiet "$1" "$2" -- "$entry" || return 1
    fi
  done
)

OPERATOR_CONFIG_FILES='config/routing.json config/intercept-rules.json config/distill-rules.json src/config/routing.json src/config/intercept-rules.json src/config/distill-rules.json'

operator_config_set_aside() {
  for f in $OPERATOR_CONFIG_FILES; do
    [ -f "$f" ] && ! git diff --quiet -- "$f" && git diff --cached --quiet -- "$f" &&
      ! git diff --quiet "$1" "$2" -- "$f" || continue
    mkdir -p "$SOURCE_SNAPSHOT/operator-config/${f%/*}" &&
      cp -p "$f" "$SOURCE_SNAPSHOT/operator-config/$f" &&
      git checkout -- "$f" || return 1
  done
}

operator_config_put_back() {
  for f in $OPERATOR_CONFIG_FILES; do
    [ -f "$SOURCE_SNAPSHOT/operator-config/$f" ] || continue
    dest="$f"
    case "$f" in
      src/config/*)
        migrated="config/${f#src/config/}"
        if [ ! -f "$f" ] && [ -f "$migrated" ]; then dest="$migrated"; fi
        ;;
    esac
    cp -p "$SOURCE_SNAPSHOT/operator-config/$f" "$dest" || return 1
    echo "Kept the operator-modified $dest; the release also changed it." >&2
  done
}

operator_config_reset_to_index() {
  for f in $OPERATOR_CONFIG_FILES; do
    [ -f "$SOURCE_SNAPSHOT/operator-config/$f" ] || continue
    dest="$f"
    case "$f" in
      src/config/*)
        migrated="config/${f#src/config/}"
        if [ ! -f "$f" ] && [ -f "$migrated" ]; then dest="$migrated"; fi
        ;;
    esac
    git checkout -- "$dest" || return 1
  done
}

maintenance() {
  docker exec "$CONTAINER" "$GATEWAY_CLI" upgrade-probe "$@"
}

resume_verified_target() {
  rc=0
  maintenance resume "$PREVIOUS_ID" || rc=$?
  case "$rc" in
    0) return 0 ;;
    64)
      help=$(maintenance --help) || return 1
      case "$help" in
        *'upgrade-probe resume'*) return 1 ;;
        *'upgrade-probe verify'*) ;;
        *) return 1 ;;
      esac ;;
    126|127) docker exec "$CONTAINER" test ! -x "$GATEWAY_CLI" || return 1 ;;
    *) return 1 ;;
  esac
  docker exec "$CONTAINER" python3 -c '
import json, os, pathlib, sys
path = pathlib.Path(os.environ.get("KIN_DATA_DIR") or "/opt/vm2api/data") / "panel-upgrade.json"
try:
    if json.loads(path.read_bytes()).get("owner") != sys.argv[1]:
        sys.exit("Maintenance record belongs to another operation")
    path.unlink()
except (OSError, ValueError, AttributeError):
    sys.exit("Cannot clear legacy upgrade maintenance record")
' "$PREVIOUS_ID"
}

restore_backend() {
  COMPOSE_FILE_LIST=$ORIGINAL_FILES
  rollback_image="vm2api-rollback:${OLD_IMAGE#sha256:}"
  docker image tag "$OLD_IMAGE" "$rollback_image" || return 1
  export VM2API_IMAGE=vm2api-rollback VM2API_IMAGE_TAG="${OLD_IMAGE#sha256:}" VM2API_ARM64_IMAGE="$rollback_image"
  compose up -d --no-deps --no-build --pull never --force-recreate -t "$STOP_GRACE_SECONDS" vm2api || return 1
  [ "$(docker inspect --format '{{.Image}}' "$CONTAINER")" = "$OLD_IMAGE" ] || return 1
  attempt=0
  while [ "$attempt" -lt 45 ]; do
    if probe verify "$OLD_TAG" "$BASELINE"; then
      maintenance resume "$PREVIOUS_ID" || return 1
      echo "Rolled back and verified $OLD_TAG" >&2
      return 0
    fi
    attempt=$((attempt + 1))
    sleep 2
  done
  return 1
}

finish_upgrade() {
  status=$?
  trap - EXIT HUP INT TERM
  if [ "$status" -eq 0 ] || [ "$VERIFIED" = yes ]; then
    rm -rf "$SOURCE_SNAPSHOT"
    exit "$status"
  fi
  restored=yes
  if [ "$SOURCE_SWITCHED" = yes ]; then
    if [ "$(git rev-parse HEAD)" != "$SOURCE_TARGET" ] ||
       ! source_staged_checkout_safe "$SOURCE_TARGET" "$SOURCE_HEAD" ||
       ! source_environment_checkout_safe "$SOURCE_TARGET" "$SOURCE_HEAD"; then
      restored=no
    else
      operator_config_reset_to_index || restored=no
      if [ "$restored" = no ]; then :
      elif [ -n "$SOURCE_BRANCH" ]; then
        [ "$(git rev-parse "refs/heads/$SOURCE_BRANCH")" = "$SOURCE_HEAD" ] &&
          git checkout --no-overwrite-ignore "$SOURCE_BRANCH" || restored=no
      else
        git checkout --no-overwrite-ignore --detach "$SOURCE_HEAD" || restored=no
      fi
    fi
    if [ "$restored" = yes ]; then
      operator_config_put_back || restored=no
    fi
  elif [ "$SOURCE_SWITCHED" = no ]; then
    operator_config_put_back || restored=no
  fi
  if [ "$restored" = yes ] && [ "$SOURCE_SWITCHED" != no ]; then
    if [ -f "$SOURCE_SNAPSHOT/env" ]; then cp -p "$SOURCE_SNAPSHOT/env" .env || restored=no
    else rm -f .env || restored=no; fi
  fi
  if [ "$restored" = no ]; then
    echo "Could not safely restore source; preserved snapshot: $SOURCE_SNAPSHOT" >&2
  elif [ "$SOURCE_SWITCHED" = yes ]; then
    echo 'Restored the previous source checkout and .env.' >&2
  fi
  if [ "$RECREATE_ATTEMPTED" = yes ]; then
    if [ "$restored" != yes ] || ! restore_backend; then
      echo 'Rollback could not be verified. Maintenance not released; check the control plane immediately.' >&2
    fi
  elif [ "$DRAIN_ATTEMPTED" = yes ]; then
    maintenance resume "$PREVIOUS_ID" || echo 'No matching drain could be released; check maintenance status.' >&2
  fi
  [ "$restored" != yes ] || rm -rf "$SOURCE_SNAPSHOT"
  exit "$status"
}

sleep 2
BASELINE=$(probe snapshot "$TAG")
echo "Recording healthy slot kernels before upgrade: $BASELINE"
ORIGINAL_FILES=$COMPOSE_FILE_LIST
OLD_IMAGE=$(docker inspect --format '{{.Image}}' "$PREVIOUS_ID")
printf '%s\n' "$OLD_IMAGE" | grep -Eq '^sha256:[a-f0-9]{64}$' || exit 1
RECREATE_ATTEMPTED=no
DRAIN_ATTEMPTED=no
VERIFIED=no
SOURCE_SWITCHED=image
SOURCE_SNAPSHOT=$(mktemp -d)
if [ -e .env ] || [ -L .env ]; then
  if ! [ -f .env ] || ! cp -pL .env "$SOURCE_SNAPSHOT/env"; then
    rm -rf "$SOURCE_SNAPSHOT"
    exit 1
  fi
fi
trap finish_upgrade EXIT
trap 'exit 1' HUP INT TERM
if [ -e .git ]; then
  SOURCE_SWITCHED=no
  if [ "$ARCH" = arm64 ]; then
    case ":$COMPOSE_FILE_LIST:" in
      *":$ROOT/docker-compose.arm64.yml:"*) ;;
      *) echo 'ARM64 source install lacks docker-compose.arm64.yml' >&2; exit 1 ;;
    esac
  fi
  export GIT_TERMINAL_PROMPT=0
  command -v git >/dev/null || apk add --no-cache git >/dev/null
  git config --global --add safe.directory "$ROOT"
  SOURCE_HEAD=$(git rev-parse --verify HEAD)
  SOURCE_BRANCH=$(git symbolic-ref -q --short HEAD || true)
  SOURCE_REMOTE=$(git remote get-url origin 2>/dev/null || true)
  [ -n "$SOURCE_REMOTE" ] || SOURCE_REMOTE=https://github.com/dofastted/vm2api.git
  git fetch --no-tags "$SOURCE_REMOTE" "refs/tags/$TAG"
  SOURCE_TARGET=$(git rev-parse --verify 'FETCH_HEAD^{commit}')
  if ! git diff --quiet -- config/claude-code-spec.json config/agy-acp-spec.json src/config/claude-code-spec.json src/config/agy-acp-spec.json ||
     ! git diff --cached --quiet -- config/claude-code-spec.json config/agy-acp-spec.json src/config/claude-code-spec.json src/config/agy-acp-spec.json; then
    echo 'Release protocol specs have local changes; reconcile them before upgrading.' >&2
    exit 1
  fi
  source_staged_checkout_safe "$SOURCE_HEAD" "$SOURCE_TARGET" || { echo 'The target changes staged paths; reconcile the index before upgrading.' >&2; exit 1; }
  source_environment_checkout_safe "$SOURCE_HEAD" "$SOURCE_TARGET" || { echo 'The target changes the active .env or its links.' >&2; exit 1; }
  operator_config_set_aside "$SOURCE_HEAD" "$SOURCE_TARGET" || exit 1
  git checkout --no-overwrite-ignore --detach "$SOURCE_TARGET"
  SOURCE_SWITCHED=yes
  operator_config_put_back || exit 1
  if [ "$ARCH" = amd64 ]; then
    case ":$COMPOSE_FILE_LIST:" in
      *":$ROOT/docker-compose.build.yml:"*) ;;
      *) COMPOSE_FILE_LIST="$COMPOSE_FILE_LIST:$ROOT/docker-compose.build.yml" ;;
    esac
  fi
  (
    ignore=Dockerfile.dockerignore
    [ "$ARCH" != arm64 ] || ignore=deploy/Dockerfile.arm64-control.dockerignore
    if [ -f "${ignore%.dockerignore}" ] && [ -f .dockerignore ] && grep -Fqx '*.md' .dockerignore &&
       ! grep -Fqx '!CHANGELOG.md' .dockerignore && [ ! -e "$ignore" ] && [ ! -L "$ignore" ]; then
      (set -C; : > "$ignore") || exit 1
      trap 'rm -f -- "$ignore"' EXIT
      cat .dockerignore > "$ignore"
      printf '\n!CHANGELOG.md\n' >> "$ignore"
    fi
    compose build vm2api
  )
  node_preflight
else
  IMAGE_TAG=$TAG
  [ "$ARCH" != arm64 ] || IMAGE_TAG=$TAG-arm64
  export VM2API_IMAGE_TAG="$IMAGE_TAG"
  compose pull vm2api
  node_preflight
  CONFIG=$(compose config --format json vm2api)
  HAS_CRAG_BIND=$(printf '%s' "$CONFIG" | docker exec -i "$CONTAINER" python3 -c '
import json, sys
try:
    volumes = json.load(sys.stdin)["services"]["vm2api"].get("volumes") or []
    print("yes" if any(v.get("target") == "/run/crag-host-machine-id" for v in volumes) else "no")
except Exception:
    sys.exit("Could not inspect the vm2api Compose mounts")
')
  unset CONFIG
  if [ "$HAS_CRAG_BIND" = no ]; then
    CRAG_BIND_FILE=$(mktemp "$ROOT/.vm2api-crag-host-machine-id.XXXXXX")
    cat > "$CRAG_BIND_FILE" <<'EOF'
services:
  vm2api:
    volumes:
      - type: bind
        source: "${VM2API_CRAG_HOST_ID_FILE:-/etc/machine-id}"
        target: /run/crag-host-machine-id
        read_only: true
        bind:
          create_host_path: false
EOF
    chmod 0644 "$CRAG_BIND_FILE"
    COMPOSE_FILE_LIST="$COMPOSE_FILE_LIST:$CRAG_BIND_FILE"
  fi
  touch .env
  if grep -q '^VM2API_IMAGE_TAG=' .env; then
    sed -i.bak "s|^VM2API_IMAGE_TAG=.*|VM2API_IMAGE_TAG=$IMAGE_TAG|" .env
    rm -f .env.bak
  else
    printf '\nVM2API_IMAGE_TAG=%s\n' "$IMAGE_TAG" >> .env
  fi
fi

# do not let docker-compose.yml's default DATABASE_HOST flip an unmigrated kin.db onto PostgreSQL.
if [ -f "$DATA_DIR/kin.db" ]; then
  touch .env
  if ! grep -qE '^(VM2API_DB_DRIVER|DATABASE_URL|VM2API_DATABASE_URL)=' .env; then
    printf '\nVM2API_DB_DRIVER=sqlite\n' >> .env
  fi
fi

resolve_stop_grace_seconds() {
  raw="${VM2API_STOP_GRACE_SECONDS:-${VM2API_STOP_GRACE_PERIOD:-}}"
  if [ -z "$raw" ] && [ -f .env ]; then
    raw=$(awk -F= '/^[[:space:]]*(VM2API_STOP_GRACE_SECONDS|VM2API_STOP_GRACE_PERIOD)[[:space:]]*=/ {
      val=substr($0, index($0, "=") + 1)
      sub(/^[[:space:]]+/, "", val)
      sub(/[[:space:]]*(#.*)?$/, "", val)
      gsub(/^["'\'']|["'\'']$/, "", val)
      last=val
    } END { if (last != "") print last }' .env 2>/dev/null || true)
  fi
  raw="${raw%s}"
  case "$raw" in
    ''|*[!0-9]*) printf '45\n' ;;
    *)
      if [ "$raw" -gt 0 ]; then
        printf '%s\n' "$raw"
      else
        printf '45\n'
      fi
      ;;
  esac
}

STOP_GRACE_SECONDS=$(resolve_stop_grace_seconds)
DRAIN_ATTEMPTED=yes
OLD_TAG=$(maintenance drain "$PREVIOUS_ID" "$TAG" "$BASELINE")
printf '%s\n' "$OLD_TAG" | grep -Eq '^v[0-9]+\.[0-9]+\.[0-9]+$' || exit 1
RECREATE_ATTEMPTED=yes
compose up -d --no-deps --force-recreate -t "$STOP_GRACE_SECONDS" vm2api
CURRENT_ID=$(docker inspect --format '{{.Id}}' "$CONTAINER")
if [ "$CURRENT_ID" = "$PREVIOUS_ID" ]; then
  echo 'Compose did not replace the running control plane' >&2
  exit 1
fi

attempt=0
while [ "$attempt" -lt 45 ]; do
  if probe verify "$TAG" "$BASELINE"; then
    VERIFIED=yes
    resume_verified_target || exit 75
    [ -e .git ] || printf '%s\n' "${TAG#v}" > VERSION
    if [ ! -e .git ]; then
      INSTALLER_URL="https://raw.githubusercontent.com/${VM2API_GITHUB_REPO:-dofastted/vm2api}/$TAG/deploy/install.sh"
      INSTALLER_NEW=""
      if mkdir -p deploy && INSTALLER_NEW=$(mktemp "deploy/.install.sh.XXXXXX") && docker exec "$CONTAINER" python3 -c '
import sys, urllib.request
try:
    body = urllib.request.urlopen(sys.argv[1], timeout=60).read()
    if not body.startswith(b"#!/usr/bin/env bash"):
        raise ValueError("not an installer script")
    sys.stdout.buffer.write(body)
except Exception as error:
    sys.exit(str(error))
' "$INSTALLER_URL" > "$INSTALLER_NEW" && chmod 755 "$INSTALLER_NEW" && mv -f "$INSTALLER_NEW" deploy/install.sh; then
        echo "Refreshed deploy/install.sh to $TAG"
      else
        [ -z "$INSTALLER_NEW" ] || rm -f "$INSTALLER_NEW"
        echo "WARNING: could not refresh deploy/install.sh to $TAG; download $INSTALLER_URL before running prepare-gemini" >&2
      fi
    fi
    OPS_CLI=no
    ! has_ops_cli || OPS_CLI=yes
    crag_os_sync() {
      if [ "$OPS_CLI" = yes ]; then
        docker exec "$CONTAINER" "$GATEWAY_CLI" crag-os-sync --dest=/opt/vm2api --manifest=/opt/vm2api/deploy/payload.json --if-pinned "$@"
      else
        docker exec "$CONTAINER" node /opt/vm2api/scripts/fetch-payload.mjs --dest /opt/vm2api --manifest /opt/vm2api/deploy/payload.json --crag-debian13 --if-pinned "$@"
      fi
    }
    if [ "$ARCH" = amd64 ] && { [ "$OPS_CLI" = yes ] || docker exec "$CONTAINER" test -f /opt/vm2api/scripts/fetch-payload.mjs >/dev/null 2>&1; }; then
      if ! crag_os_sync --check >/dev/null 2>&1; then
        echo "Syncing crag-debian13 OS assets..."
        if ! crag_os_sync; then
          echo "WARNING: crag-debian13 OS asset sync reported an error; retry with install.sh crag-os-sync" >&2
        fi
      fi
    fi
    if ! UPDATE_CRAG=$(ops_command update-crag); then
      echo "CRAG upgrade helper is not present in the control plane; skipping CRAG/Claude Code sync" >&2
    elif [ "$ARCH" = amd64 ]; then
      echo "Syncing CRAG kernel and native Claude Code across slots..."
      if ! docker exec "$CONTAINER" $UPDATE_CRAG /opt/vm2api; then
        echo "WARNING: CRAG/Claude Code slot sync reported an error; inspect per-slot state and retry via panel or install.sh crag-update" >&2
      fi
    fi
    if ! FLEET_SERVICES=$(ops_command fleet-services); then
      echo "Slot refresh helper is not present in the control plane; retry after the next image update" >&2
    elif ! docker exec "$CONTAINER" $FLEET_SERVICES; then
      echo "Slot payload/service refresh failed; inspect the per-slot report" >&2
      exit 1
    fi
    if ! VM_MAINTAIN=$(ops_command vm-maintain); then
      echo "VM maintenance helper is not present in the control plane; retry after the next image update" >&2
    elif ! docker exec "$CONTAINER" $VM_MAINTAIN /opt/vm2api --apply --components=inventory,config,disk,runtime,circuit; then
      echo "VM maintenance/disk remediation failed; inspect the per-VM report" >&2
      exit 1
    fi
    echo "Control plane restarted and verified at $TAG"
    echo "Previously healthy slot kernels verified: $BASELINE"
    exit 0
  fi
  attempt=$((attempt + 1))
  sleep 2
done
echo "Control plane or previously healthy slot kernels did not become healthy at $TAG" >&2
exit 1
