import io as _io
import json
import os
import socketserver
import tempfile
import threading
import time
from pathlib import Path

from importlib.util import module_from_spec, spec_from_file_location

ROOT = Path(__file__).resolve().parents[2]
spec = spec_from_file_location(
    "gemini_host_native", ROOT / "scripts/gemini_host_native.py"
)
native = module_from_spec(spec)
spec.loader.exec_module(native)

frames = [
    b": keepalive\r\n\r\n",
    b'data: {"candidates":[{"content":{"parts":[{"text":"hello "}]}}]}\n\n',
    b'data: {"candidates":[{"content":{"parts":[{"text":"world"}]},"finishReason":"STOP"}],"usageMetadata":{"promptTokenCount":12,"cachedContentTokenCount":4,"candidatesTokenCount":3,"thoughtsTokenCount":2,"totalTokenCount":17}}\n\n',
]
wrapped_frames = [
    b": keepalive\r\n\r\n",
    b'data: {"response":{"candidates":[{"content":{"parts":[{"text":"hello "}]}}]}}\n\n',
    b'data: {"response":{"candidates":[{"content":{"parts":[{"text":"world"}]},"finishReason":"STOP"}],'
    b'"usageMetadata":{"promptTokenCount":12,"cachedContentTokenCount":4,"candidatesTokenCount":3,'
    b'"thoughtsTokenCount":2,"totalTokenCount":17}}}\n\n',
]
expected = {
    "state": "completed",
    "text": "hello world",
    "usage": {
        "input_tokens": 8,
        "output_tokens": 5,
        "cache_read_tokens": 4,
        "total_tokens": 17,
    },
}
assert native.parse_sse(frames) == expected
for invalid in (
    [b'data: {"candidates":[{"content":{"parts":[{"text":"partial"}]}}]}\n\n'],
    [b"data: not-json\n\n"],
    [b"event: error\ndata: upstream failure\n\n"],
    wrapped_frames[:-1],
    [*wrapped_frames, b'data: {"response":null}\n\n'],
    [*wrapped_frames, b'data: {"response":{"error":{"code":500}}}\n\n'],
):
    try:
        native.parse_sse(invalid)
    except native.NativeFailure:
        pass
    else:
        raise AssertionError("invalid or unterminated native SSE was accepted")


class UnixHTTPServer(socketserver.ThreadingMixIn, socketserver.UnixStreamServer):
    daemon_threads = True


cancelled_requests = []
hang_release = threading.Event()


class Handler(socketserver.StreamRequestHandler):
    def handle(self):
        request_line = self.rfile.readline().decode("ascii").strip()
        headers = {}
        while True:
            line = self.rfile.readline()
            if line in (b"\r\n", b"\n", b""):
                break
            key, _, value = line.decode("ascii").partition(":")
            headers[key.lower()] = value.strip()
        if request_line == "GET /internal/health HTTP/1.1":
            assert headers.get("x-kin-internal-token") == "a" * 64
            body = b'{"ready":true,"native_pid":12}'
            self.wfile.write(
                b"HTTP/1.1 200 OK\r\nContent-Length: "
                + str(len(body)).encode()
                + b"\r\nConnection: close\r\n\r\n"
                + body
            )
            return
        if request_line == "POST /internal/v1/cancel HTTP/1.1":
            assert headers.get("x-kin-internal-token") == "a" * 64
            length = int(headers["content-length"])
            cancel_req = json.loads(self.rfile.read(length))
            req_id = cancel_req.get("request_id")
            cancelled_requests.append(req_id)
            if req_id == "turn-hang-diag":
                hang_release.set()
            body = json.dumps({"cancelled": req_id in ("turn-cancel-01", "turn-hang-diag")}).encode("utf-8")
            self.wfile.write(
                b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: "
                + str(len(body)).encode()
                + b"\r\nConnection: close\r\n\r\n"
                + body
            )
            return
        if request_line != "POST /internal/v1/messages HTTP/1.1":
            raise AssertionError(request_line)
        assert headers.get("x-kin-internal-token") == "a" * 64
        length = int(headers["content-length"])
        request = json.loads(self.rfile.read(length))
        if request["request_id"] == "turn-hang-diag":
            hang_release.wait(timeout=3.0)
            return
        if request["request_id"] == "turn-err-429":
            body = json.dumps(
                {"error": "rate limited", "code": "upstream_http", "upstream_status": 429}
            ).encode("utf-8")
            self.wfile.write(
                b"HTTP/1.1 429 Too Many Requests\r\nContent-Type: application/json\r\nContent-Length: "
                + str(len(body)).encode()
                + b"\r\nConnection: close\r\n\r\n"
                + body
            )
            return
        if request["request_id"] == "turn-err-license":
            body = json.dumps({"error": "seat required", "code": "license_required"}).encode("utf-8")
            self.wfile.write(
                b"HTTP/1.1 403 Forbidden\r\nContent-Type: application/json\r\nContent-Length: "
                + str(len(body)).encode()
                + b"\r\nConnection: close\r\n\r\n"
                + body
            )
            return
        if request["request_id"] == "turn-err-unsupported":
            body = json.dumps({"error": "plain text only", "code": "unsupported_turn"}).encode("utf-8")
            self.wfile.write(
                b"HTTP/1.1 400 Bad Request\r\nContent-Type: application/json\r\nContent-Length: "
                + str(len(body)).encode()
                + b"\r\nConnection: close\r\n\r\n"
                + body
            )
            return
        if request["request_id"] == "turn-stream-01":
            assert request.get("gateway_policy") == {"first_byte_timeout_ms": 5000}
            assert request["body"]["model"] == "gemini-test"
            body = b"".join(wrapped_frames)
            self.wfile.write(
                b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream; charset=utf-8\r\nContent-Length: "
                + str(len(body)).encode()
                + b"\r\nConnection: close\r\n\r\n"
                + body
            )
            return
        assert request["request_id"] == "turn-native-01"
        assert request["body"]["model"] == "gemini-test"
        assert request["body"]["contents"][0]["parts"][0]["text"] == "native prompt"
        body = b"".join(wrapped_frames)
        self.wfile.write(
            b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: "
            + str(len(body)).encode()
            + b"\r\nConnection: close\r\n\r\n"
            + body
        )


with tempfile.TemporaryDirectory(prefix="gemini-native-fixture-") as temporary:
    socket_path = str(Path(temporary) / "kernel.sock")
    server = UnixHTTPServer(socket_path, Handler)
    thread = threading.Thread(target=server.serve_forever, daemon=True)
    thread.start()
    assert native.worker_status(socket_path, "a" * 64, timeout=2) == {
        "ready": True,
        "native_pid": 12,
    }
    assert native.cancel_worker_request(socket_path, "a" * 64, "turn-cancel-01", timeout=2) is True
    assert native.cancel_worker_request(socket_path, "a" * 64, "other-id", timeout=2) is False
    conn, resp = native.open_worker_stream(
        socket_path,
        "a" * 64,
        "gemini-test",
        "turn-stream-01",
        {"model": "gemini-test", "contents": [{"role": "user", "parts": [{"text": "hi"}]}]},
        startup_timeout=2,
        gateway_policy={"first_byte_timeout_ms": 5000},
    )
    try:
        streamed = resp.read()
        assert streamed == b"".join(wrapped_frames)
    finally:
        conn.close()
    for req_id, expected_code, expected_status in (
        ("turn-err-429", "gemini_quota_exhausted", 429),
        ("turn-err-unsupported", "gemini_unsupported_turn", 400),
    ):
        try:
            native.open_worker_stream(
                socket_path,
                "a" * 64,
                "gemini-test",
                req_id,
                {"model": "gemini-test", "contents": [{"role": "user", "parts": [{"text": "hi"}]}]},
                startup_timeout=2,
            )
        except native.NativeFailure as err:
            assert err.code == expected_code, (err.code, expected_code)
            assert err.status == expected_status, (err.status, expected_status)
        else:
            raise AssertionError(f"expected NativeFailure for {req_id}")
    invocation = native.NativeInvocation(
        {
            "socket": socket_path,
            "token": "a" * 64,
            "model": "gemini-test",
            "request_id": "turn-native-01",
            "prompt": "native prompt",
        }
    )
    try:
        deadline = time.monotonic() + 5
        while True:
            result = invocation.poll()
            if result["state"] != "running":
                break
            if time.monotonic() >= deadline:
                raise AssertionError("native request helper did not complete")
            time.sleep(0.01)
        assert result == expected, result
    finally:
        invocation.close()
    # run_request() must map worker error payloads via _map_worker_error instead of flattening to gemini_inference_failed.
    for req_id, expected_code in (
        ("turn-err-429", "gemini_quota_exhausted"),
        ("turn-err-license", "license_required"),
    ):
        try:
            native.run_request(
                {
                    "socket": socket_path,
                    "token": "a" * 64,
                    "model": "gemini-test",
                    "request_id": req_id,
                    "prompt": "native prompt",
                    "startup_timeout": 2,
                }
            )
        except native.NativeFailure as err:
            assert err.code == expected_code, (err.code, expected_code)
        else:
            raise AssertionError(f"expected NativeFailure for run_request {req_id}")
    # open_worker_stream() must fast-fail on EligibilityDiagnostic before or while awaiting headers.
    with tempfile.TemporaryDirectory(prefix="gemini-stream-diag-") as sdiag_tmp:
        sdiag = native.EligibilityDiagnostic(Path(sdiag_tmp), os.getuid())
        try:
            verify_line = (
                b"W1124 02:15:09.215562     504 server_oauth.go:133] Account ineligible: "
                b"Your current account is not eligible for Antigravity. Verify your account to continue.\n"
            )
            hang_release.clear()
            cancelled_requests.clear()

            def _emit_late():
                time.sleep(0.1)
                sdiag._consume(verify_line)

            emitter = threading.Thread(target=_emit_late, daemon=True)
            emitter.start()
            t0 = time.monotonic()
            try:
                native.open_worker_stream(
                    socket_path,
                    "a" * 64,
                    "gemini-test",
                    "turn-hang-diag",
                    {"model": "gemini-test", "contents": [{"role": "user", "parts": [{"text": "hi"}]}]},
                    startup_timeout=2,
                    turn_timeout=5,
                    diagnostic=sdiag,
                )
            except native.NativeFailure as err:
                elapsed = time.monotonic() - t0
                assert (err.code, err.status) == ("gemini_account_verification_required", 403), (
                    err.code,
                    err.status,
                )
                assert elapsed < 1.5, f"expected fast-fail <1.5s, took {elapsed:.2f}s"
                assert "turn-hang-diag" in cancelled_requests, cancelled_requests
            else:
                raise AssertionError("expected NativeFailure for turn-hang-diag")
            emitter.join(timeout=2)

            # Already-latched diagnostic fails immediately before opening any HTTP stream.
            t1 = time.monotonic()
            try:
                native.open_worker_stream(
                    socket_path,
                    "a" * 64,
                    "gemini-test",
                    "turn-stream-01",
                    {"model": "gemini-test", "contents": [{"role": "user", "parts": [{"text": "hi"}]}]},
                    startup_timeout=2,
                    diagnostic=sdiag,
                )
            except native.NativeFailure as err:
                assert (err.code, err.status) == ("gemini_account_verification_required", 403)
                assert time.monotonic() - t1 < 0.5
            else:
                raise AssertionError("expected immediate NativeFailure for latched diagnostic")
        finally:
            sdiag.close()
    server.shutdown()
    server.server_close()
    thread.join(timeout=2)

# EligibilityDiagnostic must classify account verification & generic ineligibility without spoofing.
with tempfile.TemporaryDirectory(prefix="gemini-diag-fixture-") as diag_tmp:
    diag = native.EligibilityDiagnostic(Path(diag_tmp), os.getuid())
    try:
        verify_line = (
            b"W1122 22:45:38.121837     330 server_oauth.go:133] Account ineligible: "
            b"Your current account is not eligible for Antigravity. Verify your account to continue.\n"
        )
        diag._consume(b"spoofed " + verify_line)
        assert diag.poll() is None
        diag._consume(verify_line)
        assert diag.poll() == "gemini_account_verification_required"
    finally:
        diag.close()

with tempfile.TemporaryDirectory(prefix="gemini-diag-generic-") as diag_tmp:
    diag = native.EligibilityDiagnostic(Path(diag_tmp), os.getuid())
    try:
        generic_line = (
            b"W1122 22:45:38.121837     330 server_oauth.go:133] Account ineligible: "
            b"Your organization administrator disabled Antigravity.\n"
        )
        diag._consume(generic_line)
        assert diag.poll() == "gemini_account_ineligible"
    finally:
        diag.close()

# Regression for dynamic re-import bug: native_module() must return the same module & NativeFailure class
# across calls so _stream_native_infer catches NativeFailure and maps diagnostics cleanly.
host_spec = spec_from_file_location("gemini_host_cached_test", ROOT / "scripts/gemini-host.py")
host_mod = module_from_spec(host_spec)
host_spec.loader.exec_module(host_mod)
orig_check = host_mod.check_root_owned
host_mod.check_root_owned = lambda _path: None
try:
    mod_a = host_mod.native_module()
    mod_b = host_mod.native_module()
    assert mod_a is mod_b
    assert mod_a.NativeFailure is mod_b.NativeFailure
    fake_host = host_mod.Host.__new__(host_mod.Host)
    fake_host.lock = threading.Lock()
    fake_host.native_sessions = {}
    fake_host.runtime_policy = {"accounts_per_daemon": 1}
    fake_host.payload_mode = "legacy_release"

    class FakeDiag:
        def poll(self, *, final=False):
            assert final is True
            return "gemini_account_verification_required"

    class FakeSession:
        native_diagnostic = FakeDiag()

        def open_stream(self, _request_id, _body_obj, *, model=None, gateway_policy=None):
            raise host_mod.native_module().NativeFailure("gemini_inference_failed", 502, "native turn failed")

        def cancel_turn(self, _request_id):
            return False

        def is_alive(self):
            return False

        def is_severely_unhealthy(self):
            return True

        def is_ready(self):
            return False

        def close(self):
            pass

    class FakeHandler:
        def __init__(self):
            self.sent = None

        def send_json_error(self, status, code=None, message=None):
            self.sent = (status, code, message)

    fake_session = FakeSession()
    fake_host._acquire_native_session = lambda _ctx: fake_session
    fake_host.stop_native_session = lambda _id: None
    fake_handler = FakeHandler()
    state, code = fake_host._stream_native_infer(
        {
            "identifier": "gemini-test-env",
            "entry": {"cancel_event": threading.Event(), "cancel_fn": None},
            "auth": ((), b""),
            "model": "gemini-test",
            "request_id": "req-1",
            "native_body": {"model": "gemini-test", "contents": [{"role": "user", "parts": [{"text": "hi"}]}]},
        },
        fake_handler,
    )
    assert (state, code) == ("failed", "gemini_inference_failed"), (state, code)
    assert fake_handler.sent == (502, "gemini_inference_failed", "native turn failed"), fake_handler.sent
finally:
    host_mod.check_root_owned = orig_check

# agy context overflow ("maxMessageTokens must be positive") and craggemini 0.6.12
# direct HTTP 400 context_length_exceeded are non-failover 400s, whatever the wrapper status says.
for _ctx_status, _ctx_payload, _expect_substr in (
    (502, {"code": "acp_executor_error", "message": "agent executor error: generating and executing: serializing trajectory: maxMessageTokens must be positive, got 0"}, "maxMessageTokens"),
    (502, {"code": "upstream_http", "upstream_status": 502, "retryable": True, "failoverable": True, "message": "Agent execution terminated due to error. serializing trajectory: maxMessageTokens must be positive, got 0"}, "maxMessageTokens"),
    (400, {"code": "context_length_exceeded", "error": "The input token count exceeds the maximum number of tokens allowed for this model.", "retryable": False, "failoverable": False}, "input token count exceeds"),
    (502, {"code": "context_length_exceeded", "retryable": True, "failoverable": True, "message": "Context length exceeded"}, "Context length exceeded"),
):
    _ctx_err = native._map_worker_error(_ctx_status, _ctx_payload)
    assert _ctx_err.code == "gemini_invalid_request", _ctx_err.code
    assert _ctx_err.observed_status == _ctx_status
    assert _ctx_err.status == 400 and _ctx_err.upstream_status == 400, (_ctx_err.status, _ctx_err.upstream_status)
    assert _ctx_err.retryable is False and _ctx_err.failoverable is False
    assert _expect_substr in _ctx_err.message
    if _ctx_payload.get("code") == "context_length_exceeded":
        assert _ctx_err.worker_code == "context_length_exceeded", _ctx_err.worker_code

# Error mapping checks for all CRAG upstream_status codes
assert native._map_worker_error(502, {"code": "upstream_http", "upstream_status": 429}).code == "gemini_quota_exhausted"
for status, payload, source in (
    (403, {"code": "permission_denied"}, "worker_http"),
    (502, {"code": "upstream_http", "upstream_status": 403}, "upstream_status"),
    (None, {"status": "PERMISSION_DENIED"}, "grpc_status"),
):
    denied = native._map_worker_error(status, {**payload, "message": "permission denied"})
    assert (denied.code, denied.status, denied.upstream_status) == ("gemini_inference_failed", 403, 403)
    assert denied.upstream_status_source == source and denied.upstream_reason == "PERMISSION_DENIED"
    assert denied.worker_code == payload.get("code") and denied.message == "permission denied"
for message, status in (("refresh failed", 502), ("refresh failed HTTP 503", 503)):
    transient = native._map_worker_error(502, {"code": "oauth_refresh_failed", "message": message})
    assert transient.status == status and transient.retryable and transient.failoverable
    assert transient.upstream_status_source == ("message" if status == 503 else "worker_http")
for code in ("oauth_reauth_required", "credential_unavailable", "oauth_refresh_failed"):
    auth_error = native._map_worker_error(401, {"code": code})
    assert (auth_error.code, auth_error.status) == ("gemini_oauth_required", 401)
assert native._map_worker_error(403, {"message": "proxy forbidden"}).code == "gemini_proxy_error"
assert (
    native._map_worker_error(
        502,
        {"code": "upstream_http", "upstream_status": 403, "upstream_reason": "UNSUPPORTED_REGION"},
    ).code
    == "gemini_location_unsupported"
)
assert (
    native._map_worker_error(
        502,
        {"code": "upstream_http", "upstream_status": 403, "upstream_reason": "TOS_VIOLATION"},
    ).code
    == "gemini_account_ineligible"
)
# Client terms are not a TOS violation, even when the message says "Terms of service".
_tos_client = native._map_worker_error(
    502,
    {
        "code": "upstream_http",
        "upstream_status": 403,
        "upstream_reason": "GOOGLE_TOS_NOT_SUPPORTED_BY_CLIENT",
        "error": "Terms of service not supported by this client",
    },
)
assert (_tos_client.code, _tos_client.upstream_reason) == (
    "gemini_client_unsupported",
    "GOOGLE_TOS_NOT_SUPPORTED_BY_CLIENT",
)
assert (
    native._payload_upstream_reason(
        {"message": "403 UNSUPPORTED_REGION and TOS_VIOLATION"},
    )
    == "TOS_VIOLATION"
)
# An explicit ban code next to the client-terms signal still bans, whatever its position.
_terms_msg = "Terms of service are not supported by this client"
for _ban, _expected in (("TOS_VIOLATION", "gemini_account_ineligible"), ("ACCOUNT_SUSPENDED", "gemini_account_suspended")):
    for _error in (
        {"details": [{"reason": "GOOGLE_TOS_NOT_SUPPORTED_BY_CLIENT"}, {"reason": _ban}]},
        {"details": [{"reason": _ban}, {"reason": "GOOGLE_TOS_NOT_SUPPORTED_BY_CLIENT"}]},
        {"reason": _ban, "details": [{"reason": "GOOGLE_TOS_NOT_SUPPORTED_BY_CLIENT"}]},
    ):
        _mixed = native._map_worker_error(403, {"error": {"code": 403, "message": _terms_msg, **_error}})
        assert (_mixed.code, _mixed.upstream_reason) == (_expected, _ban), (_error, _mixed.code, _mixed.upstream_reason)
_terms_only = native._map_worker_error(
    403,
    {"error": {"code": 403, "message": _terms_msg, "details": [{"reason": "GOOGLE_TOS_NOT_SUPPORTED_BY_CLIENT"}]}},
)
assert (_terms_only.code, _terms_only.upstream_reason) == (
    "gemini_client_unsupported",
    "GOOGLE_TOS_NOT_SUPPORTED_BY_CLIENT",
)
# Regression: 403 ToS violation carrying a Google appeal URL (forms.gle) must NOT be misclassified
# as validation_required, and must preserve both the real error text and safe appeal URL.
tos_with_appeal = native._map_worker_error(
    403,
    {
        "error": {
            "code": "gemini_account_verification_required",
            "upstream_reason": "TOS_VIOLATION",
            "message": "This service has been disabled in this account for violation of Terms of Service. Please submit an appeal to continue using this product.",
            "upstream_status": 403,
            "validation_url": "https://forms.gle/hGzM9MEUv2azZsrb9",
        }
    },
)
assert tos_with_appeal.code == "gemini_account_ineligible", tos_with_appeal.code
assert tos_with_appeal.upstream_reason == "TOS_VIOLATION", tos_with_appeal.upstream_reason
assert tos_with_appeal.validation_url == "https://forms.gle/hGzM9MEUv2azZsrb9", tos_with_appeal.validation_url
assert "Terms of Service" in (tos_with_appeal.message or "")
assert native._safe_google_action_url("https://evil.example/phish") is None
assert native._safe_google_action_url("https://forms.gle/hGzM9MEUv2azZsrb9?x=1") is None
assert native._safe_google_action_url("https://forms.gle/hGzM9MEUv2azZsrb9#frag") is None

import gemini_host_account as account_mod  # noqa: E402 - gemini-host adds scripts to the import path
acct_tos = account_mod.classify_http_error(
    403,
    {
        "error": {
            "code": 403,
            "status": "PERMISSION_DENIED",
            "message": "This service has been disabled in this account for violation of Terms of Service. Please submit an appeal to continue using this product.",
            "details": [
                {
                    "reason": "TOS_VIOLATION",
                    "metadata": {"validation_url": "https://forms.gle/hGzM9MEUv2azZsrb9"},
                }
            ],
        }
    },
)
assert acct_tos["error_code"] == "gemini_account_ineligible", acct_tos
assert acct_tos.get("upstream_reason") == "TOS_VIOLATION", acct_tos
assert acct_tos.get("appeal_url") == "https://forms.gle/hGzM9MEUv2azZsrb9", acct_tos
assert "validation_url" not in acct_tos, acct_tos
assert native._map_worker_error(502, {"code": "upstream_http", "upstream_status": 401}).code == "gemini_oauth_required"
assert native._map_worker_error(502, {"code": "upstream_http", "upstream_status": 404}).code == "gemini_model_unavailable"
assert native._map_worker_error(504, {"code": "first_byte_timeout"}).code == "gemini_inference_timeout"
assert native._map_worker_error(503, {"code": "queue_full"}).code == "gemini_operation_busy"
assert native._map_worker_error(503, {"code": "account_circuit_open"}).code == "gemini_native_worker_unavailable"
assert native._map_worker_error(409, {"code": "tool_continuation_aborted"}).code == "gemini_session_conflict"
assert native._map_worker_error(409, {"code": "tool_continuation_aborted"}).status == 409

# Pool-mode readiness accepts ready=True + pool.enabled=True + pool.ready=True with native_pid=None
assert native._worker_ready({"ready": True, "native_pid": 12}) is True
assert native._worker_ready({"ready": True, "native_pid": None, "pool": {"enabled": True, "ready": True}}) is True
assert native._worker_ready({"ready": True, "native_pid": None, "pool": {"enabled": True, "ready": False}}) is False
assert native._worker_ready({"ready": True, "native_pid": None}) is False

# Host multi-concurrency (acc1=10 slots), concurrency-set, selective cancel, and strict proxy_sha256 calibration
with tempfile.TemporaryDirectory(prefix="gemini-multiproc-host-") as mp_tmp:
    mp_dir = Path(mp_tmp)
    (mp_dir / "maintenance.lock").touch(mode=0o600)
    mp_env_id = "gemini-" + "a" * 24
    mp_proxy = "socks5h://u1:p1@192.0.2.55:1080"
    mp_sha = host_mod.hashlib.sha256(mp_proxy.encode()).hexdigest()
    mp_host = host_mod.Host.__new__(host_mod.Host)
    mp_host.directory = mp_dir
    mp_host.state_file = mp_dir / "environments.json"
    mp_host.lock = threading.RLock()
    mp_host.pending = {}
    mp_host.terminals = {}
    mp_host.runs = {}
    mp_host.native_sessions = {}
    mp_host.daemon_shards = {}
    mp_host._shard_locks = {}
    mp_host._shard_faults = {}
    mp_host._account_shard_map = {}
    mp_host._runtime_proxies = {}
    mp_host.runtime_policy = {"accounts_per_daemon": 1}
    mp_host._session_locks = {}
    mp_host.active_infers = {}
    mp_host.last_inference = {}
    mp_host.payload_version = "0.3.0"
    mp_host.payload_mode = "legacy_release"
    mp_host.uid_base = 10000
    mp_host.environments = {
        mp_env_id: {
            "id": mp_env_id,
            "name": "acc1",
            "proxy_id": "px-1",
            "slot": 0,
            "max_concurrency": 1,
            "auth_method": "oauth",
            "auth_state": "authorized",
            "profile": "p" * 32,
            "call_models": ["gemini-test"],
            "created_at": "2030-01-01T00:00:00+00:00",
            "updated_at": "2030-01-01T00:00:00+00:00",
        }
    }
    mp_host.ensure_payload = lambda **_kw: None
    mp_host.oauth_runtime_issue = lambda: None
    orig_secrets = host_mod.profile_secrets
    host_mod.profile_secrets = lambda *_a, **_kw: (("tok",), b"tok")
    try:
        # Scale acc1 to concurrency=10 via concurrency-set
        view = mp_host._request("concurrency-set", {"id": mp_env_id, "max_concurrency": 10})
        assert view["max_concurrency"] == 10 and view["active_slots"] == 0, view

        # Wrong proxy_sha256 MUST fail closed with 409 gemini_proxy_calibration_mismatch
        try:
            mp_host._begin_infer(
                {
                    "id": mp_env_id,
                    "proxy_id": "px-1",
                    "proxy_url": mp_proxy,
                    "proxy_sha256": "0" * 64,
                    "model": "gemini-test",
                    "request_id": "req-bad-sha",
                    "body": {"model": "gemini-test", "contents": [{"role": "user", "parts": [{"text": "hi"}]}]},
                }
            )
        except host_mod.Failure as err:
            assert (err.status, err.code) == (409, "gemini_proxy_calibration_mismatch"), (err.status, err.code)
        else:
            raise AssertionError("expected proxy calibration mismatch failure")

        # Admit 10 concurrent infers plus the one extra seat of a returning session on acc1
        for idx in range(11):
            ctx = mp_host._begin_infer(
                {
                    "id": mp_env_id,
                    "proxy_id": "px-1",
                    "proxy_url": mp_proxy,
                    "proxy_sha256": mp_sha,
                    "model": "gemini-test",
                    "request_id": f"req-slot-{idx}",
                    "body": {"model": "gemini-test", "contents": [{"role": "user", "parts": [{"text": f"hi {idx}"}]}]},
                }
            )
            assert ctx["request_id"] == f"req-slot-{idx}"
        assert mp_host.view(mp_host.environments[mp_env_id])["active_slots"] == 11

        # 12th concurrent infer on acc1 MUST fail with 409 gemini_operation_busy
        try:
            mp_host._begin_infer(
                {
                    "id": mp_env_id,
                    "proxy_id": "px-1",
                    "proxy_url": mp_proxy,
                    "proxy_sha256": mp_sha,
                    "model": "gemini-test",
                    "request_id": "req-slot-overflow",
                    "body": {"model": "gemini-test", "contents": [{"role": "user", "parts": [{"text": "hi"}]}]},
                }
            )
        except host_mod.Failure as err:
            assert (err.status, err.code) == (409, "gemini_operation_busy"), (err.status, err.code)
        else:
            raise AssertionError("expected 12th concurrent infer to fail with gemini_operation_busy")

        # Selective cancel cancels ONLY req-slot-3 without cancelling sibling slots
        assert mp_host.cancel_infer(mp_env_id, "req-slot-3") is True
        assert mp_host.active_infers[mp_env_id]["req-slot-3"]["cancel_event"].is_set() is True
        assert mp_host.active_infers[mp_env_id]["req-slot-0"]["cancel_event"].is_set() is False
        assert mp_host.cancel_infer(mp_env_id, "req-missing") is False

        # _extract_native_turn_body defense-in-depth minimal CRAGGemini whitelist checks
        cleaned = host_mod.Host._extract_native_turn_body(
            "gemini-test",
            {
                "model": "ignored-model",
                "stream": True,
                "system_instruction": {"parts": [{"text": "sys"}]},
                "conversationId": "conv_py_1",
                "safetySettings": [{"category": "HARM_CATEGORY_HATE_SPEECH", "threshold": "BLOCK_NONE"}],
                "cachedContent": "cachedContents/x",
                "generationConfig": {
                    "temperature": 0.5,
                    "maxOutputTokens": 512,
                    "thinkingConfig": {"thinkingBudget": 1024},
                    "imageConfig": {"aspectRatio": "99:99", "imageSize": "8K"},
                },
                "tools": [
                    {"functionDeclarations": [{"name": "get_weather"}]},
                    {"googleSearch": {}},
                    {"codeExecution": {}},
                ],
                "contents": [
                    {
                        "role": "user",
                        "parts": [
                            {"text": "hi"},
                            {"fileData": {"mimeType": "application/pdf", "fileUri": "https://example.test/a.pdf"}},
                        ],
                    },
                    {
                        "role": "model",
                        "parts": [
                            {"thought": True, "text": "hidden"},
                            {"text": "ok", "thoughtSignature": "skip_thought_signature_validator"},
                        ],
                    },
                ],
            },
        )
        assert cleaned is not None
        assert set(cleaned.keys()) == {
            "model",
            "contents",
            "systemInstruction",
            "tools",
            "generationConfig",
            "conversation_id",
        }, cleaned.keys()
        assert cleaned["model"] == "gemini-test"
        assert cleaned["conversation_id"] == "conv_py_1"
        assert cleaned["generationConfig"] == {"thinkingConfig": {"thinkingBudget": 1024}}
        assert cleaned["tools"] == [{"functionDeclarations": [{"name": "get_weather"}]}, {"googleSearch": {}}]
        assert cleaned["contents"][0]["parts"][1] == {"text": "[Attached application/pdf: https://example.test/a.pdf]"}
        assert cleaned["contents"][1]["parts"] == [{"text": "ok"}]

        # Valid image generationConfig is preserved while non-image params are stripped
        img_cleaned = host_mod.Host._extract_native_turn_body(
            "gemini-test",
            {
                "contents": [{"role": "user", "parts": [{"text": "draw"}]}],
                "generationConfig": {
                    "temperature": 0.9,
                    "responseModalities": ["TEXT", "IMAGE"],
                    "imageConfig": {"aspectRatio": "16:9", "imageSize": "2K"},
                    "candidateCount": 2,
                },
            },
        )
        assert img_cleaned["generationConfig"] == {
            "responseModalities": ["TEXT", "IMAGE"],
            "imageConfig": {"aspectRatio": "16:9", "imageSize": "2K"},
            "candidateCount": 2,
        }
    finally:
        host_mod.profile_secrets = orig_secrets

# #1729: early worker exit before handshake must classify invalid config and fast-fail
# instead of waiting until gemini_native_bridge_timeout.
with tempfile.TemporaryDirectory(prefix="gemini-native-early-exit-") as early_dir:
    ed = Path(early_dir)
    (ed / "kernel.json").write_text('{"max_accounts": 1}', encoding="utf-8")
    bad_cfg_bin = ed / "fake-craggemini-bad-cfg"
    bad_cfg_bin.write_text(
        "#!/bin/sh\n"
        "echo 'craggemini: invalid configuration JSON or fields token=sk-secret-never-leak' >&2\n"
        "exit 1\n",
        encoding="utf-8",
    )
    bad_cfg_bin.chmod(0o755)
    t_start = time.monotonic()
    rc = native._launch_native(
        ["/bin/true"],
        worker_bin=str(bad_cfg_bin),
        directory=str(ed),
        startup_timeout=5,
    )
    assert rc == 1, rc
    assert time.monotonic() - t_start < 2.0
    raw_exit = (ed / native.LAUNCHER_EXIT_FILE).read_text(encoding="ascii")
    assert raw_exit == "craggemini 1 invalid_config\n", raw_exit
    assert "sk-secret-never-leak" not in raw_exit
    uid = os.getuid()
    assert native.read_launcher_exit(ed, uid) == ("craggemini", 1)
    assert native.read_launcher_exit_detail(ed, uid) == ("craggemini", 1, "invalid_config")

    # open_worker_stream fast-fails with gemini_native_config_invalid (not bridge timeout).
    t_stream = time.monotonic()
    try:
        native.open_worker_stream(
            str(ed / "kernel.sock"),
            "t" * 32,
            "gemini-2.5-pro",
            "req-early-cfg",
            {"contents": [{"role": "user", "parts": [{"text": "hi"}]}]},
            startup_timeout=10,
            is_alive=lambda: False,
            exit_reader=lambda: native.read_launcher_exit_detail(ed, uid),
        )
    except native.NativeFailure as err:
        assert err.code == "gemini_native_config_invalid", err.code
        assert err.status == 503, err.status
        assert time.monotonic() - t_stream < 1.0
    else:
        raise AssertionError("open_worker_stream should fast-fail on invalid_config")

    # run_request (NativeInvocation path) also fast-fails on launcher-exit before timeout.
    t_req = time.monotonic()
    try:
        native.run_request(
            {
                "socket": str(ed / "kernel.sock"),
                "token": "t" * 32,
                "model": "gemini-2.5-pro",
                "request_id": "req-early-inv",
                "prompt": "hi",
                "startup_timeout": 10,
                "launcher_uid": uid,
            }
        )
    except native.NativeFailure as err:
        assert err.code == "gemini_native_config_invalid", err.code
        assert time.monotonic() - t_req < 1.0
    else:
        raise AssertionError("run_request should fast-fail on invalid_config")

    # Unclassified stderr exit records no arbitrary text and fast-fails as worker_unavailable.
    (ed / native.LAUNCHER_EXIT_FILE).unlink()
    crash_bin = ed / "fake-craggemini-crash"
    crash_bin.write_text(
        "#!/bin/sh\n"
        "echo 'panic: unexpected internal failure secret=top-secret' >&2\n"
        "exit 2\n",
        encoding="utf-8",
    )
    crash_bin.chmod(0o755)
    rc2 = native._launch_native(
        ["/bin/true"],
        worker_bin=str(crash_bin),
        directory=str(ed),
        startup_timeout=5,
    )
    assert rc2 == 1, rc2
    raw_exit2 = (ed / native.LAUNCHER_EXIT_FILE).read_text(encoding="ascii")
    assert raw_exit2 == "craggemini 2\n", raw_exit2
    assert "top-secret" not in raw_exit2
    assert native.read_launcher_exit_detail(ed, uid) == ("craggemini", 2, None)

    t_dead = time.monotonic()
    try:
        native.open_worker_stream(
            str(ed / "kernel.sock"),
            "t" * 32,
            "gemini-2.5-pro",
            "req-early-dead",
            {"contents": [{"role": "user", "parts": [{"text": "hi"}]}]},
            startup_timeout=10,
            is_alive=lambda: False,
            exit_reader=lambda: None,
        )
    except native.NativeFailure as err:
        assert err.code == "gemini_native_worker_unavailable", err.code
        assert time.monotonic() - t_dead < 1.0
    else:
        raise AssertionError("open_worker_stream should fast-fail when worker is dead")

# Regression: NativeAgy.read_exit_detail()/early_exit_code() must honor injected native_exit_reader
# without invoking native_module() (which checks root ownership on non-root checkouts), and
# CragDaemonShard.close() must still remove directories if read_exit_detail() raises.
with tempfile.TemporaryDirectory(prefix="gemini-native-reader-inject-") as inj_tmp:
    inj_dir = Path(inj_tmp)
    orig_native_module = host_mod.native_module
    host_mod.native_module = lambda: (_ for _ in ()).throw(
        host_mod.Failure(500, "unexpected_native_module_call")
    )
    try:
        run_2 = host_mod.NativeAgy.__new__(host_mod.NativeAgy)
        run_2.native_dir = inj_dir
        run_2.uid = os.getuid()
        run_2.native_exit_reader = lambda _d, _u: ("craggemini", 1)
        assert run_2.read_exit_detail() == ("craggemini", 1, None)
        assert run_2.early_exit_code() == "gemini_native_worker_unavailable"

        run_3 = host_mod.NativeAgy.__new__(host_mod.NativeAgy)
        run_3.native_dir = inj_dir
        run_3.uid = os.getuid()
        run_3.native_exit_reader = lambda _d, _u: ("craggemini", 1, "invalid_config")
        assert run_3.read_exit_detail() == ("craggemini", 1, "invalid_config")
        assert run_3.early_exit_code() == "gemini_native_config_invalid"

        run_other = host_mod.NativeAgy.__new__(host_mod.NativeAgy)
        run_other.native_dir = inj_dir
        run_other.uid = os.getuid()
        run_other.native_exit_reader = lambda _d, _u: ("craggemini", 1, "bind_failed")
        assert run_other.early_exit_code() == "gemini_native_worker_unavailable"

        run_none = host_mod.NativeAgy.__new__(host_mod.NativeAgy)
        run_none.native_dir = inj_dir
        run_none.uid = os.getuid()
        run_none.native_exit_reader = lambda _d, _u: None
        assert run_none.read_exit_detail() is None
        assert run_none.early_exit_code() == "gemini_native_worker_unavailable"
    finally:
        host_mod.native_module = orig_native_module

    shard = host_mod.CragDaemonShard.__new__(host_mod.CragDaemonShard)
    shard._lock = threading.RLock()
    shard.shard_id = "shard-close-test"
    shard.directory = inj_dir / "shard-dir"
    shard.native_dir = inj_dir / "shard-native"
    shard.directory.mkdir()
    shard.native_dir.mkdir()
    shard._owns_native_dir = True

    class _DoneProc:
        def poll(self):
            return 1

        def wait(self, timeout=None):
            return 1

    shard.process = _DoneProc()
    shard.read_exit_detail = lambda: (_ for _ in ()).throw(RuntimeError("diag boom"))
    try:
        shard.close()
    except RuntimeError:
        pass
    else:
        raise AssertionError("expected RuntimeError from shard.read_exit_detail()")
    assert not shard.native_dir.exists()
    assert not shard.directory.exists()

# Step 2: 1:1 CRAGGemini error extraction & mapping alignment with src/lib/gemini/direct-client.mjs
ext_top = native.extractCragErrorFields(
    {
        "code": "prompt_part_too_long",
        "error": "text part exceeds 192000 UTF-8 bytes",
        "retryable": False,
        "failoverable": False,
    }
)
assert ext_top["code"] == "prompt_part_too_long"
assert ext_top["retryable"] is False
assert ext_top["failoverable"] is False

ext_nested = native.extractCragErrorFields(
    {
        "error": {
            "code": "acp_models_uninitialized",
            "message": "availableModels empty",
            "details": {"retryable": True, "failoverable": True},
        },
        "retryable": "not-a-bool",
    }
)
assert ext_nested["code"] == "acp_models_uninitialized"
assert ext_nested["retryable"] is True
assert ext_nested["failoverable"] is True

for bad_req_code in (
    "unsupported_field",
    "invalid_messages",
    "invalid_media",
    "unsupported_media_type",
    "prompt_part_too_long",
    "invalid_system_prompt",
    "invalid_rules_config",
    "invalid_model",
    "model_not_compatible",
):
    mapped_400 = native.mapCragWorkerError(400, {"code": bad_req_code, "error": f"bad: {bad_req_code}"})
    assert (mapped_400.status, mapped_400.code) == (400, "gemini_invalid_request"), (
        bad_req_code,
        mapped_400.status,
        mapped_400.code,
    )
    assert mapped_400.worker_code == bad_req_code
    assert mapped_400.retryable is False
    assert mapped_400.failoverable is False

mapped_413 = native.mapCragWorkerError(413, {"code": "request_size", "error": "payload too large"})
assert (mapped_413.status, mapped_413.code, mapped_413.retryable, mapped_413.failoverable) == (
    413,
    "gemini_invalid_request",
    False,
    False,
)

# Blast door: any unregistered HTTP 400 / 413 / 422 code maps to non-retryable gemini_invalid_request
# (never 502/400 gemini_inference_failed).
for st, payload_in, exp_st in (
    (400, {"code": "future_unregistered_400", "error": "bad input"}, 400),
    (422, {"code": "unprocessable_payload", "error": "schema mismatch"}, 400),
    (413, {"code": "future_oversized_input", "error": "too big"}, 413),
    (502, {"code": "upstream_http", "upstream_status": 400, "error": "invalid argument"}, 400),
):
    mapped_catchall = native.mapCragWorkerError(st, payload_in)
    assert (mapped_catchall.status, mapped_catchall.code) == (exp_st, "gemini_invalid_request"), (
        st,
        mapped_catchall.status,
        mapped_catchall.code,
    )
    assert mapped_catchall.retryable is False
    assert mapped_catchall.failoverable is False

# Explicit boolean flags on invalid_thinking_signature (400) are preserved for cross-account fallback.
mapped_sig = native.mapCragWorkerError(
    400,
    {"code": "invalid_thinking_signature", "error": "signature mismatch", "retryable": True, "failoverable": True},
)
assert (mapped_sig.status, mapped_sig.code, mapped_sig.retryable, mapped_sig.failoverable) == (
    400,
    "gemini_invalid_request",
    True,
    True,
)

# partial_output_nonretryable is NOT a session conflict; maps to non-retryable 502 invalid_output.
assert "partial_output_nonretryable" not in native._SESSION_CONFLICT_WORKER_CODES
mapped_partial = native.mapCragWorkerError(
    409,
    {"code": "partial_output_nonretryable", "error": "stream died mid-turn", "retryable": True, "failoverable": True},
)
assert (
    mapped_partial.status,
    mapped_partial.code,
    mapped_partial.worker_code,
    mapped_partial.retryable,
    mapped_partial.failoverable,
) == (502, "gemini_inference_invalid_output", "partial_output_nonretryable", False, False)

# acp_models_uninitialized -> 502 retryable=True, failoverable=True
mapped_uninit = native.mapCragWorkerError(
    502, {"code": "acp_models_uninitialized", "error": "availableModels empty"}
)
assert (
    mapped_uninit.status,
    mapped_uninit.code,
    mapped_uninit.worker_code,
    mapped_uninit.retryable,
    mapped_uninit.failoverable,
) == (502, "gemini_inference_invalid_output", "acp_models_uninitialized", True, True)

# acp_builtin_tool_denied -> 502 retryable=True, failoverable=False
mapped_denied = native.mapCragWorkerError(
    502, {"code": "acp_builtin_tool_denied", "error": "built-in tool blocked"}
)
assert (
    mapped_denied.status,
    mapped_denied.code,
    mapped_denied.worker_code,
    mapped_denied.retryable,
    mapped_denied.failoverable,
) == (502, "gemini_inference_invalid_output", "acp_builtin_tool_denied", True, False)

# conversation_not_found / resume_not_found / mcp_slot_not_found -> 404 gemini_invalid_request non-retryable
for nf_code in ("conversation_not_found", "resume_not_found", "mcp_slot_not_found"):
    mapped_nf = native.mapCragWorkerError(404, {"code": nf_code, "error": nf_code})
    assert (mapped_nf.status, mapped_nf.code, mapped_nf.retryable, mapped_nf.failoverable) == (
        404,
        "gemini_invalid_request",
        False,
        False,
    )

# #2436: prompt_part_too_long forwards strict safe-int (limit, actual) from top-level or nested error,
# rejecting bools, floats, unsafe ints, partial pairs, and non-prompt_part_too_long codes.
mapped_ppl_top = native.mapCragWorkerError(
    400,
    {
        "code": "prompt_part_too_long",
        "error": "prompt exceeds limit",
        "limit": 190000,
        "actual": 196215,
    },
)
assert (mapped_ppl_top.status, mapped_ppl_top.code, mapped_ppl_top.worker_code) == (
    400,
    "gemini_invalid_request",
    "prompt_part_too_long",
)
assert (mapped_ppl_top.limit, mapped_ppl_top.actual) == (190000, 196215)

mapped_ppl_nested = native.mapCragWorkerError(
    400,
    {
        "error": {
            "code": "prompt_part_too_long",
            "message": "nested prompt exceeds limit",
            "limit": 190000,
            "actual": 196215,
        }
    },
)
assert (mapped_ppl_nested.limit, mapped_ppl_nested.actual) == (190000, 196215)

for bad_bounds_payload in (
    {"code": "prompt_part_too_long", "error": "bool limit", "limit": True, "actual": 196215},
    {"code": "prompt_part_too_long", "error": "bool actual", "limit": 190000, "actual": False},
    {"code": "prompt_part_too_long", "error": "float", "limit": 190000.0, "actual": 196215},
    {"code": "prompt_part_too_long", "error": "partial", "limit": 190000},
    {"code": "prompt_part_too_long", "error": "unsafe", "limit": 190000, "actual": 2**53},
    {"code": "invalid_messages", "error": "wrong code", "limit": 190000, "actual": 196215},
):
    bad_mapped = native.mapCragWorkerError(400, bad_bounds_payload)
    assert (bad_mapped.limit, bad_mapped.actual) == (None, None), bad_bounds_payload

# Verify real scripts/gemini-host.py Host._emit_json_error + ControlHandler.send_json_error JSON bytes.
host_spec = spec_from_file_location("gemini_host_mod_2436", ROOT / "scripts/gemini-host.py")
host_mod = module_from_spec(host_spec)
host_spec.loader.exec_module(host_mod)


def _capture_host_error(**emit_kwargs):
    ch = host_mod.ControlHandler.__new__(host_mod.ControlHandler)
    ch._headers_sent = False
    ch.wfile = _io.BytesIO()
    ch.send_response = lambda _status: None
    ch.send_header = lambda _k, _v: None
    ch.end_headers = lambda: None
    host_mod.Host._emit_json_error(ch, 400, "gemini_invalid_request", "too long", **emit_kwargs)
    return json.loads(ch.wfile.getvalue().decode("utf-8"))


emitted_ok = _capture_host_error(
    worker_code="prompt_part_too_long",
    retryable=False,
    failoverable=False,
    limit=190000,
    actual=196215,
)
assert emitted_ok["worker_code"] == "prompt_part_too_long"
assert emitted_ok["limit"] == 190000
assert emitted_ok["actual"] == 196215
assert type(emitted_ok["limit"]) is int and type(emitted_ok["actual"]) is int

for bad_emit in (
    {"limit": True, "actual": 196215},
    {"limit": 190000, "actual": False},
    {"limit": 190000, "actual": None},
    {"limit": 190000, "actual": 2**53},
):
    emitted_bad = _capture_host_error(worker_code="prompt_part_too_long", **bad_emit)
    assert "limit" not in emitted_bad and "actual" not in emitted_bad, bad_emit

# Verify transport-reset -> *_hr1 reconnect -> cancel_infer targets *_hr1 (mid-stream AND during header wait)
# across both DaemonShard and NativeSession paths.
with tempfile.TemporaryDirectory() as _hr1_dir:
    _hr1_sock = os.path.join(_hr1_dir, "kernel.sock")
    _hr1_tok = "b" * 64
    _hr1_seen_posts = []
    _hr1_seen_cancels = []
    _hr1_stream_open = threading.Event()
    _hr1_hdr_wait_open = threading.Event()
    _hr1_release_hold = threading.Event()

    class _Hr1Handler(socketserver.StreamRequestHandler):
        def handle(self):
            req_line = self.rfile.readline().decode("ascii", "replace").strip()
            if not req_line:
                return
            hdrs = {}
            while True:
                line = self.rfile.readline()
                if line in (b"\r\n", b"\n", b""):
                    break
                k, _, v = line.decode("ascii", "replace").partition(":")
                hdrs[k.lower()] = v.strip()
            method, path, _ = req_line.split(" ", 2)
            if method == "GET" and path == "/internal/health":
                body = b'{"ready":true,"native_pid":42,"pool":{"enabled":true,"ready":true}}'
                self.wfile.write(
                    b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: "
                    + str(len(body)).encode()
                    + b"\r\nConnection: close\r\n\r\n"
                    + body
                )
                return
            length = int(hdrs.get("content-length", "0"))
            payload = json.loads(self.rfile.read(length)) if length else {}
            if method == "POST" and path.endswith("/cancel"):
                rid = payload.get("request_id")
                _hr1_seen_cancels.append((path, rid))
                if isinstance(rid, str) and rid.endswith("_hr1"):
                    _hr1_release_hold.set()
                body = b'{"cancelled":true}'
                self.wfile.write(
                    b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: "
                    + str(len(body)).encode()
                    + b"\r\nConnection: close\r\n\r\n"
                    + body
                )
                return
            if method == "POST" and path.endswith("/messages"):
                rid = payload.get("request_id")
                _hr1_seen_posts.append((path, rid))
                if not str(rid).endswith("_hr1"):
                    # Simulate transport reset after worker receives initial request_id
                    return
                if str(rid).startswith("req-hdr-wait"):
                    # Block BEFORE sending response headers until *_hr1 cancel arrives
                    _hr1_hdr_wait_open.set()
                    _hr1_release_hold.wait(timeout=3.0)
                    return
                self.wfile.write(
                    b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream; charset=utf-8\r\nConnection: close\r\n\r\n"
                )
                self.wfile.write(
                    b'data: {"candidates":[{"content":{"parts":[{"text":"chunk-1"}]}}]}\n\n'
                )
                self.wfile.flush()
                _hr1_release_hold.wait(timeout=3.0)
                return

    class _StreamCaptureHandler:
        def __init__(self):
            self._headers_sent = False
            self.chunks = []
            self.json_err = None

        def begin_sse(self):
            self._headers_sent = True

        def write_sse_chunk(self, data):
            self.chunks.append(data)
            _hr1_stream_open.set()
        def send_json_error(self, status, code=None, message=None, **_kw):
            self._headers_sent = True
            self.json_err = (status, code, message)

    _hr1_srv = UnixHTTPServer(_hr1_sock, _Hr1Handler)
    _hr1_thr = threading.Thread(target=_hr1_srv.serve_forever, daemon=True)
    _hr1_thr.start()
    _orig_check_root_hr1 = host_mod.check_root_owned
    host_mod.check_root_owned = lambda *_a: None
    try:
        _hr1_host = host_mod.Host.__new__(host_mod.Host)
        _hr1_host.lock = threading.Lock()
        _hr1_host._session_locks = {}
        _hr1_host.active_infers = {}
        _hr1_host.daemon_shards = {}
        _hr1_host.native_sessions = {}
        _hr1_host.runtime_policy = {"daemon_fault_isolation": True, "accounts_per_daemon": 25}
        _hr1_host._expose_direct_socket = lambda _w: None
        _hr1_host._clear_shard_fault = lambda _sid: None
        _hr1_host._redact_bytes = lambda b, _c: b
        _hr1_host._emit_json_error = lambda h, status, code, msg, **_kw: h.send_json_error(status, code, msg)

        # 1) DaemonShard: transport reset -> *_hr1 SSE stream -> cancel_infer cancels *_hr1
        _shard = host_mod.CragDaemonShard.__new__(host_mod.CragDaemonShard)
        _shard.host = _hr1_host
        _shard.shard_id = "s0-test"
        _shard.native_dir = Path(_hr1_dir)
        _shard.native_token = _hr1_tok
        _shard._ever_ready = True
        _shard._health_failures = 0
        _shard._last_health = {"ok": True, "ready": True}
        _shard.is_alive = lambda: True
        _shard.is_severely_unhealthy = lambda: False
        _shard.read_exit_detail = lambda: None
        _shard.health = lambda timeout=0.5: {"ok": True, "ready": True}
        _hr1_host._use_sharded_daemon = lambda: True
        _hr1_host._acquire_shard_for_account = lambda _ctx: (_shard, "s0-test")

        def _run_cancel_case(env_id, outer_req_id, wait_evt):
            _hr1_seen_posts.clear()
            _hr1_seen_cancels.clear()
            _hr1_stream_open.clear()
            _hr1_hdr_wait_open.clear()
            _hr1_release_hold.clear()
            entry = {
                "request_id": outer_req_id,
                "cancel_event": threading.Event(),
                "cancel_fn": None,
            }
            _hr1_host.active_infers[env_id] = {outer_req_id: entry}
            ctx = {
                "identifier": env_id,
                "entry": entry,
                "auth": ((), b""),
                "model": "gemini-test",
                "request_id": outer_req_id,
                "native_body": {
                    "model": "gemini-test",
                    "contents": [{"role": "user", "parts": [{"text": "hi"}]}],
                },
            }
            cap = _StreamCaptureHandler()
            out = []
            t = threading.Thread(
                target=lambda: out.append(_hr1_host._stream_native_infer(ctx, cap)),
                daemon=True,
            )
            t.start()
            assert wait_evt.wait(timeout=3.0), f"stream did not reach target phase for {outer_req_id}"
            t0 = time.monotonic()
            assert _hr1_host.cancel_infer(env_id, outer_req_id) is True
            t.join(timeout=2.0)
            elapsed = time.monotonic() - t0
            assert not t.is_alive(), f"_stream_native_infer hung after cancel_infer ({outer_req_id})"
            assert elapsed < 1.5, f"cancel took too long ({elapsed:.3f}s)"
            assert out == [("cancelled", "gemini_inference_cancelled")], out
            return list(_hr1_seen_posts), list(_hr1_seen_cancels), cap

        posts_1, cancels_1, cap_1 = _run_cancel_case("acc1", "req-retry-shard", _hr1_stream_open)
        assert [r for _, r in posts_1] == ["req-retry-shard", "req-retry-shard_hr1"], posts_1
        assert cancels_1 == [
            ("/internal/v1/accounts/acc1/cancel", "req-retry-shard"),
            ("/internal/v1/accounts/acc1/cancel", "req-retry-shard_hr1"),
        ], cancels_1
        assert len(cap_1.chunks) == 1

        # 2) DaemonShard header-wait phase: transport reset -> *_hr1 blocked before headers -> cancel_infer cancels *_hr1
        posts_2, cancels_2, cap_2 = _run_cancel_case("acc1", "req-hdr-wait", _hr1_hdr_wait_open)
        assert [r for _, r in posts_2] == ["req-hdr-wait", "req-hdr-wait_hr1"], posts_2
        assert cancels_2 == [
            ("/internal/v1/accounts/acc1/cancel", "req-hdr-wait"),
            ("/internal/v1/accounts/acc1/cancel", "req-hdr-wait_hr1"),
        ], cancels_2
        assert cap_2.json_err[0] == 499 and cap_2.json_err[1] == "gemini_inference_cancelled", cap_2.json_err

        # 3) Resident NativeSession: transport reset -> *_hr1 SSE stream -> cancel_infer cancels *_hr1
        _sess = host_mod.NativeSession.__new__(host_mod.NativeSession)
        _sess.host = _hr1_host
        _sess.native_dir = Path(_hr1_dir)
        _sess.native_token = _hr1_tok
        _sess.model = "gemini-test"
        _sess.native_diagnostic = None
        _sess._ever_ready = True
        _sess._health_failures = 0
        _sess._last_health = {"ok": True, "ready": True}
        _sess.is_alive = lambda: True
        _sess.is_severely_unhealthy = lambda: False
        _sess.read_exit_detail = lambda: None
        _sess.health = lambda timeout=0.5: {"ok": True, "ready": True}
        _hr1_host._use_sharded_daemon = lambda: False
        _hr1_host._acquire_native_session = lambda _ctx: _sess

        posts_3, cancels_3, cap_3 = _run_cancel_case("acc1", "req-retry-sess", _hr1_stream_open)
        assert [r for _, r in posts_3] == ["req-retry-sess", "req-retry-sess_hr1"], posts_3
        assert cancels_3 == [
            ("/internal/v1/cancel", "req-retry-sess"),
            ("/internal/v1/cancel", "req-retry-sess_hr1"),
        ], cancels_3
        assert len(cap_3.chunks) == 1

        # 4) NativeSession diagnostic header-wait loop: transport reset -> *_hr1 blocked before headers -> cancel_infer cancels *_hr1
        class _NullDiag:
            def poll(self, *, final=False):
                return None

            def clear_advisory(self):
                pass

        _sess.native_diagnostic = _NullDiag()
        posts_4, cancels_4, cap_4 = _run_cancel_case("acc1", "req-hdr-wait-sess", _hr1_hdr_wait_open)
        assert [r for _, r in posts_4] == ["req-hdr-wait-sess", "req-hdr-wait-sess_hr1"], posts_4
        assert cancels_4 == [
            ("/internal/v1/cancel", "req-hdr-wait-sess"),
            ("/internal/v1/cancel", "req-hdr-wait-sess_hr1"),
        ], cancels_4
        assert cap_4.json_err[0] == 499 and cap_4.json_err[1] == "gemini_inference_cancelled", cap_4.json_err
    finally:
        host_mod.check_root_owned = _orig_check_root_hr1
        _hr1_srv.shutdown()
        _hr1_srv.server_close()

print(
    "Native worker fixture: health, streaming, cancel, error mapping, pool concurrency, SSE completion and usage PASS"
)
