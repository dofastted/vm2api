import unittest
from unittest.mock import patch

from verify_window import audit, check_interval, gate_streak


def sample(t, *names):
    return dict(t=t, leases=["lease"], owned="lease", cache_held=True,
                procs=[[i, name, "S", 0, 32] for i, name in enumerate(names)])


def gate(i):
    return dict(t=i * 5000, mem=12950, cpu=35, wait=3, cpu_psi=5, io_psi=3,
                disk_gib=7, builds=[], streak=i)


class IsolationTests(unittest.TestCase):
    def test_drain_and_unconfirmed_activity_invalidate_the_pair(self):
        class Capture:
            def __init__(self, key=""):
                self.key = key

            def __truediv__(self, key):
                return Capture(key)

            def read_text(self):
                return fields[self.key]

            def is_file(self):
                return self.key in records or self.key == "client-ended"

        fields = {"reserve.begin": "0", "reserve.done": "100000", "lease-owner": "1",
                  "start.locks": "mbx 1 FLOCK WRITE /leases/1-A", "controller.exit": "0",
                  "reserve.exit": "0"}
        rows = [dict(sample(t), leases=["1-A"], owned="1-A") for t in range(0, 100001, 500)]
        probes = [dict(t=t, lease="1-A", other=[], unconfirmed=[]) for t in range(0, 100001, 5000)]
        records = {"guard.jsonl": rows, "lease-details.jsonl": probes,
                   "prestart.log": [gate(i) for i in range(1, 19)],
                   "joint.jsonl": [dict(ev="start", t0=91000), dict(ev="send", t=91000),
                                   dict(ev="done", t=99000)]}
        with patch("verify_window.records", side_effect=lambda p: records[p.key]):
            self.assertTrue(audit(Capture(), "prestart.log")["eligible"])
            rows[194]["procs"] = sample(97000, "rustc")["procs"]
            self.assertFalse(audit(Capture(), "prestart.log")["eligible"])
            rows[194]["procs"] = []
            probes[19]["unconfirmed"] = ["cargo_unconfirmed:2"]
            self.assertFalse(audit(Capture(), "prestart.log")["eligible"])

    def test_direct_compiler_even_if_lease_is_valid(self):
        rows = [sample(0), sample(500, "cargo", "rustc"), sample(1000)]
        result = check_interval(rows, "lease", 0, 1000)
        self.assertEqual(result["compiler_samples"], 1)
        self.assertFalse(result["clean"])

    def test_wrapper_only_is_not_cpu_evidence(self):
        rows = [sample(0), sample(500, "cargo", "mbx-rustc"), sample(1000)]
        result = check_interval(rows, "lease", 0, 1000)
        self.assertEqual(result["compiler_samples"], 0)
        self.assertEqual(result["cargo_samples"], 1)

    def test_explicit_cache_proof_and_auxiliary_guard_required(self):
        for row in (dict(sample(500), cache_held=False), dict(sample(500), blocked=["new_home"]),
                    sample(500, "cc1plus"), sample(500, "clang-18")):
            self.assertFalse(check_interval([sample(0), row], "lease", 0, 500)["clean"])
        row = sample(500)
        del row["cache_held"]
        self.assertFalse(check_interval([sample(0), row], "lease", 0, 500)["clean"])

    def test_lock_and_coverage(self):
        self.assertTrue(check_interval([sample(0), sample(500)], "lease", 0, 500)["clean"])
        for rows in ([], [sample(0)], [sample(1000), sample(0)],
                     [sample(0), sample(2500)],
                     [sample(0), dict(sample(1000), owned=None), sample(2000)],
                     [sample(0), dict(sample(1000), leases=["lease", "other"]), sample(2000)]):
            self.assertFalse(check_interval(rows, "lease", 0, 2500)["clean"])

    def test_prestart_limits_are_inclusive_and_require_consecutive_samples(self):
        rows = [gate(i) for i in range(1, 19)]
        self.assertEqual(gate_streak(rows), 18)
        for change in (dict(mem=12949), dict(cpu=35.01), dict(wait=3.01),
                       dict(cpu_psi=5.01), dict(io_psi=3.01), dict(disk_gib=6.99),
                       dict(builds=["cargo_unconfirmed:1"])):
            self.assertEqual(gate_streak(rows[:-1] + [dict(rows[-1], **change)]), 0)


if __name__ == "__main__":
    unittest.main()
