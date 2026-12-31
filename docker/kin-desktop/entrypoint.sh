#!/bin/bash
set -u
pick_display() {
  local n
  for n in $(seq 73 199); do
    grep -q "@/tmp/.X11-unix/X$n\b" /proc/net/unix 2>/dev/null || { echo ":$n"; return; }
  done
  echo ":73"
}
DISPLAY_NUM="${KIN_DESKTOP_DISPLAY:-$(pick_display)}"
GEOMETRY="${KIN_DESKTOP_GEOMETRY:-1600x900x24}"
SOCKET="${KIN_DESKTOP_SOCKET:-/tmp/kin-desktop/vnc.sock}"
PROFILE="${HOME}/chromium"
FIREFOX_PROFILE="${HOME}/firefox"
LOG_DIR=/tmp/kin-desktop-log
export DISPLAY="$DISPLAY_NUM"
mkdir -p "$(dirname "$SOCKET")" "$LOG_DIR" "$PROFILE" "$FIREFOX_PROFILE"
chmod 700 "$(dirname "$SOCKET")"
rm -f "$SOCKET" "/tmp/.X${DISPLAY_NUM#:}-lock" "/tmp/.X11-unix/X${DISPLAY_NUM#:}"
rm -f "$PROFILE"/Singleton{Lock,Socket,Cookie}
rm -f "$FIREFOX_PROFILE/parent.lock" "$FIREFOX_PROFILE/.parentlock"
cat >"$FIREFOX_PROFILE/user.js" <<'EOF'
// No "set as your default browser" bar on every start.
user_pref("browser.shell.checkDefaultBrowser", false);
// A fresh profile lands on the start page instead of the first-run tour.
user_pref("browser.aboutwelcome.enabled", false);
user_pref("toolkit.telemetry.reportingpolicy.firstRun", false);
// Nothing leaves through the slot's egress until the operator asks for it.
user_pref("browser.startup.homepage", "about:blank");
EOF
if [ ! -e "$FIREFOX_PROFILE/xulstore.json" ]; then
  gw="${GEOMETRY%%x*}"
  gh="${GEOMETRY#*x}"
  gh="${gh%%x*}"
  printf '{"chrome://browser/content/browser.xhtml":{"main-window":{"screenX":"0","screenY":"0","width":"%d","height":"%d","sizemode":"maximized"}}}\n' \
    "$((gw - 320))" "$((gh - 130))" >"$FIREFOX_PROFILE/xulstore.json"
fi

supervise() {
  local name="$1"
  shift
  while true; do
    "$@" >>"$LOG_DIR/$name.log" 2>&1
    echo "$(date -u +%FT%TZ) $name exited code=$?" >>"$LOG_DIR/supervise.log"
    sleep 2
  done
}

supervise xvfb Xvfb "$DISPLAY_NUM" -screen 0 "$GEOMETRY" -nolisten tcp -nolisten local &
for _ in $(seq 1 100); do
  [ -S "/tmp/.X11-unix/X${DISPLAY_NUM#:}" ] && break
  sleep 0.1
done

supervise fluxbox fluxbox &
supervise firefox firefox -no-remote -profile "$FIREFOX_PROFILE" &
for _ in $(seq 1 100); do
  xwininfo -root -tree 2>/dev/null | grep -q '("Navigator" "firefox' && break
  sleep 0.1
done
supervise chromium chromium --no-sandbox --disable-dev-shm-usage --disable-gpu \
  --no-first-run --no-default-browser-check --start-maximized --password-store=basic \
  --user-data-dir="$PROFILE" &
X11VNC_AVOID_WINDOWS=never supervise x11vnc x11vnc -display "$DISPLAY_NUM" -rfbport 0 \
  -unixsock "$SOCKET" -forever -shared -nopw -noxdamage -sb 0 -quiet &

wait
