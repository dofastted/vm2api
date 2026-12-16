#!/bin/sh
set -eu
export LC_ALL=C
umask 022

SVC_USER=vm2api-ssh
HOME_DIR=/var/lib/vm2api-ssh
LIBEXEC=/usr/local/libexec/vm2api-ssh
UNIT_DIR=/etc/systemd/system
RUN_DIR=/run/vm2api-ssh

die() {
  printf 'vm2api-ssh install: %s\n' "$*" >&2
  exit 1
}

[ "$(uname -s)" = Linux ] || die "Linux only"
[ "$(id -u)" -eq 0 ] || die "run as root"
[ -d /run/systemd/system ] || die "systemd is not running"
for b in systemctl systemd-tmpfiles useradd usermod runuser getent install stat; do
  command -v "$b" >/dev/null 2>&1 || die "missing command: $b"
done
for b in /usr/bin/ssh-agent /usr/bin/ssh-add /usr/bin/ssh-keygen /usr/bin/python3; do
  [ -x "$b" ] || die "missing $b (install openssh-client and python3)"
done
/usr/bin/python3 -I -c 'import sys; sys.exit(0 if sys.version_info >= (3, 7) else 1)' \
  || die "python3 >= 3.7 required"

SRC=$(cd -P -- "$(dirname -- "$0")" && pwd)
REPO=$(cd -P -- "$SRC/../.." && pwd)
for f in agent-proxy.py agent-load vm2api-ssh-key vm2api-ssh-agent@.service \
  vm2api-ssh-proxy@.service vm2api-ssh-proxy@.socket vm2api-ssh.tmpfiles; do
  [ -f "$SRC/$f" ] || die "missing $SRC/$f"
done
case "$HOME_DIR/" in
  "$REPO"/*) die "$HOME_DIR must not be inside the repository $REPO" ;;
esac

NOLOGIN=$(command -v nologin 2>/dev/null || true)
[ -n "$NOLOGIN" ] || NOLOGIN=/usr/sbin/nologin
[ -x "$NOLOGIN" ] || die "nologin shell not found"

if getent passwd "$SVC_USER" >/dev/null; then
  [ "$(getent passwd "$SVC_USER" | cut -d: -f6)" = "$HOME_DIR" ] \
    || die "existing user $SVC_USER has a home other than $HOME_DIR"
  [ "$(id -u "$SVC_USER")" -ne 0 ] || die "$SVC_USER must not be uid 0"
else
  useradd --system --user-group --home-dir "$HOME_DIR" --no-create-home \
    --shell "$NOLOGIN" "$SVC_USER"
fi
getent group "$SVC_USER" >/dev/null || die "group $SVC_USER missing"
usermod -L -s "$NOLOGIN" "$SVC_USER"
for g in $(id -nG "$SVC_USER"); do
  [ "$g" = "$SVC_USER" ] || die "$SVC_USER must not belong to group $g"
done

for d in "$HOME_DIR" "$HOME_DIR/keys" "$HOME_DIR/agents"; do
  [ ! -L "$d" ] || die "$d is a symlink"
  install -d -o "$SVC_USER" -g "$SVC_USER" -m 0700 "$d"
  chown "$SVC_USER:$SVC_USER" "$d"
  chmod 0700 "$d"
done

[ ! -L "$LIBEXEC" ] || die "$LIBEXEC is a symlink"
install -d -o root -g root -m 0755 "$LIBEXEC"
install -o root -g root -m 0755 "$SRC/agent-proxy.py" "$LIBEXEC/agent-proxy.py"
install -o root -g root -m 0755 "$SRC/agent-load" "$LIBEXEC/agent-load"
install -o root -g root -m 0700 "$SRC/vm2api-ssh-key" /usr/local/sbin/vm2api-ssh-key
for u in vm2api-ssh-agent@.service vm2api-ssh-proxy@.service vm2api-ssh-proxy@.socket; do
  install -o root -g root -m 0644 "$SRC/$u" "$UNIT_DIR/$u"
done
install -o root -g root -m 0644 "$SRC/vm2api-ssh.tmpfiles" /etc/tmpfiles.d/vm2api-ssh.conf

[ ! -L "$RUN_DIR" ] || die "$RUN_DIR is a symlink"
systemd-tmpfiles --create /etc/tmpfiles.d/vm2api-ssh.conf
systemctl daemon-reload

printf '%s\n' \
  "installed. next:" \
  "  vm2api-ssh-key add <id>" \
  "  docker compose -f docker-compose.yml -f docker-compose.ssh-agent.yml up -d" \
  "after upgrading these files, restart existing keys:" \
  "  systemctl restart 'vm2api-ssh-agent@*.service'"
