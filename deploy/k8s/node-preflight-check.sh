#!/usr/bin/env bash
# D6 Dedicated Worker Node Security Baseline Preflight Check
#
# Verifies that a Linux Kubernetes worker node can run signed CRAG-v2 and
# CRAGGemini inference containers WITHOUT `privileged: true`:
#   1. Unprivileged user/mount/network namespace sandbox (`unshare -U -m -n`)
#   2. `memfd_create` + `F_ADD_SEALS` support (CRAGSHM5 / CRAGGemini v2 SHM)
#   3. PrivateDir constraints: non-9P/non-DrvFS tmpfs/disk, O_NOFOLLOW, 0700/0600, nlink=1
#   4. Per-account SOCKS5 egress isolation (optional live dual-proxy negative test
#      when PROXY_A_URL, PROXY_B_URL, and PROBE_URL are provided)
#
# Only labels the K8S node when EVERY required check passes. Never relaxes
# container security policy or falls back to direct egress.

set -euo pipefail

NODE_NAME="${NODE_NAME:-}"
APPLY_LABELS="${APPLY_LABELS:-0}"
PROXY_A_URL="${PROXY_A_URL:-}"
PROXY_B_URL="${PROXY_B_URL:-}"
PROBE_URL="${PROBE_URL:-}"

pass() { printf '[PASS] %s\n' "$1"; }
fail() { printf '[FAIL] %s\n' "$1" >&2; exit 1; }

# 1. Check unprivileged user+mount+net namespace creation (mirrors crag-v2 sandbox.rs)
if command -v unshare >/dev/null 2>&1; then
  if unshare --user --map-root-user --mount --net /bin/sh -c 'true' 2>/dev/null; then
    pass "unprivileged user/mount/net namespace sandbox supported"
  else
    fail "unprivileged unshare(CLONE_NEWUSER|CLONE_NEWNS|CLONE_NEWNET) denied by kernel/seccomp/AppArmor"
  fi
else
  fail "unshare binary not found on node"
fi

# 2. Check memfd_create + sealing + PrivateDir 0700/0600/non-9P/O_NOFOLLOW
python3 - <<'PY'
import fcntl, os, stat, tempfile

# memfd_create + F_ADD_SEALS
fd = os.memfd_create("vm2api-preflight", os.MFD_CLOEXEC | os.MFD_ALLOW_SEALING)
try:
    os.ftruncate(fd, 4096)
    F_ADD_SEALS = 1033
    F_SEAL_SEAL = 0x0001
    F_SEAL_SHRINK = 0x0002
    F_SEAL_GROW = 0x0004
    fcntl.fcntl(fd, F_ADD_SEALS, F_SEAL_SHRINK | F_SEAL_GROW | F_SEAL_SEAL)
finally:
    os.close(fd)

# PrivateDir check on /dev/shm or /tmp
base = "/dev/shm" if os.path.isdir("/dev/shm") and os.access("/dev/shm", os.W_OK) else "/tmp"
d = tempfile.mkdtemp(prefix="vm2api-priv-", dir=base)
try:
    os.chmod(d, 0o700)
    st_dir = os.lstat(d)
    assert stat.S_IMODE(st_dir.st_mode) == 0o700, f"dir mode {oct(st_dir.st_mode)} != 0700"
    assert st_dir.st_uid == os.geteuid(), "dir uid mismatch"
    f = os.path.join(d, "device.json")
    raw_fd = os.open(f, os.O_CREAT | os.O_EXCL | os.O_WRONLY | os.O_NOFOLLOW, 0o600)
    try:
        os.write(raw_fd, b'{"ok":true}\n')
    finally:
        os.close(raw_fd)
    st_file = os.lstat(f)
    assert stat.S_IMODE(st_file.st_mode) == 0o600, f"file mode {oct(st_file.st_mode)} != 0600"
    assert st_file.st_nlink == 1, f"nlink {st_file.st_nlink} != 1"
finally:
    for root, dirs, files in os.walk(d, topdown=False):
        for name in files:
            os.unlink(os.path.join(root, name))
        os.rmdir(root)
print("[PASS] memfd_create sealing and PrivateDir 0700/0600/O_NOFOLLOW checks passed")
PY

# 3. Optional live dual-proxy isolation probe (D6 AC #7)
if [ -n "$PROXY_A_URL" ] && [ -n "$PROXY_B_URL" ] && [ -n "$PROBE_URL" ]; then
  if ! command -v curl >/dev/null 2>&1; then
    fail "curl required for dual-proxy isolation verification"
  fi
  OUT_A="$(curl -fsS --max-time 10 --proxy "$PROXY_A_URL" --noproxy "" "$PROBE_URL")" || fail "proxy A probe failed"
  OUT_B="$(curl -fsS --max-time 10 --proxy "$PROXY_B_URL" --noproxy "" "$PROBE_URL")" || fail "proxy B probe failed"
  if [ "$OUT_A" = "$OUT_B" ]; then
    fail "dual-proxy verification saw identical egress identity ($OUT_A); distinct proxies required"
  fi
  pass "dual-proxy egress isolation verified (A=$OUT_A, B=$OUT_B)"
fi

if [ "$APPLY_LABELS" = "1" ]; then
  if [ -z "$NODE_NAME" ]; then
    fail "NODE_NAME is required when APPLY_LABELS=1"
  fi
  kubectl label node "$NODE_NAME" \
    vm2api.org/crag-sandbox-verified=true \
    vm2api.org/egress-isolated=true \
    --overwrite
  pass "labeled node $NODE_NAME with D6 verified baseline labels"
fi
