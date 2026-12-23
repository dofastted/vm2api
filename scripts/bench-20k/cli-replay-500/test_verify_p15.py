import unittest

from verify_p15 import in_slot, window_counts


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
