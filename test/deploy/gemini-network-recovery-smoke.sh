#!/usr/bin/env bash
set -euo pipefail

# Exercise the real offline recovery CLI and netfilter helper in a disposable
# filesystem/network namespace. No systemd, credentials or upstream are used.
[[ $(id -u) == 0 ]] || { echo "Run as real root (sudo); user namespaces cannot satisfy root-owned path checks." >&2; exit 1; }
root=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/../.." && pwd -P)
# Preserve sources before covering /opt; the checkout itself may live there.
staging=$(mktemp -d /tmp/gemini-network-recovery.XXXXXX)
trap 'rm -rf -- "$staging"' EXIT
for name in gemini-host.py gemini-host-egress.sh gemini_host_apparmor.py gemini_agy_patch.py; do
    cp "$root/scripts/$name" "$staging/$name"
done
unshare -mn bash -s -- "$staging" <<'NS'
set -euo pipefail
mount --make-rprivate /
mount -t tmpfs -o mode=0755 tmpfs /opt
mount -t tmpfs -o mode=0755 tmpfs /run
ip link set lo up
mkdir -p /opt/gemini-recovery/scripts
for name in gemini-host.py gemini-host-egress.sh gemini_host_apparmor.py gemini_agy_patch.py; do
    cp "$1/$name" "/opt/gemini-recovery/scripts/$name"
done
python3 - <<'PY'
import fcntl
import json
import os
from pathlib import Path
import subprocess

root = Path('/opt/gemini-recovery')
state = root / 'state'
state.mkdir()
helper = root / 'scripts/gemini-host-egress.sh'
scope = os.stat('/proc/self/ns/net').st_ino
journals = Path('/run/vm2api-gemini-networks')
journals.mkdir(mode=0o700)
envs = {}
for slot in (0, 8, 255):
    identifier = f'gemini-{slot:024x}'
    # Slot 0 belongs to a different state owner and must be left alone.
    parent = state if slot else root / 'other-state'
    directory = parent / identifier / ('.net-' + 'a' * 16)
    directory.mkdir(parents=True)
    gateway = f'198.18.{252 + slot // 64}.{4 * (slot % 64) + 1}'
    subprocess.run(['bash', str(helper), 'start', str(slot), '29256', gateway, '41080'], check=True)
    info = Path(f'/run/netns/vm2agy{slot}').stat()
    (journals / f'{scope}-{slot}.json').write_text(json.dumps({
        'directory': str(directory), 'uid': 29256, 'namespace': [info.st_dev, info.st_ino],
    }))
    if slot:
        envs[identifier] = {'id': identifier, 'slot': slot}
state_file = state / 'environments.json'
state_file.write_text(json.dumps(envs))
original = state_file.read_bytes()
command = ['/usr/bin/python3', '-I', str(root / 'scripts/gemini-host.py'),
           '--recover-networks-only', '--state', str(state), '--uid-base', '29000']
# A still-running host must prevent offline cleanup, even without its workers.
with (state / 'service.lock').open('w') as held:
    fcntl.flock(held, fcntl.LOCK_EX | fcntl.LOCK_NB)
    assert subprocess.run(command, stderr=subprocess.DEVNULL).returncode != 0
    assert Path('/run/netns/vm2agy8').exists()
subprocess.run(command, check=True)
subprocess.run(command, check=True)  # Retry is idempotent.
assert state_file.read_bytes() == original
for slot in (8, 255):
    assert not Path(f'/run/netns/vm2agy{slot}').exists()
    assert not (journals / f'{scope}-{slot}.json').exists()
    assert subprocess.run(['ip', 'link', 'show', f'vm2agy{slot}h'], capture_output=True).returncode != 0
    assert subprocess.run(['nft', 'list', 'table', 'inet', f'vm2agy{slot}'], capture_output=True).returncode != 0
assert Path('/run/netns/vm2agy0').exists()
assert (journals / f'{scope}-0.json').exists()
print('Gemini offline recovery: high slots cleaned, live service refused, foreign network preserved.')
PY
NS
