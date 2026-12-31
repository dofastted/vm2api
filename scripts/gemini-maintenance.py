#!/usr/bin/env python3
"""Root-owned fixed-action Gemini maintenance over a local Unix socket."""

import argparse
from contextlib import contextmanager
import ctypes
from datetime import datetime, timezone
import fcntl
import grp
import hashlib
import http.client
import json
import os
from pathlib import Path
import platform
import re
import secrets
import shutil
import signal
import socket
import socketserver
import stat
import struct
import subprocess
import sys
import tempfile
import threading
import time

_SCRIPT_DIR = Path(__file__).resolve().parent


def run_configured_bundle():
    """Continue as the daemon of the bundle the configuration names.

    Updating the installed copy next to bundles/ takes several file replacements; the
    configuration is one. Running the bundle's own code makes that single replacement the
    switch between releases, so a power cut leaves the old or the new one, never a mix.
    Runs before the helper imports below, which could already be from another release.
    """
    if len(sys.argv) < 3 or sys.argv[1] != "--config":
        return
    config = Path(sys.argv[2])
    bundle = Path(json.loads(config.read_bytes())["bundle_dir"])
    if bundle.parent != _SCRIPT_DIR.parent / "bundles" or ".." in bundle.parts:
        return
    script = bundle / "scripts" / Path(__file__).name
    for leaf in (config, script):
        for path in (leaf, *leaf.parents):
            info = path.lstat()
            expected = stat.S_ISREG if path == leaf else stat.S_ISDIR
            if not expected(info.st_mode) or info.st_uid != 0 or info.st_mode & 0o022:
                raise ValueError("untrusted maintenance bundle")
    os.execv("/usr/bin/python3", ["/usr/bin/python3", "-I", str(script), *sys.argv[1:]])


if __name__ == "__main__":
    try:
        run_configured_bundle()
    except (OSError, ValueError, KeyError, TypeError):
        print("Gemini maintenance setup failed", file=sys.stderr)
        sys.exit(1)

if str(_SCRIPT_DIR) not in sys.path:
    sys.path.insert(0, str(_SCRIPT_DIR))

from gemini_agy_patch import (
    AGY_PATCHED_SHA256,
    AGY_UNPATCHED_SHA256,
    agy_version_ge,
    agy_version_satisfies_policy,
    classify_agy,
    file_sha256,
    inspect_agy_patch,
    patch_agy,
    parse_agy_semver,
    resolve_payload_agy_policy,
)
from gemini_host_apparmor import (
    APPARMOR_MARKER,
    APPARMOR_PROFILE_NAME,
    GEMINI_BWRAP_ENTRY,
    apparmor_profile_bytes,
    bwrap_userns_mediated,
    install_managed_bwrap,
    managed_bwrap_entry_configured,
    managed_bwrap_required,
)


SOCKET = Path("/run/vm2api-gemini-maintenance/control.sock")
ACTIONS = {
    "diagnose",
    "install",
    "repair",
    "recover",
    "update_cli",
    "update_native",
    "rollback",
}
RELEASE_ACTIONS = {"install", "repair", "update_cli", "update_native"}
FORCE_ACTIONS = ACTIONS - {"diagnose"}
# Not in ACTIONS: it takes a version instead of a release and can never be forced.
SYNC_ACTION = "sync_host"
SYNC_VERSION = re.compile(r"[0-9]{1,9}\.[0-9]{1,9}\.[0-9]{1,9}")
# The only source of code this daemon may install as root. Never read from a request, a
# configuration file or the environment.
SYNC_REPOSITORY = "dofastted/vm2api"
SYNC_INSTALLER = "https://raw.githubusercontent.com/{}/v{}/deploy/install.sh"
SYNC_COMMAND = "sync-gemini-maintenance"
SYNC_UNIT = "vm2api-gemini-host-sync.service"
SYNC_TIMEOUT_SECONDS = 1200
MAINTENANCE_ROOT = Path("/usr/local/lib/vm2api-gemini-maintenance")
# Exit codes of `install.sh sync-gemini-maintenance`.
SYNC_EXIT_CODES = {
    10: "sync_download_failed",
    11: "busy",
    12: "sync_apply_failed",
    13: "sync_restore_failed",
}
FORCE_DRAIN_GRACE_SECONDS = 8.0
FORCE_DRAIN_POLL_SECONDS = 0.2
FORCE_INTERRUPT_SETTLE_SECONDS = 3.0
SERVICE_HEALTH_PROBE_TIMEOUT_SECONDS = 15.0
SERVICE_HEALTH_PROBE_POLL_SECONDS = 0.25
HEADER_LIMIT = 8192
BODY_LIMIT = 2048
SNAPSHOT_LIMIT = 256 * 1024
REQUEST_TIMEOUT = 2


class Failure(Exception):
    def __init__(self, status, code):
        super().__init__(code)
        self.status = status
        self.code = code


RUNTIME_FILES = (
    "scripts/gemini-host.py",
    "scripts/gemini_host_account.py",
    "scripts/gemini_host_inference.py",
    "scripts/gemini_host_native.py",
    "scripts/gemini-host-egress.sh",
    "bin/kin-egress",
    "scripts/gemini_host_apparmor.py",
    "scripts/gemini_agy_patch.py",
    "config/capacity-defaults.json",
)
# The payload verifier: one file that is on every released runtime file list.
VERIFIER = "scripts/gemini_agy_patch.py"
MEMBERS = ("manifest.json", "manifest.sig", "agy", "craggemini", "libagy_bridge.so")
ASSETS = (
    *[name for name in MEMBERS if name != "agy"],
    "gemini-ed25519.pub",
    "gemini-release.json",
)
CRAG_MEMBERS = (
    "manifest.json",
    "agy",
    "craggemini",
    "craggemini.payload.enc",
    "libagy_bridge.so",
    "crag-license-public.pem",
)
CRAG_ASSETS = tuple(name for name in CRAG_MEMBERS if name != "agy")
SYSTEMD_UNIT = "vm2api-gemini.service"
OAUTH_ENV_FILE = "/etc/vm2api/gemini-oauth.env"
UNIT_LIMIT_NOFILE = "65535:524288"
POSTGRES_ENV_FILE = "/etc/vm2api/gemini-postgres.env"
APPARMOR_SERVICE = "apparmor.service"
APPARMOR_PROFILE_CONTENT = apparmor_profile_bytes()
SANDBOX_ERROR_CODES = frozenset(
    {
        "gemini_sandbox_apparmor_restricted",
        "gemini_sandbox_unavailable",
        "gemini_crag_host_dir_permission_denied",
        "gemini_crag_host_dir_missing",
    }
)
SYSTEM_ENV = {
    "PATH": "/usr/sbin:/usr/bin:/sbin:/bin",
    "LANG": "C",
    "SYSTEMD_PAGER": "",
    "SYSTEMD_COLORS": "0",
    "DEBIAN_FRONTEND": "noninteractive",
}
SAFE_PATH = re.compile(r"/[A-Za-z0-9._/-]+")
SAFE_VERSION = re.compile(r"[A-Za-z0-9][A-Za-z0-9.-]{0,63}")
HEX = re.compile(r"[0-9a-f]{64}")
IDENTIFIER = re.compile(r"[A-Za-z0-9][A-Za-z0-9._-]{0,127}")
GEMINI_PAYLOAD_TAG = re.compile(
    r"\Apayload-\d{4}\.\d{2}\.\d{2}-gemini-(\d+\.\d+\.\d+(?:-rc\.\d+)?)\Z"
)
BUNDLE_DIR_VERSION = re.compile(
    r"\Abundle-v?(\d{1,9}\.\d{1,9}\.\d{1,9}(?:-rc\.\d{1,9})?)(?:\.[A-Za-z0-9_-]+)?\Z"
)
MAX_MEMBER = 512 * 1024 * 1024


def fail(code, status=503):
    return Failure(status, "gemini_maintenance_" + code)


def strict_object(pairs):
    result = {}
    for key, value in pairs:
        if key in result:
            raise ValueError("duplicate JSON key")
        result[key] = value
    return result


def parse_json(data):
    def invalid_constant(_):
        raise ValueError("non-JSON constant")

    return json.loads(
        data.decode("utf-8"),
        object_pairs_hook=strict_object,
        parse_constant=invalid_constant,
    )


def canonical(value):
    if (
        not isinstance(value, str)
        or len(value) > 1024
        or not SAFE_PATH.fullmatch(value)
    ):
        raise ValueError("invalid path")
    path = Path(value)
    if (
        str(path) != value
        or path.anchor != "/"
        or path == Path("/")
        or ".." in path.parts
    ):
        raise ValueError("noncanonical path")
    return path


def require_root(path, kind):
    canonical(str(path))
    for entry in reversed(path.parents):
        info = entry.lstat()
        if not stat.S_ISDIR(info.st_mode) or info.st_uid != 0 or info.st_mode & 0o022:
            raise ValueError("untrusted path ancestor")
    info = path.lstat()
    if not kind(info.st_mode) or info.st_uid != 0 or info.st_mode & 0o022:
        raise ValueError("untrusted path")
    return info


def exists(path):
    return os.path.lexists(path)


def root_dir(path, mode=0o755):
    if not exists(path):
        if path.parent != Path("/"):
            root_dir(path.parent)
        path.mkdir(mode=mode, exist_ok=True)
        # Service UMask is private; runtime payload parents must be traversable by slot UIDs.
        path.chmod(mode)
    require_root(path, stat.S_ISDIR)


def open_regular(path, limit, *, trusted=True):
    if trusted:
        require_root(path, stat.S_ISREG)
        fd = os.open(path, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK)
    else:
        # Open the app artifact by inode, rejecting links, FIFOs and devices
        # before obtaining a readable descriptor, even if bin is app-owned.
        require_root(path.parent.parent, stat.S_ISDIR)
        parent = os.open(path.parent, os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW)
        try:
            handle = os.open(path.name, os.O_PATH | os.O_NOFOLLOW, dir_fd=parent)
            try:
                info = os.fstat(handle)
                if not stat.S_ISREG(info.st_mode) or not 0 < info.st_size <= limit:
                    raise ValueError("invalid app artifact")
                fd = os.open(f"/proc/self/fd/{handle}", os.O_RDONLY | os.O_NONBLOCK)
            finally:
                os.close(handle)
        finally:
            os.close(parent)
    try:
        info = os.fstat(fd)
        if (
            not stat.S_ISREG(info.st_mode)
            or not 0 < info.st_size <= limit
            or (trusted and (info.st_uid != 0 or info.st_mode & 0o022))
        ):
            raise ValueError("invalid file")
        return os.fdopen(fd, "rb")
    except BaseException:
        os.close(fd)
        raise


def read_root(path, limit):
    with open_regular(path, limit) as source:
        result = source.read(limit + 1)
    if not 0 < len(result) <= limit:
        raise ValueError("invalid file size")
    return result


def read_optional(path, limit):
    try:
        return read_root(path, limit)
    except FileNotFoundError:
        return None


def fsync_dir(path):
    fd = os.open(path, os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW)
    try:
        os.fsync(fd)
    finally:
        os.close(fd)


def sync_tree(directory):
    # Staging created exclusively by the broker and its signed payload installer.
    for parent, _, files in os.walk(directory, topdown=False):
        for name in files:
            with (Path(parent) / name).open("rb") as source:
                os.fsync(source.fileno())
        fsync_dir(parent)


def atomic_file(target, data, mode=0o600):
    require_root(target.parent, stat.S_ISDIR)
    if exists(target):
        require_root(target, stat.S_ISREG)
    if data is None:
        target.unlink(missing_ok=True)
    else:
        fd, name = tempfile.mkstemp(prefix=".gemini-write-", dir=target.parent)
        try:
            with os.fdopen(fd, "wb") as output:
                output.write(data)
                os.fchmod(output.fileno(), mode)
                output.flush()
                os.fsync(output.fileno())
            os.replace(name, target)
        finally:
            Path(name).unlink(missing_ok=True)
    fsync_dir(target.parent)


def copy_file(source, target, mode, *, pin=None, trusted=True):
    """Copy only a bounded regular file; make the target visible after checking the pin."""
    root_dir(target.parent)
    if exists(target):
        require_root(target, stat.S_ISREG)
    digest = hashlib.sha256()
    count = 0
    maximum = pin["size"] if pin is not None else MAX_MEMBER
    fd, name = tempfile.mkstemp(prefix=".gemini-copy-", dir=target.parent)
    try:
        with os.fdopen(fd, "wb") as output, open_regular(
            source, maximum, trusted=trusted
        ) as stream:
            while chunk := stream.read(1024 * 1024):
                count += len(chunk)
                if count > maximum:
                    raise ValueError("invalid file size")
                if pin is not None:
                    digest.update(chunk)
                output.write(chunk)
            if not count or (
                pin is not None
                and (count != maximum or digest.hexdigest() != pin["sha256"])
            ):
                raise ValueError("pin mismatch")
            os.fchmod(output.fileno(), mode)
            output.flush()
            os.fsync(output.fileno())
        os.replace(name, target)
        fsync_dir(target.parent)
    finally:
        Path(name).unlink(missing_ok=True)


def hash_pin(path, pin):
    digest = hashlib.sha256()
    with open_regular(path, pin["size"]) as source:
        remaining = pin["size"]
        while remaining:
            chunk = source.read(min(remaining, 1024 * 1024))
            if not chunk:
                return False
            remaining -= len(chunk)
            digest.update(chunk)
        return not source.read(1) and digest.hexdigest() == pin["sha256"]


def valid_pin(value):
    return (
        isinstance(value, dict)
        and set(value) == {"size", "sha256"}
        and type(value["size"]) is int
        and 0 < value["size"] <= MAX_MEMBER
        and isinstance(value["sha256"], str)
        and HEX.fullmatch(value["sha256"])
    )


def identity(path, kind):
    if not exists(path):
        return None
    info = require_root(path, kind)
    return [info.st_dev, info.st_ino]


def exchange(left, right):
    """Never create a window without current; unsupported filesystems fail safely."""
    libc = ctypes.CDLL(None, use_errno=True)
    renameat2 = getattr(libc, "renameat2", None)
    if renameat2 is None:
        raise fail("atomic_exchange_unavailable")
    renameat2.argtypes = (
        ctypes.c_int,
        ctypes.c_char_p,
        ctypes.c_int,
        ctypes.c_char_p,
        ctypes.c_uint,
    )
    renameat2.restype = ctypes.c_int
    if renameat2(-100, os.fsencode(left), -100, os.fsencode(right), 2):
        raise fail("atomic_exchange_failed")
    fsync_dir(left.parent)
    if left.parent != right.parent:
        fsync_dir(right.parent)


def durable_rename(source, target):
    source.rename(target)
    fsync_dir(target.parent)
    if source.parent != target.parent:
        fsync_dir(source.parent)


def command(argv, timeout, code, *, capture=False, success=(0,), purchase_required_exit=None):
    # Only fixed commands against root-owned paths reach here. Kill a fetcher's
    # verifier too if the outer timeout expires. Nothing in child output is logged.
    try:
        with tempfile.TemporaryFile() if capture else open(os.devnull, "w+b") as output:
            child = subprocess.Popen(
                argv,
                stdin=subprocess.DEVNULL,
                stdout=output,
                stderr=subprocess.DEVNULL,
                cwd="/",
                env=SYSTEM_ENV,
                start_new_session=True,
            )
            try:
                result = child.wait(timeout=timeout)
            except subprocess.TimeoutExpired:
                try:
                    os.killpg(child.pid, signal.SIGKILL)
                except ProcessLookupError:
                    pass
                child.wait()
                raise fail(code + "_timeout") from None
            if purchase_required_exit is not None and result == purchase_required_exit:
                raise Failure(403, "gemini_purchase_required")
            if result not in success:
                raise fail(code)
            if capture:
                output.seek(0)
                data = output.read(8193)
                if len(data) > 8192:
                    raise fail(code)
                return data
    except OSError:
        raise fail(code) from None


class UnixHTTP(http.client.HTTPConnection):
    def __init__(self, path, timeout=1):
        super().__init__("localhost", timeout=timeout)
        self.path = str(path)

    def connect(self):
        with_socket = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        self.sock = with_socket
        with_socket.settimeout(self.timeout)
        with_socket.connect(self.path)


class SystemService:
    def __init__(self, runtime_socket):
        self.runtime_socket = runtime_socket

    def info(self):
        raw = command(
            [
                "/usr/bin/systemctl",
                "show",
                "--no-pager",
                "-p",
                "LoadState",
                "-p",
                "ActiveState",
                "-p",
                "MainPID",
                "-p",
                "ControlGroup",
                "-p",
                "FragmentPath",
                "-p",
                "DropInPaths",
                "-p",
                "AppArmorProfile",
                "-p",
                "ExecMainStartTimestampMonotonic",
                SYSTEMD_UNIT,
            ],
            1,
            "systemd_unavailable",
            capture=True,
            success=(0, 1, 4),
        )
        info = dict(
            line.split("=", 1)
            for line in raw.decode("utf-8").splitlines()
            if "=" in line
        )
        if not info.get("LoadState") or not info.get("ActiveState"):
            raise fail("systemd_unavailable")
        return info

    def apparmor_load_state(self):
        raw = command(
            [
                "/usr/bin/systemctl",
                "show",
                "--no-pager",
                "-p",
                "LoadState",
                APPARMOR_SERVICE,
            ],
            2,
            "apparmor_unavailable",
            capture=True,
            success=(0, 1, 4),
        )
        info = dict(
            line.split("=", 1)
            for line in raw.decode("utf-8", errors="replace").splitlines()
            if "=" in line
        )
        return info.get("LoadState", "").strip()

    def start_host_sync(self, installer, version, install_dir):
        """Update this daemon from a unit of its own: the update restarts this one."""
        # A failed run stays loaded so that its exit code can be read; clear it first.
        command(
            ["/usr/bin/systemctl", "reset-failed", SYNC_UNIT],
            15,
            "sync_start_failed",
            success=(0, 1, 5),
        )
        command(
            [
                "/usr/bin/systemd-run",
                "--quiet",
                "--no-ask-password",
                "--unit=" + SYNC_UNIT,
                "--description=vm2api Gemini host component sync",
                f"--property=RuntimeMaxSec={SYNC_TIMEOUT_SECONDS}",
                "/usr/bin/bash",
                str(installer),
                SYNC_COMMAND,
                "--version",
                "v" + version,
                "--dir",
                str(install_dir),
            ],
            30,
            "sync_start_failed",
        )

    def host_sync_state(self):
        """(still running, exit code or None when it did not exit by itself)."""
        raw = command(
            ["/usr/bin/systemctl", "show", "--no-pager"]
            + ["--property=ActiveState,Result,ExecMainCode,ExecMainStatus", SYNC_UNIT],
            5,
            "systemd_unavailable",
            capture=True,
            success=(0, 1, 4),
        )
        info = dict(
            line.split("=", 1) for line in raw.decode("utf-8").splitlines() if "=" in line
        )
        if info.get("ActiveState") not in {"inactive", "failed"}:
            return True, None
        exited = info.get("Result") == "exit-code" and info.get("ExecMainCode") == "1"
        return False, int(info["ExecMainStatus"]) if exited else None

    def _require_runtime_socket(self):
        try:
            # The socket may be group-writeable but its parent must not be.
            require_root(self.runtime_socket.parent, stat.S_ISDIR)
            info_socket = self.runtime_socket.lstat()
            if (
                not stat.S_ISSOCK(info_socket.st_mode)
                or info_socket.st_uid != 0
                or stat.S_IMODE(info_socket.st_mode) != 0o660
            ):
                raise fail("runtime_unreachable")
        except (OSError, ValueError):
            raise fail("runtime_unreachable") from None

    def _probe_runtime_busy(self):
        self._require_runtime_socket()
        client = UnixHTTP(self.runtime_socket)
        try:
            client.request(
                "POST",
                "/maintenance-status",
                b"{}",
                {"Content-Type": "application/json"},
            )
            response = client.getresponse()
            result = parse_json(response.read(65))
            if (
                response.status != 200
                or not isinstance(result, dict)
                or set(result) != {"busy"}
                or type(result["busy"]) is not bool
            ):
                raise fail("runtime_unreachable")
            return result["busy"]
        except Failure:
            raise
        except (OSError, http.client.HTTPException, ValueError, RecursionError):
            raise fail("runtime_unreachable") from None
        finally:
            client.close()

    def _cgroup_extra_pids(self, info, *, active):
        group = info.get("ControlGroup") or "/system.slice/" + SYSTEMD_UNIT
        try:
            canonical(group)
            group_path = Path("/sys/fs/cgroup") / group[1:]
            main = int(info.get("MainPID", "0")) if active else 0
            if not Path("/sys/fs/cgroup/cgroup.controllers").exists() and active:
                raise fail("runtime_unreachable")
            if not group_path.exists():
                if active:
                    raise fail("runtime_unreachable")
                return []
            extra = []
            for parent, _, _ in os.walk(
                group_path, onerror=lambda error: (_ for _ in ()).throw(error)
            ):
                with (Path(parent) / "cgroup.procs").open() as processes:
                    for raw_pid in processes:
                        text_pid = raw_pid.strip()
                        if not text_pid:
                            continue
                        pid = int(text_pid)
                        if pid > 0 and pid != main:
                            extra.append(pid)
            return extra
        except Failure:
            raise
        except (OSError, ValueError):
            raise fail("runtime_unreachable") from None

    def ensure_idle(self, info):
        state = info.get("ActiveState")
        if state not in {"active", "inactive", "failed"}:
            raise fail("busy", 409)
        active = state == "active"
        if active and self._probe_runtime_busy():
            raise fail("busy", 409)
        # A child orphaned within the unit must not be killed by a restart. The
        # runtime admission lock prevents new children while we inspect the cgroup.
        extra = self._cgroup_extra_pids(info, active=active)
        if extra:
            if active and self._quiesce_idle_pools():
                deadline = time.monotonic() + 5.0
                while (
                    self._cgroup_extra_pids(info, active=active)
                    and time.monotonic() < deadline
                ):
                    time.sleep(0.1)
            if self._cgroup_extra_pids(info, active=active):
                raise fail("busy", 409)

    def _quiesce_idle_pools(self):
        """Ask an idle gemini-host to stop warm resident pools (never active requests)."""
        # Stopping multiple warm per-account shards synchronously can exceed the
        # 1s default probe timeout; give quiesce enough room to drain cleanly.
        client = UnixHTTP(self.runtime_socket, timeout=30)
        try:
            client.request(
                "POST",
                "/maintenance-quiesce",
                b"{}",
                {"Content-Type": "application/json"},
            )
            response = client.getresponse()
            if response.status == 404:
                return False
            result = parse_json(response.read(256))
            if (
                response.status != 200
                or not isinstance(result, dict)
                or type(result.get("busy")) is not bool
            ):
                raise fail("runtime_unreachable")
            if result["busy"]:
                raise fail("busy", 409)
            return True
        except Failure:
            raise
        except (OSError, http.client.HTTPException, ValueError, RecursionError):
            raise fail("runtime_unreachable") from None
        finally:
            client.close()

    def set_maintenance_drain(self, active=True):
        """Toggle maintenance draining mode on gemini-host; returns None if legacy host lacks endpoint."""
        self._require_runtime_socket()
        client = UnixHTTP(self.runtime_socket, timeout=30)
        try:
            payload = b'{"active":true}' if active else b'{"active":false}'
            client.request(
                "POST",
                "/maintenance-drain",
                payload,
                {"Content-Type": "application/json"},
            )
            response = client.getresponse()
            if response.status == 404:
                return None
            result = parse_json(response.read(1024))
            if (
                response.status != 200
                or not isinstance(result, dict)
                or type(result.get("busy")) is not bool
            ):
                raise fail("runtime_unreachable")
            return result
        except Failure:
            raise
        except (OSError, http.client.HTTPException, ValueError, RecursionError):
            raise fail("runtime_unreachable") from None
        finally:
            client.close()

    def interrupt_active_work(self):
        """Force-interrupt all in-flight tasks and resident pools on gemini-host."""
        self._require_runtime_socket()
        client = UnixHTTP(self.runtime_socket, timeout=30)
        try:
            client.request(
                "POST",
                "/maintenance-interrupt",
                b"{}",
                {"Content-Type": "application/json"},
            )
            response = client.getresponse()
            if response.status == 404:
                return None
            result = parse_json(response.read(1024))
            if (
                response.status != 200
                or not isinstance(result, dict)
                or type(result.get("busy")) is not bool
            ):
                raise fail("runtime_unreachable")
            return result
        except Failure:
            raise
        except (OSError, http.client.HTTPException, ValueError, RecursionError):
            raise fail("runtime_unreachable") from None
        finally:
            client.close()

    def _kill_cgroup_extra_procs(self, info, *, active):
        extra = self._cgroup_extra_pids(info, active=active)
        if not extra:
            return []
        for sig, wait_seconds in ((signal.SIGTERM, 1.5), (signal.SIGKILL, 1.5)):
            for pid in extra:
                try:
                    os.kill(pid, sig)
                except (ProcessLookupError, PermissionError):
                    pass
            deadline = time.monotonic() + wait_seconds
            while time.monotonic() < deadline:
                extra = self._cgroup_extra_pids(info, active=active)
                if not extra:
                    return []
                time.sleep(0.1)
        return self._cgroup_extra_pids(info, active=active)

    def drain_and_interrupt(
        self,
        info,
        *,
        phase_cb=None,
        grace_seconds=None,
        poll_seconds=None,
    ):
        """Gracefully drain in-flight work for 5-10s, then force-interrupt stragglers and clean cgroup."""
        state = info.get("ActiveState")
        if state not in {"active", "inactive", "failed"}:
            if callable(phase_cb):
                phase_cb("interrupting")
            self.stop()
            return {"draining": False, "interrupted": True}
        active = state == "active"
        if not active:
            if self._cgroup_extra_pids(info, active=False):
                if callable(phase_cb):
                    phase_cb("interrupting")
                self._kill_cgroup_extra_procs(info, active=False)
            return {"draining": False, "interrupted": False}
        if callable(phase_cb):
            phase_cb("draining")
        drain_result = self.set_maintenance_drain(True)
        drain_supported = drain_result is not None
        if not drain_supported:
            try:
                self._quiesce_idle_pools()
            except Failure as error:
                if error.code != "gemini_maintenance_busy":
                    raise
        grace = (
            FORCE_DRAIN_GRACE_SECONDS
            if grace_seconds is None
            else max(0.0, float(grace_seconds))
        )
        poll = (
            FORCE_DRAIN_POLL_SECONDS
            if poll_seconds is None
            else max(0.02, float(poll_seconds))
        )
        deadline = time.monotonic() + grace
        while True:
            busy = self._probe_runtime_busy()
            extra = self._cgroup_extra_pids(info, active=True)
            if not busy and extra:
                if drain_supported:
                    self.set_maintenance_drain(True)
                else:
                    try:
                        self._quiesce_idle_pools()
                    except Failure as error:
                        if error.code != "gemini_maintenance_busy":
                            raise
                extra = self._cgroup_extra_pids(info, active=True)
            if not busy and not extra:
                return {"draining": drain_supported, "interrupted": False}
            if time.monotonic() >= deadline:
                break
            time.sleep(min(poll, max(0.01, deadline - time.monotonic())))
        if callable(phase_cb):
            phase_cb("interrupting")
        if drain_supported:
            interrupted = self.interrupt_active_work()
        else:
            interrupted = None
        if interrupted is None:
            self.stop()
            self._kill_cgroup_extra_procs(info, active=False)
            return {"draining": False, "interrupted": True}
        settle_deadline = time.monotonic() + FORCE_INTERRUPT_SETTLE_SECONDS
        while time.monotonic() < settle_deadline:
            if not self._probe_runtime_busy() and not self._cgroup_extra_pids(
                info, active=True
            ):
                return {"draining": True, "interrupted": True}
            time.sleep(min(poll, 0.1))
        self._kill_cgroup_extra_procs(info, active=True)
        return {"draining": True, "interrupted": True}

    def verify_started(self, *, timeout_seconds=None, poll_seconds=None):
        """Confirm vm2api-gemini.service is active and serving /maintenance-status."""
        timeout = (
            SERVICE_HEALTH_PROBE_TIMEOUT_SECONDS
            if timeout_seconds is None
            else max(0.1, float(timeout_seconds))
        )
        poll = (
            SERVICE_HEALTH_PROBE_POLL_SECONDS
            if poll_seconds is None
            else max(0.02, float(poll_seconds))
        )
        deadline = time.monotonic() + timeout
        while True:
            try:
                live = self.info()
                if live.get("ActiveState") == "active":
                    self._probe_runtime_busy()
                    return True
            except (Failure, OSError, ValueError):
                pass
            if time.monotonic() >= deadline:
                raise fail("service_health_failed")
            time.sleep(min(poll, max(0.01, deadline - time.monotonic())))

    def reload(self):
        command(["/usr/bin/systemctl", "daemon-reload"], 15, "systemd_reload_failed")

    def start(self):
        command(
            ["/usr/bin/systemctl", "restart", SYSTEMD_UNIT], 100, "service_start_failed"
        )

    def stop(self):
        command(["/usr/bin/systemctl", "stop", SYSTEMD_UNIT], 45, "service_stop_failed")

    def set_enabled(self, enabled):
        command(
            ["/usr/bin/systemctl", "enable" if enabled else "disable", SYSTEMD_UNIT],
            15,
            "service_enable_failed",
        )


def version_order(value):
    match = re.fullmatch(
        r"(\d{1,9})\.(\d{1,9})\.(\d{1,9})(?:-rc\.(\d{1,9}))?", value or ""
    )
    if match is None:
        return None
    major, minor, patch, rc = match.groups()
    return int(major), int(minor), int(patch), rc is None, int(rc or 0)


def _normalize_release_version(value):
    if not isinstance(value, str):
        return None
    cleaned = value.strip()
    if cleaned.startswith("v"):
        cleaned = cleaned[1:]
    return cleaned if version_order(cleaned) is not None else None


def read_verifier(path):
    result = parse_json(read_root(path, 1024))
    if (
        not isinstance(result, dict)
        or set(result) != {"manifest_sha256", "code_sha256"}
        or not all(isinstance(v, str) and HEX.fullmatch(v) for v in result.values())
    ):
        raise ValueError("invalid release verifier")
    return result


def timestamp():
    return datetime.now(timezone.utc).isoformat(timespec="seconds")


def has_payload_cli(path):
    # Releases that verify payloads with Node ship this module without the CLI.
    return b'"install-payload"' in read_root(path, 1 << 20)


class Maintenance:
    def __init__(
        self,
        install_dir,
        bundle_dir,
        *,
        runtime_dir=Path("/usr/local/lib/vm2api-gemini"),
        state_dir=Path("/var/lib/vm2api-gemini"),
        unit=Path("/etc/systemd/system/vm2api-gemini.service"),
        runtime_socket=Path("/run/vm2api-gemini/control.sock"),
        trust_dir=Path("/etc/vm2api"),
        service=None,
        host_root=Path("/"),
    ):
        if os.geteuid() != 0:
            raise ValueError("root required")
        self.install = canonical(str(install_dir))
        self.bundle = canonical(str(bundle_dir))
        self.runtime = canonical(str(runtime_dir))
        self.state = canonical(str(state_dir))
        self.unit = canonical(str(unit))
        self.runtime_socket = canonical(str(runtime_socket))
        self.trust = canonical(str(trust_dir))
        self.host_root = (
            Path("/") if str(host_root) == "/" else canonical(str(host_root))
        )
        self.service = (
            service if service is not None else SystemService(self.runtime_socket)
        )
        require_root(self.install, stat.S_ISDIR)
        require_root(self.bundle, stat.S_ISDIR)
        require_root(self.unit.parent, stat.S_ISDIR)
        self.current = self.install / "share/gemini/current"
        self.transaction = self.current.parent / ".maintenance-transaction"
        self.backup = self.current.parent / ".maintenance-rollback"
        for target in (self.runtime, self.state, self.current.parent):
            if (
                target == self.bundle
                or target in self.bundle.parents
                or self.bundle in target.parents
            ):
                raise ValueError("bundle overlaps mutable targets")
        root_dir(self.state, 0o711)
        self.lockfile = self.state / "maintenance.lock"
        self.stage_lockfile = self.state / "maintenance-stage.lock"
        self.pending = self.state / "maintenance.pending"
        self.sync_record_file = self.state / "host-sync.json"
        self.activation = self.state / "release-activation.json"
        self.public_key = self.trust / "gemini-ed25519.pub"
        self.manual_release = self.trust / "gemini-release.json"
        self.descriptor = self.bundle / "deploy/payload.json"
        self.crag_bundle = False
        self.release, self.pins, self.egress_pin = self.read_bundle()
        # Optional display metadata for manually signed manifests that use the
        # same CLI binary. The signed verifier, not this pattern, checks hashes.
        require_root(self.bundle / VERIFIER, stat.S_ISREG)
        self.known_cli = AGY_UNPATCHED_SHA256
        self.known_cli_digests = {AGY_UNPATCHED_SHA256, AGY_PATCHED_SHA256}
        self.guard = threading.Lock()
        self.job = None
        self.verified = {}
        self.last_inspection = 0.0
        self.inspecting = False
        self.egress_ok = None
        self.agy_patch_status = None
        self.agy_patch_cache = None
        self.agy_version_cache = None
        self.sandbox_status = None
        self.sandbox_checked_at = 0.0

    @classmethod
    def from_config(cls, path):
        value = parse_json(read_root(canonical(str(path)), 4096))
        if not isinstance(value, dict) or set(value) != {"install_dir", "bundle_dir"}:
            raise ValueError("invalid maintenance configuration")
        return cls(canonical(value["install_dir"]), canonical(value["bundle_dir"]))

    def read_bundle(self):
        descriptor = parse_json(read_root(self.descriptor, 256 * 1024))
        catalog = parse_json(read_root(self.bundle / "catalog.json", 8192))
        if not isinstance(descriptor, dict) or not isinstance(catalog, list):
            raise ValueError("invalid release catalog")
        default = descriptor.get("geminiDefaultLinuxAmd64")
        release, pins = None, {}
        if default is None:
            if catalog:
                raise ValueError("local-only Gemini bundle must have an empty release catalog")
            pub_pin_block = descriptor.get("geminiPublicKeyPin")
            pub_pin = (
                pub_pin_block.get("crag-license-public.pem")
                if isinstance(pub_pin_block, dict)
                else None
            )
            if valid_pin(pub_pin):
                pins = {"crag-license-public.pem": pub_pin}
        else:
            if (
                len(catalog) != 1
                or not isinstance(catalog[0], dict)
                or set(catalog[0]) != {"id", "version", "cli_version"}
            ):
                raise ValueError("invalid release catalog")
            release = catalog[0]
            if (
                not isinstance(release["id"], str)
                or not IDENTIFIER.fullmatch(release["id"])
                or not all(
                    isinstance(release[key], str) and SAFE_VERSION.fullmatch(release[key])
                    for key in ("version", "cli_version")
                )
            ):
                raise ValueError("invalid release catalog")
            if (
                not isinstance(default, dict)
                or default.get("tag") != release["id"]
                or not release["id"].endswith("-gemini-" + release["version"])
            ):
                raise ValueError("catalog does not refer to bundled Gemini tag")
            pins = default.get("assets")
            if (
                not isinstance(pins, dict)
                or set(pins) not in (set(ASSETS), set(CRAG_ASSETS))
                or not all(map(valid_pin, pins.values()))
            ):
                raise ValueError("invalid Gemini asset pins")
        self.crag_bundle = set(pins) == set(CRAG_ASSETS) or (
            default is None and "crag-license-public.pem" in pins
        )
        files = descriptor.get("files")
        if not isinstance(files, list):
            raise ValueError("missing egress pin")
        entries = [
            {k: v for k, v in f.items() if k in {"size", "sha256"}}
            for f in files
            if isinstance(f, dict)
            and f.get("path") == "bin/kin-egress"
            and f.get("asset") == "kin-egress"
        ]
        if len(entries) != 1 or not valid_pin(entries[0]):
            raise ValueError("invalid egress pin")
        return release, pins, entries[0]

    @contextmanager
    def maintenance_lock(self, exclusive=True):
        fd = os.open(
            self.lockfile, os.O_CREAT | os.O_RDWR | os.O_NOFOLLOW | os.O_NONBLOCK, 0o600
        )
        try:
            info = os.fstat(fd)
            if (
                not stat.S_ISREG(info.st_mode)
                or info.st_uid != 0
                or stat.S_IMODE(info.st_mode) != 0o600
                or info.st_nlink != 1
            ):
                raise fail("lock_invalid")
            try:
                fcntl.flock(
                    fd, (fcntl.LOCK_EX if exclusive else fcntl.LOCK_SH) | fcntl.LOCK_NB
                )
            except BlockingIOError:
                raise fail("busy", 409) from None
            yield
        finally:
            os.close(fd)

    def resolve_release(self, release_id):
        if release_id is None:
            if self.release is not None:
                return {**self.release, "pinned": True}
            if self.crag_bundle:
                # No release is bundled: the newest one this host's subscription may
                # download, known only once it was fetched and verified.
                return {"id": None, "version": None, "cli_version": None, "pinned": False}
            raise fail("local_payload_source_required", 409)
        if self.release is not None and release_id == self.release["id"]:
            return {**self.release, "pinned": True}
        if self.crag_bundle:
            match = GEMINI_PAYLOAD_TAG.fullmatch(release_id)
            if match:
                return {
                    "id": release_id,
                    "version": match.group(1),
                    "cli_version": self.release["cli_version"] if self.release else "1.5.20",
                    "pinned": False,
                }
        if self.release is None:
            raise fail("local_payload_source_required", 409)
        raise fail("unknown_release", 400)

    @contextmanager
    def stage_lock(self):
        state_dir = getattr(self, "state", None)
        lock_path = getattr(self, "stage_lockfile", None) or (
            state_dir / "maintenance-stage.lock" if state_dir is not None else None
        )
        if lock_path is None:
            yield
            return
        fd = os.open(
            lock_path, os.O_CREAT | os.O_RDWR | os.O_NOFOLLOW | os.O_NONBLOCK, 0o600
        )
        try:
            info = os.fstat(fd)
            if (
                not stat.S_ISREG(info.st_mode)
                or info.st_uid != 0
                or stat.S_IMODE(info.st_mode) != 0o600
                or info.st_nlink != 1
            ):
                raise fail("lock_invalid")
            try:
                fcntl.flock(fd, fcntl.LOCK_EX | fcntl.LOCK_NB)
            except BlockingIOError:
                raise fail("busy", 409) from None
            yield
        finally:
            os.close(fd)

    def running_version(self):
        """The release whose code this process runs, or None when that is not certain."""
        if _SCRIPT_DIR != self.bundle / "scripts":
            try:
                for name in (
                    "gemini-maintenance.py",
                    "gemini_host_apparmor.py",
                    "gemini_agy_patch.py",
                ):
                    if (_SCRIPT_DIR / name).read_bytes() != read_root(
                        self.bundle / "scripts" / name, 1 << 22
                    ):
                        return None
            except (OSError, ValueError):
                return None
        return self.bundle_version()

    def runtime_state(self, service_info):
        """Whether vm2api-gemini.service runs the host scripts of this bundle."""
        scripts = [name for name in RUNTIME_FILES if name != "bin/kin-egress"]
        try:
            options = self.unit_args(self.unit_bytes())
            if not options or not exists(self.runtime / "scripts/gemini-host.py"):
                return "not_installed"
            changed_at = 0.0
            for name in scripts:
                path = self.runtime / name
                if read_root(path, 1 << 22) != read_root(self.bundle / name, 1 << 22):
                    return "pending"
                changed_at = max(changed_at, path.lstat().st_ctime)
            egress = self.runtime / "bin/kin-egress"
            if options["--egress"] == str(egress) and not self.egress_matches(egress):
                return "pending"
            # Files replaced without a restart: the process still runs the previous ones.
            started = int(service_info.get("ExecMainStartTimestampMonotonic") or 0) / 1e6
            if service_info.get("ActiveState") == "active" and started:
                if changed_at > time.time() - (time.monotonic() - started):
                    return "pending"
        except FileNotFoundError:
            return "pending"
        except (Failure, OSError, ValueError):
            return "unknown"
        return "current"

    def sync_blocked(self):
        """Hosts whose files do not come from the official repository stay manual."""
        if exists(self.install / ".git"):
            return "gemini_maintenance_sync_source_install"
        try:
            raw = read_optional(self.bundle / "REPOSITORY", 256)
        except (OSError, ValueError):
            raw = b""
        # install.sh of older releases leaves no record.
        if raw is not None and raw.decode("utf-8", "replace").strip() != SYNC_REPOSITORY:
            return "gemini_maintenance_sync_fork_install"
        return None

    def read_sync_record(self):
        try:
            raw = read_optional(self.sync_record_file, 1024)
            value = parse_json(raw) if raw is not None else None
        except (OSError, ValueError, RecursionError):
            return None
        if (
            not isinstance(value, dict)
            or set(value) != {"version", "stage", "status", "error_code", "attempts", "at"}
            or not isinstance(value["version"], str)
            or not SYNC_VERSION.fullmatch(value["version"])
            or value["stage"] not in {"maintenance", "runtime"}
            or value["status"] not in {"running", "completed", "failed"}
            or type(value["attempts"]) is not int
            or type(value["at"]) is not int
        ):
            return None
        return value

    def write_sync_record(self, record):
        atomic_file(self.sync_record_file, json.dumps(record).encode())

    def settle_sync_record(self):
        """The record, with a run nobody follows any more judged by what really happened.

        The update restarts this daemon, and a kill or power cut ends it anywhere. What
        counts is the code this process runs, not what the record hoped for.
        """
        record = self.read_sync_record()
        if record is None or record["status"] != "running":
            return record
        with self.guard:
            if self.job and self.job["status"] == "running":
                return record
        exit_code = None
        if record["stage"] == "maintenance":
            running, exit_code = self.service.host_sync_state()
            if running:
                return record
            done = self.running_version() == record["version"]
        elif exists(self.pending):
            # recover_interrupted_sync() is putting the host back.
            return record
        else:
            done = self.runtime_state(self.service.info()) == "current"
        return self.finish_sync_record(
            record, None if done else SYNC_EXIT_CODES.get(exit_code, "sync_interrupted")
        )

    def finish_sync_record(self, record, code):
        if code is not None and not code.startswith("gemini_"):
            code = "gemini_maintenance_" + code
        record = {
            **record,
            "status": "failed" if code else "completed",
            "error_code": code,
            "at": int(time.time()),
        }
        self.write_sync_record(record)
        return record

    def recover_interrupted_sync(self):
        """Finish or undo a host script swap that was cut off.

        Its journal blocks every request until somebody recovers it, and nobody is
        watching a job that no person started.
        """
        record = self.read_sync_record()
        if (
            record is None
            or (record["stage"], record["status"]) != ("runtime", "running")
            or not exists(self.pending)
        ):
            return
        try:
            with self.maintenance_lock(exclusive=True):
                self.finish_transaction()
        except Exception:
            self.finish_sync_record(record, "sync_interrupted")

    def sync_view(self, service_info):
        """What the control plane needs to decide on a sync. Kept out of `job`: control
        planes before this action reject a snapshot whose job has an unknown name."""
        try:
            record = self.settle_sync_record()
        except (Failure, OSError, ValueError):
            record = self.read_sync_record()
        with self.guard:
            job = self.job.copy() if self.job else {}
        phase = job.get("phase") if job.get("action") == SYNC_ACTION else None
        view = {
            "blocked": self.sync_blocked(),
            "runtime": self.runtime_state(service_info),
            "last": None,
        }
        if record is not None:
            view["last"] = {
                **{k: record[k] for k in ("version", "stage", "status", "error_code", "attempts")},
                "phase": phase if record["status"] == "running" else None,
                "age_seconds": max(0, int(time.time()) - record["at"]),
            }
        return view

    def start_sync(self, version):
        blocked = self.sync_blocked()
        if blocked:
            raise Failure(409, blocked)
        current = self.running_version()
        if current is None:
            raise fail("sync_version_unknown", 409)
        if version_order(version) < version_order(current):
            raise fail("sync_downgrade_blocked", 409)
        if exists(self.pending):
            raise fail("incomplete", 409)
        info = self.service.info()
        if version_order(version) > version_order(current):
            stage = "maintenance"
        elif self.runtime_state(info) == "pending":
            stage = "runtime"
            # Waiting for an idle host is not an attempt: refuse before recording one.
            if info.get("ActiveState") == "active" and self.service._probe_runtime_busy():
                raise fail("busy", 409)
        else:
            return self.snapshot()
        previous = self.settle_sync_record()
        if previous is not None and previous["status"] == "running":
            raise fail("busy", 409)
        failed_before = (
            previous is not None
            and (previous["version"], previous["stage"], previous["status"])
            == (version, stage, "failed")
        )
        with self.guard:
            if self.job and self.job["status"] == "running":
                raise fail("busy", 409)
            record = {
                "version": version,
                "stage": stage,
                "status": "running",
                "error_code": None,
                "attempts": previous["attempts"] + 1 if failed_before else 1,
                "at": int(time.time()),
            }
            self.write_sync_record(record)
            self.job = {
                "id": secrets.token_hex(16),
                "action": SYNC_ACTION,
                "status": "running",
                "phase": "checking",
                "error_code": None,
                "started_at": timestamp(),
                "finished_at": None,
            }
            threading.Thread(
                target=self.run_sync, args=(record, previous), daemon=True
            ).start()
        return self.snapshot()

    def run_sync(self, record, previous):
        code = "gemini_maintenance_operation_failed"
        try:
            if record["stage"] == "maintenance":
                self.sync_maintenance(record["version"])
            else:
                with self.stage_lock():
                    self.operate_force(SYNC_ACTION, None, interrupt=False)
            code = None
        except Failure as error:
            code = error.code
        except Exception:
            pass
        finally:
            try:
                if record["stage"] == "runtime" and code == "gemini_maintenance_busy":
                    # Still waiting for an idle moment, not a failed attempt.
                    atomic_file(
                        self.sync_record_file,
                        json.dumps(previous).encode() if previous else None,
                    )
                else:
                    self.finish_sync_record(record, code)
            except (OSError, ValueError):
                pass
            with self.guard:
                self.last_inspection = 0.0
                self.sandbox_status = None
                self.sandbox_checked_at = 0.0
                self.job.update(
                    status="failed" if code else "completed",
                    phase="failed" if code else "completed",
                    error_code=code,
                    finished_at=timestamp(),
                )

    def sync_maintenance(self, version):
        """Fetch the installer of an official release and let it replace this daemon.

        No maintenance lock here: requests must keep flowing while the network is slow.
        """
        self.phase("fetching")
        work = MAINTENANCE_ROOT / "host-sync"
        root_dir(work, 0o700)
        installer = work / "install.sh"
        candidate = work / "install.sh.new"
        candidate.unlink(missing_ok=True)
        command(
            [
                "/usr/bin/curl",
                "--fail",
                "--silent",
                "--proto",
                "=https",
                "--connect-timeout",
                "10",
                "--max-time",
                "60",
                "--max-filesize",
                str(1 << 20),
                "--output",
                str(candidate),
                SYNC_INSTALLER.format(SYNC_REPOSITORY, version),
            ],
            70,
            "sync_download_failed",
        )
        try:
            content = read_root(candidate, 1 << 20)
        except (OSError, ValueError):
            raise fail("sync_download_failed") from None
        if SYNC_COMMAND.encode() not in content:
            raise fail("sync_download_failed")
        command(["/usr/bin/bash", "-n", str(candidate)], 15, "sync_download_failed")
        os.replace(candidate, installer)
        fsync_dir(work)
        self.phase("installing")
        self.service.start_host_sync(installer, version, self.install)
        # A successful update ends this process before the loop does; the next daemon
        # settles the record.
        deadline = time.monotonic() + SYNC_TIMEOUT_SECONDS + 60
        while time.monotonic() < deadline:
            time.sleep(0.5)
            try:
                running, exit_code = self.service.host_sync_state()
            except Failure:
                continue
            if not running:
                raise fail(SYNC_EXIT_CODES.get(exit_code, "sync_interrupted"))
        raise fail("sync_interrupted")

    def start_job(self, action, release_id, force=False):
        if action not in ACTIONS or (
            release_id is not None and action not in RELEASE_ACTIONS
        ):
            raise fail("invalid_action", 400)
        if type(force) is not bool or (force and action not in FORCE_ACTIONS):
            raise fail("invalid_request", 400)
        if release_id is not None:
            self.resolve_release(release_id)
        with self.guard:
            if self.job and self.job["status"] == "running":
                raise fail("busy", 409)
            self.job = {
                "id": secrets.token_hex(16),
                "action": action,
                "status": "running",
                "phase": "checking",
                "error_code": None,
                "started_at": timestamp(),
                "finished_at": None,
            }
            admitted = self.job.copy()
            worker = threading.Thread(
                target=self.run_job,
                args=(action, release_id, force) if force else (action, release_id),
                daemon=True,
            )
            worker.start()
        snapshot = self.snapshot()
        if snapshot["job"] is None or snapshot["job"]["id"] != admitted["id"]:
            snapshot["job"] = admitted
        return snapshot

    def phase(self, phase):
        with self.guard:
            self.job["phase"] = phase

    def _verify_service_healthy(self, *, rollback=False):
        verify_fn = getattr(self.service, "verify_started", None)
        if not callable(verify_fn):
            return
        try:
            verify_fn()
        except Failure:
            if rollback:
                raise fail("rollback_failed") from None
            raise
        except Exception:
            raise fail("rollback_failed" if rollback else "service_health_failed") from None

    def _drain_for_force(self, info):
        drain_fn = getattr(self.service, "drain_and_interrupt", None)
        if callable(drain_fn):
            return drain_fn(info, phase_cb=self.phase)
        self.phase("draining")
        try:
            self.service.ensure_idle(info)
            return {"draining": False, "interrupted": False}
        except Failure as error:
            if error.code != "gemini_maintenance_busy":
                raise
            self.phase("interrupting")
            self.service.stop()
            return {"draining": False, "interrupted": True}

    def run_job(self, action, release_id, force=False):
        code = None
        try:
            if force and action != "diagnose":
                with self.stage_lock():
                    if exists(self.pending):
                        with self.maintenance_lock(exclusive=True):
                            info = self.service.info()
                            self._drain_for_force(info)
                            self.phase("restoring")
                            self.finish_transaction()
                    self.operate_force(action, release_id)
            else:
                with self.maintenance_lock(exclusive=action != "diagnose"):
                    if action == "diagnose":
                        self.phase("diagnosing")
                        self.inspect(force_sandbox=True)
                    else:
                        info = self.service.info()
                        self.service.ensure_idle(info)
                        if exists(self.pending):
                            self.phase("restoring")
                            self.finish_transaction()
                            info = self.service.info()
                            self.service.ensure_idle(info)
                        self.operate(action, release_id, info)
        except Failure as error:
            code = error.code
        except Exception:
            code = "gemini_maintenance_operation_failed"
        finally:
            with self.guard:
                self.last_inspection = 0.0
                if action != "diagnose":
                    self.agy_patch_status = None
                    self.agy_patch_cache = None
                    self.agy_version_cache = None
                    self.sandbox_status = None
                    self.sandbox_checked_at = 0.0
                self.job.update(
                    status="failed" if code else "completed",
                    phase="failed" if code else "completed",
                    error_code=code,
                    finished_at=timestamp(),
                )

    def inspect_later(self):
        with self.guard:
            if self.inspecting or (self.job and self.job["status"] == "running"):
                return
            if self.last_inspection and time.monotonic() - self.last_inspection < 10:
                return
            self.inspecting = True
            self.last_inspection = time.monotonic()

        def run():
            try:
                # Inspection is read-only. Sample identities before and after
                # verification so a concurrent rename cannot cache stale facts.
                self.inspect()
            except (Failure, OSError, ValueError, RecursionError):
                pass
            finally:
                with self.guard:
                    self.inspecting = False

        threading.Thread(target=run, daemon=True).start()

    def snapshot(self):
        self.inspect_later()
        checks = []

        def check(name, status, code=None):
            checks.append({"id": name, "state": status, "code": code})

        systemd = True
        try:
            info = self.service.info()
        except (Failure, OSError, ValueError):
            info = {}
            systemd = False
        installed = exists(self.unit) or info.get("LoadState") == "loaded"
        active = info.get("ActiveState") == "active"
        supported = sys.platform == "linux" and platform.machine() in {
            "x86_64",
            "amd64",
        }
        pending = exists(self.pending)
        check(
            "platform",
            "pass" if supported else "fail",
            None if supported else "gemini_payload_unsupported_host",
        )
        check(
            "systemd",
            "pass" if systemd else "fail",
            None if systemd else "gemini_maintenance_systemd_unavailable",
        )
        check(
            "runtime_service",
            "pass" if active else "warning",
            None if active else "gemini_maintenance_service_inactive",
        )
        check(
            "maintenance",
            "fail" if pending else "pass",
            "gemini_maintenance_incomplete" if pending else None,
        )
        host_bundle_ver = self.running_version()
        control_ver = self.control_plane_version()
        if host_bundle_ver is not None and control_ver is not None:
            bundle_outdated = version_order(host_bundle_ver) < version_order(
                control_ver
            )
            check(
                "host_bundle",
                "warning" if bundle_outdated else "pass",
                "gemini_host_bundle_outdated" if bundle_outdated else None,
            )
        payload = self.payload_status(pending)
        assessment = {
            "installed": "pass",
            "awaiting_redemption": "warning",
            "unverified": "warning",
            "not_configured": "warning",
        }.get(payload["state"], "fail")
        check(
            "signed_payload",
            assessment,
            payload["issue"]
            or (
                "gemini_release_redemption_required"
                if payload["activation_required"]
                else None
            ),
        )
        with self.guard:
            egress_ok = self.egress_ok
            agy_patch = self.agy_patch_status
            job = self.job.copy() if self.job else None
        if job is not None and job["action"] == SYNC_ACTION:
            job = None
        if agy_patch is None:
            agy_patch = (
                ("warning", "gemini_payload_not_installed")
                if not exists(self.current)
                else ("warning", "gemini_maintenance_agy_patch_unverified")
            )
        check("agy_patch", agy_patch[0], agy_patch[1])
        agy = self.assess_agy_version()
        agy_policy = self.payload_agy_policy() if exists(self.current) else None
        if not exists(self.current):
            check("agy_version", "warning", "gemini_payload_not_installed")
        elif agy["issue"] in {"missing", "not_executable"}:
            check("agy_version", "fail", "gemini_maintenance_agy_missing")
        elif agy["issue"] == "unsupported" or (
            agy_policy is not None
            and agy["version"] is not None
            and not agy_version_satisfies_policy(
                agy["version"], agy_policy, strict_target=False
            )
        ):
            check("agy_version", "warning", "gemini_maintenance_agy_unsupported")
        else:
            check("agy_version", "pass", None)
        check(
            "pinned_egress",
            "pass" if egress_ok else "warning" if egress_ok is None else "fail",
            (
                None
                if egress_ok
                else (
                    "gemini_maintenance_egress_unverified"
                    if egress_ok is None
                    else "gemini_maintenance_egress_invalid"
                )
            ),
        )
        tools = all(
            shutil.which(tool, path=SYSTEM_ENV["PATH"])
            for tool in ("ip", "nft", "setpriv", "bwrap", "curl", "openvt")
        )
        check(
            "runtime_tools",
            "pass" if tools else "warning",
            None if tools else "gemini_oauth_tools_missing",
        )
        try:
            with open("/proc/sys/net/ipv4/ip_forward", "rb") as sysctl:
                forward = sysctl.read(4).strip() == b"1"
        except OSError:
            forward = False
        check(
            "ipv4_forwarding",
            "pass" if forward else "warning",
            None if forward else "gemini_maintenance_ipv4_forwarding_disabled",
        )
        sandbox_state, sandbox_code = self.assess_sandbox(
            info, force_live=False, allow_live_cache=True
        )
        check("sandbox", sandbox_state, sandbox_code)
        # A local recovery is not a Google/OAuth/network qualification.
        check("google_qualification", "warning", "gemini_maintenance_google_not_tested")
        rollback = {"available": False, "version": None}
        if not pending:
            try:
                record = self.backup_record()
                unit = read_optional(self.backup / "before/unit", 65536)
                verified = self.cached_payload(
                    self.backup / "payload", unit, self.backup / "before/runtime"
                )
                if (
                    verified
                    and isinstance(verified, dict)
                    and verified["digest"] == record["digest"]
                ):
                    rollback = {"available": True, "version": verified["version"]}
            except (Failure, OSError, ValueError, RecursionError, KeyError):
                pass
        compatible = (
            supported
            and not pending
            and (
                not exists(self.current)
                or self.can_update(payload["version"], payload["cli_version"])
            )
        )
        return {
            "available": True,
            "install_dir": str(self.install),
            "service": {"installed": installed, "active": active},
            "payload": payload,
            "releases": (
                [
                    {
                        **self.release,
                        "compatible": compatible,
                        "installed": payload["state"]
                        in {"installed", "awaiting_redemption"}
                        and self.current_digest() == self.pins["manifest.json"]["sha256"],
                    }
                ]
                if self.release is not None
                else []
            ),
            "rollback": rollback,
            "checks": checks,
            "job": job,
            **({"supports_remote_releases": True} if self.crag_bundle else {}),
            **({"host_bundle_version": host_bundle_ver} if host_bundle_ver else {}),
            **({"control_plane_version": control_ver} if control_ver else {}),
            "host_sync": self.sync_view(info),
        }

    def can_update(self, version, cli_version, target_version=None, target_cli_version=None):
        effective_target = target_version or (self.release["version"] if self.release else None)
        if effective_target is None:
            return False
        installed = version_order(version)
        target = version_order(effective_target)
        if installed is None or target is None or installed > target:
            return False
        if self.crag_bundle:
            # CRAGGemini dynamically binds to any installed official agy CLI version,
            # so a host-upgraded agy (e.g. 1.5.20 > 1.5.9) must never block craggemini updates.
            return True
        cli = version_order(cli_version)
        target_cli = version_order(target_cli_version or self.release["cli_version"])
        return cli is not None and target_cli is not None and cli <= target_cli

    def current_digest(self):
        try:
            return hashlib.sha256(
                read_root(self.current / "manifest.json", 65536)
            ).hexdigest()
        except (OSError, ValueError):
            return None

    def bundle_version(self):
        try:
            raw = read_optional(self.bundle / "VERSION", 128)
            if raw is not None:
                parsed = _normalize_release_version(raw.decode("utf-8"))
                if parsed is not None:
                    return parsed
        except (OSError, ValueError, UnicodeDecodeError):
            pass
        match = BUNDLE_DIR_VERSION.fullmatch(self.bundle.name)
        return _normalize_release_version(match[1]) if match else None

    def control_plane_version(self):
        dir_fd = -1
        fd = -1
        try:
            dir_fd = os.open(
                self.install, os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW
            )
            fd = os.open(
                "VERSION", os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK, dir_fd=dir_fd
            )
            info = os.fstat(fd)
            if not stat.S_ISREG(info.st_mode) or not 0 < info.st_size <= 128:
                return None
            raw = os.read(fd, 129)
            if not 0 < len(raw) <= 128:
                return None
            return _normalize_release_version(raw.decode("utf-8"))
        except (OSError, ValueError, UnicodeDecodeError):
            return None
        finally:
            if fd >= 0:
                os.close(fd)
            if dir_fd >= 0:
                os.close(dir_fd)

    def unit_bytes(self):
        return read_optional(self.unit, 65536)

    def unit_args(self, data):
        if data is None:
            return {}
        text = data.decode("utf-8")
        lines = [
            line.strip()
            for line in text.splitlines()
            if line.lstrip().startswith("ExecStart=")
        ]
        if len(lines) != 1 or any(
            line.rstrip().endswith("\\") for line in text.splitlines()
        ):
            raise fail("unsupported_service_config")
        argv = lines[0][len("ExecStart=") :].split()
        if argv[:3] != [
            "/usr/bin/python3",
            "-I",
            str(self.runtime / "scripts/gemini-host.py"),
        ]:
            raise fail("unsupported_service_config")
        arg = argv[3:]
        allowed = {
            "--state",
            "--payload",
            "--payload-source",
            "--public-key",
            "--release-verifier",
            "--default-public-key",
            "--default-release-verifier",
            "--crag-host-dir",
            "--egress",
            "--socket",
            "--gateway-group",
            "--uid-base",
        }
        options = dict(zip(arg[::2], arg[1::2]))
        if (
            len(arg) % 2
            or len(arg) != 2 * len(options)
            or set(options) - allowed
            or {
                "--state",
                "--payload",
                "--public-key",
                "--egress",
                "--socket",
                "--gateway-group",
                "--uid-base",
            }
            - set(options)
            or options["--state"] != str(self.state)
            or options["--payload"] != str(self.current)
            or options["--socket"] != str(self.runtime_socket)
            or not IDENTIFIER.fullmatch(options["--gateway-group"])
            or not re.fullmatch(r"[0-9]{4,5}", options["--uid-base"])
            or ("--default-public-key" in options)
            != ("--default-release-verifier" in options)
        ):
            raise fail("unsupported_service_config")
        for name, value in options.items():
            if name not in {"--gateway-group", "--uid-base"}:
                canonical(value)
        return options

    def _host_path(self, relative):
        root = getattr(self, "host_root", Path("/"))
        return root / os.fspath(relative).lstrip("/")

    def _read_sys_text(self, relative, limit=64):
        path = self._host_path(relative)
        try:
            with open(path, "rb") as stream:
                return stream.read(limit).decode("utf-8", errors="replace").strip()
        except OSError:
            return None

    def apparmor_enabled(self):
        return self._read_sys_text("/sys/module/apparmor/parameters/enabled") in {
            "Y",
            "1",
            "yes",
        }

    def apparmor_userns_restricted(self):
        return (
            self.apparmor_enabled()
            and self._read_sys_text(
                "/proc/sys/kernel/apparmor_restrict_unprivileged_userns"
            )
            == "1"
        )

    def apparmor_profile_loaded(self):
        path = self._host_path("/sys/kernel/security/apparmor/profiles")
        try:
            with open(path, "rb") as stream:
                raw = stream.read(2 * 1024 * 1024)
        except OSError:
            return False
        for line in raw.decode("utf-8", errors="replace").splitlines():
            parts = line.split()
            if parts and parts[0] == APPARMOR_PROFILE_NAME:
                return True
        return False

    def unit_apparmor_profiles(self, data):
        if data is None:
            return []
        try:
            text = data.decode("utf-8")
        except UnicodeDecodeError:
            raise fail("unsupported_service_config") from None
        section = ""
        profiles = []
        for raw_line in text.splitlines():
            trimmed = raw_line.strip()
            if not trimmed or trimmed.startswith(("#", ";")):
                continue
            if trimmed.startswith("[") and trimmed.endswith("]"):
                section = trimmed
                continue
            if trimmed.startswith("AppArmorProfile="):
                if section != "[Service]":
                    raise fail("unsupported_service_config")
                profiles.append(trimmed.split("=", 1)[1].strip())
        return profiles

    def check_unit_apparmor_conflict(self, unit_data, service_info=None):
        profiles = self.unit_apparmor_profiles(unit_data)
        if any(value != APPARMOR_PROFILE_NAME for value in profiles):
            raise fail("unsupported_service_config")
        live_profile = (service_info or {}).get("AppArmorProfile", "").strip()
        if live_profile and live_profile != APPARMOR_PROFILE_NAME:
            raise fail("unsupported_service_config")

    def attach_unit_apparmor(self, data):
        self.check_unit_apparmor_conflict(data)
        try:
            text = data.decode("utf-8")
        except UnicodeDecodeError:
            raise fail("unsupported_service_config") from None
        lines = text.splitlines()
        section = ""
        has_unit = False
        has_service = False
        has_after = False
        has_requires = False
        has_profile = False
        for raw_line in lines:
            trimmed = raw_line.strip()
            if not trimmed or trimmed.startswith(("#", ";")):
                continue
            if trimmed.startswith("[") and trimmed.endswith("]"):
                section = trimmed
                if section == "[Unit]":
                    has_unit = True
                elif section == "[Service]":
                    has_service = True
                continue
            if section == "[Unit]":
                if trimmed.startswith("After="):
                    if APPARMOR_SERVICE in trimmed.split("=", 1)[1].split():
                        has_after = True
                elif trimmed.startswith("Requires="):
                    if APPARMOR_SERVICE in trimmed.split("=", 1)[1].split():
                        has_requires = True
            elif section == "[Service]":
                if trimmed.startswith("AppArmorProfile="):
                    has_profile = True
        if not has_unit or not has_service:
            raise fail("unsupported_service_config")
        if has_after and has_requires and has_profile:
            return data
        out = []
        section = ""
        emitted_unit = False
        emitted_service = False
        pending_blanks = []

        def flush_section():
            nonlocal emitted_unit, emitted_service
            if section == "[Unit]" and not emitted_unit:
                if not has_after:
                    out.append(f"After={APPARMOR_SERVICE}")
                if not has_requires:
                    out.append(f"Requires={APPARMOR_SERVICE}")
                emitted_unit = True
            elif section == "[Service]" and not emitted_service:
                if not has_profile:
                    out.append(f"AppArmorProfile={APPARMOR_PROFILE_NAME}")
                emitted_service = True

        for raw_line in lines:
            trimmed = raw_line.strip()
            if not trimmed:
                pending_blanks.append(raw_line)
                continue
            if trimmed.startswith("[") and trimmed.endswith("]"):
                flush_section()
                out.extend(pending_blanks)
                pending_blanks.clear()
                section = trimmed
                out.append(raw_line)
                continue
            out.extend(pending_blanks)
            pending_blanks.clear()
            out.append(raw_line)
        flush_section()
        out.extend(pending_blanks)
        suffix = "\n" if text.endswith("\n") else ""
        return ("\n".join(out) + suffix).encode("utf-8")

    def prepare_apparmor(self, service_info, before):
        if not self.apparmor_userns_restricted():
            return False
        parser = shutil.which("apparmor_parser", path=SYSTEM_ENV["PATH"])
        if not parser:
            raise fail("apparmor_unavailable")
        abi = self._host_path("/etc/apparmor.d/abi/4.0")
        if not abi.is_file():
            raise fail("apparmor_unavailable")
        load_state_fn = getattr(self.service, "apparmor_load_state", None)
        if not callable(load_state_fn) or load_state_fn() != "loaded":
            raise fail("apparmor_unavailable")
        self.check_unit_apparmor_conflict(before, service_info)
        profile_dir = self._host_path("/etc/apparmor.d")
        profile = profile_dir / APPARMOR_PROFILE_NAME
        try:
            require_root(profile_dir, stat.S_ISDIR)
        except (OSError, ValueError):
            raise fail("apparmor_policy_conflict") from None
        if exists(profile):
            try:
                info = profile.lstat()
            except OSError:
                raise fail("apparmor_policy_conflict") from None
            if not stat.S_ISREG(info.st_mode):
                raise fail("apparmor_policy_conflict")
            try:
                existing = read_root(profile, 65536)
            except (OSError, ValueError):
                raise fail("apparmor_policy_conflict") from None
            lines = existing.splitlines()
            if not lines or lines[0] != APPARMOR_MARKER.encode("ascii"):
                raise fail("apparmor_policy_conflict")
        bwrap_entry = None
        if bwrap_userns_mediated(host_root=self._host_path("/")):
            try:
                bwrap_entry = install_managed_bwrap(host_root=self._host_path("/"))
            except (OSError, FileNotFoundError) as err:
                raise fail("apparmor_unavailable") from err
        profile_content = apparmor_profile_bytes(bwrap_entry=bwrap_entry)
        fd, tmp_name = tempfile.mkstemp(prefix=".vm2api-gemini.", dir=profile_dir)
        tmp_path = Path(tmp_name)
        try:
            with os.fdopen(fd, "wb") as output:
                output.write(profile_content)
                os.fchmod(output.fileno(), 0o644)
                output.flush()
                os.fsync(output.fileno())
            command([parser, "-Q", "-K", str(tmp_path)], 15, "apparmor_load_failed")
            command([parser, "-r", "-K", str(tmp_path)], 15, "apparmor_load_failed")
            os.replace(tmp_path, profile)
            fsync_dir(profile_dir)
        finally:
            tmp_path.unlink(missing_ok=True)
        return True

    def query_live_sandbox(self, *, force=False):
        try:
            require_root(self.runtime_socket.parent, stat.S_ISDIR)
            info_socket = self.runtime_socket.lstat()
            if (
                not stat.S_ISSOCK(info_socket.st_mode)
                or info_socket.st_uid != 0
                or stat.S_IMODE(info_socket.st_mode) != 0o660
            ):
                return None
        except (OSError, ValueError):
            return None
        client = UnixHTTP(self.runtime_socket)
        client.timeout = 4.5
        try:
            payload = b'{"force":true}' if force else b"{}"
            client.request(
                "POST",
                "/maintenance-sandbox",
                payload,
                {"Content-Type": "application/json"},
            )
            response = client.getresponse()
            if response.status == 404:
                return None
            result = parse_json(response.read(256))
            if (
                response.status != 200
                or not isinstance(result, dict)
                or not {"ok", "code"}.issubset(result)
                or type(result["ok"]) is not bool
            ):
                return None
            if result["ok"]:
                return ("pass", None)
            code = result.get("code")
            if isinstance(code, str) and code in SANDBOX_ERROR_CODES:
                return ("fail", code)
            return ("fail", "gemini_sandbox_unavailable")
        except (OSError, http.client.HTTPException, ValueError, RecursionError):
            return None
        finally:
            client.close()

    def inspect_static_sandbox(self, service_info=None):
        has_setpriv = bool(shutil.which("setpriv", path=SYSTEM_ENV["PATH"]))
        has_bwrap = bool(shutil.which("bwrap", path=SYSTEM_ENV["PATH"])) or (
            self._host_path(GEMINI_BWRAP_ENTRY).is_file()
        )
        if self.apparmor_userns_restricted():
            loaded = self.apparmor_profile_loaded()
            unit_profile = (service_info or {}).get("AppArmorProfile", "").strip()
            if not (loaded and unit_profile == APPARMOR_PROFILE_NAME):
                return ("fail", "gemini_sandbox_apparmor_restricted")
            if not managed_bwrap_entry_configured(host_root=self._host_path("/")):
                return ("fail", "gemini_sandbox_apparmor_restricted")
        if not (has_setpriv and has_bwrap):
            return ("warning", "gemini_sandbox_unavailable")
        return ("pass", None)

    def assess_sandbox(self, service_info, *, force_live=False, allow_live_cache=True):
        active = (service_info or {}).get("ActiveState") == "active"
        if not active:
            status = self.inspect_static_sandbox(service_info)
            with self.guard:
                self.sandbox_status = status
                self.sandbox_checked_at = time.monotonic()
            return status
        if allow_live_cache and not force_live:
            with self.guard:
                cached = getattr(self, "sandbox_status", None)
                checked_at = getattr(self, "sandbox_checked_at", 0.0)
            if cached is not None and time.monotonic() - checked_at < 10.0:
                return cached
        live = self.query_live_sandbox(force=force_live)
        if live is not None:
            with self.guard:
                self.sandbox_status = live
                self.sandbox_checked_at = time.monotonic()
            return live
        static = self.inspect_static_sandbox(service_info)
        if static[0] == "fail":
            return static
        return ("warning", "gemini_maintenance_sandbox_unverified")

    @staticmethod
    def _attach_unit_env_file(data, env_file):
        try:
            text = data.decode("utf-8")
        except UnicodeDecodeError:
            raise fail("unsupported_service_config") from None
        directive = f"EnvironmentFile=-{env_file}"
        lines = text.splitlines()
        section = ""
        has_service = False
        has_env_file = False
        for raw_line in lines:
            trimmed = raw_line.strip()
            if not trimmed or trimmed.startswith(("#", ";")):
                continue
            if trimmed.startswith("[") and trimmed.endswith("]"):
                section = trimmed
                if section == "[Service]":
                    has_service = True
                continue
            if section == "[Service]" and trimmed.startswith("EnvironmentFile="):
                target = trimmed.split("=", 1)[1].strip().lstrip("-")
                if target == env_file:
                    has_env_file = True
        if not has_service or has_env_file:
            return data
        out = []
        section = ""
        inserted = False
        for raw_line in lines:
            trimmed = raw_line.strip()
            if trimmed.startswith("[") and trimmed.endswith("]"):
                if section == "[Service]" and not inserted:
                    out.append(directive)
                    inserted = True
                section = trimmed
            out.append(raw_line)
            if section == "[Service]" and not inserted and trimmed == "[Service]":
                out.append(directive)
                inserted = True
        if section == "[Service]" and not inserted:
            out.append(directive)
        suffix = "\n" if text.endswith("\n") else ""
        return ("\n".join(out) + suffix).encode("utf-8")

    def attach_unit_oauth_env_file(self, data):
        updated = self._attach_unit_env_file(data, OAUTH_ENV_FILE)
        return self._attach_unit_env_file(updated, POSTGRES_ENV_FILE)

    def attach_unit_limit_nofile(self, data):
        try:
            text = data.decode("utf-8")
        except UnicodeDecodeError:
            raise fail("unsupported_service_config") from None
        directive = f"LimitNOFILE={UNIT_LIMIT_NOFILE}"
        lines = text.splitlines()
        section = ""
        has_service = False
        has_limit_nofile = False
        for raw_line in lines:
            trimmed = raw_line.strip()
            if not trimmed or trimmed.startswith(("#", ";")):
                continue
            if trimmed.startswith("[") and trimmed.endswith("]"):
                section = trimmed
                if section == "[Service]":
                    has_service = True
                continue
            # systemd ignores whitespace around "=", so `LimitNOFILE = 4096` is an admin value too.
            if section == "[Service]" and trimmed.split("=", 1)[0].strip() == "LimitNOFILE":
                has_limit_nofile = True
        if not has_service or has_limit_nofile:
            return data
        out = []
        section = ""
        inserted = False
        for raw_line in lines:
            trimmed = raw_line.strip()
            if trimmed.startswith("[") and trimmed.endswith("]"):
                if section == "[Service]" and not inserted:
                    out.append(directive)
                    inserted = True
                section = trimmed
            out.append(raw_line)
        if section == "[Service]" and not inserted:
            out.append(directive)
        suffix = "\n" if text.endswith("\n") else ""
        return ("\n".join(out) + suffix).encode("utf-8")

    def write_unit(self, before, default=None, *, apparmor=None):
        want_apparmor = (
            self.apparmor_userns_restricted() if apparmor is None else bool(apparmor)
        )
        if before is None:
            data = read_root(
                self.bundle / "deploy/gemini-host.service.example", 65536
            ).decode("utf-8")
            data = (
                data.replace("@INSTALL_DIR@", str(self.install))
                .replace("@PAYLOAD_SOURCE_ARG@", "")
                .replace("@DEFAULT_PAYLOAD_ARGS@", "")
                .replace("/usr/local/lib/vm2api-gemini/", str(self.runtime) + "/")
                .replace("/var/lib/vm2api-gemini", str(self.state))
                .replace("/run/vm2api-gemini/control.sock", str(self.runtime_socket))
                .replace("/etc/vm2api/gemini-ed25519.pub", str(self.public_key))
            )
            before = data.encode()
        options = self.unit_args(before)
        if default is None and options["--egress"] == str(
            self.runtime / "bin/kin-egress"
        ):
            updated = self.attach_unit_oauth_env_file(before)
            updated = self.attach_unit_limit_nofile(updated)
            return self.attach_unit_apparmor(updated) if want_apparmor else updated
        options["--egress"] = str(self.runtime / "bin/kin-egress")
        if default is not None:
            if self.crag_bundle:
                options["--public-key"] = str(default / "crag-license-public.pem")
                options.pop("--default-public-key", None)
                options.pop("--default-release-verifier", None)
                default_crag_host_dir = (
                    self.install / "data/crag-gemini-subscription/public"
                    if (self.install / "data").is_dir()
                    or not (self.install / "src/data/crag-gemini-subscription").is_dir()
                    else self.install / "src/data/crag-gemini-subscription/public"
                )
                legacy_crag_host_dir = str(
                    self.install / "src/data/crag-gemini-subscription/public"
                )
                if "--crag-host-dir" not in options or (
                    options["--crag-host-dir"] == legacy_crag_host_dir
                    and not Path(legacy_crag_host_dir).is_dir()
                    and (self.install / "data").is_dir()
                ):
                    options["--crag-host-dir"] = str(default_crag_host_dir)
            else:
                options["--default-public-key"] = str(default / "gemini-ed25519.pub")
                options["--default-release-verifier"] = str(
                    default / "gemini-release.json"
                )
            # Keep a manual source. An original default source is not needed for an
            # installed payload and must not reinstall the old default if current is lost.
            source = options.get("--payload-source")
            if source and (self.runtime / "defaults") in Path(source).parents:
                options.pop("--payload-source")
        line = "ExecStart=/usr/bin/python3 -I " + str(
            self.runtime / "scripts/gemini-host.py"
        )
        line += "".join(f" {name} {value}" for name, value in options.items())
        updated = re.sub(
            rb"(?m)^[ \t]*ExecStart=[^\r\n]*", line.encode(), before, count=1
        )
        updated = self.attach_unit_oauth_env_file(updated)
        updated = self.attach_unit_limit_nofile(updated)
        return self.attach_unit_apparmor(updated) if want_apparmor else updated

    def is_crag_manifest(self, raw):
        manifest = parse_json(raw)
        return (
            isinstance(manifest, dict)
            and manifest.get("family") == "crag"
            and manifest.get("encrypted") is True
        )

    def payload_metadata(self, payload, unit):
        require_root(payload, stat.S_ISDIR)
        raw = read_root(payload / "manifest.json", 65536)
        crag = self.is_crag_manifest(raw)
        if not crag and len(raw) > 8192:
            raise ValueError("invalid file size")
        digest = hashlib.sha256(raw).hexdigest()
        options = self.unit_args(unit)
        if crag:
            key = Path(options.get("--public-key", self.public_key))
            if not exists(key):
                key = payload / "crag-license-public.pem"
            return raw, digest, key, None
        verifier = None
        key = Path(options.get("--public-key", self.public_key))
        default = options.get("--default-release-verifier")
        if (
            default
            and (verifier := read_verifier(Path(default)))["manifest_sha256"] == digest
        ):
            key = Path(options["--default-public-key"])
        else:
            verifier = None
            path = Path(options.get("--release-verifier", self.manual_release))
            if "--release-verifier" in options or exists(path):
                verifier = read_verifier(path)
                if verifier["manifest_sha256"] != digest:
                    raise fail("release_payload_mismatch")
        return raw, digest, key, verifier

    def verification_key(self, payload, unit, runtime):
        raw, digest, key, verifier = self.payload_metadata(payload, unit)
        members = CRAG_MEMBERS if self.is_crag_manifest(raw) else MEMBERS
        tuples = [digest, verifier, str(key)]
        for name in (payload, key, *(payload / member for member in members)):
            info = require_root(name, stat.S_ISDIR if name == payload else stat.S_ISREG)
            tuples.append(
                (
                    info.st_dev,
                    info.st_ino,
                    info.st_mode,
                    info.st_size,
                    info.st_ctime_ns,
                    info.st_mtime_ns,
                )
            )
        for root in (runtime, self.bundle):
            try:
                info = require_root(root / VERIFIER, stat.S_ISREG)
                tuples.append(
                    (
                        info.st_dev,
                        info.st_ino,
                        info.st_mode,
                        info.st_size,
                        info.st_ctime_ns,
                        info.st_mtime_ns,
                    )
                )
            except (OSError, ValueError):
                tuples.append(None)
        if payload == self.current and any(
            not os.access(payload / name, os.X_OK) for name in ("agy", "craggemini")
        ):
            raise fail("payload_incomplete")
        return tuple(tuples), raw, digest, key, verifier

    def verify(self, payload, key, verifier_root, *, dest=None):
        require_root(payload, stat.S_ISDIR)
        require_root(key, stat.S_ISREG)
        raw = read_root(payload / "manifest.json", 65536)
        members = CRAG_MEMBERS if self.is_crag_manifest(raw) else MEMBERS
        for name in members:
            require_root(payload / name, stat.S_ISREG)
        require_root(verifier_root / VERIFIER, stat.S_ISREG)
        output = command(
            [
                "/usr/bin/python3",
                "-I",
                str(verifier_root / VERIFIER),
                "install-payload" if dest else "verify-payload",
                "--source",
                str(payload),
                "--public-key",
                str(key),
                *(["--dest", str(dest)] if dest else []),
            ],
            45,
            "payload_invalid",
            capture=True,
        )
        match = re.fullmatch(
            rb"Gemini payload ([A-Za-z0-9][A-Za-z0-9.-]{0,63}) "
            + (b"installed\n" if dest else b"verified\n"),
            output,
        )
        if not match:
            raise fail("payload_invalid")
        return match[1].decode("ascii")

    def detect_installed_cli_version(self, payload):
        agy_path = payload / "agy"
        try:
            info = require_root(agy_path, stat.S_ISREG)
        except (Failure, OSError, ValueError):
            return None
        stat_key = (
            info.st_dev,
            info.st_ino,
            info.st_size,
            info.st_ctime_ns,
            info.st_mtime_ns,
        )
        cache = getattr(self, "_cli_version_cache", None)
        if cache is not None and cache[0] == stat_key:
            return cache[1]
        detected = None
        if os.access(agy_path, os.X_OK):
            try:
                with agy_path.open("rb") as fh:
                    is_elf = fh.read(4) == b"\x7fELF"
                if is_elf:
                    res = subprocess.run(
                        [str(agy_path), "--version"],
                        capture_output=True,
                        text=True,
                        timeout=5,
                        env={"PATH": "/usr/bin:/bin", "AGY_CLI_DISABLE_AUTO_UPDATE": "true"},
                    )
                    if res.returncode == 0:
                        lines = (res.stdout or "").strip().splitlines()
                        cand = lines[0].strip() if lines else ""
                        if SAFE_VERSION.fullmatch(cand):
                            detected = cand
            except (OSError, subprocess.SubprocessError):
                detected = None
        self._cli_version_cache = (stat_key, detected)
        return detected

    def verify_existing(self, payload, unit, runtime=None):
        runtime = runtime or self.runtime
        fingerprint, raw, digest, key, verifier = self.verification_key(
            payload, unit, runtime
        )
        for root in dict.fromkeys((runtime, self.bundle)):
            try:
                version = self.verify(payload, key, root)
                break
            except (Failure, OSError, ValueError):
                continue
        else:
            with self.guard:
                self.verified[str(payload)] = (
                    fingerprint,
                    "gemini_maintenance_payload_invalid",
                )
            raise fail("payload_invalid")
        if self.verification_key(payload, unit, runtime)[0] != fingerprint:
            raise fail("payload_changed")
        manifest = parse_json(raw)
        if self.is_crag_manifest(raw):
            members = {
                name: (
                    require_root(payload / name, stat.S_ISREG).st_size,
                    sha_hex,
                )
                for name, sha_hex in manifest["sha256"].items()
            }
        else:
            members = {
                member["name"]: (member["size"], member["sha256"])
                for member in manifest["files"]
            }
        cli = self.detect_installed_cli_version(payload)
        if (
            cli is None
            and self.release is not None
            and digest == self.pins["manifest.json"]["sha256"]
        ):
            cli = self.release["cli_version"]
        # The schema-1 manifest has no CLI version field. For custom packages,
        # report a version only when the verified manifest uses the known pinned CLI.
        if cli is None:
            declared = manifest.get("cli_version")
            if isinstance(declared, str) and SAFE_VERSION.fullmatch(declared):
                cli = declared
            elif (
                self.release is not None
                and self.known_cli_digests
                and members.get("agy", (None, None))[1] in self.known_cli_digests
            ):
                cli = self.release["cli_version"]
        result = {
            "version": version,
            "digest": digest,
            "members": members,
            "cli_version": cli,
            "key": key,
            "release": verifier,
            "verifier_root": root,
        }
        with self.guard:
            self.verified[str(payload)] = (fingerprint, result)
        return result

    def cached_payload(self, payload, unit, runtime=None):
        try:
            fingerprint = self.verification_key(payload, unit, runtime or self.runtime)[
                0
            ]
        except Failure as error:
            return error.code
        except (OSError, ValueError, RecursionError):
            return "gemini_maintenance_payload_invalid"
        with self.guard:
            entry = self.verified.get(str(payload))
        return entry[1] if entry and entry[0] == fingerprint else None

    def declared_payload_version(self, payload):
        """Read the version an installed payload claims, without verifying it.

        can_update refuses to move forward when it cannot order the installed
        payload against the target, and payload_status only learns a version as a
        by-product of verification. A payload installed outside this daemon has no
        verifier assets next to it (no manifest.sig, no gemini-ed25519.pub, no
        gemini-release.json), so verification yields nothing, the version stays
        None, and every release is reported incompatible: the host can no longer
        be upgraded through the only path that offers a backup and a rollback.

        The manifest is still read through the root-owned size-capped primitives,
        and the value only ever feeds the ordering comparison that blocks a
        downgrade. The target payload continues to be verified in full before it
        replaces anything, so trusting this value does not install anything the
        signature checks would have rejected.
        """
        try:
            manifest = parse_json(read_root(payload / "manifest.json", 65536))
        except (Failure, OSError, ValueError, RecursionError):
            return None, None
        if not isinstance(manifest, dict):
            return None, None

        def field(name):
            value = manifest.get(name)
            return value if isinstance(value, str) and SAFE_VERSION.fullmatch(value) else None

        version = field("software_version")
        cli = self.detect_installed_cli_version(payload) or field("cli_version")
        if version is not None and cli is None and self.release is not None and self.known_cli_digests:
            # A schema-1 or crag manifest carries no CLI version field. Order against
            # the pinned CLI only when the payload records the agy this release pins,
            # read from the same manifest map the verified crag path uses for members.
            digests = manifest.get("sha256")
            if isinstance(digests, dict) and digests.get("agy") in self.known_cli_digests:
                cli = self.release["cli_version"]
        return version, cli

    def payload_status(self, pending):
        result = {
            "state": "not_configured",
            "version": None,
            "cli_version": None,
            "activation_required": False,
            "issue": None,
        }
        if pending:
            return {
                **result,
                "state": "invalid",
                "issue": "gemini_maintenance_incomplete",
            }
        if not exists(self.current):
            return {**result, "issue": "gemini_payload_not_installed"}
        try:
            verified = self.cached_payload(self.current, self.unit_bytes())
        except (OSError, ValueError):
            verified = "gemini_maintenance_payload_invalid"
        if verified is None:
            # Keep reporting the payload as unverified -- nothing here makes it
            # trusted -- but surface the version it declares so can_update can still
            # order it against the target. Without this the host is stuck: every
            # release reads as incompatible and the only upgrade path that takes a
            # backup and can roll back refuses to run.
            declared, declared_cli = self.declared_payload_version(self.current)
            return {
                **result,
                "state": "unverified",
                "version": declared,
                "cli_version": declared_cli,
                "issue": "gemini_maintenance_payload_unverified",
            }
        if isinstance(verified, str):
            return {**result, "state": "invalid", "issue": verified}
        locked = False
        if verified["release"] is not None:
            try:
                locked = read_verifier(self.activation) != verified["release"]
            except (OSError, ValueError, RecursionError):
                locked = True
        return {
            **result,
            "state": "awaiting_redemption" if locked else "installed",
            "version": verified["version"],
            "cli_version": verified["cli_version"],
            "activation_required": locked,
        }

    def assess_agy_version(self):
        agy_path = self.current / "agy"
        try:
            info = require_root(agy_path, stat.S_ISREG)
        except (OSError, ValueError):
            with self.guard:
                self.agy_version_cache = None
            return classify_agy(None)
        stat_key = (
            info.st_dev,
            info.st_ino,
            info.st_size,
            info.st_ctime_ns,
            info.st_mtime_ns,
        )
        with self.guard:
            cached = self.agy_version_cache
        if cached is not None and cached[0] == stat_key:
            return cached[1]
        # Hash outside the guard (a cache miss reads ~300 MB); /status polling must not stall on it.
        classification = classify_agy(agy_path)
        with self.guard:
            self.agy_version_cache = (stat_key, classification)
        return classification

    def payload_agy_policy(self, payload_dir=None):
        directory = self.current if payload_dir is None else payload_dir
        try:
            manifest = parse_json(read_root(directory / "manifest.json", 65536))
        except (OSError, ValueError, RecursionError):
            return None
        if not isinstance(manifest, dict) or manifest.get("family") != "crag":
            return None
        try:
            return resolve_payload_agy_policy(manifest)
        except ValueError:
            return None

    def payload_min_agy_version(self, payload_dir=None):
        policy = self.payload_agy_policy(payload_dir)
        return policy["min_version"] if policy is not None else None

    def agy_needs_payload_sync(self, payload_dir=None):
        directory = self.current if payload_dir is None else payload_dir
        policy = self.payload_agy_policy(directory)
        if policy is None:
            return False
        if policy["min_version"] is None and not policy["require_target"] and policy["max_version"] is None:
            return False
        agy = (
            self.assess_agy_version()
            if payload_dir is None
            else classify_agy(directory / "agy")
        )
        if not agy["supported"]:
            return True
        return not agy_version_satisfies_policy(
            agy["version"], policy, strict_target=True
        )

    def assess_agy_patch(self):
        agy_path = self.current / "agy"
        if not exists(agy_path):
            status = ("warning", "gemini_payload_not_installed")
            with self.guard:
                self.agy_patch_status = status
                self.agy_patch_cache = None
            return status
        try:
            info = require_root(agy_path, stat.S_ISREG)
            stat_key = (
                info.st_dev,
                info.st_ino,
                info.st_size,
                info.st_ctime_ns,
                info.st_mtime_ns,
            )
            with self.guard:
                cached = self.agy_patch_cache
            if cached is not None and cached[0] == stat_key:
                with self.guard:
                    self.agy_patch_status = cached[1]
                return cached[1]
            inspected = inspect_agy_patch(agy_path)
            if inspected["state"] in ("patched", "stock"):
                status = ("pass", None)
            elif inspected["state"] == "unpatched":
                status = ("fail", "gemini_maintenance_agy_patch_missing")
            else:
                status = ("fail", "gemini_maintenance_agy_patch_unknown")
            with self.guard:
                self.agy_patch_cache = (stat_key, status)
                self.agy_patch_status = status
            return status
        except (OSError, ValueError):
            status = ("fail", "gemini_maintenance_agy_patch_unknown")
            with self.guard:
                self.agy_patch_status = status
                self.agy_patch_cache = None
            return status

    def ensure_staged_agy_synced(self, payload_dir):
        if not self.agy_needs_payload_sync(payload_dir):
            return False
        fetcher = self.bundle / "scripts/fetch-default-gemini.py"
        try:
            require_root(fetcher, stat.S_ISREG)
            manifest_path = payload_dir / "manifest.json"
            require_root(manifest_path, stat.S_ISREG)
            agy_path = payload_dir / "agy"
            has_agy = exists(agy_path)
            if has_agy:
                require_root(agy_path, stat.S_ISREG)
        except (OSError, ValueError):
            raise fail("fetch_failed") from None
        argv = [
            "/usr/bin/python3",
            "-I",
            str(fetcher),
            "--agy-only",
            "--payload-manifest",
            str(manifest_path),
            *(["--reuse-agy", str(agy_path)] if has_agy else []),
            "--dest",
            str(agy_path),
        ]
        command(argv, 600, "fetch_failed")
        return True

    def ensure_staged_agy_patched(self, payload_dir):
        agy_path = payload_dir / "agy"
        try:
            require_root(agy_path, stat.S_ISREG)
            inspected = inspect_agy_patch(agy_path)
            if inspected["state"] in ("patched", "stock"):
                return False
            if inspected["state"] == "unpatched":
                before_sha = file_sha256(agy_path)
                if before_sha == AGY_UNPATCHED_SHA256:
                    patch_agy(
                        agy_path,
                        create_backup=False,
                        expected_unpatched_sha256=AGY_UNPATCHED_SHA256,
                        expected_patched_sha256=AGY_PATCHED_SHA256,
                    )
                else:
                    patch_agy(agy_path, create_backup=False)
                return True
            if inspected["state"] == "unknown":
                if file_sha256(agy_path) == AGY_UNPATCHED_SHA256:
                    raise fail("agy_patch_failed")
                return False
        except Failure:
            raise
        except (LookupError, OSError, ValueError):
            raise fail("agy_patch_failed") from None
        raise fail("agy_patch_failed")

    def inspect(self, *, force_sandbox=False):
        if exists(self.pending):
            return
        try:
            # The installer uses INSTALL_DIR/bin; maintenance recovery uses runtime/bin.
            # Diagnose the configured executable, not an unused or absent copy.
            options = self.unit_args(self.unit_bytes())
            egress = canonical(options.get("--egress"))
            egress_ok = hash_pin(egress, self.egress_pin)
            if egress_ok:
                egress_ok = os.access(egress, os.X_OK)
        except (Failure, OSError, ValueError):
            egress_ok = False
        with self.guard:
            self.egress_ok = egress_ok
        try:
            self.assess_agy_patch()
        except (Failure, OSError, ValueError):
            pass
        service = getattr(self, "service", None)
        if service is not None:
            try:
                info = service.info()
                self.assess_sandbox(
                    info, force_live=force_sandbox, allow_live_cache=not force_sandbox
                )
            except (Failure, OSError, ValueError):
                pass
        for payload, unit, runtime in (
            (self.current, self.unit, self.runtime),
            (
                self.backup / "payload",
                self.backup / "before/unit",
                self.backup / "before/runtime",
            ),
        ):
            try:
                if exists(payload):
                    config = read_optional(unit, 65536)
                    if self.cached_payload(payload, config, runtime) is None:
                        self.verify_existing(payload, config, runtime)
            except (Failure, OSError, ValueError, RecursionError):
                pass

    def is_default_crag_public_key(self, key_path):
        if not self.crag_bundle or key_path is None:
            return False
        if (
            (self.runtime / "defaults") in key_path.parents
            and key_path.name == "crag-license-public.pem"
        ):
            return True
        try:
            return hash_pin(key_path, self.pins["crag-license-public.pem"])
        except (OSError, ValueError):
            return False

    def subscription_directory(self):
        unit = self.unit_bytes()
        if unit is not None:
            configured = self.unit_args(unit).get("--crag-host-dir")
            if configured:
                return canonical(configured).parent
        data = self.install / "data"
        if not data.is_dir() and (self.install / "src/data").is_dir():
            data = self.install / "src/data"
        return data / "crag-gemini-subscription"

    def stage_pinned(self):
        if self.release is None:
            raise fail("local_payload_source_required", 409)
        if sys.platform != "linux" or platform.machine() not in {"x86_64", "amd64"}:
            raise fail("unsupported_host")
        self.phase("fetching")
        source = self.transaction / "source"
        fetcher = self.bundle / "scripts/fetch-default-gemini.py"
        for entry in (
            fetcher,
            self.descriptor,
            self.bundle / VERIFIER,
        ):
            require_root(entry, stat.S_ISREG)
        argv = [
            "/usr/bin/python3",
            "-I",
            str(fetcher),
            "--manifest",
            str(self.descriptor),
            "--dest",
            str(source),
            "--subscription-dir",
            str(self.subscription_directory()),
        ]
        existing_agy = self.current / "agy"
        try:
            require_root(existing_agy, stat.S_ISREG)
            argv.extend(["--reuse-agy", str(existing_agy)])
        except (OSError, ValueError):
            pass
        command(argv, 600, "fetch_failed", purchase_required_exit=3)
        self.phase("verifying")
        expected_assets = CRAG_ASSETS if self.crag_bundle else ASSETS
        if not all(hash_pin(source / name, self.pins[name]) for name in expected_assets):
            raise fail("payload_pin_mismatch")
        digest = self.pins["manifest.json"]["sha256"]
        if self.crag_bundle:
            key = source / "crag-license-public.pem"
        else:
            key = source / "gemini-ed25519.pub"
            lock = read_verifier(source / "gemini-release.json")
            if lock["manifest_sha256"] != digest:
                raise fail("release_payload_mismatch")
        candidate = self.transaction / "payload"
        if (
            self.verify(source, key, self.bundle, dest=candidate)
            != self.release["version"]
        ):
            raise fail("release_payload_mismatch")
        manifest_raw = read_root(candidate / "manifest.json", 65536)
        manifest = parse_json(manifest_raw)
        if self.crag_bundle:
            members = {
                name: (
                    require_root(candidate / name, stat.S_ISREG).st_size,
                    sha_hex,
                )
                for name, sha_hex in manifest["sha256"].items()
            }
        else:
            members = {
                member["name"]: (member["size"], member["sha256"])
                for member in manifest["files"]
            }
        defaults = self.runtime / "defaults"
        root_dir(defaults, 0o700)
        default = defaults / digest
        root_dir(default, 0o700)
        trust_files = (
            ("crag-license-public.pem",)
            if self.crag_bundle
            else ("gemini-ed25519.pub", "gemini-release.json")
        )
        for name in trust_files:
            if exists(default / name):
                if not hash_pin(default / name, self.pins[name]):
                    raise fail("default_trust_conflict")
            else:
                copy_file(
                    source / name,
                    default / name,
                    0o644 if self.crag_bundle else 0o600,
                    pin=self.pins[name],
                )
        shutil.rmtree(source)
        return default, digest, members

    def stage_release(self, release_id=None):
        target = self.resolve_release(release_id)
        if target["pinned"]:
            return self.stage_pinned()
        if sys.platform != "linux" or platform.machine() not in {"x86_64", "amd64"}:
            raise fail("unsupported_host")
        self.phase("fetching")
        source = self.transaction / "source"
        fetcher = self.bundle / "scripts/fetch-default-gemini.py"
        for entry in (
            fetcher,
            self.descriptor,
            self.bundle / VERIFIER,
        ):
            require_root(entry, stat.S_ISREG)
        argv = [
            "/usr/bin/python3",
            "-I",
            str(fetcher),
            "--manifest",
            str(self.descriptor),
            "--dest",
            str(source),
            # Without a tag the fetcher takes the newest release of the subscription.
            *(["--tag", target["id"]] if target["id"] is not None else []),
            "--subscription-dir",
            str(self.subscription_directory()),
        ]
        existing_agy = self.current / "agy"
        try:
            require_root(existing_agy, stat.S_ISREG)
            argv.extend(["--reuse-agy", str(existing_agy)])
        except (OSError, ValueError):
            pass
        command(argv, 600, "fetch_failed", purchase_required_exit=3)
        self.phase("verifying")
        pubkey_pin = self.pins["crag-license-public.pem"]
        if not hash_pin(source / "crag-license-public.pem", pubkey_pin):
            raise fail("payload_pin_mismatch")
        key = source / "crag-license-public.pem"
        candidate = self.transaction / "payload"
        version = self.verify(source, key, self.bundle, dest=candidate)
        if target["version"] is not None and version != target["version"]:
            raise fail("release_payload_mismatch")
        manifest_raw = read_root(candidate / "manifest.json", 65536)
        digest = hashlib.sha256(manifest_raw).hexdigest()
        manifest = parse_json(manifest_raw)
        members = {
            name: (
                require_root(candidate / name, stat.S_ISREG).st_size,
                sha_hex,
            )
            for name, sha_hex in manifest["sha256"].items()
        }
        defaults = self.runtime / "defaults"
        root_dir(defaults, 0o700)
        default = defaults / digest
        root_dir(default, 0o700)
        if exists(default / "crag-license-public.pem"):
            if not hash_pin(default / "crag-license-public.pem", pubkey_pin):
                raise fail("default_trust_conflict")
        else:
            copy_file(
                source / "crag-license-public.pem",
                default / "crag-license-public.pem",
                0o644,
                pin=pubkey_pin,
            )
        shutil.rmtree(source)
        return default, digest, members

    def backup_record(self):
        value = parse_json(read_root(self.backup / "good.json", 4096))
        if (
            not isinstance(value, dict)
            or set(value) != {"digest"}
            or not isinstance(value["digest"], str)
            or not HEX.fullmatch(value["digest"])
        ):
            raise fail("rollback_invalid")
        return value

    def prepare_runtime(
        self, *, keep_existing=False, verifier_root=None, rollback=False
    ):
        previous = self.transaction / "before/runtime"
        target = self.transaction / "after/runtime"
        self.phase("preparing_runtime")
        for relative in RUNTIME_FILES:
            current = self.runtime / relative
            egress = relative == "bin/kin-egress"
            mode = 0o755 if egress else 0o644
            if egress:
                self.save_egress(current)
                self.prepare_egress(target / relative, current)
                continue
            if exists(current):
                copy_file(
                    current,
                    previous / relative,
                    stat.S_IMODE(require_root(current, stat.S_ISREG).st_mode),
                )
            if rollback:
                archived = self.backup / "before/runtime" / relative
                source = archived if exists(archived) else self.bundle / relative
            elif relative == VERIFIER:
                # Also the module gemini-host.py imports and runs, so it follows
                # the host files. A kept host takes another copy only if that
                # copy can install payloads and the kept host already relies on it.
                source = self.bundle / relative
                if keep_existing and exists(current):
                    source = current
                    if verifier_root is not None and has_payload_cli(current):
                        source = verifier_root / relative
            else:
                source = (
                    current
                    if keep_existing and exists(current)
                    else self.bundle / relative
                )
            copy_file(source, target / relative, mode)

    def save_egress(self, current):
        """Keep the running egress and its digest for this transaction's restore."""
        try:
            info = require_root(current, stat.S_ISREG)
        except (OSError, ValueError):
            return
        if not 0 < info.st_size <= MAX_MEMBER:
            return
        before = self.transaction / "before"
        # An older daemon finishing this job pin-checks runtime/, so an off-pin
        # copy there would leave the job pending for good.
        saved = before / (
            "runtime/bin/kin-egress"
            if self.egress_matches(current)
            else "egress-previous"
        )
        copy_file(current, saved, stat.S_IMODE(info.st_mode))
        record = {"size": saved.stat().st_size, "sha256": file_sha256(saved)}
        atomic_file(before / "egress.json", json.dumps(record).encode())

    def egress_matches(self, path):
        try:
            return hash_pin(path, self.egress_pin)
        except (OSError, ValueError):
            return False

    def prepare_egress(self, target, current):
        candidate = self.bundle / "bin/kin-egress"
        try:
            if self.egress_matches(current):
                copy_file(current, target, 0o755, pin=self.egress_pin)
            elif exists(candidate):
                copy_file(candidate, target, 0o755, pin=self.egress_pin)
            else:
                copy_file(
                    self.install / "bin/kin-egress",
                    target,
                    0o755,
                    pin=self.egress_pin,
                    trusted=False,
                )
        except (OSError, ValueError):
            raise fail("egress_pin_mismatch") from None

    def prepare_dependencies(self):
        tools = ("python3", "ip", "nft", "setpriv", "bwrap", "curl", "openvt")
        if all(shutil.which(tool, path=SYSTEM_ENV["PATH"]) for tool in tools):
            return
        if not Path("/usr/bin/apt-get").is_file():
            raise fail("dependencies_missing")
        self.phase("dependencies")
        command(
            ["/usr/bin/apt-get", "-o", "DPkg::Lock::Timeout=30", "update"],
            300,
            "dependencies_failed",
        )
        command(
            [
                "/usr/bin/apt-get",
                "-o",
                "DPkg::Lock::Timeout=30",
                "install",
                "-y",
                "--no-install-recommends",
                "python3",
                "iproute2",
                "nftables",
                "util-linux",
                "bubblewrap",
                "curl",
                "kbd",
            ],
            600,
            "dependencies_failed",
        )
        if not all(shutil.which(tool, path=SYSTEM_ENV["PATH"]) for tool in tools):
            raise fail("dependencies_missing")

    def check_service_dropins(self, service_info):
        raw_dropins = (service_info or {}).get("DropInPaths") or ""
        for raw_path in raw_dropins.split():
            try:
                canonical(raw_path)
                path = self._host_path(raw_path)
                info = require_root(path, stat.S_ISREG)
                raw = (
                    b""
                    if (info is not None and info.st_size == 0)
                    else read_root(path, 65536)
                )
                text = raw.decode("utf-8")
            except (OSError, ValueError, UnicodeDecodeError):
                raise fail("unsupported_service_config") from None
            section = ""
            continuing = False
            for raw_line in text.splitlines():
                trimmed = raw_line.strip()
                if not trimmed or trimmed.startswith(("#", ";")):
                    continue
                if continuing:
                    continuing = raw_line.rstrip().endswith("\\")
                    continue
                if trimmed.startswith("[") and trimmed.endswith("]"):
                    section = trimmed
                    continue
                if "=" not in trimmed:
                    continue
                key, value = (part.strip() for part in trimmed.split("=", 1))
                continuing = raw_line.rstrip().endswith("\\")
                if key in {"ExecStart", "RootDirectory", "RootImage"}:
                    raise fail("unsupported_service_config")
                if key == "AppArmorProfile" and (
                    section != "[Service]" or value != APPARMOR_PROFILE_NAME
                ):
                    raise fail("unsupported_service_config")

    def _stage_operation(self, action, release_id, service_info):
        """Download, verify, patch, and stage all transaction artifacts without touching live state."""
        if (service_info.get("FragmentPath") or str(self.unit)) != str(self.unit):
            # Do not restart or reinterpret a unit loaded from another path.
            raise fail("unsupported_service_config")
        self.check_service_dropins(service_info)
        if action in {"install", "repair", "recover"}:
            self.prepare_dependencies()
        before = self.unit_bytes()
        options = self.unit_args(before)
        use_apparmor = False
        if action in {"install", "repair", "recover"}:
            use_apparmor = self.prepare_apparmor(service_info, before)
        root_dir(self.current.parent)
        root_dir(self.runtime)
        if exists(self.transaction):
            require_root(self.transaction, stat.S_ISDIR)
            shutil.rmtree(self.transaction)
        root_dir(self.transaction, 0o700)
        self.phase("verifying")
        activated = read_optional(self.activation, 1024)
        current_id = identity(self.current, stat.S_ISDIR)
        current = None
        digest = None
        if current_id is not None:
            try:
                digest = hashlib.sha256(
                    read_root(self.current / "manifest.json", 65536)
                ).hexdigest()
                current = self.verify_existing(self.current, before)
            except (Failure, OSError, ValueError, RecursionError):
                pass
        target_unit = before
        new_activation = activated
        preserve_runtime = current is not None and (
            self.release is None
            or current["digest"] != self.pins["manifest.json"]["sha256"]
        )
        verifier_root = current["verifier_root"] if current is not None else None
        agy_needs_patch = current is not None and self.assess_agy_patch() == (
            "fail",
            "gemini_maintenance_agy_patch_missing",
        )
        agy_needs_sync = current is not None and self.agy_needs_payload_sync()
        rollback = action == "rollback"
        if rollback:
            record = self.backup_record()
            previous_unit = read_optional(self.backup / "before/unit", 65536)
            previous_runtime = self.backup / "before/runtime"
            previous_payload = self.backup / "payload"
            previous = self.verify_existing(
                previous_payload, previous_unit, previous_runtime
            )
            if previous["digest"] != record["digest"]:
                raise fail("rollback_invalid")
            self.verify(
                previous_payload,
                previous["key"],
                previous["verifier_root"],
                dest=self.transaction / "payload",
            )
            if APPARMOR_PROFILE_NAME in self.unit_apparmor_profiles(previous_unit):
                self.prepare_apparmor(service_info, previous_unit)
            target_unit = previous_unit
            new_activation = read_optional(self.backup / "before/activation", 1024)
        elif action in {"update_cli", "update_native"}:
            if current is None:
                raise fail("update_requires_valid_payload", 409)
            target = self.resolve_release(release_id)
            if target["version"] is None:
                # An update names its release; only a first install or a repair may not.
                raise fail("local_payload_source_required", 409)
            if not self.can_update(
                current["version"],
                current["cli_version"],
                target["version"],
                target["cli_version"],
            ):
                raise fail("downgrade_blocked", 409)
            if (
                target["pinned"]
                and current["digest"] == self.pins["manifest.json"]["sha256"]
                and not agy_needs_patch
                and not agy_needs_sync
            ):
                return None
            use_apparmor = self.prepare_apparmor(service_info, before)
            default, staged_digest, members = self.stage_release(target["id"])
            if current["digest"] == staged_digest and not agy_needs_patch and not agy_needs_sync:
                return None
            if action == "update_cli" and any(
                members[m] != current["members"][m]
                for m in ("craggemini", "libagy_bridge.so")
            ):
                raise fail("cli_incompatible", 409)
            synced = self.ensure_staged_agy_synced(self.transaction / "payload")
            if synced or self.ensure_staged_agy_patched(self.transaction / "payload"):
                staged_key = (
                    default / "crag-license-public.pem"
                    if self.crag_bundle
                    else default / "gemini-ed25519.pub"
                )
                self.verify(self.transaction / "payload", staged_key, self.bundle)
            target_unit = self.write_unit(before, default, apparmor=use_apparmor)
            new_activation = None
            preserve_runtime = False
            verifier_root = self.bundle
        elif action == SYNC_ACTION:
            # Only the host scripts change, and only if they accept the installed payload.
            if current is None:
                raise fail("update_requires_valid_payload", 409)
            self.verify(self.current, current["key"], self.bundle)
            use_apparmor = self.prepare_apparmor(service_info, before)
            preserve_runtime = False
            verifier_root = self.bundle
        elif current is None:
            source = options.get("--payload-source")
            materialized = False
            if source and (self.runtime / "defaults") not in Path(source).parents:
                if release_id is not None:
                    raise fail("manual_source_configured", 409)
                source = Path(source)
                candidate = self.verify_existing(source, before)
                if current_id is not None and candidate["digest"] != digest:
                    raise fail("repair_release_unknown", 409)
                self.verify(
                    source,
                    candidate["key"],
                    candidate["verifier_root"],
                    dest=self.transaction / "payload",
                )
                synced = self.ensure_staged_agy_synced(self.transaction / "payload")
                if synced or self.ensure_staged_agy_patched(self.transaction / "payload"):
                    self.verify(
                        self.transaction / "payload",
                        candidate["key"],
                        self.bundle,
                    )
                    preserve_runtime = False
                    verifier_root = self.bundle
                else:
                    preserve_runtime = True
                    verifier_root = candidate["verifier_root"]
                materialized = True
            if not materialized:
                target = self.resolve_release(release_id)
                # Without a bundled release no manifest is pinned.
                pinned_digest = self.pins.get("manifest.json", {}).get("sha256")
                configured_key = (
                    Path(options["--public-key"]) if before is not None else None
                )
                manual_trust_configured = (
                    "--release-verifier" in options
                    or exists(self.manual_release)
                    or (
                        configured_key is not None
                        and configured_key != self.public_key
                        and not self.is_default_crag_public_key(configured_key)
                    )
                    or (
                        not self.crag_bundle
                        and "--default-release-verifier" not in options
                        and exists(self.public_key)
                    )
                )
                if current_id is not None and (
                    not target["pinned"] or digest != pinned_digest
                ):
                    can_reinstall_broken = (
                        action in {"install", "repair", "recover"}
                        and not manual_trust_configured
                        and (self.crag_bundle or target["pinned"])
                    )
                    if not can_reinstall_broken:
                        raise fail("repair_release_unknown", 409)
                if current_id is None:
                    if manual_trust_configured:
                        raise fail("manual_source_required", 409)
                    if "--default-release-verifier" in options:
                        configured = read_verifier(
                            Path(options["--default-release-verifier"])
                        )
                        if configured["manifest_sha256"] != pinned_digest:
                            raise fail("repair_release_unknown", 409)
                default, staged_digest, _ = self.stage_release(target["id"])
                synced = self.ensure_staged_agy_synced(self.transaction / "payload")
                if synced or self.ensure_staged_agy_patched(self.transaction / "payload"):
                    staged_key = (
                        default / "crag-license-public.pem"
                        if self.crag_bundle
                        else default / "gemini-ed25519.pub"
                    )
                    self.verify(self.transaction / "payload", staged_key, self.bundle)
                target_unit = self.write_unit(before, default, apparmor=use_apparmor)
                if current_id is None or digest != staged_digest:
                    new_activation = None
                verifier_root = self.bundle
        elif (agy_needs_patch or agy_needs_sync) and action in {"install", "repair", "recover"}:
            self.verify(
                self.current,
                current["key"],
                current["verifier_root"],
                dest=self.transaction / "payload",
            )
            if agy_needs_sync:
                self.ensure_staged_agy_synced(self.transaction / "payload")
            self.ensure_staged_agy_patched(self.transaction / "payload")
            self.verify(
                self.transaction / "payload",
                current["key"],
                self.bundle,
            )
            preserve_runtime = False
            verifier_root = self.bundle
        target_unit = self.write_unit(
            target_unit, apparmor=False if rollback else use_apparmor
        )
        self.prepare_runtime(
            keep_existing=preserve_runtime,
            verifier_root=verifier_root,
            rollback=rollback,
        )
        root_dir(self.transaction / "before", 0o700)
        root_dir(self.transaction / "after", 0o700)
        atomic_file(self.transaction / "before/unit", before)
        atomic_file(self.transaction / "before/activation", activated)
        atomic_file(self.transaction / "after/unit", target_unit)
        atomic_file(self.transaction / "after/activation", new_activation)
        candidate_id = identity(self.transaction / "payload", stat.S_ISDIR)
        good = current is not None and candidate_id is not None
        if good:
            atomic_file(
                self.transaction / "good.json",
                json.dumps({"digest": current["digest"]}).encode(),
            )
        sync_tree(self.transaction)
        fsync_dir(self.transaction.parent)
        return {
            "before": before,
            "current_id": current_id,
            "candidate_id": candidate_id,
            "good": good,
        }

    def _commit_staged_transaction(self, staged, service_info):
        current_id = staged["current_id"]
        candidate_id = staged["candidate_id"]
        journal = {
            "directory": identity(self.transaction, stat.S_ISDIR),
            "previous": current_id,
            "candidate": candidate_id,
            "active": service_info.get("ActiveState") == "active",
            "new_unit": staged["before"] is None,
            "known_good": staged["good"],
            "committed": False,
        }
        self.journal(journal)
        try:
            self.phase("applying")
            if candidate_id is not None:
                if current_id is not None:
                    exchange(self.transaction / "payload", self.current)
                else:
                    durable_rename(self.transaction / "payload", self.current)
            self.apply_inputs(self.transaction / "after")
            self.phase("starting")
            self.service.reload()
            self.service.start()
            self.phase("verifying_health")
            self._verify_service_healthy(rollback=False)
            self.verify_existing(self.current, self.unit_bytes())
            self.assess_agy_patch()
            if journal["new_unit"]:
                self.service.set_enabled(True)
            journal["committed"] = True
            self.journal(journal)
        except (Failure, OSError, ValueError, RecursionError):
            self.phase("restoring")
            self.finish_transaction()
            raise
        self.finish_transaction()

    def operate(self, action, release_id, service_info):
        try:
            staged = self._stage_operation(action, release_id, service_info)
            if staged is None:
                return
            self._commit_staged_transaction(staged, service_info)
        finally:
            if not exists(self.pending) and exists(self.transaction):
                shutil.rmtree(self.transaction)

    def operate_force(self, action, release_id, *, interrupt=True):
        """Zero-interruption staging followed by critical-section drain, interrupt, swap, and health verification.

        With interrupt=False a busy host fails with "busy" instead of being drained.
        """
        try:
            initial_info = self.service.info()
            staged = self._stage_operation(action, release_id, initial_info)
            if staged is None:
                return
            with self.maintenance_lock(exclusive=True):
                live_info = self.service.info()
                drain_entered = False
                try:
                    drain_state = (
                        self._drain_for_force(live_info)
                        if interrupt
                        else self.service.ensure_idle(live_info)
                    )
                    drain_entered = bool(
                        isinstance(drain_state, dict) and drain_state.get("draining")
                    )
                    if (
                        identity(self.current, stat.S_ISDIR) != staged["current_id"]
                        or self.unit_bytes() != staged["before"]
                    ):
                        raise fail("payload_changed", 409)
                    drain_entered = False
                    self._commit_staged_transaction(staged, live_info)
                except BaseException:
                    if drain_entered:
                        reset_drain = getattr(self.service, "set_maintenance_drain", None)
                        if callable(reset_drain):
                            try:
                                reset_drain(False)
                            except (Failure, OSError, ValueError):
                                pass
                    raise
        finally:
            if not exists(self.pending) and exists(self.transaction):
                shutil.rmtree(self.transaction)

    def journal(self, value):
        atomic_file(self.pending, json.dumps(value, separators=(",", ":")).encode())

    def apply_inputs(self, tree):
        for relative in RUNTIME_FILES:
            target = self.runtime / relative
            source = tree / "runtime" / relative
            pin = None
            if relative == "bin/kin-egress":
                pin = self.egress_pin
                # Only a restore has a record: it admits exactly the replaced
                # program, even after this daemon's release pin has moved on.
                record = read_optional(tree / "egress.json", 4096)
                if record is not None:
                    pin = parse_json(record)
                    if not valid_pin(pin):
                        raise fail("journal_invalid")
                    if exists(tree / "egress-previous"):
                        source = tree / "egress-previous"
            if exists(source):
                mode = stat.S_IMODE(require_root(source, stat.S_ISREG).st_mode)
                copy_file(source, target, mode, pin=pin)
            elif exists(target):
                require_root(target, stat.S_ISREG)
                target.unlink()
                fsync_dir(target.parent)
        atomic_file(self.unit, read_optional(tree / "unit", 65536), 0o644)
        atomic_file(self.activation, read_optional(tree / "activation", 1024))

    def finish_transaction(self):
        value = parse_json(read_root(self.pending, 4096))
        keys = {
            "directory",
            "previous",
            "candidate",
            "active",
            "new_unit",
            "known_good",
            "committed",
        }

        def is_identity(item):
            return (
                isinstance(item, list)
                and len(item) == 2
                and all(type(i) is int and i >= 0 for i in item)
            )

        if (
            not isinstance(value, dict)
            or set(value) != keys
            or not is_identity(value["directory"])
            or any(
                value[k] is not None and not is_identity(value[k])
                for k in ("previous", "candidate")
            )
            or any(
                type(value[k]) is not bool
                for k in ("active", "new_unit", "known_good", "committed")
            )
        ):
            raise fail("journal_invalid")
        tx_id = identity(self.transaction, stat.S_ISDIR)
        if value["committed"]:
            if (
                value["known_good"]
                and identity(self.backup, stat.S_ISDIR) != value["directory"]
            ):
                if tx_id != value["directory"]:
                    raise fail("journal_invalid")
                after = self.transaction / "after"
                if exists(after):
                    shutil.rmtree(after)
                    fsync_dir(self.transaction)
                # An off-pin copy and the record only serve this job's restore.
                for name in ("egress-previous", "egress.json"):
                    saved = self.transaction / "before" / name
                    if exists(saved):
                        saved.unlink()
                        fsync_dir(saved.parent)
                if exists(self.backup):
                    exchange(self.transaction, self.backup)
                else:
                    durable_rename(self.transaction, self.backup)
        else:
            if tx_id != value["directory"]:
                raise fail("journal_invalid")
            active_id = identity(self.current, stat.S_ISDIR)
            previous, candidate = value["previous"], value["candidate"]
            # An interrupted exchange is recognized by directory identity, even
            # if the daemon died immediately after renameat2 returned.
            if not value["active"] and exists(self.unit):
                self.service.stop()
            if value["new_unit"] and exists(self.unit):
                self.service.set_enabled(False)
            if candidate is not None and active_id == candidate:
                staged = self.transaction / "payload"
                if identity(staged, stat.S_ISDIR) != previous:
                    raise fail("journal_invalid")
                if previous is None:
                    durable_rename(self.current, staged)
                else:
                    exchange(self.current, staged)
            elif active_id != previous:
                raise fail("journal_invalid")
            self.apply_inputs(self.transaction / "before")
            self.service.reload()
            if value["active"]:
                self.service.start()
                self._verify_service_healthy(rollback=True)
        atomic_file(self.pending, None)
        if exists(self.transaction):
            shutil.rmtree(self.transaction)


HEADER_TOKEN = re.compile(rb"[!#$%&'*+.^_`|~0-9A-Za-z-]+")
CONTENT_TYPE = re.compile(
    rb"application/json(?:[ \t]*;[ \t]*charset=utf-8)?", re.IGNORECASE
)
RESPONSES = {
    200: "OK",
    202: "Accepted",
    400: "Bad Request",
    403: "Forbidden",
    404: "Not Found",
    405: "Method Not Allowed",
    408: "Request Timeout",
    409: "Conflict",
    413: "Content Too Large",
    415: "Unsupported Media Type",
    431: "Request Header Fields Too Large",
    503: "Service Unavailable",
}


def get_peer_groups(connection):
    # Linux SO_PEERGROUPS gives the credentials captured on connect. Looking up
    # a username's groups would accept grants the peer has not actually acquired.
    raw = connection.getsockopt(
        socket.SOL_SOCKET, getattr(socket, "SO_PEERGROUPS", 59), 1024
    )
    return {gid for (gid,) in struct.iter_unpack("=I", raw)}


def allowed_peer(connection, group):
    try:
        _, uid, gid = struct.unpack(
            "=iII", connection.getsockopt(socket.SOL_SOCKET, socket.SO_PEERCRED, 12)
        )
        return uid == 0 or gid == group or group in get_peer_groups(connection)
    except (OSError, struct.error):
        return False


class ControlHandler(socketserver.BaseRequestHandler):
    def receive(self, size, deadline):
        remaining = deadline - time.monotonic()
        if remaining <= 0:
            raise fail("request_timeout", 408)
        self.request.settimeout(remaining)
        block = self.request.recv(size)
        if not block:
            raise fail("invalid_request", 400)
        return block

    def request_data(self):
        deadline = time.monotonic() + REQUEST_TIMEOUT
        raw = bytearray()
        while b"\r\n\r\n" not in raw:
            if len(raw) >= HEADER_LIMIT:
                raise fail("headers_too_large", 431)
            raw.extend(self.receive(min(4096, HEADER_LIMIT - len(raw)), deadline))
        head, body = raw.split(b"\r\n\r\n", 1)
        line, *header_lines = bytes(head).split(b"\r\n")
        parts = line.split(b" ")
        if (
            len(parts) != 3
            or not HEADER_TOKEN.fullmatch(parts[0])
            or parts[2] not in {b"HTTP/1.0", b"HTTP/1.1"}
        ):
            raise fail("invalid_request", 400)
        method, target, _ = parts
        if method != b"POST":
            raise fail("method_not_allowed", 405)
        if target not in {b"/status", b"/jobs"}:
            raise fail("not_found", 404)
        headers = {}
        for line in header_lines:
            name, delimiter, value = line.partition(b":")
            name = name.lower()
            if (
                not delimiter
                or not HEADER_TOKEN.fullmatch(name)
                or name in headers
                or any(byte < 32 and byte != 9 or byte == 127 for byte in value)
            ):
                raise fail("invalid_request", 400)
            headers[name] = value.strip(b" \t")
        if {
            b"transfer-encoding",
            b"expect",
            b"upgrade",
            b"content-encoding",
        } & headers.keys():
            raise fail("invalid_request", 400)
        length = headers.get(b"content-length", b"")
        if not re.fullmatch(rb"[1-9][0-9]{0,9}", length):
            raise fail("invalid_request", 400)
        count = int(length)
        if count > BODY_LIMIT:
            raise fail("body_too_large", 413)
        if not CONTENT_TYPE.fullmatch(headers.get(b"content-type", b"")):
            raise fail("unsupported_media_type", 415)
        if len(body) > count:
            raise fail("invalid_request", 400)
        while len(body) < count:
            body.extend(self.receive(count - len(body), deadline))
        try:
            data = parse_json(body)
        except (ValueError, RecursionError):
            raise fail("invalid_request", 400) from None
        if not isinstance(data, dict):
            raise fail("invalid_request", 400)
        return target, data

    def dispatch(self):
        if not allowed_peer(self.request, self.server.gid):
            raise fail("forbidden", 403)
        target, data = self.request_data()
        if target == b"/status":
            if data:
                raise fail("invalid_request", 400)
            return 200, self.server.maintenance.snapshot()
        if data.get("action") == SYNC_ACTION:
            version = data.get("version")
            if (
                set(data) != {"action", "version"}
                or not isinstance(version, str)
                or not SYNC_VERSION.fullmatch(version)
            ):
                raise fail("invalid_request", 400)
            return 202, self.server.maintenance.start_sync(version)
        if "action" not in data or not set(data) <= {"action", "release_id", "force"}:
            raise fail("invalid_request", 400)
        action = data["action"]
        if not isinstance(action, str) or action not in ACTIONS:
            raise fail("invalid_action", 400)
        release = data.get("release_id")
        if "release_id" in data and (
            action not in RELEASE_ACTIONS
            or not isinstance(release, str)
            or not IDENTIFIER.fullmatch(release)
        ):
            raise fail("invalid_release", 400)
        force = data.get("force", False)
        if "force" in data and (
            type(force) is not bool or (force and action not in FORCE_ACTIONS)
        ):
            raise fail("invalid_request", 400)
        return 202, self.server.maintenance.start_job(action, release, force=force)

    def handle(self):
        try:
            status, value = self.dispatch()
            encoded = json.dumps(
                value, ensure_ascii=True, separators=(",", ":"), allow_nan=False
            ).encode("ascii")
            if len(encoded) > SNAPSHOT_LIMIT:
                raise fail("snapshot_too_large")
        except TimeoutError:
            status, encoded = 408, b'{"code":"gemini_maintenance_request_timeout"}'
        except Failure as error:
            status, encoded = error.status, json.dumps({"code": error.code}).encode(
                "ascii"
            )
        except Exception:
            status, encoded = 503, b'{"code":"gemini_maintenance_operation_failed"}'
        try:
            self.request.settimeout(1)
            headers = (
                f"HTTP/1.1 {status} {RESPONSES[status]}\r\nContent-Type: application/json\r\n"
                f"Content-Length: {len(encoded)}\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n"
            )
            self.request.sendall(headers.encode("ascii") + encoded)
        except OSError:
            pass


class ControlServer(socketserver.ThreadingMixIn, socketserver.UnixStreamServer):
    daemon_threads = True
    request_queue_size = 16

    def __init__(self, path, maintenance, gid):
        self.maintenance = maintenance
        self.gid = gid
        self.capacity = threading.BoundedSemaphore(8)
        super().__init__(str(path), ControlHandler)
        self.timeout = 0.25

    def process_request(self, request, address):
        if not self.capacity.acquire(blocking=False):
            self.shutdown_request(request)
            return
        try:
            super().process_request(request, address)
        except BaseException:
            self.capacity.release()
            raise

    def process_request_thread(self, request, address):
        try:
            super().process_request_thread(request, address)
        finally:
            self.capacity.release()

    def handle_error(self, *_):
        # socketserver normally logs the full exception and client address.
        pass


def socket_identity(path):
    if not exists(path):
        return None
    info = path.lstat()
    if not stat.S_ISSOCK(info.st_mode) or info.st_uid != 0:
        raise ValueError("unsafe socket path")
    return info.st_dev, info.st_ino


def serve(daemon, socket_path, gid, *, stop=None):
    require_root(socket_path.parent, stat.S_ISDIR)
    existing = socket_identity(socket_path)
    if existing is not None:
        with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as peer:
            peer.settimeout(0.25)
            try:
                peer.connect(str(socket_path))
            except ConnectionRefusedError:
                if socket_identity(socket_path) != existing:
                    raise ValueError("socket changed") from None
                socket_path.unlink()
            else:
                raise ValueError("socket already bound")
    stop = stop if stop is not None else threading.Event()
    bound = None
    try:
        with ControlServer(socket_path, daemon, gid) as server:
            bound = socket_identity(socket_path)
            os.chown(socket_path, 0, gid, follow_symlinks=False)
            socket_path.chmod(0o660)
            daemon.inspect_later()
            notify = os.environ.get("NOTIFY_SOCKET")
            if notify:
                with socket.socket(socket.AF_UNIX, socket.SOCK_DGRAM) as readiness:
                    readiness.connect(
                        "\0" + notify[1:] if notify.startswith("@") else notify
                    )
                    readiness.sendall(b"READY=1")
            while not stop.is_set():
                server.handle_request()
    finally:
        if bound is not None and socket_identity(socket_path) == bound:
            socket_path.unlink()


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--config", required=True)
    parser.add_argument("--check", action="store_true", help="load the bundle and exit")
    args = parser.parse_args()
    os.umask(0o077)
    stop = threading.Event()
    for sig in (signal.SIGTERM, signal.SIGINT):
        signal.signal(sig, lambda *_: stop.set())
    try:
        maintenance = Maintenance.from_config(canonical(args.config))
        if args.check:
            return 0
        threading.Thread(target=maintenance.recover_interrupted_sync, daemon=True).start()
        serve(maintenance, SOCKET, grp.getgrnam("vm2api").gr_gid, stop=stop)
    except (Failure, OSError, ValueError, KeyError, RecursionError):
        print("Gemini maintenance setup failed", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
