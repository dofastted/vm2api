"""Exercise resident, sharded and API key 429s through the host HTTP serializer."""

import io
import json
import sys
import threading
import unittest
from importlib.util import module_from_spec, spec_from_file_location
from pathlib import Path
from unittest.mock import Mock, patch

SCRIPTS = Path(__file__).resolve().parents[2] / "scripts"
sys.path.insert(0, str(SCRIPTS))
spec = spec_from_file_location("quota_host", SCRIPTS / "gemini-host.py")
host = module_from_spec(spec)
spec.loader.exec_module(host)
import gemini_host_native as native


class QuotaResetTest(unittest.TestCase):
    def response(self, mode, metadata):
        error = {"code": 429, "details": [{"reason": "QUOTA_EXHAUSTED", "metadata": metadata}]}
        service = host.Host.__new__(host.Host)
        handler = host.ControlHandler.__new__(host.ControlHandler)
        handler._headers_sent = False
        handler.wfile = io.BytesIO()
        headers = {}
        handler.send_header = headers.__setitem__
        handler.send_response = lambda status: self.assertEqual(status, 429)
        handler.end_headers = lambda: None
        ctx = {"identifier": "fixture", "entry": {"cancel_event": threading.Event()},
               "auth": None, "model": "gemini-helium", "native_body": {}, "request_id": "fixture"}
        if mode == "api_key":
            ctx.update(key="fixture", uid=1, proxy_url="", infer_body={})
            proc = Mock(stdin=io.BytesIO(), stdout=io.BytesIO(
                b"STATUS 429 application/json\n" + json.dumps({"error": error}).encode()))
            with patch.object(host.subprocess, "Popen", return_value=proc), patch.object(host, "account_command"):
                service._stream_api_key_infer(ctx, handler)
        else:
            payload = {"retry_after_ms": 3_600_000, "upstream_status": 429, "upstream_error": error}
            if "quotaResetTimeStamp" in metadata:
                payload["quota_reset_at"] = metadata["quotaResetTimeStamp"]
            worker = Mock(native_diagnostic=None)
            worker.is_severely_unhealthy.return_value = False
            worker.open_stream.side_effect = native._map_worker_error(429, payload)
            service._use_sharded_daemon = lambda: mode == "shard"
            service._acquire_shard_for_account = lambda ctx: (worker, "shard")
            service._acquire_native_session = lambda ctx: worker
            with patch.object(host, "native_module", return_value=native):
                service._stream_native_infer(ctx, handler)
        body = json.loads(handler.wfile.getvalue())
        self.assertEqual(body["retry_after_ms"], 3_600_000)
        self.assertEqual(headers["Retry-After"], "3600")
        return body.get("quota_reset_at_ms")

    def test_full_reset_is_separate_from_business_retry(self):
        reset = 1_798_284_425_000
        now = reset - 84 * 3_600_000
        with patch.object(host.time, "time", return_value=now / 1000):
            for mode in ("resident", "shard", "api_key"):
                with self.subTest(mode=mode):
                    self.assertEqual(self.response(mode, {"quotaResetTimeStamp": "2026-12-26T11:27:05Z"}), reset)
                    self.assertEqual(self.response(mode, {"quotaResetDelay": "84h29m35.8s"}), reset + 1_775_800)
                    self.assertEqual(self.response(mode, {"quotaResetDelay": "900h"}), now + 2_592_000_000)
            self.assertIsNone(self.response("resident", {}))


if __name__ == "__main__":
    unittest.main()
