import unittest
import hashlib
from tempfile import TemporaryDirectory
from reservation_watch import private_locks, instrument, rustc_version_probe, go_window, guard_go, active_panel_tests
from admission_report import slot_audit
from stage_replay import snapshot_before_check
from pathlib import Path
from unittest.mock import mock_open, patch

from verify import capture
from replay_stages import ingress_breakdown
from verify_p15 import dispatch_deadline, in_slot, window_counts, rate_block


class ReceiptTests(unittest.TestCase):
    def test_router_time_includes_credentials_and_peer_has_no_checkout(self):
        ids = ["writer", "peer"]
        http = {i: dict(route_to_http_us="4000", credentials_us="3000") for i in ids}
        total = dict.fromkeys(ids, 10000)
        checkout = {"writer": dict(wait_us="2000", runnable_us="500", poll_us="10")}
        times = ingress_breakdown(ids, http, total, checkout)
        self.assertEqual(times["router_to_http"][0], 4)
        self.assertEqual(times["after_http_to_handoff"][0], 6)
        self.assertEqual(times["pg_checkout_wait"][0], 2)
        self.assertEqual(times["pg_checkout_runnable"][0], 0.5)
        http["peer"]["route_to_http_us"] = "10001"
        with self.assertRaises(ValueError):
            ingress_breakdown(ids, http, total, checkout)
        del http["peer"]["route_to_http_us"]
        with self.assertRaises(ValueError):
            ingress_breakdown(ids, http, total, checkout)
        del http["writer"]["route_to_http_us"]
        self.assertEqual(ingress_breakdown(ids, http, total, {}), {})

    def test_handoff_is_distinct_from_receipt_and_right_edge_is_excluded(self):
        row = dict(id="a", sent=1, entered=1, pg_start=2, pg_end=3, matched=4, handoff=5, upstream=6)
        result = dispatch_deadline([row, dict(row, upstream=7),
                                    dict(row, handoff=7, upstream=8)], 1, 7)
        self.assertEqual(result["pending_by_next_event"], {"handoff": 1, "upstream": 1})
        self.assertEqual(result["upstream_backlog_at_end"], 2)
        self.assertEqual(result["last_upstream_relative_to_end_ms"], 1)

    def test_full_rate_uses_fixed_boundaries_and_conserves_carry(self):
        rows = [dict(sent=i, handoff=i+2, upstream=i+3) for i in range(40)]
        ramp, *minutes = window_counts(rows, 0, 40, 10)
        for minute in minutes:
            minute.update(final_ok=10, final_settled=10)
        block = rate_block(minutes, ramp, 10)
        self.assertTrue(block["every_window_at_rate"])
        self.assertFalse(block["every_cohort_in_window"])
        self.assertEqual(block["end_pending"], {"handoff": 2, "upstream": 3})
        minutes[1]["upstream"] -= 1
        with self.assertRaises(ValueError):
            rate_block(minutes, ramp, 10)

    def test_budget_uses_actual_send_and_minimum_over_the_entire_cohort(self):
        row = dict(id="late", sent=19, entered=19, pg_start=20, pg_end=21,
                   matched=22, handoff=23, upstream=24)
        fast = dict(id="fast", sent=10, entered=10, pg_start=11, pg_end=11,
                    matched=11, handoff=11, upstream=12)
        result = dispatch_deadline([row, dict(row, id="edge", sent=18), fast], 10, 20)
        self.assertEqual(result["min_send_to_receipt_ms"], 2)
        edge, late = result["late_receipts"]
        self.assertFalse(edge["below_batch_min"])
        self.assertTrue(late["below_batch_min"])
        self.assertEqual(late["next_event"], "pg_start")
        self.assertEqual(late["handoff_vs_end_ms"], 3)
        self.assertEqual(late["upstream_vs_end_ms"], 4)

    def test_incomplete_receipt_cannot_pass(self):
        for stamp in ["", "NaN", 0, 8]:
            row = dict(id="a", sent=10, entered=10, pg_start=11, pg_end=12, matched=13, handoff=14, upstream=stamp)
            with self.subTest(stamp=stamp), self.assertRaises(ValueError):
                dispatch_deadline([row], 10, 20)


class CaptureTests(unittest.TestCase):
    def test_only_verified_orphan_waiters_are_discounted_without_deletion(self):
        import os
        from reservation_watch import pending_waiters, guard_waiters
        with TemporaryDirectory() as root:
            proc = Path(root)
            tickets = proc / "waiters"
            tickets.mkdir()
            p = tickets / "123-abc-0"
            p.write_text('{"pid":123}')
            locks = proc / "locks"
            locks.touch()
            self.assertEqual(pending_waiters(tickets, proc), 1)
            os.utime(p, (1, 1))
            self.assertEqual(pending_waiters(tickets, proc), 0)
            info = p.stat()
            locks.write_text(f"FLOCK {os.major(info.st_dev):02x}:{os.minor(info.st_dev):02x}:{info.st_ino} 0 EOF")
            self.assertEqual(pending_waiters(tickets, proc), 1)
            locks.write_text("")
            (proc / "123").mkdir()
            self.assertEqual(pending_waiters(tickets, proc), 1)
            self.assertEqual(p.read_text(), '{"pid":123}')
            bad = tickets / "456-abc-0"
            bad.write_text('{"pid":123}')
            os.utime(bad, (1, 1))
            self.assertEqual(pending_waiters(tickets, proc), 2)
            with self.assertRaises(ValueError):
                guard_waiters(b"unknown")

    def test_direct_panel_tests_are_busy_before_acquiring_locks(self):
        with TemporaryDirectory() as root:
            for pid, name, state in [(1, "vm2_panel-xxx", "S"), (2, "vm2_panel-zzz", "Z"),
                                     (3, "mbx", "S")]:
                p = Path(root) / str(pid)
                p.mkdir()
                (p / "stat").write_text(f"{pid} ({name}) {state} 0")
            self.assertEqual(active_panel_tests(Path(root)), [1])

    def test_go_build_and_replay_exclude_each_other(self):
        import fcntl
        with TemporaryDirectory() as root:
            path = Path(root).resolve() / "coord.lock"
            with path.open("xb") as build:
                fcntl.flock(build, fcntl.LOCK_SH)
                with go_window(path) as held:
                    self.assertIsNone(held)
            with path.open("rb") as other:
                with go_window(path) as held:
                    self.assertEqual(held, path.stat().st_ino)
                    with self.assertRaises(BlockingIOError):
                        fcntl.flock(other, fcntl.LOCK_SH | fcntl.LOCK_NB)
                fcntl.flock(other, fcntl.LOCK_SH | fcntl.LOCK_NB)
            with self.assertRaises(ValueError):
                guard_go(b"unknown")
            driver = (b"    while time.monotonic() < until:\n"
                      b"        busy = bool(cargo or work or leases or waiters)\n"
                      b"        return launch(stamp, owner, held)\n")
            guarded = guard_go(driver)
            self.assertIn(b"panels = active_panel_tests()", guarded)
            self.assertIn(b"with go_window()", guarded)

    def test_version_probe_requires_exact_executable_and_arguments(self):
        with TemporaryDirectory() as root:
            home = Path(root).resolve()
            rustc = home / ".rustup/toolchains/local/bin/rustc"
            rustc.parent.mkdir(parents=True)
            rustc.touch()
            (home / "exe").symlink_to(rustc)
            argv = home / "cmdline"
            argv.write_bytes(b"rustc\0-vV\0")
            self.assertTrue(rustc_version_probe(home, home))
            for data in (b"rustc\0-vV\0x.rs\0", b"rustc\0x.rs\0", b"", b"other\0-vV\0"):
                argv.write_bytes(data)
                self.assertFalse(rustc_version_probe(home, home))
            argv.write_bytes(b"rustc\0-vV\0")
            self.assertFalse(rustc_version_probe(home, home / "other"))
            self.assertFalse(rustc_version_probe(home / "gone", home))

    def test_cache_discovery_excludes_symlinks_and_unrelated_tasks(self):
        with TemporaryDirectory() as root:
            # macOS TMPDIR can itself be reached via the /var symlink.
            home = Path(root).resolve()
            lock = home / "build/vm2api-lab-cargo/.package-cache-mutate"
            lock.parent.mkdir(parents=True)
            lock.touch()
            (home / "vm2-alias").symlink_to(lock.parent, target_is_directory=True)
            (home / "other").mkdir()
            (home / "other/.package-cache-mutate").touch()
            (home / "build/img-json-cargo-link.tmp").symlink_to(lock.parent, target_is_directory=True)
            (home / "build/unrelated-cargo-x.tmp").mkdir()
            (home / "build/unrelated-cargo-x.tmp/.package-cache-mutate").touch()
            self.assertEqual(list(private_locks(home, home)), [lock])
            for directory in ("ops-listen.abc", "build/test/.git/verify-cargo", "build/gwpg-x-cache",
                              "build/img-json-cargo-6d5f.example",
                              "crag-6044-release.example/cargo", "crag-6044-release.example/lint-cache"):
                extra = home / directory / ".package-cache-mutate"
                extra.parent.mkdir(parents=True)
                extra.touch()
                self.assertIn(extra, set(private_locks(home, home)))
            with self.assertRaises(ValueError):
                instrument("reserve_window.py", b"unrecognized")

    def test_final_snapshot_precedes_verification(self):
        verify = b"python3 -B scripts/verify_burst.py joint >joint/out/short-verify.json || rc=$?"
        self.assertNotIn(verify, snapshot_before_check("scripts/once.sh", verify))
        script = snapshot_before_check("controller.sh", b"snapshot >joint/out/admission-final.txt\nexit 0")
        self.assertLess(script.index(b"admission-final.txt"), script.index(verify))

    def test_exact_lease_binding_checks_renewal_and_return_order(self):
        digest = hashlib.sha256(b"permit").hexdigest()
        key, user = b"xconc:slot:key:lab1", b"xconc:slot:user:lab1"
        board = b"x:{execution}:v1:api_endpoint:test"
        records = [[b"ZADD", k, b"1", b"permit"] for k in (key, user)]
        records += [[b"HSET", board, b"owner", b"1"]]
        records += [[b"ZADD", k, b"XX", b"101", b"permit"] for k in (key, user)]
        records += [[b"HDEL", board, b"owner"]]
        records += [[b"ZREM", k, b"permit"] for k in (key, user)]
        with patch("admission_report.commands", return_value=records):
            result = slot_audit(None, b"x", {digest: ("owner", True)})
            self.assertEqual(result["long_renewed_in_seat"], 1)
            self.assertEqual(result["long_returned_before_free"], 0)
            with self.assertRaises(ValueError):
                slot_audit(None, b"x", {"wrong": ("owner", True)})
            records[5], records[7] = records[7], records[5]
            reordered = slot_audit(None, b"x", {digest: ("owner", True)})
            self.assertEqual(reordered["returned_before_board_free"], 1)
            records[5], records[7] = records[7], records[5]
            del records[3:5]
            with self.assertRaises(ValueError):
                slot_audit(None, b"x", {digest: ("owner", True)})

    def test_appledouble_sidecar_is_not_another_run(self):
        files = [Path("._scaleup-totals.csv"), Path("scaleup-totals.csv")]
        with patch.object(Path, "glob", return_value=files), \
                patch.object(Path, "open", mock_open(read_data='{"t0": 1}\n')):
            self.assertEqual(capture(Path("reference"))[1], "scaleup")

    def test_ambiguous_real_captures_still_fail(self):
        files = [Path("a-totals.csv"), Path("b-totals.csv")]
        with patch.object(Path, "glob", return_value=files), self.assertRaises(ValueError):
            capture(Path("reference"))


class SendTimeTests(unittest.TestCase):
    def test_monotonic_and_wall_deadlines_are_independent(self):
        send = dict(t=12001, due=12000, late=1, mono=82, monoDue=81)
        self.assertTrue(in_slot(send, 0, False, True, 60000))
        for change in [dict(mono=80), dict(t=11999, late=-1), dict(late=0), dict(mono=float("nan"))]:
            self.assertFalse(in_slot({**send, **change}, 0, False, True, 60000))

    def test_full_minute_plan_has_offset_and_does_not_credit_carry_in(self):
        rows = [dict(sent=71988, handoff=71999, upstream=72000),
                dict(sent=72000, handoff=72010, upstream=72011)]
        first, second = window_counts(rows, 12000, 132000, 60000)
        self.assertEqual((first["sent"], first["upstream_pending"]), (1, 1))
        self.assertEqual((second["upstream"], second["upstream_same"]), (2, 1))
        self.assertFalse(in_slot({"due": 71988, "t": 72000}, 0, False, True, 60000))
        self.assertTrue(in_slot({"due": 18000, "t": 20000}, 0, False, True, 60000))


    def test_window_carry_in_never_cures_late_receipts(self):
        a, b = window_counts([dict(sent=17988, handoff=17999, upstream=18000),
                              dict(sent=18000, handoff=18003, upstream=18010)], 12000, 24000)
        self.assertEqual((a["handoff"], a["upstream_pending"]), (1, 1))
        self.assertEqual((b["upstream"], b["upstream_same"]), (2, 1))
        self.assertFalse(in_slot({"due": 17988, "t": 18000}, 0, False, True))
        self.assertTrue(in_slot({"due": 18000, "t": 18000}, 0, False, True))

    def test_clock_early_and_minute_boundary(self):
        start = 1001
        for due, actual, expected in [(60000, 59999, False), (60000, 60000, True),
                                      (59880, 59999, True), (59880, 60000, False)]:
            with self.subTest(due=due, actual=actual):
                self.assertEqual(in_slot({"due": start+due, "t": start+actual}, start, False),
                                 expected)

    def test_ramp_never_counts_towards_burst(self):
        self.assertFalse(in_slot({"due": 11880, "t": 12000}, 0, True))
        self.assertTrue(in_slot({"due": 12000, "t": 12000}, 0, True))
        self.assertFalse(in_slot({"due": 17988, "t": 18000}, 0, True))
