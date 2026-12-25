"""The isolation verdict must never depend on request success alone."""
import json
import unittest
from pathlib import Path
from unittest.mock import Mock, patch
from verify_reservation import check_reservation
from reserve_window import build_activity, occupied_leases, start


class SingleAttemptTest(unittest.TestCase):
    def attempt(self, memory, *, busy=False, rc=75, acquired=False):
        park = Mock()
        park.probe.return_value = ([], [])
        park.pool.iterdir.return_value = [Path("active")] if busy else []
        with (
            patch.dict("sys.modules", park=park),
            patch("reserve_window.os.sched_getaffinity", create=True, return_value=range(12)),
            patch("reserve_window.subprocess.Popen") as proc,
            patch.object(Path, "exists", lambda p: p.name == "reserve.begin" and proc.called and acquired),
            patch.object(Path, "is_file", return_value=True),
            patch.object(Path, "glob", return_value=[]),
            patch.object(Path, "read_text", return_value=f"MemAvailable: {memory * 1024} kB"),
            patch.object(Path, "write_text"),
            patch("reserve_window.time.sleep", side_effect=AssertionError("unexpected retry")),
            patch("reserve_window.log"),
        ):
            proc.return_value.poll.return_value = rc
            proc.return_value.wait.return_value = rc
            result = start(paired=True, no_wait=True)
            park.probe.assert_called_once()
            return result, proc.call_count

    def test_no_reservation_when_busy_or_low_on_memory(self):
        self.assertEqual(self.attempt(12949), (73, 0))
        self.assertEqual(self.attempt(12950, busy=True), (73, 0))

    def test_one_attempt_preserves_controller_result(self):
        self.assertEqual(self.attempt(12950), (73, 1))
        self.assertEqual(self.attempt(12950, acquired=True, rc=0), (0, 1))
        self.assertEqual(self.attempt(12950, acquired=True, rc=74), (74, 1))
        self.assertEqual(self.attempt(12950, rc=2), (77, 1))


class ActivityTest(unittest.TestCase):
    def test_only_unlocked_absent_owner_is_discounted(self):
        pool = Mock()
        pool.iterdir.return_value = [Path("812-demo-0")]
        import os
        def metadata(p):
            if p == Path("/proc/812"):
                raise FileNotFoundError()
            return Mock(st_uid=os.getuid())
        with (
            patch.object(Path, "is_symlink", return_value=False),
            patch.object(Path, "stat", metadata),
            patch("reserve_window.cache.identity", return_value="08:30:111"),
            patch.object(Path, "read_text", return_value="") as locks,
            patch("reserve_window.log"),
        ):
            self.assertEqual(occupied_leases(pool), 0)
            locks.return_value = "1: FLOCK ADVISORY WRITE 999 08:30:111 0 EOF"
            self.assertEqual(occupied_leases(pool), 1)
            locks.return_value = ""
            pool.iterdir.return_value = [Path("814-demo-0")]
            self.assertEqual(occupied_leases(pool), 1)
            locks.side_effect = PermissionError()
            self.assertEqual(occupied_leases(pool), 1)

    def test_cargo_with_test_child_is_not_compiler_activity(self):
        cargo = [dict(pid=11, wait="do_wait", children=[("gateway_bin", "S")])]
        _, record = build_activity(cargo, [], {})
        self.assertEqual(record["compiler_ticks"], 0)
        self.assertEqual(record["cargo_wait"][0]["children"], ["gateway_bin"])

    def test_ticks_require_the_same_process(self):
        fields = ["S"] + ["0"] * 19
        fields[11], fields[12], fields[19] = "13", "2", "83"
        with patch.object(Path, "read_text", return_value="19 (rustc) " + " ".join(fields)):
            _, record = build_activity([], [(19, "rustc")], {(19, 83, "rustc"): 10})
            self.assertEqual(record["compiler_ticks"], 5)
            _, record = build_activity([], [(19, "rustc")], {(19, 82, "rustc"): 10})
            self.assertEqual(record["compiler_ticks"], 0)
        with patch.object(Path, "read_text", side_effect=FileNotFoundError):
            _, record = build_activity([], [(19, "rustc")], {})
            self.assertEqual(record["unsampled"], 1)


class ReservationTest(unittest.TestCase):
    def setUp(self):
        self.meta = {"locks": [{"key": "1"}, {"key": "2"}], "t": 100, "pid": 21}
        self.events = [
            dict(event="acquired", owner=11, cache=21, keys=["1", "2"], elapsed=0.1, t=101),
            dict(event="cache_released", elapsed=4.8, t=4900),
            dict(event="released", elapsed=5.1, t=5200, rc=0)]
        self.guards = [dict(t=200, cache_count=2, cache_waiters=[22]),
                       dict(t=4800, cache_count=2, cache_waiters=[])]
        self.coverage = {"complete": True}

    def audit(self):
        def read(path):
            return json.dumps({"lease-owner": 11, "cache-lock.json": self.meta,
                               "reserve.begin": 100, "reserve.done": 4890,
                               "sample-coverage.json": self.coverage}[path.name])

        def rows(path):
            return {"guard.jsonl": self.guards, "dual.jsonl": self.events,
                    "joint.jsonl": [{"t0": 200}, {"t": 4400}],
                    "host.jsonl": [{"t": 200}, {"t": 4500}]}[path.name]

        first = dict(eligible=True, started=True, reservation=dict(
            samples=10, max_gap_ms=500, lease_errors=0, cache_errors=0))
        with patch("verify_reservation.audit", return_value=first), patch(
                "verify_reservation.records", side_effect=rows), patch.object(
                Path, "is_file", return_value=True), patch.object(Path, "read_text", read):
            return check_reservation(Path("fixture"))

    def test_all_caches_and_deadline(self):
        self.assertTrue(self.audit()["eligible"])
        self.guards[1]["cache_count"] = 1
        self.assertFalse(self.audit()["eligible"])
        self.guards[1]["cache_count"] = 2
        self.events[-1]["elapsed"] = 1500.01
        self.assertFalse(self.audit()["eligible"])

    def test_missing_telemetry_and_changed_cache(self):
        self.coverage["complete"] = False
        self.assertFalse(self.audit()["eligible"])
        self.meta["locks"][1]["key"] = "3"
        with self.assertRaises(ValueError):
            self.audit()


if __name__ == "__main__":
    unittest.main()
