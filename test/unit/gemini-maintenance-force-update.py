"""Unit tests for CRAGGemini force update (stage-first, drain, interrupt, health probe & atomic rollback)."""

import fcntl
import importlib.util
import json
import os
from pathlib import Path
import tempfile
import threading
import time
from types import SimpleNamespace
from unittest.mock import patch

ROOT = Path(__file__).resolve().parents[2]


def load_module(name, relative_path):
    spec = importlib.util.spec_from_file_location(name, ROOT / relative_path)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


def test_host_maintenance_drain_rejects_new_work_and_stops_only_idle_pools():
    gh = load_module("gemini_host_force_test", "scripts/gemini-host.py")
    with tempfile.TemporaryDirectory() as tmp:
        host = gh.Host.__new__(gh.Host)
        host.directory = Path(tmp)
        host.lock = threading.RLock()
        host.terminals = {}
        host.runs = {}
        host.active_infers = {"env-active": {"req-1": {"cancel_event": threading.Event(), "cancel_fn": None}}}
        host.daemon_shards = {
            "shard-idle": SimpleNamespace(members=("env-idle",)),
            "shard-busy": SimpleNamespace(members=("env-active",)),
        }
        host.native_sessions = {
            "env-idle-sess": object(),
            "env-active": object(),
        }
        stopped = []
        host._stop_shard = lambda sid: (host.daemon_shards.pop(sid, None), stopped.append(("shard", sid)))
        host.stop_native_session = lambda eid: (host.native_sessions.pop(eid, None), stopped.append(("session", eid)))

        res = host._request("maintenance-drain", {"active": True})
        assert res["draining"] is True
        assert res["busy"] is True
        assert res["active_infers"] == 1
        assert res["stopped_idle"] == 2
        assert stopped == [("shard", "shard-idle"), ("session", "env-idle-sess")]
        assert "shard-busy" in host.daemon_shards
        assert "env-active" in host.native_sessions

        # Draining state rejects new operations with retryable 503 gemini_maintenance_draining.
        for op, body in (
            ("create", {}),
            ("infer-target", {"id": "env-idle"}),
            ("usage-probe", {"id": "env-idle"}),
            ("token-refresh", {"id": "env-idle"}),
        ):
            try:
                host.request(op, body)
            except gh.Failure as err:
                assert (err.status, err.code) == (503, "gemini_maintenance_draining"), (op, err.status, err.code)
            else:
                raise AssertionError(f"draining host admitted {op}")

        # Background warm scheduling is suppressed while draining.
        assert host._schedule_warm_locked("env-idle") is False

        # Maintenance status stays strict {"busy": bool}.
        assert host._request("maintenance-status", {}) == {"busy": True}

        # Clearing drain restores admission.
        cleared = host._request("maintenance-drain", {"active": False})
        assert cleared["draining"] is False
        assert host._maintenance_draining is False


def test_host_maintenance_interrupt_terminates_inflight_work_without_touching_credentials():
    gh = load_module("gemini_host_interrupt_test", "scripts/gemini-host.py")
    with tempfile.TemporaryDirectory() as tmp:
        state = Path(tmp)
        env_file = state / "environments.json"
        cred_file = state / "env-1" / "oauth.json"
        cred_file.parent.mkdir(parents=True)
        env_bytes = b'{"env-1":{"id":"env-1","auth_state":"authorized"}}'
        cred_bytes = b'{"refresh_token":"1//fixture-untouched"}'
        env_file.write_bytes(env_bytes)
        cred_file.write_bytes(cred_bytes)

        host = gh.Host.__new__(gh.Host)
        host.directory = state
        host.lock = threading.RLock()
        cancel_called = []
        cancel_ev = threading.Event()
        infer_entry = {
            "request_id": "req-1",
            "cancel_event": cancel_ev,
            "cancel_fn": lambda: cancel_called.append("req-1"),
        }
        host.active_infers = {"env-1": {"req-1": infer_entry}}
        host.runs = {"env-run": {"process": object(), "evidence": {}}}
        host.terminals = {"env-term": object()}
        host.daemon_shards = {"shard-0": SimpleNamespace(members=("env-1",))}
        host.native_sessions = {"env-1": object()}

        events = []
        host.stop_run = lambda eid: (host.runs.pop(eid, None), events.append(("run", eid)))
        host.stop_terminal = lambda eid: (host.terminals.pop(eid, None), events.append(("term", eid)))
        host._stop_shard = lambda sid: (host.daemon_shards.pop(sid, None), events.append(("shard", sid)))
        host.stop_native_session = lambda eid: (host.native_sessions.pop(eid, None), events.append(("session", eid)))

        result = host._request("maintenance-interrupt", {})
        assert result["draining"] is True
        assert result["interrupted_infers"] == 1
        assert result["interrupted_runs"] == 1
        assert result["interrupted_terminals"] == 1
        assert result["stopped_pools"] == 2
        assert infer_entry.get("maintenance_interrupted") is True
        assert cancel_ev.is_set()
        assert cancel_called == ["req-1"]
        assert events == [("run", "env-run"), ("term", "env-term"), ("shard", "shard-0"), ("session", "env-1")]
        assert env_file.read_bytes() == env_bytes
        assert cred_file.read_bytes() == cred_bytes


def test_maintenance_force_stages_without_blocking_lock_then_drains_and_interrupts():
    gm = load_module("gemini_maintenance_force_test", "scripts/gemini-maintenance.py")
    with tempfile.TemporaryDirectory() as tmp:
        root = Path(tmp)
        state = root / "state"
        state.mkdir()
        current = root / "current"
        current.mkdir()
        (current / "manifest.json").write_bytes(b'{"version":"0.6.0"}')
        tx = root / ".maintenance-transaction"
        tx_payload = tx / "payload"
        unit = root / "vm2api-gemini.service"
        unit.write_bytes(b"[Unit]\n[Service]\nExecStart=/usr/bin/python3 -I /r/scripts/gemini-host.py\n")

        daemon = gm.Maintenance.__new__(gm.Maintenance)
        daemon.guard = threading.Lock()
        daemon.state = state
        daemon.lockfile = state / "maintenance.lock"
        daemon.stage_lockfile = state / "maintenance-stage.lock"
        daemon.pending = state / "maintenance.pending"
        daemon.activation = state / "release-activation.json"
        daemon.current = current
        daemon.transaction = tx
        daemon.backup = root / ".maintenance-rollback"
        daemon.unit = unit
        daemon.job = {
            "id": "job-force-1",
            "action": "update_native",
            "status": "running",
            "phase": "checking",
            "error_code": None,
            "started_at": "2026-12-14T00:00:00Z",
            "finished_at": None,
        }
        timeline = []

        def fake_stage(action, release_id, info):
            # Verify maintenance.lock is NOT exclusively held during background staging!
            fd = os.open(daemon.lockfile, os.O_CREAT | os.O_RDWR, 0o600)
            try:
                fcntl.flock(fd, fcntl.LOCK_SH | fcntl.LOCK_NB)
                fcntl.flock(fd, fcntl.LOCK_UN)
            finally:
                os.close(fd)
            timeline.append("staged_unlocked")
            tx_payload.mkdir(parents=True, exist_ok=True)
            (tx_payload / "manifest.json").write_bytes(b'{"version":"0.6.1"}')
            return {
                "before": unit.read_bytes(),
                "current_id": [1, 100],
                "candidate_id": [1, 200],
                "good": True,
            }

        class FakeService:
            def info(self):
                return {"ActiveState": "active", "LoadState": "loaded"}

            def ensure_idle(self, _info):
                raise gm.fail("busy", 409)

            def drain_and_interrupt(self, _info, *, phase_cb=None):
                # Inside critical section, maintenance.lock MUST be held exclusively.
                fd = os.open(daemon.lockfile, os.O_RDWR)
                try:
                    try:
                        fcntl.flock(fd, fcntl.LOCK_SH | fcntl.LOCK_NB)
                    except BlockingIOError:
                        timeline.append("lock_held_for_drain")
                    else:
                        raise AssertionError("maintenance.lock was not held during drain")
                finally:
                    os.close(fd)
                if phase_cb:
                    phase_cb("draining")
                timeline.append("draining")
                if phase_cb:
                    phase_cb("interrupting")
                timeline.append("interrupting")
                return {"draining": True, "interrupted": True}

            def reload(self):
                timeline.append("reload")

            def start(self):
                timeline.append("start")

            def verify_started(self):
                timeline.append("verify_started")
                return True

        daemon.service = FakeService()
        daemon._stage_operation = fake_stage
        daemon._commit_staged_transaction = lambda staged, info: (
            daemon.service.reload(),
            daemon.service.start(),
            daemon.phase("verifying_health"),
            daemon._verify_service_healthy(rollback=False),
            timeline.append("committed"),
        )
        daemon.unit_bytes = lambda: unit.read_bytes()

        with (
            patch.object(gm, "require_root", side_effect=lambda p, k: p.lstat()),
            patch.object(gm, "identity", side_effect=lambda p, k: [1, 100] if p == current else [1, 200]),
            patch.object(daemon, "maintenance_lock") as lock_spy,
        ):
            # Use a real exclusive flock wrapper on lockfile so we test non-blocking staging!
            def real_lock(exclusive=True):
                from contextlib import contextmanager

                @contextmanager
                def _ctx():
                    fd = os.open(daemon.lockfile, os.O_CREAT | os.O_RDWR, 0o600)
                    try:
                        fcntl.flock(fd, (fcntl.LOCK_EX if exclusive else fcntl.LOCK_SH) | fcntl.LOCK_NB)
                        yield
                    finally:
                        os.close(fd)

                return _ctx()

            lock_spy.side_effect = real_lock
            # 1. Default force=False still fails with 409 busy.
            daemon.run_job("update_native", "payload-2026.12.14-gemini-0.6.1", force=False)
            assert daemon.job["status"] == "failed"
            assert daemon.job["error_code"] == "gemini_maintenance_busy"
            assert timeline == []

            # 2. force=True stages unlocked first, then locks, drains, interrupts, restarts & probes health.
            daemon.job["status"] = "running"
            daemon.job["error_code"] = None
            daemon.stage_lock = lambda: real_lock(exclusive=True)
            # Use distinct lock file for stage_lock so it does not collide with maintenance.lock
            from contextlib import nullcontext

            daemon.stage_lock = lambda: nullcontext()
            daemon.run_job("update_native", "payload-2026.12.14-gemini-0.6.1", force=True)
            assert daemon.job["status"] == "completed", daemon.job
            assert daemon.job["error_code"] is None
            assert timeline == [
                "staged_unlocked",
                "lock_held_for_drain",
                "draining",
                "interrupting",
                "reload",
                "start",
                "verify_started",
                "committed",
            ]


def test_maintenance_health_probe_failure_triggers_atomic_rollback_and_verifies_recovery():
    gm = load_module("gemini_maintenance_rollback_test", "scripts/gemini-maintenance.py")
    with tempfile.TemporaryDirectory() as tmp:
        root = Path(tmp)
        state = root / "state"
        state.mkdir()
        current = root / "current"
        current.mkdir()
        (current / "manifest.json").write_bytes(b"old-v1")
        tx = root / ".maintenance-transaction"
        (tx / "payload").mkdir(parents=True)
        (tx / "payload" / "manifest.json").write_bytes(b"new-v2")
        (tx / "before" / "runtime").mkdir(parents=True)
        (tx / "after" / "runtime").mkdir(parents=True)
        unit = root / "vm2api-gemini.service"
        unit.write_bytes(b"old-unit")
        (tx / "before" / "unit").write_bytes(b"old-unit")
        (tx / "after" / "unit").write_bytes(b"new-unit")
        env_file = state / "environments.json"
        env_bytes = b'{"env-1":{"oauth":"preserved"}}'
        env_file.write_bytes(env_bytes)

        daemon = gm.Maintenance.__new__(gm.Maintenance)
        daemon.guard = threading.Lock()
        daemon.state = state
        daemon.runtime = root / "runtime"
        daemon.runtime.mkdir()
        daemon.pending = state / "maintenance.pending"
        daemon.activation = state / "release-activation.json"
        daemon.current = current
        daemon.transaction = tx
        daemon.backup = root / ".maintenance-rollback"
        daemon.unit = unit
        daemon.egress_pin = None
        daemon.job = {"phase": "checking", "status": "running", "error_code": None}

        phases = []
        starts = []
        health_calls = []

        def record_phase(name):
            phases.append(name)
            daemon.job["phase"] = name

        daemon.phase = record_phase

        class FlakyService:
            def reload(self):
                pass

            def start(self):
                starts.append((current / "manifest.json").read_bytes())

            def verify_started(self):
                manifest = (current / "manifest.json").read_bytes()
                health_calls.append(manifest)
                if manifest == b"new-v2":
                    raise gm.fail("service_health_failed")
                return True

            def stop(self):
                pass

            def set_enabled(self, _v):
                pass

        daemon.service = FlakyService()

        def fake_exchange(left, right):
            tmp_swap = left.parent / ".swap-tmp"
            left.rename(tmp_swap)
            right.rename(left)
            tmp_swap.rename(right)

        def fake_atomic_file(target, data, mode=0o600):
            if data is None:
                target.unlink(missing_ok=True)
            else:
                target.write_bytes(data)

        def fake_identity(path, kind):
            if not path.exists():
                return None
            st = path.lstat()
            return [st.st_dev, st.st_ino]

        staged = {
            "before": b"old-unit",
            "current_id": fake_identity(current, None),
            "candidate_id": fake_identity(tx / "payload", None),
            "good": True,
        }

        def fake_read_root(path, limit):
            return path.read_bytes()[:limit]

        with (
            patch.object(gm, "require_root", side_effect=lambda p, k: p.lstat()),
            patch.object(gm, "read_root", side_effect=fake_read_root),
            patch.object(gm, "exchange", side_effect=fake_exchange),
            patch.object(gm, "atomic_file", side_effect=fake_atomic_file),
            patch.object(gm, "identity", side_effect=fake_identity),
            patch.object(gm, "fsync_dir", lambda _p: None),
        ):
            try:
                daemon._commit_staged_transaction(staged, {"ActiveState": "active"})
            except gm.Failure as err:
                assert err.code == "gemini_maintenance_service_health_failed"
            else:
                raise AssertionError("expected service_health_failed")

        # Rolled back atomically to old-v1, unit restored, pending cleared, credentials untouched.
        assert (current / "manifest.json").read_bytes() == b"old-v1"
        assert unit.read_bytes() == b"old-unit"
        assert not daemon.pending.exists()
        assert env_file.read_bytes() == env_bytes
        assert starts == [b"new-v2", b"old-v1"]
        assert health_calls == [b"new-v2", b"old-v1"]
        assert phases == ["applying", "starting", "verifying_health", "restoring"]


def test_control_handler_force_validation():
    gm = load_module("gemini_maintenance_ctrl_test", "scripts/gemini-maintenance.py")
    daemon = gm.Maintenance.__new__(gm.Maintenance)
    daemon.guard = threading.Lock()
    daemon.job = None
    daemon.crag_bundle = True
    daemon.release = None
    try:
        daemon.start_job("diagnose", None, force=True)
    except gm.Failure as err:
        assert (err.status, err.code) == (400, "gemini_maintenance_invalid_request")
    else:
        raise AssertionError("diagnose accepted force=True")

    try:
        daemon.start_job("rollback", None, force="yes")
    except gm.Failure as err:
        assert (err.status, err.code) == (400, "gemini_maintenance_invalid_request")
    else:
        raise AssertionError("rollback accepted non-bool force")


if __name__ == "__main__":
    test_host_maintenance_drain_rejects_new_work_and_stops_only_idle_pools()
    test_host_maintenance_interrupt_terminates_inflight_work_without_touching_credentials()
    test_maintenance_force_stages_without_blocking_lock_then_drains_and_interrupts()
    test_maintenance_health_probe_failure_triggers_atomic_rollback_and_verifies_recovery()
    test_control_handler_force_validation()
    print("gemini-maintenance force update & lossless rollback verified")
