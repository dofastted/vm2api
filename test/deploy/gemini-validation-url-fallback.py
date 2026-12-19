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

    def test_extract_validation_url_from_cli_logs(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = pathlib.Path(tmp)
            env_id = "gemini-testenv"
            profile = "prof123"
            log_dir = root / env_id / profile / "home" / ".gemini" / "antigravity-cli" / "log"
            log_dir.mkdir(parents=True)
            log_file = log_dir / "cli-20261217_091326.log"
            log_file.write_text(
                '{\n  "reason": "VALIDATION_REQUIRED",\n'
                f'  "validation_url": "{REAL_GOOGLE_URL}"\n}}\n',
                encoding="utf-8",
            )
            host = MOD.Host.__new__(MOD.Host)
            host.directory = root
            found = host._extract_validation_url_from_cli_logs({"id": env_id, "profile": profile})
            self.assertEqual(found, REAL_GOOGLE_URL)

    def test_extract_validation_url_ignores_unsafe_urls_and_symlinks(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = pathlib.Path(tmp)
            env_id = "gemini-testenv"
            profile = "prof123"
            log_dir = root / env_id / profile / "home" / ".gemini" / "antigravity-cli" / "log"
            log_dir.mkdir(parents=True)
            target = root / "outside.log"
            target.write_text(f'{{"validation_url": "{REAL_GOOGLE_URL}"}}', encoding="utf-8")
            (log_dir / "cli-20261217_091327.log").symlink_to(target)
            (log_dir / "cli-20261217_091326.log").write_text(
                '{"validation_url": "https://evil.example/phish"}\n',
                encoding="utf-8",
            )
            host = MOD.Host.__new__(MOD.Host)
            host.directory = root
            self.assertIsNone(host._extract_validation_url_from_cli_logs({"id": env_id, "profile": profile}))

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

    def test_extract_validation_url_scans_shard_logs_and_smoke_turn_falls_back_to_proxy_probe(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = pathlib.Path(tmp)
            env_id = "gemini-shard"
            profile = "prof123"
            shard_log_dir = (
                root / "_shards" / "shard0-abc" / "accounts" / env_id / "home" / ".gemini" / "antigravity-cli" / "log"
            )
            shard_log_dir.mkdir(parents=True)
            (shard_log_dir / "cli-latest.log").write_text(
                f'{{"validationUrl": "{REAL_GOOGLE_URL}"}}\n',
                encoding="utf-8",
            )
            host = MOD.Host.__new__(MOD.Host)
            host.directory = root
            self.assertEqual(
                host._extract_validation_url_from_cli_logs({"id": env_id, "profile": profile}),
                REAL_GOOGLE_URL,
            )

            # When logs/FIFO have nothing, _smoke_turn falls back to read_account(..., "oauth-validation-url")
            (root / env_id / profile / "home" / ".gemini" / "antigravity-cli").mkdir(parents=True)
            env_obj = {
                "id": env_id,
                "slot": 0,
                "proxy_id": "px-1",
                "profile": profile,
                "auth_method": "oauth",
                "auth_state": "authorized",
                "call_models": ["gemini-4-neon"],
            }
            host.environments = {env_id: env_obj}
            host.lock = __import__("threading").RLock()
            host.uid_base = 10000
            host._validation_url_probe_at = {}
            host._runtime_proxies = {}
            host.env_uid = lambda e: 10000
            host._agy_path = lambda: None
            host.finish_inference = lambda *a, **k: None
            host.operation_account = lambda e, **k: (10000, "k", ((), {}))

            class FailSession:
                native_diagnostic = None
                directory = None
                native_dir = None

                def open_stream(self, *a, **k):
                    raise MOD.native_module().NativeFailure(
                        "gemini_account_verification_required",
                        403,
                        "Verify your account to continue.",
                        upstream_reason="VALIDATION_REQUIRED",
                        validation_url=None,
                    )

                def cancel_turn(self, *a, **k):
                    pass

            with (
                patch.object(MOD, "check_root_owned"),
                patch.object(host, "_acquire_native_session", return_value=FailSession()),
                patch.object(host, "_extract_validation_url_from_cli_logs", return_value=None),
                patch.object(
                    MOD,
                    "read_account",
                    return_value={"ok": True, "validation_url": REAL_GOOGLE_URL},
                ) as mock_probe,
            ):
                outcome = host._smoke_turn(
                    env_obj,
                    "socks5h://127.0.0.1:1080",
                    {},
                    None,
                    __import__("time").monotonic() + 30.0,
                    {"lock": __import__("threading").Lock(), "cancel_event": __import__("threading").Event()},
                )
            self.assertEqual(outcome["error_code"], "gemini_account_verification_required")
            self.assertEqual(outcome["validation_url"], REAL_GOOGLE_URL)
            mock_probe.assert_called_once()

    def test_resolve_validation_url_request_splits_appeal_url_into_appeal_url_field(self):
        appeal_url = "https://support.google.com/accounts/contact/disabled2"
        with tempfile.TemporaryDirectory() as tmp:
            root = pathlib.Path(tmp)
            env_id = "gemini-appeal"
            profile = "prof123"
            (root / env_id / profile / "home" / ".gemini" / "antigravity-cli").mkdir(parents=True)
            host = MOD.Host.__new__(MOD.Host)
            host.directory = root
            host.state_file = root / "environments.json"
            host.environments = {
                env_id: {
                    "id": env_id,
                    "slot": 0,
                    "proxy_id": "px-1",
                    "profile": profile,
                    "auth_method": "oauth",
                    "auth_state": "authorized",
                    "account": {"appeal_url": appeal_url},
                    "onboarding": {
                        "status": "failed",
                        "steps": {
                            "smoke_chat": {
                                "status": "failed",
                                "error_code": "gemini_account_suspended",
                            }
                        },
                    },
                }
            }
            host.lock = __import__("threading").RLock()
            host.last_inference = {}
            host._validation_url_probe_at = {}
            host._runtime_proxies = {}
            host.save = lambda: None
            host.touch_environment = lambda *_a, **_k: None
            host.onboarding_view = lambda env: env.get("onboarding")
            host.view = lambda env: env

            with patch.object(host, "_extract_validation_url_from_cli_logs", return_value=None):
                reply = host.resolve_validation_url_request({"id": env_id})

            self.assertIsNone(reply["validation_url"])
            self.assertEqual(reply["appeal_url"], appeal_url)
            self.assertEqual(
                host.environments[env_id]["onboarding"]["steps"]["smoke_chat"].get("appeal_url"),
                appeal_url,
            )

    def test_resolve_validation_url_request_preserves_both_validation_and_appeal_urls(self):
        appeal_url = "https://support.google.com/accounts/contact/disabled2"
        with tempfile.TemporaryDirectory() as tmp:
            root = pathlib.Path(tmp)
            env_id = "gemini-both"
            profile = "prof123"
            (root / env_id / profile / "home" / ".gemini" / "antigravity-cli").mkdir(parents=True)
            host = MOD.Host.__new__(MOD.Host)
            host.directory = root
            host.state_file = root / "environments.json"
            host.environments = {
                env_id: {
                    "id": env_id,
                    "slot": 0,
                    "proxy_id": "px-1",
                    "profile": profile,
                    "auth_method": "oauth",
                    "auth_state": "authorized",
                    "account": {},
                    "onboarding": {
                        "status": "failed",
                        "steps": {
                            "smoke_chat": {
                                "status": "failed",
                                "error_code": "gemini_account_ineligible",
                            }
                        },
                    },
                }
            }
            host.lock = __import__("threading").RLock()
            host.last_inference = {}
            host._validation_url_probe_at = {}
            host._runtime_proxies = {"gemini-both": ("px-1", "socks5h://127.0.0.1:1080", {})}
            host.env_uid = lambda e: 10000
            host._agy_path = lambda: None
            host.save = lambda: None
            host.touch_environment = lambda *_a, **_k: None
            host.onboarding_view = lambda env: env.get("onboarding")
            host.view = lambda env: env

            with (
                patch.object(host, "_extract_validation_url_from_cli_logs", return_value=None),
                patch.object(
                    MOD,
                    "read_account",
                    return_value={
                        "ok": True,
                        "validation_url": REAL_GOOGLE_URL,
                        "appeal_url": appeal_url,
                    },
                ),
            ):
                reply = host.resolve_validation_url_request({"id": env_id})

            self.assertEqual(reply["validation_url"], REAL_GOOGLE_URL)
            self.assertEqual(reply["appeal_url"], appeal_url)
            step = host.environments[env_id]["onboarding"]["steps"]["smoke_chat"]
            self.assertEqual(step.get("validation_url"), REAL_GOOGLE_URL)
            self.assertEqual(step.get("appeal_url"), appeal_url)

    def test_suspended_env_with_cached_validation_url_still_probes_missing_appeal_url(self):
        appeal_url = "https://support.google.com/accounts/contact/disabled2"
        with tempfile.TemporaryDirectory() as tmp:
            root = pathlib.Path(tmp)
            env_id = "gemini-susp-appeal"
            profile = "prof123"
            (root / env_id / profile / "home" / ".gemini" / "antigravity-cli").mkdir(parents=True)
            host = MOD.Host.__new__(MOD.Host)
            host.directory = root
            host.state_file = root / "environments.json"
            host.environments = {
                env_id: {
                    "id": env_id,
                    "slot": 0,
                    "proxy_id": "px-1",
                    "profile": profile,
                    "auth_method": "oauth",
                    "auth_state": "authorized",
                    "account": {"validation_url": REAL_GOOGLE_URL},
                    "onboarding": {
                        "status": "failed",
                        "current_step": "smoke_chat",
                        "steps": {
                            "smoke_chat": {
                                "status": "failed",
                                "error_code": "gemini_account_suspended",
                            }
                        },
                    },
                }
            }
            host.lock = __import__("threading").RLock()
            host.last_inference = {}
            host._validation_url_probe_at = {
                (env_id, "gemini_account_verification_required"): __import__("time").monotonic()
            }
            host._runtime_proxies = {env_id: ("px-1", "socks5h://127.0.0.1:1080", {})}
            host.env_uid = lambda e: 10000
            host._agy_path = lambda: None
            host.save = lambda: None
            host.touch_environment = lambda *_a, **_k: None
            host.onboarding_view = lambda env: env.get("onboarding")
            host.view = lambda env: env

            with (
                patch.object(host, "_extract_validation_url_from_cli_logs", return_value=None),
                patch.object(
                    MOD,
                    "read_account",
                    return_value={"ok": True, "appeal_url": appeal_url},
                ) as mock_probe,
            ):
                reply = host.resolve_validation_url_request({"id": env_id})

            mock_probe.assert_called_once()
            self.assertEqual(reply["validation_url"], REAL_GOOGLE_URL)
            self.assertEqual(reply["appeal_url"], appeal_url)
            self.assertEqual(
                host.environments[env_id]["onboarding"]["steps"]["smoke_chat"].get("appeal_url"),
                appeal_url,
            )

    def test_probe_oauth_validation_url_uses_fetch_available_models_and_v1internal_sse_envelope(
        self,
    ):
        captured_calls = []

        def fake_get_json(proxy_url, url, header=None, body=None, *, timeout=10, stream_probe=False):
            captured_calls.append((proxy_url, url, body, stream_probe))
            if url.endswith(":fetchAvailableModels"):
                return (
                    200,
                    {
                        "models": {
                            "gemini-4-hydrogen": {
                                "model": "MODEL_PLACEHOLDER_M4_HYDROGEN",
                                "modelProvider": "MODEL_PROVIDER_GOOGLE",
                                "recommended": False,
                            },
                            "gemini-3.8-flash-low": {
                                "model": "MODEL_PLACEHOLDER_M320",
                                "modelProvider": "MODEL_PROVIDER_GOOGLE",
                                "recommended": True,
                            },
                            "gemini-4-hydrogen-low": {
                                "model": "MODEL_PLACEHOLDER_M527",
                                "modelProvider": "MODEL_PROVIDER_GOOGLE",
                                "recommended": True,
                            },
                        }
                    },
                )
            if url.endswith(":streamGenerateContent?alt=sse"):
                if (
                    not isinstance(body, dict)
                    or body.get("model") == "gemini-4-hydrogen"
                    or not str(body.get("requestId", "")).startswith("agent/")
                    or body.get("userAgent") != "antigravity"
                    or not isinstance(body.get("request"), dict)
                    or not isinstance(body["request"].get("systemInstruction"), dict)
                ):
                    return 400, {"error": {"message": "invalid model or envelope"}}
                return (
                    403,
                    {
                        "error": {
                            "code": 403,
                            "message": "Verify your account to continue.",
                            "details": [
                                {
                                    "reason": "VALIDATION_REQUIRED",
                                    "metadata": {"validation_url": REAL_GOOGLE_URL},
                                }
                            ],
                        }
                    },
                )
            return 200, {}

        with (
            patch.object(
                ACC_MOD,
                "read_token",
                return_value={
                    "token": {
                        "access_token": "ya29.test_access_token_value",
                        "refresh_token": "1//test_refresh_token_value",
                        "expiry": "2099-01-01T00:00:00Z",
                    },
                    "principal_email": "user@gmail.com",
                },
            ),
            patch.object(ACC_MOD, "get_json", side_effect=fake_get_json),
        ):
            res = ACC_MOD.probe_oauth_validation_url(
                "http://127.0.0.1:8888",
                "/tmp/unused-profile",
                model="gemini-4-hydrogen",
                project_id="aicode-consumers",
            )

        self.assertTrue(res.get("ok"))
        self.assertEqual(res.get("validation_url"), REAL_GOOGLE_URL)
        self.assertEqual(res.get("upstream_reason"), "VALIDATION_REQUIRED")
        stream_calls = [c for c in captured_calls if c[1].endswith(":streamGenerateContent?alt=sse")]
        self.assertTrue(stream_calls)
        self.assertTrue(stream_calls[0][3])
        self.assertIn(stream_calls[0][2]["model"], ("gemini-3.8-flash-low", "gemini-4-hydrogen-low"))
        self.assertEqual(stream_calls[0][2]["project"], "aicode-consumers")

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

    def test_failed_short_budget_probe_does_not_poison_resolve_validation_url_request(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = pathlib.Path(tmp)
            env_id = "gemini-short-timeout"
            profile = "prof123"
            (root / env_id / profile / "home" / ".gemini" / "antigravity-cli").mkdir(parents=True)
            host = MOD.Host.__new__(MOD.Host)
            host.directory = root
            host.state_file = root / "environments.json"
            host.environments = {
                env_id: {
                    "id": env_id,
                    "slot": 0,
                    "proxy_id": "px-1",
                    "profile": profile,
                    "auth_method": "oauth",
                    "auth_state": "authorized",
                    "account": {"error_code": "gemini_account_verification_required"},
                    "onboarding": {
                        "status": "failed",
                        "current_step": "smoke_chat",
                        "steps": {
                            "smoke_chat": {
                                "status": "failed",
                                "error_code": "gemini_account_verification_required",
                                "model": "gemini-4-hydrogen",
                            }
                        },
                    },
                }
            }
            host.lock = __import__("threading").RLock()
            host.last_inference = {}
            host._validation_url_probe_at = {}
            host._runtime_proxies = {env_id: ("px-1", "socks5h://127.0.0.1:1080", {})}
            host.env_uid = lambda e: 10000
            host._agy_path = lambda: None
            host.save = lambda: None
            host.touch_environment = lambda *_a, **_k: None
            host.onboarding_view = lambda env: env.get("onboarding")
            host.view = lambda env: env

            outcomes = [
                {"ok": False},
                {"ok": True, "validation_url": REAL_GOOGLE_URL},
            ]
            with (
                patch.object(host, "_extract_validation_url_from_cli_logs", return_value=None),
                patch.object(MOD, "read_account", side_effect=outcomes) as mock_probe,
            ):
                first = host._resolve_verification_action_urls(
                    host.environments[env_id],
                    error_code="gemini_account_verification_required",
                    timeout=4,
                )
                self.assertEqual(first, {})
                reply = host.resolve_validation_url_request({"id": env_id})

            self.assertEqual(mock_probe.call_count, 2)
            self.assertEqual(reply["validation_url"], REAL_GOOGLE_URL)
            self.assertEqual(
                host.environments[env_id]["onboarding"]["steps"]["smoke_chat"].get("validation_url"),
                REAL_GOOGLE_URL,
            )


if __name__ == "__main__":
    unittest.main()
