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
import tarfile
import tempfile
from contextlib import chdir, contextmanager
from importlib.util import module_from_spec, spec_from_file_location
from pathlib import Path
from unittest.mock import patch

ROOT = Path(__file__).resolve().parents[2]
spec = spec_from_file_location("fetch_default_gemini", ROOT / "scripts/fetch-default-gemini.py")
impl = module_from_spec(spec)
spec.loader.exec_module(impl)
import gemini_agy_patch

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
        self.requests = []

    def open(self, request, timeout=60):
        url = request.full_url if hasattr(request, "full_url") else str(request)
        self.requests.append(url)
        if url not in self.assets_by_url:
            raise RuntimeError(f"unexpected URL requested: {url}")
        return _FakeHttpResponse(self.assets_by_url[url])


def _sha256_hex(data):
    return hashlib.sha256(data).hexdigest()


def _agy_fixture(version, raw=None):
    raw = raw if raw is not None else f"fixture-agy-{version}".encode()
    requires_patch = gemini_agy_patch.pin_requires_patch(impl.AGY_SUPPORTED[version])
    expected = (raw + b"-patched") if requires_patch else raw
    buffer = io.BytesIO()
    with tarfile.open(fileobj=buffer, mode="w:gz") as archive:
        member = tarfile.TarInfo("antigravity")
        member.size = len(raw)
        archive.addfile(member, io.BytesIO(raw))
    data = buffer.getvalue()
    pin = {
        **impl.AGY_SUPPORTED[version],
        "archive_size": len(data),
        "archive_sha512": hashlib.sha512(data).hexdigest(),
        "binary_size": len(raw),
        "unpatched_sha256": _sha256_hex(raw),
        "patched_sha256": _sha256_hex(expected),
    }
    return pin, data, raw, expected


@contextmanager
def _using_pins(*pins):
    table = {pin["version"]: pin for pin in pins}
    with patch.object(impl, "AGY_SUPPORTED", table), patch.object(gemini_agy_patch, "AGY_SUPPORTED", table):
        yield


def _patch_fixture(path):
    raw = path.read_bytes()
    if not raw.endswith(b"-patched"):
        path.write_bytes(raw + b"-patched")


def _run_remote_tag_case(sha_map_override=None, *, pubkey_bytes=b"test-pubkey-pem", agy_bytes=b"test-agy-bin", agy_version=None):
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

    pin, archive_20, _, patched = _agy_fixture("1.5.20", agy_bytes)
    legacy_pin, archive_legacy, _, legacy_patched = _agy_fixture("1.5.27")
    default_pin, archive_default, _, default_patched = _agy_fixture(impl.AGY_DEFAULT_VERSION)
    with _using_pins(default_pin, legacy_pin, pin):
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
            local = root / "agy.tar.gz"
            local.write_bytes({
                "1.5.20": archive_20,
                "1.5.27": archive_legacy,
                impl.AGY_DEFAULT_VERSION: archive_default,
            }.get(agy_version, archive_default))

            def _verify(stage, version):
                verified_calls.append((sorted(p.name for p in stage.iterdir()), version))

            result = impl.prepare_remote_tag(
                dest,
                tag,
                pubkey_pin,
                reuse_agy=reuse_agy,
                agy_version=agy_version,
                agy_archive=local,
                opener=_FakeOpener(assets_by_url),
                verify=_verify,
                patch_agy=_patch_fixture,
            )
            expected = {
                None: patched,
                "1.5.20": patched,
                "1.5.27": legacy_patched,
                impl.AGY_DEFAULT_VERSION: default_patched,
            }.get(agy_version, patched)
            assert (dest / "agy").read_bytes() == expected
            return result, sorted(p.name for p in dest.iterdir()), verified_calls


def test_prepare_remote_tag_accepts_manifest_without_self_digest():
    """Remote CRAG manifest.json lists members and agy, never its own sha256."""
    version, files, verified = _run_remote_tag_case()
    assert version == "0.4.7", version
    expected_files = sorted([*impl.NATIVE_ASSETS, "agy"])
    assert files == expected_files, files
    assert verified == [(expected_files, "0.4.7")], verified


def test_prepare_remote_tag_matches_explicit_version_or_installs_local_archive():
    for version in ("1.5.20", "1.5.27", impl.AGY_DEFAULT_VERSION):
        _run_remote_tag_case(agy_version=version)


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


def test_install_pinned_agy_defaults_and_only_fetches_pinned_url():
    version = impl.AGY_DEFAULT_VERSION
    pin, archive, _, patched = _agy_fixture(version)
    opener = _FakeOpener({pin["url"]: archive})
    with _using_pins(pin), tempfile.TemporaryDirectory() as tmp:
        dest = Path(tmp) / "agy"
        dest.write_bytes(b"old agy")
        assert impl.install_pinned_agy(dest, opener=opener, patch_agy=_patch_fixture) == version
        assert dest.read_bytes() == patched
        assert dest.stat().st_mode & 0o777 == 0o755
        assert opener.requests == [pin["url"]]
        assert list(dest.parent.iterdir()) == [dest]


def test_pinned_agy_download_retries_transient_failure_with_same_url():
    version = impl.AGY_DEFAULT_VERSION
    pin, archive, _, patched = _agy_fixture(version)

    class RetryOpener(_FakeOpener):
        def open(self, request, timeout=60):
            if not self.requests:
                self.requests.append(request.full_url)
                raise ConnectionResetError("test connection reset")
            return super().open(request, timeout)

    opener = RetryOpener({pin["url"]: archive})
    with _using_pins(pin), tempfile.TemporaryDirectory() as tmp, patch.object(impl, "_retry_sleep"):
        dest = Path(tmp) / "agy"
        impl.install_pinned_agy(dest, opener=opener, patch_agy=_patch_fixture)
        assert dest.read_bytes() == patched
        assert opener.requests == [pin["url"], pin["url"]]


def test_agy_only_cli_uses_requested_version_and_offline_archive():
    default_pin, _, _, _ = _agy_fixture(impl.AGY_DEFAULT_VERSION)
    for requested in ("1.5.20", "1.5.31", impl.AGY_DEFAULT_VERSION):
        pin, archive, _, patched = _agy_fixture(requested)
        with _using_pins(default_pin, pin), tempfile.TemporaryDirectory() as tmp:
            dest = Path(tmp) / "agy"
            local = Path(tmp) / "agy.tar.gz"
            local.write_bytes(archive)
            argv = [
                str(impl.__file__), "--agy-only", "--dest", str(dest),
                "--agy-version", requested, "--agy-archive", str(local),
            ]
            install = impl.install_pinned_agy

            def install_fixture(*args, **kwargs):
                return install(*args, **kwargs, patch_agy=_patch_fixture)

            with (
                patch.object(sys, "argv", argv),
                patch.object(impl, "install_pinned_agy", side_effect=install_fixture),
                patch.object(impl, "build_opener", side_effect=AssertionError("offline install opened network")),
            ):
                old_umask = os.umask(0o077)
                try:
                    assert impl.main() == 0
                finally:
                    os.umask(old_umask)
            assert dest.read_bytes() == patched
            assert local.read_bytes() == archive


def test_agy_only_cli_choices_reject_unlisted_version_before_install():
    argv = [str(impl.__file__), "--agy-only", "--dest", "/unused-agy", "--agy-version", "1.5.29"]
    with (
        patch.object(sys, "argv", argv),
        patch.object(impl, "install_pinned_agy", side_effect=AssertionError("must reject in argparse")),
    ):
        try:
            impl.main()
        except SystemExit as error:
            assert error.code == 2
        else:
            raise AssertionError("--agy-version accepted an unlisted version")


def test_payload_cli_passes_agy_options_to_all_prepare_paths():
    pinned_tag = "payload-2030.01.02-gemini-9.8.7"
    remote_tag = "payload-2030.01.02-gemini-9.8.8"
    base_args = [
        str(impl.__file__), "--manifest", str(MANIFEST), "--dest", "/unused-payload",
        "--reuse-agy", "/unused-agy", "--agy-version", "1.5.20", "--agy-archive", "/unused.tar.gz",
    ]
    old_umask = os.umask(0o077)
    try:
        for pins, extra, is_remote in (
            ({"tag": pinned_tag, "version": "9.8.7"}, [], False),
            ({"tag": pinned_tag, "version": "9.8.7"}, ["--tag", remote_tag], True),
            (None, [], True),
        ):
            with (
                patch.object(sys, "argv", [*base_args, *extra]),
                patch.object(impl, "resolve_artifact_auth", return_value=(impl.DEFAULT_BROKER_URL, "fixture-token")),
                patch.object(impl, "read_pubkey_pin", return_value={}),
                patch.object(impl, "read_pins", return_value=pins),
                patch.object(impl, "resolve_latest_broker_tag", return_value=remote_tag),
                patch.object(impl, "prepare") as prepare,
                patch.object(impl, "prepare_remote_tag", return_value="9.8.8") as prepare_remote,
            ):
                assert impl.main() == 0
                prepare_path = prepare_remote if is_remote else prepare
                prepare_path.assert_called_once()
                assert prepare_path.call_args.kwargs == {
                    "reuse_agy": Path("/unused-agy"), "agy_version": "1.5.20", "agy_archive": Path("/unused.tar.gz"),
                    "broker_url": impl.DEFAULT_BROKER_URL, "auth_token": "fixture-token",
                }
    finally:
        os.umask(old_umask)


def test_install_pinned_agy_rejects_unregistered_version_and_invalid_dest():
    pin, archive, _, patched = _agy_fixture("1.5.27")
    default_pin, _, _, _ = _agy_fixture(impl.AGY_DEFAULT_VERSION)
    with _using_pins(default_pin, pin), tempfile.TemporaryDirectory() as tmp:
        root = Path(tmp)
        dest = root / "agy"
        dest.write_bytes(patched)
        (root / "sub").mkdir()
        opener = _FakeOpener({pin["url"]: archive})
        with chdir(root):
            for target, version, message in (
                (dest, "1.5.29", "unsupported agy version"),
                (Path("relative-agy"), None, "absolute file path"),
                (root / "sub" / ".." / "agy", None, "absolute file path"),
                (root / "missing" / "agy", None, "No such file"),
            ):
                try:
                    impl.install_pinned_agy(target, version, opener=opener, patch_agy=_patch_fixture)
                except (ValueError, FileNotFoundError) as error:
                    assert message in str(error), str(error)
                else:
                    raise AssertionError(f"invalid install accepted: {target}, {version}")
        assert not opener.requests
        assert dest.read_bytes() == patched


def _assert_install_rejects_pin_change(changes, message, *, offline):
    pin, archive, _, _ = _agy_fixture("1.5.27")
    changed = {**pin, **changes(pin)}
    with _using_pins(changed), tempfile.TemporaryDirectory() as tmp:
        root = Path(tmp)
        dest = root / "agy"
        dest.write_bytes(b"untouched original")
        dest.chmod(0o711)
        local = root / "agy.tar.gz"
        local.write_bytes(archive)
        before = dest.stat()
        opener = _FakeOpener({pin["url"]: archive} if not offline else {})
        try:
            impl.install_pinned_agy(dest, pin["version"], archive=local if offline else None, opener=opener, patch_agy=_patch_fixture)
        except (RuntimeError, ValueError) as error:
            assert message in str(error), str(error)
        else:
            raise AssertionError(f"pin mismatch accepted: {message}, offline={offline}")
        after = dest.stat()
        assert (after.st_ino, after.st_mode, after.st_mtime_ns) == (before.st_ino, before.st_mode, before.st_mtime_ns)
        assert dest.read_bytes() == b"untouched original"
        assert local.read_bytes() == archive
        assert set(root.iterdir()) == {dest, local}


def test_agy_archive_size_mismatch_preserves_dest():
    for offline in (False, True):
        _assert_install_rejects_pin_change(lambda pin: {"archive_size": pin["archive_size"] + 1}, "archive size", offline=offline)


def test_agy_archive_sha512_mismatch_preserves_dest():
    for offline in (False, True):
        _assert_install_rejects_pin_change(lambda pin: {"archive_sha512": "0" * 128}, "archive SHA-512", offline=offline)


def test_agy_unpatched_digest_mismatch_preserves_dest():
    _assert_install_rejects_pin_change(lambda pin: {"unpatched_sha256": "0" * 64}, "unpatched agy SHA-256", offline=True)


def test_agy_patched_digest_mismatch_preserves_dest():
    _assert_install_rejects_pin_change(lambda pin: {"patched_sha256": "0" * 64}, "patched agy SHA-256", offline=True)


def test_agy_version_probe_mismatch_preserves_dest():
    pin, archive, _, _ = _agy_fixture("1.5.27")
    opener = _FakeOpener({pin["url"]: archive})
    with (
        _using_pins(pin), tempfile.TemporaryDirectory() as tmp,
        patch.object(impl, "detect_agy_version", return_value="1.5.20"),
    ):
        dest = Path(tmp) / "agy"
        dest.write_bytes(b"old agy")
        try:
            impl.install_pinned_agy(dest, pin["version"], opener=opener, patch_agy=_patch_fixture)
        except RuntimeError as error:
            assert "does not match pin" in str(error), str(error)
        else:
            raise AssertionError("accepted an agy with a conflicting version probe")
        assert dest.read_bytes() == b"old agy"


def test_prepare_pinned_reuses_only_supported_matching_agy():
    tag = "payload-2026.11.26-gemini-0.4.13"
    release_url = RELEASE_PREFIX + tag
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
    pin, archive, raw, patched = _agy_fixture("1.5.20")
    legacy_pin, legacy_archive, _, legacy_patched = _agy_fixture("1.5.27")
    default_pin, default_archive, _, default_patched = _agy_fixture(impl.AGY_DEFAULT_VERSION)
    cases = (
        (None, raw, 0o644, patched, None),
        (None, patched, 0o644, patched, None),
        ("1.5.20", raw, 0o644, patched, None),
        ("1.5.27", raw, 0o644, legacy_patched, legacy_pin["url"]),
        ("1.5.20", b"unsupported", 0o644, patched, pin["url"]),
        (None, b"unsupported", 0o644, default_patched, default_pin["url"]),
        (None, raw, 0o666, default_patched, default_pin["url"]),
    )
    with _using_pins(default_pin, legacy_pin, pin):
        for requested, source, mode, expected, download_url in cases:
            with tempfile.TemporaryDirectory() as tmp:
                root = Path(tmp)
                reuse_agy = root / "existing-agy"
                reuse_agy.write_bytes(source)
                os.chmod(reuse_agy, mode)
                dest = root / "pinned-dest"
                opener = _FakeOpener({
                    **assets_by_url,
                    pin["url"]: archive,
                    legacy_pin["url"]: legacy_archive,
                    default_pin["url"]: default_archive,
                })
                verified = []
                impl.prepare(
                    dest, pins, reuse_agy=reuse_agy, agy_version=requested, opener=opener,
                    verify=lambda stage, ver: verified.append((sorted(p.name for p in stage.iterdir()), ver)),
                    patch_agy=_patch_fixture,
                )
                assert reuse_agy.read_bytes() == source
                assert (dest / "agy").read_bytes() == expected, (requested, download_url)
                assert verified == [(sorted([*impl.NATIVE_ASSETS, "agy"]), "0.4.13")]
                downloaded = [url for url in opener.requests if url.startswith("https://storage.googleapis.com/")]
                assert downloaded == ([download_url] if download_url else [])


def test_prepare_downloaded_agy_cache_can_be_reused_offline():
    """A fresh default cache must pass the next prepare without any downloads."""
    version = impl.AGY_DEFAULT_VERSION
    pin, archive_bytes, _, patched = _agy_fixture(version)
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
    assets_by_url[pin["url"]] = archive_bytes
    verified = []

    def verify(stage, version):
        assert (stage / "agy").read_bytes() == patched
        verified.append(version)

    # Match the CLI's private creation mask. Signature validation is stubbed;
    # download digests, extraction, permissions and cached validation are real.
    old_umask = os.umask(0o077)
    try:
        with _using_pins(pin), tempfile.TemporaryDirectory() as tmp:
            dest = Path(tmp) / "cache"
            impl.prepare(dest, pins, opener=_FakeOpener(assets_by_url), verify=verify, patch_agy=_patch_fixture)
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


def test_signed_payload_reuses_only_host_compatible_agy_in_staging_and_current():
    raw, patched = b"legacy-original", b"legacy-modified"
    with (
        tempfile.TemporaryDirectory() as tmp,
        patch.object(gemini_agy_patch, "AGY_UNPATCHED_SHA256", _sha256_hex(raw)),
        patch.object(gemini_agy_patch, "AGY_PATCHED_SHA256", _sha256_hex(patched)),
    ):
        for directory in (".prepare-payload.test", "current"):
            root = Path(tmp) / directory
            root.mkdir()
            agy = root / "agy"
            manifest = root / "manifest.json"
            for pinned, actual in ((raw, raw), (raw, patched), (patched, patched)):
                member = {"name": "agy", "sha256": _sha256_hex(pinned), "size": len(pinned)}
                manifest.write_text(json.dumps({"schema": 1, "files": [member]}))
                agy.write_bytes(actual)
                agy.chmod(0o755)
                before = agy.stat()
                for check in (True, False):
                    result = impl.sync_payload_agy(agy, payload_manifest=manifest, check_only=check)
                    assert result["ok"] and result["version"] == result["target_version"] == "1.5.9"
                assert gemini_agy_patch.main([
                    "status", "--require-verified", "--path", str(agy), "--payload-manifest", str(manifest),
                ]) == 0
                assert agy.stat().st_ino == before.st_ino and agy.read_bytes() == actual
                gemini_agy_patch._check_member(root, member)


def test_signed_payload_rejects_unknown_or_incompatible_agy_without_replacement():
    stock, _, binary, _ = _agy_fixture("1.6.0")
    with (
        tempfile.TemporaryDirectory() as tmp,
        _using_pins(stock),
        patch.object(gemini_agy_patch, "AGY_UNPATCHED_SHA256", _sha256_hex(b"legacy-original")),
    ):
        agy = Path(tmp) / "agy"
        for digest, actual in (
            ("a" * 64, binary),
            (gemini_agy_patch.AGY_PATCHED_SHA256, binary),
            (gemini_agy_patch.AGY_PATCHED_SHA256, b"legacy-original"),
        ):
            agy.write_bytes(actual)
            agy.chmod(0o755)
            before = agy.stat()
            member = {"name": "agy", "sha256": digest, "size": len(actual)}
            manifest = {"schema": 1, "files": [member], "cli_version": "1.6.0"}
            for check in (True, False):
                try:
                    impl.sync_payload_agy(agy, payload_manifest=manifest, check_only=check)
                except ValueError as error:
                    assert "agy" in str(error) and "SHA-256" in str(error)
                else:
                    raise AssertionError("accepted agy incompatible with the signed manifest")
                assert agy.stat().st_ino == before.st_ino and agy.read_bytes() == actual


def test_payload_driven_upgrade_1527_to_160_stock_on_min_160():
    """Host with agy 1.5.27 + payload manifest (min_agy_version=1.6.0) auto-upgrades to stock 1.6.0."""
    pin_160, archive_160, raw_160, expected_160 = _agy_fixture("1.6.0")
    assert raw_160 == expected_160
    pin_1527, _, _, patched_1527 = _agy_fixture("1.5.27")
    tag = "payload-2026.12.19-gemini-0.6.49"
    release_url = RELEASE_PREFIX + tag
    pubkey_bytes = b"test-pubkey-pem"
    members = {
        "craggemini": b"craggemini-0.6.49",
        "craggemini.payload.enc": b"encrypted-0.6.49",
        "libagy_bridge.so": b"bridge-0.6.49",
    }
    manifest_obj = {
        "schema": 1,
        "family": "crag",
        "encrypted": True,
        "software_version": "0.6.49",
        "min_agy_version": "1.6.0",
        "protocol_capabilities": {"min_agy_version": "1.6.0"},
        "sha256": {
            **{name: _sha256_hex(raw) for name, raw in members.items()},
            "crag-license-public.pem": _sha256_hex(pubkey_bytes),
            "agy": pin_160["unpatched_sha256"],
        },
    }
    manifest_bytes = json.dumps(manifest_obj).encode("utf-8")
    assets_by_url = {
        f"{release_url}/crag-license-public.pem": pubkey_bytes,
        f"{release_url}/manifest.json": manifest_bytes,
        **{f"{release_url}/{name}": raw for name, raw in members.items()},
        pin_160["url"]: archive_160,
    }
    pubkey_pin = {"size": len(pubkey_bytes), "sha256": _sha256_hex(pubkey_bytes)}

    def fail_patch(_path):
        raise AssertionError("stock 1.6.0 must never invoke patch_agy")

    with _using_pins(pin_160, pin_1527), tempfile.TemporaryDirectory() as tmp:
        root = Path(tmp)
        parent = root / "private"
        parent.mkdir(mode=0o700)
        os.chmod(parent, 0o700)
        old_agy = root / "old-agy-1527"
        old_agy.write_bytes(patched_1527)
        os.chmod(old_agy, 0o755)
        dest = parent / "staged"
        opener = _FakeOpener(assets_by_url)
        ver = impl.prepare_remote_tag(
            dest,
            tag,
            pubkey_pin,
            reuse_agy=old_agy,
            opener=opener,
            verify=lambda _s, _v: None,
            patch_agy=fail_patch,
        )
        assert ver == "0.6.49"
        assert (dest / "agy").read_bytes() == raw_160
        assert pin_160["url"] in opener.requests

        # In-place sync_payload_agy also auto-upgrades 1.5.27 -> stock 1.6.0.
        manifest_path = root / "manifest.json"
        manifest_path.write_bytes(manifest_bytes)
        live_agy = root / "live-agy"
        live_agy.write_bytes(patched_1527)
        os.chmod(live_agy, 0o755)
        check = impl.sync_payload_agy(
            live_agy, payload_manifest=manifest_path, check_only=True
        )
        assert check["ok"] is False and check["action"] == "needs_upgrade"
        assert check["version"] == "1.5.27" and check["target_version"] == "1.6.0"
        sync_opener = _FakeOpener({pin_160["url"]: archive_160})
        outcome = impl.sync_payload_agy(
            live_agy,
            payload_manifest=manifest_path,
            reuse_agy=live_agy,
            opener=sync_opener,
            patch_agy=fail_patch,
        )
        assert outcome["ok"] is True
        assert outcome["action"] == "upgraded"
        assert outcome["previous_version"] == "1.5.27"
        assert outcome["version"] == "1.6.0"
        assert live_agy.read_bytes() == raw_160
        assert sync_opener.requests == [pin_160["url"]]


def test_payload_driven_keeps_1527_when_manifest_requires_1520():
    """Host with verified 1.5.27 + payload manifest (min_agy_version=1.5.20) keeps 1.5.27 without churn."""
    pin_160, _, _, _ = _agy_fixture("1.6.0")
    pin_1527, _, _, patched_1527 = _agy_fixture("1.5.27")
    pin_1520, _, _, _ = _agy_fixture("1.5.20")
    manifest = {"family": "crag", "encrypted": True, "software_version": "0.6.40", "min_agy_version": "1.5.20"}
    with _using_pins(pin_160, pin_1527, pin_1520), tempfile.TemporaryDirectory() as tmp:
        root = Path(tmp)
        manifest_path = root / "manifest.json"
        manifest_path.write_text(json.dumps(manifest), encoding="utf-8")
        live_agy = root / "agy"
        live_agy.write_bytes(patched_1527)
        os.chmod(live_agy, 0o755)
        before = live_agy.stat()
        opener = _FakeOpener({})
        check = impl.sync_payload_agy(live_agy, payload_manifest=manifest_path, check_only=True)
        assert check["ok"] is True and check["action"] == "reused" and check["version"] == "1.5.27"
        outcome = impl.sync_payload_agy(
            live_agy, payload_manifest=manifest_path, reuse_agy=live_agy, opener=opener
        )
        assert outcome["ok"] is True and outcome["action"] == "reused" and outcome["version"] == "1.5.27"
        assert not opener.requests
        after = live_agy.stat()
        assert (after.st_ino, after.st_mtime_ns) == (before.st_ino, before.st_mtime_ns)


def test_payload_driven_reuses_stock_160_without_redownloading():
    """Host with stock 1.6.0 + payload manifest (min_agy_version=1.6.0) reuses it untouched."""
    pin_160, _, raw_160, _ = _agy_fixture("1.6.0")
    pin_1527, _, _, _ = _agy_fixture("1.5.27")
    manifest = {
        "family": "crag",
        "encrypted": True,
        "software_version": "0.6.49",
        "min_agy_version": "1.6.0",
        "sha256": {"agy": pin_160["unpatched_sha256"]},
    }
    with _using_pins(pin_160, pin_1527), tempfile.TemporaryDirectory() as tmp:
        root = Path(tmp)
        manifest_path = root / "manifest.json"
        manifest_path.write_text(json.dumps(manifest), encoding="utf-8")
        live_agy = root / "agy"
        live_agy.write_bytes(raw_160)
        os.chmod(live_agy, 0o755)
        before = live_agy.stat()
        opener = _FakeOpener({})
        outcome = impl.sync_payload_agy(
            live_agy,
            payload_manifest=manifest_path,
            reuse_agy=live_agy,
            opener=opener,
            patch_agy=lambda _p: (_ for _ in ()).throw(AssertionError("must not patch stock 1.6.0")),
        )
        assert outcome["ok"] is True and outcome["action"] == "reused" and outcome["version"] == "1.6.0"
        assert not opener.requests
        after = live_agy.stat()
        assert (after.st_ino, after.st_mtime_ns) == (before.st_ino, before.st_mtime_ns)
        assert live_agy.read_bytes() == raw_160


def test_explicit_agy_version_below_payload_min_is_rejected():
    """Explicit --agy-version 1.5.27 with payload min_agy_version 1.6.0 must fail cleanly."""
    pin_160, _, _, _ = _agy_fixture("1.6.0")
    pin_1527, _, _, patched_1527 = _agy_fixture("1.5.27")
    manifest = {"family": "crag", "encrypted": True, "software_version": "0.6.49", "min_agy_version": "1.6.0"}
    with _using_pins(pin_160, pin_1527), tempfile.TemporaryDirectory() as tmp:
        root = Path(tmp)
        manifest_path = root / "manifest.json"
        manifest_path.write_text(json.dumps(manifest), encoding="utf-8")
        live_agy = root / "agy"
        live_agy.write_bytes(patched_1527)
        os.chmod(live_agy, 0o755)
        try:
            impl.sync_payload_agy(
                live_agy,
                payload_manifest=manifest_path,
                version="1.5.27",
                opener=_FakeOpener({}),
            )
        except ValueError as error:
            assert "below payload min_agy_version 1.6.0" in str(error), str(error)
        else:
            raise AssertionError("sync_payload_agy accepted --agy-version below min_agy_version")
        assert live_agy.read_bytes() == patched_1527

        # CLI --agy-only --payload-manifest --agy-version 1.5.27 also exits non-zero.
        argv = [
            str(impl.__file__),
            "--agy-only",
            "--dest",
            str(live_agy),
            "--payload-manifest",
            str(manifest_path),
            "--agy-version",
            "1.5.27",
        ]
        stderr_buf = io.StringIO()
        with patch.object(sys, "argv", argv), patch.object(sys, "stderr", stderr_buf):
            assert impl.main() == 1
        assert "below payload min_agy_version 1.6.0" in stderr_buf.getvalue()


def test_sync_payload_agy_atomic_failure_preserves_original_binary():
    """If downloading/verifying target agy fails during upgrade, original agy stays untouched."""
    pin_160, archive_160, _, _ = _agy_fixture("1.6.0")
    bad_pin_160 = {**pin_160, "archive_sha512": "0" * 128}
    pin_1527, _, _, patched_1527 = _agy_fixture("1.5.27")
    manifest = {"family": "crag", "encrypted": True, "software_version": "0.6.49", "min_agy_version": "1.6.0"}
    with _using_pins(bad_pin_160, pin_1527), tempfile.TemporaryDirectory() as tmp:
        root = Path(tmp)
        manifest_path = root / "manifest.json"
        manifest_path.write_text(json.dumps(manifest), encoding="utf-8")
        live_agy = root / "agy"
        live_agy.write_bytes(patched_1527)
        os.chmod(live_agy, 0o755)
        before = live_agy.stat()
        opener = _FakeOpener({pin_160["url"]: archive_160})
        try:
            impl.sync_payload_agy(
                live_agy,
                payload_manifest=manifest_path,
                reuse_agy=live_agy,
                opener=opener,
            )
        except (RuntimeError, ValueError) as error:
            assert "SHA-512" in str(error), str(error)
        else:
            raise AssertionError("sync_payload_agy accepted bad SHA-512")
        after = live_agy.stat()
        assert (after.st_ino, after.st_mode, after.st_mtime_ns) == (
            before.st_ino,
            before.st_mode,
            before.st_mtime_ns,
        )
        assert live_agy.read_bytes() == patched_1527
        assert set(root.iterdir()) == {manifest_path, live_agy}


def test_sync_payload_agy_check_only_exit_codes():
    """CLI --agy-only --check-only returns 0 when satisfied, 10 when upgrade needed, 1 on unsupported min."""
    pin_160, _, raw_160, _ = _agy_fixture("1.6.0")
    pin_1527, _, _, patched_1527 = _agy_fixture("1.5.27")
    with _using_pins(pin_160, pin_1527), tempfile.TemporaryDirectory() as tmp:
        root = Path(tmp)
        manifest_160 = root / "m160.json"
        manifest_160.write_text(json.dumps({"min_agy_version": "1.6.0"}), encoding="utf-8")
        manifest_future = root / "mfuture.json"
        manifest_future.write_text(json.dumps({"min_agy_version": "9.0.0"}), encoding="utf-8")
        agy = root / "agy"
        agy.write_bytes(patched_1527)
        os.chmod(agy, 0o755)

        def run_check(manifest_path):
            argv = [
                str(impl.__file__),
                "--agy-only",
                "--check-only",
                "--payload-manifest",
                str(manifest_path),
                "--dest",
                str(agy),
            ]
            old_umask = os.umask(0o077)
            try:
                with patch.object(sys, "argv", argv):
                    return impl.main()
            finally:
                os.umask(old_umask)

        assert run_check(manifest_160) == 10
        agy.write_bytes(raw_160)
        os.chmod(agy, 0o755)
        assert run_check(manifest_160) == 0
        assert run_check(manifest_future) == 1


def test_kernel_driven_160_vs_161_upgrade_reuse_and_downgrade_protection():
    """0.6.65 upgrades 1.6.0 -> 1.6.1 and keeps 1.6.1; 0.6.64 stays on 1.6.0 and rejects 1.6.1."""
    pin_167, archive_167, raw_167, expected_167 = _agy_fixture("1.6.7")
    pin_161, archive_161, raw_161, expected_161 = _agy_fixture("1.6.1")
    pin_160, archive_160, raw_160, expected_160 = _agy_fixture("1.6.0")
    assert raw_167 == expected_167 and raw_161 == expected_161 and raw_160 == expected_160
    pubkey_bytes = b"test-pubkey-pem"
    pubkey_pin = {"size": len(pubkey_bytes), "sha256": _sha256_hex(pubkey_bytes)}

    def make_manifest(software_version, *, supports_161):
        caps = ["agy_1_6_0_canonical_gate_v1", "rolling_spec_lock_v1"]
        proto = {"agy_1_6_0_canonical_gate_v1": True, "min_agy_version": "1.6.0"}
        agy_sha = pin_160["unpatched_sha256"]
        if supports_161:
            caps += ["agy_1_6_1_canonical_gate_v1", "native_office_documents_v1", "native_media_options_v1"]
            proto.update({
                "agy_1_6_1_canonical_gate_v1": True,
                "native_office_documents_v1": True,
                "native_media_options_v1": True,
                "native_media_options_min_agy_version": "1.6.1",
            })
            agy_sha = pin_161["unpatched_sha256"]
        return {
            "family": "crag",
            "encrypted": True,
            "software_version": software_version,
            "min_agy_version": "1.6.0",
            "capabilities": caps,
            "protocol_capabilities": proto,
            "sha256": {
                "craggemini": _sha256_hex(b"k-" + software_version.encode()),
                "craggemini.payload.enc": _sha256_hex(b"e-" + software_version.encode()),
                "libagy_bridge.so": _sha256_hex(b"b-" + software_version.encode()),
                "crag-license-public.pem": _sha256_hex(pubkey_bytes),
                "agy": agy_sha,
            },
        }

    def fail_patch(_path):
        raise AssertionError("stock 1.6.x must never be patched")

    m64 = make_manifest("0.6.64", supports_161=False)
    m65 = make_manifest("0.6.65", supports_161=True)

    with _using_pins(pin_161, pin_160), tempfile.TemporaryDirectory() as tmp:
        root = Path(tmp)
        m64_path = root / "m64.json"
        m65_path = root / "m65.json"
        m64_path.write_text(json.dumps(m64), encoding="utf-8")
        m65_path.write_text(json.dumps(m65), encoding="utf-8")
        live_agy = root / "agy"

        # 1. Fresh install on 0.6.64 -> installs 1.6.0 (never 1.6.1)
        op64 = _FakeOpener({pin_160["url"]: archive_160})
        res = impl.sync_payload_agy(live_agy, payload_manifest=m64_path, opener=op64, patch_agy=fail_patch)
        assert res["ok"] and res["version"] == "1.6.0" and live_agy.read_bytes() == raw_160
        assert op64.requests == [pin_160["url"]]

        # 2. Re-check 0.6.64 with 1.6.0 -> reused untouched
        before64 = live_agy.stat()
        chk64 = impl.sync_payload_agy(live_agy, payload_manifest=m64_path, check_only=True)
        assert chk64["ok"] is True and chk64["action"] == "reused" and chk64["version"] == "1.6.0"
        res = impl.sync_payload_agy(live_agy, payload_manifest=m64_path, reuse_agy=live_agy, opener=_FakeOpener({}), patch_agy=fail_patch)
        assert res["action"] == "reused" and live_agy.stat().st_ino == before64.st_ino

        # 3. Upgrade 0.6.64 (1.6.0) -> 0.6.65 -> upgrades agy 1.6.0 -> 1.6.1
        chk65 = impl.sync_payload_agy(live_agy, payload_manifest=m65_path, check_only=True)
        assert chk65["ok"] is False and chk65["action"] == "needs_upgrade" and chk65["target_version"] == "1.6.1"
        op65 = _FakeOpener({pin_161["url"]: archive_161})
        res = impl.sync_payload_agy(live_agy, payload_manifest=m65_path, reuse_agy=live_agy, opener=op65, patch_agy=fail_patch)
        assert res["ok"] and res["action"] == "upgraded" and res["previous_version"] == "1.6.0" and res["version"] == "1.6.1"
        assert live_agy.read_bytes() == raw_161
        assert op65.requests == [pin_161["url"]]

        # 4. Re-check 0.6.65 with 1.6.1 -> reused untouched (never downgraded)
        before65 = live_agy.stat()
        chk65_ok = impl.sync_payload_agy(live_agy, payload_manifest=m65_path, check_only=True)
        assert chk65_ok["ok"] is True and chk65_ok["action"] == "reused" and chk65_ok["version"] == "1.6.1"
        res = impl.sync_payload_agy(live_agy, payload_manifest=m65_path, reuse_agy=live_agy, opener=_FakeOpener({}), patch_agy=fail_patch)
        assert res["action"] == "reused" and live_agy.stat().st_ino == before65.st_ino

        # 5. Pairing 1.6.1 with 0.6.64 (1.6.0-only): check fails, sync aligns back to 1.6.0, explicit 1.6.1 rejected
        chk_mismatch = impl.sync_payload_agy(live_agy, payload_manifest=m64_path, check_only=True)
        assert chk_mismatch["ok"] is False and chk_mismatch["target_version"] == "1.6.0"
        try:
            impl.sync_payload_agy(live_agy, payload_manifest=m64_path, version="1.6.1", opener=_FakeOpener({}))
        except ValueError as err:
            assert "1.6.0" in str(err), str(err)
        else:
            raise AssertionError("0.6.64 manifest accepted explicit agy 1.6.1")
        op64_back = _FakeOpener({pin_160["url"]: archive_160})
        res = impl.sync_payload_agy(live_agy, payload_manifest=m64_path, reuse_agy=live_agy, opener=op64_back, patch_agy=fail_patch)
        assert res["ok"] and res["version"] == "1.6.0" and live_agy.read_bytes() == raw_160

        # 6. prepare_remote_tag upgrading 0.6.64 (reuse 1.6.0) -> 0.6.65 installs 1.6.1 alongside 0.6.65
        parent = root / "private"
        parent.mkdir(mode=0o700)
        os.chmod(parent, 0o700)
        tag65 = "payload-2026.12.30-gemini-0.6.65"
        rel65 = RELEASE_PREFIX + tag65
        assets65 = {
            f"{rel65}/crag-license-public.pem": pubkey_bytes,
            f"{rel65}/manifest.json": json.dumps(m65).encode("utf-8"),
            f"{rel65}/craggemini": b"k-0.6.65",
            f"{rel65}/craggemini.payload.enc": b"e-0.6.65",
            f"{rel65}/libagy_bridge.so": b"b-0.6.65",
            pin_161["url"]: archive_161,
        }
        dest65 = parent / "staged-0665"
        op_remote = _FakeOpener(assets65)
        ver = impl.prepare_remote_tag(
            dest65, tag65, pubkey_pin, reuse_agy=live_agy, opener=op_remote,
            verify=lambda _s, _v: None, patch_agy=fail_patch,
        )
        assert ver == "0.6.65" and (dest65 / "agy").read_bytes() == raw_161
        assert pin_161["url"] in op_remote.requests

        # 7. Upgrade 0.6.65 (1.6.1) -> 0.6.66 (agy_1_6_7_canonical_gate_v1) upgrades 1.6.1 -> 1.6.7
        #    and rolling back to 0.6.65 aligns back to 1.6.1 cleanly.
        m66 = {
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
                "native_heic_images_min_agy_version": "1.6.5",
                "min_agy_version": "1.6.0",
            },
            "sha256": {
                "craggemini": _sha256_hex(b"k-0.6.66"),
                "craggemini.payload.enc": _sha256_hex(b"e-0.6.66"),
                "libagy_bridge.so": _sha256_hex(b"b-0.6.66"),
                "crag-license-public.pem": _sha256_hex(pubkey_bytes),
                "agy": pin_167["unpatched_sha256"],
            },
        }
        m66_path = root / "m66.json"
        m66_path.write_text(json.dumps(m66), encoding="utf-8")
        with _using_pins(pin_167, pin_161, pin_160):
            live_agy.write_bytes(raw_161)
            chk66 = impl.sync_payload_agy(live_agy, payload_manifest=m66_path, check_only=True)
            assert chk66["ok"] is False and chk66["action"] == "needs_upgrade" and chk66["target_version"] == "1.6.7"
            op66 = _FakeOpener({pin_167["url"]: archive_167})
            res66 = impl.sync_payload_agy(live_agy, payload_manifest=m66_path, reuse_agy=live_agy, opener=op66, patch_agy=fail_patch)
            assert res66["ok"] and res66["action"] == "upgraded" and res66["previous_version"] == "1.6.1" and res66["version"] == "1.6.7"
            assert live_agy.read_bytes() == raw_167
            chk66_ok = impl.sync_payload_agy(live_agy, payload_manifest=m66_path, check_only=True)
            assert chk66_ok["ok"] is True and chk66_ok["action"] == "reused" and chk66_ok["version"] == "1.6.7"
            chk65_back = impl.sync_payload_agy(live_agy, payload_manifest=m65_path, check_only=True)
            assert chk65_back["ok"] is False and chk65_back["target_version"] == "1.6.1"


def load_tests(loader, tests, pattern):
    import unittest

    suite = unittest.TestSuite()
    for name, case in sorted(globals().items()):
        if name.startswith("test_") and callable(case):
            suite.addTest(unittest.FunctionTestCase(case, description=name))
    return suite


def test_malformed_grant_token_is_reported_as_a_grant_error():
    for token in ("CRAGD1.!!!.AAAA", "CRAGD1.AAAA.!!!", "CRAGD1.AB.AAAA"):
        data = {"grant": token, "broker_url": "https://dl.vm2api.org"}
        try:
            impl._checked_grant(
                data,
                host_id="a" * 64,
                public_key=b"\0" * 32,
                broker_url="https://dl.vm2api.org",
                now=0,
            )
        except RuntimeError as error:
            assert str(error) == "invalid artifact download grant", (token, error)
        except ValueError as error:
            raise AssertionError(f"{token} reported as {error}") from None
        else:
            raise AssertionError(f"{token} accepted")


if __name__ == "__main__":
    for name, case in sorted(globals().items()):
        if name.startswith("test_"):
            case()
    print(f"fetch-default-gemini: {sum(name.startswith('test_') for name in globals())} tests passed")
