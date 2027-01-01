"""Unit tests for CRAGGemini remote release resolution and idle pool quiesce."""

from contextlib import nullcontext
import hashlib
import importlib.util
import json
from pathlib import Path
import tempfile
import threading
from types import SimpleNamespace
from unittest.mock import Mock, patch

ROOT = Path(__file__).resolve().parents[2]


def load_module(name, relative_path):
    spec = importlib.util.spec_from_file_location(name, ROOT / relative_path)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


def test_maintenance_remote_release_resolution_and_version_ordering():
    gm = load_module("gemini_maintenance", "scripts/gemini-maintenance.py")
    daemon = gm.Maintenance.__new__(gm.Maintenance)
    daemon.crag_bundle = True
    daemon.release = {
        "id": "payload-2026.11.24-gemini-0.4.6",
        "version": "0.4.6",
        "cli_version": "1.5.9",
    }

    pinned_default = daemon.resolve_release(None)
    assert pinned_default["id"] == "payload-2026.11.24-gemini-0.4.6"
    assert pinned_default["pinned"] is True

    pinned_explicit = daemon.resolve_release("payload-2026.11.24-gemini-0.4.6")
    assert pinned_explicit["pinned"] is True

    remote = daemon.resolve_release("payload-2026.11.25-gemini-0.4.7")
    assert remote == {
        "id": "payload-2026.11.25-gemini-0.4.7",
        "version": "0.4.7",
        "cli_version": "1.5.9",
        "pinned": False,
    }

    remote_rc = daemon.resolve_release("payload-2026.11.25-gemini-0.5.0-rc.1")
    assert remote_rc["version"] == "0.5.0-rc.1"
    assert remote_rc["pinned"] is False

    assert daemon.can_update("0.4.4", "1.5.9", "0.4.7", "1.5.9") is True
    assert daemon.can_update("0.4.6", "1.5.9", "0.4.6", "1.5.9") is True
    assert daemon.can_update("0.4.7", "1.5.9", "0.4.4", "1.5.9") is False
    assert daemon.can_update("0.5.0", "1.5.9", "0.5.0-rc.1", "1.5.9") is False
    assert daemon.can_update("0.5.0-rc.1", "1.5.9", "0.5.0", "1.5.9") is True
    # Dynamic agy binding: host-upgraded agy (1.5.20 > 1.5.9) must not block CRAGGemini updates.
    assert daemon.can_update("0.5.8", "1.5.20", "0.5.9", "1.5.9") is True
    assert daemon.can_update("0.5.9", "1.5.20", "0.5.8", "1.5.9") is False

    for invalid in (
        "not-in-catalog",
        "v0.4.6",
        "payload-2026.11.24-crag-3.1.17",
        "../evil",
        "payload-2026.11.24-gemini-0.4.6?x=1",
    ):
        try:
            daemon.resolve_release(invalid)
        except gm.Failure as error:
            assert error.status == 400
            assert error.code == "gemini_maintenance_unknown_release"
        else:
            raise AssertionError(f"resolve_release accepted invalid tag {invalid!r}")

    # Without a bundled release, no id means the newest release of the subscription.
    pinned_release, daemon.release = daemon.release, None
    assert daemon.resolve_release(None) == {
        "id": None, "version": None, "cli_version": None, "pinned": False,
    }
    assert daemon.resolve_release("payload-2026.11.25-gemini-0.4.7")["version"] == "0.4.7"
    daemon.crag_bundle = False
    for release_id in (None, "payload-2026.11.25-gemini-0.4.7"):
        try:
            daemon.resolve_release(release_id)
        except gm.Failure as error:
            assert (error.status, error.code) == (409, "gemini_maintenance_local_payload_source_required")
        else:
            raise AssertionError("local-only bundle resolved a release")
    daemon.release = pinned_release

    # Legacy non-CRAG bundles remain strictly pinned to catalog.json.
    try:
        daemon.resolve_release("payload-2026.11.25-gemini-0.4.7")
    except gm.Failure as error:
        assert error.status == 400
        assert error.code == "gemini_maintenance_unknown_release"
    else:
        raise AssertionError("non-CRAG bundle accepted remote release tag")


def test_host_maintenance_quiesce_stops_only_idle_resident_pools():
    gh = load_module("gemini_host", "scripts/gemini-host.py")
    host = gh.Host.__new__(gh.Host)
    host.pending = {}
    host.terminals = {}
    host.runs = {}
    host.active_infers = {}
    host.daemon_shards = {"shard-0": object()}
    host.native_sessions = {"env-1": object()}
    stopped = []

    def stop_shard(shard_id):
        host.daemon_shards.pop(shard_id)
        stopped.append(("shard", shard_id))

    def stop_session(env_id):
        host.native_sessions.pop(env_id)
        stopped.append(("session", env_id))

    host._stop_shard = stop_shard
    host.stop_native_session = stop_session

    result = host._request("maintenance-quiesce", {})
    assert result == {"busy": False, "stopped": 2}
    assert stopped == [("shard", "shard-0"), ("session", "env-1")]
    assert not host.daemon_shards and not host.native_sessions

    # Active inference must refuse quiesce without stopping any resident pool.
    host.daemon_shards = {"shard-1": object()}
    host.active_infers = {"env-1": {"req-1": object()}}
    busy = host._request("maintenance-quiesce", {})
    assert busy == {"busy": True}
    assert "shard-1" in host.daemon_shards


def test_crag_default_public_key_recognition_and_pinned_agy_reuse():
    import hashlib
    import tempfile

    gm = load_module("gemini_maintenance", "scripts/gemini-maintenance.py")
    with tempfile.TemporaryDirectory() as tmp:
        root = Path(tmp)
        daemon = gm.Maintenance.__new__(gm.Maintenance)
        daemon.crag_bundle = True
        daemon.runtime = root / "runtime"
        daemon.public_key = root / "etc/gemini-ed25519.pub"
        pubkey_bytes = b"-----BEGIN PUBLIC KEY-----\nTEST\n-----END PUBLIC KEY-----\n"
        daemon.pins = {
            "crag-license-public.pem": {
                "size": len(pubkey_bytes),
                "sha256": hashlib.sha256(pubkey_bytes).hexdigest(),
            }
        }
        # Any crag-license-public.pem under runtime/defaults/ is a default CRAG key.
        assert (
            daemon.is_default_crag_public_key(
                daemon.runtime / "defaults" / ("a" * 64) / "crag-license-public.pem"
            )
            is True
        )
        assert (
            daemon.is_default_crag_public_key(
                daemon.runtime / "defaults/0.3.0/crag-license-public.pem"
            )
            is True
        )
        # An external custom key must fail closed unless it matches the pinned default key.
        custom = root / "custom-key.pem"
        custom.write_bytes(b"custom-third-party-key")
        assert daemon.is_default_crag_public_key(custom) is False
        # Non-CRAG bundles never treat external keys as default CRAG keys.
        daemon.crag_bundle = False
        assert (
            daemon.is_default_crag_public_key(
                daemon.runtime / "defaults/0.3.0/crag-license-public.pem"
            )
            is False
        )


def test_quiesce_idle_pools_allows_slow_multi_shard_shutdown():
    import http.server
    import json
    import socketserver
    import tempfile
    import threading
    import time

    gm = load_module("gemini_maintenance", "scripts/gemini-maintenance.py")
    if not hasattr(socketserver, "UnixStreamServer"):
        return

    with tempfile.TemporaryDirectory(prefix="gm-quiesce-") as tmp:
        sock_path = Path(tmp) / "control.sock"

        class Handler(http.server.BaseHTTPRequestHandler):
            def do_POST(self):
                length = int(self.headers.get("Content-Length", "0") or "0")
                if length:
                    self.rfile.read(length)
                assert self.path == "/maintenance-quiesce"
                # Exceed the legacy 1s UnixHTTP default timeout to prove quiesce
                # tolerates multi-shard teardown without false runtime_unreachable.
                time.sleep(1.2)
                payload = json.dumps({"busy": False, "stopped": 5}).encode("utf-8")
                self.send_response(200)
                self.send_header("Content-Type", "application/json")
                self.send_header("Content-Length", str(len(payload)))
                self.end_headers()
                self.wfile.write(payload)

            def log_message(self, format, *args):
                pass

        server = socketserver.UnixStreamServer(str(sock_path), Handler)
        thread = threading.Thread(target=server.serve_forever, daemon=True)
        thread.start()
        try:
            service = gm.SystemService(sock_path)
            assert service._quiesce_idle_pools() is True
        finally:
            server.shutdown()
            server.server_close()
            thread.join(timeout=2)


def test_agy_snapshot_checks_and_stat_cache():
    gm = load_module("gemini_maintenance", "scripts/gemini-maintenance.py")
    pins = {
        version: {
            f"{state}_sha256": hashlib.sha256(f"{version} {state}".encode()).hexdigest()
            for state in ("unpatched", "patched")
        }
        for version in ("1.5.27", "1.5.20")
    }
    with tempfile.TemporaryDirectory() as tmp:
        root = Path(tmp)
        daemon = gm.Maintenance.__new__(gm.Maintenance)
        daemon.install, daemon.unit, daemon.current = root, root / "unit", root / "current"
        daemon.pending, daemon.backup = root / "pending", root / "backup"
        daemon.release, daemon.job, daemon.agy_patch_status = None, None, None
        daemon.agy_version_cache = None
        daemon.crag_bundle, daemon.egress_ok = True, True
        daemon.guard = threading.Lock()
        daemon.inspect_later = lambda: None
        daemon.service = SimpleNamespace(info=lambda: {})
        daemon.running_version = daemon.control_plane_version = lambda: None
        daemon.sync_view = lambda info: None
        daemon.assess_sandbox = lambda *args, **kwargs: ("pass", None)
        daemon.payload_status = lambda pending: {
            "state": "installed" if daemon.current.exists() else "not_configured",
            "version": "0.6.0", "cli_version": "99.0.0", "issue": None,
            "activation_required": False,
        }
        semantic = gm.classify_agy.__globals__
        agy = daemon.current / "agy"

        def expect(label, check_state, code):
            status = daemon.snapshot()
            check = next(item for item in status["checks"] if item["id"] == "agy_version")
            assert (check["state"], check["code"]) == (check_state, code), (label, check)
            assert len(json.dumps(status).encode("ascii")) < gm.SNAPSHOT_LIMIT

        with (
            patch.object(gm, "require_root", side_effect=lambda path, kind: path.lstat()),
            patch.dict(semantic, {"AGY_SUPPORTED": pins, "file_sha256": Mock(wraps=gm.file_sha256)}),
        ):
            expect("uninstalled", "warning", "gemini_payload_not_installed")
            daemon.current.mkdir()
            missing = "gemini_maintenance_agy_missing"
            expect("missing", "fail", missing)
            agy.write_bytes(b"unknown executable")
            agy.chmod(0o755)
            expect("unsupported", "warning", "gemini_maintenance_agy_unsupported")
            agy.write_bytes(b"1.5.20 patched")
            expect("fallback", "pass", None)
            agy.write_bytes(b"1.5.27 unpatched")
            expect("unpatched default", "pass", None)
            agy.write_bytes(b"1.5.27 patched")
            expect("default", "pass", None)
            expect("cache hit", "pass", None)
            assert semantic["file_sha256"].call_count == 4, "cache hit rehashed agy"
            agy.chmod(0o644)
            expect("not executable", "fail", missing)
            assert semantic["file_sha256"].call_count == 5, "mode change did not invalidate cache"
            agy.unlink()
            expect("removed", "fail", missing)


def test_agy_cache_lifetime():
    gm = load_module("gemini_maintenance", "scripts/gemini-maintenance.py")
    daemon = gm.Maintenance.__new__(gm.Maintenance)
    daemon.guard, daemon.job = threading.Lock(), None
    daemon.snapshot = lambda: {"job": daemon.job.copy()}
    daemon.maintenance_lock = lambda **kwargs: nullcontext()
    daemon.pending = Path(__file__) / "pending"
    daemon.service = Mock()
    daemon.operate = Mock()
    daemon.inspect = Mock()
    daemon.agy_version_cache = ("stat", "classification")
    with patch.object(gm.threading, "Thread") as thread:
        daemon.start_job("update_cli", None)
        worker = thread.call_args.kwargs
    worker["target"](*worker["args"])
    daemon.operate.assert_called_once_with("update_cli", None, daemon.service.info.return_value)
    assert daemon.job["status"] == "completed"
    assert daemon.agy_version_cache is None, "update did not clear the classification cache"
    cached = daemon.agy_version_cache = ("stat", "classification")
    daemon.run_job("diagnose", None)
    daemon.inspect.assert_called_once_with(force_sandbox=True)
    assert daemon.agy_version_cache is cached, "diagnose cleared the classification cache"


def test_agy_snapshot_and_sync_respect_kernel_max_and_target_version():
    gm = load_module("gemini_maintenance", "scripts/gemini-maintenance.py")
    pins = {
        version: {
            "version": version,
            "unpatched_sha256": hashlib.sha256(f"{version} stock".encode()).hexdigest(),
            "patched_sha256": hashlib.sha256(f"{version} stock".encode()).hexdigest(),
            "patch_required": False,
        }
        for version in ("1.6.7", "1.6.1", "1.6.0")
    }
    manifest_64 = {
        "family": "crag",
        "encrypted": True,
        "software_version": "0.6.64",
        "min_agy_version": "1.6.0",
        "capabilities": ["agy_1_6_0_canonical_gate_v1"],
        "protocol_capabilities": {"agy_1_6_0_canonical_gate_v1": True, "min_agy_version": "1.6.0"},
        "sha256": {"agy": pins["1.6.0"]["unpatched_sha256"]},
    }
    manifest_65 = {
        "family": "crag",
        "encrypted": True,
        "software_version": "0.6.65",
        "min_agy_version": "1.6.0",
        "capabilities": ["agy_1_6_0_canonical_gate_v1", "agy_1_6_1_canonical_gate_v1"],
        "protocol_capabilities": {
            "agy_1_6_0_canonical_gate_v1": True,
            "agy_1_6_1_canonical_gate_v1": True,
            "native_media_options_min_agy_version": "1.6.1",
            "min_agy_version": "1.6.0",
        },
        "sha256": {"agy": pins["1.6.1"]["unpatched_sha256"]},
    }
    with tempfile.TemporaryDirectory() as tmp:
        root = Path(tmp)
        daemon = gm.Maintenance.__new__(gm.Maintenance)
        daemon.install, daemon.unit, daemon.current = root, root / "unit", root / "current"
        daemon.pending, daemon.backup = root / "pending", root / "backup"
        daemon.release, daemon.job, daemon.agy_patch_status = None, None, None
        daemon.agy_version_cache = None
        daemon.crag_bundle, daemon.egress_ok = True, True
        daemon.guard = threading.Lock()
        daemon.inspect_later = lambda: None
        daemon.service = SimpleNamespace(info=lambda: {})
        daemon.running_version = daemon.control_plane_version = lambda: None
        daemon.sync_view = lambda info: None
        daemon.assess_sandbox = lambda *args, **kwargs: ("pass", None)
        daemon.payload_status = lambda pending: {
            "state": "installed", "version": "0.6.65", "cli_version": None, "issue": None,
            "activation_required": False,
        }
        daemon.current.mkdir()
        agy = daemon.current / "agy"
        manifest_file = daemon.current / "manifest.json"
        semantic = gm.classify_agy.__globals__

        def agy_check():
            status = daemon.snapshot()
            check = next(item for item in status["checks"] if item["id"] == "agy_version")
            return check["state"], check["code"]

        with (
            patch.object(gm, "require_root", side_effect=lambda path, kind: path.lstat()),
            patch.object(gm, "read_root", side_effect=lambda path, _limit: path.read_bytes()),
            patch.dict(semantic, {"AGY_SUPPORTED": pins, "AGY_DEFAULT_VERSION": "1.6.1"}),
        ):
            # 0.6.64 + 1.6.0 -> pass, no sync needed
            manifest_file.write_text(json.dumps(manifest_64), encoding="utf-8")
            agy.write_bytes(b"1.6.0 stock")
            agy.chmod(0o755)
            assert agy_check() == ("pass", None)
            assert daemon.agy_needs_payload_sync() is False

            # 0.6.64 + 1.6.1 -> warning (incompatible with 1.6.0-only kernel), sync needed
            agy.write_bytes(b"1.6.1 stock")
            agy.chmod(0o755)
            assert agy_check() == ("warning", "gemini_maintenance_agy_unsupported")
            assert daemon.agy_needs_payload_sync() is True

            # 0.6.65 + 1.6.0 -> pass (0.6.65 runs on 1.6.0), sync needed to upgrade to 1.6.1
            manifest_file.write_text(json.dumps(manifest_65), encoding="utf-8")
            agy.write_bytes(b"1.6.0 stock")
            agy.chmod(0o755)
            assert agy_check() == ("pass", None)
            assert daemon.agy_needs_payload_sync() is True

            # 0.6.65 + 1.6.1 -> pass, no sync needed (no downgrade)
            agy.write_bytes(b"1.6.1 stock")
            agy.chmod(0o755)
            assert agy_check() == ("pass", None)
            assert daemon.agy_needs_payload_sync() is False

            # 0.6.65 + 1.6.7 -> warning (above 1.6.1 gate ceiling), sync needed
            agy.write_bytes(b"1.6.7 stock")
            agy.chmod(0o755)
            assert agy_check() == ("warning", "gemini_maintenance_agy_unsupported")
            assert daemon.agy_needs_payload_sync() is True

            # 0.6.66 + 1.6.1 -> pass, sync needed to upgrade to 1.6.7; 0.6.66 + 1.6.7 -> pass, no sync
            manifest_66 = {
                "family": "crag",
                "encrypted": True,
                "software_version": "0.6.66",
                "min_agy_version": "1.6.0",
                "capabilities": [
                    "agy_1_6_0_canonical_gate_v1",
                    "agy_1_6_1_canonical_gate_v1",
                    "agy_1_6_7_canonical_gate_v1",
                    "request_body_gzip_v1",
                    "native_heic_images_v1",
                ],
                "protocol_capabilities": {
                    "agy_1_6_0_canonical_gate_v1": True,
                    "agy_1_6_1_canonical_gate_v1": True,
                    "agy_1_6_7_canonical_gate_v1": True,
                    "native_heic_images_min_agy_version": "1.6.5",
                    "min_agy_version": "1.6.0",
                },
                "sha256": {"agy": pins["1.6.7"]["unpatched_sha256"]},
            }
            manifest_file.write_text(json.dumps(manifest_66), encoding="utf-8")
            agy.write_bytes(b"1.6.1 stock")
            agy.chmod(0o755)
            assert agy_check() == ("pass", None)
            assert daemon.agy_needs_payload_sync() is True
            agy.write_bytes(b"1.6.7 stock")
            agy.chmod(0o755)
            assert agy_check() == ("pass", None)
            assert daemon.agy_needs_payload_sync() is False


if __name__ == "__main__":
    test_maintenance_remote_release_resolution_and_version_ordering()
    test_host_maintenance_quiesce_stops_only_idle_resident_pools()
    test_crag_default_public_key_recognition_and_pinned_agy_reuse()
    test_quiesce_idle_pools_allows_slow_multi_shard_shutdown()
    test_agy_snapshot_checks_and_stat_cache()
    test_agy_cache_lifetime()
    test_agy_snapshot_and_sync_respect_kernel_max_and_target_version()
    print("gemini-maintenance remote release, quiesce and agy maintenance verified")
