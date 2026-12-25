#!/usr/bin/env bash
# One reservation for the short dispatch test and the subsequent long-stream run.
set -euo pipefail
export CARGO_NET_OFFLINE=true RUSTUP_AUTO_INSTALL=0 MISE_OFFLINE=1 MISE_AUTO_INSTALL=false npm_config_offline=true PIP_NO_INDEX=1
root=$PWD
test -s reserve.begin && test -s lease-owner && test -s cache-lock.json || exit 75
sha256sum -c gateway.sha256
for group in "$SHORT_GROUP" "$LONG_GROUP"; do
    test -s "$group/joint/out/handshake"
    test ! -e "$group/joint/out/started"
    (cd "$group"; sha256sum --quiet -c harness.sha256)
done
python3 -Bu guard.py monitor >guard.jsonl 2>guard.err &
monitor=$!
finish() {
    rc=$?
    echo "$rc" >"$root/controller.exit"
    wait "$monitor" || rc=74
    date -u +%s%3N >"$root/reserve.done"
    exit "$rc"
}
trap finish EXIT

run_group() (
    set -euo pipefail
    group=$1
    cd "$group"
    if test -x "$root/before-group.sh"; then
        "$root/before-group.sh" "$group"
    fi
    python3 -Bu "$root/correctness.py" >joint/out/resources.log 2>precheck.err
    awk '/MemAvailable:/ {exit $2 < 12950*1024}' /proc/meminfo
    kill -0 "$monitor"
    (cd "$root"; sha256sum -c gateway.sha256; python3 -B -c 'from reserve_window import probe_lock; from park import owns; import sys; sys.exit(0 if probe_lock()[0] and owns() else 75)')
    # Leave time for the 15-minute sender, slowest stream and final evidence.
    if test "$group" = "$LONG_GROUP"; then
        elapsed=$(( $(date +%s%3N) - $(cat "$root/reserve.begin") ))
        test "$elapsed" -lt 250000 || exit 74
    fi
    rc=0
    bash controller.sh >controller.log 2>&1 || rc=$?
    echo "$rc" >controller.exit
    test "$rc" = 0
    test -s joint/out/client-ended
    test -s joint/out/capture-ended
    python3 -B scripts/verify_p15.py joint --baseline reference >verified.json
)
run_group "$SHORT_GROUP"
run_group "$LONG_GROUP"
