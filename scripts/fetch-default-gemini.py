#!/usr/bin/env python3
"""Stage the pinned Linux amd64 Gemini payload without touching the installed payload."""

import argparse
import fcntl
import hashlib
import http.client
import json
import os
import platform
import re
import stat
import subprocess
import sys
import tarfile
import tempfile
import time
from pathlib import Path
from urllib.error import HTTPError, URLError
from urllib.parse import urlsplit
from urllib.request import HTTPRedirectHandler, Request, build_opener

_SCRIPT_DIR = Path(__file__).resolve().parent
if str(_SCRIPT_DIR) not in sys.path:
    sys.path.insert(0, str(_SCRIPT_DIR))

from gemini_agy_patch import (
    AGY_DEFAULT_VERSION,
    AGY_SUPPORTED,
    PayloadError,
    agy_version_ge,
    agy_version_satisfies_policy,
    b64url_decode_strict,
    classify_agy,
    ed25519_public_bytes,
    ed25519_verify,
    file_sha256,
    matches_payload_member,
    patch_agy as apply_agy_eligibility_patch,
    pin_requires_patch,
    resolve_payload_agy_policy,
    resolve_payload_agy_requirement,
    signed_agy_member,
    verify_gemini_payload,
)

DEFAULT_BROKER_URL = "https://dl.vm2api.org"
DEFAULT_TOKEN_FILE = Path("/etc/vm2api/artifact-download.token")
ARTIFACT_USER_AGENT = "vm2api-artifact-client/1.0"
ARTIFACT_TOKEN_PATTERN = re.compile(r"\A[\x21-\x7e]{8,2048}\Z")
RELEASE_BASE = f"{DEFAULT_BROKER_URL}/v1/download/craggemini/linux-amd64"
# The pinned tag is the single source of truth for which release to fetch, and the
# version is read back out of it. A constant here was a second source that had to be
# bumped in lockstep with deploy/payload.json, and it drifted: the manifest moved to
# 0.4.1, 0.4.2 and 0.4.3 while this still said 0.3.0, so read_pins rejected the very
# manifest it ships with and nothing could be prepared (#1677).
# The shape is enforced because the tag now comes from a file and is interpolated
# into a download URL: no path segments, no traversal, no scheme smuggling.
TAG_PATTERN = re.compile(r"\Apayload-\d{4}\.\d{2}\.\d{2}-gemini-(\d+\.\d+\.\d+(?:-rc\.\d+)?)\Z")
NATIVE_ASSETS = (
    "craggemini",
    "craggemini.payload.enc",
    "libagy_bridge.so",
    "crag-license-public.pem",
    "manifest.json",
)
REMOTE_MEMBER_ASSETS = (
    "craggemini",
    "craggemini.payload.enc",
    "libagy_bridge.so",
)
AGY_VERSION_PATTERN = re.compile(r"\A\d+\.\d+\.\d+(?:-[a-zA-Z0-9._-]+)?\Z")
ALLOWED_DOWNLOAD_HOSTS = frozenset(
    {
        "dl.vm2api.org",
        "storage.googleapis.com",
    }
)
CHUNK_SIZE = 1024 * 1024
MAX_MEMBER_SIZE = 512 * 1024 * 1024  # Same limit as the signed-payload verifier.
MAX_MANIFEST_SIZE = 65536
DOWNLOAD_ATTEMPTS = 3
DOWNLOAD_RETRY_DELAYS = (1.0, 2.0)
RETRYABLE_HTTP_STATUSES = frozenset({408, 429, 500, 502, 503, 504})


def _is_retryable_download_error(error):
    if isinstance(error, HTTPError):
        return error.code in RETRYABLE_HTTP_STATUSES
    if isinstance(error, (URLError, http.client.HTTPException, TimeoutError, ConnectionError)):
        return True
    if isinstance(error, OSError):
        return True
    if isinstance(error, ValueError):
        # A truncated transfer from a dropped connection is worth retrying; digest/size
        # mismatches are deterministic integrity failures and must not be retried.
        return "truncated download" in str(error)
    return False


def _retry_sleep(attempt):
    if attempt < len(DOWNLOAD_RETRY_DELAYS):
        time.sleep(DOWNLOAD_RETRY_DELAYS[attempt])


def normalize_broker_url(raw=None):
    text = (
        raw
        if raw is not None
        else os.environ.get("VM2API_ARTIFACT_BROKER_URL") or DEFAULT_BROKER_URL
    ).strip()
    parsed = urlsplit(text)
    is_loopback = parsed.scheme == "http" and parsed.hostname == "127.0.0.1" and parsed.port is not None
    if (
        (parsed.scheme != "https" and not is_loopback)
        or not parsed.hostname
        or parsed.username
        or parsed.password
        or parsed.query
        or parsed.fragment
    ):
        raise ValueError(f"invalid artifact broker URL: {text!r}")
    path = parsed.path.rstrip("/")
    return f"{parsed.scheme}://{parsed.netloc}{path}"


def release_base_for(broker_url=None):
    return f"{normalize_broker_url(broker_url)}/v1/download/craggemini/linux-amd64"


def parse_artifact_token_text(raw):
    found = ""
    for line in str(raw or "").splitlines():
        trimmed = line.strip()
        if not trimmed or trimmed.startswith("#"):
            continue
        match = re.fullmatch(r"(?:export\s+)?VM2API_ARTIFACT_TOKEN\s*=\s*(.+)", trimmed)
        if match:
            val = match.group(1).strip()
            if len(val) >= 2 and val[0] == val[-1] and val[0] in ("'", '"'):
                val = val[1:-1].strip()
            found = val
            break
        if "=" not in trimmed:
            found = trimmed
            break
    if not found or not ARTIFACT_TOKEN_PATTERN.fullmatch(found):
        raise ValueError("invalid artifact download token format")
    return found


def _parse_broker_url_from_token_text(raw):
    for line in str(raw or "").splitlines():
        trimmed = line.strip()
        if not trimmed or trimmed.startswith("#"):
            continue
        match = re.fullmatch(r"(?:export\s+)?VM2API_ARTIFACT_BROKER_URL\s*=\s*(.+)", trimmed)
        if match:
            val = match.group(1).strip()
            if len(val) >= 2 and val[0] == val[-1] and val[0] in ("'", '"'):
                val = val[1:-1].strip()
            return normalize_broker_url(val)
    return None


def read_artifact_token_file(path, *, required=True):
    target = Path(path)
    try:
        fd = os.open(target, os.O_RDONLY | os.O_NOFOLLOW)
    except FileNotFoundError:
        if required:
            raise ValueError(f"artifact download token file not found: {target}") from None
        return None, None
    try:
        info = os.fstat(fd)
        if not stat.S_ISREG(info.st_mode):
            raise ValueError(f"artifact download token must be a regular file: {target}")
        if info.st_uid not in (0, os.geteuid()):
            raise ValueError(f"artifact download token has untrusted owner: {target}")
        if info.st_mode & 0o077:
            raise ValueError(
                f"artifact download token must have mode 0600 (no group/other access): {target}"
            )
        if info.st_size > 8192:
            raise ValueError(f"artifact download token file too large: {target}")
        with os.fdopen(fd, "r", encoding="utf-8") as handle:
            fd = -1
            content = handle.read()
    finally:
        if fd >= 0:
            os.close(fd)
    return parse_artifact_token_text(content), _parse_broker_url_from_token_text(content)


def resolve_artifact_auth(*, broker_url=None, token_file=None, auth_token=None):
    resolved_broker = broker_url
    if auth_token is not None and str(auth_token).strip():
        token = parse_artifact_token_text(auth_token)
    elif os.environ.get("VM2API_ARTIFACT_TOKEN", "").strip():
        token = parse_artifact_token_text(os.environ["VM2API_ARTIFACT_TOKEN"])
    elif token_file is not None:
        token, file_broker = read_artifact_token_file(token_file, required=True)
        if resolved_broker is None and file_broker:
            resolved_broker = file_broker
    elif os.environ.get("VM2API_ARTIFACT_TOKEN_FILE", "").strip():
        token, file_broker = read_artifact_token_file(
            os.environ["VM2API_ARTIFACT_TOKEN_FILE"].strip(), required=True
        )
        if resolved_broker is None and file_broker:
            resolved_broker = file_broker
    else:
        token, file_broker = read_artifact_token_file(DEFAULT_TOKEN_FILE, required=False)
        if resolved_broker is None and file_broker:
            resolved_broker = file_broker
    return normalize_broker_url(resolved_broker), token


class PurchaseRequired(RuntimeError):
    pass


DEFAULT_AUTHORITY_URL = "https://www.vm2api.org/gemini"
_GRANT_DOMAIN = b"CRAGD1\x00"
_GRANT_CLAIMS = {"arch", "channels", "exp", "host_id", "iat", "jti", "product", "v"}


class _NoRedirects(HTTPRedirectHandler):
    def redirect_request(self, *_args):
        return None


def _authority_url():
    value = (
        (os.environ.get("KIN_CRAG_GEMINI_AUTHORITY_URL") or DEFAULT_AUTHORITY_URL)
        .strip()
        .rstrip("/")
    )
    if value != DEFAULT_AUTHORITY_URL and not (
        re.fullmatch(r"https://[A-Za-z0-9.-]+(?::[1-9][0-9]{0,4})?(?:/[A-Za-z0-9_-]+)*", value)
        or re.fullmatch(r"http://127\.0\.0\.1:[1-9][0-9]{0,4}(?:/[A-Za-z0-9_-]+)*", value)
    ):
        raise RuntimeError("artifact_authority_unconfigured")
    return value


def _check_credential_parents(directory, owner_uid):
    trusted = (0, owner_uid, os.geteuid())
    for current in (directory, *directory.parents):
        info = current.lstat()
        sticky_root = info.st_uid == 0 and info.st_mode & stat.S_ISVTX
        if (
            not stat.S_ISDIR(info.st_mode)
            or info.st_uid not in trusted
            or (info.st_mode & 0o022 and not sticky_root)
        ):
            raise RuntimeError("artifact_credential_invalid")


def _read_credential_file(path, limit, owner_uid, *, private=False):
    fd = os.open(path, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK)
    with os.fdopen(fd, "rb") as handle:
        info = os.fstat(handle.fileno())
        if (
            not stat.S_ISREG(info.st_mode)
            or not 0 < info.st_size <= limit
            or info.st_uid not in (0, owner_uid, os.geteuid())
            or (private and info.st_uid != owner_uid)
            or info.st_mode & (0o077 if private else 0o022)
        ):
            raise RuntimeError("artifact_credential_invalid")
        raw = handle.read(limit + 1)
    if len(raw) != info.st_size:
        raise RuntimeError("artifact_credential_invalid")
    return raw.decode("utf-8")


def _read_host_subscription(subscription_dir):
    directory = Path(os.path.abspath(subscription_dir))
    try:
        owner = directory.lstat().st_uid
        _check_credential_parents(directory / "public", owner)
        _check_credential_parents(directory / "private", owner)
        host_id = _read_credential_file(directory / "public/host_id", 128, owner).strip()
        credential = _read_credential_file(
            directory / "private/credential", 128, owner, private=True
        ).strip()
    except FileNotFoundError:
        raise PurchaseRequired(
            "gemini_purchase_required: purchase or redeem a host subscription before downloading"
        ) from None
    if not re.fullmatch(r"[a-f0-9]{64}", host_id) or not re.fullmatch(
        r"[A-Za-z0-9_-]{43}", credential
    ):
        raise RuntimeError("artifact_credential_invalid")
    try:
        b64url_decode_strict(credential, 32)
    except PayloadError:
        raise RuntimeError("artifact_credential_invalid") from None
    return host_id, credential


def _grant_issuer(manifest):
    """The issuer key the release manifest pins for download grants."""
    owner = os.geteuid()
    descriptor = json.loads(_read_credential_file(Path(manifest), 256 * 1024, owner))
    pin = descriptor.get("geminiPublicKeyPin") or {}
    default = descriptor.get("geminiDefaultLinuxAmd64") or {}
    auth = pin if pin.get("issuer_public_key_pem") else default
    pem = auth.get("issuer_public_key_pem")
    if not isinstance(pem, str):
        raise RuntimeError("artifact_authority_unconfigured")
    key = ed25519_public_bytes(pem)
    pinned = (pin.get("crag-license-public.pem") or {}).get("sha256") or (
        (default.get("assets") or {}).get("crag-license-public.pem") or {}
    ).get("sha256")
    if hashlib.sha256(key).hexdigest() != auth.get("issuer_public_key_id") or (
        pinned and hashlib.sha256(pem.encode()).hexdigest() != pinned
    ):
        raise RuntimeError("artifact_authority_unconfigured")
    return key


def _checked_grant(data, *, host_id, public_key, broker_url, now):
    invalid = RuntimeError("invalid artifact download grant")
    if (
        not isinstance(data, dict)
        or not isinstance(data.get("grant"), str)
        or len(data["grant"]) > 2048
        or data.get("broker_url") != broker_url
    ):
        raise invalid
    parts = data["grant"].split(".")
    if len(parts) != 3 or parts[0] != "CRAGD1":
        raise invalid
    try:
        raw = b64url_decode_strict(parts[1])
        signature = b64url_decode_strict(parts[2])
    except PayloadError:
        raise invalid from None
    if not ed25519_verify(public_key, _GRANT_DOMAIN + raw, signature):
        raise invalid
    claims = json.loads(raw.decode("utf-8"))
    if (
        not isinstance(claims, dict)
        or set(claims) != _GRANT_CLAIMS
        or claims["v"] != 1
        or claims["product"] != "craggemini"
        or claims["host_id"] != host_id
        or claims["arch"] != "linux-amd64"
        or not isinstance(claims["jti"], str)
        or not re.fullmatch(r"[A-Za-z0-9_-]{8,64}", claims["jti"])
        or type(claims["iat"]) is not int
        or type(claims["exp"]) is not int
        or not 0 <= claims["iat"] <= now + 30
        or not max(now, claims["iat"]) < claims["exp"] <= claims["iat"] + 900
        or claims["channels"] != ["stable"]
        or data.get("product") != "craggemini"
        or data.get("arch") != claims["arch"]
        or data.get("jti") != claims["jti"]
        or data.get("issued_at") != claims["iat"]
        or data.get("expires_at") != claims["exp"]
    ):
        raise invalid
    return data["grant"]


def request_subscription_grant(manifest, subscription_dir, *, broker_url=None):
    expected_broker = normalize_broker_url(broker_url)
    if expected_broker != DEFAULT_BROKER_URL and not re.fullmatch(
        r"http://127\.0\.0\.1:[1-9][0-9]{0,4}", expected_broker
    ):
        raise RuntimeError("artifact_broker_url_invalid")
    host_id, credential = _read_host_subscription(subscription_dir)
    public_key = _grant_issuer(manifest)
    request = Request(
        f"{_authority_url()}/v1/host-subscriptions/artifact-grant",
        data=json.dumps({"host_id": host_id, "arch": "linux-amd64"}).encode(),
        method="POST",
        headers={
            "Authorization": f"Bearer {credential}",
            "Content-Type": "application/json",
            "Accept": "application/json",
            "User-Agent": ARTIFACT_USER_AGENT,
        },
    )
    try:
        with build_opener(_NoRedirects()).open(request, timeout=8) as response:
            body = response.read(16 * 1024 + 1)
    except HTTPError as error:
        if error.code in (401, 403, 404):
            raise PurchaseRequired(
                "gemini_purchase_required: purchase or redeem a host subscription before downloading"
            ) from None
        raise RuntimeError("artifact download grant acquisition failed") from None
    except (URLError, OSError, http.client.HTTPException):
        raise RuntimeError("artifact download grant acquisition failed") from None
    if len(body) > 16 * 1024:
        raise RuntimeError("invalid artifact download grant")
    try:
        result = json.loads(body)
    except ValueError:
        raise RuntimeError("invalid artifact download grant") from None
    if not isinstance(result, dict) or result.get("ok") is not True:
        raise RuntimeError("invalid artifact download grant")
    token = _checked_grant(
        result.get("data"),
        host_id=host_id,
        public_key=public_key,
        broker_url=expected_broker,
        now=int(time.time()),
    )
    return expected_broker, parse_artifact_token_text(token)


class HttpsRedirects(HTTPRedirectHandler):
    def __init__(self, extra_hosts=()):
        super().__init__()
        self._allowed_hosts = ALLOWED_DOWNLOAD_HOSTS | frozenset(extra_hosts)

    def redirect_request(self, req, fp, code, msg, headers, newurl):
        parsed = urlsplit(newurl)
        if (
            parsed.scheme != "https"
            or parsed.hostname not in self._allowed_hosts
            or parsed.username
            or parsed.password
            or parsed.port is not None
        ):
            raise RuntimeError("download redirected to an untrusted URL")
        redirected = super().redirect_request(req, fp, code, msg, headers, newurl)
        if redirected is not None and req is not None:
            old_parsed = urlsplit(req.full_url)
            if (old_parsed.scheme, old_parsed.netloc) != (parsed.scheme, parsed.netloc):
                redirected.remove_header("Authorization")
        return redirected


def read_pubkey_pin(manifest):
    with manifest.open(encoding="utf-8") as stream:
        data = json.load(stream)
    if not isinstance(data, dict):
        raise ValueError(f"{manifest} must be a JSON object")
    pin = None
    pub = data.get("geminiPublicKeyPin")
    if isinstance(pub, dict) and isinstance(pub.get("crag-license-public.pem"), dict):
        pin = pub["crag-license-public.pem"]
    else:
        default = data.get("geminiDefaultLinuxAmd64")
        if isinstance(default, dict) and isinstance(default.get("assets"), dict):
            pin = default["assets"].get("crag-license-public.pem")
    if (
        not isinstance(pin, dict)
        or set(pin) != {"size", "sha256"}
        or type(pin.get("size")) is not int
        or not 0 < pin["size"] <= MAX_MANIFEST_SIZE
        or not isinstance(pin.get("sha256"), str)
        or not re.fullmatch(r"[a-f0-9]{64}", pin["sha256"])
    ):
        raise ValueError(f"{manifest} has no valid Gemini public key pin")
    return pin


def _semver_key(version):
    m = re.fullmatch(r"(\d+)\.(\d+)\.(\d+)(?:-rc\.(\d+))?", str(version or ""))
    if not m:
        return (0, 0, 0, 0, 0)
    return (int(m.group(1)), int(m.group(2)), int(m.group(3)), 0 if m.group(4) else 1, int(m.group(4) or 0))


def resolve_latest_broker_tag(opener, broker_url, auth_token):
    url = f"{normalize_broker_url(broker_url)}/v1/catalog?product=craggemini&arch=linux-amd64"
    request = Request(
        url,
        headers={
            "User-Agent": ARTIFACT_USER_AGENT,
            "Accept": "application/json",
            "Authorization": f"Bearer {auth_token}",
        },
    )
    try:
        with opener.open(request, timeout=30) as response:
            if response.status != 200:
                raise RuntimeError(f"unexpected catalog HTTP status {response.status}")
            raw = response.read(512 * 1024 + 1)
            if not raw or len(raw) > 512 * 1024:
                raise ValueError("invalid broker catalog size")
    except HTTPError as error:
        if error.code in (401, 403):
            raise PurchaseRequired(
                "gemini_purchase_required: cloud download authorization rejected by artifact broker"
            ) from None
        raise RuntimeError(f"query broker catalog {url}: {_format_http_error(error)}") from error
    data = json.loads(raw.decode("utf-8"))
    if not isinstance(data, dict) or data.get("ok") is not True or not isinstance(data.get("releases"), list):
        raise ValueError("invalid broker catalog response")
    candidates = []
    for row in data["releases"]:
        if not isinstance(row, dict):
            continue
        tag = row.get("tag")
        assets = row.get("assets")
        match = TAG_PATTERN.fullmatch(tag) if isinstance(tag, str) else None
        if not match or not isinstance(assets, dict):
            continue
        if all(name in assets for name in NATIVE_ASSETS):
            candidates.append((_semver_key(match.group(1)), tag))
    if not candidates:
        raise RuntimeError("no complete CRAGGemini releases available on artifact broker")
    candidates.sort(reverse=True)
    return candidates[0][1]


def read_pins(manifest, *, broker_url=None):
    with manifest.open(encoding="utf-8") as stream:
        data = json.load(stream)
    default = data.get("geminiDefaultLinuxAmd64") if isinstance(data, dict) else None
    if not isinstance(default, dict):
        raise ValueError(
            "CRAGGemini payloads are no longer publicly distributed; "
            "use authenticated CF broker download or deploy/install.sh prepare-gemini --gemini-payload-source DIR"
        )
    tag = default.get("tag")
    match = TAG_PATTERN.fullmatch(tag) if isinstance(tag, str) else None
    if not match:
        raise ValueError(f"{manifest} has no usable Gemini release tag: {tag!r}")
    assets = default.get("assets")
    if not isinstance(assets, dict) or set(assets) != set(NATIVE_ASSETS):
        raise ValueError(f"{manifest} must pin exactly the five Gemini release assets")
    for name, pin in assets.items():
        if (
            not isinstance(pin, dict)
            or set(pin) != {"size", "sha256"}
            or type(pin.get("size")) is not int
            or not 0 < pin["size"] <= MAX_MEMBER_SIZE
            or not isinstance(pin.get("sha256"), str)
            or not re.fullmatch(r"[a-f0-9]{64}", pin["sha256"])
        ):
            raise ValueError(f"invalid size or SHA-256 pin for {name} in {manifest}")
    base = release_base_for(broker_url) if broker_url is not None else RELEASE_BASE
    return {
        "tag": tag,
        "assets": assets,
        "version": match.group(1),
        "release": f"{base}/{tag}",
    }


def copy_checked(stream, size, sha256, output=None):
    digest = hashlib.sha256()
    remaining = size
    while remaining:
        chunk = stream.read(min(CHUNK_SIZE, remaining))
        if not chunk:
            raise ValueError(f"truncated download or file (expected {size} bytes)")
        remaining -= len(chunk)
        digest.update(chunk)
        if output is not None:
            output.write(chunk)
    if stream.read(1):
        raise ValueError(f"download or file exceeds its {size}-byte pin")
    if digest.hexdigest() != sha256:
        raise ValueError("SHA-256 does not match the pin")


def _sha256_file(path):
    digest = hashlib.sha256()
    with path.open("rb") as handle:
        while chunk := handle.read(CHUNK_SIZE):
            digest.update(chunk)
    return digest.hexdigest()


def _response_header(response, name):
    headers = getattr(response, "headers", None)
    if headers is None:
        return None
    return headers.get(name)


def _build_download_request(url, *, auth_token=None, offset=0, etag=None):
    headers = {"User-Agent": ARTIFACT_USER_AGENT}
    if auth_token:
        headers["Authorization"] = f"Bearer {auth_token}"
    if offset > 0:
        headers["Range"] = f"bytes={offset}-"
        if etag:
            headers["If-Range"] = etag
    return Request(url, headers=headers)


def _format_http_error(error):
    if isinstance(error, HTTPError):
        if error.code == 401:
            return "HTTP 401 unauthorized (cloud subscription grant or artifact token required)"
        if error.code == 403:
            return "HTTP 403 forbidden (artifact grant/token revoked or lacks craggemini scope)"
        if error.code == 410:
            return "HTTP 410 gone (artifact version yanked)"
        return f"HTTP {error.code}"
    return str(error)


def download(opener, url, dest, size, sha256, *, auth_token=None):
    print(f"Fetching pinned Gemini asset: {dest.name}", flush=True)
    part = dest.with_name(f".{dest.name}.part")
    offset = 0
    etag = None
    for attempt in range(DOWNLOAD_ATTEMPTS):
        try:
            request = _build_download_request(url, auth_token=auth_token, offset=offset, etag=etag)
            with opener.open(request, timeout=60) as response:
                status = response.status
                if status not in (200, 206):
                    if status in RETRYABLE_HTTP_STATUSES and attempt + 1 < DOWNLOAD_ATTEMPTS:
                        raise http.client.HTTPException(f"retryable HTTP status {status}")
                    raise RuntimeError(f"unexpected HTTP status {status}")
                resp_etag = _response_header(response, "ETag")
                if status == 206:
                    content_range = _response_header(response, "Content-Range") or ""
                    if not content_range.startswith(f"bytes {offset}-"):
                        raise ValueError(f"unexpected Content-Range {content_range!r} for offset {offset}")
                    mode = "ab"
                else:
                    offset = 0
                    if resp_etag:
                        etag = resp_etag
                    mode = "wb"
                if resp_etag and not etag:
                    etag = resp_etag
                with part.open(mode) as output:
                    while offset < size:
                        chunk = response.read(min(CHUNK_SIZE, size - offset))
                        if not chunk:
                            raise ValueError(f"truncated download or file (expected {size} bytes)")
                        output.write(chunk)
                        offset += len(chunk)
                    if response.read(1):
                        raise ValueError(f"download or file exceeds its {size}-byte pin")
            if _sha256_file(part) != sha256:
                part.unlink(missing_ok=True)
                offset = 0
                raise ValueError("SHA-256 does not match the pin")
            part.replace(dest)
            return
        except (OSError, http.client.HTTPException, ValueError, RuntimeError) as error:
            retryable = attempt + 1 < DOWNLOAD_ATTEMPTS and _is_retryable_download_error(error)
            if not retryable:
                part.unlink(missing_ok=True)
                dest.unlink(missing_ok=True)
                raise RuntimeError(
                    f"download {dest.name} from {url}: {_format_http_error(error)}"
                ) from error
            if offset == 0 or not part.is_file():
                part.unlink(missing_ok=True)
                offset = 0
            print(
                f"Retrying pinned Gemini asset {dest.name} ({attempt + 2}/{DOWNLOAD_ATTEMPTS}): {_format_http_error(error)}",
                flush=True,
            )
            _retry_sleep(attempt)


def download_bounded(opener, url, dest, max_size, expected_sha256=None, *, auth_token=None):
    print(f"Fetching Gemini release asset: {dest.name}", flush=True)
    part = dest.with_name(f".{dest.name}.part")
    offset = 0
    etag = None
    for attempt in range(DOWNLOAD_ATTEMPTS):
        try:
            request = _build_download_request(url, auth_token=auth_token, offset=offset, etag=etag)
            with opener.open(request, timeout=60) as response:
                status = response.status
                if status not in (200, 206):
                    if status in RETRYABLE_HTTP_STATUSES and attempt + 1 < DOWNLOAD_ATTEMPTS:
                        raise http.client.HTTPException(f"retryable HTTP status {status}")
                    raise RuntimeError(f"unexpected HTTP status {status}")
                resp_etag = _response_header(response, "ETag")
                if status == 206:
                    content_range = _response_header(response, "Content-Range") or ""
                    if not content_range.startswith(f"bytes {offset}-"):
                        raise ValueError(f"unexpected Content-Range {content_range!r} for offset {offset}")
                    mode = "ab"
                else:
                    offset = 0
                    if resp_etag:
                        etag = resp_etag
                    mode = "wb"
                if resp_etag and not etag:
                    etag = resp_etag
                content_length_raw = _response_header(response, "Content-Length")
                expected_chunk = (
                    int(content_length_raw)
                    if content_length_raw is not None and content_length_raw.isdigit()
                    else None
                )
                received = 0
                with part.open(mode) as output:
                    while chunk := response.read(CHUNK_SIZE):
                        offset += len(chunk)
                        received += len(chunk)
                        if offset > max_size:
                            raise ValueError(f"download exceeds {max_size}-byte limit")
                        output.write(chunk)
                if expected_chunk is not None and received < expected_chunk:
                    raise ValueError(
                        f"truncated download or file (received {received} of {expected_chunk} bytes)"
                    )
            if offset == 0:
                raise ValueError("empty download")
            if expected_sha256 is not None and _sha256_file(part) != expected_sha256:
                part.unlink(missing_ok=True)
                offset = 0
                raise ValueError("SHA-256 does not match signed manifest")
            part.replace(dest)
            return
        except (OSError, http.client.HTTPException, ValueError, RuntimeError) as error:
            retryable = attempt + 1 < DOWNLOAD_ATTEMPTS and _is_retryable_download_error(error)
            if not retryable:
                part.unlink(missing_ok=True)
                dest.unlink(missing_ok=True)
                raise RuntimeError(
                    f"download {dest.name} from {url}: {_format_http_error(error)}"
                ) from error
            if offset == 0 or not part.is_file():
                part.unlink(missing_ok=True)
                offset = 0
            print(
                f"Retrying Gemini release asset {dest.name} ({attempt + 2}/{DOWNLOAD_ATTEMPTS}): {_format_http_error(error)}",
                flush=True,
            )
            _retry_sleep(attempt)


def _is_elf_file(path):
    try:
        with Path(path).open("rb") as fh:
            return fh.read(4) == b"\x7fELF"
    except OSError:
        return False


def detect_agy_version(agy_path):
    agy_path = Path(agy_path)
    if not agy_path.is_file() or not os.access(agy_path, os.X_OK) or not _is_elf_file(agy_path):
        return None
    try:
        res = subprocess.run(
            [str(agy_path), "--version"],
            capture_output=True,
            text=True,
            timeout=5,
            env={"PATH": "/usr/bin:/bin", "AGY_CLI_DISABLE_AUTO_UPDATE": "true"},
        )
    except (OSError, subprocess.SubprocessError):
        return None
    if res.returncode != 0:
        return None
    lines = (res.stdout or "").strip().splitlines()
    cand = lines[0].strip() if lines else ""
    return cand if AGY_VERSION_PATTERN.fullmatch(cand) else None


def download_agy_archive(opener, pin, dest):
    url = pin["url"]
    print(f"Fetching pinned agy {pin['version']}: {dest.name}", flush=True)
    for attempt in range(DOWNLOAD_ATTEMPTS):
        digest = hashlib.sha512()
        total = 0
        try:
            request = Request(url, headers={"User-Agent": "vm2api-gemini-payload"})
            with opener.open(request, timeout=60) as response, dest.open("xb") as output:
                if response.status != 200:
                    if (
                        response.status in RETRYABLE_HTTP_STATUSES
                        and attempt + 1 < DOWNLOAD_ATTEMPTS
                    ):
                        raise http.client.HTTPException(
                            f"retryable HTTP status {response.status}"
                        )
                    raise RuntimeError(f"unexpected HTTP status {response.status}")
                while chunk := response.read(CHUNK_SIZE):
                    total += len(chunk)
                    if total > MAX_MEMBER_SIZE:
                        raise ValueError(f"download exceeds {MAX_MEMBER_SIZE}-byte limit")
                    digest.update(chunk)
                    output.write(chunk)
            if total != pin["archive_size"]:
                raise ValueError("agy archive size does not match pin")
            if digest.hexdigest() != pin["archive_sha512"]:
                raise ValueError("agy archive SHA-512 does not match pin")
            return
        except (OSError, http.client.HTTPException, ValueError, RuntimeError) as error:
            dest.unlink(missing_ok=True)
            if attempt + 1 < DOWNLOAD_ATTEMPTS and _is_retryable_download_error(error):
                print(
                    f"Retrying agy archive download ({attempt + 2}/{DOWNLOAD_ATTEMPTS}): {error}",
                    flush=True,
                )
                _retry_sleep(attempt)
                continue
            raise RuntimeError(f"download agy {pin['version']} from {url}: {error}") from error


def _read_payload_manifest(path, *, strict=True):
    if path is None:
        return None
    target = Path(path)
    try:
        fd = os.open(target, os.O_RDONLY | os.O_NOFOLLOW)
    except FileNotFoundError:
        if strict:
            raise ValueError(f"payload manifest not found: {target}") from None
        return None
    try:
        info = os.fstat(fd)
        if not stat.S_ISREG(info.st_mode) or not 0 < info.st_size <= MAX_MANIFEST_SIZE:
            raise ValueError(f"invalid payload manifest file: {target}")
        with os.fdopen(fd, "r", encoding="utf-8") as stream:
            fd = -1
            data = json.load(stream)
    except (OSError, UnicodeDecodeError, ValueError) as error:
        if strict:
            raise ValueError(f"invalid payload manifest {target}: {error}") from error
        return None
    finally:
        if fd >= 0:
            os.close(fd)
    if not isinstance(data, dict):
        if strict:
            raise ValueError(f"payload manifest must be a JSON object: {target}")
        return None
    return data


def _resolve_agy_plan(payload_manifest=None, explicit_version=None):
    policy = resolve_payload_agy_policy(
        payload_manifest,
        supported=AGY_SUPPORTED,
        default_version=AGY_DEFAULT_VERSION,
    )
    min_version = policy["min_version"]
    max_version = policy["max_version"]
    target_version = policy["target_version"]
    member = policy["signed_member"]
    if member is not None:
        if explicit_version is not None and explicit_version != target_version:
            raise ValueError(f"signed Gemini payload requires its bundled agy {target_version}")
        return policy, target_version, target_version, member
    if explicit_version is not None:
        if explicit_version not in AGY_SUPPORTED:
            raise ValueError(f"unsupported agy version: {explicit_version!r}")
        if min_version is not None and agy_version_ge(explicit_version, min_version) is not True:
            raise ValueError(
                f"requested agy version {explicit_version} is below payload min_agy_version {min_version}"
            )
        if not agy_version_satisfies_policy(explicit_version, policy, strict_target=False):
            ceiling = max_version or target_version
            raise ValueError(
                f"requested agy version {explicit_version} is not compatible with payload "
                f"(supported up to {ceiling})"
            )
        return policy, explicit_version, explicit_version, None
    expected_version = target_version if policy["require_target"] else None
    return policy, expected_version, target_version, None


def ensure_agy_patched(agy_path):
    agy_path = Path(agy_path)
    status = classify_agy(agy_path)
    if status["supported"] and not pin_requires_patch(AGY_SUPPORTED[status["version"]]):
        print(
            f"Verified stock Antigravity CLI {status['version']} (unmodified): {agy_path.name}",
            flush=True,
        )
        return {"changed": False, "state": "stock", "version": status["version"]}
    if not _is_elf_file(agy_path):
        return {"changed": False, "state": "skipped"}
    result = apply_agy_eligibility_patch(agy_path, create_backup=False)
    verb = "Applied" if result["changed"] else "Verified"
    print(
        f"{verb} Antigravity CLI eligibility patch: {agy_path.name} @ 0x{result['offset']:x}",
        flush=True,
    )
    return result


def reuse_verified_agy(
    source_path,
    dest,
    *,
    expected_version=None,
    min_version=None,
    policy=None,
    signed_member=None,
):
    if source_path is None:
        return False
    try:
        fd = os.open(source_path, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK)
    except OSError:
        return False
    total = 0
    digest = hashlib.sha256()
    try:
        info = os.fstat(fd)
        if (
            not stat.S_ISREG(info.st_mode)
            or info.st_uid != os.geteuid()
            or info.st_mode & 0o022
            or not 0 < info.st_size <= MAX_MEMBER_SIZE
        ):
            return False
        with os.fdopen(fd, "rb", closefd=False) as source, dest.open("xb") as output:
            while chunk := source.read(CHUNK_SIZE):
                total += len(chunk)
                if total > MAX_MEMBER_SIZE:
                    raise ValueError("agy exceeds size limit")
                digest.update(chunk)
                output.write(chunk)
        if signed_member is not None:
            if not matches_payload_member(signed_member, digest.hexdigest(), total):
                raise ValueError("copied agy does not match signed manifest SHA-256 or size")
            return True
        status = classify_agy(dest, sha256=digest.hexdigest())
        if (
            status["supported"]
            and (expected_version is None or status["version"] == expected_version)
            and (min_version is None or agy_version_ge(status["version"], min_version) is True)
            and (
                policy is None
                or agy_version_satisfies_policy(status["version"], policy, strict_target=False)
            )
        ):
            return True
        dest.unlink()
        return False
    except (OSError, ValueError):
        dest.unlink(missing_ok=True)
        return False
    finally:
        os.close(fd)


def install_pinned_agy(dest, version=None, *, archive=None, opener=None, patch_agy=ensure_agy_patched):
    version = AGY_DEFAULT_VERSION if version is None else version
    if version not in AGY_SUPPORTED:
        raise ValueError(f"unsupported agy version: {version!r}")
    pin = AGY_SUPPORTED[version]
    dest = Path(dest)
    if not dest.is_absolute() or not dest.name or ".." in dest.parts:
        raise ValueError("--dest must be an absolute file path for --agy-only")
    with tempfile.TemporaryDirectory(prefix=".agy-install-", dir=dest.parent) as staging:
        stage = Path(staging)
        staged_agy = stage / "agy"
        if archive is None:
            active_opener = opener if opener is not None else build_opener(HttpsRedirects())
            archive = stage / "cli_linux_x64.tar.gz"
            download_agy_archive(active_opener, pin, archive)
        else:
            archive = Path(archive)
            if archive.stat().st_size != pin["archive_size"]:
                raise ValueError("agy archive size does not match pin")
            digest = hashlib.sha512()
            with archive.open("rb") as stream:
                while chunk := stream.read(CHUNK_SIZE):
                    digest.update(chunk)
            if digest.hexdigest() != pin["archive_sha512"]:
                raise ValueError("agy archive SHA-512 does not match pin")
        extract_agy(archive, staged_agy)
        if file_sha256(staged_agy) != pin["unpatched_sha256"]:
            raise ValueError("unpatched agy SHA-256 does not match pin")
        if pin_requires_patch(pin):
            patch_agy(staged_agy)
            if file_sha256(staged_agy) != pin["patched_sha256"]:
                raise ValueError("patched agy SHA-256 does not match pin")
        os.chmod(staged_agy, 0o755)
        installed_ver = detect_agy_version(staged_agy)
        if installed_ver is not None and installed_ver != version:
            raise RuntimeError(
                f"extracted agy version {installed_ver!r} does not match pin {version!r}"
            )
        os.replace(staged_agy, dest)
    return version


def _prepare_agy(dest, reuse_agy, version, archive, opener, patch_agy, *, payload_manifest=None):
    policy, expected_version, install_version, signed_member = _resolve_agy_plan(
        payload_manifest, version
    )
    if reuse_verified_agy(
        reuse_agy,
        dest,
        expected_version=expected_version,
        min_version=policy["min_version"],
        policy=policy,
        signed_member=signed_member,
    ):
        if signed_member is None:
            reused = classify_agy(dest)
            if reused["supported"] and pin_requires_patch(AGY_SUPPORTED[reused["version"]]):
                patch_agy(dest)
    elif signed_member is not None:
        raise ValueError("signed Gemini payload requires its bundled agy; check SHA-256 and size")
    else:
        install_pinned_agy(
            dest, install_version, archive=archive, opener=opener, patch_agy=patch_agy
        )
    # Cached members must satisfy check_cached's private-file policy on reuse.
    os.chmod(dest, 0o700)


def _inspect_trusted_agy_candidate(path):
    if path is None:
        return None
    try:
        fd = os.open(path, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK)
    except OSError:
        return None
    try:
        info = os.fstat(fd)
        if (
            not stat.S_ISREG(info.st_mode)
            or info.st_uid != os.geteuid()
            or info.st_mode & 0o022
            or not 0 < info.st_size <= MAX_MEMBER_SIZE
        ):
            return None
        digest = hashlib.sha256()
        with os.fdopen(fd, "rb") as stream:
            fd = -1
            while chunk := stream.read(CHUNK_SIZE):
                digest.update(chunk)
        return dict(classify_agy(path, sha256=digest.hexdigest()), size=info.st_size)
    except (OSError, ValueError):
        return None
    finally:
        if fd >= 0:
            os.close(fd)


def sync_payload_agy(
    dest,
    *,
    payload_manifest=None,
    reuse_agy=None,
    version=None,
    archive=None,
    opener=None,
    patch_agy=ensure_agy_patched,
    check_only=False,
):
    """Ensure `dest` holds a verified `agy` binary satisfying `payload_manifest`."""
    dest = Path(dest)
    if not dest.is_absolute() or not dest.name or ".." in dest.parts:
        raise ValueError("--dest must be an absolute file path for --agy-only")
    manifest = (
        payload_manifest
        if isinstance(payload_manifest, dict)
        else _read_payload_manifest(payload_manifest, strict=True)
        if payload_manifest is not None
        else None
    )
    policy, expected_version, install_version, signed_member = _resolve_agy_plan(manifest, version)
    min_version = policy["min_version"]
    candidate = Path(reuse_agy) if reuse_agy is not None else dest
    status = _inspect_trusted_agy_candidate(candidate)
    if signed_member is not None:
        if not status or not matches_payload_member(signed_member, status["sha256"], status["size"]):
            raise ValueError("agy does not match signed manifest SHA-256 or size; restore the bundled agy")
        status.update(supported=True, version=install_version)
    present_version = status["version"] if status is not None else None
    acceptable = (
        status is not None
        and status["supported"]
        and (expected_version is None or status["version"] == expected_version)
        and (
            signed_member is not None
            or agy_version_satisfies_policy(status["version"], policy, strict_target=False)
        )
    )
    if acceptable:
        needs_patch = (
            signed_member is None
            and pin_requires_patch(AGY_SUPPORTED[status["version"]])
            and not status["patched"]
        )
        if check_only:
            ok = not needs_patch and status["executable"]
            return {
                "ok": ok,
                "action": "reused" if ok else "needs_patch",
                "version": status["version"],
                "previous_version": status["version"],
                "target_version": install_version,
                "min_version": min_version,
            }
        if not needs_patch:
            same_file = False
            try:
                same_file = os.path.lexists(dest) and os.path.samefile(candidate, dest)
            except OSError:
                same_file = False
            if same_file:
                if not status["executable"]:
                    os.chmod(dest, 0o755)
                return {
                    "ok": True,
                    "action": "reused",
                    "version": status["version"],
                    "previous_version": status["version"],
                    "target_version": install_version,
                    "min_version": min_version,
                }
            with tempfile.TemporaryDirectory(prefix=".agy-sync-", dir=dest.parent) as staging:
                staged_agy = Path(staging) / "agy"
                if not reuse_verified_agy(
                    candidate,
                    staged_agy,
                    expected_version=status["version"],
                    min_version=min_version,
                    signed_member=signed_member,
                ):
                    raise RuntimeError("candidate agy changed during copy")
                os.chmod(staged_agy, 0o755)
                os.replace(staged_agy, dest)
            return {
                "ok": True,
                "action": "reused",
                "version": status["version"],
                "previous_version": status["version"],
                "target_version": install_version,
                "min_version": min_version,
            }
        pin = AGY_SUPPORTED[status["version"]]
        with tempfile.TemporaryDirectory(prefix=".agy-sync-", dir=dest.parent) as staging:
            staged_agy = Path(staging) / "agy"
            if not reuse_verified_agy(
                candidate,
                staged_agy,
                expected_version=status["version"],
                min_version=min_version,
            ):
                raise RuntimeError("candidate agy changed during patch staging")
            patch_agy(staged_agy)
            if file_sha256(staged_agy) != pin["patched_sha256"]:
                raise ValueError("patched agy SHA-256 does not match pin")
            os.chmod(staged_agy, 0o755)
            os.replace(staged_agy, dest)
        return {
            "ok": True,
            "action": "patched",
            "version": status["version"],
            "previous_version": status["version"],
            "target_version": install_version,
            "min_version": min_version,
        }

    if check_only:
        return {
            "ok": False,
            "action": "needs_upgrade" if os.path.lexists(candidate) else "needs_install",
            "version": present_version,
            "previous_version": present_version,
            "target_version": install_version,
            "min_version": min_version,
        }
    installed_version = install_pinned_agy(
        dest, install_version, archive=archive, opener=opener, patch_agy=patch_agy
    )
    return {
        "ok": True,
        "action": "upgraded" if os.path.lexists(candidate) else "installed",
        "version": installed_version,
        "previous_version": present_version,
        "target_version": install_version,
        "min_version": min_version,
    }


def extract_agy(archive, output):
    with tarfile.open(archive, mode="r:gz") as tar:
        member = tar.next()
        if (
            member is None
            or member.name != "antigravity"
            or member.type not in (tarfile.REGTYPE, tarfile.AREGTYPE)
            or not 0 < member.size <= MAX_MEMBER_SIZE
        ):
            raise ValueError(
                "the Antigravity archive must contain a regular antigravity file"
            )
        # Copy only the member body and assign the local name; never use archive paths or modes.
        with tar.extractfile(member) as source, output.open("xb") as dest:
            while chunk := source.read(CHUNK_SIZE):
                dest.write(chunk)
        if tar.next() is not None:
            raise ValueError(
                "the Antigravity archive contains unexpected additional entries"
            )


def require_private(info, path, kind):
    if not kind(info.st_mode) or info.st_uid != os.geteuid() or info.st_mode & 0o077:
        raise ValueError(
            f"{path} must be owned by the installer user and have no group/other access"
        )


def check_cached(dest, assets):
    require_private(dest.lstat(), dest, stat.S_ISDIR)
    for name in (*NATIVE_ASSETS, "agy"):
        path = dest / name
        fd = os.open(path, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK)
        try:
            require_private(os.fstat(fd), path, stat.S_ISREG)
            if name in assets:
                with os.fdopen(fd, "rb", closefd=False) as stream:
                    copy_checked(stream, **assets[name])
        except ValueError as error:
            raise ValueError(f"{path}: {error}") from error
        finally:
            os.close(fd)


def verify_signed_payload(dest, version):
    public_key = (Path(dest) / "crag-license-public.pem").read_bytes()
    try:
        verified = verify_gemini_payload(dest, public_key)
    except (PayloadError, OSError, UnicodeError) as error:
        raise RuntimeError(f"signed Gemini payload verification failed: {error}") from error
    if verified != version:
        raise RuntimeError(
            f"signed Gemini payload verification failed: expected verified Gemini payload {version}"
        )


def _default_opener_for(broker_url):
    host = urlsplit(broker_url).hostname
    extra = (host,) if host else ()
    return build_opener(HttpsRedirects(extra_hosts=extra))


def prepare(
    dest,
    pins,
    *,
    reuse_agy=None,
    agy_version=None,
    agy_archive=None,
    opener=None,
    verify=verify_signed_payload,
    patch_agy=ensure_agy_patched,
    broker_url=None,
    token_file=None,
    auth_token=None,
):
    assets = pins["assets"]
    version = pins["version"]
    if not dest.is_absolute() or not dest.name or ".." in dest.parts:
        raise ValueError(
            "--dest must be an absolute directory path with a private parent"
        )
    parent_fd = os.open(dest.parent, os.O_RDONLY | os.O_NOFOLLOW | os.O_DIRECTORY)
    try:
        require_private(os.fstat(parent_fd), dest.parent, stat.S_ISDIR)
        fcntl.flock(parent_fd, fcntl.LOCK_EX)
        if os.path.lexists(dest):
            try:
                check_cached(dest, assets)
                cached_manifest = _read_payload_manifest(dest / "manifest.json", strict=False)
                policy, expected_version, install_version, signed_member = _resolve_agy_plan(
                    cached_manifest, agy_version
                )
                cached_agy = dest / "agy"
                cached_status = classify_agy(cached_agy)
                cached_ok = (
                    cached_status["supported"]
                    and (expected_version is None or cached_status["version"] == expected_version)
                    and agy_version_satisfies_policy(
                        cached_status["version"], policy, strict_target=False
                    )
                )
                if signed_member is not None:
                    sync_payload_agy(cached_agy, payload_manifest=cached_manifest, version=agy_version)
                elif cached_ok:
                    if pin_requires_patch(AGY_SUPPORTED[cached_status["version"]]):
                        patch_agy(cached_agy)
                        os.chmod(cached_agy, 0o700)
                else:
                    active_opener = (
                        opener if opener is not None else build_opener(HttpsRedirects())
                    )
                    install_pinned_agy(
                        cached_agy,
                        install_version,
                        archive=agy_archive,
                        opener=active_opener,
                        patch_agy=patch_agy,
                    )
                    os.chmod(cached_agy, 0o700)
                verify(dest, version)
            except (
                OSError,
                ValueError,
                LookupError,
                RuntimeError,
                subprocess.SubprocessError,
            ) as error:
                raise RuntimeError(
                    f"existing default cache was preserved; inspect or move {dest} before retrying: {error}"
                ) from error
            return

        resolved_broker, resolved_token = resolve_artifact_auth(
            broker_url=broker_url,
            token_file=token_file,
            auth_token=auth_token,
        )
        release_base = (
            f"{release_base_for(resolved_broker)}/{pins['tag']}"
            if (broker_url is not None or resolved_broker != DEFAULT_BROKER_URL)
            else pins["release"]
        )
        active_opener = (
            opener if opener is not None else _default_opener_for(resolved_broker)
        )
        with tempfile.TemporaryDirectory(prefix=".gemini-", dir=dest.parent) as staging:
            stage = Path(staging)
            for name in NATIVE_ASSETS:
                download(
                    active_opener,
                    f"{release_base}/{name}",
                    stage / name,
                    **assets[name],
                    auth_token=resolved_token,
                )
            staged_manifest = _read_payload_manifest(stage / "manifest.json", strict=False)
            _prepare_agy(
                stage / "agy",
                reuse_agy,
                agy_version,
                agy_archive,
                active_opener,
                patch_agy,
                payload_manifest=staged_manifest,
            )
            verify(stage, version)
            stage.rename(dest)
    finally:
        os.close(parent_fd)


def prepare_remote_tag(
    dest,
    tag,
    pubkey_pin,
    *,
    reuse_agy=None,
    agy_version=None,
    agy_archive=None,
    opener=None,
    verify=verify_signed_payload,
    patch_agy=ensure_agy_patched,
    broker_url=None,
    token_file=None,
    auth_token=None,
):
    match = TAG_PATTERN.fullmatch(tag) if isinstance(tag, str) else None
    if not match:
        raise ValueError(f"unusable Gemini release tag: {tag!r}")
    version = match.group(1)
    if not dest.is_absolute() or not dest.name or ".." in dest.parts:
        raise ValueError(
            "--dest must be an absolute directory path with a private parent"
        )
    parent_fd = os.open(dest.parent, os.O_RDONLY | os.O_NOFOLLOW | os.O_DIRECTORY)
    try:
        require_private(os.fstat(parent_fd), dest.parent, stat.S_ISDIR)
        fcntl.flock(parent_fd, fcntl.LOCK_EX)
        if os.path.lexists(dest):
            raise RuntimeError(f"destination already exists: {dest}")
        resolved_broker, resolved_token = resolve_artifact_auth(
            broker_url=broker_url,
            token_file=token_file,
            auth_token=auth_token,
        )
        release = f"{release_base_for(resolved_broker)}/{tag}"
        active_opener = (
            opener if opener is not None else _default_opener_for(resolved_broker)
        )
        with tempfile.TemporaryDirectory(prefix=".gemini-", dir=dest.parent) as staging:
            stage = Path(staging)
            # Pin the issuer public key against the root-owned deploy/payload.json trust root.
            download(
                active_opener,
                f"{release}/crag-license-public.pem",
                stage / "crag-license-public.pem",
                **pubkey_pin,
                auth_token=resolved_token,
            )
            download_bounded(
                active_opener,
                f"{release}/manifest.json",
                stage / "manifest.json",
                MAX_MANIFEST_SIZE,
                auth_token=resolved_token,
            )
            manifest = json.loads((stage / "manifest.json").read_text(encoding="utf-8"))
            sha_map = manifest.get("sha256") if isinstance(manifest, dict) else None
            if (
                not isinstance(manifest, dict)
                or manifest.get("family") != "crag"
                or manifest.get("encrypted") is not True
                or manifest.get("software_version") != version
                or not isinstance(sha_map, dict)
                or sha_map.get("crag-license-public.pem") != pubkey_pin["sha256"]
                or (
                    "agy" in sha_map
                    and not (
                        isinstance(sha_map.get("agy"), str)
                        and re.fullmatch(r"[a-f0-9]{64}", sha_map["agy"])
                    )
                )
                or not all(
                    isinstance(sha_map.get(name), str)
                    and re.fullmatch(r"[a-f0-9]{64}", sha_map[name])
                    for name in REMOTE_MEMBER_ASSETS
                )
            ):
                raise RuntimeError("remote Gemini manifest failed pinned trust checks")
            for name in REMOTE_MEMBER_ASSETS:
                download_bounded(
                    active_opener,
                    f"{release}/{name}",
                    stage / name,
                    MAX_MEMBER_SIZE,
                    expected_sha256=sha_map[name],
                    auth_token=resolved_token,
                )
            _prepare_agy(
                stage / "agy",
                reuse_agy,
                agy_version,
                agy_archive,
                active_opener,
                patch_agy,
                payload_manifest=manifest,
            )
            verify(stage, version)
            stage.rename(dest)
    finally:
        os.close(parent_fd)
    return version


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--manifest", type=Path, default=None)
    parser.add_argument("--dest", type=Path, required=True)
    parser.add_argument("--tag", type=str, default=None)
    parser.add_argument("--reuse-agy", type=Path, default=None)
    parser.add_argument("--broker-url", type=str, default=None)
    parser.add_argument("--token-file", type=Path, default=None)
    parser.add_argument("--subscription-dir", type=Path, default=None)
    parser.add_argument("--agy-only", action="store_true")
    parser.add_argument("--agy-version", choices=AGY_SUPPORTED)
    parser.add_argument("--agy-archive", type=Path)
    parser.add_argument("--payload-manifest", type=Path, default=None)
    parser.add_argument("--check-only", action="store_true")
    args = parser.parse_args()
    try:
        if sys.platform != "linux" or platform.machine() not in ("x86_64", "amd64"):
            raise RuntimeError("default Gemini payload requires Linux amd64")
        os.umask(0o077)
        if args.agy_only:
            if args.payload_manifest is not None or args.reuse_agy is not None or args.check_only:
                outcome = sync_payload_agy(
                    args.dest,
                    payload_manifest=args.payload_manifest,
                    reuse_agy=args.reuse_agy,
                    version=args.agy_version,
                    archive=args.agy_archive,
                    check_only=args.check_only,
                )
                if args.check_only:
                    return 0 if outcome["ok"] else 10
                if outcome["action"] == "upgraded" and outcome.get("previous_version"):
                    print(
                        f"Upgraded Antigravity CLI {outcome['previous_version']} -> {outcome['version']}: {args.dest}"
                    )
                else:
                    print(f"Verified Antigravity CLI {outcome['version']}: {args.dest}")
                return 0
            version = install_pinned_agy(args.dest, args.agy_version, archive=args.agy_archive)
            print(f"Verified Antigravity CLI {version}: {args.dest}")
            return 0
        if args.manifest is None:
            raise ValueError("--manifest is required unless --agy-only is specified")
        broker_url, auth_token = resolve_artifact_auth(
            broker_url=args.broker_url,
            token_file=args.token_file,
        )
        if not auth_token:
            project_root = args.manifest.resolve().parent.parent
            data_dir = project_root / "data"
            if not data_dir.is_dir() and (project_root / "src/data").is_dir():
                data_dir = project_root / "src/data"
            subscription_dir = args.subscription_dir or data_dir / "crag-gemini-subscription"
            broker_url, auth_token = request_subscription_grant(
                args.manifest, subscription_dir, broker_url=args.broker_url
            )
        pubkey_pin = read_pubkey_pin(args.manifest)
        pins = None
        try:
            pins = read_pins(args.manifest, broker_url=broker_url)
        except ValueError:
            pins = None
        if args.tag and (pins is None or args.tag != pins["tag"]):
            version = prepare_remote_tag(
                args.dest,
                args.tag,
                pubkey_pin,
                reuse_agy=args.reuse_agy,
                agy_version=args.agy_version,
                agy_archive=args.agy_archive,
                broker_url=broker_url,
                auth_token=auth_token,
            )
        elif pins is not None:
            prepare(
                args.dest,
                pins,
                reuse_agy=args.reuse_agy,
                agy_version=args.agy_version,
                agy_archive=args.agy_archive,
                broker_url=broker_url,
                auth_token=auth_token,
            )
            version = pins["version"]
        else:
            latest_tag = resolve_latest_broker_tag(
                _default_opener_for(broker_url), broker_url, auth_token
            )
            version = prepare_remote_tag(
                args.dest,
                latest_tag,
                pubkey_pin,
                reuse_agy=args.reuse_agy,
                agy_version=args.agy_version,
                agy_archive=args.agy_archive,
                broker_url=broker_url,
                auth_token=auth_token,
            )
    except PurchaseRequired as error:
        print(str(error), file=sys.stderr)
        return 3
    except (
        OSError,
        ValueError,
        RuntimeError,
        tarfile.TarError,
        subprocess.SubprocessError,
    ) as error:
        print(f"Gemini default payload: {error}", file=sys.stderr)
        return 1
    print(f"Verified Gemini payload {version}: {args.dest}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
