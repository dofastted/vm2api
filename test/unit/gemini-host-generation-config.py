import copy
import json
import unittest
from importlib.util import module_from_spec, spec_from_file_location
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
spec = spec_from_file_location("gemini_host_generation_config", ROOT / "scripts/gemini-host.py")
host = module_from_spec(spec)
spec.loader.exec_module(host)


class GenerationConfigTest(unittest.TestCase):
    def extract(self, body, preserve=True):
        return host.Host._extract_native_turn_body(
            "gemini-test", body, preserve_generation_config=preserve,
        ).get("generationConfig", {})

    def test_controls_and_aliases_follow_native_wire_support(self):
        controls = {"maxOutputTokens": 1234, "temperature": 0, "topP": 0, "topK": 20, "stopSequences": ["STOP_SYNTH"]}
        snake = {"max_output_tokens": 1234, "temperature": 0, "top_p": 0, "top_k": 20, "stop_sequences": ["STOP_SYNTH"]}
        for key in ("generationConfig", "generation_config"):
            for config in (controls, snake):
                body = {"contents": [{"role": "user", "parts": [{"text": "synthetic"}]}], key: config}
                original = copy.deepcopy(body)
                self.assertEqual(self.extract(body), controls)
                self.assertEqual(self.extract(body, False), {})
                self.assertEqual(body, original)

    def test_null_empty_and_zero_controls(self):
        cases = (
            (None, {}), ({}, {}),
            ({"maxOutputTokens": None, "temperature": None, "topP": None, "topK": None, "stopSequences": None}, {}),
            ({"max_output_tokens": None, "temperature": None, "top_p": None, "top_k": None, "stop_sequences": None}, {}),
            ({"stopSequences": []}, {}), ({"stop_sequences": []}, {}),
            ({"temperature": 0, "top_p": None, "stop_sequences": []}, {"temperature": 0}),
            ({"topP": 0, "top_p": None}, {"topP": 0}),
            ({"topP": None, "top_p": 0.8}, {}),
        )
        for key in ("generationConfig", "generation_config"):
            for config, expected in cases:
                body = {"contents": [{"role": "user", "parts": [{"text": "synthetic"}]}], key: config}
                original = copy.deepcopy(body)
                self.assertEqual(self.extract(body), expected)
                self.assertEqual(self.extract(body, False), {})
                self.assertEqual(body, original)
        body = {"contents": [{"role": "user", "parts": [{"text": "synthetic"}]}]}
        self.assertEqual(self.extract(body), {})
        body.update({"generationConfig": None, "generation_config": {"temperature": 0.8}})
        self.assertEqual(self.extract(body), {})

    def test_integer_json_numeric_forms_match_javascript(self):
        config = json.loads('{"maxOutputTokens":1e3,"topK":2.0,"temperature":2,"topP":1}')
        body = {"contents": [{"role": "user", "parts": [{"text": "synthetic"}]}], "generationConfig": config}
        actual = self.extract(body)
        self.assertEqual(actual, {"maxOutputTokens": 1000, "topK": 2, "temperature": 2, "topP": 1})
        self.assertIsInstance(actual["maxOutputTokens"], int)
        self.assertIsInstance(actual["topK"], int)

    def test_invalid_values_are_rejected(self):
        invalid = (
            [], "invalid", 1,
            {"temperature": -1}, {"temperature": 2.1}, {"temperature": "0.5"}, {"temperature": True},
            {"temperature": float("nan")}, {"temperature": float("inf")},
            {"topP": -0.1}, {"top_p": 1.1}, {"topP": False},
            {"maxOutputTokens": 0}, {"max_output_tokens": 1.5}, {"maxOutputTokens": True},
            {"maxOutputTokens": 9007199254740992}, {"topK": 0}, {"top_k": 1.5},
            {"stopSequences": "STOP"}, {"stop_sequences": [42]}, {"stopSequences": [None]}, {"stopSequences": [""]},
        )
        for key in ("generationConfig", "generation_config"):
            for config in invalid:
                body = {"contents": [{"role": "user", "parts": [{"text": "synthetic"}]}], key: config}
                with self.subTest(key=key, config=config):
                    with self.assertRaises(host.Failure) as caught:
                        self.extract(body)
                    self.assertEqual((caught.exception.status, caught.exception.code), (400, "gemini_invalid_request"))


if __name__ == "__main__":
    unittest.main()
