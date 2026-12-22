"""Offline control-socket regression tests for slow Gemini host work."""

import http.client
import json
import socket
import tempfile
import threading
import time
import unittest
from importlib.util import module_from_spec, spec_from_file_location
from pathlib import Path
from unittest.mock import Mock, patch


ROOT = Path(__file__).resolve().parents[2]
spec = spec_from_file_location("gemini_host", ROOT / "scripts/gemini-host.py")
host = module_from_spec(spec)
spec.loader.exec_module(host)


def call(path, op, timeout):
    with socket.socket(socket.AF_UNIX) as conn:
        conn.settimeout(timeout)
        conn.connect(path)
        body = b'{"id":"one"}'
        conn.sendall(f"POST /{op} HTTP/1.0\r\nContent-Length: {len(body)}\r\n\r\n".encode() + body)
        with http.client.HTTPResponse(conn) as response:
            response.begin()
            return json.load(response)


class HostTests(unittest.TestCase):
    def setUp(self):
        h = self.host = host.Host.__new__(host.Host)
        h.lock = threading.RLock()
        h.environments = {"one": {"id": "one", "auth_state": "authorized",
                                  "auth_method": "api_key", "name": "one", "proxy_id": None}}
        h.payload_mode = "fixture"
        h.payload_state = "installed"
        h.payload_version = "fixture"
        h.payload_issue = None
        h.inspect_payload = Mock()
        h.oauth_runtime_issue = Mock(return_value=None)
        h.ensure_payload = Mock()
        h._schedule_warm_locked = Mock()
        h._schedule_eligibility_probe_locked = Mock()
        h.runtime_policy = host.normalize_runtime_policy({})
        h._retiring_native = set()
        h._account_refreshing = set()
        h._token_refreshing = set()
        h._maintenance_draining = False
        for field in ("last_inference", "active_infers", "runs", "terminals", "native_sessions",
                      "daemon_shards", "_account_shard_map", "_shard_locks"):
            setattr(h, field, {})

    def test_late_probe_cannot_change_busy_or_replaced_workers(self):
        h = self.host
        for workers in (h.native_sessions, h.daemon_shards):
            for action in ("busy", "replace"):
                with self.subTest(action=action, shard=workers is h.daemon_shards):
                    started = threading.Event()
                    finish = threading.Event()
                    worker = Mock(members={"one"}, _last_health_at=time.monotonic() - 30, _health_failures=2)
                    workers["one"] = worker

                    def probe(timeout):
                        started.set()
                        finish.wait(3)
                        return {"needs_recovery": True}

                    worker.probe_health.side_effect = probe
                    thread = threading.Thread(target=h.cleanup)
                    thread.start()
                    self.assertTrue(started.wait(1))
                    self.assertTrue(h.lock.acquire(timeout=1))
                    try:
                        if action == "busy":
                            h.active_infers["one"] = {"request": {}}
                        else:
                            workers["one"] = Mock()
                    finally:
                        h.lock.release()
                        finish.set()
                    thread.join(2)
                    self.assertFalse(thread.is_alive())
                    self.assertEqual(worker._health_failures, 2)
                    worker.close.assert_not_called()
                    workers.pop("one").close.assert_not_called()
                    h.active_infers.clear()

    def test_cleanup_skips_reused_and_directly_busy_workers(self):
        h = self.host
        h._shard_faults = {}
        for workers in (h.native_sessions, h.daemon_shards):
            for case in ("reused", "busy", "active", "queued"):
                with self.subTest(shard=workers is h.daemon_shards, case=case):
                    worker = Mock(members={"one"}, _ever_ready=True, last_used=1,
                                  native_diagnostic=None, _health_failures=0,
                                  _last_health_at=time.monotonic() - 30)
                    workers["one"] = worker

                    def probe(timeout):
                        if case == "reused":
                            worker.last_used = time.monotonic()
                        if case in ("active", "queued"):
                            return {"needs_recovery": True, case: 1}
                        return {"needs_recovery": True, "pool": {"total_active_slots": int(case == "busy")}}

                    worker.probe_health.side_effect = probe
                    h.cleanup()
                    worker.probe_health.assert_called_once()
                    worker.close.assert_not_called()
                    self.assertIs(workers.pop("one"), worker)

    def prepare_reauth(self):
        h = self.host
        h.environments["one"].update(auth_method="oauth", profile="fixture", slot=1)
        h._profile_credential_health = Mock(return_value={"state": "missing"})
        h._runtime_proxy_entry = Mock(return_value=(None, "fixture", None, {}))
        h.egress = True
        h._provisioning = set()
        return h

    def test_failed_reauth_start_closes_detached_session_and_releases_reservation(self):
        h = self.prepare_reauth()
        worker = Mock(_ever_ready=False, _last_health_at=0)
        worker.is_alive.return_value = False
        h.native_sessions["one"] = worker
        with patch.object(threading.Thread, "start", side_effect=RuntimeError("thread limit")):
            with self.assertRaises(RuntimeError):
                h.cleanup()
        worker.close.assert_called_once()
        self.assertFalse(h._retiring_native)
        self.assertFalse(h._reauth_checking)
        self.assertNotIn("one", h._reauth_check_next_at)

    def test_reauth_late_success_cannot_undo_disable(self):
        h = self.prepare_reauth()
        h._run_with_maintenance_lock = lambda fn: fn()
        h._profile_token_state = Mock(return_value=(False, False))
        h._heal_env_dir_perms = Mock()
        h.recover_network = Mock()
        h.save = Mock()
        h.env_uid = Mock(return_value=1000)
        h.view = Mock(return_value={})
        h._sync_account_meta_into_computer_profile = Mock()
        h.egress = None

        def disable(*args, **kwargs):
            h.request("disable", {"id": "one"})
            return {"state": "ok", "checked_at": "2030-01-02T00:00:00Z"}

        with tempfile.TemporaryDirectory() as tmp, patch.object(threading, "Thread") as thread, \
                patch.object(host, "_resolve_host_oauth_clients", return_value=[]), \
                patch.object(host, "read_account", side_effect=disable) as read:
            h.directory = Path(tmp)
            with h.lock:
                self.assertTrue(h._schedule_reauth_check_locked("one"))
            thread.call_args.kwargs["target"]()
            read.assert_called_once()
            h.recover_network.assert_called_once_with(h.directory / "one", 1)
            self.assertEqual(h.environments["one"]["auth_state"], "disabled")
            self.assertFalse(h._reauth_checking)

    def test_reauth_and_provision_cannot_reserve_the_same_account(self):
        h = self.prepare_reauth()
        with h.lock, patch.object(threading, "Thread"):
            h._provisioning.add("one")
            self.assertFalse(h._schedule_reauth_check_locked("one"))
            h._provisioning.clear()
            self.assertTrue(h._schedule_reauth_check_locked("one"))
            self.assertFalse(h._schedule_provision_locked("one", "fixture"))

    def test_retiring_session_blocks_destructive_operations_until_close_returns(self):
        h = self.host
        h.environments["one"].update(auth_method="oauth", slot=1)
        h._run_with_maintenance_lock = lambda fn: fn()
        h.recover_network = Mock()
        h.save = Mock()
        closing = threading.Event()
        finish = threading.Event()

        def close():
            closing.set()
            finish.wait(5)

        worker = Mock(_ever_ready=True, _last_health_at=0)
        worker.is_alive.return_value = False
        worker.close.side_effect = close
        h.native_sessions["one"] = worker
        with tempfile.TemporaryDirectory() as tmp:
            h.directory = Path(tmp)
            (h.directory / "one").mkdir()
            thread = threading.Thread(target=h.cleanup)
            thread.start()
            try:
                self.assertTrue(closing.wait(2))
                self.assertNotIn("one", h.native_sessions)
                for op in ("logout", "disable", "delete"):
                    with self.subTest(op=op):
                        with self.assertRaises(host.Failure) as error:
                            h.request(op, {"id": "one"})
                        self.assertEqual((error.exception.status, error.exception.code),
                                         (409, "gemini_operation_busy"))
                h.recover_network.assert_not_called()
                self.assertTrue((h.directory / "one").exists())
            finally:
                finish.set()
                thread.join(2)
            self.assertFalse(thread.is_alive())
            h.request("delete", {"id": "one"})
            h.recover_network.assert_called_once()
            self.assertNotIn("one", h.environments)

    def test_list_rechecks_only_missing_licenses_after_inflight_clear(self):
        h = self.host
        h.payload_mode = "crag_subscription"
        h.environments = {
            str(i): dict(h.environments["one"], id=str(i), auth_method="oauth", oauth_imported=True)
            for i in range(8)
        }
        h._license_status_fingerprint = lambda env: (env["id"],)
        h._expected_payload_key_id = Mock(return_value="fixture")
        h._crag_host_sync_pending = Mock(return_value=False)
        calls = {key: 0 for key in h.environments}
        barrier = threading.Barrier(8, action=h._invalidate_license_cache, timeout=3)

        def check(env, args):
            key = env["id"]
            calls[key] += 1
            if calls[key] == 1:
                barrier.wait()
            return {"valid": True, "payload_key_id": "fixture"}

        h.run_craggemini_license_cli = check
        with patch.object(host.os, "cpu_count", return_value=8):
            rows = h.request("list", {})["environments"]
        self.assertEqual(sum(row["crag_license"]["valid"] is True for row in rows), 8)
        self.assertEqual(list(calls.values()), [2] * 8)

        # A targeted clear during the next list must not re-probe seven healthy peers.
        def revoke(env, args):
            self.assertFalse(h.lock._is_owned())
            calls[env["id"]] += 1
            return {"valid": False, "status": "revoked", "payload_key_id": "fixture"}

        h.run_craggemini_license_cli = revoke
        h._prewarm_license_cache_unlocked = lambda envs: h._invalidate_license_cache("0")
        rows = h.request("list", {})["environments"]
        self.assertEqual(rows[0]["crag_license"]["status"], "revoked")
        self.assertEqual(list(calls.values()), [3] + [2] * 7)

        # A second clear cannot start an unbounded loop or grant a late success.
        def clear_again(env, args):
            h._invalidate_license_cache(env["id"])
            return {"valid": True, "payload_key_id": "fixture"}

        h.run_craggemini_license_cli = Mock(side_effect=clear_again)
        rows = h.request("list", {})["environments"]
        h.run_craggemini_license_cli.assert_called_once()
        self.assertEqual(rows[0]["crag_license"]["status"], "sync_pending")
        self.assertEqual(rows[0]["crag_license"]["code"], "gemini_subscription_sync_pending")
        self.assertIsNone(rows[0]["crag_license"].get("valid"))
        self.assertTrue(all(row["crag_license"]["valid"] for row in rows[1:]))

    def test_list_rechecks_revocation_while_reading_profile(self):
        h = self.host
        env = h.environments["one"]
        env.update(auth_method="oauth", profile="fixture")
        h.payload_mode = "crag_subscription"
        h._license_status_fingerprint = Mock(return_value=("old",))
        h._license_status_cache = {"one": (("old",), time.monotonic(), {"valid": True})}
        h.run_craggemini_license_cli = Mock(side_effect=AssertionError("unexpected CLI"))

        def revoke(snapshot):
            self.assertFalse(h.lock._is_owned())
            h._invalidate_license_cache("one")
            env["auth_state"] = "disabled"

        h._profile_credential_health = revoke
        row = h.request("list", {})["environments"][0]
        self.assertEqual(row["auth_state"], "disabled")
        self.assertFalse(row["crag_license"]["valid"])
        h.run_craggemini_license_cli.assert_not_called()

    def test_entitlement_removed_after_fingerprint_is_blocked_at_publication(self):
        h = self.host
        h.payload_mode = "crag_subscription"
        env = h.environments["one"]
        env.update(auth_method="oauth", oauth_imported=True)
        with tempfile.TemporaryDirectory() as tmp:
            h.crag_host_dir = Path(tmp)
            entitlement = h.crag_host_dir / "entitlement.code"
            entitlement.touch()
            fp = h._license_status_fingerprint(env)
            h._license_status_cache = {"one": (fp, time.monotonic(), {"valid": True})}
            h.run_craggemini_license_cli = Mock(side_effect=host.Failure(403, "license_required"))
            timed_lock = h._timed_lock

            def before_lock(stage):
                if stage == "list_publish" and entitlement.exists():
                    entitlement.unlink()
                return timed_lock(stage)

            h._timed_lock = before_lock
            row = h.request("list", {})["environments"][0]
            self.assertFalse(row["crag_license"]["valid"])
            h.run_craggemini_license_cli.assert_called_once()

    def test_late_license_check_cannot_repopulate_cleared_cache(self):
        h = self.host
        env = h.environments["one"]
        env["auth_method"] = "oauth"
        h._license_status_fingerprint = Mock(return_value=("unchanged",))
        h._crag_host_sync_pending = Mock(return_value=False)

        def revoked(*args):
            h._invalidate_license_cache("one")
            return {"valid": True, "payload_key_id": "fixture"}

        h.run_craggemini_license_cli = revoked
        h.license_status(env)
        self.assertIsNone(h._get_cached_license_status(env)[0])

    def test_provision_rechecks_binding_between_unlocked_probes(self):
        h = self.host
        h.egress = True
        env = h.environments["one"]
        env.update(auth_method="oauth", profile="fixture")
        h.refresh_account = Mock()
        locked = []

        def replace(*args, **kwargs):
            locked.append(h.lock._is_owned())
            env.update(auth_state="disabled")

        h.pull_models = Mock(side_effect=replace)
        h._provision_worker("one", "fixture", None, (env, h.business_inference_binding(env)))
        h.pull_models.assert_called_once()
        self.assertEqual(locked, [False])
        h.refresh_account.assert_not_called()
        self.assertFalse(h._account_refreshing)

    def test_slow_cleanup_does_not_block_control_socket(self):
        started = threading.Event()
        stopped = threading.Event()

        def slow_cleanup():
            started.set()
            time.sleep(24)

        self.host.cleanup = Mock(side_effect=slow_cleanup)
        with tempfile.TemporaryDirectory() as tmp:
            path = str(Path(tmp) / "control.sock")
            with host.ThreadingUnixStreamServer(path, host.ControlHandler) as server:
                server.host = self.host
                server.timeout = 0.25
                thread = threading.Thread(target=host.serve_control, args=(server, stopped))
                thread.start()
                try:
                    self.assertTrue(started.wait(2))
                    for op, limit in (("infer-admit", 2), ("list", 10)):
                        with self.subTest(op=op):
                            before = time.monotonic()
                            result = call(path, op, limit)
                            elapsed = time.monotonic() - before
                            print(f"{op} elapsed_ms={elapsed * 1000:.1f}")
                            self.assertLess(elapsed, limit)
                            if op == "list":
                                self.assertEqual(result["environments"][0]["id"], "one")
                            else:
                                self.assertTrue(result["allowed"])
                    time.sleep(0.5)
                    self.host.cleanup.assert_called_once()
                finally:
                    stopped.set()
                    thread.join(26)
                    self.assertFalse(thread.is_alive())


if __name__ == "__main__":
    unittest.main()
