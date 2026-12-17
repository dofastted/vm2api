#!/usr/bin/env python3
import importlib.util
import pathlib
import tempfile
import unittest

ROOT = pathlib.Path(__file__).resolve().parents[2]
SPEC = importlib.util.spec_from_file_location("gemini_host", ROOT / "scripts" / "gemini-host.py")
MOD = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(MOD)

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


if __name__ == "__main__":
    unittest.main()
