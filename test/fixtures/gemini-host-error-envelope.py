"""Exercise the real host error serializer without a daemon or model account."""

import importlib.util
import io
import json
from pathlib import Path
import sys
import threading
from unittest.mock import patch

ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT / "scripts"))
spec = importlib.util.spec_from_file_location("gemini_error_host", ROOT / "scripts/gemini-host.py")
host_module = importlib.util.module_from_spec(spec)
spec.loader.exec_module(host_module)
import gemini_host_native as native


class Worker:
    native_diagnostic = None

    def open_stream(self, *args, **kwargs):
        raise native._map_worker_error(
            409, {"code": "partial_output_nonretryable", "message": "partial output"}
        )

    def is_alive(self):
        return True

    def health(self, **kwargs):
        return {}

    def is_severely_unhealthy(self):
        return False


records = []
for sharded in (False, True):
    worker = Worker()
    host = host_module.Host.__new__(host_module.Host)
    host._use_sharded_daemon = lambda: sharded
    host._acquire_shard_for_account = lambda ctx: (worker, "fixture-shard")
    host._acquire_native_session = lambda ctx: worker
    handler = host_module.ControlHandler.__new__(host_module.ControlHandler)
    handler._headers_sent = False
    handler.wfile = io.BytesIO()
    handler.send_response = lambda status: setattr(handler, "status", status)
    handler.send_header = lambda *args: None
    handler.end_headers = lambda: None
    ctx = {
        "identifier": "gemini-fixture",
        "entry": {"cancel_event": threading.Event()},
        "auth": None,
        "model": "gemini-model",
        "native_body": {},
        "request_id": "request-fixture",
    }
    with patch.object(host_module, "native_module", return_value=native):
        host._stream_native_infer(ctx, handler)
    records.append({
        "mode": "shard" if sharded else "resident",
        "status": handler.status,
        "body": json.loads(handler.wfile.getvalue()),
    })
print(json.dumps(records))
