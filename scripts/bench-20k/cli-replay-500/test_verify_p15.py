import unittest
from pathlib import Path
from unittest.mock import mock_open, patch

from verify import capture
from verify_p15 import dispatch_deadline, in_slot, window_counts


class ReceiptTests(unittest.TestCase):
    def test_handoff_is_distinct_from_receipt_and_right_edge_is_excluded(self):
        row = dict(id="a", sent=1, entered=1, pg_start=2, pg_end=3, matched=4, handoff=5, upstream=6)
        result = dispatch_deadline([row, dict(row, upstream=7),
                                    dict(row, handoff=7, upstream=8)], 1, 7)
        self.assertEqual(result["pending_by_next_event"], {"handoff": 1, "upstream": 1})
        self.assertEqual(result["upstream_backlog_at_end"], 2)
        self.assertEqual(result["last_upstream_relative_to_end_ms"], 1)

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
