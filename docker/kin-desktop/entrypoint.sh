#!/bin/bash
# Supervise Xvfb → fluxbox → firefox + chromium → x11vnc. A child that exits is
# restarted; tini (PID 1) reaps orphans so crashed renderers never pile up as
# zombies.
set -u
# Xlib tries the abstract X socket before the filesystem one, and abstract
# sockets are shared with the slot through the netns. Pick a display number the
# slot is not serving, or our clients would draw on the slot's X server.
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
# A profile copied across containers keeps Chromium's singleton lock; drop it.
rm -f "$PROFILE"/Singleton{Lock,Socket,Cookie}
# Same for Firefox's lock: the container is torn down with SIGKILL, so Firefox
# never releases it, and the next start would ask to close a copy that is gone.
rm -f "$FIREFOX_PROFILE/parent.lock" "$FIREFOX_PROFILE/.parentlock"
# Only what a profile volume needs to start cleanly on every boot. Every other
# pref stays at the Debian default, so the fingerprint is stock Firefox. This
# file is rewritten on each start: a volume may carry an older image's copy.
cat >"$FIREFOX_PROFILE/user.js" <<'EOF'
// No "set as your default browser" bar on every start.
user_pref("browser.shell.checkDefaultBrowser", false);
// A fresh profile lands on the start page instead of the first-run tour.
user_pref("browser.aboutwelcome.enabled", false);
user_pref("toolkit.telemetry.reportingpolicy.firstRun", false);
// Nothing leaves through the slot's egress until the operator asks for it.
user_pref("browser.startup.homepage", "about:blank");
EOF
# Firefox opens its first window at 1280x792 while Chromium is started maximized.
# Firefox reads a window's last state back from xulstore.json, so a fresh profile
# is seeded with "maximized"; a profile that has already run keeps whatever the
# operator left it at.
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

# -nolisten local: no abstract-namespace X socket. Abstract sockets belong to the
# network namespace, which this container shares with the slot; only the
# filesystem socket in this container's private /tmp may serve the display.
supervise xvfb Xvfb "$DISPLAY_NUM" -screen 0 "$GEOMETRY" -nolisten tcp -nolisten local &
for _ in $(seq 1 100); do
  [ -S "/tmp/.X11-unix/X${DISPLAY_NUM#:}" ] && break
  sleep 0.1
done

supervise fluxbox fluxbox &
# Firefox starts first and Chromium waits for its window: the window mapped last
# is the one on top, so opening the desktop still shows Chromium and Firefox is
# one click away on the toolbar. The wait is bounded so a Firefox that never
# shows up only delays Chromium, it does not block the desktop.
supervise firefox firefox -no-remote -profile "$FIREFOX_PROFILE" &
for _ in $(seq 1 100); do
  xwininfo -root -tree 2>/dev/null | grep -q '("Navigator" "firefox' && break
  sleep 0.1
done
# The companion runs with cap-drop ALL and no-new-privileges, so Chromium's
# setuid/userns sandbox is unavailable; the container is the isolation boundary.
supervise chromium chromium --no-sandbox --disable-dev-shm-usage --disable-gpu \
  --no-first-run --no-default-browser-check --start-maximized --password-store=basic \
  --user-data-dir="$PROFILE" &
supervise x11vnc x11vnc -display "$DISPLAY_NUM" -rfbport 0 -unixsock "$SOCKET" \
  -forever -shared -nopw -noxdamage -quiet &

wait
