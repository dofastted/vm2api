import fcntl
import os
from pathlib import Path
import unittest
from unittest.mock import patch

from cache_guard import LOCK, acquire, check, guard_sample, observe, paths, release, stop_if_contaminated


class CacheTests(unittest.TestCase):
    def test_unseen_home_fails_even_when_all_known_locks_are_held(self):
        row = dict(procs=[[99, "cargo", "S", 0, 120]], blocked=[])
        with patch("cache_guard.probe", return_value=(True, [])), patch(
                "cache_guard.observe", return_value={Path("/new") / LOCK}):
            guard_sample(row, {"locks": [{"path": "/default/" + LOCK}]})
        self.assertEqual(row["blocked"], ["unreserved_cargo_cache"])

    @unittest.skipUnless(os.environ.get("REPLAY_LOCK_FIXTURES"), "requires fresh isolated fixture path")
    def test_armed_guard_preserves_first_stop_and_does_not_signal_builds(self):
        root = Path(os.environ["REPLAY_LOCK_FIXTURES"] + "-stop")
        out = root / "joint/out"
        out.mkdir(parents=True)
        sample = {"armed": False, "blocked": ["cc1plus"]}
        stop_if_contaminated(sample, root)
        self.assertFalse((out / "halt-issuance").exists())
        sample["armed"] = True
        stop_if_contaminated(sample, root)
        self.assertIn("cc1plus", (out / "halt-issuance").read_text())
        stop_if_contaminated(dict(sample, blocked=["rustc"]), root)
        self.assertIn("cc1plus", (root / "unclean.json").read_text())
        self.assertIn("cc1plus", (out / "halt-issuance").read_text())

    def test_multiple_queues_and_wrong_owner(self):
        raw = """1: FLOCK ADVISORY WRITE 10 08:30:1 0 EOF
1: -> FLOCK ADVISORY READ 21 08:30:1 0 EOF
2: FLOCK ADVISORY WRITE 10 08:30:2 0 EOF
2: -> FLOCK ADVISORY READ 22 08:30:2 0 EOF
3: -> FLOCK ADVISORY READ 23 08:30:2 0 EOF"""
        keys = {"08:30:1", "08:30:2"}
        self.assertEqual(check(keys, 10, raw), (True, [21, 22]))
        self.assertFalse(check(keys, 11, raw)[0])
        self.assertFalse(check(keys, 10, raw.replace("WRITE 10 08:30:2", "WRITE 11 08:30:2"))[0])
        self.assertFalse(check(set(), 10, raw)[0])

    @unittest.skipUnless(os.environ.get("REPLAY_LOCK_FIXTURES"), "requires fresh isolated fixture path")
    def test_real_busy_cache_releases_first_and_rejects_symlink(self):
        root = Path(os.environ["REPLAY_LOCK_FIXTURES"])
        root.mkdir()
        first = root / ".cargo" / LOCK
        second = root / "build" / "trial" / ".git" / "verify-cargo" / LOCK
        for item in (first, second):
            item.parent.mkdir(parents=True)
            item.touch(exist_ok=False)
        with second.open("rb") as reader:
            fcntl.flock(reader, fcntl.LOCK_SH | fcntl.LOCK_NB)
            self.assertEqual(paths(set(), root), [first, second])
            if Path("/proc/self/fd").exists():
                self.assertIn(second, observe([{"pid": os.getpid()}]))
            with self.assertRaises(BlockingIOError):
                acquire([first, second])
            with first.open("rb") as free:
                fcntl.flock(free, fcntl.LOCK_EX | fcntl.LOCK_NB)
        held = acquire([first, second])
        try:
            self.assertEqual(len(held), 2)
            if Path("/proc/locks").exists():
                keys = {v[1] for v in held.values()}
                self.assertTrue(check(keys, os.getpid(), Path("/proc/locks").read_text())[0])
        finally:
            release(held)
        link = root / LOCK
        link.symlink_to(second)
        with self.assertRaises(ValueError):
            acquire([link])


if __name__ == "__main__":
    unittest.main()
