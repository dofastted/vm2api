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
from unittest.mock import Mock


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
