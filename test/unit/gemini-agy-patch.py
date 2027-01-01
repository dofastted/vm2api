"""Unit tests for Antigravity CLI (agy) eligibility patcher, auto-patch, and checks."""

import hashlib
import importlib.util
import io
import json
import os
from pathlib import Path
import re
import struct
import tempfile
import threading
import unittest
from contextlib import redirect_stderr, redirect_stdout
from unittest.mock import Mock, patch

ROOT = Path(__file__).resolve().parents[2]


def load_module(name, relative_path):
    spec = importlib.util.spec_from_file_location(name, ROOT / relative_path)
    assert spec and spec.loader
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


patcher = load_module("gemini_agy_patch_test", "scripts/gemini_agy_patch.py")
fetcher = load_module("fetch_default_gemini_test", "scripts/fetch-default-gemini.py")
maintenance_mod = load_module("gemini_maintenance_test", "scripts/gemini-maintenance.py")
host_mod = load_module("gemini_host_test", "scripts/gemini-host.py")
import gemini_agy_patch


def build_elf64(machine: int, code: bytes, *, extra_data: bytes = b"", executable: bool = True) -> bytes:
    """Build a minimal valid little-endian ELF64 with one PT_LOAD segment."""
    ehdr_size = 64
    phdr_size = 56
    seg_off = 0x1000
    payload = code + extra_data
    e_ident = b"\x7fELF" + bytes([2, 1, 1, 0]) + b"\x00" * 8
    ehdr = struct.pack(
        "<16sHHIQQQIHHHHHH",
        e_ident,
        3,  # ET_DYN
        machine,
        1,
        0,
        ehdr_size,
        0,
        0,
        ehdr_size,
        phdr_size,
        1,
        0,
        0,
        0,
    )
    p_flags = 5 if executable else 4  # PF_R|PF_X vs PF_R
    phdr = struct.pack(
        "<IIQQQQQQ",
        1,  # PT_LOAD
        p_flags,
        seg_off,
        seg_off,
        seg_off,
        len(payload),
        len(payload),
        0x1000,
    )
    header = ehdr + phdr
    assert len(header) <= seg_off
    return header + b"\x00" * (seg_off - len(header)) + payload


def sample_x64_unpatched_seq() -> bytes:
    return (
        b"\x48\x85\xc9"
        b"\x0f\x84\x1e\x02\x00\x00"
        b"\x80\x79\x08\x00"
        b"\x0f\x85\x14\x02\x00\x00"
        b"\x48\x89\xc8\x90"
        b"\xe8\x1b\x0d\xfc\xff"
        b"\x48\x89\x84\x24\xe0\x00\x00\x00"
        b"\x48\x89\x9c\x24\xe8\x00\x00\x00"
        b"\x48\x89\x8c\x24\xf0\x00\x00\x00"
    )


def sample_x64_v2_unpatched_seq() -> bytes:
    """agy 1.5.28+ handleAuthResult gate (no nop before call, updated stack spills)."""
    return (
        b"\x48\x85\xc9"
        b"\x0f\x84\xc7\x01\x00\x00"
        b"\x80\x79\x08\x00"
        b"\x0f\x85\xbd\x01\x00\x00"
        b"\x48\x89\xc8"
        b"\xe8\xfa\x6b\xfa\xff"
        b"\x48\x8b\x0c\x24"
        b"\x48\x89\x8c\x24\x98\x00\x00\x00"
        b"\x48\x8b\x4c\x24\x08"
        b"\x48\x89\x4c\x24\x58"
    )


def sample_arm64_unpatched_seq() -> bytes:
    # cbnz x1, +0x10 (0xb5000081) ; cbz x0, +0x20 (0xb4000100)
    prefix = struct.pack("<II", 0xB5000081, 0xB4000100)
    body = (
        b"\x02\x20\x40\x39"
        b"\x42\x01\x00\x37"
        b"\x10\x00\x00\x94"
        b"\xe0\x87\x0e\xa9\xe2\x8f\x0f\xa9\xe4\x97\x10\xa9\xe6\x9f\x11\xa9"
    )
    return prefix + body


def sample_arm64_v2_unpatched_seq() -> bytes:
    """agy 1.5.28+ arm64 handleAuthResult gate (str x0/x1 spills + mov x0,#16)."""
    prefix = struct.pack("<II", 0xB50017E1, 0xB4000BA0)
    body = (
        b"\x02\x20\x40\x39"
        b"\x62\x0b\x00\x37"
        b"\x3c\xd6\xfe\x97"
        b"\xe0\x4b\x00\xf9"
        b"\xe1\x2b\x00\xf9"
        b"\xe0\x03\x7c\xb2"
    )
    return prefix + body


class _FakeHttpResponse(io.BytesIO):
    def __init__(self, payload):
        super().__init__(payload)
        self.status = 200

    def __enter__(self):
        return self

    def __exit__(self, exc_type, exc, tb):
        self.close()


class _FakeOpener:
    def __init__(self, by_url):
        self.by_url = by_url

    def open(self, request, timeout=60):
        url = request.full_url if hasattr(request, "full_url") else str(request)
        if url not in self.by_url:
            raise RuntimeError(f"unexpected url: {url}")
        return _FakeHttpResponse(self.by_url[url])


class AgyCliPatchTests(unittest.TestCase):
    def test_supported_table_is_ordered_immutable_and_self_consistent(self):
        self.assertEqual(list(patcher.AGY_SUPPORTED), ["1.6.7", "1.6.1", "1.6.0", "1.5.31", "1.5.27", "1.5.20"])
        self.assertEqual(patcher.AGY_DEFAULT_VERSION, "1.6.7")
        self.assertEqual(patcher.AGY_DEFAULT_BUILD, ("1.6.7", "1055525670"))
        self.assertIn(patcher.AGY_DEFAULT_VERSION, patcher.AGY_SUPPORTED)
        pin_167 = patcher.AGY_SUPPORTED["1.6.7"]
        self.assertEqual(
            pin_167["url"],
            "https://storage.googleapis.com/antigravity-public/antigravity-cli/1.6.7-6098544143237120/linux-x64/cli_linux_x64.tar.gz",
        )
        self.assertEqual(pin_167["archive_size"], 134345772)
        self.assertEqual(
            pin_167["archive_sha512"],
            "2de21550d8eebf98b21e7c5bbb430dadece3dc66a1ae021cab3feeab2fe42b76fc5729f446f4d7158f645225034b78465dcbdbcda4b7cab20500744de58fba6b",
        )
        self.assertEqual(pin_167["binary_size"], 378856448)
        self.assertEqual(
            pin_167["unpatched_sha256"],
            "aecc6f5f38c7b8176a3b8ce4e5bf43f400a07a23d81cd892cb24cfcf73ab2eb6",
        )
        self.assertEqual(pin_167["patched_sha256"], pin_167["unpatched_sha256"])
        self.assertFalse(patcher.pin_requires_patch(pin_167))
        pin_161 = patcher.AGY_SUPPORTED["1.6.1"]
        self.assertEqual(
            pin_161["url"],
            "https://storage.googleapis.com/antigravity-public/antigravity-cli/1.6.1-5833254750781440/linux-x64/cli_linux_x64.tar.gz",
        )
        self.assertEqual(pin_161["archive_size"], 130971707)
        self.assertEqual(
            pin_161["archive_sha512"],
            "30b9f46b8d3574f6b264ea4599d98ef026e32b46e0bcb1605221d8e2796968adf7ab5e5fafefde73719bca5fc3cc481fdc2716061d0463c76961533e3ebcf2c0",
        )
        self.assertEqual(pin_161["binary_size"], 369959912)
        self.assertEqual(
            pin_161["unpatched_sha256"],
            "93a2c733b736b700109b4efe9455e553fd97727d69f3dd3974cda0229b899a57",
        )
        self.assertEqual(pin_161["patched_sha256"], pin_161["unpatched_sha256"])
        self.assertFalse(patcher.pin_requires_patch(pin_161))
        pin_160 = patcher.AGY_SUPPORTED["1.6.0"]
        self.assertEqual(pin_160["binary_size"], 366908392)
        self.assertEqual(
            pin_160["unpatched_sha256"],
            "46f8a7a8ecf450c1beab8af0efc0de1093f910f87eb057f650952a74ded674df",
        )
        self.assertEqual(pin_160["patched_sha256"], pin_160["unpatched_sha256"])
        self.assertFalse(patcher.pin_requires_patch(pin_160))
        pin_1531 = patcher.AGY_SUPPORTED["1.5.31"]
        self.assertEqual(pin_1531["binary_size"], 352691176)
        self.assertEqual(
            pin_1531["unpatched_sha256"],
            "e7d3e36a732ab4feca4021f6443ed154999314ae6674a250c7fee2c8acb05aec",
        )
        self.assertEqual(
            pin_1531["patched_sha256"],
            "d2f2e13412552b4d3a14ae37cfdd7963e3bc1d3e890b23444d9cc065f23a4527",
        )
        self.assertTrue(patcher.pin_requires_patch(pin_1531))
        with self.assertRaises(TypeError):
            patcher.AGY_SUPPORTED["1.5.29"] = {}
        for version, pin in patcher.AGY_SUPPORTED.items():
            with self.subTest(version=version):
                self.assertEqual(set(pin), {
                    "version", "url", "archive_size", "archive_sha512", "binary_size",
                    "unpatched_sha256", "patched_sha256", "patch_required",
                })
                self.assertEqual(pin["version"], version)
                self.assertRegex(pin["url"], (
                    r"\Ahttps://storage\.googleapis\.com/antigravity-public/antigravity-cli/"
                    + re.escape(version) + r"-\d+/linux-x64/cli_linux_x64\.tar\.gz\Z"
                ))
                for field, length in (("archive_sha512", 128), ("unpatched_sha256", 64), ("patched_sha256", 64)):
                    self.assertRegex(pin[field], rf"\A[0-9a-f]{{{length}}}\Z")
                self.assertGreater(pin["archive_size"], 0)
                self.assertGreater(pin["binary_size"], pin["archive_size"])
                if patcher.pin_requires_patch(pin):
                    self.assertNotEqual(pin["unpatched_sha256"], pin["patched_sha256"])
                else:
                    self.assertEqual(pin["unpatched_sha256"], pin["patched_sha256"])
                with self.assertRaises(TypeError):
                    pin["archive_size"] = 0

    def test_classify_agy_missing_nonregular_and_symlink(self):
        pin = patcher.AGY_SUPPORTED[patcher.AGY_DEFAULT_VERSION]
        with tempfile.TemporaryDirectory() as tmp:
            directory = Path(tmp)
            link = directory / "link"
            target = directory / "target"
            target.write_bytes(b"fixture")
            target.chmod(0o755)
            link.symlink_to(target)
            for path in (directory / "missing", directory, link):
                with self.subTest(path=path):
                    self.assertEqual(patcher.classify_agy(path, sha256=pin["patched_sha256"]), {
                        "present": False, "executable": False, "sha256": None,
                        "version": None, "patched": None, "supported": False,
                        "issue": "missing",
                    })

    def test_classify_agy_uses_digest_and_cached_digest_without_running_it(self):
        default = patcher.AGY_DEFAULT_VERSION
        fallback = "1.5.20"
        pin = patcher.AGY_SUPPORTED[default]
        pin_1531 = patcher.AGY_SUPPORTED["1.5.31"]
        pin_1527 = patcher.AGY_SUPPORTED["1.5.27"]
        cases = (
            (pin["unpatched_sha256"], default, False, None),
            ("56a248679cd7cacf5afe304b7bdfb9749149298e35b44eeecf558b22def4faa5", None, None, "unsupported"),
            (pin_1531["unpatched_sha256"], "1.5.31", False, "unpatched"),
            (pin_1531["patched_sha256"], "1.5.31", True, None),
            (pin_1527["unpatched_sha256"], "1.5.27", False, "unpatched"),
            (pin_1527["patched_sha256"], "1.5.27", True, None),
            (patcher.AGY_SUPPORTED[fallback]["patched_sha256"], fallback, True, None),
            ("0" * 64, None, None, "unsupported"),
        )
        with tempfile.TemporaryDirectory() as tmp:
            agy = Path(tmp) / "agy"
            agy.write_bytes(b"fixture")
            agy.chmod(0o755)
            with patch.object(patcher, "file_sha256", side_effect=AssertionError("must use cached digest")):
                for digest, version, patched, issue in cases:
                    with self.subTest(issue=issue, version=version):
                        self.assertEqual(patcher.classify_agy(agy, sha256=digest), {
                            "present": True, "executable": True, "sha256": digest,
                            "version": version, "patched": patched, "supported": version is not None,
                            "issue": issue,
                        })
            self.assertEqual(patcher.classify_agy(agy)["sha256"], hashlib.sha256(b"fixture").hexdigest())
            with patch.object(patcher, "file_sha256", side_effect=PermissionError()):
                self.assertEqual(patcher.classify_agy(agy)["issue"], "unsupported")
            with patch.object(patcher, "file_sha256", side_effect=FileNotFoundError()):
                self.assertEqual(patcher.classify_agy(agy)["issue"], "missing")
            agy.chmod(0o644)
            status = patcher.classify_agy(agy, sha256=pin["patched_sha256"])
            self.assertEqual(status["issue"], "not_executable")
            self.assertFalse(status["executable"])
            self.assertTrue(status["supported"])

    def test_x64_elf_patch_idempotent_backup_and_restore(self):
        with tempfile.TemporaryDirectory() as tmp:
            agy = Path(tmp) / "agy"
            raw = build_elf64(0x3E, b"\x90" * 16 + sample_x64_unpatched_seq() + b"\xc3")
            agy.write_bytes(raw)

            before = patcher.inspect_agy_patch(agy)
            self.assertEqual(before["state"], "unpatched")
            self.assertEqual(before["arch"], "x64")
            self.assertEqual(before["offset"], 0x1000 + 16 + 9)
            self.assertEqual(patcher.main(["status", "--require-patched", "--path", str(agy)]), 1)

            res1 = patcher.patch_agy(agy, create_backup=True)
            self.assertTrue(res1["changed"])
            self.assertEqual(res1["state"], "patched")
            self.assertEqual(res1["offset"], 0x1000 + 16 + 9)
            self.assertEqual(patcher.inspect_agy_patch(agy)["state"], "patched")
            self.assertEqual(patcher.main(["status", "--require-patched", "--path", str(agy)]), 0)
            self.assertEqual((Path(str(agy) + patcher.BAK)).read_bytes(), raw)

            # Second patch is idempotent.
            res2 = patcher.patch_agy(agy, create_backup=True)
            self.assertFalse(res2["changed"])
            self.assertEqual(res2["state"], "patched")

            # Restore brings back exact original bytes.
            restored = patcher.restore_agy(agy)
            self.assertTrue(restored["restored"])
            self.assertEqual(agy.read_bytes(), raw)
            self.assertEqual(patcher.inspect_agy_patch(agy)["state"], "unpatched")

    def test_arm64_elf_patch_requires_context_and_patches_4_bytes(self):
        with tempfile.TemporaryDirectory() as tmp:
            agy = Path(tmp) / "agy-arm64"
            raw = build_elf64(0xB7, b"\x1f\x20\x03\xd5" * 4 + sample_arm64_unpatched_seq())
            agy.write_bytes(raw)
            info = patcher.inspect_agy_patch(agy)
            self.assertEqual(info["state"], "unpatched")
            self.assertEqual(info["arch"], "arm64")

            res = patcher.patch_agy(agy, create_backup=False)
            self.assertTrue(res["changed"])
            self.assertEqual(patcher.inspect_agy_patch(agy)["state"], "patched")
            self.assertFalse(Path(str(agy) + patcher.BAK).exists())

    def test_agy_1_5_28_v2_x64_and_arm64_patch_idempotent_and_restore(self):
        with tempfile.TemporaryDirectory() as tmp:
            agy_x64 = Path(tmp) / "agy-1.5.28-x64"
            raw_x64 = build_elf64(0x3E, b"\x90" * 16 + sample_x64_v2_unpatched_seq() + b"\xc3")
            agy_x64.write_bytes(raw_x64)

            before = patcher.inspect_agy_patch(agy_x64)
            self.assertEqual(before["state"], "unpatched")
            self.assertEqual(before["arch"], "x64")
            self.assertEqual(before["offset"], 0x1000 + 16 + 9)

            res = patcher.patch_agy(agy_x64, create_backup=True)
            self.assertTrue(res["changed"])
            self.assertEqual(res["state"], "patched")
            self.assertFalse(patcher.patch_agy(agy_x64, create_backup=True)["changed"])
            self.assertEqual(patcher.inspect_agy_patch(agy_x64)["state"], "patched")
            self.assertTrue(patcher.restore_agy(agy_x64)["restored"])
            self.assertEqual(agy_x64.read_bytes(), raw_x64)

            agy_arm = Path(tmp) / "agy-1.5.28-arm64"
            raw_arm = build_elf64(0xB7, b"\x1f\x20\x03\xd5" * 4 + sample_arm64_v2_unpatched_seq())
            agy_arm.write_bytes(raw_arm)

            before_arm = patcher.inspect_agy_patch(agy_arm)
            self.assertEqual(before_arm["state"], "unpatched")
            self.assertEqual(before_arm["arch"], "arm64")
            res_arm = patcher.patch_agy(agy_arm, create_backup=False)
            self.assertTrue(res_arm["changed"])
            self.assertEqual(patcher.inspect_agy_patch(agy_arm)["state"], "patched")
            self.assertFalse(patcher.patch_agy(agy_arm, create_backup=False)["changed"])

    def test_rejects_non_executable_segment_ambiguous_and_symlinks(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            # Non-executable segment -> unknown
            non_exec = root / "nonexec"
            non_exec.write_bytes(build_elf64(0x3E, sample_x64_unpatched_seq(), executable=False))
            self.assertEqual(patcher.inspect_agy_patch(non_exec)["state"], "unknown")
            self.assertEqual(patcher.main(["status", "--require-patched", "--path", str(non_exec)]), 2)

            # Duplicate signature -> ambiguous -> unknown
            dup = root / "dup"
            seq = sample_x64_unpatched_seq()
            dup.write_bytes(build_elf64(0x3E, seq + b"\x90" * 8 + seq))
            self.assertEqual(patcher.inspect_agy_patch(dup)["state"], "unknown")
            with self.assertRaises(patcher.SignatureAmbiguous):
                patcher.patch_agy(dup)

            # Symlink rejected
            real = root / "real"
            real.write_bytes(build_elf64(0x3E, seq))
            link = root / "link"
            link.symlink_to(real)
            self.assertEqual(patcher.inspect_agy_patch(link)["state"], "unknown")
            with self.assertRaises(OSError):
                patcher.patch_agy(link)

    def test_post_patch_sha256_mismatch_rolls_back_4_bytes(self):
        with tempfile.TemporaryDirectory() as tmp:
            agy = Path(tmp) / "agy"
            raw = build_elf64(0x3E, sample_x64_unpatched_seq())
            agy.write_bytes(raw)
            with self.assertRaises(ValueError):
                patcher.patch_agy(agy, expected_patched_sha256="0" * 64)
            # File must be rolled back identically to original bytes.
            self.assertEqual(agy.read_bytes(), raw)
            self.assertEqual(patcher.inspect_agy_patch(agy)["state"], "unpatched")

    def test_fetch_default_gemini_auto_patches_staged_and_cached_agy(self):
        tag = "payload-2026.11.27-gemini-0.5.0"
        release_url = fetcher.RELEASE_BASE + "/" + tag
        agy_raw = build_elf64(0x3E, sample_x64_unpatched_seq())
        native_bytes = {
            "craggemini": b"craggemini-bin",
            "craggemini.payload.enc": b"encrypted-payload",
            "libagy_bridge.so": b"bridge-so",
            "crag-license-public.pem": b"pubkey-pem",
            "manifest.json": b'{"family":"crag","encrypted":true,"software_version":"0.5.0"}',
        }
        pins = {
            "tag": tag,
            "version": "0.5.0",
            "release": release_url,
            "assets": {
                name: {"size": len(raw), "sha256": hashlib.sha256(raw).hexdigest()}
                for name, raw in native_bytes.items()
            },
        }
        assets_by_url = {f"{release_url}/{name}": raw for name, raw in native_bytes.items()}

        def _patch_synth(path):
            patcher.patch_agy(path, create_backup=False)

        version = "1.5.27"
        pin = dict(fetcher.AGY_SUPPORTED[version], unpatched_sha256=hashlib.sha256(agy_raw).hexdigest())
        old_umask = os.umask(0o077)
        try:
            with (
                patch.object(gemini_agy_patch, "AGY_SUPPORTED", {version: pin}),
                patch.object(fetcher, "AGY_SUPPORTED", {version: pin}),
                tempfile.TemporaryDirectory() as tmp,
            ):
                root = Path(tmp)
                parent = root / "private"
                parent.mkdir(mode=0o700)
                os.chmod(parent, 0o700)
                reuse_agy = root / "existing-agy"
                reuse_agy.write_bytes(agy_raw)
                os.chmod(reuse_agy, 0o600)
                dest = parent / "pinned-dest"

                seen_states = []

                def _verify(stage, ver):
                    seen_states.append((ver, patcher.inspect_agy_patch(stage / "agy")["state"]))

                fetcher.prepare(
                    dest,
                    pins,
                    reuse_agy=reuse_agy,
                    opener=_FakeOpener(assets_by_url),
                    verify=_verify,
                    patch_agy=_patch_synth,
                )
                self.assertEqual(seen_states, [("0.5.0", "patched")])
                self.assertEqual(patcher.inspect_agy_patch(dest / "agy")["state"], "patched")

                # Re-running against an already-cached dir whose agy was reverted to unpatched
                # must auto-patch it before verify().
                (dest / "agy").write_bytes(agy_raw)
                os.chmod(dest / "agy", 0o600)
                self.assertEqual(patcher.inspect_agy_patch(dest / "agy")["state"], "unpatched")
                fetcher.prepare(
                    dest,
                    pins,
                    reuse_agy=reuse_agy,
                    opener=_FakeOpener(assets_by_url),
                    verify=_verify,
                    patch_agy=_patch_synth,
                )
                self.assertEqual(seen_states[-1], ("0.5.0", "patched"))
                self.assertEqual(patcher.inspect_agy_patch(dest / "agy")["state"], "patched")
        finally:
            os.umask(old_umask)

    def test_maintenance_assess_and_ensure_staged_agy_patch(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            current = root / "current"
            current.mkdir()
            agy = current / "agy"
            agy.write_bytes(build_elf64(0x3E, sample_x64_unpatched_seq()))

            daemon = maintenance_mod.Maintenance.__new__(maintenance_mod.Maintenance)
            daemon.current = current
            daemon.guard = threading.Lock()
            daemon.agy_patch_status = None
            daemon.agy_patch_cache = None

            with patch.object(maintenance_mod, "require_root", side_effect=lambda p, _k: p.lstat()):
                self.assertEqual(
                    daemon.assess_agy_patch(),
                    ("fail", "gemini_maintenance_agy_patch_missing"),
                )
                changed = daemon.ensure_staged_agy_patched(current)
                self.assertTrue(changed)
                self.assertEqual(daemon.assess_agy_patch(), ("pass", None))
                self.assertFalse(daemon.ensure_staged_agy_patched(current))

                # Missing agy -> warning
                agy.unlink()
                self.assertEqual(
                    daemon.assess_agy_patch(),
                    ("warning", "gemini_payload_not_installed"),
                )

    def test_host_installed_agy_sha256_and_patch_status(self):
        with tempfile.TemporaryDirectory() as tmp:
            payload = Path(tmp)
            agy = payload / "agy"
            agy.write_bytes(build_elf64(0x3E, sample_x64_unpatched_seq()))

            host = host_mod.Host.__new__(host_mod.Host)
            host.payload = payload
            self.assertEqual(host.agy_patch_status()["state"], "unpatched")

            patcher.patch_agy(agy, create_backup=False)
            self.assertEqual(host.agy_patch_status()["state"], "patched")

            with patch.object(host_mod, "agy_file_sha256", return_value=patcher.AGY_PATCHED_SHA256):
                host._agy_inspect_cache = None
                self.assertEqual(host.installed_agy_sha256(), patcher.AGY_PATCHED_SHA256)

            with patch.object(host_mod, "agy_file_sha256", return_value=patcher.AGY_UNPATCHED_SHA256):
                host._agy_inspect_cache = None
                self.assertEqual(host.installed_agy_sha256(), patcher.AGY_UNPATCHED_SHA256)

            # Dynamic binding: any valid 64-hex digest for a newer agy (e.g. 1.5.20+) must be returned verbatim.
            newer_sha = "1" * 64
            with patch.object(host_mod, "agy_file_sha256", return_value=newer_sha):
                host._agy_inspect_cache = None
                self.assertEqual(host.installed_agy_sha256(), newer_sha)

    def test_agy_1527_pinned_install_and_4b_eligibility_patch(self):
        import tarfile

        raw = build_elf64(0x3E, b"\x90" * 32 + sample_x64_unpatched_seq() + b"\xc3")
        tar_buf = io.BytesIO()
        with tarfile.open(fileobj=tar_buf, mode="w:gz") as archive:
            info = tarfile.TarInfo(name="antigravity")
            info.size = len(raw)
            archive.addfile(info, io.BytesIO(raw))
        archive_bytes = tar_buf.getvalue()
        offset = 0x1000 + 32 + 9
        patched = raw[:offset] + b"\x48\x85\xc9\x90" + raw[offset + 4:]
        version = "1.5.27"
        pin = dict(
            fetcher.AGY_SUPPORTED[version],
            archive_size=len(archive_bytes),
            archive_sha512=hashlib.sha512(archive_bytes).hexdigest(),
            binary_size=len(raw),
            unpatched_sha256=hashlib.sha256(raw).hexdigest(),
            patched_sha256=hashlib.sha256(patched).hexdigest(),
        )
        opener = _FakeOpener({pin["url"]: archive_bytes})
        with patch.object(fetcher, "AGY_SUPPORTED", {version: pin}), tempfile.TemporaryDirectory() as tmp:
            dest = Path(tmp) / "agy"
            for _ in range(2):
                self.assertEqual(fetcher.install_pinned_agy(dest, version, opener=opener), version)
                self.assertEqual(dest.read_bytes(), patched)
                status = patcher.inspect_agy_patch(dest)
                self.assertEqual((status["state"], status["arch"], status["offset"]), ("patched", "x64", offset))

    def test_agy_160_stock_install_never_patches_and_passes_inspection_and_maintenance(self):
        import tarfile

        raw = build_elf64(0x3E, b"\x90" * 32 + sample_x64_v2_unpatched_seq() + b"\xc3")
        raw_sha = hashlib.sha256(raw).hexdigest()
        tar_buf = io.BytesIO()
        with tarfile.open(fileobj=tar_buf, mode="w:gz") as archive:
            info = tarfile.TarInfo(name="antigravity")
            info.size = len(raw)
            archive.addfile(info, io.BytesIO(raw))
        archive_bytes = tar_buf.getvalue()
        version = "1.6.0"
        pin = dict(
            fetcher.AGY_SUPPORTED[version],
            archive_size=len(archive_bytes),
            archive_sha512=hashlib.sha512(archive_bytes).hexdigest(),
            binary_size=len(raw),
            unpatched_sha256=raw_sha,
            patched_sha256=raw_sha,
            patch_required=False,
        )
        opener = _FakeOpener({pin["url"]: archive_bytes})
        with (
            patch.object(fetcher, "AGY_SUPPORTED", {version: pin}),
            patch.object(patcher, "AGY_SUPPORTED", {version: pin}),
            patch.object(gemini_agy_patch, "AGY_SUPPORTED", {version: pin}),
            tempfile.TemporaryDirectory() as tmp,
        ):
            root = Path(tmp)
            dest = root / "agy"
            # Must install byte-identical unmodified binary without invoking patch_agy.
            self.assertEqual(
                fetcher.install_pinned_agy(
                    dest,
                    version,
                    opener=opener,
                    patch_agy=Mock(side_effect=AssertionError("stock 1.6.0 must never be patched")),
                ),
                version,
            )
            self.assertEqual(dest.read_bytes(), raw)
            status = patcher.inspect_agy_patch(dest)
            self.assertEqual(status["state"], "stock")
            self.assertEqual(status["version"], "1.6.0")
            self.assertEqual(status["sha256"], raw_sha)
            self.assertEqual(patcher.main(["status", "--require-patched", "--path", str(dest)]), 0)
            self.assertEqual(patcher.main(["status", "--require-verified", "--path", str(dest)]), 0)
            with self.assertRaisesRegex(ValueError, "must remain unmodified"):
                patcher.patch_agy(dest, create_backup=False)
            self.assertEqual(dest.read_bytes(), raw)

            # Maintenance assess_agy_patch passes and ensure_staged_agy_patched is a no-op.
            daemon = maintenance_mod.Maintenance.__new__(maintenance_mod.Maintenance)
            daemon.current = root
            daemon.guard = threading.Lock()
            daemon.agy_patch_status = None
            daemon.agy_patch_cache = None
            with patch.object(maintenance_mod, "require_root", side_effect=lambda p, _k: p.lstat()):
                self.assertEqual(daemon.assess_agy_patch(), ("pass", None))
                self.assertFalse(daemon.ensure_staged_agy_patched(root))
                self.assertEqual(dest.read_bytes(), raw)

            # Host logs verified unmodified binary (no "NOT applied" warning).
            host = host_mod.Host.__new__(host_mod.Host)
            host.payload = root
            output = io.StringIO()
            with redirect_stderr(output):
                host._log_agy_patch_status()
            self.assertIn("unmodified official binary", output.getvalue())
            self.assertNotIn("NOT applied", output.getvalue())

    def test_agy_161_stock_install_never_patches_and_passes_inspection_and_maintenance(self):
        import tarfile

        raw = build_elf64(0x3E, b"\x90" * 32 + sample_x64_v2_unpatched_seq() + b"\xc3")
        raw_sha = hashlib.sha256(raw).hexdigest()
        tar_buf = io.BytesIO()
        with tarfile.open(fileobj=tar_buf, mode="w:gz") as archive:
            info = tarfile.TarInfo(name="antigravity")
            info.size = len(raw)
            archive.addfile(info, io.BytesIO(raw))
        archive_bytes = tar_buf.getvalue()
        version = "1.6.7"
        pin = dict(
            fetcher.AGY_SUPPORTED[version],
            archive_size=len(archive_bytes),
            archive_sha512=hashlib.sha512(archive_bytes).hexdigest(),
            binary_size=len(raw),
            unpatched_sha256=raw_sha,
            patched_sha256=raw_sha,
            patch_required=False,
        )
        opener = _FakeOpener({pin["url"]: archive_bytes})
        with (
            patch.object(fetcher, "AGY_SUPPORTED", {version: pin}),
            patch.object(patcher, "AGY_SUPPORTED", {version: pin}),
            patch.object(gemini_agy_patch, "AGY_SUPPORTED", {version: pin}),
            tempfile.TemporaryDirectory() as tmp,
        ):
            root = Path(tmp)
            dest = root / "agy"
            self.assertEqual(
                fetcher.install_pinned_agy(
                    dest,
                    opener=opener,
                    patch_agy=Mock(side_effect=AssertionError("stock 1.6.7 must never be patched")),
                ),
                version,
            )
            self.assertEqual(dest.read_bytes(), raw)
            classified = patcher.classify_agy(dest)
            self.assertEqual(
                (classified["version"], classified["supported"], classified["patched"], classified["issue"]),
                ("1.6.7", True, False, None),
            )
            status = patcher.inspect_agy_patch(dest)
            self.assertEqual(status["state"], "stock")
            self.assertEqual(status["version"], "1.6.7")
            self.assertEqual(status["sha256"], raw_sha)
            self.assertEqual(patcher.main(["status", "--require-patched", "--path", str(dest)]), 0)
            self.assertEqual(patcher.main(["status", "--require-verified", "--path", str(dest)]), 0)
            with self.assertRaisesRegex(ValueError, "must remain unmodified"):
                patcher.patch_agy(dest, create_backup=False)
            self.assertEqual(dest.read_bytes(), raw)

            daemon = maintenance_mod.Maintenance.__new__(maintenance_mod.Maintenance)
            daemon.current = root
            daemon.guard = threading.Lock()
            daemon.agy_patch_status = None
            daemon.agy_patch_cache = None
            with patch.object(maintenance_mod, "require_root", side_effect=lambda p, _k: p.lstat()):
                self.assertEqual(daemon.assess_agy_patch(), ("pass", None))
                self.assertFalse(daemon.ensure_staged_agy_patched(root))
                self.assertEqual(dest.read_bytes(), raw)

    def test_resolve_payload_agy_policy_follows_kernel_capabilities_not_software_version(self):
        # 0.6.64-like kernel (even with an arbitrary high software_version): only 1.6.0 gate -> capped at 1.6.0.
        manifest_160_only = {
            "family": "crag",
            "encrypted": True,
            "software_version": "9.9.9",
            "min_agy_version": "1.6.0",
            "capabilities": ["agy_1_6_0_canonical_gate_v1", "rolling_spec_lock_v1"],
            "protocol_capabilities": {
                "agy_1_6_0_canonical_gate_v1": True,
                "min_agy_version": "1.6.0",
            },
            "sha256": {
                "agy": patcher.AGY_SUPPORTED["1.6.0"]["unpatched_sha256"],
            },
        }
        pol_160 = patcher.resolve_payload_agy_policy(manifest_160_only)
        self.assertEqual(pol_160["min_version"], "1.6.0")
        self.assertEqual(pol_160["max_version"], "1.6.0")
        self.assertEqual(pol_160["target_version"], "1.6.0")
        self.assertEqual(pol_160["allowed_versions"], ("1.6.0",))
        self.assertTrue(pol_160["require_target"])

        # Even if a 1.6.0-only canonical-gate manifest carries a stale/mismatched 1.6.1 sha256.agy,
        # the canonical gate remains authoritative and refuses to widen the supported pool to 1.6.1.
        manifest_160_stale_161_digest = dict(
            manifest_160_only,
            sha256={"agy": patcher.AGY_SUPPORTED["1.6.1"]["unpatched_sha256"]},
        )
        pol_160_stale = patcher.resolve_payload_agy_policy(manifest_160_stale_161_digest)
        self.assertEqual(pol_160_stale["target_version"], "1.6.0")
        self.assertEqual(pol_160_stale["max_version"], "1.6.0")
        self.assertEqual(pol_160_stale["allowed_versions"], ("1.6.0",))

        # 0.6.65-like kernel (even with a low software_version or 1.6.0 sha256.agy): 1.6.1 gate -> prefers 1.6.1.
        manifest_161_cap = {
            "family": "crag",
            "encrypted": True,
            "software_version": "0.1.0",
            "min_agy_version": "1.6.0",
            "capabilities": [
                "agy_1_6_0_canonical_gate_v1",
                "agy_1_6_1_canonical_gate_v1",
                "native_office_documents_v1",
                "native_media_options_v1",
            ],
            "protocol_capabilities": {
                "agy_1_6_0_canonical_gate_v1": True,
                "agy_1_6_1_canonical_gate_v1": True,
                "native_media_options_min_agy_version": "1.6.1",
                "min_agy_version": "1.6.0",
            },
            "sha256": {
                "agy": patcher.AGY_SUPPORTED["1.6.0"]["unpatched_sha256"],
            },
        }
        pol_161 = patcher.resolve_payload_agy_policy(manifest_161_cap)
        self.assertEqual(pol_161["min_version"], "1.6.0")
        self.assertEqual(pol_161["max_version"], "1.6.1")
        self.assertEqual(pol_161["target_version"], "1.6.1")
        self.assertEqual(pol_161["allowed_versions"], ("1.6.1", "1.6.0"))
        self.assertTrue(pol_161["require_target"])

        # 0.6.66-like kernel: 1.6.7 canonical gate + request gzip + HEIC -> prefers 1.6.7.
        manifest_167_cap = {
            "family": "crag",
            "encrypted": True,
            "software_version": "0.6.66",
            "min_agy_version": "1.6.0",
            "capabilities": [
                "agy_1_6_0_canonical_gate_v1",
                "agy_1_6_1_canonical_gate_v1",
                "agy_1_6_7_canonical_gate_v1",
                "request_body_gzip_v1",
                "native_heic_images_v1",
            ],
            "protocol_capabilities": {
                "agy_1_6_0_canonical_gate_v1": True,
                "agy_1_6_1_canonical_gate_v1": True,
                "agy_1_6_7_canonical_gate_v1": True,
                "request_body_gzip_v1": True,
                "request_gzip_min_bytes": 1024,
                "native_heic_images_min_agy_version": "1.6.5",
                "min_agy_version": "1.6.0",
            },
            "sha256": {
                "agy": patcher.AGY_SUPPORTED["1.6.7"]["unpatched_sha256"],
            },
        }
        pol_167 = patcher.resolve_payload_agy_policy(manifest_167_cap)
        self.assertEqual(pol_167["min_version"], "1.6.0")
        self.assertEqual(pol_167["max_version"], "1.6.7")
        self.assertEqual(pol_167["target_version"], "1.6.7")
        self.assertEqual(pol_167["allowed_versions"], ("1.6.7", "1.6.1", "1.6.0"))
        self.assertTrue(pol_167["require_target"])

    def test_agy_1531_pinned_install_and_v2_4b_eligibility_patch(self):
        import tarfile

        raw = build_elf64(0x3E, b"\x90" * 32 + sample_x64_v2_unpatched_seq() + b"\xc3")
        tar_buf = io.BytesIO()
        with tarfile.open(fileobj=tar_buf, mode="w:gz") as archive:
            info = tarfile.TarInfo(name="antigravity")
            info.size = len(raw)
            archive.addfile(info, io.BytesIO(raw))
        archive_bytes = tar_buf.getvalue()
        offset = 0x1000 + 32 + 9
        patched = raw[:offset] + b"\x48\x85\xc9\x90" + raw[offset + 4:]
        version = "1.5.31"
        pin = dict(
            fetcher.AGY_SUPPORTED[version],
            archive_size=len(archive_bytes),
            archive_sha512=hashlib.sha512(archive_bytes).hexdigest(),
            binary_size=len(raw),
            unpatched_sha256=hashlib.sha256(raw).hexdigest(),
            patched_sha256=hashlib.sha256(patched).hexdigest(),
        )
        opener = _FakeOpener({pin["url"]: archive_bytes})
        with patch.object(fetcher, "AGY_SUPPORTED", {version: pin}), tempfile.TemporaryDirectory() as tmp:
            dest = Path(tmp) / "agy"
            for _ in range(2):
                self.assertEqual(fetcher.install_pinned_agy(dest, version, opener=opener), version)
                self.assertEqual(dest.read_bytes(), patched)
                status = patcher.inspect_agy_patch(dest)
                self.assertEqual(
                    (status["state"], status["arch"], status["offset"], status["gate"]),
                    ("patched", "x64", offset, "eligibility off (x64 v2)"),
                )

    def test_host_payload_missing_agy_and_other_failures_remain_distinct(self):
        with tempfile.TemporaryDirectory() as tmp:
            host = host_mod.Host.__new__(host_mod.Host)
            host.payload = Path(tmp)
            agy = host.payload / "agy"
            binary = host.payload / "craggemini"
            for name in host_mod.CRAG_PAYLOAD_FILES:
                if name != "agy":
                    (host.payload / name).write_bytes(b"fixture")
            binary.chmod(0o755)
            with patch.object(host, "is_crag_encrypted_payload", return_value=True):
                with self.assertRaises(host_mod.Failure) as error:
                    host.load_payload()
                self.assertEqual((error.exception.status, error.exception.code), (503, "gemini_agy_missing"))
                self.assertEqual((host.payload_state, host.payload_issue), ("not_configured", "gemini_agy_missing"))
                agy.write_bytes(b"fixture")
                host.inspect_payload()
                self.assertEqual(host.payload_issue, "gemini_payload_incomplete")
                agy.chmod(0o755)
                (host.payload / "libagy_bridge.so").unlink()
                host.inspect_payload()
                self.assertEqual(host.payload_issue, "gemini_payload_incomplete")

    def test_host_logs_unsupported_agy_once_per_digest(self):
        with tempfile.TemporaryDirectory() as tmp:
            host = host_mod.Host.__new__(host_mod.Host)
            host.payload = Path(tmp)
            agy = host.payload / "agy"
            agy.write_bytes(b"fixture")
            agy.chmod(0o755)
            output = io.StringIO()
            with patch.object(host_mod, "check_root_owned"), redirect_stderr(output):
                host._log_agy_patch_status()
                host._log_agy_patch_status()
                self.assertEqual(output.getvalue().count("WARNING:"), 1)
                for text in ("按摘要严格匹配", "推理时会被拒绝", "prepare-gemini", "默认 1.6.7"):
                    self.assertIn(text, output.getvalue())
                agy.write_bytes(b"new fixture")
                host._log_agy_patch_status()
                self.assertEqual(output.getvalue().count("WARNING:"), 2)

    def test_host_below_minimum_still_reports_compatibility_and_points_to_maintenance(self):
        with tempfile.TemporaryDirectory() as tmp:
            host = host_mod.Host.__new__(host_mod.Host)
            host.directory = Path(tmp)
            host.lock = threading.RLock()
            proxy = "socks5h://192.0.2.1:1080"
            host.environments = {"fixture": {"proxy_id": "fixture", "auth_state": "authorized", "call_models": ["gemini-fixture"]}}
            worker = Mock(
                _ever_ready=True, _last_health={"agy_version": "1.5.9"}, pool_mode=False,
                socket_path="/unused.sock", native_token="fixture",
            )
            worker.is_severely_unhealthy.return_value = False
            output = io.StringIO()
            body = {"id": "fixture", "proxy_id": "fixture", "proxy_url": proxy, "model": "gemini-fixture"}
            with (
                patch.object(host, "_observe_egress_ip"),
                patch.object(host_mod, "verify_proxy_sha256"),
                patch.object(host, "operation_account", return_value=(None, None, None)),
                patch.object(host, "_use_sharded_daemon", return_value=False),
                patch.object(host, "_acquire_native_session", return_value=worker),
                patch.object(host, "_expose_direct_socket", return_value=True),
                redirect_stderr(output),
            ):
                result = host.request("infer-target", body)
            self.assertTrue(result["direct"])
            self.assertEqual(result["protocol_capabilities"], {
                "agy_version": "1.5.9", "min_agy_version": "1.6.0", "agy_version_compatible": False,
            })
            self.assertIn("prepare-gemini", output.getvalue())


if __name__ == "__main__":
    unittest.main()
