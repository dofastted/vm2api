import unittest
from resource_samples import coverage, metric, replay_mib, window


def sample(t=0):
    return dict(t=t, ticks=100+t, busy=10, iowait=2, pswpout=0, mem_mib=7000, procs={},
                cpu_psi=0, io_psi=0, board={"total": 3}, pg=[7, 1, 2, 3, 15],
                redis_kib=50, node_kib=[200], replay_kib=[2048, 0])


class ResourceTests(unittest.TestCase):
    def test_missing_after_board_does_not_erase_memory_or_ledger(self):
        partial = dict(sample(5), mem_mib=3004, sampling_error="timeout")
        del partial["pg"], partial["redis_kib"]
        rows = [sample(), partial]
        result = window(rows, [], 0, 10)
        self.assertEqual(result["avail_min_mib"], 3004)
        self.assertEqual(result["pg_holds_sample_peak"], 7)
        self.assertEqual(result["peak_redis_kib"], 50)
        self.assertIsNone(result["pg_applications_near_end"])
        self.assertFalse(result["resource_complete"])
        self.assertEqual(coverage(rows)["missing"]["pg.4"], 1)

    def test_missing_is_not_zero(self):
        self.assertTrue(coverage([sample()])["complete"])
        self.assertEqual(replay_mib([sample()], 1), 0)
        for rows in ([], [dict(sample(), replay_kib=[])], [dict(sample(), replay_kib=None)]):
            self.assertIsNone(replay_mib(rows))
            self.assertFalse(coverage(rows)["complete"])
        self.assertIsNone(metric({"pg": [0]}, "pg", 2))
        self.assertIsNone(metric({"pg": [False]}, "pg", 0))

    def test_clock_bounds_and_partial_gateway_rss(self):
        result = window([sample(), dict(sample(10), redis_kib=100)], [{"unix_ms": "2"}], 0, 10)
        self.assertEqual(result["peak_redis_kib"], 50)
        self.assertEqual(result["cpu_pct"], 0)
        self.assertIsNone(result["gateways_rss_max_mib"])
        empty = window([], [], 0, 10)
        self.assertIsNone(empty["cpu_pct"])
        self.assertIsNone(empty["peak_redis_kib"])
        self.assertFalse(empty["resource_complete"])


if __name__ == "__main__":
    unittest.main()
