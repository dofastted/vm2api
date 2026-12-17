"""#4392: unified consumer OAuth discovery and auth_method preservation on the Gemini host.

Synthetic data only: every token value here is fabricated and matches no real account.
No network, no real profile, no credentials.
"""

import importlib.util
import json
import os
from pathlib import Path
import tempfile
import unittest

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


if __name__ == "__main__":
    unittest.main()
