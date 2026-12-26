import unittest

import replay_io as io


class ReplayIO(unittest.TestCase):
    def test_grant_requires_live_limit(self):
        limits = {}
        first = [b'HSET', b'ep', b'limit', b'5', b'a', b'1']
        compact = [b'HSET', b'ep', b'b', b'1']
        with self.assertRaises(ValueError):
            io.grant(compact, limits)
        self.assertEqual(io.grant(first, limits), ('a', 5))
        self.assertEqual(io.grant(compact, limits), ('b', 5))
        first[3] = b'6'
        with self.assertRaises(ValueError):
            io.grant(first, limits)
        limits.pop(b'ep')
        with self.assertRaises(ValueError):
            io.grant(compact, limits)

    def test_missing_and_reset_are_not_zero(self):
        a = dict(t=0, ticks=100, iowait=4, wal_timing=[3, 4, 5, 1],
                 pg_wait_io_wal=[0, 0, 0, 100, 20], latency={'aof-write': [2, 7, 7]})
        b = dict(a, t=1, ticks=200, iowait=6, wal_timing=[1, 5, 7, 1])
        row = io.interval(a, b)
        self.assertEqual(row['iowait_pct'], 2)
        self.assertIsNone(row['writes'])
        self.assertEqual(row['sync_us'], 2)
        self.assertEqual(row['observed_ms'], {})
        self.assertNotIn('sync_us', io.interval({'t': 0}, b))
        self.assertIsNone(row['rewrites'])

    def test_read_only_sample(self):
        def run(*args):
            if args[-1] == 'latest':
                return '[["aof-write", 55, 9, 12]]'
            self.assertEqual(args[-3:], ('info', 'memory', 'persistence'))
            return ('used_memory:2048\naof_enabled:1\naof_rewrites:0\naof_rewrite_in_progress:0\n'
                    'aof_pending_bio_fsync:0\naof_current_size:500\naof_delayed_fsync:0')
        row = dict(t=55)
        io.redis_sample(row, run, 'p14stateb7840')
        self.assertEqual(io.interval({'t': 0}, row)['observed_ms'], {'aof-write': 9})
        self.assertEqual(row['redis_kib'], 2)
        with self.assertRaises(ValueError):
            io.redis_sample(row, run, 'external')
