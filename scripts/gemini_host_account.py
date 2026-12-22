import base64
import fcntl
import json
import os
import re
import secrets
import stat
import subprocess
import sys
import threading
import time
from concurrent.futures import ThreadPoolExecutor
from contextlib import contextmanager
from datetime import datetime, timezone
from typing import NamedTuple, Optional
from urllib.parse import urlencode, urlsplit

DEFAULT_TOKEN_REFRESH_SKEW_SECONDS = 60
_PROFILE_REFRESH_LOCKS_GUARD = threading.Lock()
_PROFILE_REFRESH_LOCKS = {}


MODEL = re.compile(r"[a-z0-9][a-z0-9._-]{0,99}\Z")
ACCESS_TOKEN_RE = re.compile(r"[A-Za-z0-9._~+/-]{1,4096}={0,2}\Z")
REFRESH_TOKEN_RE = re.compile(r"1//[0-9A-Za-z._~+/-]{6,2048}\Z")
GOOGLE_OAUTH_TOKEN_URL = "https://oauth2.googleapis.com/token"
GOOGLE_WIF_TOKEN_URL = "https://sts.googleapis.com/v1/oauthtoken"
OAUTH_CLIENT_ENV_KEYS = (
    "KIN_GEMINI_OAUTH_CONSUMER_CLIENT_ID",
    "KIN_GEMINI_OAUTH_CONSUMER_CLIENT_SECRET",
    "KIN_GEMINI_OAUTH_CLOUD_CLIENT_ID",
    "KIN_GEMINI_OAUTH_CLOUD_CLIENT_SECRET",
    "KIN_GEMINI_OAUTH_ENTERPRISE_CLIENT_ID",
    "KIN_GEMINI_OAUTH_ENTERPRISE_CLIENT_SECRET",
    "KIN_GEMINI_OAUTH_GEMINICLI_CLIENT_ID",
    "KIN_GEMINI_OAUTH_GEMINICLI_CLIENT_SECRET",
    "KIN_GEMINI_OAUTH_WIF_CLIENT_ID",
)


def _resolve_oauth_clients(oauth_clients=None):
    source = oauth_clients if isinstance(oauth_clients, dict) else os.environ

    def read_cfg(key):
        value = source.get(key)
        if not isinstance(value, str):
            return None
        trimmed = value.strip()
        return trimmed or None

    resolved = {}
    for name, id_key, sec_key, auth_tag in (
        (
            "consumer",
            "KIN_GEMINI_OAUTH_CONSUMER_CLIENT_ID",
            "KIN_GEMINI_OAUTH_CONSUMER_CLIENT_SECRET",
            "consumer",
        ),
        (
            "cloud",
            "KIN_GEMINI_OAUTH_CLOUD_CLIENT_ID",
            "KIN_GEMINI_OAUTH_CLOUD_CLIENT_SECRET",
            "gcp",
        ),
        (
            "enterprise",
            "KIN_GEMINI_OAUTH_ENTERPRISE_CLIENT_ID",
            "KIN_GEMINI_OAUTH_ENTERPRISE_CLIENT_SECRET",
            "consumer",
        ),
        (
            "geminicli",
            "KIN_GEMINI_OAUTH_GEMINICLI_CLIENT_ID",
            "KIN_GEMINI_OAUTH_GEMINICLI_CLIENT_SECRET",
            "consumer",
        ),
    ):
        client_id = read_cfg(id_key)
        if client_id:
            resolved[name] = (
                GOOGLE_OAUTH_TOKEN_URL,
                client_id,
                read_cfg(sec_key),
                auth_tag,
            )
    wif_id = read_cfg("KIN_GEMINI_OAUTH_WIF_CLIENT_ID")
    if wif_id:
        resolved["wif"] = (GOOGLE_WIF_TOKEN_URL, wif_id, None, "gcp")
    return resolved
GOOGLE_USERINFO = "https://www.googleapis.com/oauth2/v2/userinfo"
CODE_ASSIST = "https://cloudcode-pa.googleapis.com/v1internal:"
CODE_ASSIST_DAILY = "https://daily-cloudcode-pa.googleapis.com/v1internal:"
CODE_ASSIST_SANDBOX = "https://daily-cloudcode-pa.sandbox.googleapis.com/v1internal:"
ANTIGRAVITY_IDE_VERSION = "4.3.0"
NATIVE_OAUTH_USER_AGENT = "Go-http-client/1.1"
ANTIGRAVITY_VERSION = "2.34.0"
ANTIGRAVITY_HUB_CL = "1026637980"
ANTIGRAVITY_API_CLIENT = "gl-node/22.21.1"
AGY_CLI_UA_TEMPLATE = (
    "antigravity/cli/{version} (aidev_client; os_type={os_type}; arch=amd64; "
    "cl={cl}; auth_method=consumer)"
)
# The AGY build used when the host cannot read the installed one (version and cl as a pair).
AGY_CLI_DEFAULT_BUILD = ("1.6.0", "1046865824")
AGY_CONSUMER_USER_AGENT = AGY_CLI_UA_TEMPLATE.replace("{version}", AGY_CLI_DEFAULT_BUILD[0]).replace(
    "{cl}", AGY_CLI_DEFAULT_BUILD[1]
)
OAUTH_REFRESH_INVALID_GRANT_BACKOFF_SECS = 0.5
OAUTH_REFRESH_429_BACKOFF_SECS = 1.5
LOAD_ASSIST_429_BACKOFF_SECS = 0.5
_STRICT_PROXY_SCHEMES = ("socks5h", "socks5", "http", "https")


def _normalize_platform(platform):
    raw = platform.strip().lower() if isinstance(platform, str) else ""
    if raw in ("win", "win32", "windows", "windows_amd64"):
        return "windows"
    return "linux"


def build_hub_user_agent(platform=None):
    os_type = _normalize_platform(platform)
    return (
        f"antigravity/hub/{ANTIGRAVITY_VERSION} "
        f"(aidev_client; os_type={os_type}; arch=amd64; cl={ANTIGRAVITY_HUB_CL})"
    )


def _normalize_strict_proxy_url(proxy_url):
    if not isinstance(proxy_url, str):
        return None
    trimmed = proxy_url.strip()
    if not trimmed or len(trimmed) > 4096 or any(ch in trimmed for ch in "\r\n\x00"):
        return None
    try:
        parsed = urlsplit(trimmed)
    except ValueError:
        return None
    scheme = (parsed.scheme or "").lower()
    if scheme not in _STRICT_PROXY_SCHEMES:
        return None
    if not parsed.hostname or parsed.query or parsed.fragment:
        return None
    try:
        port = parsed.port
    except ValueError:
        return None
    if port is None:
        if scheme not in ("http", "https"):
            return None
    elif not 1 <= port <= 65535:
        return None
    if scheme == "socks5":
        return "socks5h://" + trimmed[len("socks5://") :]
    return trimmed


def build_hub_fallback_user_agents(platform=None):
    os_type = _normalize_platform(platform)
    return (f"antigravity/hub/{ANTIGRAVITY_VERSION} {os_type}/amd64",)


ANTIGRAVITY_USER_AGENT = build_hub_user_agent("linux")
ANTIGRAVITY_FALLBACK_USER_AGENTS = build_hub_fallback_user_agents("linux")
GEMINI_API = "https://generativelanguage.googleapis.com/v1beta"
GEMINI_MODELS = GEMINI_API + "/models?pageSize=1000"
ENV = {"PATH": "/usr/sbin:/usr/bin:/sbin:/bin:/usr/local/bin", "LANG": "C.UTF-8"}
TOKEN_DIR = "home/.gemini/antigravity-cli"
TOKEN_NAME = "antigravity-oauth-token"
TOKEN_NAME_UNIFIED = f"{TOKEN_NAME}-unified"
TOKEN_SESSION = f"{TOKEN_NAME_UNIFIED}-session"
TOKEN_NAMES = (TOKEN_NAME, TOKEN_NAME_UNIFIED)
TOKEN_FILE = f"{TOKEN_DIR}/{TOKEN_NAME}"


@contextmanager
def token_directory(profile, *, host_uid=None):
    # The account subprocess only has traversal permission on the 0711 profile.
    flags = os.O_DIRECTORY | os.O_NOFOLLOW | getattr(os, "O_PATH", os.O_RDONLY)
    fd = os.open(profile, flags)
    try:
        info = os.fstat(fd)
        uid = os.getuid() if host_uid is None else host_uid
        owners = (0, uid) if host_uid is None else (0,)
        private = info.st_uid in owners and not info.st_mode & 0o022
        for part in TOKEN_DIR.split("/"):
            child = os.open(part, flags, dir_fd=fd)
            os.close(fd)
            fd = child
            info = os.fstat(fd)
            if info.st_uid != uid or info.st_mode & 0o077:
                private = False
        if not private:
            # Historical account-only profiles may have traversable directories.
            if host_uid is not None:
                raise ValueError("non-private credential directory")
            try:
                os.stat(TOKEN_SESSION, dir_fd=fd, follow_symlinks=False)
            except FileNotFoundError:
                pass
            else:
                raise ValueError("non-private session directory")
        yield fd
    finally:
        os.close(fd)


def _private_file(dir_fd, name, uid, limit):
    fd = os.open(name, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK, dir_fd=dir_fd)
    with os.fdopen(fd, "rb") as stream:
        info = os.fstat(fd)
        if (
            not stat.S_ISREG(info.st_mode)
            or info.st_uid != uid
            or info.st_mode & 0o077
            or info.st_nlink != 1
            or info.st_size > limit
        ):
            raise ValueError("unsafe credential file")
        raw = stream.read(limit + 1)
        if len(raw) > limit:
            raise ValueError("oversized credential file")
        return raw


def _nested_token_doc(data):
    """Expose flat AGY credentials through the same interface as a nested token."""
    if not isinstance(data, dict) or "token" in data:
        return data
    doc = dict(data)
    fields = ("access_token", "refresh_token", "id_token", "token_type", "scope", "expiry", "expires_at", "expiresAt")
    doc["token"] = {key: doc.pop(key) for key in fields if key in doc}
    return doc


def read_profile_token(dir_fd, uid, *, names=TOKEN_NAMES, allow_refresh_only=False):
    """AGY's session marker is authoritative, even when it contains zero bytes."""
    try:
        marker = _private_file(dir_fd, TOKEN_SESSION, uid, 4096)
    except FileNotFoundError:
        marker = None
    # Older logins can have a lone unified file without a session marker (#4392).
    candidates = (TOKEN_NAME_UNIFIED,) if marker is not None else TOKEN_NAMES
    refresh_only = None
    for name in candidates:
        if name not in names:
            continue
        try:
            raw = _private_file(dir_fd, name, uid, 16384)
            data = _nested_token_doc(json.loads(raw))
        except (FileNotFoundError, ValueError, RecursionError):
            continue
        credential = data.get("token") if isinstance(data, dict) else None
        if not isinstance(credential, dict):
            continue
        access = credential.get("access_token")
        if isinstance(access, str) and ACCESS_TOKEN_RE.fullmatch(access):
            return data, name, raw, marker
        if allow_refresh_only and refresh_only is None and _token_has_refresh(data):
            refresh_only = data, name, raw, marker
    if marker is not None:
        raise ValueError("unified session credential unavailable")
    return refresh_only or (None, None, None, None)


class _TokenSnapshot(NamedTuple):
    name: str
    raw: bytes
    marker: Optional[bytes]


def _read_token_snapshot(profile):
    try:
        with token_directory(profile) as fd:
            data, name, raw, marker = read_profile_token(fd, os.getuid(), allow_refresh_only=True)
    except (OSError, ValueError):
        return None, None
    if data is None:
        return None, None
    if name == TOKEN_NAME_UNIFIED:
        data.setdefault("unified", True)
    return data, _TokenSnapshot(name, raw, marker)


def read_token(profile, *, with_name=False):
    data, snapshot = _read_token_snapshot(profile)
    if with_name:
        return data, snapshot.name if snapshot else None
    return data


def profile_token_name(profile, *, default=TOKEN_NAME):
    """Name of the token file already present in a profile, else `default`.

    Refreshed bytes go back under the name they were read from, so a refresh never
    leaves a second, stale token file for AGY to pick instead (#4392).
    """
    try:
        with token_directory(profile) as fd:
            _, name, _, _ = read_profile_token(fd, os.getuid(), allow_refresh_only=True)
            return name or default
    except (OSError, ValueError):
        return None


class _RefreshConflict(Exception):
    """A native writer rotated the profile or the proposed refresh is not newer."""


def _write_token(profile, token_doc, *, name=None, expected=None):
    try:
        with token_directory(profile) as parent:
            if expected is None:
                _, current, _, _ = read_profile_token(parent, os.getuid(), allow_refresh_only=True)
                if name is not None and current != name:
                    return False
                token_name = current or TOKEN_NAME
            else:
                token_name = expected.name
            staging = f".{token_name}.{secrets.token_hex(8)}"
            fd = os.open(staging, os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o600, dir_fd=parent)
            try:
                with os.fdopen(fd, "w", encoding="utf-8") as stream:
                    json.dump(token_doc, stream)
                    stream.flush()
                    os.fchmod(fd, 0o600)
                    os.fsync(fd)
                if expected is not None:
                    # The native runtime does not share our flock. Check the exact
                    # pre-request file again after staging, just before replacement.
                    latest, current, raw, marker = read_profile_token(
                        parent, os.getuid(), allow_refresh_only=True
                    )
                    if (current, raw, marker) != expected:
                        raise _RefreshConflict
                    disk_expiry = _token_expiry_ms(latest)
                    new_expiry = _token_expiry_ms(token_doc)
                    if disk_expiry is not None and (new_expiry is None or disk_expiry >= new_expiry):
                        raise _RefreshConflict
                os.replace(staging, token_name, src_dir_fd=parent, dst_dir_fd=parent)
                return True
            except BaseException:
                os.unlink(staging, dir_fd=parent)
                raise
    except (OSError, ValueError):
        return False


def _read_cached_project_id(profile):
    path = os.path.join(
        profile, "home/.gemini/antigravity-cli/cache/default_project_id.txt"
    )
    try:
        descriptor = os.open(path, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK)
        with os.fdopen(descriptor, "rb") as stream:
            info = os.fstat(stream.fileno())
            if (
                not stat.S_ISREG(info.st_mode)
                or info.st_uid != os.getuid()
                or info.st_size > 512
            ):
                return None
            raw = stream.read(513).decode("utf-8", errors="replace").strip()
            return raw[:128] if raw else None
    except OSError:
        return None


def _token_expiry_ms(token_doc):
    if not isinstance(token_doc, dict):
        return None
    cred = token_doc.get("token") if isinstance(token_doc.get("token"), dict) else token_doc
    if not isinstance(cred, dict):
        return None
    expiry = cred.get("expiry") or cred.get("expires_at") or cred.get("expiresAt")
    if type(expiry) in (int, float) and expiry > 0:
        return int(expiry) if expiry >= 10_000_000_000 else int(expiry * 1000)
    if isinstance(expiry, str) and expiry.strip():
        normalized = expiry.strip()
        if normalized.endswith("Z"):
            normalized = normalized[:-1] + "+00:00"
        try:
            parsed = datetime.fromisoformat(normalized)
            if parsed.tzinfo is None:
                parsed = parsed.replace(tzinfo=timezone.utc)
            return int(parsed.replace(microsecond=0).timestamp()) * 1000 + parsed.microsecond // 1000
        except (ValueError, OverflowError, OSError):
            return None
    return None


def _token_has_refresh(token_doc):
    if not isinstance(token_doc, dict):
        return False
    cred = token_doc.get("token") if isinstance(token_doc.get("token"), dict) else token_doc
    if not isinstance(cred, dict):
        return False
    rt = cred.get("refresh_token") or cred.get("refreshToken")
    return isinstance(rt, str) and bool(REFRESH_TOKEN_RE.fullmatch(rt))


def _token_needs_refresh(token_doc, *, skew_seconds=DEFAULT_TOKEN_REFRESH_SKEW_SECONDS):
    if not isinstance(token_doc, dict):
        return True
    cred = token_doc.get("token") if isinstance(token_doc.get("token"), dict) else token_doc
    if not isinstance(cred, dict):
        return True
    access = cred.get("access_token") or cred.get("accessToken")
    if not isinstance(access, str) or not access.strip():
        return True
    expires_at_ms = _token_expiry_ms(token_doc)
    if expires_at_ms is None:
        return False
    return (expires_at_ms / 1000.0) <= time.time() + skew_seconds


def _redact_proxy_error(raw, proxy_url=None):
    text_val = raw.decode("utf-8", errors="replace").strip()[:240] if isinstance(raw, (bytes, bytearray)) else str(raw or "").strip()[:240]
    if isinstance(proxy_url, str) and proxy_url and proxy_url in text_val:
        text_val = text_val.replace(proxy_url, "[redacted proxy URL]")
    text_val = re.sub(r"(?:socks5h?|https?)://[^\s/?#<>\"`]*@[^\s<>\"`]*", "[redacted proxy URL]", text_val, flags=re.IGNORECASE)
    return text_val[:200]


_MAX_ERROR_PAYLOAD_BYTES = 65536
_MAX_RAW_ERROR_CHARS = 16384


def _unwrap_error_payload_dict(parsed):
    if isinstance(parsed, dict):
        return parsed
    if isinstance(parsed, list):
        for item in parsed:
            if isinstance(item, dict) and isinstance(item.get("error"), dict):
                return item
        for item in parsed:
            if isinstance(item, dict):
                return item
    return None


def _parse_non200_error_payload(raw_bytes):
    if not raw_bytes:
        return {}
    chunk = raw_bytes[:_MAX_ERROR_PAYLOAD_BYTES]
    try:
        parsed = json.loads(chunk)
        unwrapped = _unwrap_error_payload_dict(parsed)
        if unwrapped is not None:
            return unwrapped
    except ValueError:
        pass

    text_val = chunk.decode("utf-8", errors="replace").strip()
    if not text_val:
        return {}

    if "data:" in text_val:
        sse_fallback = None
        for line in text_val.splitlines():
            stripped = line.strip()
            if not stripped.startswith("data:"):
                continue
            data_str = stripped[5:].strip()
            if not data_str or data_str == "[DONE]":
                continue
            try:
                parsed = json.loads(data_str)
            except ValueError:
                continue
            unwrapped = _unwrap_error_payload_dict(parsed)
            if unwrapped is not None:
                if isinstance(unwrapped.get("error"), dict):
                    return unwrapped
                if sse_fallback is None:
                    sse_fallback = unwrapped
        if sse_fallback is not None:
            return sse_fallback

    return {"_raw_error": text_val[:_MAX_RAW_ERROR_CHARS]}


def get_json(proxy_url, url, header=None, body=None, *, timeout=10, stream_probe=False):
    strict_proxy = _normalize_strict_proxy_url(proxy_url)
    if not strict_proxy:
        return 0, {"_transport_error": "bound proxy_url is required (direct connection disabled)"}
    config_lines = [
        f"proxy = {json.dumps(strict_proxy)}\n",
        'noproxy = ""\n',
    ]
    has_user_agent = False
    if isinstance(header, str):
        if header.lower().startswith("user-agent:"):
            has_user_agent = True
        config_lines.append(f"header = {json.dumps(header)}\n")
    elif isinstance(header, (list, tuple)):
        for item in header:
            if isinstance(item, str) and item:
                if item.lower().startswith("user-agent:"):
                    has_user_agent = True
                config_lines.append(f"header = {json.dumps(item)}\n")
    if not has_user_agent:
        config_lines.append(f"header = {json.dumps(f'User-Agent: {NATIVE_OAUTH_USER_AGENT}')}\n")
    args = [
        "curl",
        "--disable",
        "--http1.1",
        "--silent",
        "--show-error",
        "--config",
        "-",
        "--proto",
        "=https",
        "--connect-timeout",
        "6",
        "--max-time",
        str(timeout),
        "--max-filesize",
        "2097152",
        "--write-out",
        "\n%{http_code}",
        url,
    ]
    if stream_probe:
        config_lines.append('header = "Accept: text/event-stream"\n')
        args.append("--no-buffer")
    if body is not None:
        config_lines.append(
            f"data-binary = {json.dumps(json.dumps(body, ensure_ascii=True))}\n"
        )
        args += ["--header", "Content-Type: application/json"]
    config = "".join(config_lines)
    try:
        output = subprocess.run(
            args,
            input=config.encode(),
            capture_output=True,
            timeout=timeout + 2,
            env=ENV,
        )
        if output.returncode != 0:
            stderr_msg = _redact_proxy_error(output.stderr, proxy_url)
            return 0, {"_transport_error": stderr_msg or f"curl exit {output.returncode}"}
        raw, _, status = output.stdout.rpartition(b"\n")
        status = int(status)
        if status != 200:
            return status, _parse_non200_error_payload(raw)
        if stream_probe:
            return (status, {"_stream_ok": True})
        data = json.loads(raw)
        return (status, data) if isinstance(data, dict) else (0, {})
    except (OSError, subprocess.SubprocessError, ValueError):
        return 0, {"_transport_error": "request failed or timed out"}


def _post_code_assist_probe(proxy_url, url, headers, body, *, timeout=6, stream_probe=True):
    return get_json(
        proxy_url,
        url,
        headers,
        body,
        timeout=timeout,
        stream_probe=stream_probe,
    )


def _sanitize_error_message(raw, limit=220):
    if not isinstance(raw, str):
        return None
    cleaned = re.sub(r"\s+", " ", raw).strip()
    if not cleaned:
        return None
    return cleaned[:limit]


def classify_http_error(status, payload, *, default_code="gemini_inference_failed", eligibility_reason=None):
    err_obj = payload.get("error") if isinstance(payload, dict) and isinstance(payload.get("error"), dict) else {}
    raw_msg = (
        err_obj.get("message")
        or (payload.get("error_description") if isinstance(payload, dict) else None)
        or (payload.get("message") if isinstance(payload, dict) else None)
        or (payload.get("_transport_error") if isinstance(payload, dict) else None)
        or (payload.get("_raw_error") if isinstance(payload, dict) else None)
    )
    msg = _sanitize_error_message(raw_msg)
    reason = None
    validation_url = None
    appeal_url = None
    details = err_obj.get("details") if isinstance(err_obj.get("details"), list) else []
    for item in details:
        if not isinstance(item, dict):
            continue
        if not reason and isinstance(item.get("reason"), str) and item.get("reason").strip():
            reason = item["reason"].strip().upper()
        meta = item.get("metadata") if isinstance(item.get("metadata"), dict) else {}
        for key in ("validation_url", "validationUrl", "verification_url", "verificationUrl", "appeal_url", "appealUrl", "url"):
            val = meta.get(key)
            if not validation_url:
                candidate = safe_google_validation_url(val)
                if candidate:
                    validation_url = candidate
            if not appeal_url:
                candidate = safe_google_appeal_url(val)
                if candidate:
                    appeal_url = candidate
        if isinstance(item.get("links"), list):
            for link in item["links"]:
                if isinstance(link, dict):
                    link_url = link.get("url")
                    if not validation_url:
                        candidate = safe_google_validation_url(link_url)
                        if candidate:
                            validation_url = candidate
                    if not appeal_url:
                        candidate = safe_google_appeal_url(link_url)
                        if candidate:
                            appeal_url = candidate

    eligibility = None
    if status == 0:
        return {
            "error_code": "gemini_proxy_error",
            "error_message": msg or "无法通过绑定代理连接 Google 上游",
            "http_status": 0,
        }
    if _is_proxy_edge_response(status, payload):
        # Non-JSON HTML 401/403 page from a proxy/edge layer (e.g. Google ÜberProxy in front of
        # the sandbox endpoint). It says nothing about the account, so never derive eligibility.
        return {
            "error_code": "gemini_proxy_error",
            "error_message": msg or f"上游代理或边缘节点拒绝请求 (HTTP {status})",
            "http_status": 502,
        }
    if status == 401:
        return {
            "error_code": "gemini_oauth_required",
            "error_message": msg or "Google OAuth 凭证已失效或被吊销 (401)",
            "http_status": 401,
        }
    reason = eligibility_reason or reason
    if reason == _UNSUPPORTED_GOOGLE_TOS or (
        not eligibility_reason
        and _UNSUPPORTED_GOOGLE_TOS in (err_obj.get("reason"), err_obj.get("reasonCode"), msg)
    ):
        return {**_GOOGLE_TOS_ERROR, "http_status": status}
    if status == 403 or eligibility_reason:
        is_tos = reason == "TOS_VIOLATION" or (
            isinstance(msg, str) and bool(_TOS_DISABLED_TEXT_RE.search(msg))
        )
        is_suspended = reason == "ACCOUNT_SUSPENDED" or (
            isinstance(msg, str) and bool(_ACCOUNT_SUSPENDED_TEXT_RE.search(msg))
        )
        upstream_reason = reason
        if is_tos:
            eligibility = "ineligible"
            code = "gemini_account_ineligible"
            upstream_reason = upstream_reason or "TOS_VIOLATION"
            fallback_msg = "Google 因违反服务条款已停用该账号 (403 TOS_VIOLATION)"
        elif is_suspended:
            eligibility = "ineligible"
            code = "gemini_account_suspended"
            upstream_reason = upstream_reason or "ACCOUNT_SUSPENDED"
            fallback_msg = "Google 已停用或封禁该账号的 Antigravity 服务 (403)"
        elif reason == "VALIDATION_REQUIRED" or validation_url:
            eligibility = "verification_required"
            code = "gemini_account_verification_required"
            upstream_reason = upstream_reason or "VALIDATION_REQUIRED"
            fallback_msg = "Google 要求完成账号身份验证 (403 VALIDATION_REQUIRED)"
        elif reason == "UNSUPPORTED_REGION":
            eligibility = "location_unsupported"
            code = "gemini_location_unsupported"
            fallback_msg = "当前账号或代理出口地区不受支持 (403 UNSUPPORTED_REGION)"
        elif reason == "UNSUPPORTED_CLIENT":
            eligibility = "client_unsupported"
            code = "gemini_client_unsupported"
            fallback_msg = "客户端版本或标识被拒绝 (403 UNSUPPORTED_CLIENT)"
        else:
            eligibility = "ineligible"
            code = "gemini_account_ineligible"
            suffix = reason if isinstance(reason, str) and reason.strip() else "403"
            fallback_msg = (
                f"Google 判定该账号不符合 Antigravity 资格或可能已被停用 ({suffix})；"
                "若上游为 TOS_VIOLATION 请在 Google 侧申诉或更换账号"
            )
        if not validation_url and not appeal_url:
            raw_scan = "\n".join(
                part
                for part in (
                    raw_msg if isinstance(raw_msg, str) else None,
                    payload.get("_raw_error") if isinstance(payload, dict) else None,
                )
                if isinstance(part, str) and part
            )
            scanned_validation, scanned_appeal = _scan_action_urls_from_text(raw_scan)
            if scanned_validation:
                validation_url = scanned_validation
            if scanned_appeal:
                appeal_url = scanned_appeal
            if validation_url and code == "gemini_account_ineligible" and not is_tos and not is_suspended:
                eligibility = "verification_required"
                code = "gemini_account_verification_required"
                upstream_reason = upstream_reason or "VALIDATION_REQUIRED"
                fallback_msg = "Google 要求完成账号身份验证 (403 VALIDATION_REQUIRED)"
        out = {
            "error_code": code,
            "error_message": msg or fallback_msg,
            "http_status": status,
            "eligibility": eligibility,
        }
        if upstream_reason:
            out["upstream_reason"] = upstream_reason
        if validation_url:
            out["validation_url"] = validation_url
        if appeal_url:
            out["appeal_url"] = appeal_url
        return out
    if status == 429:
        return {
            "error_code": "gemini_quota_exhausted",
            "error_message": msg or "账号配额已用尽 (429)",
            "http_status": 429,
        }
    if status == 502:
        return {
            "error_code": "gemini_proxy_error",
            "error_message": msg or "上游网关返回 502 错误",
            "http_status": 502,
        }
    if status == 503:
        return {
            "error_code": "gemini_upstream_unavailable",
            "error_message": msg or "Google 上游服务暂时不可用 (503)",
            "http_status": 503,
        }
    return {
        "error_code": default_code,
        "error_message": msg or f"Google 上游返回 HTTP {status}",
        "http_status": status if isinstance(status, int) else 0,
    }


def post_form_json(proxy_url, url, form_fields, *, timeout=10):
    strict_proxy = _normalize_strict_proxy_url(proxy_url)
    if not strict_proxy:
        return 0, {"_transport_error": "bound proxy_url is required (direct connection disabled)"}
    encoded = urlencode(form_fields)
    config_lines = [
        f"proxy = {json.dumps(strict_proxy)}\n",
        'noproxy = ""\n',
        f"header = {json.dumps(f'User-Agent: {NATIVE_OAUTH_USER_AGENT}')}\n",
        f"data-binary = {json.dumps(encoded)}\n",
    ]
    args = [
        "curl",
        "--disable",
        "--http1.1",
        "--silent",
        "--show-error",
        "--config",
        "-",
        "--proto",
        "=https",
        "--connect-timeout",
        "6",
        "--max-time",
        str(timeout),
        "--max-filesize",
        "1048576",
        "--header",
        "Content-Type: application/x-www-form-urlencoded",
        "--write-out",
        "\n%{http_code}",
        url,
    ]
    config = "".join(config_lines)
    try:
        output = subprocess.run(
            args,
            input=config.encode(),
            capture_output=True,
            timeout=timeout + 2,
            env=ENV,
        )
        if output.returncode != 0:
            stderr_msg = _redact_proxy_error(output.stderr, proxy_url)
            return 0, {"_transport_error": stderr_msg or f"curl exit {output.returncode}"}
        raw, _, status_raw = output.stdout.rpartition(b"\n")
        status = int(status_raw)
        try:
            data = json.loads(raw)
        except ValueError:
            data = {}
        return status, data if isinstance(data, dict) else {}
    except (OSError, subprocess.SubprocessError, ValueError):
        return 0, {"_transport_error": "request failed or timed out"}


def _oauth_client_order(auth_method=None, wif_provider=None, oauth_client_key=None, is_gcp_tos=None):
    provider = wif_provider.strip() if isinstance(wif_provider, str) else ""
    if provider:
        return ("wif",)
    client_key = oauth_client_key.strip().lower() if isinstance(oauth_client_key, str) else ""
    method_tag = auth_method.strip().lower() if isinstance(auth_method, str) else ""
    if client_key in ("gemini_cli", "geminicli") or method_tag in ("gemini_cli", "geminicli"):
        preferred = ("geminicli", "consumer", "enterprise", "cloud")
    elif (
        client_key in ("cloud", "gcp", "antigravity_gcp", "business_licensed_enterprise")
        or "gcp" in client_key
        or "vertex" in client_key
        or method_tag in ("business_licensed_enterprise", "gcp")
        or is_gcp_tos is True
    ):
        preferred = ("cloud", "enterprise", "consumer", "geminicli")
    elif client_key in ("antigravity_enterprise", "enterprise") or method_tag in (
        "antigravity_enterprise",
        "enterprise",
    ):
        preferred = ("enterprise", "consumer", "cloud", "geminicli")
    else:
        preferred = ("consumer", "cloud", "enterprise", "geminicli")
    return preferred


def _email_from_id_token(id_token):
    if not isinstance(id_token, str):
        return None
    parts = id_token.split(".")
    if len(parts) < 2 or not parts[1]:
        return None
    try:
        padded = parts[1] + "=" * (-len(parts[1]) % 4)
        claims = json.loads(base64.urlsafe_b64decode(padded.encode("ascii")).decode("utf-8"))
    except Exception:
        return None
    if not isinstance(claims, dict):
        return None
    email = claims.get("email")
    if not isinstance(email, str):
        return None
    cleaned = email.strip()
    if not cleaned or len(cleaned) > 254 or "@" not in cleaned:
        return None
    return cleaned


def refresh_oauth_token(
    proxy_url,
    refresh_token,
    *,
    auth_method=None,
    wif_provider=None,
    oauth_clients=None,
    oauth_client_key=None,
    oauth_client_id=None,
    is_gcp_tos=None,
):
    if not isinstance(refresh_token, str) or not REFRESH_TOKEN_RE.fullmatch(refresh_token):
        return {
            "state": "reauth_required",
            "error": "invalid_refresh_token",
            "error_kind": "grant_revoked",
            "http_status": 401,
        }
    provider = wif_provider.strip() if isinstance(wif_provider, str) else ""
    configured = _resolve_oauth_clients(oauth_clients)
    order = _oauth_client_order(
        auth_method=auth_method,
        wif_provider=provider,
        oauth_client_key=oauth_client_key,
        is_gcp_tos=is_gcp_tos,
    )
    hinted_client_id = (
        oauth_client_id.strip()
        if isinstance(oauth_client_id, str) and oauth_client_id.strip()
        else None
    )
    seen_ids = set()
    clients = []
    if hinted_client_id:
        for name in order:
            entry = configured.get(name)
            if entry and entry[1] == hinted_client_id and entry[1] not in seen_ids:
                seen_ids.add(entry[1])
                clients.append((name, *entry))
                break
    for name in order:
        entry = configured.get(name)
        if not entry:
            continue
        if entry[1] in seen_ids:
            continue
        seen_ids.add(entry[1])
        clients.append((name, *entry))
    if not clients:
        return {"state": "error", "error": "oauth_client_not_configured"}

    last_error = None
    last_message = None
    last_status = 0
    revoked_grant = None
    for idx, (client_key_name, token_url, client_id, client_secret, resolved_method) in enumerate(clients):
        form = {
            "client_id": client_id,
            "grant_type": "refresh_token",
            "refresh_token": refresh_token,
        }
        if client_secret:
            form["client_secret"] = client_secret
        status = 0
        data = {}
        err_code = ""
        for attempt in range(2):
            status, data = post_form_json(proxy_url, token_url, form, timeout=10)
            last_status = status
            if status == 200:
                access_token = data.get("access_token")
                if not isinstance(access_token, str) or not ACCESS_TOKEN_RE.fullmatch(access_token):
                    return {"state": "error", "error": "invalid_access_token"}
                raw_expires = data.get("expires_in")
                try:
                    expires_in = int(raw_expires) if raw_expires is not None else 3600
                except (TypeError, ValueError):
                    expires_in = 3600
                if expires_in <= 0 or expires_in > 31536000:
                    expires_in = 3600
                expiry_iso = datetime.fromtimestamp(
                    int(time.time()) + expires_in, timezone.utc
                ).strftime("%Y-%m-%dT%H:%M:%SZ")
                rotated = data.get("refresh_token")
                effective_rt = (
                    rotated
                    if isinstance(rotated, str) and REFRESH_TOKEN_RE.fullmatch(rotated)
                    else refresh_token
                )
                token_type = data.get("token_type")
                if not isinstance(token_type, str) or not token_type.strip():
                    token_type = "Bearer"
                token_doc = {
                    "token": {
                        "access_token": access_token,
                        "token_type": token_type,
                        "refresh_token": effective_rt,
                        "expiry": expiry_iso,
                    },
                    "auth_method": resolved_method,
                    "oauth_client_id": client_id,
                    "oauth_client_key": client_key_name,
                }
                if isinstance(is_gcp_tos, bool):
                    token_doc["is_gcp_tos"] = is_gcp_tos
                if provider:
                    token_doc["wif_provider"] = provider
                    token_doc["saved_wif_provider"] = provider
                id_token_email = _email_from_id_token(data.get("id_token"))
                if id_token_email:
                    token_doc["id_token_email"] = id_token_email
                    if not token_doc.get("principal_email"):
                        token_doc["principal_email"] = id_token_email
                return {"state": "ok", "token_doc": token_doc}

            err_code = data.get("error") if isinstance(data.get("error"), str) else ""
            last_error = err_code
            last_message = _sanitize_error_message(
                data.get("error_description") or data.get("_transport_error")
            )
            # Preserve an explicit invalid_grant response across any subsequent fallback
            # OAuth client attempts so a wrong client's unauthorized_client never masks
            # a genuinely revoked/expired refresh token. Only the client that minted the
            # token (the recorded oauth_client_id) is authoritative: a different client
            # answering invalid_grant is exactly what the cross-client fallback below
            # treats as "not this client's token", so it must not become sticky.
            if (
                status in (400, 401)
                and err_code == "invalid_grant"
                and revoked_grant is None
                and hinted_client_id
                and client_id == hinted_client_id
            ):
                revoked_grant = (status, last_message)
            # Align with Antigravity-Manager: back off on 429 rate-limit before a single retry,
            # and confirm invalid_grant once when no fallback OAuth client remains.
            if status == 429 and attempt == 0:
                if OAUTH_REFRESH_429_BACKOFF_SECS > 0:
                    time.sleep(OAUTH_REFRESH_429_BACKOFF_SECS)
                continue
            if (
                status in (400, 401)
                and err_code == "invalid_grant"
                and attempt == 0
                and idx + 1 >= len(clients)
            ):
                if OAUTH_REFRESH_INVALID_GRANT_BACKOFF_SECS > 0:
                    time.sleep(OAUTH_REFRESH_INVALID_GRANT_BACKOFF_SECS)
                continue
            break

        # Never cycle remaining OAuth clients on 429 rate-limit.
        if status == 429:
            break
        # Retry across remaining OAuth clients on client mismatch or confirmed invalid_grant.
        if (
            idx + 1 < len(clients)
            and status in (400, 401, 403)
            and err_code in ("unauthorized_client", "invalid_client", "invalid_grant")
        ):
            continue
        break

    err_lower = (last_error or "").strip().lower()
    if last_status == 429 and revoked_grant is None:
        out = {
            "state": "error",
            "error": err_lower or "rate_limited",
            "error_kind": "rate_limited",
            "http_status": 429,
        }
        if last_message:
            out["error_message"] = last_message
        return out
    if revoked_grant is not None:
        revoked_status, revoked_message = revoked_grant
        out = {
            "state": "reauth_required",
            "error": "invalid_grant",
            "error_kind": "grant_revoked",
            "http_status": revoked_status,
        }
        if revoked_message:
            out["error_message"] = revoked_message
        return out
    if last_status in (400, 401) and err_lower == "invalid_grant":
        out = {
            "state": "reauth_required",
            "error": "invalid_grant",
            "error_kind": "grant_revoked",
            "http_status": last_status,
        }
        if last_message:
            out["error_message"] = last_message
        return out
    if last_status in (400, 401, 403) and err_lower in ("invalid_client", "unauthorized_client"):
        out = {
            "state": "error",
            "error": err_lower,
            "error_kind": "oauth_client_mismatch",
            "http_status": last_status,
        }
        if last_message:
            out["error_message"] = last_message
        return out
    out = {
        "state": "error",
        "error": last_error
        or ("refresh_http_error" if last_status else "refresh_transport_error"),
        "error_kind": "transient",
        "http_status": last_status or 502,
    }
    if last_message:
        out["error_message"] = last_message
    return out


# Import fields that tell us the account type; with none of them, the refresh token is bare.
_ACCOUNT_TYPE_HINTS = (
    "auth_method",
    "unified",
    "is_gcp_tos",
    "wif_provider",
    "oauth_client_key",
    "oauth_client_id",
)


def _is_bare_cloud_refresh(oauth_token, token_doc):
    """True for a hint-free refresh token that only the cloud OAuth client accepted."""
    for key in _ACCOUNT_TYPE_HINTS:
        value = oauth_token.get(key)
        if isinstance(value, bool) or (isinstance(value, str) and value.strip()):
            return False
    return token_doc.get("oauth_client_key") == "cloud" and not token_doc.get("wif_provider")


def probe_oauth_refresh_import(proxy_url, oauth_token, *, oauth_clients=None, platform=None):
    if not isinstance(oauth_token, dict):
        return {"account": checked("error")}
    refresh_token = oauth_token.get("refresh_token")
    auth_method = oauth_token.get("auth_method")
    wif_provider = oauth_token.get("wif_provider")
    oauth_client_key = oauth_token.get("oauth_client_key")
    oauth_client_id_hint = text(oauth_token.get("oauth_client_id"), 256)
    is_gcp_tos = oauth_token.get("is_gcp_tos") if isinstance(oauth_token.get("is_gcp_tos"), bool) else None
    tos_accepted_hint = oauth_token.get("tos_accepted") if isinstance(oauth_token.get("tos_accepted"), bool) else None
    firebase_id_token = (
        oauth_token.get("firebase_id_token").strip()
        if isinstance(oauth_token.get("firebase_id_token"), str)
        and oauth_token.get("firebase_id_token").strip()
        else None
    )
    project_hint = text(oauth_token.get("project_id"))
    email_hint = text(oauth_token.get("principal_email") or oauth_token.get("email"), 254)
    refreshed = refresh_oauth_token(
        proxy_url,
        refresh_token,
        auth_method=auth_method,
        wif_provider=wif_provider,
        oauth_clients=oauth_clients,
        oauth_client_key=oauth_client_key,
        oauth_client_id=oauth_client_id_hint,
        is_gcp_tos=is_gcp_tos,
    )
    if refreshed.get("state") == "ok" and isinstance(refreshed.get("token_doc"), dict):
        token_doc = refreshed["token_doc"]
        # Which OAuth client accepted the refresh does not identify the account type.
        # An imported unified consumer token must stay `consumer` even when the cloud
        # client is the one that refreshed it, or AGY reports "not logged in" (#4392).
        declared_method = (
            auth_method.strip() if isinstance(auth_method, str) and auth_method.strip() else None
        )
        unified_hint = oauth_token.get("unified") is True
        if declared_method:
            token_doc["auth_method"] = declared_method
        elif unified_hint:
            token_doc["auth_method"] = "consumer"
        elif _is_bare_cloud_refresh(oauth_token, token_doc):
            # A bare refresh token that only the cloud client accepts is what AGY >= 1.5.2x
            # unified sign-in mints: AGY itself stores it as `consumer` + `unified` and
            # rejects `gcp` without a GCP project as "not logged in" (#4392). Explicit
            # hints (auth_method / unified / is_gcp_tos / WIF / client) always win.
            token_doc["auth_method"] = "consumer"
            unified_hint = True
        if unified_hint:
            token_doc["unified"] = True
        if oauth_client_id_hint and not token_doc.get("oauth_client_id"):
            token_doc["oauth_client_id"] = oauth_client_id_hint
        if isinstance(is_gcp_tos, bool) and "is_gcp_tos" not in token_doc:
            token_doc["is_gcp_tos"] = is_gcp_tos
        if isinstance(tos_accepted_hint, bool):
            token_doc["tos_accepted"] = tos_accepted_hint
        if firebase_id_token:
            # Persisted only to 0600 local token_doc; never returned in API views or logs.
            token_doc["firebase_id_token"] = firebase_id_token
        probe_doc = dict(token_doc)
        if project_hint and not probe_doc.get("project_id"):
            probe_doc["project_id"] = project_hint
        if email_hint and not probe_doc.get("principal_email"):
            probe_doc["principal_email"] = email_hint
        account = probe_oauth_token(proxy_url, probe_doc, imported=False, platform=platform)
        if account.get("http_status") == 429 or account.get("error_kind") == "rate_limited":
            out = {"account": account, "error_kind": "rate_limited", "http_status": 429}
            if isinstance(account.get("error_code"), str) and account["error_code"]:
                out["error"] = account["error_code"]
            if isinstance(account.get("error_message"), str) and account["error_message"]:
                out["error_message"] = account["error_message"]
            return out
        if account.get("state") in ("ok", "partial"):
            email = account.get("principal_email") or account.get("email") or token_doc.get("id_token_email") or email_hint
            if isinstance(email, str) and email:
                token_doc["principal_email"] = email
                if token_doc.get("auth_method") == "gcp":
                    token_doc["id_token_email"] = email
            if isinstance(account.get("tos_accepted"), bool):
                token_doc["tos_accepted"] = account["tos_accepted"]
            return {"account": account, "token_doc": token_doc}
        return {"account": account}

    err_code = refreshed.get("error")
    err_msg = refreshed.get("error_message")
    err_kind = refreshed.get("error_kind")
    http_status = refreshed.get("http_status")
    extra = {}
    if isinstance(err_code, str) and err_code:
        extra["error_code"] = err_code
    if isinstance(err_msg, str) and err_msg:
        extra["error_message"] = err_msg
    if isinstance(err_kind, str) and err_kind:
        extra["error_kind"] = err_kind
    if type(http_status) is int and 100 <= http_status <= 599:
        extra["http_status"] = http_status
    import_state = (
        "reauth_required"
        if err_kind == "oauth_client_mismatch"
        else (refreshed.get("state") or "error")
    )
    out = {"account": checked(import_state, **extra)}
    if isinstance(err_code, str) and err_code:
        out["error"] = err_code
    if isinstance(err_msg, str) and err_msg:
        out["error_message"] = err_msg
    if isinstance(err_kind, str) and err_kind:
        out["error_kind"] = err_kind
    if type(http_status) is int and 100 <= http_status <= 599:
        out["http_status"] = http_status
    return out


def checked(state, **data):
    return {
        "state": state,
        "checked_at": datetime.now(timezone.utc).isoformat(timespec="seconds"),
        **data,
    }


def text(value, limit=128):
    return value[:limit] if isinstance(value, str) and value else None


def tier(value):
    if isinstance(value, dict):
        return text(value.get("name")) or text(value.get("id"))
    return text(value)


_TIER_ID_RE = re.compile(r"[a-z0-9][a-z0-9._-]{0,63}")


def tier_id(value):
    # Google gives every Ultra plan the same display name ("Google AI Ultra"); only the id
    # (g1-ultra-tier vs g1-ultra-lite-tier) tells the plans apart.
    if not isinstance(value, dict):
        return None
    raw = value.get("id")
    return raw if isinstance(raw, str) and _TIER_ID_RE.fullmatch(raw) else None


def project_id_of(value):
    if isinstance(value, dict):
        identifier = value.get("id")
        if not isinstance(identifier, str) or not identifier.strip():
            identifier = value.get("projectId")
        value = identifier
    if not isinstance(value, str):
        return None
    project = value.strip()
    # AGY creates this local workspace placeholder even before the user signs in.
    if not project or len(project) > 128 or project.lower() == "default-cli-project":
        return None
    return project


def _probe_project(profile, token, project_id):
    return (
        project_id_of(project_id)
        or project_id_of(token.get("project_id"))
        or project_id_of(_read_cached_project_id(profile))
    )


_UNSUPPORTED_GOOGLE_TOS = "GOOGLE_TOS_NOT_SUPPORTED_BY_CLIENT"
_GOOGLE_TOS_ERROR = {
    "eligibility": "client_unsupported",
    "upstream_reason": _UNSUPPORTED_GOOGLE_TOS,
    "error_code": "gemini_client_unsupported",
    "error_message": (
        "Google 提示当前客户端不支持此账号所需的服务条款"
        "（GOOGLE_TOS_NOT_SUPPORTED_BY_CLIENT），请在官方 agy 中确认账号资格和条款后重试"
    ),
}
_BLOCKING_INELIGIBLE_REASONS = frozenset(
    {"VALIDATION_REQUIRED", "UNSUPPORTED_REGION", "UNSUPPORTED_CLIENT", "TOS_VIOLATION"}
)
_ONBOARD_BLOCKING_REASONS = frozenset(
    {"VALIDATION_REQUIRED", "UNSUPPORTED_REGION", "TOS_VIOLATION"}
)
_GOOGLE_VALIDATION_URL = re.compile(
    r"https://accounts\.google\.com/[A-Za-z0-9._~:/?\[\]@!$&'()*+,;=%-]{1,2000}\Z"
)
_GOOGLE_APPEAL_URL = re.compile(
    r"https://(?:forms\.gle/[A-Za-z0-9_-]{6,64}|support\.google\.com/[A-Za-z0-9._~:/?\[\]@!$&'()*+,;=%-]{1,1800})\Z"
)
_ACTION_URL_TEXT_RE = re.compile(
    r"https://(?:accounts\.google\.com|support\.google\.com|forms\.gle)/(?:\\u00[0-9a-fA-F]{2}|\\/|[^\s\"'<>\\])+"
)
_SAFE_URL_SECRET_RE = re.compile(
    r"(?:Bearer\s+\S+|(?:ya29\.|1//|4/0|AIza|eyJ[\w-]+\.)[^\s\"'<>]*|postgres(?:ql)?://[^\s\"'<>]+|[a-z][a-z0-9+.-]*://[^\s/\"'<>]*@[^\s\"'<>]*)",
    re.IGNORECASE,
)
_UNICODE_ESCAPE_RE = re.compile(r"\\u[0-9a-fA-F]{4}")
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
_SAFE_QUERY_KEY_RAW_RE = re.compile(r"[A-Za-z0-9._~+%-]+\Z")
_SAFE_QUERY_VAL_RAW_RE = re.compile(r"[A-Za-z0-9._~:/?@!$'()*+,;=%-]+\Z")
_SAFE_QUERY_KEY_DECODED_RE = re.compile(r"[A-Za-z][A-Za-z0-9_.-]{0,63}\Z")
_SAFE_ACTION_PATH_RE = re.compile(r"/[A-Za-z0-9._~/-]+\Z")
_SAFE_CONTINUE_PATH_RE = re.compile(r"/[A-Za-z0-9._~/-]*\Z")
_SAFE_FORMS_PATH_RE = re.compile(r"/[A-Za-z0-9_-]{6,64}\Z")
_TOS_DISABLED_TEXT_RE = re.compile(
    r"terms of service|service has been disabled in this account", re.IGNORECASE
)
_ACCOUNT_SUSPENDED_TEXT_RE = re.compile(
    r"\baccount\s+(?:has been\s+|is\s+)?(?:suspended|disabled|banned)\b", re.IGNORECASE
)
_PROXY_EDGE_PAGE_RE = re.compile(
    r"<html|<!doctype|uberproxy|&uuml;berproxy|überproxy|cloudflare|cf-ray|just a moment",
    re.IGNORECASE,
)


def _is_proxy_edge_response(status, payload):
    """True for a non-JSON HTML 401/403 page from a proxy/edge layer.

    get_json() stores non-JSON error bodies as ``_raw_error``; structured Google API errors
    (``{"error": {...}}``) are never treated as proxy/edge responses.
    """
    if status not in (401, 403) or not isinstance(payload, dict):
        return False
    if isinstance(payload.get("error"), dict):
        return False
    raw = payload.get("_raw_error")
    return isinstance(raw, str) and bool(_PROXY_EDGE_PAGE_RE.search(raw))


def _percent_decode_once_strict(text_val):
    out = bytearray()
    raw = text_val.encode("utf-8", errors="surrogatepass")
    i = 0
    while i < len(raw):
        b = raw[i]
        if b == 0x25:  # %
            if i + 2 >= len(raw):
                return None
            hex_bytes = raw[i + 1 : i + 3]
            try:
                val = int(hex_bytes.decode("ascii"), 16)
            except (UnicodeDecodeError, ValueError):
                return None
            if len(hex_bytes) != 2 or not all(
                0x30 <= h <= 0x39 or 0x41 <= h <= 0x46 or 0x61 <= h <= 0x66 for h in hex_bytes
            ):
                return None
            if val <= 0x1F or val == 0x7F:
                return None
            out.append(val)
            i += 3
        else:
            out.append(b)
            i += 1
    try:
        decoded = out.decode("utf-8")
    except UnicodeDecodeError:
        return None
    if any(ord(ch) <= 0x1F or ord(ch) == 0x7F for ch in decoded):
        return None
    return decoded


def _has_url_secret_or_bad_encoding(value):
    cur = value
    for _ in range(3):
        if _SAFE_URL_SECRET_RE.search(cur):
            return True
        nxt = _percent_decode_once_strict(cur)
        if nxt is None:
            return True
        if nxt == cur:
            break
        cur = nxt
    return bool(_SAFE_URL_SECRET_RE.search(cur))


def _is_google_continue_host(host):
    h = (host or "").lower()
    return h == "google.com" or h.endswith(".google.com") or h.endswith(".google")


def _validate_google_action_query(query, depth):
    if not query:
        return True
    for segment in query.split("&"):
        if "=" not in segment:
            if segment.lower() == "authuser":
                continue
            return False
        raw_key, raw_val = segment.split("=", 1)
        if not raw_val:
            if raw_key.lower() == "authuser":
                continue
            return False
        if (
            not raw_key
            or not _SAFE_QUERY_KEY_RAW_RE.fullmatch(raw_key)
            or not _SAFE_QUERY_VAL_RAW_RE.fullmatch(raw_val)
        ):
            return False
        decoded_key = raw_key
        for _ in range(3):
            nxt = _percent_decode_once_strict(decoded_key)
            if nxt is None:
                return False
            if nxt == decoded_key:
                break
            decoded_key = nxt
        if not _SAFE_QUERY_KEY_DECODED_RE.fullmatch(decoded_key):
            return False
        lower_key = decoded_key.lower()
        if lower_key in _FORBIDDEN_ACTION_QUERY_KEYS:
            return False
        if lower_key in ("continue", "followup"):
            if depth >= 2:
                return False
            target = _percent_decode_once_strict(raw_val)
            if (
                target is None
                or not target
                or "#" in target
                or any(ch.isspace() or ord(ch) <= 0x1F or ord(ch) == 0x7F for ch in target)
                or _UNICODE_ESCAPE_RE.search(target)
            ):
                return False
            try:
                sub = urlsplit(target)
            except ValueError:
                return False
            if (
                sub.scheme != "https"
                or not sub.netloc
                or "@" in sub.netloc
                or ":" in sub.netloc
                or sub.username
                or sub.password
                or sub.port is not None
                or sub.fragment
                or not _is_google_continue_host(sub.hostname)
            ):
                return False
            sub_path = sub.path or ""
            if sub_path and (
                not _SAFE_CONTINUE_PATH_RE.fullmatch(sub_path)
                or "//" in sub_path
                or "\\" in sub_path
                or ".." in sub_path.split("/")
            ):
                return False
            if _has_url_secret_or_bad_encoding(target):
                return False
            if not _validate_google_action_query(sub.query, depth + 1):
                return False
        else:
            rounds = [raw_val]
            cur = raw_val
            for _ in range(3):
                nxt = _percent_decode_once_strict(cur)
                if nxt is None:
                    return False
                rounds.append(nxt)
                if nxt == cur:
                    break
                cur = nxt
            for item in rounds:
                lower_item = item.lower()
                if (
                    "http://" in lower_item
                    or "https://" in lower_item
                    or "//" in lower_item
                    or "javascript:" in lower_item
                    or "data:" in lower_item
                    or _SAFE_URL_SECRET_RE.search(item)
                ):
                    return False
    return True


def _validate_action_url_common(value):
    if not isinstance(value, str) or len(value) > 2048:
        return None
    candidate = value.strip()
    if (
        not candidate
        or "#" in candidate
        or any(ch.isspace() or ord(ch) <= 0x1F or ord(ch) == 0x7F for ch in candidate)
        or _UNICODE_ESCAPE_RE.search(candidate)
    ):
        return None
    try:
        parts = urlsplit(candidate)
    except ValueError:
        return None
    if (
        parts.scheme != "https"
        or not parts.netloc
        or "@" in parts.netloc
        or ":" in parts.netloc
        or parts.username
        or parts.password
        or parts.port is not None
        or parts.fragment
        or parts.path.lower().startswith("/o/oauth2/")
        or not _SAFE_ACTION_PATH_RE.fullmatch(parts.path or "")
        or "//" in parts.path
        or "\\" in parts.path
        or ".." in parts.path.split("/")
        or _has_url_secret_or_bad_encoding(candidate)
        or not _validate_google_action_query(parts.query, 0)
    ):
        return None
    return candidate, parts


def _scan_action_urls_from_text(raw_text):
    if not isinstance(raw_text, str) or not raw_text:
        return None, None
    best_validation = None
    best_appeal = None
    for match in _ACTION_URL_TEXT_RE.finditer(raw_text):
        candidate = (
            match.group(0)
            .replace(r"\u0026", "&")
            .replace(r"\u003d", "=")
            .replace(r"\/", "/")
            .replace(r"\"", '"')
            .rstrip("\\")
            .strip()
        )
        v_url = safe_google_validation_url(candidate)
        if v_url:
            best_validation = v_url
            continue
        a_url = safe_google_appeal_url(candidate)
        if a_url and best_appeal is None:
            best_appeal = a_url
    return best_validation, best_appeal


def safe_google_validation_url(value):
    validated = _validate_action_url_common(value)
    if validated is None:
        return None
    candidate, parts = validated
    if parts.netloc.lower() != "accounts.google.com":
        return None
    return candidate if _GOOGLE_VALIDATION_URL.fullmatch(candidate) else None


def safe_google_appeal_url(value):
    validated = _validate_action_url_common(value)
    if validated is None:
        return None
    candidate, parts = validated
    origin_host = parts.netloc.lower()
    if origin_host == "forms.gle":
        if not _SAFE_FORMS_PATH_RE.fullmatch(parts.path or "") or parts.query:
            return None
        return candidate if _GOOGLE_APPEAL_URL.fullmatch(candidate) else None
    if origin_host == "support.google.com":
        return candidate if _GOOGLE_APPEAL_URL.fullmatch(candidate) else None
    return None


def _active_assist_tier(assist_data, unified_consumer):
    # Ignore alternative-tier failures on active accounts. A unified consumer may
    # have paidTier before Google has activated Code Assist or issued a project.
    if assist_data.get("currentTier"):
        return True
    if not assist_data.get("paidTier"):
        return False
    return not unified_consumer or bool(project_id_of(assist_data.get("cloudaicompanionProject")))


def parse_ineligibility(assist_data, *, unified_consumer=False):
    if not isinstance(assist_data, dict) or _active_assist_tier(assist_data, unified_consumer):
        return None, None
    ineligible = assist_data.get("ineligibleTiers")
    if not isinstance(ineligible, list):
        return None, None
    fallback = None
    for entry in ineligible:
        if not isinstance(entry, dict):
            continue
        reason = entry.get("reasonCode")
        if reason == "VALIDATION_REQUIRED":
            return "verification_required", safe_google_validation_url(
                entry.get("validationUrl")
            )
        if reason == "UNSUPPORTED_REGION":
            fallback = ("location_unsupported", None)
        elif reason == "TOS_VIOLATION" and fallback is None:
            fallback = ("ineligible", None)
        elif reason == "UNSUPPORTED_CLIENT" and fallback is None:
            fallback = ("client_unsupported", None)
        elif reason in _BLOCKING_INELIGIBLE_REASONS and fallback is None:
            fallback = ("ineligible", None)
    return fallback if fallback is not None else (None, None)


def verification_url(assist_data):
    """A safe action is independent of whether an alternative tier blocks use."""
    if not isinstance(assist_data, dict):
        return None
    entries = assist_data.get("ineligibleTiers")
    if not isinstance(entries, list):
        return None
    for entry in entries:
        if isinstance(entry, dict) and entry.get("reasonCode") == "VALIDATION_REQUIRED":
            url = safe_google_validation_url(entry.get("validationUrl"))
            if url:
                return url
    return None


def _consumer_tos_rejected(assist_data):
    if (assist_data.get("currentTier") or assist_data.get("paidTier")) and project_id_of(
        assist_data.get("cloudaicompanionProject")
    ):
        return False
    entries = assist_data.get("ineligibleTiers")
    return isinstance(entries, list) and any(
        isinstance(entry, dict)
        and entry.get("tierId") in (None, "free-tier")
        and entry.get("reasonCode") == _UNSUPPORTED_GOOGLE_TOS
        for entry in entries
    )


def select_onboard_tier(assist_data, *, unified_consumer=False):
    if not isinstance(assist_data, dict) or _active_assist_tier(assist_data, unified_consumer):
        return None
    blocking = _BLOCKING_INELIGIBLE_REASONS if unified_consumer else _ONBOARD_BLOCKING_REASONS
    ineligible = assist_data.get("ineligibleTiers")
    if isinstance(ineligible, list):
        for entry in ineligible:
            if isinstance(entry, dict) and entry.get("reasonCode") in blocking:
                return None
    if unified_consumer:
        # AGY 1.6 activates the consumer base tier even for Google One Pro. paidTier
        # describes the subscription, not the tierId used to allocate its project.
        return "free-tier"
    allowed = assist_data.get("allowedTiers")
    if not isinstance(allowed, list):
        return None
    fallback = None
    for entry in allowed:
        if not isinstance(entry, dict):
            continue
        tier_id = text(entry.get("id"))
        if not tier_id:
            continue
        if entry.get("isDefault") is True:
            return tier_id
        if fallback is None:
            fallback = tier_id
    return fallback


_MODEL_PROVIDER_MAP = {
    "MODEL_PROVIDER_GOOGLE": "google",
    "MODEL_PROVIDER_ANTHROPIC": "anthropic",
    "MODEL_PROVIDER_OPENAI": "openai",
}


def classify_model_provider(model, raw_provider=None):
    if isinstance(raw_provider, str):
        mapped = _MODEL_PROVIDER_MAP.get(raw_provider.strip().upper())
        if mapped:
            return mapped
    lower = model.lower()
    if lower.startswith("claude-"):
        return "anthropic"
    if lower.startswith(("gpt-", "o1", "o3", "o4", "chatgpt", "codex-")):
        return "openai"
    return "google"


def classify_quota_group(model, provider):
    if provider != "google":
        return "3p"
    if "argon" in model.lower():
        return "gemini-argon-wtu"
    return "gemini"


def model_catalog(data):
    entries = data.get("models")
    if not isinstance(entries, dict):
        return []
    catalog = []
    for model, info in list(entries.items())[:128]:
        if not MODEL.fullmatch(model) or not isinstance(info, dict):
            continue
        provider = classify_model_provider(model, info.get("modelProvider"))
        catalog.append(
            {
                "id": model,
                "provider": provider,
                "quota_group": classify_quota_group(model, provider),
            }
        )
    return sorted(catalog, key=lambda item: item["id"])


def models(data, is_api_key=False, *, chat_only=False):
    if is_api_key:
        entries = data.get("models")
        if not isinstance(entries, list):
            return []
        names = set()
        for entry in entries:
            name = entry.get("name") if isinstance(entry, dict) else None
            if not isinstance(name, str):
                continue
            if chat_only:
                methods = entry.get("supportedGenerationMethods")
                if not isinstance(methods, list) or "generateContent" not in methods:
                    continue
            if name.startswith("models/"):
                name = name[len("models/") :]
            if MODEL.fullmatch(name):
                names.add(name)
        return sorted(names)[:128]
    entries = data.get("models")
    if not isinstance(entries, dict):
        return [], []
    names, quotas = [], []
    for model, info in list(entries.items())[:128]:
        if not MODEL.fullmatch(model) or not isinstance(info, dict):
            continue
        names.append(model)
        quota = info.get("quotaInfo")
        if not isinstance(quota, dict):
            continue
        remaining = quota.get("remainingFraction")
        if type(remaining) not in (float, int) or not 0 <= remaining <= 1:
            continue
        quotas.append(
            {
                "model": model,
                "remaining_fraction": remaining,
                "reset_at": _normalize_reset_time(quota.get("resetTime")),
            }
        )
    return sorted(names), sorted(quotas, key=lambda quota: quota["model"])


def _normalize_reset_time(raw):
    cleaned = text(raw)
    if not cleaned:
        return None
    try:
        iso = cleaned[:-1] + "+00:00" if cleaned.endswith("Z") else cleaned
        parsed = datetime.fromisoformat(iso)
        if parsed.tzinfo is None:
            parsed = parsed.replace(tzinfo=timezone.utc)
        if parsed.timestamp() <= 0:
            return None
    except ValueError:
        pass
    return cleaned


def quota_groups(data):
    entries = data.get("groups")
    if not isinstance(entries, list):
        return []
    groups = []
    seen = set()
    for group in entries[:12]:
        if not isinstance(group, dict):
            continue
        name = text(group.get("displayName"))
        buckets = group.get("buckets")
        if not name or not isinstance(buckets, list):
            continue
        windows = []
        for bucket in buckets[:4]:
            if not isinstance(bucket, dict) or bucket.get("disabled") is True:
                continue
            identifier, period = bucket.get("bucketId"), bucket.get("window")
            if (
                not isinstance(identifier, str)
                or not MODEL.fullmatch(identifier)
                or identifier in seen
                or period not in ("5h", "weekly")
            ):
                continue
            remaining = bucket.get("remainingFraction")
            if remaining is not None and (
                type(remaining) not in (int, float) or not 0 <= remaining <= 1
            ):
                continue
            seen.add(identifier)
            windows.append(
                {
                    "id": identifier,
                    "period": period,
                    "remaining_fraction": remaining,
                    "reset_at": _normalize_reset_time(bucket.get("resetTime")),
                }
            )
        if windows:
            groups.append(
                {
                    "name": name,
                    "windows": sorted(windows, key=lambda window: window["period"]),
                }
            )
    return groups


def probe_api_key(proxy_url, api_key, *, chat_only=False):
    status, data = get_json(proxy_url, GEMINI_MODELS, f"x-goog-api-key: {api_key}")
    if status == 200 and isinstance(data.get("models"), list):
        return checked(
            "partial" if data.get("nextPageToken") else "ok",
            models=models(data, is_api_key=True, chat_only=chat_only),
        )
    err_info = classify_http_error(
        status,
        data,
        default_code="gemini_api_key_invalid" if status in (400, 401, 403) else "gemini_inference_failed",
    )
    if status in (400, 401, 403):
        err_info["error_code"] = "gemini_api_key_invalid"
    return checked(
        "reauth_required" if status in (400, 401, 403) else "error",
        error_code=err_info["error_code"],
        error_message=err_info["error_message"],
        http_status=err_info["http_status"],
    )


def _merge_refreshed_token_doc(existing_token, refreshed_doc):
    merged = dict(existing_token) if isinstance(existing_token, dict) else {}
    previous_client = merged.get("oauth_client_key")
    merged["token"] = dict(refreshed_doc["token"])
    # The account type is a property of the account, not of whichever OAuth client
    # happened to accept the refresh. A unified consumer token can be refreshed by the
    # cloud client, and overwriting `auth_method` with that client's tag flips a
    # `consumer` account to `gcp`, which AGY then rejects as "not logged in" (#4392).
    for extra_key in (
        "wif_provider",
        "saved_wif_provider",
        "oauth_client_id",
        "oauth_client_key",
        "is_gcp_tos",
        "tos_accepted",
        "principal_email",
        "id_token_email",
    ):
        if extra_key in refreshed_doc:
            merged[extra_key] = refreshed_doc[extra_key]
    existing_method = merged.get("auth_method")
    if not (isinstance(existing_method, str) and existing_method.strip()):
        if (
            merged.get("unified") is True
            and merged.get("is_gcp_tos") is not True
            and not merged.get("wif_provider")
            and not merged.get("saved_wif_provider")
            and previous_client in (None, "", "consumer", "cloud", "geminicli")
            and refreshed_doc.get("oauth_client_key") == "cloud"
        ):
            merged["auth_method"] = "consumer"
        elif isinstance(refreshed_doc.get("auth_method"), str) and refreshed_doc["auth_method"]:
            merged["auth_method"] = refreshed_doc["auth_method"]
    return merged


def _token_access_value(token_doc):
    if not isinstance(token_doc, dict):
        return None
    cred = token_doc.get("token") if isinstance(token_doc.get("token"), dict) else token_doc
    if not isinstance(cred, dict):
        return None
    access = cred.get("access_token") or cred.get("accessToken")
    return access.strip() if isinstance(access, str) and access.strip() else None


@contextmanager
def _profile_refresh_lock(profile):
    try:
        key = "none" if profile is None else os.path.normpath(os.fspath(profile))
    except TypeError:
        key = repr(profile)
    with _PROFILE_REFRESH_LOCKS_GUARD:
        thread_lock = _PROFILE_REFRESH_LOCKS.get(key)
        if thread_lock is None:
            thread_lock = threading.Lock()
            _PROFILE_REFRESH_LOCKS[key] = thread_lock
    with thread_lock:
        file_flags = (
            os.O_RDWR
            | os.O_CREAT
            | getattr(os, "O_NOFOLLOW", 0)
            | getattr(os, "O_CLOEXEC", 0)
        )
        lock_fd = None
        if profile is not None:
            try:
                with token_directory(profile) as dir_fd:
                    lock_fd = os.open(".oauth-refresh.lock", file_flags, 0o600, dir_fd=dir_fd)
                fcntl.flock(lock_fd, fcntl.LOCK_EX)
            except (OSError, TypeError, ValueError):
                if lock_fd is not None:
                    try:
                        os.close(lock_fd)
                    except OSError:
                        pass
                    lock_fd = None
        try:
            yield lock_fd is not None
        finally:
            if lock_fd is not None:
                try:
                    fcntl.flock(lock_fd, fcntl.LOCK_UN)
                except OSError:
                    pass
                try:
                    os.close(lock_fd)
                except OSError:
                    pass


def _refresh_profile_token(proxy_url, profile, token, *, oauth_clients=None, snapshot):
    credential = token.get("token") if isinstance(token, dict) else None
    if not isinstance(credential, dict):
        return None, None
    rt = credential.get("refresh_token") or credential.get("refreshToken")
    if not isinstance(rt, str) or not REFRESH_TOKEN_RE.fullmatch(rt):
        return None, None
    refreshed = refresh_oauth_token(
        proxy_url,
        rt,
        auth_method=token.get("auth_method"),
        wif_provider=token.get("wif_provider") or token.get("saved_wif_provider"),
        oauth_clients=oauth_clients,
        oauth_client_key=token.get("oauth_client_key"),
        oauth_client_id=token.get("oauth_client_id"),
        is_gcp_tos=token.get("is_gcp_tos") if isinstance(token.get("is_gcp_tos"), bool) else None,
    )
    if refreshed.get("state") == "ok" and isinstance(refreshed.get("token_doc"), dict):
        merged = _merge_refreshed_token_doc(token, refreshed["token_doc"])
        if not _write_token(profile, merged, expected=snapshot):
            return None, {
                "state": "error",
                "error": "token_write_failed",
                "error_kind": "transient",
                "error_message": "无法写入刷新后的 Google OAuth 凭证文件",
                "http_status": 500,
            }
        return merged, refreshed
    return None, refreshed


def _refresh_profile_token_locked(
    proxy_url,
    profile,
    fallback_token,
    *,
    oauth_clients=None,
    skew_seconds=DEFAULT_TOKEN_REFRESH_SKEW_SECONDS,
    force=False,
    stale_access_token=None,
):
    with _profile_refresh_lock(profile) as locked:
        if not locked:
            return None, {
                "state": "error", "error_kind": "transient", "error": "token_lock_failed",
                "error_message": "无法锁定本地 OAuth 凭证文件", "http_status": 500,
            }, False
        # Re-read under the lock, remembering which file won: a concurrent refresh may
        # have rotated the token already, and the write-back must stay on that name (#4392).
        current, snapshot = _read_token_snapshot(profile)
        if not isinstance(current, dict):
            return None, {"state": "reauth_required", "error_message": "本地 OAuth 凭证已不可用"}, False
        if not force:
            if stale_access_token is not None:
                current_access = _token_access_value(current)
                if current_access and current_access != stale_access_token:
                    return current, None, False
            elif not _token_needs_refresh(current, skew_seconds=skew_seconds):
                return current, None, False
        try:
            merged, refresh_res = _refresh_profile_token(
                proxy_url, profile, current, oauth_clients=oauth_clients, snapshot=snapshot
            )
        except _RefreshConflict:
            latest, winner = _read_token_snapshot(profile)
            if (
                winner is not None
                and winner.name == snapshot.name
                and winner.marker == snapshot.marker
                and _token_access_value(latest) != _token_access_value(current)
                and not _token_needs_refresh(latest, skew_seconds=0)
            ):
                return latest, None, False
            return None, {
                "state": "error", "error_kind": "transient", "error": "token_refresh_conflict",
                "error_message": "本地 OAuth 凭证已变化或刷新结果未延长有效期", "http_status": 409,
            }, False
        if merged is not None:
            return merged, refresh_res, True
        return None, refresh_res, False


FETCH_MODELS_TIMEOUT = 15
LOAD_ASSIST_FALLBACK_BUDGET_SECS = 20.0


def _fetch_available_models_request(
    proxy_url,
    headers,
    *,
    project_id=None,
    prefer_empty_body=False,
    timeout=FETCH_MODELS_TIMEOUT,
    deadline=None,
    bases=None,
):
    # Align with Antigravity-Manager (quota.rs): Daily -> Sandbox by default
    # (Prod cloudcode-pa returns conflicting quota readings vs Daily/Sandbox).
    endpoint_bases = tuple(bases) if bases else (CODE_ASSIST_DAILY, CODE_ASSIST_SANDBOX)
    last_status = 0
    last_data = {}
    for base_idx, base_url in enumerate(endpoint_bases):
        url = base_url + "fetchAvailableModels"
        if prefer_empty_body:
            bodies = [{}] + ([{"project": project_id}] if project_id else [])
        else:
            bodies = ([{"project": project_id}, {}] if project_id else [{}])
        should_fallback_base = False
        for body_idx, body in enumerate(bodies):
            req_timeout = timeout
            if deadline is not None:
                remaining = deadline - time.monotonic()
                if remaining < 2.0 and (base_idx > 0 or body_idx > 0):
                    return last_status, last_data
                req_timeout = max(4, min(timeout, int(remaining)))
            status, data = get_json(proxy_url, url, headers, body, timeout=req_timeout)
            if base_idx > 0 and _is_proxy_edge_response(status, data):
                # Fallback base sits behind a proxy/edge page (sandbox -> ÜberProxy 403):
                # keep the primary endpoint's result instead of surfacing the HTML 403.
                should_fallback_base = True
                break
            last_status, last_data = status, data
            if status == 200:
                parsed_names, _ = models(data)
                if parsed_names or body_idx + 1 >= len(bodies):
                    return status, data
                continue
            if status == 400 and body_idx + 1 < len(bodies):
                continue
            if status == 429 and base_idx + 1 < len(endpoint_bases):
                if LOAD_ASSIST_429_BACKOFF_SECS > 0:
                    if deadline is not None:
                        remaining = deadline - time.monotonic()
                        if remaining < 2.0:
                            return last_status, last_data
                        time.sleep(min(LOAD_ASSIST_429_BACKOFF_SECS, max(0.0, remaining - 2.0)))
                    else:
                        time.sleep(LOAD_ASSIST_429_BACKOFF_SECS)
                should_fallback_base = True
                break
            if status == 0 or status >= 500:
                should_fallback_base = True
                break
            return status, data
        if not should_fallback_base or base_idx + 1 >= len(endpoint_bases):
            break
    return last_status, last_data


def _fetch_quota_summary_request(
    proxy_url,
    headers,
    project_body,
    *,
    timeout=FETCH_MODELS_TIMEOUT,
    deadline=None,
    bases=None,
):
    endpoint_bases = tuple(bases) if bases else (CODE_ASSIST_DAILY, CODE_ASSIST_SANDBOX)
    last_status = 0
    last_data = {}
    for base_idx, base_url in enumerate(endpoint_bases):
        req_timeout = timeout
        if deadline is not None:
            remaining = deadline - time.monotonic()
            if remaining < 2.0 and base_idx > 0:
                return last_status, last_data
            req_timeout = max(4, min(timeout, int(remaining)))
        status, data = get_json(
            proxy_url,
            base_url + "retrieveUserQuotaSummary",
            headers,
            project_body,
            timeout=req_timeout,
        )
        if base_idx > 0 and _is_proxy_edge_response(status, data):
            # Same as fetchAvailableModels: a fallback proxy/edge page must not replace the
            # primary endpoint's 429/5xx with a 403 that would be read as an account verdict.
            continue
        last_status, last_data = status, data
        if status == 200 or status in (401, 403):
            return status, data
        if status == 429 and base_idx + 1 < len(endpoint_bases):
            if LOAD_ASSIST_429_BACKOFF_SECS > 0:
                if deadline is not None:
                    remaining = deadline - time.monotonic()
                    if remaining < 2.0:
                        return last_status, last_data
                    time.sleep(min(LOAD_ASSIST_429_BACKOFF_SECS, max(0.0, remaining - 2.0)))
                else:
                    time.sleep(LOAD_ASSIST_429_BACKOFF_SECS)
            continue
        if (status == 0 or status >= 500) and base_idx + 1 < len(endpoint_bases):
            continue
        return status, data
    return last_status, last_data


def _refresh_error_account(refresh_res):
    err = refresh_res.get("error") if isinstance(refresh_res, dict) else None
    err_kind = refresh_res.get("error_kind") if isinstance(refresh_res, dict) else None
    err_msg = refresh_res.get("error_message") if isinstance(refresh_res, dict) else None
    http_status = refresh_res.get("http_status") if isinstance(refresh_res, dict) else None
    if err == "oauth_client_not_configured" or err_kind == "oauth_client_not_configured":
        return checked(
            "error",
            error_code="gemini_oauth_client_not_configured",
            error_message=err_msg or "宿主未配置 OAuth 客户端凭证",
            http_status=503,
            error_kind="oauth_client_not_configured",
            token_refresh_failed=True,
        )
    if err_kind == "oauth_client_mismatch" or err in ("invalid_client", "unauthorized_client"):
        return checked(
            "error",
            error_code="gemini_oauth_client_mismatch",
            error_message=err_msg or "OAuth 客户端凭证与刷新令牌不匹配，请检查宿主 OAuth 配置",
            http_status=503,
            error_kind="oauth_client_mismatch",
            token_refresh_failed=True,
        )
    if err_kind == "rate_limited" or http_status == 429:
        return checked(
            "error",
            error_code="gemini_quota_exhausted",
            error_message=err_msg or "Google OAuth 刷新触发限流 (429)",
            http_status=429,
            error_kind="rate_limited",
            token_refresh_failed=True,
        )
    if isinstance(refresh_res, dict) and refresh_res.get("state") == "reauth_required":
        return checked(
            "reauth_required",
            error_code="gemini_oauth_required",
            error_message=err_msg or "Google OAuth 凭证刷新被拒绝，请重新完成授权",
            http_status=http_status if isinstance(http_status, int) and http_status > 0 else 401,
            error_kind=err_kind or "grant_revoked",
            token_refresh_failed=True,
        )
    return checked(
        "error",
        error_code="gemini_proxy_error",
        error_message=err_msg or "无法通过绑定代理刷新 Google OAuth 凭证",
        http_status=http_status if isinstance(http_status, int) and http_status > 0 else 502,
        error_kind=err_kind or "transient",
        token_refresh_failed=True,
    )


def refresh_profile_oauth_token(
    proxy_url,
    profile,
    *,
    oauth_clients=None,
    skew_seconds=DEFAULT_TOKEN_REFRESH_SKEW_SECONDS,
    force=False,
):
    token = read_token(profile)
    if token is None:
        return {
            **checked(
                "reauth_required",
                error_code="gemini_oauth_required",
                error_message="缺少本地 OAuth 凭证文件，请重新完成授权",
                http_status=401,
                error_kind="grant_revoked",
            ),
            "refreshed": False,
        }
    if not _token_has_refresh(token):
        return {
            **checked("ok", refreshed=False, skipped=True, reason="no_refresh_token"),
            "expires_at": _token_expiry_ms(token),
        }
    if not force and not _token_needs_refresh(token, skew_seconds=skew_seconds):
        return {
            **checked("ok", refreshed=False, skipped=True, reason="token_fresh"),
            "expires_at": _token_expiry_ms(token),
        }
    res_token, refresh_res, did_refresh = _refresh_profile_token_locked(
        proxy_url,
        profile,
        token,
        oauth_clients=oauth_clients,
        skew_seconds=skew_seconds,
        force=force,
    )
    if res_token is not None:
        if did_refresh:
            return {
                **checked("ok", refreshed=True, skipped=False),
                "expires_at": _token_expiry_ms(res_token),
                "expiry": (res_token.get("token") or {}).get("expiry"),
            }
        return {
            **checked("ok", refreshed=False, skipped=True, reason="token_fresh"),
            "expires_at": _token_expiry_ms(res_token),
        }
    if isinstance(refresh_res, dict):
        return {**_refresh_error_account(refresh_res), "refreshed": False}
    return {
        **checked("ok", refreshed=False, skipped=True, reason="no_refresh_token"),
        "expires_at": _token_expiry_ms(token),
    }


def _agy_cli_build(raw):
    """(version, cl) the host read from its installed agy, else AGY_CLI_DEFAULT_BUILD itself
    (the same object, so an error can say the default was sent)."""
    if isinstance(raw, dict):
        version, cl = raw.get("version"), raw.get("cl")
        if (
            isinstance(version, str)
            and re.fullmatch(r"\d{1,4}\.\d{1,4}\.\d{1,6}(?:-[A-Za-z0-9._-]{1,32})?", version)
            and isinstance(cl, str)
            and re.fullmatch(r"\d{6,12}", cl)
        ):
            return version, cl
    return AGY_CLI_DEFAULT_BUILD


def probe_oauth(
    proxy_url, profile, *, oauth_clients=None, platform=None, stage=None, agy_cli=None, init_progress=False
):
    token = read_token(profile)
    if token is None:
        return checked(
            "reauth_required",
            error_code="gemini_oauth_required",
            error_message="缺少本地 OAuth 凭证文件，请重新完成授权",
            http_status=401,
            error_kind="grant_revoked",
        )
    init = _InitEvidence(init_progress) if stage == "init" else None
    result = _probe_profile_token(proxy_url, profile, token, oauth_clients, platform, stage, agy_cli, init)
    if init is not None:
        # A failed refresh must not discard the first read's identity or eligibility evidence.
        result.update(init.summary)
    return result


def _probe_profile_token(proxy_url, profile, token, oauth_clients, platform, stage, agy_cli, init):
    refreshed_already = False
    token_refreshed = False
    pre_refresh_error = None
    has_refresh = _token_has_refresh(token)
    configured_clients = _resolve_oauth_clients(oauth_clients)
    at_expired = _token_needs_refresh(token, skew_seconds=0)
    if _token_needs_refresh(token):
        if not configured_clients:
            if at_expired and has_refresh:
                return _refresh_error_account({"state": "error", "error": "oauth_client_not_configured"})
        elif has_refresh:
            res_token, refresh_res, did_refresh = _refresh_profile_token_locked(
                proxy_url, profile, token, oauth_clients=oauth_clients
            )
            if res_token is not None:
                token = res_token
                refreshed_already = True
                if did_refresh:
                    token_refreshed = True
            elif isinstance(refresh_res, dict):
                if at_expired or refresh_res.get("state") == "reauth_required":
                    return _refresh_error_account(refresh_res)
                pre_refresh_error = refresh_res
    # A profile read is an AGY login: eligibility goes out with the installed AGY's identity.
    # `onboarded` keeps a token-refresh retry from activating the account a second time.
    probe_kwargs = {
        "platform": platform,
        "stage": stage,
        "cli_build": _agy_cli_build(agy_cli),
        "onboarded": {},
    }
    if init is not None:
        probe_kwargs["init"] = init
    result = probe_oauth_token(proxy_url, token, **probe_kwargs)
    if result.get("state") == "reauth_required" and not refreshed_already:
        if pre_refresh_error is not None:
            return _refresh_error_account(pre_refresh_error)
        if has_refresh:
            if not configured_clients:
                return _refresh_error_account({"state": "error", "error": "oauth_client_not_configured"})
            stale_access = _token_access_value(token)
            res_token, refresh_res, did_refresh = _refresh_profile_token_locked(
                proxy_url,
                profile,
                token,
                oauth_clients=oauth_clients,
                force=(stale_access is None),
                stale_access_token=stale_access,
            )
            if res_token is not None:
                if did_refresh:
                    token_refreshed = True
                result = probe_oauth_token(proxy_url, res_token, **probe_kwargs)
            elif isinstance(refresh_res, dict):
                return _refresh_error_account(refresh_res)
    if token_refreshed and isinstance(result, dict):
        result = {**result, "token_refreshed": True}
    return result


def fetch_oauth_models(proxy_url, profile, *, project_id=None, oauth_clients=None, platform=None):
    token = read_token(profile)
    if token is None:
        return checked(
            "reauth_required",
            error_code="gemini_oauth_required",
            error_message="缺少本地 OAuth 凭证文件，请重新完成授权",
            http_status=401,
            error_kind="grant_revoked",
        )
    refreshed_already = False
    if _token_needs_refresh(token):
        res_token, refresh_res, _did_refresh = _refresh_profile_token_locked(
            proxy_url, profile, token, oauth_clients=oauth_clients
        )
        if res_token is not None:
            token = res_token
            refreshed_already = True
        elif isinstance(refresh_res, dict):
            return _refresh_error_account(refresh_res)

    credential = token.get("token") if isinstance(token, dict) else None
    access_token = credential.get("access_token") if isinstance(credential, dict) else None
    if not isinstance(access_token, str) or not ACCESS_TOKEN_RE.fullmatch(access_token):
        return checked(
            "reauth_required",
            error_code="gemini_oauth_required",
            error_message="本地 OAuth 访问令牌无效，请重新完成授权",
            http_status=401,
        )

    effective_project = _probe_project(profile, token, project_id)
    hub_ua = build_hub_user_agent(platform)
    headers = _code_assist_headers(
        f"Authorization: Bearer {access_token}", hub_ua
    )
    status, data = _fetch_available_models_request(
        proxy_url,
        headers,
        project_id=effective_project,
        prefer_empty_body=True,
        bases=(CODE_ASSIST_DAILY, CODE_ASSIST, CODE_ASSIST_SANDBOX),
    )
    if status == 401 and not refreshed_already:
        stale_access = access_token
        res_token, refresh_res, _did_refresh = _refresh_profile_token_locked(
            proxy_url,
            profile,
            token,
            oauth_clients=oauth_clients,
            force=(stale_access is None),
            stale_access_token=stale_access,
        )
        if res_token is not None:
            access_token = res_token["token"]["access_token"]
            headers = _code_assist_headers(
                f"Authorization: Bearer {access_token}", hub_ua
            )
            status, data = _fetch_available_models_request(
                proxy_url,
                headers,
                project_id=effective_project,
                prefer_empty_body=True,
                bases=(CODE_ASSIST_DAILY, CODE_ASSIST, CODE_ASSIST_SANDBOX),
            )
        elif isinstance(refresh_res, dict):
            return _refresh_error_account(refresh_res)

    if status == 200:
        names, quotas = models(data)
        catalog = model_catalog(data)
        extra = {"models": names, "quotas": quotas}
        if catalog:
            extra["model_catalog"] = catalog
        return checked("ok", **extra)

    err_info = classify_http_error(status, data)
    return checked(
        "reauth_required" if status == 401 else "error",
        **err_info,
    )


_PROBE_NON_TEXT_MODEL_RE = re.compile(
    r"(?:image|imagen|tts|embedding|embed|banana|veo|audio|live|tab_)",
    re.IGNORECASE,
)
_PROBE_BARE_CODENAME_RE = re.compile(
    r"gemini-(?:4-(?:hydrogen|neon|argon|carbon|helium)|helium)\Z",
    re.IGNORECASE,
)
_PROBE_NUM_PLACEHOLDER_RE = re.compile(r"M[0-9]+")


def _select_probe_generation_models(available_models, model_hint=None):
    clean_hint = model_hint.strip() if isinstance(model_hint, str) else ""
    if clean_hint.startswith("models/"):
        clean_hint = clean_hint[len("models/") :]
    if not MODEL.fullmatch(clean_hint):
        clean_hint = ""

    raw_models = (
        available_models.get("models")
        if isinstance(available_models, dict) and isinstance(available_models.get("models"), dict)
        else {}
    )
    entries = []
    for name, info in list(raw_models.items())[:128]:
        if not MODEL.fullmatch(name) or not isinstance(info, dict):
            continue
        provider = classify_model_provider(name, info.get("modelProvider"))
        if provider != "google" or _PROBE_NON_TEXT_MODEL_RE.search(name):
            continue
        entries.append((name, info))
    available_set = {name for name, _ in entries}

    def sort_key(item):
        name, info = item
        lower = name.lower()
        placeholder = str(info.get("model") or "")
        is_alias_placeholder = bool(
            placeholder and not _PROBE_NUM_PLACEHOLDER_RE.search(placeholder)
        )
        recommended_rank = 0 if info.get("recommended") is not False else 1
        flash_low_rank = 0 if ("flash" in lower and "low" in lower) else 1
        flash_lite_rank = 0 if "flash-lite" in lower else 1
        flash_rank = 0 if "flash" in lower else 1
        low_rank = 0 if lower.endswith("-low") else 1
        return (
            1 if (is_alias_placeholder and len(entries) > 1) else 0,
            recommended_rank,
            flash_low_rank,
            flash_lite_rank,
            flash_rank,
            low_rank,
            lower,
        )

    ranked_available = [name for name, _ in sorted(entries, key=sort_key)]
    candidates = []

    def add_candidate(m):
        if isinstance(m, str) and MODEL.fullmatch(m) and m not in candidates:
            candidates.append(m)

    for m in ranked_available[:2]:
        add_candidate(m)
    if clean_hint:
        if _PROBE_BARE_CODENAME_RE.fullmatch(clean_hint):
            suffixed = f"{clean_hint}-low"
            if suffixed in available_set or not ranked_available:
                add_candidate(suffixed)
        if clean_hint in available_set:
            add_candidate(clean_hint)
    add_candidate("gemini-3.8-flash-low")
    add_candidate("gemini-3.5-flash-lite")
    if clean_hint:
        add_candidate(clean_hint)
    return candidates[:3]


def _resolve_probe_user_agent(token):
    candidates = []
    if isinstance(token, dict):
        for key in ("principal_email", "email", "id_token_email"):
            if isinstance(token.get(key), str) and token[key].strip():
                candidates.append(token[key].strip())
        cred = token.get("token") if isinstance(token.get("token"), dict) else {}
        if isinstance(cred.get("id_token"), str):
            em = _email_from_id_token(cred["id_token"])
            if em:
                candidates.append(em)
    for email in candidates:
        if "@" in email:
            domain = email.rsplit("@", 1)[-1].lower()
            if domain not in ("gmail.com", "googlemail.com"):
                return "jetski"
            return "antigravity"
    return "antigravity"


def _build_probe_v1internal_envelope(project_id, model, user_agent):
    conv_id = secrets.token_hex(8)
    traj_id = secrets.token_hex(4)
    ts_ms = int(time.time() * 1000)
    return {
        "project": project_id,
        "requestId": f"agent/{conv_id}/{ts_ms}/{traj_id}/1",
        "request": {
            "contents": [{"role": "user", "parts": [{"text": "hi"}]}],
            "systemInstruction": {
                "role": "user",
                "parts": [{"text": "You are Antigravity, a helpful assistant."}],
            },
            "generationConfig": {"maxOutputTokens": 10, "temperature": 0.0},
            "sessionId": f"probe-{conv_id}",
        },
        "model": model,
        "userAgent": user_agent,
    }


def _url_probe_outcome_from_http(status, data):
    if status != 403 or _is_proxy_edge_response(status, data):
        return None
    err_info = classify_http_error(status, data)
    v_url = err_info.get("validation_url")
    a_url = err_info.get("appeal_url")
    if not v_url and not a_url:
        return None
    out = {"ok": True}
    if v_url:
        out["validation_url"] = v_url
    if a_url:
        out["appeal_url"] = a_url
    if err_info.get("upstream_reason"):
        out["upstream_reason"] = err_info["upstream_reason"]
    return out


def probe_oauth_validation_url(
    proxy_url,
    profile,
    *,
    model=None,
    project_id=None,
    oauth_clients=None,
    platform=None,
):
    """Best-effort bound-proxy Code Assist probe to extract a 403 VALIDATION_REQUIRED URL."""
    token = read_token(profile)
    if token is None:
        return {"ok": False}
    refreshed_already = False
    if _token_needs_refresh(token):
        if _resolve_oauth_clients(oauth_clients) and _token_has_refresh(token):
            res_token, _, _ = _refresh_profile_token_locked(
                proxy_url, profile, token, oauth_clients=oauth_clients
            )
            if res_token is not None:
                token = res_token
                refreshed_already = True

    access_token = _token_access_value(token)
    if not isinstance(access_token, str) or not ACCESS_TOKEN_RE.fullmatch(access_token):
        return {"ok": False}

    effective_project = _probe_project(profile, token, project_id) or "aicode-consumers"
    os_type = _normalize_platform(platform)
    hub_ua = build_hub_user_agent(os_type)
    headers = _code_assist_headers(f"Authorization: Bearer {access_token}", hub_ua)
    oa_user_agent = _resolve_probe_user_agent(token)

    def _try_force_refresh_once():
        nonlocal token, access_token, headers, refreshed_already
        if refreshed_already or not (_resolve_oauth_clients(oauth_clients) and _token_has_refresh(token)):
            return False
        refreshed_already = True
        res_token, _, _ = _refresh_profile_token_locked(
            proxy_url,
            profile,
            token,
            oauth_clients=oauth_clients,
            force=True,
            stale_access_token=access_token,
        )
        new_access = _token_access_value(res_token)
        if not isinstance(new_access, str) or not ACCESS_TOKEN_RE.fullmatch(new_access):
            return False
        token = res_token
        access_token = new_access
        headers = _code_assist_headers(f"Authorization: Bearer {access_token}", hub_ua)
        return True

    models_status, models_data = _fetch_available_models_request(
        proxy_url,
        headers,
        project_id=effective_project,
        prefer_empty_body=False,
        timeout=5,
        bases=(CODE_ASSIST_DAILY, CODE_ASSIST_SANDBOX, CODE_ASSIST),
    )
    if models_status == 401 and _try_force_refresh_once():
        models_status, models_data = _fetch_available_models_request(
            proxy_url,
            headers,
            project_id=effective_project,
            prefer_empty_body=False,
            timeout=5,
            bases=(CODE_ASSIST_DAILY, CODE_ASSIST_SANDBOX, CODE_ASSIST),
        )
    hit = _url_probe_outcome_from_http(models_status, models_data)
    if hit is not None:
        return hit

    candidate_models = _select_probe_generation_models(models_data, model_hint=model)
    probe_endpoints = (
        (CODE_ASSIST_DAILY, "streamGenerateContent?alt=sse", True),
        (CODE_ASSIST_SANDBOX, "streamGenerateContent?alt=sse", True),
        (CODE_ASSIST, "streamGenerateContent?alt=sse", True),
        (CODE_ASSIST_DAILY, "generateContent", False),
    )
    stop_generation_probe = False
    for candidate_model in candidate_models:
        if stop_generation_probe:
            break
        gen_body = _build_probe_v1internal_envelope(
            effective_project, candidate_model, oa_user_agent
        )
        for base_url, action_suffix, is_stream in probe_endpoints:
            status, data = _post_code_assist_probe(
                proxy_url,
                base_url + action_suffix,
                headers,
                gen_body,
                timeout=6,
                stream_probe=is_stream,
            )
            if status == 401 and _try_force_refresh_once():
                status, data = _post_code_assist_probe(
                    proxy_url,
                    base_url + action_suffix,
                    headers,
                    gen_body,
                    timeout=6,
                    stream_probe=is_stream,
                )
            hit = _url_probe_outcome_from_http(status, data)
            if hit is not None:
                return hit
            if status == 200:
                stop_generation_probe = True
                break
            if status in (400, 404):
                if is_stream and base_url == CODE_ASSIST_DAILY:
                    # Try non-streaming generateContent on daily once for model/endpoint parity.
                    fallback_st, fallback_data = _post_code_assist_probe(
                        proxy_url,
                        CODE_ASSIST_DAILY + "generateContent",
                        headers,
                        gen_body,
                        timeout=6,
                        stream_probe=False,
                    )
                    hit = _url_probe_outcome_from_http(fallback_st, fallback_data)
                    if hit is not None:
                        return hit
                break
            if status == 403 and not _is_proxy_edge_response(status, data):
                # Upstream returned a definitive 403 without any action URL; no need to hammer prod/sandbox.
                stop_generation_probe = True
                break

    project_body = {"project": effective_project} if effective_project else {}
    summary_status, summary_data = _fetch_quota_summary_request(
        proxy_url,
        headers,
        project_body,
        timeout=5,
        bases=(CODE_ASSIST_DAILY, CODE_ASSIST_SANDBOX),
    )
    hit = _url_probe_outcome_from_http(summary_status, summary_data)
    if hit is not None:
        return hit

    metadata = {
        "metadata": {
            "ideName": "antigravity",
            "ideType": "ANTIGRAVITY",
            "ideVersion": ANTIGRAVITY_VERSION,
            "platform": "WINDOWS_AMD64" if os_type == "windows" else "LINUX_AMD64",
            "pluginType": "GEMINI",
        }
    }
    assist_status, assist_data = get_json(
        proxy_url,
        CODE_ASSIST_DAILY + "loadCodeAssist",
        headers,
        metadata,
        timeout=5,
    )
    if assist_status == 200 and isinstance(assist_data, dict):
        _, v_url = parse_ineligibility(assist_data)
        v_url = v_url or verification_url(assist_data)
        if v_url:
            return {
                "ok": True,
                "validation_url": v_url,
                "upstream_reason": "VALIDATION_REQUIRED",
            }
    else:
        hit = _url_probe_outcome_from_http(assist_status, assist_data)
        if hit is not None:
            return hit
    return {"ok": False}


def _code_assist_headers(auth_header, user_agent, *, consumer_track=False):
    headers = [auth_header, f"User-Agent: {user_agent}"]
    if consumer_track:
        headers.append("X-Aicode-Account-Track: consumer")
    if "google-api-nodejs-client/" in user_agent:
        headers.append(f"X-Goog-Api-Client: {ANTIGRAVITY_API_CLIENT}")
    return headers


_ONBOARD_OPERATION_NAME = re.compile(r"operations/[A-Za-z0-9_-][A-Za-z0-9_.~:=-]{0,1023}")
_ONBOARD_RPC_STATUS = {4: 504, 7: 403, 8: 429, 14: 503, 16: 401}


def _eligibility_reasons(data):
    """Every reason Google listed, verbatim, in the order given (codes only, no free text)."""
    reasons = []
    if not isinstance(data, dict):
        return reasons
    err = data.get("error") if isinstance(data.get("error"), dict) else {}
    details = err.get("details") if isinstance(err.get("details"), list) else []
    tiers = data.get("ineligibleTiers") if isinstance(data.get("ineligibleTiers"), list) else []
    for value in (
        err.get("reason"),
        err.get("reasonCode"),
        *(item.get("reason") for item in details if isinstance(item, dict)),
        *(entry.get("reasonCode") for entry in tiers if isinstance(entry, dict)),
    ):
        if isinstance(value, str) and re.fullmatch(r"[A-Za-z][A-Za-z0-9_]{1,63}", value):
            if value not in reasons:
                reasons.append(value)
    return reasons


_REFUSAL_ERROR_CODES = {
    "verification_required": "gemini_account_verification_required",
    "location_unsupported": "gemini_location_unsupported",
    "ineligible": "gemini_account_ineligible",
    "client_unsupported": "gemini_client_unsupported",
}


def _explicit_refusal(assist_data):
    """An explicit refusal in a loadCodeAssist 200 that must stop AGY-style activation before
    any onboardUser. Classified as dev's parse_ineligibility does; ACCOUNT_SUSPENDED, which it
    does not list, is a suspension. None for an active tier (alternative-tier notes)."""
    eligibility, url = parse_ineligibility(assist_data, unified_consumer=True)
    if eligibility:
        return {
            "eligibility": eligibility,
            "error_code": _REFUSAL_ERROR_CODES[eligibility],
            **({"validation_url": url} if url else {}),
        }
    entries = assist_data.get("ineligibleTiers")
    if (
        not _active_assist_tier(assist_data, True)
        and isinstance(entries, list)
        and any(
            isinstance(entry, dict) and entry.get("reasonCode") == "ACCOUNT_SUSPENDED"
            for entry in entries
        )
    ):
        return {
            "eligibility": "ineligible",
            "upstream_reason": "ACCOUNT_SUSPENDED",
            "error_code": "gemini_account_suspended",
        }
    return None


def _eligibility_failure(step, status, data, client, email, base):
    """End the read with base's classification and a message naming the step, the status
    actually answered, every reason Google listed and the client identity sent, so a retry
    tells whether the identity is what Google refused."""
    reasons = "、".join(_eligibility_reasons(data)) or base.get("upstream_reason") or "无"
    rpc = data.get("_rpc_code") if isinstance(data, dict) else None
    answered = f"HTTP 200（操作结果 RPC {rpc}）" if type(rpc) is int else f"HTTP {status}"
    if base.get("upstream_reason") == _UNSUPPORTED_GOOGLE_TOS:
        tail = "Google 不向该客户端提供此账号所需的服务条款，初始化已停止。请先在官方 agy 中确认该账号可用，再重试初始化"
    else:
        tail = "Google 给出了明确的账号资格拒绝，初始化已停止"
    message = f"{step} 返回 {answered}，reason {reasons}；发出的客户端身份 {client}。{tail}"
    return checked(
        "error",
        **{**base, "error_message": message},
        **({"email": email} if email else {}),
    )


class _InitEvidence:
    """Only the host requests progress on its private pipe, in case a later call times out."""

    def __init__(self, progress):
        self.summary = {"checks": []}
        self.progress = progress

    def publish(self):
        if self.progress:
            print(json.dumps(self.summary), flush=True)

    def record(self, step, status, data):
        response = data.get("response") if isinstance(data.get("response"), dict) else data
        error = data.get("error") if isinstance(data.get("error"), dict) else {}
        reasons = [r for r in _eligibility_reasons(data) if not _SAFE_URL_SECRET_RE.search(r)]
        if not reasons and error.get("message") == _UNSUPPORTED_GOOGLE_TOS:
            reasons = [_UNSUPPORTED_GOOGLE_TOS]
        check = {
            "step": step,
            "http_status": status,
            "reasons": reasons[:16],
            "has_project": bool(project_id_of(response.get("cloudaicompanionProject"))),
            "has_tier": bool(tier(response.get("currentTier")) or tier(response.get("paidTier"))),
            "checked_at": datetime.now(timezone.utc).isoformat(timespec="seconds"),
        }
        # An operation can fail with a google.rpc.Status inside an HTTP 200 response.
        if status == 200 and type(error.get("code")) is int:
            check["rpc_code"] = error["code"]
        self.summary["checks"].append(check)
        self.publish()


def _onboard_user(proxy_url, base, headers, body, *, init=None):
    status, operation = get_json(proxy_url, base + "onboardUser", headers, body, timeout=10)
    if init:
        init.record("onboardUser", status, operation)
    name = operation.get("name")
    # Google omits done=false in protobuf JSON. Keep polling the original operation on
    # the same origin and bound proxy, within the host's 35 s account-read timeout.
    deadline = time.monotonic() + 8
    polls = 0
    while status == 200 and "error" not in operation and (
        operation.get("done") is False or (name and "done" not in operation)
    ):
        if not isinstance(name, str) or not _ONBOARD_OPERATION_NAME.fullmatch(name):
            return 500, {"message": "Google onboardUser 未返回有效的操作名称，无法查询项目分配进度"}
        remaining = int(deadline - time.monotonic())
        if polls >= 8 or remaining < 2:
            return 504, {"message": "Google onboardUser 仍在分配项目，等待超时，请稍后重试初始化"}
        time.sleep(1)
        polls += 1
        url = base.removesuffix(":") + "/" + name
        status, operation = get_json(proxy_url, url, headers, timeout=min(4, remaining - 1))
        if init:
            init.record("poll", status, operation)
    if status == 200 and "error" in operation:
        # A terminal long-running operation embeds a google.rpc.Status in HTTP 200.
        error = operation["error"] if isinstance(operation["error"], dict) else {}
        code = error.get("code")
        status = _ONBOARD_RPC_STATUS.get(code, 500) if type(code) is int else 500
        operation = {
            "error": {"details": error.get("details"), "reason": error.get("reason") or error.get("reasonCode")},
            # The HTTP answer was 200; the error is the operation's RPC status.
            "_rpc_code": code if type(code) is int else None,
        }
        if status == 500:
            operation["error"]["message"] = "Google onboardUser 项目分配操作失败"
    return status, operation


def _load_assist_refusal(status, data, client, email):
    if status not in (400, 403):
        return None
    # Google can send the same eligibility refusal as 400 or 403. Preserve the
    # first explicit reason and the actual HTTP status when several are listed.
    blocking = _BLOCKING_INELIGIBLE_REASONS | {"ACCOUNT_SUSPENDED", _UNSUPPORTED_GOOGLE_TOS}
    reason = next((r for r in _eligibility_reasons(data) if r in blocking), None)
    if not reason and isinstance(data.get("error"), dict):
        message = data["error"].get("message")
        if isinstance(message, str) and message in blocking:
            reason = message
    failure = classify_http_error(status, data, eligibility_reason=reason)
    if not reason and failure.get("upstream_reason") != _UNSUPPORTED_GOOGLE_TOS:
        return None
    return _eligibility_failure("首查 loadCodeAssist", status, data, client, email, failure)


def probe_oauth_token(
    proxy_url, token, *, imported=False, platform=None, cli_build=None, stage=None, onboarded=None, init=None
):
    """cli_build: (version, cl) of the AGY whose identity a profile read sends. stage="init":
    the onboarding init step. onboarded: shared by the reads of one call, so a token-refresh
    retry never activates the account twice."""
    credential = token.get("token")
    if not isinstance(credential, dict):
        return checked("error")
    access_token = credential.get("access_token")
    if not isinstance(access_token, str) or not re.fullmatch(
        r"[A-Za-z0-9._~+/-]{1,4096}={0,2}", access_token
    ):
        return checked("error")
    auth_header = f"Authorization: Bearer {access_token}"
    os_type = _normalize_platform(platform)
    consumer = (
        token.get("auth_method") in (None, "consumer", "personal_consumer")
        and token.get("is_gcp_tos") is not True
    )
    unified_file = consumer and token.get("unified") is True
    explicit_consumer = consumer and token.get("auth_method") in ("consumer", "personal_consumer")
    # AGY 1.6 also writes consumer logins to the legacy file name (auth_method=consumer, no
    # `unified` flag) and checks eligibility with its CLI identity for those too. Only an
    # explicit consumer login sends the installed AGY's build; others keep the fixed one.
    cli_identity = unified_file or (cli_build is not None and explicit_consumer)
    if not (cli_build is not None and explicit_consumer):
        cli_build = None
    # A new login (init) activates the account the way AGY does; later reads of a legacy-file
    # token keep the existing flow, so they never activate an account that already has a tier.
    unified_consumer = unified_file or (cli_identity and stage == "init")
    if cli_identity:
        # AGY 1.6 uses only ideType for post-login consumer eligibility checks.
        version, cl = cli_build or AGY_CLI_DEFAULT_BUILD
        primary_ua = AGY_CLI_UA_TEMPLATE.format(version=version, os_type=os_type, cl=cl)
        metadata = {"metadata": {"ideType": "ANTIGRAVITY"}}
    else:
        primary_ua = build_hub_user_agent(os_type)
        metadata = {
            "metadata": {
                "ideName": "antigravity",
                "ideType": "ANTIGRAVITY",
                "ideVersion": ANTIGRAVITY_VERSION,
                "platform": "WINDOWS_AMD64" if os_type == "windows" else "LINUX_AMD64",
                "pluginType": "GEMINI",
            }
        }
    client = primary_ua.split(" (", 1)[0]
    if cli_identity and cli_build is AGY_CLI_DEFAULT_BUILD:
        client += "（未读到宿主 agy 版本或 cl，用默认值）"
    # Align with Antigravity-Manager: Daily primary -> Prod -> Sandbox.
    assist_base = CODE_ASSIST_DAILY
    code_assist_headers = _code_assist_headers(auth_header, primary_ua, consumer_track=unified_file)
    with ThreadPoolExecutor(max_workers=2) as executor:
        user = executor.submit(get_json, proxy_url, GOOGLE_USERINFO, auth_header)
        assist = executor.submit(
            get_json,
            proxy_url,
            assist_base + "loadCodeAssist",
            code_assist_headers,
            metadata,
        )
        user_status, user_data = user.result()
        user_email = text(user_data.get("email"), 254) if user_status == 200 else None
        if (
            init and user_email and re.fullmatch(r"[\w.+-]+@[\w.-]+", user_email)
            and not _SAFE_URL_SECRET_RE.search(user_email)
        ):
            init.summary["email"] = user_email
            init.publish()
        assist_status, assist_data = assist.result()
    if init:
        init.record("loadCodeAssist", assist_status, assist_data)
    refusal = _load_assist_refusal(assist_status, assist_data, client, user_email)
    if refusal:
        return refusal
    client_unsupported = (
        assist_status == 200
        and not cli_identity
        and parse_ineligibility(assist_data)[0] == "client_unsupported"
    )
    if client_unsupported:
        other_uas = [
            ua for ua in build_hub_fallback_user_agents(os_type) if ua != primary_ua
        ]
        fallback_candidates = [
            (CODE_ASSIST_DAILY, fallback_ua) for fallback_ua in other_uas
        ] + [
            (CODE_ASSIST, primary_ua),
            *((CODE_ASSIST, other_uas[0]) for _ in (0,) if other_uas),
            (CODE_ASSIST_SANDBOX, primary_ua),
        ]
        fallback_deadline = time.monotonic() + LOAD_ASSIST_FALLBACK_BUDGET_SECS
        for fb_base, fallback_ua in fallback_candidates:
            remaining = fallback_deadline - time.monotonic()
            if remaining < 2.0:
                break
            fallback_headers = _code_assist_headers(auth_header, fallback_ua)
            fb_status, fb_data = get_json(
                proxy_url,
                fb_base + "loadCodeAssist",
                fallback_headers,
                metadata,
                timeout=max(4, min(10, int(remaining))),
            )
            if init:
                init.record("loadCodeAssist", fb_status, fb_data)
            refusal = _load_assist_refusal(fb_status, fb_data, client, user_email)
            if refusal:
                return refusal
            if (
                fb_status == 200
                and isinstance(fb_data, dict)
                and parse_ineligibility(fb_data)[0] != "client_unsupported"
            ):
                assist_base = fb_base
                assist_status, assist_data = fb_status, fb_data
                code_assist_headers = fallback_headers
                break
    elif assist_status in (0, 400, 404, 429, 500, 502, 503, 504):
        # Never mutate User-Agent on 429/transient errors (avoids WAF multi-fingerprint bursts).
        # Align with Antigravity-Manager (quota.rs): Daily -> Sandbox (-> Prod).
        fallback_bases = (
            (CODE_ASSIST_SANDBOX,)
            if assist_status in (400, 429)
            else (CODE_ASSIST_SANDBOX, CODE_ASSIST)
        )
        fallback_deadline = time.monotonic() + LOAD_ASSIST_FALLBACK_BUDGET_SECS
        for fb_base in fallback_bases:
            remaining = fallback_deadline - time.monotonic()
            if remaining < 2.0:
                break
            if assist_status == 429 and LOAD_ASSIST_429_BACKOFF_SECS > 0:
                time.sleep(min(LOAD_ASSIST_429_BACKOFF_SECS, max(0.0, remaining - 2.0)))
            fb_status, fb_data = get_json(
                proxy_url,
                fb_base + "loadCodeAssist",
                code_assist_headers,
                metadata,
                timeout=max(4, min(10, int(remaining))),
            )
            if init:
                init.record("loadCodeAssist", fb_status, fb_data)
            if fb_status == 200 and isinstance(fb_data, dict):
                assist_base = fb_base
                assist_status, assist_data = fb_status, fb_data
                break
            if _is_proxy_edge_response(fb_status, fb_data):
                continue
            refusal = _load_assist_refusal(fb_status, fb_data, client, user_email)
            if refusal:
                return refusal
            if fb_status in (401, 403, 429):
                assist_status, assist_data = fb_status, fb_data
                break
    # A cached project cannot establish eligibility when every load failed.
    if stage == "init" and assist_status != 200 and 401 not in (user_status, assist_status):
        return checked(
            "error",
            **classify_http_error(assist_status, assist_data),
            **({"email": user_email} if user_email else {}),
            **({"error_kind": "rate_limited"} if assist_status == 429 else {}),
        )
    if imported:
        email = user_data.get("email")
        if user_status in (401, 403) or assist_status in (401, 403):
            failed_status, failed_data = (
                (assist_status, assist_data)
                if assist_status in (401, 403)
                else (user_status, user_data)
            )
            err_info = classify_http_error(failed_status, failed_data)
            return checked(
                "reauth_required",
                error_code=err_info["error_code"],
                error_message=err_info["error_message"],
                http_status=err_info["http_status"],
            )
        if user_status != 200 or assist_status != 200 or not text(email, 254):
            if assist_status == 429:
                failed_status, failed_data = assist_status, assist_data
            elif user_status == 429:
                failed_status, failed_data = user_status, user_data
            elif assist_status != 200:
                failed_status, failed_data = assist_status, assist_data
            else:
                failed_status, failed_data = user_status, user_data
            err_info = classify_http_error(failed_status, failed_data)
            return checked(
                "error",
                error_code=err_info["error_code"],
                error_message=err_info["error_message"],
                http_status=err_info["http_status"],
                **({"error_kind": "rate_limited"} if failed_status == 429 else {}),
            )
    onboard_project = None
    onboard_rate_limited = None
    onboard_tier = None
    if assist_status == 200:
        # AGY-style activation never asks onboardUser for a suspended or refused account.
        refusal = _explicit_refusal(assist_data) if unified_consumer else None
        if refusal and stage == "init":
            return _eligibility_failure(
                "首查 loadCodeAssist", 200, assist_data, client, user_email, refusal
            )
        if consumer and _consumer_tos_rejected(assist_data):
            return _eligibility_failure(
                "首查 loadCodeAssist", 200, assist_data, client, user_email, _GOOGLE_TOS_ERROR
            )
        onboard_tier = (
            None if refusal else select_onboard_tier(assist_data, unified_consumer=unified_consumer)
        )
        if onboard_tier and onboarded is not None and "project" in onboarded:
            # This call already asked onboardUser before a token refresh: never a second time.
            onboard_project = onboarded["project"]
        elif onboard_tier:
            if onboarded is not None:
                onboarded["project"] = None
            step = f"onboardUser(tierId={onboard_tier})"
            onboard_body = {"tierId": onboard_tier, "metadata": metadata["metadata"]}
            existing_project = project_id_of(
                assist_data.get("cloudaicompanionProject")
            ) or project_id_of(token.get("project_id"))
            if existing_project and not unified_consumer:
                onboard_body["cloudaicompanionProject"] = existing_project
            # The consumer track applies to reads only. Keep the selected Hub fallback for other accounts.
            onboard_headers = (
                _code_assist_headers(auth_header, primary_ua) if unified_file else code_assist_headers
            )
            onboard_status, onboard_data = _onboard_user(
                proxy_url, assist_base, onboard_headers, onboard_body, init=init
            )
            if onboard_status == 200:
                response_obj = onboard_data.get("response")
                if isinstance(response_obj, dict):
                    onboard_project = project_id_of(
                        response_obj.get("cloudaicompanionProject")
                    )
                if not onboard_project:
                    onboard_project = project_id_of(
                        onboard_data.get("cloudaicompanionProject")
                    )
                if onboarded is not None:
                    onboarded["project"] = onboard_project
                step = "复查 loadCodeAssist"
                onboard_status, onboard_data = get_json(
                    proxy_url,
                    assist_base + "loadCodeAssist",
                    code_assist_headers,
                    metadata,
                    timeout=10,
                )
                if init:
                    init.record("reloadCodeAssist", onboard_status, onboard_data)
            if onboard_status == 200:
                assist_data = onboard_data
                refusal = _explicit_refusal(assist_data) if unified_consumer else None
                if refusal and stage == "init":
                    return _eligibility_failure(step, 200, assist_data, client, user_email, refusal)
                if consumer and _consumer_tos_rejected(assist_data):
                    return _eligibility_failure(
                        step, 200, assist_data, client, user_email, _GOOGLE_TOS_ERROR
                    )
            elif onboard_status == 429:
                onboard_rate_limited = (onboard_status, onboard_data)
            else:
                default_code = (
                    "gemini_inference_timeout" if onboard_status == 504 else "gemini_account_read_failed"
                )
                err_info = classify_http_error(onboard_status, onboard_data, default_code=default_code)
                if (
                    err_info.get("upstream_reason") == _UNSUPPORTED_GOOGLE_TOS
                    or _UNSUPPORTED_GOOGLE_TOS in _eligibility_reasons(onboard_data)
                ):
                    return _eligibility_failure(
                        step, onboard_status, onboard_data, client, user_email, err_info
                    )
                reauth = onboard_status == 401 or (
                    imported
                    and onboard_status == 403
                    and err_info["error_code"] != "gemini_proxy_error"
                )
                return checked(
                    "reauth_required" if reauth else "error",
                    **err_info,
                    **({"email": user_email} if user_email else {}),
                )
    project = project_id_of(assist_data.get("cloudaicompanionProject")) or onboard_project
    # Init and unified activation require a project confirmed by this probe.
    if not project and stage != "init" and not (unified_consumer and onboard_tier):
        project = project_id_of(token.get("project_id"))
    eligibility, validation_url = parse_ineligibility(assist_data, unified_consumer=unified_consumer)
    if (
        onboard_tier and not project and not eligibility
        and onboard_rate_limited is None and user_status == 200
    ):
        return checked(
            "error",
            error_code="gemini_onboarding_project_missing",
            error_message="Google onboardUser 已结束，但操作结果和复查 loadCodeAssist 均未返回有效的 Code Assist 项目 ID",
            **({"email": user_email} if user_email else {}),
        )
    expiry = credential.get("expiry")
    if type(expiry) in (int, float):
        try:
            expiry = datetime.fromtimestamp(expiry, timezone.utc).isoformat(
                timespec="seconds"
            )
        except (ValueError, OverflowError, OSError):
            expiry = None
    # Keep the link even when paid/current-tier metadata correctly suppresses
    # alternative-tier eligibility failures. A URL alone never blocks scheduling.
    validation_url = validation_url or verification_url(assist_data)
    principal_email = (
        user_email
        or text(token.get("principal_email"), 254)
        or text(token.get("id_token_email"), 254)
    )
    oauth_client_id = (
        text(token.get("oauth_client_id"), 256)
        or text(token.get("client_id"), 256)
        or text(credential.get("client_id"), 256)
    )
    ineligible_list = assist_data.get("ineligibleTiers") if isinstance(assist_data, dict) else None
    has_tos_violation = isinstance(ineligible_list, list) and any(
        isinstance(entry, dict) and entry.get("reasonCode") == "TOS_VIOLATION"
        for entry in ineligible_list
    )
    if has_tos_violation:
        tos_accepted = False
    elif assist_status == 200 and (
        assist_data.get("paidTier") or assist_data.get("currentTier") or onboard_project
    ):
        tos_accepted = True
    elif isinstance(token.get("tos_accepted"), bool):
        tos_accepted = token["tos_accepted"]
    else:
        tos_accepted = None
    if isinstance(token.get("is_gcp_tos"), bool):
        is_gcp_tos_val = token["is_gcp_tos"]
    elif token.get("auth_method") == "gcp":
        is_gcp_tos_val = True
    else:
        is_gcp_tos_val = None
    has_firebase_id_token = bool(
        (isinstance(token.get("firebase_id_token"), str) and token["firebase_id_token"].strip())
        or (
            isinstance(credential.get("firebase_id_token"), str)
            and credential["firebase_id_token"].strip()
        )
    )
    account = {
        "email": principal_email,
        "project_id": project,
        "region": text(token.get("region")),
        "plan": tier(assist_data.get("paidTier"))
        or tier(assist_data.get("currentTier"))
        or text(token.get("tier_display_name"))
        or text(token.get("user_tier")),
        "expires_at": text(expiry),
    }
    plan_id = tier_id(assist_data.get("paidTier")) or tier_id(assist_data.get("currentTier"))
    if plan_id:
        account["plan_id"] = plan_id
    if principal_email:
        account["principal_email"] = principal_email
    if oauth_client_id:
        account["oauth_client_id"] = oauth_client_id
    if isinstance(tos_accepted, bool):
        account["tos_accepted"] = tos_accepted
    if isinstance(is_gcp_tos_val, bool):
        account["is_gcp_tos"] = is_gcp_tos_val
    if has_firebase_id_token:
        account["has_firebase_id_token"] = True
    if eligibility:
        account["eligibility"] = eligibility
    if validation_url:
        account["validation_url"] = validation_url
    paid = assist_data.get("paidTier")
    current = assist_data.get("currentTier")
    credits = paid.get("availableCredits") if isinstance(paid, dict) else None
    if not isinstance(credits, list) and isinstance(current, dict):
        credits = current.get("availableCredits")
    if isinstance(credits, list):
        account["credits"] = [
            {
                "type": text(entry.get("creditType")),
                "amount": text(entry.get("creditAmount")),
            }
            for entry in credits[:16]
            if isinstance(entry, dict)
        ]
    model_status = None
    model_data = {}
    summary_status = None
    summary_data = {}
    if cli_identity:
        # Model and quota reads keep their identity: the fixed CLI one for the unified file,
        # the hub one for every other token.
        code_assist_headers = _code_assist_headers(
            auth_header,
            AGY_CONSUMER_USER_AGENT.format(os_type=os_type)
            if unified_file
            else build_hub_user_agent(os_type),
            consumer_track=unified_file,
        )
    if assist_status == 200 and onboard_rate_limited is None:
        project_body = {"project": project} if project else {}
        models_deadline = time.monotonic() + float(FETCH_MODELS_TIMEOUT + 8)
        with ThreadPoolExecutor(max_workers=2) as executor:
            model_result = executor.submit(
                _fetch_available_models_request,
                proxy_url,
                code_assist_headers,
                project_id=project,
                prefer_empty_body=False,
                timeout=FETCH_MODELS_TIMEOUT,
                deadline=models_deadline,
            )
            summary = (
                executor.submit(
                    _fetch_quota_summary_request,
                    proxy_url,
                    code_assist_headers,
                    project_body,
                    timeout=FETCH_MODELS_TIMEOUT,
                    deadline=models_deadline,
                )
                if project
                else None
            )
            model_status, model_data = model_result.result()
            if summary is not None:
                summary_status, summary_data = summary.result()
        if model_status == 200:
            account["models"], account["quotas"] = models(model_data)
            catalog = model_catalog(model_data)
            if catalog:
                account["model_catalog"] = catalog
            if (
                account.get("eligibility") == "client_unsupported"
                and account.get("models")
            ):
                account.pop("eligibility", None)
        if summary is not None:
            if summary_status == 200:
                account["quota_groups"] = quota_groups(summary_data)
            elif summary_status == 403:
                summary_err = classify_http_error(summary_status, summary_data)
                summary_elig = summary_err.get("eligibility")
                # fetchQuotaSummary is a secondary quota endpoint that can return
                # transient/false 403 VALIDATION_REQUIRED even on active paid/current
                # accounts whose loadCodeAssist and fetchAvailableModels both succeed.
                # Keep only a safe validation_url hint in that case; real inference 403
                # will still mark verification_required through the inference failure path.
                suppress_summary_verification = (
                    summary_elig == "verification_required"
                    and model_status == 200
                    and bool(account.get("models"))
                    and not account.get("eligibility")
                )
                if summary_err.get("validation_url") and not account.get("validation_url"):
                    account["validation_url"] = summary_err["validation_url"]
                if not suppress_summary_verification:
                    if summary_elig and not account.get("eligibility"):
                        account["eligibility"] = summary_elig
                    if summary_err.get("upstream_reason") and not account.get("upstream_reason"):
                        account["upstream_reason"] = summary_err["upstream_reason"]
                    if summary_err.get("appeal_url") and not account.get("appeal_url"):
                        account["appeal_url"] = summary_err["appeal_url"]
                    if not account.get("error_code"):
                        account["error_code"] = summary_err["error_code"]
                        account["error_message"] = summary_err["error_message"]
                        account["http_status"] = 403
    has_rate_limit = onboard_rate_limited is not None or 429 in (
        user_status,
        assist_status,
        model_status,
        summary_status,
    )
    state = "partial"
    if 401 in (user_status, assist_status, model_status):
        state = "reauth_required"
    elif has_rate_limit:
        state = "error"
    elif user_status == assist_status == model_status == 200:
        state = "ok"
    elif user_status != 200 and assist_status != 200:
        state = "error"
    if state != "ok":
        failed_pair = None
        if state == "reauth_required":
            for st, payload in (
                (assist_status, assist_data),
                (model_status, model_data),
                (user_status, user_data),
            ):
                if st == 401:
                    failed_pair = (st, payload)
                    break
        elif has_rate_limit:
            if onboard_rate_limited is not None:
                failed_pair = onboard_rate_limited
            else:
                for st, payload in (
                    (assist_status, assist_data),
                    (model_status, model_data),
                    (user_status, user_data),
                    (summary_status, summary_data),
                ):
                    if st == 429:
                        failed_pair = (st, payload)
                        break
        if failed_pair is None:
            for st, payload in (
                (assist_status, assist_data),
                (model_status, model_data),
                (user_status, user_data),
                (summary_status, summary_data),
            ):
                if st is not None and st != 200:
                    if failed_pair is None or st in (401, 403, 429):
                        failed_pair = (st, payload)
                    if st in (401, 403, 429):
                        break
        if failed_pair is not None:
            err_info = classify_http_error(failed_pair[0], failed_pair[1])
            account["error_code"] = err_info["error_code"]
            account["error_message"] = err_info["error_message"]
            account["http_status"] = err_info["http_status"]
            if failed_pair[0] == 429:
                account["error_kind"] = "rate_limited"
            if err_info.get("eligibility") and not account.get("eligibility"):
                account["eligibility"] = err_info["eligibility"]
            if err_info.get("upstream_reason") and not account.get("upstream_reason"):
                account["upstream_reason"] = err_info["upstream_reason"]
            if err_info.get("validation_url") and not account.get("validation_url"):
                account["validation_url"] = err_info["validation_url"]
            if err_info.get("appeal_url") and not account.get("appeal_url"):
                account["appeal_url"] = err_info["appeal_url"]
    return checked(state, **account)


def api_key_chat(request):
    model = request.get("model")
    if not isinstance(model, str) or not MODEL.fullmatch(model):
        return {"status": "ERROR", "error": "gemini_model_unavailable"}
    status, data = get_json(
        request["proxy_url"],
        f"{GEMINI_API}/models/{model}:generateContent",
        f"x-goog-api-key: {request['api_key']}",
        {
            "contents": [{"role": "user", "parts": [{"text": request["prompt"]}]}],
            "generationConfig": {"maxOutputTokens": 1024},
        },
        timeout=24,
    )
    if status != 200:
        return {
            "status": "ERROR",
            "error": {
                0: "gemini_proxy_error",
                401: "gemini_api_key_invalid",
                403: "gemini_api_key_invalid",
                404: "gemini_model_unavailable",
                429: "gemini_quota_exhausted",
            }.get(status, "gemini_inference_failed"),
        }
    candidates = data.get("candidates")
    candidate = candidates[0] if isinstance(candidates, list) and candidates else None
    content = candidate.get("content") if isinstance(candidate, dict) else None
    parts = content.get("parts") if isinstance(content, dict) else None
    answer = (
        "".join(
            p["text"]
            for p in parts
            if isinstance(p, dict)
            and isinstance(p.get("text"), str)
            and p.get("thought") is not True
        )
        if isinstance(parts, list)
        else ""
    )
    if not answer.strip() or candidate.get("finishReason") not in (
        "STOP",
        "MAX_TOKENS",
    ):
        return {"status": "ERROR", "error": "gemini_inference_failed"}
    usage = data.get("usageMetadata")
    fields = {
        "promptTokenCount": "input_tokens",
        "candidatesTokenCount": "output_tokens",
        "totalTokenCount": "total_tokens",
    }
    counts = (
        {
            key: usage[name]
            for name, key in fields.items()
            if type(usage.get(name)) is int
        }
        if isinstance(usage, dict)
        else {}
    )
    return {"status": "SUCCESS", "response": answer[:16384], "usage": counts}


def _read_http_status_and_type(stream):
    """Consume curl --dump-header - response headers (including proxy CONNECT blocks)."""
    status = 0
    content_type = ""
    while True:
        line = stream.readline(8192)
        if not line:
            return status, content_type
        if not line.startswith(b"HTTP/"):
            return status, content_type
        parts = line.decode("latin-1", errors="replace").strip().split(None, 2)
        try:
            code = int(parts[1]) if len(parts) >= 2 else 0
        except ValueError:
            code = 0
        block_ct = ""
        while True:
            header = stream.readline(8192)
            if not header or header in (b"\r\n", b"\n"):
                break
            text_header = header.decode("latin-1", errors="replace")
            if ":" in text_header:
                name, value = text_header.split(":", 1)
                if name.strip().lower() == "content-type":
                    block_ct = value.strip()
        if code == 200 and len(parts) >= 3 and "connection established" in parts[2].lower():
            continue
        if 100 <= code < 200:
            continue
        return code, block_ct


def api_key_stream(request):
    model = request.get("model")
    api_key = request.get("api_key")
    proxy_url = _normalize_strict_proxy_url(request.get("proxy_url"))
    body = request.get("body")
    if (
        not isinstance(model, str)
        or not MODEL.fullmatch(model)
        or not isinstance(api_key, str)
        or not proxy_url
        or not isinstance(body, dict)
    ):
        sys.stdout.buffer.write(b"STATUS 400 application/json\n")
        sys.stdout.buffer.flush()
        return 1
    body_bytes = json.dumps(body, ensure_ascii=False, separators=(",", ":")).encode("utf-8")
    if len(body_bytes) > 4 * 1024 * 1024:
        sys.stdout.buffer.write(b"STATUS 413 application/json\n")
        sys.stdout.buffer.flush()
        return 1
    config = "".join(
        f"{key} = {json.dumps(value)}\n"
        for key, value in (
            ("proxy", proxy_url),
            ("noproxy", ""),
            ("header", f"x-goog-api-key: {api_key}"),
            ("header", "Content-Type: application/json"),
            ("header", "Accept: text/event-stream"),
        )
    ).encode("utf-8")
    read_fd, write_fd = os.pipe()
    proc = None
    writer = None
    try:
        args = [
            "curl",
            "--disable",
            "--http1.1",
            "--silent",
            "--show-error",
            "--no-buffer",
            "--dump-header",
            "-",
            "--config",
            "-",
            "--proto",
            "=https",
            "--connect-timeout",
            "10",
            "--max-time",
            "300",
            "--data-binary",
            f"@/dev/fd/{read_fd}",
            f"{GEMINI_API}/models/{model}:streamGenerateContent?alt=sse",
        ]
        proc = subprocess.Popen(
            args,
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=subprocess.DEVNULL,
            pass_fds=(read_fd,),
            env=ENV,
            bufsize=0,
        )
        os.close(read_fd)
        read_fd = -1

        def feed_body():
            try:
                view = memoryview(body_bytes)
                offset = 0
                while offset < len(view):
                    written = os.write(write_fd, view[offset : offset + 65536])
                    if written <= 0:
                        break
                    offset += written
            except OSError:
                pass
            finally:
                try:
                    os.close(write_fd)
                except OSError:
                    pass

        writer = threading.Thread(target=feed_body, daemon=True)
        writer.start()
        write_fd = -1
        try:
            proc.stdin.write(config)
            proc.stdin.close()
        except OSError:
            pass

        status, content_type = _read_http_status_and_type(proc.stdout)
        safe_ct = re.sub(r"[\r\n]+", "", content_type or "application/octet-stream")[:128]
        sys.stdout.buffer.write(f"STATUS {status} {safe_ct}\n".encode("ascii"))
        sys.stdout.buffer.flush()
        while True:
            chunk = proc.stdout.read1(16384) if hasattr(proc.stdout, "read1") else proc.stdout.read(16384)
            if not chunk:
                break
            sys.stdout.buffer.write(chunk)
            sys.stdout.buffer.flush()
        proc.wait(timeout=5)
        return 0 if status == 200 else 1
    except (OSError, subprocess.SubprocessError):
        try:
            sys.stdout.buffer.write(b"STATUS 0 error\n")
            sys.stdout.buffer.flush()
        except OSError:
            pass
        return 1
    finally:
        if read_fd >= 0:
            try:
                os.close(read_fd)
            except OSError:
                pass
        if write_fd >= 0:
            try:
                os.close(write_fd)
            except OSError:
                pass
        if proc is not None and proc.poll() is None:
            proc.kill()
            proc.wait()
        if writer is not None:
            writer.join(timeout=1)


if __name__ == "__main__":
    request = json.load(sys.stdin)
    if sys.argv[1] in ("api_key", "api-key-models") and re.fullmatch(
        r"[A-Za-z0-9_-]{20,256}", request["api_key"]
    ):
        result = probe_api_key(
            request["proxy_url"],
            request["api_key"],
            chat_only=sys.argv[1] == "api-key-models",
        )
    elif sys.argv[1] == "oauth":
        result = probe_oauth(
            request["proxy_url"],
            sys.argv[2],
            oauth_clients=request.get("oauth_clients"),
            platform=request.get("platform"),
            stage=request.get("stage"),
            agy_cli=request.get("agy_cli"),
            init_progress=request.get("init_progress") is True,
        )
    elif sys.argv[1] == "oauth-token-refresh":
        raw_skew = request.get("skew_seconds", DEFAULT_TOKEN_REFRESH_SKEW_SECONDS)
        try:
            skew_seconds = max(0, min(int(raw_skew), 3600))
        except (TypeError, ValueError):
            skew_seconds = DEFAULT_TOKEN_REFRESH_SKEW_SECONDS
        result = refresh_profile_oauth_token(
            request["proxy_url"],
            sys.argv[2],
            oauth_clients=request.get("oauth_clients"),
            skew_seconds=skew_seconds,
            force=bool(request.get("force")),
        )
    elif sys.argv[1] == "oauth-models":
        oauth_meta = request.get("oauth_token")
        project_hint = (
            oauth_meta.get("project_id") if isinstance(oauth_meta, dict) else None
        )
        result = fetch_oauth_models(
            request["proxy_url"],
            sys.argv[2],
            project_id=project_hint,
            oauth_clients=request.get("oauth_clients"),
            platform=request.get("platform"),
        )
    elif sys.argv[1] == "oauth-validation-url":
        result = probe_oauth_validation_url(
            request["proxy_url"],
            sys.argv[2],
            model=request.get("model"),
            project_id=request.get("project_id"),
            oauth_clients=request.get("oauth_clients"),
            platform=request.get("platform"),
        )
    elif sys.argv[1] == "proxy-probe":
        status, _ = get_json(request["proxy_url"], GOOGLE_USERINFO)
        result = {"ok": status == 401}
    elif sys.argv[1] == "api-key-stream" and re.fullmatch(
        r"[A-Za-z0-9_-]{20,256}", request["api_key"]
    ):
        raise SystemExit(api_key_stream(request))
    elif sys.argv[1] == "api-key-chat" and re.fullmatch(
        r"[A-Za-z0-9_-]{20,256}", request["api_key"]
    ):
        result = api_key_chat(request)
        if result["status"] == "SUCCESS":
            print(
                json.dumps(
                    {
                        "event": "step_update",
                        "step_update": {
                            "step_type": "agent_response",
                            "state": "DONE",
                            "text_delta": result.pop("response"),
                        },
                    }
                )
            )
        print(json.dumps({"event": "result", "result": result}))
        sys.exit(0 if result["status"] == "SUCCESS" else 1)
    elif sys.argv[1] == "oauth_import":
        result = probe_oauth_token(
            request["proxy_url"],
            {"token": request["oauth_token"]},
            imported=True,
            platform=request.get("platform"),
        )
    elif sys.argv[1] == "oauth_refresh_import":
        result = probe_oauth_refresh_import(
            request["proxy_url"],
            request.get("oauth_token"),
            oauth_clients=request.get("oauth_clients"),
            platform=request.get("platform"),
        )
    else:
        result = checked("error")
    print(json.dumps(result))
