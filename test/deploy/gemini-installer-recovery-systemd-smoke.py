#!/usr/bin/env python3
"""Run installer failure recovery under real root/systemd in a disposable Docker host.

Requires Docker and network access to build Debian's systemd/Python/netfilter image.
The test container has no external network, host services, or writable host mounts.
Dependencies/downloads and the long-running service are fixtures; systemctl,
file replacement, ownership checks, locking, and network recovery are real.
"""

import hashlib
import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import time
import uuid


ROOT = Path(__file__).resolve().parents[2]
UNIT = "vm2api-gemini.service"
HOST = Path("/usr/local/lib/vm2api-gemini")
STATE = Path("/var/lib/vm2api-gemini")
FIXTURE = Path("/opt/gemini-installer-smoke")
RUNTIME = (
    "scripts/gemini-host.py", "scripts/gemini_host_apparmor.py", "scripts/gemini_agy_patch.py",
    "scripts/gemini_host_account.py", "scripts/gemini_host_inference.py", "scripts/gemini_host_native.py",
    "scripts/gemini-host-egress.sh", "scripts/install-gemini-payload.mjs", "src/lib/gemini/payload.mjs",
)


def run(*args, check=True, **kwargs):
    return subprocess.run(args, check=check, text=True, capture_output=True, timeout=120, **kwargs)


def digest(path):
    info = path.stat()
    return [hashlib.sha256(path.read_bytes()).hexdigest(), info.st_mode, info.st_uid, info.st_gid]


def add_network(state, slot, uid):
    state.mkdir(parents=True, exist_ok=True)
    identifier = f"gemini-{slot:024x}"
    directory = state / identifier / (".net-" + "a" * 16)
    directory.mkdir(parents=True, exist_ok=True)
    run("bash", str(HOST / "scripts/gemini-host-egress.sh"), "start", str(slot), str(uid), "192.0.2.1", "41080")
    info = Path(f"/run/netns/vm2agy{slot}").stat()
    journals = Path("/run/vm2api-gemini-networks")
    journals.mkdir(mode=0o700, exist_ok=True)
    scope = os.stat("/proc/self/ns/net").st_ino
    (journals / f"{scope}-{slot}.json").write_text(json.dumps({
        "directory": str(directory), "uid": uid, "namespace": [info.st_dev, info.st_ino],
    }))
    (state / "environments.json").write_text(json.dumps({identifier: {"id": identifier, "slot": slot}}))
    return journals / f"{scope}-{slot}.json"


def service():
    import fcntl
    import socket

    state = Path(sys.argv[sys.argv.index("--state") + 1])
    state.mkdir(parents=True, exist_ok=True)
    with (state / "service.lock").open("w") as lock:
        fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
        if "--fail" in sys.argv:
            add_network(state, 255, 31256)
            raise SystemExit(7)
        expected = json.loads((FIXTURE / "expected.json").read_text())
        assert all(digest(Path(path)) == value for path, value in expected.items()), "mixed runtime started"
        with (FIXTURE / "starts").open("a") as output:
            output.write("old-runtime\n")
        with socket.socket(socket.AF_UNIX, socket.SOCK_DGRAM) as notify:
            notify.connect(os.environ["NOTIFY_SOCKET"].replace("@", "\0", 1))
            notify.sendall(b"READY=1")
        while True:
            time.sleep(3600)


def inside():
    assert os.geteuid() == 0 and Path("/.dockerenv").exists()
    assert os.environ.get("GEMINI_INSTALLER_SMOKE") == "1"
    assert Path("/proc/1/comm").read_text().strip() == "systemd"
    assert not HOST.exists() and not STATE.exists() and not FIXTURE.exists()
    assert run("systemctl", "show", "--property=LoadState", "--value", UNIT).stdout.strip() == "not-found"
    FIXTURE.mkdir(mode=0o755)
    run("groupadd", "--system", "vm2api")
    local_unit = Path("/etc/systemd/system") / UNIT
    vendor_unit = Path("/usr/lib/systemd/system") / UNIT
    service_script = FIXTURE / "service.py"
    shutil.copyfile(__file__, service_script)
    installer = (ROOT / "deploy/install.sh").read_text()
    start = installer.index("stop_gemini_before_runtime_replace() {")
    installer = installer[start:installer.index("\n# 从 COMPOSE_FILE", start)]
    harness = r'''
err() { echo "error:$*" >&2; }; warn() { echo "warning:$*" >&2; }
info() { :; }; ok() { :; }; env_get() { :; }
prepare_gemini_maintenance() { :; }
gemini_node_supported() { return 0; }
gemini_apparmor_userns_restricted() { return 1; }
curl() { echo 'unexpected payload initialization' >&2; return 99; }
python3() {
  if [[ $1 == -I && ${3:-} == --recover-networks-only && $FAILURE == cleanup-* ]]; then
    echo cleanup >> "$FIXTURE/cleanup-attempts"
    if [[ $FAILURE == cleanup-transient && $(wc -l < "$FIXTURE/cleanup-attempts") == 1 ]]; then
      # A real lock owner makes the first strict CLI invocation refuse cleanup.
      flock /var/lib/vm2api-gemini/service.lock /usr/bin/python3 "$@"
      return $?
    fi
  fi
  command python3 "$@"
}
fetch_gemini_host_file() {
  mkdir -p "$(dirname "$4")"
  if [[ $3 == deploy/gemini-host.service.example ]]; then
    cp "$FIXTURE/candidate.service" "$4"
  else
    cp "$REPO/$3" "$4"
    if [[ $3 == *.mjs ]]; then printf '\n// candidate\n' >> "$4";
    else printf '\n# candidate\n' >> "$4"; fi
  fi
}
install() {
  local target=${@: -1}
  if [[ $1 == -D ]]; then
    ! systemctl is-active --quiet vm2api-gemini.service || return 97
    copies=$((copies + 1))
    if [[ $FAILURE == first-copy && $copies == 1 ]]; then return 1; fi
    if [[ $FAILURE == partial-copy && $copies == 5 ]]; then
      printf 'partial runtime\n' > "$target"
      return 1
    fi
  elif [[ $target == /etc/systemd/system/vm2api-gemini.service && $FAILURE == unit ]]; then
    printf 'partial unit\n' > "$target"
    return 1
  fi
  command install "$@"
}
copies=0
'''
    unit_text = f"""[Unit]
Description=Disposable Gemini installer recovery fixture
[Service]
Type=notify
ExecStart=/usr/bin/python3 {service_script} --service --state {STATE} --uid-base 29000
TimeoutStartSec=10
Restart=no
[Install]
WantedBy=multi-user.target
"""
    (FIXTURE / "candidate.service").write_text(unit_text.replace(str(STATE), str(STATE) + "-candidate").replace("29000", "31000").replace("--service", "--service --fail"))
    count = 0
    for layout in ("local", "vendor"):
        for failure in ("first-copy", "partial-copy", "unit", "restart", "cleanup-transient", "cleanup-persistent"):
            for active, enabled in ((False, "enabled"), (True, "disabled"), (False, "enabled-runtime"), (True, "enabled-runtime")):
                for relative in RUNTIME:
                    target = HOST / relative
                    target.parent.mkdir(parents=True, exist_ok=True)
                    shutil.copyfile(ROOT / relative, target)
                if failure == "first-copy":
                    # Simulate the upstream 256-slot host before offline recovery was added.
                    host_script = HOST / "scripts/gemini-host.py"
                    host_script.write_text(host_script.read_text().replace("--recover-networks-only", "--unavailable-in-old-release"))
                original_unit = local_unit if layout == "local" else vendor_unit
                original_unit.write_text(unit_text)
                journal = add_network(STATE, 8, 29256)
                owned_record = journal.read_text()
                if failure == "cleanup-persistent":
                    mismatched = json.loads(owned_record)
                    mismatched["namespace"][1] += 1
                    journal.write_text(json.dumps(mismatched))
                refused_record = journal.read_text()
                expected = {str(HOST / name): digest(HOST / name) for name in RUNTIME}
                expected[str(original_unit)] = digest(original_unit)
                (FIXTURE / "expected.json").write_text(json.dumps(expected))
                (FIXTURE / "starts").write_text("")
                (FIXTURE / "cleanup-attempts").write_text("")
                run("systemctl", "daemon-reload")
                if enabled != "disabled":
                    run("systemctl", "enable", *(["--runtime"] if enabled == "enabled-runtime" else []), UNIT)
                if active:
                    run("systemctl", "start", UNIT)
                result = run("bash", "-c", "set -euo pipefail\n" + harness + installer +
                             '\nstatus=0\nprepare_gemini_host fixture source || status=$?\nexit "$status"\n',
                             check=False, env={**os.environ, "REPO": str(ROOT), "FIXTURE": str(FIXTURE),
                             "INSTALL_DIR": str(FIXTURE / "install"), "HOST_ARCH": "amd64", "NO_START": "0",
                             "GEMINI_PAYLOAD_SOURCE": "/manual/source", "FAILURE": failure})
                detail = f"{layout}/{failure}/active={active}: {result.stderr}"
                with (FIXTURE / "installer-cases.log").open("a") as log:
                    log.write(f"{layout}/{failure}/active={active}/enabled={enabled}\n{result.stdout}{result.stderr}\n")
                persistent = failure == "cleanup-persistent"
                assert result.returncode != 0, detail
                assert ("严格网络清理重试仍失败" if persistent else "已恢复原运行文件") in result.stderr, detail
                assert all(digest(Path(path)) == value for path, value in expected.items()), detail
                assert run("systemctl", "is-active", "--quiet", UNIT, check=False).returncode == (0 if active and not persistent else 3), detail
                assert run("systemctl", "is-enabled", UNIT, check=False).stdout.strip() == enabled, detail
                if enabled == "enabled-runtime":
                    assert not (Path("/etc/systemd/system/multi-user.target.wants") / UNIT).exists(), detail
                assert (FIXTURE / "starts").read_text().splitlines() == ["old-runtime"] * (int(active) * (1 if persistent else 2)), detail
                backups = list(HOST.glob(".prepare-backup.*"))
                assert bool(backups) == persistent, detail
                assert layout == "local" or not local_unit.exists(), detail
                if failure.startswith("cleanup-"):
                    assert (FIXTURE / "cleanup-attempts").read_text().splitlines() == ["cleanup", "cleanup"], detail
                if persistent:
                    assert journal.read_text() == refused_record, detail
                    assert Path("/run/netns/vm2agy8").exists(), detail
                    assert (backups[0] / "runtime/scripts/gemini-host.py").read_bytes() == (HOST / "scripts/gemini-host.py").read_bytes(), detail
                    # Repair only the test fixture after checking that the
                    # installer preserved the conflicting journal and network.
                    journal.write_text(owned_record)
                    run("python3", "-I", str(HOST / "scripts/gemini-host.py"), "--recover-networks-only", "--state", str(STATE), "--uid-base", "29000")
                    for backup in backups:
                        shutil.rmtree(backup)
                for slot in (8, 255):
                    assert not Path(f"/run/netns/vm2agy{slot}").exists(), detail
                    assert run("ip", "link", "show", f"vm2agy{slot}h", check=False).returncode != 0, detail
                    assert run("nft", "list", "table", "inet", f"vm2agy{slot}", check=False).returncode != 0, detail
                run("systemctl", "stop", UNIT)
                run("systemctl", "disable", UNIT)
                run("systemctl", "disable", "--runtime", UNIT)
                original_unit.unlink()
                run("systemctl", "daemon-reload")
                count += 1
                outcome = "strict retry refused, service stopped, backup and journal preserved" if persistent else "files restored, networks cleaned"
                print(f"PASS {layout}/{failure}: originally active={active}, enabled={enabled}, {outcome}", flush=True)
    print(f"Real root/systemd installer recovery: {count} cases passed.", flush=True)


def container():
    name = "gemini-installer-smoke-" + uuid.uuid4().hex[:12]
    image = name + ":local"
    log_dir = Path(os.environ["GEMINI_SMOKE_LOG_DIR"]) if os.environ.get("GEMINI_SMOKE_LOG_DIR") else None
    if log_dir is not None:
        log_dir.mkdir(parents=True, exist_ok=True)
    try:
        with tempfile.TemporaryDirectory(prefix=name) as folder:
            Path(folder, "Dockerfile").write_text(
                'FROM debian:bookworm-slim\n'
                'RUN apt-get update && DEBIAN_FRONTEND=noninteractive apt-get install -y --no-install-recommends systemd-sysv python3 iproute2 nftables util-linux\n'
                'ENV container=docker\nSTOPSIGNAL SIGRTMIN+3\nCMD ["/sbin/init"]\n')
            subprocess.run(["docker", "build", "-q", "-t", image, folder], check=True, timeout=600)
        run("docker", "run", "-d", "--name", name, "--privileged", "--cgroupns=private", "--network=none",
            "--tmpfs", "/run", "--tmpfs", "/run/lock", "--env", "GEMINI_INSTALLER_SMOKE=1",
            "--mount", f"type=bind,src={ROOT},dst=/workspace,readonly", image)
        for _ in range(50):
            if run("docker", "exec", name, "systemctl", "is-system-running", check=False).stdout.strip() in ("running", "degraded"):
                break
            time.sleep(0.2)
        else:
            raise RuntimeError("disposable systemd did not start")
        subprocess.run(["docker", "exec", name, "python3", "/workspace/test/deploy/" + Path(__file__).name, "--inside"], check=True, timeout=300)
    finally:
        if log_dir is not None:
            for filename, command in (
                ("systemd-journal.log", ["journalctl", "--unit", UNIT, "--no-pager"]),
                ("installer-cases.log", ["cat", str(FIXTURE / "installer-cases.log")]),
            ):
                result = run("docker", "exec", name, *command, check=False)
                (log_dir / filename).write_text(result.stdout + result.stderr)
        run("docker", "rm", "-f", name, check=False)
        run("docker", "image", "rm", image, check=False)


if __name__ == "__main__":
    if "--service" in sys.argv:
        service()
    elif sys.argv[1:] == ["--inside"]:
        inside()
    else:
        assert len(sys.argv) == 1, "usage: python3 test/deploy/gemini-installer-recovery-systemd-smoke.py"
        container()
