#!/bin/sh
GW=/opt/vm2api/image-bin/kin-gateway

if [ "$#" = 3 ] && [ "$1" = -e ]; then
  case "$3" in
    https://raw.githubusercontent.com/*/deploy/install.sh)
      exec "$GW" fetch-installer "$3" ;;
  esac
fi

if [ "${1:-}" = --input-type=module ] && [ "${2:-}" = -e ]; then
  case "${4:-}" in
    snapshot|verify)
      shift 3
      exec "$GW" upgrade-probe "$@" ;;
  esac
fi

if [ "${1:-}" = --no-warnings ] && [ "${2:-}" = --input-type=module ] && [ "${3:-}" = - ] &&
  [ "${BG_MIGRATION_GUARD_CLI:-}" = 1 ]; then
  shift 3
  exec "$GW" migration-guard "$@"
fi

case "${1:-}" in
  /opt/vm2api/scripts/fetch-payload.mjs|/opt/vm2api/legacy/scripts/fetch-payload.mjs)
    shift
    dest= manifest= check= pinned= crag=
    while [ "$#" -gt 0 ]; do
      case "$1" in
        --dest) dest="${2:-}"; shift ;;
        --manifest) manifest="${2:-}"; shift ;;
        --check) check=--check ;;
        --if-pinned) pinned=--if-pinned ;;
        --crag-debian13) crag=1 ;;
        *) crag=; break ;;
      esac
      [ "$#" = 0 ] || shift
    done
    if [ -n "$crag" ] && [ -n "$dest" ] && [ -n "$manifest" ]; then
      exec "$GW" crag-os-sync "--dest=$dest" "--manifest=$manifest" $check $pinned
    fi
    ;;
  /opt/vm2api/scripts/update-crag.mjs|/opt/vm2api/legacy/scripts/update-crag.mjs)
    shift
    exec "$GW" update-crag "$@" ;;
  /opt/vm2api/scripts/fleet-services.mjs|/opt/vm2api/legacy/scripts/fleet-services.mjs)
    shift
    exec "$GW" fleet-services "$@" ;;
  /opt/vm2api/scripts/vm-maintain.mjs|/opt/vm2api/legacy/scripts/vm-maintain.mjs)
    shift
    exec "$GW" vm-maintain "$@" ;;
esac

echo "vm2api: 这个镜像不含 Node.js，不支持这个 node 调用。" >&2
case "${1:-}" in
  *server.mjs)
    echo "vm2api: Node 控制面已移除：删掉 .env 里要求走 Node 的设置后重建容器；要退回旧版就把镜像标签改回 v2.0.253。" >&2
    exit 78 ;;
  *install-gemini-payload.mjs)
    echo "vm2api: 请改用新版 deploy/install.sh 执行 prepare-gemini。" >&2 ;;
  *)
    echo "vm2api: 运维命令在 /opt/vm2api/image-bin/kin-gateway 里（update-crag、fleet-services、vm-maintain、crag-os-sync、migration-guard）。" >&2 ;;
esac
exit 64
