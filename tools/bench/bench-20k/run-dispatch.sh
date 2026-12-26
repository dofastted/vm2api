#!/usr/bin/env bash
# Run from the repo root. Needs Docker, cli-replay, Python 3, Cargo, and bench-20k dependencies.
set -euo pipefail
out=$(mktemp -d "${TMPDIR:-/tmp}/dispatch.XXXXXXXX")
echo "Results in $out"
bin=${DISPATCH_BIN:-}
if [[ -z $bin ]]; then
  bin=$(cargo test --locked -p gateway-bin --test e2e_gateway_integration --no-run --message-format=json |
    python3 -c 'import json,sys
for obj in map(json.loads, sys.stdin):
    if obj.get("target",{}).get("name")=="e2e_gateway_integration" and obj.get("executable"):
        print(obj["executable"])')
fi
test -x "$bin"
cleanup() {
  if [[ -n ${replay_pid:-} ]]; then kill "$replay_pid" 2>/dev/null || true; fi
  for id in "${pg:-}" "${state:-}" "${cache:-}"; do
    if [[ -n $id ]]; then docker rm -fv "$id" >/dev/null; fi
  done
}
trap cleanup EXIT
# Keep loopback ports stable across crash/restart. Fail if another process wins the bind.
read -r pg_port cache_port state_port DISPATCH_REPLAY_PORT < <(python3 -c '
import socket
ports=[socket.socket() for _ in range(4)]
for s in ports: s.bind(("127.0.0.1",0))
print(*(s.getsockname()[1] for s in ports))')
pg=$(docker run -d -p "127.0.0.1:$pg_port:5432" -e POSTGRES_USER=vm2api -e POSTGRES_PASSWORD=testpass \
  -e POSTGRES_DB=vm2api postgres:18-alpine postgres -c fsync=on -c synchronous_commit=on -c full_page_writes=on)
cache=$(docker run -d -p "127.0.0.1:$cache_port:6379" redis:8-alpine)
state=$(docker run -d -p "127.0.0.1:$state_port:6379" redis:8-alpine \
  redis-server --save "" --appendonly yes --appendfsync always --maxmemory-policy noeviction)
unset TEST_PG_URL
export VM2API_TEST_PG_URL="postgresql://vm2api:testpass@127.0.0.1:$pg_port/vm2api"
export VM2API_TEST_REDIS_URL="redis://127.0.0.1:$cache_port/0"
export VM2API_TEST_REDIS_STATE_URL="redis://127.0.0.1:$state_port/0"
export DISPATCH_REPLAY_PORT VM2API_TEST_CONCURRENCY=2
"${CLI_REPLAY:-cli-replay}" serve -addr "127.0.0.1:$DISPATCH_REPLAY_PORT" -scenario echo -speed -1 -history-size 400 >"$out/echo.log" 2>&1 &
replay_pid=$!
ready() {
  for _ in {1..100}; do
    if docker exec "$pg" pg_isready -h 127.0.0.1 -U vm2api >/dev/null 2>&1 &&
       docker exec "$state" redis-cli ping 2>/dev/null | grep -q PONG; then return 0; fi
    sleep .1
  done
  return 1
}
ready
kill -0 "$replay_pid"
unset DUAL_FAULT_DIR KIN_EXECUTION_BOARD
if [[ ${1:-} == --dual-faults ]]; then
  test_path=e2e_gateway::request_quota::dispatch::dual::held_streams
  DUAL_FAULT_DIR="$out" DISPATCH_MODE=shared timeout 75s "$bin" --exact "$test_path" --ignored --nocapture >"$out/restart.log" 2>&1 &
  test_pid=$!
  for stage in state-down state-up pg-down pg-up; do
    for _ in {1..400}; do
      if [[ -e $out/$stage ]]; then break; fi
      kill -0 "$test_pid" || { tail -15 "$out/restart.log"; exit 1; }
      sleep .05
    done
    test -e "$out/$stage"
    id=$state
    if [[ $stage == pg-* ]]; then id=$pg; fi
    start=$(date +%s%3N)
    if [[ $stage == *-down ]]; then
      docker kill "$id" >/dev/null
    else
      docker start "$id" >/dev/null
      ready
    fi
    echo "$stage $(( $(date +%s%3N) - start )) ms"
    touch "$out/$stage.done"
  done
  wait "$test_pid" || { tail -15 "$out/restart.log"; exit 1; }
  cat "$out/restart.log"
  exit 0
fi
"$bin" request_quota:: --test-threads=1 --nocapture >"$out/quota.log" 2>&1
test_path=e2e_gateway::request_quota::dispatch
export DISPATCH_BURST=6 DISPATCH_COUNT=84
if [[ ${1:-} == --dual || ${1:-} == --dual-compare || ${1:-} == --dual-ingress || ${1:-} == --dual-policy || ${1:-} == --dual-match ]]; then
  arms=(split shared shared split shared split split shared)
  if [[ $1 == --dual-compare ]]; then
    test -x "${DISPATCH_BASELINE_BIN:?set the previous e2e_gateway_integration executable}"
    arms=(split previous shared shared previous split previous shared split split shared previous)
  elif [[ $1 == --dual-policy || $1 == --dual-match ]]; then
    arms=(previous shared shared previous shared previous previous shared)
    if [[ ${DISPATCH_REVERSE:-0} == 1 ]]; then
      arms=(shared previous previous shared previous shared shared previous)
    fi
    if [[ $1 == --dual-match ]]; then
      # Freeze code and probes. Only the two children's board setting differs.
      DISPATCH_BASELINE_BIN=$bin
      sha256sum "$bin" >"$out/versions.log"
      case ${DISPATCH_MATCH:-live} in
        live|flex) overflow=live_overflow_before_eof ;;
        last|queue)
          overflow=last_grant_before_eof
          KIN_EXECUTION_MATCH=off timeout 60s "$bin" --exact "$test_path::dual::$overflow" --ignored --nocapture >"$out/$overflow-off.log" 2>&1
          grep -q 'test result: ok. 1 passed' "$out/$overflow-off.log"
          ;;
        *) echo 'expected live, flex, last or queue' >&2; exit 2 ;;
      esac
      export KIN_EXECUTION_MATCH=${DISPATCH_MATCH:-live}
      cases=("$overflow" repeated_caller_id)
      if [[ $KIN_EXECUTION_MATCH == queue ]]; then cases+=(saturated_board_serves_one_line_across_gateways); fi
      for name in "${cases[@]}"; do
        timeout 60s "$bin" --exact "$test_path::dual::$name" --ignored --nocapture >"$out/$name.log" 2>&1
        grep -q 'test result: ok. 1 passed' "$out/$name.log"
      done
    else
      test -x "${DISPATCH_BASELINE_BIN:?set the previous e2e_gateway_integration executable}"
      sha256sum "$DISPATCH_BASELINE_BIN" "$bin" >"$out/versions.log"
      test "$(cut -d' ' -f1 "$out/versions.log" | sort -u | wc -l)" -eq 2
    fi
  elif [[ $1 == --dual-ingress ]]; then
    test -x "${DISPATCH_BASELINE_BIN:?set the previous e2e_gateway_integration executable}"
    test -x "${DISPATCH_RPM_BIN:?set the RPM-only executable}"
    test -x "${DISPATCH_GUARD_BIN:?set the guard-only executable}"
    # Four independent binaries. Balance position and first-order carry-over.
    arms=(previous rpm shared guard  rpm guard previous shared
          guard shared rpm previous  shared previous guard rpm)
    if [[ ${DISPATCH_REVERSE:-0} == 1 ]]; then
      arms=(rpm guard previous shared  previous rpm shared guard
            shared previous guard rpm  guard shared rpm previous)
    fi
    sha256sum "$DISPATCH_BASELINE_BIN" "$DISPATCH_RPM_BIN" "$DISPATCH_GUARD_BIN" "$bin" >"$out/versions.log"
    test "$(cut -d' ' -f1 "$out/versions.log" | sort -u | wc -l)" -eq 4
    for exe in "$DISPATCH_BASELINE_BIN" "$DISPATCH_RPM_BIN" "$DISPATCH_GUARD_BIN" "$bin"; do
      timeout 60s "$exe" --exact "$test_path::dual::repeated_caller_id" --ignored --nocapture >>"$out/repeat.log" 2>&1
    done
    test "$(grep -c 'test result: ok. 1 passed' "$out/repeat.log")" -eq 4
  fi
  KIN_EXECUTION_BOARD=redis "$bin" request_quota:: --test-threads=1 --nocapture >"$out/shared-quota.log" 2>&1
  timeout 60s "$bin" --exact "$test_path::dual::repeated_caller_id" --ignored --nocapture >"$out/repeat.log" 2>&1
  grep -q 'test result: ok. 1 passed' "$out/repeat.log"
  for mode in uncoordinated shared; do
    DISPATCH_MODE="$mode" timeout 60s "$bin" --exact "$test_path::dual::held_streams" --ignored --nocapture >"$out/held-$mode.log" 2>&1
    grep -E 'before release|third headers|epoch loss' "$out/held-$mode.log"
  done
  intervals=(100 40)
  case ${DISPATCH_PROFILE:-both} in
    both) ;;
    pressure) intervals=(40) ;;
    light) intervals=(100) ;;
    *) echo 'DISPATCH_PROFILE must be both, pressure or light' >&2; exit 2 ;;
  esac
  for ms in "${intervals[@]}"; do
    runs=()
    idx=0
    for arm in "${arms[@]}"; do
      idx=$((idx+1))
      file="$out/dual$ms-$idx-$arm.out"
      mode=$arm
      exe=$bin
      case $arm in
        previous) exe=$DISPATCH_BASELINE_BIN; mode=shared ;;
        rpm) exe=$DISPATCH_RPM_BIN; mode=shared ;;
        guard) exe=$DISPATCH_GUARD_BIN; mode=shared ;;
      esac
      if [[ $1 == --dual-match ]]; then
        export KIN_EXECUTION_MATCH=${DISPATCH_MATCH:-live}
        if [[ $arm == previous ]]; then export KIN_EXECUTION_MATCH=off; fi
      fi
      if [[ -r /proc/pressure/io ]]; then
        printf '%s %s %s %s\n' "$file" "$(cat /proc/loadavg)" "$(head -1 /proc/pressure/io)" "$(pgrep -xc rustc || true)" >>"$out/load.log"
      fi
      DISPATCH_MODE="$mode" DISPATCH_INTERVAL_MS="$ms" timeout 60s "$exe" --exact "$test_path::dual::two_gateways" --ignored --nocapture >"$file" 2>&1
      runs+=("$file")
    done
    node tools/bench/bench-20k/dispatch-report.mjs "${runs[@]}" | tee "$out/dual$ms.csv"
  done
  exit 0
fi
if [[ ${1:-} != --faults-only ]]; then
  for profile in eof100 response40 eof40; do
    export DISPATCH_INTERVAL_MS=${profile//[a-z]/} DISPATCH_RELEASE=${profile//[0-9]/}
    runs=()
    idx=0
    for mode in base pg redis redis pg base redis pg pg redis; do
      idx=$((idx+1))
      file="$out/$profile-$idx-$mode.out"
      if [[ -r /proc/pressure/io ]]; then
        printf '%s %s %s %s\n' "$file" "$(cat /proc/loadavg)" "$(head -1 /proc/pressure/io)" "$(pgrep -xc rustc || true)" >>"$out/load.log"
      fi
      DISPATCH_MODE="$mode" timeout 60s "$bin" --exact "$test_path::dispatch_bench" --ignored --nocapture >"$file" 2>&1
      runs+=("$file")
    done
    node tools/bench/bench-20k/dispatch-report.mjs "${runs[@]}" | tee "$out/$profile.csv"
  done
fi
millis() { python3 -c 'import time; print(time.monotonic_ns()//1000000)'; }
step() {
  DISPATCH_STEP="$1" timeout 20s "$bin" --exact "$test_path::board::recovery" --ignored --nocapture >>"$out/$mode-fault.log" 2>&1
}
for mode in pg redis; do
  export DISPATCH_MODE="$mode"
  step seed
  DISPATCH_SCHEMA=$(awk '/^SCHEMA /{print $2}' "$out/$mode-fault.log")
  export DISPATCH_SCHEMA
  test -n "$DISPATCH_SCHEMA"
  start=$(millis)
  docker kill "$state" >/dev/null
  step redis_down
  docker start "$state" >/dev/null
  ready
  redis_ready=$(millis)
  docker kill "$pg" >/dev/null
  step pg_down
  docker start "$pg" >/dev/null
  ready
  pg_ready=$(millis)
  step restore
  end=$(millis)
  echo "$mode redis_ms=$((redis_ready-start)) pg_ms=$((pg_ready-redis_ready)) restore_process_ms=$((end-pg_ready))"
  grep -E '^(COMMITTED_UNACKED|PENDING|RECOVERY)' "$out/$mode-fault.log"
done
