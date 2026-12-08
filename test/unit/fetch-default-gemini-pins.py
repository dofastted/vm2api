"""read_pins derives the release from deploy/payload.json rather than a constant.

A hardcoded VERSION used to be a second source of truth that had to be bumped in
lockstep with the manifest, and it drifted across three releases (#1677): the
manifest moved to gemini 0.4.1, 0.4.2 and 0.4.3 while the script still said 0.3.0,
so read_pins rejected the manifest it ships with and prepare-gemini could not
prepare anything. These tests pin the derivation, and the tag's shape, because the
tag now comes from a file and is interpolated into a download URL.
"""

import hashlib
import io
import json
import os
import subprocess
import sys
import tempfile
from importlib.util import module_from_spec, spec_from_file_location
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
spec = spec_from_file_location("fetch_default_gemini", ROOT / "scripts/fetch-default-gemini.py")
impl = module_from_spec(spec)
spec.loader.exec_module(impl)

MANIFEST = ROOT / "deploy/payload.json"
RELEASE_PREFIX = "https://dl.vm2api.org/v1/download/craggemini/linux-amd64/"


def legacy_default():
    return {
        "tag": "payload-2030.01.02-gemini-9.8.7",
        "assets": {
            name: {"size": 1, "sha256": "a" * 64}
            for name in impl.NATIVE_ASSETS
        },
    }


def write_manifest(directory, default):
    path = Path(directory) / "payload.json"
    path.write_text(json.dumps({"geminiDefaultLinuxAmd64": default}), encoding="utf-8")
    return path


def test_shipped_manifest_is_local_only_and_keeps_public_key_trust():
    data = json.loads(MANIFEST.read_text())
    assert "geminiDefaultLinuxAmd64" not in data
    pin = data["geminiPublicKeyPin"]
    assert pin["crag-license-public.pem"] == {
        "size": 113,
        "sha256": "f6e3ef3a50fd49abd4ce3519db512af74fc438b47b1bbec83f6602ebe4b3930a",
    }
    assert pin["issuer_public_key_id"] == "f9572077c22c290ce6e38df9f89d6da82bae08a84542645f2a9f67dff69e01c4"
    assert hashlib.sha256(pin["issuer_public_key_pem"].encode("utf-8")).hexdigest() == pin["crag-license-public.pem"]["sha256"]
    assert "tag" not in pin and "assets" not in pin
    # The only Gemini metadata is the trust anchor, never a public download descriptor.
    remainder = {key: value for key, value in data.items() if key != "geminiPublicKeyPin"}
    assert "gemini" not in json.dumps(remainder).lower()


def test_missing_default_exits_with_local_source_guidance_without_traceback():
    with tempfile.TemporaryDirectory() as directory:
        result = subprocess.run(
            [sys.executable, "-B", str(ROOT / "scripts/fetch-default-gemini.py"),
             "--manifest", str(MANIFEST), "--dest", str(Path(directory) / "payload"),
             "--subscription-dir", str(Path(directory) / "no-sub")],
            capture_output=True, text=True, timeout=10,
        )
    assert result.returncode == 3, (result.returncode, result.stdout, result.stderr)
    assert "gemini_purchase_required" in result.stderr, result.stderr
    assert "Traceback" not in result.stderr, result.stderr


def test_follows_the_manifest_to_a_different_version():
    """No constant left to drift: a manifest naming another release is honoured."""
    default = legacy_default()
    moved = dict(default, tag="payload-2030.01.02-gemini-9.8.7")
    with tempfile.TemporaryDirectory() as directory:
        pins = impl.read_pins(write_manifest(directory, moved))
    assert pins["version"] == "9.8.7", pins["version"]
    assert pins["release"] == RELEASE_PREFIX + "payload-2030.01.02-gemini-9.8.7"


def test_rejects_tags_that_are_not_release_tags():
    """The tag builds a URL, so no traversal, no scheme, no query or fragment."""
    accepted = ("payload-2026.11.23-gemini-0.4.3", "payload-2026.11.23-gemini-0.3.0-rc.2")
    refused = (
        "../../../etc/passwd",
        "payload-2026.11.23-gemini-0.4.3/../../evil",
        "https://evil.example/x",
        "payload-2026.11.23-gemini-0.4.3?a=b",
        "payload-2026.11.23-gemini-0.4.3#frag",
        "payload-2026.11.23-gemini-abc",
        "",
        None,
        17,
    )
    for tag in accepted:
        assert impl.TAG_PATTERN.fullmatch(tag), tag
    default = legacy_default()
    for tag in refused:
        with tempfile.TemporaryDirectory() as directory:
            path = write_manifest(directory, dict(default, tag=tag))
            try:
                impl.read_pins(path)
            except ValueError:
                continue
            raise AssertionError(f"read_pins accepted tag {tag!r}")


def test_still_requires_the_five_pinned_assets():
    """Deriving the tag must not have loosened the asset and digest checks."""
    default = legacy_default()
    short = {name: pin for name, pin in list(default["assets"].items())[:4]}
    broken = dict(default["assets"])
    broken["manifest.json"] = {"size": 11, "sha256": "not-a-digest"}
    for assets in (short, broken, {}):
        with tempfile.TemporaryDirectory() as directory:
            path = write_manifest(directory, dict(default, assets=assets))
            try:
                impl.read_pins(path)
            except ValueError:
                continue
            raise AssertionError("read_pins accepted invalid asset pins")


def test_redirects_allow_only_trusted_https_hosts():
    handler = impl.HttpsRedirects()
    for blocked in (
        "http://github.com/dofastted/vm2api/releases/download/x/y",
        "https://evil.example/craggemini",
        "https://github.com:8443/dofastted/vm2api/releases/download/x/y",
        "https://user:pass@github.com/dofastted/vm2api/releases/download/x/y",
    ):
        try:
            handler.redirect_request(None, None, 302, "Found", {}, blocked)
        except RuntimeError:
            continue
        raise AssertionError(f"HttpsRedirects allowed untrusted URL {blocked!r}")


class _FakeHttpResponse(io.BytesIO):
    def __init__(self, payload):
        super().__init__(payload)
        self.status = 200

    def __enter__(self):
        return self

    def __exit__(self, exc_type, exc, tb):
        self.close()


class _FakeOpener:
    def __init__(self, assets_by_url):
        self.assets_by_url = assets_by_url

    def open(self, request, timeout=60):
        url = request.full_url if hasattr(request, "full_url") else str(request)
        if url not in self.assets_by_url:
            raise RuntimeError(f"unexpected URL requested: {url}")
        return _FakeHttpResponse(self.assets_by_url[url])


def _sha256_hex(data):
    return hashlib.sha256(data).hexdigest()


def _run_remote_tag_case(sha_map_override=None, *, pubkey_bytes=b"test-pubkey-pem", agy_bytes=b"test-agy-bin"):
    tag = "payload-2026.11.24-gemini-0.4.7"
    release_url = RELEASE_PREFIX + tag
    members = {
        "craggemini": b"craggemini-bin",
        "craggemini.payload.enc": b"encrypted-payload",
        "libagy_bridge.so": b"bridge-so",
    }
    sha_map = {
        **{name: _sha256_hex(raw) for name, raw in members.items()},
        "crag-license-public.pem": _sha256_hex(pubkey_bytes),
        "agy": _sha256_hex(agy_bytes),
    }
    if sha_map_override is not None:
        sha_map = sha_map_override(sha_map)
    manifest_bytes = json.dumps(
        {
            "family": "crag",
            "encrypted": True,
            "software_version": "0.4.7",
            "sha256": sha_map,
        }
    ).encode("utf-8")
    assets_by_url = {
        f"{release_url}/crag-license-public.pem": pubkey_bytes,
        f"{release_url}/manifest.json": manifest_bytes,
        **{f"{release_url}/{name}": raw for name, raw in members.items()},
    }
    pubkey_pin = {"size": len(pubkey_bytes), "sha256": _sha256_hex(pubkey_bytes)}

    orig_agy_sha = impl.AGY_BINARY_SHA256
    impl.AGY_BINARY_SHA256 = _sha256_hex(agy_bytes)
    try:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            parent = root / "private"
            parent.mkdir(mode=0o700)
            os.chmod(parent, 0o700)
            reuse_agy = root / "agy"
            reuse_agy.write_bytes(agy_bytes)
            os.chmod(reuse_agy, 0o644)
            dest = parent / "staged"
            verified_calls = []

            def _verify(stage, version):
                verified_calls.append((sorted(p.name for p in stage.iterdir()), version))

            result = impl.prepare_remote_tag(
                dest,
                tag,
                pubkey_pin,
                reuse_agy=reuse_agy,
                opener=_FakeOpener(assets_by_url),
                verify=_verify,
            )
            return result, sorted(p.name for p in dest.iterdir()), verified_calls
    finally:
        impl.AGY_BINARY_SHA256 = orig_agy_sha


def test_prepare_remote_tag_accepts_manifest_without_self_digest():
    """Remote CRAG manifest.json lists members and agy, never its own sha256."""
    version, files, verified = _run_remote_tag_case()
    assert version == "0.4.7", version
    expected_files = sorted([*impl.NATIVE_ASSETS, "agy"])
    assert files == expected_files, files
    assert verified == [(expected_files, "0.4.7")], verified


def test_prepare_remote_tag_rejects_missing_member_digest():
    """Every downloaded member binary digest must remain mandatory in manifest.sha256."""
    try:
        _run_remote_tag_case(lambda m: {k: v for k, v in m.items() if k != "libagy_bridge.so"})
    except RuntimeError as error:
        assert "pinned trust checks" in str(error), str(error)
        return
    raise AssertionError("prepare_remote_tag accepted manifest missing libagy_bridge.so digest")


def test_prepare_remote_tag_rejects_mismatched_pubkey_or_invalid_agy():
    """Mismatched crag-license-public.pem or malformed agy digest in remote manifest must fail."""
    try:
        _run_remote_tag_case(lambda m: {**m, "crag-license-public.pem": "0" * 64})
    except RuntimeError as error:
        assert "pinned trust checks" in str(error), str(error)
    else:
        raise AssertionError("prepare_remote_tag accepted mismatched crag-license-public.pem digest")

    try:
        _run_remote_tag_case(lambda m: {**m, "agy": "not-a-hex-digest"})
    except RuntimeError as error:
        assert "pinned trust checks" in str(error), str(error)
    else:
        raise AssertionError("prepare_remote_tag accepted malformed agy digest")

    # Dynamic agy binding: a newer valid 64-hex agy digest in manifest (or omitted) is accepted.
    version, files, _ = _run_remote_tag_case(lambda m: {**m, "agy": "a" * 64})
    assert version == "0.4.7" and "agy" in files
    version2, files2, _ = _run_remote_tag_case(lambda m: {k: v for k, v in m.items() if k != "agy"})
    assert version2 == "0.4.7" and "agy" in files2


def test_resolve_latest_agy_manifest_and_upgrade_in_place():
    """Dynamic agy updater validates manifest URL/SHA-512 and atomically upgrades + patches agy."""
    import tarfile

    agy_bin = b"fake-agy-1.5.20-payload"
    tar_buf = io.BytesIO()
    with tarfile.open(fileobj=tar_buf, mode="w:gz") as tf:
        info = tarfile.TarInfo(name="antigravity")
        info.size = len(agy_bin)
        tf.addfile(info, io.BytesIO(agy_bin))
    tar_bytes = tar_buf.getvalue()
    sha512_hex = hashlib.sha512(tar_bytes).hexdigest()
    archive_url = "https://storage.googleapis.com/antigravity-public/antigravity-cli/1.5.20-6722198040346624/linux-x64/cli_linux_x64.tar.gz"
    manifest_bytes = json.dumps(
        {"version": "1.5.20", "url": archive_url, "sha512": sha512_hex}
    ).encode("utf-8")

    # Untrusted host in manifest must fail closed.
    bad_manifest = json.dumps(
        {"version": "1.5.20", "url": "https://evil.example/cli_linux_x64.tar.gz", "sha512": sha512_hex}
    ).encode("utf-8")
    try:
        impl.resolve_latest_agy_manifest(_FakeOpener({impl.AGY_MANIFEST_URL: bad_manifest}))
    except RuntimeError as error:
        assert "untrusted agy archive URL" in str(error), str(error)
    else:
        raise AssertionError("resolve_latest_agy_manifest accepted untrusted host")

    # Happy path: upgrade_agy_in_place downloads, verifies SHA-512, extracts, patches, and replaces atomically.
    with tempfile.TemporaryDirectory() as tmp:
        dest = Path(tmp) / "agy"
        dest.write_bytes(b"old-agy-1.5.9")
        patched_paths = []
        opener = _FakeOpener({impl.AGY_MANIFEST_URL: manifest_bytes, archive_url: tar_bytes})
        ver, changed = impl.upgrade_agy_in_place(
            dest,
            opener=opener,
            patch_agy=lambda p: patched_paths.append(p.name) or {"changed": True, "state": "patched"},
        )
        assert ver == "1.5.20" and changed is True
        assert dest.read_bytes() == agy_bin
        assert patched_paths == ["agy"]


def test_agy_manifest_url_checks_each_reject_on_their_own():
    """Every rule in the agy archive URL allowlist must reject independently (#2328 review)."""
    good = (
        "https://storage.googleapis.com/antigravity-public/antigravity-cli/"
        "1.5.20-1/linux-x64/cli_linux_x64.tar.gz"
    )

    def resolve(url):
        body = json.dumps({"version": "1.5.20", "url": url, "sha512": "a" * 128}).encode("utf-8")
        return impl.resolve_latest_agy_manifest(_FakeOpener({impl.AGY_MANIFEST_URL: body}))

    assert resolve(good)["url"] == good
    # Each variant violates exactly one rule, so removing any single check must fail this test.
    variants = {
        "host": good.replace("storage.googleapis.com", "evil.example"),
        "scheme": good.replace("https://", "http://"),
        "username": good.replace("https://", "https://user@"),
        "password": good.replace("https://", "https://:pw@"),
        "port": good.replace("storage.googleapis.com", "storage.googleapis.com:8443"),
        "query": good + "?x=1",
        "fragment": good + "#x",
        "prefix": good.replace("/antigravity-public/antigravity-cli/", "/antigravity-public/other/"),
        "suffix": good.replace("cli_linux_x64.tar.gz", "cli_linux_x64.zip"),
        "traversal": good.replace("/1.5.20-1/", "/../1.5.20-1/"),
    }
    for label, url in variants.items():
        try:
            resolve(url)
        except RuntimeError as error:
            assert "untrusted agy archive URL" in str(error), (label, str(error))
        else:
            raise AssertionError(f"agy manifest URL accepted despite bad {label}: {url}")


def test_agy_archive_download_fails_closed_on_sha512_mismatch():
    """A tampered archive must be rejected and must not be left on disk (#2328 review)."""
    url = (
        "https://storage.googleapis.com/antigravity-public/antigravity-cli/"
        "1.5.20-1/linux-x64/cli_linux_x64.tar.gz"
    )
    tampered = b"not-the-archive-the-manifest-described"
    manifest = {"version": "1.5.20", "url": url, "sha512": hashlib.sha512(b"the real archive").hexdigest()}
    with tempfile.TemporaryDirectory() as tmp:
        dest = Path(tmp) / "cli_linux_x64.tar.gz"
        try:
            impl.download_agy_archive(_FakeOpener({url: tampered}), manifest, dest)
        except RuntimeError as error:
            assert "SHA-512 does not match" in str(error), str(error)
        else:
            raise AssertionError("agy archive with the wrong SHA-512 was accepted")
        assert not dest.exists()


def test_prepare_pinned_reuses_verified_agy_and_skips_gcs_download():
    """Pinned prepare() reuses a matching local agy binary instead of re-downloading 99MB."""
    tag = "payload-2026.11.26-gemini-0.4.13"
    release_url = RELEASE_PREFIX + tag
    agy_bytes = b"verified-pinned-agy-binary"
    native_bytes = {
        "craggemini": b"craggemini-bin",
        "craggemini.payload.enc": b"encrypted-payload",
        "libagy_bridge.so": b"bridge-so",
        "crag-license-public.pem": b"pubkey-pem",
        "manifest.json": b'{"family":"crag","encrypted":true,"software_version":"0.4.13"}',
    }
    pins = {
        "tag": tag,
        "version": "0.4.13",
        "release": release_url,
        "assets": {
            name: {"size": len(raw), "sha256": _sha256_hex(raw)}
            for name, raw in native_bytes.items()
        },
    }
    assets_by_url = {f"{release_url}/{name}": raw for name, raw in native_bytes.items()}
    orig_agy_sha = impl.AGY_BINARY_SHA256
    impl.AGY_BINARY_SHA256 = _sha256_hex(agy_bytes)
    try:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            parent = root / "private"
            parent.mkdir(mode=0o700)
            os.chmod(parent, 0o700)
            reuse_agy = root / "existing-agy"
            reuse_agy.write_bytes(agy_bytes)
            os.chmod(reuse_agy, 0o644)
            dest = parent / "pinned-dest"
            verified = []
            impl.prepare(
                dest,
                pins,
                reuse_agy=reuse_agy,
                opener=_FakeOpener(assets_by_url),
                verify=lambda stage, ver: verified.append(
                    (sorted(p.name for p in stage.iterdir()), ver)
                ),
            )
            assert (dest / "agy").read_bytes() == agy_bytes
            assert verified == [(sorted([*impl.NATIVE_ASSETS, "agy"]), "0.4.13")]
    finally:
        impl.AGY_BINARY_SHA256 = orig_agy_sha


def test_prepare_downloaded_agy_cache_can_be_reused_offline():
    """A fresh default cache must pass the next prepare without any downloads."""
    import tarfile

    agy_bytes = b"downloaded-agy-fixture"
    archive_buffer = io.BytesIO()
    with tarfile.open(fileobj=archive_buffer, mode="w:gz") as archive:
        member = tarfile.TarInfo("antigravity")
        member.size = len(agy_bytes)
        archive.addfile(member, io.BytesIO(agy_bytes))
    archive_bytes = archive_buffer.getvalue()
    archive_url = (
        "https://storage.googleapis.com/antigravity-public/antigravity-cli/"
        "1.5.20-1/linux-x64/cli_linux_x64.tar.gz"
    )
    release_url = RELEASE_PREFIX + "payload-2026.11.30-gemini-0.5.7"
    native_bytes = {name: name.encode("ascii") for name in impl.NATIVE_ASSETS}
    pins = {
        "version": "0.5.7",
        "release": release_url,
        "assets": {
            name: {"size": len(raw), "sha256": _sha256_hex(raw)}
            for name, raw in native_bytes.items()
        },
    }
    assets_by_url = {f"{release_url}/{name}": raw for name, raw in native_bytes.items()}
    assets_by_url[archive_url] = archive_bytes
    assets_by_url[impl.AGY_MANIFEST_URL] = json.dumps({
        "version": "1.5.20",
        "url": archive_url,
        "sha512": hashlib.sha512(archive_bytes).hexdigest(),
    }).encode("utf-8")
    verified = []

    def verify(stage, version):
        assert (stage / "agy").read_bytes() == agy_bytes
        verified.append(version)

    # Match the CLI's private creation mask. Signature validation is stubbed;
    # download digests, extraction, permissions and cached validation are real.
    old_umask = os.umask(0o077)
    try:
        with tempfile.TemporaryDirectory() as tmp:
            dest = Path(tmp) / "cache"
            impl.prepare(dest, pins, opener=_FakeOpener(assets_by_url), verify=verify)
            assert os.access(dest / "agy", os.X_OK)
            impl.prepare(dest, pins, opener=_FakeOpener({}), verify=verify)
            assert verified == ["0.5.7", "0.5.7"]
            # Reusing a cache must still reject newly granted group write access.
            os.chmod(dest / "agy", 0o720)
            try:
                impl.prepare(dest, pins, opener=_FakeOpener({}), verify=verify)
            except RuntimeError as error:
                assert "have no group/other access" in str(error)
            else:
                raise AssertionError("prepare accepted a group-writable cached agy")
    finally:
        os.umask(old_umask)


def test_download_retries_transient_error_but_not_digest_mismatch():
    """Transient network drops retry and succeed; deterministic SHA-256 mismatch fails once."""
    payload = b"reliable-asset-bytes"
    sha = _sha256_hex(payload)
    orig_delays = impl.DOWNLOAD_RETRY_DELAYS
    impl.DOWNLOAD_RETRY_DELAYS = (0.0, 0.0)
    try:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            attempts = {"n": 0}

            class _FlakyOpener:
                def open(self, request, timeout=60):
                    attempts["n"] += 1
                    if attempts["n"] < 2:
                        raise ConnectionResetError("connection reset by peer")
                    return _FakeHttpResponse(payload)

            dest = root / "ok.bin"
            impl.download(_FlakyOpener(), "https://github.com/test/ok.bin", dest, len(payload), sha)
            assert attempts["n"] == 2
            assert dest.read_bytes() == payload

            bad_attempts = {"n": 0}

            class _WrongDigestOpener:
                def open(self, request, timeout=60):
                    bad_attempts["n"] += 1
                    return _FakeHttpResponse(b"X" * len(payload))

            bad_dest = root / "bad.bin"
            try:
                impl.download(
                    _WrongDigestOpener(),
                    "https://github.com/test/bad.bin",
                    bad_dest,
                    len(payload),
                    sha,
                )
            except RuntimeError as error:
                assert "SHA-256 does not match the pin" in str(error)
                assert bad_attempts["n"] == 1
                assert not bad_dest.exists()
            else:
                raise AssertionError("download accepted wrong SHA-256")
    finally:
        impl.DOWNLOAD_RETRY_DELAYS = orig_delays


for name, case in sorted(globals().items()):
    if name.startswith("test_"):
        case()
print(f"fetch-default-gemini: {sum(name.startswith('test_') for name in globals())} tests passed")
