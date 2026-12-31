#!/usr/bin/env bash

set -euo pipefail

label=$1
shift
slots=${HEYROUTE_CHECK_SLOTS:-2}
dir=${HEYROUTE_CHECK_LOCK_DIR:-/tmp/heyroute-check-slots}

if [ "$slots" = 0 ]; then
	exec "$@"
fi
if ! command -v flock >/dev/null 2>&1 || ! mkdir -p "$dir" 2>/dev/null || [ ! -w "$dir" ]; then
	echo "${label}：没有 flock 或 $dir 不可写，不设全机并发闸" >&2
	exec "$@"
fi

holders() {
	local i out=
	for ((i = 1; i <= slots; i++)); do
		[ -s "$dir/slot-$i.info" ] && out="$out${out:+；}$(cat "$dir/slot-$i.info" 2>/dev/null)"
	done
	printf '%s' "${out:-占用者未登记}"
}

start=$SECONDS
next_report=0
fd=
while :; do
	for ((i = 1; i <= slots; i++)); do
		exec {fd}>>"$dir/slot-$i"
		if flock -n "$fd"; then
			break 2
		fi
		exec {fd}>&-
		fd=
	done
	waited=$((SECONDS - start))
	if [ "$waited" -ge "$next_report" ]; then
		echo "${label}：全机 $slots 个 check 槽位都在用，排队中（已等 ${waited}s）：$(holders)" >&2
		next_report=$((waited + 15))
	fi
	sleep 1
done

info="$dir/slot-$i.info"
printf '%s pid %s %s 起于 %s' "$label" "$$" "$(pwd)" "$(date +%T)" >"$info"
trap 'rm -f "$info"' EXIT
trap 'exit 130' INT TERM
waited=$((SECONDS - start))
if [ "$waited" -gt 0 ]; then
	echo "${label}：等了 ${waited}s，拿到 check 槽位 $i/$slots" >&2
fi

rc=0
"$@" {fd}>&- || rc=$?
exit "$rc"
