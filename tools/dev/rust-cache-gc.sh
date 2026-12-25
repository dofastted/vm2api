#!/usr/bin/env bash
# rust-cache-gc.sh — Rust 编译产物巡检与回收（在 WSL 跑）。默认只报告；--apply 才执行 `mbx gc`。
# 不碰 ~/.rustup、~/.cargo/registry、Cargo.lock、源码；不删 mbx 缓存本体，只让 mbx 按预算自己回收。
# 用法：bash tools/dev/rust-cache-gc.sh [--apply] [--root /mnt/x]
set -euo pipefail
APPLY=0; ROOT=/mnt/x
while [ $# -gt 0 ]; do
  case "$1" in
    --apply) APPLY=1 ;;
    --root) ROOT="$2"; shift ;;
    -h|--help) sed -n '2,4p' "$0"; exit 0 ;;
    *) echo "未知参数 $1" >&2; exit 2 ;;
  esac
  shift
done
command -v mbx >/dev/null || { echo "找不到 mbx（mise + mr-boxington 未启用？）" >&2; exit 1; }

echo "== 磁盘"; df -h / "$ROOT" 2>/dev/null | awk 'NR==1||!seen[$0]++'
CACHE=$(mbx doctor 2>/dev/null | sed -n 's/.*cache_dir[^/]*\(\/[^ ]*\).*/\1/p' | head -1)
CACHE=${CACHE:-$HOME/.cache/mbx}
echo "== mbx 缓存 $CACHE：$(du -sh "$CACHE" 2>/dev/null | cut -f1)"
mbx stats 2>&1 | tail -n 12

# 不是 mbx 软链的真实 target/：不归 mbx 管，会一直涨
echo "== $ROOT 下的真实 target/ 目录（非软链，mbx 管不到）"
find "$ROOT" -maxdepth 4 \( -name node_modules -o -name .git -o -name vms -o -name data \) -prune -o -name target -type d -print 2>/dev/null \
  | while read -r d; do printf '%s\t%s\n' "$(du -sh "$d" 2>/dev/null | cut -f1)" "$d"; done | sort -h | tail -n 20 || true

echo "== mbx gc 预览"
mbx gc --dry-run 2>&1 | tail -n 15

if [ "$APPLY" = 1 ]; then
  busy=$(ps -eo pid=,comm= | awk '$2=="cargo"||$2=="rustc"||$2=="cargo-clippy"||$2=="clippy-driver"{print $1"/"$2}' | tr '\n' ' ')
  if [ -n "$busy" ]; then echo "有编译进程在跑（$busy），不回收；等它们结束再来" >&2; exit 3; fi
  echo "== 执行 mbx gc"; mbx gc
  echo "== 回收后"; df -h / | tail -1; mbx stats 2>&1 | tail -n 4
else
  echo "（只读报告。确认后加 --apply 执行 mbx gc；真实 target/ 请确认无用后用 'mbx clean'（在该仓库里）或手动删）"
fi
