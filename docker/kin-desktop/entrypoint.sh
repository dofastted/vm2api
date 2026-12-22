#!/bin/bash
# Supervise Xvfb → fluxbox → chromium → x11vnc. A child that exits is restarted;
# tini (PID 1) reaps orphans so crashed renderers never pile up as zombies.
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
LOG_DIR=/tmp/kin-desktop-log
export DISPLAY="$DISPLAY_NUM"
mkdir -p "$(dirname "$SOCKET")" "$LOG_DIR" "$PROFILE"
chmod 700 "$(dirname "$SOCKET")"
rm -f "$SOCKET" "/tmp/.X${DISPLAY_NUM#:}-lock" "/tmp/.X11-unix/X${DISPLAY_NUM#:}"
# A profile copied across containers keeps Chromium's singleton lock; drop it.
rm -f "$PROFILE"/Singleton{Lock,Socket,Cookie}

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
