#!/usr/bin/env python3
"""Antigravity CLI (agy) eligibility gate patcher and verifier (stdlib only).

Patches the 4-byte `hasValidAuth` check inside `handleAuthResult` in the
executable segment of `agy` / `agy.exe` (x64 & arm64) using unique byte-signature
matching, pre/post SHA-256 verification, and fail-closed rollback on error.

CLI usage:
    python3 scripts/gemini_agy_patch.py status  --path <agy> [--require-patched] [--json]
    python3 scripts/gemini_agy_patch.py patch   --path <agy> [--no-backup] [--json]
    python3 scripts/gemini_agy_patch.py restore --path <agy>
    python3 scripts/gemini_agy_patch.py verify-payload  --source <dir> --public-key <pem>
    python3 scripts/gemini_agy_patch.py install-payload --source <dir> --public-key <pem> --dest <dir>
"""

from __future__ import annotations

import argparse
import base64
import errno
import hashlib
import json
import mmap
import os
from pathlib import Path
import re
import shutil
import stat
import struct
import sys
import tempfile
from types import MappingProxyType

BAK = ".agybak"
CHUNK_SIZE = 1 << 20

# Official Linux amd64 Antigravity CLI 1.5.9 digests (unpatched & eligibility-patched).
SIGNED_AGY_VERSION = "1.5.9"
AGY_UNPATCHED_SHA256 = (
    "39816d49d5ab92229952987225c23ea3fed7580699dcb4a444e0388e0ac1ce43"
)
AGY_PATCHED_SHA256 = (
    "bca88dab4d2b921d95e1228326631837ff468efef505088d9ab5dbb057f26157"
)

AGY_DEFAULT_VERSION = "1.6.7"
AGY_DEFAULT_CL = "1055525670"
AGY_DEFAULT_BUILD = (AGY_DEFAULT_VERSION, AGY_DEFAULT_CL)
AGY_SUPPORTED = MappingProxyType({
    "1.6.7": MappingProxyType({
        "version": "1.6.7",
        "url": "https://storage.googleapis.com/antigravity-public/antigravity-cli/1.6.7-6098544143237120/linux-x64/cli_linux_x64.tar.gz",
        "archive_size": 134345772,
        "archive_sha512": "2de21550d8eebf98b21e7c5bbb430dadece3dc66a1ae021cab3feeab2fe42b76fc5729f446f4d7158f645225034b78465dcbdbcda4b7cab20500744de58fba6b",
        "binary_size": 378856448,
        "unpatched_sha256": "aecc6f5f38c7b8176a3b8ce4e5bf43f400a07a23d81cd892cb24cfcf73ab2eb6",
        "patched_sha256": "aecc6f5f38c7b8176a3b8ce4e5bf43f400a07a23d81cd892cb24cfcf73ab2eb6",
        "patch_required": False,
    }),
    "1.6.1": MappingProxyType({
        "version": "1.6.1",
        "url": "https://storage.googleapis.com/antigravity-public/antigravity-cli/1.6.1-5833254750781440/linux-x64/cli_linux_x64.tar.gz",
        "archive_size": 130971707,
        "archive_sha512": "30b9f46b8d3574f6b264ea4599d98ef026e32b46e0bcb1605221d8e2796968adf7ab5e5fafefde73719bca5fc3cc481fdc2716061d0463c76961533e3ebcf2c0",
        "binary_size": 369959912,
        "unpatched_sha256": "93a2c733b736b700109b4efe9455e553fd97727d69f3dd3974cda0229b899a57",
        "patched_sha256": "93a2c733b736b700109b4efe9455e553fd97727d69f3dd3974cda0229b899a57",
        "patch_required": False,
    }),
    "1.6.0": MappingProxyType({
        "version": "1.6.0",
        "url": "https://storage.googleapis.com/antigravity-public/antigravity-cli/1.6.0-6289397793030144/linux-x64/cli_linux_x64.tar.gz",
        "archive_size": 129748436,
        "archive_sha512": "213ec4765c6d34a570a65755ab67ffb3f64888be7481e2359873aaaa828a99bda23e8b982375a560d05026b52fa12a4750e791b129b78659a35a4fc0669ca843",
        "binary_size": 366908392,
        "unpatched_sha256": "46f8a7a8ecf450c1beab8af0efc0de1093f910f87eb057f650952a74ded674df",
        "patched_sha256": "46f8a7a8ecf450c1beab8af0efc0de1093f910f87eb057f650952a74ded674df",
        "patch_required": False,
    }),
    "1.5.31": MappingProxyType({
        "version": "1.5.31",
        "url": "https://storage.googleapis.com/antigravity-public/antigravity-cli/1.5.31-6688508300099584/linux-x64/cli_linux_x64.tar.gz",
        "archive_size": 125675469,
        "archive_sha512": "b9ac5518d117a83a2e785a9d8e82f923a3b90fc2babf412fce90d374d82627a1b40e3b54896420e70b2cb2ecbdd92ba83f14b1400ca543d377da1ade3437bb9b",
        "binary_size": 352691176,
        "unpatched_sha256": "e7d3e36a732ab4feca4021f6443ed154999314ae6674a250c7fee2c8acb05aec",
        "patched_sha256": "d2f2e13412552b4d3a14ae37cfdd7963e3bc1d3e890b23444d9cc065f23a4527",
        "patch_required": True,
    }),
    "1.5.27": MappingProxyType({
        "version": "1.5.27",
        "url": "https://storage.googleapis.com/antigravity-public/antigravity-cli/1.5.27-6126849739325440/linux-x64/cli_linux_x64.tar.gz",
        "archive_size": 110165050,
        "archive_sha512": "10e4b681c388e020d56f25e07c1838d5dee2a23a57b2cd36bc354c02a58d212b6cbc3b0b7e713c8acd697ac1e74317abbd60aeebb6351ae21c3a158c7ecef8be",
        "binary_size": 323187688,
        "unpatched_sha256": "fc82b2d1a2bd7e70eca6aca6e77094cc05026be44ded2de33019f5cb5749ae10",
        "patched_sha256": "72d5d7901ee3c93adc996f674c8bd73e106e9e058d0086386314ee760796583f",
        "patch_required": True,
    }),
    "1.5.20": MappingProxyType({
        "version": "1.5.20",
        "url": "https://storage.googleapis.com/antigravity-public/antigravity-cli/1.5.20-6722198040346624/linux-x64/cli_linux_x64.tar.gz",
        "archive_size": 103733851,
        "archive_sha512": "18f3e9fde2aa605762b1b0950915fa6675ec19c2fbc207119ef20b1e8ff02ff6a85e5c7b90e3db44004127dc32bd0b5da717284624d339b7c559a143a30f2f4c",
        "binary_size": 281662176,
        "unpatched_sha256": "f4fd2a6b777d25a19f08a48c6959908fd1fbb3bd63d918d4937ae8f925e59b48",
        "patched_sha256": "b3f82aa288fc50b956c2d629709e6467e97317aa462492620a6a9f84d1e57259",
        "patch_required": True,
    }),
})

_AGY_SEMVER_RE = re.compile(r"\A(\d+)\.(\d+)\.(\d+)(?:-([A-Za-z0-9._-]+))?\Z")
_AGY_CANONICAL_GATE_RE = re.compile(r"\Aagy_(\d+)_(\d+)_(\d+)_canonical_gate_v\d+\Z")


def pin_requires_patch(pin) -> bool:
    if "patch_required" in pin:
        return bool(pin["patch_required"])
    return pin["patched_sha256"] != pin["unpatched_sha256"]


def parse_agy_semver(raw: str | None):
    if not isinstance(raw, str):
        return None
    match = _AGY_SEMVER_RE.fullmatch(raw.strip())
    if not match:
        return None
    major, minor, patch, pre = match.groups()
    return (int(major), int(minor), int(patch), pre is None, pre or "")


def agy_version_ge(actual: str | None, minimum: str | None) -> bool | None:
    cur = parse_agy_semver(actual)
    req = parse_agy_semver(minimum)
    if cur is None or req is None:
        return None
    return cur >= req


def _check_signed_agy_digest(digest):
    # The signed releases bundle 1.5.9, which has no standalone download pin.
    if not (isinstance(digest, str) and digest in (AGY_UNPATCHED_SHA256, AGY_PATCHED_SHA256)):
        raise PayloadError("unsupported signed Gemini agy SHA-256; check the original payload")


def signed_agy_member(manifest):
    """Schema 1 ships its own agy. Encrypted CRAG manifests bind it dynamically."""
    if not isinstance(manifest, dict) or manifest.get("schema") != 1:
        return None
    if manifest.get("family") == "crag" and manifest.get("encrypted") is True:
        return None
    files = manifest.get("files")
    if not isinstance(files, list):
        raise ValueError("signed Gemini manifest missing files[] for agy")
    entries = [entry for entry in files if isinstance(entry, dict) and entry.get("name") == "agy"]
    if len(entries) != 1:
        raise ValueError("signed Gemini manifest must list exactly one agy")
    member = entries[0]
    _check_signed_agy_digest(member.get("sha256"))
    if type(member.get("size")) is not int or not 0 < member["size"] <= _MEMBER_LIMIT:
        raise ValueError("invalid signed Gemini agy size")
    return {"name": "agy", "sha256": member["sha256"], "size": member["size"]}


def _semver_sort_key(version: str):
    return parse_agy_semver(version) or (0, 0, 0, False, "")


def _extract_manifest_gate_versions(manifest: dict, proto_caps: dict) -> set[str]:
    versions: set[str] = set()
    caps = manifest.get("capabilities")
    if isinstance(caps, list):
        for cap in caps:
            if isinstance(cap, str):
                match = _AGY_CANONICAL_GATE_RE.fullmatch(cap.strip())
                if match:
                    versions.add(".".join(match.groups()))
    for key, val in proto_caps.items():
        if val is True and isinstance(key, str):
            match = _AGY_CANONICAL_GATE_RE.fullmatch(key.strip())
            if match:
                versions.add(".".join(match.groups()))
    return versions


def resolve_payload_agy_policy(
    manifest,
    *,
    supported=None,
    default_version: str | None = None,
) -> dict:
    """Derive kernel-compatible agy version policy from a CRAGGemini manifest dict.

    Selection follows the kernel's declared capability/support metadata (canonical gates,
    explicit supported/max/min/calibrated/feature versions, and packaged agy digest),
    never by comparing `software_version` numbers.
    """
    table = AGY_SUPPORTED if supported is None else supported
    fallback = AGY_DEFAULT_VERSION if default_version is None else default_version
    if not table:
        raise ValueError("no supported agy pins configured")

    min_version = None
    explicit_max = None
    explicit_supported: list[str] = []
    gate_versions: set[str] = set()
    feature_versions: list[str] = []
    digest_version = None
    cli_version = None

    if isinstance(manifest, dict):
        proto_caps = manifest.get("protocol_capabilities")
        if not isinstance(proto_caps, dict):
            proto_caps = {}
        for raw_min in (manifest.get("min_agy_version"), proto_caps.get("min_agy_version")):
            if isinstance(raw_min, str) and parse_agy_semver(raw_min) is not None:
                min_version = raw_min.strip()
                break
        signed_member = signed_agy_member(manifest)
        if signed_member is not None:
            if min_version and not agy_version_ge(SIGNED_AGY_VERSION, min_version):
                raise ValueError(
                    f"signed agy {SIGNED_AGY_VERSION} is below payload min_agy_version {min_version}"
                )
            return {
                "min_version": min_version,
                "max_version": SIGNED_AGY_VERSION,
                "target_version": SIGNED_AGY_VERSION,
                "require_target": True,
                "allowed_versions": (SIGNED_AGY_VERSION,),
                "signed_member": signed_member,
            }
        for raw_max in (manifest.get("max_agy_version"), proto_caps.get("max_agy_version")):
            if isinstance(raw_max, str) and parse_agy_semver(raw_max) is not None:
                explicit_max = raw_max.strip()
                break
        for raw_sup in (
            manifest.get("supported_agy_versions"),
            proto_caps.get("supported_agy_versions"),
        ):
            if isinstance(raw_sup, list):
                parsed_list = [
                    item.strip()
                    for item in raw_sup
                    if isinstance(item, str) and parse_agy_semver(item) is not None
                ]
                if parsed_list:
                    explicit_supported = parsed_list
                    break
        gate_versions = _extract_manifest_gate_versions(manifest, proto_caps)
        for raw_pref in (
            manifest.get("calibrated_agy_version"),
            proto_caps.get("calibrated_agy_version"),
            manifest.get("native_office_documents_min_agy_version"),
            proto_caps.get("native_office_documents_min_agy_version"),
            manifest.get("native_media_options_min_agy_version"),
            proto_caps.get("native_media_options_min_agy_version"),
            manifest.get("native_heic_images_min_agy_version"),
            proto_caps.get("native_heic_images_min_agy_version"),
        ):
            if isinstance(raw_pref, str) and parse_agy_semver(raw_pref) is not None:
                cleaned = raw_pref.strip()
                if cleaned not in feature_versions:
                    feature_versions.append(cleaned)
        sha_map = manifest.get("sha256")
        if isinstance(sha_map, dict):
            agy_sha = sha_map.get("agy")
            if isinstance(agy_sha, str) and re.fullmatch(r"[0-9a-f]{64}", agy_sha):
                for ver, pin in table.items():
                    if agy_sha in (pin["unpatched_sha256"], pin["patched_sha256"]):
                        digest_version = ver
                        break
        raw_cli = manifest.get("cli_version")
        if isinstance(raw_cli, str) and parse_agy_semver(raw_cli) is not None:
            cli_version = raw_cli.strip()

    def _within_bounds(ver: str) -> bool:
        if min_version is not None and agy_version_ge(ver, min_version) is not True:
            return False
        if explicit_max is not None and agy_version_ge(explicit_max, ver) is not True:
            return False
        return True

    if explicit_supported or gate_versions:
        declared_pool = set(explicit_supported) if explicit_supported else set(gate_versions)
        if not explicit_supported:
            declared_pool.update(feature_versions)
        compatible = sorted(
            (v for v in table if v in declared_pool and _within_bounds(v)),
            key=_semver_sort_key,
            reverse=True,
        )
        if not compatible:
            supported_list = ", ".join(table) or "none"
            declared_list = ", ".join(sorted(declared_pool, key=_semver_sort_key, reverse=True))
            raise ValueError(
                f"no supported agy pin satisfies payload supported agy versions ({declared_list}) "
                f"(supported: {supported_list})"
            )
        max_version = explicit_max if explicit_max is not None else compatible[0]
        target_version = compatible[0]
        return {
            "min_version": min_version,
            "max_version": max_version,
            "target_version": target_version,
            "require_target": True,
            "allowed_versions": tuple(compatible),
            "signed_member": None,
        }

    # Pre-canonical-gate / minimal manifest path.
    compatible = sorted(
        (v for v in table if _within_bounds(v)),
        key=_semver_sort_key,
        reverse=True,
    )
    if not compatible:
        supported_list = ", ".join(table) or "none"
        raise ValueError(
            f"no supported agy pin satisfies payload min_agy_version {min_version} "
            f"(supported: {supported_list})"
        )

    candidates: list[str] = []
    for cand in (*feature_versions, digest_version, cli_version, min_version):
        if cand is not None and cand not in candidates:
            candidates.append(cand)

    target_version = None
    for cand in candidates:
        if cand in compatible:
            target_version = cand
            break
    if target_version is None:
        target_version = fallback if fallback in compatible else compatible[0]

    require_target = bool(
        feature_versions
        and any(
            v in compatible
            and (min_version is None or agy_version_ge(v, min_version) is True)
            and v == target_version
            and (min_version is None or v != min_version)
            for v in feature_versions
        )
    )
    return {
        "min_version": min_version,
        "max_version": explicit_max,
        "target_version": target_version,
        "require_target": require_target,
        "allowed_versions": tuple(compatible),
        "signed_member": None,
    }


def agy_version_satisfies_policy(
    version: str | None,
    policy: dict | None,
    *,
    strict_target: bool = False,
) -> bool:
    """Check whether an installed supported agy version satisfies `policy`."""
    if not isinstance(version, str) or parse_agy_semver(version) is None:
        return False
    if not isinstance(policy, dict):
        return True
    allowed = policy.get("allowed_versions")
    if allowed and version not in allowed:
        return False
    min_ver = policy.get("min_version")
    if min_ver is not None and agy_version_ge(version, min_ver) is not True:
        return False
    max_ver = policy.get("max_version")
    if max_ver is not None and agy_version_ge(max_ver, version) is not True:
        return False
    if strict_target and policy.get("require_target"):
        target = policy.get("target_version")
        if target is not None and version != target:
            return False
    return True


def resolve_payload_agy_requirement(
    manifest,
    *,
    supported=None,
    default_version: str | None = None,
) -> tuple[str | None, str]:
    """Derive `(min_agy_version, target_agy_version)` from a CRAGGemini manifest dict."""
    policy = resolve_payload_agy_policy(
        manifest,
        supported=supported,
        default_version=default_version,
    )
    return policy["min_version"], policy["target_version"]


class SignatureNotFound(LookupError):
    pass


class SignatureAmbiguous(LookupError):
    pass


def _open_regular(path: Path | str, flags: int):
    open_flags = flags | getattr(os, "O_NOFOLLOW", 0)
    fd = os.open(os.fspath(path), open_flags)
    try:
        info = os.fstat(fd)
        if not stat.S_ISREG(info.st_mode):
            raise ValueError(f"not a regular file: {path}")
        return fd, info
    except BaseException:
        os.close(fd)
        raise


def file_sha256(path: Path | str) -> str:
    fd, _ = _open_regular(path, os.O_RDONLY)
    digest = hashlib.sha256()
    with os.fdopen(fd, "rb") as stream:
        while chunk := stream.read(CHUNK_SIZE):
            digest.update(chunk)
    return digest.hexdigest()


def classify_agy(path, sha256=None) -> dict:
    """Classify a regular file by digest; an empty cached digest means hashing failed."""
    result = dict(
        present=False, executable=False, sha256=None, version=None, patched=None,
        supported=False, issue="missing",
    )
    if path is None:
        return result
    try:
        if not stat.S_ISREG(os.lstat(path).st_mode):
            return result
    except OSError:
        return result
    result["present"] = True
    result["executable"] = os.access(path, os.X_OK)
    try:
        digest = file_sha256(path) if sha256 is None else sha256 or None
    except FileNotFoundError:
        return dict(result, present=False, executable=False)
    except (OSError, ValueError):
        digest = None
    result["sha256"] = digest
    matched_pin = None
    for version, pin in AGY_SUPPORTED.items():
        if digest in (pin["unpatched_sha256"], pin["patched_sha256"]):
            requires_patch = pin_requires_patch(pin)
            matched_pin = pin
            result.update(
                version=version,
                patched=(digest == pin["patched_sha256"]) if requires_patch else False,
                supported=True,
            )
            break
    if not result["executable"]:
        result["issue"] = "not_executable"
    elif not result["supported"]:
        result["issue"] = "unsupported"
    elif matched_pin is not None and not pin_requires_patch(matched_pin):
        result["issue"] = None
    else:
        result["issue"] = None if result["patched"] else "unpatched"
    return result


def _match_stock_pin(path: Path | str):
    """Return `(version, sha256)` when `path` is a verified unmodified stock-only pin."""
    stock_pins = [
        (version, pin)
        for version, pin in AGY_SUPPORTED.items()
        if not pin_requires_patch(pin)
    ]
    if not stock_pins:
        return None
    fd, info = _open_regular(path, os.O_RDONLY)
    try:
        candidates = [
            (version, pin)
            for version, pin in stock_pins
            if info.st_size == pin["binary_size"]
        ]
        if not candidates:
            return None
        digest = hashlib.sha256()
        with os.fdopen(fd, "rb") as stream:
            fd = -1
            while chunk := stream.read(CHUNK_SIZE):
                digest.update(chunk)
        actual = digest.hexdigest()
        for version, pin in candidates:
            if actual == pin["unpatched_sha256"]:
                return version, actual
        return None
    finally:
        if fd >= 0:
            os.close(fd)


# --------------------------------------------------------------------------
# Executable segment discovery (PE / ELF): only search executable code ranges
# --------------------------------------------------------------------------
def _ranges(raw, file_size):
    clean = [(max(0, s), min(file_size, e)) for s, e in raw]
    out = []
    for s, e in sorted(r for r in clean if r[0] < r[1]):
        if out and s <= out[-1][1]:
            out[-1] = (out[-1][0], max(out[-1][1], e))
        else:
            out.append((s, e))
    return tuple(out)


def _arch(machine):
    return {
        0x8664: "x64",
        0x3E: "x64",
        0xAA64: "arm64",
        0xB7: "arm64",
        0x01000007: "x64",
        0x0100000C: "arm64",
    }.get(machine)


def _pe_ranges(f, size):
    f.seek(0x3C)
    raw_pe = f.read(4)
    if len(raw_pe) != 4:
        raise ValueError("truncated PE header")
    pe = struct.unpack("<I", raw_pe)[0]
    f.seek(pe)
    if f.read(4) != b"PE\0\0":
        raise ValueError("invalid PE signature")
    coff = f.read(20)
    if len(coff) != 20:
        raise ValueError("truncated COFF header")
    arch = _arch(struct.unpack_from("<H", coff, 0)[0])
    count = struct.unpack_from("<H", coff, 2)[0]
    opt_size = struct.unpack_from("<H", coff, 16)[0]
    f.seek(pe + 24 + opt_size)
    table = f.read(count * 40)
    if len(table) != count * 40:
        raise ValueError("truncated PE section table")
    spans = []
    for i in range(count):
        sec = table[i * 40 : (i + 1) * 40]
        raw_size, raw_off = struct.unpack_from("<II", sec, 16)
        flags = struct.unpack_from("<I", sec, 36)[0]
        if flags & 0x20000000:  # IMAGE_SCN_MEM_EXECUTE
            spans.append((raw_off, raw_off + raw_size))
    return _ranges(spans, size), arch


def _elf_ranges(f, size):
    f.seek(0)
    ident = f.read(16)
    if len(ident) != 16 or ident[:4] != b"\x7fELF":
        raise ValueError("not ELF")
    endian = "<" if ident[5] == 1 else ">"
    is64 = ident[4] == 2
    f.seek(18)
    raw_machine = f.read(2)
    if len(raw_machine) != 2:
        raise ValueError("truncated ELF header")
    machine = struct.unpack(endian + "H", raw_machine)[0]
    f.seek(0)
    if is64:
        head = f.read(64)
        if len(head) != 64:
            raise ValueError("truncated ELF64 header")
        phoff = struct.unpack_from(endian + "Q", head, 32)[0]
        entsize, num = struct.unpack_from(endian + "HH", head, 54)
        off_fmt, size_fmt = "Q", "Q"
        flags_off, off_off, size_off = 4, 8, 32
    else:
        head = f.read(52)
        if len(head) != 52:
            raise ValueError("truncated ELF32 header")
        phoff = struct.unpack_from(endian + "I", head, 28)[0]
        entsize, num = struct.unpack_from(endian + "HH", head, 42)
        off_fmt, size_fmt = "I", "I"
        flags_off, off_off, size_off = 24, 4, 16
    if entsize < (40 if is64 else 28):
        raise ValueError("invalid ELF program header entry size")
    spans = []
    for i in range(num):
        f.seek(phoff + i * entsize)
        ent = f.read(entsize)
        if len(ent) != entsize:
            raise ValueError("truncated ELF program header")
        p_type = struct.unpack_from(endian + "I", ent, 0)[0]
        flags = struct.unpack_from(endian + "I", ent, flags_off)[0]
        off = struct.unpack_from(endian + off_fmt, ent, off_off)[0]
        sz = struct.unpack_from(endian + size_fmt, ent, size_off)[0]
        if p_type == 1 and flags & 1:  # PT_LOAD | PF_X
            spans.append((off, off + sz))
    return _ranges(spans, size), _arch(machine)


def executable_info(path: Path | str):
    fd, info = _open_regular(path, os.O_RDONLY)
    size = info.st_size
    with os.fdopen(fd, "rb") as f:
        magic = f.read(4)
        if magic[:2] == b"MZ":
            ranges, arch = _pe_ranges(f, size)
        elif magic[:4] == b"\x7fELF":
            ranges, arch = _elf_ranges(f, size)
        else:
            raise ValueError("not a supported PE/ELF executable")
    if not ranges:
        raise ValueError("no executable code ranges found")
    return ranges, arch


# --------------------------------------------------------------------------
# Signatures for Antigravity CLI handleAuthResult eligibility gate
# --------------------------------------------------------------------------
# x64:
#   48 85 c9              test rcx,rcx
#   0f 84 xx xx xx xx     je   <eligible>
#   80 79 08 00           cmp  byte ptr [rcx+8],0     <- 4-byte patch target
#   0f 85 xx xx xx xx     jne  <eligible>
#   48 89 c8 90           mov  rax,rcx ; nop
#   e8 ..                 call IneligibilityFromResult
#   48 89 84 24 e0..      spill rax/rbx/rcx -> [rsp+0xe0/+0xe8/+0xf0]
# Replacement: 48 85 c9 90 (test rcx,rcx ; nop). Since rcx != 0, ZF=0 and jne jumps.
X64_SIG = (
    rb"\x48\x85\xc9\x0f\x84....\x80\x79\x08\x00\x0f\x85....\x48\x89\xc8\x90"
    rb"\xe8....\x48\x89\x84\x24\xe0\x00\x00\x00"
    rb"\x48\x89\x9c\x24\xe8\x00\x00\x00\x48\x89\x8c\x24\xf0\x00\x00\x00"
)
X64_PATCHED = (
    rb"\x48\x85\xc9\x0f\x84....\x48\x85\xc9\x90\x0f\x85....\x48\x89\xc8\x90"
    rb"\xe8....\x48\x89\x84\x24\xe0\x00\x00\x00"
    rb"\x48\x89\x9c\x24\xe8\x00\x00\x00\x48\x89\x8c\x24\xf0\x00\x00\x00"
)
X64_FIX = b"\x48\x85\xc9\x90"
X64_OFFSET = 9

# x64 (agy 1.5.28+):
#   48 85 c9                 test rcx,rcx
#   0f 84 xx xx xx xx        je   <eligible>
#   80 79 08 00              cmp  byte ptr [rcx+8],0     <- 4-byte patch target
#   0f 85 xx xx xx xx        jne  <eligible>
#   48 89 c8                 mov  rax,rcx                (no trailing 0x90 nop)
#   e8 ..                    call IneligibilityFromResult
#   48 8b 0c 24              mov  rcx,[rsp]
#   48 89 8c 24 .. .. .. ..  mov  [rsp+disp32],rcx
#   48 8b 4c 24 08           mov  rcx,[rsp+8]
#   48 89 4c 24 ..           mov  [rsp+disp8],rcx
X64_V2_SIG = (
    rb"\x48\x85\xc9\x0f\x84....\x80\x79\x08\x00\x0f\x85....\x48\x89\xc8"
    rb"\xe8....\x48\x8b\x0c\x24\x48\x89\x8c\x24....\x48\x8b\x4c\x24\x08\x48\x89\x4c\x24."
)
X64_V2_PATCHED = (
    rb"\x48\x85\xc9\x0f\x84....\x48\x85\xc9\x90\x0f\x85....\x48\x89\xc8"
    rb"\xe8....\x48\x8b\x0c\x24\x48\x89\x8c\x24....\x48\x8b\x4c\x24\x08\x48\x89\x4c\x24."
)

# arm64:
#   02 20 40 39           ldrb w2,[x0,#8]             <- 4-byte patch target
#   .. .. .. 37           tbnz w2,#0,<eligible>
#   .. .. .. 94-97        bl   IneligibilityFromResult
#   e0 87 0e a9 ...       stp  x0-x7, [sp,#0xe8..]
# Replacement: 22 00 80 52 (mov w2,#1).
ARM64_SIG = (
    rb"\x02\x20\x40\x39[\x02\x22\x42\x62\x82\xa2\xc2\xe2].[\x00-\x07]\x37"
    rb"...[\x94-\x97]\xe0\x87\x0e\xa9\xe2\x8f\x0f\xa9\xe4\x97\x10\xa9\xe6\x9f\x11\xa9"
)
ARM64_PATCHED = (
    rb"\x22\x00\x80\x52[\x02\x22\x42\x62\x82\xa2\xc2\xe2].[\x00-\x07]\x37"
    rb"...[\x94-\x97]\xe0\x87\x0e\xa9\xe2\x8f\x0f\xa9\xe4\x97\x10\xa9\xe6\x9f\x11\xa9"
)
ARM64_FIX = b"\x22\x00\x80\x52"

# arm64 (agy 1.5.28+):
#   02 20 40 39           ldrb w2,[x0,#8]             <- 4-byte patch target
#   .. .. .. 37           tbnz w2,#0,<eligible>
#   .. .. .. 94-97        bl   IneligibilityFromResult
#   e0 .. 00 f9           str  x0,[sp,#imm]
#   e1 .. 00 f9           str  x1,[sp,#imm]
#   e0 03 7c b2           mov  x0,#0x10
ARM64_V2_SIG = (
    rb"\x02\x20\x40\x39[\x02\x22\x42\x62\x82\xa2\xc2\xe2].[\x00-\x07]\x37"
    rb"...[\x94-\x97]\xe0.\x00\xf9\xe1.\x00\xf9\xe0\x03\x7c\xb2"
)
ARM64_V2_PATCHED = (
    rb"\x22\x00\x80\x52[\x02\x22\x42\x62\x82\xa2\xc2\xe2].[\x00-\x07]\x37"
    rb"...[\x94-\x97]\xe0.\x00\xf9\xe1.\x00\xf9\xe0\x03\x7c\xb2"
)


def _arm64_context(data, match, start, _end):
    """Require preceding cbnz x1 / cbz x0 guard instructions before the signature."""
    off = match.start()
    if off - 8 < start:
        return False
    cbnz_x1, cbz_x0 = struct.unpack_from("<II", data, off - 8)
    return (cbnz_x1 & 0xFF00001F) == 0xB5000001 and (cbz_x0 & 0xFF00001F) == 0xB4000000


class Gate:
    def __init__(self, sig, patched, fix, offset=0, name="", arch=None, accept=None):
        self.sig = re.compile(sig, re.S)
        self.patched = re.compile(patched, re.S)
        self.fix = fix
        self.offset = offset
        self.name = name
        self.arch = arch
        self.accept = accept

    def _unique(self, pattern, data, ranges, label):
        found = None
        for start, end in ranges:
            pos = start
            while pos < end:
                match = pattern.search(data, pos, end)
                if not match:
                    break
                if self.accept and not self.accept(data, match, start, end):
                    pos = max(match.end(), match.start() + 1)
                    continue
                if found is not None:
                    raise SignatureAmbiguous(f"{label} signature is ambiguous")
                found = match
                pos = max(match.end(), match.start() + 1)
        return found

    def resolve(self, data, ranges):
        orig = self._unique(self.sig, data, ranges, "unpatched")
        patched = self._unique(self.patched, data, ranges, "patched")
        if orig and patched:
            raise SignatureAmbiguous("both patched and unpatched signatures matched")
        if patched:
            return "patched", patched.start() + self.offset
        if orig:
            return "unpatched", orig.start() + self.offset
        raise SignatureNotFound("eligibility gate signature not found")


GATES = (
    Gate(X64_SIG, X64_PATCHED, X64_FIX, X64_OFFSET, "eligibility off (x64)", "x64"),
    Gate(X64_V2_SIG, X64_V2_PATCHED, X64_FIX, X64_OFFSET, "eligibility off (x64 v2)", "x64"),
    Gate(
        ARM64_SIG,
        ARM64_PATCHED,
        ARM64_FIX,
        0,
        "eligibility off (arm64)",
        "arm64",
        accept=_arm64_context,
    ),
    Gate(
        ARM64_V2_SIG,
        ARM64_V2_PATCHED,
        ARM64_FIX,
        0,
        "eligibility off (arm64 v2)",
        "arm64",
        accept=_arm64_context,
    ),
)


def _resolve_fd(fd, ranges, arch):
    if os.fstat(fd).st_size == 0:
        raise SignatureNotFound("empty file")
    with mmap.mmap(fd, 0, access=mmap.ACCESS_READ) as data:
        hits = []
        for gate in GATES:
            if gate.arch and gate.arch != arch:
                continue
            try:
                hits.append((gate.resolve(data, ranges), gate))
            except SignatureNotFound:
                pass
    if len(hits) > 1:
        raise SignatureAmbiguous("multiple architecture gates matched")
    if not hits:
        raise SignatureNotFound(f"no matching gate signature (arch={arch})")
    (state, off), gate = hits[0]
    return state, off, gate, arch


def resolve(path: Path | str):
    ranges, arch = executable_info(path)
    fd, _ = _open_regular(path, os.O_RDONLY)
    try:
        return _resolve_fd(fd, ranges, arch)
    finally:
        os.close(fd)


def inspect_agy_patch(path: Path | str) -> dict:
    """Read-only inspection returning state in {'stock','patched','unpatched','unknown','missing'}."""
    target = Path(path)
    if not os.path.lexists(target):
        return {
            "state": "missing",
            "arch": None,
            "offset": None,
            "gate": None,
            "error": "file not found",
        }
    try:
        stock = _match_stock_pin(target)
        if stock is not None:
            version, digest = stock
            try:
                _, arch = executable_info(target)
            except (OSError, ValueError):
                arch = None
            return {
                "state": "stock",
                "arch": arch,
                "offset": None,
                "gate": None,
                "version": version,
                "sha256": digest,
                "error": None,
            }
        state, off, gate, arch = resolve(target)
        return {
            "state": state,
            "arch": arch,
            "offset": off,
            "gate": gate.name,
            "error": None,
        }
    except (LookupError, OSError, ValueError) as exc:
        return {
            "state": "unknown",
            "arch": None,
            "offset": None,
            "gate": None,
            "error": str(exc),
        }


def _same_file(a: Path | str, b: Path | str) -> bool:
    fda, _ = _open_regular(a, os.O_RDONLY)
    try:
        fdb, _ = _open_regular(b, os.O_RDONLY)
    except BaseException:
        os.close(fda)
        raise
    with os.fdopen(fda, "rb") as fa, os.fdopen(fdb, "rb") as fb:
        while True:
            chunk = fa.read(CHUNK_SIZE)
            if chunk != fb.read(CHUNK_SIZE):
                return False
            if not chunk:
                return True


def patch_agy(
    path: Path | str,
    *,
    create_backup: bool = False,
    expected_unpatched_sha256: str | None = None,
    expected_patched_sha256: str | None = None,
) -> dict:
    """Idempotently patch `path` with pre/post signature + digest verification and rollback."""
    target = Path(path)
    stock = _match_stock_pin(target)
    if stock is not None:
        raise ValueError(
            f"stock agy {stock[0]} must remain unmodified and must not be patched"
        )
    state, off, gate, arch = resolve(target)
    if state == "patched":
        digest = file_sha256(target) if expected_patched_sha256 else None
        if expected_patched_sha256 and digest != expected_patched_sha256:
            raise ValueError("patched agy SHA-256 mismatch")
        return {
            "changed": False,
            "state": "patched",
            "arch": arch,
            "offset": off,
            "gate": gate.name,
            "sha256": digest,
        }

    if expected_unpatched_sha256:
        actual_before = file_sha256(target)
        if actual_before != expected_unpatched_sha256:
            raise ValueError("unpatched agy SHA-256 mismatch")

    bak = Path(str(target) + BAK)
    if create_backup:
        if not os.path.lexists(bak):
            shutil.copy2(target, bak)
            if not _same_file(target, bak):
                bak.unlink(missing_ok=True)
                raise OSError("backup verification failed")
        else:
            bak_state = resolve(bak)[0]
            if bak_state != "unpatched":
                raise ValueError("existing backup is not an unpatched original")

    ranges, expected_arch = executable_info(target)
    fd, _ = _open_regular(target, os.O_RDWR)
    orig_bytes = None
    wrote = False
    try:
        now_state, now_off, now_gate, now_arch = _resolve_fd(fd, ranges, expected_arch)
        if (now_state, now_off, now_arch) != ("unpatched", off, arch):
            raise OSError("target changed before patch write")
        os.lseek(fd, off, os.SEEK_SET)
        orig_bytes = os.read(fd, len(now_gate.fix))
        if len(orig_bytes) != len(now_gate.fix) or orig_bytes == now_gate.fix:
            raise OSError("unexpected bytes at patch offset")
        os.lseek(fd, off, os.SEEK_SET)
        written = os.write(fd, now_gate.fix)
        if written != len(now_gate.fix):
            raise OSError("short write while patching agy")
        os.fsync(fd)
        wrote = True
        after_state, after_off, _, _ = _resolve_fd(fd, ranges, expected_arch)
        if (after_state, after_off) != ("patched", off):
            raise OSError("post-write signature verification failed")
        digest = None
        if expected_patched_sha256:
            os.lseek(fd, 0, os.SEEK_SET)
            h = hashlib.sha256()
            while True:
                chunk = os.read(fd, CHUNK_SIZE)
                if not chunk:
                    break
                h.update(chunk)
            digest = h.hexdigest()
            if digest != expected_patched_sha256:
                raise ValueError("post-patch SHA-256 verification failed")
        return {
            "changed": True,
            "state": "patched",
            "arch": arch,
            "offset": off,
            "gate": now_gate.name,
            "sha256": digest,
        }
    except BaseException:
        if wrote and orig_bytes is not None:
            try:
                os.lseek(fd, off, os.SEEK_SET)
                os.write(fd, orig_bytes)
                os.fsync(fd)
            except OSError:
                pass
        raise
    finally:
        os.close(fd)


def restore_agy(path: Path | str) -> dict:
    target = Path(path)
    bak = Path(str(target) + BAK)
    if not os.path.lexists(bak):
        raise FileNotFoundError(f"backup not found: {bak.name}")
    if resolve(bak)[0] != "unpatched":
        raise ValueError("backup is not an unpatched original")
    # Verify target is writable (not locked / symlink) before restoring.
    fd, _ = _open_regular(target, os.O_RDWR)
    os.close(fd)
    shutil.copy2(bak, target)
    state, off, gate, arch = resolve(target)
    if state != "unpatched":
        raise OSError("post-restore verification failed")
    return {
        "restored": True,
        "state": state,
        "arch": arch,
        "offset": off,
        "gate": gate.name,
    }


def _default_agy_path() -> Path:
    return (
        Path(os.environ.get("LOCALAPPDATA", os.path.expanduser("~")))
        / "agy"
        / "bin"
        / ("agy.exe" if os.name == "nt" else "agy")
    )


# ---------------------------------------------------------------------------
# Signed CRAGGemini payload: verify and install.
#
# This lives here rather than in its own module because every released installer
# and maintenance bundle copies a fixed file list, and this file is on all of them.
# Output lines and error codes are read by gemini-host, gemini-maintenance and
# install.sh, so keep them stable.
# ---------------------------------------------------------------------------

_P = 2**255 - 19
_L = 2**252 + 27742317777372353535851937790883648493
_D = -121665 * pow(121666, _P - 2, _P) % _P
_SQRT_M1 = pow(2, (_P - 1) // 4, _P)


def _point_add(a, b):
    x1, y1, z1, t1 = a
    x2, y2, z2, t2 = b
    e1, e2 = (y1 - x1) * (y2 - x2) % _P, (y1 + x1) * (y2 + x2) % _P
    c, d = 2 * t1 * t2 * _D % _P, 2 * z1 * z2 % _P
    e, f, g, h = e2 - e1, d - c, d + c, e2 + e1
    return e * f % _P, g * h % _P, f * g % _P, e * h % _P


def _point_mul(scalar, point):
    result = (0, 1, 1, 0)
    while scalar:
        if scalar & 1:
            result = _point_add(result, point)
        point = _point_add(point, point)
        scalar >>= 1
    return result


def _point_decode(raw):
    value = int.from_bytes(raw, "little")
    y, sign = value & ((1 << 255) - 1), value >> 255
    if y >= _P:
        return None
    u, v = (y * y - 1) % _P, (_D * y * y + 1) % _P
    x = u * pow(v, 3, _P) * pow(u * pow(v, 7, _P) % _P, (_P - 5) // 8, _P) % _P
    if (v * x * x - u) % _P:
        x = x * _SQRT_M1 % _P
    if (v * x * x - u) % _P or (x == 0 and sign):
        return None
    if x & 1 != sign:
        x = _P - x
    return x, y, 1, x * y % _P


_BASE_Y = 4 * pow(5, _P - 2, _P) % _P
_BASE = _point_decode(_BASE_Y.to_bytes(32, "little"))


def ed25519_verify(public_key, message, signature) -> bool:
    """RFC 8032 verification of public data only; there is nothing secret to leak."""
    if len(public_key) != 32 or len(signature) != 64:
        return False
    key, commitment = _point_decode(public_key), _point_decode(signature[:32])
    scalar = int.from_bytes(signature[32:], "little")
    if key is None or commitment is None or scalar >= _L:
        return False
    challenge = int.from_bytes(
        hashlib.sha512(signature[:32] + public_key + message).digest(), "little"
    ) % _L
    left = _point_mul(scalar, _BASE)
    right = _point_add(commitment, _point_mul(challenge, key))
    return not (
        (left[0] * right[2] - right[0] * left[2]) % _P
        or (left[1] * right[2] - right[1] * left[2]) % _P
    )


_SPKI_PREFIX = bytes.fromhex("302a300506032b6570032100")


class PayloadError(ValueError):
    pass


def ed25519_public_bytes(pem) -> bytes:
    """Raw key from an Ed25519 SubjectPublicKeyInfo PEM."""
    text = pem.decode("ascii", "strict") if isinstance(pem, bytes) else pem
    match = re.fullmatch(
        r"\s*-----BEGIN PUBLIC KEY-----\s+([A-Za-z0-9+/=\s]+?)-----END PUBLIC KEY-----\s*",
        text,
    )
    try:
        der = base64.b64decode("".join(match[1].split()), validate=True) if match else b""
    except ValueError:
        der = b""
    if len(der) != 44 or not der.startswith(_SPKI_PREFIX):
        raise PayloadError("gemini_payload_invalid_signature")
    return der[12:]


def b64url_decode_strict(value, length=None) -> bytes:
    """Canonical unpadded base64url only."""
    if not isinstance(value, str) or not re.fullmatch(r"[A-Za-z0-9_-]+", value):
        raise PayloadError("gemini_payload_invalid_manifest")
    try:
        raw = base64.urlsafe_b64decode(value + "=" * (-len(value) % 4))
    except ValueError:
        raise PayloadError("gemini_payload_invalid_manifest") from None
    if (length is not None and len(raw) != length) or (
        base64.urlsafe_b64encode(raw).rstrip(b"=").decode() != value
    ):
        raise PayloadError("gemini_payload_invalid_manifest")
    return raw


_PAYLOAD_DOMAIN = b"CRAG-PAYLOAD-V1\x00"
_PAYLOAD_PRODUCT = "craggemini"
_SIGNED_MANIFEST_VERSIONS = ("0.3.0-rc.1", "0.3.0-rc.2", "0.3.0-rc.3", "0.3.0")
_SIGNED_MANIFEST_FILES = {"craggemini": 0o755, "libagy_bridge.so": 0o644, "agy": 0o755}
_ENCRYPTED_REQUIRED = {
    "craggemini": 0o755,
    "craggemini.payload.enc": 0o644,
    "libagy_bridge.so": 0o644,
    "crag-license-public.pem": 0o644,
    "agy": 0o755,
}
_ENCRYPTED_OPTIONAL = {"LICENSES.txt": 0o644, "unpack-note.md": 0o644}
_MEMBER_LIMIT = 512 * 1024 * 1024
_HEX64 = re.compile(r"[a-f0-9]{64}")


def _is_hex64(value) -> bool:
    return isinstance(value, str) and _HEX64.fullmatch(value) is not None


def _open_member(path, limit):
    flags = os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK
    handle = os.fdopen(os.open(path, flags), "rb")
    info = os.fstat(handle.fileno())
    if not stat.S_ISREG(info.st_mode) or not 0 < info.st_size <= limit:
        handle.close()
        raise PayloadError("gemini_payload_invalid_file")
    return handle


def _read_member(path, limit) -> bytes:
    with _open_member(path, limit) as handle:
        raw = handle.read(limit + 1)
    if not 0 < len(raw) <= limit:
        raise PayloadError("gemini_payload_invalid_file")
    return raw


def _parse_encrypted_manifest(manifest, public_key):
    invalid = PayloadError("gemini_payload_invalid_manifest")
    version = manifest.get("software_version")
    if (
        manifest.get("family") != "crag"
        or manifest.get("encrypted") is not True
        or manifest.get("runtime") != "native"
        or manifest.get("entrypoint") != _PAYLOAD_PRODUCT
        or manifest.get("arch") != "amd64"
        or not isinstance(version, str)
        or not re.fullmatch(r"[a-zA-Z0-9.-]{1,64}", version)
    ):
        raise invalid
    auth = manifest.get("authorization")
    if (
        not isinstance(auth, dict)
        or auth.get("scheme") != "ed25519-x25519-v1"
        or auth.get("product") != _PAYLOAD_PRODUCT
        or not isinstance(auth.get("public_key"), str)
        or not isinstance(auth.get("public_key_id"), str)
    ):
        raise invalid
    manifest_key = b64url_decode_strict(auth["public_key"], 32)
    if (
        auth["public_key_id"] != hashlib.sha256(manifest_key).hexdigest()
        or manifest_key != public_key
    ):
        raise PayloadError("gemini_payload_invalid_signature")
    payload = manifest.get("payload")
    if (
        not isinstance(payload, dict)
        or payload.get("path") != "craggemini.payload.enc"
        or payload.get("format") != "CRAGV2E1"
        or payload.get("algorithm") != "aes-256-gcm"
        or not all(
            _is_hex64(payload.get(key))
            for key in ("key_id", "plaintext_sha256", "ciphertext_sha256")
        )
        or not isinstance(payload.get("signature"), str)
    ):
        raise invalid
    # Key order is part of the signature.
    statement = {
        "product": _PAYLOAD_PRODUCT,
        **{
            key: payload[key]
            for key in ("format", "algorithm", "key_id", "plaintext_sha256", "ciphertext_sha256")
        },
    }
    signed = _PAYLOAD_DOMAIN + json.dumps(statement, separators=(",", ":")).encode()
    if not ed25519_verify(public_key, signed, b64url_decode_strict(payload["signature"], 64)):
        raise PayloadError("gemini_payload_invalid_signature")
    digests = manifest.get("sha256")
    if not isinstance(digests, dict):
        raise invalid
    files = []
    for name, mode in _ENCRYPTED_REQUIRED.items():
        if name == "agy":
            # The host's official agy upgrades on its own, so its digest is not binding here.
            if name in digests and not _is_hex64(digests[name]):
                raise invalid
            files.append({"name": name, "mode": mode, "dynamic": True})
            continue
        digest = digests.get(name)
        if not _is_hex64(digest) or (
            name == "craggemini.payload.enc" and digest != payload["ciphertext_sha256"]
        ):
            raise invalid
        files.append({"name": name, "sha256": digest, "mode": mode})
    for name, digest in digests.items():
        if name in _ENCRYPTED_REQUIRED:
            continue
        if name not in _ENCRYPTED_OPTIONAL or not _is_hex64(digest):
            raise invalid
        files.append({"name": name, "sha256": digest, "mode": _ENCRYPTED_OPTIONAL[name]})
    return version, files


def _read_signed_payload(source, public_key_pem):
    manifest_bytes = _read_member(source / "manifest.json", 65536)
    try:
        manifest = json.loads(manifest_bytes)
    except (ValueError, RecursionError):
        raise PayloadError("gemini_payload_invalid_manifest") from None
    if not isinstance(manifest, dict):
        raise PayloadError("gemini_payload_invalid_manifest")
    public_key = ed25519_public_bytes(public_key_pem)
    if manifest.get("family") == "crag" and manifest.get("encrypted") is True:
        version, files = _parse_encrypted_manifest(manifest, public_key)
        bundled = _read_member(source / "crag-license-public.pem", 4096)
        if ed25519_public_bytes(bundled) != public_key:
            raise PayloadError("gemini_payload_invalid_signature")
        return version, files, [("manifest.json", manifest_bytes)]

    signature = _read_member(source / "manifest.sig", 64)
    if not ed25519_verify(public_key, manifest_bytes, signature):
        raise PayloadError("gemini_payload_invalid_signature")
    listed = manifest.get("files")
    if (
        manifest.get("schema") != 1
        or manifest.get("platform") != "linux-amd64"
        or manifest.get("version") not in _SIGNED_MANIFEST_VERSIONS
        or not isinstance(listed, list)
        or len(listed) != len(_SIGNED_MANIFEST_FILES)
    ):
        raise PayloadError("gemini_payload_invalid_manifest")
    pending, files = dict(_SIGNED_MANIFEST_FILES), []
    for entry in listed:
        name = entry.get("name") if isinstance(entry, dict) else None
        mode = pending.pop(name, None) if isinstance(name, str) else None
        size = entry.get("size") if mode is not None else None
        if (
            type(size) is not int
            or not 0 < size <= _MEMBER_LIMIT
            or not _is_hex64(entry.get("sha256"))
        ):
            raise PayloadError("gemini_payload_invalid_manifest")
        if name == "agy":
            _check_signed_agy_digest(entry["sha256"])
        files.append({"name": name, "sha256": entry["sha256"], "size": size, "mode": mode})
    return manifest["version"], files, [("manifest.json", manifest_bytes), ("manifest.sig", signature)]


def matches_payload_member(member, actual, total):
    if member.get("size") is not None and total != member["size"]:
        return False
    return actual == member["sha256"] or (
        member["name"] == "agy"
        and member["sha256"] == AGY_UNPATCHED_SHA256
        and actual == AGY_PATCHED_SHA256
    )


def _check_member(source, member, destination=None):
    limit = member.get("size") or _MEMBER_LIMIT
    digest, total = hashlib.sha256(), 0
    with _open_member(source / member["name"], limit) as handle:
        output = None
        if destination is not None:
            flags = os.O_WRONLY | os.O_CREAT | os.O_EXCL | os.O_NOFOLLOW
            output = os.fdopen(os.open(destination / member["name"], flags, member["mode"]), "wb")
        try:
            while chunk := handle.read(CHUNK_SIZE):
                total += len(chunk)
                if total > limit:
                    raise PayloadError("gemini_payload_member_mismatch")
                digest.update(chunk)
                if output is not None:
                    output.write(chunk)
        finally:
            if output is not None:
                output.close()
    if member.get("dynamic"):
        return
    if not matches_payload_member(member, digest.hexdigest(), total):
        raise PayloadError("gemini_payload_member_mismatch")


def verify_gemini_payload(source, public_key_pem) -> str:
    source = Path(source)
    version, files, _ = _read_signed_payload(source, public_key_pem)
    for member in files:
        _check_member(source, member)
    return version


def install_gemini_payload(source, destination, public_key_pem) -> str:
    if sys.platform != "linux" or os.uname().machine != "x86_64":
        raise PayloadError("gemini_payload_unsupported_host")
    source, destination = Path(source), Path(destination)
    version, files, metadata = _read_signed_payload(source, public_key_pem)
    destination.parent.mkdir(mode=0o755, parents=True, exist_ok=True)
    staging = Path(tempfile.mkdtemp(prefix=".gemini-payload-", dir=destination.parent))
    try:
        for member in files:
            _check_member(source, member, staging)
        for name, contents in metadata:
            fd = os.open(staging / name, os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o644)
            with os.fdopen(fd, "wb") as handle:
                handle.write(contents)
                os.fchmod(handle.fileno(), 0o644)
        for member in files:
            os.chmod(staging / member["name"], member["mode"])
        os.chmod(staging, 0o755)
        os.rename(staging, destination)
    finally:
        shutil.rmtree(staging, ignore_errors=True)
    return version


def _payload_main(args) -> int:
    install = args.action == "install-payload"
    try:
        if not args.source or not args.public_key or bool(args.dest) != install:
            raise PayloadError(
                "usage: gemini_agy_patch.py verify-payload|install-payload "
                "--source DIR --public-key FILE [--dest DIR]"
            )
        key = args.public_key.read_bytes()
        # Absolute without resolving symlinks, so a symlinked member stays rejected.
        source = Path(os.path.abspath(args.source))
        if install:
            version = install_gemini_payload(source, Path(os.path.abspath(args.dest)), key)
        else:
            version = verify_gemini_payload(source, key)
    except PayloadError as exc:
        print(exc, file=sys.stderr)
        return 1
    except (OSError, UnicodeError) as exc:
        print(errno.errorcode.get(getattr(exc, "errno", None), exc), file=sys.stderr)
        return 1
    print(f"Gemini payload {version} {'installed' if install else 'verified'}")
    return 0


def main(argv=None) -> int:
    parser = argparse.ArgumentParser(
        description="Antigravity CLI (agy) patcher and signed Gemini payload installer"
    )
    parser.add_argument(
        "action", choices=("status", "patch", "restore", "verify-payload", "install-payload")
    )
    parser.add_argument("--path", type=Path, default=None, help="Full path to agy / agy.exe")
    parser.add_argument("--payload-manifest", type=Path, help="Check the signed payload's bundled agy")
    parser.add_argument("--source", type=Path, help="Payload directory to verify or install")
    parser.add_argument("--dest", type=Path, help="Install destination (install-payload)")
    parser.add_argument("--public-key", type=Path, help="Payload signer PEM")
    parser.add_argument(
        "--require-patched",
        "--require-verified",
        dest="require_patched",
        action="store_true",
        help="For status: exit 0 when stock-verified or patched (1 if unpatched legacy binary, 2 if unknown/missing)",
    )
    parser.add_argument(
        "--no-backup",
        action="store_true",
        help="For patch: do not write sibling .agybak backup file",
    )
    parser.add_argument("--json", action="store_true", help="Emit JSON result")
    args = parser.parse_args(argv)
    if args.action.endswith("-payload"):
        return _payload_main(args)

    target = args.path if args.path is not None else _default_agy_path()
    if args.action == "status":
        if args.payload_manifest is not None:
            try:
                member = signed_agy_member(json.loads(_read_member(args.payload_manifest, 65536)))
                if member is not None:
                    if target.name != "agy" or not os.access(target, os.X_OK):
                        raise ValueError("expected executable bundled agy")
                    _check_member(target.parent, member)
                    if args.json:
                        print(json.dumps({"state": "signed", "version": SIGNED_AGY_VERSION}))
                    else:
                        print(f"Verified bundled agy {SIGNED_AGY_VERSION}")
                    return 0
            except (OSError, ValueError, RecursionError) as exc:
                print(f"Cannot verify bundled agy: {exc}", file=sys.stderr)
                return 2
        info = inspect_agy_patch(target)
        if args.json:
            print(json.dumps(info, separators=(",", ":")))
        else:
            if info["state"] == "stock":
                ver = info.get("version") or ""
                print(f"  [ok] stock  agy {ver}  unmodified official binary".replace("  ", " "))
            elif info["state"] in ("patched", "unpatched"):
                print(
                    f"  [ok] {info['state']}  {info['gate']}  arch={info['arch']}  file=0x{info['offset']:x}"
                )
            else:
                print(f"  [??] {info['state']}: {info['error']}")
        if info["state"] in ("stock", "patched"):
            return 0
        if info["state"] == "unpatched":
            return 1 if args.require_patched else 0
        return 2

    if not os.path.lexists(target):
        if args.json:
            print(json.dumps({"error": f"not found: {target}"}, separators=(",", ":")))
        else:
            print(f"  [!!] target not found: {target}")
        return 2

    try:
        if args.action == "patch":
            result = patch_agy(target, create_backup=not args.no_backup)
            if args.json:
                print(json.dumps(result, separators=(",", ":")))
            else:
                verb = "patched" if result["changed"] else "already patched"
                print(
                    f"  [ok] {verb} {result['gate']} @ 0x{result['offset']:x}"
                )
            return 0
        result = restore_agy(target)
        if args.json:
            print(json.dumps(result, separators=(",", ":")))
        else:
            print(f"  [ok] restored {target.name}")
        return 0
    except (LookupError, OSError, ValueError) as exc:
        if args.json:
            print(json.dumps({"error": str(exc)}, separators=(",", ":")))
        else:
            print(f"  [!!] {exc}")
        return 1


if __name__ == "__main__":
    sys.exit(main())
