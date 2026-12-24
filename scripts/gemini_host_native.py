"""Bounded client for one CRAGGemini native-worker text turn."""

import fcntl
import json
import os
import re
import select
import signal
import socket
import stat
import struct
import subprocess
import sys
import threading
import time
from http.client import HTTPException, HTTPResponse
from pathlib import Path
from urllib.parse import parse_qsl, quote, unquote, urlsplit

MAX_BODY = 64 * 1024 * 1024
MAX_FRAME = 2 * 1024 * 1024
MAX_SSE = 16 * 1024 * 1024
MAX_TEXT = 16 * 1024
MAX_RESULT = 64 * 1024
TURN_TIMEOUT = 305
TOKEN = re.compile(r"[!-~]{24,4096}\Z")
MODEL = re.compile(r"[a-z0-9][a-z0-9._-]{0,99}\Z")
REQUEST_ID = re.compile(r"[A-Za-z0-9][A-Za-z0-9._-]{0,127}\Z")
CONV_ID = re.compile(r"[A-Za-z0-9][A-Za-z0-9._-]{0,127}\Z")
ACCOUNT_ID = re.compile(r"[A-Za-z0-9][A-Za-z0-9._-]{0,63}\Z")
VALID_WIRE_PROTOCOLS = frozenset(
    {"raw", "gemini", "anthropic", "openai-responses", "openai-chat"}
)
_CUSTOM_AGENT_PROFILE_RE = re.compile(r"\A[a-z0-9][a-z0-9_-]{0,63}\Z")
# Shared vectors: test/fixtures/gemini-custom-agent-profile-golden.json (aliases mean "default agent").
_CUSTOM_AGENT_RESERVED_NAMES = frozenset(
    {
        "all",
        "default",
        "coordinator",
        "zero",
        "general",
        "software",
        "terminal",
        "shell",
        "coding",
    }
)
_CUSTOM_AGENT_FORBIDDEN_TOKENS = (
    "crag",
    "claude",
    "anthropic",
    "codex",
    "openai",
    "chatgpt",
    "gpt-",
    "gpt4",
    "gpt5",
    "cursor",
    "cline",
    "windsurf",
    "copilot",
    "aider",
    "deepseek",
    "kimi",
    "qwen",
    "minimax",
    "grok",
    "mistral",
    "llama",
    "workbuddy",
    "opencode",
    "openclaw",
    "roocode",
    "kilocode",
)


def _valid_custom_agent_profile(value):
    if not isinstance(value, str):
        return False
    slug = value.strip()
    if not _CUSTOM_AGENT_PROFILE_RE.fullmatch(slug):
        return False
    if slug in _CUSTOM_AGENT_RESERVED_NAMES or slug.startswith("coordinator-"):
        return False
    return not any(tok in slug for tok in _CUSTOM_AGENT_FORBIDDEN_TOKENS)
MAX_WORKER_STDERR = 4096
LAUNCHER_EXIT_FILE = "launcher-exit"
LAUNCHER_EXIT_REASONS = frozenset(
    {
        "invalid_config",
        "license_error",
        "bind_failed",
    }
)
LAUNCHER_EXIT = re.compile(
    rb"(craggemini|agy) (-?[0-9]{1,3})(?: ([a-z][a-z0-9_]{0,31}))?\n"
)
ELIGIBILITY_LOG_FILE = "cli-diagnostic"
ADVISORY_DIAGNOSTIC_CODES = frozenset({"gemini_client_unsupported"})
PG_BOOTSTRAP_FILE = ".pg-env.json"
PG_URL_ENV = "CRAGGEMINI_PG_URL"
PG_NAMESPACE_ENV = "CRAGGEMINI_PG_NAMESPACE"
ALT_PG_URL_ENV = "VM2API_GEMINI_PG_URL"
ALT_PG_NAMESPACE_ENV = "VM2API_GEMINI_PG_NAMESPACE"
_ALL_PG_ENV_KEYS = (
    PG_URL_ENV,
    PG_NAMESPACE_ENV,
    ALT_PG_URL_ENV,
    ALT_PG_NAMESPACE_ENV,
)
_SAFE_PG_QUERY_KEYS = frozenset(
    {
        "application_name",
        "options",
        "connect_timeout",
        "keepalives",
        "keepalives_idle",
        "keepalives_interval",
        "keepalives_retries",
        "tcp_user_timeout",
        "target_session_attrs",
    }
)


def poll_diagnostic(diagnostic, *, final=False, include_advisory=True):
    if diagnostic is None:
        return None
    if not include_advisory:
        try:
            code = diagnostic.poll(final=final, include_advisory=False)
        except TypeError:
            code = diagnostic.poll(final=final)
        return None if code in ADVISORY_DIAGNOSTIC_CODES else code
    return diagnostic.poll(final=final)


def poll_diagnostic_url(diagnostic, *, final=False):
    if diagnostic is None:
        return None
    fn = getattr(diagnostic, "poll_url", None)
    if callable(fn):
        return fn(final=final)
    return getattr(diagnostic, "validation_url", None)


class EligibilityDiagnostic:
    """One run's bounded CLI stream, independent of the host request loop."""

    def __init__(self, directory, uid):
        path = directory / ELIGIBILITY_LOG_FILE
        os.mkfifo(path, 0o600)
        os.chown(path, uid, uid)
        self.descriptor = os.open(path, os.O_RDWR | os.O_NONBLOCK | os.O_NOFOLLOW)
        self.pending = bytearray()
        self._url_window = bytearray()
        self.discard_line = False
        self.code = None
        self.validation_url = None
        self._stop = threading.Event()
        self._lock = threading.Lock()
        self._snapshot_requested = threading.Event()
        self._snapshot_ready = threading.Event()
        self._thread = threading.Thread(
            target=self._drain, name="gemini-cli-diagnostic", daemon=True
        )
        try:
            self._thread.start()
        except BaseException:
            os.close(self.descriptor)
            self.descriptor = None
            raise

    def _consume(self, chunk):
        url_window = getattr(self, "_url_window", None)
        if url_window is None:
            url_window = bytearray()
            self._url_window = url_window
        url_window.extend(chunk)
        if len(url_window) > 16384:
            del url_window[:-16384]
        if b"google.com/" in url_window or b"forms.gle/" in url_window:
            found_url = _extract_action_url_from_log_text(
                url_window.decode("utf-8", "replace")
            )
            if found_url:
                with self._lock:
                    self.validation_url = found_url
        for piece in chunk.splitlines(keepends=True):
            ended = piece.endswith(b"\n")
            if not self.discard_line:
                if len(self.pending) + len(piece) > 4096:
                    self.pending.clear()
                    self.discard_line = True
                else:
                    self.pending.extend(piece)
            if ended:
                if not self.discard_line:
                    if re.fullmatch(
                        rb"W[0-9]{4} [0-9:. ]+ [0-9]+ server_oauth\.go:[0-9]+\] "
                        rb"Account ineligible: [^\r\n]{0,256}not eligible for Antigravity, "
                        rb"because it is not currently available in your location\.\r?\n",
                        self.pending,
                    ):
                        with self._lock:
                            self.code = "gemini_location_unsupported"
                    elif re.fullmatch(
                        rb"W[0-9]{4} [0-9:. ]+ [0-9]+ server_oauth\.go:[0-9]+\] "
                        rb"Account ineligible: [^\r\n]{0,256}[Vv]erify your account[^\r\n]{0,256}\r?\n",
                        self.pending,
                    ):
                        with self._lock:
                            self.code = "gemini_account_verification_required"
                    elif re.fullmatch(
                        rb"W[0-9]{4} [0-9:. ]+ [0-9]+ server_oauth\.go:[0-9]+\] "
                        rb"Account ineligible: [^\r\n]{0,256}(?:UNSUPPORTED_CLIENT|[Uu]nsupported client|client[^\r\n]{0,64}not supported)[^\r\n]{0,256}\r?\n",
                        self.pending,
                    ):
                        with self._lock:
                            self.code = "gemini_client_unsupported"
                    elif re.fullmatch(
                        rb"W[0-9]{4} [0-9:. ]+ [0-9]+ server_oauth\.go:[0-9]+\] "
                        rb"Account ineligible: [^\r\n]{1,512}\r?\n",
                        self.pending,
                    ):
                        with self._lock:
                            if self.code is None:
                                self.code = "gemini_account_ineligible"
                self.pending.clear()
                self.discard_line = False

    def _drain(self):
        descriptor = self.descriptor
        try:
            while not self._stop.is_set():
                readable, _, _ = select.select([descriptor], [], [], 0.1)
                if not readable:
                    if self._snapshot_requested.is_set():
                        self._snapshot_requested.clear()
                        self._snapshot_ready.set()
                    continue
                # Limit each batch so a continuous writer cannot starve shutdown.
                remaining = 64 * 1024
                while remaining and not self._stop.is_set():
                    try:
                        chunk = os.read(descriptor, min(4096, remaining))
                    except BlockingIOError:
                        break
                    if not chunk:
                        break
                    remaining -= len(chunk)
                    self._consume(chunk)
                if remaining and self._snapshot_requested.is_set():
                    self._snapshot_requested.clear()
                    self._snapshot_ready.set()
        finally:
            os.close(descriptor)
            self._snapshot_ready.set()

    def poll(self, *, final=False, include_advisory=True):
        with self._lock:
            code = self.code
        if final and code is None and self.descriptor is not None:
            # Do not miss a terminal line already queued as the child exits.
            self._snapshot_ready.clear()
            self._snapshot_requested.set()
            self._snapshot_ready.wait(timeout=0.25)
        with self._lock:
            code = self.code
        if not include_advisory and code in ADVISORY_DIAGNOSTIC_CODES:
            return None
        return code

    def poll_url(self, *, final=False):
        with self._lock:
            url = getattr(self, "validation_url", None)
        if final and url is None and getattr(self, "descriptor", None) is not None:
            self._snapshot_ready.clear()
            self._snapshot_requested.set()
            self._snapshot_ready.wait(timeout=0.25)
            with self._lock:
                url = getattr(self, "validation_url", None)
        return url

    def clear_advisory(self):
        with self._lock:
            if self.code in ADVISORY_DIAGNOSTIC_CODES:
                self.code = None

    def close(self):
        if self.descriptor is None:
            return
        self._stop.set()
        self._thread.join(timeout=2)
        if self._thread.is_alive():
            raise RuntimeError("Gemini diagnostic drainer did not stop")
        # The reader owns the descriptor until it exits; never race fd reuse.
        self.descriptor = None
        self.pending.clear()


_GOOGLE_VALIDATION_URL_RE = re.compile(
    r"https://accounts\.google\.com/[A-Za-z0-9._~:/?\[\]@!$&'()*+,;=%-]{1,2000}\Z"
)
_GOOGLE_APPEAL_URL_RE = re.compile(
    r"https://(?:forms\.gle/[A-Za-z0-9_-]{6,64}|support\.google\.com/[A-Za-z0-9._~:/?\[\]@!$&'()*+,;=%-]{1,1800})\Z"
)
_SAFE_UPSTREAM_REASON_RE = re.compile(r"[A-Z][A-Z0-9_]{1,63}\Z")
_SECRET_TOKEN_RE = re.compile(
    r"(?:Bearer\s+\S+|ya29\.[A-Za-z0-9._-]+|AIza[0-9A-Za-z_-]{20,}|1//[A-Za-z0-9._-]{20,}|postgres(?:ql)?://[^\s\"'<>]+)",
    re.IGNORECASE,
)


_FORBIDDEN_ACTION_QUERY_KEYS = frozenset(
    {
        "code",
        "access_token",
        "refresh_token",
        "id_token",
        "client_secret",
        "password",
        "token",
        "oauth_token",
        "redirect_uri",
        "redirect",
        "redirect_url",
        "return_to",
        "next",
        "dest",
        "destination",
        "url",
        "target",
        "callback",
        "post_logout_redirect_uri",
    }
)
_LOG_JSON_ACTION_URL_RE = re.compile(
    r'(?:\\)?"(?:validation_url|validationUrl|verification_url|verificationUrl|appeal_url|appealUrl)(?:\\)?"\s*:\s*(?:\\)?"([^"\r\n]+?)(?:\\)?"'
)
_LOG_BARE_ACTION_URL_RE = re.compile(
    r"https://(?:accounts\.google\.com|support\.google\.com|forms\.gle)/(?:\\u00[0-9a-fA-F]{2}|\\/|[^\s\"'<>\\])+"
)


def _is_google_continue_host(host):
    h = (host or "").lower()
    return h == "google.com" or h.endswith(".google.com") or h.endswith(".google")


def _safe_google_action_url(value):
    if not isinstance(value, str) or len(value) > 2048:
        return None
    candidate = value.strip()
    if (
        not candidate
        or "#" in candidate
        or any(ch.isspace() or ord(ch) <= 0x1F or ord(ch) == 0x7F for ch in candidate)
        or _SECRET_TOKEN_RE.search(candidate)
    ):
        return None
    if not (_GOOGLE_VALIDATION_URL_RE.fullmatch(candidate) or _GOOGLE_APPEAL_URL_RE.fullmatch(candidate)):
        return None
    try:
        parsed = urlsplit(candidate)
    except ValueError:
        return None
    if (
        parsed.scheme != "https"
        or not parsed.netloc
        or "@" in parsed.netloc
        or ":" in parsed.netloc
        or parsed.username
        or parsed.password
        or parsed.port is not None
        or parsed.fragment
        or parsed.path.startswith("/o/oauth2/")
    ):
        return None
    for key, val in parse_qsl(parsed.query, keep_blank_values=True):
        lower_key = key.lower()
        if lower_key in _FORBIDDEN_ACTION_QUERY_KEYS:
            return None
        if lower_key in ("continue", "followup"):
            try:
                sub = urlsplit(val)
            except ValueError:
                return None
            if (
                sub.scheme != "https"
                or not sub.netloc
                or "@" in sub.netloc
                or ":" in sub.netloc
                or not _is_google_continue_host(sub.hostname)
            ):
                return None
    return candidate


def _unescape_log_url(raw):
    if not isinstance(raw, str):
        return ""
    return (
        raw.replace(r"\u0026", "&")
        .replace(r"\u003d", "=")
        .replace(r"\/", "/")
        .replace(r"\"", '"')
        .rstrip("\\")
        .strip()
    )


def _extract_action_url_from_log_text(raw_text):
    if not isinstance(raw_text, str) or not raw_text:
        return None
    best_validation = None
    best_appeal = None
    for pattern in (_LOG_JSON_ACTION_URL_RE, _LOG_BARE_ACTION_URL_RE):
        for m in pattern.finditer(raw_text):
            safe = _safe_google_action_url(_unescape_log_url(m.group(1 if pattern is _LOG_JSON_ACTION_URL_RE else 0)))
            if not safe:
                continue
            if safe.startswith("https://accounts.google.com/"):
                best_validation = safe
            elif best_appeal is None or not safe.startswith("https://accounts.google.com/"):
                best_appeal = safe
    return best_validation or best_appeal


def _normalize_upstream_reason(value):
    if not isinstance(value, str):
        return None
    token = value.strip().upper()
    return token if _SAFE_UPSTREAM_REASON_RE.fullmatch(token) else None


def _sanitize_error_detail(value, limit=300):
    if not isinstance(value, str):
        return None
    cleaned = _SECRET_TOKEN_RE.sub("[redacted]", value)
    cleaned = re.sub(r"[\x00-\x1f\x7f]+", " ", cleaned)
    cleaned = re.sub(r"\s+", " ", cleaned).strip()
    if not cleaned:
        return None
    return cleaned[:limit]


_MAX_SAFE_INT = 2**53 - 1


def _is_safe_int(value):
    return type(value) is int and -_MAX_SAFE_INT <= value <= _MAX_SAFE_INT


def _prompt_part_bounds(payload):
    if not isinstance(payload, dict):
        return None, None
    nested = payload.get("error") if isinstance(payload.get("error"), dict) else {}
    for src in (payload, nested):
        limit = src.get("limit")
        actual = src.get("actual")
        if _is_safe_int(limit) and _is_safe_int(actual):
            return limit, actual
    return None, None


class NativeFailure(Exception):
    def __init__(
        self,
        code,
        status=None,
        message=None,
        retry_after_ms=None,
        upstream_reason=None,
        content_rejected=False,
        *,
        worker_code=None,
        retryable=None,
        failoverable=None,
        upstream_status=None,
        upstream_status_source=None,
        quota_reset=None,
        validation_url=None,
        limit=None,
        actual=None,
    ):
        super().__init__(message or code)
        self.code = code
        self.status = status
        self.message = message
        self.retry_after_ms = retry_after_ms
        self.upstream_reason = upstream_reason
        self.content_rejected = bool(content_rejected)
        self.worker_code = worker_code
        self.retryable = retryable if isinstance(retryable, bool) else None
        self.failoverable = failoverable if isinstance(failoverable, bool) else None
        self.upstream_status = upstream_status
        self.observed_status = upstream_status
        self.upstream_status_source = upstream_status_source
        self.quota_reset = quota_reset
        self.validation_url = _safe_google_action_url(validation_url)
        if _is_safe_int(limit) and _is_safe_int(actual):
            self.limit = limit
            self.actual = actual
        else:
            self.limit = None
            self.actual = None


def _object(pairs):
    result = dict(pairs)
    if len(result) != len(pairs):
        raise ValueError("duplicate JSON key")
    return result


def _integer(value):
    return value if type(value) is int and 0 <= value <= 2**31 - 1 else 0


def parse_sse(frames):
    text = []
    usage = {}
    total_bytes = 0
    saw_finish = False
    for frame in frames:
        total_bytes += len(frame)
        if total_bytes > MAX_SSE or len(frame) > MAX_FRAME:
            raise NativeFailure("gemini_inference_output_limit")
        data = []
        for line in frame.replace(b"\r\n", b"\n").split(b"\n"):
            if not line or line.startswith(b":"):
                continue
            field, _, value = line.partition(b":")
            if field == b"event" and value.lstrip() == b"error":
                raise NativeFailure("gemini_inference_failed")
            if field == b"data":
                data.append(value[1:] if value.startswith(b" ") else value)
        if not data:
            continue
        try:
            payload = json.loads(
                b"\n".join(data).decode("utf-8"), object_pairs_hook=_object
            )
        except (UnicodeDecodeError, ValueError, RecursionError):
            raise NativeFailure("gemini_inference_invalid_output") from None
        if not isinstance(payload, dict) or "error" in payload:
            raise NativeFailure("gemini_inference_invalid_output")
        # The worker forwards raw SSE from both Gemini and Code Assist.
        response = payload.get("response", payload)
        if not isinstance(response, dict) or "error" in response:
            raise NativeFailure("gemini_inference_invalid_output")
        candidates = response.get("candidates", [])
        if not isinstance(candidates, list):
            raise NativeFailure("gemini_inference_invalid_output")
        for candidate in candidates:
            if not isinstance(candidate, dict):
                raise NativeFailure("gemini_inference_invalid_output")
            content = candidate.get("content", {})
            parts = content.get("parts", []) if isinstance(content, dict) else []
            if not isinstance(parts, list):
                raise NativeFailure("gemini_inference_invalid_output")
            for part in parts:
                if not isinstance(part, dict):
                    raise NativeFailure("gemini_inference_invalid_output")
                value = part.get("text")
                if value is not None:
                    if not isinstance(value, str):
                        raise NativeFailure("gemini_inference_invalid_output")
                    text.append(value)
            finish = candidate.get("finishReason")
            if finish not in (None, "", "FINISH_REASON_UNSPECIFIED"):
                saw_finish = finish in ("STOP", "MAX_TOKENS")
        metadata = response.get("usageMetadata")
        if isinstance(metadata, dict):
            input_tokens = _integer(metadata.get("promptTokenCount"))
            cached = min(
                input_tokens, _integer(metadata.get("cachedContentTokenCount"))
            )
            output_tokens = _integer(metadata.get("candidatesTokenCount"))
            thinking = _integer(metadata.get("thoughtsTokenCount"))
            total = _integer(metadata.get("totalTokenCount"))
            usage = {
                "input_tokens": input_tokens - cached,
                "output_tokens": output_tokens + thinking,
                "cache_read_tokens": cached,
                "total_tokens": total or input_tokens + output_tokens + thinking,
            }
    response_text = "".join(text)
    if not saw_finish or not response_text.strip():
        raise NativeFailure("gemini_inference_invalid_output")
    if len(response_text.encode("utf-8")) > MAX_TEXT:
        raise NativeFailure("gemini_inference_output_limit")
    return {
        "state": "completed",
        "text": response_text,
        **({"usage": usage} if usage else {}),
    }


class _UnixHTTPConnection:
    def __init__(self, path, timeout, *, keep_alive=False, sock=None):
        self.path = path
        self.timeout = timeout
        self.keep_alive = keep_alive
        self.sock = sock
        self.sent = False
        self._aborted = False

    def request(self, method, path, headers, body):
        if self._aborted:
            raise OSError("connection aborted")
        if self.sock is None:
            sock = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
            sock.settimeout(self.timeout)
            try:
                sock.connect(self.path)
            except BaseException:
                sock.close()
                raise
            self.sock = sock
        else:
            self.sock.settimeout(self.timeout)
        if self._aborted:
            self.close()
            raise OSError("connection aborted")
        conn_hdr = "Connection: keep-alive" if self.keep_alive else "Connection: close"
        lines = [f"{method} {path} HTTP/1.1", "Host: localhost"]
        lines.extend(f"{key}: {value}" for key, value in headers.items())
        lines.extend((conn_hdr, "", ""))
        self.sent = True
        self.sock.sendall("\r\n".join(lines).encode("ascii") + body)
        if self._aborted:
            self.abort()
            raise OSError("connection aborted")
        return HTTPResponse(self.sock)

    def detach(self):
        sock = self.sock
        self.sock = None
        return sock

    def close(self):
        if self.sock:
            try:
                self.sock.close()
            except OSError:
                pass
            self.sock = None


    def abort(self):
        self._aborted = True
        sock = self.sock
        if sock is not None:
            try:
                sock.shutdown(socket.SHUT_RDWR)
            except OSError:
                pass


CONTROL_CONN_POOL_MAX_PER_PATH = 8
CONTROL_CONN_POOL_MAX_IDLE_GLOBAL = 128
CONTROL_CONN_POOL_IDLE_TTL = 30.0


class _UnixConnectionPool:
    """Thread-safe HTTP/1.1 keep-alive pool for short JSON control calls to craggemini."""

    def __init__(
        self,
        max_per_path=CONTROL_CONN_POOL_MAX_PER_PATH,
        max_idle_global=CONTROL_CONN_POOL_MAX_IDLE_GLOBAL,
        idle_ttl=CONTROL_CONN_POOL_IDLE_TTL,
    ):
        self._lock = threading.Lock()
        self._idle = {}
        self._max_per_path = max_per_path
        self._max_idle_global = max_idle_global
        self._idle_ttl = idle_ttl

    def _close_sock(self, sock):
        try:
            sock.close()
        except OSError:
            pass

    def _sweep_idle_locked(self, now_t):
        for path, bucket in list(self._idle.items()):
            kept = []
            for sock, stored_at in bucket:
                if now_t - stored_at <= self._idle_ttl:
                    kept.append((sock, stored_at))
                else:
                    self._close_sock(sock)
            if kept:
                self._idle[path] = kept
            else:
                self._idle.pop(path, None)

    def _enforce_global_cap_locked(self):
        entries = []
        for path, bucket in self._idle.items():
            for sock, stored_at in bucket:
                entries.append((stored_at, path, sock))
        excess = len(entries) - self._max_idle_global
        if excess <= 0:
            return
        entries.sort(key=lambda item: item[0])
        for _, _, sock in entries[:excess]:
            self._close_sock(sock)
        kept = entries[excess:]
        rebuilt = {}
        for stored_at, path, sock in kept:
            rebuilt.setdefault(path, []).append((sock, stored_at))
        self._idle = rebuilt

    def acquire(self, path):
        now_t = time.monotonic()
        with self._lock:
            self._sweep_idle_locked(now_t)
            bucket = self._idle.get(path)
            while bucket:
                sock, stored_at = bucket.pop()
                if now_t - stored_at <= self._idle_ttl:
                    if not bucket:
                        self._idle.pop(path, None)
                    return sock
                self._close_sock(sock)
            if bucket is not None and not bucket:
                self._idle.pop(path, None)
        return None

    def release(self, path, sock):
        if sock is None:
            return
        now_t = time.monotonic()
        with self._lock:
            self._sweep_idle_locked(now_t)
            bucket = self._idle.setdefault(path, [])
            if len(bucket) >= self._max_per_path:
                self._close_sock(sock)
                return
            bucket.append((sock, now_t))
            self._enforce_global_cap_locked()


_CONTROL_CONN_POOL = _UnixConnectionPool()


def _pooled_unix_json_exchange(socket_path, method, path, headers, body, timeout, max_bytes):
    reused_sock = _CONTROL_CONN_POOL.acquire(socket_path)
    for attempt in range(2):
        sock = reused_sock if attempt == 0 else None
        conn = _UnixHTTPConnection(socket_path, timeout, keep_alive=True, sock=sock)
        try:
            response = conn.request(method, path, headers, body)
            response.begin()
            raw = response.read(max_bytes + 1)
            can_reuse = (
                not response.will_close
                and len(raw) <= max_bytes
                and response.isclosed()
            )
            if can_reuse:
                _CONTROL_CONN_POOL.release(socket_path, conn.detach())
            else:
                conn.close()
            return response.status, raw
        except (OSError, HTTPException, ValueError):
            conn.close()
            if attempt == 0 and reused_sock is not None:
                continue
            raise


def worker_status(socket_path, token, timeout=0.5):
    try:
        status, raw = _pooled_unix_json_exchange(
            socket_path,
            "GET",
            "/internal/health",
            {"X-Kin-Internal-Token": token},
            b"",
            timeout,
            64 * 1024,
        )
        if status != 200 or len(raw) > 64 * 1024:
            return None
        data = json.loads(raw, object_pairs_hook=_object)
        return data if isinstance(data, dict) else None
    except (OSError, HTTPException, ValueError, RecursionError):
        return None


def worker_json_request(
    socket_path, token, method, path, body_obj=None, timeout=5.0
):
    if (
        not isinstance(socket_path, str)
        or not os.path.isabs(socket_path)
        or not isinstance(token, str)
        or not TOKEN.fullmatch(token)
        or method not in ("GET", "POST", "PUT", "DELETE")
        or not isinstance(path, str)
        or not path.startswith("/internal/")
    ):
        return 0, None
    body = (
        json.dumps(body_obj, ensure_ascii=False, separators=(",", ":")).encode("utf-8")
        if body_obj is not None
        else b""
    )
    headers = {"X-Kin-Internal-Token": token}
    if body:
        headers["Content-Type"] = "application/json"
        headers["Content-Length"] = str(len(body))
    try:
        status, raw = _pooled_unix_json_exchange(
            socket_path, method, path, headers, body, timeout, 256 * 1024
        )
        if len(raw) > 256 * 1024:
            return status, None
        data = json.loads(raw, object_pairs_hook=_object) if raw else {}
        return status, data if isinstance(data, dict) else None
    except (OSError, HTTPException, ValueError, RecursionError):
        return 0, None


def cancel_worker_request(
    socket_path, token, request_id, timeout=2.0, *, account_id=None
):
    if not isinstance(request_id, str) or not REQUEST_ID.fullmatch(request_id):
        return False
    if account_id is not None:
        if not isinstance(account_id, str) or not ACCOUNT_ID.fullmatch(account_id):
            return False
        path = f"/internal/v1/accounts/{account_id}/cancel"
    else:
        path = "/internal/v1/cancel"
    status, data = worker_json_request(
        socket_path, token, "POST", path, {"request_id": request_id}, timeout=timeout
    )
    return status == 200 and isinstance(data, dict) and data.get("cancelled") is True


LICENSE_ERROR_CODES = frozenset(
    {
        "license_required",
        "license_expired",
        "license_not_yet_valid",
        "license_invalid",
        "license_binding_mismatch",
        "license_payload_key_mismatch",
        "license_unconfigured",
        "license_format_superseded",
        "gemini_subscription_sync_pending",
    }
)

_UPSTREAM_403_REASON_TOKENS = (
    "TOS_VIOLATION",
    "ACCOUNT_SUSPENDED",
    "ACCOUNT_INELIGIBLE",
    "SUBSCRIPTION_REQUIRED",
    "INSUFFICIENT_TIER",
    "VALIDATION_REQUIRED",
    "UNSUPPORTED_CLIENT",
    "CLIENT_NOT_ALLOWED",
    "APP_VERSION_OUTDATED",
    "UNSUPPORTED_REGION",
    "LOCATION_NOT_SUPPORTED",
    "USER_LOCATION_UNSUPPORTED",
    "GOOGLE_TOS_NOT_SUPPORTED_BY_CLIENT",
)

_GRPC_STATUS_TO_HTTP = {
    "INVALID_ARGUMENT": 400,
    "FAILED_PRECONDITION": 400,
    "OUT_OF_RANGE": 400,
    "UNAUTHENTICATED": 401,
    "PERMISSION_DENIED": 403,
    "NOT_FOUND": 404,
    "ALREADY_EXISTS": 409,
    "ABORTED": 409,
    "RESOURCE_EXHAUSTED": 429,
    "CANCELLED": 499,
    "INTERNAL": 500,
    "DATA_LOSS": 500,
    "UNIMPLEMENTED": 501,
    "UNAVAILABLE": 503,
    "DEADLINE_EXCEEDED": 504,
}

_ERROR_TYPE_TO_HTTP = {
    "invalid_request_error": 400,
    "authentication_error": 401,
    "permission_error": 403,
    "not_found_error": 404,
    "conflict_error": 409,
    "request_too_large": 413,
    "rate_limit_error": 429,
    "insufficient_quota": 429,
    "quota_error": 429,
    "overloaded_error": 503,
    "timeout_error": 504,
}

_SESSION_CONFLICT_WORKER_CODES = frozenset(
    {
        "tool_continuation_aborted",
        "tool_continuation_expired",
        "gemini_session_conflict",
        "session_conflict",
        "tool_continuation_already_settled",
        "tool_continuation_in_flight",
        "no_suspended_turn",
        "duplicate_request",
        "session_busy",
    }
)

_WORKER_INVALID_REQUEST_CODES = frozenset(
    {
        "invalid_request",
        "invalid_json",
        "invalid_envelope",
        "invalid_wire_protocol",
        "body_read",
        "invalid_request_id",
        "invalid_model",
        "model_not_compatible",
        "invalid_stream",
        "unsupported_field",
        "unsupported_parameter",
        "invalid_system_prompt",
        "invalid_system_prompt_mode",
        "invalid_crag_prompt",
        "invalid_rules_config",
        "invalid_image_request",
        "invalid_web_request",
        "invalid_tools",
        "unsupported_tool",
        "invalid_messages",
        "empty_prompt",
        "unmatched_tool_result",
        "invalid_conversation",
        "invalid_conversation_id",
        "prompt_part_too_long",
        "context_length_exceeded",
        "invalid_media",
        "unsupported_media_type",
        "gemini_invalid_request",
    }
)

_WORKER_INVALID_OUTPUT_502_CODES = frozenset(
    {
        "empty_upstream_stream",
        "acp_executor_error",
        "acp_model_unspecified",
        "acp_turn_failed",
        "acp_process_failed",
        "acp_missing_session_id",
        "upstream_size",
        "malformed_function_call",
        "unexpected_tool_call",
        "too_many_tool_calls",
        "abnormal_finish_other",
    }
)

_WORKER_BUSY_503_CODES = frozenset(
    {
        "queue_full",
        "input_busy",
        "ring_full",
    }
)

_WORKER_UNAVAILABLE_503_CODES = frozenset(
    {
        "acp_worker_draining",
        "native_unavailable",
        "kernel_stopping",
        "worker_channel_closed",
        "account_circuit_open",
        "account_pool_unavailable",
        "no_calibrated_accounts",
        "acp_spawn_failed",
        "acp_stdio_error",
        "acp_binary_unavailable",
        "acp_binary_digest_mismatch",
        "agy_binary_missing",
        "agy_binary_unconfigured",
        "slot_guard_error",
        "slot_handshake_failed",
        "slot_spawn_failed",
        "slot_shm_required",
        "slot_exe_digest_mismatch",
    }
)

_WORKER_TIMEOUT_CODES = frozenset(
    {
        "first_byte_timeout",
        "turn_timeout",
        "idle_timeout",
        "queue_timeout",
        "body_timeout",
        "control_timeout",
        "upstream_timeout",
    }
)


def _valid_http_status(val):
    return val if type(val) is int and 400 <= val <= 599 else None


def _extract_crag_error_fields(payload):
    obj = payload if isinstance(payload, dict) else {}
    nested = obj.get("error") if isinstance(obj.get("error"), dict) else None
    if nested is None and isinstance(obj.get("response"), dict) and isinstance(obj["response"].get("error"), dict):
        nested = obj["response"]["error"]
    raw_details = nested.get("details") if isinstance(nested, dict) and isinstance(nested.get("details"), list) else obj.get("details")
    detail_reasons = []
    validation_url = _safe_google_action_url(
        obj.get("validation_url")
        or obj.get("appeal_url")
        or (nested.get("validation_url") if isinstance(nested, dict) else None)
        or (nested.get("appeal_url") if isinstance(nested, dict) else None)
    )
    if isinstance(raw_details, list):
        for item in raw_details:
            if not isinstance(item, dict):
                continue
            if isinstance(item.get("reason"), str) and item["reason"].strip():
                detail_reasons.append(item["reason"].strip())
            if validation_url is None:
                meta = item.get("metadata") if isinstance(item.get("metadata"), dict) else {}
                for key in ("validation_url", "validationUrl", "verification_url", "verificationUrl", "appeal_url", "appealUrl", "url"):
                    candidate = _safe_google_action_url(meta.get(key))
                    if candidate:
                        validation_url = candidate
                        break
            if validation_url is None and isinstance(item.get("links"), list):
                for link in item["links"]:
                    if isinstance(link, dict):
                        candidate = _safe_google_action_url(link.get("url"))
                        if candidate:
                            validation_url = candidate
                            break

    nested_details_obj = (
        nested.get("details")
        if isinstance(nested, dict) and isinstance(nested.get("details"), dict)
        else (obj.get("details") if isinstance(obj.get("details"), dict) else None)
    )

    code = None
    if isinstance(obj.get("code"), str) and obj["code"].strip():
        code = obj["code"].strip()
    elif isinstance(nested, dict) and isinstance(nested.get("code"), str) and nested["code"].strip():
        code = nested["code"].strip()
    elif detail_reasons:
        code = detail_reasons[0]

    message = None
    if isinstance(obj.get("error"), str) and obj["error"].strip():
        message = obj["error"].strip()
    elif isinstance(nested, dict) and isinstance(nested.get("message"), str) and nested["message"].strip():
        message = nested["message"].strip()
    elif isinstance(obj.get("message"), str) and obj["message"].strip():
        message = obj["message"].strip()
    elif isinstance(nested, dict) and isinstance(nested.get("error"), str) and nested["error"].strip():
        message = nested["error"].strip()

    grpc_status = None
    if isinstance(nested, dict) and isinstance(nested.get("status"), str) and nested["status"].strip():
        grpc_status = nested["status"].strip().upper()
    elif isinstance(obj.get("status"), str) and obj["status"].strip():
        grpc_status = obj["status"].strip().upper()

    error_type = None
    if isinstance(nested, dict) and isinstance(nested.get("type"), str) and nested["type"].strip():
        error_type = nested["type"].strip().lower()
    elif isinstance(obj.get("type"), str) and obj["type"].strip():
        error_type = obj["type"].strip().lower()

    upstream_status = upstream_status_source = None
    for source, candidate in (
        ("upstream_status", obj.get("upstream_status")),
        ("upstream_status", (nested or {}).get("upstream_status")),
        ("error_code", (nested or {}).get("code")),
        ("status", obj.get("status")),
        ("grpc_status", _GRPC_STATUS_TO_HTTP.get(grpc_status)),
        ("error_type", _ERROR_TYPE_TO_HTTP.get(error_type)),
    ):
        if _valid_http_status(candidate):
            upstream_status, upstream_status_source = candidate, source
            break

    upstream_reason = None
    if isinstance(obj.get("upstream_reason"), str) and obj["upstream_reason"].strip():
        upstream_reason = obj["upstream_reason"].strip()
    elif isinstance(nested, dict) and isinstance(nested.get("upstream_reason"), str) and nested["upstream_reason"].strip():
        upstream_reason = nested["upstream_reason"].strip()
    elif detail_reasons:
        upstream_reason = detail_reasons[0]
    elif isinstance(nested, dict) and isinstance(nested.get("code"), str) and nested["code"].strip():
        upstream_reason = nested["code"].strip()

    raw_retry = obj.get("retry_after_ms")
    if raw_retry is None and isinstance(nested, dict):
        raw_retry = nested.get("retry_after_ms")
    retry_after_ms = raw_retry if type(raw_retry) is int and 1 <= raw_retry <= 2_592_000_000 else None

    # The worker caps retry_after_ms at an hour. Keep only the quota fields
    # from the original Google error, never the full upstream payload.
    quota_reset = []
    for source in (obj, nested or {}):
        if isinstance(source.get("quota_reset_at"), str):
            quota_reset.append((source["quota_reset_at"], None))
        for error in (source, source.get("upstream_error")):
            if not isinstance(error, dict) or not isinstance(error.get("details"), list):
                continue
            for item in error["details"]:
                meta = item.get("metadata") if isinstance(item, dict) else None
                if not isinstance(meta, dict):
                    continue
                stamp = meta.get("quotaResetTimeStamp")
                delay = meta.get("quotaResetDelay")
                if isinstance(stamp, str) or isinstance(delay, str):
                    quota_reset.append((stamp, delay))

    content_rejected = bool(
        obj.get("content_rejected") is True
        or (isinstance(nested, dict) and nested.get("content_rejected") is True)
        or code == "gemini_content_rejected"
        or "gemini_content_rejected" in detail_reasons
    )

    raw_retryable = obj.get("retryable")
    if not isinstance(raw_retryable, bool) and isinstance(nested, dict):
        raw_retryable = nested.get("retryable")
    if not isinstance(raw_retryable, bool) and isinstance(nested_details_obj, dict):
        raw_retryable = nested_details_obj.get("retryable")
    retryable = raw_retryable if isinstance(raw_retryable, bool) else None

    raw_failoverable = obj.get("failoverable")
    if not isinstance(raw_failoverable, bool) and isinstance(nested, dict):
        raw_failoverable = nested.get("failoverable")
    if not isinstance(raw_failoverable, bool) and isinstance(nested_details_obj, dict):
        raw_failoverable = nested_details_obj.get("failoverable")
    failoverable = raw_failoverable if isinstance(raw_failoverable, bool) else None

    return {
        "code": code,
        "message": message,
        "upstream_status": upstream_status,
        "upstream_status_source": upstream_status_source,
        "upstream_reason": upstream_reason,
        "detail_reasons": detail_reasons,
        "grpc_status": grpc_status,
        "error_type": error_type,
        "retry_after_ms": retry_after_ms,
        "quota_reset": quota_reset,
        "content_rejected": content_rejected,
        "retryable": retryable,
        "failoverable": failoverable,
        "validation_url": validation_url,
    }


_GOOGLE_BAN_REASONS = ("ACCOUNT_SUSPENDED", "GEMINI_ACCOUNT_SUSPENDED", "TOS_VIOLATION")


def _payload_upstream_reason(payload, extracted=None):
    if not isinstance(payload, dict):
        return None
    info = extracted or _extract_crag_error_fields(payload)
    nested = payload.get("error") if isinstance(payload.get("error"), dict) else None
    if nested is None and isinstance(payload.get("response"), dict) and isinstance(payload["response"].get("error"), dict):
        nested = payload["response"]["error"]
    nested = nested or {}
    # Collect every structured reason first: an explicit ban code wins wherever it sits, so the
    # client-terms signal can never mask it. Other reasons keep their first-seen order.
    reasons = [
        cand.strip().upper()
        for cand in (
            info["upstream_reason"],
            nested.get("reason"),
            nested.get("reasonCode"),
            *info["detail_reasons"],
            info["code"],
        )
        if isinstance(cand, str) and cand.strip()
    ]
    for ban in _GOOGLE_BAN_REASONS:
        if ban in reasons:
            return ban
    for upper in reasons:
        if upper in _UPSTREAM_403_REASON_TOKENS:
            return upper
    if isinstance(info["upstream_reason"], str) and info["upstream_reason"].strip():
        return info["upstream_reason"].strip().upper()
    for val in (payload.get("message"), payload.get("error"), info["message"]):
        if not isinstance(val, str):
            continue
        text = val.strip()
        if len(text) == 0:
            continue
        upper = text.upper()
        for token in _UPSTREAM_403_REASON_TOKENS:
            if token in upper:
                return token
    return None


_PROXY_EDGE_403_RE = re.compile(r"<html|<!doctype|cloudflare|cf-ray|just a moment|\bproxy\b", re.IGNORECASE)
_EMBEDDED_UPSTREAM_5XX_RE = re.compile(r"\b(?:http|status)[\s:=]+(520|521|522|523|524|529|503|504)\b", re.IGNORECASE)
# agy aborts with "serializing trajectory: maxMessageTokens must be positive, got 0" once the replayed
# history alone exceeds the model input window: a context overflow of the request, not a slot fault.
# Mirrors GEMINI_CONTEXT_OVERFLOW_RE in src/lib/gemini/direct-client.mjs.
_CONTEXT_OVERFLOW_RE = re.compile(
    r"maxMessageTokens must be positive|serializing trajectory:.*(?:no messages fit|token budget|context length|context window|too many tokens)",
    re.I,
)


def _map_effective_403(payload, message, extracted=None, *, make_err=None):
    info = extracted or _extract_crag_error_fields(payload)
    code = info["code"]
    reason = _payload_upstream_reason(payload, info)
    parts = [message or info["message"] or ""]
    if isinstance(payload, dict):
        for key in ("error", "message"):
            val = payload.get(key)
            if isinstance(val, str):
                parts.append(val)
    hay = " ".join(parts)

    def _build(err_code, status, err_msg, *, upstream_reason=None, proxy_edge=False):
        if make_err is not None:
            return make_err(
                err_code,
                status,
                err_msg,
                upstream_reason=upstream_reason,
                default_retryable=True if proxy_edge else False,
                default_failoverable=True,
                override_upstream_status=403 if proxy_edge else None,
            )
        return NativeFailure(
            err_code,
            status,
            err_msg,
            upstream_reason=upstream_reason,
            worker_code=code,
            retryable=info.get("retryable")
            if isinstance(info.get("retryable"), bool)
            else (True if proxy_edge else False),
            failoverable=info.get("failoverable")
            if isinstance(info.get("failoverable"), bool)
            else True,
            upstream_status=403,
            validation_url=info.get("validation_url"),
        )

    if code == "gemini_auth_failed" or reason in ("AUTH_FAILED", "GEMINI_AUTH_FAILED"):
        return _build("gemini_auth_failed", 403, message, upstream_reason=reason or "AUTH_FAILED")
    if code == "gemini_account_suspended" or reason in ("ACCOUNT_SUSPENDED", "GEMINI_ACCOUNT_SUSPENDED"):
        return _build("gemini_account_suspended", 403, message, upstream_reason=reason or "ACCOUNT_SUSPENDED")
    if reason == "GOOGLE_TOS_NOT_SUPPORTED_BY_CLIENT":
        # Terms the client cannot present, not a TOS violation: never read it as a ban.
        return _build("gemini_client_unsupported", 403, message, upstream_reason=reason)
    if code == "gemini_account_ineligible" or reason in (
        "TOS_VIOLATION", "ACCOUNT_INELIGIBLE", "SUBSCRIPTION_REQUIRED", "INSUFFICIENT_TIER"
    ):
        return _build("gemini_account_ineligible", 403, message, upstream_reason=reason)
    if code == "gemini_account_verification_required" or reason == "VALIDATION_REQUIRED":
        return _build("gemini_account_verification_required", 403, message, upstream_reason=reason or "VALIDATION_REQUIRED")
    if code == "gemini_client_unsupported" or reason in ("UNSUPPORTED_CLIENT", "CLIENT_NOT_ALLOWED", "APP_VERSION_OUTDATED"):
        return _build("gemini_client_unsupported", 403, message, upstream_reason=reason or "UNSUPPORTED_CLIENT")
    if code == "gemini_location_unsupported" or reason in ("UNSUPPORTED_REGION", "LOCATION_NOT_SUPPORTED", "USER_LOCATION_UNSUPPORTED"):
        return _build("gemini_location_unsupported", 403, message, upstream_reason=reason or "UNSUPPORTED_REGION")
    if _PROXY_EDGE_403_RE.search(hay):
        return _build(
            "gemini_proxy_error",
            502,
            message or "Upstream proxy or edge rejected request (HTTP 403)",
            upstream_reason=reason or "PROXY_FORBIDDEN",
            proxy_edge=True,
        )
    return _build("gemini_inference_failed", 403, message, upstream_reason=reason or info["grpc_status"] or "PERMISSION_DENIED")


def _map_worker_error(http_status, payload):
    extracted = _extract_crag_error_fields(payload)
    code = extracted["code"]
    upstream = extracted["upstream_status"]
    source = extracted["upstream_status_source"]
    message = extracted["message"]
    if not (isinstance(upstream, int) and 400 <= upstream <= 599) and http_status in (502, None) and message:
        embedded = _EMBEDDED_UPSTREAM_5XX_RE.search(message)
        if embedded:
            upstream = int(embedded.group(1))
            source = "message"
    if source is None and _valid_http_status(http_status):
        source = "worker_http"
    effective_status = upstream or http_status

    def _make_err(
        err_code,
        status,
        err_msg=message,
        *,
        retry_after_ms=None,
        upstream_reason=None,
        content_rejected=False,
        default_retryable=None,
        default_failoverable=None,
        force_retryable=None,
        force_failoverable=None,
        override_upstream_status=None,
        limit=None,
        actual=None,
    ):
        eff_upstream = (
            override_upstream_status
            if override_upstream_status is not None
            else (
                upstream
                if isinstance(upstream, int) and 400 <= upstream <= 599
                else (http_status if isinstance(http_status, int) else status)
            )
        )
        eff_retryable = (
            force_retryable
            if isinstance(force_retryable, bool)
            else (
                extracted["retryable"]
                if isinstance(extracted["retryable"], bool)
                else default_retryable
            )
        )
        eff_failoverable = (
            force_failoverable
            if isinstance(force_failoverable, bool)
            else (
                extracted["failoverable"]
                if isinstance(extracted["failoverable"], bool)
                else default_failoverable
            )
        )
        failure = NativeFailure(
            err_code,
            status,
            err_msg,
            retry_after_ms=retry_after_ms,
            upstream_reason=upstream_reason,
            content_rejected=content_rejected,
            worker_code=code,
            retryable=eff_retryable,
            failoverable=eff_failoverable,
            upstream_status=eff_upstream,
            upstream_status_source=source,
            quota_reset=extracted["quota_reset"] if status == 429 else None,
            validation_url=extracted.get("validation_url"),
            limit=limit,
            actual=actual,
        )
        # Some gateway mappings deliberately override upstream_status for retry policy.
        failure.observed_status = _valid_http_status(effective_status)
        return failure

    if isinstance(code, str) and code in LICENSE_ERROR_CODES:
        is_sync_pending = code == "gemini_subscription_sync_pending"
        return _make_err(
            code,
            503 if is_sync_pending else 403,
            message,
            default_retryable=False,
            default_failoverable=not is_sync_pending,
        )

    if (
        code == "context_length_exceeded"
        or "context_length_exceeded" in extracted["detail_reasons"]
        or (isinstance(message, str) and _CONTEXT_OVERFLOW_RE.search(message))
    ):
        return _make_err(
            "gemini_invalid_request",
            400,
            message,
            force_retryable=False,
            force_failoverable=False,
            override_upstream_status=400,
        )
    if code == "unsupported_turn":
        return _make_err(
            "gemini_unsupported_turn",
            400,
            message,
            default_retryable=False,
            default_failoverable=False,
        )
    if code == "request_size":
        return _make_err(
            "gemini_invalid_request",
            413,
            message,
            default_retryable=False,
            default_failoverable=False,
        )
    if code in _WORKER_INVALID_REQUEST_CODES:
        limit, actual = _prompt_part_bounds(payload) if code == "prompt_part_too_long" else (None, None)
        return _make_err(
            "gemini_invalid_request",
            400,
            message,
            default_retryable=False,
            default_failoverable=False,
            limit=limit,
            actual=actual,
        )
    if code == "partial_output_nonretryable":
        return _make_err(
            "gemini_inference_invalid_output",
            502,
            message,
            force_retryable=False,
            force_failoverable=False,
        )
    if code == "acp_builtin_tool_denied":
        return _make_err(
            "gemini_inference_invalid_output",
            502,
            message,
            default_retryable=True,
            default_failoverable=False,
        )
    if code == "acp_models_uninitialized":
        return _make_err(
            "gemini_inference_invalid_output",
            502,
            message,
            default_retryable=True,
            default_failoverable=True,
        )
    if code in _WORKER_INVALID_OUTPUT_502_CODES:
        return _make_err(
            "gemini_inference_invalid_output",
            502,
            message,
            default_retryable=True,
            default_failoverable=True,
        )
    if code in _WORKER_BUSY_503_CODES or code in _WORKER_UNAVAILABLE_503_CODES:
        return _make_err(
            "gemini_operation_busy" if code in _WORKER_BUSY_503_CODES else "gemini_native_worker_unavailable",
            503,
            message,
            default_retryable=False,
            default_failoverable=True,
        )
    if code in _WORKER_TIMEOUT_CODES or effective_status in (504, 408):
        return _make_err(
            "gemini_inference_timeout",
            504,
            message,
            default_retryable=False,
            default_failoverable=True,
        )
    if (
        code in ("cancelled", "caller_disconnected")
        or effective_status == 499
        or "cancelled" in extracted["detail_reasons"]
    ):
        return _make_err(
            "gemini_inference_cancelled",
            499,
            message,
            force_retryable=False,
            force_failoverable=False,
        )
    if effective_status == 429 or code in ("gemini_content_rejected", "gemini_quota_exhausted"):
        content_rejected = extracted["content_rejected"]
        is_hard_quota = (extracted["upstream_reason"] or "").upper() in (
            "QUOTA_EXHAUSTED",
            "INSUFFICIENT_G1_CREDITS_BALANCE",
        )
        return _make_err(
            "gemini_content_rejected" if content_rejected else "gemini_quota_exhausted",
            429,
            message,
            retry_after_ms=extracted["retry_after_ms"],
            upstream_reason=extracted["upstream_reason"],
            content_rejected=content_rejected,
            default_retryable=False if (content_rejected or is_hard_quota) else True,
            default_failoverable=False if content_rejected else True,
            force_retryable=False if content_rejected else None,
            force_failoverable=False if content_rejected else None,
        )
    if (
        (isinstance(code, str) and code in _SESSION_CONFLICT_WORKER_CODES)
        or (effective_status == 409 and (not code or code in ("ABORTED", "ALREADY_EXISTS", "conflict_error")))
    ):
        return _make_err(
            "gemini_session_conflict",
            409,
            message,
            default_retryable=False,
            default_failoverable=False,
        )
    if effective_status == 409:
        return _make_err(
            "gemini_inference_failed",
            409,
            message or f"Upstream HTTP 409 ({code})",
            default_retryable=False,
            default_failoverable=False,
        )
    if effective_status == 401 or code in (
        "gemini_oauth_required",
        "oauth_reauth_required",
        "credential_unavailable",
        "unauthorized",
    ):
        return _make_err(
            "gemini_oauth_required",
            401,
            message,
            default_retryable=False,
            default_failoverable=True,
        )
    if effective_status == 403 or code in (
        "gemini_auth_failed",
        "gemini_account_suspended",
        "gemini_account_ineligible",
        "gemini_account_verification_required",
        "gemini_client_unsupported",
        "gemini_location_unsupported",
        "permission_denied",
        "forbidden",
    ):
        return _map_effective_403(payload, message, extracted, make_err=_make_err)
    if code in ("conversation_not_found", "resume_not_found", "mcp_slot_not_found"):
        return _make_err(
            "gemini_invalid_request",
            404,
            message,
            default_retryable=False,
            default_failoverable=False,
        )
    if effective_status == 404 or code in ("model_not_found", "gemini_model_unavailable"):
        return _make_err(
            "gemini_model_unavailable",
            404,
            message,
            default_retryable=False,
            default_failoverable=True,
        )
    if effective_status in (400, 413, 422):
        return _make_err(
            "gemini_invalid_request",
            413 if effective_status == 413 else 400,
            message,
            default_retryable=False,
            default_failoverable=False,
        )
    if code in ("upstream_overloaded", "overloaded") or effective_status == 529:
        upstream_reason = extracted["upstream_reason"] or (
            extracted["grpc_status"] if extracted["grpc_status"] == "UNAVAILABLE" else None
        )
        return _make_err(
            "gemini_upstream_unavailable",
            529,
            message or "Upstream overloaded. Please retry shortly.",
            retry_after_ms=extracted["retry_after_ms"],
            upstream_reason=upstream_reason,
            default_retryable=True,
            default_failoverable=True,
        )
    if code == "upstream_unavailable" or effective_status == 503:
        upstream_reason = extracted["upstream_reason"] or (
            extracted["grpc_status"] if extracted["grpc_status"] == "UNAVAILABLE" else None
        )
        return _make_err(
            "gemini_upstream_unavailable",
            503,
            message or "Gemini upstream service temporarily unavailable",
            retry_after_ms=extracted["retry_after_ms"],
            upstream_reason=upstream_reason,
            default_retryable=True,
            default_failoverable=True,
        )
    final_status = (
        effective_status
        if isinstance(effective_status, int) and 400 <= effective_status <= 599
        else 502
    )
    return _make_err(
        "gemini_inference_failed",
        final_status,
        message or f"Upstream HTTP {final_status}",
        default_retryable=final_status >= 500,
        default_failoverable=final_status >= 500,
    )


extractCragErrorFields = _extract_crag_error_fields
mapCragWorkerError = _map_worker_error


def _worker_ready(status):
    if not isinstance(status, dict) or status.get("ready") is not True:
        return False
    native_pid = status.get("native_pid")
    if type(native_pid) is int and native_pid > 0:
        return True
    pool = status.get("pool")
    return isinstance(pool, dict) and pool.get("enabled") is True and pool.get("ready") is True


def open_worker_stream(
    socket_path,
    token,
    model,
    request_id,
    body_obj,
    *,
    startup_timeout=45,
    turn_timeout=TURN_TIMEOUT,
    deadline=None,
    gateway_policy=None,
    restart_resume=False,
    wire_protocol=None,
    provider_result=False,
    session_reset=False,
    conversation_id=None,
    diagnostic=None,
    account_id=None,
    is_alive=None,
    exit_reader=None,
    skip_ready_probe=False,
    turn_handle=None,
):
    if (
        not isinstance(socket_path, str)
        or not os.path.isabs(socket_path)
        or not isinstance(token, str)
        or not TOKEN.fullmatch(token)
        or not isinstance(model, str)
        or not MODEL.fullmatch(model)
        or not isinstance(request_id, str)
        or not REQUEST_ID.fullmatch(request_id)
        or not isinstance(body_obj, dict)
        or (
            account_id is not None
            and (not isinstance(account_id, str) or not ACCOUNT_ID.fullmatch(account_id))
        )
    ):
        raise NativeFailure("gemini_inference_bad_input", 400)

    handle = turn_handle if isinstance(turn_handle, dict) else None
    handle_lock = handle.get("lock") if handle is not None else None
    handle_cancel_event = handle.get("cancel_event") if handle is not None else None
    handle_cancel_io_lock = (
        handle.get("cancel_io_lock") if handle is not None else None
    )
    if handle is not None and handle_cancel_io_lock is None and handle_lock is not None:
        with handle_lock:
            handle_cancel_io_lock = handle.setdefault(
                "cancel_io_lock", threading.Lock()
            )

    def _is_cancelled():
        return handle_cancel_event is not None and handle_cancel_event.is_set()

    def budget(limit):
        if deadline is None:
            return limit
        remaining = deadline - time.monotonic()
        if remaining <= 0:
            raise NativeFailure("gemini_inference_timeout", 504)
        return min(limit, remaining)

    def _sync_handle(req_id, conn_obj):
        if handle is None:
            return
        if handle_lock is not None:
            with handle_lock:
                handle["request_id"] = req_id
                handle["conn"] = conn_obj
        else:
            handle["request_id"] = req_id
            handle["conn"] = conn_obj

    def _cancel_once(req_id):
        if (
            handle is not None
            and handle_cancel_io_lock is not None
            and handle_lock is not None
        ):
            with handle_cancel_io_lock:
                with handle_lock:
                    if req_id in handle.setdefault("cancelled_ids", set()):
                        return True
                cancelled = cancel_worker_request(
                    socket_path, token, req_id, account_id=account_id
                )
                if cancelled:
                    with handle_lock:
                        handle.setdefault("cancelled_ids", set()).add(req_id)
                return cancelled
        if handle is not None and handle_lock is not None:
            with handle_lock:
                if req_id in handle.setdefault("cancelled_ids", set()):
                    return True
        cancelled = cancel_worker_request(
            socket_path, token, req_id, account_id=account_id
        )
        if cancelled and handle is not None and handle_lock is not None:
            with handle_lock:
                handle.setdefault("cancelled_ids", set()).add(req_id)
        return cancelled

    def _wait_worker_ready():
        start_deadline = time.monotonic() + budget(startup_timeout)
        while time.monotonic() < start_deadline:
            if _is_cancelled():
                raise NativeFailure("gemini_inference_cancelled", 499)
            diag_code = poll_diagnostic(diagnostic, include_advisory=False)
            if diag_code is not None:
                raise NativeFailure(
                    diag_code,
                    403,
                    validation_url=poll_diagnostic_url(diagnostic, final=True),
                )
            if exit_reader is not None:
                outcome = exit_reader()
                if outcome is not None:
                    final_diag = poll_diagnostic(diagnostic, final=True, include_advisory=True)
                    if final_diag is not None:
                        raise NativeFailure(
                            final_diag,
                            403,
                            validation_url=poll_diagnostic_url(diagnostic, final=True),
                        )
                    raise launcher_exit_failure(outcome)
            if is_alive is not None and not is_alive():
                final_diag = poll_diagnostic(diagnostic, final=True, include_advisory=True)
                if final_diag is not None:
                    raise NativeFailure(
                        final_diag,
                        403,
                        validation_url=poll_diagnostic_url(diagnostic, final=True),
                    )
                outcome = exit_reader() if exit_reader is not None else None
                if outcome is not None:
                    raise launcher_exit_failure(outcome)
                raise NativeFailure("gemini_native_worker_unavailable", 503)
            status = worker_status(socket_path, token, timeout=budget(0.25))
            if status and status.get("license_valid") is False:
                lic = status.get("license") if isinstance(status.get("license"), dict) else {}
                lic_code = lic.get("code") if isinstance(lic.get("code"), str) and lic.get("code") in LICENSE_ERROR_CODES else "license_required"
                raise NativeFailure(lic_code, 403, lic.get("message") if isinstance(lic.get("message"), str) else None)
            if status and status.get("needs_recovery") is True:
                raise NativeFailure("gemini_native_worker_unavailable", 503)
            if _worker_ready(status):
                return
            time.sleep(0.05)
        final_diag = poll_diagnostic(diagnostic, final=True, include_advisory=True)
        if final_diag is not None:
            raise NativeFailure(
                final_diag,
                403,
                validation_url=poll_diagnostic_url(diagnostic, final=True),
            )
        raise NativeFailure("gemini_native_bridge_timeout", 503)

    wire_body = body_obj
    system_prompt_mode = body_obj.get("system_prompt_mode")
    custom_agent_profile = body_obj.get("custom_agent_profile")
    if system_prompt_mode is not None or custom_agent_profile is not None:
        if system_prompt_mode is not None and system_prompt_mode not in ("official_full", "zero"):
            raise NativeFailure("gemini_inference_bad_input", 400)
        wire_body = {
            k: v
            for k, v in body_obj.items()
            if k not in ("system_prompt_mode", "custom_agent_profile")
        }
    envelope = {
        "request_id": request_id,
        "stream": True,
        "body": wire_body,
    }
    if restart_resume is True:
        envelope["restart_resume"] = True
    if system_prompt_mode == "zero":
        envelope["system_prompt_mode"] = "zero"
        if _valid_custom_agent_profile(custom_agent_profile):
            envelope["custom_agent_profile"] = custom_agent_profile.strip()
    if wire_protocol is not None and wire_protocol not in VALID_WIRE_PROTOCOLS:
        raise NativeFailure("gemini_inference_bad_input", 400)
    conv_id = conversation_id or wire_body.get("conversation_id") or wire_body.get("conversationId")
    if isinstance(conv_id, str) and CONV_ID.fullmatch(conv_id):
        envelope["conversation_id"] = conv_id
    if isinstance(gateway_policy, dict) and gateway_policy:
        envelope["gateway_policy"] = gateway_policy
    payload = json.dumps(envelope, ensure_ascii=False, separators=(",", ":")).encode("utf-8")
    if len(payload) > MAX_BODY:
        raise NativeFailure("gemini_inference_output_limit", 413)
    message_path = (
        f"/internal/v1/accounts/{account_id}/messages"
        if account_id is not None
        else "/internal/v1/messages"
    )
    req_headers = {
        "Content-Type": "application/json",
        "Content-Length": str(len(payload)),
        "X-Kin-Internal-Token": token,
    }
    if wire_protocol is not None:
        req_headers["X-Craggemini-Wire-Protocol"] = wire_protocol
    if provider_result is True:
        req_headers["X-Craggemini-Provider-Result"] = "1"
    if session_reset is True:
        req_headers["X-Craggemini-Session-Reset"] = "1"

    if not skip_ready_probe:
        _wait_worker_ready()
    else:
        diag_code = poll_diagnostic(diagnostic, include_advisory=False)
        if diag_code is not None:
            raise NativeFailure(
                diag_code,
                403,
                validation_url=poll_diagnostic_url(diagnostic, final=True),
            )
        if exit_reader is not None:
            outcome = exit_reader()
            if outcome is not None:
                final_diag = poll_diagnostic(diagnostic, final=True, include_advisory=True)
                if final_diag is not None:
                    raise NativeFailure(
                        final_diag,
                        403,
                        validation_url=poll_diagnostic_url(diagnostic, final=True),
                    )
                raise launcher_exit_failure(outcome)
        if is_alive is not None and not is_alive():
            final_diag = poll_diagnostic(diagnostic, final=True, include_advisory=True)
            if final_diag is not None:
                raise NativeFailure(
                    final_diag,
                    403,
                    validation_url=poll_diagnostic_url(diagnostic, final=True),
                )
            outcome = exit_reader() if exit_reader is not None else None
            if outcome is not None:
                raise launcher_exit_failure(outcome)
            raise NativeFailure("gemini_native_worker_unavailable", 503)

    active_request_id = request_id
    _sync_handle(active_request_id, None)
    probed_after_skip = not skip_ready_probe
    while True:
        if _is_cancelled():
            raise NativeFailure("gemini_inference_cancelled", 499)
        connection = _UnixHTTPConnection(socket_path, budget(turn_timeout))
        try:
            diag_code = poll_diagnostic(diagnostic, include_advisory=False)
            if diag_code is not None:
                connection.close()
                raise NativeFailure(
                    diag_code,
                    403,
                    validation_url=poll_diagnostic_url(diagnostic, final=True),
                )
            _sync_handle(active_request_id, connection)
            response = connection.request(
                "POST",
                message_path,
                req_headers,
                payload,
            )
            if diagnostic is not None and connection.sock is not None:
                header_deadline = time.monotonic() + budget(turn_timeout)
                while time.monotonic() < header_deadline:
                    if _is_cancelled():
                        connection.close()
                        _sync_handle(active_request_id, None)
                        _cancel_once(active_request_id)
                        raise NativeFailure("gemini_inference_cancelled", 499)
                    diag_code = poll_diagnostic(diagnostic, include_advisory=False)
                    if diag_code is not None:
                        connection.close()
                        _sync_handle(active_request_id, None)
                        _cancel_once(active_request_id)
                        raise NativeFailure(
                            diag_code,
                            403,
                            validation_url=poll_diagnostic_url(diagnostic, final=True),
                        )
                    remaining = header_deadline - time.monotonic()
                    if remaining <= 0:
                        break
                    readable, _, _ = select.select(
                        [connection.sock], [], [], min(0.2, remaining)
                    )
                    if readable:
                        break
            if deadline is not None and connection.sock is not None:
                connection.sock.settimeout(budget(turn_timeout))
            response.begin()
            ct = (response.getheader("Content-Type") or "").split(";", 1)[0].strip().lower()
            if response.status != 200 or ct != "text/event-stream":
                raw = response.read(64 * 1024)
                err_payload = None
                try:
                    err_payload = json.loads(raw) if raw else None
                except ValueError:
                    err_payload = None
                connection.close()
                _sync_handle(active_request_id, None)
                mapped = _map_worker_error(response.status, err_payload)
                if mapped.validation_url is None and mapped.code in (
                    "gemini_account_verification_required",
                    "gemini_account_ineligible",
                    "gemini_account_suspended",
                ):
                    mapped.validation_url = _safe_google_action_url(
                        poll_diagnostic_url(diagnostic, final=True)
                    )
                if (
                    not probed_after_skip
                    and mapped.code == "gemini_native_worker_unavailable"
                    and response.status == 503
                ):
                    probed_after_skip = True
                    _wait_worker_ready()
                    continue
                raise mapped
            _sync_handle(active_request_id, connection)
            return connection, response
        except NativeFailure:
            connection.close()
            raise
        except (OSError, TimeoutError, HTTPException):
            sent_request = connection.sent
            connection.close()
            _sync_handle(active_request_id, None)
            if _is_cancelled():
                if sent_request:
                    _cancel_once(active_request_id)
                raise NativeFailure("gemini_inference_cancelled", 499) from None
            if not probed_after_skip:
                probed_after_skip = True
                if sent_request:
                    _cancel_once(active_request_id)
                    active_request_id = f"{request_id[:124]}_hr1"
                    _sync_handle(active_request_id, None)
                    envelope["request_id"] = active_request_id
                    payload = json.dumps(
                        envelope, ensure_ascii=False, separators=(",", ":")
                    ).encode("utf-8")
                    req_headers["Content-Length"] = str(len(payload))
                _wait_worker_ready()
                continue
            raise NativeFailure("gemini_inference_failed", 502) from None


def query_free_vt(lock_path):
    descriptor = os.open(
        lock_path,
        os.O_CREAT | os.O_RDWR | os.O_NOFOLLOW | os.O_CLOEXEC,
        0o600,
    )
    try:
        info = os.fstat(descriptor)
        if (
            not stat.S_ISREG(info.st_mode)
            or info.st_uid != 0
            or info.st_nlink != 1
            or info.st_mode & 0o077
        ):
            raise NativeFailure("gemini_native_tty_unavailable")
        fcntl.flock(descriptor, fcntl.LOCK_EX)
        tty0 = os.open("/dev/tty0", os.O_RDWR | os.O_NOCTTY | os.O_CLOEXEC)
        try:
            result = bytearray(struct.pack("i", 0))
            fcntl.ioctl(tty0, 0x5600, result, True)
            number = struct.unpack("i", result)[0]
        finally:
            os.close(tty0)
        if not 1 <= number <= 63:
            raise NativeFailure("gemini_native_tty_unavailable")
        return descriptor, number
    except BaseException:
        os.close(descriptor)
        raise


def run_request(request):
    if not isinstance(request, dict):
        raise NativeFailure("gemini_inference_bad_input")
    socket_path = request.get("socket")
    token = request.get("token")
    model = request.get("model")
    request_id = request.get("request_id")
    prompt = request.get("prompt")
    account_id = request.get("account_id")
    if (
        not isinstance(socket_path, str)
        or not os.path.isabs(socket_path)
        or not isinstance(token, str)
        or not TOKEN.fullmatch(token)
        or not isinstance(model, str)
        or not MODEL.fullmatch(model)
        or not isinstance(request_id, str)
        or not REQUEST_ID.fullmatch(request_id)
        or not isinstance(prompt, str)
        or not prompt.strip()
        or len(prompt.encode("utf-8")) > 4096
        or (
            account_id is not None
            and (not isinstance(account_id, str) or not ACCOUNT_ID.fullmatch(account_id))
        )
    ):
        raise NativeFailure("gemini_inference_bad_input")
    startup_timeout = request.get("startup_timeout", 45)
    if type(startup_timeout) is not int or not 1 <= startup_timeout <= 45:
        startup_timeout = 45
    launcher_uid = request.get("launcher_uid")
    if launcher_uid is not None and (type(launcher_uid) is not int or launcher_uid < 0):
        launcher_uid = None
    socket_dir = Path(socket_path).parent
    start_deadline = time.monotonic() + startup_timeout
    while time.monotonic() < start_deadline:
        if launcher_uid is not None:
            outcome = read_launcher_exit_detail(socket_dir, launcher_uid)
            if outcome is not None:
                raise launcher_exit_failure(outcome)
        status = worker_status(socket_path, token, timeout=0.25)
        if status and status.get("license_valid") is False:
            lic = status.get("license") if isinstance(status.get("license"), dict) else {}
            lic_code = lic.get("code") if isinstance(lic.get("code"), str) and lic.get("code") in LICENSE_ERROR_CODES else "license_required"
            raise NativeFailure(lic_code, 403, lic.get("message") if isinstance(lic.get("message"), str) else None)
        if _worker_ready(status):
            break
        time.sleep(0.1)
    else:
        raise NativeFailure("gemini_native_bridge_timeout")
    body = json.dumps(
        {
            "request_id": request_id,
            "stream": True,
            "body": {
                "model": model,
                "contents": [{"role": "user", "parts": [{"text": prompt}]}],
            },
        },
        ensure_ascii=False,
        separators=(",", ":"),
    ).encode("utf-8")
    if len(body) > MAX_BODY:
        raise NativeFailure("gemini_inference_output_limit")
    message_path = (
        f"/internal/v1/accounts/{account_id}/messages"
        if account_id is not None
        else "/internal/v1/messages"
    )
    connection = _UnixHTTPConnection(socket_path, TURN_TIMEOUT)
    try:
        response = connection.request(
            "POST",
            message_path,
            {
                "Content-Type": "application/json",
                "Content-Length": str(len(body)),
                "X-Kin-Internal-Token": token,
            },
            body,
        )
        response.begin()
        if response.status != 200:
            raw = response.read(64 * 1024)
            err_payload = None
            try:
                err_payload = json.loads(raw) if raw else None
            except ValueError:
                err_payload = None
            raise _map_worker_error(response.status, err_payload)
        frames = []
        pending = bytearray()
        total = 0
        while True:
            chunk = response.read1(65536)
            if not chunk:
                break
            total += len(chunk)
            if total > MAX_SSE:
                raise NativeFailure("gemini_inference_output_limit")
            pending.extend(chunk)
            while True:
                boundary = pending.find(b"\n\n")
                cr_boundary = pending.find(b"\r\n\r\n")
                if cr_boundary >= 0 and (boundary < 0 or cr_boundary < boundary):
                    boundary, width = cr_boundary, 4
                elif boundary >= 0:
                    width = 2
                else:
                    if len(pending) > MAX_FRAME:
                        raise NativeFailure("gemini_inference_output_limit")
                    break
                frames.append(bytes(pending[: boundary + width]))
                del pending[: boundary + width]
        if pending:
            raise NativeFailure("gemini_inference_invalid_output")
        return parse_sse(frames)
    except (OSError, TimeoutError, HTTPException):
        raise NativeFailure("gemini_inference_failed") from None
    finally:
        connection.close()


class NativeInvocation:
    """Pollable worker request helper; only a private Unix socket is reachable."""

    def __init__(self, request, secrets=()):
        self._process = subprocess.Popen(
            [sys.executable, "-I", os.path.abspath(__file__), "--request-worker"],
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=subprocess.DEVNULL,
            start_new_session=True,
            bufsize=0,
            env={"PATH": "/usr/bin:/bin", "LANG": "C.UTF-8"},
        )
        self._stdout = bytearray()
        self._snapshot = None
        self._secrets = tuple(
            sorted(
                (value for value in secrets if isinstance(value, str) and value),
                key=len,
                reverse=True,
            )
        )
        os.set_blocking(self._process.stdout.fileno(), False)
        payload = json.dumps(request, ensure_ascii=False, separators=(",", ":")).encode(
            "utf-8"
        )
        try:
            self._process.stdin.write(payload)
            self._process.stdin.close()
        except OSError:
            self.close()
            raise NativeFailure("gemini_inference_start_failed") from None

    def poll(self):
        if self._snapshot is not None:
            return dict(self._snapshot)
        process = self._process
        descriptor = process.stdout.fileno()
        try:
            ready, _, _ = select.select([descriptor], [], [], 0)
            if ready:
                while True:
                    try:
                        chunk = os.read(descriptor, 65536)
                    except BlockingIOError:
                        break
                    if not chunk:
                        break
                    if len(self._stdout) + len(chunk) > MAX_RESULT:
                        raise NativeFailure("gemini_inference_output_limit")
                    self._stdout.extend(chunk)
            status = process.poll()
            if status is None:
                return {"state": "running", "text": ""}
            if status != 0:
                raise NativeFailure("gemini_inference_failed")
            result = json.loads(bytes(self._stdout), object_pairs_hook=_object)
            if not isinstance(result, dict) or result.get("state") not in (
                "completed",
                "failed",
            ):
                raise NativeFailure("gemini_inference_invalid_output")
            if isinstance(result.get("text"), str):
                for secret in self._secrets:
                    result["text"] = result["text"].replace(secret, "[redacted]")
            err_obj = result.get("error")
            if isinstance(err_obj, dict) and isinstance(err_obj.get("message"), str):
                msg = err_obj["message"]
                for secret in self._secrets:
                    msg = msg.replace(secret, "[redacted]")
                err_obj["message"] = _sanitize_error_detail(msg) or ""
                if not err_obj["message"]:
                    err_obj.pop("message", None)
            self._snapshot = result
        except (OSError, ValueError, RecursionError, NativeFailure) as error:
            code = (
                error.code
                if isinstance(error, NativeFailure)
                else "gemini_inference_failed"
            )
            self._snapshot = {"state": "failed", "text": "", "error": {"code": code}}
        self._stdout.clear()
        self._secrets = ()
        return dict(self._snapshot)

    def close(self):
        process = getattr(self, "_process", None)
        if process is None:
            return
        if process.poll() is None:
            try:
                os.killpg(process.pid, signal.SIGKILL)
            except ProcessLookupError:
                pass
        for pipe in (process.stdin, process.stdout, process.stderr):
            if pipe and not pipe.closed:
                pipe.close()
        process.wait(timeout=5)
        self._process = None


def _classify_worker_stderr(raw):
    if not raw:
        return None
    text = raw[:MAX_WORKER_STDERR].decode("utf-8", errors="ignore").lower()
    if (
        "invalid configuration" in text
        or "unknown field" in text
        or (
            "config" in text
            and (
                "failed to parse" in text
                or "invalid json" in text
                or "json or fields" in text
            )
        )
    ):
        return "invalid_config"
    if "license" in text and any(
        token in text for token in ("invalid", "expired", "missing", "required", "mismatch")
    ):
        return "license_error"
    if "address already in use" in text or (
        "failed to bind" in text and "socket" in text
    ):
        return "bind_failed"
    return None


def _drain_stderr(pipe, captured):
    try:
        while True:
            chunk = pipe.read(1024)
            if not chunk:
                break
            remaining = MAX_WORKER_STDERR - len(captured)
            if remaining > 0:
                captured.extend(chunk[:remaining])
    except OSError:
        pass
    finally:
        try:
            pipe.close()
        except OSError:
            pass


def read_launcher_exit_detail(directory, uid):
    try:
        descriptor = os.open(
            Path(directory) / LAUNCHER_EXIT_FILE,
            os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK,
        )
        with os.fdopen(descriptor, "rb") as stream:
            info = os.fstat(stream.fileno())
            if (
                not stat.S_ISREG(info.st_mode)
                or info.st_uid != uid
                or info.st_nlink != 1
            ):
                return None
            match = LAUNCHER_EXIT.fullmatch(stream.read(96))
    except OSError:
        return None
    if match is not None:
        status = int(match[2])
        if -signal.NSIG < status <= 255:
            reason_raw = match[3].decode("ascii") if match[3] is not None else None
            reason = reason_raw if reason_raw in LAUNCHER_EXIT_REASONS else None
            return match[1].decode("ascii"), status, reason
    return None


def read_launcher_exit(directory, uid):
    detail = read_launcher_exit_detail(directory, uid)
    if detail is None:
        return None
    return detail[0], detail[1]


def launcher_exit_code(outcome):
    if outcome is None:
        return "gemini_native_worker_unavailable"
    reason = outcome[2] if len(outcome) >= 3 else None
    if reason == "invalid_config":
        return "gemini_native_config_invalid"
    return "gemini_native_worker_unavailable"


def launcher_exit_failure(outcome):
    return NativeFailure(launcher_exit_code(outcome), 503)


def _record_launcher_exit(directory, name, returncode, reason=None):
    suffix = f" {reason}" if reason in LAUNCHER_EXIT_REASONS else ""
    try:
        with open(f"{directory}/{LAUNCHER_EXIT_FILE}", "x", encoding="ascii") as stream:
            stream.write(f"{name} {returncode}{suffix}\n")
    except OSError:
        # Diagnostic I/O must not replace the child's exit or bypass cleanup.
        pass


def _is_pool_mode_config(config_path):
    try:
        with open(config_path, "rb") as stream:
            data = json.loads(stream.read(256 * 1024))
        if not isinstance(data, dict):
            return False
        accounts = data.get("accounts")
        return (isinstance(accounts, list) and len(accounts) > 0) or (
            isinstance(data.get("max_accounts"), int) and data.get("max_accounts") >= 1
        )
    except (OSError, ValueError):
        return False


def sanitize_pg_namespace(raw):
    if not isinstance(raw, str):
        return None
    trimmed = raw.strip()
    if not trimmed:
        return None
    out = []
    for ch in trimmed[:64]:
        if ch.isascii() and (ch.isalnum() or ch in ("_", "-", ":")):
            out.append(ch)
        else:
            out.append("_")
    result = "".join(out)
    return result if result else None


def parse_pg_target(raw_url):
    if not isinstance(raw_url, str):
        return None
    trimmed = raw_url.strip()
    if (
        not trimmed
        or len(trimmed) > 2048
        or "#" in trimmed
        or any(ord(ch) <= 0x20 or ord(ch) == 0x7F for ch in trimmed)
    ):
        return None
    if trimmed.startswith("postgresql://"):
        rest = trimmed[len("postgresql://") :]
    elif trimmed.startswith("postgres://"):
        rest = trimmed[len("postgres://") :]
    else:
        return None
    authority_and_path, _, query_str = rest.partition("?")
    authority, _, raw_dbname = authority_and_path.partition("/")
    raw_userinfo, has_at, hostport = authority.rpartition("@")
    userinfo = ""
    if has_at:
        if ":" in raw_userinfo:
            raw_user, _, raw_pass = raw_userinfo.partition(":")
        else:
            raw_user, raw_pass = raw_userinfo, None
        user = unquote(raw_user)
        if not user or any(ord(ch) < 0x20 or ord(ch) == 0x7F for ch in user):
            return None
        enc_user = quote(user, safe="-._~")
        if raw_pass is not None:
            pw = unquote(raw_pass)
            if any(ord(ch) == 0 for ch in pw):
                return None
            userinfo = f"{enc_user}:{quote(pw, safe='-._~')}"
        else:
            userinfo = enc_user

    query_host = None
    query_port = None
    safe_params = []
    if query_str:
        try:
            pairs = parse_qsl(query_str, keep_blank_values=True, strict_parsing=False)
        except ValueError:
            return None
        for key, value in pairs:
            if not key or any(ord(ch) < 0x20 or ord(ch) == 0x7F for ch in key + value):
                return None
            if key == "host":
                query_host = value
            elif key == "port":
                query_port = value
            elif key in _SAFE_PG_QUERY_KEYS and "@" not in value:
                safe_params.append((key, value))

    url_host = ""
    url_port = None
    if hostport:
        first_hp = hostport.split(",", 1)[0]
        if first_hp.startswith("["):
            end_idx = first_hp.find("]")
            if end_idx <= 1:
                return None
            url_host = first_hp[1:end_idx]
            rem = first_hp[end_idx + 1 :]
            if rem.startswith(":"):
                url_port = rem[1:]
            elif rem:
                return None
        else:
            raw_h, has_colon, raw_p = first_hp.partition(":")
            url_host = unquote(raw_h)
            if has_colon:
                url_port = unquote(raw_p)

    target_host = url_host if url_host else (query_host or "")
    port_text = (
        url_port
        if url_port is not None and url_port != ""
        else (query_port if query_port else "5432")
    )
    if not port_text.isascii() or not port_text.isdigit():
        return None
    port = int(port_text)
    if not 1 <= port <= 65535:
        return None

    dbname = unquote(raw_dbname)
    if "/" in dbname or any(ord(ch) < 0x20 or ord(ch) == 0x7F for ch in dbname):
        return None

    if target_host.startswith("/"):
        unix_dir = Path(target_host)
        if not unix_dir.is_absolute() or ".." in unix_dir.parts:
            return None
        kind = "unix"
        resolved_host = str(unix_dir)
    elif target_host:
        if "/" in target_host or any(
            ord(ch) <= 0x20 or ord(ch) == 0x7F for ch in target_host
        ):
            return None
        kind = "tcp"
        resolved_host = target_host
    else:
        default_unix = f"/var/run/postgresql/.s.PGSQL.{port}"
        if os.path.exists(default_unix):
            kind = "unix"
            resolved_host = "/var/run/postgresql"
        else:
            kind = "tcp"
            resolved_host = "127.0.0.1"

    return {
        "url": trimmed,
        "kind": kind,
        "host": resolved_host,
        "port": port,
        "userinfo": userinfo,
        "dbname": dbname,
        "params": tuple(safe_params),
    }


def rewrite_pg_url_for_unix_dir(parsed, sandbox_sock_dir, *, sandbox_port=5432):
    if not isinstance(parsed, dict) or not isinstance(sandbox_sock_dir, str):
        return None
    sock_path = Path(sandbox_sock_dir)
    if (
        not sandbox_sock_dir.startswith("/")
        or ".." in sock_path.parts
        or any(ord(ch) <= 0x20 or ord(ch) == 0x7F for ch in sandbox_sock_dir)
        or type(sandbox_port) is not int
        or not 1 <= sandbox_port <= 65535
    ):
        return None
    auth_prefix = f"{parsed['userinfo']}@" if parsed.get("userinfo") else ""
    encoded_db = quote(parsed.get("dbname") or "", safe="-._~")
    query_items = [("host", sandbox_sock_dir), ("port", str(sandbox_port))]
    for key, value in parsed.get("params") or ():
        if key in _SAFE_PG_QUERY_KEYS and "@" not in value:
            query_items.append((key, value))
    query_encoded = "&".join(
        f"{quote(k, safe='')}={quote(v, safe='-._~:/')}" for k, v in query_items
    )
    return f"postgresql://{auth_prefix}/{encoded_db}?{query_encoded}"


def _consume_pg_bootstrap_file(directory):
    bootstrap_path = Path(directory) / PG_BOOTSTRAP_FILE
    flags = (
        os.O_RDONLY
        | getattr(os, "O_NOFOLLOW", 0)
        | getattr(os, "O_NONBLOCK", 0)
        | getattr(os, "O_CLOEXEC", 0)
    )
    raw_bytes = None
    try:
        descriptor = os.open(bootstrap_path, flags)
        try:
            info = os.fstat(descriptor)
            if (
                stat.S_ISREG(info.st_mode)
                and info.st_nlink == 1
                and 0 < info.st_size <= 8192
            ):
                with os.fdopen(descriptor, "rb") as stream:
                    descriptor = None
                    raw_bytes = stream.read(8193)
        finally:
            if descriptor is not None:
                os.close(descriptor)
    except OSError:
        raw_bytes = None
    finally:
        try:
            os.unlink(bootstrap_path)
        except OSError:
            pass
    if not raw_bytes or len(raw_bytes) > 8192:
        return None, None
    try:
        data = json.loads(raw_bytes.decode("utf-8"), object_pairs_hook=_object)
    except (UnicodeDecodeError, ValueError, RecursionError):
        return None, None
    if not isinstance(data, dict):
        return None, None
    return data.get("pg_url"), data.get("pg_namespace")


def consume_pg_worker_env(directory, base_env=None):
    source_env = dict(os.environ if base_env is None else base_env)
    file_url, file_ns = _consume_pg_bootstrap_file(directory)
    raw_url = (
        file_url
        if isinstance(file_url, str) and file_url.strip()
        else (source_env.get(PG_URL_ENV) or source_env.get(ALT_PG_URL_ENV))
    )
    raw_ns = (
        file_ns
        if isinstance(file_ns, str) and file_ns.strip()
        else (source_env.get(PG_NAMESPACE_ENV) or source_env.get(ALT_PG_NAMESPACE_ENV))
    )
    tui_env = {k: v for k, v in source_env.items() if k not in _ALL_PG_ENV_KEYS}
    worker_env = dict(tui_env)
    parsed = parse_pg_target(raw_url)
    if parsed is not None:
        worker_env[PG_URL_ENV] = parsed["url"]
        clean_ns = sanitize_pg_namespace(raw_ns)
        if clean_ns is not None:
            worker_env[PG_NAMESPACE_ENV] = clean_ns
    return worker_env, tui_env


def _launch_native(argv, *, worker_bin="/opt/craggemini", directory="/tmp/craggemini", startup_timeout=5):
    # Both children must use the same PID namespace and procfs: the worker
    # compares SO_PEERCRED with the PID reported by the in-process adapter.
    config_path = directory + "/kernel.json"
    pool_mode = _is_pool_mode_config(config_path)
    worker_env, tui_base_env = consume_pg_worker_env(directory, os.environ)
    worker = subprocess.Popen(
        [worker_bin, "--gateway-worker", "--config", config_path],
        env=worker_env,
        stdin=subprocess.DEVNULL,
        stdout=subprocess.DEVNULL,
        stderr=subprocess.PIPE,
    )
    stderr_buf = bytearray()
    stderr_drain = threading.Thread(
        target=_drain_stderr,
        args=(worker.stderr, stderr_buf),
        name="craggemini-stderr",
        daemon=True,
    )
    stderr_drain.start()
    tui = None
    try:
        required_sockets = ("kernel.sock",) if pool_mode else ("kernel.sock", "native.sock")
        deadline = time.monotonic() + startup_timeout
        while worker.poll() is None and time.monotonic() < deadline:
            if all(os.path.exists(f"{directory}/{name}") for name in required_sockets):
                break
            time.sleep(0.025)
        else:
            if worker.poll() is not None:
                stderr_drain.join(timeout=0.5)
                reason = _classify_worker_stderr(bytes(stderr_buf))
                _record_launcher_exit(directory, "craggemini", worker.returncode, reason=reason)
            return 1
        if pool_mode:
            # In multi-process pool mode, craggemini spawns and guards up to
            # max_concurrency agy processes with per-slot PTYs and memfd rings.
            code = worker.wait()
            stderr_drain.join(timeout=0.5)
            reason = _classify_worker_stderr(bytes(stderr_buf))
            _record_launcher_exit(directory, "craggemini", code, reason=reason)
            return code if code >= 0 else 128 - code
        tui = subprocess.Popen(
            argv,
            env={
                **tui_base_env,
                "CRAGGEMINI_NATIVE_SOCKET": directory + "/native.sock",
                "CRAGGEMINI_SESSION_ID": tui_base_env["CRAGGEMINI_SESSION_ID"],
                "LD_PRELOAD": "/opt/libagy_bridge.so",
            },
        )
        pid, status = os.wait()
        child = worker if pid == worker.pid else tui
        child.returncode = os.waitstatus_to_exitcode(status)
        reason = None
        if child is worker:
            stderr_drain.join(timeout=0.5)
            reason = _classify_worker_stderr(bytes(stderr_buf))
        _record_launcher_exit(
            directory,
            "craggemini" if child is worker else "agy",
            child.returncode,
            reason=reason,
        )
        return child.returncode if child.returncode >= 0 else 128 - child.returncode
    finally:
        for child in (tui, worker):
            if child is not None:
                child.kill()
                child.wait()
        stderr_drain.join(timeout=0.5)


def _worker_main():
    try:
        raw = sys.stdin.buffer.read(16 * 1024 + 1)
        if len(raw) > 16 * 1024:
            raise NativeFailure("gemini_inference_bad_input")
        request = json.loads(raw, object_pairs_hook=_object)
        result = run_request(request)
    except NativeFailure as error:
        err_payload = {"code": error.code}
        detail = _sanitize_error_detail(error.message)
        if detail and detail != error.code:
            err_payload["message"] = detail
        reason = _normalize_upstream_reason(error.upstream_reason)
        if reason:
            err_payload["upstream_reason"] = reason
        action_url = _safe_google_action_url(error.validation_url)
        if action_url:
            err_payload["validation_url"] = action_url
        result = {"state": "failed", "text": "", "error": err_payload}
    except (ValueError, RecursionError):
        result = {
            "state": "failed",
            "text": "",
            "error": {"code": "gemini_inference_invalid_output"},
        }
    sys.stdout.write(json.dumps(result, ensure_ascii=False, separators=(",", ":")))
    sys.stdout.flush()
    return 0


if __name__ == "__main__":
    if sys.argv[1:] == ["--request-worker"]:
        raise SystemExit(_worker_main())
    if sys.argv[1:2] == ["--launch-native"] and len(sys.argv) > 2:
        raise SystemExit(_launch_native(sys.argv[2:]))
