"""Step 0 readiness and persisted Step 1 evidence, using the host's offline fixtures."""

import io
import json
import os
import subprocess
import tempfile
import unittest
from contextlib import redirect_stdout
from importlib.util import module_from_spec, spec_from_file_location
from pathlib import Path
from types import SimpleNamespace
from unittest.mock import patch


ROOT = Path(__file__).resolve().parents[2]
spec = spec_from_file_location("onboarding_fixture", ROOT / "legacy/node/test/unit/gemini-host-onboarding.py")
fixture = module_from_spec(spec)
spec.loader.exec_module(fixture)
host = fixture.host_mod
account = fixture.account_mod


class InitTests(unittest.TestCase):
    def test_smoke_records_observed_status_and_source_only(self):
        upstream = fixture.NativeFailure("gemini_inference_failed", "permission denied", "PERMISSION_DENIED")
        upstream.upstream_status = 403
        upstream.upstream_status_source = "upstream_status"
        local = fixture.NativeFailure("gemini_inference_failed")
        local.status = 502
        for error in (upstream, local):
            with (
                self.subTest(source=getattr(error, "upstream_status_source", None)),
                tempfile.TemporaryDirectory() as tmp,
                patch.object(host, "check_root_owned"),
                patch.object(host, "profile_secrets", side_effect=fixture.fake_profile_secrets),
                patch.object(host, "native_module", return_value=fixture.FAKE_NATIVE),
            ):
                identifier = fixture.ENV_ID
                record = fixture.env_record(identifier, 0, call_models=["gemini-3-flash"])
                h = fixture.make_host(Path(tmp), {identifier: record})
                self.addCleanup(h.close)
                ob = h._onboarding_begin_locked(h.environments[identifier], token_exchange="completed")
                for name in ("init", "probe_models"):
                    ob["steps"][name]["status"] = "completed"
                ob["current_step"] = "smoke_chat"
                result = h.request("onboarding-step", fixture.step_body("smoke_chat", model_test={
                    "ok": False, "error_code": error.code,
                    "upstream_status": getattr(error, "upstream_status", None),
                    "upstream_status_source": getattr(error, "upstream_status_source", None),
                }))
                smoke = result["onboarding"]["steps"]["smoke_chat"]
                self.assertEqual(smoke.get("upstream_status"), getattr(error, "upstream_status", None))
                self.assertEqual(smoke.get("upstream_status_source"), getattr(error, "upstream_status_source", None))

    def test_project_cache_ready(self):
        with tempfile.TemporaryDirectory() as tmp:
            terminal = SimpleNamespace(directory=Path(tmp), uid=os.geteuid())
            cache = Path(tmp) / account.TOKEN_DIR / "cache"
            cache.mkdir(parents=True)
            for value, ready in [(b"default-cli-project", False), (b" DEFAULT-CLI-PROJECT\n", False),
                                 (b"\xff", False), (b"p" * 129, False), (b"real-project\n", True)]:
                with self.subTest(value=value):
                    (cache / "default_project_id.txt").write_bytes(value)
                    self.assertEqual(host.Terminal._project_cache_ready(terminal), ready)

    def test_rejections_preserve_checks_and_email(self):
        reason = "GOOGLE_TOS_NOT_SUPPORTED_BY_CLIENT"
        error = {"code": 7, "message": fixture.ACCESS, "details": [{"reason": reason}],
                 "cookie": "fixture-private", "extra": fixture.PROXY}
        denied = (403, {"error": error})
        pending = {"name": "operations/fixture"}
        for steps, load, options in [
            (["loadCodeAssist"], denied, {}),
            (["loadCodeAssist", "onboardUser"], {}, {"onboard": denied}),
            (["loadCodeAssist", "onboardUser", "poll"], {},
             {"onboard": pending, "polls": [{"done": True, "error": error}]}),
            (["loadCodeAssist", "onboardUser", "reloadCodeAssist"], {},
             {"onboard": {"done": True}, "reload": denied}),
        ]:
            with self.subTest(step=steps[-1]):
                init, _ = fixture.run_unified_init(load, **options)
                self.assertEqual(init["status"], "failed")
                self.assertEqual(init["_account"]["email"], "pro@example.test")
                self.assertNotIn("fixture-private", json.dumps(init))
                self.assertEqual([c["step"] for c in init["checks"]], steps)
                last = init["checks"][-1]
                self.assertEqual(last["reasons"], [reason])
                self.assertTrue(last["checked_at"])
                self.assertFalse(last["has_project"])
                self.assertFalse(last["has_tier"])
                if steps[-1] == "poll":
                    self.assertEqual((last["http_status"], last["rpc_code"]), (200, 7))
                else:
                    self.assertEqual(last["http_status"], 403)

    def test_existing_project_needs_no_activation(self):
        init, _ = fixture.run_unified_init({"currentTier": {"id": "free-tier"},
                                            "cloudaicompanionProject": "real-project"})
        self.assertEqual(init["status"], "completed")
        self.assertEqual([c["step"] for c in init["checks"]], ["loadCodeAssist"])
        self.assertTrue(init["checks"][0]["has_project"])
        self.assertTrue(init["checks"][0]["has_tier"])

    def test_init_rejects_stale_project_after_fallback_to_tier_only(self):
        token = {"token": {"access_token": fixture.ACCESS}, "unified": True, "project_id": "synthetic-old"}
        responses = {
            account.GOOGLE_USERINFO: (200, {"email": "synthetic@example.invalid"}),
            account.CODE_ASSIST_DAILY + "loadCodeAssist": (503, {}),
            account.CODE_ASSIST_SANDBOX + "loadCodeAssist": (400, {"error": {"status": "INVALID_ARGUMENT"}}),
        }

        def read(uid, proxy, method, **kwargs):
            return account.probe_oauth_token(proxy, token, stage=kwargs["stage"])

        for project in (None, "default-cli-project"):
            prod = {"currentTier": {"id": "free-tier"}}
            if project is not None:
                prod["cloudaicompanionProject"] = project
            responses[account.CODE_ASSIST + "loadCodeAssist"] = (200, prod)
            with (
                self.subTest(project=project),
                tempfile.TemporaryDirectory() as tmp,
                patch.object(host, "check_root_owned"),
                patch.object(host, "profile_secrets", side_effect=fixture.fake_profile_secrets),
                patch.object(host, "read_account", side_effect=read),
                patch.object(account, "get_json", side_effect=lambda proxy, url, *a, **kw: responses[url]) as google,
                patch.object(account, "_fetch_available_models_request", return_value=(503, {})),
                patch.object(account, "_fetch_quota_summary_request", return_value=(503, {})),
            ):
                env_id = fixture.ENV_ID
                h = fixture.make_host(Path(tmp), {env_id: fixture.env_record(env_id, 0)})
                self.addCleanup(h.close)
                with h.lock:
                    h._onboarding_begin_locked(h.environments[env_id], token_exchange="completed")
                with patch.object(h, "_write_onboarding_caches") as cache:
                    ob = h.request("onboarding-step", fixture.step_body("init"))["onboarding"]
                self.assertCountEqual([call.args[1] for call in google.call_args_list], responses)
                self.assertEqual(ob["steps"]["init"]["status"], "failed")
                self.assertEqual(ob["current_step"], "init")
                self.assertEqual(ob["steps"]["probe_models"]["status"], "pending")
                cache.assert_not_called()
                # Outside init, ordinary reads and imports still accept a project hint.
                for imported in (False, True):
                    result = account.probe_oauth_token(fixture.PROXY, token, imported=imported)
                    self.assertEqual(result["project_id"], token["project_id"])

    def test_timeout_preserves_only_completed_checks_and_email(self):
        def timeout(*args, **kwargs):
            progress = {"email": "slot@example.test", "checks": [
                {"step": "loadCodeAssist", "http_status": 200, "raw": fixture.PROXY},
                {"step": fixture.ACCESS},
            ], "state": "ok", "cookie": "fixture-private"}
            raise subprocess.TimeoutExpired("reader", 35, output=json.dumps(progress).encode() + b'\n{"partial')

        with (
            patch.object(host, "agy_build", return_value=(None, None)),
            patch.object(host, "_resolve_host_oauth_clients", return_value={}),
            patch.object(host, "account_command", return_value=["reader"]),
            patch.object(host.subprocess, "run", side_effect=timeout),
        ):
            result = host.read_account(1000, fixture.PROXY, "oauth", stage="init")
        self.assertEqual(result["state"], "error")
        self.assertEqual(result["error_code"], "gemini_inference_timeout")
        self.assertEqual(result["email"], "slot@example.test")
        self.assertEqual(result["checks"], [{"step": "loadCodeAssist", "http_status": 200}])
        fixture.assert_no_secret(result)
        self.assertNotIn("fixture-private", json.dumps(result))

    def test_refresh_error_keeps_userinfo_and_first_check(self):
        def google(proxy, url, *args, **kwargs):
            self.assertEqual(proxy, fixture.PROXY)
            if url == account.GOOGLE_USERINFO:
                return 200, {"email": "verified@example.test"}
            self.assertTrue(url.endswith(":loadCodeAssist"))
            return 401, {"error": {"message": "Cookie: fixture-private"}}

        token = {"token": {"access_token": fixture.ACCESS, "refresh_token": fixture.REFRESH,
                           "expiry": "2099-01-01T00:00:00Z"}}
        output = io.StringIO()
        with (
            patch.object(account, "read_token", return_value=token),
            patch.object(account, "_resolve_oauth_clients", return_value={}),
            patch.object(account, "get_json", side_effect=google),
            redirect_stdout(output),
        ):
            result = account.probe_oauth(fixture.PROXY, "profile", stage="init", init_progress=True)
        self.assertNotEqual(result["state"], "ok")
        self.assertEqual(result["email"], "verified@example.test")
        self.assertEqual(result["checks"][0]["http_status"], 401)
        progress = host._interrupted_init(output.getvalue().encode())
        self.assertEqual(progress["email"], result["email"])
        self.assertEqual(progress["checks"], result["checks"])
        fixture.assert_no_secret(output.getvalue())
        self.assertNotIn("fixture-private", output.getvalue())

    def test_seat_failure_preserves_profile_email(self):
        raw = json.dumps({"principal_email": "slot@example.test", "token": {"access_token": fixture.ACCESS}}).encode()
        with (
            tempfile.TemporaryDirectory() as tmp,
            patch.object(host, "check_root_owned"),
            patch.object(host, "profile_secrets", return_value=((fixture.ACCESS,), raw)),
            patch.object(host, "read_account") as read,
        ):
            env_id = fixture.ENV_ID
            h = fixture.make_host(Path(tmp), {env_id: fixture.env_record(env_id, 0)})
            self.addCleanup(h.close)
            with h.lock:
                h._onboarding_begin_locked(h.environments[env_id], token_exchange="completed")
            result = h.request("onboarding-step", fixture.step_body("init", seat={
                "bound": False, "error_code": "gemini_onboarding_seat_unavailable"}))
            read.assert_not_called()
            fixture.assert_no_secret(result)
            self.assertEqual(result["environment"]["account"]["email"], "slot@example.test")
            self.assertFalse(result["onboarding"]["steps"]["init"]["seat_bound"])


if __name__ == "__main__":
    unittest.main()
