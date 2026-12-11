"""Unit tests for Antigravity CLI (agy) eligibility patcher, auto-patch, and checks."""

import hashlib
import importlib.util
import io
import json
import os
from pathlib import Path
import struct
import tempfile
import threading
import unittest
from unittest.mock import patch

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

        orig_agy_sha = fetcher.AGY_BINARY_SHA256
        fetcher.AGY_BINARY_SHA256 = hashlib.sha256(agy_raw).hexdigest()
        old_umask = os.umask(0o077)
        try:
            with tempfile.TemporaryDirectory() as tmp:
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
            fetcher.AGY_BINARY_SHA256 = orig_agy_sha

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

    def test_agy_1527_manifest_upgrade_and_4b_eligibility_patch(self):
        import tarfile

        agy_1527_raw = build_elf64(0x3E, b"\x90" * 32 + sample_x64_unpatched_seq() + b"\xc3")
        tar_buf = io.BytesIO()
        with tarfile.open(fileobj=tar_buf, mode="w:gz") as tf:
            info = tarfile.TarInfo(name="antigravity")
            info.size = len(agy_1527_raw)
            info.mode = 0o755
            tf.addfile(info, io.BytesIO(agy_1527_raw))
        archive_bytes = tar_buf.getvalue()
        archive_sha512 = hashlib.sha512(archive_bytes).hexdigest()
        archive_url = (
            "https://storage.googleapis.com/antigravity-public/antigravity-cli/"
            "1.5.27-6126849739325440/linux-x64/cli_linux_x64.tar.gz"
        )
        manifest_bytes = json.dumps(
            {
                "version": "1.5.27",
                "url": archive_url,
                "sha512": archive_sha512,
            }
        ).encode("utf-8")
        opener = _FakeOpener(
            {
                fetcher.AGY_MANIFEST_URL: manifest_bytes,
                archive_url: archive_bytes,
            }
        )
        resolved = fetcher.resolve_latest_agy_manifest(opener)
        self.assertEqual(resolved["version"], "1.5.27")
        self.assertEqual(resolved["sha512"], archive_sha512)

        with tempfile.TemporaryDirectory() as tmp:
            dest_agy = Path(tmp) / "agy"
            with patch.object(fetcher, "detect_agy_version", return_value="1.5.27"):
                ver, updated = fetcher.upgrade_agy_in_place(dest_agy, opener=opener)
                self.assertEqual(ver, "1.5.27")
                self.assertTrue(updated)
                status = patcher.inspect_agy_patch(dest_agy)
                self.assertEqual(status["state"], "patched")
                self.assertEqual(status["arch"], "x64")
                self.assertEqual(status["offset"], 0x1000 + 32 + 9)

                # Idempotent when already at 1.5.27 and patched
                ver2, updated2 = fetcher.upgrade_agy_in_place(dest_agy, opener=opener)
                self.assertEqual(ver2, "1.5.27")
                self.assertFalse(updated2)


if __name__ == "__main__":
    unittest.main()
