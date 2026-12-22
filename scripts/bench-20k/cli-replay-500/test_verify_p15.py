import unittest

from verify_p15 import in_slot


class SendTimeTests(unittest.TestCase):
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
