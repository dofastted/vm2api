import unittest

from gate import check_state, client_checks, compare, decode


class GateTests(unittest.TestCase):
    def test_equal_totals_do_not_hide_misattributed_operations(self):
        expected = {"one": {"amount": 12, "calls": 1}, "two": {"amount": 18, "calls": 1}}
        observed = {"one": {"amount": 30, "calls": 2}, "two": {"amount": 0, "calls": 0}}
        self.assertEqual(len(compare(expected, observed)), 4)

    def test_missing_observation_is_not_zero(self):
        self.assertTrue(compare({"locks": 0}, {}))

    def test_sse_requires_terminal_frame(self):
        with self.assertRaises(ValueError):
            decode("openai", True, 'data: {"type":"response.output_text.delta","delta":"ok"}\n\n')

    def test_out_of_order_and_missing_text_are_rejected_even_with_stop(self):
        first = 'data: {"candidates":[{"content":{"parts":[{"text":"第一块🌱"}]}}]}\n\n'
        second = first.replace("第一块🌱", "第二块🍎")
        last = 'data: {"candidates":[{"content":{"parts":[{"text":"第三块🌙"}]},"finishReason":"STOP"}]}\n\n'
        for raw in (second + first + last, first + last, first + first + second + last):
            result = {"response": {"status": 200, "media": "text/event-stream", "raw": raw}, "calls": []}
            _, errors = client_checks("gemini-sse", result)
            self.assertTrue(any("client.text" in error for error in errors))

    def test_drain_rejects_each_residual_and_epoch_drift(self):
        state = {
            "epochs": {"board": "one"},
            "holds": [],
            "releases": 0,
            "reservations": 0,
            "6379": {},
            "6380": {"board:epoch": ["string", "one"]},
        }
        self.assertEqual(check_state(state), [])
        for key, value in [
            ("holds", ["stale"]),
            ("releases", 1),
            ("reservations", 1),
            ("epochs", {"board": "two"}),
            ("6379", {"loop:live:inflight": ["zset", 1]}),
        ]:
            self.assertTrue(check_state({**state, key: value}), key)
        for key in ("queue:n:slot", "owners", "loop:conc:slot", "loop:live:sess:owners"):
            self.assertTrue(check_state({**state, "6380": {**state["6380"], key: ["hash", 1]}}), key)
