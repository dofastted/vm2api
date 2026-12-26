#!/usr/bin/env bash
# 干什么：全机并发闸。拿到 N 个槽位之一再跑后面的命令，拿不到就排队，每 15 秒打印已等多久、谁占着。
# 在哪跑：本机 Linux。tools/test/run-isolated-tests.mjs 一次跑 50 个以上文件（全量单测）时用它包住自己。
#
# 为什么要：同一台共享开发机上常有好几个工作树、好几个仓库同时跑全量检查。2026-12-09 几个仓库的全量
# 测试和编译叠在一起，load 冲到 300 以上，内存和交换耗尽，桌面被 systemd-oomd 杀掉。
# 槽位协议与 heyroute 仓库的 scripts/check-slot.sh 相同（同一目录、同样的 slot-<n> 文件和 flock），
# 所以 vm2api、heyroute 等仓库的检查共用一组槽位排队。槽位文件放在固定路径，不跟 TMPDIR、不跟工作树。
#
# 实现：每个槽位一个文件，flock -n 抢；拿到后命令在子进程里跑，锁的 fd 不传给子进程
# （{fd}>&-），后台残留进程不会把槽位占死；本脚本退出（含 Ctrl-C）即释放。
# 环境变量：HEYROUTE_CHECK_SLOTS 槽位数（默认 2，0 = 不设闸）；HEYROUTE_CHECK_LOCK_DIR 槽位目录。
# 没有 flock（macOS）或目录不可写时不设闸、照跑，并打印一行说明。
#
# 用法：bash tools/test/check-slot.sh <label> <cmd> [args...]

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
