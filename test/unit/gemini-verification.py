"""Synthetic OAuth observations; no credentials, providers or host services."""
import importlib.util
from pathlib import Path
import unittest
from unittest.mock import patch

ROOT = Path(__file__).resolve().parents[2]
spec = importlib.util.spec_from_file_location("verification_account", ROOT / "scripts/gemini_host_account.py")
account = importlib.util.module_from_spec(spec)
spec.loader.exec_module(account)
URL = "https://accounts.google.com/example-verification?fixture=synthetic"


class VerificationLinkTests(unittest.TestCase):
    def probe(self, tiers, entries):
        calls = []

        def response(proxy, url, header=None, body=None, **kwargs):
            calls.append(url)
            if url.endswith("/userinfo"):
                return 200, {"email": "synthetic@example.test"}
            if url.endswith("loadCodeAssist"):
                return 200, {**tiers, "ineligibleTiers": entries}
            if url.endswith("fetchAvailableModels"):
                return 200, {"models": {"gemini-fixture": {}}}
            raise AssertionError(f"Unexpected transport: {url}")

        with patch.object(account, "get_json", side_effect=response):
            result = account.probe_oauth_token("socks5h://192.0.2.1:1080", {
                "token": {"access_token": "synthetic-not-a-secret", "expiry": "2099-01-01T00:00:00Z"}
            })
        self.assertFalse(any(url.endswith("onboardUser") for url in calls))
        self.assertEqual(result["state"], "ok")
        return result

    def test_paid_and_current_tiers_keep_link_without_blocking_eligibility(self):
        for tiers in ({"paidTier": {"id": "paid"}}, {"currentTier": {"id": "current"}},
                      {"paidTier": {"id": "paid"}, "currentTier": {"id": "current"}}):
            with self.subTest(tiers=tiers):
                entries = [{"reasonCode": "VALIDATION_REQUIRED", "tierId": "alternative", "validationUrl": URL}]
                result = self.probe(tiers, entries)
                self.assertEqual(result.get("validation_url"), URL)
                self.assertNotIn("eligibility", result)
                self.assertEqual(account.parse_ineligibility({**tiers, "ineligibleTiers": entries}), (None, None))

    def test_no_tier_keeps_existing_blocking_semantics(self):
        result = self.probe({}, [{"reasonCode": "VALIDATION_REQUIRED", "validationUrl": URL}])
        self.assertEqual(result["eligibility"], "verification_required")
        self.assertEqual(result["validation_url"], URL)

    def test_rejects_untrusted_or_unrelated_links(self):
        invalid = [None, "", "http://accounts.google.com/check", "https://accounts.google.com.evil.test/check",
                   "https://evil.test/check", "https://user@accounts.google.com/check", "javascript:alert(1)"]
        for url in invalid:
            with self.subTest(url=url):
                result = self.probe({"paidTier": {"id": "paid"}}, [
                    {"reasonCode": "VALIDATION_REQUIRED", "validationUrl": url}])
                self.assertNotIn("validation_url", result)
                self.assertNotIn("eligibility", result)
        result = self.probe({"currentTier": {"id": "current"}}, [
            {"reasonCode": "UNSUPPORTED_REGION", "validationUrl": URL}])
        self.assertNotIn("validation_url", result)
        self.assertNotIn("eligibility", result)

    def test_skips_bad_entry_to_keep_later_safe_verification_link(self):
        result = self.probe({"paidTier": {"id": "paid"}}, [None,
            {"reasonCode": "VALIDATION_REQUIRED", "validationUrl": "https://evil.test"},
            {"reasonCode": "VALIDATION_REQUIRED", "validationUrl": URL}])
        self.assertEqual(result.get("validation_url"), URL)
        self.assertNotIn("eligibility", result)

    def test_quota_summary_403_validation_required_does_not_block_active_models(self):
        def response(proxy, url, header=None, body=None, **kwargs):
            if url.endswith("/userinfo"):
                return 200, {"email": "synthetic@example.test"}
            if url.endswith("loadCodeAssist"):
                return 200, {
                    "paidTier": {"id": "g1-pro-tier"},
                    "cloudaicompanionProject": "proj-fixture",
                }
            if url.endswith("fetchAvailableModels"):
                return 200, {"models": {"gemini-4-neon": {}}}
            if url.endswith("retrieveUserQuotaSummary"):
                return 403, {
                    "error": {
                        "code": 403,
                        "message": "Verify your account to continue.",
                        "details": [
                            {
                                "reason": "VALIDATION_REQUIRED",
                                "metadata": {"validation_url": URL},
                            }
                        ],
                    }
                }
            raise AssertionError(f"Unexpected transport: {url}")

        with patch.object(account, "get_json", side_effect=response):
            result = account.probe_oauth_token("socks5h://192.0.2.1:1080", {
                "token": {"access_token": "synthetic-not-a-secret", "expiry": "2099-01-01T00:00:00Z"}
            })
        self.assertEqual(result["state"], "ok")
        self.assertNotIn("eligibility", result)
        self.assertNotIn("error_code", result)
        self.assertNotIn("http_status", result)
        self.assertEqual(result.get("validation_url"), URL)

    def test_quota_summary_403_tos_violation_still_blocks(self):
        def response(proxy, url, header=None, body=None, **kwargs):
            if url.endswith("/userinfo"):
                return 200, {"email": "synthetic@example.test"}
            if url.endswith("loadCodeAssist"):
                return 200, {
                    "paidTier": {"id": "g1-pro-tier"},
                    "cloudaicompanionProject": "proj-fixture",
                }
            if url.endswith("fetchAvailableModels"):
                return 200, {"models": {"gemini-4-neon": {}}}
            if url.endswith("retrieveUserQuotaSummary"):
                return 403, {
                    "error": {
                        "code": 403,
                        "message": "This service has been disabled in this account for violation of Terms of Service.",
                        "details": [{"reason": "TOS_VIOLATION"}],
                    }
                }
            raise AssertionError(f"Unexpected transport: {url}")

        with patch.object(account, "get_json", side_effect=response):
            result = account.probe_oauth_token("socks5h://192.0.2.1:1080", {
                "token": {"access_token": "synthetic-not-a-secret", "expiry": "2099-01-01T00:00:00Z"}
            })
        self.assertEqual(result.get("eligibility"), "ineligible")
        self.assertEqual(result.get("upstream_reason"), "TOS_VIOLATION")
        self.assertEqual(result.get("http_status"), 403)


UBERPROXY_403 = {"_raw_error": "<!DOCTYPE html> <html lang=en> <title>&Uuml;berProxy: Error 403</title>"}


class ProxyEdgeFallbackTests(unittest.TestCase):
    def probe_with_daily_429(self, failing_endpoint):
        calls = []

        def response(proxy, url, header=None, body=None, **kwargs):
            calls.append(url)
            if url.endswith("/userinfo"):
                return 200, {"email": "synthetic@example.test"}
            if url.endswith("loadCodeAssist"):
                return 200, {"paidTier": {"id": "g1-ultra-tier"}, "cloudaicompanionProject": "proj-fixture"}
            if url.endswith(failing_endpoint):
                if ".sandbox." in url:
                    return 403, dict(UBERPROXY_403)
                return 429, {"error": {"code": 429, "message": "Resource has been exhausted"}}
            if url.endswith("fetchAvailableModels"):
                return 200, {"models": {"gemini-4-neon": {}}}
            if url.endswith("retrieveUserQuotaSummary"):
                return 200, {}
            raise AssertionError(f"Unexpected transport: {url}")

        with patch.object(account, "get_json", side_effect=response), \
                patch.object(account, "LOAD_ASSIST_429_BACKOFF_SECS", 0):
            result = account.probe_oauth_token("socks5h://192.0.2.1:1080", {
                "token": {"access_token": "synthetic-not-a-secret", "expiry": "2099-01-01T00:00:00Z"}
            })
        self.assertTrue(any(".sandbox." in url for url in calls), "fixture must exercise the sandbox fallback")
        return result

    def assert_transient_not_ineligible(self, result):
        self.assertNotIn("eligibility", result)
        self.assertNotEqual(result.get("error_code"), "gemini_account_ineligible")
        self.assertEqual(result.get("error_kind"), "rate_limited")
        self.assertEqual(result.get("http_status"), 429)

    def test_quota_summary_sandbox_uberproxy_403_keeps_daily_429(self):
        self.assert_transient_not_ineligible(self.probe_with_daily_429("retrieveUserQuotaSummary"))

    def test_fetch_models_sandbox_uberproxy_403_keeps_daily_429(self):
        self.assert_transient_not_ineligible(self.probe_with_daily_429("fetchAvailableModels"))

    def test_classify_http_error_maps_html_proxy_page_to_proxy_error(self):
        for status in (401, 403):
            with self.subTest(status=status):
                err = account.classify_http_error(status, dict(UBERPROXY_403))
                self.assertEqual(err["error_code"], "gemini_proxy_error")
                self.assertEqual(err["http_status"], 502)
                self.assertNotIn("eligibility", err)

    def test_structured_403_is_not_treated_as_proxy_edge(self):
        err = account.classify_http_error(403, {"error": {"code": 403, "message": "proxy <html> denied"}})
        self.assertEqual(err["error_code"], "gemini_account_ineligible")
        self.assertEqual(err["eligibility"], "ineligible")


if __name__ == "__main__":
    unittest.main()
