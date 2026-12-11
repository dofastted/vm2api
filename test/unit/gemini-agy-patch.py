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
        self.assertEqual(list(patcher.AGY_SUPPORTED), ["1.5.27", "1.5.20"])
        self.assertEqual(patcher.AGY_DEFAULT_VERSION, "1.5.27")
        self.assertIn(patcher.AGY_DEFAULT_VERSION, patcher.AGY_SUPPORTED)
        with self.assertRaises(TypeError):
            patcher.AGY_SUPPORTED["1.5.29"] = {}
        for version, pin in patcher.AGY_SUPPORTED.items():
            with self.subTest(version=version):
                self.assertEqual(set(pin), {
                    "version", "url", "archive_size", "archive_sha512", "binary_size",
                    "unpatched_sha256", "patched_sha256",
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
                self.assertNotEqual(pin["unpatched_sha256"], pin["patched_sha256"])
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
                        "default": False, "issue": "missing",
                    })

    def test_classify_agy_uses_digest_and_cached_digest_without_running_it(self):
        default = patcher.AGY_DEFAULT_VERSION
        fallback = "1.5.20"
        pin = patcher.AGY_SUPPORTED[default]
        cases = (
            (pin["unpatched_sha256"], default, False, "unpatched"),
            (pin["patched_sha256"], default, True, None),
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
                            "default": version == default, "issue": issue,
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

    def test_status_cli_json_supported_and_legacy_require_patched(self):
        with tempfile.TemporaryDirectory() as tmp:
            agy = Path(tmp) / "agy"
            agy.write_bytes(build_elf64(0x3E, sample_x64_unpatched_seq()))
            agy.chmod(0o755)
            args = ["status", "--path", str(agy)]
            unpatched = patcher.file_sha256(agy)
            output = io.StringIO()
            with redirect_stdout(output):
                self.assertEqual(patcher.main([*args, "--json"]), 0)
            self.assertEqual(json.loads(output.getvalue()), {
                **patcher.inspect_agy_patch(agy), **patcher.classify_agy(agy),
            })
            pin = dict(patcher.AGY_SUPPORTED[patcher.AGY_DEFAULT_VERSION], unpatched_sha256=unpatched)
            with patch.object(patcher, "AGY_SUPPORTED", {pin["version"]: pin}), redirect_stdout(io.StringIO()):
                self.assertEqual(patcher.main([*args, "--require-supported"]), 0)
                self.assertEqual(patcher.main([*args, "--require-patched", "--require-supported"]), 1)
            patcher.patch_agy(agy, create_backup=False)
            with redirect_stdout(io.StringIO()):
                self.assertEqual(patcher.main([*args, "--require-patched"]), 0)
                self.assertNotEqual(patcher.main([*args, "--require-supported"]), 0)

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

        version = fetcher.AGY_DEFAULT_VERSION
        pin = dict(fetcher.AGY_SUPPORTED[version], unpatched_sha256=hashlib.sha256(agy_raw).hexdigest())
        old_umask = os.umask(0o077)
        try:
            with patch.object(gemini_agy_patch, "AGY_SUPPORTED", {version: pin}), tempfile.TemporaryDirectory() as tmp:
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
                self.assertEqual(fetcher.install_pinned_agy(dest, opener=opener), version)
                self.assertEqual(dest.read_bytes(), patched)
                status = patcher.inspect_agy_patch(dest)
                self.assertEqual((status["state"], status["arch"], status["offset"]), ("patched", "x64", offset))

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

    def test_host_list_and_daemon_status_report_unsupported_without_blocking(self):
        with tempfile.TemporaryDirectory() as tmp:
            host = host_mod.Host.__new__(host_mod.Host)
            host.payload = Path(tmp)
            host.public_key = host.payload / "crag-license-public.pem"
            host.lock = threading.RLock()
            host.verified_payload = None
            host.runtime_policy = {}
            host.environments = {}
            host.daemon_shards = {}
            host.native_sessions = {}
            for name in host_mod.CRAG_PAYLOAD_FILES:
                (host.payload / name).write_bytes(b"fixture")
            agy = host.payload / "agy"
            agy.chmod(0o755)
            (host.payload / "craggemini").chmod(0o755)
            output = io.StringIO()
            with (
                patch.object(host, "is_crag_encrypted_payload", return_value=True),
                patch.object(host_mod, "read_root_file", return_value=b"fixture"),
                patch.object(host_mod, "check_root_owned"),
                patch.object(host, "verify_payload", return_value="0.1.0"),
                patch.object(host, "oauth_runtime_issue", return_value=None),
                patch.object(host, "installed_agy_version", return_value="1.5.29"),
                patch.object(host_mod, "agy_file_sha256", wraps=host_mod.agy_file_sha256) as digest,
                patch.object(gemini_agy_patch, "file_sha256", side_effect=AssertionError("host must pass cached SHA-256")),
                redirect_stderr(output),
            ):
                expected = {
                    "version": "1.5.29", "state": "unsupported", "patched": None,
                    "supported": False, "default": False, "default_version": "1.5.27",
                    "supported_versions": ["1.5.27", "1.5.20"],
                }
                self.assertEqual(host.payload_config()[:2], (host.payload, True))
                listed = host.request("list", {})
                self.assertEqual(listed["payload_state"], "installed")
                self.assertEqual(listed["agy"], expected)
                self.assertEqual(host.request("daemon-status", {})["agy"], expected)
                self.assertEqual(digest.call_count, 1)
                self.assertEqual(output.getvalue().count("WARNING:"), 1)
                self.assertIn("按摘要严格匹配", output.getvalue())
                self.assertIn("推理时会被拒绝", output.getvalue())
                self.assertIn("设置 → Gemini 维护", output.getvalue())
                self.assertIn("默认 1.5.27", output.getvalue())
                agy.write_bytes(b"new fixture")
                host.request("daemon-status", {})
                self.assertEqual(digest.call_count, 2)
                self.assertEqual(output.getvalue().count("WARNING:"), 2)

    def test_host_agy_status_prefers_digest_version_to_runtime_version(self):
        with tempfile.TemporaryDirectory() as tmp:
            host = host_mod.Host.__new__(host_mod.Host)
            host.payload = Path(tmp)
            agy = host.payload / "agy"
            agy.write_bytes(b"fixture")
            agy.chmod(0o755)
            pin = patcher.AGY_SUPPORTED["1.5.20"]
            with (
                patch.object(host, "_inspect_installed_agy", return_value=(pin["patched_sha256"], {})),
                patch.object(host, "installed_agy_version", side_effect=AssertionError("matched digest")),
            ):
                status = host.agy_status()
                self.assertEqual((status["state"], status["version"]), ("ok", "1.5.20"))
                self.assertTrue(status["patched"])
                self.assertTrue(status["supported"])
                self.assertFalse(status["default"])

    def test_host_does_not_execute_untrusted_agy_for_version(self):
        with tempfile.TemporaryDirectory() as tmp:
            host = host_mod.Host.__new__(host_mod.Host)
            host.payload = Path(tmp)
            agy = host.payload / "agy"
            agy.write_bytes(b"\x7fELF fixture")
            agy.chmod(0o755)
            probe = Mock(returncode=0, stdout="1.5.29\n")
            with patch.object(host_mod.subprocess, "run", return_value=probe) as run:
                with patch.object(host_mod, "check_root_owned", side_effect=RuntimeError("untrusted agy")):
                    self.assertIsNone(host.installed_agy_version())
                    run.assert_not_called()
                with patch.object(host_mod, "check_root_owned"):
                    self.assertEqual(host.installed_agy_version(), "1.5.29")
                    run.assert_called_once()

    def test_host_version_probe_tolerates_non_utf8_output(self):
        with tempfile.TemporaryDirectory() as tmp:
            host = host_mod.Host.__new__(host_mod.Host)
            host.payload = Path(tmp)
            agy = host.payload / "agy"
            agy.write_bytes(b"\x7fELF fixture")
            agy.chmod(0o755)
            with (
                patch.object(host_mod, "check_root_owned"),
                patch.object(host_mod.subprocess, "run", side_effect=UnicodeDecodeError("utf-8", b"\xff", 0, 1, "bad byte")),
            ):
                self.assertIsNone(host.installed_agy_version())

    def test_host_version_probe_does_not_open_nonregular_agy(self):
        with tempfile.TemporaryDirectory() as tmp:
            host = host_mod.Host.__new__(host_mod.Host)
            host.payload = Path(tmp)
            (host.payload / "agy").mkdir(mode=0o755)
            with patch.object(host_mod, "check_root_owned"), patch.object(Path, "open") as opened:
                self.assertIsNone(host.installed_agy_version())
                opened.assert_not_called()

    def test_host_below_minimum_still_reports_compatibility_and_points_to_maintenance(self):
        with tempfile.TemporaryDirectory() as tmp:
            host = host_mod.Host.__new__(host_mod.Host)
            host.directory = Path(tmp)
            host.lock = threading.RLock()
            proxy = "socks5h://192.0.2.1:1080"
            host.environments = {"fixture": {"proxy_id": "fixture", "call_models": ["gemini-fixture"]}}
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
                "agy_version": "1.5.9", "min_agy_version": "1.5.20", "agy_version_compatible": False,
            })
            self.assertIn("设置 → Gemini 维护", output.getvalue())
            self.assertNotIn("--agy-only", output.getvalue())


if __name__ == "__main__":
    unittest.main()
