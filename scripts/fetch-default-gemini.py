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
    AGY_PATCHED_SHA256 as AGY_OFFICIAL_PATCHED_BINARY_SHA256,
    AGY_UNPATCHED_SHA256 as AGY_OFFICIAL_BINARY_SHA256,
    inspect_agy_patch,
    patch_agy as apply_agy_eligibility_patch,
)

RELEASE_BASE = "https://github.com/dofastted/vm2api/releases/download"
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
AGY_MANIFEST_URL = (
    "https://antigravity-cli-auto-updater-974169037036.us-central1.run.app/"
    "manifests/linux_amd64.json"
)
AGY_VERSION_PATTERN = re.compile(r"\A\d+\.\d+\.\d+(?:-[a-zA-Z0-9._-]+)?\Z")
AGY_ARCHIVE_PREFIX = "/antigravity-public/antigravity-cli/"
# Legacy 1.5.9 constants retained only for backward-compatible imports/tests.
AGY_URL = (
    "https://storage.googleapis.com/antigravity-public/antigravity-cli/"
    "1.5.9-4515810895593472/linux-x64/cli_linux_x64.tar.gz"
)
AGY_SIZE = 99166075
AGY_SHA256 = "8b1f5e56779f2434a0af36f1b715a8392a084de550f8c68bc79821f95fabf3fa"
AGY_BINARY_SHA256 = "39816d49d5ab92229952987225c23ea3fed7580699dcb4a444e0388e0ac1ce43"
AGY_PATCHED_BINARY_SHA256 = AGY_OFFICIAL_PATCHED_BINARY_SHA256
ALLOWED_DOWNLOAD_HOSTS = frozenset(
    {
        "github.com",
        "release-assets.githubusercontent.com",
        "objects.githubusercontent.com",
        "storage.googleapis.com",
        "antigravity-cli-auto-updater-974169037036.us-central1.run.app",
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


class HttpsRedirects(HTTPRedirectHandler):
    def redirect_request(self, req, fp, code, msg, headers, newurl):
        parsed = urlsplit(newurl)
        if (
            parsed.scheme != "https"
            or parsed.hostname not in ALLOWED_DOWNLOAD_HOSTS
            or parsed.username
            or parsed.password
            or parsed.port is not None
        ):
            raise RuntimeError("download redirected to an untrusted URL")
        return super().redirect_request(req, fp, code, msg, headers, newurl)


def read_pins(manifest):
    with manifest.open(encoding="utf-8") as stream:
        data = json.load(stream)
    default = data.get("geminiDefaultLinuxAmd64") if isinstance(data, dict) else None
    if not isinstance(default, dict):
        raise ValueError(
            "CRAGGemini payloads are no longer publicly distributed; "
            "use deploy/install.sh prepare-gemini --gemini-payload-source DIR"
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
    return {
        "tag": tag,
        "assets": assets,
        "version": match.group(1),
        "release": f"{RELEASE_BASE}/{tag}",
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


def download(opener, url, dest, size, sha256):
    print(f"Fetching pinned Gemini asset: {dest.name}", flush=True)
    for attempt in range(DOWNLOAD_ATTEMPTS):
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
                copy_checked(response, size, sha256, output)
            return
        except (OSError, http.client.HTTPException, ValueError, RuntimeError) as error:
            dest.unlink(missing_ok=True)
            if attempt + 1 < DOWNLOAD_ATTEMPTS and _is_retryable_download_error(error):
                print(
                    f"Retrying pinned Gemini asset {dest.name} ({attempt + 2}/{DOWNLOAD_ATTEMPTS}): {error}",
                    flush=True,
                )
                _retry_sleep(attempt)
                continue
            raise RuntimeError(f"download {dest.name} from {url}: {error}") from error


def download_bounded(opener, url, dest, max_size, expected_sha256=None):
    print(f"Fetching Gemini release asset: {dest.name}", flush=True)
    for attempt in range(DOWNLOAD_ATTEMPTS):
        digest = hashlib.sha256()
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
                    if total > max_size:
                        raise ValueError(f"download exceeds {max_size}-byte limit")
                    digest.update(chunk)
                    output.write(chunk)
            if total == 0:
                raise ValueError("empty download")
            if expected_sha256 is not None and digest.hexdigest() != expected_sha256:
                raise ValueError("SHA-256 does not match signed manifest")
            return
        except (OSError, http.client.HTTPException, ValueError, RuntimeError) as error:
            dest.unlink(missing_ok=True)
            if attempt + 1 < DOWNLOAD_ATTEMPTS and _is_retryable_download_error(error):
                print(
                    f"Retrying Gemini release asset {dest.name} ({attempt + 2}/{DOWNLOAD_ATTEMPTS}): {error}",
                    flush=True,
                )
                _retry_sleep(attempt)
                continue
            raise RuntimeError(f"download {dest.name} from {url}: {error}") from error


def accepted_agy_binary_sha256s():
    if AGY_BINARY_SHA256 == AGY_OFFICIAL_BINARY_SHA256:
        return (AGY_BINARY_SHA256, AGY_PATCHED_BINARY_SHA256)
    return (AGY_BINARY_SHA256,)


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


def resolve_latest_agy_manifest(opener, manifest_url=AGY_MANIFEST_URL):
    for attempt in range(DOWNLOAD_ATTEMPTS):
        try:
            request = Request(manifest_url, headers={"User-Agent": "vm2api-gemini-payload"})
            with opener.open(request, timeout=30) as response:
                if response.status != 200:
                    if (
                        response.status in RETRYABLE_HTTP_STATUSES
                        and attempt + 1 < DOWNLOAD_ATTEMPTS
                    ):
                        raise http.client.HTTPException(
                            f"retryable HTTP status {response.status}"
                        )
                    raise RuntimeError(f"unexpected HTTP status {response.status}")
                raw = response.read(MAX_MANIFEST_SIZE + 1)
                if not raw or len(raw) > MAX_MANIFEST_SIZE:
                    raise ValueError("invalid agy manifest size")
            data = json.loads(raw.decode("utf-8"))
            if not isinstance(data, dict):
                raise ValueError("agy manifest must be a JSON object")
            version = data.get("version")
            url = data.get("url")
            sha512 = data.get("sha512")
            if not isinstance(version, str) or not AGY_VERSION_PATTERN.fullmatch(version):
                raise ValueError(f"invalid agy manifest version: {version!r}")
            if not isinstance(sha512, str) or not re.fullmatch(r"[a-f0-9]{128}", sha512):
                raise ValueError("invalid agy manifest sha512")
            parsed = urlsplit(url) if isinstance(url, str) else None
            if (
                parsed is None
                or parsed.scheme != "https"
                or parsed.hostname != "storage.googleapis.com"
                or parsed.username
                or parsed.password
                or parsed.port is not None
                or parsed.query
                or parsed.fragment
                or not parsed.path.startswith(AGY_ARCHIVE_PREFIX)
                or not parsed.path.endswith("/cli_linux_x64.tar.gz")
                or ".." in parsed.path.split("/")
            ):
                raise ValueError(f"untrusted agy archive URL: {url!r}")
            return {"version": version, "url": url, "sha512": sha512}
        except (OSError, http.client.HTTPException, ValueError, RuntimeError) as error:
            if attempt + 1 < DOWNLOAD_ATTEMPTS and _is_retryable_download_error(error):
                print(
                    f"Retrying agy manifest lookup ({attempt + 2}/{DOWNLOAD_ATTEMPTS}): {error}",
                    flush=True,
                )
                _retry_sleep(attempt)
                continue
            raise RuntimeError(f"resolve latest agy manifest from {manifest_url}: {error}") from error


def download_agy_archive(opener, manifest, dest):
    url = manifest["url"]
    expected_sha512 = manifest["sha512"]
    print(f"Fetching official agy {manifest['version']}: {dest.name}", flush=True)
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
            if total == 0:
                raise ValueError("empty download")
            if digest.hexdigest() != expected_sha512:
                raise ValueError("SHA-512 does not match official agy manifest")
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
            raise RuntimeError(f"download agy {manifest['version']} from {url}: {error}") from error


def ensure_agy_patched(agy_path):
    agy_path = Path(agy_path)
    if not _is_elf_file(agy_path):
        return {"changed": False, "state": "skipped"}
    result = apply_agy_eligibility_patch(agy_path, create_backup=False)
    verb = "Applied" if result["changed"] else "Verified"
    print(
        f"{verb} Antigravity CLI eligibility patch: {agy_path.name} @ 0x{result['offset']:x}",
        flush=True,
    )
    return result


def reuse_verified_agy(source_path, dest, *, expected_version=None):
    if source_path is None:
        return False
    try:
        fd = os.open(source_path, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK)
    except OSError:
        return False
    total = 0
    try:
        info = os.fstat(fd)
        if (
            not stat.S_ISREG(info.st_mode)
            or info.st_uid != os.geteuid()
            or info.st_mode & 0o022
            or not 0 < info.st_size <= MAX_MEMBER_SIZE
        ):
            return False
        if expected_version is not None:
            actual_ver = detect_agy_version(source_path)
            if actual_ver != expected_version:
                return False
        with os.fdopen(fd, "rb", closefd=False) as source, dest.open("xb") as output:
            while chunk := source.read(CHUNK_SIZE):
                total += len(chunk)
                if total > MAX_MEMBER_SIZE:
                    raise ValueError("agy exceeds size limit")
                output.write(chunk)
        return total > 0
    except (OSError, ValueError):
        dest.unlink(missing_ok=True)
        return False
    finally:
        os.close(fd)


def fetch_latest_agy(active_opener, stage_agy):
    manifest = resolve_latest_agy_manifest(active_opener)
    archive = stage_agy.parent / "cli_linux_x64.tar.gz"
    download_agy_archive(active_opener, manifest, archive)
    extract_agy(archive, stage_agy)
    # Cached members must satisfy check_cached's private-file policy on reuse.
    # The payload installer assigns the final executable's public 0755 mode.
    os.chmod(stage_agy, 0o700)
    return manifest["version"]


def upgrade_agy_in_place(dest_agy, *, opener=None, patch_agy=ensure_agy_patched):
    dest_agy = Path(dest_agy)
    if not dest_agy.is_absolute() or not dest_agy.name or ".." in dest_agy.parts:
        raise ValueError("--dest must be an absolute file path for --agy-only")
    active_opener = opener if opener is not None else build_opener(HttpsRedirects())
    manifest = resolve_latest_agy_manifest(active_opener)
    target_version = manifest["version"]
    if dest_agy.is_file():
        current_ver = detect_agy_version(dest_agy)
        patch_state = inspect_agy_patch(dest_agy).get("state")
        if current_ver == target_version and patch_state == "patched":
            print(f"Antigravity CLI already at latest {target_version} (patched)", flush=True)
            return target_version, False
    with tempfile.TemporaryDirectory(prefix=".agy-upgrade-", dir=dest_agy.parent) as staging:
        stage = Path(staging)
        staged_agy = stage / "agy"
        archive = stage / "cli_linux_x64.tar.gz"
        download_agy_archive(active_opener, manifest, archive)
        extract_agy(archive, staged_agy)
        os.chmod(staged_agy, 0o755)
        patch_agy(staged_agy)
        installed_ver = detect_agy_version(staged_agy)
        if installed_ver is not None and installed_ver != target_version:
            raise RuntimeError(
                f"extracted agy version {installed_ver!r} does not match manifest {target_version!r}"
            )
        os.chmod(staged_agy, 0o755)
        os.replace(staged_agy, dest_agy)
    print(f"Upgraded Antigravity CLI to {target_version}: {dest_agy}", flush=True)
    return target_version, True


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
    archive.unlink()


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
    verifier = Path(__file__).resolve().with_name("install-gemini-payload.mjs")
    result = subprocess.run(
        [
            "node",
            str(verifier),
            "--check",
            "--source",
            str(dest),
            "--public-key",
            str(dest / "crag-license-public.pem"),
        ],
        capture_output=True,
        text=True,
        timeout=120,
    )
    if (
        result.returncode
        or result.stdout.strip() != f"Gemini payload {version} verified"
    ):
        detail = result.stderr.strip() or f"expected verified Gemini payload {version}"
        raise RuntimeError(f"signed Gemini payload verification failed: {detail}")


def prepare(
    dest,
    pins,
    *,
    reuse_agy=None,
    opener=None,
    verify=verify_signed_payload,
    patch_agy=ensure_agy_patched,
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
                patch_agy(dest / "agy")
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

        active_opener = opener if opener is not None else build_opener(HttpsRedirects())
        with tempfile.TemporaryDirectory(prefix=".gemini-", dir=dest.parent) as staging:
            stage = Path(staging)
            for name in NATIVE_ASSETS:
                download(
                    active_opener,
                    f"{pins['release']}/{name}",
                    stage / name,
                    **assets[name],
                )
            if not reuse_verified_agy(reuse_agy, stage / "agy"):
                fetch_latest_agy(active_opener, stage / "agy")
            patch_agy(stage / "agy")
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
    opener=None,
    verify=verify_signed_payload,
    patch_agy=ensure_agy_patched,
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
        release = f"{RELEASE_BASE}/{tag}"
        active_opener = opener if opener is not None else build_opener(HttpsRedirects())
        with tempfile.TemporaryDirectory(prefix=".gemini-", dir=dest.parent) as staging:
            stage = Path(staging)
            # Pin the issuer public key against the root-owned deploy/payload.json trust root.
            download(
                active_opener,
                f"{release}/crag-license-public.pem",
                stage / "crag-license-public.pem",
                **pubkey_pin,
            )
            download_bounded(
                active_opener,
                f"{release}/manifest.json",
                stage / "manifest.json",
                MAX_MANIFEST_SIZE,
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
                )
            if not reuse_verified_agy(reuse_agy, stage / "agy"):
                fetch_latest_agy(active_opener, stage / "agy")
            patch_agy(stage / "agy")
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
    parser.add_argument("--agy-only", action="store_true")
    args = parser.parse_args()
    try:
        if sys.platform != "linux" or platform.machine() not in ("x86_64", "amd64"):
            raise RuntimeError("default Gemini payload requires Linux amd64")
        os.umask(0o077)
        if args.agy_only:
            version, _ = upgrade_agy_in_place(args.dest)
            print(f"Verified Antigravity CLI {version}: {args.dest}")
            return 0
        if args.manifest is None:
            raise ValueError("--manifest is required unless --agy-only is specified")
        pins = read_pins(args.manifest)
        if args.tag and args.tag != pins["tag"]:
            version = prepare_remote_tag(
                args.dest,
                args.tag,
                pins["assets"]["crag-license-public.pem"],
                reuse_agy=args.reuse_agy,
            )
        else:
            prepare(args.dest, pins, reuse_agy=args.reuse_agy)
            version = pins["version"]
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
