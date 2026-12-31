"""Host-side post-login onboarding state machine (scripts/gemini-host.py).

Covers: the gate goes up at terminal-start(login) and the token_exchange step completes at
commit_login_terminal (no silent background provisioning); onboarding-step runs init /
probe_models / smoke_chat through the bound proxy (digest mandatory), persists every step,
keeps the credential on failure, resumes from the failed step after onboarding-reset; a stale
step result (re-authorized meanwhile) is discarded; a restart turns `running` into an
interrupted failure; legacy environments without `onboarding` are never gated; nothing secret
reaches the persisted state or the view.
"""

import hashlib
import json
import os
import signal
import tempfile
import threading
import time
from concurrent.futures import ThreadPoolExecutor
from contextlib import contextmanager
from importlib.util import module_from_spec, spec_from_file_location
from pathlib import Path
from types import SimpleNamespace
from unittest.mock import Mock, patch

ROOT = Path(__file__).resolve().parents[2]
spec = spec_from_file_location("gemini_host_onboarding", ROOT / "scripts/gemini-host.py")
host_mod = module_from_spec(spec)
spec.loader.exec_module(host_mod)
spec = spec_from_file_location("gemini_onboarding_account", ROOT / "scripts/gemini_host_account.py")
account_mod = module_from_spec(spec)
spec.loader.exec_module(account_mod)

ENV_ID = "gemini-" + "c" * 24
LEGACY_ID = "gemini-" + "d" * 24
PROFILE_A = "1" * 32
PROFILE_B = "2" * 32
PROXY = "socks5h://fixture:private-proxy@192.0.2.11:1080"
PROXY_SHA = hashlib.sha256(PROXY.encode()).hexdigest()
ACCESS = "ya29.secret-access-token"
REFRESH = "1//secret-refresh-token-abcdef"
AUTH_CODE = "4/0AeanS-secret-auth-code"
ID_TOKEN = "eyJhbGciOiJSUzI1NiIsInR5cCI6IkpXVCJ9.fake-id-token-payload.sig"


class FixtureHost(host_mod.Host):
    def payload_config(self):
        return self.payload, True, self.public_key, None, "0.3.0"

    def payload_identity(self, source, public_key, digest):
        return digest

    def verify_payload(self, source, public_key, install=False):
        return "0.3.0"

    def recover_network(self, env_dir, slot):
        pass

    def oauth_runtime_issue(self):
        return None

    def ensure_payload(self, legacy_install=True):
        return None

    def _run_with_maintenance_lock(self, fn):
        return fn()


def fake_profile_secrets(profile, uid, *, include_raw=False, allow_refresh_only=False):
    raw = json.dumps({"token": {"access_token": ACCESS, "refresh_token": REFRESH}}).encode()
    secrets_ = (ACCESS, REFRESH)
    return (secrets_, raw) if include_raw else secrets_


def make_host(directory, records):
    args = SimpleNamespace(
        state=directory,
        uid_base=1000,
        payload=directory / "payload",
        payload_source=None,
        public_key=None,
        default_public_key=None,
        default_release_verifier=None,
        release_verifier=None,
        egress=directory / "kin-egress",
    )
    (directory / "environments.json").write_text(json.dumps(records))
    for env in records.values():
        if env.get("profile"):
            (directory / env["id"] / env["profile"]).mkdir(parents=True, exist_ok=True)
    return FixtureHost(args)


def env_record(identifier, slot, *, auth_state="authorized", profile=PROFILE_A, **extra):
    return {
        "id": identifier,
        "name": "env",
        "proxy_id": "px-1",
        "auth_state": auth_state,
        "auth_method": "oauth",
        **({"profile": profile} if profile else {}),
        "updated_at": "2030-01-01T00:00:00+00:00",
        "slot": slot,
        **extra,
    }


def step_body(step, **extra):
    return {
        "id": ENV_ID,
        "proxy_id": "px-1",
        "proxy_url": PROXY,
        "proxy_sha256": PROXY_SHA,
        "step": step,
        **extra,
    }


def assert_no_secret(value):
    text = json.dumps(value)
    for needle in (ACCESS, REFRESH, ID_TOKEN, "private-proxy", AUTH_CODE, "ya29.", "1//"):
        assert needle not in text, "credential appeared in public or persisted output"


class FakeSession:
    def __init__(self, frames, *, fail=None):
        self.frames = frames
        self.fail = fail
        self.cancelled = []

    def open_stream(self, request_id, body, *, model=None, deadline=None, turn_handle=None):
        assert 0 < deadline - time.monotonic() <= host_mod.ONBOARDING_SMOKE_TIMEOUT
        assert body["toolConfig"] == {"functionCallingConfig": {"mode": "NONE"}}
        assert body["contents"][0]["parts"][0]["text"] == host_mod.ONBOARDING_SMOKE_PROMPT
        if self.fail is not None:
            raise self.fail
        data = b"".join(self.frames)

        class Resp:
            def __init__(self):
                self.buf = data

            def read1(self, n):
                chunk, self.buf = self.buf[:n], self.buf[n:]
                return chunk

        class Conn:
            def close(self):
                pass

            def abort(self):
                pass

        return Conn(), Resp()

    def cancel_turn(self, request_id):
        self.cancelled.append(request_id)


def sse(text):
    payload = {
        "response": {
            "candidates": [{"content": {"parts": [{"text": text}]}, "finishReason": "STOP"}],
            "usageMetadata": {"promptTokenCount": 3, "candidatesTokenCount": 1, "totalTokenCount": 4},
        }
    }
    return [b"data: " + json.dumps(payload).encode() + b"\n\n"]


def test_login_flow_gates_then_runs_three_steps_and_releases():
    with tempfile.TemporaryDirectory(prefix="gemini-onb-") as tmp:
        directory = Path(tmp)
        records = {
            ENV_ID: env_record(ENV_ID, 0, auth_state="reauth_required"),
            LEGACY_ID: env_record(LEGACY_ID, 1, call_models=["gemini-3-flash"]),
        }
        with (
            patch.object(host_mod, "check_root_owned"),
            patch.object(host_mod, "profile_secrets", side_effect=fake_profile_secrets),
            patch.object(host_mod, "Terminal") as term_cls,
        ):
            host = make_host(directory, records)
            # Legacy environment: no onboarding, never gated.
            assert "onboarding" not in host.view(host.environments[LEGACY_ID])

            session_id = "d" * 32
            term = term_cls.return_value
            term.attempt = PROFILE_B
            term.session_id = session_id
            term.deadline = float("inf")
            term.proxy_url = PROXY
            term.login = True
            term.login_committed = False
            term.directory = directory / ENV_ID / PROFILE_B
            term.directory.mkdir(parents=True, exist_ok=True)
            term.relay.return_value = ""
            term.login_ready.return_value = False
            with patch.object(host, "_schedule_warm_locked"):
                host._request(
                    "terminal-start",
                    {
                        "id": ENV_ID,
                        "session_id": session_id,
                        "cols": 80,
                        "rows": 24,
                        "login": True,
                        "proxy_id": "px-1",
                        "proxy_url": PROXY,
                        "proxy_sha256": PROXY_SHA,
                    },
                )
                ob = host.environments[ENV_ID]["onboarding"]
                assert ob["status"] == "running"
                assert ob["steps"]["token_exchange"]["status"] == "running"

                term.login_ready.return_value = True
                with patch.object(host, "_schedule_provision_locked") as provision:
                    done = host._request(
                        "terminal-io", {"id": ENV_ID, "session_id": session_id}
                    )
                    provision.assert_not_called()
            assert done["login_complete"] is True
            view_ob = done["environment"]["onboarding"]
            assert view_ob["status"] == "pending"
            assert view_ob["current_step"] == "init"
            assert view_ob["steps"]["token_exchange"]["status"] == "completed"
            assert "attempt" not in view_ob
            assert host.environments[ENV_ID]["profile"] == PROFILE_B
            assert host.request("infer-admit", {"id": ENV_ID})["allowed"]

            # Step 2: init (loadCodeAssist / onboardUser inside read_account, bound proxy).
            seen_proxy = []

            def fake_read_account(uid, proxy_url, method, **kwargs):
                seen_proxy.append((proxy_url, method))
                return {
                    "state": "ok",
                    "email": "fresh@example.test",
                    "project_id": "proj-onboarded-1",
                    "plan": "Google AI Pro",
                    "plan_id": "g1-pro-tier",
                    "checked_at": host_mod.now(),
                }

            written = []
            with (
                patch.object(host_mod, "read_account", side_effect=fake_read_account),
                patch.object(
                    host,
                    "_write_onboarding_caches",
                    side_effect=lambda env, profile_dir, project: written.append(
                        (profile_dir.name, project)
                    ),
                ),
                patch.object(host, "_schedule_warm_locked"),
            ):
                res = host.request("onboarding-step", step_body("init"))
            assert seen_proxy == [(PROXY, "oauth")]
            assert written == [(PROFILE_B, "proj-onboarded-1")]
            init = res["onboarding"]["steps"]["init"]
            assert init["status"] == "completed"
            assert init["project_id"] == "proj-onboarded-1"
            assert init["email"] == "fresh@example.test"
            assert res["onboarding"]["current_step"] == "probe_models"
            assert host.environments[ENV_ID]["account"]["plan"] == "Google AI Pro"

            # Step 3: probe_models (agy models through the bound proxy).
            def fake_pull(env, proxy_url, **kwargs):
                assert proxy_url == PROXY
                host.save_environment(
                    env, {**env, "call_models": ["gemini-3-flash", "gemini-3-pro", "gemini-3-pro-image"]}
                )
                return host.view(env)

            with patch.object(host, "pull_models", side_effect=fake_pull):
                res = host.request("onboarding-step", step_body("probe_models"))
            probe = res["onboarding"]["steps"]["probe_models"]
            assert probe["status"] == "completed"
            assert probe["models_count"] == 3
            assert res["onboarding"]["current_step"] == "smoke_chat"
            assert res["environment"]["onboarding"]["status"] == "pending"

            # Rust sends the final outcome. The host must not start another turn.
            with patch.object(host, "_acquire_native_session") as acquire, patch.object(host, "_schedule_warm_locked"):
                res = host.request("onboarding-step", step_body("smoke_chat", model_test={
                    "ok": True, "model": "gemini-3-flash", "upstream_status": 200,
                }))
                acquire.assert_not_called()
            assert res["onboarding"]["status"] == "completed"
            assert res["onboarding"]["steps"]["smoke_chat"]["model"] == "gemini-3-flash"

            persisted = json.loads((directory / "environments.json").read_text())
            assert persisted[ENV_ID]["onboarding"]["status"] == "completed"
            assert_no_secret(persisted[ENV_ID]["onboarding"])
            assert_no_secret(res)
            host.close()


def test_init_validation_required_keeps_credential_and_retry_resumes():
    with tempfile.TemporaryDirectory(prefix="gemini-onb-") as tmp:
        directory = Path(tmp)
        records = {ENV_ID: env_record(ENV_ID, 0)}
        with (
            patch.object(host_mod, "check_root_owned"),
            patch.object(host_mod, "profile_secrets", side_effect=fake_profile_secrets),
        ):
            host = make_host(directory, records)
            with host.lock:
                host._onboarding_begin_locked(host.environments[ENV_ID], token_exchange="completed")

            def blocked(uid, proxy_url, method, **kwargs):
                return {
                    "state": "ok",
                    "email": "v@example.test",
                    "error_code": "gemini_account_verification_required",
                    "upstream_reason": "VALIDATION_REQUIRED",
                    "validation_url": "https://accounts.google.com/signin/continue?sarp=1",
                    "error_message": f"Verify your account Bearer {ACCESS} refresh={REFRESH} id_token={ID_TOKEN} proxy={PROXY} code={AUTH_CODE}",
                    "checked_at": host_mod.now(),
                }

            with patch.object(host_mod, "read_account", side_effect=blocked):
                res = host.request("onboarding-step", step_body("init"))
            init = res["onboarding"]["steps"]["init"]
            assert init["status"] == "failed"
            assert init["error_code"] == "gemini_account_verification_required"
            assert init["upstream_reason"] == "VALIDATION_REQUIRED"
            assert init["validation_url"].startswith("https://accounts.google.com/")
            assert res["onboarding"]["status"] == "failed"
            assert host.environments[ENV_ID]["profile"] == PROFILE_A, "credential kept"
            assert_no_secret(res)
            assert_no_secret(json.loads((directory / "environments.json").read_text()))

            # A step that is not the current one is refused.
            try:
                host.request("onboarding-step", step_body("probe_models"))
                raise AssertionError("expected conflict")
            except host_mod.Failure as err:
                assert err.code == "gemini_environment_conflict"

            # Retry from the failed step: init again, now usable.
            res = host.request(
                "onboarding-reset",
                {"id": ENV_ID, "proxy_id": "px-1", "proxy_url": PROXY, "proxy_sha256": PROXY_SHA},
            )
            assert res["onboarding"]["current_step"] == "init"
            assert res["onboarding"]["status"] == "pending"

            def ok(uid, proxy_url, method, **kwargs):
                return {"state": "ok", "project_id": "proj-2", "checked_at": host_mod.now()}

            with (
                patch.object(host_mod, "read_account", side_effect=ok),
                patch.object(host, "_write_onboarding_caches"),
            ):
                res = host.request("onboarding-step", step_body("init"))
            assert res["onboarding"]["steps"]["init"]["status"] == "completed"
            assert res["onboarding"]["current_step"] == "probe_models"
            host.close()


def account_tracks(headers):
    if isinstance(headers, str):
        headers = [headers]
    return [h for h in headers if h.lower().startswith("x-aicode-account-track:")]


def test_windows_unified_consumer_eligibility_and_project_reads():
    token = {
        "auth_method": "consumer",
        "unified": True,
        "token": {"access_token": ACCESS, "expiry": "2099-01-01T00:00:00Z"},
    }
    expected = ["X-Aicode-Account-Track: consumer"]
    project = "fixture-pro-project"

    def google(proxy, url, header=None, body=None, **kwargs):
        assert proxy == PROXY
        if url == account_mod.GOOGLE_USERINFO:
            assert not account_tracks(header)
            return 200, {"email": "pro@example.test"}
        calls.append(url.rsplit(":", 1)[-1])
        assert any(h.startswith("User-Agent: antigravity/cli/") and "os_type=windows" in h for h in header)
        if url.endswith(":loadCodeAssist"):
            assert body == {"metadata": {"ideType": "ANTIGRAVITY"}}
            if account_tracks(header) != expected:
                return 200, {"ineligibleTiers": [{"reasonCode": "GOOGLE_TOS_NOT_SUPPORTED_BY_CLIENT"}]}
            if retry and len(calls) == 1:
                return 503, {}
            return 200, {
                "currentTier": {"id": "free-tier"},
                "paidTier": {"id": "g1-pro-tier"},
                "cloudaicompanionProject": project,
            }
        assert account_tracks(header) == expected
        assert body == {"project": project}
        if url.endswith(":fetchAvailableModels"):
            return 200, {"models": {"gemini-3-pro": {}}}
        assert url.endswith(":retrieveUserQuotaSummary")
        return 200, {"groups": []}

    with (
        patch.object(account_mod, "read_token", return_value=token),
        patch.object(account_mod, "get_json", side_effect=google),
    ):
        for stage, retry in (("init", False), (None, False), (None, True)):
            calls = []
            result = account_mod.probe_oauth(PROXY, "profile", stage=stage, platform="windows")
            assert result["state"] == "ok", result.get("upstream_reason")
            assert result["plan_id"] == "g1-pro-tier" and result["project_id"] == project
            loads = 2 if retry else 1
            assert calls[:loads] == ["loadCodeAssist"] * loads
            assert sorted(calls[loads:]) == ["fetchAvailableModels", "retrieveUserQuotaSummary"]


def run_unified_init(
    load, *, onboard=None, polls=(), reload=None, profile_fields=None, token_name=None, agy=(None, None),
    expect_consumer_track=None,
):
    """Exercise the real account reader and host init with a fresh AGY 1.6 consumer profile."""
    calls = []
    loads = iter((load, reload))
    operations = iter(polls)
    if expect_consumer_track is None:
        expect_consumer_track = token_name in (None, account_mod.TOKEN_NAME_UNIFIED)

    def google(proxy, url, header=None, body=None, **kwargs):
        assert proxy == PROXY
        if url == account_mod.GOOGLE_USERINFO:
            assert not account_tracks(header)
            return 200, {"email": "pro@example.test"}
        tracked_read = url.endswith((":loadCodeAssist", ":fetchAvailableModels", ":retrieveUserQuotaSummary"))
        expected = ["X-Aicode-Account-Track: consumer"] if expect_consumer_track and tracked_read else []
        assert account_tracks(header) == expected, url
        ua = next(h for h in header if h.startswith("User-Agent: "))
        calls.append((url, body, ua))
        if url.endswith(":loadCodeAssist"):
            response = next(loads)
        elif url.endswith(":onboardUser"):
            response = onboard
        elif url == "https://daily-cloudcode-pa.googleapis.com/v1internal/operations/fixture":
            assert body is None  # GET
            response = next(operations)
        elif url.endswith(":fetchAvailableModels"):
            return 200, {"models": {"gemini-3-pro": {}}}
        elif url.endswith(":retrieveUserQuotaSummary"):
            return 200, {"groups": []}
        else:
            raise AssertionError("unexpected upstream request")
        assert response is not None, "unexpected onboarding request"
        return response if isinstance(response, tuple) else (200, response)

    real_read = host_mod.read_account

    def read(uid, proxy, method, *, profile, **kwargs):
        # The real host reader (payload, journal record) around the in-process probe.
        assert method == "oauth"

        def run(cmd, *, input, **_):
            request = json.loads(input)
            out = account_mod.probe_oauth(
                request["proxy_url"],
                profile,
                stage=request.get("stage"),
                agy_cli=request.get("agy_cli"),
            )
            return SimpleNamespace(stdout=json.dumps(out).encode())

        with patch.object(host_mod.subprocess, "run", side_effect=run):
            return real_read(uid, proxy, method, profile=profile, **kwargs)

    with (
        tempfile.TemporaryDirectory(prefix="gemini-unified-init-") as tmp,
        patch.object(host_mod, "agy_build", return_value=agy),
        patch.object(host_mod, "check_root_owned"),
        patch.object(host_mod, "profile_secrets", side_effect=fake_profile_secrets),
        patch.object(host_mod, "read_account", side_effect=read),
        patch.object(account_mod, "get_json", side_effect=google),
        patch.object(account_mod.time, "sleep"),
    ):
        directory = Path(tmp)
        host = make_host(directory, {ENV_ID: env_record(ENV_ID, 0)})
        try:
            cli = directory / ENV_ID / PROFILE_A / account_mod.TOKEN_DIR
            cache = cli / "cache"
            cache.mkdir(parents=True)
            project_file = cache / "default_project_id.txt"
            project_file.write_text("default-cli-project")
            credential = cli / (token_name or account_mod.TOKEN_NAME_UNIFIED)
            doc = {
                "auth_method": "consumer",
                "token": {"access_token": ACCESS, "expiry": "2099-01-01T00:00:00Z"},
            }
            doc.update(profile_fields if profile_fields is not None else {"unified": True})
            credential.write_text(json.dumps(doc))
            credential.chmod(0o600)
            with host.lock:
                host._onboarding_begin_locked(host.environments[ENV_ID], token_exchange="completed")
            with patch.object(host, "env_uid", return_value=os.geteuid()):
                res = host.request("onboarding-step", step_body("init"))
            assert_no_secret(res)
            assert_no_secret(json.loads((directory / "environments.json").read_text()))
            init = res["onboarding"]["steps"]["init"]
            init["_account"] = dict(host.environments[ENV_ID].get("account") or {})
            if init["status"] == "completed":
                assert res["onboarding"]["current_step"] == "probe_models"
                assert project_file.read_text().strip() == init["project_id"]
                assert json.loads((cache / "onboarding.json").read_text())["onboardingComplete"]
            else:
                assert project_file.read_text() == "default-cli-project"
                assert not (cache / "onboarding.json").exists()
            return init, calls
        finally:
            host.close()


def test_unified_pro_polls_for_project_with_cli_metadata():
    pro = {"id": "g1-pro-tier", "name": "Google AI Pro"}
    init, calls = run_unified_init(
        {"paidTier": pro, "allowedTiers": [{"id": "standard-tier", "isDefault": True}]},
        onboard={"name": "operations/fixture"},  # protobuf omits done=false
        polls=[
            {"done": False},
            {"done": True, "response": {"cloudaicompanionProject": {"id": "proj-polled"}}},
        ],
        reload={"paidTier": pro, "currentTier": {"id": "free-tier"}},
    )
    assert init["status"] == "completed" and init["project_id"] == "proj-polled"
    assert init["plan_id"] == "g1-pro-tier"
    metadata = {"ideType": "ANTIGRAVITY"}
    assert [body for _, body, _ in calls[:5]] == [
        {"metadata": metadata}, {"tierId": "free-tier", "metadata": metadata},
        None, None, {"metadata": metadata},
    ]
    assert all(
        ua.startswith(f"User-Agent: antigravity/cli/{account_mod.AGY_CLI_DEFAULT_BUILD[0]} ")
        and "auth_method=consumer" in ua
        for _, _, ua in calls
    )
    assert account_mod.AGY_CLI_DEFAULT_BUILD == ("1.6.7", "1055525670")
    assert len(calls) == 7 and all(body == {"project": "proj-polled"} for _, body, _ in calls[5:])

    # Installed agy version & CL must be sent on both loadCodeAssist/onboardUser AND model/quota calls.
    for ver, cl in (("1.6.7", "1055525670"), ("1.6.1", "1048171266"), ("1.6.0", "1046865824")):
        init_v, calls_v = run_unified_init(
            {"paidTier": pro, "currentTier": {"id": "free-tier"}, "cloudaicompanionProject": "proj-installed"},
            agy=(ver, cl),
        )
        assert init_v["status"] == "completed" and len(calls_v) == 3, (ver, init_v, calls_v)
        expected_ua = f"User-Agent: antigravity/cli/{ver} (aidev_client; os_type=linux; arch=amd64; cl={cl}; auth_method=consumer)"
        assert all(ua == expected_ua for _, _, ua in calls_v), (ver, calls_v)


def test_client_terms_reason_fails_init_with_step_status_reason_and_identity():
    """GOOGLE_TOS_NOT_SUPPORTED_BY_CLIENT ends init without activation, as AGY's "Eligibility
    check failed" does. The error names the step, HTTP status, Google's reasons and the client
    identity sent, keeps the email, and never carries a credential."""
    reason = "GOOGLE_TOS_NOT_SUPPORTED_BY_CLIENT"
    denial = {
        "ineligibleTiers": [{"tierId": "free-tier", "reasonCode": reason}],
        "allowedTiers": [{"id": "standard-tier", "isDefault": True}],
    }
    terms = (403, {"error": {"message": ACCESS, "details": [{"reason": reason}]}})
    legacy = {"profile_fields": {}, "token_name": account_mod.TOKEN_NAME}
    activated = {"done": True, "response": {"cloudaicompanionProject": {"id": "proj-new"}}}

    def check(init, step, status, reasons=(reason,), client="antigravity/cli/1.6.7"):
        assert init["status"] == "failed", init
        assert init["error_code"] == "gemini_client_unsupported" and init["upstream_reason"] == reason
        message = init["error_message"]
        assert message.startswith(f"{step} 返回 HTTP {status}，reason "), message
        assert all(r in message for r in reasons) and f"发出的客户端身份 {client}" in message, message
        assert ACCESS not in message
        assert init["_account"]["email"] == "pro@example.test"
        assert "eligibility" not in init["_account"]

    # First loadCodeAssist: no onboardUser, for both token file names.
    for load, status in ((denial, 200), ({**denial, "paidTier": {"id": "g1-pro-tier"}}, 200), (terms, 403)):
        for fields in ({}, legacy):
            init, calls = run_unified_init(load, **fields)
            check(init, "首查 loadCodeAssist", status)
            assert "（未读到宿主 agy 版本或 cl，用默认值）" in init["error_message"]
            assert len(calls) == 1 and calls[0][0].endswith(":loadCodeAssist")
    # Every reason Google listed is named, not only the first one.
    mixed = (403, {"error": {"details": [{"reason": reason}, {"reason": "ACCOUNT_SUSPENDED"}]}})
    init, calls = run_unified_init(mixed, agy=("1.5.27", "1040000001"), **legacy)
    check(init, "首查 loadCodeAssist", 403, (reason, "ACCOUNT_SUSPENDED"), "antigravity/cli/1.5.27")
    assert "默认值" not in init["error_message"] and len(calls) == 1
    # onboardUser refused: one activation try, then its own step in the error.
    offered = {"allowedTiers": [{"id": "free-tier"}]}
    init, calls = run_unified_init(offered, onboard=terms, **legacy)
    check(init, "onboardUser(tierId=free-tier)", 403)
    assert [u.rsplit(":", 1)[1] for u, _, _ in calls] == ["loadCodeAssist", "onboardUser"]
    # The recheck after activation lists the reason: init fails there, named as the recheck.
    init, calls = run_unified_init(offered, onboard=activated, reload=denial, **legacy)
    check(init, "复查 loadCodeAssist", 200)
    assert [u.rsplit(":", 1)[1] for u, _, _ in calls] == ["loadCodeAssist", "onboardUser", "loadCodeAssist"]
    # An account Google already activated is not refused by an alternative tier's reason.
    init, _ = run_unified_init({
        **denial,
        "currentTier": {"id": "free-tier"},
        "cloudaicompanionProject": "active-project",
    })
    assert init["project_id"] == "active-project"


def test_legacy_file_consumer_token_uses_installed_agy_identity_for_eligibility_only():
    """AGY 1.6 also writes consumer logins to the legacy file name without `unified`: init
    checks eligibility and activates with the installed AGY's identity, models stay on hub."""
    init, calls = run_unified_init(
        {"paidTier": {"id": "g1-pro-tier"}},
        onboard={"done": True, "response": {"cloudaicompanionProject": {"id": "proj-legacy"}}},
        reload={"paidTier": {"id": "g1-pro-tier"}, "currentTier": {"id": "free-tier"}},
        profile_fields={},
        token_name=account_mod.TOKEN_NAME,
        agy=("1.5.27", "1040000001"),
    )
    assert init["status"] == "completed" and init["project_id"] == "proj-legacy", init
    assert init["plan_id"] == "g1-pro-tier"
    cli = (
        "User-Agent: antigravity/cli/1.5.27 (aidev_client; os_type=linux; arch=amd64; "
        "cl=1040000001; auth_method=consumer)"
    )
    assert [u.rsplit(":", 1)[1] for u, _, _ in calls[:3]] == ["loadCodeAssist", "onboardUser", "loadCodeAssist"]
    for url, body, ua in calls:
        if url.endswith((":loadCodeAssist", ":onboardUser")):
            assert ua == cli, ua
            assert body["metadata"] == {"ideType": "ANTIGRAVITY"}
        else:
            assert ua == "User-Agent: " + account_mod.build_hub_user_agent("linux"), url
    assert calls[1][1] == {"tierId": "free-tier", "metadata": {"ideType": "ANTIGRAVITY"}}


def test_init_never_activates_an_explicitly_refused_account():
    """A suspension or other explicit refusal on loadCodeAssist stops init before onboardUser,
    for the legacy-file consumer too, and the recheck keeps the same failure."""
    legacy = {"profile_fields": {}, "token_name": account_mod.TOKEN_NAME}
    suspended = {"ineligibleTiers": [{"tierId": "free-tier", "reasonCode": "ACCOUNT_SUSPENDED"}]}
    for fields in (legacy, {}):
        init, calls = run_unified_init(suspended, **fields)
        assert init["status"] == "failed" and init["error_code"] == "gemini_account_suspended", init
        assert init["upstream_reason"] == "ACCOUNT_SUSPENDED"
        assert init["error_message"].startswith("首查 loadCodeAssist 返回 HTTP 200，reason ACCOUNT_SUSPENDED")
        assert init["_account"]["email"] == "pro@example.test"
        assert [u.rsplit(":", 1)[1] for u, _, _ in calls] == ["loadCodeAssist"]
    violation = {"ineligibleTiers": [{"tierId": "free-tier", "reasonCode": "TOS_VIOLATION"}]}
    init, calls = run_unified_init(violation, **legacy)
    assert init["error_code"] == "gemini_account_ineligible" and len(calls) == 1, init
    activated = {"done": True, "response": {"cloudaicompanionProject": {"id": "proj-new"}}}
    init, calls = run_unified_init({"paidTier": {"id": "g1-pro-tier"}}, onboard=activated, reload=suspended, **legacy)
    assert init["status"] == "failed" and init["error_code"] == "gemini_account_suspended", init
    assert init["error_message"].startswith("复查 loadCodeAssist 返回 HTTP 200，reason ACCOUNT_SUSPENDED")
    assert [u.rsplit(":", 1)[1] for u, _, _ in calls] == ["loadCodeAssist", "onboardUser", "loadCodeAssist"]


def test_client_terms_diagnostic_lists_every_reason_and_the_actual_status():
    """The terms signal is reported wherever Google lists it; an operation error that came in
    HTTP 200 is reported as such, not as the mapped HTTP status."""
    reason = "GOOGLE_TOS_NOT_SUPPORTED_BY_CLIENT"
    legacy = {"profile_fields": {}, "token_name": account_mod.TOKEN_NAME}
    later = (403, {"error": {"details": [{"reason": "ACCOUNT_SUSPENDED"}, {"reason": reason}]}})
    init, calls = run_unified_init(later, **legacy)
    message = init["error_message"]
    assert message.startswith("首查 loadCodeAssist 返回 HTTP 403，reason ACCOUNT_SUSPENDED、" + reason), message
    assert "发出的客户端身份 antigravity/cli/1.6.7" in message
    assert init["error_code"] == "gemini_account_suspended" and len(calls) == 1, init
    pending = {"name": "operations/fixture", "done": False}
    rpc = {"done": True, "error": {"code": 7, "details": [{"reason": reason}]}}
    init, _ = run_unified_init({"allowedTiers": [{"id": "free-tier"}]}, onboard=pending, polls=[rpc], **legacy)
    assert init["error_code"] == "gemini_client_unsupported", init
    assert init["error_message"].startswith(
        "onboardUser(tierId=free-tier) 返回 HTTP 200（操作结果 RPC 7），reason " + reason
    ), init["error_message"]


def test_agy_build_undecodable_version_falls_back_and_unified_without_auth_method_stays_fixed():
    """An undecodable `agy --version` reads as no version (the default pair is sent, and said
    so); a -unified token without auth_method keeps dev's fixed CLI identity."""
    with tempfile.TemporaryDirectory(prefix="gemini-agy-build-") as tmp:
        agy = Path(tmp) / "agy"
        agy.write_bytes(b"\x7fELF" + b"\0" * 64 + b"google_src/files/1046865824/depot")
        agy.chmod(0o755)
        bad = UnicodeDecodeError("utf-8", b"\xff", 0, 1, "invalid start byte")
        with patch.object(host_mod.subprocess, "run", side_effect=bad):
            assert host_mod.agy_build(agy) == (None, "1046865824")
    init, calls = run_unified_init(
        (403, {"error": {"details": [{"reason": "GOOGLE_TOS_NOT_SUPPORTED_BY_CLIENT"}]}}),
        profile_fields={},
        token_name=account_mod.TOKEN_NAME,
        agy=(None, "1046865824"),
    )
    assert "antigravity/cli/1.6.7（未读到宿主 agy 版本或 cl，用默认值）" in init["error_message"], init
    current = {"currentTier": {"id": "free-tier"}, "cloudaicompanionProject": "proj-unified"}
    init, calls = run_unified_init(current, profile_fields={"auth_method": None}, agy=("1.5.27", "1040000001"))
    assert init["status"] == "completed", init
    fixed = "User-Agent: " + account_mod.AGY_CONSUMER_USER_AGENT.format(os_type="linux")
    assert calls[0][2] == fixed and calls[0][1] == {"metadata": {"ideType": "ANTIGRAVITY"}}, calls[0]


def test_init_leaves_token_refresh_to_agy():
    """Metadata reads report failures without exchanging the token themselves."""
    calls = []
    models = iter(((401, {"error": {"message": "expired"}}), (200, {"models": {"gemini-3-pro": {}}})))

    def google(proxy, url, header=None, body=None, **kwargs):
        if url == account_mod.GOOGLE_USERINFO:
            return 200, {"email": "pro@example.test"}
        calls.append(url.rsplit(":", 1)[-1])
        if url.endswith(":loadCodeAssist"):
            return 200, {"paidTier": {"id": "g1-pro-tier"}}
        if url.endswith(":onboardUser"):
            return 200, {"done": True, "response": {"cloudaicompanionProject": {"id": "proj-once"}}}
        if url.endswith(":fetchAvailableModels"):
            return next(models)
        return 200, {"groups": []}

    token = {"auth_method": "consumer", "token": {"access_token": ACCESS, "expiry": "2099-01-01T00:00:00Z"}}
    with (
        tempfile.TemporaryDirectory(prefix="gemini-refresh-once-") as tmp,
        patch.object(account_mod, "get_json", side_effect=google),
        patch.object(account_mod, "read_token", return_value=token),
        patch.object(account_mod, "_token_has_refresh", return_value=True),
        patch.object(account_mod, "_resolve_oauth_clients", return_value={"consumer": ("id", "secret")}),
        patch.object(account_mod, "_refresh_profile_token_locked", return_value=(token, {}, True)),
    ):
        account_mod.probe_oauth(PROXY, tmp, stage="init")
    assert calls.count("onboardUser") == 1, calls
    assert calls.count("fetchAvailableModels") == 1, calls


def test_gcp_and_tokens_without_auth_method_keep_the_hub_identity():
    """Only an explicit consumer login sends the AGY CLI identity; GCP, legacy tokens without
    auth_method and imports keep the dev request shape."""
    hub = "User-Agent: " + account_mod.build_hub_user_agent("linux")
    current = {"currentTier": {"id": "standard-tier"}, "cloudaicompanionProject": "old-proj"}
    for fields in (
        {"auth_method": "gcp", "is_gcp_tos": True},
        {"auth_method": "consumer", "is_gcp_tos": True},
        {"auth_method": "consumer", "unified": True, "is_gcp_tos": True},
        {"auth_method": "enterprise", "unified": True},
        {"auth_method": None},
    ):
        init, calls = run_unified_init(
            current, profile_fields=fields, agy=("1.6.0", "1046865824"), expect_consumer_track=False,
            token_name=account_mod.TOKEN_NAME_UNIFIED if fields.get("unified") else account_mod.TOKEN_NAME,
        )
        assert init["status"] == "completed" and init["project_id"] == "old-proj", (fields, init)
        load_body = calls[0][1]
        assert calls[0][2] == hub and load_body["metadata"]["ideName"] == "antigravity", fields
        assert all(ua == hub for _, _, ua in calls), fields

    seen = []

    def google(proxy, url, header=None, body=None, **kwargs):
        if url == account_mod.GOOGLE_USERINFO:
            return 200, {"email": "imported@example.test"}
        seen.append((url, next(h for h in header if h.startswith("User-Agent: ")), body))
        if url.endswith(":loadCodeAssist"):
            return 200, current
        return 200, {"models": {}} if url.endswith(":fetchAvailableModels") else {"groups": []}

    token = {"access_token": ACCESS, "expiry": "2099-01-01T00:00:00Z"}
    with patch.object(account_mod, "get_json", side_effect=google):
        for imported in (True, False):
            account_mod.probe_oauth_token(
                PROXY, {"token": token, "auth_method": "consumer"}, imported=imported
            )
    assert seen and all(ua == hub for _, ua, _ in seen)
    assert seen[0][2]["metadata"]["ideName"] == "antigravity"


def test_unified_empty_project_rechecks_before_failing():
    offered = {"allowedTiers": [{"id": "free-tier"}]}
    empty = {"done": True, "response": {"cloudaicompanionProject": {}}}
    init, _ = run_unified_init(offered, onboard=empty, reload={"cloudaicompanionProject": "proj-reloaded"})
    assert init["project_id"] == "proj-reloaded"
    init, _ = run_unified_init(
        offered, onboard=empty, reload={"cloudaicompanionProject": {}},
        profile_fields={"project_id": "unconfirmed-hint"},  # unified filename only
    )
    assert init["error_code"] == "gemini_onboarding_project_missing"
    assert "onboardUser" in init["error_message"] and "loadCodeAssist" in init["error_message"]
    init, _ = run_unified_init({"currentTier": {"id": "free-tier"}, "cloudaicompanionProject": "default-cli-project"})
    assert init["error_code"] == "gemini_onboarding_project_missing"
    assert "onboardUser" not in init["error_message"]
    init, _ = run_unified_init((422, {"error": {"message": "upstream failure"}}))
    assert init["error_code"] == "gemini_inference_failed" and init["error_message"] == "upstream failure"


def test_unified_operation_failure_is_terminal():
    offered = {"allowedTiers": [{"id": "free-tier"}]}
    pending = {"name": "operations/fixture", "done": False}
    reason = "GOOGLE_TOS_NOT_SUPPORTED_BY_CLIENT"
    error = {"code": 7, "message": ACCESS, "details": [{"reason": reason}]}
    init, _ = run_unified_init(offered, onboard=pending, polls=[{"done": True, "error": error}])
    assert init["upstream_reason"] == reason and init["error_code"] == "gemini_client_unsupported"
    assert "onboardUser" in init["error_message"]
    assert init["_account"]["email"] == "pro@example.test"
    init, calls = run_unified_init(offered, onboard=pending, polls=[(429, {})])
    assert init["error_code"] == "gemini_quota_exhausted" and len(calls) == 3
    init, calls = run_unified_init(offered, onboard=pending, polls=[pending] * 20)
    assert init["error_code"] == "gemini_inference_timeout" and len(calls) <= 22
    init, calls = run_unified_init(offered, onboard={"done": False, "name": "operations/../other"})
    assert init["error_code"] == "gemini_account_read_failed" and len(calls) == 2


def test_seat_unavailable_and_empty_models_fail_without_touching_credential():
    with tempfile.TemporaryDirectory(prefix="gemini-onb-") as tmp:
        directory = Path(tmp)
        with (
            patch.object(host_mod, "check_root_owned"),
            patch.object(host_mod, "profile_secrets", side_effect=fake_profile_secrets),
        ):
            host = make_host(directory, {ENV_ID: env_record(ENV_ID, 0)})
            with host.lock:
                host._onboarding_begin_locked(host.environments[ENV_ID], token_exchange="completed")
            with patch.object(host_mod, "read_account") as read:
                res = host.request(
                    "onboarding-step",
                    step_body(
                        "init",
                        seat={
                            "bound": False,
                            "error_code": "gemini_onboarding_seat_unavailable",
                            "error_message": "no seat",
                        },
                    ),
                )
                read.assert_not_called()
            assert res["onboarding"]["steps"]["init"]["error_code"] == "gemini_onboarding_seat_unavailable"
            assert host.environments[ENV_ID]["profile"] == PROFILE_A

            # Non-seat host/mount errors supplied by control plane must NOT be overwritten
            # with gemini_onboarding_seat_unavailable even in crag_subscription mode.
            host.request(
                "onboarding-reset",
                {"id": ENV_ID, "proxy_id": "px-1", "proxy_url": PROXY, "proxy_sha256": PROXY_SHA},
            )
            with patch.object(host_mod, "read_account") as read:
                res_perm = host.request(
                    "onboarding-step",
                    step_body(
                        "init",
                        seat={
                            "bound": False,
                            "error_code": "gemini_crag_host_dir_permission_denied",
                            "error_message": "host public license dir unreadable",
                        },
                    ),
                )
                read.assert_not_called()
            assert res_perm["onboarding"]["steps"]["init"]["error_code"] == "gemini_crag_host_dir_permission_denied"
            assert res_perm["onboarding"]["steps"]["init"]["error_message"] == "host public license dir unreadable"

            # Skip to probe_models via a successful init, then an empty model list.
            host.request(
                "onboarding-reset",
                {"id": ENV_ID, "proxy_id": "px-1", "proxy_url": PROXY, "proxy_sha256": PROXY_SHA},
            )
            with (
                patch.object(
                    host_mod,
                    "read_account",
                    return_value={"state": "ok", "project_id": "p", "checked_at": host_mod.now()},
                ),
                patch.object(host, "_write_onboarding_caches"),
            ):
                res = host.request("onboarding-step", step_body("init", seat={"bound": True}))
            assert res["onboarding"]["steps"]["init"]["seat_bound"] is True
            with patch.object(
                host, "pull_models", side_effect=host_mod.Failure(502, "gemini_models_empty")
            ):
                res = host.request("onboarding-step", step_body("probe_models"))
            probe = res["onboarding"]["steps"]["probe_models"]
            assert probe["status"] == "failed"
            assert probe["error_code"] == "gemini_models_empty"
            assert res["onboarding"]["status"] == "failed"
            assert host.environments[ENV_ID]["profile"] == PROFILE_A
            host.close()


def test_proxy_digest_is_mandatory_and_stale_results_are_discarded():
    with tempfile.TemporaryDirectory(prefix="gemini-onb-") as tmp:
        directory = Path(tmp)
        with (
            patch.object(host_mod, "check_root_owned"),
            patch.object(host_mod, "profile_secrets", side_effect=fake_profile_secrets),
        ):
            host = make_host(directory, {ENV_ID: env_record(ENV_ID, 0)})
            with host.lock:
                host._onboarding_begin_locked(host.environments[ENV_ID], token_exchange="completed")
            for bad in (
                {k: v for k, v in step_body("init").items() if k != "proxy_sha256"},
                {**step_body("init"), "proxy_sha256": "0" * 64},
                {**step_body("init"), "proxy_id": "px-other"},
            ):
                try:
                    host.request("onboarding-step", bad)
                    raise AssertionError("expected refusal")
                except host_mod.Failure as err:
                    assert err.status == 409, err.code
            assert host.environments[ENV_ID]["onboarding"]["steps"]["init"]["status"] == "pending"

            # The environment is re-authorized while init runs: the late result is discarded.
            def reauthorize_during(uid, proxy_url, method, **kwargs):
                with host.lock:
                    env = host.environments[ENV_ID]
                    host._onboarding_token_exchanged_locked(env)
                    env["profile"] = PROFILE_B
                return {"state": "ok", "project_id": "p", "checked_at": host_mod.now()}

            with (
                patch.object(host_mod, "read_account", side_effect=reauthorize_during),
                patch.object(host, "_write_onboarding_caches"),
            ):
                try:
                    host.request("onboarding-step", step_body("init"))
                    raise AssertionError("expected stale conflict")
                except host_mod.Failure as err:
                    assert err.code == "gemini_environment_conflict"
            ob = host.environments[ENV_ID]["onboarding"]
            assert ob["steps"]["init"]["status"] == "pending"
            assert ob["status"] == "pending"
            host.close()


def test_restart_marks_running_onboarding_interrupted():
    with tempfile.TemporaryDirectory(prefix="gemini-onb-") as tmp:
        directory = Path(tmp)
        running = {
            "attempt": "a" * 32,
            "status": "running",
            "current_step": "probe_models",
            "steps": {
                "token_exchange": {"status": "completed"},
                "init": {"status": "completed"},
                "probe_models": {"status": "running"},
                "smoke_chat": {"status": "pending"},
            },
        }
        with (
            patch.object(host_mod, "check_root_owned"),
            patch.object(host_mod, "profile_secrets", side_effect=fake_profile_secrets),
        ):
            host = make_host(directory, {ENV_ID: env_record(ENV_ID, 0, onboarding=running)})
            ob = host.environments[ENV_ID]["onboarding"]
            assert ob["status"] == "failed"
            assert ob["steps"]["probe_models"]["error_code"] == "gemini_onboarding_interrupted"
            view = host.view(host.environments[ENV_ID])["onboarding"]
            assert view["current_step"] == "probe_models"
            # Not stuck busy: a retry resumes at the interrupted step.
            res = host.request(
                "onboarding-reset",
                {"id": ENV_ID, "proxy_id": "px-1", "proxy_url": PROXY, "proxy_sha256": PROXY_SHA},
            )
            assert res["onboarding"]["current_step"] == "probe_models"
            host.close()


def test_closing_login_terminal_before_commit_fails_token_exchange_and_keeps_old_profile():
    with tempfile.TemporaryDirectory(prefix="gemini-onb-") as tmp:
        directory = Path(tmp)
        with (
            patch.object(host_mod, "check_root_owned"),
            patch.object(host_mod, "profile_secrets", side_effect=fake_profile_secrets),
            patch.object(host_mod, "Terminal") as term_cls,
        ):
            host = make_host(directory, {ENV_ID: env_record(ENV_ID, 0)})
            term = term_cls.return_value
            term.session_id = "e" * 32
            term.login = True
            term.login_committed = False
            with patch.object(host, "_schedule_warm_locked"):
                host._request(
                    "terminal-start",
                    {
                        "id": ENV_ID,
                        "session_id": "e" * 32,
                        "cols": 80,
                        "rows": 24,
                        "login": True,
                        "proxy_id": "px-1",
                        "proxy_url": PROXY,
                        "proxy_sha256": PROXY_SHA,
                    },
                )
                host._request("terminal-stop", {"id": ENV_ID, "session_id": "e" * 32})
            term.close.assert_called()
            ob = host.environments[ENV_ID]["onboarding"]
            assert ob["status"] == "failed"
            assert ob["steps"]["token_exchange"]["error_code"] == "gemini_onboarding_interrupted"
            assert host.environments[ENV_ID]["profile"] == PROFILE_A
            host.close()


class NativeFailure(Exception):
    def __init__(self, code, message=None, upstream_reason=None, validation_url=None):
        super().__init__(code)
        self.code = code
        self.message = message
        self.upstream_reason = upstream_reason
        self.validation_url = validation_url


def parse_sse(frames):
    text = []
    finished = False
    for frame in frames:
        for line in frame.split(b"\n"):
            if line.startswith(b"data: "):
                payload = json.loads(line[6:])
                for cand in payload["response"]["candidates"]:
                    for part in cand["content"]["parts"]:
                        text.append(part["text"])
                    finished = finished or cand.get("finishReason") == "STOP"
    joined = "".join(text)
    if not finished or not joined.strip():
        raise NativeFailure("gemini_inference_invalid_output")
    return {"state": "completed", "text": joined, "usage": {"total_tokens": 4}}


# Stands in for gemini_host_native (a root-owned trusted module on a real host).
FAKE_NATIVE = SimpleNamespace(NativeFailure=NativeFailure, MAX_SSE=1 << 20, parse_sse=parse_sse)


def expect_conflict(call):
    try:
        call()
    except host_mod.Failure as error:
        assert error.status == 409
        return error.code
    raise AssertionError("gated operation was accepted")


def test_admission_during_environment_save():
    cleared, reading = threading.Event(), threading.Event()

    class InterleavedEnvironment(dict):
        def clear(self):
            super().clear()
            cleared.set()
            assert reading.wait(2)
            # Give an unprotected reader time to observe the transient empty dict.
            time.sleep(0.05)

    with tempfile.TemporaryDirectory() as tmp, patch.object(host_mod, "check_root_owned"):
        host = make_host(Path(tmp), {ENV_ID: env_record(ENV_ID, 0)})
        env = InterleavedEnvironment(host.environments[ENV_ID])
        host.environments[ENV_ID] = env
        body = {"id": ENV_ID}
        assert host.request("infer-admit", body)["allowed"]
        with ThreadPoolExecutor(max_workers=1) as pool:
            saving = pool.submit(host.save_environment, env, dict(env, concurrency=2))
            assert cleared.wait(2)
            reading.set()
            assert host.request("infer-admit", body)["allowed"]
            saving.result(timeout=2)
        assert host.request("infer-admit", body)["allowed"]


def test_cleanup_resumes_oldest_first_and_rechecks_sessions():
    with tempfile.TemporaryDirectory() as tmp, patch.object(host_mod, "check_root_owned"):
        host = make_host(Path(tmp), {})
        clock = 100.0
        probes = []

        def worker(name, last_probe):
            session = Mock(_last_health_at=last_probe)
            session.is_severely_unhealthy.return_value = False

            def probe(timeout):
                nonlocal clock
                probes.append(name)
                clock += 0.3
                session._last_health_at = clock
                return {"ready": True}

            session.health.side_effect = probe
            return session

        host.native_sessions.update(
            newest=worker("newest", 4),
            replaced=worker("old", 2),
            busy=worker("busy", 3),
            oldest=worker("oldest", 1),
        )
        with host.lock, patch.object(host_mod.time, "monotonic", side_effect=lambda: clock):
            steps = host._cleanup_locked(deadline=clock + 0.25)
            assert probes == ["oldest"]
            host.native_sessions["replaced"] = worker("replacement", 0)
            host.active_infers["busy"] = {"request": {}}
            clock += 60  # The first worker is due again. Finish this round first.
            steps = host._cleanup_locked(steps, clock + 0.25)
            assert probes == ["oldest", "newest"]
            assert host._cleanup_locked(steps, clock + 0.25) is None


def test_admission_during_slow_cleanup():
    with tempfile.TemporaryDirectory() as tmp, patch.object(host_mod, "check_root_owned"):
        host = make_host(Path(tmp), {ENV_ID: env_record(ENV_ID, 0)})
        entered, release = threading.Event(), threading.Event()

        def slow_cleanup():
            entered.set()
            release.wait(2)

        with patch.object(host, "_cleanup_locked", side_effect=slow_cleanup):
            worker = threading.Thread(target=host.cleanup)
            worker.start()
            try:
                assert entered.wait(1)
                started = time.monotonic()
                assert host.request("infer-admit", {"id": ENV_ID})["allowed"]
                assert time.monotonic() - started < 0.5, "admission waited on cleanup I/O"
                host._maintenance_draining = True
                try:
                    host.request("infer-admit", {"id": ENV_ID})
                except host_mod.Failure as error:
                    assert error.code == "gemini_maintenance_draining"
                else:
                    raise AssertionError("draining host admitted inference")
            finally:
                release.set()
                worker.join(3)

        host._maintenance_draining = False
        entered.clear()
        release.clear()

        def block_payload(**kwargs):
            slow_cleanup()
            raise host_mod.Failure(409, "gemini_operation_busy")

        with patch.object(host, "ensure_payload", side_effect=block_payload):
            worker = threading.Thread(target=expect_conflict, args=(lambda: host.request("usage-probe", step_body("init")),))
            worker.start()
            try:
                assert entered.wait(1)
                started = time.monotonic()
                assert host.request("infer-admit", {"id": ENV_ID})["allowed"]
                assert time.monotonic() - started < 0.5, "admission waited on probe preparation"
            finally:
                release.set()
                worker.join(3)

        def during_disable(operation, body):
            assert expect_conflict(lambda: host.request("infer-admit", body)) == "gemini_operation_busy"

        with patch.object(host, "_locked_request", side_effect=during_disable):
            host.request("disable", {"id": ENV_ID})
        assert host.request("infer-admit", {"id": ENV_ID})["allowed"]


def test_live_gate_contract_and_attempt_exclusion():
    with (
        tempfile.TemporaryDirectory() as tmp,
        patch.object(host_mod, "check_root_owned"),
        patch.object(host_mod, "profile_secrets", side_effect=fake_profile_secrets),
    ):
        host = make_host(Path(tmp), {ENV_ID: env_record(ENV_ID, 0)})
        env = host.environments[ENV_ID]
        body = step_body("init", from_failed=False, model="gemini-3-pro", internal=True)
        with patch.object(host, "oauth_runtime_issue", return_value="gemini_sandbox_unavailable"):
            assert host.request("get", body)["oauth_runtime_issue"] == host.request("list", {})["oauth_runtime_issue"]
        login = dict(body, login=True, session_id="a" * 32, cols=80, rows=24)
        for digest in (None, "0" * 64):
            login["proxy_sha256"] = digest
            assert expect_conflict(lambda: host.request("terminal-start", login)) == "gemini_proxy_calibration_mismatch"
        assert host.request("infer-admit", body)["allowed"]
        ob = host._onboarding_begin_locked(env, token_exchange="completed")
        ob.update(status="completed", current_step=None)
        assert host.request("infer-admit", body)["allowed"]
        for status in ("running", "pending"):
            if status == "running":
                host._onboarding_begin_locked(env, token_exchange="running")
            else:
                host._onboarding_token_exchanged_locked(env)
                host.request("onboarding-reset", body)
            assert host.request("infer-admit", body)["allowed"]

        entered = threading.Event()
        release = threading.Event()

        def hold(*args):
            entered.set()
            assert release.wait(5)
            raise TypeError("fixture")

        from concurrent.futures import ThreadPoolExecutor
        with patch.object(host, "_onboarding_init", side_effect=hold), ThreadPoolExecutor(1) as pool:
            result = pool.submit(host.request, "onboarding-step", body)
            try:
                assert entered.wait(2) and host.running(ENV_ID)
                for op in ("disable", "proxy-bind", "authorize-rt", "onboarding-reset"):
                    expect_conflict(lambda: host.request(op, body))
                expect_conflict(lambda: host.request("terminal-start", login))
            finally:
                release.set()
            try:
                result.result(timeout=2)
            except TypeError:
                pass  # injected exception must leave a resumable failure
        assert not host.running(ENV_ID)
        assert env["onboarding"]["status"] == "failed"
        env["onboarding"]["status"] = "running"
        assert host.request("onboarding-reset", body)["onboarding"]["status"] == "pending"


def test_secret_vectors_at_rest_and_on_wire():
    with tempfile.TemporaryDirectory() as tmp, patch.object(host_mod, "check_root_owned"):
        host = make_host(Path(tmp), {ENV_ID: env_record(ENV_ID, 0)})
        env = host.environments[ENV_ID]
        host._onboarding_begin_locked(env, token_exchange="completed")
        for key in ("id_token", "access_token", "refresh_token", "code"):
            raw = json.dumps({key: "SENTINEL"})
            host._merge_onboarding_account_locked(env, {
                "email": PROXY, "principal_email": PROXY, "plan": raw, "region": raw,
                "project_id": ID_TOKEN, "error_message": raw, "plan_id": ACCESS,
                "validation_url": "https://accounts.google.com/check?%2563ode=SENTINEL",
                "appeal_url": "https://support.google.com/check?continue=SENTINEL",
            })
            host.save()
            for data in (host.request("onboarding-get", {"id": ENV_ID}), json.loads(host.state_file.read_text())):
                assert_no_secret(data)
                assert "SENTINEL" not in json.dumps(data)
            assert "SENTINEL" not in host_mod._onboarding_summary_value("reply_preview", raw)
        assert host_mod._safe_error_action_url("https://accounts.google.com/signin/continue?plt=abc&sarp=1")
        real_continue = (
            "https://accounts.google.com/signin/continue?sarp=1&scc=1"
            "&continue=https%3A%2F%2Fdevelopers.google.com%2Fgemini-code-assist%2Fauth%2Fauth_success_gemini"
            "&plt=AKgnsbt7_xyz-123"
        )
        assert host_mod._safe_error_action_url(real_continue) == real_continue
        nested_chooser = (
            "https://accounts.google.com/v3/signin/challenge/pwd?TL=abc&ifkv=def"
            "&continue=https%3A%2F%2Faccounts.google.com%2FAccountChooser%3Fcontinue%3Dhttps%253A%252F%252Fdevelopers.google.com%252Fgemini-code-assist%252Fauth%252Fauth_success_gemini"
        )
        assert host_mod._safe_error_action_url(nested_chooser) == nested_chooser
        for bad_url in (
            "https://accounts.google.com/signin/continue?continue=https%3A%2F%2Fevil.example%2Fphish",
            "https://accounts.google.com/signin/continue?plt=eyJabc.def.sig",
            "https://accounts.google.com/signin/continue?%2563ode=SENTINEL",
            "https://accounts.google.com/signin/continue?redirect_uri=https://evil.example",
            "https://accounts.google.com/v3/signin/continue?plt=AKgnsbu_123&code",
            "https://accounts.google.com/v3/signin/continue?plt=AKgnsbu_123&evil",
            "https://accounts.google.com/v3/signin/continue?plt=AKgnsbu_123&evil=",
        ):
            assert host_mod._safe_error_action_url(bad_url) is None
        bare_authuser = (
            "https://accounts.google.com/v3/signin/continue?plt=AKgnsbu_123"
            "&continue=https://developers.google.com/gemini-code-assist/auth/auth_success_gemini"
            "&sarp=1&scc=1&flowName=GlifWebSignIn&authuser"
        )
        assert host_mod._safe_error_action_url(bare_authuser) == bare_authuser
        encoded_nested_bare_authuser = (
            "https://accounts.google.com/signin/continue?sarp=1"
            "&continue=https%3A%2F%2Faccounts.google.com%2FAccountChooser%3Fcontinue%3Dhttps%253A%252F%252Fdevelopers.google.com%252Fgemini-code-assist%252Fauth%252Fauth_success_gemini%26authuser"
            "&plt=AKgnsbt7_xyz-123"
        )
        assert host_mod._safe_error_action_url(encoded_nested_bare_authuser) == encoded_nested_bare_authuser


def test_refresh_keeps_inventory_live_and_discards_stale_results():
    for change_binding, periodic in ((False, True), (True, True), (False, False), (True, False)):
        with (
            tempfile.TemporaryDirectory(prefix="gemini-refresh-") as tmp,
            patch.object(host_mod, "check_root_owned"),
        ):
            env = env_record(ENV_ID, 0, call_models=["gemini-3-flash"])
            host = make_host(Path(tmp), {ENV_ID: env})
            body = {
                "id": ENV_ID,
                "proxy_id": "px-1",
                "proxy_url": PROXY,
                "proxy_sha256": PROXY_SHA,
                "periodic": periodic,
            }
            probing, release = threading.Event(), threading.Event()

            def slow_probe(*args, **kwargs):
                probing.set()
                assert release.wait(5)
                return {"state": "ok", "checked_at": "2030-01-02T00:00:00Z"}

            with (
                patch.object(host_mod, "read_account", side_effect=slow_probe),
                patch.object(host, "_profile_token_state", return_value=(False, False)),
                ThreadPoolExecutor(max_workers=2) as pool,
            ):
                refresh = pool.submit(host.request, "refresh", body)
                try:
                    assert probing.wait(2)
                    view = pool.submit(host.request, "list", {}).result(timeout=1)
                    assert [e["id"] for e in view["environments"]] == [ENV_ID]
                    assert host.request("maintenance-status", {})["busy"]
                    assert expect_conflict(lambda: host.request("refresh", body)) == "gemini_operation_busy"
                    rebind = {**body, "previous_proxy_id": "px-1", "proxy_id": "px-2"}
                    assert expect_conflict(lambda: host.request("proxy-bind", rebind)) == "gemini_operation_busy"
                    assert host.request("token-refresh", body)["reason"] == "in_flight"
                    if change_binding:
                        with host.lock:
                            live = host.environments[ENV_ID]
                            live["auth_state"] = "disabled"
                            host.touch_environment(live)
                finally:
                    release.set()
                if change_binding:
                    assert expect_conflict(lambda: refresh.result(timeout=2)) == "gemini_environment_conflict"
                    assert live["auth_state"] == "disabled" and "account" not in live
                else:
                    assert refresh.result(timeout=2)["account"]["state"] == "ok"
            assert not host.request("maintenance-status", {})["busy"]


def test_periodic_model_pull_rechecks_binding_before_token_and_catalog_writes():
    entered, release = threading.Event(), threading.Event()

    def slow_models():
        entered.set()
        assert release.wait(5)
        return {"state": "completed", "models": ["gemini-3-flash"]}

    with (
        tempfile.TemporaryDirectory(prefix="gemini-models-") as tmp,
        patch.object(host_mod, "check_root_owned"),
        patch.object(host_mod, "profile_secrets", side_effect=fake_profile_secrets),
        patch.object(host_mod, "read_account", return_value={"state": "ok"}),
        patch.object(host_mod, "Headless") as headless,
        ThreadPoolExecutor(max_workers=2) as pool,
    ):
        host = make_host(Path(tmp), {ENV_ID: env_record(ENV_ID, 0)})
        body = {"id": ENV_ID, "proxy_id": "px-1", "proxy_url": PROXY, "periodic": True}
        headless.return_value.poll.side_effect = slow_models
        with patch.object(host, "_sync_profile_token") as sync:
            refresh = pool.submit(host.request, "refresh", body)
            try:
                assert entered.wait(2)
                listed = pool.submit(host.request, "list", {}).result(timeout=1)
                assert listed["environments"][0]["id"] == ENV_ID
                with host.lock:
                    host.touch_environment(host.environments[ENV_ID])
            finally:
                release.set()
            assert expect_conflict(lambda: refresh.result(timeout=2)) == "gemini_environment_conflict"
            sync.assert_not_called()
            headless.return_value.close.assert_called_once()
            assert "call_models" not in host.environments[ENV_ID]


def test_models_behind_a_hung_proxy_only_hold_up_their_own_account():
    entered, release = threading.Event(), threading.Event()

    def slow_models():
        entered.set()
        assert release.wait(5)
        return {"state": "completed", "models": ["gemini-3-flash"]}

    with (
        tempfile.TemporaryDirectory(prefix="gemini-models-") as tmp,
        patch.object(host_mod, "check_root_owned"),
        patch.object(host_mod, "profile_secrets", side_effect=fake_profile_secrets),
        patch.object(host_mod, "Headless") as headless,
        ThreadPoolExecutor(max_workers=2) as pool,
    ):
        host = make_host(Path(tmp), {ENV_ID: env_record(ENV_ID, 0)})
        body = {"id": ENV_ID, "proxy_id": "px-1", "proxy_url": PROXY}
        expect_conflict(lambda: host.request("models", {**body, "proxy_id": "px-other"}))
        headless.assert_not_called()
        headless.return_value.poll.side_effect = slow_models
        with patch.object(host, "_sync_profile_token", return_value=False):
            models = pool.submit(host.request, "models", body)
            try:
                assert entered.wait(2)
                listed = pool.submit(host.request, "list", {}).result(timeout=1)
                assert listed["environments"][0]["id"] == ENV_ID
                # The client may be rotating this account's token.
                for op in ("delete", "onboarding-reset", "models"):
                    assert expect_conflict(lambda: host.request(op, body)) == "gemini_operation_busy"
                assert host.request("maintenance-status", {})["busy"]
            finally:
                release.set()
            models.result(timeout=2)
        assert host.environments[ENV_ID]["call_models"] == ["gemini-3-flash"]
        assert not host._account_refreshing


def test_usage_timeout_persists_rotation_before_home_cleanup():
    with (
        tempfile.TemporaryDirectory(prefix="gemini-usage-") as tmp,
        tempfile.TemporaryDirectory() as home,
        patch.object(host_mod, "check_root_owned"),
    ):
        host = make_host(Path(tmp), {ENV_ID: env_record(ENV_ID, 0)})
        profile = Path(tmp) / ENV_ID / PROFILE_A / account_mod.TOKEN_DIR / host_mod.TOKEN_NAME
        child = Path(home) / account_mod.TOKEN_DIR / host_mod.TOKEN_NAME
        for path in (profile, child):
            path.parent.mkdir(parents=True)
        host_mod.private_json(profile, {"token": {"access_token": ACCESS, "refresh_token": REFRESH}})
        rotated = {"access_token": "synthetic-new", "refresh_token": "1//synthetic-rotated",
                   "expiry": "2100-01-01T00:00:00.456Z"}
        events = []

        def poll():
            host_mod.private_json(child, {"token": rotated})
            return {"state": "running"}

        def close():
            events.append("close")
            child.unlink()

        run = SimpleNamespace(directory=Path(home), poll=poll, close=close,
                              _kill_proc=lambda: events.append("stop"))

        # Use the fixture owner's uid for both profiles and keep real file validation and writes.
        def token_directory(path, *, host_uid):
            if path == run.directory:
                events.append("sync")
            return account_mod.token_directory(path)

        with (
            patch.object(host, "env_uid", return_value=os.getuid()),
            patch.object(host_mod, "token_directory", side_effect=token_directory),
            patch.object(host_mod.os, "fchown"),
            patch.object(host, "_start_usage_probe_run", return_value=run),
            patch.object(host_mod.time, "monotonic", side_effect=[1000.0, 1006.0]),
        ):
            try:
                host.request("usage-probe", {"id": ENV_ID, "proxy_url": PROXY, "timeout_ms": 5000})
            except host_mod.Failure as error:
                assert (error.status, error.code) == (504, "gemini_inference_timeout")
            else:
                raise AssertionError("usage timeout must return 504")
        assert events == ["stop", "sync", "close"], events
        assert json.loads(profile.read_bytes())["token"] == rotated
        account = json.loads(host.state_file.read_bytes())[ENV_ID]["account"]
        assert account["expires_at"] == rotated["expiry"]
        assert account["usage_probe_error"]["code"] == "gemini_inference_timeout"
        host.close()


def test_probe_due_workers_unlocked_does_not_hold_host_lock():
    with tempfile.TemporaryDirectory() as tmp, patch.object(host_mod, "check_root_owned"):
        host = make_host(Path(tmp), {ENV_ID: env_record(ENV_ID, 0)})
        entered, release = threading.Event(), threading.Event()
        lock_held_during_probe = []

        class SlowSession:
            def __init__(self):
                self._last_health_at = 0.0
                self._ever_ready = True
                self.closed = False

            def is_alive(self):
                return True

            def is_severely_unhealthy(self):
                return False

            def health(self, timeout=0.5):
                entered.set()
                # Host lock must NOT be held while health RPC I/O is in flight.
                t = threading.Thread(
                    target=lambda: lock_held_during_probe.append(
                        not host.lock.acquire(timeout=0.05)
                        or (host.lock.release() or False)
                    )
                )
                t.start()
                t.join(1)
                release.wait(2)
                self._last_health_at = time.monotonic()
                return {"ready": True}

            def close(self):
                self.closed = True

        host.native_sessions[ENV_ID] = SlowSession()
        worker = threading.Thread(target=host._probe_due_workers_unlocked)
        worker.start()
        try:
            assert entered.wait(1), "health probe did not start"
            acquired = host.lock.acquire(timeout=0.2)
            assert acquired, "host.lock was held during worker health probe"
            host.lock.release()
        finally:
            release.set()
            worker.join(3)
        assert lock_held_during_probe == [False], lock_held_during_probe
        # The background loop's locked slice leaves a due worker to the next unlocked pass.
        host.native_sessions[ENV_ID]._last_health_at = 0.0
        entered.clear()
        with host.lock, patch.object(host, "ensure_payload"):
            host._cleanup_locked(probe=False)
        assert not entered.is_set(), "a locked cleanup slice ran a health probe"
        host.close()


def test_list_builds_views_outside_host_lock():
    with tempfile.TemporaryDirectory() as tmp, patch.object(host_mod, "check_root_owned"):
        host = make_host(Path(tmp), {ENV_ID: env_record(ENV_ID, 0)})
        entered, release = threading.Event(), threading.Event()

        def slow_cred_health(_env):
            entered.set()
            release.wait(2)
            return {"present": True, "state": "fresh", "has_access": True, "has_refresh": True, "needs_refresh": False, "expires_at": None}

        with patch.object(host, "_profile_credential_health", side_effect=slow_cred_health):
            with ThreadPoolExecutor(max_workers=2) as pool:
                fut = pool.submit(host.request, "list", {})
                assert entered.wait(1), "list did not call _profile_credential_health"
                acquired = host.lock.acquire(timeout=0.2)
                assert acquired, "host.lock was held while list ran _profile_credential_health"
                host.lock.release()
                release.set()
                res = fut.result(timeout=2)
                assert len(res["environments"]) == 1
                assert res["environments"][0]["id"] == ENV_ID
        host.close()


def test_refresh_account_flushes_save_outside_host_lock():
    with tempfile.TemporaryDirectory() as tmp, patch.object(host_mod, "check_root_owned"):
        host = make_host(Path(tmp), {ENV_ID: env_record(ENV_ID, 0)})
        entered, release = threading.Event(), threading.Event()
        real_private_json = host_mod.private_json

        def slow_private_json(target, contents):
            if target == host.state_file:
                entered.set()
                release.wait(2)
            return real_private_json(target, contents)

        with (
            patch.object(host_mod, "private_json", side_effect=slow_private_json),
            patch.object(
                host_mod,
                "read_account",
                return_value={"state": "ok", "checked_at": host_mod.now(), "models": []},
            ),
            patch.object(host, "_profile_token_state", return_value=(False, False)),
        ):
            with ThreadPoolExecutor(max_workers=2) as pool:
                fut = pool.submit(host.refresh_account, host.environments[ENV_ID], PROXY)
                assert entered.wait(1), "refresh_account did not flush state_file"
                acquired = host.lock.acquire(timeout=0.2)
                assert acquired, "host.lock was held during private_json fsync in refresh_account"
                host.lock.release()
                release.set()
                view = fut.result(timeout=2)
                assert view["id"] == ENV_ID
        host.close()


class StateWrites:
    """Counts environments.json writes of one host; `failing` makes them hit a full disk."""

    def __init__(self, host):
        self.host = host
        self.count = 0
        self.lock_held = []
        self.failing = False
        self.real = host_mod.private_json

    def __call__(self, target, contents):
        if target == self.host.state_file:
            self.count += 1
            self.lock_held.append(self.host.lock._is_owned())
            if self.failing:
                raise OSError(28, "No space left on device")
        return self.real(target, contents)

    def saved(self):
        return json.loads(self.host.state_file.read_bytes())


@contextmanager
def probed_host():
    """A host whose usage probes answer at once with probe.pct, on a clock the test moves."""
    record = env_record(
        ENV_ID, 0, call_models=["gemini-3-flash"],
        account={"state": "ok", "models": [], "expires_at": "2100-01-01T00:00:00.000Z"},
    )
    with (
        tempfile.TemporaryDirectory(prefix="gh-", dir="/tmp") as tmp,
        patch.object(host_mod, "check_root_owned"),
    ):
        host = make_host(Path(tmp), {ENV_ID: record})
        clock = SimpleNamespace(now=0.0)
        host._state_clock = lambda: clock.now
        host._remember_runtime_proxy(host.environments[ENV_ID], PROXY)
        clock.now = 1000.0
        writes = StateWrites(host)

        def probe(pct, *, error=None):
            result = {"state": "completed", "parsed": {"groups": [{"id": "g", "pct": pct}]}}
            if error:
                result = {"state": "failed", "error": {"code": error}}
            run = SimpleNamespace(poll=lambda: result, close=lambda: None)
            with patch.object(host, "_start_usage_probe_run", return_value=run):
                try:
                    host.request("usage-probe", {"id": ENV_ID, "proxy_url": PROXY})
                except host_mod.Failure as failure:
                    assert failure.code == error
                else:
                    assert error is None

        def check_account(**fields):
            account = {"state": "ok", "checked_at": host_mod.now(), "models": [],
                       "expires_at": "2100-01-01T00:00:00.000Z", **fields}
            with (
                patch.object(host_mod, "read_account", return_value=account),
                patch.object(host, "_profile_token_state", return_value=(False, False)),
            ):
                host.refresh_account(host.environments[ENV_ID], PROXY, auto_pull_models=False)

        with (
            patch.object(host_mod, "private_json", side_effect=writes),
            patch.object(host, "operation_account", return_value=(0, None, None)),
            patch.object(host, "_sync_profile_token", return_value=True),
            patch.object(host, "_sync_live_runtime_token"),
            patch.object(host, "_profile_expiry_iso", return_value="2100-01-01T00:00:00.000Z"),
        ):
            yield SimpleNamespace(
                host=host, writes=writes, clock=clock, probe=probe, check_account=check_account
            )


def saved_pct(writes):
    return writes.saved()[ENV_ID]["account"]["usage_groups"][0]["pct"]


def test_probe_readings_share_one_state_write_per_interval():
    with probed_host() as f:
        f.probe(1)
        assert (f.writes.count, saved_pct(f.writes)) == (1, 1), "an idle host writes at once"
        f.check_account()
        assert f.writes.count == 1, "an account check with new readings only"
        for pct in range(2, 20):
            f.clock.now += 0.2
            f.probe(pct)
            f.probe(pct, error="gemini_location_unsupported")
        f.host._flush_deferred_state()
        assert (f.writes.count, saved_pct(f.writes)) == (1, 1)

        f.clock.now = 1005.0
        f.host._flush_deferred_state()
        assert f.writes.count == 2
        assert f.writes.saved() == f.host.environments
        account = f.writes.saved()[ENV_ID]["account"]
        assert account["usage_groups"][0]["pct"] == 19
        assert account["usage_probe_error"]["code"] == "gemini_location_unsupported"
        assert f.writes.lock_held[-1] is False, "the catch-up fsync ran under host.lock"

        f.clock.now += 60
        f.host._flush_deferred_state()
        assert f.writes.count == 2, "nothing was waiting"
        f.host.close()
        assert f.writes.count == 2


def test_strong_changes_are_written_at_once_and_carry_waiting_readings():
    with probed_host() as f:
        env = f.host.environments[ENV_ID]
        f.probe(1)
        f.probe(2)
        assert (f.writes.count, saved_pct(f.writes)) == (1, 1)
        f.host.save_environment(env, {**env, "max_concurrency": 3})
        assert (f.writes.count, saved_pct(f.writes)) == (2, 2)
        assert f.writes.saved()[ENV_ID]["max_concurrency"] == 3

        f.check_account(plan="Pro")
        assert (f.writes.count, f.writes.saved()[ENV_ID]["account"]["plan"]) == (3, "Pro")
        f.check_account(plan="Pro", state="reauth_required")
        assert f.writes.count == 4
        assert f.writes.saved()[ENV_ID]["account"]["state"] == "reauth_required"
        with patch.object(f.host, "_profile_expiry_iso", return_value="2100-02-02T00:00:00.000Z"):
            f.probe(3)
            assert f.writes.count == 5, "a rotated token's expiry"
            assert f.writes.saved()[ENV_ID]["account"]["expires_at"].startswith("2100-02-02")
            env["account"].pop("state")
            f.probe(4)
        assert (f.writes.count, f.writes.saved()[ENV_ID]["account"]["state"]) == (6, "ok")

        # Everything that waited was carried along.
        f.clock.now += 60
        f.host._flush_deferred_state()
        assert f.writes.count == 6
        f.host.close()


def test_close_writes_waiting_readings_even_when_a_child_does_not_stop():
    with probed_host() as f:
        f.probe(1)
        f.probe(2)
        assert saved_pct(f.writes) == 1

        def stuck():
            raise OSError("child does not stop")

        f.host.native_sessions[ENV_ID] = SimpleNamespace(close=stuck)
        try:
            f.host.close()
        except RuntimeError as error:
            assert str(error) == "Gemini child cleanup failed"
        else:
            raise AssertionError("the failed child cleanup must still be reported")
        assert saved_pct(f.writes) == 2


def test_failed_immediate_account_write_is_made_up_for_by_cleanup():
    with probed_host() as f:
        f.probe(1)
        f.writes.failing = True
        try:
            f.check_account(plan="Pro")
        except OSError:
            pass
        else:
            raise AssertionError("the failed write must still be reported")
        assert f.writes.count == 2
        assert "plan" not in f.writes.saved()[ENV_ID]["account"]
        f.writes.failing = False
        f.clock.now += 5
        f.host._flush_deferred_state()
        assert f.writes.count == 3, "cleanup did not know that a write is missing"
        assert f.writes.saved()[ENV_ID]["account"]["plan"] == "Pro"
        f.host.close()
        assert f.writes.count == 3


def test_service_survives_a_failed_catch_up_write_and_writes_later():
    with probed_host() as f:
        root = f.host.directory
        argv = ["gemini-host.py", "--gateway-group", "fixture", "--uid-base", "30000"]
        for name in ("state", "payload", "public-key", "egress", "socket"):
            path = {"state": root, "socket": root / "s.sock"}.get(name, root / name)
            argv += [f"--{name}", str(path)]
        problems = []

        def wait_for(condition, message):
            deadline = time.monotonic() + 10
            while not condition():
                assert time.monotonic() < deadline, message
                time.sleep(0.02)

        def drive():
            try:
                f.probe(1)
                f.probe(2)
                f.writes.failing = True
                for attempt in (2, 3):
                    f.clock.now += 5
                    wait_for(lambda: f.writes.count == attempt, "the cleanup loop did not try")
                    time.sleep(0.6)
                    assert f.writes.count == attempt, "a failed write was retried at once"
                assert saved_pct(f.writes) == 1
                f.writes.failing = False
                f.clock.now += 5
                wait_for(lambda: saved_pct(f.writes) == 2, "the write was not made up for")
            except BaseException as error:
                problems.append(error)
            finally:
                os.kill(os.getpid(), signal.SIGTERM)

        handlers = {number: signal.getsignal(number) for number in (signal.SIGTERM, signal.SIGINT)}
        driver = threading.Thread(target=drive)
        # Keep the signal harmless if main() has already left.
        signal.signal(signal.SIGTERM, lambda *_: None)
        umask = os.umask(0o077)
        try:
            with (
                patch.object(host_mod.sys, "argv", argv),
                patch.object(host_mod.os, "geteuid", return_value=0),
                patch.object(host_mod.os, "chown"),
                patch.object(host_mod.grp, "getgrnam", return_value=SimpleNamespace(gr_gid=0)),
                patch.object(host_mod, "Host", return_value=f.host),
                patch.object(host_mod, "remove_stale_socket"),
                patch.object(host_mod, "socket_identity", return_value="fixture"),
                patch.object(f.host, "_schedule_warm_locked"),
            ):
                driver.start()
                host_mod.main()
        finally:
            driver.join(30)
            os.umask(umask)
            for number, handler in handlers.items():
                signal.signal(number, handler)
        assert not problems, problems


if __name__ == "__main__":
    test_probe_readings_share_one_state_write_per_interval()
    test_strong_changes_are_written_at_once_and_carry_waiting_readings()
    test_close_writes_waiting_readings_even_when_a_child_does_not_stop()
    test_failed_immediate_account_write_is_made_up_for_by_cleanup()
    test_service_survives_a_failed_catch_up_write_and_writes_later()
    test_usage_timeout_persists_rotation_before_home_cleanup()
    test_refresh_keeps_inventory_live_and_discards_stale_results()
    test_periodic_model_pull_rechecks_binding_before_token_and_catalog_writes()
    test_models_behind_a_hung_proxy_only_hold_up_their_own_account()
    test_admission_during_environment_save()
    test_cleanup_resumes_oldest_first_and_rechecks_sessions()
    test_admission_during_slow_cleanup()
    test_probe_due_workers_unlocked_does_not_hold_host_lock()
    test_list_builds_views_outside_host_lock()
    test_refresh_account_flushes_save_outside_host_lock()
    test_live_gate_contract_and_attempt_exclusion()
    test_secret_vectors_at_rest_and_on_wire()
    test_login_flow_gates_then_runs_three_steps_and_releases()
    test_init_validation_required_keeps_credential_and_retry_resumes()
    test_windows_unified_consumer_eligibility_and_project_reads()
    test_unified_pro_polls_for_project_with_cli_metadata()
    test_client_terms_reason_fails_init_with_step_status_reason_and_identity()
    test_legacy_file_consumer_token_uses_installed_agy_identity_for_eligibility_only()
    test_init_never_activates_an_explicitly_refused_account()
    test_client_terms_diagnostic_lists_every_reason_and_the_actual_status()
    test_agy_build_undecodable_version_falls_back_and_unified_without_auth_method_stays_fixed()
    test_init_leaves_token_refresh_to_agy()
    test_gcp_and_tokens_without_auth_method_keep_the_hub_identity()
    test_unified_empty_project_rechecks_before_failing()
    test_unified_operation_failure_is_terminal()
    test_seat_unavailable_and_empty_models_fail_without_touching_credential()
    test_proxy_digest_is_mandatory_and_stale_results_are_discarded()
    test_restart_marks_running_onboarding_interrupted()
    test_closing_login_terminal_before_commit_fails_token_exchange_and_keeps_old_profile()
    print("gemini-host-onboarding: ALL PASS")
