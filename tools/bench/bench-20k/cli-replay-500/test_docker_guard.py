import threading
import unittest
from docker_guard import CYCLE_BUDGET, FRESH_MS, PERIOD, Session, classify, instrument, sample

IDLE = {"Titles": ["PID", "COMMAND", "STAT"], "Processes": [["1", "postgres", "S"]]}
BUSY = {"Titles": ["PID", "COMMAND", "STAT"], "Processes": [["7", "rustc", "R"]]}


def fixtures(count):
    return [{"Id": "%08x" % i + "a" * 56, "Names": ["/p14pg%d" % i]} for i in range(count)]


class DockerGuardTest(unittest.TestCase):
    def test_slow_answer_inside_the_budget_is_used(self):
        # The old two second request timeout discarded this answer every cycle.
        given = []

        class Slow:
            def __init__(self, host):
                pass

            def read(self, path, timeout):
                given.append(timeout)
                if timeout < 3:
                    raise TimeoutError
                return [] if path == "json" else IDLE

            def close(self):
                pass

        self.assertLess((PERIOD + CYCLE_BUDGET) * 1000, FRESH_MS)
        row = sample(Session(connect=Slow).read, lambda s: False, 0)
        self.assertNotIn("error", row)
        self.assertGreater(given[0], 3)
        late = sample(Session(budget=0, connect=Slow).read, lambda s: False, 0)
        self.assertEqual((late["error"], late["stage"]), ("TimeoutError", "list"))
        self.assertEqual(classify(dict(late, t=10), 11), ["docker_unobserved"])

    def test_interrupted_first_scan_resumes_without_qualifying(self):
        containers = fixtures(182) + [{"Id": "f" * 64, "Names": ["/other"]}]
        calls = []
        lock = threading.Lock()
        healthy = False

        def read(path):
            if path == "json":
                return containers
            with lock:
                calls.append(path[:64])
                if not healthy and len(calls) > 100:
                    raise TimeoutError
            return IDLE

        seen = set()
        first = sample(read, lambda s: False, 0, seen)
        self.assertIn("f" * 64, calls[:4])
        self.assertEqual((first["error"], first["stage"], first["failed"]),
                         ("TimeoutError", "top", 83))
        self.assertEqual(classify(dict(first, t=10), 11), ["docker_unobserved"])
        done = set(seen)
        self.assertEqual(len(done), 99)
        healthy = True
        calls.clear()
        second = sample(read, lambda s: False, 0, seen)
        self.assertNotIn("error", second)
        due = {c["Id"] for c in containers[:-1] if int(c["Id"][:8], 16) % 30 == 0}
        expected = ({c["Id"] for c in containers[:-1]} - done) | due | {"f" * 64}
        self.assertEqual(set(calls), expected)
        calls.clear()
        sample(read, lambda s: False, 1, seen)
        self.assertLess(len(calls), 10)
        self.assertIn("f" * 64, calls)

    def test_partial_scan_keeps_compiler_evidence_and_stays_unobserved(self):
        containers = [{"Id": x * 64, "Names": ["/" + x]} for x in "bc"]

        def read(path):
            if path == "json":
                return containers
            if path.startswith("b"):
                raise TimeoutError
            return BUSY

        row = sample(read, lambda s: s == "rustc", 5)
        self.assertEqual(classify(dict(row, t=10), 11), ["docker:rustc", "docker_unobserved"])

    def test_missing_top_needs_one_fresh_enumeration(self):
        containers = [{"Id": x * 64, "Names": ["/" + x]} for x in "bcd"]
        for remaining, clean in (([], True), (containers[:1], False)):
            lists = [containers, remaining]
            row = sample(lambda path: lists.pop(0) if path == "json" else None,
                         lambda s: False, 1)
            self.assertEqual(lists, [])
            self.assertEqual("error" not in row, clean)

    def test_independent_container_and_cargo_are_separate(self):
        def read(path):
            if path == "json":
                return [{"Id": "b" * 64, "Names": ["/other"]}]
            return {"Titles": ["PID", "COMMAND", "STAT"],
                    "Processes": [["1", "cargo", "S"], ["2", "rustc", "R"],
                                  ["3", "link", "Z"], ["4", "compile", "S"]]}

        for turn in (0, 1, 29):
            row = sample(read, lambda s: s in {"rustc", "link", "compile"}, turn)
            self.assertEqual(row["cargo"], 1)
            self.assertEqual(classify(dict(row, t=10), 11), ["docker:compile", "docker:rustc"])

    def test_missing_samples_do_not_qualify(self):
        for row in [None, dict(t=1, jobs=[]), dict(t=7000, jobs=[], error="bad")]:
            self.assertEqual(classify(row, 7000), ["docker_unobserved"])
        self.assertEqual(classify(dict(t=7000, jobs=[], cargo=5), 7000), [])

    def test_monitor_checks_before_stop(self):
        source = b"def account(s,last):\n    s['blocked']=classify(s,s['owned'],last)\n    stop_if_contaminated(s)\n"
        patched = instrument("window.py", source)
        compile(patched, "window.py", "exec")
        self.assertLess(patched.index(b"docker.reasons"), patched.index(b"stop_if_contaminated"))
        for target in ("window.py", "reserve_window.py"):
            with self.assertRaises(ValueError):
                instrument(target, b"unknown")

    def test_reservation_waits_without_locks(self):
        source = b"def start():\n    last_panel = None\n    while True:\n        if busy or mem < 12950:\n            return\n"
        patched = instrument("reserve_window.py", source)
        compile(patched, "reserve_window.py", "exec")
        self.assertLess(patched.index(b"docker.reasons"), patched.index(b"mem < 12950"))
