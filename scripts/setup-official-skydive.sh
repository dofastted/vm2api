#!/usr/bin/env bash
# 面向 macOS 14+ 用户的 Heydive 原生桌面端一键构建与接入脚本
# 作用：
#   1. 编译并签名原生桌面端 Heydive.app（ScreenCaptureKit + CoreGraphics + WebRTC + 透明穿透画板）；
#   2. 将接入域名写入 ~/.config/heyroute/skydive.json（600 权限，支持从 HEYROUTE_API_KEY_FILE 读取密钥，零命令行回显）；
#   3. 运行 --doctor 脱敏自检并拉起 Heydive.app。
# 运行环境：macOS 14.0+（已安装 Xcode Command Line Tools / swiftc）
# 生命周期：长期客户自助接入脚本

set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
MACOS_DIR="$(cd "$SCRIPT_DIR/../desktop/macos" && pwd)"

GATEWAY_INPUT="${1:-https://heyroute.cn}"
CFG_DIR="$HOME/.config/heyroute"
mkdir -p "$CFG_DIR"
chmod 700 "$CFG_DIR"

python3 - "$GATEWAY_INPUT" "$CFG_DIR/skydive.json" <<'PY'
import json, os, sys
raw = sys.argv[1].strip()
out = sys.argv[2]
for pfx, repl in (("https+skydive-v1://", "https://"), ("http+skydive-v1://", "http://")):
    if raw.lower().startswith(pfx):
        raw = repl + raw[len(pfx):]
if not raw.lower().startswith(("https://", "http://")):
    raw = "https://" + raw
raw = raw.rstrip("/")
for sfx in ("/v1/realtime/sd", "/realtime/sd", "/v1/skydive/sessions", "/skydive/sessions", "/v1"):
    if raw.lower().endswith(sfx):
        raw = raw[:-len(sfx)].rstrip("/")
        break
with open(out, "w", encoding="utf-8") as f:
    json.dump({"endpoint": raw}, f, indent=2)
os.chmod(out, 0o600)
PY

if [[ -n "${HEYROUTE_API_KEY_FILE:-}" && -f "${HEYROUTE_API_KEY_FILE}" ]]; then
  cp "${HEYROUTE_API_KEY_FILE}" "$CFG_DIR/skydive.key"
  chmod 600 "$CFG_DIR/skydive.key"
fi

INSTALL_BASE="/Applications"
if [[ ! -w "/Applications" ]]; then
  mkdir -p "$HOME/Applications"
  INSTALL_BASE="$HOME/Applications"
fi

"$MACOS_DIR/build.sh" "$INSTALL_BASE"
APP_BUNDLE="$INSTALL_BASE/Heydive.app"

"$APP_BUNDLE/Contents/MacOS/Heydive" --doctor

killall Heydive 2>/dev/null || true
sleep 0.3
open "$APP_BUNDLE"
