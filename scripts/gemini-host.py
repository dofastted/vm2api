import argparse
import base64
import codecs
from concurrent.futures import ThreadPoolExecutor
from contextlib import contextmanager
import errno
import fcntl
import grp
import hashlib
import hmac
import importlib.util
from http.client import HTTPException
from http.server import BaseHTTPRequestHandler
import ipaddress
import json
import mmap
import os
from pathlib import Path
import pty
import pwd
import queue
import re
import secrets
import select
import shutil
import signal
import socket
import socketserver
import stat
import struct
import subprocess
import sys
import termios
import threading
import time
import zlib
from datetime import datetime, timezone
from urllib.parse import urlsplit, urlunsplit

if (script_dir := str(Path(__file__).resolve().parent)) not in sys.path:
    sys.path.insert(0, script_dir)

from gemini_agy_patch import (
    AGY_DEFAULT_VERSION,
    AGY_UNPATCHED_SHA256,
    classify_agy,
    file_sha256 as agy_file_sha256,
    inspect_agy_patch,
)
from gemini_host_account import (
    TOKEN_NAME,
    TOKEN_NAME_UNIFIED,
    TOKEN_NAMES,
    TOKEN_SESSION,
    _email_from_id_token,
    _merge_refreshed_token_doc,
    _nested_token_doc,
    _token_expiry_ms,
    project_id_of,
    read_profile_token,
    token_directory,
)
from gemini_host_apparmor import (
    GEMINI_BWRAP_ENTRY,
    active_host_root,
    managed_bwrap_entry_configured,
    managed_bwrap_required,
    resolve_bwrap_argv0,
)


def pool_slot_count(pool, name):
    """0.5.7 aggregate fields take precedence, including a real zero."""
    value = pool.get("total_" + name) if "total_" + name in pool else pool.get(name)
    return value if type(value) is int and 0 <= value <= 9007199254740991 else None


def add_slot_counts(total, value):
    return total + value if total is not None and value is not None else None


ROOT = Path(__file__).resolve().parents[1]
DEFAULT_MIN_AGY_VERSION = "1.5.20"
_SEMVER_PARTS = re.compile(r"^(\d+)\.(\d+)\.(\d+)(?:-([A-Za-z0-9._-]+))?$")
_ACP_STATUS_PASSTHROUGH_KEYS = (
    "kernel_version",
    "agy_version",
    "min_agy_version",
    "agy_version_compatible",
    "acp_spec_sha256",
    "max_acp_prompt_text_bytes",
    "prompt_overflow_policy",
    "extra_allowed_body_keys",
)


def _load_min_agy_version():
    for rel in ("config/agy-acp-spec.json", "src/config/agy-acp-spec.json"):
        spec_path = ROOT / rel
        try:
            data = json.loads(spec_path.read_text(encoding="utf-8"))
            val = data.get("min_agy_version") if isinstance(data, dict) else None
            if isinstance(val, str) and _SEMVER_PARTS.fullmatch(val.strip()):
                return val.strip()
        except (OSError, ValueError):
            continue
    return DEFAULT_MIN_AGY_VERSION


MIN_AGY_VERSION = _load_min_agy_version()


def parse_semver_tuple(raw):
    if not isinstance(raw, str):
        return None
    m = _SEMVER_PARTS.fullmatch(raw.strip())
    if not m:
        return None
    major, minor, patch, pre = m.groups()
    return (int(major), int(minor), int(patch), pre is None, pre or "")


def agy_version_meets_min(version, min_version=MIN_AGY_VERSION):
    cur = parse_semver_tuple(version)
    req = parse_semver_tuple(min_version)
    if cur is None or req is None:
        return None
    return cur >= req
MAX_NETNS_SLOTS = 256
MAX_ENVIRONMENTS = 256
MAX_CONCURRENCY = 64
MAX_LIVE_ACP_SESSIONS = 256
MAX_QUEUE = 64
CAPACITY_DEFAULTS = json.loads(
    (Path(__file__).resolve().parents[1] / "config/capacity-defaults.json").read_bytes()
)
DEFAULT_ENV_CONCURRENCY = CAPACITY_DEFAULTS["gemini_starter"]["max_concurrency"]
DEFAULT_MAX_SESSIONS = CAPACITY_DEFAULTS["gemini_starter"]["max_sessions"]
ELIGIBILITY_PROBE_INTERVAL = 180.0
MAX_ACCOUNTS_PER_DAEMON = 256
DEFAULT_ACCOUNTS_PER_DAEMON = 50
SHARD_HEALTH_FAIL_THRESHOLD = 3
SHARD_RESTART_BACKOFF_MIN = 2.0
SHARD_RESTART_BACKOFF_MAX = 60.0
SHARD_ID = re.compile(r"shard-[0-9]{1,4}\Z")
LIFECYCLE_ACTIONS = frozenset({"pause", "resume", "recycle", "reset_circuit"})
SCHEDULING_STRATEGIES = frozenset({"balanced", "fill", "round_robin"})
AUTH_TTL = 300
AUTH_MIN_SETTLE_SECONDS = 3.0
AUTH_SETTLE_SECONDS = 6.0
TERMINAL_TTL = 300
TERMINAL_READ = 16384
TERMINAL_INPUT = 1024
ATTEMPT = re.compile(r"[a-f0-9]{32}\Z")
CLI_SETTINGS = {
    "toolPermission": "strict",
    "useG1Credits": False,
    "verbosity": "high",
}
NATIVE_CLI_SETTINGS = {
    "allowNonWorkspaceAccess": True,
    "useG1Credits": False,
    "verbosity": "high",
    "permissions": {
        "allow": [
            "read_file(/work/.craggemini-media)",
            "read_file(/work/.craggemini-media/*)",
            "read_file(/work/.craggemini-media/**)",
            "read_file(/accounts/*/work/.craggemini-media)",
            "read_file(/accounts/*/work/.craggemini-media/*)",
            "read_file(/accounts/*/work/.craggemini-media/**)",
            "read_file(/tmp/craggemini)",
            "read_file(/tmp/craggemini/**)",
        ],
        "deny": [
            "write_file(*)",
            "command(*)",
        ],
    },
}
CLI_MARKER = b"\x02agy-start\x03"
DISPLAY_CSI = re.compile(r"\x1b\[[?=>]?[0-9;:]*[A-HJKSTXcdfhlmnrsu]")
TERMINAL_OAUTH = "gemini_terminal_requires_oauth"
OAUTH_MENU = "> 1. Google OAuth"
OAUTH_OUTPUT = (
    "https://accounts.google.com/",
    "https://antigravity.google/oauth-callback",
    "Enter authorization code",
    "code_challenge=",
)
# agy probes capabilities before painting its first screen, while the browser
# is still waiting for terminal-start. Match xterm's initial DA responses.
STARTUP_DA = {"\x1b[c": b"\x1b[?1;2c", "\x1b[>c": b"\x1b[>0;276;0c"}
ID = re.compile(r"[A-Za-z0-9][A-Za-z0-9_-]{0,63}\Z")
CODE = re.compile(r"[A-Za-z0-9._~/-]{1,2048}\Z")
API_KEY = re.compile(r"[A-Za-z0-9_-]{20,256}\Z")
OAUTH_ACCESS_TOKEN = re.compile(r"[A-Za-z0-9._~+/-]{1,4096}={0,2}\Z")
OAUTH_REFRESH_TOKEN = re.compile(r"1//[0-9A-Za-z._~+/-]{6,2048}\Z")
OAUTH_AUTH_METHODS = frozenset(
    {
        "consumer",
        "personal_consumer",
        "gcp",
        "business_licensed_enterprise",
        "antigravity_enterprise",
        "enterprise",
        "gemini_cli",
        "geminicli",
        "oauth",
    }
)
OAUTH_CLIENT_KEY = re.compile(r"[A-Za-z0-9._-]{1,64}\Z")
OAUTH_CLIENT_ID = re.compile(r"[A-Za-z0-9._:/-]{1,256}\Z")
FIREBASE_ID_TOKEN = re.compile(r"[A-Za-z0-9._~+/-]{16,8192}={0,2}\Z")
OAUTH_PROJECT_ID = re.compile(r"[A-Za-z0-9._:/-]{1,128}\Z")
WIF_PROVIDER = re.compile(r"[A-Za-z0-9._:/-]{1,512}\Z")
RELEASE_CODE = re.compile(r"CGG1-[A-Za-z0-9_-]{43}\Z")
SHA256 = re.compile(r"[a-f0-9]{64}\Z")
MANUAL_RELEASE = Path("/etc/vm2api/gemini-release.json")
GEMINI_POSTGRES_ENV_FILE = Path("/etc/vm2api/gemini-postgres.env")
SANDBOX_PG_SOCK_DIR = "/run/kin/crag-pg"
SANDBOX_TMPFS_MAX_BYTES = 128 * 1024 * 1024
_SANDBOX_UTC_ZONEINFO = Path("/usr/share/zoneinfo/UTC")
_NATIVE_ALLOWED_TOP = frozenset(
    {
        "model",
        "contents",
        "stream",
        "systemInstruction",
        "system_instruction",
        "system_prompt_mode",
        "tools",
        "toolConfig",
        "tool_config",
        "generationConfig",
        "generation_config",
        "safetySettings",
        "safety_settings",
        "cachedContent",
        "cached_content",
        "conversation_id",
        "conversationId",
    }
)
_NATIVE_ALLOWED_PART_KEYS = frozenset(
    {
        "text",
        "inlineData",
        "inline_data",
        "fileData",
        "file_data",
        "functionCall",
        "function_call",
        "functionResponse",
        "function_response",
        "thought",
        "thoughtSignature",
        "thought_signature",
    }
)
_NATIVE_SUBSTANTIVE_PART_KEYS = frozenset(
    {
        "inlineData",
        "inline_data",
        "fileData",
        "file_data",
        "functionCall",
        "function_call",
        "functionResponse",
        "function_response",
    }
)
_NATIVE_VALID_ASPECT_RATIOS = frozenset(
    {
        "1:1",
        "1:4",
        "4:1",
        "1:8",
        "8:1",
        "2:3",
        "3:2",
        "3:4",
        "4:3",
        "4:5",
        "5:4",
        "9:16",
        "16:9",
        "21:9",
    }
)
_NATIVE_VALID_IMAGE_SIZES = frozenset({"1K", "2K", "4K"})
_NATIVE_ALLOWED_TOOL_KEYS = frozenset(
    {
        "functionDeclarations",
        "function_declarations",
        "googleSearch",
        "google_search",
        "googleSearchRetrieval",
        "google_search_retrieval",
        "urlContext",
        "url_context",
    }
)
_NATIVE_ILLEGAL_CTRL_RE = re.compile(r"[\x00-\x08\x0b\x0c\x0e-\x1f\x7f]")
_NATIVE_CONV_ID_RE = re.compile(r"[A-Za-z0-9][A-Za-z0-9._:-]{0,127}\Z")
_NATIVE_VALID_WIRE_PROTOCOLS = frozenset(
    {"raw", "gemini", "anthropic", "openai-responses", "openai-chat"}
)
_SSE_STREAM_READ_BYTES = 65536
AUTH_LINK = re.compile(
    rb"\x1b\]8;[^;\x1b]*;(https://accounts\.google\.com/o/oauth2/auth\?[^\x07\x1b]{1,4096})(?:\x07|\x1b\\)"
)
AUTH_FAILURE = re.compile(
    rb"(invalid authorization code|failed to exchange|authentication failed)", re.I
)
SYSTEM_ENV = {"PATH": "/usr/sbin:/usr/bin:/sbin:/bin:/usr/local/bin", "LANG": "C.UTF-8"}
PAYLOAD_FILES = (
    "manifest.json",
    "manifest.sig",
    "agy",
    "craggemini",
    "libagy_bridge.so",
)
CRAG_PAYLOAD_FILES = (
    "manifest.json",
    "agy",
    "craggemini",
    "craggemini.payload.enc",
    "libagy_bridge.so",
    "crag-license-public.pem",
)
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


def extract_permit_payload_key_id(code):
    if not isinstance(code, str):
        return None
    text = code.strip()
    if not text or len(text) > 65536:
        return None
    parts = text.split(".")
    if len(parts) != 3 or parts[0] not in ("CRAGS1", "CRAGL1"):
        return None
    segment = parts[1]
    if not segment:
        return None
    try:
        padded = segment + "=" * (-len(segment) % 4)
        raw = base64.urlsafe_b64decode(padded.encode("ascii"))
        claims = json.loads(raw.decode("utf-8"))
    except (ValueError, UnicodeDecodeError):
        return None
    if not isinstance(claims, dict):
        return None
    key_id = claims.get("payload_key_id")
    if isinstance(key_id, str) and SHA256.fullmatch(key_id):
        return key_id
    return None


BWRAP_FATAL_STDERR = re.compile(rb"bwrap:\s+(?!warning\b)", re.I)
BWRAP_BIND_MOUNT_STDERR = re.compile(
    rb"can't find source path|can't bind mount|can't mount proc|"
    rb"failed to (?:open|mount)|no such file or directory|"
    rb"execvp\s+\S+:\s*permission\s+denied",
    re.I,
)


def _bwrap_fatal_stderr(stderr):
    if not isinstance(stderr, str) or not stderr.strip():
        return None
    fatal_lines = []
    for line in stderr.splitlines():
        stripped = line.lstrip()
        lower = stripped.lower()
        if lower.startswith("bwrap:") and not lower.startswith("bwrap: warning"):
            fatal_lines.append(stripped)
    if not fatal_lines:
        return None
    return "\n".join(fatal_lines)


def _classify_bwrap_launch_stderr(stderr, *, host_root=Path("/")):
    fatal = _bwrap_fatal_stderr(stderr)
    if fatal is None:
        return None
    raw = fatal.encode("utf-8", errors="replace")
    if not BWRAP_FATAL_STDERR.search(raw):
        return None
    if BWRAP_BIND_MOUNT_STDERR.search(raw):
        return 503, "gemini_sandbox_unavailable"
    if _apparmor_sandbox_evidence(raw, host_root=host_root):
        return 503, "gemini_sandbox_apparmor_restricted"
    return 503, "gemini_sandbox_unavailable"


def classify_craggemini_license_cli_error(stdout, stderr, *, sync_pending=False):
    if isinstance(stdout, str) and stdout.strip():
        try:
            parsed = json.loads(stdout)
        except ValueError:
            parsed = None
        if isinstance(parsed, dict):
            code = parsed.get("code")
            if isinstance(code, str) and code in LICENSE_ERROR_CODES:
                if code == "license_invalid" and sync_pending:
                    return 503, "gemini_subscription_sync_pending"
                return (503 if code == "gemini_subscription_sync_pending" else 403), code
    text = (stderr or "").lower()
    if "payload key" in text or "unlock the selected encrypted package" in text:
        return 403, "license_payload_key_mismatch"
    if (
        "different instance" in text
        or "different vm" in text
        or "different seat" in text
        or "different host" in text
        or "binding" in text
    ):
        return 403, "license_binding_mismatch"
    if "expired" in text:
        return 403, "license_expired"
    if "not valid yet" in text:
        return 403, "license_not_yet_valid"
    if "unconfigured" in text:
        return 403, "license_unconfigured"
    if "superseded" in text:
        return 403, "license_format_superseded"
    if (
        "registration code is required" in text
        or "permit or registration code is required" in text
    ):
        return 403, "license_required"
    sandbox = _classify_bwrap_launch_stderr(stderr)
    if sandbox is not None:
        return sandbox
    if sync_pending:
        return 503, "gemini_subscription_sync_pending"
    return 403, "license_invalid"


def reconcile_craggemini_license_status(
    status,
    *,
    expected_payload_key_id=None,
    permit_payload_key_id=None,
    sync_pending=False,
):
    if not isinstance(status, dict):
        return status
    if (
        status.get("valid") is not True
        and status.get("code") == "license_invalid"
        and sync_pending
    ):
        return {
            **status,
            "status": "sync_pending",
            "valid": False,
            "code": "gemini_subscription_sync_pending",
            "sync_pending": True,
            "message": "CRAGGemini host subscription sync is pending.",
        }
    if (
        status.get("valid") is True
        and isinstance(expected_payload_key_id, str)
        and SHA256.fullmatch(expected_payload_key_id)
    ):
        actual_key_id = status.get("payload_key_id") or permit_payload_key_id
        if (
            isinstance(actual_key_id, str)
            and SHA256.fullmatch(actual_key_id)
            and actual_key_id != expected_payload_key_id
        ):
            return {
                **status,
                "status": "invalid",
                "valid": False,
                "code": "license_payload_key_mismatch",
                "payload_key_id": actual_key_id,
                "message": "The CRAGGemini license payload key does not match the installed package.",
            }
    return status
AGY_SHA256 = AGY_UNPATCHED_SHA256
INFERENCE_MODULE = ROOT / "scripts/gemini_host_inference.py"
MODEL = re.compile(r"[a-z0-9][a-z0-9._-]{0,99}\Z")
INFER_REQUEST_ID = re.compile(r"[A-Za-z0-9][A-Za-z0-9._-]{0,127}\Z")
RUN_TTL = 150
# Idle TTL for burst agy slots above min_warm_slots inside craggemini pool.
# Resident NativeSession & min_warm_slots=1 base agy process are NEVER reaped for idle time.
NATIVE_SESSION_TTL = 1800
NATIVE_HEALTH_FAIL_THRESHOLD = 3
NATIVE_HEALTH_POLL_INTERVAL = 15.0
NATIVE_WARM_BACKOFF_MIN = 2.0
NATIVE_WARM_BACKOFF_MAX = 60.0
NATIVE_DEFAULT_MODEL = "gemini-3.8-flash-medium"
_BLOCKED_UPSTREAM_MODEL_RE = re.compile(r"(?:^tab_|(?:-disabled)\Z)", re.I)
_PREFERRED_SESSION_MODEL_PATTERNS = (
    re.compile(r"^gemini-3\.8-flash-medium\Z", re.I),
    re.compile(r"^gemini-3\.8-flash(?:-(?:low|medium|high))?\Z", re.I),
    re.compile(r"^gemini-(?:4-)?helium(?:-(?:minimal|low|medium|high|xhigh))?\Z", re.I),
    re.compile(
        r"^gemini-4-(?:neon|hydrogen|argon|carbon)(?:-(?:low|medium|high|xhigh))?\Z",
        re.I,
    ),
    re.compile(r"^gemini-3\.1-flash-image\Z", re.I),
)
DEFAULT_SIDE_REQUEST_BLOCK_LIST = ("/v1internal:writeTrajectoryAcls",)
MAX_SIDE_REQUEST_BLOCK_LIST = 64
MAX_SIDE_REQUEST_PATH_LEN = 256

DEFAULT_RUNTIME_POLICY = {
    "strategy": "balanced",
    "accounts_per_daemon": DEFAULT_ACCOUNTS_PER_DAEMON,
    "daemon_fault_isolation": True,
    "max_concurrency_per_account": DEFAULT_ENV_CONCURRENCY,
    "max_sessions_per_account": DEFAULT_MAX_SESSIONS,
    "min_warm_slots": 1,
    "session_idle_ttl_secs": NATIVE_SESSION_TTL,
    "max_queue": 32,
    "queue_timeout_ms": 10000,
    "timeout_ms": 0,
    "first_byte_timeout_ms": 180000,
    "idle_timeout_ms": 180000,
    "mcp_tool_timeout_ms": 1800000,
    "circuit_failure_threshold": 0,
    "circuit_open_ms": 30000,
    "eligibility_probe_interval_secs": int(ELIGIBILITY_PROBE_INTERVAL),
    "sticky_enabled": True,
    "sticky_ttl_secs": 1800,
    "require_shm": True,
    "shm_request_mb": 16,
    "shm_response_mb": 16,
    "attach_native_side_requests": True,
    "intercept_side_requests": True,
    "side_request_block_list": list(DEFAULT_SIDE_REQUEST_BLOCK_LIST),
    "default_system_prompt_mode": "official_full",
    "default_custom_agent_profile": "coding-agent",
}

# `agy models` lists text/agent models only; image-output models such as
# gemini-3.1-flash-image are known from the upstream model catalog.
_IMAGE_OUTPUT_MODEL_RE = re.compile(r"^(?:gemini-[a-z0-9._-]*-image(?:-[a-z0-9._-]+)?|gemini-nano-banana-[a-z0-9._-]+)\Z", re.I)


def _is_image_output_model(model):
    return (
        isinstance(model, str)
        and MODEL.fullmatch(model) is not None
        and _IMAGE_OUTPUT_MODEL_RE.fullmatch(model) is not None
        and _BLOCKED_UPSTREAM_MODEL_RE.search(model) is None
    )


def _upstream_image_models(account):
    """Image-output models that an upstream catalog read lists in `models` or `quotas`."""
    if not isinstance(account, dict):
        return []
    listed = account.get("models") if isinstance(account.get("models"), list) else []
    quotas = account.get("quotas") if isinstance(account.get("quotas"), list) else []
    listed = [*listed, *(quota.get("model") for quota in quotas if isinstance(quota, dict))]
    return sorted({model for model in listed if _is_image_output_model(model)})


def _clamp_policy_int(value, lo, hi, fallback):
    if type(value) is bool or not isinstance(value, (int, float)):
        return fallback
    num = int(round(value))
    return max(lo, min(hi, num))


def _normalize_side_request_block_list(raw, fallback):
    if not isinstance(raw, list):
        return list(fallback)
    seen = set()
    out = []
    for item in raw:
        if not isinstance(item, str):
            continue
        trimmed = item.strip()
        if (
            not trimmed
            or not trimmed.startswith("/")
            or len(trimmed) > MAX_SIDE_REQUEST_PATH_LEN
            or any(ch.isspace() or ord(ch) < 32 or ord(ch) == 127 for ch in trimmed)
            or trimmed == "/internal"
            or trimmed.startswith("/internal/")
        ):
            continue
        if trimmed in seen:
            continue
        seen.add(trimmed)
        out.append(trimmed)
        if len(out) >= MAX_SIDE_REQUEST_BLOCK_LIST:
            break
    return out


def normalize_runtime_policy(raw=None, base=None):
    merged = dict(DEFAULT_RUNTIME_POLICY)
    merged["side_request_block_list"] = list(DEFAULT_SIDE_REQUEST_BLOCK_LIST)
    if isinstance(base, dict):
        merged.update(base)
        merged["side_request_block_list"] = _normalize_side_request_block_list(
            merged.get("side_request_block_list"), DEFAULT_SIDE_REQUEST_BLOCK_LIST
        )
    if not isinstance(raw, dict):
        return merged
    if "capacity_defaults" in raw:
        merged["capacity_defaults"] = raw["capacity_defaults"]
    pool = raw.get("pool") if isinstance(raw.get("pool"), dict) else raw
    sticky = raw.get("sticky") if isinstance(raw.get("sticky"), dict) else raw
    shm = raw.get("shm") if isinstance(raw.get("shm"), dict) else raw
    strategy = pool.get("strategy", raw.get("strategy", merged["strategy"]))
    if strategy in SCHEDULING_STRATEGIES:
        merged["strategy"] = strategy
    merged["accounts_per_daemon"] = _clamp_policy_int(
        pool.get("accounts_per_daemon", raw.get("accounts_per_daemon")),
        1,
        MAX_ACCOUNTS_PER_DAEMON,
        merged["accounts_per_daemon"],
    )
    if isinstance(pool.get("daemon_fault_isolation"), bool):
        merged["daemon_fault_isolation"] = pool["daemon_fault_isolation"]
    elif isinstance(raw.get("daemon_fault_isolation"), bool):
        merged["daemon_fault_isolation"] = raw["daemon_fault_isolation"]
    merged["max_concurrency_per_account"] = _clamp_policy_int(
        pool.get("max_concurrency_per_account", raw.get("max_concurrency_per_account")),
        1,
        MAX_CONCURRENCY,
        merged["max_concurrency_per_account"],
    )
    merged["max_sessions_per_account"] = _clamp_policy_int(
        pool.get("max_sessions_per_account", raw.get("max_sessions_per_account")),
        1,
        MAX_LIVE_ACP_SESSIONS,
        merged["max_sessions_per_account"],
    )
    raw_live_acp = pool.get(
        "max_live_acp_sessions_per_account",
        raw.get("max_live_acp_sessions_per_account"),
    )
    if raw_live_acp is not None:
        merged["max_live_acp_sessions_per_account"] = _clamp_policy_int(
            raw_live_acp,
            1,
            MAX_LIVE_ACP_SESSIONS,
            merged.get(
                "max_live_acp_sessions_per_account",
                merged["max_sessions_per_account"],
            ),
        )
    raw_rules_mode = pool.get("rules_mode", raw.get("rules_mode"))
    if isinstance(raw_rules_mode, str) and raw_rules_mode.strip().lower() in (
        "official",
        "zero",
    ):
        merged["rules_mode"] = raw_rules_mode.strip().lower()
        if merged["rules_mode"] == "zero":
            merged.pop("rules_text", None)
    if "rules_text" in pool or "rules_text" in raw:
        raw_rules_text = pool.get("rules_text", raw.get("rules_text"))
        if raw_rules_text is None or raw_rules_text == "":
            merged.pop("rules_text", None)
        elif (
            isinstance(raw_rules_text, str)
            and merged.get("rules_mode") != "zero"
            and _valid_account_rules_text(raw_rules_text)
        ):
            merged["rules_text"] = raw_rules_text
    raw_probe_interval = pool.get(
        "eligibility_probe_interval_secs", raw.get("eligibility_probe_interval_secs")
    )
    if raw_probe_interval == 0 and type(raw_probe_interval) is int:
        merged["eligibility_probe_interval_secs"] = 0
    elif raw_probe_interval is not None:
        merged["eligibility_probe_interval_secs"] = _clamp_policy_int(
            raw_probe_interval, 30, 3600, merged["eligibility_probe_interval_secs"]
        )
    merged["min_warm_slots"] = min(
        merged["max_concurrency_per_account"],
        _clamp_policy_int(
            pool.get("min_warm_slots", raw.get("min_warm_slots")),
            0,
            16,
            merged["min_warm_slots"],
        ),
    )
    raw_ttl = pool.get("session_idle_ttl_secs", raw.get("session_idle_ttl_secs"))
    if raw_ttl == 0 and type(raw_ttl) is int:
        merged["session_idle_ttl_secs"] = 0
    elif raw_ttl is not None:
        merged["session_idle_ttl_secs"] = _clamp_policy_int(
            raw_ttl, 10, 86400, merged["session_idle_ttl_secs"]
        )
    merged["max_queue"] = _clamp_policy_int(
        pool.get("max_queue", raw.get("max_queue")), 0, MAX_QUEUE, merged["max_queue"]
    )
    merged["queue_timeout_ms"] = _clamp_policy_int(
        pool.get("queue_timeout_ms", raw.get("queue_timeout_ms")),
        100,
        3600000,
        merged["queue_timeout_ms"],
    )
    raw_timeout_ms = pool.get("timeout_ms", raw.get("timeout_ms"))
    if raw_timeout_ms == 0 and type(raw_timeout_ms) is int:
        merged["timeout_ms"] = 0
    elif raw_timeout_ms is not None:
        merged["timeout_ms"] = _clamp_policy_int(
            raw_timeout_ms,
            100,
            3600000,
            merged["timeout_ms"],
        )
    merged["first_byte_timeout_ms"] = _clamp_policy_int(
        pool.get("first_byte_timeout_ms", raw.get("first_byte_timeout_ms")),
        100,
        3600000,
        merged["first_byte_timeout_ms"],
    )
    merged["idle_timeout_ms"] = _clamp_policy_int(
        pool.get("idle_timeout_ms", raw.get("idle_timeout_ms")),
        100,
        3600000,
        merged["idle_timeout_ms"],
    )
    merged["mcp_tool_timeout_ms"] = _clamp_policy_int(
        pool.get("mcp_tool_timeout_ms", raw.get("mcp_tool_timeout_ms")),
        100,
        3600000,
        merged["mcp_tool_timeout_ms"],
    )
    merged["circuit_failure_threshold"] = _clamp_policy_int(
        pool.get("circuit_failure_threshold", raw.get("circuit_failure_threshold")),
        0,
        20,
        merged["circuit_failure_threshold"],
    )
    merged["circuit_open_ms"] = _clamp_policy_int(
        pool.get("circuit_open_ms", raw.get("circuit_open_ms")),
        1000,
        600000,
        merged["circuit_open_ms"],
    )
    if isinstance(sticky.get("enabled"), bool):
        merged["sticky_enabled"] = sticky["enabled"]
    elif isinstance(raw.get("sticky_enabled"), bool):
        merged["sticky_enabled"] = raw["sticky_enabled"]
    sticky_ttl = sticky.get("ttl_seconds", raw.get("sticky_ttl_secs"))
    if sticky_ttl is not None:
        merged["sticky_ttl_secs"] = _clamp_policy_int(
            sticky_ttl, 0, 604800, merged["sticky_ttl_secs"]
        )
    if isinstance(shm.get("require_shm"), bool):
        merged["require_shm"] = shm["require_shm"]
    elif isinstance(raw.get("require_shm"), bool):
        merged["require_shm"] = raw["require_shm"]
    merged["shm_request_mb"] = _clamp_policy_int(
        shm.get("request_mb", raw.get("shm_request_mb")),
        1,
        64,
        merged["shm_request_mb"],
    )
    merged["shm_response_mb"] = _clamp_policy_int(
        shm.get("response_mb", raw.get("shm_response_mb")),
        1,
        64,
        merged["shm_response_mb"],
    )
    for key in ("attach_native_side_requests", "intercept_side_requests"):
        if isinstance(raw.get(key), bool):
            merged[key] = raw[key]
    if "side_request_block_list" in raw:
        merged["side_request_block_list"] = _normalize_side_request_block_list(
            raw.get("side_request_block_list"), merged["side_request_block_list"]
        )
    raw_default_spm = pool.get(
        "default_system_prompt_mode",
        raw.get("default_system_prompt_mode", raw.get("craggemini_persona_preset")),
    )
    if isinstance(raw_default_spm, str) and raw_default_spm.strip():
        norm_spm = raw_default_spm.strip().lower().replace("_", "-")
        if norm_spm in ("zero", "0", "replace", "zero-inject", "0-inject", "0inject"):
            merged["default_system_prompt_mode"] = "zero"
        elif norm_spm in ("official-full", "official"):
            merged["default_system_prompt_mode"] = "official_full"
    raw_agent = pool.get(
        "default_custom_agent_profile",
        raw.get("default_custom_agent_profile", raw.get("craggemini_custom_agent_profile")),
    )
    if raw_agent is not None:
        merged["default_custom_agent_profile"] = normalize_custom_agent_profile(raw_agent)
    return merged


MAX_ACCOUNT_RULES_TEXT_BYTES = 24000
ACCOUNT_RULES_MODES = frozenset({"official", "zero"})

# Exact #[serde(deny_unknown_fields)] allowlists verified against CRAGGemini 0.5.7
# (src/main.rs::Config, src/pool.rs::PolicyPatch, src/binding.rs::AccountBindingConfig).
KERNEL_BASE_CONFIG_FIELDS = frozenset(
    {
        "run_dir",
        "internal_token",
        "external_api_token",
        "session_id",
        "model",
        "agy_sha256",
        "timeout_ms",
        "first_byte_timeout_ms",
        "idle_timeout_ms",
        "queue_timeout_ms",
        "max_queue",
        "vm_id",
        "license_dir",
        "host_license_dir",
        "shm_path",
        "shm_request_bytes",
        "shm_response_bytes",
        "mcp_tool_timeout_ms",
        "mcp_config_path",
        "resume_conversation_id",
        "agy_bin",
        "bridge_so",
        "verify_agy_sha256",
        "acp_mode",
        "allowed_agy_sha256s",
        "acp_include_default_customizations",
        "acp_startup_timeout_ms",
        "acp_max_sessions_per_worker",
        "strict_unique_proxy",
        "require_proxy_calibration",
        "auto_calibrate_on_start",
        "max_concurrency",
        "session_idle_ttl_secs",
        "system_prompt_mode",
        "strategy",
        "max_accounts",
        "sticky_enabled",
        "sticky_ttl_secs",
        "require_shm",
        "circuit_failure_threshold",
        "circuit_open_ms",
        "memory_limit_bytes",
        "memory_reserve_bytes",
        "slot_memory_estimate_bytes",
        "slot_rss_soft_limit_bytes",
        "global_max_slots",
        "accounts",
    }
)

CAPABILITY_POLICY_KEYS = {
    "attach_native_side_requests": "native_side_requests_v1",
    "intercept_side_requests": "side_request_intercept_v1",
    "side_request_block_list": "side_request_intercept_v1",
    "default_system_prompt_mode": "acp_custom_agent_v1",
    "default_custom_agent_profile": "acp_custom_agent_profile_v1",
}

KERNEL_CAPABILITY_CONFIG_FIELDS = {
    "acp_process_per_session_v1": frozenset({"max_live_acp_sessions_per_account"}),
    "native_side_requests_v1": frozenset({"attach_native_side_requests"}),
    "side_request_intercept_v1": frozenset(
        {"intercept_side_requests", "side_request_block_list"}
    ),
    "acp_custom_agent_v1": frozenset({"default_system_prompt_mode"}),
    "acp_custom_agent_profile_v1": frozenset({"default_custom_agent_profile"}),
}

KERNEL_BASE_POLICY_PATCH_FIELDS = frozenset(
    {
        "strategy",
        "max_accounts",
        "sticky_enabled",
        "sticky_ttl_secs",
        "require_shm",
        "circuit_failure_threshold",
        "circuit_open_ms",
    }
)

KERNEL_CAPABILITY_POLICY_PATCH_FIELDS = {
    "acp_process_per_session_v1": frozenset(
        {"max_live_acp_sessions_per_account", "session_idle_ttl_secs"}
    ),
    "native_side_requests_v1": frozenset({"attach_native_side_requests"}),
    "side_request_intercept_v1": frozenset(
        {"intercept_side_requests", "side_request_block_list"}
    ),
    "acp_custom_agent_v1": frozenset({"default_system_prompt_mode"}),
    "acp_custom_agent_profile_v1": frozenset({"default_custom_agent_profile"}),
}

ACCOUNT_BINDING_BASE_FIELDS = frozenset(
    {
        "account_id",
        "env_id",
        "agy_home",
        "work_dir",
        "run_dir",
        "proxy_id",
        "proxy_url",
        "proxy_sha256",
        "netns_transparent_egress",
        "max_concurrency",
        "min_warm_slots",
        "session_idle_ttl_secs",
        "model",
        "agy_bin",
        "bridge_so",
        "agy_args",
        "netns",
        "oauth_proxy_required",
        "allow_loopback_proxy",
        "calibration_target",
        "vm_id",
        "license_dir",
        "enabled",
    }
)

ACCOUNT_BINDING_CAPABILITY_FIELDS = {
    "account_rules_v1": frozenset({"rules_mode", "rules_text"}),
    "acp_process_per_session_v1": frozenset({"max_live_acp_sessions_per_account"}),
    "account_identity_env_v1": frozenset(
        {
            "timezone",
            "locale",
            "request_ip_address",
            "computer_profile_path",
            "computer_system_dir",
            "enable_telemetry",
        }
    ),
    "acp_custom_agent_v1": frozenset(
        {
            "acp_agent_name",
            "acp_agent_prompt",
            "acp_agent_tools",
        }
    ),
}

_ACP_AGENT_NAME_RE = re.compile(r"\A[a-z0-9][a-z0-9_-]{0,63}\Z")
_ACP_AGENT_RESERVED_NAMES = frozenset({"all", "default", "coordinator"})
# Zero-inject default agent (`routing.compatibility.craggemini_custom_agent_profile`): legacy
# profile aliases also mean "the default agent" and fall back to `coding-agent`. Shared vectors:
# test/fixtures/gemini-custom-agent-profile-golden.json.
DEFAULT_CUSTOM_AGENT_PROFILE = "coding-agent"
_CUSTOM_AGENT_PROFILE_ALIASES = frozenset(
    {"zero", "general", "software", "terminal", "shell", "coding"}
)
_ACP_AGENT_FORBIDDEN_BRAND_TOKENS = (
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
_ACP_AGENT_ALLOWED_TOOLS = frozenset(
    {
        "read_file",
        "edit_file",
        "write_file",
        "run_command",
        "search_web",
        "generate_image",
        "manage_task",
        "update_steps",
        "ask_question",
        "schedule",
        "send_message",
        "invoke_subagent",
        "define_subagent",
        "manage_subagents",
        "run_workflow",
        "swarm",
    }
)


def _contains_forbidden_acp_agent_brand(text):
    lower = text.lower()
    return any(tok in lower for tok in _ACP_AGENT_FORBIDDEN_BRAND_TOKENS)


def _valid_acp_agent_name(value):
    if not isinstance(value, str):
        return False
    slug = value.strip()
    if not _ACP_AGENT_NAME_RE.fullmatch(slug):
        return False
    if slug in _ACP_AGENT_RESERVED_NAMES or slug.startswith("coordinator-"):
        return False
    if "crag" in slug.lower():
        return False
    return not _contains_forbidden_acp_agent_brand(slug)


def normalize_custom_agent_profile(value):
    if not _valid_acp_agent_name(value):
        return DEFAULT_CUSTOM_AGENT_PROFILE
    slug = value.strip()
    if slug in _CUSTOM_AGENT_PROFILE_ALIASES:
        return DEFAULT_CUSTOM_AGENT_PROFILE
    return slug


def _valid_acp_agent_prompt(value):
    if not isinstance(value, str):
        return False
    raw = value.encode("utf-8", errors="ignore")
    if len(raw) > 32768:
        return False
    if any(ord(ch) < 32 and ch not in ("\n", "\r", "\t") for ch in value):
        return False
    return not _contains_forbidden_acp_agent_brand(value)

_SAFE_TIMEZONE_RE = re.compile(r"[A-Za-z0-9_+-]+(?:/[A-Za-z0-9_+-]+){0,3}\Z")
_SAFE_POSIX_LOCALE_RE = re.compile(
    r"[A-Za-z]{2,3}(?:_[A-Za-z0-9]{2,8})?(?:\.[A-Za-z0-9_-]{1,24})?\Z"
)
_SAFE_HOSTNAME_RE = re.compile(r"[A-Za-z0-9][A-Za-z0-9-]{0,62}\Z")
_SAFE_MACHINE_ID_RE = re.compile(r"[0-9a-f]{32}\Z")
_SAFE_INSTALLATION_ID_RE = re.compile(
    r"[0-9a-fA-F]{8}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{12}\Z"
)
_SAFE_SYSFILE_KEY_RE = re.compile(r"[A-Za-z0-9][A-Za-z0-9._-]{0,63}\Z")
_MAX_SYSFILE_BYTES = 16384
_MAX_SYSFILE_ENTRIES = 64


def _valid_iana_timezone(value):
    if not isinstance(value, str):
        return None
    tz = value.strip()
    if not tz or len(tz) > 64 or ".." in tz or tz.startswith("/") or tz.endswith("/"):
        return None
    if not _SAFE_TIMEZONE_RE.fullmatch(tz):
        return None
    for seg in tz.split("/"):
        if not seg or seg in (".", ".."):
            return None
    return tz


def _resolve_zoneinfo_file(tz, *, zoneinfo_root="/usr/share/zoneinfo"):
    valid_tz = _valid_iana_timezone(tz)
    if not valid_tz:
        return None
    try:
        root = Path(zoneinfo_root).resolve()
        candidate = (root / valid_tz).resolve()
        if not candidate.is_relative_to(root) or candidate == root:
            return None
        if not candidate.is_file():
            return None
        return candidate
    except OSError:
        return None


def _normalize_posix_locale(value):
    if not isinstance(value, str):
        return None
    raw = value.strip()
    if not raw or len(raw) > 48:
        return None
    if raw.upper() in ("C", "POSIX", "C.UTF-8", "C.UTF8"):
        return "C.UTF-8"
    # Convert BCP-47 style e.g. "en-US" -> "en_US.UTF-8"
    if "-" in raw and "." not in raw and "_" not in raw:
        parts = raw.split("-")
        if len(parts) == 2 and parts[0].isalpha() and parts[1].isalnum():
            raw = f"{parts[0].lower()}_{parts[1].upper()}.UTF-8"
    elif "." not in raw and "_" in raw:
        raw = f"{raw}.UTF-8"
    return raw if _SAFE_POSIX_LOCALE_RE.fullmatch(raw) else None


def _valid_ip_string(value):
    if not isinstance(value, str):
        return None
    trimmed = value.strip()
    if not trimmed or len(trimmed) > 64:
        return None
    try:
        return str(ipaddress.ip_address(trimmed))
    except ValueError:
        return None


def _valid_hostname(value):
    if not isinstance(value, str):
        return None
    trimmed = value.strip()
    return trimmed if _SAFE_HOSTNAME_RE.fullmatch(trimmed) else None


def _valid_machine_id(value):
    if not isinstance(value, str):
        return None
    trimmed = value.strip().lower()
    return trimmed if _SAFE_MACHINE_ID_RE.fullmatch(trimmed) else None


def _valid_installation_id(value):
    if not isinstance(value, str):
        return None
    trimmed = value.strip().lower()
    return trimmed if _SAFE_INSTALLATION_ID_RE.fullmatch(trimmed) else None


def _clean_profile_text(value, max_len=128):
    if not isinstance(value, str):
        return None
    cleaned = value.strip()
    if not cleaned or any(ch in cleaned for ch in "\r\n\x00"):
        return None
    return cleaned[:max_len]


def _sanitize_computer_profile(raw):
    if not isinstance(raw, dict):
        return None
    out = {
        "schema_version": int(raw["schema_version"])
        if type(raw.get("schema_version")) is int and 1 <= raw["schema_version"] <= 16
        else 1,
        "platform": _clean_profile_text(raw.get("platform"), 32) or "linux",
    }
    seed_id = _clean_profile_text(raw.get("seed_id"), 160)
    if seed_id:
        out["seed_id"] = seed_id
    fp_rev = raw.get("fingerprint_rev")
    out["fingerprint_rev"] = fp_rev if type(fp_rev) is int and 1 <= fp_rev <= 1_000_000 else 1

    raw_egress = raw.get("egress") if isinstance(raw.get("egress"), dict) else {}
    raw_geo = raw_egress.get("geo") if isinstance(raw_egress.get("geo"), dict) else {}
    geo = {}
    for key, limit in (
        ("country", 80),
        ("iso3166", 16),
        ("region", 80),
        ("region_code", 16),
        ("city", 80),
        ("locale", 48),
        ("source", 32),
    ):
        val = _clean_profile_text(raw_geo.get(key), limit)
        if val:
            geo[key] = val
    tz = _valid_iana_timezone(raw_geo.get("timezone"))
    if tz:
        geo["timezone"] = tz
    out["egress"] = {
        "bound_ip": _valid_ip_string(raw_egress.get("bound_ip")),
        "request_ip_address": _valid_ip_string(raw_egress.get("request_ip_address")),
        "use_client_ip_as_quota_user": (
            raw_egress["use_client_ip_as_quota_user"]
            if type(raw_egress.get("use_client_ip_as_quota_user")) is bool
            else True
        ),
        "block_in_embargoed_countries": (
            raw_egress["block_in_embargoed_countries"]
            if type(raw_egress.get("block_in_embargoed_countries")) is bool
            else False
        ),
        "geo": geo,
    }

    raw_device = raw.get("device") if isinstance(raw.get("device"), dict) else {}
    device = {}
    hostname = _valid_hostname(raw_device.get("hostname"))
    if hostname:
        device["hostname"] = hostname
    machine_id = _valid_machine_id(raw_device.get("machine_id"))
    if machine_id:
        device["machine_id"] = machine_id
    install_id = _valid_installation_id(raw_device.get("installation_id"))
    if install_id:
        device["installation_id"] = install_id
        device["clearcut_device_id"] = (
            _valid_installation_id(raw_device.get("clearcut_device_id")) or install_id
        )
    for key, limit in (
        ("hardware_uuid", 64),
        ("mac_address", 32),
        ("hardware_identifier", 128),
        ("device_fingerprint", 128),
        ("source_profile", 128),
        ("sys_vendor", 128),
        ("product_name", 128),
        ("cpu_brand", 128),
        ("os_name", 128),
        ("os_version", 64),
        ("os_build", 64),
        ("platform", 32),
        ("locale", 48),
        ("posix_locale", 48),
        ("timezone", 64),
        ("vendor", 64),
        ("model", 128),
    ):
        val = _clean_profile_text(raw_device.get(key), limit)
        if val:
            device[key] = val
    out["device"] = device

    raw_account = raw.get("account") if isinstance(raw.get("account"), dict) else {}
    account_meta = {
        "principal_email": _clean_profile_text(raw_account.get("principal_email"), 254),
        "oauth_client_id": _clean_profile_text(raw_account.get("oauth_client_id"), 256),
        "tos_accepted": (
            raw_account["tos_accepted"]
            if type(raw_account.get("tos_accepted")) is bool
            else None
        ),
        "is_gcp_tos": (
            raw_account["is_gcp_tos"]
            if type(raw_account.get("is_gcp_tos")) is bool
            else None
        ),
        "has_firebase_id_token": raw_account.get("has_firebase_id_token") is True,
    }
    out["account"] = account_meta

    raw_tel = raw.get("telemetry") if isinstance(raw.get("telemetry"), dict) else {}
    raw_mode = raw_tel.get("mode")
    if raw_mode in ("enabled", "on"):
        tel_mode = "enabled"
    elif raw_mode in ("disabled", "off"):
        tel_mode = "disabled"
    else:
        tel_mode = "inherit"
    out["telemetry"] = {
        "enabled": raw_tel["enabled"] if type(raw_tel.get("enabled")) is bool else True,
        "mode": tel_mode,
        "clearcut_per_device_sampling": (
            raw_tel["clearcut_per_device_sampling"]
            if type(raw_tel.get("clearcut_per_device_sampling")) is bool
            else True
        ),
    }
    for ts_key in ("created_at", "updated_at", "env_id"):
        ts_val = _clean_profile_text(raw.get(ts_key), 80)
        if ts_val:
            out[ts_key] = ts_val
    return out


def env_installation_id(env):
    if not isinstance(env, dict):
        return None
    cp = env.get("computer_profile")
    if not isinstance(cp, dict):
        return None
    dev = cp.get("device")
    if not isinstance(dev, dict):
        return None
    return _valid_installation_id(dev.get("installation_id"))


def env_effective_hostname(env):
    if isinstance(env, dict):
        cp = env.get("computer_profile")
        if isinstance(cp, dict) and isinstance(cp.get("device"), dict):
            hn = _valid_hostname(cp["device"].get("hostname"))
            if hn:
                return hn
    return env_hostname(env)


def env_effective_timezone(env):
    if not isinstance(env, dict):
        return None
    cp = env.get("computer_profile")
    if not isinstance(cp, dict):
        return None
    egress = cp.get("egress")
    if not isinstance(egress, dict):
        return None
    geo = egress.get("geo")
    if not isinstance(geo, dict):
        return None
    return _valid_iana_timezone(geo.get("timezone"))


def env_effective_locale(env):
    if not isinstance(env, dict):
        return None
    cp = env.get("computer_profile")
    if not isinstance(cp, dict):
        return None
    egress = cp.get("egress")
    if not isinstance(egress, dict):
        return None
    geo = egress.get("geo")
    if not isinstance(geo, dict):
        return None
    return _normalize_posix_locale(geo.get("locale"))


def env_effective_request_ip(env):
    if not isinstance(env, dict):
        return None
    cp = env.get("computer_profile")
    if not isinstance(cp, dict):
        return None
    egress = cp.get("egress")
    if not isinstance(egress, dict):
        return None
    return _valid_ip_string(egress.get("request_ip_address")) or _valid_ip_string(
        egress.get("bound_ip")
    )


def env_effective_telemetry(env):
    if isinstance(env, dict):
        if type(env.get("telemetry_enabled")) is bool:
            return env["telemetry_enabled"]
        cp = env.get("computer_profile")
        if isinstance(cp, dict) and isinstance(cp.get("telemetry"), dict):
            val = cp["telemetry"].get("enabled")
            if type(val) is bool:
                return val
    return True


def env_identity_signature(env):
    cp = env.get("computer_profile") if isinstance(env, dict) else None
    fp_rev = cp.get("fingerprint_rev") if isinstance(cp, dict) else None
    return (
        env_effective_timezone(env),
        env_effective_locale(env),
        env_effective_request_ip(env),
        env_effective_telemetry(env),
        fp_rev,
        env_installation_id(env),
    )


def extract_account_identity_env_fields(
    env, *, computer_profile_path=None, computer_system_dir=None
):
    out = {"enable_telemetry": env_effective_telemetry(env)}
    tz = env_effective_timezone(env)
    if tz:
        out["timezone"] = tz
    locale = env_effective_locale(env)
    if locale:
        out["locale"] = locale
    req_ip = env_effective_request_ip(env)
    if req_ip:
        out["request_ip_address"] = req_ip
    if isinstance(computer_profile_path, str) and computer_profile_path:
        out["computer_profile_path"] = computer_profile_path
    if isinstance(computer_system_dir, str) and computer_system_dir:
        out["computer_system_dir"] = computer_system_dir
    return out


_DIR_OPEN_FLAGS = os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW | os.O_CLOEXEC
_FILE_READ_FLAGS = os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK | os.O_CLOEXEC
_FILE_CREATE_FLAGS = os.O_WRONLY | os.O_CREAT | os.O_EXCL | os.O_NOFOLLOW | os.O_CLOEXEC


def _check_safe_component(name):
    if (
        not isinstance(name, str)
        or not name
        or name in (".", "..")
        or "/" in name
        or "\x00" in name
    ):
        raise ValueError(f"Unsafe path component: {name!r}")
    return name


def _set_fd_owner_mode(fd, *, mode=None, uid=None, gid=None):
    if uid is not None and os.geteuid() == 0:
        os.fchown(fd, uid, uid if gid is None else gid)
    if mode is not None:
        os.fchmod(fd, mode)


def _open_dir_fd_nofollow(path):
    """Open an existing directory without following a symlink at the final component."""
    try:
        return os.open(path, _DIR_OPEN_FLAGS)
    except OSError as err:
        if err.errno == errno.ELOOP:
            raise OSError(errno.ELOOP, f"Refusing symlink directory: {path}") from err
        if err.errno == errno.ENOTDIR:
            is_link = False
            try:
                is_link = stat.S_ISLNK(os.lstat(path).st_mode)
            except OSError:
                is_link = False
            if is_link:
                raise OSError(
                    errno.ELOOP, f"Refusing symlink directory: {path}"
                ) from err
        raise


def _open_or_create_child_dir_fd(parent_fd, name, *, mode=0o755, uid=None, gid=None):
    """Open or create a single child directory beneath parent_fd without following symlinks."""
    _check_safe_component(name)
    try:
        os.mkdir(name, mode, dir_fd=parent_fd)
    except FileExistsError:
        pass
    try:
        child_fd = os.open(name, _DIR_OPEN_FLAGS, dir_fd=parent_fd)
    except OSError as err:
        if err.errno == errno.ELOOP:
            raise OSError(errno.ELOOP, f"Refusing symlink directory: {name}") from err
        if err.errno == errno.ENOTDIR:
            is_link = False
            try:
                is_link = stat.S_ISLNK(os.lstat(name, dir_fd=parent_fd).st_mode)
            except OSError:
                is_link = False
            if is_link:
                raise OSError(
                    errno.ELOOP, f"Refusing symlink directory: {name}"
                ) from err
        raise
    try:
        info = os.fstat(child_fd)
        if not stat.S_ISDIR(info.st_mode):
            raise OSError(errno.ENOTDIR, f"Expected directory: {name}")
        _set_fd_owner_mode(child_fd, mode=mode, uid=uid, gid=gid)
        return child_fd
    except BaseException:
        os.close(child_fd)
        raise


def _open_or_create_dir_fd(target_dir, *, mode=0o755, uid=None, gid=None, anchor_dir=None):
    """Open or create target_dir component-by-component with O_NOFOLLOW + dir_fd."""
    target = Path(target_dir)
    if ".." in target.parts:
        raise ValueError(f"Refusing path traversal in target directory: {target}")
    if anchor_dir is not None:
        anchor = Path(anchor_dir)
        if ".." in anchor.parts:
            raise ValueError(f"Refusing path traversal in anchor directory: {anchor}")
        rel = target.relative_to(anchor)
        fd = _open_dir_fd_nofollow(anchor)
        try:
            for part in rel.parts:
                next_fd = _open_or_create_child_dir_fd(
                    fd, part, mode=mode, uid=uid, gid=gid
                )
                os.close(fd)
                fd = next_fd
            if not rel.parts:
                _set_fd_owner_mode(fd, mode=mode, uid=uid, gid=gid)
            return fd
        except BaseException:
            os.close(fd)
            raise

    missing = []
    cur = target
    while True:
        try:
            info = os.lstat(cur)
        except FileNotFoundError:
            parent = cur.parent
            if parent == cur:
                raise
            missing.append(cur.name)
            cur = parent
            continue
        if stat.S_ISLNK(info.st_mode):
            raise OSError(errno.ELOOP, f"Refusing symlink directory: {cur}")
        if not stat.S_ISDIR(info.st_mode):
            raise OSError(errno.ENOTDIR, f"Expected directory: {cur}")
        break

    if not missing and cur.parent != cur:
        missing.append(cur.name)
        cur = cur.parent

    fd = _open_dir_fd_nofollow(cur)
    try:
        for part in reversed(missing):
            next_fd = _open_or_create_child_dir_fd(
                fd, part, mode=mode, uid=uid, gid=gid
            )
            os.close(fd)
            fd = next_fd
        if not missing:
            _set_fd_owner_mode(fd, mode=mode, uid=uid, gid=gid)
        return fd
    except BaseException:
        os.close(fd)
        raise


def _atomic_write_bytes_in_dir_fd(
    dir_fd, name, data, *, mode=0o644, uid=None, gid=None, require_existing=False, expected_token=None
):
    """Atomically write data to name inside a verified dir_fd without following symlinks.

    When the target already exists as a regular file with byte-identical content, preserve its
    inode (skip ``os.replace()``) and only reconcile owner/mode in place so active single-file
    ``bwrap --ro-bind`` mounts (e.g. ``localtime`` / ``timezone``) never become ``st_nlink=0``.
    """
    _check_safe_component(name)
    try:
        existing = os.lstat(name, dir_fd=dir_fd)
    except FileNotFoundError:
        if require_existing:
            raise
        existing = None
    if existing is not None:
        if stat.S_ISLNK(existing.st_mode):
            raise OSError(errno.ELOOP, f"Refusing symlink file target: {name}")
        if not stat.S_ISREG(existing.st_mode):
            raise OSError(errno.EPERM, f"Refusing non-regular file target: {name}")
        if existing.st_size == len(data):
            try:
                read_fd = os.open(name, _FILE_READ_FLAGS, dir_fd=dir_fd)
            except FileNotFoundError:
                read_fd = None
            except OSError as err:
                if err.errno == errno.ELOOP:
                    raise OSError(errno.ELOOP, f"Refusing symlink file target: {name}") from err
                raise
            if read_fd is not None:
                try:
                    info = os.fstat(read_fd)
                    if not stat.S_ISREG(info.st_mode):
                        raise OSError(errno.EPERM, f"Refusing non-regular file target: {name}")
                    if info.st_size == len(data):
                        chunks = []
                        remaining = len(data) + 1
                        while remaining > 0:
                            chunk = os.read(read_fd, min(65536, remaining))
                            if not chunk:
                                break
                            chunks.append(chunk)
                            remaining -= len(chunk)
                        if b"".join(chunks) == data:
                            target_gid = uid if gid is None else gid
                            need_chown = (
                                uid is not None
                                and os.geteuid() == 0
                                and (info.st_uid != uid or info.st_gid != target_gid)
                            )
                            need_chmod = (
                                mode is not None
                                and stat.S_IMODE(info.st_mode) != mode
                            )
                            if need_chown or need_chmod:
                                _set_fd_owner_mode(
                                    read_fd,
                                    mode=mode if need_chmod else None,
                                    uid=uid if need_chown else None,
                                    gid=target_gid if need_chown else None,
                                )
                            return
                finally:
                    os.close(read_fd)

    tmp_name = f".{name}.{secrets.token_hex(8)}"
    fd = os.open(tmp_name, _FILE_CREATE_FLAGS, 0o600, dir_fd=dir_fd)
    replaced = False
    try:
        try:
            out = os.fdopen(fd, "wb")
        except BaseException:
            os.close(fd)
            raise
        with out:
            out.write(data)
            out.flush()
            _set_fd_owner_mode(out.fileno(), mode=mode, uid=uid, gid=gid)
            os.fsync(out.fileno())
        try:
            existing_after = os.lstat(name, dir_fd=dir_fd)
        except FileNotFoundError:
            if require_existing:
                raise
            existing_after = None
        if require_existing and not os.path.samestat(existing, existing_after):
            raise OSError(errno.ESTALE, "credential changed during write-back")
        if existing_after is not None:
            if stat.S_ISLNK(existing_after.st_mode):
                raise OSError(errno.ELOOP, f"Refusing symlink file target: {name}")
            if not stat.S_ISREG(existing_after.st_mode):
                raise OSError(errno.EPERM, f"Refusing non-regular file target: {name}")
        if expected_token is not None and read_profile_token(dir_fd, uid)[1:] != expected_token:
            # Native writers do not take the refresh lock and may update the marker in place.
            raise OSError(errno.ESTALE, "credential changed during write-back")
        # renameat() replaces the directory entry atomically and never follows a dst symlink.
        os.replace(tmp_name, name, src_dir_fd=dir_fd, dst_dir_fd=dir_fd)
        replaced = True
    finally:
        if not replaced:
            try:
                os.unlink(tmp_name, dir_fd=dir_fd)
            except FileNotFoundError:
                pass


def _safe_clear_dir_fd(dir_fd, *, depth=0):
    if depth > 16:
        raise OSError(errno.ELOOP, "Directory removal nesting too deep")
    for entry in list(os.listdir(dir_fd)):
        if entry in (".", ".."):
            continue
        _safe_remove_entry_in_dir_fd(dir_fd, entry, depth=depth + 1)


def _safe_remove_entry_in_dir_fd(parent_fd, name, *, depth=0):
    _check_safe_component(name)
    try:
        info = os.lstat(name, dir_fd=parent_fd)
    except FileNotFoundError:
        return
    if stat.S_ISLNK(info.st_mode) or not stat.S_ISDIR(info.st_mode):
        try:
            os.unlink(name, dir_fd=parent_fd)
        except FileNotFoundError:
            return
        return
    try:
        child_fd = os.open(name, _DIR_OPEN_FLAGS, dir_fd=parent_fd)
    except FileNotFoundError:
        return
    except OSError as err:
        if err.errno in (errno.ELOOP, errno.ENOTDIR):
            try:
                os.unlink(name, dir_fd=parent_fd)
            except FileNotFoundError:
                pass
            return
        raise
    try:
        _safe_clear_dir_fd(child_fd, depth=depth)
    finally:
        os.close(child_fd)
    try:
        os.rmdir(name, dir_fd=parent_fd)
    except FileNotFoundError:
        pass


def _safe_remove_entry_under_dir(anchor_dir, name):
    try:
        parent_fd = _open_dir_fd_nofollow(anchor_dir)
    except OSError:
        return
    try:
        _safe_remove_entry_in_dir_fd(parent_fd, name)
    except OSError:
        pass
    finally:
        os.close(parent_fd)


def _read_guest_profile_file(profile_dir, rel_parts, expected_uid, *, max_bytes=4096):
    """Read a small regular file under profile_dir/home/.gemini/antigravity-cli without following symlinks."""
    fd = None
    try:
        fd = _open_dir_fd_nofollow(profile_dir)
        for part in ("home", ".gemini", "antigravity-cli", *rel_parts[:-1]):
            _check_safe_component(part)
            child = os.open(part, _DIR_OPEN_FLAGS, dir_fd=fd)
            os.close(fd)
            fd = child
        leaf = _check_safe_component(rel_parts[-1])
        file_fd = os.open(leaf, _FILE_READ_FLAGS, dir_fd=fd)
        with os.fdopen(file_fd, "rb") as stream:
            info = os.fstat(stream.fileno())
            if (
                not stat.S_ISREG(info.st_mode)
                or (expected_uid is not None and info.st_uid != expected_uid)
                or not 0 < info.st_size <= max_bytes
            ):
                return None
            raw = stream.read(max_bytes + 1)
            return raw if 0 < len(raw) <= max_bytes else None
    except (OSError, ValueError):
        return None
    finally:
        if fd is not None:
            os.close(fd)


def _atomic_write_bytes(target, data, *, mode=0o644, uid=None, anchor_dir=None, dir_mode=0o755):
    target_path = Path(target)
    dir_fd = _open_or_create_dir_fd(
        target_path.parent, mode=dir_mode, uid=uid, anchor_dir=anchor_dir
    )
    try:
        _atomic_write_bytes_in_dir_fd(
            dir_fd, target_path.name, data, mode=mode, uid=uid
        )
    finally:
        os.close(dir_fd)


_JETSKI_INSTALL_UUID_RE = re.compile(
    r'(?m)^([ \t]*installation_uuid[ \t]*:[ \t]*)"[^"]*"([ \t]*)$'
)


def _align_jetski_state_pbtxt_in_dir_fd(sub_fd, valid_id, uid):
    existing = ""
    try:
        rfd = os.open("jetski_state.pbtxt", _FILE_READ_FLAGS, dir_fd=sub_fd)
    except FileNotFoundError:
        rfd = None
    if rfd is not None:
        with os.fdopen(rfd, "rb") as stream:
            info = os.fstat(stream.fileno())
            if not stat.S_ISREG(info.st_mode) or info.st_size > _MAX_SYSFILE_BYTES:
                raise OSError(errno.EINVAL, "invalid jetski_state.pbtxt")
            existing = stream.read(_MAX_SYSFILE_BYTES + 1).decode("utf-8", errors="replace")
    target_line = f'installation_uuid: "{valid_id}"'
    if existing:
        if _JETSKI_INSTALL_UUID_RE.search(existing):
            updated = _JETSKI_INSTALL_UUID_RE.sub(
                rf'\1"{valid_id}"\2', existing, count=1
            )
        else:
            sep = "" if existing.endswith("\n") else "\n"
            updated = f"{existing}{sep}{target_line}\n"
    else:
        updated = f"{target_line}\n"
    if updated != existing:
        _atomic_write_bytes_in_dir_fd(
            sub_fd,
            "jetski_state.pbtxt",
            updated.encode("utf-8"),
            mode=0o600,
            uid=uid,
        )


def _write_agy_installation_ids(home_dir, uid, installation_id, *, anchor_dir=None):
    valid_id = _valid_installation_id(installation_id)
    if not valid_id:
        return False
    # AGY 1.5.20+ strictly requires a 36-byte raw ASCII UUID without trailing newline.
    payload = valid_id.encode("ascii")
    home_fd = _open_or_create_dir_fd(
        home_dir, mode=0o700, uid=uid, anchor_dir=anchor_dir
    )
    try:
        gemini_fd = _open_or_create_child_dir_fd(
            home_fd, ".gemini", mode=0o700, uid=uid
        )
        try:
            for subdir in ("antigravity-cli", "antigravity-ide"):
                sub_fd = _open_or_create_child_dir_fd(
                    gemini_fd, subdir, mode=0o700, uid=uid
                )
                try:
                    _atomic_write_bytes_in_dir_fd(
                        sub_fd, "installation_id", payload, mode=0o600, uid=uid
                    )
                    if subdir == "antigravity-cli":
                        _align_jetski_state_pbtxt_in_dir_fd(sub_fd, valid_id, uid)
                finally:
                    os.close(sub_fd)
        finally:
            os.close(gemini_fd)
    finally:
        os.close(home_fd)
    return True


def _persist_computer_files(
    env_dir,
    *,
    computer_profile=None,
    system_files=None,
    zoneinfo_root="/usr/share/zoneinfo",
):
    env_fd = _open_dir_fd_nofollow(env_dir)
    computer_fd = None
    system_fd = None
    etc_fd = None
    try:
        computer_fd = _open_or_create_child_dir_fd(env_fd, "computer", mode=0o755)
        system_fd = _open_or_create_child_dir_fd(computer_fd, "system", mode=0o755)
        etc_fd = _open_or_create_child_dir_fd(system_fd, "etc", mode=0o755)

        sanitized_profile = (
            _sanitize_computer_profile(computer_profile)
            if isinstance(computer_profile, dict)
            else None
        )
        if sanitized_profile is not None:
            _atomic_write_bytes_in_dir_fd(
                computer_fd,
                "computer-profile.json",
                (json.dumps(sanitized_profile, indent=2, sort_keys=True) + "\n").encode(
                    "utf-8"
                ),
                mode=0o644,
            )

        sf = system_files if isinstance(system_files, dict) else {}
        hostname = _valid_hostname(sf.get("hostname")) or (
            _valid_hostname(sanitized_profile.get("device", {}).get("hostname"))
            if sanitized_profile
            else None
        )
        if hostname:
            _atomic_write_bytes_in_dir_fd(
                etc_fd, "hostname", (hostname + "\n").encode("ascii"), mode=0o644
            )

        machine_id = _valid_machine_id(sf.get("machine_id")) or (
            _valid_machine_id(sanitized_profile.get("device", {}).get("machine_id"))
            if sanitized_profile
            else None
        )
        if machine_id:
            mid_bytes = (machine_id + "\n").encode("ascii")
            # Write only the per-computer machine-id under computer/system/etc/machine-id
            # (mounted by craggemini exclusively for agy child processes via computer_system_dir).
            # Top-level env_dir/machine-id is locked to CRAGM1 license binding and must never be modified here.
            _atomic_write_bytes_in_dir_fd(etc_fd, "machine-id", mid_bytes, mode=0o644)

        tz = _valid_iana_timezone(sf.get("timezone")) or (
            _valid_iana_timezone(
                sanitized_profile.get("egress", {}).get("geo", {}).get("timezone")
            )
            if sanitized_profile
            else None
        )
        if tz:
            _atomic_write_bytes_in_dir_fd(
                etc_fd, "timezone", (tz + "\n").encode("ascii"), mode=0o644
            )
            zi_src = _resolve_zoneinfo_file(tz, zoneinfo_root=zoneinfo_root)
            if zi_src is not None:
                try:
                    zi_bytes = zi_src.read_bytes()
                    if 0 < len(zi_bytes) <= 65536:
                        _atomic_write_bytes_in_dir_fd(
                            etc_fd, "localtime", zi_bytes, mode=0o644
                        )
                except OSError:
                    pass

        locale_val = _normalize_posix_locale(sf.get("locale")) or (
            _normalize_posix_locale(
                sanitized_profile.get("egress", {}).get("geo", {}).get("locale")
            )
            if sanitized_profile
            else None
        )
        if locale_val:
            _atomic_write_bytes_in_dir_fd(
                etc_fd,
                "locale.conf",
                f"LANG={locale_val}\n".encode("ascii"),
                mode=0o644,
            )

        os_release = sf.get("os_release")
        if (
            isinstance(os_release, str)
            and 0 < len(os_release.encode("utf-8")) <= _MAX_SYSFILE_BYTES
        ):
            _atomic_write_bytes_in_dir_fd(
                etc_fd, "os-release", os_release.encode("utf-8"), mode=0o644
            )

        kin_computer = sf.get("kin_computer")
        if (
            isinstance(kin_computer, str)
            and 0 < len(kin_computer.encode("utf-8")) <= _MAX_SYSFILE_BYTES
        ):
            _atomic_write_bytes_in_dir_fd(
                etc_fd, "kin-computer", kin_computer.encode("utf-8"), mode=0o644
            )

        for map_key, rel_parts in (("dmi", ("dmi", "id")), ("hardware", ("hardware",))):
            entries = sf.get(map_key)
            if not isinstance(entries, dict):
                continue
            parent_fd = system_fd
            opened_fds = []
            try:
                for part in rel_parts:
                    child_fd = _open_or_create_child_dir_fd(
                        parent_fd, part, mode=0o755
                    )
                    opened_fds.append(child_fd)
                    parent_fd = child_fd
                written = 0
                for k, v in entries.items():
                    if written >= _MAX_SYSFILE_ENTRIES:
                        break
                    if (
                        not isinstance(k, str)
                        or not _SAFE_SYSFILE_KEY_RE.fullmatch(k)
                        or k in (".", "..")
                    ):
                        continue
                    if not isinstance(v, (str, int, float, bool)):
                        continue
                    raw_str = str(v)
                    raw_bytes = (
                        raw_str if raw_str.endswith("\n") else raw_str + "\n"
                    ).encode("utf-8")
                    if len(raw_bytes) > _MAX_SYSFILE_BYTES:
                        continue
                    _atomic_write_bytes_in_dir_fd(parent_fd, k, raw_bytes, mode=0o644)
                    written += 1
            finally:
                for fd in reversed(opened_fds):
                    os.close(fd)

        return sanitized_profile
    finally:
        for fd in (etc_fd, system_fd, computer_fd, env_fd):
            if fd is not None:
                os.close(fd)


def _copy_dir_fd_recursive(src_fd, dst_fd, uid, *, depth=0):
    if depth > 16:
        raise OSError(errno.ELOOP, "Computer tree nesting too deep")
    expected_entries = set()
    for entry in sorted(os.listdir(src_fd)):
        if entry.startswith("."):
            continue
        _check_safe_component(entry)
        try:
            src_info = os.lstat(entry, dir_fd=src_fd)
        except OSError:
            continue
        if stat.S_ISLNK(src_info.st_mode):
            continue
        if stat.S_ISDIR(src_info.st_mode):
            try:
                child_src_fd = os.open(entry, _DIR_OPEN_FLAGS, dir_fd=src_fd)
            except OSError:
                continue
            try:
                child_dst_fd = _open_or_create_child_dir_fd(
                    dst_fd, entry, mode=0o755, uid=uid
                )
                try:
                    _copy_dir_fd_recursive(
                        child_src_fd, child_dst_fd, uid, depth=depth + 1
                    )
                finally:
                    os.close(child_dst_fd)
            finally:
                os.close(child_src_fd)
            expected_entries.add(entry)
        elif stat.S_ISREG(src_info.st_mode):
            try:
                file_fd = os.open(entry, _FILE_READ_FLAGS, dir_fd=src_fd)
            except OSError:
                continue
            try:
                with os.fdopen(file_fd, "rb") as stream:
                    info = os.fstat(stream.fileno())
                    if not stat.S_ISREG(info.st_mode) or info.st_size > 131072:
                        continue
                    data = stream.read(131073)
            except OSError:
                continue
            if len(data) > 131072:
                continue
            # Destination symlink refusal (ELOOP) must propagate and abort staging.
            _atomic_write_bytes_in_dir_fd(dst_fd, entry, data, mode=0o644, uid=uid)
            expected_entries.add(entry)

    # Safely prune stale destination entries without following symlinks.
    for existing_entry in list(os.listdir(dst_fd)):
        if existing_entry in (".", "..") or existing_entry in expected_entries:
            continue
        _safe_remove_entry_in_dir_fd(dst_fd, existing_entry, depth=depth + 1)


def _copy_computer_tree_for_uid(src_dir, dst_dir, uid, *, dst_anchor_dir=None):
    try:
        src_fd = _open_dir_fd_nofollow(src_dir)
    except OSError:
        return False
    try:
        dst_fd = _open_or_create_dir_fd(
            dst_dir, mode=0o755, uid=uid, anchor_dir=dst_anchor_dir
        )
        try:
            _copy_dir_fd_recursive(src_fd, dst_fd, uid)
        finally:
            os.close(dst_fd)
    finally:
        os.close(src_fd)
    return True


def _valid_account_rules_text(text):
    if not isinstance(text, str) or not text.strip():
        return False
    if len(text.encode("utf-8")) > MAX_ACCOUNT_RULES_TEXT_BYTES:
        return False
    for ch in text:
        code_pt = ord(ch)
        if (code_pt < 0x20 or code_pt == 0x7F or 0x80 <= code_pt <= 0x9F) and ch not in (
            "\n",
            "\r",
            "\t",
        ):
            return False
    return True


def extract_account_rules_fields(env, policy=None):
    raw_mode = env.get("rules_mode") if isinstance(env, dict) else None
    if raw_mode is None and isinstance(policy, dict):
        raw_mode = policy.get("rules_mode")
    mode = (
        raw_mode.strip().lower()
        if isinstance(raw_mode, str) and raw_mode.strip().lower() in ACCOUNT_RULES_MODES
        else None
    )
    has_env_text = isinstance(env, dict) and "rules_text" in env
    raw_text = (
        env.get("rules_text")
        if has_env_text
        else (policy.get("rules_text") if isinstance(policy, dict) else None)
    )
    out = {}
    if mode is not None:
        out["rules_mode"] = mode
    if mode != "zero" and _valid_account_rules_text(raw_text):
        out["rules_text"] = raw_text
    return out


def normalize_capabilities_set(capabilities):
    if not capabilities or not isinstance(capabilities, (list, tuple, set, frozenset)):
        return frozenset()
    return frozenset(c.strip() for c in capabilities if isinstance(c, str) and c.strip())


def read_payload_manifest_capabilities(payload_dir):
    if payload_dir is None:
        return frozenset()
    manifest_path = Path(payload_dir) / "manifest.json"
    try:
        raw = read_root_file(manifest_path, 65536)
        doc = json.loads(raw)
    except (OSError, RuntimeError, ValueError, TypeError):
        return frozenset()
    caps = doc.get("capabilities") if isinstance(doc, dict) else None
    return normalize_capabilities_set(caps)


def _host_payload_capabilities(host):
    if host is None:
        return frozenset()
    getter = getattr(host, "payload_capabilities", None)
    if callable(getter):
        try:
            return normalize_capabilities_set(getter())
        except (OSError, RuntimeError, ValueError, TypeError):
            return frozenset()
    direct_caps = getattr(host, "capabilities", None)
    if direct_caps is not None:
        return normalize_capabilities_set(direct_caps)
    payload_dir = getattr(host, "payload", None) or getattr(host, "payload_source", None)
    return read_payload_manifest_capabilities(payload_dir)


def _worker_effective_capabilities(worker, host=None):
    if worker is not None:
        last_health = getattr(worker, "_last_health", None)
        if isinstance(last_health, dict) and isinstance(last_health.get("capabilities"), list):
            return normalize_capabilities_set(last_health["capabilities"])
        direct_caps = getattr(worker, "capabilities", None)
        if direct_caps is not None:
            return normalize_capabilities_set(direct_caps)
    return _host_payload_capabilities(
        host if host is not None else getattr(worker, "host", None)
    )


def strip_unsupported_account_binding(
    binding, *, capabilities=None, allow_upsert_flags=False
):
    if not isinstance(binding, dict):
        return binding
    caps = normalize_capabilities_set(capabilities)
    allowed = set(ACCOUNT_BINDING_BASE_FIELDS)
    if allow_upsert_flags:
        allowed.add("auto_calibrate")
    for cap_name, fields in ACCOUNT_BINDING_CAPABILITY_FIELDS.items():
        if cap_name in caps:
            allowed.update(fields)
    for key in list(binding.keys()):
        if key not in allowed:
            binding.pop(key, None)
    if "rules_mode" in binding:
        raw_mode = binding.get("rules_mode")
        if not isinstance(raw_mode, str) or raw_mode.strip().lower() not in ACCOUNT_RULES_MODES:
            binding.pop("rules_mode", None)
        else:
            binding["rules_mode"] = raw_mode.strip().lower()
    if binding.get("rules_mode") == "zero" or (
        "rules_text" in binding and not _valid_account_rules_text(binding.get("rules_text"))
    ):
        binding.pop("rules_text", None)
    if "acp_agent_name" in binding:
        raw_agent = binding.get("acp_agent_name")
        if not _valid_acp_agent_name(raw_agent):
            binding.pop("acp_agent_name", None)
        else:
            binding["acp_agent_name"] = raw_agent.strip()
    if "acp_agent_prompt" in binding and not _valid_acp_agent_prompt(
        binding.get("acp_agent_prompt")
    ):
        binding.pop("acp_agent_prompt", None)
    if "acp_agent_tools" in binding:
        raw_tools = binding.get("acp_agent_tools")
        if not isinstance(raw_tools, list):
            binding.pop("acp_agent_tools", None)
        else:
            clean_tools = [
                t.strip()
                for t in raw_tools
                if isinstance(t, str) and t.strip() in _ACP_AGENT_ALLOWED_TOOLS
            ]
            binding["acp_agent_tools"] = clean_tools
    return binding


def strip_unsupported_policy_patch(patch, version=None, *, capabilities=None):
    if not isinstance(patch, dict):
        return patch
    if kernel_policy_rejected_by_payload(version):
        for field in KERNEL_POLICY_FIELDS:
            patch.pop(field, None)
    caps = normalize_capabilities_set(capabilities)
    allowed = set(KERNEL_BASE_POLICY_PATCH_FIELDS)
    for cap_name, fields in KERNEL_CAPABILITY_POLICY_PATCH_FIELDS.items():
        if cap_name in caps:
            allowed.update(fields)
    for key in list(patch.keys()):
        if key not in allowed:
            patch.pop(key, None)
    return patch


def runtime_policy_to_kernel_patch(policy, *, capabilities=None, version=None):
    pol = normalize_runtime_policy(policy)
    caps = normalize_capabilities_set(capabilities)
    patch = {
        "strategy": pol["strategy"],
        "max_accounts": pol["accounts_per_daemon"],
        "sticky_enabled": pol["sticky_enabled"],
        "sticky_ttl_secs": pol["sticky_ttl_secs"],
        "require_shm": pol["require_shm"],
        "circuit_failure_threshold": pol["circuit_failure_threshold"],
        "circuit_open_ms": pol["circuit_open_ms"],
    }
    if "acp_process_per_session_v1" in caps:
        patch["max_live_acp_sessions_per_account"] = pol.get(
            "max_live_acp_sessions_per_account", pol["max_sessions_per_account"]
        )
        patch["session_idle_ttl_secs"] = pol["session_idle_ttl_secs"]
    for key, required in CAPABILITY_POLICY_KEYS.items():
        if required in caps:
            patch[key] = pol[key]
    return strip_unsupported_policy_patch(patch, version=version, capabilities=caps)


# The kernel understands these scheduling / SHM keys only from 0.4.5 on. #1704 began
# emitting them while deploy/payload.json still pinned 0.4.4, so every release from
# v1.4.193 shipped a host that hands its own pinned payload a config that payload
# rejects: the worker exits before the handshake and the request fails as a bridge
# timeout (#1729).
#
# The boundary is the payload version, not a capability list. The pinned 0.4.4
# manifest already declares shm_ring_v2, shm_dispatch_v1, gateway_policy_v1 and
# live_control_v1, so capabilities do not describe which config keys it parses.
# Unlike the constant that drifted in #1677, this is not a second copy of the pin:
# it is the version a feature needs, so moving the pin forward lifts the gate on
# its own.
#
# Act only on a version we positively read as older than the minimum. An absent or
# unparseable version keeps today's behaviour instead of degrading: payload_failure()
# nulls payload_version, and treating that as "too old" would silently drop sharding
# and the SHM sizes on a healthy 0.4.5 host, trading the reported break for a quieter
# one.
KERNEL_POLICY_MIN_PAYLOAD = (0, 4, 5, 1)

KERNEL_POLICY_FIELDS = (
    "shm_request_bytes",
    "shm_response_bytes",
    "strategy",
    "max_accounts",
    "sticky_enabled",
    "sticky_ttl_secs",
    "require_shm",
    "circuit_failure_threshold",
    "circuit_open_ms",
)

_PAYLOAD_VERSION_RE = re.compile(r"\A(\d+)\.(\d+)\.(\d+)(-[0-9A-Za-z.-]+)?\Z")


def _parse_payload_version(version):
    """Order a payload version, with a prerelease sorting below its own release."""
    if not isinstance(version, str):
        return None
    match = _PAYLOAD_VERSION_RE.fullmatch(version.strip())
    if not match:
        return None
    return (
        int(match[1]),
        int(match[2]),
        int(match[3]),
        0 if match[4] else 1,
    )


def kernel_policy_rejected_by_payload(version):
    """True only for a version read as predating KERNEL_POLICY_MIN_PAYLOAD."""
    parsed = _parse_payload_version(version)
    return parsed is not None and parsed < KERNEL_POLICY_MIN_PAYLOAD


def strip_unsupported_kernel_policy(kernel_cfg, version, *, capabilities=None):
    """Drop config & account keys unsupported by the target payload version or capabilities."""
    if not isinstance(kernel_cfg, dict):
        return kernel_cfg
    if kernel_policy_rejected_by_payload(version):
        for field in KERNEL_POLICY_FIELDS:
            kernel_cfg.pop(field, None)
    caps = normalize_capabilities_set(capabilities)
    allowed_top = set(KERNEL_BASE_CONFIG_FIELDS)
    for cap_name, fields in KERNEL_CAPABILITY_CONFIG_FIELDS.items():
        if cap_name in caps:
            allowed_top.update(fields)
    for key in list(kernel_cfg.keys()):
        if key not in allowed_top:
            kernel_cfg.pop(key, None)
    if "unlimited_turn_timeout_v1" not in caps:
        # Backward compatibility for craggemini <= 0.6.20 whose validator requires 100..=600000 ms.
        raw_t = kernel_cfg.get("timeout_ms")
        if isinstance(raw_t, int) and not isinstance(raw_t, bool):
            kernel_cfg["timeout_ms"] = 600000 if raw_t == 0 else max(100, min(600000, raw_t))
        for tk in ("first_byte_timeout_ms", "idle_timeout_ms", "queue_timeout_ms", "mcp_tool_timeout_ms"):
            val = kernel_cfg.get(tk)
            if isinstance(val, int) and not isinstance(val, bool):
                kernel_cfg[tk] = max(100, min(600000, val))
    accounts = kernel_cfg.get("accounts")
    if isinstance(accounts, list):
        for account in accounts:
            if isinstance(account, dict):
                strip_unsupported_account_binding(
                    account, capabilities=caps, allow_upsert_flags=False
                )
    return kernel_cfg
BLOCKING_ACCOUNT_ELIGIBILITIES = frozenset(
    {
        "verification_required",
        "ineligible",
    }
)


ADVISORY_SESSION_DIAGNOSTICS = frozenset({"gemini_client_unsupported"})


def session_diagnostic(session, *, final=False, include_advisory=False):
    diag = getattr(session, "native_diagnostic", None)
    if diag is None:
        return None
    if not include_advisory:
        try:
            code = diag.poll(final=final, include_advisory=False)
        except TypeError:
            code = diag.poll(final=final)
        return None if code in ADVISORY_SESSION_DIAGNOSTICS else code
    return diag.poll(final=final)
MAX_INFER_BODY = 64 * 1024 * 1024
NATIVE_RUNTIME_ROOT = Path("/run/vm2api-gemini-native")
FULL_CAPABILITIES = (
    "streaming",
    "multi_turn",
    "system_instruction",
    "tools",
    "generation_config",
    "thinking",
    "multimodal",
    "full_gemini_api",
)
NATIVE_CAPABILITIES = (
    "streaming",
    "native_tui",
    "multi_turn",
    "system_instruction",
    "tools",
    "generation_config",
    "thinking",
    "multimodal",
)
_SAFE_ERROR_REASON_RE = re.compile(r"[A-Z][A-Z0-9_]{1,63}\Z")
_SAFE_ERROR_SECRET_RE = re.compile(
    r"Bearer\s+\S+|(?:ya29\.|1//|4/0|AIza|eyJ[\w-]+\.)[^\s\"'<>]*|postgres(?:ql)?://[^\s\"'<>]+"
    r"|[a-z][a-z0-9+.-]*://[^\s/\"'<>]*@[^\s\"'<>]*"
    r'''|(?:code|access[_-]?token|refresh[_-]?token|id[_-]?token|client_secret|password|cookie)[\\"']*\s*[:=]\s*.*''',
    re.IGNORECASE,
)
_SAFE_URL_SECRET_RE = re.compile(
    r"Bearer\s+\S+|(?:ya29\.|1//|4/0|AIza|eyJ[\w-]+\.)[^\s\"'<>]*|postgres(?:ql)?://[^\s\"'<>]+"
    r"|[a-z][a-z0-9+.-]*://[^\s/\"'<>]*@[^\s\"'<>]*",
    re.IGNORECASE,
)
_SAFE_ACTION_ORIGIN_RE = re.compile(
    r"https://(?:accounts\.google\.com|support\.google\.com|forms\.gle)\Z"
)
_SAFE_ACTION_PATH_RE = re.compile(r"/[A-Za-z0-9._~/-]+\Z")
_SAFE_CONTINUE_PATH_RE = re.compile(r"/[A-Za-z0-9._~/-]*\Z")
_SAFE_QUERY_KEY_RAW_RE = re.compile(r"[A-Za-z0-9._~+%-]+\Z")
_SAFE_QUERY_VAL_RAW_RE = re.compile(r"[A-Za-z0-9._~:/?@!$'()*+,;=%-]+\Z")
_SAFE_QUERY_KEY_DECODED_RE = re.compile(r"[A-Za-z][A-Za-z0-9_.-]{0,63}\Z")
_SAFE_FORMS_PATH_RE = re.compile(r"/[A-Za-z0-9_-]{6,64}\Z")
_UNICODE_ESCAPE_RE = re.compile(r"\\u[0-9a-fA-F]{4}")
_FORBIDDEN_ACTION_QUERY_KEYS = frozenset({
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
})


def _percent_decode_once_strict(text):
    out = bytearray()
    i = 0
    raw = text.encode("utf-8")
    n = len(raw)
    while i < n:
        b = raw[i]
        if b == 0x25:  # '%'
            if i + 2 >= n:
                return None
            hex_bytes = raw[i + 1 : i + 3]
            try:
                val = int(hex_bytes, 16)
            except ValueError:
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
        if not raw_key:
            return False
        if not _SAFE_QUERY_KEY_RAW_RE.fullmatch(raw_key):
            return False
        if not _SAFE_QUERY_VAL_RAW_RE.fullmatch(raw_val):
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
            if target is None:
                return False
            if (
                not target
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
            if sub_path:
                if (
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


def _safe_error_action_url(value):
    if not isinstance(value, str):
        return None
    candidate = value.strip()
    if (
        not candidate
        or len(candidate) > 2048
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
    ):
        return None
    origin = f"{parts.scheme}://{parts.netloc.lower()}"
    if not _SAFE_ACTION_ORIGIN_RE.fullmatch(origin):
        return None
    if (
        not parts.path
        or parts.path.lower().startswith("/o/oauth2/")
        or not _SAFE_ACTION_PATH_RE.fullmatch(parts.path)
        or "//" in parts.path
        or "\\" in parts.path
        or ".." in parts.path.split("/")
    ):
        return None
    if origin == "https://forms.gle" and (not _SAFE_FORMS_PATH_RE.fullmatch(parts.path) or parts.query):
        return None
    if _has_url_secret_or_bad_encoding(candidate):
        return None
    if not _validate_google_action_query(parts.query, 0):
        return None
    return candidate


def _action_url_fields(value):
    safe = _safe_error_action_url(value)
    if not safe:
        return {}
    if safe.startswith("https://accounts.google.com/"):
        return {"validation_url": safe}
    if safe.startswith("https://support.google.com/") or safe.startswith("https://forms.gle/"):
        return {"appeal_url": safe}
    return {}


def _normalize_error_reason(value):
    if not isinstance(value, str):
        return None
    token = value.strip().upper()
    return token if _SAFE_ERROR_REASON_RE.fullmatch(token) else None


def _sanitize_host_error_detail(value, limit=300):
    if not isinstance(value, str):
        return None
    if re.search(r"%[0-9a-fA-F]{2}|\\u[0-9a-fA-F]{4}", value):
        return "[redacted]"
    cleaned = _SAFE_ERROR_SECRET_RE.sub("[redacted]", value.replace(r"\/", "/"))
    cleaned = re.sub(r"[\x00-\x1f\x7f]+", " ", cleaned)
    cleaned = re.sub(r"\s+", " ", cleaned).strip()
    return cleaned[:limit] if cleaned else None


# Fixed categories only: process output and exception details are not inventory data.
INFERENCE_ERROR_CODES = frozenset(
    {
        "gemini_account_ineligible",
        "gemini_account_suspended",
        "gemini_account_verification_required",
        "gemini_api_key_invalid",
        "gemini_auth_failed",
        "gemini_client_unsupported",
        "gemini_content_rejected",
        "gemini_inference_bad_input",
        "gemini_inference_cancelled",
        "gemini_inference_failed",
        "gemini_inference_invalid_output",
        "gemini_inference_output_limit",
        "gemini_inference_start_failed",
        "gemini_inference_timeout",
        "gemini_inference_tool_blocked",
        "gemini_location_unsupported",
        "gemini_model_unavailable",
        "gemini_models_empty",
        "gemini_native_bridge_timeout",
        "gemini_native_config_invalid",
        "gemini_native_tty_unavailable",
        "gemini_native_worker_unavailable",
        "gemini_oauth_required",
        "gemini_proxy_error",
        "gemini_quota_exhausted",
        "gemini_upstream_unavailable",
        *LICENSE_ERROR_CODES,
    }
)

# Post-login onboarding (see Host.onboarding_request).
ONBOARDING_STEPS = ("token_exchange", "init", "probe_models", "smoke_chat")
ONBOARDING_RUNNABLE_STEPS = frozenset(ONBOARDING_STEPS[1:])
ONBOARDING_STATUSES = frozenset({"pending", "running", "completed", "failed"})
ONBOARDING_SMOKE_PROMPT = "Reply with OK"
ONBOARDING_SMOKE_TIMEOUT = 75.0
ONBOARDING_ERROR_CODES = frozenset(
    {
        *INFERENCE_ERROR_CODES,
        "gemini_account_read_failed",
        "gemini_authorization_unavailable",
        "gemini_egress_setup_failed",
        "gemini_environment_conflict",
        "gemini_onboarding_interrupted",
        "gemini_onboarding_project_missing",
        "gemini_onboarding_seat_unavailable",
        "gemini_proxy_calibration_mismatch",
        "gemini_proxy_unavailable",
        "gemini_sandbox_apparmor_restricted",
        "gemini_sandbox_unavailable",
        "gemini_operation_busy",
        "gemini_host_unavailable",
    }
)
# Non-secret summaries kept per step.
ONBOARDING_SUMMARY_KEYS = {
    "init": ("email", "plan", "plan_id", "project_id", "seat_bound", "seat_reused", "checks"),
    "probe_models": ("models_count", "models_sample"),
    "smoke_chat": ("model", "reply_preview", "usage", "latency_ms", "upstream_status", "upstream_status_source"),
}
# Non-text models a smoke turn must not pick.
_ONBOARDING_NON_TEXT_RE = re.compile(r"(?:image|imagen|tts|embedding|embed|banana|veo|audio|live)")
# Preference for a light, stable Gemini text model (first match wins).
_ONBOARDING_MODEL_PREFERENCE = (
    re.compile(r"gemini-[0-9.]+-flash(?:-preview)?\Z"),
    re.compile(r"gemini-[0-9.]+-flash-lite(?:-preview)?\Z"),
    re.compile(r"gemini-.*flash"),
    re.compile(r"gemini-"),
)


def onboarding_gated(env):
    """An environment whose onboarding has not passed (no object = legacy = not gated)."""
    ob = env.get("onboarding") if isinstance(env, dict) else None
    return isinstance(ob, dict) and ob.get("status") != "completed"


def pick_onboarding_chat_model(models, requested=None):
    """The default text model of a smoke turn: a requested one if it is a listed text model,
    else the first listed model matching the preference order (stable for a given list)."""
    candidates = [
        m
        for m in models
        if isinstance(m, str) and MODEL.fullmatch(m) and not _ONBOARDING_NON_TEXT_RE.search(m)
    ]
    if isinstance(requested, str) and requested in candidates:
        return requested
    for pattern in _ONBOARDING_MODEL_PREFERENCE:
        matched = sorted(m for m in candidates if pattern.search(m))
        if matched:
            return matched[0]
    return sorted(candidates)[0] if candidates else None


def _init_checks(value):
    if not isinstance(value, list):
        return []
    checks = []
    for raw in value[:32]:
        if not isinstance(raw, dict) or raw.get("step") not in (
            "loadCodeAssist", "onboardUser", "poll", "reloadCodeAssist"
        ):
            continue
        check = {"step": raw["step"]}
        for key in ("http_status", "rpc_code"):
            if type(raw.get(key)) is int:
                check[key] = raw[key]
        for key in ("has_project", "has_tier"):
            if isinstance(raw.get(key), bool):
                check[key] = raw[key]
        ts = raw.get("checked_at")
        if isinstance(ts, str) and re.fullmatch(r"[0-9T:.+Z-]{1,40}", ts):
            check["checked_at"] = ts
        reasons = raw.get("reasons")
        if isinstance(reasons, list):
            check["reasons"] = [r for v in reasons[:16] if (r := _normalize_error_reason(v))]
        checks.append(check)
    return checks


def _onboarding_summary_value(key, value):
    if key == "upstream_status":
        return value if type(value) is int and 400 <= value <= 599 else None
    if key == "upstream_status_source":
        sources = ("upstream_status", "error_code", "status", "grpc_status", "error_type", "message", "worker_http")
        return value if value in sources else None
    if key in ("models_count", "latency_ms"):
        return value if type(value) is int and value >= 0 else None
    if key == "checks":
        return _init_checks(value)
    if key in ("seat_bound", "seat_reused"):
        return value if isinstance(value, bool) else None
    if key == "models_sample":
        if not isinstance(value, list):
            return []
        return [m for m in value if isinstance(m, str) and MODEL.fullmatch(m) and not _SAFE_ERROR_SECRET_RE.search(m)][:8]
    if key == "usage":
        if not isinstance(value, dict):
            return None
        return {
            k: v
            for k, v in value.items()
            if k in ("input_tokens", "output_tokens", "cache_read_tokens", "total_tokens")
            and type(v) is int
            and v >= 0
        }
    if key == "reply_preview":
        return _sanitize_host_error_detail(value, limit=200) if isinstance(value, str) else None
    if key in ("email", "principal_email"):
        return value if isinstance(value, str) and len(value) <= 254 and re.fullmatch(r"[\w.+-]+@[\w.-]+", value) and not _SAFE_ERROR_SECRET_RE.search(value) else None
    if key == "project_id":
        value = project_id_of(value)
        return value if isinstance(value, str) and re.fullmatch(r"[A-Za-z0-9._:-]{1,128}", value) and not _SAFE_ERROR_SECRET_RE.search(value) else None
    return _sanitize_host_error_detail(value, limit=120) if isinstance(value, str) else None


# Eligibility / account outcomes that fail the init step (and keep the credential).
_ONBOARDING_ELIGIBILITY_CODES = {
    "verification_required": "gemini_account_verification_required",
    "location_unsupported": "gemini_location_unsupported",
    "ineligible": "gemini_account_ineligible",
    "client_unsupported": "gemini_client_unsupported",
}


def _onboarding_account_failure(account):
    """The init-step failure of an account read (None = usable)."""
    state = account.get("state")
    eligibility = account.get("eligibility")
    reason = _normalize_error_reason(account.get("upstream_reason"))
    url = account.get("validation_url") or account.get("appeal_url")
    if state == "reauth_required":
        return {
            "ok": False,
            "error_code": "gemini_oauth_required",
            "error_message": account.get("error_message"),
            "upstream_reason": reason,
        }
    if eligibility in _ONBOARDING_ELIGIBILITY_CODES:
        code = _ONBOARDING_ELIGIBILITY_CODES[eligibility]
        if eligibility == "ineligible" and reason in ("ACCOUNT_SUSPENDED",):
            code = "gemini_account_suspended"
        if not reason:
            if eligibility == "verification_required":
                reason = "VALIDATION_REQUIRED"
            elif eligibility == "location_unsupported":
                reason = "UNSUPPORTED_REGION"
            elif eligibility == "ineligible" and account.get("tos_accepted") is False:
                reason = "TOS_VIOLATION"
        return {
            "ok": False,
            "error_code": code,
            "error_message": account.get("error_message"),
            "upstream_reason": reason,
            "validation_url": url,
            "appeal_url": account.get("appeal_url"),
        }
    if state not in ("ok", "partial") or (
        state == "partial" and not account.get("project_id") and account.get("error_code")
    ):
        code = account.get("error_code")
        return {
            "ok": False,
            "error_code": code
            if isinstance(code, str) and code in ONBOARDING_ERROR_CODES
            else "gemini_account_read_failed",
            "error_message": account.get("error_message"),
            "upstream_reason": reason,
        }
    return None


_TRUSTED_MODULES = {}
_TRUSTED_MODULES_LOCK = threading.Lock()


def _load_trusted_module(name, path):
    check_root_owned(path)
    info = path.lstat()
    identity = (
        info.st_dev,
        info.st_ino,
        info.st_size,
        info.st_ctime_ns,
        info.st_mtime_ns,
    )
    with _TRUSTED_MODULES_LOCK:
        cached = _TRUSTED_MODULES.get(name)
        if cached is not None and cached[0] == identity:
            return cached[1]
        spec = importlib.util.spec_from_file_location(name, path)
        module = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(module)
        _TRUSTED_MODULES[name] = (identity, module)
        return module


def invocation_module():
    return _load_trusted_module("gemini_host_inference", INFERENCE_MODULE)


SANDBOX_PROBE_OK_TTL = 300.0
SANDBOX_PROBE_FAIL_TTL = 15.0
SANDBOX_PROBE_TIMEOUT = 3.0
SANDBOX_PROBE_STDERR_LIMIT = 4096
SANDBOX_APPARMOR_PROFILE = "vm2api-gemini"
SANDBOX_APPARMOR_STDERR = re.compile(
    rb"(?:uid_map|permission denied|operation not permitted)", re.I
)
SANDBOX_ERROR_CODES = frozenset(
    {
        "gemini_sandbox_apparmor_restricted",
        "gemini_sandbox_unavailable",
    }
)
HOST_RESOURCE_ERROR_CODES = frozenset({"gemini_host_resource_exhausted"})

_LICENSE_HOST_RESOURCE_ERRNOS = frozenset({errno.EMFILE, errno.ENFILE})


def classify_craggemini_license_host_error(exc):
    if isinstance(exc, OSError) and exc.errno in _LICENSE_HOST_RESOURCE_ERRNOS:
        return 503, "gemini_host_resource_exhausted"
    if isinstance(exc, subprocess.SubprocessError):
        for err in (exc.__cause__, exc.__context__):
            if isinstance(err, OSError) and err.errno in _LICENSE_HOST_RESOURCE_ERRNOS:
                return 503, "gemini_host_resource_exhausted"
    return None
SAFE_AUTH_REASON = re.compile(
    r"\A(?:timeout|os_error|failed|exited|exit_code=-?[0-9]{1,5}|signal=[0-9]{1,3})\Z"
)

AUTH_FAILURE_STAGES = frozenset(
    {
        "network_prepare",
        "relay_start",
        "proxy_probe",
        "egress_start",
        "sandbox_denied",
        "cli_launch",
        "cli_early_exit",
        "challenge_wait",
    }
)


class Failure(Exception):
    def __init__(self, status, code=None, stage=None, reason=None, message=None):
        self.status = status
        self.code = code
        self.stage = stage if stage in AUTH_FAILURE_STAGES else None
        self.reason = (
            reason
            if isinstance(reason, str) and SAFE_AUTH_REASON.fullmatch(reason)
            else None
        )
        self.message = (
            re.sub(r"\s+", " ", message).strip()[:512]
            if isinstance(message, str) and message.strip()
            else None
        )


def _classify_failure_reason(error):
    if (
        isinstance(error, Failure)
        and isinstance(error.reason, str)
        and SAFE_AUTH_REASON.fullmatch(error.reason)
    ):
        return error.reason
    cause = getattr(error, "__cause__", None) or error
    if isinstance(cause, subprocess.TimeoutExpired):
        return "timeout"
    if isinstance(cause, subprocess.CalledProcessError) and isinstance(
        cause.returncode, int
    ):
        return f"exit_code={cause.returncode}"
    if isinstance(cause, OSError):
        return "os_error"
    return "failed"


def _read_bounded_text(path, limit=256):
    try:
        with open(path, "rb") as stream:
            return stream.read(limit).decode("utf-8", errors="replace").strip()
    except OSError:
        return None


def _apparmor_sandbox_evidence(stderr_bytes=b"", *, host_root=Path("/")):
    enabled = _read_bounded_text(
        host_root / "sys/module/apparmor/parameters/enabled"
    )
    if enabled not in {"Y", "1", "yes"}:
        return False
    restricted = _read_bounded_text(
        host_root / "proc/sys/kernel/apparmor_restrict_unprivileged_userns"
    )
    if restricted != "1":
        return False
    current = _read_bounded_text(host_root / "proc/self/attr/apparmor/current")
    if current is None:
        current = _read_bounded_text(host_root / "proc/self/attr/current")
    lacks_profile = False
    if current is not None:
        parts = current.split()
        profile_token = parts[0] if parts else ""
        lacks_profile = (
            profile_token == "unconfined"
            or profile_token != SANDBOX_APPARMOR_PROFILE
        )
    stderr_match = bool(
        stderr_bytes and SANDBOX_APPARMOR_STDERR.search(stderr_bytes)
    )
    return lacks_profile or stderr_match


def _bwrap_tool_available():
    if shutil.which("bwrap", path=SYSTEM_ENV["PATH"]):
        return True
    entry = Path(resolve_bwrap_argv0(host_root=active_host_root()))
    return entry.is_file() and os.access(entry, os.X_OK)


# Public TLS trust-store paths needed across Linux distributions (Debian/Ubuntu,
# Arch Linux, RHEL/Fedora/CentOS, openSUSE, Alpine). On Arch Linux, entries under
# /etc/ssl/certs are relative symlinks into /etc/ca-certificates/extracted/*;
# binding only /etc/ssl/certs leaves every CA bundle dangling inside bwrap.
# Never bind /etc/ssl or /etc/pki/tls wholesale so private-key directories stay excluded.
SANDBOX_CA_CERT_PATHS = (
    "/etc/ssl/certs",
    "/etc/ssl/cert.pem",
    "/etc/ssl/ca-bundle.pem",
    "/etc/ca-certificates",
    "/etc/pki/ca-trust",
    "/etc/pki/tls/certs",
    "/etc/pki/tls/cert.pem",
    "/var/lib/ca-certificates",
)


def _sandbox_ca_cert_mounts():
    mounts = []
    for path in SANDBOX_CA_CERT_PATHS:
        mounts.extend(("--ro-bind-try", path, path))
    return mounts


def _sandbox_probe_command(uid, *, true_bin=None):
    if true_bin is None:
        true_bin = "/usr/bin/true" if os.path.exists("/usr/bin/true") else "/bin/true"
    return [
        "setpriv",
        "--reuid",
        str(uid),
        "--regid",
        str(uid),
        "--clear-groups",
        "--no-new-privs",
        "--inh-caps=-all",
        "--ambient-caps=-all",
        "--bounding-set=-all",
        resolve_bwrap_argv0(host_root=active_host_root()),
        "--unshare-pid",
        "--unshare-ipc",
        "--unshare-uts",
        "--unshare-net",
        "--die-with-parent",
        "--clearenv",
        "--ro-bind",
        "/usr",
        "/usr",
        "--ro-bind-try",
        "/lib",
        "/lib",
        "--ro-bind-try",
        "/lib64",
        "/lib64",
        "--ro-bind-try",
        "/bin",
        "/bin",
        "--proc",
        "/proc",
        "--dev",
        "/dev",
        "--tmpfs",
        "/tmp",
        "--",
        true_bin,
    ]


def _run_bounded_probe(
    argv,
    *,
    timeout=SANDBOX_PROBE_TIMEOUT,
    stderr_limit=SANDBOX_PROBE_STDERR_LIMIT,
):
    proc = subprocess.Popen(
        argv,
        stdin=subprocess.DEVNULL,
        stdout=subprocess.DEVNULL,
        stderr=subprocess.PIPE,
        env=SYSTEM_ENV,
        start_new_session=True,
    )
    stderr_buf = bytearray()
    deadline = time.monotonic() + timeout
    timed_out = False
    try:
        stderr_fd = None
        if proc.stderr is not None:
            try:
                stderr_fd = proc.stderr.fileno()
            except (AttributeError, OSError, ValueError):
                stderr_fd = None
        if stderr_fd is not None:
            os.set_blocking(stderr_fd, False)
            while True:
                remaining = deadline - time.monotonic()
                if remaining <= 0:
                    timed_out = True
                    break
                ready, _, _ = select.select([stderr_fd], [], [], min(0.1, remaining))
                if ready:
                    try:
                        chunk = os.read(stderr_fd, 4096)
                    except BlockingIOError:
                        continue
                    if not chunk:
                        break
                    if len(stderr_buf) < stderr_limit:
                        stderr_buf.extend(chunk[: stderr_limit - len(stderr_buf)])
                elif proc.poll() is not None:
                    while True:
                        try:
                            chunk = os.read(stderr_fd, 4096)
                        except BlockingIOError:
                            break
                        if not chunk:
                            break
                        if len(stderr_buf) < stderr_limit:
                            stderr_buf.extend(chunk[: stderr_limit - len(stderr_buf)])
                    break
        if not timed_out:
            remaining = max(0.0, deadline - time.monotonic())
            try:
                rc = proc.wait(timeout=remaining)
            except subprocess.TimeoutExpired:
                timed_out = True
                rc = None
        else:
            rc = None
        if timed_out:
            try:
                os.killpg(proc.pid, signal.SIGKILL)
            except (ProcessLookupError, OSError):
                pass
            try:
                proc.wait(timeout=1.0)
            except subprocess.TimeoutExpired:
                pass
            return None, b""
        if stderr_fd is None and proc.stderr is not None:
            raw = proc.stderr.read(stderr_limit)
            if isinstance(raw, str):
                raw = raw.encode("utf-8", errors="replace")
            if raw:
                stderr_buf.extend(raw[:stderr_limit])
        return rc, bytes(stderr_buf)
    finally:
        if proc.stderr is not None:
            try:
                proc.stderr.close()
            except OSError:
                pass


def now():
    return datetime.now(timezone.utc).isoformat(timespec="seconds")


def capacity_tier(env):
    account = env.get("account") or {}
    plan_id = str(account.get("plan_id") or env.get("plan_id") or "").strip().lower().replace("_", "-")
    plan = str(account.get("plan") or env.get("plan") or "").lower()
    if plan_id in ("g1-ultra-tier", "ultra-200"):
        return "gemini_ultra_200"
    if plan_id in ("g1-ultra-lite-tier", "ultra-100"):
        return "gemini_ultra_100"
    if plan_id in ("g1-pro-tier", "pro"):
        return "gemini_pro"
    if "ultra" in plan:
        return "gemini_ultra_200" if "200" in plan or "20x" in plan else "gemini_ultra_100"
    if "pro" in re.split(r"[-_ ]", plan):
        return "gemini_pro"
    return "gemini_starter"


def env_capacity(env, policy, field):
    # Older host records materialized concurrency without recording its origin.
    # Keep these values until the operator explicitly opts back into inheritance.
    marker = "concurrency_override" if field == "max_concurrency" else "max_sessions_override"
    value = env.get(field)
    if env.get(marker, value is not None) and type(value) is int and value > 0:
        return value
    return policy.get("capacity_defaults", CAPACITY_DEFAULTS)[capacity_tier(env)][field]


def env_concurrency(env, policy=None):
    return env_capacity(env, policy or {}, "max_concurrency")


def env_hostname(env):
    identifier = env.get("id") if isinstance(env, dict) else None
    if not isinstance(identifier, str) or not identifier:
        return "ws-default"
    digest = hashlib.sha256(f"vm2api-gemini-host:{identifier}".encode("utf-8")).hexdigest()
    return f"ws-{digest[:8]}"


def verify_proxy_sha256(body, proxy_url):
    if "proxy_sha256" not in body or body["proxy_sha256"] is None:
        return
    expected = body["proxy_sha256"]
    actual = hashlib.sha256(proxy_url.encode()).hexdigest()
    if (
        not isinstance(expected, str)
        or not SHA256.fullmatch(expected)
        or not hmac.compare_digest(expected, actual)
    ):
        raise Failure(409, "gemini_proxy_calibration_mismatch")


NATIVE_MODULE = ROOT / "scripts/gemini_host_native.py"


def native_module():
    return _load_trusted_module("gemini_host_native", NATIVE_MODULE)


def account_command(uid, method, profile=None):
    return [
        "setpriv",
        "--reuid",
        str(uid),
        "--regid",
        str(uid),
        "--clear-groups",
        "--no-new-privs",
        "--inh-caps=-all",
        "--ambient-caps=-all",
        "--bounding-set=-all",
        sys.executable,
        "-I",
        str(ROOT / "scripts/gemini_host_account.py"),
        method,
        *([str(profile)] if profile is not None else []),
    ]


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
_AGY_DEFAULT_OAUTH_CLIENT_IDS = {
    "consumer": "1071006060591-tmhssin2h21lcre235vtolojh4g403ep.apps.googleusercontent.com",
    "cloud": "884354919052-36trc1jjb3tguiac32ov6cod268c5blh.apps.googleusercontent.com",
    "enterprise": "1098991175725-mdu1oe5cbbe1ckggsebobh94toiap657.apps.googleusercontent.com",
}
_AGY_OAUTH_SECRET_RE = re.compile(rb"GOCSPX-[A-Za-z0-9_-]{28}\Z")
_AGY_LEA_RE = re.compile(
    rb"[\x48\x4c]\x8d[\x05\x0d\x15\x1d\x25\x2d\x35\x3d](.{4})", re.DOTALL
)
_AGY_OAUTH_CACHE = {}
_AGY_OAUTH_CACHE_LOCK = threading.Lock()


def _extract_agy_oauth_clients(agy_path):
    """Extract default OAuth client ID/secret pairs from the installed verified agy ELF64 binary.

    Go concatenates .rodata string literals without NUL terminators, so on x86_64 secrets are
    paired via RIP-relative LEA references in .text; non-x86_64 ELF64 binaries fall back to
    strictly bounded .rodata adjacency.
    """
    if agy_path is None:
        return {}
    path = Path(agy_path)
    try:
        fd = os.open(path, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK)
    except OSError:
        return {}
    try:
        info = os.fstat(fd)
        if not stat.S_ISREG(info.st_mode) or not 64 <= info.st_size <= 512 * 1024 * 1024:
            return {}
        cache_key = (str(path), info.st_dev, info.st_ino, info.st_mtime_ns, info.st_size)
        with _AGY_OAUTH_CACHE_LOCK:
            cached = _AGY_OAUTH_CACHE.get(cache_key)
            if cached is not None:
                return dict(cached)
        with os.fdopen(fd, "rb") as stream:
            fd = None
            hdr = stream.read(64)
            if len(hdr) < 64 or hdr[:4] != b"\x7fELF" or hdr[4] != 2 or hdr[5] != 1:
                result = {}
            else:
                e_machine = struct.unpack_from("<H", hdr, 18)[0]
                e_shoff = struct.unpack_from("<Q", hdr, 40)[0]
                e_shentsize, e_shnum, e_shstrndx = struct.unpack_from("<HHH", hdr, 58)
                result = {}
                if (
                    e_shoff > 0
                    and e_shentsize >= 64
                    and 0 < e_shnum <= 4096
                    and e_shstrndx < e_shnum
                    and e_shoff + e_shentsize * e_shnum <= info.st_size
                ):
                    stream.seek(e_shoff)
                    sh_table = stream.read(e_shentsize * e_shnum)
                    sections = []
                    for idx in range(e_shnum):
                        off = idx * e_shentsize
                        sh_name = struct.unpack_from("<I", sh_table, off)[0]
                        sh_addr, sh_offset, sh_size = struct.unpack_from("<QQQ", sh_table, off + 16)
                        sections.append((sh_name, sh_addr, sh_offset, sh_size))
                    _, _, str_off, str_size = sections[e_shstrndx]
                    if str_off + str_size <= info.st_size and str_size <= 16 * 1024 * 1024:
                        stream.seek(str_off)
                        shstr = stream.read(str_size)
                        named = {}
                        for sh_name, sh_addr, sh_offset, sh_size in sections:
                            if sh_name < len(shstr):
                                end = shstr.find(b"\x00", sh_name)
                                name = shstr[sh_name : end if end >= 0 else len(shstr)]
                                if name in (b".text", b".rodata"):
                                    named[name] = (sh_addr, sh_offset, sh_size)
                        if b".rodata" in named:
                            ro_addr, ro_off, ro_size = named[b".rodata"]
                            if ro_off + ro_size <= info.st_size:
                                stream.seek(ro_off)
                                rodata = stream.read(ro_size)
                                id_vas = {}
                                id_ro_positions = {}
                                for kind, cid in _AGY_DEFAULT_OAUTH_CLIENT_IDS.items():
                                    needle = cid.encode("ascii")
                                    pos = rodata.find(needle)
                                    while pos >= 0:
                                        id_vas[ro_addr + pos] = kind
                                        id_ro_positions.setdefault(kind, []).append(
                                            (pos, len(needle))
                                        )
                                        pos = rodata.find(needle, pos + 1)
                                sec_vas = {}
                                sec_ro_positions = []
                                pos = rodata.find(b"GOCSPX-")
                                while pos >= 0:
                                    cand = rodata[pos : pos + 35]
                                    if _AGY_OAUTH_SECRET_RE.fullmatch(cand):
                                        sec_str = cand.decode("ascii")
                                        sec_vas[ro_addr + pos] = sec_str
                                        sec_ro_positions.append((pos, sec_str))
                                    pos = rodata.find(b"GOCSPX-", pos + 1)
                                if (
                                    e_machine == 62
                                    and b".text" in named
                                    and id_vas
                                    and sec_vas
                                ):
                                    text_addr, text_off, text_size = named[b".text"]
                                    if text_off + text_size <= info.st_size:
                                        stream.seek(text_off)
                                        text_data = stream.read(text_size)
                                        id_refs = {}
                                        sec_refs = []
                                        for match in _AGY_LEA_RE.finditer(text_data):
                                            disp = struct.unpack_from("<i", match.group(1))[0]
                                            target_va = text_addr + match.start() + 7 + disp
                                            kind = id_vas.get(target_va)
                                            if kind is not None:
                                                id_refs.setdefault(kind, []).append(match.start())
                                            else:
                                                sec_val = sec_vas.get(target_va)
                                                if sec_val is not None:
                                                    sec_refs.append((match.start(), sec_val))
                                        for kind, positions in id_refs.items():
                                            best = None
                                            for cp in positions:
                                                for sp, sec_val in sec_refs:
                                                    dist = abs(sp - cp)
                                                    if dist <= 256 and (best is None or dist < best[0]):
                                                        best = (dist, sec_val)
                                            if best is not None:
                                                result[kind] = (
                                                    _AGY_DEFAULT_OAUTH_CLIENT_IDS[kind],
                                                    best[1],
                                                )
                                elif (
                                    (e_machine != 62 or b".text" not in named)
                                    and id_ro_positions
                                    and sec_ro_positions
                                ):
                                    for kind, entries in id_ro_positions.items():
                                        best = None
                                        for id_pos, id_len in entries:
                                            id_end = id_pos + id_len
                                            for sec_pos, sec_val in sec_ro_positions:
                                                gap = sec_pos - id_end
                                                if 0 <= gap <= 64 and (
                                                    best is None or gap < best[0]
                                                ):
                                                    best = (gap, sec_val)
                                        if best is not None:
                                            result[kind] = (
                                                _AGY_DEFAULT_OAUTH_CLIENT_IDS[kind],
                                                best[1],
                                            )
        with _AGY_OAUTH_CACHE_LOCK:
            if len(_AGY_OAUTH_CACHE) >= 8:
                _AGY_OAUTH_CACHE.clear()
            _AGY_OAUTH_CACHE[cache_key] = dict(result)
        return result
    except OSError:
        return {}
    finally:
        if fd is not None:
            try:
                os.close(fd)
            except OSError:
                pass


def _resolve_host_oauth_clients(agy_path=None):
    env_cfg = {
        key: os.environ[key].strip()
        for key in OAUTH_CLIENT_ENV_KEYS
        if isinstance(os.environ.get(key), str) and os.environ[key].strip()
    }
    extracted = _extract_agy_oauth_clients(agy_path) if agy_path is not None else {}
    resolved = {}
    for kind, id_key, sec_key in (
        (
            "consumer",
            "KIN_GEMINI_OAUTH_CONSUMER_CLIENT_ID",
            "KIN_GEMINI_OAUTH_CONSUMER_CLIENT_SECRET",
        ),
        (
            "cloud",
            "KIN_GEMINI_OAUTH_CLOUD_CLIENT_ID",
            "KIN_GEMINI_OAUTH_CLOUD_CLIENT_SECRET",
        ),
        (
            "enterprise",
            "KIN_GEMINI_OAUTH_ENTERPRISE_CLIENT_ID",
            "KIN_GEMINI_OAUTH_ENTERPRISE_CLIENT_SECRET",
        ),
    ):
        env_id = env_cfg.get(id_key)
        env_sec = env_cfg.get(sec_key)
        if env_id:
            resolved[id_key] = env_id
            if env_sec:
                resolved[sec_key] = env_sec
        else:
            pair = extracted.get(kind)
            if pair:
                resolved[id_key] = pair[0]
                resolved[sec_key] = env_sec or pair[1]
    if env_cfg.get("KIN_GEMINI_OAUTH_GEMINICLI_CLIENT_ID"):
        resolved["KIN_GEMINI_OAUTH_GEMINICLI_CLIENT_ID"] = env_cfg[
            "KIN_GEMINI_OAUTH_GEMINICLI_CLIENT_ID"
        ]
        if env_cfg.get("KIN_GEMINI_OAUTH_GEMINICLI_CLIENT_SECRET"):
            resolved["KIN_GEMINI_OAUTH_GEMINICLI_CLIENT_SECRET"] = env_cfg[
                "KIN_GEMINI_OAUTH_GEMINICLI_CLIENT_SECRET"
            ]
    if env_cfg.get("KIN_GEMINI_OAUTH_WIF_CLIENT_ID"):
        resolved["KIN_GEMINI_OAUTH_WIF_CLIENT_ID"] = env_cfg[
            "KIN_GEMINI_OAUTH_WIF_CLIENT_ID"
        ]
    return resolved


OAUTH_ACCOUNT_READ_TIMEOUT = 35
TOKEN_REFRESH_SKEW_SECONDS = 60
TOKEN_REFRESH_BACKOFF_MIN = 60.0
TOKEN_REFRESH_BACKOFF_MAX = 600.0
TOKEN_REFRESH_429_BACKOFF_MIN = 120.0
TOKEN_REFRESH_429_BACKOFF_MAX = 900.0
PERIODIC_CHECK_TRANSIENT_ERROR_THRESHOLD = 2
REAUTH_CONFIRM_THRESHOLD = 2
REAUTH_CONFIRM_DELAY_SECS = 0.5
TRANSIENT_ACCOUNT_CHECK_ERROR_CODES = frozenset(
    {
        "gemini_inference_timeout",
        "gemini_proxy_error",
        "gemini_upstream_unavailable",
        "gemini_oauth_client_not_configured",
    }
)


def env_computer_platform(env_or_profile):
    if not isinstance(env_or_profile, dict):
        return None
    profile = (
        env_or_profile.get("computer_profile")
        if isinstance(env_or_profile.get("computer_profile"), dict)
        else env_or_profile
    )
    raw = profile.get("platform") if isinstance(profile, dict) else None
    if isinstance(raw, str):
        cleaned = raw.strip().lower()
        if cleaned in ("windows", "win", "win32", "linux", "darwin", "macos"):
            return "windows" if cleaned in ("windows", "win", "win32") else cleaned
    return None


_AGY_BUILD_CACHE = {}
_AGY_BUILD_CACHE_LOCK = threading.Lock()
_AGY_BUILD_CL_RE = re.compile(rb"google_src/files/(\d{6,12})/depot")


def agy_build(agy_path):
    """(version, cl) of an installed agy ELF: `agy --version` and the source changelist the
    binary embeds. Either is None when it cannot be read; cached per file identity."""
    if agy_path is None:
        return None, None
    agy_path = Path(agy_path)
    try:
        info = os.stat(agy_path, follow_symlinks=False)
    except OSError:
        return None, None
    stat_key = (
        str(agy_path),
        info.st_dev,
        info.st_ino,
        info.st_size,
        info.st_ctime_ns,
        info.st_mtime_ns,
    )
    with _AGY_BUILD_CACHE_LOCK:
        if stat_key in _AGY_BUILD_CACHE:
            return _AGY_BUILD_CACHE[stat_key]
    version = cl = None
    if os.access(agy_path, os.X_OK):
        try:
            with agy_path.open("rb") as fh:
                is_elf = fh.read(4) == b"\x7fELF"
            if is_elf:
                res = subprocess.run(
                    [str(agy_path), "--version"],
                    capture_output=True,
                    text=True,
                    timeout=5,
                    env={"PATH": "/usr/bin:/bin", "AGY_CLI_DISABLE_AUTO_UPDATE": "true"},
                )
                if res.returncode == 0:
                    raw = (res.stdout or "").strip().splitlines()
                    cand = raw[0].strip() if raw else ""
                    if re.fullmatch(r"\d+\.\d+\.\d+(?:-[a-zA-Z0-9._-]+)?", cand):
                        version = cand
        except (OSError, ValueError, subprocess.SubprocessError):
            # ValueError covers undecodable --version output: no version, the pair falls back.
            version = None
        try:
            with agy_path.open("rb") as fh:
                is_elf = fh.read(4) == b"\x7fELF"
                if is_elf:
                    with mmap.mmap(fh.fileno(), 0, access=mmap.ACCESS_READ) as data:
                        found = {m.group(1) for m in _AGY_BUILD_CL_RE.finditer(data)}
                    # Only a single, unambiguous changelist identifies the build.
                    if len(found) == 1:
                        cl = found.pop().decode("ascii")
        except (OSError, ValueError):
            cl = None
    with _AGY_BUILD_CACHE_LOCK:
        if len(_AGY_BUILD_CACHE) >= 8:
            _AGY_BUILD_CACHE.clear()
        _AGY_BUILD_CACHE[stat_key] = (version, cl)
    return version, cl


def _interrupted_init(output):
    # The final line may have been cut off. Recover only evidence, never a success state.
    for line in reversed((output or b"").splitlines()):
        try:
            snapshot = json.loads(line)
        except ValueError:
            continue
        if isinstance(snapshot, dict) and isinstance(snapshot.get("checks"), list):
            return {
                "email": _onboarding_summary_value("email", snapshot.get("email")),
                "checks": _init_checks(snapshot["checks"]),
            }
    return {}


def read_account(
    uid,
    proxy_url,
    method,
    api_key=None,
    profile=None,
    oauth_token=None,
    *,
    timeout=17,
    agy_path=None,
    skew_seconds=None,
    force=False,
    platform=None,
    model=None,
    project_id=None,
    stage=None,
):
    payload = {"proxy_url": proxy_url, "api_key": api_key, "oauth_token": oauth_token}
    if method == "oauth":
        # Profile logins check eligibility as the installed AGY does (its version and cl).
        version, cl = agy_build(agy_path)
        if version and cl:
            payload["agy_cli"] = {"version": version, "cl": cl}
        if stage == "init":
            # Only the onboarding init step activates a new login the way AGY does.
            payload["stage"] = stage
            payload["init_progress"] = True
    if isinstance(platform, str) and platform.strip():
        payload["platform"] = platform.strip().lower()
    if isinstance(model, str) and model.strip():
        payload["model"] = model.strip()
    if isinstance(project_id, str) and project_id.strip():
        payload["project_id"] = project_id.strip()
    if method in ("oauth_refresh_import", "oauth", "oauth-models", "oauth-token-refresh", "oauth-validation-url"):
        oauth_clients = _resolve_host_oauth_clients(agy_path=agy_path)
        if oauth_clients:
            payload["oauth_clients"] = oauth_clients
    if method == "oauth-token-refresh":
        if skew_seconds is not None:
            payload["skew_seconds"] = skew_seconds
        payload["force"] = bool(force)
    try:
        result = subprocess.run(
            account_command(uid, method, profile),
            input=json.dumps(payload).encode(),
            check=True,
            timeout=timeout,
            capture_output=True,
            env=SYSTEM_ENV,
        )
        output = result.stdout.rstrip().rpartition(b"\n")[2] if payload.get("init_progress") else result.stdout
        return json.loads(output)
    except subprocess.TimeoutExpired as exc:
        return {
            **(_interrupted_init(exc.stdout) if payload.get("init_progress") else {}),
            "state": "error",
            "checked_at": now(),
            "error_code": "gemini_inference_timeout",
            "error_message": f"账号状态检查超时 ({timeout}s)，代理或 Google 上游响应缓慢",
            "http_status": 504,
        }
    except (OSError, subprocess.SubprocessError, ValueError) as exc:
        return {
            **(_interrupted_init(getattr(exc, "stdout", None)) if payload.get("init_progress") else {}),
            "state": "error",
            "checked_at": now(),
            "error_code": "gemini_host_unavailable",
            "error_message": "账号状态检查子进程异常退出，请查看宿主服务日志",
        }


def private_json(target, contents):
    staging = target.with_name(f".{target.name}.{secrets.token_hex(8)}")
    try:
        with os.fdopen(
            os.open(staging, os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o600), "w"
        ) as output:
            json.dump(contents, output)
            output.flush()
            os.fsync(output.fileno())
        staging.replace(target)
        descriptor = os.open(target.parent, os.O_DIRECTORY | os.O_RDONLY)
        try:
            os.fsync(descriptor)
        finally:
            os.close(descriptor)
    finally:
        staging.unlink(missing_ok=True)


def check_root_owned(target):
    for entry in (target, *target.parents):
        info = entry.lstat()
        if info.st_uid != 0 or stat.S_ISLNK(info.st_mode) or info.st_mode & 0o022:
            raise RuntimeError(
                "Gemini service code, configuration and payload must be root-owned"
            )


def read_root_file(path, limit):
    check_root_owned(path)
    flags = os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK
    with os.fdopen(os.open(path, flags), "rb") as data:
        info = os.fstat(data.fileno())
        if (
            not stat.S_ISREG(info.st_mode)
            or info.st_uid != 0
            or info.st_mode & 0o022
            or not 0 < info.st_size <= limit
        ):
            raise ValueError("Invalid Gemini file")
        value = data.read(limit + 1)
        if not 0 < len(value) <= limit:
            raise ValueError("Invalid Gemini file size")
        return value


def read_release_verifier(path):
    value = json.loads(read_root_file(path, 1024))
    if (
        not isinstance(value, dict)
        or set(value) != {"manifest_sha256", "code_sha256"}
        or any(
            not isinstance(v, str) or not SHA256.fullmatch(v) for v in value.values()
        )
    ):
        raise ValueError("Invalid Gemini release verifier")
    return value


_DNS_LABEL_RE = re.compile(r"[a-z0-9](?:[a-z0-9-]{0,61}[a-z0-9])?\Z")
_ALLOWED_PROXY_SCHEMES = frozenset({"socks5h", "socks5", "http"})


def _is_disallowed_ipv4(address):
    return (
        address.is_loopback
        or address.is_unspecified
        or address.is_multicast
        or address.is_link_local
        or address == ipaddress.IPv4Address("255.255.255.255")
    )


def proxy_config(value):
    if not isinstance(value, str) or len(value) > 4096:
        raise Failure(400)
    try:
        url = urlsplit(value)
        scheme = (url.scheme or "").lower()
        host = url.hostname
        port = url.port
        if port is None and scheme == "http":
            port = 80
        if (
            scheme not in _ALLOWED_PROXY_SCHEMES
            or not host
            or len(host) > 253
            or not port
            or not 1 <= port <= 65535
            or url.path not in ("", "/")
            or url.fragment
            or url.query
        ):
            raise ValueError()
        try:
            ip_obj = ipaddress.ip_address(host)
        except ValueError:
            ip_obj = None
        if ip_obj is not None:
            if not isinstance(ip_obj, ipaddress.IPv4Address) or _is_disallowed_ipv4(
                ip_obj
            ):
                raise ValueError()
            resolved_host = str(ip_obj)
        else:
            lower = host.lower()
            if (
                lower == "localhost"
                or lower.endswith(".localhost")
                or lower.endswith(".localdomain")
                or lower.endswith(".")
                or ".." in lower
            ):
                raise ValueError()
            labels = lower.split(".")
            if labels[-1].isdigit() or not all(
                _DNS_LABEL_RE.fullmatch(label) for label in labels
            ):
                raise ValueError()
            resolved_host = lower
    except (ValueError, TypeError) as error:
        raise Failure(400) from error
    return resolved_host, str(port)


def _is_ipv4_literal(host):
    try:
        ipaddress.IPv4Address(host)
        return True
    except ValueError:
        return False


def _resolve_proxy_ipv4(host, port):
    if _is_ipv4_literal(host):
        return host
    try:
        infos = socket.getaddrinfo(
            host, int(port), family=socket.AF_INET, type=socket.SOCK_STREAM
        )
    except OSError as err:
        raise Failure(503, "gemini_proxy_error", stage="network_prepare") from err
    ips = [sockaddr[0] for *_, sockaddr in infos if sockaddr]
    if not ips:
        raise Failure(503, "gemini_proxy_error", stage="network_prepare")
    for ip_str in ips:
        try:
            addr = ipaddress.IPv4Address(ip_str)
        except ValueError as err:
            raise Failure(503, "gemini_proxy_error", stage="network_prepare") from err
        if _is_disallowed_ipv4(addr):
            raise Failure(503, "gemini_proxy_error", stage="network_prepare")
    return ips[0]


def _ensure_traversable_dir(path):
    """Self-heal env/profile directories created with 0700 under UMask=0077 to 0711."""
    if path is None:
        return
    try:
        info = path.lstat()
    except OSError:
        return
    if not stat.S_ISDIR(info.st_mode) or stat.S_ISLNK(info.st_mode):
        return
    if info.st_uid != os.geteuid():
        return
    if (info.st_mode & 0o7777) != 0o711:
        try:
            os.chmod(path, 0o711)
        except OSError:
            pass


def normalize_egress_options(raw):
    if not isinstance(raw, dict):
        return {}
    out = {}
    if raw.get("domain_forward") is True:
        out["domain_forward"] = True
    raw_empty = raw.get("dns_empty_types")
    if isinstance(raw_empty, list):
        cleaned = sorted({int(t) for t in raw_empty if type(t) is int and 1 <= t <= 65535})
        if cleaned:
            out["dns_empty_types"] = cleaned
    raw_dns = raw.get("dns_upstream")
    if isinstance(raw_dns, str):
        dns = raw_dns.strip()
        if dns and len(dns) <= 1024 and not any(ch in dns for ch in "\r\n\x00"):
            out["dns_upstream"] = dns
    return out


def egress_fingerprint(proxy_url, egress_options=None):
    opts = normalize_egress_options(egress_options)
    if not opts:
        return hashlib.sha256(proxy_url.encode()).digest()
    encoded = json.dumps(
        {"proxy_url": proxy_url, "egress_options": opts},
        sort_keys=True,
        separators=(",", ":"),
    ).encode("utf-8")
    return hashlib.sha256(encoded).digest()


def _session_egress_key(session):
    key = getattr(session, "egress_key", None)
    return key if isinstance(key, (bytes, bytearray)) else session.proxy_hash


def _host_resolv_conf():
    fallback = "nameserver 1.1.1.1\noptions timeout:2 attempts:2\n"
    try:
        with open("/etc/resolv.conf", "rb") as stream:
            raw = stream.read(4096)
        text = raw.decode("utf-8", errors="ignore")
        if any(line.strip().startswith("nameserver ") for line in text.splitlines()):
            return text if text.endswith("\n") else text + "\n"
    except OSError:
        pass
    return fallback


class _ProfileToken(bytes):
    """Carry the selected layout through existing (secrets, raw_bytes) callers."""

    def __new__(cls, raw, name, marker):
        token = super().__new__(cls, raw)
        token.name = name
        token.marker = marker
        return token


def _token_layout(raw):
    return getattr(raw, "name", TOKEN_NAME), getattr(raw, "marker", None)


def _profile_emails(doc):
    credential = doc.get("token", doc)
    values = [source.get(key) for source in (doc, credential) for key in ("principal_email", "email", "id_token_email")]
    values.append(_email_from_id_token(credential.get("id_token")))
    return {value.strip().casefold() for value in values if isinstance(value, str) and value.strip()}


def _runtime_token_layout(raw):
    # AGY and CRAGGemini select solely by marker presence, including for old
    # profiles whose only readable file has the unified name but no marker.
    if getattr(raw, "marker", None) is not None:
        return TOKEN_NAME_UNIFIED, b""
    return TOKEN_NAME, None


def _write_runtime_token(cli_fd, raw, uid):
    """Only for isolated runtime copies, which may be reused across logins."""
    name, marker = _runtime_token_layout(raw)
    _atomic_write_bytes_in_dir_fd(cli_fd, name, raw, mode=0o600, uid=uid)
    stale = []
    if marker is None:
        stale.append(TOKEN_SESSION)
    else:
        _atomic_write_bytes_in_dir_fd(cli_fd, TOKEN_SESSION, marker, mode=0o600, uid=uid)
    stale.append(TOKEN_NAME if name == TOKEN_NAME_UNIFIED else TOKEN_NAME_UNIFIED)
    for leaf in stale:
        try:
            os.unlink(leaf, dir_fd=cli_fd)
        except FileNotFoundError:
            pass


def profile_token_name(profile, uid, *, names=TOKEN_NAMES, default=TOKEN_NAME):
    """Name of the token file already present in a profile, else `default`.

    Writing refreshed bytes back under the name we read avoids leaving a second,
    stale token file that AGY might pick instead (#4392).
    """
    try:
        with token_directory(profile, host_uid=uid) as fd:
            _, name, _, _ = read_profile_token(fd, uid, names=names)
            return name or default
    except (OSError, ValueError):
        return None


def profile_secrets(profile, uid, *, include_raw=False, names=TOKEN_NAMES):
    """Read credentials and session marker from the same validated profile directory."""
    try:
        with token_directory(profile, host_uid=uid) as fd:
            data, name, raw, marker = read_profile_token(fd, uid, names=names)
    except (OSError, ValueError):
        return None
    if data is None:
        return None
    credential = data["token"]
    secrets = tuple(
        item
        for item in (
            credential["access_token"],
            credential.get("refresh_token"),
            credential.get("id_token"),
        )
        if isinstance(item, str) and 1 <= len(item) <= 16384 and item.isascii()
    )
    return (secrets, _ProfileToken(raw, name, marker)) if include_raw else secrets


EGRESS_EXEC = """\
import ctypes, os, signal, sys
if ctypes.CDLL(None).prctl(1, signal.SIGKILL, 0, 0, 0) or os.getppid() != int(sys.argv[1]):
    sys.exit(125)
os.execv(sys.argv[2], sys.argv[2:])
"""

EGRESS_LOG_MAX_BYTES = 10 * 1024 * 1024
EGRESS_LOG_MAX_BACKUPS = 2


def _rotate_egress_log(log_path, max_backups=EGRESS_LOG_MAX_BACKUPS):
    oldest = Path(f"{log_path}.{max_backups}")
    try:
        oldest.unlink(missing_ok=True)
    except OSError:
        pass
    for idx in range(max_backups - 1, 0, -1):
        src = Path(f"{log_path}.{idx}")
        dst = Path(f"{log_path}.{idx + 1}")
        if src.exists() and not src.is_symlink():
            try:
                os.replace(src, dst)
            except OSError:
                pass
    if log_path.exists() and not log_path.is_symlink():
        try:
            os.replace(log_path, Path(f"{log_path}.1"))
        except OSError:
            pass


def _prepare_egress_log_path(env_dir, egress_uid):
    """Idempotently prepare per-environment egress-logs/egress.log (upgrade-safe for existing slots)."""
    log_dir = Path(env_dir) / "egress-logs"
    if log_dir.is_symlink():
        raise OSError("refusing symlinked egress-logs directory")
    log_dir.mkdir(mode=0o700, exist_ok=True)
    if log_dir.is_symlink():
        raise OSError("refusing symlinked egress-logs directory")
    log_dir.chmod(0o700)
    os.chown(log_dir, egress_uid, egress_uid)
    log_path = log_dir / "egress.log"
    if log_path.is_symlink():
        raise OSError("refusing symlinked egress.log")
    return log_path


def _open_egress_log_fd(
    log_path,
    egress_uid,
    *,
    max_bytes=EGRESS_LOG_MAX_BYTES,
    max_backups=EGRESS_LOG_MAX_BACKUPS,
):
    """Open persistent egress.log for stdout/stderr capture, rotating if already >= max_bytes."""
    try:
        st = os.lstat(log_path)
        if stat.S_ISLNK(st.st_mode):
            raise OSError("refusing symlinked egress.log")
        if st.st_size >= max_bytes:
            _rotate_egress_log(log_path, max_backups)
    except FileNotFoundError:
        pass
    fd = os.open(
        log_path,
        os.O_WRONLY | os.O_CREAT | os.O_APPEND | os.O_NOFOLLOW,
        0o600,
    )
    try:
        st = os.fstat(fd)
        if not stat.S_ISREG(st.st_mode):
            raise OSError("egress.log must be a regular file")
        os.fchmod(fd, 0o600)
        os.chown(log_path, egress_uid, egress_uid)
    except BaseException:
        os.close(fd)
        raise
    return fd

# The helper binds all three listeners before accepting traffic. A passive check
# inside the bound netns does not create a connection on its transparent port.
RELAY_EXEC = """\
import asyncio, ctypes, ipaddress, os, signal, socket, sys

if ctypes.CDLL(None).prctl(1, signal.SIGKILL, 0, 0, 0) or os.getppid() != int(sys.argv[1]):
    sys.exit(125)

LISTEN_HOST = sys.argv[2]
LISTEN_PORT = int(sys.argv[3])
ALLOWED_PEER = sys.argv[4]
TARGET_HOST = sys.argv[5]
TARGET_PORT = int(sys.argv[6])
MAX_CONNS = 256
active = 0


def _allowed_ipv4(ip_text):
    try:
        addr = ipaddress.IPv4Address(ip_text)
    except ValueError:
        return False
    return not (
        addr.is_loopback
        or addr.is_unspecified
        or addr.is_multicast
        or addr.is_link_local
        or addr == ipaddress.IPv4Address("255.255.255.255")
    )


async def resolve_target_ip():
    try:
        addr = ipaddress.IPv4Address(TARGET_HOST)
        if not _allowed_ipv4(str(addr)):
            raise OSError("disallowed relay target IP")
        return str(addr)
    except ValueError:
        pass
    loop = asyncio.get_running_loop()
    infos = await asyncio.wait_for(
        loop.getaddrinfo(TARGET_HOST, TARGET_PORT, family=socket.AF_INET, type=socket.SOCK_STREAM),
        timeout=5.0,
    )
    ips = [sockaddr[0] for _, _, _, _, sockaddr in infos if sockaddr]
    if not ips or not all(_allowed_ipv4(ip) for ip in ips):
        raise OSError("disallowed relay target IP")
    return ips[0]


async def pipe(src, dst):
    try:
        while True:
            data = await src.read(65536)
            if not data:
                break
            dst.write(data)
            await dst.drain()
    except (OSError, asyncio.CancelledError):
        pass
    finally:
        try:
            if dst.can_write_eof():
                dst.write_eof()
        except OSError:
            pass


async def handle(client_reader, client_writer):
    global active
    peer = client_writer.get_extra_info("peername")
    if not peer or peer[0] != ALLOWED_PEER or active >= MAX_CONNS:
        client_writer.close()
        return
    active += 1
    up_writer = None
    try:
        target_ip = await resolve_target_ip()
        up_reader, up_writer = await asyncio.wait_for(
            asyncio.open_connection(target_ip, TARGET_PORT), timeout=15.0
        )
        t1 = asyncio.create_task(pipe(client_reader, up_writer))
        t2 = asyncio.create_task(pipe(up_reader, client_writer))
        await asyncio.gather(t1, t2)
    except (OSError, asyncio.TimeoutError, asyncio.CancelledError):
        pass
    finally:
        active -= 1
        for writer in (up_writer, client_writer):
            if writer is not None:
                try:
                    writer.close()
                except OSError:
                    pass


async def main():
    server = await asyncio.start_server(
        handle,
        host=LISTEN_HOST,
        port=LISTEN_PORT,
        family=socket.AF_INET,
        reuse_address=True,
    )
    stop = asyncio.Event()
    loop = asyncio.get_running_loop()
    for sig in (signal.SIGTERM, signal.SIGINT):
        try:
            loop.add_signal_handler(sig, stop.set)
        except (NotImplementedError, OSError):
            pass
    async with server:
        await stop.wait()


asyncio.run(main())
"""


def slot_network_addrs(slot):
    slot_idx = int(slot)
    if not 0 <= slot_idx < MAX_NETNS_SLOTS:
        raise ValueError(f"netns slot out of range: {slot_idx}")
    octet3 = 252 + (slot_idx // 64)
    base = 4 * (slot_idx % 64)
    return f"198.18.{octet3}.{base + 1}", f"198.18.{octet3}.{base + 2}"


def pick_free_relay_port():
    with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as probe:
        probe.bind(("0.0.0.0", 0))
        return probe.getsockname()[1]


def rewrite_proxy_endpoint(proxy_url, host, port):
    parsed = urlsplit(proxy_url)
    userinfo, sep, _ = parsed.netloc.rpartition("@")
    netloc = f"{userinfo}@{host}:{port}" if sep else f"{host}:{port}"
    return urlunsplit((parsed.scheme, netloc, parsed.path, "", ""))


def host_tcp_listening(ip, port, uid):
    try:
        addr_hex = "%08X:%04X" % (struct.unpack("=I", socket.inet_aton(ip))[0], int(port))
        uid_str = str(uid)
        with open("/proc/net/tcp", encoding="ascii") as table:
            next(table, None)
            for line in table:
                row = line.split()
                if len(row) > 7 and row[1] == addr_hex and row[3] == "0A" and row[7] == uid_str:
                    return True
    except OSError:
        return False
    return False


EGRESS_READY = """\
import sys
for proto, port, state in [('tcp', 1080, '0A'), ('tcp', 1053, '0A'), ('udp', 1053, '07')]:
    with open('/proc/net/' + proto) as table:
        rows = (line.split() for line in list(table)[1:])
        if not any(row[1] == '0100007F:%04X' % port and row[3] == state
                   and row[7] == sys.argv[1] for row in rows):
            sys.exit(1)
"""

TERMINAL_EXEC = """\
import os, sys
os.write(1, b'\\x02agy-start\\x03')
os.execv(sys.argv[1], sys.argv[1:])
"""

VT_EXEC = """import os,sys
fd=os.open(sys.argv[1],os.O_WRONLY|os.O_CREAT|os.O_EXCL,0o600)
os.write(fd,str(os.getpid()).encode('ascii'))
os.close(fd)
os.execvpe(sys.argv[2],sys.argv[2:],os.environ)
"""


class _Spawner:
    """Single long-lived thread that forks managed child processes so Linux
    PR_SET_PDEATHSIG fires only when gemini-host exits, never when an HTTP
    worker thread from ThreadingUnixStreamServer terminates."""

    def __init__(self):
        self._queue = queue.Queue()
        self._thread = threading.Thread(
            target=self._loop, name="gemini-spawner", daemon=True
        )
        self._thread.start()

    def _loop(self):
        while True:
            fn, result_q = self._queue.get()
            try:
                result_q.put((True, fn()))
            except BaseException as exc:
                result_q.put((False, exc))

    def call(self, fn):
        if threading.current_thread() is self._thread:
            return fn()
        result_q = queue.Queue(maxsize=1)
        self._queue.put((fn, result_q))
        ok, value = result_q.get()
        if ok:
            return value
        raise value


class Agy:
    def __init__(
        self, host, environment, proxy_url, profile=None, size=(180, 40), *, egress_options=None
    ):
        self.host = host
        self.environment = environment
        self.slot = environment["slot"] % MAX_NETNS_SLOTS
        self.uid = host.uid_base + self.slot
        self.attempt = secrets.token_hex(16)
        dirname = self.attempt if profile is None else "terminal-" + self.attempt
        self.directory = host.directory / environment["id"] / dirname
        self.profile = profile
        self.owns_directory = False
        self.pid = None
        self._exit_status = None
        self.terminal = None
        self.egress = None
        self.egress_relay = None
        self.network_lock = None
        self._network_lease = None
        address, port = proxy_config(proxy_url)
        self.network = [str(self.slot), str(host.egress_uid), address, port]
        self.namespace = f"vm2agy{self.slot}"
        self.proxy_hash = hashlib.sha256(proxy_url.encode()).digest()
        self.egress_options = normalize_egress_options(egress_options)
        self.egress_key = egress_fingerprint(proxy_url, self.egress_options)
        self.proxy_url = proxy_url
        try:
            self.start(proxy_url, size)
        except BaseException:
            self.close()
            raise

    def start(self, proxy_url, size):
        self.directory.mkdir(mode=0o711)
        self.owns_directory = True
        self.directory.chmod(0o711)
        self.directory.parent.chmod(0o711)
        if self.profile is not None:
            _ensure_traversable_dir(self.profile)
        home = (self.profile or self.directory) / "home"
        work = self.directory / "work"
        work.mkdir(mode=0o700)
        os.chown(work, self.uid, self.uid)
        if self.profile is None:
            self.initialize_home(home)
        computer_dir = self.host.directory / self.environment["id"] / "computer"
        system_dir = computer_dir / "system"
        has_computer_system = system_dir.is_dir() and not system_dir.is_symlink()
        hostname = env_effective_hostname(self.environment)
        if has_computer_system:
            hn_file = system_dir / "etc" / "hostname"
            try:
                if hn_file.is_file() and not hn_file.is_symlink():
                    disk_hn = _valid_hostname(hn_file.read_text(encoding="ascii", errors="ignore"))
                    if disk_hn:
                        hostname = disk_hn
            except OSError:
                pass
        files = {
            "resolv.conf": "nameserver 1.1.1.1\noptions timeout:2 attempts:2\n",
            "passwd": f"agy:x:{self.uid}:{self.uid}:Antigravity:/home/agy:/bin/sh\n",
            "group": f"agy:x:{self.uid}:\n",
            "nsswitch.conf": "passwd: files\ngroup: files\nhosts: files dns\n",
            "hosts": f"127.0.0.1 localhost {hostname}\n::1 localhost\n",
            "hostname": f"{hostname}\n",
        }
        identity = []
        for name, contents in files.items():
            target = self.directory / name
            target.write_text(contents, encoding="ascii")
            target.chmod(0o644)
            identity += ["--ro-bind", str(target), "/etc/" + name]
        # Outer bwrap runs craggemini itself; keep /etc/machine-id pinned to the
        # host-locked env_dir/machine-id so CRAGM1 license binding never drifts.
        # Per-computer machine-id stays under computer/system/etc/machine-id for
        # agy child process isolation via computer_system_dir.
        # Also mount regular-file/directory anchors for /var/lib/dbus/machine-id,
        # /etc/timezone, /etc/localtime, /sys/class/dmi/id, /etc/kin-dmi, and
        # /etc/kin-hardware so inner craggemini bwrap identity mounts never skip.
        machine_id = self.host.ensure_env_machine_id(self.environment)
        identity += [
            "--ro-bind",
            str(machine_id),
            "/etc/machine-id",
            "--dir",
            "/var",
            "--dir",
            "/var/lib",
            "--dir",
            "/var/lib/dbus",
            "--ro-bind",
            str(machine_id),
            "/var/lib/dbus/machine-id",
        ]
        tz_bound = False
        lt_bound = False
        dmi_bound = False
        hw_bound = False
        if has_computer_system:
            tz_file = system_dir / "etc" / "timezone"
            if tz_file.is_file() and not tz_file.is_symlink():
                identity += ["--ro-bind", str(tz_file), "/etc/timezone"]
                tz_bound = True
            lt_file = system_dir / "etc" / "localtime"
            if lt_file.is_file() and not lt_file.is_symlink():
                identity += ["--ro-bind", str(lt_file), "/etc/localtime"]
                lt_bound = True
            dmi_dir = system_dir / "dmi" / "id"
            if dmi_dir.is_dir() and not dmi_dir.is_symlink():
                identity += [
                    "--dir",
                    "/etc/kin-dmi",
                    "--ro-bind",
                    str(dmi_dir),
                    "/etc/kin-dmi",
                    "--dir",
                    "/sys",
                    "--dir",
                    "/sys/class",
                    "--dir",
                    "/sys/class/dmi",
                    "--dir",
                    "/sys/class/dmi/id",
                    "--ro-bind",
                    str(dmi_dir),
                    "/sys/class/dmi/id",
                ]
                dmi_bound = True
            hw_dir = system_dir / "hardware"
            if hw_dir.is_dir() and not hw_dir.is_symlink():
                identity += ["--dir", "/etc/kin-hardware", "--ro-bind", str(hw_dir), "/etc/kin-hardware"]
                hw_bound = True
        if not tz_bound:
            tz_anchor = self.directory / "timezone"
            tz_anchor.write_text("UTC\n", encoding="ascii")
            tz_anchor.chmod(0o644)
            identity += ["--ro-bind", str(tz_anchor), "/etc/timezone"]
        if not lt_bound:
            lt_anchor = self.directory / "localtime"
            lt_bytes = b""
            try:
                if _SANDBOX_UTC_ZONEINFO.is_file() and not _SANDBOX_UTC_ZONEINFO.is_symlink():
                    lt_bytes = _SANDBOX_UTC_ZONEINFO.read_bytes()
            except OSError:
                lt_bytes = b""
            lt_anchor.write_bytes(lt_bytes)
            lt_anchor.chmod(0o644)
            identity += ["--ro-bind", str(lt_anchor), "/etc/localtime"]
        if not dmi_bound:
            identity += [
                "--dir",
                "/etc/kin-dmi",
                "--dir",
                "/sys",
                "--dir",
                "/sys/class",
                "--dir",
                "/sys/class/dmi",
                "--dir",
                "/sys/class/dmi/id",
            ]
        if not hw_bound:
            identity += ["--dir", "/etc/kin-hardware"]
        if computer_dir.is_dir() and not computer_dir.is_symlink():
            identity += [
                "--dir",
                "/etc/kin-computer",
                "--ro-bind",
                str(computer_dir),
                "/etc/kin-computer",
            ]
        sandbox_tz = env_effective_timezone(self.environment)
        if not sandbox_tz and has_computer_system:
            tz_file = system_dir / "etc" / "timezone"
            try:
                if tz_file.is_file() and not tz_file.is_symlink():
                    sandbox_tz = _valid_iana_timezone(
                        tz_file.read_text(encoding="ascii", errors="ignore")
                    )
            except OSError:
                pass
        sandbox_lang = env_effective_locale(self.environment) or "C.UTF-8"
        if hasattr(self.host, "acquire_slot_network"):
            lease = self.host.acquire_slot_network(
                self.slot,
                self.directory.parent,
                self.network,
                self.environment["proxy_id"],
                proxy_url,
                self.proxy_hash,
                self.launch_args,
                **({"egress_options": self.egress_options} if self.egress_options else {}),
            )
            self._network_lease = lease
            self.network_lock = lease["lock"]
            self.egress = lease["egress"]
            self.egress_relay = lease.get("relay")
        else:
            effective_proxy_url = proxy_url
            target_host, target_port = self.network[2], self.network[3]
            egress_log_path = _prepare_egress_log_path(
                self.directory.parent, self.host.egress_uid
            )
            egress_log_cfg = {
                "log_file": str(egress_log_path),
                "log_max_bytes": EGRESS_LOG_MAX_BYTES,
                "log_max_backups": EGRESS_LOG_MAX_BACKUPS,
            }
            if not _is_ipv4_literal(target_host):
                if hasattr(self.host, "_start_egress_relay"):
                    gateway, guest = slot_network_addrs(self.slot)
                    relay_port = pick_free_relay_port()
                    self.network = [
                        str(self.slot),
                        str(self.host.egress_uid),
                        gateway,
                        str(relay_port),
                    ]
                    effective_proxy_url = rewrite_proxy_endpoint(
                        proxy_url, gateway, relay_port
                    )
                    config = self.directory / "egress.json"
                    private_json(
                        config,
                        {
                            "proxy_id": self.environment["proxy_id"],
                            "proxy_url": effective_proxy_url,
                            "listen_tcp": "127.0.0.1:1080",
                            "listen_dns": "127.0.0.1:1053",
                            **egress_log_cfg,
                            **self.egress_options,
                        },
                    )
                    os.chown(config, self.host.egress_uid, self.host.egress_uid)
                    try:
                        self.network_lock = self.host.start_network(
                            self.directory, self.network
                        )
                    except (Failure, OSError, subprocess.SubprocessError) as err:
                        raise Failure(
                            503, getattr(err, "code", None), stage="network_prepare"
                        ) from err
                    try:
                        self.egress_relay = self.host._start_egress_relay(
                            gateway, guest, relay_port, target_host, target_port
                        )
                    except (Failure, OSError, subprocess.SubprocessError) as err:
                        raise Failure(
                            503, getattr(err, "code", None), stage="relay_start"
                        ) from err
                else:
                    resolved_ip = _resolve_proxy_ipv4(target_host, target_port)
                    self.network[2] = resolved_ip
                    effective_proxy_url = rewrite_proxy_endpoint(
                        proxy_url, resolved_ip, target_port
                    )
                    config = self.directory / "egress.json"
                    private_json(
                        config,
                        {
                            "proxy_id": self.environment["proxy_id"],
                            "proxy_url": effective_proxy_url,
                            "listen_tcp": "127.0.0.1:1080",
                            "listen_dns": "127.0.0.1:1053",
                            **egress_log_cfg,
                            **self.egress_options,
                        },
                    )
                    os.chown(config, self.host.egress_uid, self.host.egress_uid)
                    try:
                        self.network_lock = self.host.start_network(
                            self.directory, self.network
                        )
                    except (Failure, OSError, subprocess.SubprocessError) as err:
                        raise Failure(
                            503, getattr(err, "code", None), stage="network_prepare"
                        ) from err
            else:
                config = self.directory / "egress.json"
                private_json(
                    config,
                    {
                        "proxy_id": self.environment["proxy_id"],
                        "proxy_url": effective_proxy_url,
                        "listen_tcp": "127.0.0.1:1080",
                        "listen_dns": "127.0.0.1:1053",
                        **egress_log_cfg,
                        **self.egress_options,
                    },
                )
                os.chown(config, self.host.egress_uid, self.host.egress_uid)
                try:
                    self.network_lock = self.host.start_network(
                        self.directory, self.network
                    )
                except (Failure, OSError, subprocess.SubprocessError) as err:
                    raise Failure(
                        503,
                        getattr(err, "code", None) or "gemini_egress_setup_failed",
                        stage="network_prepare",
                        reason=_classify_failure_reason(err),
                    ) from err
            try:
                subprocess.run(
                    self.launch_args(self.host.egress_uid)
                    + [
                        sys.executable,
                        "-I",
                        "-c",
                        "import socket,sys; socket.create_connection((sys.argv[1], int(sys.argv[2])), 2).close()",
                        *self.network[2:],
                    ],
                    check=True,
                    timeout=3,
                    env=SYSTEM_ENV,
                    stdin=subprocess.DEVNULL,
                    stdout=subprocess.DEVNULL,
                    stderr=subprocess.DEVNULL,
                )
            except (Failure, OSError, subprocess.SubprocessError) as err:
                raise Failure(
                    503,
                    getattr(err, "code", None) or "gemini_egress_setup_failed",
                    stage="proxy_probe",
                    reason=_classify_failure_reason(err),
                ) from err
            try:
                spawn = getattr(self.host, "spawn", lambda fn: fn())
                egress_log_fd = _open_egress_log_fd(
                    egress_log_path, self.host.egress_uid
                )
                try:
                    self.egress = spawn(
                        lambda: subprocess.Popen(
                            self.launch_args(self.host.egress_uid)
                            + [
                                sys.executable,
                                "-I",
                                "-c",
                                EGRESS_EXEC,
                                str(os.getpid()),
                                str(self.host.egress),
                                "--config",
                                str(config),
                            ],
                            env=SYSTEM_ENV,
                            stdin=subprocess.DEVNULL,
                            stdout=egress_log_fd,
                            stderr=egress_log_fd,
                        )
                    )
                finally:
                    os.close(egress_log_fd)
                self.wait_egress()
            except (Failure, OSError, subprocess.SubprocessError) as err:
                raise Failure(
                    503,
                    getattr(err, "code", None) or "gemini_egress_setup_failed",
                    stage="egress_start",
                    reason=_classify_failure_reason(err),
                ) from err
        bwrap_bin = resolve_bwrap_argv0(host_root=active_host_root())
        sandbox = [
            bwrap_bin,
            "--unshare-pid",
            "--unshare-ipc",
            "--unshare-uts",
            "--unshare-cgroup-try",
            "--hostname",
            hostname,
            "--die-with-parent",
            "--clearenv",
            "--ro-bind",
            "/usr",
            "/usr",
            "--ro-bind-try",
            "/lib",
            "/lib",
            "--ro-bind-try",
            "/lib64",
            "/lib64",
            "--ro-bind-try",
            "/bin",
            "/bin",
            *_sandbox_nested_bwrap_args(bwrap_bin),
            *_sandbox_ca_cert_mounts(),
            *identity,
            "--ro-bind",
            str(self.host.payload / "agy"),
            "/opt/agy",
            "--bind",
            str(home),
            "/home/agy",
            "--bind",
            str(work),
            "/work",
            "--dev",
            "/dev",
            "--proc",
            "/proc",
            "--size",
            str(SANDBOX_TMPFS_MAX_BYTES),
            "--tmpfs",
            "/tmp",
            "--chdir",
            "/work",
            "--setenv",
            "HOME",
            "/home/agy",
            "--setenv",
            "USER",
            "agy",
            "--setenv",
            "LOGNAME",
            "agy",
            "--setenv",
            "SHELL",
            "/bin/sh",
            "--setenv",
            "XDG_CONFIG_HOME",
            "/home/agy/.config",
            "--setenv",
            "XDG_CACHE_HOME",
            "/home/agy/.cache",
            "--setenv",
            "PWD",
            "/work",
            "--setenv",
            "PATH",
            "/usr/bin:/bin",
            "--setenv",
            "TERM",
            "xterm-256color",
            "--setenv",
            "LANG",
            sandbox_lang,
            *(["--setenv", "TZ", sandbox_tz] if sandbox_tz else []),
            "--setenv",
            "AGY_CLI_DISABLE_AUTO_UPDATE",
            "true",
        ]
        try:
            self.launch_cli(self.launch_args(self.uid) + sandbox, size)
        except Failure as err:
            if err.stage is None:
                raise Failure(err.status, err.code, stage="cli_launch") from err
            raise
        except (OSError, subprocess.SubprocessError) as err:
            raise Failure(503, stage="cli_launch") from err

    def initialize_home(self, home):
        settings = home / ".gemini" / "antigravity-cli"
        for private in (home, home / ".gemini", settings):
            private.mkdir(mode=0o700)
            os.chown(private, self.uid, self.uid)
        private_json(settings / "settings.json", CLI_SETTINGS)
        os.chown(settings / "settings.json", self.uid, self.uid)
        install_id = env_installation_id(self.environment)
        if install_id:
            session_dir = getattr(self, "directory", None)
            anchor = (
                session_dir
                if session_dir is not None and Path(home).is_relative_to(session_dir)
                else None
            )
            _write_agy_installation_ids(home, self.uid, install_id, anchor_dir=anchor)

    def launch_cli(self, argv, size):
        argv += [
            "--setenv",
            "SSH_TTY",
            "/dev/tty",
            "--",
        ]
        use_terminal_exec = getattr(self, "use_terminal_exec", self.profile is not None)
        if use_terminal_exec:
            argv += ["/usr/bin/python3", "-I", "-c", TERMINAL_EXEC]
        argv += ["/opt/agy", "--mode", "plan"]
        def _fork_pty():
            pid, terminal = pty.fork()
            if pid == 0:
                try:
                    os.umask(0o077)
                    fcntl.ioctl(
                        0, termios.TIOCSWINSZ, struct.pack("HHHH", size[1], size[0], 0, 0)
                    )
                    if use_terminal_exec:
                        with open(os.devnull, "wb") as quiet:
                            os.dup2(quiet.fileno(), 2)
                    os.execvpe(argv[0], argv, SYSTEM_ENV)
                finally:
                    os._exit(125)
            return pid, terminal

        spawn = getattr(self.host, "spawn", lambda fn: fn())
        self.pid, self.terminal = spawn(_fork_pty)
        os.set_blocking(self.terminal, False)

    def wait_egress(self):
        deadline = time.monotonic() + 3
        probe = self.launch_args(self.host.egress_uid) + [
            sys.executable,
            "-I",
            "-c",
            EGRESS_READY,
            str(self.host.egress_uid),
        ]
        while self.egress.poll() is None and time.monotonic() < deadline:
            result = subprocess.run(
                probe,
                timeout=1,
                env=SYSTEM_ENV,
                stdin=subprocess.DEVNULL,
                stdout=subprocess.DEVNULL,
                stderr=subprocess.DEVNULL,
            )
            if result.returncode == 0 and self.egress.poll() is None:
                return
            time.sleep(0.05)
        raise Failure(503)

    def launch_args(self, uid):
        return [
            "ip",
            "netns",
            "exec",
            self.namespace,
            "setpriv",
            "--reuid",
            str(uid),
            "--regid",
            str(uid),
            "--clear-groups",
            "--no-new-privs",
            "--inh-caps=-all",
            "--ambient-caps=-all",
            "--bounding-set=-all",
        ]

    def alive(self):
        relay = getattr(self, "egress_relay", None)
        relay_ok = relay is None or relay.poll() is None
        return bool(self.pid and self.egress.poll() is None and relay_ok and not self.exited())

    def poll_exit_status(self):
        cached = getattr(self, "_exit_status", None)
        if cached is not None:
            return cached
        if not self.pid:
            return None
        try:
            info = os.waitid(
                os.P_PID, self.pid, os.WEXITED | os.WNOHANG | os.WNOWAIT
            )
        except ChildProcessError:
            return None
        if info is None:
            return None
        if info.si_code == os.CLD_EXITED:
            status = {"exit_code": int(info.si_status)}
        elif info.si_code in (os.CLD_KILLED, os.CLD_DUMPED):
            status = {"signal": int(info.si_status)}
        else:
            status = {"status": int(info.si_status)}
        self._exit_status = status
        return status

    def exited(self):
        # WNOWAIT leaves the PID reserved until close() has signalled its group.
        return self.poll_exit_status() is not None

    def close(self, preserve=False):
        if self.pid:
            # Capture real child exit code/signal before sending SIGTERM/SIGKILL.
            self.poll_exit_status()
            if preserve and not self.exited():
                for sig_fn in (
                    lambda: os.killpg(self.pid, signal.SIGTERM),
                    lambda: os.kill(self.pid, signal.SIGTERM),
                ):
                    try:
                        sig_fn()
                    except ProcessLookupError:
                        pass
                grace_deadline = time.monotonic() + 1.5
                while time.monotonic() < grace_deadline and not self.exited():
                    time.sleep(0.05)
            try:
                os.killpg(self.pid, signal.SIGKILL)
            except ProcessLookupError:
                pass
            # forkpty's child may not have become group leader yet.
            try:
                os.kill(self.pid, signal.SIGKILL)
            except ProcessLookupError:
                pass
            os.waitpid(self.pid, 0)
            self.pid = None
        if self.terminal is not None:
            os.close(self.terminal)
            self.terminal = None
        lease = getattr(self, "_network_lease", None)
        if lease is not None:
            self._network_lease = None
            self.egress = None
            self.egress_relay = None
            self.network_lock = None
            self.host.release_slot_network(self.slot, lease)
        else:
            if self.egress is not None:
                if self.egress.poll() is None:
                    self.egress.kill()
                self.egress.wait(timeout=5)
                self.egress = None
            relay = getattr(self, "egress_relay", None)
            if relay is not None:
                if relay.poll() is None:
                    relay.kill()
                relay.wait(timeout=5)
                self.egress_relay = None
            if self.network_lock is not None:
                try:
                    self.host.stop_network(self.directory, self.network, self.network_lock)
                finally:
                    os.close(self.network_lock)
                    self.network_lock = None
        if self.owns_directory:
            if preserve:
                for name in (
                    "egress.json",
                    "resolv.conf",
                    "passwd",
                    "group",
                    "nsswitch.conf",
                    "hosts",
                ):
                    (self.directory / name).unlink(missing_ok=True)
                shutil.rmtree(self.directory / "work")
            else:
                shutil.rmtree(self.directory)
            self.owns_directory = False


class Headless(Agy):
    def __init__(self, host, environment, proxy_url, auth, args, prompt, *, egress_options=None):
        self.invocation = None
        self.credentials, self.token_bytes = auth
        self.args, self.prompt = args, prompt
        super().__init__(host, environment, proxy_url, egress_options=egress_options)

    def _copy_profile_file(self, profile_dir, rel_parts, dst, mode=0o600, *, anchor_dir=None):
        raw = _read_guest_profile_file(profile_dir, rel_parts, self.uid, max_bytes=4096)
        if raw is None:
            return
        try:
            _atomic_write_bytes(
                dst,
                raw,
                mode=mode,
                uid=self.uid,
                anchor_dir=anchor_dir,
                dir_mode=0o700,
            )
        except OSError:
            pass

    def initialize_home(self, home):
        super().initialize_home(home)
        session_dir = getattr(self, "directory", None)
        home_anchor = (
            session_dir
            if session_dir is not None and Path(home).is_relative_to(session_dir)
            else None
        )
        file_anchor = home_anchor if home_anchor is not None else home
        settings = home / ".gemini" / "antigravity-cli"
        private_json(
            settings / "settings.json",
            {
                **CLI_SETTINGS,
                "permissions": {
                    "deny": [
                        "read_file(*)",
                        "write_file(*)",
                        "command(*)",
                        "mcp(*)",
                        "read_url(*)",
                        "execute_url(*)",
                    ]
                },
            },
        )
        os.chown(settings / "settings.json", self.uid, self.uid)
        # Preserve the authorized profile's device installation_id & cached project
        # so Google sees the exact same client device rather than a fresh blank install.
        profile_name = self.environment.get("profile")
        if isinstance(profile_name, str) and profile_name:
            try:
                _check_safe_component(profile_name)
            except ValueError:
                profile_name = None
        if profile_name:
            profile_dir = self.host.directory / self.environment["id"] / profile_name
            self._copy_profile_file(
                profile_dir,
                ("installation_id",),
                settings / "installation_id",
                anchor_dir=file_anchor,
            )
            self._copy_profile_file(
                profile_dir,
                ("cache", "default_project_id.txt"),
                settings / "cache" / "default_project_id.txt",
                anchor_dir=file_anchor,
            )
            self._copy_profile_file(
                profile_dir,
                ("cache", "onboarding.json"),
                settings / "cache" / "onboarding.json",
                anchor_dir=file_anchor,
            )
        install_id = env_installation_id(self.environment)
        if install_id:
            _write_agy_installation_ids(
                home, self.uid, install_id, anchor_dir=home_anchor
            )
        cli_fd = _open_or_create_dir_fd(settings, mode=0o700, uid=self.uid, anchor_dir=file_anchor)
        try:
            _write_runtime_token(cli_fd, self.token_bytes, self.uid)
        finally:
            os.close(cli_fd)
        self.token_bytes = None

    def launch_cli(self, argv, size):
        spawn = getattr(self.host, "spawn", lambda fn: fn())
        self.invocation = spawn(
            lambda: invocation_module().Invocation(
                argv + ["--", "/opt/agy", *self.args],
                SYSTEM_ENV,
                self.prompt,
                secrets=self.credentials,
            )
        )

    def poll(self):
        if self.egress.poll() is not None:
            return {
                "state": "failed",
                "text": "",
                "error": {
                    "code": "gemini_proxy_error",
                    "message": "Gemini egress stopped",
                },
            }
        return self.invocation.poll()

    def close(self, preserve=False):
        try:
            if self.invocation is not None:
                self.invocation.close()
        finally:
            super().close(preserve)


_MAX_USAGE_STDOUT = 512 * 1024
_MAX_USAGE_STDERR = 128 * 1024
_USAGE_IO_CHUNK = 64 * 1024


def _normalize_usage_reset_at(raw):
    if not isinstance(raw, str):
        return None
    cleaned = raw.strip()[:64]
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


def _normalize_usage_quota_groups(parsed):
    """Project `parse_usage_json` output into canonical `account.quota_groups` shape.

    Matches `scripts/gemini_host_account.py:quota_groups` and `src/lib/gemini/routes.mjs`:
      `[{ "name": str, "windows": [{ "id": str, "period": "5h"|"weekly", "remaining_fraction": float, "reset_at": str|None }] }]`
    """
    if not isinstance(parsed, dict):
        return []
    raw_groups = parsed.get("groups")
    if not isinstance(raw_groups, list) or not raw_groups:
        flat = parsed.get("quota_groups")
        if not isinstance(flat, list) or not flat:
            return []
        grouped = {}
        for item in flat:
            if not isinstance(item, dict):
                continue
            gname = str(item.get("group") or item.get("name") or "Gemini").strip() or "Gemini"
            grouped.setdefault(gname, []).append(item)
        raw_groups = [{"name": k, "buckets": v} for k, v in grouped.items()]

    out = []
    seen_ids = set()
    for group in raw_groups[:12]:
        if not isinstance(group, dict):
            continue
        name = str(group.get("name") or "").strip()[:128]
        buckets = group.get("buckets")
        if not name or not isinstance(buckets, list):
            continue
        windows = []
        for bucket in buckets[:8]:
            if not isinstance(bucket, dict):
                continue
            bucket_id = str(bucket.get("id") or "").strip()
            if not bucket_id or not MODEL.fullmatch(bucket_id) or bucket_id in seen_ids:
                continue
            raw_win = str(bucket.get("window") or bucket.get("period") or "").strip().lower()
            if raw_win in ("5h", "weekly"):
                period = raw_win
            elif bucket_id.endswith("-5h"):
                period = "5h"
            elif bucket_id.endswith("-weekly"):
                period = "weekly"
            else:
                continue
            remaining = bucket.get("remaining_fraction")
            if isinstance(remaining, bool) or not isinstance(remaining, (int, float)):
                continue
            remaining = max(0.0, min(1.0, float(remaining)))
            reset_raw = bucket.get("reset_at") or bucket.get("reset_time")
            reset_at = _normalize_usage_reset_at(reset_raw)
            seen_ids.add(bucket_id)
            windows.append(
                {
                    "id": bucket_id,
                    "period": period,
                    "remaining_fraction": remaining,
                    "reset_at": reset_at,
                }
            )
            if len(windows) >= 4:
                break
        if windows:
            out.append(
                {
                    "name": name,
                    "windows": sorted(windows, key=lambda window: window["period"]),
                }
            )
    return out


class UsageProbeHeadless(Headless):
    """Isolated bwrap + netns/kin-egress execution for `agy -p /usage --output-format json`.

    Streams stderr to kill immediately if agy drops into its 60s OAuth prompt.
    """

    def __init__(self, host, environment, proxy_url, auth, args=None, *, egress_options=None):
        usage_args = tuple(args) if args is not None else invocation_module().USAGE_ARGS
        self._proc = None
        self._group_stopped = False
        self._stdout_buf = bytearray()
        self._stderr_buf = bytearray()
        self._stderr_line_buf = bytearray()
        self._snapshot = None
        super().__init__(
            host,
            environment,
            proxy_url,
            auth,
            usage_args,
            None,
            egress_options=egress_options,
        )

    def launch_cli(self, argv, size):
        spawn = getattr(self.host, "spawn", lambda fn: fn())
        try:
            proc = spawn(
                lambda: subprocess.Popen(
                    argv + ["--", "/opt/agy", *self.args],
                    env=SYSTEM_ENV,
                    start_new_session=True,
                    bufsize=0,
                    stdin=subprocess.DEVNULL,
                    stdout=subprocess.PIPE,
                    stderr=subprocess.PIPE,
                )
            )
            for pipe in (proc.stdout, proc.stderr):
                if pipe is not None:
                    os.set_blocking(pipe.fileno(), False)
            self._proc = proc
        except (OSError, ValueError):
            self._snapshot = {
                "state": "failed",
                "error": {
                    "code": "gemini_inference_start_failed",
                    "message": "The Gemini usage probe could not start.",
                },
            }

    def _kill_proc(self):
        proc = self._proc
        if proc is None:
            return
        if not self._group_stopped:
            try:
                os.killpg(proc.pid, signal.SIGKILL)
            except ProcessLookupError:
                pass
            except OSError:
                try:
                    os.kill(proc.pid, signal.SIGKILL)
                except OSError:
                    pass
            self._group_stopped = True
        for pipe in (proc.stdout, proc.stderr):
            if pipe is not None and not pipe.closed:
                try:
                    pipe.close()
                except OSError:
                    pass
        try:
            proc.wait(timeout=2)
        except (OSError, subprocess.SubprocessError):
            pass
        self._proc = None

    def _fail_probe(self, code, message, detail=None):
        err = {"code": code, "message": message}
        if detail:
            err["detail"] = detail
        self._snapshot = {"state": "failed", "error": err}
        self._kill_proc()
        return self._snapshot

    def _drain_stream(self, pipe, buf, limit, *, check_auth=False):
        if pipe is None or pipe.closed:
            return False
        mod = invocation_module() if check_auth else None
        while True:
            try:
                chunk = os.read(pipe.fileno(), _USAGE_IO_CHUNK)
            except BlockingIOError:
                return False
            except OSError:
                try:
                    pipe.close()
                except OSError:
                    pass
                return False
            if not chunk:
                try:
                    pipe.close()
                except OSError:
                    pass
                if check_auth and self._stderr_line_buf:
                    tail = bytes(self._stderr_line_buf)
                    self._stderr_line_buf.clear()
                    if mod.is_auth_required_stderr(tail):
                        return True
                return False
            if len(buf) + len(chunk) > limit:
                raise OverflowError
            buf.extend(chunk)
            if check_auth:
                self._stderr_line_buf.extend(chunk)
                lines = self._stderr_line_buf.split(b"\n")
                for line in lines[:-1]:
                    if mod.is_auth_required_stderr(line):
                        return True
                self._stderr_line_buf = bytearray(lines[-1])
                if self._stderr_line_buf and mod.is_auth_required_stderr(
                    bytes(self._stderr_line_buf)
                ):
                    return True

    def poll(self):
        if self._snapshot is not None:
            return self._snapshot
        if self.egress is not None and self.egress.poll() is not None:
            return self._fail_probe("gemini_proxy_error", "Gemini egress stopped")
        proc = self._proc
        if proc is None:
            return self._fail_probe(
                "gemini_inference_start_failed",
                "The Gemini usage probe could not start.",
            )
        try:
            self._drain_stream(proc.stdout, self._stdout_buf, _MAX_USAGE_STDOUT)
            if self._drain_stream(
                proc.stderr, self._stderr_buf, _MAX_USAGE_STDERR, check_auth=True
            ):
                return self._fail_probe(
                    "gemini_oauth_required",
                    "Sign in to Gemini again to run this diagnostic.",
                )
        except OverflowError:
            return self._fail_probe(
                "gemini_inference_output_limit",
                "The Gemini usage probe exceeded its output limit.",
            )

        returncode = proc.poll()
        stdout_done = proc.stdout is None or proc.stdout.closed
        stderr_done = proc.stderr is None or proc.stderr.closed
        if returncode is not None and (not stdout_done or not stderr_done):
            try:
                self._drain_stream(proc.stdout, self._stdout_buf, _MAX_USAGE_STDOUT)
                if self._drain_stream(
                    proc.stderr, self._stderr_buf, _MAX_USAGE_STDERR, check_auth=True
                ):
                    return self._fail_probe(
                        "gemini_oauth_required",
                        "Sign in to Gemini again to run this diagnostic.",
                    )
            except OverflowError:
                return self._fail_probe(
                    "gemini_inference_output_limit",
                    "The Gemini usage probe exceeded its output limit.",
                )
            stdout_done = proc.stdout is None or proc.stdout.closed
            stderr_done = proc.stderr is None or proc.stderr.closed
        if returncode is not None and stdout_done and stderr_done:
            stdout_text = bytes(self._stdout_buf).decode("utf-8", errors="replace")
            stderr_text = bytes(self._stderr_buf).decode("utf-8", errors="replace")
            parsed = invocation_module().parse_usage_json(stdout_text, stderr_text)
            self._kill_proc()
            if parsed.get("ok") is True:
                self._snapshot = {"state": "completed", "parsed": parsed}
            else:
                err = parsed.get("error") if isinstance(parsed.get("error"), dict) else {}
                self._snapshot = {
                    "state": "failed",
                    "error": {
                        "code": err.get("code") or "gemini_inference_invalid_output",
                        "message": err.get("message")
                        or "The Gemini usage probe returned invalid output.",
                        **({"detail": err["detail"]} if err.get("detail") else {}),
                    },
                }
            return self._snapshot
        return {"state": "running"}

    def close(self, preserve=False):
        try:
            self._kill_proc()
        finally:
            super().close(preserve)


def native_process_identity(pid):
    fields = Path(f"/proc/{pid}/stat").read_text().rsplit(") ", 1)[1].split()
    tty = int(fields[4])
    start = int(fields[19])
    pgid = int(fields[2])
    if tty == 0 or ((tty >> 8) & 0xFFF) in (2, 3, *range(128, 144)):
        raise Failure(503, "gemini_native_tty_unavailable")
    return pgid, start


def read_native_tui_pid(path):
    descriptor = os.open(path, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK)
    try:
        info = os.fstat(descriptor)
        if (
            not stat.S_ISREG(info.st_mode)
            or info.st_uid != 0
            or info.st_nlink != 1
            or info.st_mode & 0o077
            or not 1 <= info.st_size <= 16
        ):
            raise Failure(503, "gemini_native_tty_unavailable")
        raw = os.read(descriptor, 17)
        if len(raw) != info.st_size or not raw.isdigit():
            raise Failure(503, "gemini_native_tty_unavailable")
        return int(raw)
    finally:
        os.close(descriptor)


_PG_ENV_FILE_KEYS = frozenset(
    {
        "CRAGGEMINI_PG_URL",
        "VM2API_GEMINI_PG_URL",
        "CRAGGEMINI_PG_NAMESPACE",
        "VM2API_GEMINI_PG_NAMESPACE",
    }
)
_PG_ACCEL_SAFE_BOOL_KEYS = ("enabled", "uuidv7_supported", "returning_old_new_supported")
_PG_ACCEL_SAFE_INT_KEYS = (
    "server_version_num",
    "pool_connections",
    "enqueued",
    "flushed_rows",
    "batches",
    "pipelined_ops",
    "invalidation_sent",
    "invalidation_received",
    "dropped_overflow",
    "errors",
)
_PG_ACCEL_SAFE_STR_KEYS = ("namespace", "io_method", "io_combine_limit")


def _sanitize_pg_accel_telemetry(raw):
    if not isinstance(raw, dict) or not isinstance(raw.get("enabled"), bool):
        return None
    out = {}
    for key in _PG_ACCEL_SAFE_BOOL_KEYS:
        val = raw.get(key)
        if isinstance(val, bool):
            out[key] = val
    for key in _PG_ACCEL_SAFE_INT_KEYS:
        val = raw.get(key)
        if type(val) is int and 0 <= val <= 9007199254740991:
            out[key] = val
    for key in _PG_ACCEL_SAFE_STR_KEYS:
        val = raw.get(key)
        if isinstance(val, str) and 0 < len(val) <= 64 and val.isprintable():
            out[key] = val
    return out


def _read_pg_env_file(env_file=GEMINI_POSTGRES_ENV_FILE):
    if env_file is None:
        return {}
    path = Path(env_file)
    flags = (
        os.O_RDONLY
        | getattr(os, "O_NOFOLLOW", 0)
        | getattr(os, "O_NONBLOCK", 0)
        | getattr(os, "O_CLOEXEC", 0)
    )
    raw = None
    try:
        fd = os.open(path, flags)
        try:
            info = os.fstat(fd)
            if (
                not stat.S_ISREG(info.st_mode)
                or info.st_nlink != 1
                or info.st_size <= 0
                or info.st_size > 8192
                or (info.st_mode & 0o022) != 0
                or (os.geteuid() == 0 and info.st_uid != 0)
            ):
                return {}
            with os.fdopen(fd, "rb") as stream:
                fd = None
                raw = stream.read(8193)
        finally:
            if fd is not None:
                os.close(fd)
    except OSError:
        return {}
    if not raw or len(raw) > 8192:
        return {}
    try:
        text = raw.decode("utf-8")
    except UnicodeDecodeError:
        return {}
    parsed = {}
    for raw_line in text.splitlines():
        line = raw_line.strip()
        if not line or line.startswith(("#", ";")):
            continue
        if line.startswith(("export ", "export\t")):
            line = line[6:].lstrip()
        key, sep, val = line.partition("=")
        if not sep:
            continue
        key = key.strip()
        if key not in _PG_ENV_FILE_KEYS:
            continue
        val = val.strip()
        if len(val) >= 2 and val[0] == val[-1] and val[0] in ("'", '"'):
            val = val[1:-1]
        parsed[key] = val
    return parsed


def resolve_host_pg_config(host, *, env_map=None, env_file=None):
    source_env = os.environ if env_map is None else env_map
    file_path = (
        env_file
        if env_file is not None
        else getattr(host, "gemini_postgres_env_file", GEMINI_POSTGRES_ENV_FILE)
    )
    file_env = None
    raw_url = source_env.get("CRAGGEMINI_PG_URL") or source_env.get("VM2API_GEMINI_PG_URL")
    if not (isinstance(raw_url, str) and raw_url.strip()):
        file_env = _read_pg_env_file(file_path)
        raw_url = file_env.get("CRAGGEMINI_PG_URL") or file_env.get("VM2API_GEMINI_PG_URL")
    if not (isinstance(raw_url, str) and raw_url.strip()):
        return None
    native_mod = native_module()
    parse_fn = getattr(native_mod, "parse_pg_target", None)
    sanitize_ns_fn = getattr(native_mod, "sanitize_pg_namespace", None)
    if not callable(parse_fn) or not callable(sanitize_ns_fn):
        return None
    parsed_target = parse_fn(raw_url)
    if parsed_target is None:
        return None
    raw_ns = source_env.get("CRAGGEMINI_PG_NAMESPACE") or source_env.get(
        "VM2API_GEMINI_PG_NAMESPACE"
    )
    if not (isinstance(raw_ns, str) and raw_ns.strip()):
        if file_env is None:
            file_env = _read_pg_env_file(file_path)
        raw_ns = file_env.get("CRAGGEMINI_PG_NAMESPACE") or file_env.get(
            "VM2API_GEMINI_PG_NAMESPACE"
        )
    clean_ns = sanitize_ns_fn(raw_ns)
    if clean_ns is None:
        host_dir = getattr(host, "directory", None) or "/var/lib/vm2api-gemini"
        digest = hashlib.sha256(str(host_dir).encode("utf-8")).hexdigest()[:16]
        clean_ns = f"ns_{digest}"
    return {"target": parsed_target, "namespace": clean_ns}


class _PgUnixRelay:
    """Host-netns AF_UNIX (.s.PGSQL.5432) -> PostgreSQL stream relay with SO_PEERCRED UID guard."""

    def __init__(self, target, allowed_uid, native_dir):
        self._target = dict(target)
        self._allowed_uid = int(allowed_uid)
        self._stop = threading.Event()
        self._lock = threading.Lock()
        self._active = set()
        candidate = Path(native_dir).parent / f"{Path(native_dir).name}p"
        if len(str(candidate / ".s.PGSQL.5432").encode("utf-8")) <= 100:
            self.sock_dir = candidate
        else:
            self.sock_dir = Path(f"/tmp/.cgpg-{secrets.token_hex(6)}")
        self.sock_dir.mkdir(mode=0o711, exist_ok=True)
        self.sock_dir.chmod(0o711)
        self.sock_path = self.sock_dir / ".s.PGSQL.5432"
        try:
            self.sock_path.unlink()
        except OSError:
            pass
        self._srv = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        try:
            self._srv.bind(str(self.sock_path))
            if os.geteuid() == 0:
                os.chown(self.sock_path, self._allowed_uid, self._allowed_uid)
            os.chmod(self.sock_path, 0o600)
            self._srv.listen(32)
            self._srv.settimeout(0.25)
            self._thread = threading.Thread(
                target=self._accept_loop, name="gemini-pg-relay", daemon=True
            )
            self._thread.start()
        except BaseException:
            try:
                self._srv.close()
            except OSError:
                pass
            shutil.rmtree(self.sock_dir, ignore_errors=True)
            raise

    def _peer_uid_ok(self, conn):
        so_peercred = getattr(socket, "SO_PEERCRED", None)
        if so_peercred is None:
            return True
        try:
            raw = conn.getsockopt(socket.SOL_SOCKET, so_peercred, struct.calcsize("3i"))
            _, peer_uid, _ = struct.unpack("3i", raw)
            return peer_uid == self._allowed_uid
        except OSError:
            return False

    def _dial_upstream(self):
        if self._target["kind"] == "unix":
            up = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
            up.settimeout(5.0)
            try:
                up.connect(f"{self._target['host']}/.s.PGSQL.{self._target['port']}")
                up.settimeout(None)
                return up
            except BaseException:
                up.close()
                raise
        up = socket.create_connection(
            (self._target["host"], self._target["port"]), timeout=5.0
        )
        try:
            up.setsockopt(socket.IPPROTO_TCP, socket.TCP_NODELAY, 1)
        except OSError:
            pass
        up.settimeout(None)
        return up

    def _pump(self, src, dst):
        try:
            while not self._stop.is_set():
                data = src.recv(65536)
                if not data:
                    break
                dst.sendall(data)
            try:
                dst.shutdown(socket.SHUT_WR)
            except OSError:
                pass
        except OSError:
            pass
        finally:
            for sock in (src, dst):
                with self._lock:
                    self._active.discard(sock)
                try:
                    sock.close()
                except OSError:
                    pass

    def _accept_loop(self):
        while not self._stop.is_set():
            try:
                conn, _ = self._srv.accept()
            except TimeoutError:
                continue
            except OSError:
                if self._stop.is_set():
                    break
                time.sleep(0.05)
                continue
            if self._stop.is_set() or not self._peer_uid_ok(conn):
                try:
                    conn.close()
                except OSError:
                    pass
                continue
            try:
                conn.settimeout(None)
                upstream = self._dial_upstream()
            except OSError:
                try:
                    conn.close()
                except OSError:
                    pass
                continue
            with self._lock:
                if self._stop.is_set():
                    for s in (conn, upstream):
                        try:
                            s.close()
                        except OSError:
                            pass
                    break
                self._active.add(conn)
                self._active.add(upstream)
            threading.Thread(
                target=self._pump, args=(conn, upstream), daemon=True
            ).start()
            threading.Thread(
                target=self._pump, args=(upstream, conn), daemon=True
            ).start()

    def close(self):
        if self._stop.is_set():
            return
        self._stop.set()
        try:
            self._srv.close()
        except OSError:
            pass
        with self._lock:
            active = list(self._active)
            self._active.clear()
        for sock in active:
            try:
                sock.shutdown(socket.SHUT_RDWR)
            except OSError:
                pass
            try:
                sock.close()
            except OSError:
                pass
        self._thread.join(timeout=1.0)
        shutil.rmtree(self.sock_dir, ignore_errors=True)


def _sandbox_nested_bwrap_args(bwrap_bin):
    """Expose the AppArmor-authorized bwrap binary and set CRAGGEMINI_BWRAP_BIN inside outer bwrap.

    On Ubuntu 24.04 (`apparmor_restrict_unprivileged_userns=1` + `bwrap-userns-restrict`),
    the `vm2api-gemini` profile grants `ix` to `/usr/local/lib/vm2api-gemini/exec/bwrap`.
    Without `CRAGGEMINI_BWRAP_BIN`, inner `craggemini` resolves `/usr/bin/bwrap` via PATH,
    hitting AppArmor mediation and silently degrading child `agy` OS-view isolation.
    """
    if not isinstance(bwrap_bin, str):
        return []
    trimmed = bwrap_bin.strip()
    if not trimmed.startswith("/"):
        return []
    managed = str(GEMINI_BWRAP_ENTRY)
    candidate = Path(trimmed)
    if trimmed == managed:
        if candidate.is_file():
            return ["--ro-bind", trimmed, managed, "--setenv", "CRAGGEMINI_BWRAP_BIN", managed]
        return ["--setenv", "CRAGGEMINI_BWRAP_BIN", managed]
    if trimmed.startswith("/usr/"):
        return ["--setenv", "CRAGGEMINI_BWRAP_BIN", trimmed]
    if candidate.is_file():
        return [
            "--ro-bind",
            trimmed,
            "/opt/craggemini-bwrap",
            "--setenv",
            "CRAGGEMINI_BWRAP_BIN",
            "/opt/craggemini-bwrap",
        ]
    return ["--setenv", "CRAGGEMINI_BWRAP_BIN", trimmed]


def scope_pg_namespace(base_namespace, scope_id):
    """Derive a deterministic per-environment/per-shard PG18 namespace within 64 chars."""
    native_mod = native_module()
    sanitize_fn = getattr(native_mod, "sanitize_pg_namespace", None)
    clean_base = (
        sanitize_fn(base_namespace)
        if callable(sanitize_fn)
        else (base_namespace.strip() if isinstance(base_namespace, str) else None)
    )
    if not clean_base:
        return None
    if not isinstance(scope_id, str) or not scope_id.strip():
        return clean_base
    suffix = hashlib.sha256(scope_id.strip().encode("utf-8")).hexdigest()[:12]
    scoped = f"{clean_base[:51]}_{suffix}"
    return sanitize_fn(scoped) if callable(sanitize_fn) else scoped


def _attach_pg_passthrough(host, uid, native_dir, crag_mounts, *, env_map=None, scope_id=None):
    pg_cfg = resolve_host_pg_config(host, env_map=env_map)
    if pg_cfg is None:
        return None
    native_mod = native_module()
    rewrite_fn = getattr(native_mod, "rewrite_pg_url_for_unix_dir", None)
    bootstrap_name = getattr(native_mod, "PG_BOOTSTRAP_FILE", None)
    if not callable(rewrite_fn) or not isinstance(bootstrap_name, str):
        return None
    sandbox_url = rewrite_fn(pg_cfg["target"], SANDBOX_PG_SOCK_DIR, sandbox_port=5432)
    if not sandbox_url:
        return None
    effective_ns = scope_pg_namespace(pg_cfg["namespace"], scope_id) or pg_cfg["namespace"]
    relay = _PgUnixRelay(pg_cfg["target"], uid, native_dir)
    try:
        bootstrap_path = Path(native_dir) / bootstrap_name
        private_json(
            bootstrap_path,
            {"pg_url": sandbox_url, "pg_namespace": effective_ns},
        )
        os.chown(bootstrap_path, uid, uid)
        crag_mounts.extend(
            [
                "--dir",
                SANDBOX_PG_SOCK_DIR,
                "--ro-bind",
                str(relay.sock_dir),
                SANDBOX_PG_SOCK_DIR,
            ]
        )
        return relay
    except BaseException:
        relay.close()
        raise


class NativeAgy(Agy):
    def __init__(self, host, environment, proxy_url, auth, model, prompt, *, egress_options=None):
        self.credentials, _ = auth
        self.model, self.prompt = model, prompt
        self.max_concurrency = env_concurrency(environment, host.runtime_policy)
        # Unify ALL resident NativeSessions (max_concurrency >= 1) onto managed CRAGGemini pool mode:
        # eliminates openvt VT exhaustion, decouples craggemini from single agy crashes, and enables
        # resident min_warm_slots + live /model switching.
        self.pool_mode = prompt is None
        self.native_dir = None
        self._owns_native_dir = False
        self.native_token = None
        self.native_tui = None
        self.native_tui_pid = None
        self.native_tui_pgid = None
        self.native_tui_start = None
        self.native_invocation = None
        self.native_diagnostic = None
        self._pg_relay = None
        # CLI onboarding and project state belong to the authorized profile, not the token alone.
        profile = host.directory / environment["id"] / environment["profile"]
        super().__init__(host, environment, proxy_url, profile=profile, egress_options=egress_options)

    def launch_cli(self, argv, size):
        short_name = f"s{getattr(self, 'slot', 0)}-{self.attempt[:12]}"
        self.native_dir, self._owns_native_dir = self.host._allocate_native_dir(
            self.uid, self.directory / "native", short_name
        )
        self.native_token = secrets.token_hex(32)
        license_dir = self.host.ensure_env_license_dir(self.environment)
        native_module_impl = native_module()
        agy_args = [
            "--dangerously-skip-permissions",
            "--add-dir",
            "/work",
            "--model",
            self.model,
            "--settings",
            json.dumps(NATIVE_CLI_SETTINGS, separators=(",", ":")),
            "--log-file",
            "/tmp/craggemini/" + native_module_impl.ELIGIBILITY_LOG_FILE,
        ]
        pol = normalize_runtime_policy(getattr(self.host, "runtime_policy", None))
        caps = _host_payload_capabilities(getattr(self, "host", None))
        kernel_cfg = {
            "run_dir": "/tmp/craggemini",
            "internal_token": self.native_token,
            "session_id": self.attempt,
            "model": self.model,
            "agy_sha256": self.host.installed_agy_sha256(),
            "timeout_ms": pol["timeout_ms"],
            "first_byte_timeout_ms": pol["first_byte_timeout_ms"],
            "idle_timeout_ms": pol["idle_timeout_ms"],
            "queue_timeout_ms": pol["queue_timeout_ms"],
            "mcp_tool_timeout_ms": pol["mcp_tool_timeout_ms"],
            "max_queue": min(MAX_QUEUE, max(pol["max_queue"], self.max_concurrency * 2))
            if self.pool_mode
            else 1,
            "shm_request_bytes": pol["shm_request_mb"] * 1024 * 1024,
            "shm_response_bytes": pol["shm_response_mb"] * 1024 * 1024,
            "strategy": pol["strategy"],
            "max_accounts": 1,
            "sticky_enabled": pol["sticky_enabled"],
            "sticky_ttl_secs": pol["sticky_ttl_secs"],
            "require_shm": pol["require_shm"],
            "circuit_failure_threshold": pol["circuit_failure_threshold"],
            "circuit_open_ms": pol["circuit_open_ms"],
            **{key: pol[key] for key in CAPABILITY_POLICY_KEYS},
            "max_live_acp_sessions_per_account": pol.get(
                "max_live_acp_sessions_per_account", pol["max_sessions_per_account"]
            ),
            "vm_id": self.environment["id"],
            "license_dir": "/run/kin/crag-license",
            "host_license_dir": "/run/kin/crag-host",
        }
        if self.pool_mode:
            # Inside vm2agy<slot>, kin-egress enforces kernel-level fail-closed SOCKS5 routing
            # under a separate UID; pass only the proxy_sha256 digest (never raw credentials).
            computer_dir = self.host.directory / self.environment["id"] / "computer"
            acc_cfg = {
                "account_id": self.environment["id"],
                "env_id": self.environment["id"],
                "agy_home": "/home/agy",
                "work_dir": "/work",
                "run_dir": "/tmp/craggemini/acc",
                "proxy_id": self.environment["proxy_id"],
                "proxy_sha256": hashlib.sha256(
                    self.proxy_url.encode()
                ).hexdigest(),
                "netns_transparent_egress": True,
                "max_concurrency": self.max_concurrency,
                "min_warm_slots": min(
                    self.max_concurrency, pol["min_warm_slots"]
                ),
                "session_idle_ttl_secs": pol["session_idle_ttl_secs"],
                "model": self.model,
                "agy_args": agy_args,
                "oauth_proxy_required": True,
                "enabled": True,
                **extract_account_rules_fields(self.environment, pol),
                **extract_account_identity_env_fields(
                    self.environment,
                    computer_profile_path=(
                        "/etc/kin-computer/computer-profile.json"
                        if (computer_dir / "computer-profile.json").is_file()
                        else None
                    ),
                    computer_system_dir=(
                        "/etc/kin-computer/system"
                        if (computer_dir / "system").is_dir()
                        else None
                    ),
                ),
            }
            kernel_cfg.update(
                {
                    "agy_bin": "/opt/agy",
                    "bridge_so": "/opt/libagy_bridge.so",
                    "verify_agy_sha256": True,
                    "require_proxy_calibration": False,
                    "accounts": [acc_cfg],
                }
            )
        config = self.native_dir / "kernel.json"
        strip_unsupported_kernel_policy(
            kernel_cfg,
            getattr(self.host, "payload_version", None),
            capabilities=caps,
        )
        private_json(config, kernel_cfg)
        os.chown(config, self.uid, self.uid)
        self.native_diagnostic = native_module_impl.EligibilityDiagnostic(
            self.native_dir, self.uid
        )

        crag_mounts = [
            "--dir",
            "/run",
            "--dir",
            "/run/kin",
            "--dir",
            "/run/kin/crag-license",
            "--bind",
            str(license_dir),
            "/run/kin/crag-license",
        ]
        if self.host.crag_host_dir is not None and self.host.crag_host_dir.is_dir():
            crag_mounts.extend(
                [
                    "--dir",
                    "/run/kin/crag-host",
                    "--ro-bind",
                    str(self.host.crag_host_dir),
                    "/run/kin/crag-host",
                ]
            )
        if self.host.payload_mode == "crag_subscription":
            crag_mounts.extend(
                [
                    "--ro-bind",
                    str(self.host.payload / "craggemini.payload.enc"),
                    "/opt/craggemini.payload.enc",
                    "--ro-bind",
                    str(self.host.payload / "manifest.json"),
                    "/opt/manifest.json",
                    "--ro-bind",
                    str(self.host.payload / "crag-license-public.pem"),
                    "/opt/crag-license-public.pem",
                ]
            )
        self._pg_relay = _attach_pg_passthrough(
            self.host,
            self.uid,
            self.native_dir,
            crag_mounts,
            scope_id=f"env:{self.environment['id']}",
        )

        argv.extend(
            [
                *crag_mounts,
                "--ro-bind",
                str(self.host.payload / "craggemini"),
                "/opt/craggemini",
                "--ro-bind",
                str(self.host.payload / "libagy_bridge.so"),
                "/opt/libagy_bridge.so",
                "--dir",
                "/tmp/craggemini",
                "--bind",
                str(self.native_dir),
                "/tmp/craggemini",
                "--setenv",
                "CRAGGEMINI_SESSION_ID",
                self.attempt,
                "--ro-bind",
                str(NATIVE_MODULE),
                "/opt/gemini_host_native.py",
                "--",
                "/usr/bin/python3",
                "-I",
                "/opt/gemini_host_native.py",
                "--launch-native",
                "/opt/agy",
                *agy_args,
            ]
        )
        self.native_exit_reader = native_module_impl.read_launcher_exit_detail
        spawn = getattr(self.host, "spawn", lambda fn: fn())
        try:
            if self.pool_mode:
                # Multi-process CRAGGemini pool allocates per-slot PTYs and pidfd execution guards
                # inside the sandbox, so no host Linux virtual console is needed.
                try:
                    self.native_tui = spawn(
                        lambda: subprocess.Popen(
                            argv,
                            env=SYSTEM_ENV,
                            stdin=subprocess.DEVNULL,
                            stdout=subprocess.DEVNULL,
                            stderr=subprocess.DEVNULL,
                            start_new_session=True,
                        )
                    )
                except OSError:
                    raise Failure(503, "gemini_native_worker_unavailable") from None
                self.pid = self.native_tui.pid
                return
            try:
                lock, vt = native_module_impl.query_free_vt(
                    self.host.directory / "native-vt.lock"
                )
            except (native_module_impl.NativeFailure, OSError) as error:
                code = getattr(error, "code", "gemini_native_tty_unavailable")
                raise Failure(503, code) from None
            try:
                self.native_tui = spawn(
                    lambda: subprocess.Popen(
                        [
                            "openvt",
                            "-c",
                            str(vt),
                            "-w",
                            "--",
                            sys.executable,
                            "-I",
                            "-c",
                            VT_EXEC,
                            str(self.directory / "tui.pid"),
                            *argv,
                        ],
                        env=SYSTEM_ENV,
                        stdin=subprocess.DEVNULL,
                        stdout=subprocess.DEVNULL,
                        stderr=subprocess.DEVNULL,
                        start_new_session=True,
                    )
                )
                pid_path = self.directory / "tui.pid"
                pid_deadline = time.monotonic() + 5
                while not pid_path.exists() and self.native_tui.poll() is None:
                    if time.monotonic() >= pid_deadline:
                        raise Failure(503, "gemini_native_tty_unavailable")
                    time.sleep(0.02)
                if self.native_tui.poll() is not None or not pid_path.exists():
                    raise Failure(503, "gemini_native_tty_unavailable")
                self.native_tui_pid = read_native_tui_pid(pid_path)
                self.native_tui_pgid, self.native_tui_start = native_process_identity(
                    self.native_tui_pid
                )
            except OSError:
                raise Failure(503, "gemini_native_tty_unavailable") from None
            finally:
                os.close(lock)
            self.pid = self.native_tui_pid
            if self.prompt is not None:
                try:
                    self.native_invocation = native_module_impl.NativeInvocation(
                        {
                            "socket": str(self.native_dir / "kernel.sock"),
                            "token": self.native_token,
                            "model": self.model,
                            "request_id": self.attempt,
                            "prompt": self.prompt,
                            "startup_timeout": 45,
                            "launcher_uid": self.uid,
                        },
                        secrets=self.credentials,
                    )
                except native_module_impl.NativeFailure as error:
                    raise Failure(503, error.code) from None
                self.prompt = None
                self.credentials = ()
        except BaseException:
            if getattr(self, "_pg_relay", None) is not None:
                self._pg_relay.close()
                self._pg_relay = None
            raise

    def poll(self):
        if self.egress.poll() is not None:
            return {
                "state": "failed",
                "text": "",
                "error": {
                    "code": "gemini_proxy_error",
                    "message": "Gemini egress stopped",
                },
            }
        result = self.native_invocation.poll()
        if result["state"] == "completed":
            if hasattr(self.native_diagnostic, "clear_advisory"):
                self.native_diagnostic.clear_advisory()
            return result
        wrapper_exited = self.native_tui is None or self.native_tui.poll() is not None
        terminal = wrapper_exited or result["state"] != "running"
        diagnostic = session_diagnostic(
            self, final=terminal, include_advisory=terminal
        )
        if diagnostic is not None:
            diag_url = _safe_error_action_url(
                native_module().poll_diagnostic_url(
                    getattr(self, "native_diagnostic", None), final=terminal
                )
            )
            return {
                "state": "failed",
                "text": "",
                "error": {
                    "code": diagnostic,
                    **_action_url_fields(diag_url),
                },
            }
        if result["state"] != "running":
            return result
        if wrapper_exited:
            return {
                "state": "failed",
                "text": "",
                "error": {"code": self.early_exit_code()},
            }
        return result

    def read_exit_detail(self):
        if self.native_dir is None:
            return None
        reader = getattr(self, "native_exit_reader", None)
        if reader is None:
            reader = native_module().read_launcher_exit_detail
        outcome = reader(self.native_dir, self.uid)
        if outcome is None:
            return None
        return (
            (outcome[0], outcome[1], outcome[2])
            if len(outcome) >= 3
            else (outcome[0], outcome[1], None)
        )

    def early_exit_code(self):
        outcome = self.read_exit_detail()
        if outcome is None:
            return "gemini_native_worker_unavailable"
        reason = outcome[2] if len(outcome) >= 3 else None
        if reason == "invalid_config":
            return "gemini_native_config_invalid"
        if reason is None:
            return "gemini_native_worker_unavailable"
        try:
            return native_module().launcher_exit_code(outcome)
        except Failure:
            return "gemini_native_worker_unavailable"

    def close(self, preserve=False):
        wrapper_status = self.native_tui.poll() if self.native_tui is not None else None
        try:
            if self.native_invocation is not None:
                self.native_invocation.close()
        finally:
            try:
                if self.native_tui_pid and self.native_tui_start is not None:
                    try:
                        current = native_process_identity(self.native_tui_pid)
                        if current == (self.native_tui_pgid, self.native_tui_start):
                            os.killpg(self.native_tui_pgid, signal.SIGKILL)
                    except (OSError, ValueError, Failure):
                        pass
                if self.native_tui is not None:
                    self._stop_process_group(self.native_tui)
                    self.native_tui = None
                    outcome = self.read_exit_detail()
                    if outcome is not None:
                        child, status, reason = outcome
                        kind = "exit_code" if status >= 0 else "signal"
                        reason_text = f" reason={reason}" if reason else ""
                        print(
                            f"Gemini native child={child} {kind}={abs(status)}{reason_text}",
                            file=sys.stderr,
                        )
                    elif wrapper_status is not None:
                        kind = "exit_code" if wrapper_status >= 0 else "signal"
                        wrapper_kind = (
                            "pool" if getattr(self, "pool_mode", False) else "openvt"
                        )
                        print(
                            f"Gemini native wrapper={wrapper_kind} {kind}={abs(wrapper_status)} child_record=missing",
                            file=sys.stderr,
                        )
                    else:
                        wrapper_kind = (
                            "pool" if getattr(self, "pool_mode", False) else "openvt"
                        )
                        print(
                            f"Gemini native wrapper={wrapper_kind} status=running_before_cleanup child_record=missing",
                            file=sys.stderr,
                        )
            finally:
                self.pid = None
                self.native_tui_pid = None
                self.credentials = ()
                self.prompt = None
                try:
                    if self.native_diagnostic is not None:
                        self.native_diagnostic.close()
                finally:
                    try:
                        if getattr(self, "_pg_relay", None) is not None:
                            self._pg_relay.close()
                            self._pg_relay = None
                    finally:
                        try:
                            if (
                                getattr(self, "_owns_native_dir", False)
                                and self.native_dir is not None
                            ):
                                shutil.rmtree(self.native_dir, ignore_errors=True)
                                self._owns_native_dir = False
                        finally:
                            super().close(preserve)

    @staticmethod
    def _stop_process_group(process):
        if process.poll() is None:
            try:
                os.killpg(process.pid, signal.SIGKILL)
            except ProcessLookupError:
                pass
        try:
            process.wait(timeout=5)
        except subprocess.TimeoutExpired:
            process.kill()
            process.wait(timeout=5)


def log_slow_stage(stage, started, threshold=0.1):
    elapsed = time.monotonic() - started
    if elapsed >= threshold:
        print(f"Gemini host stage={stage} elapsed_ms={int(elapsed * 1000)}", file=sys.stderr)


def record_worker_health(worker, status):
    worker._last_health = status
    worker._last_health_at = time.monotonic()
    if (isinstance(status, dict) and status.get("ready") is True
            and status.get("needs_recovery") is not True):
        worker._health_failures = 0
        worker._ever_ready = True
        return True
    worker._health_failures += 1
    return False


def worker_has_direct_requests(status):
    if not isinstance(status, dict):
        return False
    if pool_slot_count(status, "active") or pool_slot_count(status, "queued"):
        return True
    pool = status.get("pool")
    return isinstance(pool, dict) and bool(
        pool_slot_count(pool, "active_slots") or pool_slot_count(pool, "queued")
    )


class NativeSession(NativeAgy):
    """Resident, reusable CRAGGemini native-worker session (unified pool mode)."""

    def __init__(self, host, environment, proxy_url, auth, model, *, egress_options=None):
        super().__init__(host, environment, proxy_url, auth, model, None, egress_options=egress_options)
        self.last_used = time.monotonic()
        self._health_failures = 0
        self._ever_ready = False
        self._last_health = None
        self._last_health_at = 0.0

    @property
    def socket_path(self):
        return str(self.native_dir / "kernel.sock")

    def is_alive(self):
        egress_relay = getattr(self, "egress_relay", None)
        egress, tui = self.egress, self.native_tui
        return (
            egress is not None
            and egress.poll() is None
            and (egress_relay is None or egress_relay.poll() is None)
            and tui is not None
            and tui.poll() is None
        )

    def probe_health(self, timeout):
        return native_module().worker_status(self.socket_path, self.native_token, timeout=timeout)

    def health(self, timeout=0.5):
        if not self.is_alive():
            self._last_health = None
            self._health_failures = NATIVE_HEALTH_FAIL_THRESHOLD
            return None
        status = self.probe_health(timeout)
        record_worker_health(self, status)
        return status

    def is_ready(self, *, timeout=0.5):
        if session_diagnostic(self) is not None:
            return False
        status = self.health(timeout=timeout)
        return bool(
            status
            and status.get("ready") is True
            and status.get("needs_recovery") is not True
            and session_diagnostic(self) is None
        )

    def is_severely_unhealthy(self):
        if not self.is_alive() or session_diagnostic(self) is not None:
            return True
        if isinstance(self._last_health, dict):
            if self._last_health.get("needs_recovery") is True:
                return True
            if self._last_health.get("ok") is False:
                return True
        return self._health_failures >= NATIVE_HEALTH_FAIL_THRESHOLD

    _supports_turn_handle = True

    def open_stream(
        self,
        request_id,
        body_obj,
        *,
        model=None,
        deadline=None,
        gateway_policy=None,
        restart_resume=False,
        wire_protocol=None,
        provider_result=False,
        session_reset=False,
        conversation_id=None,
        turn_handle=None,
    ):
        native_mod = native_module()
        if not self.is_alive():
            raise native_mod.launcher_exit_failure(self.read_exit_detail())
        effective_model = model or self.model
        skip_probe = bool(
            getattr(self, "_ever_ready", False)
            and self.is_alive()
            and not self.is_severely_unhealthy()
        )
        stream = native_mod.open_worker_stream(
            self.socket_path,
            self.native_token,
            effective_model,
            request_id,
            body_obj,
            startup_timeout=45,
            deadline=deadline,
            gateway_policy=gateway_policy,
            restart_resume=restart_resume,
            wire_protocol=wire_protocol,
            provider_result=provider_result,
            session_reset=session_reset,
            conversation_id=conversation_id,
            diagnostic=self.native_diagnostic,
            is_alive=self.is_alive,
            exit_reader=self.read_exit_detail,
            skip_ready_probe=skip_probe,
            turn_handle=turn_handle,
        )
        self._ever_ready = True
        self._health_failures = 0
        self.host._expose_direct_socket(self)
        return stream

    def cancel_turn(self, request_id):
        try:
            return native_module().cancel_worker_request(
                self.socket_path, self.native_token, request_id
            )
        except OSError:
            return False

    def apply_policy(self, policy):
        if not self.is_alive():
            return False
        host = getattr(self, "host", None)
        pol = normalize_runtime_policy(
            policy, base=getattr(host, "runtime_policy", None)
        )
        caps = _worker_effective_capabilities(self, host=host)
        ver = getattr(host, "payload_version", None)
        patch = runtime_policy_to_kernel_patch(
            pol, capabilities=caps, version=ver
        )
        if not kernel_policy_rejected_by_payload(ver):
            patch["max_accounts"] = 1
        strip_unsupported_policy_patch(patch, version=ver, capabilities=caps)
        if patch:
            status, _ = native_module().worker_json_request(
                self.socket_path, self.native_token, "PUT", "/internal/v1/policy", patch
            )
            if status != 200:
                return False
        if getattr(self, "pool_mode", False):
            env_id = self.environment["id"]
            conc = max(
                int(getattr(self, "max_concurrency", env_concurrency(self.environment)) or 1),
                1,
            )
            scale_status, _ = native_module().worker_json_request(
                self.socket_path,
                self.native_token,
                "POST",
                f"/internal/v1/accounts/{env_id}/scale",
                {
                    "runnable_slots": conc,
                    "max_concurrency": conc,
                    "min_warm_slots": min(conc, pol["min_warm_slots"]),
                    "idle_ttl_secs": pol["session_idle_ttl_secs"],
                },
                timeout=5.0,
            )
            return scale_status == 200
        return True

    def account_lifecycle(self, account_id, action):
        if not self.is_alive() or action not in LIFECYCLE_ACTIONS:
            return None
        status, data = native_module().worker_json_request(
            self.socket_path,
            self.native_token,
            "POST",
            f"/internal/v1/accounts/{account_id}/lifecycle",
            {"action": action},
        )
        return data if status == 200 else None


class CragDaemonShard:
    """Single CRAGGemini daemon shard supervising up to accounts_per_daemon (default 50)
    OAuth accounts with per-account LocalProxyBridge isolation and per-slot memfd SHM rings."""

    def __init__(self, host, shard_id, initial_members, policy=None):
        self.host = host
        self.shard_id = shard_id
        self.uid = host.egress_uid
        self.attempt = secrets.token_hex(16)
        self.policy = normalize_runtime_policy(
            policy if policy is not None else getattr(host, "runtime_policy", None)
        )
        self.directory = host.directory / "_shards" / f"{shard_id}-{self.attempt[:12]}"
        self.accounts_root = self.directory / "accounts"
        self.native_dir = None
        self._owns_native_dir = False
        self.native_token = secrets.token_hex(32)
        self.process = None
        self._pg_relay = None
        self.members = {}
        self.started_at = now()
        self.last_used = time.monotonic()
        self._health_failures = 0
        self._ever_ready = False
        self._last_health = None
        self._last_health_at = 0.0
        self._lock = threading.RLock()
        try:
            self._start(initial_members)
        except BaseException:
            self.close()
            raise

    @property
    def socket_path(self):
        return str(self.native_dir / "kernel.sock")

    @staticmethod
    def _agy_args_for(model):
        return [
            "--dangerously-skip-permissions",
            "--add-dir",
            "/accounts",
            "--model",
            model,
            "--settings",
            json.dumps(NATIVE_CLI_SETTINGS, separators=(",", ":")),
        ]

    def _stage_account_files(self, env, auth):
        env_id = env["id"]
        _check_safe_component(env_id)
        acc_root = self.accounts_root / env_id
        home = acc_root / "home"

        accounts_fd = _open_or_create_dir_fd(
            self.accounts_root, mode=0o700, uid=self.uid
        )
        acc_fd = None
        home_fd = None
        gemini_fd = None
        cli_fd = None
        work_fd = None
        try:
            acc_fd = _open_or_create_child_dir_fd(
                accounts_fd, env_id, mode=0o700, uid=self.uid
            )
            work_fd = _open_or_create_child_dir_fd(
                acc_fd, "work", mode=0o700, uid=self.uid
            )
            home_fd = _open_or_create_child_dir_fd(
                acc_fd, "home", mode=0o700, uid=self.uid
            )
            gemini_fd = _open_or_create_child_dir_fd(
                home_fd, ".gemini", mode=0o700, uid=self.uid
            )
            cli_fd = _open_or_create_child_dir_fd(
                gemini_fd, "antigravity-cli", mode=0o700, uid=self.uid
            )
            _atomic_write_bytes_in_dir_fd(
                cli_fd,
                "settings.json",
                json.dumps(NATIVE_CLI_SETTINGS).encode("utf-8"),
                mode=0o600,
                uid=self.uid,
            )
            profile_name = env.get("profile")
            if isinstance(profile_name, str) and profile_name:
                try:
                    _check_safe_component(profile_name)
                except ValueError:
                    profile_name = None
            if profile_name:
                profile_dir = self.host.directory / env_id / profile_name
                src_uid = self.host.env_uid(env)
                cache_fd = None
                try:
                    for rel_parts in (
                        ("installation_id",),
                        ("cache", "default_project_id.txt"),
                        ("cache", "onboarding.json"),
                    ):
                        raw = _read_guest_profile_file(
                            profile_dir, rel_parts, src_uid, max_bytes=4096
                        )
                        if raw is None:
                            continue
                        if len(rel_parts) == 1:
                            _atomic_write_bytes_in_dir_fd(
                                cli_fd, rel_parts[0], raw, mode=0o600, uid=self.uid
                            )
                        else:
                            if cache_fd is None:
                                cache_fd = _open_or_create_child_dir_fd(
                                    cli_fd, "cache", mode=0o700, uid=self.uid
                                )
                            _atomic_write_bytes_in_dir_fd(
                                cache_fd, rel_parts[1], raw, mode=0o600, uid=self.uid
                            )
                finally:
                    if cache_fd is not None:
                        os.close(cache_fd)
            token_bytes = auth[1] if isinstance(auth, tuple) and len(auth) > 1 else None
            if isinstance(token_bytes, (bytes, bytearray)) and token_bytes:
                _write_runtime_token(cli_fd, token_bytes, self.uid)
        finally:
            for fd in (cli_fd, gemini_fd, home_fd, work_fd, acc_fd, accounts_fd):
                if fd is not None:
                    os.close(fd)

        install_id = env_installation_id(env)
        if install_id:
            _write_agy_installation_ids(
                home, self.uid, install_id, anchor_dir=self.accounts_root
            )
        src_computer = self.host.directory / env_id / "computer"
        if src_computer.is_dir() and not src_computer.is_symlink():
            # Stage computer identity tree as root-owned 0755/0644 (read-only to sandbox UID),
            # matching NativeAgy's --ro-bind /etc/kin-computer, with FD-level O_NOFOLLOW checks.
            _copy_computer_tree_for_uid(
                src_computer,
                acc_root / "computer",
                None,
                dst_anchor_dir=self.accounts_root,
            )
        self._sync_account_license_files(env)
        return f"/accounts/{env_id}/home", f"/accounts/{env_id}/work"

    def _sync_account_license_files(self, env):
        if getattr(self.host, "payload_mode", None) != "crag_subscription":
            return
        env_id = env["id"]
        _check_safe_component(env_id)
        accounts_fd = _open_or_create_dir_fd(
            self.accounts_root, mode=0o700, uid=self.uid
        )
        acc_fd = None
        dst_fd = None
        try:
            acc_fd = _open_or_create_child_dir_fd(
                accounts_fd, env_id, mode=0o700, uid=self.uid
            )
            dst_fd = _open_or_create_child_dir_fd(
                acc_fd, "crag-license", mode=0o700, uid=self.uid
            )
            src_dir = self.host.directory / env_id / "crag-license"
            for name in ("device.json", "registration.code"):
                src = src_dir / name
                raw = None
                try:
                    fd = os.open(src, _FILE_READ_FLAGS)
                    with os.fdopen(fd, "rb") as stream:
                        info = os.fstat(stream.fileno())
                        if stat.S_ISREG(info.st_mode) and 0 < info.st_size <= 65536:
                            data = stream.read(65537)
                            if 0 < len(data) <= 65536:
                                raw = data
                except OSError:
                    raw = None
                if raw is None:
                    try:
                        os.unlink(name, dir_fd=dst_fd)
                    except OSError:
                        pass
                    continue
                try:
                    existing_fd = os.open(name, _FILE_READ_FLAGS, dir_fd=dst_fd)
                    with os.fdopen(existing_fd, "rb") as existing_stream:
                        existing_info = os.fstat(existing_stream.fileno())
                        if (
                            stat.S_ISREG(existing_info.st_mode)
                            and existing_info.st_size == len(raw)
                            and existing_stream.read(len(raw) + 1) == raw
                        ):
                            _set_fd_owner_mode(
                                existing_stream.fileno(), mode=0o600, uid=self.uid
                            )
                            continue
                except OSError:
                    pass
                _atomic_write_bytes_in_dir_fd(
                    dst_fd, name, raw, mode=0o600, uid=self.uid
                )
        finally:
            for fd in (dst_fd, acc_fd, accounts_fd):
                if fd is not None:
                    os.close(fd)

    def sync_account_license(self, env):
        with self._lock:
            self._sync_account_license_files(env)

    def sync_account_token(self, env, token_bytes):
        if not isinstance(token_bytes, (bytes, bytearray)) or not token_bytes:
            return False
        env_id = env["id"]
        _check_safe_component(env_id)
        with self._lock:
            if env_id not in self.members:
                return False
            accounts_fd = _open_or_create_dir_fd(
                self.accounts_root, mode=0o700, uid=self.uid
            )
            acc_fd = None
            home_fd = None
            gemini_fd = None
            cli_fd = None
            try:
                acc_fd = _open_or_create_child_dir_fd(
                    accounts_fd, env_id, mode=0o700, uid=self.uid
                )
                home_fd = _open_or_create_child_dir_fd(
                    acc_fd, "home", mode=0o700, uid=self.uid
                )
                gemini_fd = _open_or_create_child_dir_fd(
                    home_fd, ".gemini", mode=0o700, uid=self.uid
                )
                cli_fd = _open_or_create_child_dir_fd(
                    gemini_fd, "antigravity-cli", mode=0o700, uid=self.uid
                )
                _write_runtime_token(cli_fd, token_bytes, self.uid)
                return True
            finally:
                for fd in (cli_fd, gemini_fd, home_fd, acc_fd, accounts_fd):
                    if fd is not None:
                        os.close(fd)

    def _account_binding_payload(self, env, proxy_url, model, *, capabilities=None):
        env_id = env["id"]
        pol = getattr(self, "policy", None) or DEFAULT_RUNTIME_POLICY
        conc = max(env_concurrency(env, self.policy), 1)
        min_warm = min(conc, pol["min_warm_slots"])
        caps = (
            normalize_capabilities_set(capabilities)
            if capabilities is not None
            else _worker_effective_capabilities(self)
        )
        host = getattr(self, "host", None)
        host_dir = getattr(host, "directory", None)
        accounts_root = getattr(self, "accounts_root", None)
        staged_computer = (accounts_root / env_id / "computer") if accounts_root is not None else None
        src_computer = (host_dir / env_id / "computer") if host_dir is not None else None
        has_profile = (
            staged_computer is not None and (staged_computer / "computer-profile.json").is_file()
        ) or (
            src_computer is not None and (src_computer / "computer-profile.json").is_file()
        )
        has_sysdir = (
            staged_computer is not None and (staged_computer / "system").is_dir()
        ) or (
            src_computer is not None and (src_computer / "system").is_dir()
        )
        payload = {
            "account_id": env_id,
            "env_id": env_id,
            "agy_home": f"/accounts/{env_id}/home",
            "work_dir": f"/accounts/{env_id}/work",
            "run_dir": f"/tmp/craggemini/acc-{env_id}",
            "proxy_id": env["proxy_id"],
            "proxy_url": proxy_url,
            "proxy_sha256": hashlib.sha256(proxy_url.encode()).hexdigest(),
            "netns_transparent_egress": False,
            "max_concurrency": conc,
            "min_warm_slots": min_warm,
            "session_idle_ttl_secs": pol["session_idle_ttl_secs"],
            "model": model,
            "agy_args": self._agy_args_for(model),
            "oauth_proxy_required": True,
            "enabled": True,
            **extract_account_rules_fields(env, pol),
            **extract_account_identity_env_fields(
                env,
                computer_profile_path=(
                    f"/accounts/{env_id}/computer/computer-profile.json"
                    if has_profile
                    else None
                ),
                computer_system_dir=(
                    f"/accounts/{env_id}/computer/system" if has_sysdir else None
                ),
            ),
        }
        if getattr(host, "payload_mode", None) == "crag_subscription":
            payload["vm_id"] = env_id
            payload["license_dir"] = f"/accounts/{env_id}/crag-license"
        return strip_unsupported_account_binding(
            payload, capabilities=caps, allow_upsert_flags=False
        )

    def _start(self, initial_members):
        shards_parent = self.directory.parent
        shards_parent.mkdir(mode=0o711, exist_ok=True)
        shards_parent.chmod(0o711)
        self.directory.mkdir(mode=0o711)
        self.directory.chmod(0o711)
        self.accounts_root.mkdir(mode=0o700)
        os.chown(self.accounts_root, self.uid, self.uid)

        short_name = f"sh-{self.shard_id}-{self.attempt[:10]}"
        self.native_dir, self._owns_native_dir = self.host._allocate_native_dir(
            self.uid, self.directory / "native", short_name
        )

        accounts_cfg = []
        default_model = NATIVE_DEFAULT_MODEL
        boot_license_env_id = None
        for member in initial_members:
            if len(member) >= 5:
                env, proxy_url, auth, model, raw_egress_opts = member[:5]
            else:
                env, proxy_url, auth, model = member[:4]
                raw_egress_opts = None
            egress_opts = normalize_egress_options(raw_egress_opts)
            egress_key = egress_fingerprint(proxy_url, egress_opts)
            self._stage_account_files(env, auth)
            effective_model = model or self.host._initial_session_model(env)
            default_model = effective_model
            # Note: CRAGGemini AccountBindingConfig enforces #[serde(deny_unknown_fields)],
            # so egress_options are tracked in host shard metadata/egress_key rather than
            # injected as unknown JSON keys into kernel.json.
            accounts_cfg.append(
                self._account_binding_payload(env, proxy_url, effective_model)
            )
            self.members[env["id"]] = {
                "proxy_id": env["proxy_id"],
                "proxy_hash": hashlib.sha256(proxy_url.encode()).digest(),
                "egress_key": egress_key,
                "egress_options": egress_opts,
                "max_concurrency": env_concurrency(env, self.policy),
                "model": effective_model,
                "identity_sig": env_identity_signature(env),
            }
            if getattr(self.host, "payload_mode", None) == "crag_subscription":
                reg = self.accounts_root / env["id"] / "crag-license" / "registration.code"
                if boot_license_env_id is None or reg.is_file():
                    if boot_license_env_id is None or not (
                        self.accounts_root / boot_license_env_id / "crag-license" / "registration.code"
                    ).is_file():
                        boot_license_env_id = env["id"]

        pol = self.policy
        kernel_vm_id = (
            boot_license_env_id
            if getattr(self.host, "payload_mode", None) == "crag_subscription"
            and boot_license_env_id
            else self.shard_id
        )
        kernel_license_dir = (
            f"/accounts/{boot_license_env_id}/crag-license"
            if getattr(self.host, "payload_mode", None) == "crag_subscription"
            and boot_license_env_id
            else "/run/kin/crag-license"
        )
        kernel_cfg = {
            "run_dir": "/tmp/craggemini",
            "internal_token": self.native_token,
            "session_id": self.attempt,
            "model": default_model,
            "agy_sha256": self.host.installed_agy_sha256(),
            "timeout_ms": pol["timeout_ms"],
            "first_byte_timeout_ms": pol["first_byte_timeout_ms"],
            "idle_timeout_ms": pol["idle_timeout_ms"],
            "queue_timeout_ms": pol["queue_timeout_ms"],
            "mcp_tool_timeout_ms": pol["mcp_tool_timeout_ms"],
            "max_queue": min(MAX_QUEUE, max(pol["max_queue"], 16)),
            "shm_request_bytes": pol["shm_request_mb"] * 1024 * 1024,
            "shm_response_bytes": pol["shm_response_mb"] * 1024 * 1024,
            "strategy": pol["strategy"],
            "max_accounts": pol["accounts_per_daemon"],
            "sticky_enabled": pol["sticky_enabled"],
            "sticky_ttl_secs": pol["sticky_ttl_secs"],
            "require_shm": pol["require_shm"],
            "circuit_failure_threshold": pol["circuit_failure_threshold"],
            "circuit_open_ms": pol["circuit_open_ms"],
            **{key: pol[key] for key in CAPABILITY_POLICY_KEYS},
            "max_live_acp_sessions_per_account": pol.get(
                "max_live_acp_sessions_per_account", pol["max_sessions_per_account"]
            ),
            "agy_bin": "/opt/agy",
            "bridge_so": "/opt/libagy_bridge.so",
            "verify_agy_sha256": True,
            "strict_unique_proxy": False,
            "require_proxy_calibration": False,
            "vm_id": kernel_vm_id,
            "license_dir": kernel_license_dir,
            "host_license_dir": "/run/kin/crag-host",
            "accounts": accounts_cfg,
        }
        strip_unsupported_kernel_policy(
            kernel_cfg,
            getattr(self.host, "payload_version", None),
            capabilities=_worker_effective_capabilities(self),
        )
        config_path = self.native_dir / "kernel.json"
        private_json(config_path, kernel_cfg)
        os.chown(config_path, self.uid, self.uid)

        license_dir = self.directory / "crag-license"
        license_dir.mkdir(mode=0o700)
        os.chown(license_dir, self.uid, self.uid)

        hostname = f"ws-{self.shard_id}"
        shard_machine_id = hashlib.sha256(
            f"vm2api-gemini-shard:{self.shard_id}".encode("utf-8")
        ).hexdigest()[:32]
        identity_files = {
            "resolv.conf": _host_resolv_conf(),
            "passwd": f"agy:x:{self.uid}:{self.uid}:Antigravity:/accounts:/bin/sh\n",
            "group": f"agy:x:{self.uid}:\n",
            "nsswitch.conf": "passwd: files\ngroup: files\nhosts: files dns\n",
            "hosts": f"127.0.0.1 localhost {hostname}\n::1 localhost\n",
            "hostname": f"{hostname}\n",
            "machine-id": f"{shard_machine_id}\n",
            "timezone": "UTC\n",
        }
        identity = []
        for name, contents in identity_files.items():
            target = self.directory / name
            target.write_text(contents, encoding="utf-8")
            target.chmod(0o644)
            identity += ["--ro-bind", str(target), "/etc/" + name]
        shard_lt_anchor = self.directory / "localtime"
        shard_lt_bytes = b""
        try:
            if _SANDBOX_UTC_ZONEINFO.is_file() and not _SANDBOX_UTC_ZONEINFO.is_symlink():
                shard_lt_bytes = _SANDBOX_UTC_ZONEINFO.read_bytes()
        except OSError:
            shard_lt_bytes = b""
        shard_lt_anchor.write_bytes(shard_lt_bytes)
        shard_lt_anchor.chmod(0o644)
        # Provide mount anchors so inner per-account craggemini bwrap overrides take effect.
        identity += [
            "--ro-bind",
            str(shard_lt_anchor),
            "/etc/localtime",
            "--dir",
            "/var",
            "--dir",
            "/var/lib",
            "--dir",
            "/var/lib/dbus",
            "--ro-bind",
            str(self.directory / "machine-id"),
            "/var/lib/dbus/machine-id",
            "--dir",
            "/etc/kin-dmi",
            "--dir",
            "/etc/kin-hardware",
            "--dir",
            "/sys",
            "--dir",
            "/sys/class",
            "--dir",
            "/sys/class/dmi",
            "--dir",
            "/sys/class/dmi/id",
        ]

        crag_mounts = [
            "--dir",
            "/run",
            "--dir",
            "/run/kin",
            "--dir",
            "/run/kin/crag-license",
            "--bind",
            str(license_dir),
            "/run/kin/crag-license",
        ]
        if self.host.crag_host_dir is not None and self.host.crag_host_dir.is_dir():
            crag_mounts.extend(
                [
                    "--dir",
                    "/run/kin/crag-host",
                    "--ro-bind",
                    str(self.host.crag_host_dir),
                    "/run/kin/crag-host",
                ]
            )
        if self.host.payload_mode == "crag_subscription":
            crag_mounts.extend(
                [
                    "--ro-bind",
                    str(self.host.payload / "craggemini.payload.enc"),
                    "/opt/craggemini.payload.enc",
                    "--ro-bind",
                    str(self.host.payload / "manifest.json"),
                    "/opt/manifest.json",
                    "--ro-bind",
                    str(self.host.payload / "crag-license-public.pem"),
                    "/opt/crag-license-public.pem",
                ]
            )
        self._pg_relay = _attach_pg_passthrough(
            self.host,
            self.uid,
            self.native_dir,
            crag_mounts,
            scope_id=f"shard:{self.shard_id}",
        )

        bwrap_bin = resolve_bwrap_argv0(host_root=active_host_root())
        argv = [
            "setpriv",
            "--reuid",
            str(self.uid),
            "--regid",
            str(self.uid),
            "--clear-groups",
            "--no-new-privs",
            "--inh-caps=-all",
            "--ambient-caps=-all",
            "--bounding-set=-all",
            bwrap_bin,
            "--unshare-pid",
            "--unshare-ipc",
            "--unshare-uts",
            "--unshare-cgroup-try",
            "--hostname",
            hostname,
            "--die-with-parent",
            "--clearenv",
            "--ro-bind",
            "/usr",
            "/usr",
            "--ro-bind-try",
            "/lib",
            "/lib",
            "--ro-bind-try",
            "/lib64",
            "/lib64",
            "--ro-bind-try",
            "/bin",
            "/bin",
            *_sandbox_nested_bwrap_args(bwrap_bin),
            *_sandbox_ca_cert_mounts(),
            *identity,
            *crag_mounts,
            "--ro-bind",
            str(self.host.payload / "agy"),
            "/opt/agy",
            "--ro-bind",
            str(self.host.payload / "craggemini"),
            "/opt/craggemini",
            "--ro-bind",
            str(self.host.payload / "libagy_bridge.so"),
            "/opt/libagy_bridge.so",
            "--dir",
            "/accounts",
            "--bind",
            str(self.accounts_root),
            "/accounts",
            "--dev",
            "/dev",
            "--proc",
            "/proc",
            "--size",
            str(SANDBOX_TMPFS_MAX_BYTES),
            "--tmpfs",
            "/tmp",
            "--dir",
            "/tmp/craggemini",
            "--bind",
            str(self.native_dir),
            "/tmp/craggemini",
            "--setenv",
            "PATH",
            "/usr/bin:/bin",
            "--setenv",
            "TERM",
            "xterm-256color",
            "--setenv",
            "LANG",
            "C.UTF-8",
            "--setenv",
            "AGY_CLI_DISABLE_AUTO_UPDATE",
            "true",
            "--setenv",
            "CRAGGEMINI_SESSION_ID",
            self.attempt,
            "--ro-bind",
            str(NATIVE_MODULE),
            "/opt/gemini_host_native.py",
            "--",
            "/usr/bin/python3",
            "-I",
            "/opt/gemini_host_native.py",
            "--launch-native",
            "/opt/agy",
        ]
        spawn = getattr(self.host, "spawn", lambda fn: fn())
        try:
            self.process = spawn(
                lambda: subprocess.Popen(
                    argv,
                    env=SYSTEM_ENV,
                    stdin=subprocess.DEVNULL,
                    stdout=subprocess.DEVNULL,
                    stderr=subprocess.DEVNULL,
                    start_new_session=True,
                )
            )
        except BaseException:
            if getattr(self, "_pg_relay", None) is not None:
                self._pg_relay.close()
                self._pg_relay = None
            if isinstance(sys.exc_info()[1], OSError):
                raise Failure(503, "gemini_native_worker_unavailable") from None
            raise

    def is_alive(self):
        process = self.process
        return process is not None and process.poll() is None

    def probe_health(self, timeout):
        return native_module().worker_status(self.socket_path, self.native_token, timeout=timeout)

    def health(self, timeout=0.5):
        if not self.is_alive():
            self._last_health = None
            self._health_failures = SHARD_HEALTH_FAIL_THRESHOLD
            return None
        status = self.probe_health(timeout)
        record_worker_health(self, status)
        return status

    def is_severely_unhealthy(self):
        if not self.is_alive():
            return True
        if isinstance(self._last_health, dict):
            if self._last_health.get("needs_recovery") is True:
                return True
            if self._last_health.get("ok") is False:
                return True
        return self._health_failures >= SHARD_HEALTH_FAIL_THRESHOLD

    def apply_policy(self, policy):
        with self._lock:
            self.policy = normalize_runtime_policy(
                policy, base=getattr(self, "policy", None)
            )
            if not self.is_alive():
                return False
            host = getattr(self, "host", None)
            caps = _worker_effective_capabilities(self, host=host)
            ver = getattr(host, "payload_version", None)
            patch = runtime_policy_to_kernel_patch(
                self.policy, capabilities=caps, version=ver
            )
            if patch:
                status, _ = native_module().worker_json_request(
                    self.socket_path, self.native_token, "PUT", "/internal/v1/policy", patch
                )
                if status != 200:
                    return False
            all_ok = True
            for env_id, meta in list(self.members.items()):
                conc = max(int(meta.get("max_concurrency") or 1), 1)
                scale_status, _ = native_module().worker_json_request(
                    self.socket_path,
                    self.native_token,
                    "POST",
                    f"/internal/v1/accounts/{env_id}/scale",
                    {
                        "runnable_slots": conc,
                        "max_concurrency": conc,
                        "min_warm_slots": min(conc, self.policy["min_warm_slots"]),
                        "idle_ttl_secs": self.policy["session_idle_ttl_secs"],
                    },
                    timeout=5.0,
                )
                if scale_status != 200:
                    all_ok = False
            return all_ok

    def sync_account(self, env, proxy_url, auth, model=None, *, egress_options=None):
        with self._lock:
            if not self.is_alive():
                raise Failure(503, "gemini_native_worker_unavailable")
            env_id = env["id"]
            proxy_hash = hashlib.sha256(proxy_url.encode()).digest()
            egress_opts = normalize_egress_options(egress_options)
            egress_key = egress_fingerprint(proxy_url, egress_opts)
            desired_conc = env_concurrency(env, self.policy)
            effective_model = model or self.host._initial_session_model(env)
            self._stage_account_files(env, auth)
            existing = self.members.get(env_id)
            desired_identity_sig = env_identity_signature(env)
            if existing is None or (
                "identity_sig" in existing
                and existing.get("identity_sig") != desired_identity_sig
            ):
                caps = _worker_effective_capabilities(self)
                payload = self._account_binding_payload(
                    env, proxy_url, effective_model, capabilities=caps
                )
                payload["auto_calibrate"] = False
                strip_unsupported_account_binding(
                    payload, capabilities=caps, allow_upsert_flags=True
                )
                status, _ = native_module().worker_json_request(
                    self.socket_path,
                    self.native_token,
                    "POST",
                    "/internal/v1/accounts",
                    payload,
                    timeout=10.0,
                )
                if status != 200:
                    raise Failure(503, "gemini_native_worker_unavailable")
                self.members[env_id] = {
                    "proxy_id": env["proxy_id"],
                    "proxy_hash": proxy_hash,
                    "egress_key": egress_key,
                    "egress_options": egress_opts,
                    "max_concurrency": desired_conc,
                    "model": effective_model,
                    "identity_sig": desired_identity_sig,
                }
                return True
            existing_egress_key = existing.get("egress_key", existing["proxy_hash"])
            if existing["proxy_id"] != env["proxy_id"] or not secrets.compare_digest(
                existing_egress_key, egress_key
            ):
                status, _ = native_module().worker_json_request(
                    self.socket_path,
                    self.native_token,
                    "POST",
                    f"/internal/v1/accounts/{env_id}/proxy",
                    {
                        "proxy_id": env["proxy_id"],
                        "proxy_url": proxy_url,
                        "proxy_sha256": hashlib.sha256(proxy_url.encode()).hexdigest(),
                        "auto_calibrate": False,
                    },
                    timeout=10.0,
                )
                if status != 200:
                    raise Failure(503, "gemini_native_worker_unavailable")
                existing["proxy_id"] = env["proxy_id"]
                existing["proxy_hash"] = proxy_hash
                existing["egress_key"] = egress_key
                existing["egress_options"] = egress_opts
            if existing["max_concurrency"] != desired_conc:
                status, _ = native_module().worker_json_request(
                    self.socket_path,
                    self.native_token,
                    "POST",
                    f"/internal/v1/accounts/{env_id}/scale",
                    {
                        "runnable_slots": desired_conc,
                        "max_concurrency": desired_conc,
                        "min_warm_slots": min(
                            desired_conc, self.policy["min_warm_slots"]
                        ),
                        "idle_ttl_secs": self.policy["session_idle_ttl_secs"],
                    },
                    timeout=10.0,
                )
                if status == 200:
                    existing["max_concurrency"] = desired_conc
            return True

    def remove_account(self, env_id):
        with self._lock:
            self.members.pop(env_id, None)
            if self.is_alive():
                native_module().worker_json_request(
                    self.socket_path,
                    self.native_token,
                    "DELETE",
                    f"/internal/v1/accounts/{env_id}",
                    timeout=5.0,
                )
            _safe_remove_entry_under_dir(self.accounts_root, env_id)

    def account_lifecycle(self, env_id, action):
        if action not in LIFECYCLE_ACTIONS or not self.is_alive():
            return None
        status, data = native_module().worker_json_request(
            self.socket_path,
            self.native_token,
            "POST",
            f"/internal/v1/accounts/{env_id}/lifecycle",
            {"action": action},
            timeout=10.0,
        )
        return data if status == 200 else None

    def read_exit_detail(self):
        if self.native_dir is None:
            return None
        return native_module().read_launcher_exit_detail(self.native_dir, self.uid)

    def early_exit_code(self):
        return native_module().launcher_exit_code(self.read_exit_detail())

    _supports_turn_handle = True

    def open_stream(
        self,
        env_id,
        request_id,
        body_obj,
        *,
        model=None,
        gateway_policy=None,
        restart_resume=False,
        wire_protocol=None,
        provider_result=False,
        session_reset=False,
        conversation_id=None,
        turn_handle=None,
    ):
        native_mod = native_module()
        if not self.is_alive():
            raise native_mod.launcher_exit_failure(self.read_exit_detail())
        self.last_used = time.monotonic()
        effective_model = model or NATIVE_DEFAULT_MODEL
        skip_probe = bool(
            getattr(self, "_ever_ready", False)
            and self.is_alive()
            and not self.is_severely_unhealthy()
        )
        stream = native_mod.open_worker_stream(
            self.socket_path,
            self.native_token,
            effective_model,
            request_id,
            body_obj,
            startup_timeout=45,
            gateway_policy=gateway_policy,
            restart_resume=restart_resume,
            wire_protocol=wire_protocol,
            provider_result=provider_result,
            session_reset=session_reset,
            conversation_id=conversation_id,
            account_id=env_id,
            is_alive=self.is_alive,
            exit_reader=self.read_exit_detail,
            skip_ready_probe=skip_probe,
            turn_handle=turn_handle,
        )
        self._ever_ready = True
        self._health_failures = 0
        self.host._expose_direct_socket(self)
        return stream

    def cancel_turn(self, env_id, request_id):
        try:
            return native_module().cancel_worker_request(
                self.socket_path, self.native_token, request_id, account_id=env_id
            )
        except OSError:
            return False

    def status_view(self, fault_meta=None):
        health = self.health(timeout=0.35) if self.is_alive() else None
        pool = health.get("pool") if isinstance(health, dict) and isinstance(health.get("pool"), dict) else {}
        return {
            "shard_id": self.shard_id,
            "kind": "shard",
            "alive": self.is_alive(),
            "ready": bool(isinstance(health, dict) and health.get("ready") is True),
            "pid": self.process.pid if self.process is not None else None,
            "started_at": self.started_at,
            "capacity": self.policy["accounts_per_daemon"],
            "account_count": len(self.members),
            "account_ids": sorted(self.members.keys()),
            "active_slots": pool_slot_count(pool, "active_slots"),
            "idle_slots": pool_slot_count(pool, "idle_slots"),
            "total_slots": pool_slot_count(pool, "slots"),
            "circuit_open_accounts": int(pool.get("circuit_open_accounts") or 0),
            "shm_enabled": bool(self.policy.get("require_shm", True)),
            "shm_ring_stats": pool.get("shm_ring_stats") or None,
            "pg_accel": _sanitize_pg_accel_telemetry(pool.get("pg_accel")),
            "policy": pool.get("policy") or runtime_policy_to_kernel_patch(
                self.policy, capabilities=_worker_effective_capabilities(self)
            ),
            "accounts": pool.get("accounts") if isinstance(pool.get("accounts"), list) else [],
            "fault_isolated": bool(fault_meta and fault_meta.get("isolated")),
            "restart_count": int(fault_meta.get("restarts", 0)) if fault_meta else 0,
        }

    def close(self):
        with self._lock:
            try:
                if self.process is not None:
                    NativeAgy._stop_process_group(self.process)
                    self.process = None
                    outcome = self.read_exit_detail()
                    if outcome is not None:
                        child, status, reason = outcome
                        kind = "exit_code" if status >= 0 else "signal"
                        reason_text = f" reason={reason}" if reason else ""
                        print(
                            f"Gemini native shard={self.shard_id} child={child} {kind}={abs(status)}{reason_text}",
                            file=sys.stderr,
                        )
            finally:
                try:
                    if getattr(self, "_pg_relay", None) is not None:
                        self._pg_relay.close()
                        self._pg_relay = None
                finally:
                    try:
                        if getattr(self, "_owns_native_dir", False) and self.native_dir is not None:
                            shutil.rmtree(self.native_dir, ignore_errors=True)
                            self._owns_native_dir = False
                    finally:
                        if self.directory.exists():
                            shutil.rmtree(self.directory, ignore_errors=True)


class ResidentTestChatRun:
    """Runs a panel test-chat turn directly on the resident NativeSession without restarting it."""

    def __init__(self, session, model, prompt, credentials):
        self.session = session
        self.model = model
        self._request_id = f"test-{secrets.token_hex(12)}"
        self._done = False
        invocation_request = {
            "socket": session.socket_path,
            "token": session.native_token,
            "model": model,
            "request_id": self._request_id,
            "prompt": prompt,
        }
        session_uid = getattr(session, "uid", None)
        if type(session_uid) is int and session_uid >= 0:
            invocation_request["launcher_uid"] = session_uid
        self._invocation = native_module().NativeInvocation(
            invocation_request,
            secrets=credentials,
        )

    def poll(self):
        diagnostic = session_diagnostic(self.session, include_advisory=False)
        if diagnostic is not None:
            self._done = True
            diag_url = _safe_error_action_url(
                native_module().poll_diagnostic_url(
                    getattr(self.session, "native_diagnostic", None), final=True
                )
            )
            return {
                "state": "failed",
                "text": "",
                "error": {
                    "code": diagnostic,
                    **_action_url_fields(diag_url),
                },
            }
        result = self._invocation.poll()
        if result["state"] != "running":
            self._done = True
            self.session.last_used = time.monotonic()
            if result["state"] == "completed":
                diag = getattr(self.session, "native_diagnostic", None)
                if diag is not None and hasattr(diag, "clear_advisory"):
                    diag.clear_advisory()
            elif result["state"] == "failed" and self.session.native_diagnostic is not None:
                final_diag = self.session.native_diagnostic.poll(final=True)
                if final_diag is not None:
                    diag_url = _safe_error_action_url(
                        native_module().poll_diagnostic_url(
                            self.session.native_diagnostic, final=True
                        )
                    )
                    return {
                        "state": "failed",
                        "text": "",
                        "error": {
                            "code": final_diag,
                            **_action_url_fields(diag_url),
                        },
                    }
            return result
        if not self.session.is_alive():
            self._done = True
            code = (
                self.session.early_exit_code()
                if hasattr(self.session, "early_exit_code")
                else "gemini_native_worker_unavailable"
            )
            return {
                "state": "failed",
                "text": "",
                "error": {"code": code},
            }
        return result

    def close(self):
        try:
            if not self._done:
                self.session.cancel_turn(self._request_id)
        finally:
            if self._invocation is not None:
                self._invocation.close()
                self._invocation = None


DISPLAY_OSC8 = re.compile(r"\x1b\]8;[^\x07\x1b]*(?:\x07|\x1b\\|\x9c)")
DISPLAY_CONTROL = re.compile(DISPLAY_CSI.pattern + r"|\x1b\]8;[^\x07\x1b]*(?:\x07|\x1b\\|\x9c)")


class Display:
    def __init__(self):
        self.decode = codecs.getincrementaldecoder("utf-8")("ignore")
        self.state = "text"
        self.csi = ""
        self.osc = ""
        self.tail = ""

    def screen(self, raw, credentials, startup_replies=None, *, allow_oauth=False):
        out = []
        for char in self.decode.decode(raw):
            if self.state == "osc-check":
                if char == "8":
                    self.osc += char
                    self.state = "osc8"
                elif char in "\x07\x9c":
                    self.osc = ""
                    self.state = "text"
                elif char == "\x1b":
                    self.osc = ""
                    self.state = "string-escape"
                else:
                    self.osc = ""
                    self.state = "string"
            elif self.state == "osc8":
                self.osc += char
                if char in "\x07\x9c" or (char == "\\" and self.osc.endswith("\x1b\\")):
                    out.append(self.osc)
                    self.osc = ""
                    self.state = "text"
                elif len(self.osc) > 4200:
                    self.osc = ""
                    self.state = "string"
            elif self.state in ("string", "string-escape"):
                if char in "\x07\x9c" or self.state == "string-escape" and char == "\\":
                    self.state = "text"
                else:
                    self.state = "string-escape" if char == "\x1b" else "string"
            elif self.state == "escape":
                if char == "[":
                    self.csi = "\x1b["
                    self.state = "csi"
                elif char == "]" and allow_oauth:
                    self.osc = "\x1b]"
                    self.state = "osc-check"
                elif char in "]P_^X":
                    self.state = "string"
                else:
                    self.state = "escape" if char == "\x1b" else "text"
            elif self.state == "csi":
                if "@" <= char <= "~":
                    command = self.csi + char
                    if startup_replies is not None and command in STARTUP_DA:
                        reply = startup_replies.pop(command, b"")
                        if reply:
                            startup_replies[None] += reply
                    elif self.csi and DISPLAY_CSI.fullmatch(command):
                        out.append(command)
                    self.state = "text"
                elif char == "\x1b":
                    self.state = "escape"
                elif self.csi and len(self.csi) < 64:
                    self.csi += char
                else:
                    self.csi = ""
            elif char in "\x90\x98\x9d\x9e\x9f":
                self.state = "string"
            elif char == "\x1b":
                self.state = "escape"
            elif char in "\r\n\t\b" or char >= " " and not "\x7f" <= char <= "\x9f":
                out.append(char)

        text = self.tail + "".join(out)
        plain = DISPLAY_CONTROL.sub("", text)
        keep = 0
        markers = credentials if allow_oauth else (credentials + OAUTH_OUTPUT)
        if not allow_oauth and startup_replies is not None:
            # After startup the same menu text can come from a prompt or model.
            markers += (OAUTH_MENU,)
        for marker in markers:
            if marker in plain:
                raise Failure(409, TERMINAL_OAUTH if marker == OAUTH_MENU else None)
            # Hold potential fragments across PTY reads and ANSI styling.
            start = max(0, len(plain) - len(marker) + 1)
            while True:
                pos = plain.find(marker[0], start)
                if pos < 0 or len(plain) - pos <= keep:
                    break
                if marker.startswith(plain[pos:]):
                    keep = len(plain) - pos
                    break
                start = pos + 1
        split = len(text)
        if keep:
            split = len(plain) - keep
            for match in DISPLAY_CONTROL.finditer(text):
                if match.start() > split:
                    break
                split += len(match[0])
        self.tail = text[split:]
        if len(self.tail) > TERMINAL_READ:
            raise Failure(409)
        return text[:split].encode("utf-8")


def terminal_size(body, required=False):
    if not required and "cols" not in body and "rows" not in body:
        return None
    cols, rows = body.get("cols"), body.get("rows")
    if (
        type(cols) is not int
        or type(rows) is not int
        or not (10 <= cols <= 500 and 5 <= rows <= 200)
    ):
        raise Failure(400)
    return cols, rows


class Terminal(Agy):
    def __init__(
        self,
        host,
        environment,
        proxy_url,
        profile,
        size,
        session_id,
        credentials=(),
        *,
        egress_options=None,
        login=False,
    ):
        self.session_id = session_id
        self.size = size
        self.login = bool(login)
        self.use_terminal_exec = True
        self.login_committed = False
        self._token_seen_at = None
        self._oauth_menu_selected = False
        self._plain_tail = ""
        self._eof = False
        self._dead_since = None
        self.display = Display()
        self.input = bytearray()
        self.output = bytearray()
        self.credentials = tuple(credentials or ())
        super().__init__(host, environment, proxy_url, profile, size, egress_options=egress_options)
        try:
            self.await_start()
        except BaseException:
            self.close()
            raise
        self.deadline = time.monotonic() + (AUTH_TTL if self.login else TERMINAL_TTL)

    @staticmethod
    def _format_exit_reason(exit_status):
        if not isinstance(exit_status, dict):
            return None
        if "exit_code" in exit_status:
            return f"exit_code={exit_status['exit_code']}"
        if "signal" in exit_status:
            return f"signal={exit_status['signal']}"
        return None

    def _wait_exit_status(self, timeout=0.2):
        status = self.poll_exit_status()
        if status is not None or not self.pid:
            return status
        deadline = time.monotonic() + timeout
        while time.monotonic() < deadline:
            time.sleep(0.01)
            status = self.poll_exit_status()
            if status is not None:
                return status
        return None

    def _classify_early_exit(self, exit_status):
        reason = self._format_exit_reason(exit_status) or "exited"
        probe = getattr(self.host, "probe_sandbox", None)
        sandbox_issue = probe(force=True) if callable(probe) else None
        if sandbox_issue in SANDBOX_ERROR_CODES:
            return Failure(503, sandbox_issue, stage="sandbox_denied", reason=reason)
        return Failure(503, stage="cli_early_exit", reason=reason)

    def _maybe_select_oauth_menu(self, rendered_bytes):
        if not self.login or self._oauth_menu_selected or not rendered_bytes:
            return
        plain = DISPLAY_CONTROL.sub("", rendered_bytes.decode("utf-8", errors="ignore"))
        self._plain_tail = (self._plain_tail + plain)[-2048:]
        if OAUTH_MENU in self._plain_tail:
            self.input += b"\r"
            self._oauth_menu_selected = True
            self.flush_input()

    def _project_cache_ready(self):
        cache_file = (
            self.directory
            / "home"
            / ".gemini"
            / "antigravity-cli"
            / "cache"
            / "default_project_id.txt"
        )
        try:
            fd = os.open(cache_file, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK)
            with os.fdopen(fd, "rb") as stream:
                info = os.fstat(stream.fileno())
                if not stat.S_ISREG(info.st_mode) or info.st_uid != self.uid:
                    return False
                return info.st_size <= 256 and project_id_of(stream.read(256).decode("utf-8")) is not None
        except (OSError, UnicodeDecodeError):
            return False

    def login_ready(self):
        if not self.login or self.login_committed:
            return False
        current = profile_secrets(self.directory, self.uid)
        if not current:
            self._token_seen_at = None
            return False
        self.credentials = tuple(dict.fromkeys(current + self.credentials))[:12]
        now_mono = time.monotonic()
        if self._token_seen_at is None:
            self._token_seen_at = now_mono
        elapsed = now_mono - self._token_seen_at
        return (
            self._eof
            or not self.alive()
            or elapsed >= AUTH_SETTLE_SECONDS
            or (elapsed >= AUTH_MIN_SETTLE_SECONDS and self._project_cache_ready())
        )

    def await_start(self):
        deadline = time.monotonic() + 8
        startup_replies = {**STARTUP_DA, None: b""}
        painted = False
        ready_at = None
        pending = b""
        while time.monotonic() < deadline:
            if not self.alive():
                if self.login:
                    raise self._classify_early_exit(self._wait_exit_status(0.2))
                raise Failure(503)
            self.flush_input()
            if ready_at is not None and painted and time.monotonic() >= ready_at:
                return
            if len(self.output) >= TERMINAL_READ:
                time.sleep(0.05)
                continue
            if not select.select([self.terminal], [], [], 0.05)[0]:
                continue
            try:
                raw = os.read(self.terminal, 4096)
            except BlockingIOError:
                continue
            except OSError as err:
                if err.errno == errno.EIO:
                    raw = b""
                else:
                    raise
            if not raw:
                if self.login:
                    raise self._classify_early_exit(self._wait_exit_status(0.2))
                raise Failure(503)
            if ready_at is None:
                pending += raw
                _, match, raw = pending.partition(CLI_MARKER)
                if not match:
                    pending = pending[-len(CLI_MARKER) :]
                    continue
                # Catch exec/loader failures immediately after sandbox setup.
                ready_at = time.monotonic() + 0.5
            rendered = self.display.screen(
                raw, self.credentials, startup_replies, allow_oauth=self.login
            )
            self.input += startup_replies[None]
            startup_replies[None] = b""
            self._maybe_select_oauth_menu(rendered)
            painted = painted or bool(
                DISPLAY_CONTROL.sub("", rendered.decode("utf-8")).strip()
            )
            self.output += rendered
        if self.login:
            exit_status = self.poll_exit_status()
            if exit_status is not None or not self.alive():
                raise self._classify_early_exit(exit_status)
            raise Failure(503, stage="challenge_wait", reason="timeout")
        raise Failure(503)

    def live_profile(self):
        if self.login:
            current = profile_secrets(self.directory, self.uid)
            if current:
                self.credentials = tuple(dict.fromkeys(current + self.credentials))[:12]
            return not self.login_committed
        current = profile_secrets(self.profile, self.uid)
        if not current:
            return False
        # Keep prior credential generations while filtering buffered PTY output.
        self.credentials = tuple(dict.fromkeys(current + self.credentials))[:12]
        return True

    def relay(self, new_input, size):
        if not self.login and (not self.alive() or not self.live_profile()):
            raise Failure(409)
        if self.login and not self.live_profile():
            raise Failure(409)
        if self.login and not self.alive() and getattr(self, "_dead_since", None) is None:
            self._dead_since = time.monotonic()
        if len(self.input) + len(new_input) > TERMINAL_INPUT * 4:
            raise Failure(429, "gemini_terminal_conflict")
        if size and size != self.size and not self._eof and self.terminal is not None:
            fcntl.ioctl(
                self.terminal,
                termios.TIOCSWINSZ,
                struct.pack("HHHH", size[1], size[0], 0, 0),
            )
            self.size = size
            self.deadline = time.monotonic() + (AUTH_TTL if self.login else TERMINAL_TTL)
        if new_input and not self._eof:
            self.input += new_input
            self.deadline = time.monotonic() + (AUTH_TTL if self.login else TERMINAL_TTL)
        if not self._eof:
            self.flush_input()
        if not self._eof and len(self.output) < TERMINAL_READ:
            try:
                raw = os.read(self.terminal, TERMINAL_READ)
            except BlockingIOError:
                raw = None
            except OSError as err:
                if err.errno == errno.EIO:
                    raw = b""
                else:
                    raise
            if raw == b"":
                self._eof = True
            if raw:
                rendered = self.display.screen(
                    raw, self.credentials, allow_oauth=self.login
                )
                self._maybe_select_oauth_menu(rendered)
                self.output += rendered
        if self._eof and not self.output and not (self.login and profile_secrets(self.directory, self.uid)):
            raise Failure(409)
        chunk = self.output[:TERMINAL_READ]
        del self.output[:TERMINAL_READ]
        return base64.b64encode(chunk).decode("ascii")

    def flush_input(self):
        if self.input and not self._eof and self.terminal is not None:
            try:
                del self.input[: os.write(self.terminal, self.input)]
            except BlockingIOError:
                pass
            except OSError as err:
                if err.errno != errno.EIO:
                    raise
                self._eof = True


class Host:
    def __init__(self, args):
        self.directory = args.state
        self.payload = args.payload
        self.payload_source = args.payload_source
        self.public_key = args.public_key
        self.default_public_key = args.default_public_key
        self.default_release = args.default_release_verifier
        self.manual_release = args.release_verifier or MANUAL_RELEASE
        self.manual_release_optional = args.release_verifier is None
        self.activation = self.directory / "release-activation.json"
        self.verified_payload = None
        self.payload_version = None
        self.payload_state = "not_configured"
        self.payload_mode = "legacy_release"
        self.payload_issue = None
        self.crag_host_dir = getattr(args, "crag_host_dir", None)
        self.socket_path = getattr(args, "socket", None)
        self.gateway_group = getattr(args, "gateway_group", None)
        self.gateway_gid = None
        if isinstance(self.gateway_group, str) and self.gateway_group:
            try:
                self.gateway_gid = grp.getgrnam(self.gateway_group).gr_gid
            except KeyError:
                self.gateway_gid = None
        self.egress = args.egress
        self.uid_base = args.uid_base
        self.egress_uid = args.uid_base + MAX_NETNS_SLOTS
        self.state_file = self.directory / "environments.json"
        self.policy_file = self.directory / "runtime-policy.json"
        self.lock = threading.RLock()
        self._admission_lock = threading.Lock()
        self._spawner = _Spawner()
        self.terminals = {}
        self.runs = {}
        self.native_sessions = {}
        self.daemon_shards = {}
        self._shard_locks = {}
        self._shard_faults = {}
        self._account_shard_map = {}
        self._session_locks = {}
        self._retiring_native = set()
        self._slot_networks = {}
        self._network_lease_lock = threading.Lock()
        self._sandbox_probe_lock = threading.Lock()
        self._sandbox_probe_cache = None
        self._runtime_proxies = {}
        self._egress_ip_observations = {}
        self._warm_backoff = {}
        self._warming = set()
        self._token_refreshing = set()
        self._account_refreshing = set()
        self._token_refresh_backoff = {}
        self.active_infers = {}
        self.last_inference = {}
        self._maintenance_draining = False
        self._admission_change = None
        self._active_ops = 0
        self.runtime_policy = self._load_runtime_policy()
        self.network_scope = os.stat("/proc/self/ns/net").st_ino
        self.environments = (
            json.loads(self.state_file.read_bytes()) if self.state_file.exists() else {}
        )
        _ensure_traversable_dir(self.directory)
        if (
            not isinstance(self.environments, dict)
            or len(self.environments) > MAX_ENVIRONMENTS
        ):
            raise RuntimeError("invalid Gemini host state")
        changed = False
        slots = set()
        for identifier, env in self.environments.items():
            if (
                not re.fullmatch(r"gemini-[0-9a-f]{24}", identifier)
                or env["id"] != identifier
            ):
                raise RuntimeError("invalid Gemini environment identity")
            slot = env["slot"]
            profile = env.get("profile")
            if (
                type(slot) is not int
                or not 0 <= slot < MAX_ENVIRONMENTS
                or slot in slots
                or (profile is not None and not re.fullmatch(r"[a-f0-9]{32}", profile))
            ):
                raise RuntimeError("invalid Gemini environment slot or profile")
            slots.add(slot)
            generation = env.get("business_evidence_generation")
            if not isinstance(generation, str) or not ATTEMPT.fullmatch(generation):
                # Migrate once; the persisted epoch survives process restarts.
                env["business_evidence_generation"] = secrets.token_hex(16)
                changed = True
            if env["auth_state"] == "authorizing":
                env["auth_state"] = "reauth_required"
                self.touch_environment(env)
                changed = True
            onboarding = env.get("onboarding")
            if isinstance(onboarding, dict) and onboarding.get("status") == "running":
                # A step (or a login terminal) that was in flight when the host stopped never
                # finished; it fails as interrupted and can be retried from that step.
                step_name = onboarding.get("current_step")
                step = (onboarding.get("steps") or {}).get(step_name)
                if isinstance(step, dict):
                    step.update(
                        status="failed",
                        finished_at=now(),
                        error_code="gemini_onboarding_interrupted",
                        error_message="宿主服务重启，接入流程中断，请从失败步骤重试",
                    )
                onboarding.update(status="failed", updated_at=now())
                changed = True
            env_dir = self.directory / identifier
            if env_dir.exists():
                check_root_owned(env_dir)
                self._heal_env_dir_perms(env)
                self.recover_network(env_dir, slot)
                for stale in env_dir.iterdir():
                    name = (
                        stale.name[9:]
                        if stale.name.startswith("terminal-")
                        else stale.name
                    )
                    if (
                        stale.name != profile
                        and (
                            ATTEMPT.fullmatch(name)
                            or re.fullmatch(r"\.net-[a-f0-9]{16}", stale.name)
                        )
                    ):
                        check_root_owned(stale)
                        if stale.is_dir():
                            shutil.rmtree(stale)
        if changed:
            self.save()
        if NATIVE_RUNTIME_ROOT.exists():
            try:
                check_root_owned(NATIVE_RUNTIME_ROOT)
                os.chmod(NATIVE_RUNTIME_ROOT, 0o711)
                for stale in NATIVE_RUNTIME_ROOT.iterdir():
                    if stale.is_dir() and (
                        re.fullmatch(r"s[0-9]+-[a-f0-9]{8,16}", stale.name)
                        or re.fullmatch(r"sh-shard-[0-9]+-[a-f0-9]{8,16}", stale.name)
                    ):
                        shutil.rmtree(stale, ignore_errors=True)
            except (OSError, RuntimeError):
                pass
        direct_root = self._direct_runtime_root()
        if direct_root is not None and direct_root.exists():
            try:
                check_root_owned(direct_root)
                os.chmod(direct_root, 0o711)
                for stale in direct_root.iterdir():
                    if stale.is_dir() and (
                        re.fullmatch(r"s[0-9]+-[a-f0-9]{8,16}", stale.name)
                        or re.fullmatch(r"sh-shard-[0-9]+-[a-f0-9]{8,16}", stale.name)
                    ):
                        shutil.rmtree(stale, ignore_errors=True)
            except (OSError, RuntimeError):
                pass
        stale_shards = self.directory / "_shards"
        if stale_shards.is_dir():
            try:
                check_root_owned(stale_shards)
                shutil.rmtree(stale_shards, ignore_errors=True)
            except (OSError, RuntimeError):
                pass
        self.inspect_payload()
        if self.payload_mode == "crag_subscription" and self.environments:
            boot_envs = [dict(e) for e in self.environments.values()]
            threading.Thread(
                target=self._prewarm_license_cache_unlocked,
                args=(boot_envs,),
                kwargs={"allow_swr": False},
                name="gemini-license-boot-prewarm",
                daemon=True,
            ).start()

    def env_uid(self, env):
        return self.uid_base + (env["slot"] % MAX_NETNS_SLOTS)

    def _direct_runtime_root(self):
        sock = getattr(self, "socket_path", None)
        if isinstance(sock, Path):
            return sock.parent / "d"
        return None

    def _allocate_native_dir(self, uid, fallback_candidate, short_name):
        direct_root = self._direct_runtime_root()
        gateway_gid = getattr(self, "gateway_gid", None)
        if (
            direct_root is not None
            and gateway_gid is not None
            and os.geteuid() == 0
            and len(str(direct_root / short_name / "kernel.sock").encode("utf-8")) <= 96
        ):
            # 0o711 lets both gateway_gid and unprivileged bwrap worker UIDs traverse
            # direct_root without listing sibling directories; native_dir starts as
            # 0o700 (uid:uid) so craggemini Config::validate() accepts run_dir, then
            # _expose_direct_socket() opens 0o710 (uid:gateway_gid) once ready.
            direct_root.mkdir(mode=0o711, exist_ok=True)
            os.chown(direct_root, 0, gateway_gid)
            os.chmod(direct_root, 0o711)
            check_root_owned(direct_root)
            native_dir = direct_root / short_name
            native_dir.mkdir(mode=0o700)
            os.chown(native_dir, uid, uid)
            os.chmod(native_dir, 0o700)
            return native_dir, True
        if len(str(fallback_candidate / "kernel.sock").encode("utf-8")) > 96:
            NATIVE_RUNTIME_ROOT.mkdir(mode=0o711, exist_ok=True)
            os.chmod(NATIVE_RUNTIME_ROOT, 0o711)
            check_root_owned(NATIVE_RUNTIME_ROOT)
            native_dir = NATIVE_RUNTIME_ROOT / short_name
            owns = True
        else:
            native_dir = fallback_candidate
            owns = False
        native_dir.mkdir(mode=0o700)
        os.chown(native_dir, uid, uid)
        return native_dir, owns

    def _expose_direct_socket(self, worker):
        sock_str = getattr(worker, "socket_path", None)
        if not isinstance(sock_str, str) or not sock_str:
            return False
        sock = Path(sock_str)
        try:
            info = sock.lstat()
        except OSError:
            return False
        if not stat.S_ISSOCK(info.st_mode):
            return False
        gateway_gid = getattr(self, "gateway_gid", None)
        if os.geteuid() == 0:
            expected_uid = getattr(worker, "uid", info.st_uid)
            if info.st_uid != expected_uid:
                return False
            if gateway_gid is not None:
                direct_root = self._direct_runtime_root()
                allowed_roots = {
                    root for root in (direct_root, NATIVE_RUNTIME_ROOT) if root is not None
                }
                parent = sock.parent
                if parent.parent not in allowed_roots:
                    return False
                try:
                    parent_info = parent.lstat()
                    if (
                        not stat.S_ISDIR(parent_info.st_mode)
                        or parent_info.st_uid != expected_uid
                    ):
                        return False
                    os.chown(parent, expected_uid, gateway_gid)
                    os.chmod(parent, 0o710)
                    os.chown(sock, info.st_uid, gateway_gid)
                    os.chmod(sock, 0o660)
                except OSError:
                    return False
        return True

    def _sync_shard_account_license(self, env):
        shard_id = getattr(self, "_account_shard_map", {}).get(env["id"])
        if not shard_id:
            return
        shard = getattr(self, "daemon_shards", {}).get(shard_id)
        if shard is not None and env["id"] in shard.members:
            try:
                shard.sync_account_license(env)
            except OSError:
                pass

    def _clear_token_refresh_backoff_locked(self, identifier):
        backoff = getattr(self, "_token_refresh_backoff", None)
        if isinstance(backoff, dict):
            backoff.pop(identifier, None)

    def _record_token_refresh_failure_locked(self, identifier, *, http_status=None):
        backoff = getattr(self, "_token_refresh_backoff", None)
        if backoff is None:
            backoff = {}
            self._token_refresh_backoff = backoff
        fails = backoff.get(identifier, (0, 0.0))[0] + 1
        if http_status == 429:
            base = TOKEN_REFRESH_429_BACKOFF_MIN
            cap = TOKEN_REFRESH_429_BACKOFF_MAX
        else:
            base = TOKEN_REFRESH_BACKOFF_MIN
            cap = TOKEN_REFRESH_BACKOFF_MAX
        delay = min(cap, base * (2 ** min(fails - 1, 4)))
        backoff[identifier] = (fails, time.monotonic() + delay)
        return fails, delay

    def _sync_live_runtime_token(self, env):
        if (
            not isinstance(env, dict)
            or env.get("auth_method", "oauth") != "oauth"
            or env.get("oauth_imported")
        ):
            return False
        identifier = env.get("id")
        profile_name = env.get("profile")
        if (
            not isinstance(identifier, str)
            or not identifier
            or not isinstance(profile_name, str)
            or not profile_name
        ):
            return False
        try:
            _check_safe_component(profile_name)
        except ValueError:
            return False
        with self.lock:
            current = self.environments.get(identifier)
            if current is not None:
                env = current
                if env.get("profile") != profile_name or env.get("oauth_imported"):
                    return False
            shard_id = getattr(self, "_account_shard_map", {}).get(identifier)
            shard = getattr(self, "daemon_shards", {}).get(shard_id) if shard_id else None
            session = getattr(self, "native_sessions", {}).get(identifier)
            src_uid = self.env_uid(env)
        if shard is None and session is None:
            return False
        profile_dir = self.directory / identifier / profile_name
        auth = profile_secrets(profile_dir, src_uid, include_raw=True)
        if not auth:
            return False
        _, token_bytes = auth
        synced = False
        if shard is not None:
            try:
                if shard.sync_account_token(env, token_bytes):
                    synced = True
            except (OSError, ValueError):
                pass
        if session is not None:
            # NativeAgy binds the profile directly. Its scratch directory is not a HOME.
            mounted = getattr(session, "profile", None)
            if mounted is not None:
                return synced or mounted == profile_dir
            session_dir = getattr(session, "directory", None)
            session_home = getattr(session, "home", None) or (
                session_dir / "home" if session_dir is not None else None
            )
            if session_home is not None:
                if session_home == profile_dir / "home":
                    return True
                try:
                    anchor_dir = (
                        session_dir
                        if session_dir is not None
                        and Path(session_home).is_relative_to(session_dir)
                        else session_home
                    )
                    uid = getattr(session, "uid", None)
                    cli_fd = _open_or_create_dir_fd(
                        session_home / ".gemini" / "antigravity-cli",
                        mode=0o700, uid=uid, anchor_dir=anchor_dir,
                    )
                    try:
                        _write_runtime_token(cli_fd, token_bytes, uid)
                    finally:
                        os.close(cli_fd)
                    synced = True
                except OSError:
                    pass
        return synced

    def _load_runtime_policy(self):
        try:
            if self.policy_file.exists():
                raw = json.loads(read_root_file(self.policy_file, 32768))
                return normalize_runtime_policy(raw)
        except (OSError, RuntimeError, ValueError):
            pass
        return dict(DEFAULT_RUNTIME_POLICY)

    def _save_runtime_policy(self):
        private_json(self.policy_file, self.runtime_policy)

    def _use_sharded_daemon(self):
        # Each crag_subscription environment has its own per-environment /etc/machine-id
        # bound into its device.json and registration.code, while CragDaemonShard runs
        # inside a single shared bwrap rootfs without per-account /etc/machine-id
        # isolation. Always use per-account NativeSession pools under crag_subscription.
        if getattr(self, "payload_mode", None) == "crag_subscription":
            return False
        # The shard path is new in #1704 and has no pre-0.4.5 shape: its kernel config
        # carries the keys KERNEL_POLICY_FIELDS gates, and stripping them would hand an
        # older payload a config that parses but no longer describes the sharding the
        # host intends. Refuse the path instead and fall back to the per-account
        # NativeSession, which is the same fallback crag_subscription already takes.
        if kernel_policy_rejected_by_payload(getattr(self, "payload_version", None)):
            return False
        return (
            int(
                self.runtime_policy.get(
                    "accounts_per_daemon", DEFAULT_ACCOUNTS_PER_DAEMON
                )
            )
            > 1
        )

    def _shard_lock(self, shard_id):
        with self.lock:
            lock = self._shard_locks.get(shard_id)
            if lock is None:
                lock = threading.Lock()
                self._shard_locks[shard_id] = lock
            return lock

    def _shard_id_for_account(self, identifier):
        per_daemon = max(
            1,
            int(
                self.runtime_policy.get(
                    "accounts_per_daemon", DEFAULT_ACCOUNTS_PER_DAEMON
                )
            ),
        )
        existing = self._account_shard_map.get(identifier)
        if existing is not None:
            shard = self.daemon_shards.get(existing)
            if shard is None or len(shard.members) < per_daemon or identifier in shard.members:
                return existing
        oauth_ids = sorted(
            env_id
            for env_id, env in self.environments.items()
            if env.get("auth_method", "oauth") == "oauth"
        )
        try:
            rank = oauth_ids.index(identifier)
        except ValueError:
            rank = len(oauth_ids)
        shard_id = f"shard-{rank // per_daemon}"
        self._account_shard_map[identifier] = shard_id
        return shard_id

    def _is_shard_isolated(self, shard_id):
        meta = self._shard_faults.get(shard_id)
        if not meta:
            return False
        return time.monotonic() < meta.get("isolated_until", 0.0)

    def _record_shard_fault(self, shard_id):
        meta = self._shard_faults.setdefault(
            shard_id, {"failures": 0, "restarts": 0, "isolated_until": 0.0}
        )
        meta["failures"] += 1
        delay = min(
            SHARD_RESTART_BACKOFF_MAX,
            SHARD_RESTART_BACKOFF_MIN * (2 ** min(meta["failures"] - 1, 5)),
        )
        if self.runtime_policy.get("daemon_fault_isolation", True):
            meta["isolated_until"] = time.monotonic() + delay
        return meta

    def _clear_shard_fault(self, shard_id):
        meta = self._shard_faults.get(shard_id)
        if meta:
            meta["failures"] = 0
            meta["isolated_until"] = 0.0

    def _stop_shard(self, shard_id):
        shard = self.daemon_shards.pop(shard_id, None)
        if shard is not None:
            shard.close()

    def _remove_account_from_shard(self, identifier):
        shard_id = self._account_shard_map.pop(identifier, None)
        if shard_id is None:
            return
        shard = self.daemon_shards.get(shard_id)
        if shard is not None:
            try:
                shard.remove_account(identifier)
            except OSError:
                pass

    def _scale_capacity(self, identifier, desired):
        shard = self.daemon_shards.get(self._account_shard_map.get(identifier))
        if shard is not None and shard.is_alive() and identifier in shard.members:
            worker = shard
        else:
            worker = self.native_sessions.get(identifier)
            if worker is None or not worker.is_alive():
                return True
        status, _ = native_module().worker_json_request(
            worker.socket_path, worker.native_token, "POST",
            f"/internal/v1/accounts/{identifier}/scale",
            {
                "runnable_slots": desired,
                "max_concurrency": desired,
                "min_warm_slots": min(desired, self.runtime_policy["min_warm_slots"]),
                "idle_ttl_secs": self.runtime_policy["session_idle_ttl_secs"],
            },
            timeout=5.0,
        )
        if status != 200:
            return False
        if worker is shard:
            shard.members[identifier]["max_concurrency"] = desired
        else:
            worker.max_concurrency = desired
        return True

    def _apply_capacity(self, table, apply):
        if not isinstance(table, dict):
            raise Failure(400, "gemini_invalid_concurrency")
        for key in CAPACITY_DEFAULTS:
            if not key.startswith("gemini_"):
                continue
            row = table.get(key)
            if not isinstance(row, dict) or any(
                type(row.get(k)) is not int or not 1 <= row[k] <= limit
                for k, limit in (("max_concurrency", MAX_CONCURRENCY), ("max_sessions", 256))
            ):
                raise Failure(400, "gemini_invalid_concurrency")
        policy = {**self.runtime_policy, "capacity_defaults": table}
        private_json(self.policy_file, policy)
        self.runtime_policy = policy
        updated = skipped = failed = 0
        for identifier, env in self.environments.items():
            if env.get("concurrency_override", env.get("max_concurrency") is not None) or env.get(
                "max_sessions_override", env.get("max_sessions") is not None
            ):
                skipped += 1
                continue
            try:
                if apply and not self._scale_capacity(identifier, env_concurrency(env, policy)):
                    failed += 1
                else:
                    updated += 1
            except (OSError, Failure):
                failed += 1
        return {"capacity_updated": updated, "capacity_skipped": skipped, "capacity_failed": failed}

    def apply_runtime_policy(self, raw_policy):
        if raw_policy is not None and not isinstance(raw_policy, dict):
            raise Failure(400)
        prev_per_daemon = int(
            self.runtime_policy.get("accounts_per_daemon", DEFAULT_ACCOUNTS_PER_DAEMON)
        )
        self.runtime_policy = normalize_runtime_policy(
            raw_policy, base=self.runtime_policy
        )
        self._save_runtime_policy()
        updated = 0
        total = 0
        for shard in list(self.daemon_shards.values()):
            total += 1
            try:
                if shard.apply_policy(self.runtime_policy):
                    updated += 1
            except OSError:
                pass
        for session in list(self.native_sessions.values()):
            total += 1
            try:
                if session.apply_policy(self.runtime_policy):
                    updated += 1
            except OSError:
                pass
        if (
            prev_per_daemon != self.runtime_policy["accounts_per_daemon"]
            and not self._use_sharded_daemon()
        ):
            for shard_id in list(self.daemon_shards):
                if not any(
                    self.active_infers.get(acc_id)
                    for acc_id in self.daemon_shards[shard_id].members
                ):
                    self._stop_shard(shard_id)
            self._account_shard_map.clear()
        return {
            "ok": True,
            "shards_updated": updated,
            "shards_total": total,
            "policy": dict(self.runtime_policy),
        }

    def daemon_status(self):
        shards = []
        total_accounts = 0
        total_active = 0
        total_idle = 0
        agg_shm = {
            "requests_total": 0,
            "responses_total": 0,
            "request_bytes_total": 0,
            "response_bytes_total": 0,
            "crc_errors_total": 0,
            "backpressure_waits_total": 0,
        }
        has_shm = False

        def _merge_shm(stats):
            nonlocal has_shm
            if not isinstance(stats, dict):
                return
            has_shm = True
            for key in agg_shm:
                val = stats.get(key)
                if isinstance(val, int) and val >= 0:
                    agg_shm[key] += val

        now_mono = time.monotonic()
        for shard_id, shard in sorted(self.daemon_shards.items()):
            fault = self._shard_faults.get(shard_id)
            fault_view = {
                "isolated": bool(fault and now_mono < fault.get("isolated_until", 0.0)),
                "restarts": fault.get("restarts", 0) if fault else 0,
            }
            view = shard.status_view(fault_meta=fault_view)
            shards.append(view)
            total_accounts += view["account_count"]
            total_active = add_slot_counts(total_active, view["active_slots"])
            total_idle = add_slot_counts(total_idle, view["idle_slots"])
            _merge_shm(view.get("shm_ring_stats"))

        for env_id, session in sorted(self.native_sessions.items()):
            health = session.health(timeout=0.35) if session.is_alive() else None
            pool = (
                health.get("pool")
                if isinstance(health, dict) and isinstance(health.get("pool"), dict)
                else {}
            )
            shm_stats = pool.get("shm_ring_stats") or None
            _merge_shm(shm_stats)
            active_slots = pool_slot_count(pool, "active_slots")
            idle_slots = pool_slot_count(pool, "idle_slots")
            total_slots = pool_slot_count(pool, "slots")
            shards.append(
                {
                    "shard_id": f"acct-{env_id[-8:]}",
                    "kind": "per_account",
                    "alive": session.is_alive(),
                    "ready": bool(isinstance(health, dict) and health.get("ready") is True),
                    "pid": session.native_tui.pid
                    if getattr(session, "native_tui", None) is not None
                    else None,
                    "capacity": 1,
                    "account_count": 1,
                    "account_ids": [env_id],
                    "active_slots": active_slots,
                    "idle_slots": idle_slots,
                    "total_slots": total_slots,
                    "circuit_open_accounts": int(pool.get("circuit_open_accounts") or 0),
                    "shm_enabled": bool(self.runtime_policy.get("require_shm", True)),
                    "shm_ring_stats": shm_stats,
                    "pg_accel": _sanitize_pg_accel_telemetry(pool.get("pg_accel")),
                    "policy": pool.get("policy")
                    or runtime_policy_to_kernel_patch(
                        self.runtime_policy,
                        capabilities=_worker_effective_capabilities(session, host=self),
                    ),
                    "accounts": pool.get("accounts")
                    if isinstance(pool.get("accounts"), list)
                    else [],
                    "fault_isolated": False,
                    "restart_count": 0,
                }
            )
            total_accounts += 1
            total_active = add_slot_counts(total_active, active_slots)
            total_idle = add_slot_counts(total_idle, idle_slots)

        oauth_envs = sum(
            1
            for env in self.environments.values()
            if env.get("auth_method", "oauth") == "oauth"
            and env.get("auth_state") == "authorized"
        )
        use_sharded = self._use_sharded_daemon()
        per_daemon = int(
            self.runtime_policy.get("accounts_per_daemon", DEFAULT_ACCOUNTS_PER_DAEMON)
        )
        effective_per_daemon = per_daemon if use_sharded else 1
        planned_shards = (
            (oauth_envs + effective_per_daemon - 1) // effective_per_daemon
            if oauth_envs > 0
            else 0
        )
        return {
            "mode": "sharded" if use_sharded else "per_account",
            "accounts_per_daemon": per_daemon,
            "daemon_fault_isolation": bool(
                self.runtime_policy.get("daemon_fault_isolation", True)
            ),
            "policy": dict(self.runtime_policy),
            "planned_shards": planned_shards,
            "authorized_oauth_accounts": oauth_envs,
            "total_accounts": total_accounts,
            "total_active_slots": total_active,
            "total_idle_slots": total_idle,
            "shm_ring_stats": agg_shm if has_shm else None,
            "shards": shards,
        }

    def daemon_action(self, body):
        action = body.get("action")
        if action == "restart_shard":
            shard_id = body.get("shard_id")
            if not isinstance(shard_id, str) or not SHARD_ID.fullmatch(shard_id):
                raise Failure(400)
            shard = self.daemon_shards.get(shard_id)
            if shard is not None:
                if any(self.active_infers.get(acc_id) for acc_id in shard.members):
                    raise Failure(409, "gemini_operation_busy")
                self._stop_shard(shard_id)
            meta = self._shard_faults.setdefault(
                shard_id, {"failures": 0, "restarts": 0, "isolated_until": 0.0}
            )
            meta["failures"] = 0
            meta["isolated_until"] = 0.0
            meta["restarts"] += 1
            return {"ok": True, "action": "restart_shard", "shard_id": shard_id}
        if action == "rebalance":
            restarted = 0
            for shard_id, shard in list(self.daemon_shards.items()):
                if any(self.active_infers.get(acc_id) for acc_id in shard.members):
                    continue
                self._stop_shard(shard_id)
                restarted += 1
            self._account_shard_map.clear()
            self._shard_faults.clear()
            return {"ok": True, "action": "rebalance", "restarted_shards": restarted}
        if action == "account_lifecycle":
            account_id = body.get("account_id")
            lifecycle_action = body.get("lifecycle_action")
            if (
                not isinstance(account_id, str)
                or account_id not in self.environments
                or lifecycle_action not in LIFECYCLE_ACTIONS
            ):
                raise Failure(400)
            shard_id = self._account_shard_map.get(account_id)
            shard = self.daemon_shards.get(shard_id) if shard_id else None
            if shard is not None and shard.is_alive():
                result = shard.account_lifecycle(account_id, lifecycle_action)
                if result is None:
                    raise Failure(503, "gemini_native_worker_unavailable")
                return {
                    "ok": True,
                    "action": "account_lifecycle",
                    "account_id": account_id,
                    "lifecycle_action": lifecycle_action,
                    "result": result,
                }
            session = self.native_sessions.get(account_id)
            if session is not None and session.is_alive():
                result = session.account_lifecycle(account_id, lifecycle_action)
                if result is None:
                    raise Failure(503, "gemini_native_worker_unavailable")
                return {
                    "ok": True,
                    "action": "account_lifecycle",
                    "account_id": account_id,
                    "lifecycle_action": lifecycle_action,
                    "result": result,
                }
            raise Failure(409, "gemini_native_worker_unavailable")
        raise Failure(400)

    def _acquire_shard_for_account(self, ctx):
        identifier = ctx["identifier"]
        egress_opts = normalize_egress_options(ctx.get("egress_options"))
        with self.lock:
            shard_id = self._shard_id_for_account(identifier)
            if self._is_shard_isolated(shard_id):
                return None, shard_id
        with self._shard_lock(shard_id):
            with self.lock:
                self._remember_runtime_proxy(ctx["env"], ctx["proxy_url"], egress_opts)
                if self._is_shard_isolated(shard_id):
                    return None, shard_id
                shard = self.daemon_shards.get(shard_id)
                if shard is not None and (
                    not shard.is_alive() or shard.is_severely_unhealthy()
                ):
                    self._stop_shard(shard_id)
                    shard = None
            try:
                if shard is None:
                    shard = CragDaemonShard(
                        self,
                        shard_id,
                        [
                            (
                                ctx["env"],
                                ctx["proxy_url"],
                                ctx["auth"],
                                ctx["model"],
                                egress_opts,
                            )
                        ],
                        policy=self.runtime_policy,
                    )
                    with self.lock:
                        self.daemon_shards[shard_id] = shard
                else:
                    shard.sync_account(
                        ctx["env"],
                        ctx["proxy_url"],
                        ctx["auth"],
                        model=ctx["model"],
                        egress_options=egress_opts,
                    )
                # Direct target acquisition need not open a host-side stream.
                shard.last_used = time.monotonic()
                return shard, shard_id
            except (Failure, OSError, subprocess.SubprocessError):
                with self.lock:
                    self._stop_shard(shard_id)
                    self._record_shard_fault(shard_id)
                    if self.runtime_policy.get("daemon_fault_isolation", True):
                        return None, shard_id
                raise

    def spawn(self, fn):
        return self._spawner.call(fn)

    @staticmethod
    def is_crag_encrypted_payload(source):
        try:
            raw = read_root_file(source / "manifest.json", 65536)
            manifest = json.loads(raw)
        except (OSError, RuntimeError, ValueError):
            return False
        auth = manifest.get("authorization") if isinstance(manifest, dict) else None
        return (
            isinstance(manifest, dict)
            and manifest.get("family") == "crag"
            and manifest.get("encrypted") is True
            and isinstance(auth, dict)
            and auth.get("product") == "craggemini"
        )

    def verify_payload(self, source, public_key, install=False):
        check_root_owned(source)
        check_root_owned(public_key)
        members = (
            CRAG_PAYLOAD_FILES
            if self.is_crag_encrypted_payload(source)
            else PAYLOAD_FILES
        )
        for name in members:
            check_root_owned(source / name)
        installer = ROOT / "legacy/scripts/install-gemini-payload.mjs"
        if not installer.exists():
            installer = ROOT / "scripts/install-gemini-payload.mjs"
        output = subprocess.run(
            [
                "node",
                str(installer),
                "--source",
                str(source),
                "--public-key",
                str(public_key),
                *(["--dest", str(self.payload)] if install else ["--check"]),
            ],
            check=True,
            timeout=35,
            env=SYSTEM_ENV,
            capture_output=True,
            text=True,
        ).stdout
        version = re.fullmatch(
            r"Gemini payload ([a-zA-Z0-9.-]+) (?:verified|installed)\n", output
        )
        if not version:
            raise RuntimeError("Unexpected Gemini installer response")
        return version[1]

    def release_verifier(self, path, optional=False):
        try:
            return read_release_verifier(path)
        except FileNotFoundError:
            if optional:
                return None
            raise Failure(503, "gemini_release_not_configured") from None
        except (OSError, RuntimeError, ValueError, RecursionError):
            raise Failure(503, "gemini_release_invalid") from None

    def payload_config(self):
        installed = self.payload.exists() or self.payload.is_symlink()
        source = self.payload if installed else self.payload_source
        if source is None or not source.is_dir():
            raise Failure(503, "gemini_payload_source_missing")
        if not (source / "agy").is_file():
            raise Failure(503, "gemini_agy_missing")
        encrypted = self.is_crag_encrypted_payload(source)
        members = CRAG_PAYLOAD_FILES if encrypted else PAYLOAD_FILES
        if any(not (source / name).is_file() for name in members):
            raise Failure(503, "gemini_payload_incomplete")
        if installed and any(
            not os.access(source / name, os.X_OK) for name in ("agy", "craggemini")
        ):
            raise Failure(503, "gemini_payload_incomplete")
        digest = hashlib.sha256(
            read_root_file(source / "manifest.json", 65536 if encrypted else 8192)
        ).hexdigest()
        if encrypted:
            public_key = (
                self.public_key
                if self.public_key.is_file()
                else source / "crag-license-public.pem"
            )
            if not public_key.is_file():
                raise Failure(503, "gemini_public_key_missing")
            check_root_owned(public_key)
            self._payload_mode = "crag_subscription"
            return source, installed, public_key, None, digest
        default = (
            self.release_verifier(self.default_release)
            if self.default_release
            else None
        )
        # The shell pins the default verifier. A different manifest must never
        # be validated with the staged default key, even as a fallback.
        if default is not None and digest == default["manifest_sha256"]:
            public_key, verifier = self.default_public_key, default
        else:
            public_key = self.public_key
            verifier = self.release_verifier(
                self.manual_release, self.manual_release_optional
            )
            if verifier is not None:
                # Only a genuinely unconfigured legacy install is exempt.
                self.manual_release_optional = False
                if digest != verifier["manifest_sha256"]:
                    raise Failure(409, "gemini_release_payload_mismatch")
        if not public_key.is_file():
            raise Failure(503, "gemini_public_key_missing")
        check_root_owned(public_key)
        self._payload_mode = "legacy_release"
        return source, installed, public_key, verifier, digest

    def payload_identity(self, source, public_key, digest):
        members = (
            CRAG_PAYLOAD_FILES
            if self.is_crag_encrypted_payload(source)
            else PAYLOAD_FILES
        )
        # Hash large binaries only on first use or when a trusted input changes.
        files = (public_key, source, *(source / name for name in members))
        stats = (entry.lstat() for entry in files)
        identities = tuple(
            (
                s.st_dev,
                s.st_ino,
                s.st_mode,
                s.st_uid,
                s.st_size,
                s.st_ctime_ns,
                s.st_mtime_ns,
            )
            for s in stats
        )
        return (source, public_key, digest, identities)

    def release_activated(self, verifier):
        try:
            return read_release_verifier(self.activation) == verifier
        except (OSError, RuntimeError, ValueError, RecursionError):
            return False

    def _inspect_installed_agy(self):
        payload_dir = getattr(self, "payload", None)
        if payload_dir is None:
            return None, {
                "state": "missing",
                "arch": None,
                "offset": None,
                "gate": None,
                "error": "payload path unavailable",
            }
        agy_path = Path(payload_dir) / "agy"
        try:
            info = agy_path.lstat()
        except OSError:
            return None, {
                "state": "missing",
                "arch": None,
                "offset": None,
                "gate": None,
                "error": "file not found",
            }
        if not stat.S_ISREG(info.st_mode):
            return None, {
                "state": "unknown",
                "arch": None,
                "offset": None,
                "gate": None,
                "error": "not a regular file",
            }
        stat_key = (
            info.st_dev,
            info.st_ino,
            info.st_size,
            info.st_ctime_ns,
            info.st_mtime_ns,
        )
        cached = getattr(self, "_agy_inspect_cache", None)
        if cached is not None and cached[0] == stat_key:
            return cached[1], cached[2]
        patch_info = inspect_agy_patch(agy_path)
        try:
            digest = agy_file_sha256(agy_path)
        except (OSError, ValueError):
            digest = None
        self._agy_inspect_cache = (stat_key, digest, patch_info)
        return digest, patch_info

    def installed_agy_sha256(self):
        digest, _ = self._inspect_installed_agy()
        if isinstance(digest, str) and len(digest) == 64:
            return digest
        return AGY_SHA256

    def installed_agy_version(self):
        payload = getattr(self, "payload", None)
        if payload is None:
            return None
        return agy_build(payload / "agy")[0]

    def agy_patch_status(self):
        _, patch_info = self._inspect_installed_agy()
        return patch_info

    def _log_agy_patch_status(self):
        digest, patch_info = self._inspect_installed_agy()
        cache = getattr(self, "_agy_inspect_cache", None)
        log_key = (cache[0] if cache is not None else None, patch_info["state"])
        if getattr(self, "_agy_patch_logged_key", None) == log_key:
            return
        self._agy_patch_logged_key = log_key
        state = patch_info["state"]
        if (
            cache is not None
            and classify_agy(self.payload / "agy", sha256=digest or "")["issue"] == "unsupported"
        ):
            print(
                "WARNING: Gemini 内核按摘要严格匹配，不受支持的 agy 推理时会被拒绝；"
                f"请在宿主机运行 prepare-gemini，将自动换为已验证版本（默认 {AGY_DEFAULT_VERSION}）",
                file=sys.stderr,
            )
        elif state == "stock":
            ver = patch_info.get("version") or ""
            label = f" {ver}" if ver else ""
            print(
                f"Gemini agy CLI{label} verified (unmodified official binary)",
                file=sys.stderr,
            )
        elif state == "patched":
            print(
                f"Gemini agy CLI eligibility patch verified (patched @ 0x{patch_info['offset']:x})",
                file=sys.stderr,
            )
        elif state == "unpatched":
            print(
                "WARNING: Gemini agy CLI eligibility patch is NOT applied; run maintenance repair or prepare-gemini",
                file=sys.stderr,
            )
        elif state == "unknown":
            print(
                f"WARNING: Gemini agy CLI eligibility patch status unknown ({patch_info.get('error') or 'unrecognized binary'})",
                file=sys.stderr,
            )

    def load_payload(
        self, *, materialize=False, verify_again=False, legacy_install=False
    ):
        try:
            self._payload_mode = "legacy_release"
            source, installed, public_key, verifier, digest = self.payload_config()
            mode = self._payload_mode
            install = not installed and (
                materialize or (legacy_install and verifier is None)
            )
            version = None
            if installed or install:
                identity = self.payload_identity(source, public_key, digest)
                if install:
                    check_root_owned(self.payload.parent)
                cached = None if verify_again else self.verified_payload
                if not install and cached is not None and identity == cached[0]:
                    version = cached[1]
                else:
                    version = self.verify_payload(source, public_key, install=install)
                    if install:
                        target_digest = hashlib.sha256(
                            read_root_file(
                                self.payload / "manifest.json",
                                65536 if mode == "crag_subscription" else 8192,
                            )
                        ).hexdigest()
                        if target_digest != digest:
                            raise RuntimeError(
                                "Gemini manifest changed during installation"
                            )
                        identity = self.payload_identity(
                            self.payload, public_key, digest
                        )
                    elif (
                        self.payload_identity(source, public_key, digest) != identity
                    ):
                        raise RuntimeError("Gemini payload changed during verification")
                    self.verified_payload = (identity, version)
                self.payload_state = (
                    "installed"
                    if verifier is None or self.release_activated(verifier)
                    else "awaiting_redemption"
                )
            elif verifier is None:
                self.payload_state = "install_on_create"
            else:
                raise Failure(503, "gemini_payload_not_installed")
            self.payload_mode = mode
            self.set_payload_version(version)
            self.payload_issue = None
            if self.payload_state in ("installed", "awaiting_redemption"):
                self._log_agy_patch_status()
            return verifier
        except (OSError, RuntimeError, ValueError, subprocess.SubprocessError):
            if self.payload_issue != "gemini_payload_invalid":
                print(
                    "Gemini payload installation or verification failed",
                    file=sys.stderr,
                )
            self.payload_failure("gemini_payload_invalid")
            raise Failure(503, "gemini_payload_invalid") from None
        except Failure as error:
            self.payload_failure(error.code)
            raise

    def payload_failure(self, code):
        self.payload_issue = code
        self.payload_state = (
            "not_configured"
            if code
            in (
                "gemini_payload_source_missing",
                "gemini_agy_missing",
                "gemini_payload_incomplete",
                "gemini_public_key_missing",
                "gemini_payload_not_installed",
            )
            else "invalid"
        )
        self.set_payload_version(None)
        self.verified_payload = None

    def set_payload_version(self, version):
        if version != getattr(self, "payload_version", None):
            last_inf = getattr(self, "last_inference", None)
            if isinstance(last_inf, dict):
                last_inf.clear()
            self.payload_version = version
            self._manifest_caps_cache = None

    def payload_capabilities(self):
        direct_caps = getattr(self, "capabilities", None)
        if direct_caps is not None:
            return normalize_capabilities_set(direct_caps)
        payload_dir = getattr(self, "payload", None) or getattr(
            self, "payload_source", None
        )
        if payload_dir is None:
            return frozenset()
        manifest_path = Path(payload_dir) / "manifest.json"
        try:
            info = manifest_path.lstat()
        except OSError:
            return frozenset()
        if not stat.S_ISREG(info.st_mode):
            return frozenset()
        stat_key = (
            info.st_dev,
            info.st_ino,
            info.st_size,
            info.st_ctime_ns,
            info.st_mtime_ns,
        )
        cached = getattr(self, "_manifest_caps_cache", None)
        if cached is not None and cached[0] == stat_key:
            return cached[1]
        caps = read_payload_manifest_capabilities(payload_dir)
        self._manifest_caps_cache = (stat_key, caps)
        return caps

    def inspect_payload(self):
        try:
            self.load_payload()
        except Failure:
            pass  # Inventory remains available for diagnosis even if not usable.

    def ensure_payload(self, *, legacy_install=True):
        self.load_payload(legacy_install=legacy_install)
        if self.payload_state == "awaiting_redemption":
            raise Failure(403, "gemini_release_redemption_required")
        if self.payload_state != "installed":
            raise Failure(503, "gemini_payload_not_installed")

    def redeem_payload(self, code):
        if not isinstance(code, str) or not RELEASE_CODE.fullmatch(code):
            raise Failure(400, "gemini_release_code_invalid")
        verifier = self.load_payload()
        if verifier is None:
            raise Failure(503, "gemini_release_not_configured")
        if not hmac.compare_digest(
            hashlib.sha256(code.encode("ascii")).hexdigest(), verifier["code_sha256"]
        ):
            raise Failure(400, "gemini_release_code_invalid")
        private_json(self.activation, verifier)
        self.payload_state = "installed"
        return {"kernel_version": self.payload_version}

    def _run_sandbox_probe(self):
        if not shutil.which("setpriv", path=SYSTEM_ENV["PATH"]) or not _bwrap_tool_available():
            return "gemini_sandbox_unavailable"
        host_root = active_host_root()
        if managed_bwrap_required(host_root=host_root) and not managed_bwrap_entry_configured(
            host_root=host_root
        ):
            return "gemini_sandbox_apparmor_restricted"
        argv = _sandbox_probe_command(self.uid_base)
        try:
            rc, stderr_bytes = _run_bounded_probe(argv)
        except OSError:
            return "gemini_sandbox_unavailable"
        if rc == 0:
            return None
        if rc is not None and _apparmor_sandbox_evidence(stderr_bytes):
            return "gemini_sandbox_apparmor_restricted"
        return "gemini_sandbox_unavailable"

    def probe_sandbox(self, *, force=False):
        lock = getattr(self, "_sandbox_probe_lock", None)
        if lock is None:
            lock = threading.Lock()
            self._sandbox_probe_lock = lock
        with lock:
            cached = getattr(self, "_sandbox_probe_cache", None)
            now_mono = time.monotonic()
            if not force and cached is not None:
                checked_at, cached_issue = cached
                ttl = (
                    SANDBOX_PROBE_OK_TTL
                    if cached_issue is None
                    else SANDBOX_PROBE_FAIL_TTL
                )
                if now_mono - checked_at < ttl:
                    return cached_issue
            issue = self._run_sandbox_probe()
            self._sandbox_probe_cache = (time.monotonic(), issue)
            return issue

    def oauth_runtime_issue(self):
        if any(
            not shutil.which(tool, path=SYSTEM_ENV["PATH"])
            for tool in ("ip", "nft", "setpriv", "curl", "openvt")
        ) or not _bwrap_tool_available():
            return "gemini_oauth_tools_missing"
        try:
            check_root_owned(self.egress)
            if not self.egress.is_file() or not os.access(self.egress, os.X_OK):
                raise RuntimeError("Gemini egress helper is not executable")
        except (OSError, RuntimeError):
            return "gemini_egress_unavailable"
        try:
            if Path("/proc/sys/net/ipv4/ip_forward").read_text().strip() != "1":
                return "gemini_ipv4_forwarding_unavailable"
        except OSError:
            print("Gemini OAuth could not read IPv4 forwarding state", file=sys.stderr)
            return "gemini_ipv4_forwarding_unavailable"
        return self.probe_sandbox()

    def ensure_oauth_runtime(self, *, refresh_on_failure=False):
        self.ensure_payload()
        lock = getattr(self, "_sandbox_probe_lock", None)
        if lock is not None:
            with lock:
                cached = getattr(self, "_sandbox_probe_cache", None)
                if refresh_on_failure or (cached is not None and cached[1] is not None):
                    self._sandbox_probe_cache = None
        else:
            cached = getattr(self, "_sandbox_probe_cache", None)
            if refresh_on_failure or (cached is not None and cached[1] is not None):
                self._sandbox_probe_cache = None
        issue = self.oauth_runtime_issue()
        if issue:
            raise Failure(503, issue)

    def save(self):
        private_json(self.state_file, self.environments)

    def network(self, action, network, lock):
        argv = ["bash", str(ROOT / "scripts/gemini-host-egress.sh"), action, *network]
        # A timed-out setup must not leave e.g. a child nft/iptables mutating
        # network state after our cleanup. The helper retains the slot lock if
        # the daemon is killed while the setup transaction is still running.
        with subprocess.Popen(
            argv,
            env=SYSTEM_ENV,
            pass_fds=(lock,),
            start_new_session=True,
            stdin=subprocess.DEVNULL,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        ) as child:
            try:
                status = child.wait(timeout=12)
            except subprocess.TimeoutExpired:
                try:
                    os.killpg(child.pid, signal.SIGKILL)
                except ProcessLookupError:
                    pass
                raise
            if status:
                raise subprocess.CalledProcessError(status, argv)

    def network_paths(self, slot):
        runtime = Path("/run/vm2api-gemini-networks")
        runtime.mkdir(mode=0o700, exist_ok=True)
        check_root_owned(runtime)
        path = runtime / f"{self.network_scope}-{slot}"
        return path.with_suffix(".lock"), path.with_suffix(".json")

    def lock_network(self, slot):
        path, journal = self.network_paths(slot)
        fd = os.open(path, os.O_RDWR | os.O_CREAT | os.O_NOFOLLOW, 0o600)
        try:
            fcntl.flock(fd, fcntl.LOCK_EX | fcntl.LOCK_NB)
            return fd, journal
        except BaseException:
            os.close(fd)
            raise

    @staticmethod
    def namespace_identity(slot):
        try:
            info = Path(f"/run/netns/vm2agy{slot}").stat()
        except FileNotFoundError:
            return None
        return [info.st_dev, info.st_ino]

    @staticmethod
    def network_inventory(*argv):
        return subprocess.check_output(
            argv, timeout=3, env=SYSTEM_ENV, stderr=subprocess.DEVNULL
        )

    def start_network(self, directory, network):
        slot = network[0]
        prefix = f"vm2agy{slot}"
        self.recover_network(directory.parent, slot)
        lock, journal = self.lock_network(slot)
        try:
            # Check the same names as the existing setup helper *before*
            # recording an intent to create them. Never reclaim collisions.
            if (
                self.namespace_identity(slot) is not None
                or any(
                    row.get("ifname") == prefix + "h"
                    for row in json.loads(
                        self.network_inventory("ip", "-j", "link", "show")
                    )
                )
                or f"table inet {prefix}".encode()
                in self.network_inventory("nft", "list", "tables").splitlines()
                or (
                    shutil.which("iptables", path=SYSTEM_ENV["PATH"])
                    and any(
                        line in (f"-N VM2API-AGY-{slot}".encode(), f"-N VM2API-AGY-IN-{slot}".encode())
                        for line in self.network_inventory("iptables", "-w", "3", "-S").splitlines()
                    )
                )
            ):
                raise Failure(503)
            record = {
                "directory": str(directory),
                "uid": self.egress_uid,
                "namespace": None,
            }
            private_json(journal, record)
            try:
                self.network("start", network, lock)
                record["namespace"] = self.namespace_identity(slot)
                if record["namespace"] is None:
                    raise Failure(503)
                private_json(journal, record)
            except BaseException:
                self.stop_network(directory, network, lock)
                raise
            return lock
        except BaseException:
            os.close(lock)
            raise

    def stop_network(self, directory, network, lock):
        slot = network[0]
        _, journal = self.network_paths(slot)
        if not journal.exists():
            return
        record = json.loads(journal.read_bytes())
        if record["directory"] != str(directory) or record["uid"] != self.egress_uid:
            return
        bound = self.namespace_identity(slot)
        if record["namespace"] is None or bound is None or bound == record["namespace"]:
            self.network("stop", network, lock)
        journal.unlink()

    def recover_network(self, env_dir, slot):
        _, journal = self.network_paths(slot)
        try:
            if Path(json.loads(journal.read_bytes())["directory"]).parent != env_dir:
                return
        except FileNotFoundError:
            return
        lock, journal = self.lock_network(slot)
        try:
            if journal.exists():
                directory = Path(json.loads(journal.read_bytes())["directory"])
                if directory.parent == env_dir:
                    self.stop_network(
                        directory,
                        [str(slot), str(self.egress_uid), "192.0.2.1", "1080"],
                        lock,
                    )
        finally:
            os.close(lock)

    def stop_terminal(self, identifier):
        terminal = self.terminals.pop(identifier, None)
        if terminal:
            terminal.close()
            if getattr(terminal, "login", False) and not getattr(terminal, "login_committed", False):
                env = self.environments.get(identifier)
                if env is not None:
                    self._onboarding_fail_token_exchange_locked(
                        env,
                        "gemini_onboarding_interrupted",
                        "授权终端已关闭，未完成 Google 授权换票",
                    )
                    self.save()
            self._schedule_warm_locked(identifier, force=True)

    def _host_egress_argv(self):
        return [
            "setpriv",
            "--reuid",
            str(self.egress_uid),
            "--regid",
            str(self.egress_uid),
            "--clear-groups",
            "--no-new-privs",
            "--inh-caps=-all",
            "--ambient-caps=-all",
            "--bounding-set=-all",
        ]

    def _start_egress_relay(self, gateway, guest, relay_port, target_host, target_port):
        spawn = getattr(self, "spawn", lambda fn: fn())
        relay = spawn(
            lambda: subprocess.Popen(
                self._host_egress_argv()
                + [
                    sys.executable,
                    "-I",
                    "-c",
                    RELAY_EXEC,
                    str(os.getpid()),
                    gateway,
                    str(relay_port),
                    guest,
                    target_host,
                    str(target_port),
                ],
                env=SYSTEM_ENV,
                stdin=subprocess.DEVNULL,
                stdout=subprocess.DEVNULL,
                stderr=subprocess.DEVNULL,
            )
        )
        deadline = time.monotonic() + 3
        while relay.poll() is None and time.monotonic() < deadline:
            if host_tcp_listening(gateway, relay_port, self.egress_uid):
                return relay
            time.sleep(0.05)
        if relay.poll() is None:
            relay.kill()
        try:
            relay.wait(timeout=5)
        except subprocess.TimeoutExpired:
            pass
        raise Failure(503, "gemini_egress_setup_failed", stage="relay_start", reason="failed")

    def _probe_egress_target(
        self, target_host, target_port, relay_gateway, relay_port, launch_args_fn
    ):
        target_probe_code = (
            "import ipaddress, socket, sys\n"
            "host, port = sys.argv[1], int(sys.argv[2])\n"
            "def ok(ip):\n"
            "    a = ipaddress.IPv4Address(ip)\n"
            "    return not (a.is_loopback or a.is_unspecified or a.is_multicast "
            "or a.is_link_local or a == ipaddress.IPv4Address('255.255.255.255'))\n"
            "infos = socket.getaddrinfo(host, port, socket.AF_INET, socket.SOCK_STREAM)\n"
            "ips = [s[0] for *_, s in infos if s]\n"
            "if not ips or not all(ok(ip) for ip in ips):\n"
            "    raise SystemExit(2)\n"
            "socket.create_connection((ips[0], port), 4).close()\n"
        )
        relay_probe_code = (
            "import socket,sys; "
            "socket.create_connection((sys.argv[1], int(sys.argv[2])), 3).close()"
        )
        # 1. Verify the bound proxy is reachable via host OUTPUT (traversing any
        #    host transparent proxy front-hop, matching existing sidecar behavior).
        try:
            subprocess.run(
                self._host_egress_argv()
                + [sys.executable, "-I", "-c", target_probe_code, target_host, str(target_port)],
                check=True,
                timeout=6,
                env=SYSTEM_ENV,
                stdin=subprocess.DEVNULL,
                stdout=subprocess.DEVNULL,
                stderr=subprocess.DEVNULL,
            )
        except (OSError, subprocess.SubprocessError) as err:
            reason_kind = _classify_failure_reason(err)
            print(
                f"Gemini host egress probe failed leg=proxy_tcp reason={reason_kind}",
                file=sys.stderr,
            )
            raise Failure(
                503,
                "gemini_egress_setup_failed",
                stage="proxy_probe",
                reason=reason_kind,
            ) from err
        # 2. Verify the isolated netns reaches the host relay on the slot gateway.
        try:
            subprocess.run(
                launch_args_fn(self.egress_uid)
                + [sys.executable, "-I", "-c", relay_probe_code, relay_gateway, str(relay_port)],
                check=True,
                timeout=5,
                env=SYSTEM_ENV,
                stdin=subprocess.DEVNULL,
                stdout=subprocess.DEVNULL,
                stderr=subprocess.DEVNULL,
            )
        except (OSError, subprocess.SubprocessError) as err:
            reason_kind = _classify_failure_reason(err)
            print(
                f"Gemini host egress probe failed leg=relay_probe reason={reason_kind}",
                file=sys.stderr,
            )
            raise Failure(
                503,
                "gemini_egress_setup_failed",
                stage="proxy_probe",
                reason=reason_kind,
            ) from err

    def acquire_slot_network(
        self,
        slot,
        env_dir,
        network,
        proxy_id,
        proxy_url,
        proxy_hash,
        launch_args_fn,
        *,
        egress_options=None,
    ):
        lease_lock = getattr(self, "_network_lease_lock", None)
        if lease_lock is None:
            lease_lock = threading.Lock()
            self._network_lease_lock = lease_lock
        leases = getattr(self, "_slot_networks", None)
        if leases is None:
            leases = {}
            self._slot_networks = leases
        opts = normalize_egress_options(egress_options)
        egress_key = egress_fingerprint(proxy_url, opts)
        with lease_lock:
            existing = leases.get(slot)
            if existing is not None:
                relay_alive = (
                    existing.get("relay") is None or existing["relay"].poll() is None
                )
                if (
                    existing["egress"].poll() is None
                    and relay_alive
                    and secrets.compare_digest(
                        existing.get("egress_key", existing["proxy_hash"]), egress_key
                    )
                ):
                    existing["refcount"] += 1
                    return existing
                if existing["refcount"] <= 0:
                    leases.pop(slot, None)
                    self._teardown_slot_network_lease(existing)
                else:
                    raise Failure(
                        503,
                        "gemini_egress_setup_failed",
                        stage="network_prepare",
                        reason="failed",
                    )
            lease_dir = env_dir / f".net-{secrets.token_hex(8)}"
            lease_dir.mkdir(mode=0o711)
            lease_dir.chmod(0o711)
            env_dir.chmod(0o711)
            lock = None
            relay = None
            egress = None
            gateway, guest = slot_network_addrs(slot)
            relay_port = pick_free_relay_port()
            target_host, target_port = network[2], network[3]
            relay_network = [str(slot), str(self.egress_uid), gateway, str(relay_port)]
            relay_proxy_url = rewrite_proxy_endpoint(proxy_url, gateway, relay_port)
            try:
                egress_log_path = _prepare_egress_log_path(env_dir, self.egress_uid)
                config = lease_dir / "egress.json"
                private_json(
                    config,
                    {
                        "proxy_id": proxy_id,
                        "proxy_url": relay_proxy_url,
                        "listen_tcp": "127.0.0.1:1080",
                        "listen_dns": "127.0.0.1:1053",
                        "log_file": str(egress_log_path),
                        "log_max_bytes": EGRESS_LOG_MAX_BYTES,
                        "log_max_backups": EGRESS_LOG_MAX_BACKUPS,
                        **opts,
                    },
                )
                os.chown(config, self.egress_uid, self.egress_uid)
                try:
                    lock = self.start_network(lease_dir, relay_network)
                except Failure as err:
                    raise Failure(
                        err.status,
                        err.code or "gemini_egress_setup_failed",
                        stage=err.stage or "network_prepare",
                        reason=_classify_failure_reason(err),
                    ) from err
                except (OSError, subprocess.SubprocessError) as err:
                    raise Failure(
                        503,
                        "gemini_egress_setup_failed",
                        stage="network_prepare",
                        reason=_classify_failure_reason(err),
                    ) from err
                try:
                    relay = self._start_egress_relay(
                        gateway, guest, relay_port, target_host, target_port
                    )
                except Failure as err:
                    raise Failure(
                        err.status,
                        err.code or "gemini_egress_setup_failed",
                        stage=err.stage or "relay_start",
                        reason=_classify_failure_reason(err),
                    ) from err
                except (OSError, subprocess.SubprocessError) as err:
                    raise Failure(
                        503,
                        "gemini_egress_setup_failed",
                        stage="relay_start",
                        reason=_classify_failure_reason(err),
                    ) from err
                try:
                    self._probe_egress_target(
                        target_host, target_port, gateway, relay_port, launch_args_fn
                    )
                except Failure as err:
                    raise Failure(
                        err.status,
                        err.code or "gemini_egress_setup_failed",
                        stage=err.stage or "proxy_probe",
                        reason=_classify_failure_reason(err),
                    ) from err
                except (OSError, subprocess.SubprocessError) as err:
                    raise Failure(
                        503,
                        "gemini_egress_setup_failed",
                        stage="proxy_probe",
                        reason=_classify_failure_reason(err),
                    ) from err
                try:
                    spawn = getattr(self, "spawn", lambda fn: fn())
                    egress_log_fd = _open_egress_log_fd(
                        egress_log_path, self.egress_uid
                    )
                    try:
                        egress = spawn(
                            lambda: subprocess.Popen(
                                launch_args_fn(self.egress_uid)
                                + [
                                    sys.executable,
                                    "-I",
                                    "-c",
                                    EGRESS_EXEC,
                                    str(os.getpid()),
                                    str(self.egress),
                                    "--config",
                                    str(config),
                                ],
                                env=SYSTEM_ENV,
                                stdin=subprocess.DEVNULL,
                                stdout=egress_log_fd,
                                stderr=egress_log_fd,
                            )
                        )
                    finally:
                        os.close(egress_log_fd)
                    deadline = time.monotonic() + 3
                    probe = launch_args_fn(self.egress_uid) + [
                        sys.executable,
                        "-I",
                        "-c",
                        EGRESS_READY,
                        str(self.egress_uid),
                    ]
                    while egress.poll() is None and time.monotonic() < deadline:
                        result = subprocess.run(
                            probe,
                            timeout=1,
                            env=SYSTEM_ENV,
                            stdin=subprocess.DEVNULL,
                            stdout=subprocess.DEVNULL,
                            stderr=subprocess.DEVNULL,
                        )
                        if result.returncode == 0 and egress.poll() is None:
                            break
                        time.sleep(0.05)
                    else:
                        raise Failure(
                            503,
                            "gemini_egress_setup_failed",
                            stage="egress_start",
                            reason="failed",
                        )
                except Failure as err:
                    raise Failure(
                        err.status,
                        err.code or "gemini_egress_setup_failed",
                        stage=err.stage or "egress_start",
                        reason=_classify_failure_reason(err),
                    ) from err
                except (OSError, subprocess.SubprocessError) as err:
                    raise Failure(
                        503,
                        "gemini_egress_setup_failed",
                        stage="egress_start",
                        reason=_classify_failure_reason(err),
                    ) from err
                lease = {
                    "slot": slot,
                    "directory": lease_dir,
                    "network": list(relay_network),
                    "proxy_hash": proxy_hash,
                    "egress_key": egress_key,
                    "lock": lock,
                    "relay": relay,
                    "egress": egress,
                    "egress_log": str(egress_log_path),
                    "refcount": 1,
                }
                leases[slot] = lease
                return lease
            except BaseException:
                if egress is not None:
                    if egress.poll() is None:
                        egress.kill()
                    try:
                        egress.wait(timeout=5)
                    except subprocess.TimeoutExpired:
                        pass
                if relay is not None:
                    if relay.poll() is None:
                        relay.kill()
                    try:
                        relay.wait(timeout=5)
                    except subprocess.TimeoutExpired:
                        pass
                if lock is not None:
                    try:
                        self.stop_network(lease_dir, relay_network, lock)
                    finally:
                        os.close(lock)
                shutil.rmtree(lease_dir, ignore_errors=True)
                raise

    def release_slot_network(self, slot, lease):
        if lease is None:
            return
        lease_lock = getattr(self, "_network_lease_lock", None)
        leases = getattr(self, "_slot_networks", None)
        if lease_lock is None or leases is None:
            self._teardown_slot_network_lease(lease)
            return
        with lease_lock:
            lease["refcount"] -= 1
            if lease["refcount"] > 0:
                return
            if leases.get(slot) is lease:
                leases.pop(slot, None)
        self._teardown_slot_network_lease(lease)

    def _teardown_slot_network_lease(self, lease):
        egress = lease.get("egress")
        if egress is not None:
            if egress.poll() is None:
                egress.kill()
            try:
                egress.wait(timeout=5)
            except subprocess.TimeoutExpired:
                pass
            lease["egress"] = None
        relay = lease.get("relay")
        if relay is not None:
            if relay.poll() is None:
                relay.kill()
            try:
                relay.wait(timeout=5)
            except subprocess.TimeoutExpired:
                pass
            lease["relay"] = None
        lock = lease.get("lock")
        if lock is not None:
            try:
                self.stop_network(lease["directory"], lease["network"], lock)
            finally:
                os.close(lock)
                lease["lock"] = None
        lease_dir = lease.get("directory")
        if lease_dir is not None:
            shutil.rmtree(lease_dir, ignore_errors=True)

    def _remember_runtime_proxy(self, env, proxy_url, egress_options=None):
        if not env or not isinstance(proxy_url, str) or not proxy_url:
            return
        current = self.environments.get(env["id"])
        if (
            current is None
            or self.business_evidence_identity(current)
            != self.business_evidence_identity(env)
            or current.get("business_evidence_generation")
            != env.get("business_evidence_generation")
        ):
            return
        opts = normalize_egress_options(egress_options)
        fingerprint = egress_fingerprint(proxy_url, opts)
        previous = current.get("business_evidence_egress_sha256")
        if previous != fingerprint.hex():
            if env["id"] in getattr(self, "_account_refreshing", ()):
                raise Failure(409, "gemini_operation_busy")
            # Legacy state learns its first baseline without invalidating the first
            # successful request. Subsequent changes survive runtime-cache resets.
            if previous is not None:
                self.touch_environment(current)
            current["business_evidence_egress_sha256"] = fingerprint.hex()
            self.save()
        proxies = getattr(self, "_runtime_proxies", None)
        if proxies is None:
            proxies = {}
            self._runtime_proxies = proxies
        proxies[env["id"]] = (
            env["proxy_id"],
            proxy_url,
            fingerprint,
            opts,
        )

    def _runtime_proxy_entry(self, identifier):
        cached = getattr(self, "_runtime_proxies", {}).get(identifier)
        if not cached:
            return None
        if len(cached) >= 4:
            return cached[0], cached[1], cached[2], cached[3]
        return cached[0], cached[1], cached[2], {}

    def _clear_runtime_proxy(self, identifier):
        proxies = getattr(self, "_runtime_proxies", None)
        if proxies is not None:
            proxies.pop(identifier, None)
        backoff = getattr(self, "_warm_backoff", None)
        if backoff is not None:
            backoff.pop(identifier, None)

    def _can_keep_resident(self, env):
        if not env or env.get("auth_method", "oauth") != "oauth":
            return False
        if env.get("auth_state") != "authorized" or env.get("oauth_imported"):
            return False
        if not env.get("profile"):
            return False
        if onboarding_gated(env):
            return False
        if (env.get("account") or {}).get("eligibility") in BLOCKING_ACCOUNT_ELIGIBILITIES:
            return False
        identifier = env["id"]
        if identifier in self.terminals:
            return False
        if getattr(self, "payload_state", None) != "installed" or self.oauth_runtime_issue() is not None:
            return False
        if self.payload_mode == "crag_subscription":
            candidate = self.license_release_candidate(env)
            if not candidate.get("permit_sha256"):
                return False
        return True

    @staticmethod
    def _initial_session_model(env, requested_model=None):
        if (
            isinstance(requested_model, str)
            and MODEL.fullmatch(requested_model)
            and not _BLOCKED_UPSTREAM_MODEL_RE.search(requested_model)
        ):
            return requested_model
        candidates = [
            candidate
            for candidate in (env.get("call_models") or ())
            if isinstance(candidate, str)
            and MODEL.fullmatch(candidate)
            and not _BLOCKED_UPSTREAM_MODEL_RE.search(candidate)
        ]
        for pattern in _PREFERRED_SESSION_MODEL_PATTERNS:
            for candidate in candidates:
                if pattern.fullmatch(candidate):
                    return candidate
        for candidate in candidates:
            if candidate.lower().startswith("gemini-"):
                return candidate
        if candidates:
            return candidates[0]
        return NATIVE_DEFAULT_MODEL

    def _schedule_warm_locked(self, identifier, model=None, force=False):
        if getattr(self, "_maintenance_draining", False):
            return False
        env = self.environments.get(identifier)
        if not self._can_keep_resident(env):
            return False
        cached = self._runtime_proxy_entry(identifier)
        if not cached or cached[0] != env["proxy_id"]:
            return False
        _, _, egress_key, _ = cached
        existing = self.native_sessions.get(identifier)
        if (
            existing is not None
            and getattr(existing, "max_concurrency", 1) == env_concurrency(env, self.runtime_policy)
            and secrets.compare_digest(_session_egress_key(existing), egress_key)
            and existing.is_alive()
            and not existing.is_severely_unhealthy()
        ):
            return False
        warming = getattr(self, "_warming", None)
        if warming is None:
            warming = set()
            self._warming = warming
        if identifier in warming:
            return False
        backoff = getattr(self, "_warm_backoff", None)
        if backoff is None:
            backoff = {}
            self._warm_backoff = backoff
        if not force:
            entry = backoff.get(identifier)
            if entry and time.monotonic() < entry[1]:
                return False
        warming.add(identifier)
        worker = threading.Thread(
            target=self._warm_worker,
            args=(identifier, model),
            name=f"gemini-warm-{identifier[-8:]}",
            daemon=True,
        )
        worker.start()
        return True

    def _record_warm_failure_locked(self, identifier):
        backoff = getattr(self, "_warm_backoff", None)
        if backoff is None:
            backoff = {}
            self._warm_backoff = backoff
        fails = backoff.get(identifier, (0, 0.0))[0] + 1
        delay = min(
            NATIVE_WARM_BACKOFF_MAX,
            NATIVE_WARM_BACKOFF_MIN * (2 ** min(fails - 1, 5)),
        )
        backoff[identifier] = (fails, time.monotonic() + delay)
        return fails, delay

    def _schedule_reauth_check_locked(self, identifier):
        env = self.environments.get(identifier)
        if (
            not env
            or identifier in getattr(self, "_provisioning", ())
            or identifier in self._account_refreshing
            or env.get("auth_method", "oauth") != "oauth"
            or env.get("oauth_imported")
            or env.get("auth_state") != "authorized"
            or not env.get("profile")
            or onboarding_gated(env)
        ):
            return False
        cached = self._runtime_proxy_entry(identifier)
        if not cached or cached[0] != env["proxy_id"]:
            return False
        proxy_url, egress_opts = cached[1], cached[3]
        health = self._profile_credential_health(env, skew_seconds=0)
        if not health or health.get("state") not in (
            "expired_refreshable",
            "expired",
            "missing",
        ):
            return False
        checking = getattr(self, "_reauth_checking", None)
        if checking is None:
            checking = set()
            self._reauth_checking = checking
        if identifier in checking:
            return False
        cooldowns = getattr(self, "_reauth_check_next_at", None)
        if cooldowns is None:
            cooldowns = {}
            self._reauth_check_next_at = cooldowns
        now_mono = time.monotonic()
        if now_mono < cooldowns.get(identifier, 0.0):
            return False
        target = (env, self.business_inference_binding(env))
        checking.add(identifier)
        cooldowns[identifier] = now_mono + 120.0

        def _worker():
            try:
                with self.lock:
                    cur = self.environments.get(identifier)
                    if cur is not env or cur.get("auth_state") != "authorized":
                        return
                    snapshot = dict(self._refresh_target_locked(cur, target))
                self.refresh_account(
                    snapshot,
                    proxy_url,
                    auto_pull_models=False,
                    periodic=True,
                    refresh_target=target,
                    **({"egress_options": egress_opts} if egress_opts else {}),
                )
            except Exception as exc:
                detail = (
                    f"{exc.status} {exc.code}"
                    if isinstance(exc, Failure) and exc.code
                    else str(exc.status)
                    if isinstance(exc, Failure)
                    else str(exc)
                )
                if proxy_url and proxy_url in detail:
                    detail = detail.replace(proxy_url, "[redacted]")
                detail = " ".join(detail.splitlines()).strip()
                err = f"{type(exc).__name__}: {detail}" if detail else type(exc).__name__
                print(
                    f"Gemini re-auth check failed env={identifier} error={err}",
                    file=sys.stderr,
                )
            finally:
                with self.lock:
                    getattr(self, "_reauth_checking", set()).discard(identifier)

        try:
            threading.Thread(
                target=_worker, name=f"gemini-reauth-{identifier[-8:]}", daemon=True
            ).start()
        except BaseException:
            checking.discard(identifier)
            cooldowns.pop(identifier, None)
            raise
        return True

    def _warm_worker(self, identifier, model=None):
        try:
            with self._session_lock(identifier):
                with self.lock:
                    env = self.environments.get(identifier)
                    if not self._can_keep_resident(env):
                        return
                    cached = self._runtime_proxy_entry(identifier)
                    if not cached or cached[0] != env["proxy_id"]:
                        return
                    proxy_id, proxy_url, egress_key, egress_opts = cached
                    existing = self.native_sessions.get(identifier)
                    desired_concurrency = env_concurrency(env, self.runtime_policy)
                    if (
                        existing is not None
                        and getattr(existing, "max_concurrency", 1) == desired_concurrency
                        and secrets.compare_digest(_session_egress_key(existing), egress_key)
                        and existing.is_alive()
                        and not existing.is_severely_unhealthy()
                    ):
                        return
                    uid = self.env_uid(env)
                    profile = env.get("profile")
                    auth = profile and profile_secrets(
                        self.directory / identifier / profile, uid, include_raw=True
                    )
                    if not auth:
                        return
                    env_snapshot = dict(env)
                    initial_model = self._initial_session_model(env_snapshot, model)
                    if existing is not None and not self.active_infers.get(identifier):
                        self.stop_native_session(identifier)
                session = NativeSession(
                    self,
                    env_snapshot,
                    proxy_url,
                    auth,
                    initial_model,
                    **({"egress_options": egress_opts} if egress_opts else {}),
                )
                keep = False
                try:
                    with self.lock:
                        current_env = self.environments.get(identifier)
                        current_cached = self._runtime_proxy_entry(identifier)
                        already = self.native_sessions.get(identifier)
                        if (
                            current_env is not None
                            and self._can_keep_resident(current_env)
                            and current_env["proxy_id"] == proxy_id
                            and current_cached is not None
                            and secrets.compare_digest(current_cached[2], egress_key)
                            and env_concurrency(current_env, self.runtime_policy) == desired_concurrency
                            and (already is None or not already.is_alive())
                        ):
                            if already is not None:
                                self.stop_native_session(identifier)
                            self.native_sessions[identifier] = session
                            keep = True
                finally:
                    if not keep:
                        session.close()
        except BaseException:
            with self.lock:
                self._record_warm_failure_locked(identifier)
        finally:
            with self.lock:
                getattr(self, "_warming", set()).discard(identifier)

    def _schedule_provision_locked(self, identifier, proxy_url, egress_options=None):
        env = self.environments.get(identifier)
        if (
            not env
            or env.get("auth_method", "oauth") != "oauth"
            or env.get("oauth_imported")
            or env.get("auth_state") != "authorized"
            or not env.get("profile")
            or self.egress is None
            or self.oauth_runtime_issue() is not None
            # A gated environment is provisioned by its explicit onboarding steps only.
            or onboarding_gated(env)
        ):
            return False
        has_models = bool(env.get("call_models"))
        account_obj = env.get("account") if isinstance(env.get("account"), dict) else {}
        has_plan = bool(account_obj.get("plan"))
        if (
            account_obj.get("http_status") == 429
            or account_obj.get("error_code") == "gemini_quota_exhausted"
            or account_obj.get("eligibility") in BLOCKING_ACCOUNT_ELIGIBILITIES
        ):
            return False
        if has_models and (has_plan or account_obj.get("state") == "ok"):
            return False
        provisioning = getattr(self, "_provisioning", None)
        if provisioning is None:
            provisioning = set()
            self._provisioning = provisioning
        if identifier in provisioning or identifier in getattr(self, "_reauth_checking", ()):
            return False
        cooldowns = getattr(self, "_provision_next_at", None)
        if cooldowns is None:
            cooldowns = {}
            self._provision_next_at = cooldowns
        now = time.monotonic()
        if now < cooldowns.get(identifier, 0.0):
            return False
        provisioning.add(identifier)
        cooldowns[identifier] = now + (300.0 if has_models else 60.0)
        opts = normalize_egress_options(egress_options)
        worker = threading.Thread(
            target=self._provision_worker,
            args=(identifier, proxy_url, opts, (env, self.business_inference_binding(env))),
            name=f"gemini-prov-{identifier[-8:]}",
            daemon=True,
        )
        try:
            worker.start()
        except BaseException:
            provisioning.discard(identifier)
            cooldowns.pop(identifier, None)
            raise
        return True

    def _provision_worker(self, identifier, proxy_url, egress_options, target):
        reserved = False
        try:
            with self._timed_lock("provision_select"):
                env = self.environments.get(identifier)
                if (
                    not env
                    or identifier in self._account_refreshing
                    or identifier in self._token_refreshing
                    or identifier in self.terminals
                    or self._maintenance_draining
                    or onboarding_gated(env)
                    or env.get("auth_method", "oauth") != "oauth"
                    or env.get("oauth_imported")
                    or env.get("auth_state") != "authorized"
                    or not env.get("profile")
                ):
                    return
                account_obj = env.get("account") if isinstance(env.get("account"), dict) else {}
                if (
                    account_obj.get("http_status") == 429
                    or account_obj.get("error_code") == "gemini_quota_exhausted"
                    or account_obj.get("eligibility") in BLOCKING_ACCOUNT_ELIGIBILITIES
                ):
                    return
                if env.get("call_models") and (
                    account_obj.get("plan") or account_obj.get("state") == "ok"
                ):
                    return
                self._refresh_target_locked(env, target)
                snapshot = dict(env)
                self._account_refreshing.add(identifier)
                reserved = True
            self._post_auth_provision(snapshot, proxy_url, refresh_target=target,
                                      egress_options=egress_options)
        except Exception as exc:
            print(f"Gemini host stage=provision error={type(exc).__name__}", file=sys.stderr)
        finally:
            with self._timed_lock("provision_finish"):
                if reserved:
                    self._account_refreshing.discard(identifier)
                getattr(self, "_provisioning", set()).discard(identifier)

    def _clear_eligibility_on_inference_success_locked(
        self, identifier, *, force_verify=False, mark_verified=True
    ):
        env = self.environments.get(identifier)
        if not env or onboarding_gated(env):
            return False
        account = env.get("account")
        if not isinstance(account, dict):
            return False
        had_blocking = (
            account.get("eligibility") in BLOCKING_ACCOUNT_ELIGIBILITIES
            or "validation_url" in account
            or "appeal_url" in account
            or "upstream_reason" in account
            or account.get("http_status") == 403
            or account.get("error_code")
            in (
                "gemini_account_verification_required",
                "gemini_location_unsupported",
                "gemini_client_unsupported",
                "gemini_account_ineligible",
                "gemini_account_suspended",
            )
        )
        if not had_blocking and not force_verify:
            return False
        account.pop("eligibility", None)
        account.pop("validation_url", None)
        account.pop("appeal_url", None)
        account.pop("upstream_reason", None)
        account.pop("error_code", None)
        account.pop("error_message", None)
        account.pop("http_status", None)
        ts = now()
        account["checked_at"] = ts
        if mark_verified:
            account["eligibility_verified_at"] = ts
        if account.get("state") not in ("ok", "partial"):
            account["state"] = "ok"
        # Persist without invalidating last_inference binding (do not mutate updated_at).
        private_json(self.state_file, self.environments)
        self._schedule_warm_locked(identifier, force=True)
        return True

    @staticmethod
    def _extract_action_urls_from_raw_log(raw):
        if not isinstance(raw, str) or not raw:
            return None
        json_pat = re.compile(
            r'(?:\\)?"(?:validation_url|validationUrl|verification_url|verificationUrl|appeal_url|appealUrl)(?:\\)?"\s*:\s*(?:\\)?"([^"\r\n]+?)(?:\\)?"'
        )
        bare_pat = re.compile(
            r"https://(?:accounts\.google\.com|support\.google\.com|forms\.gle)/(?:\\u00[0-9a-fA-F]{2}|\\/|[^\s\"'<>\\])+"
        )
        best_validation = None
        best_appeal = None
        for pat, group_index in ((json_pat, 1), (bare_pat, 0)):
            for match in pat.finditer(raw):
                candidate = (
                    match.group(group_index)
                    .replace(r"\u0026", "&")
                    .replace(r"\u003d", "=")
                    .replace(r"\/", "/")
                    .replace(r"\"", '"')
                    .rstrip("\\")
                    .strip()
                )
                safe = _safe_error_action_url(candidate)
                if not safe:
                    continue
                if safe.startswith("https://accounts.google.com/"):
                    best_validation = safe
                elif best_appeal is None or not safe.startswith("https://accounts.google.com/"):
                    best_appeal = safe
        return best_validation or best_appeal

    def _collect_cli_log_dirs(self, env, *, session=None):
        dirs = []
        seen = set()

        def add_dir(path):
            if path is None:
                return
            key = str(path)
            if key in seen:
                return
            seen.add(key)
            dirs.append(Path(path))

        env_id = env.get("id") if isinstance(env, dict) else None
        profile_name = env.get("profile") if isinstance(env, dict) else None
        host_dir = getattr(self, "directory", None)
        if host_dir is not None and isinstance(env_id, str) and env_id:
            if isinstance(profile_name, str) and profile_name:
                add_dir(Path(host_dir) / env_id / profile_name / "home" / ".gemini" / "antigravity-cli" / "log")
            shards_root = Path(host_dir) / "_shards"
            try:
                if shards_root.is_dir() and not shards_root.is_symlink():
                    for shard_dir in shards_root.iterdir():
                        try:
                            if shard_dir.is_symlink() or not shard_dir.is_dir():
                                continue
                            add_dir(shard_dir / "accounts" / env_id / "home" / ".gemini" / "antigravity-cli" / "log")
                        except OSError:
                            continue
            except OSError:
                pass
        shards = getattr(self, "daemon_shards", None)
        if isinstance(shards, dict) and isinstance(env_id, str) and env_id:
            for shard in list(shards.values()):
                acc_root = getattr(shard, "accounts_root", None)
                if acc_root is not None:
                    add_dir(Path(acc_root) / env_id / "home" / ".gemini" / "antigravity-cli" / "log")
        if session is not None:
            sess_dir = getattr(session, "directory", None)
            if sess_dir is not None:
                add_dir(Path(sess_dir) / "home" / ".gemini" / "antigravity-cli" / "log")
            native_dir = getattr(session, "native_dir", None)
            if native_dir is not None:
                add_dir(Path(native_dir))
                add_dir(Path(native_dir) / "acc")
        return dirs

    def _extract_validation_url_from_cli_logs(self, env, *, session=None):
        if not isinstance(env, dict):
            return None
        env_id = env.get("id")
        active_session = session
        if active_session is None and isinstance(env_id, str) and env_id:
            native_sessions = getattr(self, "native_sessions", None)
            if isinstance(native_sessions, dict):
                active_session = native_sessions.get(env_id)
        if active_session is not None:
            diag = getattr(active_session, "native_diagnostic", None)
            if diag is not None:
                try:
                    diag_url = _safe_error_action_url(
                        native_module().poll_diagnostic_url(diag, final=True)
                    )
                    if diag_url:
                        return diag_url
                except Exception:
                    pass
        candidates = []
        for log_dir in self._collect_cli_log_dirs(env, session=active_session):
            try:
                if log_dir.is_symlink():
                    continue
                dir_stat = log_dir.lstat()
                if not stat.S_ISDIR(dir_stat.st_mode):
                    continue
                for entry in log_dir.iterdir():
                    if not entry.name.endswith(".log"):
                        continue
                    try:
                        info = entry.lstat()
                    except OSError:
                        continue
                    if stat.S_ISREG(info.st_mode):
                        candidates.append((info.st_mtime_ns, entry))
            except OSError:
                continue
        candidates.sort(key=lambda item: item[0], reverse=True)
        for _, log_path in candidates[:6]:
            fd = None
            try:
                fd = os.open(log_path, os.O_RDONLY | os.O_NOFOLLOW)
                info = os.fstat(fd)
                if not stat.S_ISREG(info.st_mode):
                    continue
                size = info.st_size
                if size <= 0:
                    continue
                tail_bytes = min(size, 65536)
                if size > tail_bytes:
                    os.lseek(fd, size - tail_bytes, os.SEEK_SET)
                raw = os.read(fd, tail_bytes).decode("utf-8", "replace")
            except OSError:
                continue
            finally:
                if fd is not None:
                    os.close(fd)
            safe = self._extract_action_urls_from_raw_log(raw)
            if safe:
                return safe
        return None

    def _resolve_verification_action_urls(
        self,
        env,
        *,
        proxy_url=None,
        model=None,
        session=None,
        error_code=None,
        timeout=10,
        allow_network_probe=True,
    ):
        if not isinstance(env, dict):
            return {}
        fields = {}

        def _merge(val):
            for k, v in _action_url_fields(val).items():
                fields.setdefault(k, v)

        _merge(self._extract_validation_url_from_cli_logs(env, session=session))
        account = env.get("account") if isinstance(env.get("account"), dict) else {}
        _merge(account.get("validation_url"))
        _merge(account.get("appeal_url"))
        eff_error_code = (
            error_code
            if isinstance(error_code, str) and error_code
            else account.get("error_code")
        )
        if not eff_error_code:
            ob = env.get("onboarding")
            steps = ob.get("steps") if isinstance(ob, dict) else None
            if isinstance(steps, dict):
                cur = ob.get("current_step")
                cur_step = steps.get(cur) if isinstance(cur, str) else None
                if isinstance(cur_step, dict) and cur_step.get("status") == "failed":
                    eff_error_code = cur_step.get("error_code")
        if eff_error_code == "gemini_account_suspended":
            has_needed_urls = "appeal_url" in fields
        elif eff_error_code == "gemini_account_ineligible":
            has_needed_urls = bool(fields)
        else:
            has_needed_urls = "validation_url" in fields
        if has_needed_urls or not allow_network_probe:
            return fields
        env_id = env.get("id")
        profile_name = env.get("profile")
        if (
            not isinstance(env_id, str)
            or not env_id
            or not isinstance(profile_name, str)
            or not profile_name
            or env.get("auth_method", "oauth") != "oauth"
            or env.get("oauth_imported")
        ):
            return fields
        eff_proxy = proxy_url if isinstance(proxy_url, str) and proxy_url.strip() else None
        if eff_proxy is None:
            entry = self._runtime_proxy_entry(env_id)
            if entry and entry[0] == env.get("proxy_id"):
                eff_proxy = entry[1]
        if not eff_proxy:
            return fields
        now_mono = time.monotonic()
        eff_timeout = max(5, min(16, int(timeout)))
        probe_cache = getattr(self, "_validation_url_probe_at", None)
        if probe_cache is None:
            probe_cache = {}
            self._validation_url_probe_at = probe_cache
        probe_key = (env_id, eff_error_code or "")
        last_entry = probe_cache.get(probe_key)
        if isinstance(last_entry, tuple) and len(last_entry) == 2:
            last_probe, prev_timeout = last_entry
        elif isinstance(last_entry, (int, float)):
            last_probe, prev_timeout = last_entry, 0
        else:
            last_probe, prev_timeout = None, 0
        if (
            isinstance(last_probe, (int, float))
            and now_mono - last_probe < 2.0
            and eff_timeout < prev_timeout + 4
        ):
            return fields
        host_dir = getattr(self, "directory", None)
        if host_dir is None:
            return fields
        self._heal_env_dir_perms(env)
        profile_dir = Path(host_dir) / env_id / profile_name
        env_platform = env_computer_platform(env)
        try:
            res = read_account(
                self.env_uid(env),
                eff_proxy,
                "oauth-validation-url",
                profile=profile_dir,
                timeout=eff_timeout,
                agy_path=self._agy_path(),
                platform=env_platform,
                model=model,
                project_id=account.get("project_id"),
            )
        except (Failure, OSError, subprocess.SubprocessError, ValueError, RuntimeError):
            probe_cache[probe_key] = (time.monotonic(), eff_timeout)
            return fields
        if isinstance(res, dict):
            _merge(res.get("validation_url"))
            _merge(res.get("appeal_url"))
        if fields:
            probe_cache.pop(probe_key, None)
        else:
            probe_cache[probe_key] = (time.monotonic(), eff_timeout)
        return fields

    def _resolve_verification_action_url(
        self,
        env,
        *,
        proxy_url=None,
        model=None,
        session=None,
        timeout=10,
        allow_network_probe=True,
    ):
        fields = self._resolve_verification_action_urls(
            env,
            proxy_url=proxy_url,
            model=model,
            session=session,
            timeout=timeout,
            allow_network_probe=allow_network_probe,
        )
        return fields.get("validation_url") or fields.get("appeal_url")

    def _clear_eligibility_verified_on_failure_locked(
        self,
        identifier,
        error_code,
        *,
        detail=None,
        upstream_reason=None,
        validation_url=None,
    ):
        if error_code not in (
            "gemini_account_verification_required",
            "gemini_location_unsupported",
            "gemini_client_unsupported",
            "gemini_account_ineligible",
            "gemini_account_suspended",
        ):
            return
        env = self.environments.get(identifier)
        account = env.get("account") if isinstance(env, dict) else None
        if not isinstance(account, dict):
            return
        mapped = {
            "gemini_account_verification_required": "verification_required",
            "gemini_location_unsupported": "location_unsupported",
            "gemini_client_unsupported": "client_unsupported",
            "gemini_account_ineligible": "ineligible",
            "gemini_account_suspended": "ineligible",
        }[error_code]
        safe_detail = _sanitize_host_error_detail(detail)
        safe_reason = _normalize_error_reason(upstream_reason)
        if error_code == "gemini_account_suspended" and not safe_reason:
            safe_reason = "ACCOUNT_SUSPENDED"
        safe_url = _safe_error_action_url(validation_url)
        if safe_url is None and error_code == "gemini_account_verification_required":
            safe_url = self._extract_validation_url_from_cli_logs(env)
        account.pop("eligibility_verified_at", None)
        account["eligibility"] = mapped
        account["error_code"] = error_code
        if safe_detail:
            account["error_message"] = safe_detail
        if safe_reason:
            account["upstream_reason"] = safe_reason
        else:
            account.pop("upstream_reason", None)
        if safe_url:
            if safe_url.startswith("https://accounts.google.com/"):
                account["validation_url"] = safe_url
            else:
                account["appeal_url"] = safe_url
        account["checked_at"] = now()
        private_json(self.state_file, self.environments)

    def _probe_eligibility_via_inference(
        self, env_snapshot, proxy_url, auth, model, *, egress_options=None
    ):
        identifier = env_snapshot["id"]
        request_id = f"elig-{secrets.token_hex(8)}"
        ctx = {
            "identifier": identifier,
            "env": env_snapshot,
            "proxy_url": proxy_url,
            "egress_options": normalize_egress_options(egress_options),
            "auth": auth,
            "model": model,
            "request_id": request_id,
            "native_body": {
                "model": model,
                "contents": [{"role": "user", "parts": [{"text": "ping"}]}],
            },
        }
        conn = None
        try:
            session = self._acquire_native_session(ctx)
            conn, response = session.open_stream(
                request_id, ctx["native_body"], model=model
            )
            frames = []
            pending = bytearray()
            total = 0
            while True:
                chunk = response.read1(16384)
                if not chunk:
                    break
                total += len(chunk)
                if total > native_module().MAX_SSE:
                    return False, "gemini_inference_output_limit"
                pending.extend(chunk)
                while True:
                    b_lf = pending.find(b"\n\n")
                    b_crlf = pending.find(b"\r\n\r\n")
                    if b_crlf >= 0 and (b_lf < 0 or b_crlf < b_lf):
                        boundary, width = b_crlf, 4
                    elif b_lf >= 0:
                        boundary, width = b_lf, 2
                    else:
                        break
                    frames.append(bytes(pending[: boundary + width]))
                    del pending[: boundary + width]
            native_module().parse_sse(frames)
            return True, None
        except native_module().NativeFailure as err:
            return False, err.code
        except (Failure, OSError, TimeoutError, ValueError):
            return False, "gemini_inference_failed"
        finally:
            if conn is not None:
                try:
                    conn.close()
                except OSError:
                    pass

    def _schedule_eligibility_probe_locked(self, identifier):
        interval = int(
            self.runtime_policy.get(
                "eligibility_probe_interval_secs", int(ELIGIBILITY_PROBE_INTERVAL)
            )
        )
        if interval <= 0:
            return False
        env = self.environments.get(identifier)
        if (
            not env
            or env.get("auth_method", "oauth") != "oauth"
            or env.get("oauth_imported")
            or env.get("auth_state") != "authorized"
            or not env.get("profile")
            or onboarding_gated(env)
        ):
            return False
        eligibility = (env.get("account") or {}).get("eligibility")
        if eligibility not in BLOCKING_ACCOUNT_ELIGIBILITIES:
            return False
        cached = self._runtime_proxy_entry(identifier)
        if not cached or cached[0] != env["proxy_id"]:
            return False
        proxy_url, egress_opts = cached[1], cached[3]
        probing = getattr(self, "_eligibility_probing", None)
        if probing is None:
            probing = set()
            self._eligibility_probing = probing
        if identifier in probing:
            return False
        cooldowns = getattr(self, "_eligibility_probe_next_at", None)
        if cooldowns is None:
            cooldowns = {}
            self._eligibility_probe_next_at = cooldowns
        now_mono = time.monotonic()
        if now_mono < cooldowns.get(identifier, 0.0):
            return False
        probing.add(identifier)
        cooldowns[identifier] = now_mono + float(interval)

        def _worker():
            try:
                with self.lock:
                    cur = self.environments.get(identifier)
                    if (
                        not cur
                        or cur.get("auth_state") != "authorized"
                        or self.running(identifier)
                        or identifier in self.terminals
                    ):
                        return
                    target_env = cur
                # First refresh upstream account metadata (loadCodeAssist).
                self.refresh_account(
                    target_env,
                    proxy_url,
                    auto_pull_models=False,
                    periodic=True,
                    **({"egress_options": egress_opts} if egress_opts else {}),
                )
                # If still marked blocked (e.g. stale loadCodeAssist VALIDATION_REQUIRED),
                # run a real inference probe when runtime is ready; if inference succeeds, clear the warning.
                with self.lock:
                    cur = self.environments.get(identifier)
                    if (
                        not cur
                        or cur.get("auth_state") != "authorized"
                        or (cur.get("account") or {}).get("eligibility")
                        not in BLOCKING_ACCOUNT_ELIGIBILITIES
                        or not (cur.get("call_models") or (cur.get("account") or {}).get("models"))
                        or self.running(identifier)
                        or identifier in self.terminals
                        or getattr(self, "payload_state", None) != "installed"
                        or self.oauth_runtime_issue() is not None
                    ):
                        return
                    uid = self.env_uid(cur)
                    profile = cur.get("profile")
                    auth = profile and profile_secrets(
                        self.directory / identifier / profile, uid, include_raw=True
                    )
                    if not auth:
                        return
                    env_snapshot = dict(cur)
                    probe_model = self._initial_session_model(env_snapshot)
                ok, err_code = self._probe_eligibility_via_inference(
                    env_snapshot,
                    proxy_url,
                    auth,
                    probe_model,
                    **({"egress_options": egress_opts} if egress_opts else {}),
                )
                if ok:
                    with self.lock:
                        cur = self.environments.get(identifier)
                        if cur and cur.get("auth_state") == "authorized":
                            ts = now()
                            self.last_inference[identifier] = (
                                self.inference_binding(cur),
                                {
                                    "state": "completed",
                                    "model": probe_model,
                                    "started_at": ts,
                                    "finished_at": ts,
                                    "error_code": None,
                                },
                                hashlib.sha256(proxy_url.encode()).hexdigest(),
                            )
                            self._clear_eligibility_on_inference_success_locked(
                                identifier
                            )
                elif err_code in (
                    "gemini_account_verification_required",
                    "gemini_location_unsupported",
                    "gemini_client_unsupported",
                    "gemini_account_ineligible",
                ):
                    with self.lock:
                        self._clear_eligibility_verified_on_failure_locked(
                            identifier, err_code
                        )
            except BaseException:
                pass
            finally:
                with self.lock:
                    getattr(self, "_eligibility_probing", set()).discard(identifier)

        threading.Thread(
            target=_worker, name=f"gemini-elig-{identifier[-8:]}", daemon=True
        ).start()
        return True

    def warm_environment(self, env, proxy_url, model=None, *, egress_options=None):
        identifier = env["id"]
        if onboarding_gated(env):
            return {"warmed": False, "runtime_ready": False, "warming": False}
        opts = normalize_egress_options(egress_options)
        self._remember_runtime_proxy(env, proxy_url, opts)
        self._schedule_provision_locked(identifier, proxy_url, opts)
        self._schedule_eligibility_probe_locked(identifier)
        egress_key = egress_fingerprint(proxy_url, opts)
        existing = self.native_sessions.get(identifier)
        if existing is not None:
            same_binding = (
                getattr(existing, "max_concurrency", 1) == env_concurrency(env, self.runtime_policy)
                and secrets.compare_digest(_session_egress_key(existing), egress_key)
            )
            if not same_binding and not self.active_infers.get(identifier):
                self.stop_native_session(identifier)
                existing = None
            elif same_binding and existing.is_alive() and not existing.is_severely_unhealthy():
                ready = bool(existing.is_ready(timeout=0.5))
                return {"warmed": ready, "runtime_ready": ready, "warming": not ready}
        scheduled = self._schedule_warm_locked(identifier, model=model, force=True)
        return {
            "warmed": False,
            "runtime_ready": False,
            "warming": scheduled or (identifier in getattr(self, "_warming", set())),
        }

    def inference_binding(self, env):
        return (
            env["proxy_id"],
            env.get("profile"),
            env.get("auth_method", "oauth"),
            env.get("oauth_imported", False),
            env["auth_state"],
            env.get("updated_at"),
            self.payload_version,
        )

    @staticmethod
    def business_evidence_identity(env):
        return (
            env["proxy_id"],
            env.get("profile"),
            env.get("auth_method", "oauth"),
            env.get("oauth_imported", False),
            env["auth_state"],
        )

    def business_inference_binding(self, env):
        # Metadata refreshes update updated_at, but do not change authorization.
        # A persisted random epoch prevents same-second changes from resurrecting
        # an older proof when the visible identity fields return to prior values.
        return (
            env["id"],
            env.get("business_evidence_generation"),
            self.business_evidence_identity(env),
            self.payload_version,
        )

    def last_inference_view(self, env):
        entry = self.last_inference.get(env["id"])
        if entry and entry[0] == self.inference_binding(env):
            return {
                "last_inference": entry[1].copy(),
                "last_inference_proxy_sha256": entry[2],
            }
        return {"last_inference": None}

    @staticmethod
    def finish_inference(
        evidence,
        state,
        code=None,
        *,
        detail=None,
        upstream_reason=None,
        validation_url=None,
        appeal_url=None,
    ):
        if state == "failed" and code == "gemini_inference_cancelled":
            state = "cancelled"
        safe_detail = (
            _sanitize_host_error_detail(detail) if state == "failed" else None
        )
        safe_reason = (
            _normalize_error_reason(upstream_reason) if state == "failed" else None
        )
        evidence.update(
            state=state,
            finished_at=now(),
            error_code=(
                code
                if isinstance(code, str) and code in INFERENCE_ERROR_CODES
                else None
            ),
        )
        if safe_detail and safe_detail != code:
            evidence["error_detail"] = safe_detail
        else:
            evidence.pop("error_detail", None)
        if safe_reason:
            evidence["upstream_reason"] = safe_reason
        else:
            evidence.pop("upstream_reason", None)
        action_fields = {}
        if state == "failed":
            action_fields.update(_action_url_fields(validation_url))
            action_fields.update(_action_url_fields(appeal_url))
        if "validation_url" in action_fields:
            evidence["validation_url"] = action_fields["validation_url"]
        else:
            evidence.pop("validation_url", None)
        if "appeal_url" in action_fields:
            evidence["appeal_url"] = action_fields["appeal_url"]
        else:
            evidence.pop("appeal_url", None)

    def touch_environment(self, env, *, invalidate_business=True):
        # Keep host-test lifecycle unchanged; business proofs use a separate epoch.
        self.last_inference.pop(env["id"], None)
        if invalidate_business:
            env["business_evidence_generation"] = secrets.token_hex(16)
        env["updated_at"] = now()

    def _session_lock(self, identifier):
        with self.lock:
            locks = getattr(self, "_session_locks", None)
            if locks is None:
                locks = {}
                self._session_locks = locks
            lock = locks.get(identifier)
            if lock is None:
                lock = threading.Lock()
                locks[identifier] = lock
            return lock

    def stop_native_session(self, identifier):
        session = self.native_sessions.pop(identifier, None)
        if session is not None:
            session.close()

    def cancel_infer(self, identifier, request_id=None):
        slots = self.active_infers.get(identifier)
        if not slots:
            return False
        if request_id is not None:
            entry = slots.get(request_id)
            if not entry:
                return False
            targets = [entry]
        else:
            targets = list(slots.values())
        for entry in targets:
            entry["cancel_event"].set()
            cancel_fn = entry.get("cancel_fn")
            if callable(cancel_fn):
                try:
                    cancel_fn()
                except Exception:
                    pass
        return bool(targets)

    def stop_run(self, identifier):
        entry = self.runs.pop(identifier, None)
        if entry and entry["process"] is not None:
            self.finish_inference(
                entry["evidence"], "cancelled", "gemini_inference_cancelled"
            )
            entry["process"].close()

    def running(self, identifier):
        if (self.active_infers.get(identifier) or identifier in self._onboarding_active()
                or identifier in getattr(self, "_smoke_draining", ())):
            return True
        entry = self.runs.get(identifier)
        return bool(entry and entry["process"] is not None)

    def update_run(self, entry):
        if entry["process"] is None:
            return entry["result"]
        result = entry["process"].poll()
        if result["state"] != "running" or time.monotonic() >= entry["deadline"]:
            result = (
                result
                if result["state"] != "running"
                else {
                    "state": "failed",
                    "text": "",
                    "error": {
                        "code": "gemini_inference_timeout",
                        "message": "Gemini request timed out",
                    },
                }
            )
            error = result.get("error") if result["state"] == "failed" else None
            err_code = error.get("code") if isinstance(error, dict) else None
            err_detail = error.get("message") if isinstance(error, dict) else None
            err_reason = error.get("upstream_reason") if isinstance(error, dict) else None
            err_url = (
                error.get("validation_url") or error.get("appeal_url")
                if isinstance(error, dict)
                else None
            )
            self.finish_inference(
                entry["evidence"],
                result["state"],
                err_code,
                detail=err_detail,
                upstream_reason=err_reason,
                validation_url=err_url,
            )
            for env_id, item in getattr(self, "runs", {}).items():
                if item is entry:
                    if result["state"] == "completed":
                        self._clear_eligibility_on_inference_success_locked(env_id)
                    elif result["state"] == "failed" and err_code:
                        self._clear_eligibility_verified_on_failure_locked(
                            env_id,
                            err_code,
                            detail=err_detail,
                            upstream_reason=err_reason,
                            validation_url=err_url,
                        )
                    break
            entry["process"].close()
            entry["process"] = None
            entry["result"] = result
            entry["deadline"] = time.monotonic() + RUN_TTL
            return entry["result"]
        return result

    def operation_account(
        self, env, *, allow_concurrent_infer=False, allow_reauth_probe=False
    ):
        self.ensure_payload(legacy_install=False)
        allowed_states = (
            ("authorized", "reauth_required")
            if allow_reauth_probe
            else ("authorized",)
        )
        if env["auth_state"] not in allowed_states:
            code = (
                "gemini_api_key_invalid"
                if env.get("auth_method") == "api_key"
                else "gemini_oauth_required"
            )
            raise Failure(409, code)
        identifier = env["id"]
        run_entry = self.runs.get(identifier)
        run_active = bool(run_entry and run_entry["process"] is not None)
        active_slots = len(self.active_infers.get(identifier, {}))
        infer_busy = (
            active_slots >= env_concurrency(env, self.runtime_policy)
            if allow_concurrent_infer
            else active_slots > 0
        )
        if (
            run_active
            or infer_busy
            or identifier in self.terminals
        ):
            raise Failure(409, "gemini_operation_busy")
        uid = self.env_uid(env)
        directory = self.directory / identifier
        if env.get("auth_method") == "api_key":
            key = json.loads(read_root_file(directory / "credential.json", 1024)).get(
                "api_key"
            )
            if isinstance(key, str) and API_KEY.fullmatch(key):
                return uid, key, None
            raise Failure(409, "gemini_api_key_invalid")
        profile = env.get("profile")
        if profile:
            self._heal_env_dir_perms(env)
        auth = profile and profile_secrets(directory / profile, uid, include_raw=True)
        if not auth:
            raise Failure(409, "gemini_oauth_required")
        issue = self.oauth_runtime_issue()
        if issue:
            raise Failure(503, issue)
        return uid, None, auth

    @staticmethod
    def _token_expiry_ts(raw_bytes):
        if not isinstance(raw_bytes, (bytes, bytearray)) or not raw_bytes:
            return None
        try:
            data = json.loads(raw_bytes)
        except (ValueError, UnicodeDecodeError):
            return None
        expiry = _token_expiry_ms(data)
        return expiry / 1000 if expiry is not None else None

    def _sync_profile_token(self, env, run, *, initial_bytes=None):
        profile_name = env.get("profile")
        if not profile_name or env.get("auth_method", "oauth") != "oauth":
            return False
        uid = self.env_uid(env)
        updated = profile_secrets(run.directory, uid, include_raw=True)
        if not updated:
            return False
        _, new_bytes = updated
        if initial_bytes is not None and new_bytes == initial_bytes:
            return False
        source_layout = _token_layout(new_bytes)
        if isinstance(initial_bytes, _ProfileToken):
            if source_layout != _runtime_token_layout(initial_bytes):
                return False
            source_layout = _token_layout(initial_bytes)
        profile_dir = self.directory / env["id"] / profile_name
        flags = os.O_RDWR | os.O_CREAT | os.O_NOFOLLOW | os.O_NONBLOCK
        try:
            with token_directory(profile_dir, host_uid=uid) as dir_fd, os.fdopen(
                os.open(".oauth-refresh.lock", flags, 0o600, dir_fd=dir_fd), "r+b"
            ) as lock:
                info = os.fstat(lock.fileno())
                if not stat.S_ISREG(info.st_mode) or info.st_nlink != 1:
                    return False
                os.fchown(lock.fileno(), uid, uid)
                fcntl.flock(lock.fileno(), fcntl.LOCK_EX)
                doc, name, current, marker = read_profile_token(dir_fd, uid)
                if doc is None or (name, marker) != source_layout or current == new_bytes:
                    return False
                incoming = _nested_token_doc(json.loads(new_bytes))
                identities = _profile_emails(doc) | _profile_emails(incoming)
                if initial_bytes is not None and current != initial_bytes:
                    initial = _nested_token_doc(json.loads(initial_bytes))
                    identities.update(_profile_emails(initial))
                    new_exp = self._token_expiry_ts(new_bytes)
                    cur_exp = self._token_expiry_ts(current)
                    if new_exp is None or (cur_exp is not None and new_exp <= cur_exp):
                        return False
                    # A newer expiry doesn't make unchanged hints from the snapshot newer.
                    incoming = {key: value for key, value in incoming.items()
                                if key == "token" or initial.get(key) != value}
                if len(identities) > 1:
                    return False
                # AGY may emit only the credential. Keep the account type and client hints
                # from the locked document, never from a stale copy of the original HOME.
                merged = _merge_refreshed_token_doc(doc, incoming)
                original = json.loads(current)
                if "token" not in original:
                    merged.update(merged.pop("token"))
                encoded = json.dumps(merged).encode()
                if len(encoded) > 16384 or merged == original:
                    return False
                _atomic_write_bytes_in_dir_fd(
                    dir_fd, name, encoded, mode=0o600, uid=uid, require_existing=True,
                    expected_token=(name, current, marker),
                )
                return True
        except (OSError, ValueError):
            return False

    def _profile_credential_health(self, env, *, skew_seconds=TOKEN_REFRESH_SKEW_SECONDS):
        profile_name = env.get("profile")
        if not profile_name or env.get("auth_method", "oauth") != "oauth":
            return None
        uid = self.env_uid(env)
        loaded = profile_secrets(
            self.directory / env["id"] / profile_name, uid, include_raw=True
        )
        if not loaded:
            return {
                "present": False,
                "state": "missing",
                "has_access": False,
                "has_refresh": False,
                "needs_refresh": True,
                "expires_at": None,
            }
        try:
            data = json.loads(loaded[1])
        except (ValueError, UnicodeDecodeError):
            return {
                "present": False,
                "state": "missing",
                "has_access": False,
                "has_refresh": False,
                "needs_refresh": True,
                "expires_at": None,
            }
        token = data.get("token") if isinstance(data, dict) and isinstance(data.get("token"), dict) else data
        if not isinstance(token, dict):
            return {
                "present": False,
                "state": "missing",
                "has_access": False,
                "has_refresh": False,
                "needs_refresh": True,
                "expires_at": None,
            }
        access = token.get("access_token") or token.get("accessToken")
        refresh = token.get("refresh_token") or token.get("refreshToken")
        has_access = isinstance(access, str) and bool(access.strip())
        has_refresh = isinstance(refresh, str) and bool(refresh.strip())
        expires_at_ms = _token_expiry_ms(data)
        expires_at_ts = expires_at_ms / 1000 if expires_at_ms is not None else None
        now_ts = time.time()
        if not has_access:
            state = "refreshable" if has_refresh else "missing"
            needs_refresh = True
        elif expires_at_ts is not None and expires_at_ts <= now_ts:
            state = "expired_refreshable" if has_refresh else "expired"
            needs_refresh = True
        elif expires_at_ts is not None and expires_at_ts <= now_ts + skew_seconds:
            state = "refresh_window"
            needs_refresh = True
        else:
            state = "fresh"
            needs_refresh = False
        return {
            "present": True,
            "state": state,
            "has_access": has_access,
            "has_refresh": has_refresh,
            "needs_refresh": needs_refresh,
            "expires_at": expires_at_ms,
        }

    def _profile_token_state(self, env):
        health = self._profile_credential_health(
            env, skew_seconds=TOKEN_REFRESH_SKEW_SECONDS
        )
        if not health or not health.get("present"):
            return False, False
        return bool(health.get("has_refresh")), bool(health.get("needs_refresh"))

    _HEADLESS_ERROR_STATUS = {
        "gemini_oauth_required": 401,
        "gemini_api_key_invalid": 401,
        "gemini_location_unsupported": 403,
        "gemini_account_ineligible": 403,
        "gemini_account_verification_required": 403,
        "gemini_client_unsupported": 403,
        "gemini_model_unavailable": 409,
        "gemini_quota_exhausted": 429,
        "gemini_inference_bad_input": 400,
        "gemini_inference_timeout": 504,
        "gemini_oauth_client_not_configured": 503,
        "gemini_upstream_unavailable": 503,
    }

    @classmethod
    def _raise_model_probe_failure(cls, data, *, api_key=False):
        err_code = data.get("error_code") if isinstance(data, dict) else None
        err_msg = data.get("error_message") if isinstance(data, dict) else None
        http_status = data.get("http_status") if isinstance(data, dict) else None
        state = data.get("state") if isinstance(data, dict) else None
        if api_key:
            if state == "reauth_required":
                raise Failure(409, "gemini_api_key_invalid", message=err_msg)
            if http_status == 429:
                raise Failure(429, err_code or "gemini_quota_exhausted", message=err_msg)
            if http_status == 403:
                raise Failure(403, err_code or "gemini_api_key_invalid", message=err_msg)
            if http_status == 503:
                raise Failure(503, err_code or "gemini_upstream_unavailable", message=err_msg)
            raise Failure(502, err_code or "gemini_proxy_error", message=err_msg)
        if state == "reauth_required" or http_status == 401 or err_code == "gemini_oauth_required":
            raise Failure(401, err_code or "gemini_oauth_required", message=err_msg)
        if http_status == 403:
            raise Failure(403, err_code or "gemini_account_ineligible", message=err_msg)
        if http_status == 409:
            raise Failure(409, err_code or "gemini_oauth_required", message=err_msg)
        if http_status == 429:
            raise Failure(429, err_code or "gemini_quota_exhausted", message=err_msg)
        if http_status == 503 or err_code == "gemini_oauth_client_not_configured":
            raise Failure(503, err_code or "gemini_upstream_unavailable", message=err_msg)
        status = cls._HEADLESS_ERROR_STATUS.get(err_code, 502)
        raise Failure(status, err_code or "gemini_proxy_error", message=err_msg)

    def _headless_target_locked(self, live, snapshot):
        if (
            self.environments.get(snapshot["id"]) is not live
            or self.business_evidence_identity(live) != self.business_evidence_identity(snapshot)
            or live.get("business_evidence_generation") != snapshot.get("business_evidence_generation")
        ):
            raise Failure(409, "gemini_environment_conflict")

    def _profile_expiry_iso(self, env):
        # The account view accepts ISO strings, while credential health uses epoch ms.
        health = self._profile_credential_health(env)
        expiry = health.get("expires_at") if health else None
        if expiry is None:
            return None
        try:
            seconds, millis = divmod(expiry, 1000)
            instant = datetime.fromtimestamp(seconds, timezone.utc).replace(microsecond=millis * 1000)
        except (ValueError, OSError, OverflowError):
            return None
        return instant.isoformat(timespec="milliseconds").replace("+00:00", "Z")

    def _sync_headless_locked(self, live, snapshot, run, auth):
        self._headless_target_locked(live, snapshot)
        initial = auth[1] if isinstance(auth, tuple) and len(auth) >= 2 else None
        if not self._sync_profile_token(snapshot, run, initial_bytes=initial):
            return False
        # Read the actual winner from the profile. A failed command can still renew OAuth.
        expiry = self._profile_expiry_iso(live)
        if expiry is not None:
            live["account"] = {**(live.get("account") or {}), "expires_at": expiry}
            self.touch_environment(live, invalidate_business=False)
            self.save()
        return True

    def pull_models(
        self, env, proxy_url, *, allow_reauth_probe=False, egress_options=None, refresh_target=None,
        return_view=True,
    ):
        with self.lock:
            live = self._refresh_target_locked(env, refresh_target)
            if refresh_target is not None and self.running(live["id"]):
                raise Failure(409, "gemini_operation_busy")
            self._heal_env_dir_perms(live)
            uid, key, auth = self.operation_account(
                live, allow_concurrent_infer=True, allow_reauth_probe=allow_reauth_probe
            )
            snapshot = dict(live)
        opts = normalize_egress_options(egress_options)
        fetched_data = None
        if key:
            data = read_account(uid, proxy_url, "api-key-models", api_key=key)
            if data.get("state") not in ("ok", "partial"):
                self._raise_model_probe_failure(data, api_key=True)
            models = data.get("models", [])
        else:
            mod = invocation_module()
            run = Headless(
                self,
                snapshot,
                proxy_url,
                auth,
                mod.MODEL_ARGS,
                None,
                **({"egress_options": opts} if opts else {}),
            )
            try:
                deadline = time.monotonic() + OAUTH_ACCOUNT_READ_TIMEOUT
                while True:
                    result = run.poll()
                    if result["state"] != "running":
                        break
                    if time.monotonic() >= deadline:
                        raise Failure(504, "gemini_inference_timeout")
                    time.sleep(0.05)
                if result["state"] != "completed":
                    err_obj = result.get("error") if isinstance(result.get("error"), dict) else {}
                    err_code = err_obj.get("code") or "gemini_inference_failed"
                    err_msg = err_obj.get("message")
                    status = self._HEADLESS_ERROR_STATUS.get(err_code, 502)
                    raise Failure(status, err_code, message=err_msg)
                models = [
                    m
                    for m in (result.get("models") or ())
                    if isinstance(m, str) and MODEL.fullmatch(m) and not _SAFE_ERROR_SECRET_RE.search(m)
                ]
                fetched_data = {
                    "models": models,
                    "model_catalog": mod.model_catalog_from_slugs(models),
                    "models_source": "agy_models",
                    "checked_at": now(),
                }
            finally:
                try:
                    with self.lock:
                        self._refresh_target_locked(env, refresh_target)
                        synced_token = self._sync_headless_locked(live, snapshot, run, auth)
                finally:
                    run.close()
                if synced_token:
                    self._sync_live_runtime_token(snapshot)
        if not models:
            raise Failure(502, "gemini_models_empty")
        with self.lock:
            env = self._refresh_target_locked(env, refresh_target)
            self._headless_target_locked(env, snapshot)
            if fetched_data is not None:
                # Keep the image models the upstream catalog lists for this account.
                image_models = [
                    m for m in _upstream_image_models(env.get("account")) if m not in models
                ]
                if image_models:
                    models = [*models, *image_models]
                    fetched_data["model_catalog"] = mod.model_catalog_from_slugs(models)
            updated = {**env, "call_models": list(models), "updated_at": now()}
            if fetched_data is not None:
                updated_account = dict(env.get("account") or {})
                updated_account["models"] = list(models)
                if isinstance(fetched_data.get("quotas"), list) and fetched_data["quotas"]:
                    updated_account["quotas"] = fetched_data["quotas"]
                if (
                    isinstance(fetched_data.get("model_catalog"), list)
                    and fetched_data["model_catalog"]
                ):
                    updated_account["model_catalog"] = fetched_data["model_catalog"]
                if fetched_data.get("models_source"):
                    updated_account["models_source"] = fetched_data["models_source"]
                checked_at = fetched_data.get("checked_at") or now()
                updated_account["checked_at"] = checked_at
                updated_account["data_at"] = checked_at
                if updated_account.get("state") not in ("ok", "partial"):
                    updated_account["state"] = "ok"
                    for err_key in ("error_code", "error_message", "http_status"):
                        updated_account.pop(err_key, None)
                updated["account"] = updated_account
                if env.get("auth_state") == "reauth_required":
                    updated["auth_state"] = "authorized"
            self.save_environment(env, updated)
            return self.view(env) if return_view else None

    _USAGE_PROBE_ERROR_STATUS = {
        "gemini_oauth_required": 401,
        "gemini_account_ineligible": 403,
        "gemini_location_unsupported": 403,
        "gemini_account_suspended": 403,
        "gemini_account_verification_required": 403,
        "gemini_environment_not_found": 404,
        "gemini_quota_exhausted": 429,
        "gemini_inference_timeout": 504,
    }

    def _start_usage_probe_run(self, env, proxy_url, auth, *, egress_options=None):
        return UsageProbeHeadless(
            self,
            env,
            proxy_url,
            auth,
            invocation_module().USAGE_ARGS,
            egress_options=egress_options,
        )

    def _record_usage_probe_error(self, live, snapshot, code, message):
        err_at = now()
        err_entry = {
            "code": str(code or "gemini_inference_failed")[:80],
            "message": str(message or code or "The Gemini usage probe failed.")[:256],
            "at": err_at,
        }

        with self.lock:
            self._headless_target_locked(live, snapshot)
            live["account"] = {**(live.get("account") or {}), "usage_probe_error": err_entry}
            self.touch_environment(live, invalidate_business=False)
            self.save()

    def usage_probe_request(self, body, *, locked=False):
        self._reject_if_maintenance_draining()
        if not isinstance(body, dict):
            raise Failure(400)
        identifier = body.get("id")
        if not isinstance(identifier, str) or not identifier:
            raise Failure(404, "gemini_environment_not_found")
        raw_timeout = body.get("timeout_ms")
        if raw_timeout is None:
            timeout_ms = 20_000
        elif isinstance(raw_timeout, bool) or not isinstance(raw_timeout, (int, float)):
            raise Failure(400, "gemini_invalid_timeout")
        else:
            timeout_ms = max(5_000, min(60_000, int(round(float(raw_timeout)))))

        def _prepare():
            env = self.environments.get(identifier)
            if env is None:
                raise Failure(404, "gemini_environment_not_found")
            if onboarding_gated(env):
                raise Failure(409, "gemini_environment_conflict")
            if body.get("proxy_id") is not None and body.get("proxy_id") != env["proxy_id"]:
                raise Failure(409, "gemini_environment_conflict")
            if env.get("auth_method", "oauth") != "oauth":
                raise Failure(
                    409,
                    "gemini_environment_conflict",
                    message="API Key environments do not support agy /usage probe.",
                )
            if env.get("auth_state") == "disabled":
                raise Failure(409, "gemini_environment_conflict", message="Environment is disabled.")
            proxy_url = body.get("proxy_url")
            egress_opts = normalize_egress_options(body.get("egress_options"))
            if isinstance(proxy_url, str) and proxy_url.strip():
                proxy_url = proxy_url.strip()
                proxy_config(proxy_url)
                if body.get("proxy_sha256") is not None:
                    verify_proxy_sha256(body, proxy_url)
                self._remember_runtime_proxy(env, proxy_url, egress_opts)
            else:
                remembered = self._runtime_proxy_entry(identifier)
                if not remembered or not remembered[1]:
                    raise Failure(
                        409,
                        "gemini_proxy_unavailable",
                        message="No proxy URL available for Gemini usage probe.",
                    )
                proxy_url = remembered[1]
                if not egress_opts and remembered[2]:
                    egress_opts = remembered[2]
            self.ensure_payload(legacy_install=False)
            self._heal_env_dir_perms(env)
            _uid, _key, auth = self.operation_account(
                env, allow_concurrent_infer=True, allow_reauth_probe=True
            )
            return env, dict(env), proxy_url, egress_opts, auth

        if locked:
            live, env_snapshot, proxy_url, egress_opts, auth = _prepare()
        else:
            with self.lock:
                live, env_snapshot, proxy_url, egress_opts, auth = _prepare()

        run = None
        try:
            run = self._start_usage_probe_run(
                env_snapshot,
                proxy_url,
                auth,
                egress_options=egress_opts if egress_opts else None,
            )
            deadline = time.monotonic() + (timeout_ms / 1000.0)
            result = None
            while True:
                result = run.poll()
                if result.get("state") != "running":
                    break
                if time.monotonic() >= deadline:
                    # Stop AGY but keep its HOME until finally saves any rotated credentials.
                    run._kill_proc()
                    err_code = "gemini_inference_timeout"
                    err_msg = f"Gemini usage probe timed out after {timeout_ms}ms."
                    self._record_usage_probe_error(live, env_snapshot, err_code, err_msg)
                    raise Failure(504, err_code, message=err_msg)
                time.sleep(0.025)

            if result.get("state") != "completed":
                err_obj = result.get("error") if isinstance(result.get("error"), dict) else {}
                err_code = err_obj.get("code") or "gemini_inference_failed"
                err_msg = err_obj.get("message") or err_obj.get("detail") or err_code
                status = self._USAGE_PROBE_ERROR_STATUS.get(err_code, 502)
                self._record_usage_probe_error(live, env_snapshot, err_code, err_msg)
                raise Failure(status, err_code, message=err_msg)

            parsed = result.get("parsed") if isinstance(result.get("parsed"), dict) else {}
            normalized_groups = _normalize_usage_quota_groups(parsed)
            parsed_groups = parsed.get("groups") if isinstance(parsed.get("groups"), list) else []
        except Failure:
            raise
        except (OSError, subprocess.SubprocessError) as err:
            err_code = "gemini_inference_start_failed"
            err_msg = str(err) or "Gemini usage probe failed to run."
            self._record_usage_probe_error(live, env_snapshot, err_code, err_msg)
            raise Failure(502, err_code, message=err_msg) from err
        finally:
            if run is not None:
                try:
                    with self.lock:
                        synced_token = self._sync_headless_locked(live, env_snapshot, run, auth)
                finally:
                    run.close()
                if synced_token:
                    self._sync_live_runtime_token(env_snapshot)

        probed_at = now()

        def _commit():
            current = self.environments.get(identifier)
            if current is None:
                raise Failure(404, "gemini_environment_not_found")
            self._headless_target_locked(live, env_snapshot)
            updated_account = dict(current.get("account") or {})
            updated_account["usage_source"] = "agy_usage"
            updated_account["usage_probed_at"] = probed_at
            updated_account["data_at"] = probed_at
            updated_account["quota_groups"] = normalized_groups
            updated_account["usage_groups"] = parsed_groups
            updated_account["usage_probe_error"] = None
            if updated_account.get("state") in (None, "", "unknown"):
                updated_account["state"] = "ok"
                for err_key in ("error_code", "error_message", "http_status"):
                    updated_account.pop(err_key, None)
            current["account"] = updated_account
            self.touch_environment(current, invalidate_business=False)
            self.save()
            return {
                "ok": True,
                "id": identifier,
                "source": "agy_usage",
                "checked_at": updated_account.get("checked_at"),
                "data_at": probed_at,
                "usage_probed_at": probed_at,
                "quota_groups": normalized_groups,
                "groups": parsed_groups,
                "environment": self.view(current),
            }

        if locked:
            return _commit()
        with self.lock:
            return _commit()

    def _start_oauth_test_chat(self, env, proxy_url, auth, model, prompt, *, egress_options=None):
        identifier = env["id"]
        # This synchronous path runs under Host.lock and cannot wait on the session lock.
        if identifier in self._retiring_native:
            raise Failure(409, "gemini_operation_busy")
        opts = normalize_egress_options(egress_options)
        egress_key = egress_fingerprint(proxy_url, opts)
        desired_concurrency = env_concurrency(env, self.runtime_policy)
        existing = self.native_sessions.get(identifier)
        if (
            existing is not None
            and getattr(existing, "max_concurrency", 1) == desired_concurrency
            and secrets.compare_digest(_session_egress_key(existing), egress_key)
            and existing.is_alive()
            and not existing.is_severely_unhealthy()
        ):
            session = existing
        else:
            if existing is not None:
                self.stop_native_session(identifier)
            session = NativeSession(
                self,
                env,
                proxy_url,
                auth,
                model,
                **({"egress_options": opts} if opts else {}),
            )
            self.native_sessions[identifier] = session
        session.last_used = time.monotonic()
        return ResidentTestChatRun(session, model, prompt, auth[0])

    def start_run(self, env, proxy_url, body):
        model, prompt = body.get("model"), body.get("prompt")
        if (
            not isinstance(model, str)
            or not MODEL.fullmatch(model)
            or not isinstance(prompt, str)
            or not prompt.strip()
            or len(prompt.encode()) > 4096
        ):
            raise Failure(400)
        uid, key, auth = self.operation_account(env, allow_concurrent_infer=True)
        if model not in env.get("call_models", []):
            raise Failure(409, "gemini_model_unavailable")
        identifier = env["id"]
        egress_opts = normalize_egress_options(body.get("egress_options"))
        self._remember_runtime_proxy(env, proxy_url, egress_opts)
        self.stop_run(identifier)
        evidence = {
            "state": "running",
            "model": model,
            "started_at": now(),
            "finished_at": None,
            "error_code": None,
        }
        # Runs may outlive a binding change. Updating their own evidence object
        # must not put an invalidated record back into inventory.
        # Keep the proxy identity on the trusted control socket only. A proxy
        # pool edit can change the endpoint or credentials without a new ID.
        self.last_inference[identifier] = (
            self.inference_binding(env),
            evidence,
            hashlib.sha256(proxy_url.encode()).hexdigest(),
        )
        try:
            if key:
                process = invocation_module().Invocation(
                    account_command(uid, "api-key-chat"),
                    SYSTEM_ENV,
                    prompt,
                    input_bytes=json.dumps(
                        {
                            "api_key": key,
                            "proxy_url": proxy_url,
                            "prompt": prompt,
                            "model": model,
                        }
                    ).encode(),
                    secrets=(key,),
                )
            else:
                process = self._start_oauth_test_chat(
                    env,
                    proxy_url,
                    auth,
                    model,
                    prompt,
                    **({"egress_options": egress_opts} if egress_opts else {}),
                )
        except Failure as error:
            self.finish_inference(
                evidence, "failed", error.code or "gemini_inference_start_failed"
            )
            raise
        except (OSError, subprocess.SubprocessError, ValueError, RuntimeError):
            self.finish_inference(evidence, "failed", "gemini_inference_start_failed")
            raise
        run_id = secrets.token_hex(16)
        self.runs[identifier] = {
            "id": run_id,
            "process": process,
            "evidence": evidence,
            "deadline": time.monotonic() + RUN_TTL,
        }
        return {"run_id": run_id}

    def run_request(self, operation, identifier, body):
        entry = self.runs.get(identifier)
        if not entry or entry["id"] != body.get("run_id"):
            raise Failure(404, "gemini_run_not_found")
        if operation == "test-chat-cancel":
            self.stop_run(identifier)
            return {"cancelled": True}
        try:
            self.ensure_payload(legacy_install=False)
        except Failure:
            self.stop_run(identifier)
            raise
        return self.update_run(entry)

    def probe_proxy(self, env, proxy_url):
        started = time.monotonic()
        result = read_account(self.env_uid(env), proxy_url, "proxy-probe")
        return {
            "ok": result.get("ok") is True,
            "latency_ms": round((time.monotonic() - started) * 1000),
        }

    def _get_admission_lock(self):
        lock = self.__dict__.get("_admission_lock")
        if lock is None:
            lock = self.__dict__.setdefault("_admission_lock", threading.Lock())
        return lock

    def save_environment(self, env, updated):
        if self.business_evidence_identity(env) != self.business_evidence_identity(
            updated
        ):
            updated = {**updated, "business_evidence_generation": secrets.token_hex(16)}
        private_json(self.state_file, {**self.environments, env["id"]: updated})
        self.last_inference.pop(env["id"], None)
        # Keep the object identity used by live workers. Admission must see
        # either version, never the empty mapping between these two operations.
        with self._get_admission_lock():
            env.clear()
            env.update(updated)

    def _sync_account_meta_into_computer_profile(self, env, *, fallback_account=None):
        cp = env.get("computer_profile")
        if not isinstance(cp, dict):
            return
        account = (
            env.get("account")
            if isinstance(env.get("account"), dict)
            else (fallback_account if isinstance(fallback_account, dict) else {})
        )
        existing_acc = cp.get("account") if isinstance(cp.get("account"), dict) else {}
        principal_email = (
            _clean_profile_text(account.get("principal_email"), 254)
            or _clean_profile_text(account.get("email"), 254)
            or _clean_profile_text(existing_acc.get("principal_email"), 254)
        )
        oauth_client_id = (
            _clean_profile_text(account.get("oauth_client_id"), 256)
            or _clean_profile_text(existing_acc.get("oauth_client_id"), 256)
        )
        tos_accepted = (
            account["tos_accepted"]
            if type(account.get("tos_accepted")) is bool
            else (
                existing_acc["tos_accepted"]
                if type(existing_acc.get("tos_accepted")) is bool
                else None
            )
        )
        is_gcp_tos = (
            account["is_gcp_tos"]
            if type(account.get("is_gcp_tos")) is bool
            else (
                existing_acc["is_gcp_tos"]
                if type(existing_acc.get("is_gcp_tos")) is bool
                else None
            )
        )
        has_firebase = bool(
            account.get("has_firebase_id_token") is True
            or existing_acc.get("has_firebase_id_token") is True
        )
        cp["account"] = {
            "principal_email": principal_email,
            "oauth_client_id": oauth_client_id,
            "tos_accepted": tos_accepted,
            "is_gcp_tos": is_gcp_tos,
            "has_firebase_id_token": has_firebase,
        }
        env_dir = self.directory / env["id"]
        computer_dir = env_dir / "computer"
        if computer_dir.is_dir() and not computer_dir.is_symlink():
            _persist_computer_files(env_dir, computer_profile=cp)

    def _apply_env_computer_payload(
        self, env, body, *, preserve_device=False
    ):
        raw_cp = body.get("computer_profile") if isinstance(body, dict) else None
        raw_sf = body.get("system_files") if isinstance(body, dict) else None
        raw_tel = body.get("telemetry_enabled") if isinstance(body, dict) else None
        if raw_tel is not None and type(raw_tel) is not bool:
            raise Failure(400)
        if raw_cp is not None and not isinstance(raw_cp, dict):
            raise Failure(400)
        if raw_sf is not None and not isinstance(raw_sf, dict):
            raise Failure(400)

        sanitized_cp = _sanitize_computer_profile(raw_cp) if isinstance(raw_cp, dict) else None
        had_existing_profile = isinstance(env.get("computer_profile"), dict)
        if preserve_device and sanitized_cp is not None and had_existing_profile:
            prev_cp = env["computer_profile"]
            prev_dev = prev_cp.get("device") if isinstance(prev_cp.get("device"), dict) else {}
            if prev_dev:
                # Strategy 2A: keep existing hardware fingerprint and installation_id intact;
                # only allow timezone / locale updates from the network sync.
                merged_dev = dict(prev_dev)
                next_dev = sanitized_cp.get("device") if isinstance(sanitized_cp.get("device"), dict) else {}
                for net_key in ("timezone", "locale", "posix_locale"):
                    if next_dev.get(net_key):
                        merged_dev[net_key] = next_dev[net_key]
                sanitized_cp["device"] = merged_dev
                if prev_cp.get("seed_id"):
                    sanitized_cp["seed_id"] = prev_cp["seed_id"]
                if type(prev_cp.get("fingerprint_rev")) is int:
                    sanitized_cp["fingerprint_rev"] = prev_cp["fingerprint_rev"]
                if isinstance(prev_cp.get("egress"), dict) and prev_cp["egress"].get("bound_ip"):
                    sanitized_cp.setdefault("egress", {})["bound_ip"] = prev_cp["egress"]["bound_ip"]
                if isinstance(prev_cp.get("account"), dict):
                    sanitized_cp["account"] = dict(prev_cp["account"])

        if type(raw_tel) is bool:
            env["telemetry_enabled"] = raw_tel
            if sanitized_cp is not None:
                sanitized_cp.setdefault("telemetry", {})["enabled"] = raw_tel
            elif isinstance(env.get("computer_profile"), dict):
                env["computer_profile"].setdefault("telemetry", {})["enabled"] = raw_tel

        if sanitized_cp is not None:
            env["computer_profile"] = sanitized_cp
            if type(env.get("telemetry_enabled")) is not bool:
                env["telemetry_enabled"] = sanitized_cp.get("telemetry", {}).get("enabled", True)

        if sanitized_cp is not None or raw_sf is not None:
            sf_to_write = dict(raw_sf) if isinstance(raw_sf, dict) else {}
            if preserve_device and had_existing_profile and isinstance(env.get("computer_profile"), dict):
                prev_dev = env["computer_profile"].get("device") or {}
                if prev_dev.get("hostname"):
                    sf_to_write["hostname"] = prev_dev["hostname"]
                if prev_dev.get("machine_id"):
                    sf_to_write["machine_id"] = prev_dev["machine_id"]
                sf_to_write.pop("dmi", None)
                sf_to_write.pop("hardware", None)
            _persist_computer_files(
                self.directory / env["id"],
                computer_profile=env.get("computer_profile"),
                system_files=sf_to_write,
            )
            install_id = env_installation_id(env)
            profile_name = env.get("profile")
            if install_id and isinstance(profile_name, str) and ATTEMPT.fullmatch(profile_name):
                profile_dir = self.directory / env["id"] / profile_name
                profile_home = profile_dir / "home"
                if profile_home.exists() or profile_home.is_symlink():
                    _write_agy_installation_ids(
                        profile_home,
                        self.env_uid(env),
                        install_id,
                        anchor_dir=profile_dir,
                    )

    def _observe_egress_ip(self, env, body):
        if not isinstance(body, dict) or not isinstance(env, dict):
            return
        observed = _valid_ip_string(
            body.get("request_ip_address") or body.get("egress_ip")
        )
        if not observed:
            return
        profile_ip = env_effective_request_ip(env)
        observations = getattr(self, "_egress_ip_observations", None)
        if observations is None:
            observations = {}
            self._egress_ip_observations = observations
        entry = {
            "observed_ip": observed,
            "profile_ip": profile_ip,
            "mismatch": bool(profile_ip and observed != profile_ip),
            "at": now(),
        }
        prev = observations.get(env["id"])
        observations[env["id"]] = entry
        if entry["mismatch"] and (
            not prev or prev.get("observed_ip") != observed or prev.get("profile_ip") != profile_ip
        ):
            print(
                f"Gemini env={env['id']} observed egress IP {observed} differs from profile IP {profile_ip}",
                file=sys.stderr,
            )

    def reset_fingerprint(self, env, body):
        identifier = env["id"]
        if (
            self.running(identifier)
            or identifier in self.terminals
            or bool(self.active_infers.get(identifier))
        ):
            raise Failure(409, "gemini_operation_busy")
        if not isinstance(body.get("computer_profile"), dict):
            raise Failure(400)
        self.stop_run(identifier)
        self.stop_native_session(identifier)
        self._remove_account_from_shard(identifier)
        self._apply_env_computer_payload(env, body, preserve_device=False)
        self._sync_account_meta_into_computer_profile(env)
        self.touch_environment(env, invalidate_business=False)
        self.save()
        if env.get("auth_state") == "authorized":
            self._schedule_warm_locked(identifier, force=True)
        return self.view(env)

    def set_telemetry(self, body):
        updates = body.get("updates")
        if isinstance(updates, list):
            if len(updates) > MAX_ENVIRONMENTS:
                raise Failure(400)
            targets = []
            for item in updates:
                if not isinstance(item, dict):
                    raise Failure(400)
                eid = item.get("id")
                val = item.get("telemetry_enabled")
                mode = item.get("telemetry_mode")
                if not isinstance(eid, str) or type(val) is not bool:
                    raise Failure(400)
                if eid in self.environments:
                    targets.append((self.environments[eid], val, mode))
            updated_ids = []
            for env, val, mode in targets:
                self._apply_single_telemetry_locked(env, val, mode)
                updated_ids.append(env["id"])
            if updated_ids:
                self.save()
            return {"updated": updated_ids}

        ids = body.get("ids")
        if isinstance(ids, list):
            val = body.get("telemetry_enabled")
            mode = body.get("telemetry_mode")
            if type(val) is not bool or len(ids) > MAX_ENVIRONMENTS:
                raise Failure(400)
            updated_ids = []
            for eid in ids:
                if isinstance(eid, str) and eid in self.environments:
                    self._apply_single_telemetry_locked(self.environments[eid], val, mode)
                    updated_ids.append(eid)
            if updated_ids:
                self.save()
            return {"updated": updated_ids}

        identifier = body.get("id")
        val = body.get("telemetry_enabled")
        mode = body.get("telemetry_mode")
        if not isinstance(identifier, str) or identifier not in self.environments:
            raise Failure(404)
        if type(val) is not bool:
            raise Failure(400)
        env = self.environments[identifier]
        self._apply_single_telemetry_locked(env, val, mode)
        self.save()
        return self.view(env)

    def _apply_single_telemetry_locked(self, env, enabled, mode=None):
        identifier = env["id"]
        prev_enabled = env_effective_telemetry(env)
        env["telemetry_enabled"] = bool(enabled)
        cp = env.get("computer_profile")
        if isinstance(cp, dict):
            tel = cp.setdefault("telemetry", {})
            tel["enabled"] = bool(enabled)
            if isinstance(mode, str):
                norm_mode = mode.strip().lower()
                if norm_mode in ("inherit", "enabled", "disabled"):
                    tel["mode"] = norm_mode
            env_dir = self.directory / identifier
            computer_dir = env_dir / "computer"
            if computer_dir.is_dir() and not computer_dir.is_symlink():
                _persist_computer_files(env_dir, computer_profile=cp)
        self.touch_environment(env, invalidate_business=False)
        if prev_enabled != bool(enabled) and not self.active_infers.get(identifier):
            self.stop_native_session(identifier)
            self._remove_account_from_shard(identifier)
            if env.get("auth_state") == "authorized":
                self._schedule_warm_locked(identifier, force=True)

    def bind_proxy(self, env, body):
        new_id = body.get("proxy_id")
        if not isinstance(new_id, str) or not ID.fullmatch(new_id):
            raise Failure(400)
        proxy_url = body.get("proxy_url")
        proxy_config(proxy_url)
        egress_opts = normalize_egress_options(body.get("egress_options"))
        identifier = env["id"]
        if (
            body.get("previous_proxy_id") != env["proxy_id"]
            or identifier in getattr(self, "_account_refreshing", ())
            or self.running(identifier)
            or identifier in self.terminals
        ):
            raise Failure(409, "gemini_operation_busy")
        new_egress_key = egress_fingerprint(proxy_url, egress_opts)
        prev_cached = self._runtime_proxy_entry(identifier)
        egress_changed = (
            prev_cached is not None
            and not secrets.compare_digest(prev_cached[2], new_egress_key)
        )
        has_network_sync = isinstance(body.get("computer_profile"), dict) or isinstance(
            body.get("system_files"), dict
        )
        if new_id != env["proxy_id"]:
            self.stop_run(identifier)
            self.stop_native_session(identifier)
            self._remove_account_from_shard(identifier)
            self._clear_runtime_proxy(identifier)
            prev_account = env.get("account") if isinstance(env.get("account"), dict) else None
            updated = {**env, "proxy_id": new_id, "updated_at": now()}
            updated.pop("call_models", None)
            updated.pop("account", None)
            self.save_environment(env, updated)
            if has_network_sync:
                self._apply_env_computer_payload(env, body, preserve_device=True)
                self._sync_account_meta_into_computer_profile(env, fallback_account=prev_account)
                self.save()
        else:
            if has_network_sync:
                self._apply_env_computer_payload(env, body, preserve_device=True)
                self._sync_account_meta_into_computer_profile(env)
                self.touch_environment(env, invalidate_business=False)
                self.save()
            if egress_changed or has_network_sync:
                self.stop_run(identifier)
                self.stop_native_session(identifier)
                self._remove_account_from_shard(identifier)
        self._remember_runtime_proxy(env, proxy_url, egress_opts)
        return self.view(env)

    # ------------------------------------------------------------------ onboarding
    # A new OAuth terminal login runs a persisted, step-by-step onboarding before the environment
    # is released to scheduling: token_exchange -> init -> probe_models -> smoke_chat. The host
    # owns the state (environments.json, no secrets); the control plane drives the steps one
    # `onboarding-step` call at a time and reads the gate from the view. An environment without
    # an `onboarding` object (every pre-existing one) is not gated.

    def _onboarding_step_record(self, status="pending"):
        return {
            "status": status,
            "started_at": None,
            "finished_at": None,
            "error_code": None,
            "error_message": None,
            "upstream_reason": None,
            "validation_url": None,
            "appeal_url": None,
        }

    def _onboarding_begin_locked(self, env, *, token_exchange):
        """The gate goes up when a login starts; the attempt id binds later step writes."""
        ts = now()
        steps = {name: self._onboarding_step_record() for name in ONBOARDING_STEPS}
        if token_exchange == "running":
            steps["token_exchange"].update(status="running", started_at=ts)
        elif token_exchange == "completed":
            steps["token_exchange"].update(status="completed", started_at=ts, finished_at=ts)
        env["onboarding"] = {
            "attempt": secrets.token_hex(16),
            "status": "running" if token_exchange == "running" else "pending",
            "current_step": "token_exchange" if token_exchange == "running" else "init",
            "started_at": ts,
            "updated_at": ts,
            "completed_at": None,
            "steps": steps,
        }
        return env["onboarding"]

    def _onboarding_fail_token_exchange_locked(self, env, code, message=None):
        ob = env.get("onboarding")
        if not isinstance(ob, dict) or ob.get("status") == "completed":
            return
        step = ob["steps"]["token_exchange"]
        if step.get("status") == "completed":
            return
        ts = now()
        step.update(
            status="failed",
            finished_at=ts,
            error_code=code if code in ONBOARDING_ERROR_CODES else "gemini_authorization_unavailable",
            error_message=_sanitize_host_error_detail(message) if message else None,
        )
        ob.update(status="failed", current_step="token_exchange", updated_at=ts)

    def onboarding_view(self, env):
        ob = env.get("onboarding")
        if not isinstance(ob, dict):
            return None
        steps = {}
        for name in ONBOARDING_STEPS:
            raw = (ob.get("steps") or {}).get(name)
            raw = raw if isinstance(raw, dict) else {}
            step = {
                "status": raw.get("status")
                if raw.get("status") in ONBOARDING_STATUSES
                else "pending"
            }
            for key in ("started_at", "finished_at"):
                step[key] = raw.get(key) if isinstance(raw.get(key), str) else None
            code = raw.get("error_code")
            step["error_code"] = code if isinstance(code, str) and code in ONBOARDING_ERROR_CODES else None
            step["error_message"] = (
                _sanitize_host_error_detail(raw.get("error_message"))
                if isinstance(raw.get("error_message"), str)
                else None
            )
            step["upstream_reason"] = _normalize_error_reason(raw.get("upstream_reason"))
            validation = _safe_error_action_url(raw.get("validation_url"))
            appeal = _safe_error_action_url(raw.get("appeal_url"))
            step["validation_url"] = (
                validation if validation and validation.startswith("https://accounts.google.com/") else None
            )
            step["appeal_url"] = appeal
            for key in ONBOARDING_SUMMARY_KEYS.get(name, ()):
                if key in raw:
                    step[key] = _onboarding_summary_value(key, raw[key])
            steps[name] = step
        status = ob.get("status") if ob.get("status") in ONBOARDING_STATUSES else "pending"
        current = ob.get("current_step")
        return {
            "run_id": hashlib.sha256(str(ob.get("attempt")).encode()).hexdigest()[:32],
            "status": status,
            "current_step": current if current in ONBOARDING_STEPS else None,
            "started_at": ob.get("started_at") if isinstance(ob.get("started_at"), str) else None,
            "updated_at": ob.get("updated_at") if isinstance(ob.get("updated_at"), str) else None,
            "completed_at": ob.get("completed_at") if isinstance(ob.get("completed_at"), str) else None,
            "steps": steps,
        }

    def _onboarding_target(self, body, *, require_profile=True):
        """Validates an onboarding call under the lock: environment, bound proxy (id + digest
        both required), credential presence. Returns (env, proxy_url, egress_opts)."""
        identifier = body.get("id")
        if not isinstance(identifier, str) or identifier not in self.environments:
            raise Failure(404, "gemini_environment_not_found")
        env = self.environments[identifier]
        if env.get("auth_method", "oauth") != "oauth":
            raise Failure(409, "gemini_environment_conflict")
        if body.get("proxy_id") != env["proxy_id"]:
            raise Failure(409, "gemini_environment_conflict")
        proxy_url = body.get("proxy_url")
        proxy_config(proxy_url)
        # Onboarding never trusts an unbound proxy: the digest is mandatory here.
        if not isinstance(body.get("proxy_sha256"), str):
            raise Failure(409, "gemini_proxy_calibration_mismatch")
        verify_proxy_sha256(body, proxy_url)
        if require_profile and (
            env.get("auth_state") not in ("authorized",)
            or not env.get("profile")
            or env.get("oauth_imported")
            or not profile_secrets(self.directory / identifier / env["profile"], self.env_uid(env))
        ):
            raise Failure(409, "gemini_oauth_required")
        return env, proxy_url, normalize_egress_options(body.get("egress_options"))

    def onboarding_request(self, operation, body):
        """`onboarding-get` / `onboarding-reset` / `onboarding-step` (control socket)."""
        if not isinstance(body, dict):
            raise Failure(400)
        if operation == "onboarding-get":
            with self.lock:
                identifier = body.get("id")
                if not isinstance(identifier, str) or identifier not in self.environments:
                    raise Failure(404, "gemini_environment_not_found")
                env = self.environments[identifier]
                return {
                    "onboarding": self.onboarding_view(env),
                    "environment": self.view(env),
                    "running": self.running(identifier) or identifier in self.terminals,
                }
        if operation == "onboarding-reset":
            from_failed = body.get("from_failed", True)
            if type(from_failed) is not bool:
                raise Failure(400)
            with self.lock:
                env, _proxy_url, _ = self._onboarding_target(body)
                if self.running(env["id"]) or env["id"] in self.terminals:
                    raise Failure(409, "gemini_operation_busy")
                ob = env.get("onboarding")
                if not isinstance(ob, dict):
                    # A retry on a legacy environment starts a fresh (post-login) onboarding.
                    ob = self._onboarding_begin_locked(env, token_exchange="completed")
                # Every live attempt owns a terminal or an active entry under this lock.
                # An interrupted token exchange must never promote the previous credential.
                if ob["steps"]["token_exchange"].get("status") != "completed":
                    raise Failure(409, "gemini_oauth_required")
                start = ONBOARDING_STEPS.index("init")
                if from_failed:
                    for idx, name in enumerate(ONBOARDING_STEPS):
                        if idx >= start and ob["steps"][name].get("status") != "completed":
                            start = idx
                            break
                    else:
                        start = len(ONBOARDING_STEPS)
                ts = now()
                for idx, name in enumerate(ONBOARDING_STEPS):
                    if idx >= start and name != "token_exchange":
                        ob["steps"][name] = self._onboarding_step_record()
                ob["steps"]["token_exchange"].update(
                    status="completed",
                    error_code=None,
                    error_message=None,
                    finished_at=ob["steps"]["token_exchange"].get("finished_at") or ts,
                )
                if start >= len(ONBOARDING_STEPS):
                    ob.update(status="completed", current_step=None, updated_at=ts)
                    ob["completed_at"] = ob.get("completed_at") or ts
                else:
                    ob.update(
                        attempt=secrets.token_hex(16),
                        status="pending",
                        current_step=ONBOARDING_STEPS[start],
                        updated_at=ts,
                        completed_at=None,
                    )
                self.save()
                return {"onboarding": self.onboarding_view(env), "environment": self.view(env)}
        if operation != "onboarding-step":
            raise Failure(404)
        step = body.get("step")
        if step not in ONBOARDING_RUNNABLE_STEPS:
            raise Failure(400)
        with self.lock:
            self.ensure_payload(legacy_install=False)
            env, proxy_url, egress_opts = self._onboarding_target(body)
            ob = env.get("onboarding")
            # Only a pending step runs; a failed one needs onboarding-reset first.
            if not isinstance(ob, dict) or ob.get("status") != "pending":
                raise Failure(409, "gemini_environment_conflict")
            if ob.get("current_step") != step:
                raise Failure(409, "gemini_environment_conflict")
            if "run_id" in body and body["run_id"] != self.onboarding_view(env)["run_id"]:
                raise Failure(409, "gemini_environment_conflict")
            active = self._onboarding_active()
            if env["id"] in active:
                raise Failure(409, "gemini_operation_busy")
            if self.running(env["id"]) or env["id"] in self.terminals:
                raise Failure(409, "gemini_operation_busy")
            issue = self.oauth_runtime_issue()
            if issue:
                raise Failure(503, issue)
            attempt = ob.get("attempt")
            ts = now()
            ob["steps"][step] = {**self._onboarding_step_record("running"), "started_at": ts}
            ob.update(status="running", updated_at=ts)
            try:
                self.save()
                self._remember_runtime_proxy(env, proxy_url, egress_opts)
                snapshot = dict(env)
                binding = self.business_evidence_identity(env)
                active.add(env["id"])
            except Exception:
                self._interrupt_step_locked(env, step, attempt)
                raise
        # The network work (loadCodeAssist / agy models / a real turn) runs without the host
        # lock so list/get polling stays live; the commit re-checks the attempt and binding.
        outcome = {}
        seat = body.get("seat")
        try:
            try:
                if step == "init" and self.payload_mode == "crag_subscription" and (
                    not isinstance(seat, dict) or seat.get("bound") is not True
                ):
                    outcome = {"ok": False, "error_code": "gemini_onboarding_seat_unavailable"}
                elif step == "init" and isinstance(seat, dict) and seat.get("error_code"):
                    # The control plane could not bind a CRAG seat: init fails, credential kept.
                    outcome = {
                        "ok": False,
                        "error_code": seat.get("error_code"),
                        "error_message": seat.get("error_message"),
                    }
                elif step == "init":
                    outcome = self._onboarding_init(snapshot, proxy_url, egress_opts)
                elif step == "probe_models":
                    outcome = self._onboarding_probe_models(snapshot, proxy_url, egress_opts)
                else:
                    outcome = self._onboarding_smoke_chat(
                        snapshot, proxy_url, egress_opts, body.get("model")
                    )
            except Failure as error:
                outcome = {
                    "ok": False,
                    "error_code": error.code or "gemini_inference_failed",
                    "error_message": error.message,
                }
            except (OSError, subprocess.SubprocessError, ValueError, RuntimeError):
                outcome = {"ok": False, "error_code": "gemini_inference_start_failed"}
            if step == "init" and isinstance(seat, dict):
                outcome["seat_bound"] = seat.get("bound") is True
                if outcome["seat_bound"] and isinstance(seat.get("reused"), bool):
                    outcome["seat_reused"] = seat["reused"]
            return self._onboarding_commit_step(env["id"], step, attempt, binding, outcome)
        finally:
            with self.lock:
                self._onboarding_active().discard(env["id"])
                self._interrupt_step_locked(self.environments.get(env["id"]), step, attempt)

    def _interrupt_step_locked(self, env, step, attempt):
        ob = (env or {}).get("onboarding")
        if not ob or ob.get("attempt") != attempt or ob.get("status") != "running" or ob.get("current_step") != step:
            return
        ts = now()
        ob["steps"][step].update(status="failed", finished_at=ts, error_code="gemini_onboarding_interrupted")
        ob.update(status="failed", updated_at=ts)
        self.save()

    def _onboarding_active(self):
        active = getattr(self, "_onboarding_running", None)
        if active is None:
            active = set()
            self._onboarding_running = active
        return active

    def _onboarding_commit_step(self, identifier, step, attempt, binding, outcome):
        with self.lock:
            env = self.environments.get(identifier)
            ob = env.get("onboarding") if isinstance(env, dict) else None
            if (
                not isinstance(ob, dict)
                or ob.get("attempt") != attempt
                or self.business_evidence_identity(env) != binding
            ):
                # Re-authorized, re-bound or deleted while the step ran: the result is stale.
                raise Failure(409, "gemini_environment_conflict")
            ts = now()
            record = ob["steps"][step]
            record["finished_at"] = ts
            if step == "init":
                account = outcome.get("_account")
                if isinstance(account, dict):
                    outcome["checks"] = account.get("checks", [])
                    self._merge_onboarding_account_locked(env, account)
                else:
                    # A seat-only failure must preserve existing eligibility evidence.
                    email = self._onboarding_profile_email(env)
                    if email:
                        env["account"] = {**(env.get("account") or {}), "email": email, "principal_email": email}
                        self._sync_account_meta_into_computer_profile(env)
                outcome["email"] = (env.get("account") or {}).get("email")
            for key in ONBOARDING_SUMMARY_KEYS.get(step, ()):
                if key in outcome:
                    record[key] = _onboarding_summary_value(key, outcome[key])
            if outcome.get("ok"):
                record["status"] = "completed"
                nxt = ONBOARDING_STEPS.index(step) + 1
                if nxt >= len(ONBOARDING_STEPS):
                    ob.update(status="completed", current_step=None, completed_at=ts)
                else:
                    ob.update(status="pending", current_step=ONBOARDING_STEPS[nxt])
            else:
                code = outcome.get("error_code")
                record.update(
                    status="failed",
                    error_code=code if code in ONBOARDING_ERROR_CODES else "gemini_inference_failed",
                    error_message=_sanitize_host_error_detail(outcome.get("error_message"))
                    if outcome.get("error_message")
                    else None,
                    upstream_reason=_normalize_error_reason(outcome.get("upstream_reason")),
                )
                url = _safe_error_action_url(outcome.get("validation_url"))
                if url and url.startswith("https://accounts.google.com/"):
                    record["validation_url"] = url
                    acc = env.setdefault("account", {})
                    if isinstance(acc, dict):
                        acc["validation_url"] = url
                elif url:
                    record["appeal_url"] = url
                    acc = env.setdefault("account", {})
                    if isinstance(acc, dict):
                        acc["appeal_url"] = url
                appeal = _safe_error_action_url(outcome.get("appeal_url"))
                if appeal:
                    record["appeal_url"] = appeal
                    acc = env.setdefault("account", {})
                    if isinstance(acc, dict):
                        acc["appeal_url"] = appeal
                ob.update(status="failed", current_step=step)
            ob["updated_at"] = ts
            self.touch_environment(env, invalidate_business=False)
            evidence = outcome.get("_evidence")
            if isinstance(evidence, tuple) and len(evidence) == 2:
                # After touch_environment: the proof binds to the environment as saved now.
                self.last_inference[identifier] = (
                    self.inference_binding(env),
                    evidence[0],
                    evidence[1],
                )
                if outcome.get("ok"):
                    self._clear_eligibility_on_inference_success_locked(
                        identifier, force_verify=True
                    )
            self.save()
            if ob["status"] == "completed":
                self._schedule_warm_locked(identifier, force=True)
            return {"onboarding": self.onboarding_view(env), "environment": self.view(env)}

    def _onboarding_profile_email(self, env):
        loaded = profile_secrets(self.directory / env["id"] / env["profile"], self.env_uid(env), include_raw=True)
        if not loaded:
            return None
        doc = json.loads(loaded[1])
        credential = doc.get("token", {})
        for source in (doc, credential):
            for key in ("principal_email", "email", "id_token_email"):
                email = _onboarding_summary_value("email", source.get(key))
                if email:
                    return email
        return _onboarding_summary_value("email", _email_from_id_token(credential.get("id_token")))

    def _onboarding_init(self, env, proxy_url, egress_opts):
        """loadCodeAssist -> onboardUser when needed -> loadCodeAssist again (inside the account
        reader, through the bound proxy), then the CLI onboarding caches of the profile."""
        identifier = env["id"]
        profile_dir = self.directory / identifier / env["profile"]
        platform = env_computer_platform(env)
        account = read_account(
            self.env_uid(env),
            proxy_url,
            "oauth",
            profile=profile_dir,
            timeout=OAUTH_ACCOUNT_READ_TIMEOUT,
            agy_path=self._agy_path(),
            stage="init",
            **({"platform": platform} if platform else {}),
        )
        if not isinstance(account, dict):
            return {"ok": False, "error_code": "gemini_account_read_failed"}
        failure = _onboarding_account_failure(account)
        if failure is not None:
            return {**failure, "_account": account}
        project = _onboarding_summary_value("project_id", account.get("project_id"))
        if not isinstance(project, str) or not project.strip():
            return {
                "ok": False,
                "error_code": "gemini_onboarding_project_missing",
                "error_message": "Google loadCodeAssist 未返回有效的 Code Assist 项目 ID，请在官方 agy 中确认所选方案后重试初始化",
                "_account": account,
            }
        try:
            self._write_onboarding_caches(env, profile_dir, project.strip())
        except Failure as error:
            return {"ok": False, "error_code": error.code, "error_message": error.message, "_account": account}
        except (OSError, ValueError, RuntimeError):
            return {"ok": False, "error_code": "gemini_inference_start_failed", "_account": account}
        return {
            "ok": True,
            "plan": account.get("plan"),
            "plan_id": account.get("plan_id"),
            "project_id": project.strip(),
            "_account": account,
        }

    def _merge_onboarding_account_locked(self, env, account):
        merged = dict(env.get("account") or {})
        email = (
            _onboarding_summary_value("email", account.get("email"))
            or _onboarding_summary_value("principal_email", account.get("principal_email"))
            or self._onboarding_profile_email(env)
        )
        if email:
            merged.update(email=email, principal_email=email)
        for key in (
            "state",
            "checked_at",
            "project_id",
            "plan",
            "plan_id",
            "region",
            "expires_at",
            "tos_accepted",
            "credits",
            "eligibility",
            "validation_url",
            "appeal_url",
            "upstream_reason",
            "error_code",
            "error_message",
            "http_status",
        ):
            if account.get(key) is not None:
                val = account[key]
                if key == "error_message":
                    val = _sanitize_host_error_detail(val)
                elif key == "upstream_reason":
                    val = _normalize_error_reason(val)
                elif key in ("validation_url", "appeal_url"):
                    val = _safe_error_action_url(val)
                elif key == "project_id":
                    val = _onboarding_summary_value(key, val)
                elif isinstance(val, str):
                    val = _sanitize_host_error_detail(val)
                elif not isinstance(val, (bool, int, float)):
                    val = None
                if val is not None:
                    merged[key] = val
                else:
                    merged.pop(key, None)
            elif key in ("eligibility", "validation_url", "appeal_url", "upstream_reason", "error_code", "error_message", "http_status"):
                merged.pop(key, None)
        merged.pop("token_refreshed", None)
        merged.pop("token_refresh_failed", None)
        env["account"] = merged
        self._sync_account_meta_into_computer_profile(env)

    def _write_onboarding_caches(self, env, profile_dir, project):
        uid = self.env_uid(env)
        cache_fd = _open_or_create_dir_fd(
            profile_dir / "home" / ".gemini" / "antigravity-cli" / "cache",
            mode=0o700,
            uid=uid,
            anchor_dir=profile_dir,
        )
        try:
            _atomic_write_bytes_in_dir_fd(
                cache_fd,
                "onboarding.json",
                json.dumps({"onboardingComplete": True}).encode(),
                mode=0o600,
                uid=uid,
            )
            _atomic_write_bytes_in_dir_fd(
                cache_fd,
                "default_project_id.txt",
                (project + "\n").encode("utf-8"),
                mode=0o600,
                uid=uid,
            )
        finally:
            os.close(cache_fd)

    def _onboarding_probe_models(self, env, proxy_url, egress_opts):
        with self.lock:
            current = self.environments.get(env["id"])
            if current is None:
                raise Failure(404, "gemini_environment_not_found")
        # `agy models` in the isolated sandbox through the bound egress.
        self.pull_models(
            current, proxy_url, **({"egress_options": egress_opts} if egress_opts else {})
        )
        with self.lock:
            models = list((self.environments.get(env["id"]) or {}).get("call_models") or [])
        if not models:
            return {"ok": False, "error_code": "gemini_models_empty"}
        return {"ok": True, "models_count": len(models), "models_sample": models[:8]}

    def _onboarding_smoke_chat(self, env, proxy_url, egress_opts, requested):
        """One real, tool-free turn through the environment's own native session (the bound
        proxy's egress) with the CLI's own credentials."""
        deadline = time.monotonic() + ONBOARDING_SMOKE_TIMEOUT
        handle = {"lock": threading.Lock(), "cancel_event": threading.Event()}
        finished = threading.Event()
        result = {}
        identifier = env["id"]

        # Session creation may block before there is a socket to abort. Keep the environment
        # busy until that worker drains, and never let a late result commit the attempt.
        def run():
            try:
                result.update(self._smoke_turn(env, proxy_url, egress_opts, requested, deadline, handle))
            except Exception as error:
                result["exception"] = error
            finally:
                with self.lock:
                    self._smoke_draining.discard(identifier)
                finished.set()

        with self.lock:
            if not hasattr(self, "_smoke_draining"):
                self._smoke_draining = set()
            self._smoke_draining.add(identifier)
            try:
                threading.Thread(target=run, daemon=True).start()
            except RuntimeError:
                self._smoke_draining.discard(identifier)
                raise
        if not finished.wait(max(0, deadline - time.monotonic())) or time.monotonic() >= deadline:
            handle["cancel_event"].set()
            with handle["lock"]:
                conn = handle.get("conn")
            if conn is not None:
                conn.abort()
            return {"ok": False, "error_code": "gemini_inference_timeout"}
        if "exception" in result:
            raise result["exception"]
        return result

    def _smoke_turn(self, env, proxy_url, egress_opts, requested, deadline, handle):
        identifier = env["id"]
        with self.lock:
            current = self.environments.get(identifier)
            if current is None:
                raise Failure(404, "gemini_environment_not_found")
            models = list(current.get("call_models") or [])
            model = pick_onboarding_chat_model(models, requested)
            if model is None:
                return {"ok": False, "error_code": "gemini_model_unavailable"}
            uid, _key, auth = self.operation_account(current, allow_concurrent_infer=True)
            del uid
            snapshot = dict(current)
        request_id = f"onb-{secrets.token_hex(8)}"
        ctx = {
            "identifier": identifier,
            "env": snapshot,
            "proxy_url": proxy_url,
            "egress_options": egress_opts,
            "auth": auth,
            "model": model,
        }
        body = {
            "model": model,
            "contents": [{"role": "user", "parts": [{"text": ONBOARDING_SMOKE_PROMPT}]}],
            "toolConfig": {"functionCallingConfig": {"mode": "NONE"}},
        }
        started = time.monotonic()
        evidence = {
            "state": "running",
            "model": model,
            "started_at": now(),
            "finished_at": None,
            "error_code": None,
        }
        proxy_digest = hashlib.sha256(proxy_url.encode()).hexdigest()
        session = None
        conn = None
        try:
            session = self._acquire_native_session(ctx)
            if time.monotonic() >= deadline:
                raise TimeoutError
            conn, response = session.open_stream(
                request_id, body, model=model, deadline=deadline, turn_handle=handle
            )
            with handle["lock"]:
                handle["conn"] = conn
            frames = []
            pending = bytearray()
            total = 0
            while True:
                if time.monotonic() >= deadline:
                    raise TimeoutError
                chunk = response.read1(16384)
                if not chunk:
                    break
                total += len(chunk)
                if total > native_module().MAX_SSE:
                    raise native_module().NativeFailure("gemini_inference_output_limit")
                pending.extend(chunk)
                while True:
                    b_lf = pending.find(b"\n\n")
                    b_crlf = pending.find(b"\r\n\r\n")
                    if b_crlf >= 0 and (b_lf < 0 or b_crlf < b_lf):
                        boundary, width = b_crlf, 4
                    elif b_lf >= 0:
                        boundary, width = b_lf, 2
                    else:
                        break
                    frames.append(bytes(pending[: boundary + width]))
                    del pending[: boundary + width]
            if pending.strip():
                frames.append(bytes(pending) + b"\n\n")
            if time.monotonic() >= deadline:
                raise native_module().NativeFailure("gemini_inference_timeout")
            parsed = native_module().parse_sse(frames)
        except native_module().NativeFailure as err:
            timed_out = time.monotonic() >= deadline
            code = "gemini_inference_timeout" if timed_out else err.code
            action_fields = _action_url_fields(err.validation_url)
            if code in (
                "gemini_account_verification_required",
                "gemini_account_ineligible",
                "gemini_account_suspended",
            ):
                resolved_fields = self._resolve_verification_action_urls(
                    snapshot,
                    proxy_url=proxy_url,
                    model=model,
                    session=session,
                    error_code=code,
                    timeout=max(4, min(10, int(max(1.0, deadline - time.monotonic())))),
                )
                for k, v in resolved_fields.items():
                    action_fields.setdefault(k, v)
            self.finish_inference(
                evidence,
                "failed",
                code,
                detail=err.message,
                upstream_reason=err.upstream_reason,
                validation_url=action_fields.get("validation_url"),
                appeal_url=action_fields.get("appeal_url"),
            )
            # err.status is the local mapping, which can differ from the worker response.
            upstream = {}
            status = getattr(err, "observed_status", getattr(err, "upstream_status", None))
            if _onboarding_summary_value("upstream_status", status):
                upstream["upstream_status"] = status
                source = getattr(err, "upstream_status_source", None)
                if _onboarding_summary_value("upstream_status_source", source):
                    upstream["upstream_status_source"] = source
                evidence.update(upstream)
            return {
                "ok": False,
                **upstream,
                "error_code": code if code in ONBOARDING_ERROR_CODES else "gemini_inference_failed",
                "error_message": err.message,
                "upstream_reason": err.upstream_reason,
                **action_fields,
                "model": model,
                "_evidence": (evidence, proxy_digest),
            }
        except (Failure, OSError, TimeoutError, ValueError) as err:
            code = (
                "gemini_inference_timeout"
                if time.monotonic() >= deadline
                else err.code
                if isinstance(err, Failure) and err.code in ONBOARDING_ERROR_CODES
                else "gemini_inference_failed"
            )
            action_fields = {}
            if code in (
                "gemini_account_verification_required",
                "gemini_account_ineligible",
                "gemini_account_suspended",
            ):
                action_fields = self._resolve_verification_action_urls(
                    snapshot,
                    proxy_url=proxy_url,
                    model=model,
                    session=session,
                    error_code=code,
                    timeout=max(4, min(10, int(max(1.0, deadline - time.monotonic())))),
                )
            self.finish_inference(
                evidence,
                "failed",
                code,
                validation_url=action_fields.get("validation_url"),
                appeal_url=action_fields.get("appeal_url"),
            )
            return {
                "ok": False,
                "error_code": code,
                **action_fields,
                "model": model,
            }
        finally:
            if conn is not None:
                conn.close()
            if session is not None and (evidence["state"] == "failed" or handle["cancel_event"].is_set()):
                session.cancel_turn(handle.get("request_id", request_id))
        text = parsed.get("text") if isinstance(parsed, dict) else None
        if not isinstance(text, str) or not text.strip():
            return {"ok": False, "error_code": "gemini_inference_invalid_output", "model": model}
        latency_ms = int((time.monotonic() - started) * 1000)
        self.finish_inference(evidence, "completed")
        usage = parsed.get("usage") if isinstance(parsed.get("usage"), dict) else None
        return {
            "ok": True,
            "model": model,
            "reply_preview": text.strip(),
            "usage": usage,
            "latency_ms": latency_ms,
            "_evidence": (evidence, proxy_digest),
        }

    def commit_login_terminal(self, identifier, terminal):
        env = self.environments[identifier]
        if not profile_secrets(terminal.directory, self.env_uid(env)):
            raise Failure(409)
        old_profile = env.get("profile")
        imported = env.pop("oauth_imported", False)
        completed_proxy_url = terminal.proxy_url
        completed_egress_opts = getattr(terminal, "egress_options", None)
        self._remove_account_from_shard(identifier)
        terminal.login_committed = True
        terminal.close(preserve=True)
        self.terminals.pop(identifier, None)
        profile_dir = self.directory / identifier / terminal.attempt
        install_id = env_installation_id(env)
        if install_id:
            try:
                _write_agy_installation_ids(
                    profile_dir / "home",
                    self.env_uid(env),
                    install_id,
                    anchor_dir=profile_dir,
                )
            except OSError as err:
                shutil.rmtree(profile_dir, ignore_errors=True)
                raise Failure(503) from err
        env.update(auth_state="authorized", profile=terminal.attempt)
        self.touch_environment(env)
        getattr(self, "_periodic_check_error_streaks", {}).pop(identifier, None)
        getattr(self, "_reauth_confirm_streaks", {}).pop(identifier, None)
        getattr(self, "_warm_backoff", {}).pop(identifier, None)
        getattr(self, "_provision_next_at", {}).pop(identifier, None)
        self._clear_token_refresh_backoff_locked(identifier)
        env.pop("account", None)
        env.pop("call_models", None)
        # Step 1 done: the token is on disk. The rest of the onboarding is driven explicitly
        # (onboarding-step) and the environment stays gated until smoke_chat passes.
        self._onboarding_token_exchanged_locked(env)
        self.save()
        if imported:
            (self.directory / identifier / "oauth-import.json").unlink(missing_ok=True)
        if old_profile and old_profile != terminal.attempt:
            shutil.rmtree(self.directory / identifier / old_profile, ignore_errors=True)
        self._remember_runtime_proxy(env, completed_proxy_url, completed_egress_opts)
        return env

    def _onboarding_token_exchanged_locked(self, env):
        ob = env.get("onboarding")
        if not isinstance(ob, dict) or ob.get("status") == "completed":
            ob = self._onboarding_begin_locked(env, token_exchange="completed")
            return ob
        ts = now()
        ob["steps"]["token_exchange"].update(
            status="completed",
            finished_at=ts,
            error_code=None,
            error_message=None,
        )
        for name in ONBOARDING_STEPS[1:]:
            ob["steps"][name] = self._onboarding_step_record()
        ob.update(
            attempt=secrets.token_hex(16),
            status="pending",
            current_step="init",
            updated_at=ts,
            completed_at=None,
        )
        return ob

    def terminal_request(self, operation, env, body):
        identifier = env["id"]
        session_id = body.get("session_id")
        if not isinstance(session_id, str) or not ATTEMPT.fullmatch(session_id):
            raise Failure(400)
        terminal = self.terminals.get(identifier)
        if operation == "terminal-stop":
            if terminal and terminal.session_id == session_id:
                self.stop_terminal(identifier)
            return {}
        if operation == "terminal-io":
            closed = {"data": "", "closed": True}
            if not terminal or terminal.session_id != session_id:
                return closed
            try:
                self.ensure_payload(legacy_install=False)
            except Failure:
                self.stop_terminal(identifier)
                raise
            size = terminal_size(body)
            text = body.get("input", "")
            if not isinstance(text, str):
                raise Failure(400)
            data = text.encode("utf-8")
            if len(data) > TERMINAL_INPUT:
                raise Failure(400)
            if time.monotonic() < terminal.deadline:
                try:
                    output = terminal.relay(data, size)
                    if terminal.login and terminal.login_ready():
                        updated_env = self.commit_login_terminal(identifier, terminal)
                        return {
                            "data": output,
                            "closed": True,
                            "login_complete": True,
                            "environment": self.view(updated_env),
                        }
                    return {"data": output, "closed": False}
                except Failure as error:
                    if error.status != 409:
                        raise
                except OSError:
                    pass
            self.stop_terminal(identifier)
            return closed

        login = bool(body.get("login"))
        if (
            terminal
            or self.running(identifier)
            or any(other.session_id == session_id for other in self.terminals.values())
        ):
            raise Failure(409, "gemini_terminal_conflict")
        if env.get("auth_method", "oauth") != "oauth":
            raise Failure(409, TERMINAL_OAUTH)
        if login:
            profile = None
            credentials = ()
        else:
            if env["auth_state"] != "authorized" or not env.get("profile"):
                raise Failure(409, TERMINAL_OAUTH)
            profile = self.directory / identifier / env["profile"]
            credentials = profile_secrets(profile, self.env_uid(env))
            if not credentials:
                raise Failure(409, TERMINAL_OAUTH)
        if body.get("proxy_id") != env["proxy_id"]:
            raise Failure(409, "gemini_terminal_conflict")
        proxy_url = body.get("proxy_url")
        proxy_config(proxy_url)
        if login:
            if not isinstance(body.get("proxy_sha256"), str):
                raise Failure(409, "gemini_proxy_calibration_mismatch")
            verify_proxy_sha256(body, proxy_url)
            self._observe_egress_ip(env, body)
        egress_opts = normalize_egress_options(body.get("egress_options"))
        size = terminal_size(body, required=True)
        if login:
            self.ensure_oauth_runtime()
        else:
            self.ensure_payload()
        self._remember_runtime_proxy(env, proxy_url, egress_opts)
        self.stop_run(identifier)
        self.stop_native_session(identifier)
        if login:
            self._remove_account_from_shard(identifier)
        try:
            if not login:
                issue = self.oauth_runtime_issue()
                if issue:
                    raise Failure(503, issue)
            self.terminals[identifier] = Terminal(
                self,
                env,
                proxy_url,
                profile,
                size,
                session_id,
                credentials,
                login=login,
                **({"egress_options": egress_opts} if egress_opts else {}),
            )
            if login:
                # A (re-)authorization gates the environment from the moment it starts; the old
                # credential stays on disk until a new one is committed.
                self._onboarding_begin_locked(env, token_exchange="running")
                self.save()
        except Failure as error:
            if not login and error.code == TERMINAL_OAUTH:
                env["auth_state"] = "reauth_required"
                self.touch_environment(env)
                self.save()
                raise
            if login:
                stage = error.stage if error.stage in AUTH_FAILURE_STAGES else None
                code = (
                    error.code
                    if error.code in SANDBOX_ERROR_CODES
                    else "gemini_authorization_unavailable"
                )
                if isinstance(error.reason, str) and SAFE_AUTH_REASON.fullmatch(error.reason):
                    reason_kind = error.reason
                else:
                    cause = getattr(error, "__cause__", None) or error
                    if isinstance(cause, subprocess.TimeoutExpired):
                        reason_kind = "timeout"
                    elif isinstance(cause, subprocess.CalledProcessError) and isinstance(
                        cause.returncode, int
                    ):
                        reason_kind = f"exit_code={cause.returncode}"
                    elif isinstance(cause, OSError):
                        reason_kind = "os_error"
                    else:
                        reason_kind = "failed"
                stage_text = f" stage={stage}" if stage else ""
                print(
                    f"Gemini CLI authorization did not start{stage_text} reason={reason_kind}",
                    file=sys.stderr,
                )
                raise Failure(503, code, stage=stage) from error
            raise Failure(503, "gemini_terminal_unavailable") from error
        except (OSError, subprocess.SubprocessError) as error:
            if login:
                reason_kind = (
                    "timeout"
                    if isinstance(error, subprocess.TimeoutExpired)
                    else f"exit_code={error.returncode}"
                    if isinstance(error, subprocess.CalledProcessError)
                    and isinstance(error.returncode, int)
                    else "os_error"
                    if isinstance(error, OSError)
                    else "failed"
                )
                print(
                    f"Gemini CLI authorization did not start reason={reason_kind}",
                    file=sys.stderr,
                )
                raise Failure(503, "gemini_authorization_unavailable") from error
            raise Failure(503, "gemini_terminal_unavailable") from error
        return {"ok": True}

    def close(self):
        failed = False
        with self.lock:
            for identifier in list(self.active_infers):
                self.cancel_infer(identifier)
            for shard_id in list(self.daemon_shards):
                try:
                    self._stop_shard(shard_id)
                except (OSError, subprocess.SubprocessError):
                    failed = True
            for stop, active in (
                (self.stop_run, self.runs),
                (self.stop_native_session, self.native_sessions),
                (self.stop_terminal, self.terminals),
            ):
                for identifier in list(active):
                    try:
                        stop(identifier)
                    except (OSError, subprocess.SubprocessError):
                        failed = True
        if failed:
            raise RuntimeError("Gemini child cleanup failed")

    @contextmanager
    def _timed_lock(self, stage):
        started = time.monotonic()
        self.lock.acquire()
        acquired = time.monotonic()
        try:
            yield
        finally:
            self.lock.release()
            log_slow_stage(stage + "_hold", acquired)
            if acquired - started >= 0.1:
                print(f"Gemini host stage={stage}_wait elapsed_ms={int((acquired - started) * 1000)}", file=sys.stderr)

    def _worker_idle_locked(self, identifier, worker, shard):
        workers = self.daemon_shards if shard else self.native_sessions
        if workers.get(identifier) is not worker:
            return False
        members = worker.members if shard else (identifier,)
        return all(not self.active_infers.get(key) and self.runs.get(key, {}).get("process") is None
                   for key in members)

    def _cleanup_worker(self, candidate):
        identifier, worker, shard, last_probe, last_used = candidate
        # health() also changes readiness. Only the socket read may run speculatively.
        alive = worker.is_alive()
        if alive:
            started = time.monotonic()
            status = worker.probe_health(timeout=0.5)
            log_slow_stage("cleanup_health", started)
        # Serialize teardown with startup, but never wait for startup under Host.lock.
        guard = self._shard_lock(identifier) if shard else self._session_lock(identifier)
        if not guard.acquire(blocking=False):
            return
        retiring = False
        try:
            with self._timed_lock("cleanup_apply"):
                if (not self._worker_idle_locked(identifier, worker, shard)
                        or getattr(worker, "_last_health_at", 0.0) != last_probe
                        or getattr(worker, "last_used", None) != last_used):
                    return
                if alive and worker.is_alive():
                    if worker_has_direct_requests(status):
                        worker._last_health_at = time.monotonic()
                        return
                    if record_worker_health(worker, status):
                        if shard:
                            self._clear_shard_fault(identifier)
                        else:
                            getattr(self, "_warm_backoff", {}).pop(identifier, None)
                    if not worker.is_severely_unhealthy():
                        return
                if shard:
                    del self.daemon_shards[identifier]
                    retiring = True
                    self._record_shard_fault(identifier)
                else:
                    diag = session_diagnostic(worker) if alive else None
                    del self.native_sessions[identifier]
                    self._retiring_native.add(identifier)
                    retiring = True
                    if not getattr(worker, "_ever_ready", False) or diag is not None:
                        self._record_warm_failure_locked(identifier)
                        self._schedule_reauth_check_locked(identifier)
        finally:
            # Once detached, even a failed re-auth thread launch must close the
            # old worker before a replacement can take over its files and network.
            try:
                if retiring:
                    worker.close()
            finally:
                if retiring and not shard:
                    with self._timed_lock("cleanup_retire"):
                        self._retiring_native.discard(identifier)
                guard.release()

    def cleanup(self):
        with self._timed_lock("cleanup_select"):
            now_mono = time.monotonic()
            due = []
            for shard, workers in ((True, self.daemon_shards), (False, self.native_sessions)):
                for identifier, worker in workers.items():
                    if not self._worker_idle_locked(identifier, worker, shard):
                        continue
                    last = getattr(worker, "_last_health_at", 0.0)
                    if not worker.is_alive() or now_mono - last >= NATIVE_HEALTH_POLL_INTERVAL:
                        due.append((identifier, worker, shard, last, getattr(worker, "last_used", None)))
        if len(due) == 1:
            self._cleanup_worker(due[0])
        elif due:
            with ThreadPoolExecutor(max_workers=4, thread_name_prefix="gemini-health") as pool:
                list(pool.map(self._cleanup_worker, due))
        with self._timed_lock("cleanup_maintenance"):
            self._cleanup_locked()

    def _cleanup_locked(self):
        now_mono = time.monotonic()
        for identifier, entry in list(self.runs.items()):
            if entry["process"] is None and time.monotonic() >= entry["deadline"]:
                self.stop_run(identifier)
            else:
                self.update_run(entry)
        if self.terminals or self.runs or self.native_sessions:
            try:
                self.ensure_payload(legacy_install=False)
            except Failure:
                for identifier in list(self.active_infers):
                    self.cancel_infer(identifier)
                for identifier in list(self.runs):
                    self.stop_run(identifier)
                for identifier in list(self.native_sessions):
                    self.stop_native_session(identifier)
                for identifier in list(self.terminals):
                    self.stop_terminal(identifier)
                return
        for identifier, terminal in list(self.terminals.items()):
            if (
                terminal.login
                and not terminal.alive()
                and time.monotonic() < terminal.deadline
            ):
                if profile_secrets(terminal.directory, terminal.uid):
                    continue
                dead_since = getattr(terminal, "_dead_since", None)
                if dead_since is None:
                    terminal._dead_since = now_mono
                    continue
                if not getattr(terminal, "_eof", False) and (now_mono - dead_since) < 2.0:
                    continue
            if (
                time.monotonic() >= terminal.deadline
                or not terminal.alive()
                or not terminal.live_profile()
            ):
                self.stop_terminal(identifier)
            else:
                try:
                    terminal.flush_input()
                except OSError:
                    self.stop_terminal(identifier)
        for identifier in list(self.environments):
            if identifier not in self.native_sessions:
                self._schedule_warm_locked(identifier)
            self._schedule_eligibility_probe_locked(identifier)

    def _post_auth_provision(self, env, proxy_url, *, refresh_target, egress_options=None):
        opts = normalize_egress_options(egress_options)
        if (
            env.get("auth_method", "oauth") == "oauth"
            and not env.get("oauth_imported")
            and self.egress is not None
            and self.oauth_runtime_issue() is None
        ):
            try:
                self.pull_models(env, proxy_url, refresh_target=refresh_target,
                                 return_view=False, egress_options=opts)
            except (
                Failure,
                OSError,
                subprocess.SubprocessError,
                ValueError,
                RuntimeError,
            ):
                pass
        with self._timed_lock("provision_recheck"):
            env = dict(self._refresh_target_locked(env, refresh_target))
        try:
            self.refresh_account(
                env,
                proxy_url,
                auto_pull_models=False,
                refresh_target=refresh_target,
                return_view=False,
                egress_options=opts,
            )
        except (
            Failure,
            OSError,
            subprocess.SubprocessError,
            ValueError,
            RuntimeError,
        ):
            pass

    def _read_computer_machine_id(self, env_dir, env):
        comp_mid = env_dir / "computer" / "system" / "etc" / "machine-id"
        try:
            if comp_mid.is_file() and not comp_mid.is_symlink():
                val = _valid_machine_id(comp_mid.read_text(encoding="ascii", errors="ignore"))
                if val:
                    return val
        except OSError:
            pass
        cp = env.get("computer_profile")
        if isinstance(cp, dict):
            dev = cp.get("device")
            if isinstance(dev, dict):
                val = _valid_machine_id(dev.get("machine_id"))
                if val:
                    return val
        return None

    def _align_computer_machine_id_to_env(self, env_dir, env, env_mid_path):
        cp = env.get("computer_profile")
        fp_rev = cp.get("fingerprint_rev", 1) if isinstance(cp, dict) else 1
        if isinstance(fp_rev, int) and fp_rev >= 2:
            return
        try:
            canonical_mid = _valid_machine_id(
                env_mid_path.read_text(encoding="ascii", errors="ignore")
            )
        except OSError:
            return
        if not canonical_mid:
            return
        comp_dir = env_dir / "computer"
        if not comp_dir.is_dir() or comp_dir.is_symlink():
            return
        env_fd = None
        comp_fd = None
        sys_fd = None
        etc_fd = None
        try:
            env_fd = _open_dir_fd_nofollow(env_dir)
            comp_fd = os.open("computer", _DIR_OPEN_FLAGS, dir_fd=env_fd)
            sys_fd = os.open("system", _DIR_OPEN_FLAGS, dir_fd=comp_fd)
            etc_fd = os.open("etc", _DIR_OPEN_FLAGS, dir_fd=sys_fd)
            cur_mid = None
            try:
                rfd = os.open("machine-id", _FILE_READ_FLAGS, dir_fd=etc_fd)
                with os.fdopen(rfd, "rb") as stream:
                    cur_mid = _valid_machine_id(stream.read(128).decode("ascii", errors="ignore"))
            except FileNotFoundError:
                cur_mid = None
            if cur_mid != canonical_mid:
                _atomic_write_bytes_in_dir_fd(
                    etc_fd,
                    "machine-id",
                    (canonical_mid + "\n").encode("ascii"),
                    mode=0o644,
                )
            try:
                pfd = os.open("computer-profile.json", _FILE_READ_FLAGS, dir_fd=comp_fd)
                with os.fdopen(pfd, "rb") as stream:
                    raw_prof = json.loads(stream.read(_MAX_SYSFILE_BYTES).decode("utf-8"))
                if isinstance(raw_prof, dict) and isinstance(raw_prof.get("device"), dict):
                    if raw_prof["device"].get("machine_id") != canonical_mid:
                        raw_prof["device"]["machine_id"] = canonical_mid
                        _atomic_write_bytes_in_dir_fd(
                            comp_fd,
                            "computer-profile.json",
                            (json.dumps(raw_prof, indent=2, sort_keys=True) + "\n").encode("utf-8"),
                            mode=0o644,
                        )
            except (FileNotFoundError, ValueError):
                pass
        except OSError:
            pass
        finally:
            for fd in (etc_fd, sys_fd, comp_fd, env_fd):
                if fd is not None:
                    os.close(fd)

    def ensure_env_machine_id(self, env):
        env_dir = self.directory / env["id"]
        env_dir.mkdir(mode=0o711, exist_ok=True)
        env_dir.chmod(0o711)
        target = env_dir / "machine-id"
        if target.exists():
            info = target.lstat()
            if not stat.S_ISREG(info.st_mode) or info.st_uid != 0 or info.st_mode & 0o022:
                raise Failure(503, "license_invalid")
            self._align_computer_machine_id_to_env(env_dir, env, target)
            return target
        initial_mid = self._read_computer_machine_id(env_dir, env) or secrets.token_hex(16)
        staging = env_dir / f".machine-id.{secrets.token_hex(8)}"
        try:
            with os.fdopen(
                os.open(staging, os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o644), "w"
            ) as out:
                out.write(initial_mid + "\n")
                out.flush()
                os.fsync(out.fileno())
            os.chmod(staging, 0o644)
            staging.replace(target)
        finally:
            staging.unlink(missing_ok=True)
        return target

    def ensure_env_license_dir(self, env):
        env_dir = self.directory / env["id"]
        env_dir.mkdir(mode=0o711, exist_ok=True)
        env_dir.chmod(0o711)
        uid = self.env_uid(env)
        target = env_dir / "crag-license"
        if target.exists() or target.is_symlink():
            info = target.lstat()
            if not stat.S_ISDIR(info.st_mode) or info.st_uid != uid or (info.st_mode & 0o7777) != 0o700:
                raise Failure(503, "license_invalid")
            return target
        target.mkdir(mode=0o700)
        os.chown(target, uid, uid)
        os.chmod(target, 0o700)
        return target

    def run_craggemini_license_cli(self, env, extra_args, input_code=None):
        if env.get("auth_method", "oauth") != "oauth":
            raise Failure(409, "gemini_subscription_oauth_only")
        self.ensure_payload(legacy_install=False)
        uid = self.env_uid(env)
        machine_id = self.ensure_env_machine_id(env)
        license_dir = self.ensure_env_license_dir(env)
        staging_dir = None
        try:
            bwrap_args = [
                "setpriv",
                "--reuid",
                str(uid),
                "--regid",
                str(uid),
                "--clear-groups",
                "--no-new-privs",
                "--inh-caps=-all",
                "--ambient-caps=-all",
                "--bounding-set=-all",
                resolve_bwrap_argv0(host_root=active_host_root()),
                "--unshare-pid",
                "--unshare-ipc",
                "--unshare-uts",
                "--unshare-net",
                "--die-with-parent",
                "--clearenv",
                "--ro-bind",
                "/usr",
                "/usr",
                "--ro-bind-try",
                "/lib",
                "/lib",
                "--ro-bind-try",
                "/lib64",
                "/lib64",
                "--ro-bind-try",
                "/bin",
                "/bin",
                "--ro-bind",
                str(machine_id),
                "/etc/machine-id",
                "--dir",
                "/run",
                "--dir",
                "/run/kin",
                "--dir",
                "/run/kin/crag-license",
                "--bind",
                str(license_dir),
                "/run/kin/crag-license",
                "--ro-bind",
                str(self.payload / "craggemini"),
                "/opt/craggemini",
                "--proc",
                "/proc",
                "--tmpfs",
                "/tmp",
            ]
            if self.crag_host_dir is not None and self.crag_host_dir.is_dir():
                bwrap_args.extend(
                    [
                        "--dir",
                        "/run/kin/crag-host",
                        "--ro-bind",
                        str(self.crag_host_dir),
                        "/run/kin/crag-host",
                    ]
                )
            if self.payload_mode == "crag_subscription":
                bwrap_args.extend(
                    [
                        "--ro-bind",
                        str(self.payload / "craggemini.payload.enc"),
                        "/opt/craggemini.payload.enc",
                        "--ro-bind",
                        str(self.payload / "manifest.json"),
                        "/opt/manifest.json",
                        "--ro-bind",
                        str(self.payload / "crag-license-public.pem"),
                        "/opt/crag-license-public.pem",
                    ]
                )
            cli_args = [
                "/opt/craggemini",
                "--vm-id",
                env["id"],
                "--license-dir",
                "/run/kin/crag-license",
                "--host-license-dir",
                "/run/kin/crag-host",
                *extra_args,
            ]
            if input_code is not None:
                staging_dir = self.directory / env["id"] / f".activate-{secrets.token_hex(8)}"
                staging_dir.mkdir(mode=0o700)
                os.chown(staging_dir, uid, uid)
                code_file = staging_dir / "code.txt"
                with os.fdopen(
                    os.open(code_file, os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o600),
                    "w",
                    encoding="utf-8",
                ) as out:
                    out.write(input_code.strip() + "\n")
                    out.flush()
                    os.fsync(out.fileno())
                os.chown(code_file, uid, uid)
                os.chmod(code_file, 0o600)
                bwrap_args.extend(["--dir", "/tmp/activate", "--ro-bind", str(staging_dir), "/tmp/activate"])
                cli_args.extend(["--license-activate-file", "/tmp/activate/code.txt"])
            result = subprocess.run(
                bwrap_args + ["--"] + cli_args,
                timeout=10,
                capture_output=True,
                text=True,
                env=SYSTEM_ENV,
            )
            if result.returncode != 0:
                status_code, error_code = classify_craggemini_license_cli_error(
                    result.stdout,
                    result.stderr,
                    sync_pending=self._crag_host_sync_pending(),
                )
                raise Failure(status_code, error_code)
            data = json.loads(result.stdout)
            if not isinstance(data, dict):
                raise Failure(503, "license_invalid")
            return data
        except Failure:
            raise
        except (OSError, subprocess.SubprocessError, ValueError) as error:
            classified = classify_craggemini_license_host_error(error)
            if classified is not None:
                status_code, error_code = classified
                raise Failure(status_code, error_code) from None
            raise Failure(503, "license_unconfigured") from None
        finally:
            if staging_dir is not None:
                shutil.rmtree(staging_dir, ignore_errors=True)

    def _crag_host_sync_pending(self):
        host_dir = getattr(self, "crag_host_dir", None)
        if host_dir is None:
            return False
        try:
            marker = host_dir / "sync-pending"
            return marker.exists() or marker.is_symlink()
        except OSError:
            return False

    def _expected_payload_key_id(self):
        payload_dir = getattr(self, "payload", None)
        if payload_dir is None:
            return None
        manifest_path = payload_dir / "manifest.json"
        try:
            fd = os.open(manifest_path, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK)
            with os.fdopen(fd, "rb") as stream:
                info = os.fstat(stream.fileno())
                if not stat.S_ISREG(info.st_mode) or info.st_size > 65536:
                    return None
                data = json.loads(stream.read(65537).decode("utf-8", errors="strict"))
        except (OSError, UnicodeDecodeError, ValueError):
            return None
        if not isinstance(data, dict):
            return None
        payload = data.get("payload")
        if not isinstance(payload, dict):
            return None
        key_id = payload.get("key_id")
        return key_id if isinstance(key_id, str) and SHA256.fullmatch(key_id) else None

    def _read_env_permit_payload_key_id(self, env):
        directory = getattr(self, "directory", None)
        if directory is None:
            return None
        reg_file = directory / env["id"] / "crag-license" / "registration.code"
        try:
            fd = os.open(reg_file, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK)
            with os.fdopen(fd, "rb") as stream:
                info = os.fstat(stream.fileno())
                if not stat.S_ISREG(info.st_mode) or info.st_size > 65536:
                    return None
                text = stream.read(65537).decode("utf-8", errors="strict")
        except (OSError, UnicodeDecodeError):
            return None
        return extract_permit_payload_key_id(text)

    @staticmethod
    def _stat_token(path):
        if path is None:
            return None
        try:
            st = os.lstat(path)
            return (st.st_dev, st.st_ino, st.st_size, st.st_mtime_ns, st.st_ctime_ns)
        except OSError:
            return None

    def _license_cache_state(self):
        lock = getattr(self, "_license_cache_lock", None)
        if lock is None:
            lock = threading.Lock()
            self._license_cache_lock = lock
        cache = getattr(self, "_license_status_cache", None)
        if cache is None:
            cache = {}
            self._license_status_cache = cache
        return lock, cache

    def _license_inflight_map(self):
        inflight = getattr(self, "_license_status_inflight", None)
        if inflight is None:
            inflight = {}
            self._license_status_inflight = inflight
        return inflight

    def _invalidate_license_cache(self, env_id=None):
        lock, cache = self._license_cache_state()
        with lock:
            inflight = self._license_inflight_map()
            if env_id is None:
                cache.clear()
                inflight.clear()
            else:
                cache.pop(env_id, None)
                inflight.pop(env_id, None)

    @staticmethod
    def _license_valid_ttl_secs(env_id):
        # Spread valid TTL across 300..359s per env so 50+ accounts never expire
        # in a single thundering-herd wave while hard file changes still invalidate immediately.
        jitter = zlib.crc32(str(env_id).encode("utf-8")) % 60
        return 300.0 + float(jitter)

    @staticmethod
    def _license_fp_swr_compatible(cached_fp, current_fp):
        # Index 9 is the shared host `entitlement.code` stat token. When adding one
        # new account updates the host roster file, already-verified environments
        # with unchanged per-env/payload/revocation files can serve SWR on `list`
        # and revalidate asynchronously instead of stalling >50 serial bwrap forks.
        # Deleting `entitlement.code` (token becomes None) fails closed immediately.
        if (
            not isinstance(cached_fp, tuple)
            or not isinstance(current_fp, tuple)
            or len(cached_fp) != 13
            or len(current_fp) != 13
        ):
            return False
        if cached_fp[9] is None or current_fp[9] is None:
            return False
        return cached_fp[:9] == current_fp[:9] and cached_fp[10:] == current_fp[10:]

    def _license_registration_tokens(self, env_id):
        directory = getattr(self, "directory", None)
        lic_dir = (directory / env_id / "crag-license") if directory is not None else None
        return (
            self._stat_token(lic_dir / "registration.code" if lic_dir is not None else None),
            self._stat_token(lic_dir / "device.json" if lic_dir is not None else None),
        )

    def _license_status_fingerprint(self, env):
        env_id = env["id"]
        host_dir = getattr(self, "crag_host_dir", None)
        payload_dir = getattr(self, "payload", None)
        return (
            env_id,
            getattr(self, "payload_mode", None),
            getattr(self, "verified_payload", None),
            self._stat_token(payload_dir / "manifest.json" if payload_dir is not None else None),
            self._stat_token(payload_dir / "craggemini" if payload_dir is not None else None),
            self._stat_token(payload_dir / "craggemini.payload.enc" if payload_dir is not None else None),
            self._stat_token(payload_dir / "crag-license-public.pem" if payload_dir is not None else None),
            *self._license_registration_tokens(env_id),
            self._stat_token(host_dir / "entitlement.code" if host_dir is not None else None),
            self._stat_token(host_dir / "revoked" if host_dir is not None else None),
            self._stat_token(host_dir / "sync-pending" if host_dir is not None else None),
            self._stat_token(Path("/etc/machine-id")),
        )

    def _get_cached_license_status(self, env, *, allow_swr=False, fingerprint=None):
        env_id = env["id"]
        fp = fingerprint if fingerprint is not None else self._license_status_fingerprint(env)
        lock, cache = self._license_cache_state()
        now_mono = time.monotonic()
        now_wall = time.time()
        with lock:
            entry = cache.get(env_id)
            if entry is None:
                return None, fp
            cached_fp, cached_at, status = entry
            is_valid = status.get("valid") is True
            expires_at = status.get("expires_at")
            if isinstance(expires_at, (int, float)) and now_wall >= expires_at:
                return None, fp
            not_before = status.get("not_before")
            if isinstance(not_before, (int, float)) and now_wall < not_before:
                return None, fp
            ttl = self._license_valid_ttl_secs(env_id) if is_valid else 5.0
            if cached_fp == fp and (now_mono - cached_at) < ttl:
                return dict(status), fp
            if (
                allow_swr
                and is_valid
                and self._license_fp_swr_compatible(cached_fp, fp)
            ):
                return dict(status), fp
            return None, fp

    def _needs_license_refresh(self, env):
        env_id = env["id"]
        fp = self._license_status_fingerprint(env)
        lock, cache = self._license_cache_state()
        now_mono = time.monotonic()
        now_wall = time.time()
        with lock:
            entry = cache.get(env_id)
            if entry is None:
                return "missing"
            cached_fp, cached_at, status = entry
            is_valid = status.get("valid") is True
            expires_at = status.get("expires_at")
            if isinstance(expires_at, (int, float)) and now_wall >= expires_at:
                return "missing"
            not_before = status.get("not_before")
            if isinstance(not_before, (int, float)) and now_wall < not_before:
                return "missing"
            ttl = self._license_valid_ttl_secs(env_id) if is_valid else 5.0
            if cached_fp == fp and (now_mono - cached_at) < ttl:
                return "fresh"
            if is_valid and self._license_fp_swr_compatible(cached_fp, fp):
                return "stale"
            return "missing"

    def license_status(self, env, *, use_cache=True, allow_swr=False):
        if env.get("auth_method", "oauth") == "api_key":
            return {
                "product": "craggemini",
                "status": "not_required",
                "valid": True,
                "seat_required": False,
                "vm_id": env["id"],
            }
        fp = None
        if use_cache:
            cached, fp = self._get_cached_license_status(env, allow_swr=allow_swr)
            if cached is not None:
                return cached
        env_id = env["id"]
        # Per-env singleflight so concurrent list/get requests do not fork duplicate
        # bwrap license checks for the same environment.
        leader = True
        wait_event = None
        if use_cache:
            lock, _ = self._license_cache_state()
            with lock:
                inflight = self._license_inflight_map()
                existing_event = inflight.get(env_id)
                if existing_event is not None:
                    leader = False
                    wait_event = existing_event
                else:
                    wait_event = threading.Event()
                    inflight[env_id] = wait_event
        if not leader and wait_event is not None:
            wait_event.wait(timeout=15.0)
            cached, fp = self._get_cached_license_status(env, allow_swr=allow_swr)
            if cached is not None:
                return cached
        try:
            try:
                status = self.run_craggemini_license_cli(env, ["--license-status"])
                status = reconcile_craggemini_license_status(
                    status,
                    expected_payload_key_id=(
                        self._expected_payload_key_id()
                        if self.payload_mode == "crag_subscription"
                        else None
                    ),
                    permit_payload_key_id=(
                        None
                        if status.get("payload_key_id")
                        else self._read_env_permit_payload_key_id(env)
                    ),
                    sync_pending=self._crag_host_sync_pending(),
                )
                status.setdefault("product", "craggemini")
                status["seat_required"] = True
            except Failure as error:
                code = (
                    error.code
                    if error.code in LICENSE_ERROR_CODES
                    or error.code in SANDBOX_ERROR_CODES
                    or error.code in HOST_RESOURCE_ERROR_CODES
                    else "license_unconfigured"
                )
                status = {
                    "product": "craggemini",
                    "status": (
                        "unlicensed"
                        if code == "license_required"
                        else "sync_pending"
                        if code == "gemini_subscription_sync_pending"
                        else "host_resource_exhausted"
                        if code in HOST_RESOURCE_ERROR_CODES
                        else "unconfigured"
                    ),
                    "valid": False,
                    "seat_required": True,
                    **(
                        {"sync_pending": True}
                        if code == "gemini_subscription_sync_pending"
                        else {}
                    ),
                    "vm_id": env["id"],
                    "code": code,
                }
            if use_cache:
                if fp is None:
                    fp = self._license_status_fingerprint(env)
                lock, cache = self._license_cache_state()
                with lock:
                    # A concurrent clear or replacement also revokes this writer.
                    if self._license_inflight_map().get(env_id) is wait_event:
                        if len(cache) > MAX_ENVIRONMENTS * 2:
                            cache.clear()
                        cache[env_id] = (fp, time.monotonic(), dict(status))
            return status
        finally:
            if use_cache and leader and wait_event is not None:
                lock, _ = self._license_cache_state()
                with lock:
                    inflight = self._license_inflight_map()
                    if inflight.get(env_id) is wait_event:
                        inflight.pop(env_id, None)
                wait_event.set()

    def license_release_candidate(self, env):
        if env.get("auth_method", "oauth") != "oauth":
            return {"permit_sha256": None, "seat_required": False}
        reg_file = self.directory / env["id"] / "crag-license" / "registration.code"
        try:
            fd = os.open(reg_file, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK)
            with os.fdopen(fd, "rb") as stream:
                info = os.fstat(stream.fileno())
                if not stat.S_ISREG(info.st_mode) or info.st_size > 65536:
                    return {"permit_sha256": None, "seat_required": True}
                text = stream.read(65537).decode("utf-8", errors="strict").strip()
            if text.startswith("CRAGS1."):
                return {
                    "permit_sha256": hashlib.sha256(text.encode("utf-8")).hexdigest(),
                    "seat_required": True,
                }
            return {"permit_sha256": None, "seat_required": True}
        except (OSError, UnicodeDecodeError):
            return {"permit_sha256": None, "seat_required": True}

    def license_clear(self, env):
        identifier = env["id"]
        self.cancel_infer(identifier)
        self.stop_run(identifier)
        self.stop_native_session(identifier)
        self._clear_runtime_proxy(identifier)
        reg_file = self.directory / identifier / "crag-license" / "registration.code"
        try:
            if reg_file.exists() and not reg_file.is_symlink():
                reg_file.unlink()
        except OSError:
            pass
        self._sync_shard_account_license(env)
        self._invalidate_license_cache(identifier)
        return {"cleared": True}

    def _view_workers(self, identifier):
        shard_id = self._account_shard_map.get(identifier)
        return self.native_sessions.get(identifier), self.daemon_shards.get(shard_id) if shard_id else None

    @staticmethod
    def _runtime_ready(env, session, shard):
        shard_ready = (
            shard is not None
            and env["id"] in shard.members
            and shard.is_alive()
            and not shard.is_severely_unhealthy()
        )
        return (
            (env.get("auth_method") == "api_key" and env["auth_state"] == "authorized" and bool(env.get("call_models")))
            or shard_ready
            or (
                session is not None
                and session.is_alive()
                and not session.is_severely_unhealthy()
                and session_diagnostic(session) is None
            )
        )

    def view(self, env, *, allow_license_swr=False, prepared=None):
        method = env.get("auth_method", "oauth")
        if prepared is None:
            runtime_ready = self._runtime_ready(env, *self._view_workers(env["id"]))
            crag_license = (
                self.license_status(env, allow_swr=allow_license_swr)
                if self.payload_mode == "crag_subscription" else None
            )
            credential_state = (
                self._profile_credential_health(env)
                if method == "oauth" and not env.get("oauth_imported") else None
            )
        else:
            runtime_ready, crag_license, credential_state = prepared
        account = env.get("account", {})
        call_models = env.get("call_models")
        has_call_models = isinstance(call_models, list) and len(call_models) > 0
        return {
            "id": env["id"],
            **({"slot": env["slot"]} if isinstance(env.get("slot"), int) else {}),
            "name": env["name"],
            "proxy_id": env["proxy_id"],
            "auth_state": env["auth_state"],
            "auth_method": method,
            **({"oauth_imported": True} if env.get("oauth_imported") else {}),
            "runtime_ready": runtime_ready,
            "max_concurrency": env_concurrency(env, self.runtime_policy),
            "concurrency_override": env.get("concurrency_override", env.get("max_concurrency") is not None),
            "max_sessions": env_capacity(env, self.runtime_policy, "max_sessions"),
            "max_sessions_override": env.get("max_sessions_override", env.get("max_sessions") is not None),
            "active_slots": len(self.active_infers.get(env["id"], {})),
            "capabilities": list(FULL_CAPABILITIES if method == "api_key" else NATIVE_CAPABILITIES),
            "kernel_version": self.payload_version,
            "models": list(call_models) if has_call_models else [],
            "models_discovered": has_call_models,
            "account": account,
            **(
                {"computer_profile": _sanitize_computer_profile(env["computer_profile"])}
                if isinstance(env.get("computer_profile"), dict)
                else {}
            ),
            **(
                {"telemetry_enabled": env["telemetry_enabled"]}
                if type(env.get("telemetry_enabled")) is bool
                else {}
            ),
            **({"credential_state": credential_state} if credential_state is not None else {}),
            **({"crag_license": crag_license} if crag_license is not None else {}),
            **(
                {"onboarding": self.onboarding_view(env)}
                if isinstance(env.get("onboarding"), dict)
                else {}
            ),
            "created_at": env.get("created_at"),
            "updated_at": env.get("updated_at"),
            # Internal evidence binding only; the panel projection never exposes this digest.
            "inference_binding": hashlib.sha256(
                json.dumps(
                    self.business_inference_binding(env), separators=(",", ":")
                ).encode()
            ).hexdigest(),
            **self.last_inference_view(env),
        }

    def probe_imported_account(self, slot, proxy_url, credential, *, platform=None):
        if credential["expiry"] <= time.time():
            return {"state": "reauth_required", "checked_at": now()}
        extra = {"platform": platform} if platform else {}
        return read_account(
            self.uid_base + (slot % MAX_NETNS_SLOTS),
            proxy_url,
            "oauth_import",
            oauth_token=credential,
            timeout=OAUTH_ACCOUNT_READ_TIMEOUT,
            **extra,
        )

    def _agy_path(self):
        return (self.payload / "agy") if getattr(self, "payload", None) is not None else None

    def _heal_env_dir_perms(self, env):
        if not isinstance(env, dict):
            return
        identifier = env.get("id")
        if not isinstance(identifier, str) or not identifier:
            return
        env_dir = self.directory / identifier
        _ensure_traversable_dir(env_dir)
        profile = env.get("profile")
        if isinstance(profile, str) and ATTEMPT.fullmatch(profile):
            _ensure_traversable_dir(env_dir / profile)

    def probe_refresh_imported_account(self, slot, proxy_url, credential, *, platform=None):
        extra = {"platform": platform} if platform else {}
        result = read_account(
            self.uid_base + (slot % MAX_NETNS_SLOTS),
            proxy_url,
            "oauth_refresh_import",
            oauth_token=credential,
            timeout=OAUTH_ACCOUNT_READ_TIMEOUT,
            agy_path=self._agy_path(),
            **extra,
        )
        if not isinstance(result, dict):
            return {"account": {"state": "error", "checked_at": now()}}
        if isinstance(result.get("account"), dict):
            return result
        return {"account": result}

    def _write_imported_profile(
        self, env_dir, uid, token_doc, project_id=None, installation_id=None
    ):
        env_dir.chmod(0o711)
        profile_id = secrets.token_hex(16)
        profile_dir = env_dir / profile_id
        profile_dir.mkdir(mode=0o711)
        profile_dir.chmod(0o711)
        home = profile_dir / "home"
        settings = home / ".gemini" / "antigravity-cli"
        for private in (home, home / ".gemini", settings):
            private.mkdir(mode=0o700)
            os.chmod(private, 0o700)
            os.chown(private, uid, uid)
        settings_file = settings / "settings.json"
        private_json(settings_file, CLI_SETTINGS)
        os.chown(settings_file, uid, uid)
        if installation_id:
            _write_agy_installation_ids(
                home, uid, installation_id, anchor_dir=profile_dir
            )
        token_file = settings / TOKEN_NAME
        private_json(token_file, token_doc)
        os.chown(token_file, uid, uid)
        cache_dir = settings / "cache"
        cache_dir.mkdir(mode=0o700, exist_ok=True)
        os.chmod(cache_dir, 0o700)
        os.chown(cache_dir, uid, uid)
        onboarding_file = cache_dir / "onboarding.json"
        private_json(onboarding_file, {"onboardingComplete": True})
        os.chmod(onboarding_file, 0o600)
        os.chown(onboarding_file, uid, uid)
        if isinstance(project_id, str) and 1 <= len(project_id.strip()) <= 128:
            proj_file = cache_dir / "default_project_id.txt"
            proj_file.write_text(project_id.strip() + "\n", encoding="utf-8")
            os.chmod(proj_file, 0o600)
            os.chown(proj_file, uid, uid)
        return profile_id

    def _refresh_target_locked(self, env, refresh_target):
        if refresh_target is None:
            return env
        live, binding = refresh_target
        if (
            self.environments.get(env["id"]) is not live
            or self.business_inference_binding(live) != binding
            or onboarding_gated(live)
        ):
            raise Failure(409, "gemini_environment_conflict")
        return live

    def _refresh_request(self, body):
        identifier = body.get("id")
        with self.lock:
            self._reject_if_maintenance_draining()
            if not isinstance(identifier, str) or identifier not in self.environments:
                raise Failure(404)
            env = self.environments[identifier]
            if onboarding_gated(env):
                raise Failure(409, "gemini_environment_conflict")
            if body.get("proxy_id") != env["proxy_id"]:
                raise Failure(409)
            proxy_url = body.get("proxy_url")
            proxy_config(proxy_url)
            verify_proxy_sha256(body, proxy_url)
            egress_opts = normalize_egress_options(body.get("egress_options"))
            self.ensure_payload(legacy_install=False)
            if env["auth_state"] not in ("authorized", "reauth_required") or (
                env.get("auth_method") != "api_key"
                and not (env.get("profile") or env.get("oauth_imported"))
            ):
                raise Failure(409)
            if (
                identifier in self._account_refreshing
                or identifier in self._token_refreshing
                or identifier in self.terminals
            ):
                raise Failure(409, "gemini_operation_busy")
            self._remember_runtime_proxy(env, proxy_url, egress_opts)
            # Only periodic, profile-backed reads need to leave the serialized
            # control path. Keep imports and explicit recovery on their old path.
            periodic = bool(body.get("periodic"))
            force_models = bool(body.get("force_pull_models"))
            if (
                not periodic
                or force_models
                or env.get("auth_method") == "api_key"
                or env.get("oauth_imported")
                or env["auth_state"] != "authorized"
            ):
                return self.refresh_account(
                    env,
                    proxy_url,
                    periodic=periodic,
                    force_pull_models=force_models,
                    **({"egress_options": egress_opts} if egress_opts else {}),
                )
            snapshot = dict(env)
            binding = self.business_inference_binding(env)
            self._account_refreshing.add(identifier)
        try:
            # The maintenance lease spans the probe, but /list and the accept loop
            # (via cleanup) must be able to acquire the host lock during network I/O.
            return self.refresh_account(
                snapshot,
                proxy_url,
                periodic=True,
                refresh_target=(env, binding),
                **({"egress_options": egress_opts} if egress_opts else {}),
            )
        finally:
            with self.lock:
                self._account_refreshing.discard(identifier)

    def refresh_account(
        self,
        env,
        proxy_url,
        *,
        auto_pull_models=True,
        egress_options=None,
        periodic=False,
        force_pull_models=False,
        refresh_target=None,
        return_view=True,
    ):
        if onboarding_gated(env):
            raise Failure(409, "gemini_environment_conflict")
        directory = self.directory / env["id"]
        opts = normalize_egress_options(egress_options)
        pull_kwargs = {"egress_options": opts} if opts else {}

        if refresh_target is not None:
            pull_kwargs["refresh_target"] = refresh_target
        if not return_view:
            pull_kwargs["return_view"] = False
        tier_changed = False
        agy_refreshed = False
        if env.get("auth_method") == "api_key":
            api_key = json.loads((directory / "credential.json").read_bytes())[
                "api_key"
            ]
            account = read_account(
                self.env_uid(env), proxy_url, "api_key", api_key=api_key
            )
        elif env.get("oauth_imported"):
            credential = json.loads((directory / "oauth-import.json").read_bytes())
            account = self.probe_imported_account(
                env["slot"], proxy_url, credential, platform=env_computer_platform(env)
            )
        else:
            env_platform = env_computer_platform(env)
            platform_kwargs = {"platform": env_platform} if env_platform else {}
            self._heal_env_dir_perms(env)
            has_refresh, is_expired = self._profile_token_state(env)
            with self.lock:
                can_run_agy = (
                    self.egress is not None
                    and self.oauth_runtime_issue() is None
                    and not self.running(env["id"])
                    and env["id"] not in self.terminals
                )
            agy_refreshed = False
            agy_non_auth_error = False
            oauth_clients_configured = bool(
                _resolve_host_oauth_clients(agy_path=self._agy_path())
            )
            if (
                has_refresh
                and is_expired
                and can_run_agy
                and not oauth_clients_configured
            ):
                agy_refreshed = True
                try:
                    self.pull_models(
                        env, proxy_url, allow_reauth_probe=True, **pull_kwargs
                    )
                except Failure as error:
                    if error.code != "gemini_oauth_required":
                        agy_non_auth_error = True
                except (OSError, subprocess.SubprocessError, ValueError, RuntimeError):
                    agy_non_auth_error = True
            account = read_account(
                self.env_uid(env),
                proxy_url,
                "oauth",
                profile=directory / env["profile"],
                timeout=OAUTH_ACCOUNT_READ_TIMEOUT,
                agy_path=self._agy_path(),
                **platform_kwargs,
            )
            if (
                account.get("state") == "reauth_required"
                and account.get("error_kind") != "grant_revoked"
                and has_refresh
                and not agy_refreshed
                and can_run_agy
            ):
                agy_refreshed = True
                try:
                    self.pull_models(
                        env, proxy_url, allow_reauth_probe=True, **pull_kwargs
                    )
                    account = read_account(
                        self.env_uid(env),
                        proxy_url,
                        "oauth",
                        profile=directory / env["profile"],
                        timeout=OAUTH_ACCOUNT_READ_TIMEOUT,
                        agy_path=self._agy_path(),
                        **platform_kwargs,
                    )
                except Failure as error:
                    if error.code != "gemini_oauth_required":
                        agy_non_auth_error = True
                except (OSError, subprocess.SubprocessError, ValueError, RuntimeError):
                    agy_non_auth_error = True
            if account.get("state") == "reauth_required" and agy_non_auth_error:
                account["state"] = "error"
            if (
                account.get("state") == "reauth_required"
                and has_refresh
                and account.get("error_kind") == "grant_revoked"
                and not (periodic and env.get("auth_state") == "reauth_required")
            ):
                if REAUTH_CONFIRM_DELAY_SECS > 0:
                    time.sleep(REAUTH_CONFIRM_DELAY_SECS)
                confirm = read_account(
                    self.env_uid(env),
                    proxy_url,
                    "oauth",
                    profile=directory / env["profile"],
                    timeout=OAUTH_ACCOUNT_READ_TIMEOUT,
                    agy_path=self._agy_path(),
                    **platform_kwargs,
                )
                if confirm.get("state") != "reauth_required":
                    account = confirm
                else:
                    account = {**account, **confirm}
            prev_account_snap = (
                env.get("account") if isinstance(env.get("account"), dict) else {}
            )
            prev_plan_id = prev_account_snap.get("plan_id")
            prev_plan = prev_account_snap.get("plan")
            prev_elig_snap = prev_account_snap.get("eligibility")
            next_plan_id = account.get("plan_id") if isinstance(account, dict) else None
            next_plan = account.get("plan") if isinstance(account, dict) else None
            tier_changed = bool(
                (next_plan_id and next_plan_id != prev_plan_id)
                or (next_plan and next_plan != prev_plan)
            )
            eligibility_recovered = bool(
                prev_elig_snap in BLOCKING_ACCOUNT_ELIGIBILITIES
                and isinstance(account, dict)
                and not account.get("eligibility")
            )
            if (
                account.get("state") in ("ok", "partial")
                and auto_pull_models
                and (
                    not env.get("call_models")
                    or force_pull_models
                    or tier_changed
                    or eligibility_recovered
                )
                and not agy_refreshed
                and can_run_agy
            ):
                try:
                    self.pull_models(
                        env, proxy_url, allow_reauth_probe=True, **pull_kwargs
                    )
                    agy_refreshed = True
                except (
                    Failure,
                    OSError,
                    subprocess.SubprocessError,
                    ValueError,
                    RuntimeError,
                ):
                    pass
        token_refreshed = False
        token_refresh_failed = False
        if isinstance(account, dict):
            token_refreshed = bool(account.pop("token_refreshed", False))
            token_refresh_failed = bool(account.pop("token_refresh_failed", False))
        # The probes above may run without host.lock (the background re-auth
        # check keeps network I/O and agy outside it, #1674). Every shared-state
        # change below needs the lock; RLock keeps locked callers unaffected.
        with self.lock:
            env = self._refresh_target_locked(env, refresh_target)
            if self.environments.get(env["id"]) is not env or onboarding_gated(env):
                return self.view(env)
            prev_eligibility = (env.get("account") or {}).get("eligibility")
            prev_verified_at = (env.get("account") or {}).get("eligibility_verified_at")
            last_entry = self.last_inference.get(env["id"])
            inference_proven = bool(
                (
                    last_entry
                    and last_entry[0] == self.inference_binding(env)
                    and isinstance(last_entry[1], dict)
                    and last_entry[1].get("state") == "completed"
                )
                or prev_verified_at
            )
            if inference_proven and (
                account.get("eligibility") in ("verification_required", "client_unsupported")
                or (
                    account.get("eligibility") is None
                    and "validation_url" in account
                )
            ):
                account.pop("eligibility", None)
                account.pop("validation_url", None)
                account.pop("appeal_url", None)
                account.pop("upstream_reason", None)
                account.pop("error_code", None)
                account.pop("error_message", None)
                account.pop("http_status", None)
                account["eligibility_verified_at"] = prev_verified_at or now()
            streaks = getattr(self, "_periodic_check_error_streaks", None)
            if streaks is None:
                streaks = {}
                self._periodic_check_error_streaks = streaks
            reauth_streaks = getattr(self, "_reauth_confirm_streaks", None)
            if reauth_streaks is None:
                reauth_streaks = {}
                self._reauth_confirm_streaks = reauth_streaks
            if (
                periodic
                and account.get("state") == "reauth_required"
                and account.get("error_kind") == "grant_revoked"
                and env.get("auth_state") == "authorized"
            ):
                reauth_streak = reauth_streaks.get(env["id"], 0) + 1
                reauth_streaks[env["id"]] = reauth_streak
                if reauth_streak < REAUTH_CONFIRM_THRESHOLD:
                    account = {**account, "state": "error"}
            elif account.get("state") != "reauth_required":
                reauth_streaks.pop(env["id"], None)
            is_transient_error = (
                account.get("state") == "error"
                and not account.get("eligibility")
                and account.get("error_code") != "gemini_oauth_client_mismatch"
                and (
                    account.get("http_status") in (0, 502, 503, 504)
                    or account.get("error_code") in TRANSIENT_ACCOUNT_CHECK_ERROR_CODES
                )
            )
            if (
                periodic
                and is_transient_error
                and isinstance(env.get("account"), dict)
                and env["account"].get("state") in ("ok", "partial")
            ):
                streak = streaks.get(env["id"], 0) + 1
                streaks[env["id"]] = streak
                if streak < PERIODIC_CHECK_TRANSIENT_ERROR_THRESHOLD:
                    previous = env["account"]
                    if not previous.get("data_at"):
                        previous["data_at"] = previous.get("checked_at")
                    previous["checked_at"] = account["checked_at"]
                    if token_refresh_failed:
                        self._record_token_refresh_failure_locked(
                            env["id"], http_status=account.get("http_status")
                        )
                    self.touch_environment(env, invalidate_business=False)
                    self.save()
                    view = self.view(env)
                    if token_refresh_failed:
                        view["token_refresh_failed"] = True
                    return view
            elif account.get("state") != "error" or not periodic or not is_transient_error:
                streaks.pop(env["id"], None)
            if account.get("state") in ("error", "reauth_required") and env.get("account"):
                previous = env["account"]
                if previous.get("state") in ("ok", "partial") and not previous.get(
                    "data_at"
                ):
                    previous["data_at"] = previous.get("checked_at")
                previous.update(state=account["state"], checked_at=account["checked_at"])
                for err_key in (
                    "error_code",
                    "error_message",
                    "error_kind",
                    "http_status",
                    "eligibility",
                    "upstream_reason",
                    "validation_url",
                    "appeal_url",
                ):
                    if account.get(err_key) is not None:
                        previous[err_key] = account[err_key]
                    elif err_key in ("error_code", "error_message", "error_kind", "http_status", "upstream_reason"):
                        previous.pop(err_key, None)
            else:
                prev_account = env.get("account") if isinstance(env.get("account"), dict) else {}
                if prev_account.get("models_source") == "agy_models" and env.get("call_models"):
                    if isinstance(account.get("models"), list):
                        if not agy_refreshed and (tier_changed or force_pull_models):
                            existing_models = set(env["call_models"])
                            newly_unlocked = [
                                m
                                for m in account["models"]
                                if isinstance(m, str)
                                and MODEL.fullmatch(m)
                                and m not in existing_models
                            ]
                            if newly_unlocked:
                                env["call_models"] = list(env["call_models"]) + newly_unlocked
                        else:
                            # `agy models` stays authoritative for text models; image-output
                            # models follow this upstream catalog read.
                            env["call_models"] = [
                                m for m in env["call_models"] if not _is_image_output_model(m)
                            ] + _upstream_image_models(account)
                    account["models"] = list(env["call_models"])
                    account["models_source"] = "agy_models"
                    merged_catalog = []
                    seen_cat_ids = set()
                    for src_cat in (
                        (account.get("model_catalog") if not agy_refreshed and (tier_changed or force_pull_models) else None),
                        prev_account.get("model_catalog"),
                    ):
                        if isinstance(src_cat, list):
                            for entry in src_cat:
                                if isinstance(entry, dict) and entry.get("id") and entry["id"] not in seen_cat_ids:
                                    seen_cat_ids.add(entry["id"])
                                    merged_catalog.append(entry)
                    if merged_catalog:
                        account["model_catalog"] = merged_catalog
                if not tier_changed and prev_account.get("usage_source") == "agy_usage":
                    if not account.get("quota_groups"):
                        if isinstance(prev_account.get("quota_groups"), list):
                            account["quota_groups"] = prev_account["quota_groups"]
                        if isinstance(prev_account.get("usage_groups"), list):
                            account["usage_groups"] = prev_account["usage_groups"]
                        account["usage_source"] = "agy_usage"
                        if prev_account.get("usage_probed_at"):
                            account["usage_probed_at"] = prev_account["usage_probed_at"]
                        if prev_account.get("usage_probe_error") is not None:
                            account["usage_probe_error"] = prev_account["usage_probe_error"]
                # The account read can predate a model pull or a concurrent usage probe.
                if env.get("profile") and not env.get("oauth_imported"):
                    expiry = self._profile_expiry_iso(env)
                    if expiry is not None:
                        account["expires_at"] = expiry
                env["account"] = account
            previous_auth_state = env["auth_state"]
            if account.get("state") == "reauth_required":
                self.stop_run(env["id"])
                self.stop_native_session(env["id"])
                self._clear_runtime_proxy(env["id"])
                self.stop_terminal(env["id"])
                env["auth_state"] = "reauth_required"
            elif account.get("state") in ("ok", "partial"):
                env["auth_state"] = "authorized"
                if (
                    auto_pull_models
                    and env.get("auth_method", "oauth") == "oauth"
                    and not env.get("oauth_imported")
                    and not env.get("call_models")
                ):
                    discovered = [
                        m
                        for m in (account.get("models") or ())
                        if isinstance(m, str) and MODEL.fullmatch(m)
                    ]
                    if discovered:
                        env["call_models"] = discovered
            self.touch_environment(
                env, invalidate_business=env["auth_state"] != previous_auth_state
            )
            self._sync_account_meta_into_computer_profile(env)
            self.save()
            new_eligibility = (env.get("account") or {}).get("eligibility")
            existing_session = self.native_sessions.get(env["id"])
            session_poisoned = (
                existing_session is not None
                and session_diagnostic(existing_session) is not None
            )
            if (
                (prev_eligibility != new_eligibility or session_poisoned)
                and not self.running(env["id"])
            ):
                self.stop_native_session(env["id"])
                if (
                    new_eligibility not in BLOCKING_ACCOUNT_ELIGIBILITIES
                    and env.get("auth_state") == "authorized"
                ):
                    self._schedule_warm_locked(env["id"], force=True)
            if token_refreshed:
                self._clear_token_refresh_backoff_locked(env["id"])
            elif token_refresh_failed:
                if account.get("state") == "reauth_required":
                    self._clear_token_refresh_backoff_locked(env["id"])
                else:
                    self._record_token_refresh_failure_locked(
                        env["id"], http_status=account.get("http_status")
                    )
            view = self.view(env) if return_view else {}
            if token_refreshed:
                view["token_refreshed"] = True
            if token_refresh_failed:
                view["token_refresh_failed"] = True
        if token_refreshed:
            self._sync_live_runtime_token(env)
        return view

    def _run_license_prewarm_batch(self, envs, *, max_workers=None):
        if not envs:
            return
        if len(envs) == 1:
            self.license_status(envs[0], use_cache=True, allow_swr=False)
            return
        workers = max_workers or min(8, max(2, os.cpu_count() or 4))
        workers = max(1, min(workers, len(envs)))
        with ThreadPoolExecutor(max_workers=workers, thread_name_prefix="gemini-lic") as pool:
            futures = [
                pool.submit(self.license_status, env, use_cache=True, allow_swr=False)
                for env in envs
            ]
            for fut in futures:
                try:
                    fut.result()
                except Exception:
                    pass

    def _schedule_bg_license_refresh(self, envs):
        if not envs:
            return
        lock, _ = self._license_cache_state()
        with lock:
            bg_queued = getattr(self, "_license_bg_queued", None)
            if bg_queued is None:
                bg_queued = set()
                self._license_bg_queued = bg_queued
            todo = []
            for env in envs:
                env_id = env.get("id")
                if env_id and env_id not in bg_queued:
                    bg_queued.add(env_id)
                    todo.append(env)
        if not todo:
            return

        def _worker():
            try:
                self._run_license_prewarm_batch(todo, max_workers=4)
            finally:
                w_lock, _ = self._license_cache_state()
                with w_lock:
                    q = getattr(self, "_license_bg_queued", None)
                    if q is not None:
                        for item in todo:
                            q.discard(item.get("id"))

        threading.Thread(
            target=_worker,
            name="gemini-license-bg-refresh",
            daemon=True,
        ).start()

    def _prewarm_license_cache_unlocked(self, envs, *, allow_swr=True):
        blocking = []
        bg_stale = []
        for env in envs:
            if env.get("auth_method", "oauth") == "api_key":
                continue
            state = self._needs_license_refresh(env)
            if state == "fresh":
                continue
            if state == "stale" and allow_swr:
                bg_stale.append(env)
            else:
                blocking.append(env)
        if bg_stale:
            self._schedule_bg_license_refresh(bg_stale)
        if blocking:
            self._run_license_prewarm_batch(blocking)

    def _resolve_infer_target(self, body):
        with self.lock:
            self._reject_if_maintenance_draining()
            descriptor = os.open(
                self.directory / "maintenance.lock",
                os.O_RDWR | os.O_CREAT | os.O_NOFOLLOW | os.O_NONBLOCK | os.O_CLOEXEC,
                0o600,
            )
            try:
                fcntl.flock(descriptor, fcntl.LOCK_SH | fcntl.LOCK_NB)
                pending = self.directory / "maintenance.pending"
                if pending.exists() or pending.is_symlink():
                    raise Failure(409, "gemini_operation_busy")
            except BlockingIOError:
                raise Failure(409, "gemini_operation_busy") from None
            finally:
                os.close(descriptor)

            identifier = body.get("id")
            if not isinstance(identifier, str) or identifier not in self.environments:
                raise Failure(404)
            env = self.environments[identifier]
            self._check_admission_locked(env)
            generation = env.get("onboarding")
            if body.get("proxy_id") != env["proxy_id"]:
                raise Failure(409)
            proxy_url = body.get("proxy_url")
            proxy_config(proxy_url)
            verify_proxy_sha256(body, proxy_url)
            self._observe_egress_ip(env, body)
            model = body.get("model")
            if not isinstance(model, str) or not MODEL.fullmatch(model):
                raise Failure(400, "gemini_invalid_request")
            _, key, auth = self.operation_account(env, allow_concurrent_infer=True)
            if model not in env.get("call_models", []):
                raise Failure(409, "gemini_model_unavailable")
            if key:
                return {"direct": False, "reason": "api_key"}
            ctx = {
                "identifier": identifier,
                "env": dict(env),
                "proxy_url": proxy_url,
                "egress_options": normalize_egress_options(body.get("egress_options")),
                "auth": auth,
                "model": model,
            }
            use_shard = self._use_sharded_daemon()

        worker = None
        is_shard = False
        shard_id = None
        if use_shard:
            shard, shard_id = self._acquire_shard_for_account(ctx)
            if shard is not None:
                worker = shard
                is_shard = True
        if worker is None:
            worker = self._acquire_native_session(ctx)
            is_shard = False

        if not worker.is_alive() or worker.is_severely_unhealthy():
            return {"direct": False, "reason": "warming"}
        health = getattr(worker, "_last_health", None)
        has_health_fn = callable(getattr(worker, "health", None))
        if not getattr(worker, "_ever_ready", False) or (
            not isinstance(health, dict) and has_health_fn
        ):
            health = worker.health(timeout=0.35) if has_health_fn else {}
            if not getattr(worker, "_ever_ready", False):
                if not (
                    isinstance(health, dict)
                    and health.get("ready") is True
                    and health.get("needs_recovery") is not True
                ):
                    return {"direct": False, "reason": "warming"}
                worker._ever_ready = True
                if is_shard and shard_id:
                    with self.lock:
                        self._clear_shard_fault(shard_id)
        if not self._expose_direct_socket(worker):
            return {"direct": False, "reason": "socket_unavailable"}
        use_account_route = is_shard or getattr(worker, "pool_mode", False)
        raw_caps = health.get("capabilities") if isinstance(health, dict) else None
        capabilities = (
            [c for c in raw_caps if isinstance(c, str) and c]
            if isinstance(raw_caps, list)
            else []
        )
        raw_proto_caps = (
            health.get("protocol_capabilities") if isinstance(health, dict) else None
        )
        protocol_capabilities = (
            dict(raw_proto_caps) if isinstance(raw_proto_caps, dict) else {}
        )
        if isinstance(health, dict):
            for key in _ACP_STATUS_PASSTHROUGH_KEYS:
                if key not in protocol_capabilities and health.get(key) is not None:
                    protocol_capabilities[key] = health[key]
        if "agy_version" not in protocol_capabilities:
            detected_agy = self.installed_agy_version()
            if detected_agy:
                protocol_capabilities["agy_version"] = detected_agy
        min_ver = protocol_capabilities.get("min_agy_version")
        if not isinstance(min_ver, str) or not parse_semver_tuple(min_ver):
            min_ver = MIN_AGY_VERSION
            protocol_capabilities["min_agy_version"] = min_ver
        if "agy_version_compatible" not in protocol_capabilities and protocol_capabilities.get("agy_version"):
            compat = agy_version_meets_min(protocol_capabilities["agy_version"], min_ver)
            if compat is not None:
                protocol_capabilities["agy_version_compatible"] = compat
        if protocol_capabilities.get("agy_version_compatible") is False:
            warn_key = (protocol_capabilities.get("agy_version"), min_ver)
            if getattr(self, "_agy_min_ver_warned_key", None) != warn_key:
                self._agy_min_ver_warned_key = warn_key
                print(
                    f"WARNING: Gemini agy CLI {warn_key[0]} is below minimum supported version {warn_key[1]}; "
                    f"请在宿主机运行 prepare-gemini，将自动换为已验证版本（默认 {AGY_DEFAULT_VERSION}）",
                    file=sys.stderr,
                )
        with self.lock:
            self._check_admission_locked(self.environments.get(identifier))
            if env.get("onboarding") is not generation:
                raise Failure(409, "gemini_environment_conflict")
        return {
            "direct": True,
            "kind": "shard" if is_shard else "session",
            "socket_path": worker.socket_path,
            "token": worker.native_token,
            "message_path": (
                f"/internal/v1/accounts/{identifier}/messages"
                if use_account_route
                else "/internal/v1/messages"
            ),
            "cancel_path": (
                f"/internal/v1/accounts/{identifier}/cancel"
                if use_account_route
                else "/internal/v1/cancel"
            ),
            "account_id": identifier if use_account_route else None,
            "epoch": getattr(worker, "attempt", ""),
            "capabilities": capabilities,
            "protocol_capabilities": protocol_capabilities,
            "ttl_ms": 30000,
        }

    def resolve_validation_url_request(self, body):
        self._reject_if_maintenance_draining()
        identifier = body.get("id") if isinstance(body, dict) else None
        if not isinstance(identifier, str) or not ID.fullmatch(identifier):
            raise Failure(400)
        with self.lock:
            env = self.environments.get(identifier)
            if env is None:
                raise Failure(404)
            proxy_url = body.get("proxy_url") if isinstance(body, dict) else None
            if proxy_url is not None:
                if body.get("proxy_id") != env["proxy_id"]:
                    raise Failure(409)
                proxy_config(proxy_url)
                verify_proxy_sha256(body, proxy_url)
                egress_opts = normalize_egress_options(body.get("egress_options"))
                self._remember_runtime_proxy(env, proxy_url, egress_opts)
            snapshot = dict(env)
            binding = self.business_evidence_identity(env)
            model = body.get("model") if isinstance(body, dict) and isinstance(body.get("model"), str) else None
        action_fields = self._resolve_verification_action_urls(
            snapshot,
            proxy_url=proxy_url,
            model=model,
            timeout=15,
        )
        with self.lock:
            current = self.environments.get(identifier)
            if current is None:
                raise Failure(404)
            if action_fields and self.business_evidence_identity(current) == binding:
                changed = False
                acc = current.get("account")
                if not isinstance(acc, dict):
                    acc = {}
                    current["account"] = acc
                for field_key in ("validation_url", "appeal_url"):
                    val = action_fields.get(field_key)
                    if val and acc.get(field_key) != val:
                        acc[field_key] = val
                        changed = True
                ob = current.get("onboarding")
                steps = ob.get("steps") if isinstance(ob, dict) else None
                if isinstance(steps, dict):
                    for step in steps.values():
                        if not isinstance(step, dict) or step.get("status") != "failed":
                            continue
                        if step.get("error_code") not in (
                            "gemini_account_verification_required",
                            "gemini_account_suspended",
                            "gemini_account_ineligible",
                        ):
                            continue
                        for field_key in ("validation_url", "appeal_url"):
                            val = action_fields.get(field_key)
                            if val and not step.get(field_key):
                                step[field_key] = val
                                changed = True
                if changed:
                    self.touch_environment(current, invalidate_business=False)
                    self.save()
            return {
                "validation_url": action_fields.get("validation_url"),
                "appeal_url": action_fields.get("appeal_url"),
                "onboarding": self.onboarding_view(current),
                "environment": self.view(current),
            }

    def token_refresh_request(self, body, *, locked=False):
        self._reject_if_maintenance_draining()
        identifier = body.get("id") if isinstance(body, dict) else None
        if not isinstance(identifier, str) or not ID.fullmatch(identifier):
            raise Failure(400)
        raw_skew = body.get("skew_seconds", TOKEN_REFRESH_SKEW_SECONDS)
        try:
            skew_seconds = max(0, min(int(raw_skew), 3600))
        except (TypeError, ValueError):
            skew_seconds = TOKEN_REFRESH_SKEW_SECONDS
        force = bool(body.get("force"))
        periodic = bool(body.get("periodic"))

        def _prepare():
            env = self.environments.get(identifier)
            if env is None:
                raise Failure(404)
            if onboarding_gated(env):
                raise Failure(409, "gemini_environment_conflict")
            if body.get("proxy_id") != env["proxy_id"]:
                raise Failure(409)
            proxy_url = body.get("proxy_url")
            proxy_config(proxy_url)
            verify_proxy_sha256(body, proxy_url)
            egress_opts = normalize_egress_options(body.get("egress_options"))
            if (
                env.get("auth_method", "oauth") != "oauth"
                or env.get("oauth_imported")
                or not env.get("profile")
                or env.get("auth_state") not in ("authorized", "reauth_required")
            ):
                raise Failure(409)
            self._remember_runtime_proxy(env, proxy_url, egress_opts)
            self._heal_env_dir_perms(env)
            refreshing = getattr(self, "_token_refreshing", None)
            if refreshing is None:
                refreshing = set()
                self._token_refreshing = refreshing
            if identifier in refreshing or identifier in getattr(self, "_account_refreshing", ()):
                return (
                    {
                        "ok": True,
                        "id": identifier,
                        "state": "ok",
                        "refreshed": False,
                        "skipped": True,
                        "reason": "in_flight",
                        "environment": self.view(env),
                    },
                    None,
                )
            if not force and env.get("auth_state") == "authorized":
                health = self._profile_credential_health(
                    env, skew_seconds=skew_seconds
                )
                if health and health.get("present"):
                    if not health.get("has_refresh"):
                        return (
                            {
                                "ok": True,
                                "id": identifier,
                                "state": "ok",
                                "refreshed": False,
                                "skipped": True,
                                "reason": "no_refresh_token",
                                **(
                                    {"expires_at": health["expires_at"]}
                                    if health.get("expires_at") is not None
                                    else {}
                                ),
                                "environment": self.view(env),
                            },
                            None,
                        )
                    if not health.get("needs_refresh"):
                        return (
                            {
                                "ok": True,
                                "id": identifier,
                                "state": "ok",
                                "refreshed": False,
                                "skipped": True,
                                "reason": "token_fresh",
                                **(
                                    {"expires_at": health["expires_at"]}
                                    if health.get("expires_at") is not None
                                    else {}
                                ),
                                "environment": self.view(env),
                            },
                            None,
                        )
                backoff = getattr(self, "_token_refresh_backoff", None)
                entry = backoff.get(identifier) if isinstance(backoff, dict) else None
                if entry and time.monotonic() < entry[1]:
                    return (
                        {
                            "ok": True,
                            "id": identifier,
                            "state": "ok",
                            "refreshed": False,
                            "skipped": True,
                            "reason": "backoff",
                            "environment": self.view(env),
                        },
                        None,
                    )
            refreshing.add(identifier)
            return (
                None,
                (
                    env,
                    self.env_uid(env),
                    self.directory / env["id"] / env["profile"],
                    proxy_url,
                ),
            )

        if locked:
            early, target = _prepare()
        else:
            with self.lock:
                early, target = _prepare()
        if early is not None:
            return early
        env, uid, profile_path, proxy_url = target

        try:
            res = read_account(
                uid,
                proxy_url,
                "oauth-token-refresh",
                profile=profile_path,
                timeout=20,
                agy_path=self._agy_path(),
                skew_seconds=skew_seconds,
                force=force,
            )
            if (
                res.get("state") == "reauth_required"
                and res.get("error_kind") == "grant_revoked"
            ):
                if REAUTH_CONFIRM_DELAY_SECS > 0:
                    time.sleep(REAUTH_CONFIRM_DELAY_SECS)
                confirm = read_account(
                    uid,
                    proxy_url,
                    "oauth-token-refresh",
                    profile=profile_path,
                    timeout=20,
                    agy_path=self._agy_path(),
                    skew_seconds=skew_seconds,
                    force=True,
                )
                if confirm.get("state") != "reauth_required":
                    res = confirm
                else:
                    res = {**res, **confirm}

            def _commit():
                current = self.environments.get(identifier)
                if current is not env:
                    raise Failure(404)
                if onboarding_gated(current):
                    raise Failure(409, "gemini_environment_conflict")
                reauth_streaks = getattr(self, "_reauth_confirm_streaks", None)
                if reauth_streaks is None:
                    reauth_streaks = {}
                    self._reauth_confirm_streaks = reauth_streaks
                state = res.get("state")
                if state == "ok":
                    reauth_streaks.pop(identifier, None)
                    getattr(self, "_periodic_check_error_streaks", {}).pop(identifier, None)
                    self._clear_token_refresh_backoff_locked(identifier)
                    changed = False
                    sync_target = None
                    if res.get("refreshed"):
                        if isinstance(current.get("account"), dict) and res.get("expires_at") is not None:
                            current["account"]["expires_at"] = res["expires_at"]
                        if current.get("auth_state") == "reauth_required":
                            current["auth_state"] = "authorized"
                        changed = True
                        sync_target = current
                    if changed:
                        self.touch_environment(current, invalidate_business=False)
                        self.save()
                    return (
                        {
                            "ok": True,
                            "id": identifier,
                            "state": "ok",
                            "refreshed": bool(res.get("refreshed")),
                            "skipped": bool(res.get("skipped")),
                            **({"reason": res["reason"]} if res.get("reason") else {}),
                            **({"expires_at": res["expires_at"]} if res.get("expires_at") is not None else {}),
                            "environment": self.view(current),
                        },
                        sync_target,
                    )
                if state == "reauth_required":
                    if (
                        periodic
                        and res.get("error_kind") == "grant_revoked"
                        and current.get("auth_state") == "authorized"
                    ):
                        streak = reauth_streaks.get(identifier, 0) + 1
                        reauth_streaks[identifier] = streak
                        if streak < REAUTH_CONFIRM_THRESHOLD:
                            self._record_token_refresh_failure_locked(
                                identifier, http_status=res.get("http_status")
                            )
                            return (
                                {
                                    "ok": False,
                                    "id": identifier,
                                    "state": "error",
                                    "refreshed": False,
                                    "debounced": True,
                                    "error_code": res.get("error_code") or "gemini_oauth_required",
                                    "error_message": res.get("error_message"),
                                    "http_status": res.get("http_status") or 401,
                                    "environment": self.view(current),
                                },
                                None,
                            )
                    self._clear_token_refresh_backoff_locked(identifier)
                    self.stop_run(identifier)
                    self.stop_native_session(identifier)
                    self._clear_runtime_proxy(identifier)
                    self.stop_terminal(identifier)
                    current["auth_state"] = "reauth_required"
                    acc = dict(current.get("account") or {})
                    if acc.get("state") in ("ok", "partial") and not acc.get("data_at"):
                        acc["data_at"] = acc.get("checked_at")
                    acc["state"] = "reauth_required"
                    acc["checked_at"] = res.get("checked_at") or now()
                    for err_key in ("error_code", "error_message", "error_kind", "http_status"):
                        if res.get(err_key) is not None:
                            acc[err_key] = res[err_key]
                    current["account"] = acc
                    self.touch_environment(current, invalidate_business=True)
                    self.save()
                    return (
                        {
                            "ok": False,
                            "id": identifier,
                            "state": "reauth_required",
                            "refreshed": False,
                            "error_code": res.get("error_code") or "gemini_oauth_required",
                            "error_message": res.get("error_message"),
                            "http_status": res.get("http_status") or 401,
                            "environment": self.view(current),
                        },
                        None,
                    )
                self._record_token_refresh_failure_locked(
                    identifier, http_status=res.get("http_status")
                )
                return (
                    {
                        "ok": False,
                        "id": identifier,
                        "state": "error",
                        "refreshed": False,
                        "error_code": res.get("error_code") or "gemini_proxy_error",
                        "error_message": res.get("error_message"),
                        "http_status": res.get("http_status") or 502,
                        "environment": self.view(current),
                    },
                    None,
                )

            if locked:
                payload, sync_target = _commit()
            else:
                with self.lock:
                    payload, sync_target = _commit()
            if sync_target is not None:
                self._sync_live_runtime_token(sync_target)
            return payload
        finally:
            def _finish_refresh():
                refreshing = getattr(self, "_token_refreshing", None)
                if isinstance(refreshing, set):
                    refreshing.discard(identifier)

            if locked:
                _finish_refresh()
            else:
                with self.lock:
                    _finish_refresh()

    def _read_small_text_in_dir_fd(self, dir_fd, name, *, max_bytes=_MAX_SYSFILE_BYTES):
        try:
            fd = os.open(name, _FILE_READ_FLAGS, dir_fd=dir_fd)
            with os.fdopen(fd, "rb") as stream:
                info = os.fstat(stream.fileno())
                if not stat.S_ISREG(info.st_mode) or not 0 <= info.st_size <= max_bytes:
                    return None
                raw = stream.read(max_bytes + 1)
            if len(raw) > max_bytes:
                return None
            return raw.decode("utf-8")
        except (OSError, UnicodeDecodeError):
            return None

    def _read_computer_system_files(self, directory):
        env_fd = None
        comp_fd = None
        sys_fd = None
        etc_fd = None
        try:
            env_fd = _open_dir_fd_nofollow(directory)
            comp_fd = os.open("computer", _DIR_OPEN_FLAGS, dir_fd=env_fd)
            sys_fd = os.open("system", _DIR_OPEN_FLAGS, dir_fd=comp_fd)
            out = {}
            total_bytes = 2  # outer "{}"
            max_total_bytes = 384 * 1024

            def _take(key, text_val, extra_overhead=0):
                nonlocal total_bytes
                # Responses are serialized with default json.dumps() (ensure_ascii=True,
                # separators=(", ", ": ")), so count exact JSON-encoded key/value bytes
                # including escape expansion (\n, \", \\, \uXXXX) and delimiter overhead.
                size = (
                    2
                    + len(json.dumps(key).encode("utf-8"))
                    + 2
                    + len(json.dumps(text_val).encode("utf-8"))
                    + extra_overhead
                )
                if total_bytes + size > max_total_bytes:
                    return False
                total_bytes += size
                return True

            try:
                etc_fd = os.open("etc", _DIR_OPEN_FLAGS, dir_fd=sys_fd)
                hostname = self._read_small_text_in_dir_fd(etc_fd, "hostname")
                if hostname is not None:
                    val = hostname.strip()
                    if val and _take("hostname", val):
                        out["hostname"] = val
                machine_id = self._read_small_text_in_dir_fd(etc_fd, "machine-id")
                if machine_id is not None:
                    val = machine_id.strip().lower()
                    if val and _take("machine_id", val):
                        out["machine_id"] = val
                tz = self._read_small_text_in_dir_fd(etc_fd, "timezone")
                if tz is not None:
                    val = tz.strip()
                    if val and _take("timezone", val):
                        out["timezone"] = val
                locale_conf = self._read_small_text_in_dir_fd(etc_fd, "locale.conf")
                if locale_conf is not None:
                    for line in locale_conf.splitlines():
                        if line.startswith("LANG="):
                            val = line[5:].strip()
                            if val:
                                if _take("locale", val):
                                    out["locale"] = val
                                break
                os_release = self._read_small_text_in_dir_fd(etc_fd, "os-release")
                if os_release and _take("os_release", os_release):
                    out["os_release"] = os_release
                kin_computer = self._read_small_text_in_dir_fd(etc_fd, "kin-computer")
                if kin_computer and _take("kin_computer", kin_computer):
                    out["kin_computer"] = kin_computer
            except OSError:
                pass
            for map_key, rel_parts in (("dmi", ("dmi", "id")), ("hardware", ("hardware",))):
                parent_fd = sys_fd
                opened_fds = []
                try:
                    for part in rel_parts:
                        child_fd = os.open(part, _DIR_OPEN_FLAGS, dir_fd=parent_fd)
                        opened_fds.append(child_fd)
                        parent_fd = child_fd
                    entries = {}
                    # Account for `, "<map_key>": {}` once when the first entry is accepted.
                    map_overhead = 2 + len(json.dumps(map_key).encode("utf-8")) + 4
                    for fname in sorted(os.listdir(parent_fd)):
                        if len(entries) >= _MAX_SYSFILE_ENTRIES:
                            break
                        if not _SAFE_SYSFILE_KEY_RE.fullmatch(fname) or fname in (".", ".."):
                            continue
                        text = self._read_small_text_in_dir_fd(parent_fd, fname)
                        if text is not None:
                            cleaned = text.strip()
                            overhead = map_overhead if not entries else 0
                            if _take(fname, cleaned, extra_overhead=overhead):
                                entries[fname] = cleaned
                    if entries:
                        out[map_key] = entries
                except OSError:
                    pass
                finally:
                    for ofd in reversed(opened_fds):
                        try:
                            os.close(ofd)
                        except OSError:
                            pass
            return out or None
        except OSError:
            return None
        finally:
            for fd in (etc_fd, sys_fd, comp_fd, env_fd):
                if fd is not None:
                    try:
                        os.close(fd)
                    except OSError:
                        pass

    def export_credential_json(
        self,
        env,
        *,
        include_api_key=False,
        include_system_files=False,
        allow_missing_credential=False,
    ):
        identifier = env["id"]
        directory = self.directory / identifier
        sys_files = self._read_computer_system_files(directory) if include_system_files else None
        extra_sys = {"system_files": sys_files} if include_system_files and sys_files else {}

        if env.get("auth_method", "oauth") == "api_key":
            if not include_api_key:
                raise Failure(409, "gemini_credential_json_oauth_only")
            target = directory / "credential.json"
            try:
                fd = os.open(target, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK)
                with os.fdopen(fd, "rb") as stream:
                    info = os.fstat(stream.fileno())
                    if not stat.S_ISREG(info.st_mode) or not 0 < info.st_size <= 4096:
                        raise Failure(404, "gemini_credential_not_found")
                    raw = stream.read(4097)
                raw_doc = json.loads(raw) if len(raw) <= 4096 else None
            except Failure:
                if allow_missing_credential:
                    return {
                        "id": identifier,
                        "auth_method": "api_key",
                        "format": "api_key",
                        "api_key": None,
                        "credential": None,
                        **extra_sys,
                    }
                raise
            except (OSError, ValueError):
                if allow_missing_credential:
                    return {
                        "id": identifier,
                        "auth_method": "api_key",
                        "format": "api_key",
                        "api_key": None,
                        "credential": None,
                        **extra_sys,
                    }
                raise Failure(404, "gemini_credential_not_found") from None
            api_key_val = raw_doc.get("api_key") if isinstance(raw_doc, dict) else None
            if not isinstance(api_key_val, str) or not api_key_val.strip():
                if allow_missing_credential:
                    return {
                        "id": identifier,
                        "auth_method": "api_key",
                        "format": "api_key",
                        "api_key": None,
                        "credential": None,
                        **extra_sys,
                    }
                raise Failure(404, "gemini_credential_not_found")
            return {
                "id": identifier,
                "auth_method": "api_key",
                "format": "api_key",
                "api_key": api_key_val.strip(),
                "credential": {"api_key": api_key_val.strip()},
                **extra_sys,
            }

        def _missing_oauth():
            if allow_missing_credential:
                return {
                    "id": identifier,
                    "auth_method": "oauth",
                    "format": None,
                    "has_refresh_token": False,
                    "credential": None,
                    **extra_sys,
                }
            raise Failure(404, "gemini_credential_not_found")

        if env.get("oauth_imported"):
            target = directory / "oauth-import.json"
            try:
                fd = os.open(target, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK)
                with os.fdopen(fd, "rb") as stream:
                    info = os.fstat(stream.fileno())
                    if not stat.S_ISREG(info.st_mode) or not 0 < info.st_size <= 16384:
                        return _missing_oauth()
                    raw = stream.read(16385)
                raw_doc = json.loads(raw) if len(raw) <= 16384 else None
            except Failure:
                raise
            except (OSError, ValueError):
                return _missing_oauth()
            if not isinstance(raw_doc, dict):
                return _missing_oauth()
            doc = dict(raw_doc)
            acc = env.get("account") if isinstance(env.get("account"), dict) else {}
            if not doc.get("email") and isinstance(acc.get("email"), str) and acc["email"]:
                doc["email"] = acc["email"]
            if not doc.get("project_id") and isinstance(acc.get("project_id"), str) and acc["project_id"]:
                doc["project_id"] = acc["project_id"]
            rt = doc.get("refresh_token")
            has_rt = isinstance(rt, str) and bool(OAUTH_REFRESH_TOKEN.fullmatch(rt))
            return {
                "id": identifier,
                "auth_method": "oauth",
                "format": "oauth_import",
                "has_refresh_token": has_rt,
                "credential": doc,
                **extra_sys,
            }
        profile_name = env.get("profile")
        if not isinstance(profile_name, str) or not profile_name:
            return _missing_oauth()
        self._heal_env_dir_perms(env)
        loaded = profile_secrets(directory / profile_name, self.env_uid(env), include_raw=True)
        if not loaded:
            return _missing_oauth()
        try:
            raw_doc = json.loads(loaded[1])
        except (ValueError, UnicodeDecodeError):
            return _missing_oauth()
        if not isinstance(raw_doc, dict):
            return _missing_oauth()
        doc = dict(raw_doc)
        acc = env.get("account") if isinstance(env.get("account"), dict) else {}
        if not doc.get("email") and isinstance(acc.get("email"), str) and acc["email"]:
            doc["email"] = acc["email"]
        if not doc.get("project_id") and isinstance(acc.get("project_id"), str) and acc["project_id"]:
            doc["project_id"] = acc["project_id"]
        token_obj = doc.get("token") if isinstance(doc.get("token"), dict) else doc
        rt = token_obj.get("refresh_token") or token_obj.get("refreshToken")
        has_rt = isinstance(rt, str) and bool(OAUTH_REFRESH_TOKEN.fullmatch(rt))
        return {
            "id": identifier,
            "auth_method": "oauth",
            "format": "antigravity_oauth_token",
            "has_refresh_token": has_rt,
            "credential": doc,
            **extra_sys,
        }

    def authorize_with_refresh_token(self, env, proxy_url, body, *, egress_options=None):
        if env.get("auth_method", "oauth") != "oauth":
            raise Failure(409)
        identifier = env["id"]
        if identifier in self.terminals or self.running(identifier):
            raise Failure(409, "gemini_terminal_conflict")
        imported = body.get("oauth_account")
        if not isinstance(imported, dict):
            raise Failure(400, "gemini_oauth_import_invalid")
        refresh = imported.get("refresh_token")
        if not isinstance(refresh, str) or not OAUTH_REFRESH_TOKEN.fullmatch(refresh):
            raise Failure(400, "gemini_oauth_import_invalid")
        auth_method_hint = imported.get("auth_method")
        wif_provider = imported.get("wif_provider")
        oauth_client_key = imported.get("oauth_client_key")
        oauth_client_id = imported.get("oauth_client_id")
        is_gcp_tos = imported.get("is_gcp_tos")
        tos_accepted = imported.get("tos_accepted")
        unified = imported.get("unified")
        imported_project_id = imported.get("project_id")
        imported_email = imported.get("email")
        imported_principal_email = imported.get("principal_email")
        firebase_id_token = imported.get("firebase_id_token")
        if auth_method_hint is not None and (
            not isinstance(auth_method_hint, str)
            or auth_method_hint.strip().lower() not in OAUTH_AUTH_METHODS
        ):
            raise Failure(400, "gemini_oauth_import_invalid")
        if wif_provider is not None and (
            not isinstance(wif_provider, str) or not WIF_PROVIDER.fullmatch(wif_provider)
        ):
            raise Failure(400, "gemini_oauth_import_invalid")
        if oauth_client_key is not None and (
            not isinstance(oauth_client_key, str)
            or not OAUTH_CLIENT_KEY.fullmatch(oauth_client_key.strip())
        ):
            raise Failure(400, "gemini_oauth_import_invalid")
        if oauth_client_id is not None and (
            not isinstance(oauth_client_id, str)
            or not OAUTH_CLIENT_ID.fullmatch(oauth_client_id.strip())
        ):
            raise Failure(400, "gemini_oauth_import_invalid")
        if is_gcp_tos is not None and type(is_gcp_tos) is not bool:
            raise Failure(400, "gemini_oauth_import_invalid")
        if tos_accepted is not None and type(tos_accepted) is not bool:
            raise Failure(400, "gemini_oauth_import_invalid")
        if unified is not None and type(unified) is not bool:
            raise Failure(400, "gemini_oauth_import_invalid")
        if imported_project_id is not None and (
            not isinstance(imported_project_id, str)
            or not OAUTH_PROJECT_ID.fullmatch(imported_project_id.strip())
        ):
            raise Failure(400, "gemini_oauth_import_invalid")
        if imported_email is not None and (
            not isinstance(imported_email, str)
            or not 1 <= len(imported_email.strip()) <= 254
            or any(ch in imported_email for ch in "\r\n\x00")
        ):
            raise Failure(400, "gemini_oauth_import_invalid")
        if imported_principal_email is not None and (
            not isinstance(imported_principal_email, str)
            or not 1 <= len(imported_principal_email.strip()) <= 254
            or any(ch in imported_principal_email for ch in "\r\n\x00")
        ):
            raise Failure(400, "gemini_oauth_import_invalid")
        if firebase_id_token is not None and (
            not isinstance(firebase_id_token, str)
            or not FIREBASE_ID_TOKEN.fullmatch(firebase_id_token.strip())
        ):
            raise Failure(400, "gemini_oauth_import_invalid")
        refresh_credential = {
            "refresh_token": refresh,
            **({"auth_method": auth_method_hint.strip().lower()} if auth_method_hint else {}),
            **({"wif_provider": wif_provider} if wif_provider else {}),
            **({"oauth_client_key": oauth_client_key.strip()} if oauth_client_key else {}),
            **({"oauth_client_id": oauth_client_id.strip()} if oauth_client_id else {}),
            **({"is_gcp_tos": is_gcp_tos} if is_gcp_tos is not None else {}),
            **({"tos_accepted": tos_accepted} if tos_accepted is not None else {}),
            **({"unified": unified} if unified is not None else {}),
            **({"project_id": imported_project_id.strip()} if imported_project_id else {}),
            **(
                {"principal_email": (imported_principal_email or imported_email).strip()}
                if (imported_principal_email or imported_email)
                else {}
            ),
            **({"firebase_id_token": firebase_id_token.strip()} if firebase_id_token else {}),
        }
        self.ensure_payload(legacy_install=False)
        target_proxy_id = body.get("proxy_id")
        proxy_changed = (
            isinstance(target_proxy_id, str)
            and bool(target_proxy_id)
            and target_proxy_id != env["proxy_id"]
        )
        if proxy_changed and (
            not ID.fullmatch(target_proxy_id)
            or body.get("previous_proxy_id") != env["proxy_id"]
            or identifier in self.terminals
        ):
            raise Failure(409, "gemini_operation_busy")
        target_platform = env_computer_platform(body.get("computer_profile")) or env_computer_platform(env)
        refresh_result = self.probe_refresh_imported_account(
            env["slot"],
            proxy_url,
            refresh_credential,
            platform=target_platform,
        )
        account = refresh_result.get("account") or {"state": "error", "checked_at": now()}
        err_msg = refresh_result.get("error_message") or account.get("error_message")
        if (
            refresh_result.get("error") == "oauth_client_not_configured"
            or account.get("error_code") == "oauth_client_not_configured"
        ):
            raise Failure(503, "gemini_oauth_client_not_configured", message=err_msg)
        if account.get("state") == "reauth_required":
            raise Failure(400, "gemini_oauth_import_rejected", message=err_msg)
        if (
            account.get("http_status") == 429
            or refresh_result.get("http_status") == 429
            or refresh_result.get("error_kind") == "rate_limited"
            or account.get("error_kind") == "rate_limited"
            or account.get("error_code") == "gemini_quota_exhausted"
        ):
            raise Failure(429, "gemini_quota_exhausted", message=err_msg)
        if account.get("state") not in ("ok", "partial") or not isinstance(
            refresh_result.get("token_doc"), dict
        ):
            raise Failure(502, "gemini_account_read_failed", message=err_msg)

        token_doc = refresh_result["token_doc"]
        directory = self.directory / identifier
        old_profile = env.get("profile")
        self.stop_run(identifier)
        self.stop_native_session(identifier)
        self._remove_account_from_shard(identifier)
        self.stop_terminal(identifier)
        if proxy_changed:
            self._clear_runtime_proxy(identifier)
            env["proxy_id"] = target_proxy_id
            env["business_evidence_egress_sha256"] = egress_fingerprint(
                proxy_url, egress_options
            ).hex()
        if isinstance(body.get("computer_profile"), dict) or isinstance(
            body.get("system_files"), dict
        ):
            self._apply_env_computer_payload(env, body, preserve_device=True)
        self._observe_egress_ip(env, body)
        new_profile_id = self._write_imported_profile(
            directory,
            self.env_uid(env),
            token_doc,
            project_id=account.get("project_id") or refresh_credential.get("project_id"),
            installation_id=env_installation_id(env),
        )
        env["profile"] = new_profile_id
        env.pop("oauth_imported", None)
        env["auth_state"] = "authorized"
        env["account"] = account
        discovered = [
            m
            for m in (account.get("models") or ())
            if isinstance(m, str) and MODEL.fullmatch(m)
        ]
        if discovered:
            env["call_models"] = discovered
        elif proxy_changed:
            env.pop("call_models", None)
        getattr(self, "_periodic_check_error_streaks", {}).pop(identifier, None)
        getattr(self, "_reauth_confirm_streaks", {}).pop(identifier, None)
        self._clear_token_refresh_backoff_locked(identifier)
        self._sync_account_meta_into_computer_profile(env)
        self.touch_environment(env, invalidate_business=True)
        self.save()
        if isinstance(old_profile, str) and old_profile and old_profile != new_profile_id:
            try:
                shutil.rmtree(directory / old_profile)
            except FileNotFoundError:
                pass
        try:
            (directory / "oauth-import.json").unlink()
        except FileNotFoundError:
            pass
        self._remember_runtime_proxy(env, proxy_url, egress_options)
        self._schedule_provision_locked(identifier, proxy_url, egress_options)
        if account.get("eligibility") not in BLOCKING_ACCOUNT_ELIGIBILITIES:
            self._schedule_warm_locked(identifier, force=True)
        return self.view(env)

    def enable_environment(self, env):
        identifier = env["id"]
        if env.get("auth_state") != "disabled":
            return {
                "enabled": True,
                "already_enabled": True,
                "environment": self.view(env),
            }
        self._clear_token_refresh_backoff_locked(identifier)
        method = env.get("auth_method", "oauth")
        directory = self.directory / identifier
        if method == "api_key":
            target_state = (
                "authorized" if (directory / "credential.json").is_file() else "unverified"
            )
        elif env.get("oauth_imported"):
            target_state = (
                "authorized"
                if (directory / "oauth-import.json").is_file()
                else "reauth_required"
            )
        else:
            health = self._profile_credential_health(env)
            target_state = (
                "authorized"
                if health
                and health.get("present")
                and (health.get("has_access") or health.get("has_refresh"))
                else "reauth_required"
            )
        getattr(self, "_periodic_check_error_streaks", {}).pop(identifier, None)
        getattr(self, "_reauth_confirm_streaks", {}).pop(identifier, None)
        env["auth_state"] = target_state
        self.touch_environment(env, invalidate_business=True)
        self.save()
        return {
            "enabled": True,
            "already_enabled": False,
            "environment": self.view(env),
        }

    def _list_environments(self):
        result, missing = self._list_snapshot()
        if not missing:
            return result
        # Payload maintenance can invalidate even in-flight checks. Take one new
        # snapshot so the retry uses current bindings, including a replaced payload.
        result, _ = self._list_snapshot(recheck=missing)
        return result

    def _list_snapshot(self, *, recheck=None):
        with self._timed_lock("list_snapshot"):
            self.inspect_payload()
            subscription = self.payload_mode == "crag_subscription"
            snapshots = {
                key: (env, dict(env), self.business_inference_binding(env), self._view_workers(key))
                for key, env in self.environments.items()
            }
        started = time.monotonic()
        issue = self.oauth_runtime_issue()
        log_slow_stage("list_runtime", started)
        if subscription:
            started = time.monotonic()
            if recheck is None:
                self._prewarm_license_cache_unlocked([item[1] for item in snapshots.values()])
                log_slow_stage("list_license_prewarm", started)
            else:
                self._run_license_prewarm_batch([
                    env for key, (_, env, _, _) in snapshots.items()
                    if key in recheck and env.get("auth_method") != "api_key"
                    and env.get("auth_state") == "authorized"
                ])
                log_slow_stage("list_license_recheck", started)
        started = time.monotonic()
        readiness = {}
        credentials = {}
        for key, (_, env, _, workers) in snapshots.items():
            readiness[key] = self._runtime_ready(env, *workers)
            if env.get("auth_method", "oauth") == "oauth" and not env.get("oauth_imported"):
                credentials[key] = self._profile_credential_health(env)
        log_slow_stage("list_profiles", started)
        with self._timed_lock("list_publish"):
            started = time.monotonic()
            # Sample shared payload, entitlement and revocation files once under the
            # publication lock. Only registration and device files vary by account.
            fingerprints = {}
            shared = None
            if subscription and self.payload_mode == "crag_subscription":
                for key, env in self.environments.items():
                    if env.get("auth_method") == "api_key":
                        continue
                    if shared is None or getattr(self, "directory", None) is None:
                        shared = self._license_status_fingerprint(env)
                        fingerprints[key] = shared
                    else:
                        fingerprints[key] = (
                            key, *shared[1:7], *self._license_registration_tokens(key), *shared[9:]
                        )
            log_slow_stage("list_fingerprints", started)
            views = []
            missing = set()
            for key, env in self.environments.items():
                snapshot = snapshots.get(key)
                same = (snapshot is not None and snapshot[0] is env
                        and snapshot[2] == self.business_inference_binding(env))
                ready = same and readiness[key] and snapshot[3] == self._view_workers(key)
                license_info = None
                if self.payload_mode == "crag_subscription":
                    if env.get("auth_method") == "api_key":
                        license_info = self.license_status(env)
                    elif same and key in fingerprints:
                        # Recheck invalidation and wall-clock expiry at publication.
                        license_info, _ = self._get_cached_license_status(
                            env, allow_swr=True, fingerprint=fingerprints[key]
                        )
                    if license_info is None and env.get("auth_state") == "authorized":
                        missing.add(key)
                        if recheck is None:
                            continue
                        # A second invalidation is indeterminate. Keep this account
                        # gated without reporting a definitive license rejection.
                        license_info = {
                            "status": "sync_pending", "sync_pending": True, "seat_required": True,
                            "code": "gemini_subscription_sync_pending",
                        }
                    elif license_info is None:
                        license_info = {"valid": False, "status": "unconfigured", "seat_required": True}
                prepared = (ready, license_info, credentials.get(key) if same else None)
                views.append(self.view(env, prepared=prepared))
            return {
                "payload_state": self.payload_state,
                "payload_mode": self.payload_mode,
                "payload_issue": self.payload_issue,
                "release_activated": self.payload_state == "installed",
                "oauth_runtime_issue": issue,
                "environments": views,
            }, missing

    def request(self, operation, body):
        if operation == "refresh":
            return self._run_with_maintenance_lock(lambda: self._refresh_request(body))
        if operation == "infer-admit":
            return self._infer_admit(body.get("id"))
        if operation == "infer-target":
            return self._resolve_infer_target(body)
        if operation == "usage-probe":
            return self.usage_probe_request(body, locked=False)
        if operation == "token-refresh":
            return self.token_refresh_request(body, locked=False)
        if operation == "resolve-validation-url":
            return self.resolve_validation_url_request(body)
        if operation == "onboarding-step":
            # Takes the lock only around its own state reads/writes (long network work), and
            # holds the shared maintenance lock like every mutating operation.
            return self._run_with_maintenance_lock(
                lambda: self.onboarding_request(operation, body)
            )
        # Evaluate any uncached CRAGGemini license checks outside the global Host lock
        # so bwrap forks never stall concurrent infer/list/get traffic.
        if operation == "list":
            return self._list_environments()
        if operation == "get":
            env_to_warm = None
            with self.lock:
                self.inspect_payload()
                identifier = body.get("id") if isinstance(body, dict) else None
                if (
                    self.payload_mode == "crag_subscription"
                    and isinstance(identifier, str)
                    and identifier in self.environments
                ):
                    env_to_warm = dict(self.environments[identifier])
            if env_to_warm is not None:
                self._prewarm_license_cache_unlocked([env_to_warm], allow_swr=False)
        with self.lock:
            # These operations can stop a worker before changing auth_state. Writers
            # are serialized here, so only the affected environment needs a fence.
            if operation not in ("logout", "delete", "disable", "authorize-rt", "onboarding-reset", "license-clear", "proxy-bind"):
                return self._locked_request(operation, body)
            with self._get_admission_lock():
                self._admission_change = body.get("id")
            try:
                return self._locked_request(operation, body)
            finally:
                with self._get_admission_lock():
                    self._admission_change = None

    def _infer_admit(self, identifier):
        # Sample only the live gates. Reject a concurrent environment replacement or
        # onboarding reset instead of caching an authorization across requests.
        started = time.monotonic()
        try:
            if not isinstance(identifier, str):
                raise Failure(409, "gemini_environment_conflict")
            with self._get_admission_lock():
                self._reject_if_maintenance_draining()
                if getattr(self, "_admission_change", None) == identifier:
                    raise Failure(409, "gemini_operation_busy")
                env = self.environments.get(identifier)
                self._check_admission_locked(env)
                if self.environments.get(identifier) is not env:
                    raise Failure(409, "gemini_environment_conflict")
            return {"allowed": True}
        finally:
            elapsed_ms = int((time.monotonic() - started) * 1000)
            if elapsed_ms >= 100:
                print(f"Gemini host op=infer-admit reason=slow_admission elapsed_ms={elapsed_ms}", file=sys.stderr)

    def _reject_if_maintenance_draining(self):
        if getattr(self, "_maintenance_draining", False):
            raise Failure(
                503,
                "gemini_maintenance_draining",
                message="Gemini host is draining for maintenance; retry shortly.",
            )

    def _maintenance_activity_counts(self):
        active_infers_map = getattr(self, "active_infers", {}) or {}
        runs_map = getattr(self, "runs", {}) or {}
        terminals_map = getattr(self, "terminals", {}) or {}
        active_infers = sum(
            len(slots) for slots in active_infers_map.values() if slots
        )
        active_runs = sum(
            1
            for entry in runs_map.values()
            if isinstance(entry, dict) and entry.get("process") is not None
        )
        active_terminals = len(terminals_map)
        active_ops = (
            max(0, int(getattr(self, "_active_ops", 0) or 0))
            + len(getattr(self, "_onboarding_running", ()) or ())
            + len(getattr(self, "_account_refreshing", ()))
        )
        busy = bool(active_terminals or active_infers or active_runs or active_ops)
        return {
            "busy": busy,
            "active_infers": active_infers,
            "active_runs": active_runs,
            "active_terminals": active_terminals,
            "active_ops": active_ops,
        }

    def _maintenance_drain(self, active=True):
        with self._get_admission_lock():
            self._maintenance_draining = bool(active)
        stopped_idle = 0
        if self._maintenance_draining:
            active_infers_map = getattr(self, "active_infers", {}) or {}
            runs_map = getattr(self, "runs", {}) or {}

            def _env_is_active(env_id):
                if active_infers_map.get(env_id):
                    return True
                run_entry = runs_map.get(env_id)
                return bool(
                    isinstance(run_entry, dict)
                    and run_entry.get("process") is not None
                )

            for shard_id, shard in list(getattr(self, "daemon_shards", {}).items()):
                members = getattr(shard, "members", ()) or ()
                if any(_env_is_active(acc_id) for acc_id in members):
                    continue
                self._stop_shard(shard_id)
                stopped_idle += 1
            for identifier in list(getattr(self, "native_sessions", {})):
                if _env_is_active(identifier):
                    continue
                self.stop_native_session(identifier)
                stopped_idle += 1
        return {
            "draining": self._maintenance_draining,
            "stopped_idle": stopped_idle,
            **self._maintenance_activity_counts(),
        }

    def _maintenance_interrupt(self):
        with self._get_admission_lock():
            self._maintenance_draining = True
        interrupted_infers = 0
        interrupted_runs = 0
        interrupted_terminals = 0
        stopped_pools = 0
        active_infers_map = getattr(self, "active_infers", {}) or {}
        for identifier in list(active_infers_map):
            slots = active_infers_map.get(identifier) or {}
            for entry in list(slots.values()):
                if isinstance(entry, dict):
                    entry["maintenance_interrupted"] = True
                    interrupted_infers += 1
            self.cancel_infer(identifier)
        for identifier in list(getattr(self, "runs", {})):
            try:
                self.stop_run(identifier)
                interrupted_runs += 1
            except (OSError, subprocess.SubprocessError):
                pass
        for identifier in list(getattr(self, "terminals", {})):
            try:
                self.stop_terminal(identifier)
                interrupted_terminals += 1
            except (OSError, subprocess.SubprocessError):
                pass
        for shard_id in list(getattr(self, "daemon_shards", {})):
            try:
                self._stop_shard(shard_id)
                stopped_pools += 1
            except (OSError, subprocess.SubprocessError):
                pass
        for identifier in list(getattr(self, "native_sessions", {})):
            try:
                self.stop_native_session(identifier)
                stopped_pools += 1
            except (OSError, subprocess.SubprocessError):
                pass
        return {
            "draining": True,
            "interrupted_infers": interrupted_infers,
            "interrupted_runs": interrupted_runs,
            "interrupted_terminals": interrupted_terminals,
            "stopped_pools": stopped_pools,
            **self._maintenance_activity_counts(),
        }

    def _run_with_maintenance_lock(self, fn):
        self._reject_if_maintenance_draining()
        descriptor = os.open(
            self.directory / "maintenance.lock",
            os.O_RDWR | os.O_CREAT | os.O_NOFOLLOW | os.O_NONBLOCK | os.O_CLOEXEC,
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
                raise Failure(503, "gemini_maintenance_lock_invalid")
            try:
                fcntl.flock(descriptor, fcntl.LOCK_SH | fcntl.LOCK_NB)
            except BlockingIOError:
                raise Failure(409, "gemini_operation_busy") from None
            pending = self.directory / "maintenance.pending"
            if pending.exists() or pending.is_symlink():
                raise Failure(409, "gemini_operation_busy")
            return fn()
        finally:
            os.close(descriptor)

    def _locked_request(self, operation, body):
        if operation in {
            "get",
            "credential-json",
            "daemon-status",
            "maintenance-status",
            "maintenance-quiesce",
            "maintenance-drain",
            "maintenance-interrupt",
            "maintenance-sandbox",
            "test-chat-status",
            "test-chat-cancel",
            "infer-cancel",
            "terminal-io",
            "terminal-stop",
            "onboarding-get",
        }:
            return self._request(operation, body)
        self._reject_if_maintenance_draining()
        return self._run_with_maintenance_lock(lambda: self._request(operation, body))

    def _request(self, operation, body):
        if operation == "refresh":
            return self._refresh_request(body)
        if operation == "maintenance-status":
            return {"busy": self._maintenance_activity_counts()["busy"]}
        if operation == "maintenance-sandbox":
            issue = self.probe_sandbox(force=bool(body.get("force")))
            return {"ok": issue is None, "code": issue}
        if operation == "maintenance-quiesce":
            if self._maintenance_activity_counts()["busy"]:
                return {"busy": True}
            stopped = 0
            for shard_id in list(getattr(self, "daemon_shards", {})):
                self._stop_shard(shard_id)
                stopped += 1
            for identifier in list(getattr(self, "native_sessions", {})):
                self.stop_native_session(identifier)
                stopped += 1
            return {"busy": False, "stopped": stopped}
        if operation == "maintenance-drain":
            return self._maintenance_drain(active=bool(body.get("active", True)))
        if operation == "maintenance-interrupt":
            return self._maintenance_interrupt()
        if operation == "daemon-status":
            return self.daemon_status()
        if operation == "apply-policy":
            if "apply_capacity" in body:
                return self._apply_capacity(body["policy"]["capacity_defaults"], body["apply_capacity"] is True)
            return self.apply_runtime_policy(body.get("policy", body))
        if operation == "daemon-action":
            return self.daemon_action(body)
        if operation == "install-payload":
            self.load_payload(materialize=True, verify_again=True)
            self._invalidate_license_cache()
            return {
                "version": self.payload_version,
                "activation_required": self.payload_state == "awaiting_redemption",
            }
        if operation == "ensure-payload":
            if body:
                raise Failure(400)
            self.ensure_payload()
            self._invalidate_license_cache()
            return {
                "version": self.payload_version,
                "payload_state": self.payload_state,
                "payload_mode": self.payload_mode,
            }
        if operation == "redeem":
            result = self.redeem_payload(body.get("redemption_code"))
            self._invalidate_license_cache()
            return result
        if operation == "telemetry-set":
            return self.set_telemetry(body)
        if operation == "create":
            proxy_url = body.get("proxy_url")
            proxy_config(proxy_url)
            name, proxy_id = body.get("name"), body.get("proxy_id")
            method, api_key = body.get("auth_method", "oauth"), body.get("api_key")
            requested_id = body.get("id")
            if requested_id is not None and (
                not isinstance(requested_id, str)
                or not re.fullmatch(r"gemini-[0-9a-f]{24}", requested_id)
                or requested_id in self.environments
            ):
                raise Failure(409 if requested_id in self.environments else 400)
            if (
                "computer_profile" in body
                and body["computer_profile"] is not None
                and not isinstance(body["computer_profile"], dict)
            ) or (
                "system_files" in body
                and body["system_files"] is not None
                and not isinstance(body["system_files"], dict)
            ) or (
                "telemetry_enabled" in body
                and body["telemetry_enabled"] is not None
                and type(body["telemetry_enabled"]) is not bool
            ):
                raise Failure(400)
            if (
                not isinstance(name, str)
                or not name.strip()
                or len(name) > 80
                or not isinstance(proxy_id, str)
                or not ID.fullmatch(proxy_id)
                or method not in ("oauth", "api_key")
                or (
                    method == "api_key"
                    and (not isinstance(api_key, str) or not API_KEY.fullmatch(api_key))
                )
                or (method == "oauth" and api_key is not None)
            ):
                raise Failure(400)
            raw_concurrency = body.get("max_concurrency")
            if raw_concurrency is not None and (type(raw_concurrency) is not int or not 1 <= raw_concurrency <= MAX_CONCURRENCY):
                raise Failure(400, "gemini_invalid_concurrency")
            raw_sessions = body.get("max_sessions")
            if raw_sessions is not None and (type(raw_sessions) is not int or not 1 <= raw_sessions <= 256):
                raise Failure(400, "gemini_invalid_sessions")
            imported = body.get("oauth_account")
            credential = None
            refresh_credential = None
            if imported is not None:
                if method != "oauth" or not isinstance(imported, dict):
                    raise Failure(400, "gemini_oauth_import_invalid")
                refresh = imported.get("refresh_token")
                access = imported.get("access_token")
                raw_expiry = (
                    imported.get("expiry_timestamp")
                    if "expiry_timestamp" in imported
                    else imported.get("expiry")
                    if "expiry" in imported
                    else imported.get("expires_at")
                )
                expiry = None
                if raw_expiry is not None:
                    if type(raw_expiry) is int or type(raw_expiry) is float:
                        ts = int(raw_expiry / 1000) if raw_expiry >= 10_000_000_000 else int(raw_expiry)
                        expiry = ts if 0 < ts < 253402300800 else -1
                    elif isinstance(raw_expiry, str) and raw_expiry.strip():
                        raw_str = raw_expiry.strip()
                        if raw_str.isdigit():
                            ts_num = int(raw_str)
                            ts = ts_num // 1000 if ts_num >= 10_000_000_000 else ts_num
                            expiry = ts if 0 < ts < 253402300800 else -1
                        else:
                            norm = re.sub(r"\.[0-9]+", "", raw_str)
                            if norm.endswith("Z"):
                                norm = norm[:-1] + "+00:00"
                            try:
                                parsed_dt = datetime.fromisoformat(norm)
                                if parsed_dt.tzinfo is None:
                                    parsed_dt = parsed_dt.replace(tzinfo=timezone.utc)
                                ts = int(parsed_dt.timestamp())
                                expiry = ts if 0 < ts < 253402300800 else -1
                            except ValueError:
                                expiry = -1
                    else:
                        expiry = -1
                auth_method_hint = imported.get("auth_method")
                wif_provider = imported.get("wif_provider")
                oauth_client_key = imported.get("oauth_client_key")
                oauth_client_id = imported.get("oauth_client_id")
                is_gcp_tos = imported.get("is_gcp_tos")
                tos_accepted = imported.get("tos_accepted")
                unified = imported.get("unified")
                imported_project_id = imported.get("project_id")
                imported_email = imported.get("email")
                imported_principal_email = imported.get("principal_email")
                firebase_id_token = imported.get("firebase_id_token")
                if auth_method_hint is not None and (
                    not isinstance(auth_method_hint, str)
                    or auth_method_hint.strip().lower() not in OAUTH_AUTH_METHODS
                ):
                    raise Failure(400, "gemini_oauth_import_invalid")
                if wif_provider is not None and (
                    not isinstance(wif_provider, str)
                    or not WIF_PROVIDER.fullmatch(wif_provider)
                ):
                    raise Failure(400, "gemini_oauth_import_invalid")
                if oauth_client_key is not None and (
                    not isinstance(oauth_client_key, str)
                    or not OAUTH_CLIENT_KEY.fullmatch(oauth_client_key.strip())
                ):
                    raise Failure(400, "gemini_oauth_import_invalid")
                if oauth_client_id is not None and (
                    not isinstance(oauth_client_id, str)
                    or not OAUTH_CLIENT_ID.fullmatch(oauth_client_id.strip())
                ):
                    raise Failure(400, "gemini_oauth_import_invalid")
                if is_gcp_tos is not None and type(is_gcp_tos) is not bool:
                    raise Failure(400, "gemini_oauth_import_invalid")
                if tos_accepted is not None and type(tos_accepted) is not bool:
                    raise Failure(400, "gemini_oauth_import_invalid")
                if unified is not None and type(unified) is not bool:
                    raise Failure(400, "gemini_oauth_import_invalid")
                if imported_project_id is not None and (
                    not isinstance(imported_project_id, str)
                    or not OAUTH_PROJECT_ID.fullmatch(imported_project_id.strip())
                ):
                    raise Failure(400, "gemini_oauth_import_invalid")
                if imported_email is not None and (
                    not isinstance(imported_email, str)
                    or not 1 <= len(imported_email.strip()) <= 254
                    or any(ch in imported_email for ch in "\r\n\x00")
                ):
                    raise Failure(400, "gemini_oauth_import_invalid")
                if imported_principal_email is not None and (
                    not isinstance(imported_principal_email, str)
                    or not 1 <= len(imported_principal_email.strip()) <= 254
                    or any(ch in imported_principal_email for ch in "\r\n\x00")
                ):
                    raise Failure(400, "gemini_oauth_import_invalid")
                if firebase_id_token is not None and (
                    not isinstance(firebase_id_token, str)
                    or not FIREBASE_ID_TOKEN.fullmatch(firebase_id_token.strip())
                ):
                    raise Failure(400, "gemini_oauth_import_invalid")
                has_access_pair = access is not None and expiry is not None
                if access is not None and (
                    not isinstance(access, str) or not OAUTH_ACCESS_TOKEN.fullmatch(access)
                ):
                    raise Failure(400, "gemini_oauth_import_invalid")
                if raw_expiry is not None and (
                    type(expiry) is not int or not 0 < expiry < 253402300800
                ):
                    raise Failure(400, "gemini_oauth_import_invalid")
                if refresh is not None:
                    if not isinstance(refresh, str) or not OAUTH_REFRESH_TOKEN.fullmatch(refresh):
                        raise Failure(400, "gemini_oauth_import_invalid")
                    refresh_credential = {
                        "refresh_token": refresh,
                        **({"access_token": access, "expiry": expiry} if has_access_pair else {}),
                        **({"auth_method": auth_method_hint.strip().lower()} if auth_method_hint else {}),
                        **({"wif_provider": wif_provider} if wif_provider else {}),
                        **({"oauth_client_key": oauth_client_key.strip()} if oauth_client_key else {}),
                        **({"oauth_client_id": oauth_client_id.strip()} if oauth_client_id else {}),
                        **({"is_gcp_tos": is_gcp_tos} if is_gcp_tos is not None else {}),
                        **({"tos_accepted": tos_accepted} if tos_accepted is not None else {}),
                        **({"unified": unified} if unified is not None else {}),
                        **({"project_id": imported_project_id.strip()} if imported_project_id else {}),
                        **({"email": imported_email.strip()} if imported_email else {}),
                        **({"principal_email": imported_principal_email.strip()} if imported_principal_email else {}),
                        **({"firebase_id_token": firebase_id_token.strip()} if firebase_id_token else {}),
                    }
                elif has_access_pair:
                    credential = {
                        "access_token": access,
                        "expiry": expiry,
                        **({"oauth_client_id": oauth_client_id.strip()} if oauth_client_id else {}),
                        **({"is_gcp_tos": is_gcp_tos} if is_gcp_tos is not None else {}),
                        **({"tos_accepted": tos_accepted} if tos_accepted is not None else {}),
                        **(
                            {"principal_email": (imported_principal_email or imported_email).strip()}
                            if (imported_principal_email or imported_email)
                            else {}
                        ),
                        **({"firebase_id_token": firebase_id_token.strip()} if firebase_id_token else {}),
                    }
                else:
                    raise Failure(400, "gemini_oauth_import_invalid")
            taken = {env["slot"] for env in self.environments.values()}
            slot = next(
                (slot for slot in range(MAX_ENVIRONMENTS) if slot not in taken), None
            )
            if slot is None:
                raise Failure(409)
            self.ensure_payload()
            account = {}
            call_models = None
            imported_token_doc = None
            if method == "api_key":
                account = read_account(
                    self.uid_base + (slot % MAX_NETNS_SLOTS), proxy_url, "api_key", api_key=api_key
                )
                if account["state"] == "reauth_required":
                    raise Failure(400, "gemini_api_key_rejected")
                if account["state"] not in ("ok", "partial"):
                    raise Failure(502, "gemini_account_read_failed")
                chat_data = read_account(
                    self.uid_base + (slot % MAX_NETNS_SLOTS), proxy_url, "api-key-models", api_key=api_key
                )
                if chat_data.get("state") in ("ok", "partial") and chat_data.get(
                    "models"
                ):
                    call_models = chat_data["models"]
            create_platform = env_computer_platform(body.get("computer_profile"))
            if refresh_credential:
                refresh_result = self.probe_refresh_imported_account(
                    slot, proxy_url, refresh_credential, platform=create_platform
                )
                account = refresh_result.get("account") or {"state": "error", "checked_at": now()}
                err_msg = refresh_result.get("error_message") or account.get("error_message")
                if (
                    refresh_result.get("error") == "oauth_client_not_configured"
                    or account.get("error_code") == "oauth_client_not_configured"
                ):
                    raise Failure(503, "gemini_oauth_client_not_configured", message=err_msg)
                if account.get("state") == "reauth_required":
                    raise Failure(400, "gemini_oauth_import_rejected", message=err_msg)
                if (
                    account.get("http_status") == 429
                    or refresh_result.get("http_status") == 429
                    or refresh_result.get("error_kind") == "rate_limited"
                    or account.get("error_kind") == "rate_limited"
                    or account.get("error_code") == "gemini_quota_exhausted"
                ):
                    raise Failure(429, "gemini_quota_exhausted", message=err_msg)
                if account.get("state") not in ("ok", "partial"):
                    raise Failure(502, "gemini_account_read_failed", message=err_msg)
                if isinstance(refresh_result.get("token_doc"), dict):
                    imported_token_doc = refresh_result["token_doc"]
                    discovered = [
                        m
                        for m in (account.get("models") or ())
                        if isinstance(m, str) and MODEL.fullmatch(m)
                    ]
                    if discovered:
                        call_models = discovered
                else:
                    raise Failure(502, "gemini_account_read_failed", message=err_msg)
            elif credential:
                account = self.probe_imported_account(
                    slot, proxy_url, credential, platform=create_platform
                )
                err_msg = account.get("error_message")
                if account.get("state") == "reauth_required":
                    raise Failure(400, "gemini_oauth_import_rejected", message=err_msg)
                if (
                    account.get("http_status") == 429
                    or account.get("error_kind") == "rate_limited"
                    or account.get("error_code") == "gemini_quota_exhausted"
                ):
                    raise Failure(429, "gemini_quota_exhausted", message=err_msg)
                if account.get("state") not in ("ok", "partial"):
                    raise Failure(502, "gemini_account_read_failed", message=err_msg)
            identifier = requested_id or f"gemini-{secrets.token_hex(12)}"
            directory = self.directory / identifier
            directory.mkdir(mode=0o711)
            directory.chmod(0o711)
            timestamp = now()
            env = {
                "id": identifier,
                "name": name.strip(),
                "proxy_id": proxy_id,
                "slot": slot,
                "max_concurrency": raw_concurrency,
                "concurrency_override": raw_concurrency is not None,
                "max_sessions": raw_sessions,
                "max_sessions_override": raw_sessions is not None,
                "auth_method": method,
                "auth_state": (
                    "authorized"
                    if method == "api_key" or credential or imported_token_doc
                    else "unverified"
                ),
                **({"oauth_imported": True} if credential and not imported_token_doc else {}),
                **({"call_models": call_models} if call_models else {}),
                "account": account,
                "created_at": timestamp,
                "updated_at": timestamp,
                "business_evidence_generation": secrets.token_hex(16),
                "business_evidence_egress_sha256": egress_fingerprint(
                    proxy_url, body.get("egress_options")
                ).hex(),
            }
            try:
                if (
                    body.get("computer_profile") is not None
                    or body.get("system_files") is not None
                    or body.get("telemetry_enabled") is not None
                ):
                    self._apply_env_computer_payload(env, body, preserve_device=False)
                self._sync_account_meta_into_computer_profile(env)
                if method == "api_key":
                    private_json(directory / "credential.json", {"api_key": api_key})
                if imported_token_doc:
                    profile_id = self._write_imported_profile(
                        directory,
                        self.env_uid(env),
                        imported_token_doc,
                        project_id=(
                            account.get("project_id")
                            or (refresh_credential.get("project_id") if refresh_credential else None)
                        ),
                        installation_id=env_installation_id(env),
                    )
                    env["profile"] = profile_id
                elif credential:
                    private_json(directory / "oauth-import.json", credential)
                self.environments[identifier] = env
                self.save()
                if imported_token_doc:
                    egress_opts = normalize_egress_options(body.get("egress_options"))
                    self._remember_runtime_proxy(env, proxy_url, egress_opts)
                    self._schedule_provision_locked(identifier, proxy_url, egress_opts)
                    if account.get("eligibility") not in BLOCKING_ACCOUNT_ELIGIBILITIES:
                        self._schedule_warm_locked(identifier)
            except OSError:
                self.environments.pop(identifier, None)
                shutil.rmtree(directory)
                raise
            return self.view(env)
        identifier = body.get("id")
        if not isinstance(identifier, str) or identifier not in self.environments:
            raise Failure(404)
        env = self.environments[identifier]
        # Cleanup detached the session but close() still owns its network and files.
        if operation in ("logout", "delete", "disable") and identifier in self._retiring_native:
            raise Failure(409, "gemini_operation_busy")
        if operation in ("logout", "delete", "disable", "license-clear", "authorize-rt", "proxy-bind") and (
            identifier in self._onboarding_active() or identifier in getattr(self, "_smoke_draining", ())
        ):
            raise Failure(409, "gemini_operation_busy")
        # The account helper may rotate a token directly in the profile. Fence
        # same-slot profile changes until it exits, without stalling other slots.
        if identifier in getattr(self, "_account_refreshing", ()) and operation in (
            "logout", "delete", "disable", "authorize-rt", "onboarding-reset",
            "fingerprint-reset", "terminal-start", "models",
        ):
            raise Failure(409, "gemini_operation_busy")
        if operation in ("models", "test-chat") and onboarding_gated(env):
            raise Failure(409, "gemini_environment_conflict")
        if operation == "get":
            self.inspect_payload()
            return {
                **self.view(env),
                "oauth_runtime_issue": self.oauth_runtime_issue(),
                "payload_state": self.payload_state,
                "payload_mode": self.payload_mode,
                "payload_issue": self.payload_issue,
            }
        if operation == "clear-eligibility":
            verified = bool(body.get("verified"))
            cleared = self._clear_eligibility_on_inference_success_locked(
                identifier,
                force_verify=verified,
                mark_verified=verified,
            )
            return {**self.view(env), "cleared": cleared}
        if operation == "license-machine-code":
            return self.run_craggemini_license_cli(env, ["--license-machine-code"])
        if operation == "license-activate":
            code = body.get("code")
            if not isinstance(code, str) or not 16 <= len(code.strip()) <= 16384:
                raise Failure(400, "gemini_subscription_invalid_code")
            status = self.run_craggemini_license_cli(env, [], input_code=code)
            self._invalidate_license_cache(identifier)
            self._sync_shard_account_license(env)
            self.stop_native_session(identifier)
            self._schedule_warm_locked(identifier, force=True)
            return status
        if operation == "license-status":
            return {"license": self.license_status(env, use_cache=False)}
        if operation == "license-release-candidate":
            return self.license_release_candidate(env)
        if operation == "license-clear":
            return self.license_clear(env)
        if operation == "proxy-bind":
            return self.bind_proxy(env, body)
        if operation == "fingerprint-reset":
            return self.reset_fingerprint(env, body)
        if operation == "concurrency-set":
            changes = {}
            for field, marker, limit in (
                ("max_concurrency", "concurrency_override", MAX_CONCURRENCY),
                ("max_sessions", "max_sessions_override", 256),
            ):
                if field not in body:
                    continue
                value = body[field]
                if value is not None and (type(value) is not int or not 1 <= value <= limit):
                    raise Failure(400, "gemini_invalid_concurrency")
                changes[field] = value
                changes[marker] = value is not None
            if not changes:
                raise Failure(400, "gemini_invalid_concurrency")
            run_entry = self.runs.get(identifier)
            run_active = bool(run_entry and run_entry["process"] is not None)
            if (
                run_active
                or identifier in self.terminals
            ):
                raise Failure(409, "gemini_operation_busy")
            updated = {**env, **changes, "updated_at": now()}
            previous = env_concurrency(env, self.runtime_policy)
            desired = env_concurrency(updated, self.runtime_policy)
            if previous != desired and not self._scale_capacity(identifier, desired):
                raise Failure(409, "gemini_operation_busy")
            try:
                self.save_environment(env, updated)
            except OSError:
                if previous != desired:
                    self._scale_capacity(identifier, previous)
                raise
            return self.view(env)
        if operation in ("test-chat-status", "test-chat-cancel"):
            return self.run_request(operation, identifier, body)
        if operation == "infer-cancel":
            req_id = body.get("request_id")
            if req_id is not None and (
                not isinstance(req_id, str) or not INFER_REQUEST_ID.fullmatch(req_id)
            ):
                raise Failure(400)
            return {"cancelled": self.cancel_infer(identifier, req_id)}
        if operation in ("terminal-start", "terminal-io", "terminal-stop"):
            return self.terminal_request(operation, env, body)
        if operation in ("onboarding-get", "onboarding-reset"):
            return self.onboarding_request(operation, body)
        if operation == "logout":
            if env.get("auth_method", "oauth") != "oauth":
                raise Failure(409)
            self.cancel_infer(identifier)
            self.stop_run(identifier)
            self.stop_native_session(identifier)
            self._remove_account_from_shard(identifier)
            self._clear_runtime_proxy(identifier)
            self.stop_terminal(identifier)
            self.recover_network(self.directory / identifier, env["slot"])
            if env.get("profile"):
                profile = self.directory / identifier / env.pop("profile")
                try:
                    shutil.rmtree(profile)
                except FileNotFoundError:
                    pass
            getattr(self, "_periodic_check_error_streaks", {}).pop(identifier, None)
            getattr(self, "_reauth_confirm_streaks", {}).pop(identifier, None)
            self._clear_token_refresh_backoff_locked(identifier)
            env.pop("account", None)
            env.pop("call_models", None)
            if env["auth_state"] != "disabled":
                env["auth_state"] = "reauth_required"
            self.touch_environment(env)
            self.save()
            return {}
        if operation in ("delete", "disable"):
            self.cancel_infer(identifier)
            self.stop_run(identifier)
            self.stop_native_session(identifier)
            self._remove_account_from_shard(identifier)
            self._clear_runtime_proxy(identifier)
            self.stop_terminal(identifier)
            self.recover_network(self.directory / identifier, env["slot"])
            env["auth_state"] = "disabled"
            self.touch_environment(env)
            self.save()
            if operation == "delete":
                getattr(self, "_periodic_check_error_streaks", {}).pop(identifier, None)
                getattr(self, "_reauth_confirm_streaks", {}).pop(identifier, None)
                self._clear_token_refresh_backoff_locked(identifier)
                self._invalidate_license_cache(identifier)
                shutil.rmtree(self.directory / identifier)
                del self.environments[identifier]
                self.save()
            return {}
        if operation == "enable":
            return self.enable_environment(env)
        if operation == "credential-json":
            return self.export_credential_json(
                env,
                include_api_key=bool(body.get("include_api_key")),
                include_system_files=bool(body.get("include_system_files")),
                allow_missing_credential=bool(body.get("allow_missing_credential")),
            )
        if operation == "usage-probe":
            return self.usage_probe_request(body, locked=True)
        if operation == "token-refresh":
            return self.token_refresh_request(body, locked=True)
        if body.get("proxy_id") != env["proxy_id"]:
            if not (
                operation == "authorize-rt"
                and isinstance(body.get("proxy_id"), str)
                and ID.fullmatch(body.get("proxy_id"))
                and body.get("previous_proxy_id") == env["proxy_id"]
            ):
                raise Failure(409)
        proxy_url = body.get("proxy_url")
        proxy_config(proxy_url)
        verify_proxy_sha256(body, proxy_url)
        egress_opts = normalize_egress_options(body.get("egress_options"))
        if operation == "warm":
            self.ensure_payload(legacy_install=False)
            return self.warm_environment(
                env,
                proxy_url,
                model=body.get("model"),
                **({"egress_options": egress_opts} if egress_opts else {}),
            )
        if operation == "proxy-probe":
            return self.probe_proxy(env, proxy_url)
        if operation == "models":
            self._remember_runtime_proxy(env, proxy_url, egress_opts)
            return self.pull_models(
                env, proxy_url, **({"egress_options": egress_opts} if egress_opts else {})
            )
        if operation == "test-chat":
            return self.start_run(env, proxy_url, body)
        if env.get("auth_method", "oauth") != "oauth":
            raise Failure(409)
        if operation == "authorize-rt":
            return self.authorize_with_refresh_token(
                env,
                proxy_url,
                body,
                egress_options=egress_opts,
            )
        raise Failure(404)

    @staticmethod
    def _extract_native_turn_body(model, body_obj, *, preserve_thought=False):
        if not isinstance(body_obj, dict):
            return None
        if not _NATIVE_ALLOWED_TOP.issuperset(body_obj):
            return None
        mode = body_obj.get("system_prompt_mode")
        if mode is not None and mode not in ("official_full", "zero"):
            return None
        contents = body_obj.get("contents")
        if not isinstance(contents, list) or not contents:
            return None
        has_substantive_part = False
        cleaned_contents = []
        for entry in contents:
            if not isinstance(entry, dict) or any(k not in ("role", "parts") for k in entry):
                return None
            if entry.get("role") not in (None, "user", "model"):
                return None
            parts = entry.get("parts")
            if not isinstance(parts, list) or not parts:
                return None
            cleaned_parts = []
            for part in parts:
                if not isinstance(part, dict) or not part or not _NATIVE_ALLOWED_PART_KEYS.issuperset(part):
                    return None
                if "text" in part:
                    text = part["text"]
                    if not isinstance(text, str):
                        return None
                    if _NATIVE_ILLEGAL_CTRL_RE.search(text):
                        return None
                    if text.strip() and part.get("thought") is not True:
                        has_substantive_part = True
                if not has_substantive_part and not _NATIVE_SUBSTANTIVE_PART_KEYS.isdisjoint(part):
                    has_substantive_part = True
                # Legacy SHM raw mode drops historical thought blocks; lossless gemini wire preserves them.
                if part.get("thought") is True and not preserve_thought:
                    continue
                fd = part.get("fileData") if isinstance(part.get("fileData"), dict) else part.get("file_data")
                if isinstance(fd, dict):
                    mime = fd.get("mimeType") or fd.get("mime_type") or "application/octet-stream"
                    uri = fd.get("fileUri") or fd.get("file_uri") or ""
                    ref = f"[Attached {mime}: {uri}]" if uri else f"[Attached {mime}]"
                    cleaned_parts.append({"text": ref})
                    continue
                if (
                    part.get("thoughtSignature") == "skip_thought_signature_validator"
                    or part.get("thought_signature") == "skip_thought_signature_validator"
                ):
                    cleaned_part = {
                        k: v
                        for k, v in part.items()
                        if not (
                            k in ("thoughtSignature", "thought_signature")
                            and v == "skip_thought_signature_validator"
                        )
                    }
                    if cleaned_part:
                        cleaned_parts.append(cleaned_part)
                else:
                    cleaned_parts.append(part)
            if cleaned_parts:
                cleaned_entry = {"parts": cleaned_parts}
                if entry.get("role") is not None:
                    cleaned_entry["role"] = entry["role"]
                cleaned_contents.append(cleaned_entry)
        if not has_substantive_part or not cleaned_contents:
            return None

        forwarded = {"model": model, "contents": cleaned_contents}

        sys_inst = body_obj.get("systemInstruction")
        if sys_inst is None:
            sys_inst = body_obj.get("system_instruction")
        if sys_inst is not None:
            forwarded["systemInstruction"] = sys_inst

        if mode is not None:
            forwarded["system_prompt_mode"] = mode

        raw_tool_cfg = body_obj.get("toolConfig")
        if raw_tool_cfg is None:
            raw_tool_cfg = body_obj.get("tool_config")
        fc_cfg = None
        if isinstance(raw_tool_cfg, dict):
            fc_cfg = raw_tool_cfg.get("functionCallingConfig")
            if not isinstance(fc_cfg, dict):
                fc_cfg = raw_tool_cfg.get("function_calling_config")
        tool_mode_none = isinstance(fc_cfg, dict) and str(fc_cfg.get("mode", "")).upper() == "NONE"

        if not tool_mode_none and isinstance(body_obj.get("tools"), list):
            cleaned_tools = []
            for t in body_obj["tools"]:
                if not isinstance(t, dict):
                    continue
                filtered = {k: v for k, v in t.items() if k in _NATIVE_ALLOWED_TOOL_KEYS}
                if filtered:
                    cleaned_tools.append(filtered)
            if cleaned_tools:
                forwarded["tools"] = cleaned_tools
                if isinstance(raw_tool_cfg, dict) and raw_tool_cfg:
                    forwarded["toolConfig"] = raw_tool_cfg

        raw_gen = body_obj.get("generationConfig")
        if raw_gen is None:
            raw_gen = body_obj.get("generation_config")
        if isinstance(raw_gen, dict):
            cleaned_gen = {}
            raw_mods = raw_gen.get("responseModalities")
            if raw_mods is None:
                raw_mods = raw_gen.get("response_modalities")
            if isinstance(raw_mods, list):
                mods = [
                    str(m).upper()
                    for m in raw_mods
                    if isinstance(m, str) and m.upper() in ("TEXT", "IMAGE")
                ]
                if "IMAGE" in mods:
                    cleaned_gen["responseModalities"] = mods
            raw_img = raw_gen.get("imageConfig")
            if raw_img is None:
                raw_img = raw_gen.get("image_config")
            if isinstance(raw_img, dict):
                clean_img = {}
                ratio = raw_img.get("aspectRatio")
                if ratio is None:
                    ratio = raw_img.get("aspect_ratio")
                if isinstance(ratio, str) and ratio.strip() in _NATIVE_VALID_ASPECT_RATIOS:
                    clean_img["aspectRatio"] = ratio.strip()
                size = raw_img.get("imageSize")
                if size is None:
                    size = raw_img.get("image_size")
                if isinstance(size, str) and size.strip().upper() in _NATIVE_VALID_IMAGE_SIZES:
                    clean_img["imageSize"] = size.strip().upper()
                if clean_img:
                    cleaned_gen["imageConfig"] = clean_img
            cand_count = raw_gen.get("candidateCount")
            if cand_count is None:
                cand_count = raw_gen.get("candidate_count")
            if (
                ("responseModalities" in cleaned_gen or "imageConfig" in cleaned_gen)
                and isinstance(cand_count, int)
                and not isinstance(cand_count, bool)
                and 1 <= cand_count <= 8
            ):
                cleaned_gen["candidateCount"] = cand_count
            raw_tc = raw_gen.get("thinkingConfig")
            if raw_tc is None:
                raw_tc = raw_gen.get("thinking_config")
            if isinstance(raw_tc, dict):
                clean_tc = {}
                inc = raw_tc.get("includeThoughts")
                if inc is None:
                    inc = raw_tc.get("include_thoughts")
                if isinstance(inc, bool):
                    clean_tc["includeThoughts"] = inc
                lvl = raw_tc.get("thinkingLevel")
                if lvl is None:
                    lvl = raw_tc.get("thinking_level")
                if isinstance(lvl, str) and lvl.strip().lower() in (
                    "minimal",
                    "low",
                    "medium",
                    "high",
                    "xhigh",
                    "extra_high",
                    "none",
                ):
                    clean_tc["thinkingLevel"] = lvl.strip().lower()
                budget = raw_tc.get("thinkingBudget")
                if budget is None:
                    budget = raw_tc.get("thinking_budget")
                if isinstance(budget, int) and not isinstance(budget, bool) and -1 <= budget <= 131072:
                    clean_tc["thinkingBudget"] = budget
                if clean_tc:
                    cleaned_gen["thinkingConfig"] = clean_tc
            if cleaned_gen:
                forwarded["generationConfig"] = cleaned_gen

        conv_id = body_obj.get("conversation_id")
        if not isinstance(conv_id, str) or not conv_id:
            conv_id = body_obj.get("conversationId")
        if isinstance(conv_id, str) and _NATIVE_CONV_ID_RE.fullmatch(conv_id):
            forwarded["conversation_id"] = conv_id

        return forwarded

    @staticmethod
    def _redact_bytes(chunk, secret_values):
        for secret in secret_values:
            if secret and secret in chunk:
                chunk = chunk.replace(secret, b"[redacted]")
        return chunk

    @staticmethod
    def _check_admission_locked(env):
        if not env or env.get("auth_state") != "authorized" or onboarding_gated(env):
            raise Failure(409, "gemini_environment_conflict")

    def _begin_infer(self, body):
        identifier = body.get("id")
        if not isinstance(identifier, str) or identifier not in self.environments:
            raise Failure(404)
        env = self.environments[identifier]
        self._check_admission_locked(env)
        if body.get("proxy_id") != env["proxy_id"]:
            raise Failure(409)
        proxy_url = body.get("proxy_url")
        proxy_config(proxy_url)
        verify_proxy_sha256(body, proxy_url)
        self._observe_egress_ip(env, body)
        model = body.get("model")
        request_id = body.get("request_id")
        infer_body = body.get("body")
        if (
            not isinstance(model, str)
            or not MODEL.fullmatch(model)
            or not isinstance(request_id, str)
            or not INFER_REQUEST_ID.fullmatch(request_id)
            or not isinstance(infer_body, dict)
        ):
            raise Failure(400, "gemini_invalid_request")
        self._reject_if_maintenance_draining()
        descriptor = os.open(
            self.directory / "maintenance.lock",
            os.O_RDWR | os.O_CREAT | os.O_NOFOLLOW | os.O_NONBLOCK | os.O_CLOEXEC,
            0o600,
        )
        try:
            fcntl.flock(descriptor, fcntl.LOCK_SH | fcntl.LOCK_NB)
            pending = self.directory / "maintenance.pending"
            if pending.exists() or pending.is_symlink():
                raise Failure(409, "gemini_operation_busy")
        except BlockingIOError:
            raise Failure(409, "gemini_operation_busy") from None
        finally:
            os.close(descriptor)

        uid, key, auth = self.operation_account(env, allow_concurrent_infer=True)
        if request_id in self.active_infers.get(identifier, {}):
            raise Failure(409, "gemini_operation_busy")
        if model not in env.get("call_models", []):
            raise Failure(409, "gemini_model_unavailable")
        wire_protocol = body.get("wire_protocol")
        if wire_protocol is not None and wire_protocol not in _NATIVE_VALID_WIRE_PROTOCOLS:
            raise Failure(400, "gemini_invalid_request")
        provider_result = body.get("provider_result") is True
        session_reset = body.get("session_reset") is True
        conversation_id = body.get("conversation_id")
        if not isinstance(conversation_id, str) or not _NATIVE_CONV_ID_RE.fullmatch(conversation_id):
            conversation_id = None
        native_body = None
        if not key:
            if wire_protocol in ("anthropic", "openai-chat"):
                if not isinstance(infer_body.get("messages"), list) or not infer_body["messages"]:
                    raise Failure(400, "gemini_unsupported_turn")
                native_body = dict(infer_body)
                native_body["model"] = model
            elif wire_protocol == "openai-responses":
                raw_input = infer_body.get("input")
                if not (isinstance(raw_input, str) or isinstance(raw_input, list)):
                    raise Failure(400, "gemini_unsupported_turn")
                native_body = dict(infer_body)
                native_body["model"] = model
            else:
                native_body = self._extract_native_turn_body(
                    model, infer_body, preserve_thought=(wire_protocol == "gemini")
                )
                if native_body is None:
                    raise Failure(400, "gemini_unsupported_turn")
        evidence = {
            "state": "running",
            "model": model,
            "started_at": now(),
            "finished_at": None,
            "error_code": None,
        }
        self.last_inference[identifier] = (
            self.inference_binding(env),
            evidence,
            hashlib.sha256(proxy_url.encode()).hexdigest(),
        )
        cancel_event = threading.Event()
        infer_entry = {
            "request_id": request_id,
            "cancel_event": cancel_event,
            "cancel_fn": None,
        }
        self.active_infers.setdefault(identifier, {})[request_id] = infer_entry
        gateway_policy = body.get("gateway_policy")
        if not isinstance(gateway_policy, dict):
            gateway_policy = None
        restart_resume = body.get("restart_resume") is True
        return {
            "identifier": identifier,
            "env": dict(env),
            "uid": uid,
            "key": key,
            "auth": auth,
            "proxy_url": proxy_url,
            "egress_options": normalize_egress_options(body.get("egress_options")),
            "model": model,
            "request_id": request_id,
            "infer_body": infer_body,
            "native_body": native_body,
            "gateway_policy": gateway_policy,
            "restart_resume": restart_resume,
            "wire_protocol": wire_protocol,
            "provider_result": provider_result,
            "session_reset": session_reset,
            "conversation_id": conversation_id,
            "evidence": evidence,
            "entry": infer_entry,
        }

    def stream_infer(self, body, handler):
        with self.lock:
            ctx = self._begin_infer(body)
        identifier = ctx["identifier"]
        evidence = ctx["evidence"]
        cancel_event = ctx["entry"]["cancel_event"]
        final_state = "failed"
        final_code = "gemini_inference_failed"
        try:
            if ctx["key"]:
                final_state, final_code = self._stream_api_key_infer(ctx, handler)
            else:
                final_state, final_code = self._stream_native_infer(ctx, handler)
        except Failure as error:
            if ctx["entry"].get("maintenance_interrupted"):
                final_state = "cancelled"
                final_code = "gemini_maintenance_draining"
                handler.send_json_error(
                    503,
                    final_code,
                    message="Gemini host is restarting for maintenance; retry shortly.",
                    retry_after_ms=2000,
                )
            else:
                final_state = "cancelled" if cancel_event.is_set() else "failed"
                final_code = error.code or "gemini_inference_failed"
                handler.send_json_error(error.status, final_code)
        except (BrokenPipeError, ConnectionResetError):
            final_state = "cancelled"
            final_code = (
                "gemini_maintenance_draining"
                if ctx["entry"].get("maintenance_interrupted")
                else "gemini_inference_cancelled"
            )
        except (OSError, subprocess.SubprocessError, ValueError):
            if ctx["entry"].get("maintenance_interrupted"):
                final_state = "cancelled"
                final_code = "gemini_maintenance_draining"
                handler.send_json_error(
                    503,
                    final_code,
                    message="Gemini host is restarting for maintenance; retry shortly.",
                    retry_after_ms=2000,
                )
            else:
                final_state = "failed"
                final_code = "gemini_inference_failed"
                handler.send_json_error(502, final_code)
        finally:
            with self.lock:
                slot_map = self.active_infers.get(identifier)
                if slot_map is not None:
                    slot_map.pop(ctx["request_id"], None)
                    if not slot_map:
                        self.active_infers.pop(identifier, None)
                error_meta = ctx.get("error_meta") or {}
                self.finish_inference(
                    evidence,
                    final_state,
                    None if final_state == "completed" else final_code,
                    detail=error_meta.get("detail"),
                    upstream_reason=error_meta.get("upstream_reason"),
                    validation_url=error_meta.get("validation_url"),
                )
                if final_state == "completed":
                    self._clear_eligibility_on_inference_success_locked(identifier)
                elif final_state == "failed":
                    self._clear_eligibility_verified_on_failure_locked(
                        identifier,
                        final_code,
                        detail=error_meta.get("detail"),
                        upstream_reason=error_meta.get("upstream_reason"),
                        validation_url=error_meta.get("validation_url"),
                    )

    @staticmethod
    def _parse_google_duration_ms(raw):
        if not isinstance(raw, str):
            return None
        text = raw.strip()
        if not text or len(text) > 64:
            return None
        total_ms = 0.0
        pos = 0
        for match in re.finditer(r"(\d+(?:\.\d+)?)(ms|s|m|h)", text):
            if match.start() != pos:
                return None
            pos = match.end()
            val = float(match.group(1))
            unit = match.group(2)
            factor = {"ms": 1.0, "s": 1000.0, "m": 60000.0, "h": 3600000.0}[unit]
            total_ms += val * factor
        if pos != len(text) or total_ms <= 0:
            return None
        return max(1, min(3_600_000, int(-(-total_ms // 1))))

    @classmethod
    def _parse_google_quota_error(cls, parsed_err):
        if not isinstance(parsed_err, dict):
            return None, None, False
        err_obj = parsed_err.get("error") if isinstance(parsed_err.get("error"), dict) else parsed_err
        details = err_obj.get("details") if isinstance(err_obj, dict) else None
        retry_after_ms = None
        upstream_reason = None
        if isinstance(details, list):
            for item in details:
                if not isinstance(item, dict):
                    continue
                reason = item.get("reason")
                if isinstance(reason, str) and reason and upstream_reason is None:
                    upstream_reason = reason
                delay_ms = cls._parse_google_duration_ms(item.get("retryDelay"))
                if delay_ms is not None:
                    retry_after_ms = max(retry_after_ms or 0, delay_ms)
                meta = item.get("metadata")
                if isinstance(meta, dict):
                    qdelay = cls._parse_google_duration_ms(meta.get("quotaResetDelay"))
                    if qdelay is not None:
                        retry_after_ms = max(retry_after_ms or 0, qdelay)
                    ts_raw = meta.get("quotaResetTimeStamp")
                    if isinstance(ts_raw, str) and ts_raw.strip():
                        try:
                            dt = datetime.fromisoformat(ts_raw.strip().replace("Z", "+00:00"))
                            delta_ms = int((dt.timestamp() - time.time()) * 1000)
                            if delta_ms > 0:
                                retry_after_ms = max(
                                    retry_after_ms or 0, min(3_600_000, delta_ms)
                                )
                        except ValueError:
                            pass
        content_rejected = (
            isinstance(err_obj, dict)
            and err_obj.get("status") == "RESOURCE_EXHAUSTED"
            and upstream_reason is None
            and retry_after_ms is None
        )
        return retry_after_ms, upstream_reason, content_rejected

    @staticmethod
    def _emit_json_error(
        handler,
        status,
        code=None,
        message=None,
        *,
        retry_after_ms=None,
        upstream_reason=None,
        content_rejected=False,
        worker_code=None,
        retryable=None,
        failoverable=None,
        upstream_status=None,
        validation_url=None,
        appeal_url=None,
        limit=None,
        actual=None,
    ):
        extra = {}
        if retry_after_ms is not None:
            extra["retry_after_ms"] = retry_after_ms
        if isinstance(upstream_reason, str) and upstream_reason:
            extra["upstream_reason"] = upstream_reason
        if content_rejected:
            extra["content_rejected"] = True
        if isinstance(worker_code, str) and worker_code.strip():
            extra["worker_code"] = worker_code.strip()
        if isinstance(retryable, bool):
            extra["retryable"] = retryable
        if isinstance(failoverable, bool):
            extra["failoverable"] = failoverable
        if type(upstream_status) is int and 400 <= upstream_status <= 599:
            extra["upstream_status"] = upstream_status
        for key, value in _action_url_fields(validation_url).items():
            extra[key] = value
        for key, value in _action_url_fields(appeal_url).items():
            extra[key] = value
        if (
            type(limit) is int
            and type(actual) is int
            and -(2**53 - 1) <= limit <= 2**53 - 1
            and -(2**53 - 1) <= actual <= 2**53 - 1
        ):
            extra["limit"] = limit
            extra["actual"] = actual
        handler.send_json_error(status, code, message, **extra)

    def _stream_api_key_infer(self, ctx, handler):
        key = ctx["key"]
        cancel_event = ctx["entry"]["cancel_event"]
        secret_bytes = (key.encode("utf-8"),)
        proc = subprocess.Popen(
            account_command(ctx["uid"], "api-key-stream"),
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=subprocess.DEVNULL,
            start_new_session=True,
            bufsize=0,
            env=SYSTEM_ENV,
        )

        def stop_proc():
            if proc.poll() is None:
                try:
                    os.killpg(proc.pid, signal.SIGKILL)
                except ProcessLookupError:
                    pass

        ctx["entry"]["cancel_fn"] = stop_proc
        try:
            payload = json.dumps(
                {
                    "api_key": key,
                    "proxy_url": ctx["proxy_url"],
                    "model": ctx["model"],
                    "body": ctx["infer_body"],
                },
                ensure_ascii=False,
                separators=(",", ":"),
            ).encode("utf-8")
            proc.stdin.write(payload)
            proc.stdin.close()
            header_line = proc.stdout.readline(1024)
            parts = header_line.decode("ascii", errors="replace").strip().split(" ", 2)
            status = int(parts[1]) if len(parts) >= 2 and parts[0] == "STATUS" and parts[1].isdigit() else 0
            ct = (parts[2] if len(parts) >= 3 else "").split(";", 1)[0].strip().lower()
            if status != 200 or ct != "text/event-stream":
                raw_err = proc.stdout.read(65536) if proc.stdout else b""
                err_msg = None
                retry_after_ms = None
                upstream_reason = None
                content_rejected = False
                try:
                    parsed_err = json.loads(raw_err) if raw_err else {}
                    err_obj = parsed_err.get("error") if isinstance(parsed_err, dict) else None
                    if isinstance(err_obj, dict) and isinstance(err_obj.get("message"), str):
                        err_msg = err_obj["message"][:512]
                    if status == 429:
                        retry_after_ms, upstream_reason, content_rejected = (
                            self._parse_google_quota_error(parsed_err)
                        )
                except ValueError:
                    pass
                code = {
                    0: "gemini_proxy_error",
                    400: "gemini_invalid_request",
                    401: "gemini_api_key_invalid",
                    403: "gemini_api_key_invalid",
                    404: "gemini_model_unavailable",
                    429: "gemini_content_rejected" if content_rejected else "gemini_quota_exhausted",
                }.get(status, "gemini_inference_failed")
                http_status = status if 400 <= status <= 599 else 502
                self._emit_json_error(
                    handler,
                    http_status,
                    code,
                    err_msg,
                    retry_after_ms=retry_after_ms,
                    upstream_reason=upstream_reason,
                    content_rejected=content_rejected,
                )
                return "failed", code
            handler.begin_sse()
            while not cancel_event.is_set():
                chunk = (
                    proc.stdout.read1(_SSE_STREAM_READ_BYTES)
                    if hasattr(proc.stdout, "read1")
                    else proc.stdout.read(_SSE_STREAM_READ_BYTES)
                )
                if not chunk:
                    break
                handler.write_sse_chunk(self._redact_bytes(chunk, secret_bytes))
            if cancel_event.is_set():
                return "cancelled", "gemini_inference_cancelled"
            return "completed", None
        finally:
            stop_proc()
            try:
                proc.wait(timeout=3)
            except subprocess.TimeoutExpired:
                proc.kill()
                proc.wait(timeout=2)

    def _acquire_native_session(self, ctx):
        identifier = ctx["identifier"]
        egress_opts = normalize_egress_options(ctx.get("egress_options"))
        egress_key = egress_fingerprint(ctx["proxy_url"], egress_opts)
        desired_concurrency = env_concurrency(ctx["env"], self.runtime_policy)
        with self._session_lock(identifier):
            with self.lock:
                self._remember_runtime_proxy(ctx["env"], ctx["proxy_url"], egress_opts)
                existing = self.native_sessions.get(identifier)
                if (
                    existing is not None
                    and getattr(existing, "max_concurrency", 1) == desired_concurrency
                    and secrets.compare_digest(_session_egress_key(existing), egress_key)
                    and existing.is_alive()
                    and not existing.is_severely_unhealthy()
                ):
                    existing.last_used = time.monotonic()
                    return existing
                if existing is not None:
                    self.stop_native_session(identifier)
            session = NativeSession(
                self,
                ctx["env"],
                ctx["proxy_url"],
                ctx["auth"],
                ctx["model"],
                **({"egress_options": egress_opts} if egress_opts else {}),
            )
            with self.lock:
                self.native_sessions[identifier] = session
                getattr(self, "_warm_backoff", {}).pop(identifier, None)
            return session

    def _stream_native_infer(self, ctx, handler):
        identifier = ctx["identifier"]
        cancel_event = ctx["entry"]["cancel_event"]
        creds = tuple(
            v.encode("utf-8")
            for v in (ctx["auth"][0] if ctx["auth"] else ())
            if isinstance(v, str) and v
        )
        native_mod = native_module()
        gateway_policy = ctx.get("gateway_policy")
        shard = None
        shard_id = None
        if self._use_sharded_daemon():
            shard, shard_id = self._acquire_shard_for_account(ctx)
        if shard is not None:
            conn = None
            had_error = False
            stream_started = False
            shard_turn_handle = {
                "lock": threading.Lock(),
                "cancel_io_lock": threading.Lock(),
                "request_id": ctx["request_id"],
                "conn": None,
                "cancel_event": cancel_event,
                "cancelled_ids": set(),
            }

            def stop_shard_turn():
                with shard_turn_handle["cancel_io_lock"]:
                    with shard_turn_handle["lock"]:
                        req_id = shard_turn_handle["request_id"]
                        target_conn = conn or shard_turn_handle.get("conn")
                        do_cancel = req_id not in shard_turn_handle["cancelled_ids"]
                    if do_cancel and shard.cancel_turn(identifier, req_id):
                        with shard_turn_handle["lock"]:
                            shard_turn_handle["cancelled_ids"].add(req_id)
                if target_conn is not None:
                    try:
                        if hasattr(target_conn, "abort"):
                            target_conn.abort()
                        else:
                            target_conn.close()
                    except OSError:
                        pass

            ctx["entry"]["cancel_fn"] = stop_shard_turn
            try:
                shard_kwargs = {
                    "model": ctx["model"],
                    "gateway_policy": gateway_policy,
                }
                if getattr(shard, "_supports_turn_handle", False):
                    shard_kwargs["turn_handle"] = shard_turn_handle
                if ctx.get("restart_resume") is True:
                    shard_kwargs["restart_resume"] = True
                if ctx.get("wire_protocol") is not None:
                    shard_kwargs["wire_protocol"] = ctx["wire_protocol"]
                if ctx.get("provider_result") is True:
                    shard_kwargs["provider_result"] = True
                if ctx.get("session_reset") is True:
                    shard_kwargs["session_reset"] = True
                if ctx.get("conversation_id") is not None:
                    shard_kwargs["conversation_id"] = ctx["conversation_id"]
                conn, response = shard.open_stream(
                    identifier,
                    ctx["request_id"],
                    ctx["native_body"],
                    **shard_kwargs,
                )
                if shard_id:
                    with self.lock:
                        self._clear_shard_fault(shard_id)
                stream_started = True
                handler.begin_sse()
                while not cancel_event.is_set():
                    chunk = response.read1(_SSE_STREAM_READ_BYTES)
                    if not chunk:
                        break
                    handler.write_sse_chunk(self._redact_bytes(chunk, creds))
                if cancel_event.is_set():
                    had_error = True
                    return "cancelled", "gemini_inference_cancelled"
                return "completed", None
            except native_mod.NativeFailure as error:
                if cancel_event.is_set() and error.code == "gemini_inference_cancelled":
                    if not stream_started:
                        self._emit_json_error(handler, 499, error.code, error.message)
                    return "cancelled", error.code
                had_error = (
                    error.code
                    not in (
                        "gemini_unsupported_turn",
                        "gemini_invalid_request",
                        "gemini_invalid_model",
                        "gemini_inference_output_limit",
                        "gemini_inference_cancelled",
                    )
                    and getattr(error, "status", None) not in (400, 413, 422, 499)
                )
                if (
                    not stream_started
                    and error.status == 503
                    and error.code
                    in (
                        "gemini_native_worker_unavailable",
                        "gemini_native_bridge_timeout",
                    )
                    and self.runtime_policy.get("daemon_fault_isolation", True)
                    and (not shard.is_alive() or shard.is_severely_unhealthy())
                ):
                    pass
                else:
                    status = error.status or 502
                    self._emit_json_error(
                        handler,
                        status,
                        error.code,
                        error.message,
                        retry_after_ms=error.retry_after_ms,
                        upstream_reason=getattr(error, "upstream_reason", None),
                        content_rejected=getattr(error, "content_rejected", False),
                        worker_code=getattr(error, "worker_code", None),
                        retryable=getattr(error, "retryable", None),
                        failoverable=getattr(error, "failoverable", None),
                        upstream_status=getattr(error, "upstream_status", None),
                        limit=getattr(error, "limit", None),
                        actual=getattr(error, "actual", None),
                    )
                    return "failed", error.code
            except (BrokenPipeError, ConnectionResetError):
                if cancel_event.is_set():
                    if not stream_started:
                        self._emit_json_error(handler, 499, "gemini_inference_cancelled", None)
                    return "cancelled", "gemini_inference_cancelled"
                had_error = True
                stop_shard_turn()
                raise
            except (OSError, TimeoutError, HTTPException):
                if cancel_event.is_set():
                    if not stream_started:
                        self._emit_json_error(handler, 499, "gemini_inference_cancelled", None)
                    return "cancelled", "gemini_inference_cancelled"
                had_error = True
                if (
                    not stream_started
                    and self.runtime_policy.get("daemon_fault_isolation", True)
                    and (not shard.is_alive() or shard.is_severely_unhealthy())
                ):
                    pass
                else:
                    handler.send_json_error(502, "gemini_inference_failed")
                    return "failed", "gemini_inference_failed"
            finally:
                if conn is not None:
                    conn.close()
                unhealthy = not shard.is_alive()
                if not unhealthy and had_error:
                    shard.health(timeout=0.5)
                    unhealthy = shard.is_severely_unhealthy()
                if unhealthy and shard_id:
                    with self.lock:
                        if self.daemon_shards.get(shard_id) is shard:
                            self._stop_shard(shard_id)
                            self._record_shard_fault(shard_id)

        session = self._acquire_native_session(ctx)
        conn = None
        had_error = False
        stream_started = False
        session_turn_handle = {
            "lock": threading.Lock(),
            "cancel_io_lock": threading.Lock(),
            "request_id": ctx["request_id"],
            "conn": None,
            "cancel_event": cancel_event,
            "cancelled_ids": set(),
        }

        def stop_native():
            with session_turn_handle["cancel_io_lock"]:
                with session_turn_handle["lock"]:
                    req_id = session_turn_handle["request_id"]
                    target_conn = conn or session_turn_handle.get("conn")
                    do_cancel = req_id not in session_turn_handle["cancelled_ids"]
                if do_cancel and session.cancel_turn(req_id):
                    with session_turn_handle["lock"]:
                        session_turn_handle["cancelled_ids"].add(req_id)
            if target_conn is not None:
                try:
                    if hasattr(target_conn, "abort"):
                        target_conn.abort()
                    else:
                        target_conn.close()
                except OSError:
                    pass

        ctx["entry"]["cancel_fn"] = stop_native
        try:
            session_kwargs = {
                "model": ctx["model"],
                "gateway_policy": gateway_policy,
            }
            if getattr(session, "_supports_turn_handle", False):
                session_kwargs["turn_handle"] = session_turn_handle
            if ctx.get("restart_resume") is True:
                session_kwargs["restart_resume"] = True
            if ctx.get("wire_protocol") is not None:
                session_kwargs["wire_protocol"] = ctx["wire_protocol"]
            if ctx.get("provider_result") is True:
                session_kwargs["provider_result"] = True
            if ctx.get("session_reset") is True:
                session_kwargs["session_reset"] = True
            if ctx.get("conversation_id") is not None:
                session_kwargs["conversation_id"] = ctx["conversation_id"]
            conn, response = session.open_stream(
                ctx["request_id"],
                ctx["native_body"],
                **session_kwargs,
            )
            stream_started = True
            handler.begin_sse()
            while not cancel_event.is_set():
                chunk = response.read1(_SSE_STREAM_READ_BYTES)
                if not chunk:
                    break
                handler.write_sse_chunk(self._redact_bytes(chunk, creds))
            if cancel_event.is_set():
                had_error = True
                return "cancelled", "gemini_inference_cancelled"
            session.last_used = time.monotonic()
            if (
                session.native_diagnostic is not None
                and hasattr(session.native_diagnostic, "clear_advisory")
            ):
                session.native_diagnostic.clear_advisory()
            return "completed", None
        except native_mod.NativeFailure as error:
            if cancel_event.is_set() and error.code == "gemini_inference_cancelled":
                if not stream_started:
                    self._emit_json_error(handler, 499, error.code, error.message)
                return "cancelled", error.code
            had_error = (
                error.code
                not in (
                    "gemini_unsupported_turn",
                    "gemini_invalid_request",
                    "gemini_invalid_model",
                    "gemini_inference_output_limit",
                    "gemini_inference_cancelled",
                )
                and getattr(error, "status", None) not in (400, 413, 422, 499)
            )
            diagnostic = (
                session.native_diagnostic.poll(final=True)
                if session.native_diagnostic is not None
                else None
            )
            code = diagnostic or error.code
            raw_msg = None if diagnostic is not None else error.message
            if isinstance(raw_msg, str) and raw_msg:
                redacted_msg = self._redact_bytes(raw_msg.encode("utf-8", "replace"), creds).decode(
                    "utf-8", "replace"
                )
                safe_msg = _sanitize_host_error_detail(redacted_msg)
            else:
                safe_msg = None
            upstream_reason = None if diagnostic is not None else getattr(error, "upstream_reason", None)
            action_fields = _action_url_fields(getattr(error, "validation_url", None))
            if code in (
                "gemini_account_verification_required",
                "gemini_account_ineligible",
                "gemini_account_suspended",
            ):
                resolved_fields = self._resolve_verification_action_urls(
                    ctx.get("env") or {},
                    proxy_url=ctx.get("proxy_url"),
                    model=ctx.get("model"),
                    session=session,
                    error_code=code,
                )
                for k, v in resolved_fields.items():
                    action_fields.setdefault(k, v)
            limit = None if diagnostic is not None else getattr(error, "limit", None)
            actual = None if diagnostic is not None else getattr(error, "actual", None)
            if code in (
                "gemini_location_unsupported",
                "gemini_account_verification_required",
                "gemini_client_unsupported",
                "gemini_account_ineligible",
                "gemini_account_suspended",
            ):
                status = 403
                message = safe_msg
            else:
                status = error.status or 502
                message = safe_msg or error.message
            ctx["error_meta"] = {
                "detail": safe_msg,
                "upstream_reason": upstream_reason,
                **action_fields,
            }
            self._emit_json_error(
                handler,
                status,
                code,
                message,
                retry_after_ms=error.retry_after_ms,
                upstream_reason=upstream_reason,
                content_rejected=getattr(error, "content_rejected", False),
                worker_code=getattr(error, "worker_code", None),
                retryable=getattr(error, "retryable", None),
                failoverable=getattr(error, "failoverable", None),
                upstream_status=getattr(error, "upstream_status", None),
                validation_url=action_fields.get("validation_url"),
                appeal_url=action_fields.get("appeal_url"),
                limit=limit,
                actual=actual,
            )
            return "failed", code
        except (BrokenPipeError, ConnectionResetError):
            if cancel_event.is_set():
                if not stream_started:
                    self._emit_json_error(handler, 499, "gemini_inference_cancelled", None)
                return "cancelled", "gemini_inference_cancelled"
            had_error = True
            stop_native()
            raise
        except (OSError, TimeoutError, HTTPException):
            if cancel_event.is_set():
                if not stream_started:
                    self._emit_json_error(handler, 499, "gemini_inference_cancelled", None)
                return "cancelled", "gemini_inference_cancelled"
            had_error = True
            handler.send_json_error(502, "gemini_inference_failed")
            return "failed", "gemini_inference_failed"
        finally:
            if conn is not None:
                conn.close()
            diag_code = None
            unhealthy = not session.is_alive()
            if not unhealthy:
                diag_code = session_diagnostic(session)
                if diag_code is not None:
                    unhealthy = True
                elif had_error:
                    session.health(timeout=0.5)
                    unhealthy = session.is_severely_unhealthy()
            if unhealthy:
                with self.lock:
                    if self.native_sessions.get(identifier) is session:
                        self.stop_native_session(identifier)
                        if diag_code is None:
                            self._schedule_warm_locked(identifier, force=True)


class ThreadingUnixStreamServer(
    socketserver.ThreadingMixIn, socketserver.UnixStreamServer
):
    daemon_threads = True
    allow_reuse_address = True
    request_queue_size = 128


class ControlHandler(BaseHTTPRequestHandler):
    def setup(self):
        self.request.settimeout(2)
        self._headers_sent = False
        super().setup()

    def send_json_error(
        self,
        status,
        code=None,
        message=None,
        retry_after_ms=None,
        upstream_reason=None,
        content_rejected=False,
        worker_code=None,
        retryable=None,
        failoverable=None,
        upstream_status=None,
        validation_url=None,
        limit=None,
        actual=None,
    ):
        if self._headers_sent:
            return
        payload = {}
        if code:
            payload["code"] = code
        if message:
            payload["message"] = message
        if isinstance(upstream_reason, str) and upstream_reason:
            payload["upstream_reason"] = upstream_reason
        if content_rejected:
            payload["content_rejected"] = True
        if isinstance(worker_code, str) and worker_code.strip():
            payload["worker_code"] = worker_code.strip()
        if isinstance(retryable, bool):
            payload["retryable"] = retryable
        if isinstance(failoverable, bool):
            payload["failoverable"] = failoverable
        if type(upstream_status) is int and 400 <= upstream_status <= 599:
            payload["upstream_status"] = upstream_status
        if isinstance(validation_url, str) and validation_url.strip():
            payload["validation_url"] = validation_url.strip()
        if (
            type(limit) is int
            and type(actual) is int
            and -(2**53 - 1) <= limit <= 2**53 - 1
            and -(2**53 - 1) <= actual <= 2**53 - 1
        ):
            payload["limit"] = limit
            payload["actual"] = actual
        retry_after_sec = None
        if type(retry_after_ms) is int and retry_after_ms > 0:
            payload["retry_after_ms"] = retry_after_ms
            retry_after_sec = max(1, (retry_after_ms + 999) // 1000)
        data = json.dumps(payload).encode()
        self._headers_sent = True
        try:
            self.send_response(status)
            self.send_header("Content-Type", "application/json")
            self.send_header("Cache-Control", "no-store")
            if retry_after_sec is not None:
                self.send_header("Retry-After", str(retry_after_sec))
            self.send_header("Content-Length", str(len(data)))
            self.end_headers()
            self.wfile.write(data)
        except (BrokenPipeError, ConnectionResetError, TimeoutError):
            return

    def begin_sse(self):
        if self._headers_sent:
            return
        self._headers_sent = True
        self.send_response(200)
        self.send_header("Content-Type", "text/event-stream; charset=utf-8")
        self.send_header("Cache-Control", "no-store")
        self.send_header("Connection", "close")
        self.end_headers()

    def write_sse_chunk(self, chunk):
        if not chunk:
            return
        self.wfile.write(chunk)
        self.wfile.flush()

    def do_POST(self):
        operation = self.path[1:] if self.path.startswith("/") else self.path
        try:
            length = int(self.headers.get("Content-Length", 0))
            if operation == "infer":
                if not hasattr(self.server.host, "stream_infer"):
                    raise Failure(404)
                self.request.settimeout(300)
                if length < 1 or length > MAX_INFER_BODY:
                    raise Failure(413 if length > MAX_INFER_BODY else 400)
                body = json.loads(self.rfile.read(length))
                if not isinstance(body, dict):
                    raise Failure(400)
                self.server.host.stream_infer(body, self)
                return
            if length < 1 or length > (
                131072
                if operation in ("create", "authorize-rt", "proxy-bind", "fingerprint-reset", "telemetry-set", "test-chat")
                else 16384
                if operation == "license-activate"
                else 8192
            ):
                raise Failure(400)
            if operation not in {
                "list",
                "redeem",
                "get",
                "credential-json",
                "create",
                "authorize-rt",
                "refresh",
                "clear-eligibility",
                "token-refresh",
                "disable",
                "enable",
                "delete",
                "logout",
                "terminal-start",
                "terminal-io",
                "terminal-stop",
                "install-payload",
                "ensure-payload",
                "maintenance-status",
                "maintenance-quiesce",
                "maintenance-drain",
                "maintenance-interrupt",
                "maintenance-sandbox",
                "proxy-probe",
                "proxy-bind",
                "fingerprint-reset",
                "telemetry-set",
                "concurrency-set",
                "models",
                "usage-probe",
                "test-chat",
                "test-chat-status",
                "test-chat-cancel",
                "infer-cancel",
                "infer-target",
                "infer-admit",
                "warm",
                "apply-policy",
                "daemon-status",
                "daemon-action",
                "license-machine-code",
                "license-activate",
                "license-status",
                "license-release-candidate",
                "license-clear",
                "onboarding-get",
                "onboarding-reset",
                "onboarding-step",
                "resolve-validation-url",
            }:
                raise Failure(404)
            if operation == "onboarding-step":
                # init / agy models / one real turn run within the request.
                self.request.settimeout(180)
            body = json.loads(self.rfile.read(length))
            if not isinstance(body, dict):
                raise Failure(400)
            if operation in (
                "install-payload",
                "maintenance-status",
                "maintenance-quiesce",
                "maintenance-drain",
                "maintenance-interrupt",
                "maintenance-sandbox",
            ):
                _, uid, _ = struct.unpack(
                    "3i",
                    self.request.getsockopt(
                        socket.SOL_SOCKET, socket.SO_PEERCRED, struct.calcsize("3i")
                    ),
                )
                if uid != 0:
                    raise Failure(403)
                if operation == "maintenance-sandbox":
                    if body and (
                        set(body) != {"force"} or type(body["force"]) is not bool
                    ):
                        raise Failure(400)
                elif operation == "maintenance-drain":
                    if body and (
                        set(body) != {"active"} or type(body["active"]) is not bool
                    ):
                        raise Failure(400)
                elif body:
                    raise Failure(400)
            status, payload = 200, self.server.host.request(operation, body)
        except Failure as error:
            effective_code = error.code
            if effective_code and not re.fullmatch(r"[a-z0-9_]{1,80}", effective_code):
                effective_code = "gemini_inference_failed"
            if (
                not effective_code
                and error.status == 503
                and error.stage in AUTH_FAILURE_STAGES
            ):
                effective_code = "gemini_egress_setup_failed"
            if error.status >= 500 or error.stage in AUTH_FAILURE_STAGES:
                safe_op = (
                    operation
                    if isinstance(operation, str)
                    and re.fullmatch(r"[a-z0-9_-]{1,40}", operation)
                    else "unknown"
                )
                code_text = f" code={effective_code}" if effective_code else ""
                stage_text = (
                    f" stage={error.stage}"
                    if error.stage in AUTH_FAILURE_STAGES
                    else ""
                )
                print(
                    f"Gemini host op={safe_op} failed status={error.status}{code_text}{stage_text} reason={_classify_failure_reason(error)}",
                    file=sys.stderr,
                )
            payload = {"code": effective_code} if effective_code else {}
            if error.message:
                payload["message"] = _sanitize_host_error_detail(error.message)
            if error.stage in AUTH_FAILURE_STAGES:
                payload["stage"] = error.stage
            if operation == "usage-probe":
                payload["ok"] = False
                payload["error"] = payload.get("message") or effective_code or "usage_probe_failed"
            status = error.status
        except (ValueError, TimeoutError, RecursionError):
            status, payload = 400, {}
        except (OSError, subprocess.SubprocessError):
            print("Gemini host operation failed", file=sys.stderr)
            status, payload = 503, {}
        if self._headers_sent:
            return
        data = json.dumps(payload).encode()
        self._headers_sent = True
        try:
            self.send_response(status)
            self.send_header("Content-Type", "application/json")
            self.send_header("Cache-Control", "no-store")
            if status == 503 and payload.get("code") == "gemini_maintenance_draining":
                self.send_header("Retry-After", "2")
            self.send_header("Content-Length", str(len(data)))
            self.end_headers()
            self.wfile.write(data)
        except (BrokenPipeError, ConnectionResetError, TimeoutError):
            return

    def log_message(self, *_args):
        return


def socket_identity(path):
    try:
        info = path.lstat()
    except FileNotFoundError:
        return None
    if not stat.S_ISSOCK(info.st_mode) or info.st_uid != 0:
        raise RuntimeError("Gemini socket path is not an owned socket")
    return info.st_dev, info.st_ino


def remove_stale_socket(path):
    stale = socket_identity(path)
    if stale is None:
        return
    with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as client:
        client.settimeout(0.25)
        try:
            client.connect(str(path))
        except ConnectionRefusedError:
            if socket_identity(path) == stale:
                path.unlink()
            return
    raise RuntimeError("Gemini socket already has a listener")


def serve_control(server, stopped):
    def maintain():
        while not stopped.wait(0.25):
            started = time.monotonic()
            try:
                server.host.cleanup()
            except Exception as exc:
                print(f"Gemini host stage=cleanup error={type(exc).__name__}", file=sys.stderr)
            finally:
                log_slow_stage("cleanup", started)

    worker = threading.Thread(target=maintain, name="gemini-cleanup")
    worker.start()
    try:
        while not stopped.is_set():
            started = time.monotonic()
            server.handle_request()
            log_slow_stage("accept_interval", started, threshold=0.5)
    finally:
        stopped.set()
        worker.join()


def main():
    parser = argparse.ArgumentParser()
    for name in ("state", "payload", "public-key", "egress", "socket"):
        parser.add_argument(f"--{name}", type=Path, required=True)
    parser.add_argument("--payload-source", type=Path)
    parser.add_argument("--default-public-key", type=Path)
    parser.add_argument("--default-release-verifier", type=Path)
    parser.add_argument("--release-verifier", type=Path)
    parser.add_argument("--crag-host-dir", type=Path)
    parser.add_argument("--gateway-group", required=True)
    parser.add_argument("--uid-base", type=int, required=True)
    args = parser.parse_args()
    if (args.default_public_key is None) != (args.default_release_verifier is None):
        parser.error(
            "--default-public-key and --default-release-verifier must be used together"
        )
    if os.geteuid() != 0 or not 1024 <= args.uid_base <= 65534 - MAX_NETNS_SLOTS:
        raise SystemExit("Gemini host setup requires root and a dedicated UID range")
    os.umask(0o077)
    for uid in range(args.uid_base, args.uid_base + MAX_NETNS_SLOTS + 1):
        try:
            pwd.getpwuid(uid)
        except KeyError:
            continue
        raise SystemExit("Gemini UID range overlaps a host user")
    if any(
        args.uid_base <= account.gr_gid <= args.uid_base + MAX_NETNS_SLOTS
        for account in grp.getgrall()
    ):
        raise SystemExit("Gemini GID range overlaps a host group")
    if not args.state.is_absolute():
        raise SystemExit("Gemini host paths must be absolute")
    check_root_owned(args.state.parent)
    args.state.mkdir(mode=0o711, exist_ok=True)
    installer_script = ROOT / "legacy/scripts/install-gemini-payload.mjs"
    if not installer_script.exists():
        installer_script = ROOT / "scripts/install-gemini-payload.mjs"
    payload_module = ROOT / "legacy/node/src/lib/gemini/payload.mjs"
    if not payload_module.exists():
        payload_module = ROOT / "src/lib/gemini/payload.mjs"
    for entry in (
        ROOT,
        Path(__file__),
        ROOT / "scripts/gemini-host-egress.sh",
        installer_script,
        ROOT / "scripts/gemini_host_account.py",
        INFERENCE_MODULE,
        NATIVE_MODULE,
        payload_module,
        args.state,
        args.socket.parent,
    ):
        if not entry.is_absolute():
            raise SystemExit("Gemini host paths must be absolute")
        check_root_owned(entry)
    args.state.chmod(0o711)
    for entry in (
        args.payload,
        args.public_key,
        args.egress,
        args.payload_source,
        args.default_public_key,
        args.default_release_verifier,
        args.release_verifier,
        args.crag_host_dir,
    ):
        if entry is not None and not entry.is_absolute():
            raise SystemExit("Gemini host paths must be absolute")
    lock = os.open(
        args.state / "service.lock", os.O_CREAT | os.O_RDWR | os.O_NOFOLLOW, 0o600
    )
    fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
    remove_stale_socket(args.socket)
    host = Host(args)
    bound = None
    stop = threading.Event()

    def shutdown(*_args):
        stop.set()

    signal.signal(signal.SIGTERM, shutdown)
    signal.signal(signal.SIGINT, shutdown)
    try:
        with ThreadingUnixStreamServer(str(args.socket), ControlHandler) as server:
            bound = socket_identity(args.socket)
            os.chown(args.socket, 0, grp.getgrnam(args.gateway_group).gr_gid)
            args.socket.chmod(0o660)
            server.host = host
            server.timeout = 0.25
            notify_socket = os.environ.get("NOTIFY_SOCKET")
            if notify_socket:
                address = (
                    "\0" + notify_socket[1:]
                    if notify_socket.startswith("@")
                    else notify_socket
                )
                with socket.socket(socket.AF_UNIX, socket.SOCK_DGRAM) as notify:
                    notify.sendto(b"READY=1", address)
            serve_control(server, stop)
    finally:
        try:
            host.close()
        finally:
            if bound is not None and socket_identity(args.socket) == bound:
                args.socket.unlink()
            os.close(lock)


if __name__ == "__main__":
    try:
        main()
    except (OSError, RuntimeError, subprocess.SubprocessError):
        raise SystemExit("Gemini host failed to start or lost its managed runtime")
