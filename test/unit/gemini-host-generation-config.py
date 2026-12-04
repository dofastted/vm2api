import copy
import tempfile
import threading
import unittest
from importlib.util import module_from_spec, spec_from_file_location
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
spec = spec_from_file_location("gemini_host_generation_config", ROOT / "scripts/gemini-host.py")
host = module_from_spec(spec)
spec.loader.exec_module(host)


class GenerationConfigTest(unittest.TestCase):
    def setUp(self):
        directory = tempfile.TemporaryDirectory(prefix="gemini-generation-infer-")
        self.addCleanup(directory.cleanup)
        self.instance = host.Host.__new__(host.Host)
        self.instance.directory = Path(directory.name)
        self.instance.lock = threading.RLock()
        self.instance.environments = {
            "test-env": {"id": "test-env", "proxy_id": "proxy-test", "auth_state": "authorized",
                         "call_models": ["gemini-test"]},
        }
        self.instance.active_infers = {}
        self.instance.last_inference = {}
        self.instance.payload_version = "test-fixture"
        self.instance.operation_account = lambda *_args, **_kwargs: (10000, None, ((), b""))
        self.instance._clear_eligibility_on_inference_success_locked = lambda _identifier: None
        self.forwarded = []

        # Stub only the worker execution boundary; stream_infer, _begin_infer and
        # _extract_native_turn_body are the production implementations.
        def execute(ctx, _handler):
            self.forwarded.append(copy.deepcopy(ctx["native_body"]))
            return "completed", None

        self.instance._stream_native_infer = execute

        class Handler:
            def send_json_error(self, *args, **kwargs):
                raise AssertionError((args, kwargs))

        self.handler = Handler()

    def infer(self, body, wire):
        original = copy.deepcopy(body)
        self.instance.stream_infer({
            "id": "test-env", "proxy_id": "proxy-test", "proxy_url": "socks5h://192.0.2.1:1080",
            "model": "gemini-test", "request_id": "req-generation-test", "body": body, "wire_protocol": wire,
        }, self.handler)
        self.assertEqual(body, original)
        self.assertEqual(self.instance.active_infers, {})
        self.assertEqual(self.instance.last_inference["test-env"][1]["state"], "completed")
        return self.forwarded[-1].get("generationConfig", {})

    def test_controls_are_accepted_and_stripped_at_dispatch(self):
        configs = (
            {"maxOutputTokens": 123, "temperature": 0, "topP": 0, "topK": 20, "stopSequences": ["STOP_SYNTH"]},
            {"max_output_tokens": 123, "temperature": 0, "top_p": 0, "top_k": 20, "stop_sequences": ["STOP_SYNTH"]},
            None, [], "ignored", 17,
            {"maxOutputTokens": 0}, {"max_output_tokens": 1.5}, {"topK": 0},
            {"temperature": 3}, {"topP": 1.1},
            {"maxOutputTokens": "123", "temperature": "0.5", "topP": "0.8", "topK": "20"},
            {"stopSequences": [""]}, {"stop_sequences": "STOP"}, {"stopSequences": [42]},
            {"temperature": None, "stopSequences": []},
        )
        for wire in (None, "raw", "gemini"):
            for key in ("generationConfig", "generation_config"):
                for config in configs:
                    with self.subTest(wire=wire, key=key, config=config):
                        body = {"contents": [{"role": "user", "parts": [{"text": "synthetic"}]}], key: config}
                        self.assertEqual(self.infer(body, wire), {})

    def test_dispatch_preserves_image_and_thinking_fields(self):
        expected = {"responseModalities": ["TEXT", "IMAGE"], "imageConfig": {"aspectRatio": "16:9", "imageSize": "2K"},
                    "candidateCount": 2, "thinkingConfig": {"thinkingBudget": 1024}}
        for wire in (None, "raw", "gemini"):
            with self.subTest(wire=wire):
                body = {"contents": [{"role": "user", "parts": [{"text": "synthetic"}]}], "generationConfig": {
                    **expected, "temperature": 0, "maxOutputTokens": 123, "stopSequences": ["STOP_SYNTH"],
                    "responseMimeType": "application/json", "responseJsonSchema": {"type": "object"},
                }}
                self.assertEqual(self.infer(body, wire), expected)


if __name__ == "__main__":
    unittest.main()
