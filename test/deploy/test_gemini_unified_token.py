"""#4392: unified consumer OAuth discovery and auth_method preservation on the Gemini host.

Synthetic data only: every token value here is fabricated and matches no real account.
No network, no real profile, no credentials.
"""

import importlib.util
import json
import os
from pathlib import Path
import tempfile
import threading
from types import SimpleNamespace
import unittest
from unittest.mock import patch

ROOT = Path(__file__).resolve().parents[2]


def _load(name, rel):
    spec = importlib.util.spec_from_file_location(name, ROOT / rel)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


host = _load("gemini_host_under_test", "scripts/gemini-host.py")
# Baseline has no TOKEN_NAME_UNIFIED; name it here so pre-fix runs FAIL on behavior.
if not hasattr(host, "TOKEN_NAME_UNIFIED"):
    host.TOKEN_NAME_UNIFIED = f"{host.TOKEN_NAME}-unified"
account = _load("gemini_host_account_under_test", "scripts/gemini_host_account.py")

# Fabricated, structurally valid values (never real credentials).
FAKE_ACCESS = "ya29.synthetic-access-token-for-tests"
FAKE_REFRESH = "1//synthetic-refresh-token-for-tests"
CONSUMER_ID = "111111111111-consumer.apps.googleusercontent.com"
CLOUD_ID = "222222222222-cloud.apps.googleusercontent.com"


def unified_doc():
    return {
        "token": {
            "access_token": FAKE_ACCESS,
            "refresh_token": FAKE_REFRESH,
            "expiry": "2099-01-01T00:00:00Z",
        },
        "auth_method": "consumer",
        "unified": True,
        "id_token_email": "synthetic@example.invalid",
    }


def legacy_doc(access=FAKE_ACCESS):
    return {
        "token": {
            "access_token": access,
            "refresh_token": FAKE_REFRESH,
            "expiry": "2099-01-01T00:00:00Z",
        },
        "auth_method": "consumer",
    }


# `profile_secrets` requires a root-owned profile root (uid 0, no group/other write),
# so the discovery tests need euid 0 — e.g. `unshare -r python3 -m unittest ...`.
NEEDS_ROOT = os.geteuid() != 0


def token_name_of(profile, uid):
    """Resolved token filename, tolerating hosts without the #4392 helper."""
    helper = getattr(host, "profile_token_name", None)
    if helper is None:
        return host.TOKEN_NAME if host.profile_secrets(profile, uid) else None
    return helper(profile, uid)


class ProfileFixture:
    """A root-owned profile tree shaped like the host expects, owned by this uid."""

    def __init__(self, tmp):
        self.uid = os.geteuid()
        self.dir = Path(tmp) / "profile"
        self.token_dir = self.dir / "home" / ".gemini" / "antigravity-cli"
        self.token_dir.mkdir(parents=True)
        os.chmod(self.dir, 0o755)
        for part in (self.dir / "home", self.dir / "home" / ".gemini", self.token_dir):
            os.chmod(part, 0o700)

    def write(self, name, doc, mode=0o600):
        path = self.token_dir / name
        path.write_text(json.dumps(doc), encoding="utf-8")
        os.chmod(path, mode)
        return path


@unittest.skipIf(NEEDS_ROOT, "profile_secrets requires a root-owned profile (run under unshare -r)")
class UnifiedTokenDiscoveryTests(unittest.TestCase):
    """profile_secrets must accept either token filename (#4392 step 1)."""

    def test_legacy_only_still_readable(self):
        with tempfile.TemporaryDirectory() as tmp:
            fx = ProfileFixture(tmp)
            fx.write(host.TOKEN_NAME, legacy_doc())
            found = host.profile_secrets(fx.dir, fx.uid)
            self.assertIsNotNone(found, "legacy-only profile must keep working")
            self.assertIn(FAKE_ACCESS, found)
            self.assertEqual(token_name_of(fx.dir, fx.uid), host.TOKEN_NAME)

    def test_unified_only_is_discovered(self):
        with tempfile.TemporaryDirectory() as tmp:
            fx = ProfileFixture(tmp)
            fx.write(host.TOKEN_NAME_UNIFIED, unified_doc())
            found = host.profile_secrets(fx.dir, fx.uid)
            self.assertIsNotNone(
                found, "AGY's unified consumer token must be discovered (#4392)"
            )
            self.assertIn(FAKE_ACCESS, found)
            self.assertIn(FAKE_REFRESH, found)
            self.assertEqual(token_name_of(fx.dir, fx.uid), host.TOKEN_NAME_UNIFIED)

    def test_both_present_prefers_legacy_for_rolling_hosts(self):
        with tempfile.TemporaryDirectory() as tmp:
            fx = ProfileFixture(tmp)
            fx.write(host.TOKEN_NAME, legacy_doc(access="ya29.synthetic-legacy-wins"))
            fx.write(host.TOKEN_NAME_UNIFIED, unified_doc())
            found = host.profile_secrets(fx.dir, fx.uid)
            self.assertIn(
                "ya29.synthetic-legacy-wins",
                found,
                "legacy name stays authoritative so old hosts and new panels agree",
            )
            self.assertEqual(token_name_of(fx.dir, fx.uid), host.TOKEN_NAME)

    def test_missing_both_returns_none(self):
        with tempfile.TemporaryDirectory() as tmp:
            fx = ProfileFixture(tmp)
            self.assertIsNone(host.profile_secrets(fx.dir, fx.uid))


@unittest.skipIf(NEEDS_ROOT, "profile_secrets requires a root-owned profile (run under unshare -r)")
class UnifiedTokenGuardTests(unittest.TestCase):
    """Each safety rule gets a counterexample that violates only that rule (#15)."""

    def test_group_or_world_readable_token_is_rejected(self):
        for mode in (0o640, 0o604):
            with self.subTest(mode=oct(mode)), tempfile.TemporaryDirectory() as tmp:
                fx = ProfileFixture(tmp)
                fx.write(host.TOKEN_NAME_UNIFIED, unified_doc(), mode=mode)
                self.assertIsNone(
                    host.profile_secrets(fx.dir, fx.uid),
                    "permission check must still fail closed on the unified name",
                )

    def test_symlinked_token_is_not_followed(self):
        with tempfile.TemporaryDirectory() as tmp:
            fx = ProfileFixture(tmp)
            outside = Path(tmp) / "outside.json"
            outside.write_text(json.dumps(unified_doc()), encoding="utf-8")
            os.chmod(outside, 0o600)
            os.symlink(outside, fx.token_dir / host.TOKEN_NAME_UNIFIED)
            self.assertIsNone(
                host.profile_secrets(fx.dir, fx.uid),
                "O_NOFOLLOW must still apply to the unified name",
            )

    def test_malformed_payloads_are_rejected_not_raised(self):
        cases = {
            "truncated_json": '{"token": {"access_token": "ya29.x"',
            "token_not_object": json.dumps({"token": "not-an-object"}),
            "missing_access_token": json.dumps({"token": {"refresh_token": FAKE_REFRESH}}),
            "access_token_wrong_type": json.dumps({"token": {"access_token": 42}}),
            "empty_file": "",
            "top_level_list": json.dumps([unified_doc()]),
        }
        for label, payload in cases.items():
            with self.subTest(case=label), tempfile.TemporaryDirectory() as tmp:
                fx = ProfileFixture(tmp)
                path = fx.token_dir / host.TOKEN_NAME_UNIFIED
                path.write_text(payload, encoding="utf-8")
                os.chmod(path, 0o600)
                self.assertIsNone(host.profile_secrets(fx.dir, fx.uid), label)

    def test_malformed_unified_does_not_hide_a_good_legacy_token(self):
        with tempfile.TemporaryDirectory() as tmp:
            fx = ProfileFixture(tmp)
            fx.write(host.TOKEN_NAME, legacy_doc())
            bad = fx.token_dir / host.TOKEN_NAME_UNIFIED
            bad.write_text('{"token": {', encoding="utf-8")
            os.chmod(bad, 0o600)
            self.assertIsNotNone(host.profile_secrets(fx.dir, fx.uid))

    def test_profile_isolation_is_per_account(self):
        with tempfile.TemporaryDirectory() as tmp:
            first = ProfileFixture(tmp)
            first.write(host.TOKEN_NAME_UNIFIED, unified_doc())
            second_root = Path(tmp) / "other"
            (second_root / "home" / ".gemini" / "antigravity-cli").mkdir(parents=True)
            self.assertIsNone(
                host.profile_secrets(second_root, first.uid),
                "one account's token must never satisfy another account's profile",
            )


class AccountProfileFixture:
    """A profile tree as the account module sees it (owned by this uid, no root needed)."""

    def __init__(self, tmp, subdir="account-profile"):
        self.dir = Path(tmp) / subdir
        self.token_dir = self.dir / "home" / ".gemini" / "antigravity-cli"
        self.token_dir.mkdir(parents=True)
        for part in (self.dir, self.dir / "home", self.dir / "home" / ".gemini", self.token_dir):
            os.chmod(part, 0o700)

    def write(self, name, doc, mode=0o600):
        path = self.token_dir / name
        path.write_text(json.dumps(doc), encoding="utf-8")
        os.chmod(path, mode)
        return path

    def read(self, name):
        path = self.token_dir / name
        return json.loads(path.read_text(encoding="utf-8")) if path.exists() else None

    def names(self):
        """Token files present; the refresh lock and staging dotfiles are not tokens."""
        return sorted(p.name for p in self.token_dir.iterdir() if not p.name.startswith("."))


ACCOUNT_TOKEN_NAME = getattr(account, "TOKEN_NAME", "antigravity-oauth-token")
ACCOUNT_TOKEN_NAME_UNIFIED = getattr(
    account, "TOKEN_NAME_UNIFIED", f"{ACCOUNT_TOKEN_NAME}-unified"
)


class AccountTokenIoTests(unittest.TestCase):
    """`gemini_host_account.read_token` / `_write_token` must know both names too (#4392).

    The merged fix taught `gemini-host.py` about the unified file, but the account
    module — which every probe / refresh / models RPC goes through — still opened
    only the legacy name, so a unified-only profile answered `gemini_oauth_required`.
    """

    def test_legacy_only_still_readable(self):
        with tempfile.TemporaryDirectory() as tmp:
            fx = AccountProfileFixture(tmp)
            fx.write(ACCOUNT_TOKEN_NAME, legacy_doc())
            doc = account.read_token(fx.dir)
            self.assertIsNotNone(doc, "legacy-only profile must keep working")
            self.assertEqual(doc["token"]["access_token"], FAKE_ACCESS)

    def test_unified_only_is_readable(self):
        with tempfile.TemporaryDirectory() as tmp:
            fx = AccountProfileFixture(tmp)
            fx.write(ACCOUNT_TOKEN_NAME_UNIFIED, unified_doc())
            doc = account.read_token(fx.dir)
            self.assertIsNotNone(
                doc, "the account module must read AGY's unified token too (#4392)"
            )
            self.assertEqual(doc["auth_method"], "consumer")
            self.assertEqual(doc["token"]["refresh_token"], FAKE_REFRESH)

    def test_both_present_prefers_legacy_like_the_host(self):
        with tempfile.TemporaryDirectory() as tmp:
            fx = AccountProfileFixture(tmp)
            fx.write(ACCOUNT_TOKEN_NAME, legacy_doc(access="ya29.synthetic-legacy-wins"))
            fx.write(ACCOUNT_TOKEN_NAME_UNIFIED, unified_doc())
            doc = account.read_token(fx.dir)
            self.assertEqual(
                doc["token"]["access_token"],
                "ya29.synthetic-legacy-wins",
                "account and host must agree on which file is authoritative",
            )

    def test_missing_both_returns_none(self):
        with tempfile.TemporaryDirectory() as tmp:
            fx = AccountProfileFixture(tmp)
            self.assertIsNone(account.read_token(fx.dir))

    def test_group_or_world_readable_token_is_rejected(self):
        for name in (ACCOUNT_TOKEN_NAME, ACCOUNT_TOKEN_NAME_UNIFIED):
            for mode in (0o640, 0o604):
                with self.subTest(name=name, mode=oct(mode)), tempfile.TemporaryDirectory() as tmp:
                    fx = AccountProfileFixture(tmp)
                    fx.write(name, unified_doc(), mode=mode)
                    self.assertIsNone(
                        account.read_token(fx.dir),
                        "the permission check must fail closed on both names",
                    )

    def test_symlinked_token_is_not_followed(self):
        for name in (ACCOUNT_TOKEN_NAME, ACCOUNT_TOKEN_NAME_UNIFIED):
            with self.subTest(name=name), tempfile.TemporaryDirectory() as tmp:
                fx = AccountProfileFixture(tmp)
                outside = Path(tmp) / f"outside-{name}.json"
                outside.write_text(json.dumps(unified_doc()), encoding="utf-8")
                os.chmod(outside, 0o600)
                os.symlink(outside, fx.token_dir / name)
                self.assertIsNone(
                    account.read_token(fx.dir), "O_NOFOLLOW must apply to both names"
                )

    def test_malformed_payloads_are_rejected_not_raised(self):
        cases = {
            "truncated_json": '{"token": {"access_token": "ya29.x"',
            "empty_file": "",
            "top_level_list": json.dumps([unified_doc()]),
            "top_level_string": json.dumps("not-a-doc"),
        }
        for label, payload in cases.items():
            with self.subTest(case=label), tempfile.TemporaryDirectory() as tmp:
                fx = AccountProfileFixture(tmp)
                path = fx.token_dir / ACCOUNT_TOKEN_NAME_UNIFIED
                path.write_text(payload, encoding="utf-8")
                os.chmod(path, 0o600)
                self.assertIsNone(account.read_token(fx.dir), label)

    def test_malformed_unified_does_not_hide_a_good_legacy_token(self):
        with tempfile.TemporaryDirectory() as tmp:
            fx = AccountProfileFixture(tmp)
            fx.write(ACCOUNT_TOKEN_NAME, legacy_doc())
            bad = fx.token_dir / ACCOUNT_TOKEN_NAME_UNIFIED
            bad.write_text('{"token": {', encoding="utf-8")
            os.chmod(bad, 0o600)
            doc = account.read_token(fx.dir)
            self.assertIsNotNone(doc)
            self.assertEqual(doc["token"]["access_token"], FAKE_ACCESS)

    def test_unified_only_write_back_reuses_the_same_file(self):
        with tempfile.TemporaryDirectory() as tmp:
            fx = AccountProfileFixture(tmp)
            fx.write(ACCOUNT_TOKEN_NAME_UNIFIED, unified_doc())
            rotated = dict(unified_doc())
            rotated["token"] = dict(rotated["token"], access_token="ya29.synthetic-rotated")
            self.assertTrue(account._write_token(fx.dir, rotated))
            self.assertEqual(
                fx.names(),
                [ACCOUNT_TOKEN_NAME_UNIFIED],
                "a refresh must not leave a second, stale token file",
            )
            self.assertEqual(
                fx.read(ACCOUNT_TOKEN_NAME_UNIFIED)["token"]["access_token"],
                "ya29.synthetic-rotated",
            )
            self.assertEqual(
                (fx.token_dir / ACCOUNT_TOKEN_NAME_UNIFIED).stat().st_mode & 0o777, 0o600
            )

    def test_write_back_defaults_to_the_legacy_name_on_an_empty_profile(self):
        with tempfile.TemporaryDirectory() as tmp:
            fx = AccountProfileFixture(tmp)
            self.assertTrue(account._write_token(fx.dir, legacy_doc()))
            self.assertEqual(fx.names(), [ACCOUNT_TOKEN_NAME])

    def test_write_back_keeps_the_legacy_name_when_both_exist(self):
        with tempfile.TemporaryDirectory() as tmp:
            fx = AccountProfileFixture(tmp)
            fx.write(ACCOUNT_TOKEN_NAME, legacy_doc())
            fx.write(ACCOUNT_TOKEN_NAME_UNIFIED, unified_doc())
            rotated = dict(legacy_doc(access="ya29.synthetic-rotated"))
            self.assertTrue(account._write_token(fx.dir, rotated))
            self.assertEqual(
                fx.read(ACCOUNT_TOKEN_NAME)["token"]["access_token"], "ya29.synthetic-rotated"
            )
            self.assertEqual(
                fx.read(ACCOUNT_TOKEN_NAME_UNIFIED)["token"]["access_token"],
                FAKE_ACCESS,
                "the non-authoritative file is left untouched",
            )

    def test_write_is_atomic_and_leaves_no_staging_file(self):
        with tempfile.TemporaryDirectory() as tmp:
            fx = AccountProfileFixture(tmp)
            fx.write(ACCOUNT_TOKEN_NAME_UNIFIED, unified_doc())
            account._write_token(fx.dir, unified_doc())
            leftovers = [
                p.name
                for p in fx.token_dir.iterdir()
                if p.name.startswith(f".{ACCOUNT_TOKEN_NAME}")
            ]
            self.assertEqual(leftovers, [], "the staging file must be renamed, never left behind")
            self.assertEqual(fx.names(), [ACCOUNT_TOKEN_NAME_UNIFIED])

    def test_write_failure_is_reported_not_raised(self):
        """An unwritable profile answers False; the caller turns that into token_write_failed."""
        with tempfile.TemporaryDirectory() as tmp:
            fx = AccountProfileFixture(tmp)
            fx.write(ACCOUNT_TOKEN_NAME_UNIFIED, unified_doc())
            missing = Path(tmp) / "gone"
            self.assertFalse(account._write_token(missing, unified_doc()))
            if os.geteuid() != 0:  # root ignores directory permissions
                os.chmod(fx.token_dir, 0o500)
                try:
                    self.assertFalse(account._write_token(fx.dir, unified_doc()))
                finally:
                    os.chmod(fx.token_dir, 0o700)


class FakeRemote:
    """Stand-in for Google: no network, no real credentials."""

    def __init__(self, test, *, refreshed=None, probe=None, models_status=200, models=None):
        self.test = test
        self.refreshed = refreshed
        self.probe = probe or {"state": "ok", "checked_at": 0}
        self.models_status = models_status
        self.models = models or {"models": {"gemini-3-pro": {}}}
        self.refresh_calls = []
        self.probe_calls = []

    def refresh_oauth_token(self, _proxy, refresh_token, **kwargs):
        self.refresh_calls.append((refresh_token, kwargs))
        return self.refreshed or {"state": "error", "error": "refresh_transport_error"}

    def probe_oauth_token(self, _proxy, token, **_kwargs):
        self.probe_calls.append(token)
        return dict(self.probe)

    def fetch_models(self, *_args, **_kwargs):
        return self.models_status, self.models


class AccountEndpointTests(unittest.TestCase):
    """The terminal account RPCs must work on a unified-only profile (#4392).

    Synthetic profiles and a mocked remote: no network, no real account.
    """

    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)
        self.fx = AccountProfileFixture(self.tmp.name)
        self.saved = {
            name: getattr(account, name)
            for name in (
                "refresh_oauth_token",
                "probe_oauth_token",
                "_fetch_available_models_request",
            )
        }

    def tearDown(self):
        for name, fn in self.saved.items():
            setattr(account, name, fn)

    def install(self, remote):
        account.refresh_oauth_token = remote.refresh_oauth_token
        account.probe_oauth_token = remote.probe_oauth_token
        account._fetch_available_models_request = remote.fetch_models
        return remote

    def expired_unified(self):
        doc = unified_doc()
        doc["token"]["expiry"] = "2000-01-01T00:00:00Z"
        return doc

    def rotated_refresh(self):
        return {
            "state": "ok",
            "token_doc": {
                "token": {
                    "access_token": "ya29.synthetic-rotated",
                    "refresh_token": FAKE_REFRESH,
                    "expiry": "2099-01-01T00:00:00Z",
                },
                "auth_method": "gcp",
                "oauth_client_id": CLOUD_ID,
                "oauth_client_key": "cloud",
            },
        }

    def test_probe_oauth_finds_a_unified_only_profile(self):
        self.fx.write(ACCOUNT_TOKEN_NAME_UNIFIED, unified_doc())
        remote = self.install(FakeRemote(self, probe={"state": "ok", "checked_at": 1}))
        result = account.probe_oauth(None, self.fx.dir)
        self.assertEqual(
            result.get("state"),
            "ok",
            "a unified-only profile must not answer gemini_oauth_required (#4392)",
        )
        self.assertNotEqual(result.get("error_code"), "gemini_oauth_required")
        self.assertEqual(len(remote.probe_calls), 1)
        self.assertEqual(remote.probe_calls[0]["token"]["access_token"], FAKE_ACCESS)

    def test_probe_oauth_still_reports_a_truly_missing_credential(self):
        self.install(FakeRemote(self))
        result = account.probe_oauth(None, self.fx.dir)
        self.assertEqual(result.get("state"), "reauth_required")
        self.assertEqual(result.get("error_code"), "gemini_oauth_required")

    def test_refresh_rotates_the_unified_file_in_place(self):
        self.fx.write(ACCOUNT_TOKEN_NAME_UNIFIED, self.expired_unified())
        remote = self.install(FakeRemote(self, refreshed=self.rotated_refresh()))
        result = account.refresh_profile_oauth_token(
            None, self.fx.dir, oauth_clients={"KIN_GEMINI_OAUTH_CLOUD_CLIENT_ID": CLOUD_ID}
        )
        self.assertEqual(result.get("state"), "ok")
        self.assertTrue(result.get("refreshed"), "the expired unified token must be refreshed")
        self.assertEqual(len(remote.refresh_calls), 1)
        self.assertEqual(
            self.fx.names(),
            [ACCOUNT_TOKEN_NAME_UNIFIED],
            "refreshing must not create a second legacy-named token file",
        )
        stored = self.fx.read(ACCOUNT_TOKEN_NAME_UNIFIED)
        self.assertEqual(stored["token"]["access_token"], "ya29.synthetic-rotated")
        self.assertEqual(
            stored["auth_method"], "consumer", "the recorded account type must survive"
        )
        self.assertTrue(stored["unified"])

    def test_refresh_keeps_a_legacy_profile_on_the_legacy_name(self):
        legacy = legacy_doc()
        legacy["token"]["expiry"] = "2000-01-01T00:00:00Z"
        self.fx.write(ACCOUNT_TOKEN_NAME, legacy)
        self.install(FakeRemote(self, refreshed=self.rotated_refresh()))
        result = account.refresh_profile_oauth_token(
            None, self.fx.dir, oauth_clients={"KIN_GEMINI_OAUTH_CLOUD_CLIENT_ID": CLOUD_ID}
        )
        self.assertEqual(result.get("state"), "ok")
        self.assertEqual(self.fx.names(), [ACCOUNT_TOKEN_NAME])

    def test_refresh_reports_missing_credential_on_an_empty_profile(self):
        self.install(FakeRemote(self))
        result = account.refresh_profile_oauth_token(None, self.fx.dir)
        self.assertEqual(result.get("error_code"), "gemini_oauth_required")

    def test_fetch_models_reads_a_unified_only_profile(self):
        self.fx.write(ACCOUNT_TOKEN_NAME_UNIFIED, unified_doc())
        self.install(FakeRemote(self))
        result = account.fetch_oauth_models(None, self.fx.dir)
        self.assertNotEqual(
            result.get("error_code"),
            "gemini_oauth_required",
            "model listing must work off the unified token (#4392)",
        )
        self.assertIn("gemini-3-pro", result.get("models", []))

    def test_concurrent_refresh_reuses_the_token_written_by_the_winner(self):
        """The locked re-read must pick up the other refresher's file, same name."""
        self.fx.write(ACCOUNT_TOKEN_NAME_UNIFIED, self.expired_unified())
        fresh = unified_doc()
        fresh["token"]["access_token"] = "ya29.synthetic-written-by-the-winner"
        self.fx.write(ACCOUNT_TOKEN_NAME_UNIFIED, fresh)
        remote = self.install(FakeRemote(self, refreshed=self.rotated_refresh()))
        token, _res, did_refresh = account._refresh_profile_token_locked(
            None, self.fx.dir, self.expired_unified(), stale_access_token=FAKE_ACCESS
        )
        self.assertFalse(did_refresh, "a token another refresher already rotated is reused as is")
        self.assertEqual(token["token"]["access_token"], "ya29.synthetic-written-by-the-winner")
        self.assertEqual(remote.refresh_calls, [])

    def test_refresh_rechecks_disk_after_network_call(self):
        name = account.TOKEN_NAME_UNIFIED
        marker = self.fx.token_dir / MARKER
        for change in ("newer", "newer-unmarked", "content-only", "marker-only", "name", "equal", "older"):
            with self.subTest(change=change):
                (self.fx.token_dir / account.TOKEN_NAME).unlink(missing_ok=True)
                marker.touch(mode=0o600)
                path = self.fx.write(name, unified_doc())
                before_write = path.read_bytes()
                late = unified_doc()
                late["token"]["access_token"] = "synthetic-late"
                if change != "equal":
                    year = 2098 if change == "older" else 2100
                    late["token"]["expiry"] = f"{year}-01-01T00:00:00Z"

                def refresh(*args, **kwargs):
                    nonlocal before_write
                    if change in ("newer", "newer-unmarked", "content-only"):
                        winner = unified_doc()
                        winner["token"]["refresh_token"] = "1//synthetic-winner"
                        if change != "content-only":
                            winner["token"]["access_token"] = "synthetic-winner"
                            winner["token"]["expiry"] = "2101-01-01T00:00:00Z"
                        self.fx.write(name, winner)
                        before_write = path.read_bytes()
                    if change in ("newer-unmarked", "marker-only", "name"):
                        marker.unlink()
                    if change == "name":
                        self.fx.write(account.TOKEN_NAME, legacy_doc("synthetic-new-source"))
                    return {"state": "ok", "token_doc": late}

                with patch.object(account, "refresh_oauth_token", side_effect=refresh) as request:
                    result = account.refresh_profile_oauth_token(None, self.fx.dir, force=True)
                request.assert_called_once()
                self.assertEqual(path.read_bytes(), before_write)
                self.assertFalse(result["refreshed"])
                if change == "newer":
                    self.assertEqual(result["state"], "ok")
                    self.assertEqual(result["expires_at"], account._token_expiry_ms(json.loads(before_write)))
                else:
                    self.assertEqual(result["http_status"], 409)
                self.assertEqual(marker.exists(), change not in ("newer-unmarked", "marker-only", "name"))
                self.assertFalse(any(self.fx.token_dir.glob(".antigravity-oauth-token*")))

    def test_gcp_wif_profile_keeps_its_fields_through_a_refresh(self):
        wif = "projects/1/locations/global/workloadIdentityPools/p/providers/v"
        doc = {
            "token": {
                "access_token": FAKE_ACCESS,
                "refresh_token": FAKE_REFRESH,
                "expiry": "2000-01-01T00:00:00Z",
            },
            "auth_method": "gcp",
            "wif_provider": wif,
            "saved_wif_provider": wif,
            "is_gcp_tos": True,
        }
        self.fx.write(ACCOUNT_TOKEN_NAME, doc)
        refreshed = self.rotated_refresh()
        refreshed["token_doc"]["wif_provider"] = wif
        refreshed["token_doc"]["saved_wif_provider"] = wif
        remote = self.install(FakeRemote(self, refreshed=refreshed))
        result = account.refresh_profile_oauth_token(
            None, self.fx.dir, oauth_clients={"KIN_GEMINI_OAUTH_WIF_CLIENT_ID": "wif-client"}
        )
        self.assertEqual(result.get("state"), "ok")
        stored = self.fx.read(ACCOUNT_TOKEN_NAME)
        self.assertEqual(stored["auth_method"], "gcp")
        self.assertEqual(stored["wif_provider"], wif)
        self.assertTrue(stored["is_gcp_tos"])
        self.assertEqual(remote.refresh_calls[0][1].get("wif_provider"), wif)


class AuthMethodPreservationTests(unittest.TestCase):
    """A successful refresh must not infer or flip the account type (#4392 step 2)."""

    def test_refresh_keeps_recorded_consumer_auth_method(self):
        existing = dict(unified_doc())
        existing["oauth_client_id"] = CONSUMER_ID
        refreshed = {
            "token": {"access_token": "ya29.synthetic-rotated", "refresh_token": FAKE_REFRESH},
            # The cloud client accepted the refresh and reports its own tag.
            "auth_method": "gcp",
            "oauth_client_id": CLOUD_ID,
            "oauth_client_key": "cloud",
        }
        merged = account._merge_refreshed_token_doc(existing, refreshed)
        self.assertEqual(
            merged["auth_method"],
            "consumer",
            "refreshing via the cloud client must not turn a consumer account into gcp",
        )
        self.assertTrue(merged["unified"], "unified must survive the refresh")
        # The OAuth client identity is still recorded, just kept separate from the type.
        self.assertEqual(merged["oauth_client_key"], "cloud")
        self.assertEqual(merged["oauth_client_id"], CLOUD_ID)
        self.assertEqual(merged["token"]["access_token"], "ya29.synthetic-rotated")

    def test_refresh_keeps_recorded_gcp_auth_method(self):
        existing = {"token": {"access_token": FAKE_ACCESS}, "auth_method": "gcp"}
        refreshed = {
            "token": {"access_token": "ya29.synthetic-rotated"},
            "auth_method": "consumer",
        }
        merged = account._merge_refreshed_token_doc(existing, refreshed)
        self.assertEqual(
            merged["auth_method"], "gcp", "a real GCP account must not become consumer either"
        )

    def test_refresh_fills_auth_method_only_when_absent(self):
        for existing in ({"token": {"access_token": FAKE_ACCESS}},
                         {"token": {"access_token": FAKE_ACCESS}, "auth_method": "   "}):
            with self.subTest(existing=existing):
                merged = account._merge_refreshed_token_doc(
                    dict(existing),
                    {"token": {"access_token": "ya29.x"}, "auth_method": "gcp"},
                )
                self.assertEqual(merged["auth_method"], "gcp")

    def test_wif_fields_still_propagate(self):
        merged = account._merge_refreshed_token_doc(
            {"token": {"access_token": FAKE_ACCESS}, "auth_method": "consumer"},
            {
                "token": {"access_token": "ya29.x"},
                "auth_method": "gcp",
                "wif_provider": "projects/1/locations/global/workloadIdentityPools/p/providers/v",
                "saved_wif_provider": "projects/1/locations/global/workloadIdentityPools/p/providers/v",
            },
        )
        self.assertEqual(merged["auth_method"], "consumer")
        self.assertIn("wif_provider", merged, "WIF plumbing must stay intact")


class ImportCredentialUnifiedTests(unittest.TestCase):
    """The panel JSON import path must carry `unified` down to the stored token (#4392).

    `gemini-host.py` rebuilds a fresh credential dict from the validated `oauth_account`
    fields before calling the account module, so a key it does not copy is lost even
    though both ends already understand it.
    """

    @staticmethod
    def _host_import_keys(line_hint):
        """Keys the host copies into the credential it hands to the account module."""
        source = (ROOT / "scripts/gemini-host.py").read_text(encoding="utf-8")
        start = source.index(line_hint)
        return source[start : start + 1400]

    def test_authorize_rt_branch_forwards_unified(self):
        segment = self._host_import_keys('refresh_credential = {\n            "refresh_token": refresh,')
        self.assertIn(
            '"unified": unified',
            segment,
            "re-authorization must forward the unified marker to the account module",
        )

    def test_create_branch_forwards_unified(self):
        segment = self._host_import_keys('refresh_credential = {\n                        "refresh_token": refresh,')
        self.assertIn(
            '"unified": unified',
            segment,
            "environment creation must forward the unified marker too",
        )

    def test_unified_marker_survives_import_and_cloud_client_refresh(self):
        """Full synthetic chain: a unified consumer import refreshed by the cloud client."""
        calls = []

        def fake_refresh(*_a, **_k):
            # The *cloud* client is the one that accepts this refresh and tags itself `gcp`.
            return {
                "state": "ok",
                "token_doc": {
                    "token": {"access_token": "ya29.synthetic-rotated", "refresh_token": FAKE_REFRESH},
                    "auth_method": "gcp",
                    "oauth_client_id": CLOUD_ID,
                    "oauth_client_key": "cloud",
                },
            }

        def fake_probe(_proxy, doc, **_k):
            calls.append(doc)
            return {"state": "ok", "checked_at": 0, "models": ["gemini-3-pro"]}

        original = (account.refresh_oauth_token, account.probe_oauth_token)
        account.refresh_oauth_token, account.probe_oauth_token = fake_refresh, fake_probe
        try:
            out = account.probe_oauth_refresh_import(
                None, {"refresh_token": FAKE_REFRESH, "auth_method": "consumer", "unified": True}
            )
        finally:
            account.refresh_oauth_token, account.probe_oauth_token = original
        stored = out["token_doc"]
        self.assertEqual(stored["auth_method"], "consumer")
        self.assertTrue(stored["unified"], "the stored token must stay marked unified")
        self.assertEqual(stored["oauth_client_id"], CLOUD_ID, "client identity is still recorded")

    def test_bare_refresh_token_import_infers_nothing(self):
        def fake_refresh(*_a, **_k):
            return {
                "state": "ok",
                "token_doc": {
                    "token": {"access_token": "ya29.synthetic-rotated"},
                    "auth_method": "gcp",
                },
            }

        original = (account.refresh_oauth_token, account.probe_oauth_token)
        account.refresh_oauth_token = fake_refresh
        account.probe_oauth_token = lambda *_a, **_k: {"state": "ok", "checked_at": 0}
        try:
            out = account.probe_oauth_refresh_import(None, {"refresh_token": FAKE_REFRESH})
        finally:
            account.refresh_oauth_token, account.probe_oauth_token = original
        stored = out["token_doc"]
        self.assertNotIn(
            "unified", stored, "a bare refresh token must not gain an invented unified marker"
        )



class BareRefreshImportTests(unittest.TestCase):
    """A bare RT that only the cloud client accepts is a unified consumer token (#4392).

    Runs the real `refresh_oauth_token` client fallback; only the Google token
    endpoint and the account probe are faked.
    """

    CLIENTS = {
        "KIN_GEMINI_OAUTH_CONSUMER_CLIENT_ID": CONSUMER_ID,
        "KIN_GEMINI_OAUTH_CLOUD_CLIENT_ID": CLOUD_ID,
    }

    def setUp(self):
        self.saved = {
            name: getattr(account, name)
            for name in (
                "post_form_json",
                "probe_oauth_token",
                "OAUTH_REFRESH_INVALID_GRANT_BACKOFF_SECS",
            )
        }
        account.OAUTH_REFRESH_INVALID_GRANT_BACKOFF_SECS = 0
        self.token_calls = []
        self.probed = []

        def fake_probe(_proxy, doc, **_k):
            self.probed.append(dict(doc))
            return {"state": "ok", "checked_at": 0}

        account.probe_oauth_token = fake_probe

    def tearDown(self):
        for name, value in self.saved.items():
            setattr(account, name, value)

    def accepting(self, client_id):
        """Google token endpoint where only `client_id` owns the refresh token."""

        def post(_proxy, _url, form, **_k):
            self.token_calls.append(form["client_id"])
            if form["client_id"] == client_id:
                return 200, {"access_token": "ya29.synthetic-rotated", "expires_in": 3600}
            return 401, {"error": "unauthorized_client"}

        account.post_form_json = post

    def run_import(self, credential):
        out = account.probe_oauth_refresh_import(None, credential, oauth_clients=self.CLIENTS)
        self.assertIn("token_doc", out, out)
        return out["token_doc"]

    def test_bare_rt_refreshed_by_cloud_client_is_stored_as_unified_consumer(self):
        self.accepting(CLOUD_ID)
        stored = self.run_import({"refresh_token": FAKE_REFRESH})
        self.assertEqual(self.token_calls, [CONSUMER_ID, CLOUD_ID], "real client fallback ran")
        self.assertEqual(
            stored["auth_method"],
            "consumer",
            "AGY rejects a gcp token without a GCP project as 'not logged in'",
        )
        self.assertIs(stored.get("unified"), True)
        self.assertEqual(stored["oauth_client_key"], "cloud", "client identity is still recorded")
        self.assertEqual(stored["oauth_client_id"], CLOUD_ID)
        self.assertEqual(self.probed[0]["auth_method"], "consumer", "probe sees the final type")

    def test_bare_rt_refreshed_by_consumer_client_stays_plain_consumer(self):
        self.accepting(CONSUMER_ID)
        stored = self.run_import({"refresh_token": FAKE_REFRESH})
        self.assertEqual(stored["auth_method"], "consumer")
        self.assertNotIn("unified", stored, "legacy consumer tokens gain no unified marker")

    def test_explicit_gcp_hint_still_wins(self):
        self.accepting(CLOUD_ID)
        stored = self.run_import({"refresh_token": FAKE_REFRESH, "auth_method": "gcp"})
        self.assertEqual(stored["auth_method"], "gcp", "a declared GCP account stays gcp")
        self.assertNotIn("unified", stored)

    def test_any_account_type_hint_disables_the_inference(self):
        hints = (
            {"is_gcp_tos": True},
            {"is_gcp_tos": False},
            {"unified": False},
            {"oauth_client_key": "cloud"},
            {"oauth_client_id": CLOUD_ID},
        )
        for hint in hints:
            with self.subTest(hint=hint):
                self.accepting(CLOUD_ID)
                stored = self.run_import({"refresh_token": FAKE_REFRESH, **hint})
                self.assertEqual(stored["auth_method"], "gcp")
                self.assertNotIn("unified", stored)

    def test_imported_unified_doc_then_cloud_refresh_keeps_consumer_on_disk(self):
        """End to end: bare import -> on-disk doc -> later cloud refresh keeps the type."""
        self.accepting(CLOUD_ID)
        stored = self.run_import({"refresh_token": FAKE_REFRESH})
        merged = account._merge_refreshed_token_doc(
            stored,
            {
                "token": {"access_token": "ya29.synthetic-second"},
                "auth_method": "gcp",
                "oauth_client_id": CLOUD_ID,
                "oauth_client_key": "cloud",
            },
        )
        self.assertEqual(merged["auth_method"], "consumer")
        self.assertIs(merged["unified"], True)


MARKER = host.TOKEN_NAME_UNIFIED + "-session"


@unittest.skipIf(NEEDS_ROOT, "run under unshare -r for the host profile checks")
class SessionLayoutTests(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        root = Path(tmp.name)
        self.fx = ProfileFixture(root / "slot")
        self.env = {"id": "slot", "slot": 0, "profile": "profile", "auth_state": "authorized"}
        self.h = host.Host.__new__(host.Host)
        self.h.directory = root
        self.h.uid_base = self.h.egress_uid = self.fx.uid
        self.h.lock = threading.RLock()
        self.h.environments = {"slot": self.env}
        self.env.update(proxy_id="fixture", account={"expires_at": 1})
        self.h.last_inference = {}
        self.h.state_file = root / "environments.json"
        self.h.view = lambda env: dict(env)
        self.h.runs, self.h.active_infers, self.h.terminals = {}, {}, {}
        self.h.runtime_policy = {}
        self.h.ensure_payload = lambda **kw: None
        self.h.oauth_runtime_issue = lambda: None
        self.marker = self.fx.token_dir / MARKER
        self.marker.touch(mode=0o600)
        self.source = self.fx.write(host.TOKEN_NAME_UNIFIED, unified_doc())

    def auth(self):
        return self.h.operation_account(self.env)[2]

    def start(self, cls=host.Headless, auth=None):
        args = (self.h, self.env, "http://proxy.invalid:8080", auth or self.auth(), ["models"])
        with patch.object(host.Agy, "start"):
            run = cls(*args, None) if cls is host.Headless else cls(*args)
        run.directory.mkdir(mode=0o711)
        run.initialize_home(run.directory / "home")
        return run

    def assert_layout(self, directory, name, marker, *, source=None):
        cli = directory / account.TOKEN_DIR
        self.assertEqual([n for n in host.TOKEN_NAMES if (cli / n).exists()], [name])
        self.assertEqual((cli / name).read_bytes(), (source or self.fx.token_dir / name).read_bytes())
        self.assertEqual((cli / MARKER).read_bytes() if (cli / MARKER).exists() else None, marker)

    def test_models_and_usage_copy_the_snapshot_including_empty_marker(self):
        auth = self.auth()
        self.marker.unlink()
        for cls in (host.Headless, host.UsageProbeHeadless):
            with self.subTest(cls=cls):
                self.assert_layout(self.start(cls, auth).directory, host.TOKEN_NAME_UNIFIED, b"")
        self.assert_layout(self.start().directory, host.TOKEN_NAME, None, source=self.source)
        self.fx.write(host.TOKEN_NAME, legacy_doc("synthetic-legacy"))
        self.assert_layout(self.start().directory, host.TOKEN_NAME, None)

    def test_markerless_unified_runtime_rotates_back_only_to_original_source(self):
        self.marker.unlink()
        auth = self.auth()
        run = self.start(auth=auth)
        self.assert_layout(run.directory, host.TOKEN_NAME, None, source=self.source)
        self.assertFalse(self.h._sync_profile_token(self.env, run, initial_bytes=auth[1]))
        child = run.directory / account.TOKEN_DIR / host.TOKEN_NAME
        rotated = unified_doc()
        rotated["token"].update(access_token="synthetic-child", expiry="2100-01-01T00:00:00Z")
        child.write_text(json.dumps(rotated))
        self.assertTrue(self.h._sync_profile_token(self.env, run, initial_bytes=auth[1]))
        self.assertEqual(self.source.read_bytes(), child.read_bytes())
        self.assertFalse((self.fx.token_dir / host.TOKEN_NAME).exists())
        self.assertFalse(self.marker.exists())
        replacement = self.fx.write(host.TOKEN_NAME, legacy_doc("synthetic-replacement"))
        before = replacement.read_bytes()
        self.assertFalse(self.h._sync_profile_token(self.env, run, initial_bytes=auth[1]))
        self.assertEqual(replacement.read_bytes(), before)

    def test_marker_selects_only_unified_for_reads_and_refresh(self):
        old = self.fx.write(host.TOKEN_NAME, legacy_doc("synthetic-legacy"))
        self.assertEqual(self.auth()[1], self.source.read_bytes())
        self.assertEqual(host.profile_token_name(self.fx.dir, self.fx.uid), self.source.name)
        self.assertEqual(account.profile_token_name(self.fx.dir), self.source.name)
        self.assertEqual(account.read_token(self.fx.dir, with_name=True)[1], self.source.name)
        original = old.read_bytes()
        self.assertTrue(account._write_token(self.fx.dir, legacy_doc("synthetic-rotation")))
        self.assertEqual(old.read_bytes(), original)
        old.write_bytes(b"{")
        for marked in (True, False):
            if not marked:
                self.marker.unlink()
            self.assertEqual(self.auth()[1], self.source.read_bytes())
            self.assertEqual(account.read_token(self.fx.dir, with_name=True)[1], self.source.name)

    def test_marker_forbids_legacy_fallback_and_unsafe_markers(self):
        self.fx.write(host.TOKEN_NAME, legacy_doc())
        for case in ("missing", "broken", "symlink", "oversized", "permissions", "hardlink"):
            with self.subTest(case=case):
                self.source.unlink(missing_ok=True)
                self.marker.unlink(missing_ok=True)
                self.marker.touch(mode=0o600)
                if case == "broken":
                    self.source.touch(mode=0o600)
                    self.source.write_bytes(b"{")
                elif case != "missing":
                    self.fx.write(self.source.name, unified_doc())
                    if case == "symlink":
                        self.marker.unlink()
                        self.marker.symlink_to(self.source)
                    elif case == "oversized":
                        self.marker.write_bytes(b"x" * 4097)
                    elif case == "permissions":
                        self.marker.chmod(0o644)
                    else:
                        os.link(self.marker, self.fx.token_dir / "alias")
                self.assertIsNone(host.profile_secrets(self.fx.dir, self.fx.uid))
                self.assertIsNone(account.read_token(self.fx.dir))
                self.assertFalse(account._write_token(self.fx.dir, legacy_doc()))

    def test_writeback_skips_unchanged_and_newer_concurrent_refresh(self):
        run = self.start()
        original = self.source.read_bytes()

        def sync():
            return self.h._sync_profile_token(self.env, run, initial_bytes=original)

        self.assertFalse(sync())
        child = run.directory / account.TOKEN_DIR / self.source.name
        rotated = legacy_doc("synthetic-child")
        rotated["token"]["expiry"] = "2100-01-01T00:00:00Z"
        child.write_text(json.dumps(rotated))
        self.assertTrue(sync())
        self.assertEqual(json.loads(self.source.read_bytes()), {**unified_doc(), **rotated})
        rotated["token"]["expiry"] = "2101-01-01T00:00:00Z"
        self.fx.write(self.source.name, rotated)
        self.assertFalse(sync())
        self.assertEqual(json.loads(self.source.read_bytes()), rotated)
        self.assertFalse((self.fx.token_dir / host.TOKEN_NAME).exists())

    def test_writeback_requires_same_name_marker_and_existing_destination(self):
        temp = ProfileFixture(self.h.directory / "child")
        run = SimpleNamespace(directory=temp.dir)
        original = self.source.read_bytes()
        child = temp.write(self.source.name, legacy_doc("synthetic-child"))
        self.assertFalse(self.h._sync_profile_token(self.env, run, initial_bytes=original))
        child.rename(temp.token_dir / host.TOKEN_NAME)
        self.assertFalse(self.h._sync_profile_token(self.env, run, initial_bytes=original))
        self.assertEqual(self.source.read_bytes(), original)
        self.source.unlink()
        self.marker.unlink()
        self.assertFalse(self.h._sync_profile_token(self.env, run, initial_bytes=original))
        self.assertFalse(any((self.fx.token_dir / n).exists() for n in host.TOKEN_NAMES))

    def test_writeback_merges_current_hints_with_millisecond_precision(self):
        for flat in (False, True):
            with self.subTest(flat=flat):
                original = unified_doc()
                if flat:
                    original.update(original.pop("token"))
                self.fx.write(self.source.name, original)
                auth = self.auth()
                run = self.start(auth=auth)
                current = dict(original, principal_email="synthetic@example.invalid",
                               oauth_client_key="consumer", oauth_client_id=CONSUMER_ID)
                current.get("token", current)["expiry"] = "2100-01-01T00:00:00.123Z"
                self.fx.write(self.source.name, current)
                rotated = legacy_doc("synthetic-rotated")["token"]
                rotated["expiry"] = "2100-01-01T00:00:00.124567890Z"
                child = run.directory / account.TOKEN_DIR / self.source.name
                child.write_text(json.dumps({"token": rotated} if flat else rotated))
                self.assertTrue(self.h._sync_profile_token(self.env, run, initial_bytes=auth[1]))
                saved = json.loads(self.source.read_bytes())
                for key in ("oauth_client_key", "oauth_client_id", "principal_email", "unified", "auth_method"):
                    self.assertEqual(saved[key], current[key])
                self.assertEqual(saved.get("token", saved)["access_token"], "synthetic-rotated")
                self.assertEqual(account._token_expiry_ms(saved), 4102444800124)
                self.assertEqual(self.h._profile_credential_health(self.env)["expires_at"], 4102444800124)

    def test_writeback_rejects_changed_identity_and_marker(self):
        auth = self.auth()
        run = self.start(auth=auth)
        child = run.directory / account.TOKEN_DIR / self.source.name
        rotated = legacy_doc("synthetic-rotated")
        rotated["token"]["expiry"] = "2100-01-01T00:00:00Z"
        child.write_text(json.dumps(dict(rotated, principal_email="other@example.invalid")))
        self.assertFalse(self.h._sync_profile_token(self.env, run, initial_bytes=auth[1]))
        child.write_text(json.dumps(rotated))
        self.marker.write_bytes(b"replaced")
        self.assertFalse(self.h._sync_profile_token(self.env, run, initial_bytes=auth[1]))
        self.assertEqual(self.source.read_bytes(), auth[1])

    def test_failed_models_run_preserves_valid_rotation_before_close(self):
        run = self.start()
        child = run.directory / account.TOKEN_DIR / self.source.name
        child.write_text(json.dumps(legacy_doc("synthetic-rotated")))
        with (
            patch.object(host, "Headless", return_value=run),
            patch.object(host, "invocation_module", return_value=SimpleNamespace(MODEL_ARGS=["models"])),
            patch.object(run, "poll", return_value={"state": "failed"}),
            patch.object(run, "close") as close,
            self.assertRaises(host.Failure),
        ):
            self.h.pull_models(self.env, "http://proxy.invalid:8080")
        close.assert_called_once()
        self.assertEqual(json.loads(self.source.read_bytes())["token"], json.loads(child.read_bytes())["token"])
        self.assertEqual(json.loads(self.h.state_file.read_bytes())["slot"]["account"]["expires_at"],
                         "2099-01-01T00:00:00.000Z")

    def test_models_and_usage_persist_expiry_for_the_live_profile_only(self):
        for usage in (False, True):
            for replaced in (False, True):
                with self.subTest(usage=usage, replaced=replaced):
                    self.env.update(profile="profile", account={"expires_at": 1})
                    self.fx.write(self.source.name, unified_doc())
                    run = self.start()
                    rotated = legacy_doc("synthetic-rotated")
                    rotated["token"]["expiry"] = "2100-01-01T00:00:00.456Z"
                    (run.directory / account.TOKEN_DIR / self.source.name).write_text(json.dumps(rotated))

                    def poll():
                        if replaced:
                            self.env["profile"] = "replacement"
                        return {"state": "completed", "models": ["gemini-3-flash"], "parsed": {"groups": []}}

                    with (
                        patch.object(host, "Headless", return_value=run),
                        patch.object(host, "invocation_module"),
                        patch.object(self.h, "_remember_runtime_proxy"),
                        patch.object(self.h, "_start_usage_probe_run", return_value=run),
                        patch.object(run, "poll", side_effect=poll),
                        patch.object(run, "close"),
                    ):
                        def probe():
                            proxy = "http://proxy.invalid:8080"
                            if usage:
                                return self.h.usage_probe_request({"id": "slot", "proxy_url": proxy})
                            return self.h.pull_models(self.env, proxy)

                        if replaced:
                            with self.assertRaises(host.Failure) as err:
                                probe()
                            self.assertEqual(err.exception.status, 409)
                            self.assertEqual(self.env["account"]["expires_at"], 1)
                        else:
                            probe()
                            saved = json.loads(self.h.state_file.read_bytes())["slot"]
                            self.assertEqual(saved["account"]["expires_at"], "2100-01-01T00:00:00.456Z")

    def test_shard_and_live_layout_switch_and_direct_mount(self):
        shard = host.CragDaemonShard.__new__(host.CragDaemonShard)
        shard.host, shard.uid = self.h, self.fx.uid
        shard.accounts_root = self.h.directory / "accounts"
        shard.members, shard._lock = {"slot": {}}, threading.RLock()
        shard._stage_account_files(self.env, self.auth())
        staged = shard.accounts_root / "slot"
        self.assert_layout(staged, self.source.name, b"")
        self.h.daemon_shards, self.h._account_shard_map = {"s": shard}, {"slot": "s"}
        session = SimpleNamespace(directory=self.h.directory / "session", uid=self.fx.uid)
        session.directory.mkdir()
        self.h.native_sessions = {"slot": session}
        self.marker.write_bytes(b"synthetic-marker")
        self.fx.write(self.source.name, legacy_doc("synthetic-live"))
        self.assertTrue(self.h._sync_live_runtime_token(self.env))
        for directory in (staged, session.directory):
            self.assert_layout(directory, self.source.name, b"")
        self.marker.unlink()
        self.assertTrue(self.h._sync_live_runtime_token(self.env))
        for directory in (staged, session.directory):
            self.assert_layout(directory, host.TOKEN_NAME, None, source=self.source)
        shard._stage_account_files(self.env, self.auth())
        self.assert_layout(staged, host.TOKEN_NAME, None, source=self.source)
        self.fx.write(host.TOKEN_NAME, legacy_doc("synthetic-legacy"))
        self.assertTrue(self.h._sync_live_runtime_token(self.env))
        for directory in (staged, session.directory):
            self.assert_layout(directory, host.TOKEN_NAME, None)
        session.profile = self.fx.dir
        session.directory = self.h.directory / "direct"
        session.directory.mkdir()
        self.h._sync_live_runtime_token(self.env)
        self.assertFalse((session.directory / "home").exists())


class ProbeRegressionTests(unittest.TestCase):
    def test_project_candidates_are_filtered_before_fallback(self):
        placeholder = " DEFAULT-CLI-PROJECT "
        for fn in (account.fetch_oauth_models, account.probe_oauth_validation_url):
            fallback = None if fn is account.fetch_oauth_models else "aicode-consumers"
            for doc, cache, expected in (("synthetic-doc", "synthetic-cache", "synthetic-doc"),
                                         (placeholder, "synthetic-cache", "synthetic-cache"),
                                         (placeholder, placeholder, fallback)):
                with (
                    self.subTest(probe=fn.__name__, expected=expected),
                    patch.object(account, "read_token", return_value=dict(unified_doc(), project_id=doc)),
                    patch.object(account, "_read_cached_project_id", return_value=cache),
                    patch.object(account, "_fetch_available_models_request", return_value=(403, {})) as fetch,
                    patch.object(account, "_url_probe_outcome_from_http", return_value={"ok": False}),
                ):
                    fn(None, "fixture", project_id=placeholder)
                    self.assertEqual(fetch.call_args.kwargs["project_id"], expected)

    def fallback_init(self, reason, prod_status=None):
        calls = []
        token = dict(unified_doc(), project_id="synthetic-stale")

        def google(proxy, url, *args, **kwargs):
            if url == account.GOOGLE_USERINFO:
                return 200, {"email": "synthetic@example.invalid"}
            if url.endswith(":fetchAvailableModels"):
                return 200, {"models": {"gemini-3-pro": {}}}
            if url.endswith(":retrieveUserQuotaSummary"):
                return 200, {"groups": []}
            self.assertTrue(url.endswith(":loadCodeAssist"), url)
            calls.append(url)
            if url == account.CODE_ASSIST_DAILY + "loadCodeAssist":
                return 503, {}
            if url == account.CODE_ASSIST_SANDBOX + "loadCodeAssist":
                return 400, {"error": {"details": [{"reason": reason}]}}
            self.assertIsNotNone(prod_status, "unexpected third endpoint after refusal")
            if prod_status == 200:
                return 200, {
                    "currentTier": {"id": "free-tier"},
                    "cloudaicompanionProject": "synthetic-confirmed",
                }
            return prod_status, {}

        with patch.object(account, "get_json", side_effect=google):
            result = account.probe_oauth_token(None, token, stage="init")
        endpoints = [account.CODE_ASSIST_DAILY, account.CODE_ASSIST_SANDBOX]
        if prod_status is not None:
            endpoints.append(account.CODE_ASSIST)
        self.assertEqual(calls, [base + "loadCodeAssist" for base in endpoints])
        h = host.Host.__new__(host.Host)
        h.directory, h.uid_base = Path("fixture"), 0
        env = {"id": "slot", "profile": "profile", "slot": 0}
        with (
            patch.object(host, "read_account", return_value=result),
            patch.object(h, "_write_onboarding_caches") as cache,
        ):
            init = h._onboarding_init(env, None, None)
        if prod_status == 200:
            self.assertTrue(init["ok"])
            cache.assert_called_once_with(env, h.directory / "slot/profile", "synthetic-confirmed")
        else:
            self.assertFalse(init["ok"])
            cache.assert_not_called()
            self.assertEqual(result["state"], "error")
            self.assertNotIn("project_id", result)
        return result

    def test_fallback_400_stops_before_another_endpoint_or_onboarding(self):
        for reason, code in (
            ("GOOGLE_TOS_NOT_SUPPORTED_BY_CLIENT", "gemini_client_unsupported"),
            ("ACCOUNT_SUSPENDED", "gemini_account_suspended"),
            ("TOS_VIOLATION", "gemini_account_ineligible"),
            ("VALIDATION_REQUIRED", "gemini_account_verification_required"),
            ("UNSUPPORTED_REGION", "gemini_location_unsupported"),
            ("UNSUPPORTED_CLIENT", "gemini_client_unsupported"),
        ):
            with self.subTest(reason=reason):
                result = self.fallback_init(reason)
                self.assertEqual(result["upstream_reason"], reason)
                self.assertEqual(result["error_code"], code)
                self.assertEqual(result["http_status"], 400)

    def test_generic_400_continues_and_init_requires_confirmed_project(self):
        for status in (200, 503):
            with self.subTest(prod=status):
                self.fallback_init("INVALID_ARGUMENT", status)

    def test_cloud_refresh_keeps_untyped_unified_consumer_track(self):
        original = unified_doc()
        del original["auth_method"]
        refreshed = dict(legacy_doc("synthetic-refreshed"), auth_method="gcp", oauth_client_key="cloud")
        refreshed["token"]["expiry"] = "2100-01-01T00:00:00Z"
        calls = []

        def google(proxy, url, headers, *args, **kwargs):
            if url == account.GOOGLE_USERINFO:
                return 200, {}
            self.assertIn("X-Aicode-Account-Track: consumer", headers)
            calls.append(url.rsplit(":", 1)[1])
            if len(calls) == 1:
                return 401, {}
            return 200, {"currentTier": {"id": "free-tier"}, "cloudaicompanionProject": "synthetic-project",
                         "models": {"gemini-3-pro": {}}}

        with (
            tempfile.TemporaryDirectory() as tmp,
            patch.object(account, "get_json", side_effect=google),
            patch.object(account, "refresh_oauth_token", return_value={"state": "ok", "token_doc": refreshed}),
        ):
            fx = AccountProfileFixture(tmp)
            fx.write(host.TOKEN_NAME_UNIFIED, original)
            (fx.token_dir / MARKER).touch(mode=0o600)
            result = account.probe_oauth(None, fx.dir, oauth_clients={"KIN_GEMINI_OAUTH_CLOUD_CLIENT_ID": CLOUD_ID})
            self.assertTrue(result["token_refreshed"])
            merged = fx.read(host.TOKEN_NAME_UNIFIED)
            self.assertEqual(merged["auth_method"], "consumer")
            self.assertEqual(merged["oauth_client_key"], "cloud")
        self.assertCountEqual(calls, ["loadCodeAssist", "loadCodeAssist", "fetchAvailableModels", "retrieveUserQuotaSummary"])
        for hint in (
            {"auth_method": "gcp"}, {"auth_method": "enterprise"}, {"is_gcp_tos": True},
            {"wif_provider": "synthetic-provider"}, {"saved_wif_provider": "synthetic-provider"},
            {"oauth_client_key": "enterprise"}, {"oauth_client_key": "wif"},
        ):
            doc = account._merge_refreshed_token_doc({**original, **hint}, refreshed)
            self.assertEqual(doc["auth_method"], hint.get("auth_method", "gcp"))


if __name__ == "__main__":
    unittest.main()
