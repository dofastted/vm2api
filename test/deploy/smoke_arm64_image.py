#!/usr/bin/env python3
"""Check a candidate image without mounting credentials or the Docker socket."""

import argparse
import json
from pathlib import Path
import secrets
import subprocess
import time
import uuid


ROOT = Path(__file__).resolve().parents[2]
PROGRAM = r'''
import json
import os
from pathlib import Path
import secrets
import struct
import subprocess
import sys
import time
import urllib.error
import urllib.request

root = Path('/opt/vm2api')
expected = json.loads(sys.argv[1])
assert (root / 'VERSION').read_text().strip() == expected['version']
# No Node.js runtime: `node` is the shell shim for upgrade scripts that predate its removal.
assert os.uname().machine == 'aarch64'
assert Path('/usr/local/bin/node').read_bytes().startswith(b'#!/bin/sh')
assert (root / 'image-bin' / 'node-free').is_file()
for absent in (root / 'node_modules', root / 'legacy', Path('/usr/local/bin/npm'), Path('/usr/local/lib/node_modules')):
    assert not absent.exists(), absent
assert os.environ.get('DOCKER_DEFAULT_PLATFORM') != 'linux/amd64'

def elf(path, machine, static=False):
    data = path.read_bytes()
    assert data[:6] == b'\x7fELF\x02\x01', path
    assert struct.unpack_from('<H', data, 18)[0] == machine, path
    if static:
        offset = struct.unpack_from('<Q', data, 32)[0]
        size, count = struct.unpack_from('<HH', data, 54)
        assert all(struct.unpack_from('<I', data, offset + i * size)[0] != 3 for i in range(count)), path

crag = root / 'image-crag/kernels/v2/arm64'
remote = crag.parent / 'amd64'
remote_manifest = json.loads((remote / 'manifest.json').read_text())
assert remote_manifest['arch'] == 'amd64'
for member in ('crag-v2', remote_manifest['officialClaude']['path']):
    elf(remote / member, 62)
if crag.exists():
    manifest = json.loads((crag / 'manifest.json').read_text())
    assert manifest['arch'] == 'arm64' and manifest['target'] == 'aarch64-unknown-linux-gnu'
    for member in ('crag-v2', manifest['officialClaude']['path']):
        elf(crag / member, 183)
        subprocess.run([str(crag / member), '--version'], check=True, timeout=30)

# The Go helpers are gone from the image.
for retired in ('kin-worker', 'kin-slot-gate'):
    for directory in ('image-bin', 'cluster-bin-amd64'):
        assert not (root / directory / retired).exists(), directory + '/' + retired
# The exit proxy under its old file name is the same native program as kin-proxy.
assert (root / 'image-bin' / 'kin-egress').read_bytes() == (root / 'image-bin' / 'kin-proxy').read_bytes()
assert not (root / 'cluster-bin-amd64' / 'kin-egress').exists()
elf(root / 'image-bin' / 'kin-proxy', 183, static=True)
# What node slots are given: the payload's amd64 Rust proxy, not the arm64 one.
elf(root / 'cluster-bin-amd64' / 'kin-proxy', 62, static=True)
assert b'Go buildinf:' not in (root / 'cluster-bin-amd64' / 'kin-proxy').read_bytes()
# The same file is the node gate: it has to know the subcommand (x86-64, under QEMU).
gate = subprocess.run([str(root / 'cluster-bin-amd64' / 'kin-proxy'), 'slot-gate', '--help'],
                      check=True, timeout=30, capture_output=True, text=True)
assert 'kin-proxy slot-gate' in gate.stdout, gate.stdout
# Rust kin-gateway links dynamically against bookworm glibc (not static).
elf(root / 'image-bin' / 'kin-gateway', 183)
elf(Path('/usr/local/bin/docker'), 183, static=True)
subprocess.run(['docker', '--version'], check=True, timeout=10)
for name in ('kin-kernel', 'kin-codex-kernel', 'kin-oauth-auth', 'kin-computer'):
    elf(root / 'image-bin' / name, 62)
for name in ('kin-kernel', 'kin-codex-kernel'):
    loaded = subprocess.run(['/usr/lib64/ld-linux-x86-64.so.2', '--list', str(root / 'image-bin' / name)],
                            check=True, timeout=30, capture_output=True, text=True)
    assert 'not found' not in loaded.stdout + loaded.stderr, name + ': ' + loaded.stderr
# The image ships only the x86 libraries in its closure; every x86 payload must resolve.
subprocess.run([sys.executable, str(root / 'deploy' / 'check-x86-deps.py'), str(root / 'image-bin'),
                str(root / 'image-wrap-cli'), str(root / 'image-crag'), str(root / 'cluster-bin-amd64')],
               check=True, timeout=120)
for name in ('cli-node', 'cc-node'):
    binary = root / 'image-wrap-cli' / name
    # The pinned payload no longer ships cc-node (#967); check it only when present.
    if name == 'cc-node' and not binary.exists():
        print(name + ': absent (optional)')
        continue
    elf(binary, 62)
    # Deliberately not executed. Bun's JavaScriptCore aborts under qemu-user
    # before it can print a version (LocalAllocator::allocateSlowCase ->
    # MemoryExhaustion -> SIGABRT). Plain x86 execution works -- the
    # ld-linux --list above is itself an x86 binary running under QEMU -- so this
    # is specific to JSC reserving its address space, not a missing library or a
    # broken handler. Nothing else covers this call, so the gate is narrowed on
    # purpose, not because the coverage lives elsewhere: these payloads serve
    # only Codex, KVM and remote slots, which docs/ARM64.md lists as unverified
    # on ARM64. See docs/ARM64.md "x86 CLI 载荷在 qemu-user 下不可执行".
    # Do not restore the call without a support-matrix change.
    print(name + ': x86 ELF ok, --version skipped (outside the ARM64 support matrix)')

api_key = os.environ.get('VM2API_API_KEY') or secrets.token_hex(32)
env = {**os.environ, 'HOST': '127.0.0.1', 'PORT': '18787', 'KIN_AUTO_SYNC_WRAP': '0',
       'VM2API_ADMIN_PASSWORD': secrets.token_hex(24), 'VM2API_API_KEY': api_key,
       'VM2API_DB_SECRET': secrets.token_hex(32)}
server = subprocess.Popen(['/usr/local/bin/vm2api-entrypoint'], env=env,
                          stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
try:
    deadline = time.monotonic() + 45
    while True:
        assert server.poll() is None, 'control plane exited before becoming ready'
        try:
            with urllib.request.urlopen('http://127.0.0.1:18787/health', timeout=2) as response:
                assert response.status == 200
            break
        except (urllib.error.URLError, TimeoutError):
            assert time.monotonic() < deadline, 'health readiness timeout'
            time.sleep(0.5)
    # The console may become ready after /health; wait for it within the same deadline.
    while True:
        assert server.poll() is None, 'control plane exited before the console became ready'
        try:
            with urllib.request.urlopen('http://127.0.0.1:18787/console', timeout=5) as response:
                assert response.status == 200
            break
        except (urllib.error.URLError, TimeoutError):
            assert time.monotonic() < deadline, 'console readiness timeout'
            time.sleep(0.5)
    if expected.get('db_mode') == 'postgres':
        req = urllib.request.Request(
            'http://127.0.0.1:18787/api/panel/database/metrics',
            headers={'Authorization': f'Bearer {api_key}'},
        )
        with urllib.request.urlopen(req, timeout=5) as response:
            assert response.status == 200
            payload = json.loads(response.read().decode('utf-8'))
        data = payload.get('data') or {}
        db_info = data.get('database') or {}
        cache_info = data.get('cache') or {}
        assert db_info.get('engine') == 'postgres', f'expected postgres engine, got {db_info}'
        assert db_info.get('ok') is True, f'expected healthy postgres, got {db_info}'
        assert 'redis' in str(cache_info.get('mode') or '').lower(), f'expected redis cache mode, got {cache_info}'
    for name in ('kin-egress', 'kin-proxy'):
        elf(root / 'bin' / name, 183, static=True)
        assert (root / 'bin' / name).read_bytes() == (root / 'image-bin' / name).read_bytes()
    elf(root / 'bin' / 'kin-gateway', 183)
    assert (root / 'bin' / 'kin-gateway').read_bytes() == (root / 'image-bin' / 'kin-gateway').read_bytes()
finally:
    server.terminate()
    try:
        server.wait(timeout=10)
    except subprocess.TimeoutExpired:
        server.kill()
        server.wait(timeout=5)
print('PASS: native control plane, amd64 cluster helpers, x86 payload deps, QEMU computer, no Node runtime, entrypoint refresh, health and console')
'''


def cleanup_container(name):
    result = subprocess.run(["docker", "inspect", "--format", "{{.Id}} {{.State.Running}}", name],
                            capture_output=True, text=True)
    if result.returncode == 0:
        container_id, running = result.stdout.strip().split()
        if running == "true":
            subprocess.run(["docker", "stop", "--time", "5", container_id], check=False)
        subprocess.run(["docker", "container", "rm", "-f", container_id], check=False)


def wait_container_cmd(name, cmd, timeout_s=40):
    deadline = time.monotonic() + timeout_s
    while time.monotonic() < deadline:
        res = subprocess.run(["docker", "exec", name, *cmd], capture_output=True, text=True)
        if res.returncode == 0:
            return
        time.sleep(0.5)
    raise RuntimeError(f"container {name} failed readiness check: {' '.join(cmd)}")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("image")
    parser.add_argument("--db-mode", choices=("postgres", "sqlite"), default="postgres")
    args = parser.parse_args()
    expected = {"version": (ROOT / "VERSION").read_text().strip(), "db_mode": args.db_mode}
    uid = uuid.uuid4().hex[:12]
    name = f"vm2api-arm64-smoke-{uid}"
    net_name = f"vm2api-arm64-smoke-net-{uid}"
    pg_name = f"vm2api-arm64-smoke-pg-{uid}"
    redis_name = f"vm2api-arm64-smoke-redis-{uid}"
    created_net = False
    try:
        docker_cmd = ["docker", "run", "--name", name, "--platform", "linux/arm64"]
        if args.db_mode == "postgres":
            pg_pass = secrets.token_hex(16)
            redis_pass = secrets.token_hex(16)
            subprocess.run(["docker", "network", "create", "--internal", net_name], check=True)
            created_net = True
            subprocess.run(
                [
                    "docker", "run", "-d", "--name", pg_name, "--platform", "linux/arm64",
                    "--network", net_name, "--network-alias", "postgres",
                    "-e", "POSTGRES_USER=vm2api",
                    "-e", f"POSTGRES_PASSWORD={pg_pass}",
                    "-e", "POSTGRES_DB=vm2api",
                    "-e", "PGDATA=/var/lib/postgresql/data",
                    "postgres:18-alpine",
                ],
                check=True,
            )
            subprocess.run(
                [
                    "docker", "run", "-d", "--name", redis_name, "--platform", "linux/arm64",
                    "--network", net_name, "--network-alias", "redis",
                    "redis:8-alpine", "redis-server", "--save", "", "--appendonly", "no",
                    "--requirepass", redis_pass,
                ],
                check=True,
            )
            wait_container_cmd(pg_name, ["pg_isready", "-U", "vm2api", "-d", "vm2api"])
            wait_container_cmd(redis_name, ["redis-cli", "-a", redis_pass, "--no-auth-warning", "ping"])
            docker_cmd.extend([
                "--network", net_name,
                "-e", "VM2API_DB_DRIVER=postgres",
                "-e", f"DATABASE_URL=postgresql://vm2api:{pg_pass}@postgres:5432/vm2api?sslmode=disable",
                "-e", f"REDIS_URL=redis://:{redis_pass}@redis:6379/0",
            ])
        else:
            docker_cmd.extend(["--network", "none"])
        docker_cmd.extend(["-i", "--entrypoint", "python3", args.image, "-", json.dumps(expected)])
        subprocess.run(docker_cmd, input=PROGRAM, text=True, check=True, timeout=210)
    finally:
        cleanup_container(name)
        if args.db_mode == "postgres":
            cleanup_container(pg_name)
            cleanup_container(redis_name)
        if created_net:
            subprocess.run(["docker", "network", "rm", net_name], check=False)


if __name__ == "__main__":
    main()
