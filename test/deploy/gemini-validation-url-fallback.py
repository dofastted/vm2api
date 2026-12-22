#!/usr/bin/env python3
import importlib.util
import json
import pathlib
import tempfile
import time
import unittest
from unittest.mock import patch

ROOT = pathlib.Path(__file__).resolve().parents[2]
SPEC = importlib.util.spec_from_file_location("gemini_host", ROOT / "scripts" / "gemini-host.py")
MOD = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(MOD)
ACC_SPEC = importlib.util.spec_from_file_location(
    "gemini_host_account", ROOT / "scripts" / "gemini_host_account.py"
)
ACC_MOD = importlib.util.module_from_spec(ACC_SPEC)
ACC_SPEC.loader.exec_module(ACC_MOD)

REAL_GOOGLE_URL = (
    "https://accounts.google.com/v3/signin/continue"
    "?plt=AKgnsbu3ZuQGx6YibEZ3zYFjEngOfM44SB8vij7FqN8Ha7knZFqkcvmyv"
    "&continue=https://developers.google.com/gemini-code-assist/auth/auth_success_gemini"
    "&sarp=1&scc=1&flowName=GlifWebSignIn&authuser"
)


class GeminiValidationUrlFallbackTest(unittest.TestCase):
    def test_safe_error_action_url_accepts_real_google_validation_url(self):
        self.assertEqual(MOD._safe_error_action_url(REAL_GOOGLE_URL), REAL_GOOGLE_URL)

    def test_safe_error_action_url_rejects_untrusted_continue_redirect(self):
        bad = (
            "https://accounts.google.com/v3/signin/continue"
            "?plt=AKgnsbu3&continue=https://evil.example/phish&sarp=1&scc=1&authuser"
        )
        self.assertIsNone(MOD._safe_error_action_url(bad))

    def test_eligibility_diagnostic_fifo_captures_camel_case_and_ignores_oauth_login(self):
        with patch.object(MOD, "check_root_owned"):
            native_mod = MOD.native_module()
        diag = native_mod.EligibilityDiagnostic.__new__(native_mod.EligibilityDiagnostic)
        diag.pending = bytearray()
        diag._url_window = bytearray()
        diag.discard_line = False
        diag.code = None
        diag.validation_url = None
        diag.descriptor = None
        diag._lock = __import__("threading").Lock()
        oauth_login = "https://accounts.google.com/o/oauth2/auth?client_id=c1&redirect_uri=https%3A%2F%2Fantigravity.google%2Foauth-callback"
        escaped_url = REAL_GOOGLE_URL.replace("&", r"\u0026")
        diag._consume(
            (
                "W1218 12:00:00.000000 101 server_oauth.go:99] Account ineligible: "
                "Your current account is not eligible for Antigravity. Verify your account to continue.\n"
                f'{{"loginUrl":"{oauth_login}","validationUrl":"{escaped_url}"}}\n'
            ).encode("utf-8")
        )
        self.assertEqual(diag.poll(final=False), "gemini_account_verification_required")
        self.assertEqual(diag.poll_url(final=False), REAL_GOOGLE_URL)
        self.assertIsNone(native_mod._safe_google_action_url(oauth_login))

    def test_parse_non200_error_payload_and_classify_403_formats(self):
        escaped = REAL_GOOGLE_URL.replace("&", r"\u0026")
        formats = [
            json.dumps(
                {
                    "error": {
                        "code": 403,
                        "details": [
                            {
                                "reason": "VALIDATION_REQUIRED",
                                "metadata": {"validation_url": REAL_GOOGLE_URL},
                            }
                        ],
                    }
                }
            ).encode("utf-8"),
            json.dumps(
                [
                    {
                        "error": {
                            "code": 403,
                            "details": [
                                {
                                    "reason": "VALIDATION_REQUIRED",
                                    "metadata": {"validation_url": REAL_GOOGLE_URL},
                                }
                            ],
                        }
                    }
                ]
            ).encode("utf-8"),
            (
                'data: {"error":{"code":403,"details":[{"reason":"VALIDATION_REQUIRED",'
                f'"metadata":{{"validation_url":"{REAL_GOOGLE_URL}"}}}}]}}\n\n'
            ).encode("utf-8"),
            f'403 error: Verify your account at "{escaped}"'.encode("utf-8"),
        ]
        for raw in formats:
            payload = ACC_MOD._parse_non200_error_payload(raw)
            err = ACC_MOD.classify_http_error(403, payload)
            self.assertEqual(err.get("validation_url"), REAL_GOOGLE_URL, raw)

        oauth_raw = (
            b'{"error":{"details":[{"reason":"VALIDATION_REQUIRED",'
            b'"metadata":{"validation_url":"https://accounts.google.com/o/oauth2/auth?client_id=c1"}}]}}'
        )
        oauth_err = ACC_MOD.classify_http_error(403, ACC_MOD._parse_non200_error_payload(oauth_raw))
        self.assertIsNone(oauth_err.get("validation_url"))

if __name__ == "__main__":
    unittest.main()
