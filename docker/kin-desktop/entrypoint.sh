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
# X11VNC_AVOID_WINDOWS=never: since 0.9.9 x11vnc defers creating its own
# windows until 8 seconds after the last viewer has gone away (and never
# before the first viewer connects), so as not to be killed by display
# managers that drop startup clients (GDM's KillInitClients). One of those
# windows is the one it holds the X selections with: until it exists, text the
# panel sends is stored but nobody owns the selection, so Ctrl+V pastes
# nothing. There is no display manager here, so the windows are created at once.
# -sb 0: by default (60) x11vnc dozes in 250 ms naps once a minute has passed
# without a sizeable screen change, and it reads what viewers send only
# between naps. Text the panel sends is taken in at once, but the Ctrl+V that
# follows it waits out one more nap: pasting into a desktop that had been idle
# took 0.3-0.6 s instead of 0.1-0.3 s, long enough to look like nothing was
# pasted. Disabling the naps costs about 2 % of a core on a still screen.
X11VNC_AVOID_WINDOWS=never supervise x11vnc x11vnc -display "$DISPLAY_NUM" -rfbport 0 \
  -unixsock "$SOCKET" -forever -shared -nopw -noxdamage -sb 0 -quiet &

wait
