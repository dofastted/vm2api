#!/usr/bin/env bash
# vm2api 蓝绿部署：新请求不挂起，旧实例在后台跑完长流。说明见 docs/BLUEGREEN.md。
#
#   bg-deploy.sh --bootstrap   一次性：把单容器部署换成 blue + haproxy（这一次会短暂中断）
#   bg-deploy.sh               把 compose/.env 当前描述的版本部署到空闲颜色并切流量
#   bg-deploy.sh --wait        同上，但前台等旧实例排空结束
#   bg-deploy.sh --status      看颜色、角色、haproxy 状态
#   bg-deploy.sh --restart     普通重启当前颜色（带非只加型新迁移的版本用；haproxy 挂住请求，会中断一次）
#   bg-deploy.sh --cutover <old> <new>   新实例已激活但切 haproxy 失败时，修好 haproxy 后从第 4 步续做
#
# 顺序（见 src/lib/core/handover.mjs）：
#   1 新颜色以 standby 启动（不拿锁、不跑后台任务、不改共享文件），预热完报 standby-warm
#   2 旧实例 SIGUSR1：停后台任务、释放数据目录锁，监听不关
#   3 新实例 SIGUSR2：拿锁、激活；重叠期内推迟重建出口/gate、重启内核、备份
#   4 haproxy：新 ready、旧 drain（不断已有连接）
#   5 旧实例 SIGTERM：最长排空 BG_DRAIN_MS（默认 60 分钟），不阻塞新请求
#   6 旧实例退出后给新实例 SIGHUP：同步共享二进制、补做推迟的维护
#
# 配置（环境变量，或写进 <状态目录>/bg.env）：
#   （环境变量优先于 bg.env）
#   BG_PROJECT_DIR      安装目录（默认本脚本上两级）
#   BG_STATE_DIR        状态目录（默认 $BG_PROJECT_DIR/bluegreen：active、container、draining、deploy.log）
#   BG_HOST             探活和 haproxy 后端用的地址（默认 127.0.0.1）
#   BG_BLUE_PORT / BG_GREEN_PORT   两个颜色的监听端口（默认 8788 / 8789）
#   BG_HAPROXY_SOCK     haproxy admin socket（默认 /run/haproxy/admin.sock）
#   BG_HAPROXY_BACKEND  haproxy backend 名（默认 app，里面要有 server blue / server green）
#   BG_HAPROXY_STATE    server-state-file 路径（默认 /var/lib/haproxy/server-state）
#   BG_HAPROXY_CFG      haproxy 配置文件（默认 /etc/haproxy/haproxy.cfg；--bootstrap 先校验它）
#   BG_HAPROXY_RELOAD   --bootstrap 启动/重载 haproxy 的命令（默认 systemctl reload-or-restart haproxy）
#   BG_COMPOSE_FILES    基础 compose 文件，空格分隔（默认 docker-compose.yml [+ docker-compose.override.yml]）
#   BG_SERVICE          compose 服务名（默认 vm2api）
#   BG_NAME             容器/项目名前缀（默认 vm2api → vm2api-blue / vm2api-green）
#   BG_DRAIN_MS         旧实例最长排空毫秒（默认 3600000）
#   BG_RESTART_GRACE    --restart 和部署失败后重启旧实例时，等旧容器退出的总秒数，超时强杀（默认 100）。先发一次停止信号等请求跑完，
#                       最后 20 秒发第二次，让网关结束剩余请求并结算。不认第二次信号的旧版网关没有这层保护：
#                       首次从旧版 --restart 时，到时没跑完的请求仍会被强杀。小于 12 秒不够结算，会打警告
#   BG_ADDITIVE_MIGRATIONS   1（默认）= PostgreSQL 上只加不改的新迁移照常蓝绿；0 = 有新迁移就要求 --restart
#   BG_MIGRATION_INDEX_MAX_ROWS   新迁移给已有表建索引时允许的最大行数（默认 100000）
# 站点自己的额外挂载/环境（补丁、调试开关）放 <状态目录>/override.yml，存在就叠在最后。
set -euo pipefail

BG_PROJECT_DIR=${BG_PROJECT_DIR:-$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)}
BG_STATE_DIR=${BG_STATE_DIR:-$BG_PROJECT_DIR/bluegreen}
# 后面会 cd，相对路径到时就找不到了
SELF=${BASH_SOURCE[0]:-$0}
SELF=$(cd "$(dirname "$SELF")" && pwd)/$(basename "$SELF")
# 输出接的管道断了也接着做完：写失败由 log 和 relay 处理
[[ ${1:-} == --status ]] || trap '' PIPE
# bg.env 只补环境里没给的：命令行临时 BG_X=... 优先
if [[ -f $BG_STATE_DIR/bg.env ]]; then
  bg_env_given=$(declare -p $(compgen -v BG_) 2>/dev/null || true)
  # shellcheck disable=SC1091
  . "$BG_STATE_DIR/bg.env"
  eval "$bg_env_given"
fi
BG_HOST=${BG_HOST:-127.0.0.1}
BG_BLUE_PORT=${BG_BLUE_PORT:-8788}
BG_GREEN_PORT=${BG_GREEN_PORT:-8789}
BG_HAPROXY_SOCK=${BG_HAPROXY_SOCK:-/run/haproxy/admin.sock}
BG_HAPROXY_BACKEND=${BG_HAPROXY_BACKEND:-app}
BG_HAPROXY_STATE=${BG_HAPROXY_STATE:-/var/lib/haproxy/server-state}
BG_HAPROXY_CFG=${BG_HAPROXY_CFG:-/etc/haproxy/haproxy.cfg}
BG_HAPROXY_RELOAD=${BG_HAPROXY_RELOAD:-systemctl reload-or-restart haproxy}
BG_SERVICE=${BG_SERVICE:-vm2api}
BG_NAME=${BG_NAME:-vm2api}
BG_DRAIN_MS=${BG_DRAIN_MS:-3600000}
BG_RESTART_GRACE=${BG_RESTART_GRACE:-100}
BG_ADDITIVE_MIGRATIONS=${BG_ADDITIVE_MIGRATIONS:-1}
BG_MIGRATION_INDEX_MAX_ROWS=${BG_MIGRATION_INDEX_MAX_ROWS:-100000}
KIT_DIR=$BG_PROJECT_DIR/deploy/bluegreen
# 第二次停止信号之后留给网关的秒数，要大于 shutdown.rs 的 FINISH_BUDGET
SETTLE_GRACE=20
# 少于这个秒数网关来不及结算，等于 shutdown.rs 的 FINISH_BUDGET
MIN_SETTLE=12

cd "$BG_PROJECT_DIR"
# 同一个安装目录同时只能有一次改动，replace-db-to-pg.sh --rollback 锁的也是这个目录（不能锁 data/，运行中的控制面锁着它）。
# 锁跟着描述符 9 走：uninterrupted 里的命令继承它，外层没了也占着，进程都结束后自动释放。常驻的进程要用 9>&- 关掉它。
lock_install() {
  local rc=0
  if ! command -v flock >/dev/null; then
    echo "WARNING: flock not found; a second run at the same time will not be refused" >&2 || true
    return 0
  fi
  # 回滚调用 --restart 时已经拿着锁，沿用继承来的描述符；重新打开会被它自己挡住
  # 打开失败也返回 1，换成 2，和 flock 的“已被占用”分开
  [[ ${VM2API_DEPLOY_LOCKED:-} == 1 ]] || { exec 9<.; } 2>/dev/null || rc=2
  unset VM2API_DEPLOY_LOCKED
  [[ $rc != 0 ]] || flock -n 9 || rc=$?
  case $rc in
  0) ;;
  1)
    echo "another deploy, restart, cutover, bootstrap or rollback of $PWD is still running; nothing was changed." >&2
    echo "It goes on after Ctrl-C or a lost connection. To follow it: $SELF --status, $BG_STATE_DIR/deploy.log," >&2
    echo "or for a rollback the newest rollback-* log in data/backups/ (ARM64: .local/arm64/data/backups/)." >&2
    exit 1
    ;;
  *) echo "WARNING: could not lock $PWD; a second run at the same time will not be refused" >&2 || true ;;
  esac
}
# 在读取当前颜色之前拿锁。--status 和后台的 --finish 不拿
case ${1:-} in
"" | --wait | --restart | --cutover | --bootstrap) lock_install ;;
esac
mkdir -p "$BG_STATE_DIR"
if [[ -z ${BG_COMPOSE_FILES:-} ]]; then
  BG_COMPOSE_FILES=docker-compose.yml
  [[ -f docker-compose.override.yml ]] && BG_COMPOSE_FILES+=" docker-compose.override.yml"
fi
compose_args=(-f "$KIT_DIR/compose.bluegreen.yml")
[[ -f $BG_STATE_DIR/override.yml ]] && compose_args+=(-f "$BG_STATE_DIR/override.yml")
LOG=$BG_STATE_DIR/deploy.log

# 先写文件再写终端：输出接了管道时，Ctrl-C 会先结束读的一方。写失败不算错，脚本接着做
log() {
  local line
  line="[bg $(date -u +%FT%TZ)] $*"
  echo "$line" >>"$LOG" || true
  echo "$line" >&2 || true
}
# 做完才返回，Ctrl-C 和断开 SSH 都打断不了。只用 trap '' 不够：docker 命令行自己接管 Ctrl-C，
# 所以放进单独的进程组，终端的信号到不了那里。输出由 relay 转发，终端没了命令也不会因为写不出去而退出。
# 里面是子 shell：改的变量带不出来，exit 只结束它自己，由返回值带出。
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
# 只警告、不退出：replace-db-to-pg.sh --rollback 停了控制面才调用 --restart，在这里退出服务就停着
if [[ ! $BG_RESTART_GRACE =~ ^(0|[1-9][0-9]*)$ ]]; then
  bad_grace="WARNING: BG_RESTART_GRACE=$BG_RESTART_GRACE is not a number of seconds; using 100"
  if [[ ${1:-} == --status ]]; then echo "$bad_grace" >&2; else log "$bad_grace" || true; fi
  BG_RESTART_GRACE=100
fi
# 用 here-string 而非 `echo | socat`：--status 不忽略 SIGPIPE，socat 提前退出时 echo 写断开管道会在 pipefail 下返回 141
hap() { socat - "UNIX-CONNECT:$BG_HAPROXY_SOCK" <<<"$1"; }
hap_set() {
  # socat can exit 0 even when HAProxy rejects the command. Success is silent.
  local reply
  reply=$(hap "set server $BG_HAPROXY_BACKEND/$1 state $2") || return 1
  if [[ $reply =~ [^[:space:]] ]]; then
    log "HAProxy rejected $BG_HAPROXY_BACKEND/$1 state $2: $reply"
    return 1
  fi
}
hap_has_colors() { # admin socket answers and the backend has servers blue and green
  local s
  s=$(hap "show servers state $BG_HAPROXY_BACKEND" 2>/dev/null) || return 1
  grep -q " blue " <<<"$s" && grep -q " green " <<<"$s"
}
hap_save() { hap "show servers state" >"$BG_HAPROXY_STATE"; }
port() { if [[ $1 == blue ]]; then echo "$BG_BLUE_PORT"; else echo "$BG_GREEN_PORT"; fi; }
# 为每个颜色计算安全的内嵌 Node 回环端口（<=65535，不与 BG_BLUE_PORT / BG_GREEN_PORT 或另一颜色冲突）。
# 默认 8788/8789 仍映射为 18788/18789；5 位端口（如 18788/18789）映射到 28788/28789，避免 "1${BG_PORT}" u16 溢出。
node_internal_port() {
  local c=$1 p cand other_p blue_cand="" delta
  p=$(port "$c")
  other_p=$(port "$(other "$c")")
  if [[ $c == green ]]; then
    blue_cand=$(node_internal_port blue)
  fi
  for delta in 10000 -10000 20000 -20000; do
    cand=$((p + delta))
    if ((cand >= 1024 && cand <= 65535 && cand != p && cand != other_p)) && [[ -z $blue_cand || $cand != "$blue_cand" ]]; then
      echo "$cand"
      return 0
    fi
  done
  for ((cand = 18788; cand <= 18988; cand++)); do
    if ((cand != p && cand != other_p)) && [[ -z $blue_cand || $cand != "$blue_cand" ]]; then
      echo "$cand"
      return 0
    fi
  done
  echo "could not allocate valid BG_NODE_INTERNAL_PORT for $c (port=$p)" >&2
  return 1
}
cname() { echo "$BG_NAME${1:+-$1}"; } # 颜色为空是单容器
dc() { # dc <color> <compose args...>
  local c=$1 f files=() nip
  shift
  for f in $BG_COMPOSE_FILES; do files+=(-f "$f"); done
  nip=$(node_internal_port "$c")
  # compose 的进度写不出去就会退出，所以 stderr 经过 relay；stdout 原样交给调用者
  { BG_COLOR=$c BG_PORT=$(port "$c") BG_NODE_INTERNAL_PORT=$nip BG_DRAIN_MS=$BG_DRAIN_MS BG_NAME=$BG_NAME \
    VM2API_CONTAINER_NAME=$(cname "$c") \
    docker compose -p "$(cname "$c")" "${files[@]}" "${compose_args[@]}" "$@" 2>&1 >&3 3>&- | relay >&2; } 3>&1
}
healthz() { curl -fsS -m 3 "http://$BG_HOST:$(port "$1")/healthz" 2>/dev/null; }
# 网关模式下 /healthz 与 /health 由 Rust 立即返回 200，但托管 Node 可能仍在迁移/初始化；
# 额外探 /api/panel/version 非 502/503（即使无 key，Node 就绪后也会返回 401 而非 502），避免 HAProxy 切入半启动实例。
ready_for_traffic() {
  local c=$1 p health_body code
  p=$(port "$c")
  healthz "$c" >/dev/null || return 1
  health_body=$(curl -fsS -m 3 "http://$BG_HOST:$p/health" 2>/dev/null || true)
  case "$health_body" in
    *'"dataplane_mode"'*)
      code=$(curl -sS -m 3 -o /dev/null -w '%{http_code}' "http://$BG_HOST:$p/api/panel/version" 2>/dev/null || echo 000)
      [[ $code != 000 && $code != 502 && $code != 503 ]] || return 1
      ;;
  esac
  return 0
}
role() {
  local out
  out=$(healthz "$1") || return 0
  sed -n 's/.*"role":"\([a-z]*\)".*/\1/p' <<<"$out"
}
alive() { [[ $(docker inspect -f '{{.State.Running}}' "$(cname "$1")" 2>/dev/null) == true ]]; }
log_has() { # log_has <container> <since> <regex>
  # 先读完再匹配：`docker logs | grep -q` 在 pipefail 下，匹配行之后还有大段输出时 grep 提前退出，
  # docker logs 吃 SIGPIPE，整条管道返回 141，会被当成没找到
  local out
  out=$(docker logs --since "$2" "$1" 2>&1) || true
  grep -qE "$3" <<<"$out"
}
wait_log() { # wait_log <container> <since> <regex> <seconds>
  local i
  for ((i = 0; i < $4 * 2; i++)); do
    log_has "$1" "$2" "$3" && return 0
    sleep 0.5
  done
  return 1
}
other() { if [[ $1 == blue ]]; then echo green; else echo blue; fi; }
# 宿主上要 docker exec 控制面的脚本读这个文件找当前容器
point_container() { cname "$1" >"$BG_STATE_DIR/container"; }

# 目标镜像不含 Node 时带 node-free：停旧容器前让它按本部署的环境检查是否还有要求走 Node 的设置。
# 带 Node 的镜像不检查；只有拒绝（78）会中止。
NODE_PREFLIGHT='[ ! -f /opt/vm2api/image-bin/node-free ] || exec /opt/vm2api/image-bin/kin-gateway node-preflight'
node_preflight() { # node_preflight <color>
  local rc=0
  dc "$1" run --rm --no-deps -T --entrypoint sh "$BG_SERVICE" -c "$NODE_PREFLIGHT" </dev/null || rc=$?
  [[ $rc != 78 ]] || exit 78
  [[ $rc == 0 ]] || log "could not check the target image for old Node settings (exit $rc); continuing"
}

# 6 旧实例退出后收尾（部署时在后台以 --finish 重新调用本脚本）
finish() { # finish <old> <new>
  local old=$1 new=$2 switched='exit helper refresh finished'
  docker wait "$(cname "$old")" >/dev/null 2>&1 || true
  dc "$old" down --timeout 5 >/dev/null 2>&1 || true
  hap_set "$old" maint
  hap_save
  docker kill --signal=HUP "$(cname "$new")" >/dev/null
  log "$old exited; $new exclusive pass started"
  # 新实例此时把仍跑旧程序的出口代理逐个换成当前程序，结果记进部署日志。没有这一步的旧镜像不等。
  [[ $(docker exec "$(cname "$new")" sh -c "grep -qaF '$switched' /opt/vm2api/image-bin/kin-gateway && echo yes" 2>/dev/null) == yes ]] || return 0
  # 查整份日志：新容器是本次部署起的，而且旧实例一走它就可能已经换完（handover-peer-gone 早于这里）。
  if wait_log "$(cname "$new")" 1970-01-01T00:00:00 "$switched" 300; then
    log "$(docker logs "$(cname "$new")" 2>&1 | grep -F "$switched" | tail -1)"
  else
    log "exit helper refresh has not reported after 300s; see docker logs $(cname "$new")"
  fi
}

# 4–5 切流量并让旧实例开始排空。haproxy 切不过去时不动旧实例（它还在接流量），留给 --cutover 续做。
cutover() { # cutover <old> <new>
  local old=$1 new=$2 i run
  for ((i = 1; i <= 5; i++)); do
    hap_set "$new" ready && hap_set "$old" drain && break
    log "haproxy switch attempt $i failed"
    ((i == 5)) && {
      log "FAILED: $new is leader but haproxy still sends traffic to $old (draining, still serving)."
      log "fix haproxy ($BG_HAPROXY_SOCK), then run: $0 --cutover $old $new"
      exit 3
    }
    sleep 1
  done
  hap_save || log "could not save haproxy server state to $BG_HAPROXY_STATE"
  echo "$new" >"$BG_STATE_DIR/active"
  point_container "$new"
  rm -f "data/run/bg-active-$old"
  log "traffic on $new (:$(port "$new")); $old draining"
  # 没关掉重启策略就不发信号：它退出后会被重新拉起来
  docker update --restart=no "$(cname "$old")" >/dev/null || cutover_unfinished "its restart policy could not be switched off"
  # 第二次 TERM 表示不再等，会切断正在排空的请求：同一个容器的同一次运行只发一次。
  # 不能看 role=draining：让权之后、第一次 TERM 之前就已经是 draining。
  run=$(docker inspect -f '{{.Id}} {{.State.StartedAt}}' "$(cname "$old")" 2>/dev/null) || run=
  if [[ -n $run && $run == "$(cat "$BG_STATE_DIR/draining" 2>/dev/null)" ]]; then
    log "$old was already told to stop; not signalling it again"
    return 0
  fi
  # 已经自己退出的容器也会让 kill 报错，那就不用再通知
  docker kill --signal=TERM "$(cname "$old")" >/dev/null || [[ $(run_of "$old") == false* ]] ||
    cutover_unfinished "it could not be told to stop"
  echo "$run" >"$BG_STATE_DIR/draining"
}
cutover_unfinished() { # cutover_unfinished <reason>；old、new 是 cutover 的
  log "FAILED: traffic is on $new, but $old may keep running: $1. Check docker, then run: $0 --cutover $old $new"
  exit 3
}

run_of() { docker inspect -f '{{.State.Running}} {{.State.StartedAt}}' "$(cname "$1")" 2>/dev/null; }

# 第一次信号让请求继续跑，等到容器退出或只剩最后 STOP_LAST 秒。第二次信号由随后的 docker stop / docker restart 发：
# 网关马上结算剩余请求再退出，最后才强杀。
# STOPPED_RUN 是停之前那次运行的启动时间，start_again 靠它分清“还没停”和“已经重新启动”。
# 从这里到容器重新运行都要在 uninterrupted 里。
ask_to_stop() { # ask_to_stop <color>
  local c i
  c=$(cname "$1")
  STOP_LAST=$SETTLE_GRACE
  ((BG_RESTART_GRACE >= MIN_SETTLE)) ||
    log "WARNING: BG_RESTART_GRACE=$BG_RESTART_GRACE is below ${MIN_SETTLE}s; unfinished requests may be killed before they are settled" || true
  ((BG_RESTART_GRACE >= STOP_LAST)) || STOP_LAST=$BG_RESTART_GRACE
  for i in 1 2 3; do
    STOPPED_RUN=$(docker inspect -f '{{.State.StartedAt}}' "$c" 2>/dev/null) && break
    sleep 1
  done
  # 自己退出的容器不能被重启策略拉起来；随后的 up --force-recreate 或 start_again 恢复策略
  docker update --restart=no "$c" >/dev/null 2>&1 || true
  docker kill --signal=TERM "$c" >/dev/null 2>&1 || true
  [[ -n $STOPPED_RUN ]] || return 0
  for ((i = BG_RESTART_GRACE - STOP_LAST; i > 0; i--)); do
    # 查询失败（例如被 Ctrl-C 打断）不等于已经停了
    [[ $(run_of "$1") != false* ]] || return 0
    sleep 1
  done
}

stop_for_restart() { # stop_for_restart <color>
  ask_to_stop "$1"
  [[ $(run_of "$1") == false* ]] || docker stop -t "$STOP_LAST" "$(cname "$1")" >/dev/null 2>&1 || true
}

# ask_to_stop / stop_for_restart 之后让原容器重新运行，恢复重启策略。
# Docker 命令可能先于容器结束（例如停止失败，而后台还在停容器）。这时 docker start 什么都不做却返回 0，
# 所以不看退出码，只认“在运行，而且启动时间变了”。
start_again() { # start_again <color>
  local c i run retry=0 rc=1
  c=$(cname "$1")
  for ((i = 0; i < 90; i++)); do
    run=$(run_of "$1") || run=
    # 停之前没读到启动时间：第一次读到的（在运行或已经停了）就当作停之前的
    [[ -n $STOPPED_RUN || -z $run ]] || STOPPED_RUN=${run#* }
    if [[ -z $run ]]; then
      # 容器已经不在了，等也没用。连不上后台时的 no such file or directory 不算
      [[ $(docker inspect "$c" 2>&1) != *"o such "@(object|container)* ]] || break
    elif [[ $run == false* ]]; then
      docker start "$c" >/dev/null || true
    elif [[ $run == "true $STOPPED_RUN" ]]; then
      # 停和启由 Docker 后台一次做完，命令行被打断也不影响。45 秒还没停才再发一次
      if ((i >= retry)); then
        docker restart -t "$STOP_LAST" "$c" >/dev/null || true
        retry=$((i + 45))
      fi
    else
      rc=0
      break
    fi
    sleep 1
  done
  # 单容器的策略没有动过
  [[ -n $1 ]] || return "$rc"
  # 等容器起来（或放弃）后再恢复：策略恢复不了也已经启动
  docker update --restart=unless-stopped "$c" >/dev/null ||
    docker update --restart=unless-stopped "$c" >/dev/null ||
    log "FAILED: could not restore the restart policy of $c" || true
  return "$rc"
}

# 部署失败后让旧实例重新做 leader
restart_as_leader() { # restart_as_leader <color>
  ask_to_stop "$1"
  start_again "$1" || log "FAILED: $(cname "$1") does not start; the service is down"
}

# --restart：停掉容器并重建
recreate() { # recreate <color>
  # The colour's stop_grace_period is sized for a background drain; here clients are waiting, so cap it.
  stop_for_restart "$1"
  dc "$1" up -d --no-deps --force-recreate "$BG_SERVICE" || {
    # 停之前关掉了重启策略。原容器还在就恢复策略并重新启动，不留着停机状态退出
    if start_again "$1"; then
      log "FAILED: could not recreate $1; started $(cname "$1") again, check --status"
    else
      log "FAILED: could not recreate $1 and $(cname "$1") does not start; the service is down"
    fi
    exit 1
  }
}

# --bootstrap：从停单容器到 blue 接上流量。单容器先只停不删，blue 起不来时靠它退回。
# 停着的单容器不挡 blue：容器名和 compose 项目不同，端口随进程释放，docker stop 之后重启策略也不会再拉起它
bootstrap() {
  local single=0 container up=0 out=$LOG detach= by_hand
  STOP_LAST=100
  STOPPED_RUN=$(docker inspect -f '{{.State.StartedAt}}' "$BG_NAME" 2>/dev/null) && single=1
  container=$(cat "$BG_STATE_DIR/container" 2>/dev/null) || container=
  # 标记最后建：前面失败时单容器没有动过，有标记它以后重启会被拒绝
  point_container blue
  touch data/run/bg-active-blue
  # Only stop/remove the single control-plane container; never run `docker compose down`,
  # which would also stop local postgres/redis containers required by blue/green colors.
  [[ $single == 0 ]] || docker stop -t 100 "$BG_NAME" >/dev/null 2>&1 || true
  if dc blue up -d --no-deps "$BG_SERVICE"; then
    for _ in $(seq 1 180); do ready_for_traffic blue && break; sleep 1; done
    ! ready_for_traffic blue || up=1
  fi
  if [[ $up == 0 ]]; then
    log "FAILED: blue did not come up; see docker logs $(cname blue)"
    [[ $single == 1 ]] || exit 1
    # 先停 blue、删标记：blue 会占着数据目录锁，有标记时单容器拒绝启动。blue 只停不删，留着日志
    docker stop -t 20 "$(cname blue)" >/dev/null 2>&1 || dc blue down --timeout 5 || true
    rm -f data/run/bg-active-blue
    if [[ -n $container ]]; then echo "$container" >"$BG_STATE_DIR/container"; else rm -f "$BG_STATE_DIR/container"; fi ||
      log "could not restore $BG_STATE_DIR/container; it should contain: ${container:-nothing, remove it}"
    if start_again ""; then
      log "started $BG_NAME again; this install is a single container as before"
    else
      log "FAILED: $BG_NAME does not start; the service is down"
    fi
    exit 1
  fi
  echo blue >"$BG_STATE_DIR/active"
  [[ $single == 0 ]] || docker rm -f "$BG_NAME" >/dev/null 2>&1 || true
  if ! hap_has_colors; then
    log "starting haproxy with $BG_HAPROXY_CFG"
    by_hand="blue is running. Fix haproxy and start it yourself; do not run --bootstrap again"
    { : >>"$out"; } 2>/dev/null || out=/dev/null
    # 脱离终端：在后台进程组里读终端会被挂起，要密码时应当直接报错。这里不是进程组组长，setsid 不会 fork，退出码是命令自己的
    ! command -v setsid >/dev/null || detach=setsid
    # 它可能留下常驻进程：不能继承锁和被忽略的信号（之后 kill 不掉），也不能占着 uninterrupted 的输出管道，否则等不到结束
    (trap - INT TERM HUP PIPE TTOU; $detach $BG_HAPROXY_RELOAD) >>"$out" 2>&1 9>&- ||
      { log "FAILED: $BG_HAPROXY_RELOAD (its output is in $out). $by_hand"; exit 1; }
    for _ in $(seq 1 20); do hap_has_colors && break; sleep 0.5; done
    hap_has_colors || { log "FAILED: haproxy admin socket $BG_HAPROXY_SOCK has no blue/green servers. $by_hand"; exit 1; }
  fi
  hap_set blue ready
  hap_set green maint
  hap_save
  log "bootstrap done: blue on :$BG_BLUE_PORT"
}

# 4–5 加上 6 的后台收尾
cutover_and_watch() { # cutover_and_watch <old> <new>
  cutover "$1" "$2"
  [[ $mode != --wait ]] || return 0
  # 收尾最长等 1 小时：不能继承 uninterrupted 忽略的信号，否则之后 kill 不掉；也不能占着锁
  (
    trap - INT TERM HUP PIPE TTOU
    exec nohup setsid "$SELF" --finish "$1" "$2"
  ) >/dev/null 2>&1 9>&- &
  log "drain watcher running in background (pid $!); see $LOG"
}

active=$(cat "$BG_STATE_DIR/active" 2>/dev/null || echo none)
mode=${1:-}

case "$mode" in
--status)
  echo "active=$active container=$(cat "$BG_STATE_DIR/container" 2>/dev/null)"
  for c in blue green; do
    r=$(role "$c")
    h=$(healthz "$c" >/dev/null && echo up || echo down)
    [[ $h == up && -z $r ]] && r=leader
    echo "$c: running=$(alive "$c" && echo yes || echo no) http=$h role=${r:--}"
  done
  hap "show servers state $BG_HAPROXY_BACKEND" | awk 'NR>2 && NF {print "haproxy", $4, "admin_state=" $7, "op_state=" $6}'
  exit 0
  ;;
--finish)
  finish "$2" "$3"
  exit 0
  ;;
--restart)
  [[ $active == blue || $active == green ]] || { echo "no active color; run --bootstrap first" >&2; exit 1; }
  other_c=$(other "$active")
  alive "$other_c" && { echo "$(cname "$other_c") is still running (drain not finished); wait for it first" >&2; exit 1; }
  dc "$active" config -q || { echo "compose config for $active does not render" >&2; exit 1; }
  log "restart: $active in place (haproxy holds requests until it is back; Ctrl-C does not stop it once $active is told to stop)"
  dc "$active" pull -q "$BG_SERVICE" || true
  node_preflight "$active"
  uninterrupted recreate "$active"
  for _ in $(seq 1 180); do ready_for_traffic "$active" && break; sleep 1; done
  ready_for_traffic "$active" || { log "FAILED: $active did not come back; see docker logs $(cname "$active")"; exit 1; }
  log "restart done: $active on :$(port "$active")"
  exit 0
  ;;
--cutover)
  [[ ${2:-} =~ ^(blue|green)$ && ${3:-} == "$(other "${2:-}")" ]] || { echo "usage: $0 --cutover <old> <new>" >&2; exit 1; }
  [[ $(role "$3") == "" ]] && healthz "$3" >/dev/null || { echo "$3 is not serving as leader" >&2; exit 1; }
  uninterrupted cutover_and_watch "$2" "$3"
  exit 0
  ;;
--bootstrap)
  [[ $active == none ]] || { echo "already bootstrapped (active=$active)" >&2; exit 1; }
  command -v socat >/dev/null || { echo "socat is required (apt install socat)" >&2; exit 1; }
  # haproxy 可能还没跑（对外端口还被单容器占着）：先只校验配置，单容器停掉后再启动/重载
  grep -qE "^[[:space:]]*server[[:space:]]+blue[[:space:]]" "$BG_HAPROXY_CFG" 2>/dev/null &&
    grep -qE "^[[:space:]]*server[[:space:]]+green[[:space:]]" "$BG_HAPROXY_CFG" || {
    echo "$BG_HAPROXY_CFG needs servers blue and green in backend $BG_HAPROXY_BACKEND; copy deploy/bluegreen/haproxy.cfg.example first" >&2
    exit 1
  }
  haproxy -c -q -f "$BG_HAPROXY_CFG" || { echo "$BG_HAPROXY_CFG does not validate" >&2; exit 1; }
  node_preflight blue
  log "bootstrap: replacing the single $BG_NAME container with $(cname blue) (Ctrl-C does not stop it from here on)"
  mkdir -p "$(dirname "$BG_HAPROXY_STATE")" data/run
  uninterrupted bootstrap
  exit 0
  ;;
"" | --wait) ;;
*)
  echo "usage: $0 [--wait|--status|--restart|--bootstrap|--cutover <old> <new>]" >&2
  exit 1
  ;;
esac

[[ $active == blue || $active == green ]] || { echo "no active color; run --bootstrap first" >&2; exit 1; }
old=$active
new=$(other "$old")
alive "$old" || { echo "active $old is not running" >&2; exit 1; }
r=$(role "$old")
[[ -z $r ]] || { echo "active $old reports role=$r, expected leader" >&2; exit 1; }
alive "$new" && { echo "$(cname "$new") still running (old drain not finished?)" >&2; exit 1; }
log "deploy: $old -> $new"

# 预检：compose 能渲染；挂进来的项目内文件都在；挂载的入口脚本可执行（丢了 x 位容器会一直 126 重启）
dc "$new" config -q || { echo "compose config for $new does not render" >&2; exit 1; }
rendered=$(dc "$new" config)
while read -r src; do
  [[ -e $src ]] || { echo "mounted file missing: $src" >&2; exit 1; }
done < <(awk -v root="$BG_PROJECT_DIR/" '$1 == "source:" && index($2, root) == 1 {print $2}' <<<"$rendered")
entry=$(awk '$1 == "source:" {src = $2} $1 == "target:" && $2 == "/usr/local/bin/vm2api-entrypoint" {print src; exit}' <<<"$rendered")
[[ -z $entry || -x $entry ]] || { echo "entrypoint $entry is not executable (chmod +x)" >&2; exit 1; }

# 迁移护栏：新镜像带新 PostgreSQL 迁移时，旧颜色在重叠期间要和已迁移的库共处。
# PostgreSQL（含 lock_timeout + 55P03 重试）上只加不改的迁移（建表、常量默认值加列、
# 新表/小表建索引或 *_notx.sql CONCURRENTLY 索引，见 migration-guard.mjs）照常蓝绿；
# 其余破坏性/阻塞性迁移或 BG_ADDITIVE_MIGRATIONS=0 时退回停机重启
dc "$new" pull -q "$BG_SERVICE" || true
node_preflight "$new"
mig_old=$(docker exec "$(cname "$old")" sh -c 'ls /opt/vm2api/migrations 2>/dev/null || ls /opt/vm2api/src/lib/db/pg/pg-migrations 2>/dev/null' | sort)
mig_new=$(dc "$new" run --rm --no-deps -T --entrypoint sh "$BG_SERVICE" -c 'ls /opt/vm2api/migrations 2>/dev/null || ls /opt/vm2api/src/lib/db/pg/pg-migrations 2>/dev/null' | sort)
added=$(comm -13 <(echo "$mig_old") <(echo "$mig_new"))
if [[ -n $added ]]; then
  log "new image adds migrations: $(echo "$added" | tr '\n' ' ')"
  verdict=
  guard_err=
  guard_rc=0
  if [[ $BG_ADDITIVE_MIGRATIONS == 1 ]]; then
    mapfile -t added_args <<<"$added"
    guard_err_file=$(mktemp)
    if dc "$new" run --rm --no-deps -T --entrypoint sh "$BG_SERVICE" -c \
      'test -x /opt/vm2api/image-bin/kin-gateway && LC_ALL=C grep -qaF BG_MIGRATION_INDEX_MAX_ROWS /opt/vm2api/image-bin/kin-gateway' \
      >/dev/null 2>&1; then
      verdict=$(dc "$new" run --rm --no-deps -T \
        -e BG_MIGRATION_INDEX_MAX_ROWS="$BG_MIGRATION_INDEX_MAX_ROWS" \
        --entrypoint /opt/vm2api/image-bin/kin-gateway "$BG_SERVICE" migration-guard "${added_args[@]}" \
        2>"$guard_err_file") || guard_rc=$?
    else
      verdict=$(dc "$new" run --rm --no-deps -T -e BG_MIGRATION_GUARD_CLI=1 \
        -e BG_MIGRATION_INDEX_MAX_ROWS="$BG_MIGRATION_INDEX_MAX_ROWS" \
        --entrypoint node "$BG_SERVICE" --no-warnings --input-type=module - "${added_args[@]}" \
        <"$KIT_DIR/migration-guard.mjs" 2>"$guard_err_file") || guard_rc=$?
    fi
    guard_err=$(cat "$guard_err_file" 2>/dev/null || true)
    rm -f "$guard_err_file"
  else
    guard_rc=3
    verdict='BG_ADDITIVE_MIGRATIONS=0'
  fi
  if [[ $guard_rc == 0 ]]; then
    log "migrations are additive-only, continuing blue/green: $verdict"
  else
    log "migrations need a restart (guard exit $guard_rc): ${verdict:-no verdict}"
    if [[ -n $guard_err ]]; then
      log "migration guard stderr: $guard_err"
    fi
    log "refusing blue/green; deploy this release with: $0 --restart"
    exit 2
  fi
fi

# 1 standby
rm -f "data/run/bg-active-$new"
dc "$new" down --timeout 5 >/dev/null 2>&1 || true
since=$(date -u +%Y-%m-%dT%H:%M:%S)
dc "$new" up -d --no-deps "$BG_SERVICE"
abort() { log "FAILED: $*; removing $new, $old keeps serving"; dc "$new" down --timeout 5 || true; exit 1; }
wait_log "$(cname "$new")" "$since" '"event":"vm2api-started"' 180 || abort "standby did not start"
[[ $(role "$new") == standby ]] || abort "$new did not boot as standby"
log "$new standby up"
# 预热：standby 先算完槽镜像摘要、连上节点链路，激活后首批请求不再卡事件循环
if wait_log "$(cname "$new")" "$since" '"event":"standby-warm"' 90; then
  log "$new warm: $(docker logs --since "$since" "$(cname "$new")" 2>&1 | grep -o '"event":"standby-warm".*' | tail -1)"
else
  log "$new did not report standby-warm within 90s; activating anyway"
fi

# 旧实例一收到 SIGUSR1 就不再是完整的 leader：从这里到流量切完、收尾进程起来，或者旧实例重新做 leader，都要做完
hand_over() {
  local since
  # 2 旧实例让出领导权
  since=$(date -u +%Y-%m-%dT%H:%M:%S)
  docker kill --signal=USR1 "$(cname "$old")" >/dev/null
  if ! wait_log "$(cname "$old")" "$since" '"event":"handover-released","ok":true' 20; then
    # 收到 USR1 后它先停后台任务、打 handover-jobs-stopped，再落盘、释放锁。只要它开始了让权，
    # 无论锁放没放，都要重启才能重新做完整的 leader（会中断一次）；只删新颜色会让它停着后台任务，
    # 落盘慢完后又转 draining、放掉锁，没有任何主控
    if [[ $(role "$old") == draining ]] || log_has "$(cname "$old")" "$since" '"event":"handover-(jobs-stopped|released)"'; then
      log "FAILED: $old did not release the lock cleanly; removing $new and restarting $old as leader"
      dc "$new" down --timeout 5 || true
      restart_as_leader "$old"
      exit 1
    fi
    abort "$old did not react to SIGUSR1"
  fi

  # 3 新实例激活（marker 先写：之后新容器若重启，直接以 leader 启动）
  touch "data/run/bg-active-$new"
  since=$(date -u +%Y-%m-%dT%H:%M:%S)
  if ! docker kill --signal=USR2 "$(cname "$new")" >/dev/null ||
    ! wait_log "$(cname "$new")" "$since" '"event":"standby-activated"' 40; then
    # 旧实例已停后台任务、没有锁：重启它（会中断一次）让它重新做 leader
    rm -f "data/run/bg-active-$new"
    dc "$new" down --timeout 5 || true
    log "FAILED: $new did not activate; restarting $old as leader"
    restart_as_leader "$old"
    exit 1
  fi
  log "$new is leader"

  # 4 切流量；5 旧实例长排空（不阻塞）
  cutover_and_watch "$old" "$new"
}
log "handing over: $old -> $new (Ctrl-C does not stop it from here on)"
uninterrupted hand_over

if [[ $mode == --wait ]]; then
  # 和后台收尾一样不占锁
  exec 9>&-
  finish "$old" "$new"
fi
