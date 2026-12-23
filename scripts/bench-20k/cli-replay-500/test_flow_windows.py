import unittest

from flow_windows import optional_phase


class OptionalPhaseTests(unittest.TestCase):
    def test_missing_protocol_does_not_become_zero_or_bias_aggregate(self):
        self.assertEqual(optional_phase(["1", "", None]),
                         (None, None, {"valid": 1, "missing": 2, "invalid": 0}))

    def test_old_gate_precedes_review(self):
        self.assertEqual(optional_phase(["-21", "nan", "inf", ""]),
                         (None, None, {"valid": 0, "missing": 1, "invalid": 3}))

    def test_complete_observations_preserve_zero_and_sum(self):
        self.assertEqual(optional_phase(["0", "2.5"]),
                         ([0.0, 2.5, 2.5, 2.5], 2.5, {"valid": 2, "missing": 0, "invalid": 0}))

    def test_malformed_input_stays_an_error(self):
        with self.assertRaises(ValueError):
            optional_phase(["oops"])


if __name__ == "__main__":
    unittest.main()
