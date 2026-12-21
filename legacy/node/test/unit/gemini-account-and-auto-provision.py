import hashlib
import json
import os
import tempfile
import threading
import time
from importlib.util import module_from_spec, spec_from_file_location
from pathlib import Path
from types import SimpleNamespace
from unittest.mock import Mock, patch

ROOT = Path(__file__).resolve().parents[4]


def load_module(name, relative_path):
    spec = spec_from_file_location(name, ROOT / relative_path)
    mod = module_from_spec(spec)
    spec.loader.exec_module(mod)
    return mod


account_mod = load_module("gemini_host_account_test", "scripts/gemini_host_account.py")
host_mod = load_module("gemini_host_auto_test", "scripts/gemini-host.py")

PROXY = "socks5h://fixture:private-proxy@192.0.2.11:1080"


def test_account_antigravity_ua_and_auto_onboard():
    calls = []
    load_count = 0

    def fake_get_json(proxy_url, url, header=None, body=None, *, timeout=6):
        nonlocal load_count
        calls.append((url, header, body))
        if url.endswith("/userinfo"):
            return 200, {"email": "fresh@example.test"}
        if url.endswith("loadCodeAssist"):
            load_count += 1
            assert isinstance(header, list)
            assert any(h.startswith("User-Agent: antigravity/hub/") for h in header)
            if load_count == 1:
                return 200, {
                    "allowedTiers": [
                        {"id": "free-tier", "name": "Google AI Standard", "isDefault": True}
                    ]
                }
            return 200, {
                "cloudaicompanionProject": "proj-onboarded-1",
                "currentTier": {"id": "free-tier", "name": "Google AI Standard"},
                "paidTier": {
                    "id": "g1-pro-tier",
                    "name": "Google AI Pro",
                    "availableCredits": [{"creditType": "GOOGLE_ONE_AI", "creditAmount": "1000"}],
                },
            }
        if url.endswith("onboardUser"):
            assert isinstance(header, list)
            assert any(h.startswith("User-Agent: antigravity/hub/") for h in header)
            assert body["tierId"] == "free-tier"
            return 200, {"done": True, "response": {"cloudaicompanionProject": {"id": "proj-onboarded-1"}}}
        if url.endswith("fetchAvailableModels"):
            assert url.startswith("https://daily-cloudcode-pa.googleapis.com/")
            assert body == {"project": "proj-onboarded-1"}
            return 200, {
                "models": {
                    "gemini-3-pro": {
                        "modelProvider": "MODEL_PROVIDER_GOOGLE",
                        "quotaInfo": {"remainingFraction": 0.8, "resetTime": "2030-01-01T00:00:00Z"},
                    },
                    "claude-sonnet-4-6-high": {
                        "modelProvider": "MODEL_PROVIDER_ANTHROPIC",
                        "quotaInfo": {"remainingFraction": 0.6, "resetTime": "2030-01-01T00:00:00Z"},
                    },
                    "gpt-oss-120b-medium": {
                        "modelProvider": "MODEL_PROVIDER_OPENAI",
                    },
                }
            }
        if url.endswith("retrieveUserQuotaSummary"):
            assert url.startswith("https://daily-cloudcode-pa.googleapis.com/")
            assert body == {"project": "proj-onboarded-1"}
            return 200, {
                "groups": [
                    {
                        "displayName": "Gemini Pro",
                        "buckets": [
                            {"bucketId": "gemini-5h", "window": "5h", "remainingFraction": 0.75}
                        ],
                    }
                ]
            }
        raise AssertionError(f"unexpected URL: {url}")

    with patch.object(account_mod, "get_json", side_effect=fake_get_json):
        result = account_mod.probe_oauth_token(
            PROXY,
            {"token": {"access_token": "ya29.fixture-access-token", "expiry": "2030-01-01T00:00:00Z"}},
        )
    assert result["state"] == "ok"
    assert result["email"] == "fresh@example.test"
    assert result["project_id"] == "proj-onboarded-1"
    assert result["plan"] == "Google AI Pro"
    assert result["plan_id"] == "g1-pro-tier"
    assert result["models"] == ["claude-sonnet-4-6-high", "gemini-3-pro", "gpt-oss-120b-medium"]
    assert result["model_catalog"] == [
        {"id": "claude-sonnet-4-6-high", "provider": "anthropic", "quota_group": "3p"},
        {"id": "gemini-3-pro", "provider": "google", "quota_group": "gemini"},
        {"id": "gpt-oss-120b-medium", "provider": "openai", "quota_group": "3p"},
    ]
    assert len(result["quotas"]) == 2
    assert len(result["quota_groups"]) == 1
    assert result["credits"] == [{"type": "GOOGLE_ONE_AI", "amount": "1000"}]
    assert any(url.endswith("onboardUser") for url, _, _ in calls)


def test_account_skips_onboard_when_validation_required():
    calls = []
    valid_url = "https://accounts.google.com/v3/signin/continue?plt=abc123&sarp=1"

    def fake_get_json(proxy_url, url, header=None, body=None, *, timeout=6):
        calls.append(url)
        if url.endswith("/userinfo"):
            return 200, {"email": "verify@example.test"}
        if url.endswith("loadCodeAssist"):
            return 200, {
                "allowedTiers": [{"id": "standard-tier", "isDefault": True}],
                "ineligibleTiers": [
                    {
                        "reasonCode": "VALIDATION_REQUIRED",
                        "tierId": "standard-tier",
                        "validationUrl": valid_url,
                    }
                ],
            }
        if url.endswith("fetchAvailableModels"):
            return 200, {"models": {"gemini-2.5-pro": {}}}
        raise AssertionError(f"unexpected URL: {url}")

    with patch.object(account_mod, "get_json", side_effect=fake_get_json):
        result = account_mod.probe_oauth_token(
            PROXY,
            {"token": {"access_token": "ya29.fixture-access-token", "expiry": "2030-01-01T00:00:00Z"}},
        )
    assert result["state"] == "ok"
    assert result["models"] == ["gemini-2.5-pro"]
    assert result["eligibility"] == "verification_required"
    assert result["validation_url"] == valid_url
    assert not any(url.endswith("onboardUser") for url in calls)
    assert account_mod.safe_google_validation_url("https://evil.example/phish") is None

    # Active paidTier / currentTier accounts must NOT be flagged by other ineligibleTiers entries.
    assert account_mod.parse_ineligibility(
        {
            "currentTier": {"id": "free-tier", "name": "Google AI Standard"},
            "ineligibleTiers": [
                {
                    "reasonCode": "VALIDATION_REQUIRED",
                    "tierId": "enterprise-tier",
                    "validationUrl": valid_url,
                }
            ],
        }
    ) == (None, None)


def test_realistic_login_settlement_hostname_and_headless_device_inheritance():
    # 1. Deterministic per-env hostname (never shared static "agy")
    h1 = host_mod.env_hostname({"id": "gemini-111111111111111111111111"})
    h2 = host_mod.env_hostname({"id": "gemini-222222222222222222222222"})
    assert h1 != "agy" and h2 != "agy" and h1 != h2
    assert h1 == host_mod.env_hostname({"id": "gemini-111111111111111111111111"})

    # 2. Terminal(login=True).login_ready() must NOT kill agy at T+0ms just because .config/antigravity exists!
    with tempfile.TemporaryDirectory(prefix="gemini-login-settle-") as tmp:
        root = Path(tmp)
        (root / "home" / ".config" / "antigravity").mkdir(parents=True)
        cache_dir = root / "home" / ".gemini" / "antigravity-cli" / "cache"
        cache_dir.mkdir(parents=True)

        terminal = host_mod.Terminal.__new__(host_mod.Terminal)
        terminal.directory = root
        terminal.uid = os.getuid()
        terminal.login = True
        terminal.login_committed = False
        terminal._token_seen_at = None
        terminal._eof = False
        terminal.credentials = ()
        terminal.alive = lambda: True

        clock = [100.0]
        with (
            patch.object(host_mod, "profile_secrets", return_value=("ya29.tok",)),
            patch.object(host_mod.time, "monotonic", side_effect=lambda: clock[0]),
        ):
            # Even though .config/antigravity exists, T+0s and T+1.5s must keep settling!
            assert terminal.login_ready() is False
            clock[0] = 101.5
            assert terminal.login_ready() is False
            # Once min settle elapsed AND default_project_id.txt is populated, finish cleanly!
            (cache_dir / "default_project_id.txt").write_text("proj-settled-1\n")
            clock[0] = 100.0 + host_mod.AUTH_MIN_SETTLE_SECONDS + 0.1
            assert terminal.login_ready() is True

        # Without default_project_id.txt, settle until full AUTH_SETTLE_SECONDS.
        (cache_dir / "default_project_id.txt").unlink()
        terminal._token_seen_at = None
        clock[0] = 200.0
        with (
            patch.object(host_mod, "profile_secrets", return_value=("ya29.tok",)),
            patch.object(host_mod.time, "monotonic", side_effect=lambda: clock[0]),
        ):
            assert terminal.login_ready() is False
            clock[0] = 200.0 + host_mod.AUTH_MIN_SETTLE_SECONDS + 0.5
            assert terminal.login_ready() is False
            clock[0] = 200.0 + host_mod.AUTH_SETTLE_SECONDS + 0.1
            assert terminal.login_ready() is True

    # 3. Headless.initialize_home() preserves profile's installation_id and cached project ID
    with tempfile.TemporaryDirectory(prefix="gemini-headless-dev-") as tmp:
        root = Path(tmp)
        env_id = "gemini-" + "c" * 24
        prof = "3" * 32
        src_cli = root / env_id / prof / "home" / ".gemini" / "antigravity-cli"
        (src_cli / "cache").mkdir(parents=True)
        (src_cli / "installation_id").write_text("11111111-2222-3333-4444-555555555555")
        (src_cli / "cache" / "default_project_id.txt").write_text("proj-cached-9")

        headless = host_mod.Headless.__new__(host_mod.Headless)
        headless.host = SimpleNamespace(directory=root)
        headless.environment = {"id": env_id, "profile": prof}
        headless.uid = os.getuid()
        headless.token_bytes = b'{"token":{"access_token":"ya29.test"}}'
        dst_home = root / "headless-run" / "home"
        dst_home.parent.mkdir(parents=True)
        with patch.object(host_mod.os, "chown"):
            headless.initialize_home(dst_home)
        dst_cli = dst_home / ".gemini" / "antigravity-cli"
        assert (dst_cli / "installation_id").read_text() == "11111111-2222-3333-4444-555555555555"
        assert (dst_cli / "cache" / "default_project_id.txt").read_text() == "proj-cached-9"
        assert (dst_cli / host_mod.TOKEN_NAME).read_bytes() == b'{"token":{"access_token":"ya29.test"}}'


def test_post_oauth_auto_pulls_models_and_refreshes_expired_token():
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

    with tempfile.TemporaryDirectory(prefix="gemini-auto-prov-") as temporary:
        directory = Path(temporary)
        env_id = "gemini-" + "a" * 24
        profile_a = "1" * 32
        profile_b = "2" * 32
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
        records = {
            env_id: {
                "id": env_id,
                "name": "OAuth Env",
                "proxy_id": "px-1",
                "auth_state": "reauth_required",
                "auth_method": "oauth",
                "profile": profile_a,
                "updated_at": "2026-01-01T00:00:00+00:00",
                "slot": 0,
            }
        }
        (directory / "environments.json").write_text(json.dumps(records))
        (directory / env_id / profile_a).mkdir(parents=True)
        (directory / env_id / profile_b).mkdir(parents=True)

        expired_token = json.dumps(
            {
                "token": {
                    "access_token": "ya29.expired",
                    "refresh_token": "1//valid-refresh",
                    "expiry": "2020-01-01T00:00:00Z",
                }
            }
        ).encode()
        fresh_token = json.dumps(
            {
                "token": {
                    "access_token": "ya29.refreshed",
                    "refresh_token": "1//valid-refresh",
                    "expiry": "2035-01-01T00:00:00Z",
                }
            }
        ).encode()

        token_state = {"bytes": expired_token}

        def fake_profile_secrets(profile, uid, *, include_raw=False):
            raw = token_state["bytes"]
            if include_raw:
                return (("ya29.token",), raw)
            return ("ya29.token",)

        def fake_read_account(uid, proxy_url, mode, **kwargs):
            if b"ya29.expired" in token_state["bytes"]:
                return {"state": "reauth_required", "checked_at": "2026-01-01T00:00:00+00:00"}
            return {
                "state": "ok",
                "email": "ok@example.test",
                "plan": "Google AI Pro",
                "project_id": "proj-1",
                "checked_at": "2026-01-01T00:00:01+00:00",
            }

        pull_calls = []

        def fake_pull_models(self_host, env, proxy_url, *, allow_reauth_probe=False):
            pull_calls.append((env["id"], allow_reauth_probe))
            token_state["bytes"] = fresh_token
            self_host.save_environment(
                env, {**env, "call_models": ["gemini-3-pro", "gemini-3-flash"], "updated_at": host_mod.now()}
            )
            return self_host.view(env)

        with (
            patch.object(host_mod, "check_root_owned"),
            patch.object(host_mod, "profile_secrets", side_effect=fake_profile_secrets),
            patch.object(host_mod, "read_account", side_effect=fake_read_account),
            patch.object(FixtureHost, "pull_models", new=fake_pull_models),
            patch.object(host_mod, "Terminal") as term_cls,
        ):
            host = FixtureHost(args)
            # 1. Refreshing an expired account in reauth_required with valid refresh_token auto-recovers via agy models
            refreshed = host.refresh_account(host.environments[env_id], PROXY)
            assert len(pull_calls) == 1
            assert pull_calls[0] == (env_id, True)
            assert refreshed["auth_state"] == "authorized"
            assert refreshed["models_discovered"] is True
            assert refreshed["models"] == ["gemini-3-pro", "gemini-3-flash"]
            assert refreshed["account"]["plan"] == "Google AI Pro"

            # 2. Completing a terminal OAuth login clears stale cooldowns and hands off to explicit
            #    onboarding (no silent background _schedule_provision_locked; onboarding-step drives init + probe_models).
            pull_calls.clear()
            host._provision_next_at = {env_id: time.monotonic() + 300.0}
            host._warm_backoff = {env_id: (3, time.monotonic() + 300.0)}
            session_id = "d" * 32
            term_inst = term_cls.return_value
            term_inst.attempt = profile_b
            term_inst.session_id = session_id
            term_inst.deadline = float("inf")
            term_inst.proxy_url = PROXY
            term_inst.login = True
            term_inst.login_committed = False
            term_inst.directory = directory / env_id / profile_b
            term_inst.directory.mkdir(parents=True, exist_ok=True)
            term_inst.relay.return_value = ""
            term_inst.login_ready.return_value = True
            with patch.object(host, "_schedule_warm_locked"):
                host._request(
                    "terminal-start",
                    {
                        "id": env_id,
                        "session_id": session_id,
                        "cols": 80,
                        "rows": 24,
                        "login": True,
                        "proxy_id": "px-1",
                        "proxy_url": PROXY,
                        "proxy_sha256": hashlib.sha256(PROXY.encode()).hexdigest(),
                    },
                )
                done = host._request("terminal-io", {"id": env_id, "session_id": session_id})
            assert done["login_complete"] is True
            assert env_id not in host._warm_backoff
            assert env_id not in host._provision_next_at
            assert host.environments[env_id]["auth_state"] == "authorized"
            assert done["environment"]["onboarding"]["status"] == "pending"
            assert done["environment"]["onboarding"]["current_step"] == "init"
            assert len(pull_calls) == 0, "gated login must not trigger silent background provisioning"
            host.close()


def test_unsupported_client_fallback_and_distinct_classification():
    # 1. Enriched metadata + automatic fallback User-Agent recovers when primary UA gets UNSUPPORTED_CLIENT.
    seen_uas = []
    seen_metadata = []

    def fake_recover(proxy_url, url, header=None, body=None, *, timeout=6):
        if url.endswith("/userinfo"):
            return 200, {"email": "recover@example.test"}
        if url.endswith("loadCodeAssist"):
            seen_metadata.append(body)
            ua = next((h for h in header if h.startswith("User-Agent: ")), "")
            seen_uas.append(ua)
            if len(seen_uas) == 1:
                return 200, {
                    "ineligibleTiers": [
                        {"reasonCode": "UNSUPPORTED_CLIENT", "reasonMessage": "Client not supported"}
                    ]
                }
            return 200, {
                "cloudaicompanionProject": "proj-fallback-ok",
                "currentTier": {"id": "free-tier", "name": "Google AI Standard"},
            }
        if url.endswith("fetchAvailableModels"):
            assert any(h == f"User-Agent: {account_mod.ANTIGRAVITY_FALLBACK_USER_AGENTS[0]}" for h in header)
            return 200, {"models": {"gemini-3-pro": {}}}
        if url.endswith("retrieveUserQuotaSummary"):
            return 200, {"groups": []}
        raise AssertionError(f"unexpected URL: {url}")

    with patch.object(account_mod, "get_json", side_effect=fake_recover):
        recovered = account_mod.probe_oauth_token(
            PROXY,
            {"token": {"access_token": "ya29.fixture-recover", "expiry": "2030-01-01T00:00:00Z"}},
        )
    assert len(seen_uas) == 2
    assert seen_metadata[0] == {
        "metadata": {
            "ideName": "antigravity",
            "ideType": "ANTIGRAVITY",
            "ideVersion": account_mod.ANTIGRAVITY_VERSION,
            "platform": "LINUX_AMD64",
            "pluginType": "GEMINI",
        }
    }
    assert recovered["state"] == "ok"
    assert recovered["project_id"] == "proj-fallback-ok"
    assert "eligibility" not in recovered

    # 1b. Falls back to daily-cloudcode-pa when cloudcode-pa rejects all UAs with UNSUPPORTED_CLIENT.
    daily_urls = []

    def fake_daily_recover(proxy_url, url, header=None, body=None, *, timeout=6):
        if url.endswith("/userinfo"):
            return 200, {"email": "daily@example.test"}
        if url.endswith("loadCodeAssist"):
            daily_urls.append(url)
            if url.startswith(account_mod.CODE_ASSIST_DAILY):
                return 200, {
                    "cloudaicompanionProject": "proj-daily-ok",
                    "currentTier": {"id": "free-tier", "name": "Google AI Standard"},
                }
            return 200, {
                "ineligibleTiers": [
                    {"reasonCode": "UNSUPPORTED_CLIENT", "reasonMessage": "Client not supported"}
                ]
            }
        if url.endswith("fetchAvailableModels"):
            return 200, {"models": {"gemini-3-pro": {}}}
        if url.endswith("retrieveUserQuotaSummary"):
            return 200, {"groups": []}
        raise AssertionError(f"unexpected URL: {url}")

    with patch.object(account_mod, "get_json", side_effect=fake_daily_recover):
        daily_ok = account_mod.probe_oauth_token(
            PROXY,
            {"token": {"access_token": "ya29.fixture-daily", "expiry": "2030-01-01T00:00:00Z"}},
        )
    assert any(u.startswith(account_mod.CODE_ASSIST_DAILY) for u in daily_urls)
    assert daily_ok["state"] == "ok"
    assert daily_ok["project_id"] == "proj-daily-ok"
    assert "eligibility" not in daily_ok

    # 1c. When loadCodeAssist reports UNSUPPORTED_CLIENT but fetchAvailableModels returns
    # runnable models, suppress false-positive client_unsupported blocking.
    def fake_models_override_client_unsupported(proxy_url, url, header=None, body=None, *, timeout=6):
        if url.endswith("/userinfo"):
            return 200, {"email": "models-ok@example.test"}
        if url.endswith("loadCodeAssist"):
            return 200, {
                "ineligibleTiers": [
                    {"reasonCode": "UNSUPPORTED_CLIENT", "reasonMessage": "Client not supported"}
                ]
            }
        if url.endswith("fetchAvailableModels"):
            return 200, {"models": {"gemini-3-pro": {}}}
        raise AssertionError(f"unexpected URL: {url}")

    with patch.object(account_mod, "get_json", side_effect=fake_models_override_client_unsupported):
        models_ok = account_mod.probe_oauth_token(
            PROXY,
            {"token": {"access_token": "ya29.fixture-models-ok", "expiry": "2030-01-01T00:00:00Z"}},
        )
    assert models_ok["state"] == "ok"
    assert models_ok["models"] == ["gemini-3-pro"]
    assert "eligibility" not in models_ok

    # 1d. UNSUPPORTED_CLIENT on an alternative tier does not prevent onboarding an allowed tier.
    assert (
        account_mod.select_onboard_tier(
            {
                "allowedTiers": [{"id": "free-tier", "isDefault": True}],
                "ineligibleTiers": [{"reasonCode": "UNSUPPORTED_CLIENT"}],
            }
        )
        == "free-tier"
    )

    # 2. If all client UAs receive UNSUPPORTED_CLIENT and no models are returned, report 'client_unsupported'.
    def fake_always_unsupported(proxy_url, url, header=None, body=None, *, timeout=6):
        if url.endswith("/userinfo"):
            return 200, {"email": "client-blocked@example.test"}
        if url.endswith("loadCodeAssist"):
            return 200, {
                "ineligibleTiers": [
                    {"reasonCode": "UNSUPPORTED_CLIENT", "reasonMessage": "Client not supported"}
                ]
            }
        if url.endswith("fetchAvailableModels"):
            return 200, {"models": {}}
        raise AssertionError(f"unexpected URL: {url}")

    with patch.object(account_mod, "get_json", side_effect=fake_always_unsupported):
        blocked = account_mod.probe_oauth_token(
            PROXY,
            {"token": {"access_token": "ya29.fixture-blocked", "expiry": "2030-01-01T00:00:00Z"}},
        )
    assert blocked["eligibility"] == "client_unsupported"

    # 3. Native EligibilityDiagnostic classifies UNSUPPORTED_CLIENT distinctly and treats it
    # as advisory for live ready sessions while still surfacing it on final failure.
    native_mod = load_module("gemini_host_native_test", "scripts/gemini_host_native.py")
    diag = native_mod.EligibilityDiagnostic.__new__(native_mod.EligibilityDiagnostic)
    diag.pending = bytearray()
    diag.discard_line = False
    diag.code = None
    diag.descriptor = None
    diag._lock = __import__("threading").Lock()
    diag._consume(
        b"W1126 13:18:02.000000 1234 server_oauth.go:42] Account ineligible: UNSUPPORTED_CLIENT\n"
    )
    assert diag.code == "gemini_client_unsupported"
    assert diag.poll(include_advisory=False) is None
    assert diag.poll(final=True) == "gemini_client_unsupported"
    assert host_mod.session_diagnostic(SimpleNamespace(native_diagnostic=diag)) is None
    assert (
        host_mod.session_diagnostic(
            SimpleNamespace(native_diagnostic=diag), final=True, include_advisory=True
        )
        == "gemini_client_unsupported"
    )
    diag.clear_advisory()
    assert diag.code is None

    # Blocking region diagnostic is never treated as advisory or cleared by clear_advisory().
    diag._consume(
        b"W1126 13:18:03.000000 1234 server_oauth.go:42] Account ineligible: You are not eligible for Antigravity, because it is not currently available in your location.\n"
    )
    assert diag.poll(include_advisory=False) == "gemini_location_unsupported"
    diag.clear_advisory()
    assert diag.code == "gemini_location_unsupported"


def test_refresh_token_import_exchanges_and_creates_standard_profile():
    # 0. Without configured runtime OAuth clients, refresh fails closed without network I/O.
    with (
        patch.dict(os.environ, {}, clear=True),
        patch.object(account_mod, "post_form_json", side_effect=AssertionError("must not call network")),
    ):
        unconfigured = account_mod.refresh_oauth_token(PROXY, "1//06UnconfiguredRefreshToken")
    assert unconfigured == {"state": "error", "error": "oauth_client_not_configured"}

    # 1. refresh_oauth_token uses configured consumer client first, then falls back to cloud client on client mismatch.
    fixture_oauth_env = {
        "KIN_GEMINI_OAUTH_CONSUMER_CLIENT_ID": "fixture-consumer-client-id",
        "KIN_GEMINI_OAUTH_CONSUMER_CLIENT_SECRET": "fixture-consumer-client-secret",
        "KIN_GEMINI_OAUTH_CLOUD_CLIENT_ID": "fixture-cloud-client-id",
        "KIN_GEMINI_OAUTH_CLOUD_CLIENT_SECRET": "fixture-cloud-client-secret",
    }
    seen_forms = []

    def fake_post_form_cloud_fallback(proxy_url, url, form_fields, *, timeout=10):
        assert proxy_url == PROXY
        assert url == account_mod.GOOGLE_OAUTH_TOKEN_URL
        seen_forms.append(dict(form_fields))
        if len(seen_forms) == 1:
            return 401, {"error": "unauthorized_client"}
        return 200, {
            "access_token": "ya29.exchanged-cloud",
            "expires_in": 3600,
            "token_type": "Bearer",
        }

    with (
        patch.dict(os.environ, fixture_oauth_env, clear=True),
        patch.object(account_mod, "post_form_json", side_effect=fake_post_form_cloud_fallback),
    ):
        res = account_mod.refresh_oauth_token(PROXY, "1//06FixtureCloudRefreshToken")
    assert len(seen_forms) == 2
    assert seen_forms[0]["client_id"] == "fixture-consumer-client-id"
    assert seen_forms[0]["client_secret"] == "fixture-consumer-client-secret"
    assert seen_forms[1]["client_id"] == "fixture-cloud-client-id"
    assert seen_forms[1]["client_secret"] == "fixture-cloud-client-secret"
    assert res["state"] == "ok"
    assert res["token_doc"]["auth_method"] == "gcp"
    assert res["token_doc"]["token"]["access_token"] == "ya29.exchanged-cloud"
    assert res["token_doc"]["token"]["refresh_token"] == "1//06FixtureCloudRefreshToken"

    # 2. probe_oauth_refresh_import must NOT silently degrade to access-only import when RT refresh fails.
    def fake_post_mismatch(proxy_url, url, form_fields, *, timeout=10):
        return 401, {"error": "unauthorized_client", "error_description": "Unauthorized client"}

    with (
        patch.dict(os.environ, fixture_oauth_env, clear=True),
        patch.object(account_mod, "post_form_json", side_effect=fake_post_mismatch),
    ):
        fb = account_mod.probe_oauth_refresh_import(
            PROXY,
            {
                "refresh_token": "1//06ThirdPartyClientRt",
                "access_token": "ya29.valid-short-lived",
                "expiry": int(time.time()) + 1800,
            },
        )
    assert "fallback_access_only" not in fb
    assert fb["account"]["state"] == "reauth_required"
    assert fb["error"] == "unauthorized_client"
    assert fb["account"]["error_code"] == "unauthorized_client"

    # 2b. Host read_account forwards allowlisted OAuth client env vars via stdin payload (never child environ).
    seen_subproc = {}

    def fake_run(cmd, *, input=None, check=False, timeout=None, capture_output=False, env=None):
        seen_subproc["payload"] = json.loads(input.decode("utf-8"))
        seen_subproc["env"] = dict(env or {})
        return SimpleNamespace(stdout=b'{"account":{"state":"ok"}}')

    with (
        patch.dict(os.environ, fixture_oauth_env, clear=True),
        patch.object(host_mod.subprocess, "run", side_effect=fake_run),
    ):
        host_mod.read_account(1000, PROXY, "oauth_refresh_import", oauth_token={"refresh_token": "1//06Test"})
    assert seen_subproc["payload"]["oauth_clients"] == fixture_oauth_env
    assert "KIN_GEMINI_OAUTH_CONSUMER_CLIENT_SECRET" not in seen_subproc["env"]

    # 3. Host create with bare refresh_token exchanges token, writes standard agy profile, and omits oauth_imported.
    class FixtureHost(host_mod.Host):
        def payload_config(self):
            return self.payload, True, self.public_key, None, "0.4.13"

        def payload_identity(self, source, public_key, digest):
            return digest

        def verify_payload(self, source, public_key, install=False):
            return "0.4.13"

        def recover_network(self, env_dir, slot):
            pass

        def oauth_runtime_issue(self):
            return None

    with tempfile.TemporaryDirectory(prefix="gemini-rt-import-") as temporary:
        directory = Path(temporary)
        args = SimpleNamespace(
            state=directory,
            uid_base=1000,
            payload=directory / "payload",
            payload_source=None,
            public_key=None,
            default_public_key=None,
            default_release_verifier=None,
            release_verifier=None,
            egress=None,
        )
        token_doc = {
            "token": {
                "access_token": "ya29.fresh-from-rt",
                "token_type": "Bearer",
                "refresh_token": "1//06BareImportedRt_abc123",
                "expiry": "2035-01-01T00:00:00Z",
            },
            "auth_method": "consumer",
        }

        def fake_read_account(uid, proxy_url, method, **kwargs):
            assert method == "oauth_refresh_import"
            assert kwargs["oauth_token"]["refresh_token"] == "1//06BareImportedRt_abc123"
            return {
                "account": {
                    "state": "ok",
                    "email": "imported@example.test",
                    "project_id": "proj-rt-1",
                    "plan": "Google AI Pro",
                    "models": ["gemini-3-pro"],
                    "checked_at": "2026-11-26T00:00:00+00:00",
                },
                "token_doc": token_doc,
            }

        with (
            patch.object(host_mod, "check_root_owned"),
            patch.object(host_mod, "read_account", side_effect=fake_read_account),
            patch.object(host_mod.os, "chown"),
        ):
            host = FixtureHost(args)
            view = host._request(
                "create",
                {
                    "name": "imported@example.test",
                    "proxy_id": "px-1",
                    "proxy_url": PROXY,
                    "auth_method": "oauth",
                    "oauth_account": {"refresh_token": "1//06BareImportedRt_abc123"},
                },
            )
            env_id = view["id"]
            env = host.environments[env_id]
            assert env["auth_state"] == "authorized"
            assert "oauth_imported" not in env
            assert "oauth_imported" not in view
            assert isinstance(env.get("profile"), str) and len(env["profile"]) == 32
            assert view["account"]["email"] == "imported@example.test"
            assert "1//06BareImportedRt_abc123" not in json.dumps(view)
            assert "ya29.fresh-from-rt" not in json.dumps(view)

            profile_cli = directory / env_id / env["profile"] / "home" / ".gemini" / "antigravity-cli"
            saved_token = json.loads((profile_cli / host_mod.TOKEN_NAME).read_text(encoding="utf-8"))
            assert saved_token == token_doc
            assert (profile_cli / "cache" / "default_project_id.txt").read_text(encoding="utf-8").strip() == "proj-rt-1"

            # Rejected refresh token raises 400 gemini_oauth_import_rejected
            with patch.object(
                host_mod,
                "read_account",
                return_value={"account": {"state": "reauth_required", "checked_at": "2026-11-26T00:00:00+00:00"}},
            ):
                try:
                    host._request(
                        "create",
                        {
                            "name": "bad-rt",
                            "proxy_id": "px-1",
                            "proxy_url": PROXY,
                            "auth_method": "oauth",
                            "oauth_account": {"refresh_token": "1//06RevokedRt_abc123"},
                        },
                    )
                    raise AssertionError("expected Failure")
                except host_mod.Failure as err:
                    assert err.status == 400
                    assert err.code == "gemini_oauth_import_rejected"

            # Missing OAuth client config maps to 503 gemini_oauth_client_not_configured (not misleading 502)
            with patch.object(
                host_mod,
                "read_account",
                return_value={
                    "account": {
                        "state": "error",
                        "error_code": "oauth_client_not_configured",
                        "checked_at": "2026-11-26T00:00:00+00:00",
                    },
                    "error": "oauth_client_not_configured",
                },
            ):
                try:
                    host._request(
                        "create",
                        {
                            "name": "missing-oauth-cfg",
                            "proxy_id": "px-1",
                            "proxy_url": PROXY,
                            "auth_method": "oauth",
                            "oauth_account": {"refresh_token": "1//06MissingCfgRt_abc123"},
                        },
                    )
                    raise AssertionError("expected Failure")
                except host_mod.Failure as err:
                    assert err.status == 503
                    assert err.code == "gemini_oauth_client_not_configured"


def _build_synthetic_elf64(rodata_bytes, text_bytes, *, text_va=0x401000, ro_va=0x402000):
    import struct

    shstr = b"\x00.text\x00.rodata\x00.shstrtab\x00"
    hdr_size = 64
    text_off = hdr_size
    ro_off = text_off + len(text_bytes)
    shstr_off = ro_off + len(rodata_bytes)
    shoff = shstr_off + len(shstr)

    e_ident = b"\x7fELF" + bytes([2, 1, 1]) + b"\x00" * 9
    elf_hdr = e_ident + struct.pack(
        "<HHIQQQIHHHHHH",
        2,  # ET_EXEC
        62,  # EM_X86_64
        1,  # EV_CURRENT
        text_va,
        0,
        shoff,
        0,
        hdr_size,
        0,
        0,
        64,  # e_shentsize
        4,  # e_shnum
        3,  # e_shstrndx
    )

    def shdr(name_off, sh_type, flags, addr, offset, size):
        return struct.pack("<IIQQQQIIQQ", name_off, sh_type, flags, addr, offset, size, 0, 0, 1, 0)

    sh_null = shdr(0, 0, 0, 0, 0, 0)
    sh_text = shdr(1, 1, 6, text_va, text_off, len(text_bytes))
    sh_ro = shdr(7, 1, 2, ro_va, ro_off, len(rodata_bytes))
    sh_str = shdr(15, 3, 0, 0, shstr_off, len(shstr))
    return elf_hdr + text_bytes + rodata_bytes + shstr + sh_null + sh_text + sh_ro + sh_str


def test_default_oauth_elf64_extraction_env_override_and_transport_redaction():
    import struct

    host_mod = load_module("gemini_host_oauth_defaults", "scripts/gemini-host.py")
    account_mod = load_module("gemini_account_oauth_defaults", "scripts/gemini_host_account.py")

    consumer_id = host_mod._AGY_DEFAULT_OAUTH_CLIENT_IDS["consumer"].encode("ascii")
    cloud_id = host_mod._AGY_DEFAULT_OAUTH_CLIENT_IDS["cloud"].encode("ascii")
    # Build synthetic 35-byte secrets at runtime (no real credentials in source) and pack
    # them contiguously in .rodata with NO NUL terminators, mirroring Go binary layout.
    syn_consumer_sec = ("GOCSPX-" + "A" * 28).encode("ascii")
    syn_cloud_sec = ("GOCSPX-" + "B" * 28).encode("ascii")
    syn_decoy_sec = ("GOCSPX-" + "C" * 28).encode("ascii")

    rodata = b"PREFIX" + consumer_id + syn_consumer_sec + b"ADJACENT_LITERAL" + cloud_id + syn_cloud_sec + b"TAIL" + syn_decoy_sec
    text_va = 0x401000
    ro_va = 0x402000

    def lea_rax(pos, target_off):
        disp = (ro_va + target_off) - (text_va + pos + 7)
        return b"\x48\x8d\x05" + struct.pack("<i", disp)

    text = bytearray()
    # Pair consumer ID + consumer secret closely
    text += lea_rax(len(text), rodata.index(consumer_id))
    text += lea_rax(len(text), rodata.index(syn_consumer_sec))
    text += b"\x90" * 512  # separate functions beyond 256-byte pairing window
    # Pair cloud ID + cloud secret closely
    text += lea_rax(len(text), rodata.index(cloud_id))
    text += lea_rax(len(text), rodata.index(syn_cloud_sec))
    text += b"\x90" * 512
    # Distant decoy secret alone (must never hijack consumer/cloud)
    text += lea_rax(len(text), rodata.index(syn_decoy_sec))

    elf_bytes = _build_synthetic_elf64(rodata, bytes(text), text_va=text_va, ro_va=ro_va)

    with tempfile.TemporaryDirectory(prefix="gemini-elf-oauth-") as tmpdir:
        fake_agy = Path(tmpdir) / "agy"
        fake_agy.write_bytes(elf_bytes)

        # 1. Empty env derives both consumer & cloud pairs cleanly from installed agy binary.
        with patch.dict(os.environ, {}, clear=True):
            resolved = host_mod._resolve_host_oauth_clients(agy_path=fake_agy)
        assert resolved == {
            "KIN_GEMINI_OAUTH_CONSUMER_CLIENT_ID": consumer_id.decode("ascii"),
            "KIN_GEMINI_OAUTH_CONSUMER_CLIENT_SECRET": syn_consumer_sec.decode("ascii"),
            "KIN_GEMINI_OAUTH_CLOUD_CLIENT_ID": cloud_id.decode("ascii"),
            "KIN_GEMINI_OAUTH_CLOUD_CLIENT_SECRET": syn_cloud_sec.decode("ascii"),
        }, resolved

        # 2. Explicit env client ID override MUST NOT pair with the derived agy secret.
        with patch.dict(
            os.environ,
            {"KIN_GEMINI_OAUTH_CONSUMER_CLIENT_ID": "custom-consumer-id"},
            clear=True,
        ):
            overridden = host_mod._resolve_host_oauth_clients(agy_path=fake_agy)
        assert overridden["KIN_GEMINI_OAUTH_CONSUMER_CLIENT_ID"] == "custom-consumer-id"
        assert "KIN_GEMINI_OAUTH_CONSUMER_CLIENT_SECRET" not in overridden
        assert overridden["KIN_GEMINI_OAUTH_CLOUD_CLIENT_ID"] == cloud_id.decode("ascii")
        assert overridden["KIN_GEMINI_OAUTH_CLOUD_CLIENT_SECRET"] == syn_cloud_sec.decode("ascii")

    # 3. probe_oauth_refresh_import preserves error_code='oauth_client_not_configured' when unconfigured.
    with patch.dict(os.environ, {}, clear=True):
        unconfigured = account_mod.probe_oauth_refresh_import(
            PROXY, {"refresh_token": "1//06UnconfiguredRt_xyz"}
        )
    assert unconfigured["error"] == "oauth_client_not_configured"
    assert unconfigured["account"]["error_code"] == "oauth_client_not_configured"

    # 4. post_form_json captures redacted curl transport error without leaking proxy password.
    secret_proxy = "http://alice:verysecretpw@192.0.2.55:8080"
    fake_curl_err = SimpleNamespace(
        returncode=56,
        stdout=b"",
        stderr=b"curl: (56) Proxy CONNECT aborted via http://alice:verysecretpw@192.0.2.55:8080",
    )
    with patch.object(account_mod.subprocess, "run", return_value=fake_curl_err):
        st, body = account_mod.post_form_json(
            secret_proxy, "https://oauth2.googleapis.com/token", {"grant_type": "refresh_token"}
        )
    assert st == 0
    assert "_transport_error" in body
    assert "verysecretpw" not in body["_transport_error"]
    assert "[redacted proxy URL]" in body["_transport_error"]


def test_real_account_identity_metadata_and_firebase_redaction():
    def fake_post_form(_proxy, _url, form, **_kw):
        return 200, {
            "access_token": "ya29.real_access_tok",
            "expires_in": 3600,
            "token_type": "Bearer",
        }

    def fake_get_json(_proxy, url, _headers=None, _body=None, **_kw):
        if "userinfo" in url:
            return 200, {"email": "principal@example.test"}
        if "loadCodeAssist" in url:
            return 200, {
                "currentTier": {"id": "g1-pro-tier", "name": "Google AI Pro"},
                "cloudaicompanionProject": "proj-real-1",
            }
        if "fetchAvailableModels" in url:
            return 200, {"models": {"gemini-3-pro": {"quotaInfo": {"remainingFraction": 1.0}}}}
        if "retrieveUserQuotaSummary" in url:
            return 200, {"groups": []}
        return 404, {}

    clients = {
        "KIN_GEMINI_OAUTH_CONSUMER_CLIENT_ID": "99999-consumer.apps.googleusercontent.com",
        "KIN_GEMINI_OAUTH_CONSUMER_CLIENT_SECRET": "sec-consumer",
    }
    with patch.object(account_mod, "post_form_json", side_effect=fake_post_form), patch.object(
        account_mod, "get_json", side_effect=fake_get_json
    ):
        res = account_mod.probe_oauth_refresh_import(
            PROXY,
            {
                "refresh_token": "1//06RealMetaRefresh_abc123",
                "is_gcp_tos": False,
                "firebase_id_token": "eyJhbGciOiJSUzI1NiJ9.real_firebase_tok.sig",
            },
            oauth_clients=clients,
        )
    tdoc = res["token_doc"]
    acc = res["account"]
    assert tdoc["oauth_client_id"] == "99999-consumer.apps.googleusercontent.com"
    assert tdoc["oauth_client_key"] == "consumer"
    assert tdoc["principal_email"] == "principal@example.test"
    assert tdoc["tos_accepted"] is True
    assert tdoc["is_gcp_tos"] is False
    assert tdoc["firebase_id_token"] == "eyJhbGciOiJSUzI1NiJ9.real_firebase_tok.sig"
    assert acc["principal_email"] == "principal@example.test"
    assert acc["oauth_client_id"] == "99999-consumer.apps.googleusercontent.com"
    assert acc["tos_accepted"] is True
    assert acc["is_gcp_tos"] is False
    assert acc["has_firebase_id_token"] is True
    assert "firebase_id_token" not in acc
    assert "real_firebase_tok" not in json.dumps(acc)
    # No paidTier in this loadCodeAssist answer, so the tier id comes from currentTier.
    assert acc["plan"] == "Google AI Pro"
    assert acc["plan_id"] == "g1-pro-tier"


def test_tier_id_keeps_only_well_formed_google_tier_ids():
    """The tier id is shown in the panel and used to label Ultra 20x vs 5x: reject anything odd."""
    assert account_mod.tier_id({"id": "g1-ultra-tier"}) == "g1-ultra-tier"
    assert account_mod.tier_id({"id": "g1-ultra-lite-tier"}) == "g1-ultra-lite-tier"
    assert account_mod.tier_id({"id": "a" * 64}) == "a" * 64
    for bad in (
        {"id": "a" * 65},
        {"id": "G1-ULTRA-TIER"},
        {"id": "g1-ultra-tier\n"},
        {"id": "g1-ultra-tier\nX-Injected: 1"},
        {"id": "g1 ultra"},
        {"id": "<script>alert(1)</script>"},
        {"id": ""},
        {"id": 123},
        {},
        "g1-ultra-tier",
        None,
    ):
        assert account_mod.tier_id(bad) is None, bad


def test_read_account_timeout_and_periodic_transient_tolerance():
    import subprocess as _sub

    # 1. read_account preserves structured timeout error_code / error_message / http_status
    # instead of swallowing TimeoutExpired into a bare {"state": "error"}.
    with patch.object(
        host_mod.subprocess,
        "run",
        side_effect=_sub.TimeoutExpired(cmd=["python3"], timeout=35),
    ):
        timed_out = host_mod.read_account(
            1000, PROXY, "oauth", profile=Path("/tmp/p"), timeout=host_mod.OAUTH_ACCOUNT_READ_TIMEOUT
        )
    assert timed_out["state"] == "error"
    assert timed_out["error_code"] == "gemini_inference_timeout"
    assert timed_out["http_status"] == 504
    assert "35s" in timed_out["error_message"]

    # 2. probe_oauth_token uses FETCH_MODELS_TIMEOUT (>= 15s) and caps loadCodeAssist fallbacks
    # by wall-clock budget so an unreachable proxy exits cleanly before subprocess timeout.
    seen_model_timeouts = []

    def fake_models_timeout_probe(_proxy, url, _headers=None, _body=None, *, timeout=10):
        if url.endswith("/userinfo"):
            return 200, {"email": "slow-models@example.test"}
        if url.endswith("loadCodeAssist"):
            return 200, {
                "cloudaicompanionProject": "proj-slow-1",
                "paidTier": {"id": "g1-ultra-tier", "name": "Google AI Ultra"},
            }
        if url.endswith("fetchAvailableModels"):
            seen_model_timeouts.append(timeout)
            return 200, {"models": {"gemini-4-neon": {}}}
        if url.endswith("retrieveUserQuotaSummary"):
            return 200, {"groups": []}
        raise AssertionError(f"unexpected URL: {url}")

    with patch.object(account_mod, "get_json", side_effect=fake_models_timeout_probe):
        ok_res = account_mod.probe_oauth_token(
            PROXY,
            {"token": {"access_token": "ya29.fixture-slow-models", "expiry": "2030-01-01T00:00:00Z"}},
        )
    assert ok_res["state"] == "ok"
    assert seen_model_timeouts == [account_mod.FETCH_MODELS_TIMEOUT]
    assert account_mod.FETCH_MODELS_TIMEOUT >= 15

    fallback_attempts = []
    mono_clock = {"t": 1000.0}

    def fake_monotonic():
        return mono_clock["t"]

    def fake_always_transport_timeout(_proxy, url, _headers=None, _body=None, *, timeout=10):
        if url.endswith("loadCodeAssist"):
            fallback_attempts.append(timeout)
            # First fallback consumes almost the entire fallback budget.
            if len(fallback_attempts) >= 2:
                mono_clock["t"] += account_mod.LOAD_ASSIST_FALLBACK_BUDGET_SECS
        return 0, {"_transport_error": "curl: (28) Operation timed out"}

    with (
        patch.object(account_mod.time, "monotonic", side_effect=fake_monotonic),
        patch.object(account_mod, "get_json", side_effect=fake_always_transport_timeout),
    ):
        bounded = account_mod.probe_oauth_token(
            PROXY,
            {"token": {"access_token": "ya29.fixture-bounded", "expiry": "2030-01-01T00:00:00Z"}},
        )
    assert bounded["state"] == "error"
    assert bounded["error_code"] == "gemini_proxy_error"
    assert "Operation timed out" in bounded["error_message"]
    assert len(fallback_attempts) == 2, f"expected fallback loop to stop when budget exhausted, got {fallback_attempts}"

    # 3. Host.refresh_account uses OAUTH_ACCOUNT_READ_TIMEOUT (>= 35s), tolerates a single
    # transient periodic timeout on a healthy account, transitions on consecutive failure,
    # resets streak on recovery, and surfaces errors immediately on manual refresh.
    class FixtureHost(host_mod.Host):
        def ensure_payload(self, legacy_install=False):
            return {"state": "installed", "mode": "legacy"}

        def recover_network(self, env_dir, slot):
            pass

        def oauth_runtime_issue(self):
            return None

    with tempfile.TemporaryDirectory(prefix="gemini-periodic-timeout-") as temporary:
        directory = Path(temporary)
        env_id = "gemini-" + "b" * 24
        profile_id = "3" * 32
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
        records = {
            env_id: {
                "id": env_id,
                "name": "gemini-5x-test",
                "proxy_id": "px-1",
                "auth_state": "authorized",
                "auth_method": "oauth",
                "profile": profile_id,
                "call_models": ["gemini-4-neon"],
                "account": {
                    "state": "ok",
                    "checked_at": "2030-01-01T00:00:00+00:00",
                    "email": "ok@example.test",
                    "plan": "Google AI Ultra",
                    "plan_id": "g1-ultra-tier",
                },
                "updated_at": "2030-01-01T00:00:00+00:00",
                "slot": 0,
            }
        }
        (directory / "environments.json").write_text(json.dumps(records))
        (directory / env_id / profile_id).mkdir(parents=True)

        observed_timeouts = []
        responses = iter(
            [
                # 1st periodic transient timeout -> tolerated, keeps state="ok"
                {
                    "state": "error",
                    "checked_at": "2030-01-01T00:05:00+00:00",
                    "error_code": "gemini_inference_timeout",
                    "error_message": "账号状态检查超时 (35s)，代理或 Google 上游响应缓慢",
                    "http_status": 504,
                },
                # 2nd consecutive periodic transient timeout -> transitions to error with details
                {
                    "state": "error",
                    "checked_at": "2030-01-01T00:10:00+00:00",
                    "error_code": "gemini_inference_timeout",
                    "error_message": "账号状态检查超时 (35s)，代理或 Google 上游响应缓慢",
                    "http_status": 504,
                },
                # Recovery -> resets streak and restores state="ok"
                {
                    "state": "ok",
                    "checked_at": "2030-01-01T00:15:00+00:00",
                    "email": "ok@example.test",
                    "plan": "Google AI Ultra",
                    "plan_id": "g1-ultra-tier",
                },
                # Another single periodic transient timeout -> tolerated again after streak reset
                {
                    "state": "error",
                    "checked_at": "2030-01-01T00:20:00+00:00",
                    "error_code": "gemini_inference_timeout",
                    "error_message": "账号状态检查超时 (35s)，代理或 Google 上游响应缓慢",
                    "http_status": 504,
                },
                # Manual refresh (periodic=False) -> surfaces error immediately
                {
                    "state": "error",
                    "checked_at": "2030-01-01T00:21:00+00:00",
                    "error_code": "gemini_inference_timeout",
                    "error_message": "账号状态检查超时 (35s)，代理或 Google 上游响应缓慢",
                    "http_status": 504,
                },
            ]
        )

        def fake_read(uid, proxy_url, method, **kwargs):
            observed_timeouts.append(kwargs.get("timeout"))
            return next(responses)

        with (
            patch.object(host_mod, "check_root_owned"),
            patch.object(FixtureHost, "_profile_token_state", return_value=(True, False)),
            patch.object(host_mod, "read_account", side_effect=fake_read),
        ):
            host = FixtureHost(args)
            env = host.environments[env_id]

            r1 = host.refresh_account(env, PROXY, auto_pull_models=False, periodic=True)
            assert r1["account"]["state"] == "ok", "1st transient periodic timeout must not flip healthy account to error"
            assert r1["account"]["data_at"] == "2030-01-01T00:00:00+00:00"
            assert r1["account"]["checked_at"] == "2030-01-01T00:05:00+00:00"

            r2 = host.refresh_account(env, PROXY, auto_pull_models=False, periodic=True)
            assert r2["account"]["state"] == "error", "2nd consecutive periodic timeout must transition to error"
            assert r2["account"]["error_code"] == "gemini_inference_timeout"
            assert r2["account"]["http_status"] == 504
            assert "35s" in r2["account"]["error_message"]

            r3 = host.refresh_account(env, PROXY, auto_pull_models=False, periodic=True)
            assert r3["account"]["state"] == "ok"

            r4 = host.refresh_account(env, PROXY, auto_pull_models=False, periodic=True)
            assert r4["account"]["state"] == "ok", "streak must have reset after recovery"

            r5 = host.refresh_account(env, PROXY, auto_pull_models=False, periodic=False)
            assert r5["account"]["state"] == "error", "manual refresh must surface timeout immediately"
            assert r5["account"]["error_code"] == "gemini_inference_timeout"

        assert all(t == host_mod.OAUTH_ACCOUNT_READ_TIMEOUT for t in observed_timeouts), observed_timeouts
        assert host_mod.OAUTH_ACCOUNT_READ_TIMEOUT >= 35


def test_contract_a_oauth_refresh_classification_pre_refresh_debounce_and_enable():
    # 1. BLOCKING_ACCOUNT_ELIGIBILITIES unified to {'verification_required', 'ineligible'}
    assert host_mod.BLOCKING_ACCOUNT_ELIGIBILITIES == frozenset(
        {"verification_required", "ineligible"}
    )

    fixture_clients = {
        "KIN_GEMINI_OAUTH_CONSUMER_CLIENT_ID": "cid-consumer",
        "KIN_GEMINI_OAUTH_CONSUMER_CLIENT_SECRET": "csec-consumer",
    }

    # 2. refresh_oauth_token error_kind classification:
    #    - 403 / 502 / unknown 400 -> transient error (never reauth_required)
    #    - 401 unauthorized_client -> oauth_client_mismatch error (never reauth_required)
    #    - 400 invalid_grant -> grant_revoked reauth_required
    for status, payload, exp_state, exp_kind in (
        (403, {"error": "access_denied"}, "error", "transient"),
        (502, {"_transport_error": "bad gateway"}, "error", "transient"),
        (400, {}, "error", "transient"),
        (401, {"error": "unauthorized_client"}, "error", "oauth_client_mismatch"),
        (400, {"error": "invalid_grant", "error_description": "Token has been expired or revoked."}, "reauth_required", "grant_revoked"),
    ):
        with patch.object(account_mod, "post_form_json", return_value=(status, payload)):
            r = account_mod.refresh_oauth_token(
                PROXY, "1//06ContractAToken", oauth_clients=fixture_clients
            )
            assert r["state"] == exp_state, (status, payload, r)
            assert r.get("error_kind") == exp_kind, (status, payload, r)

    # 2b. Primary client invalid_grant must NOT be masked by a fallback client's unauthorized_client / invalid_client
    multi_clients = {
        **fixture_clients,
        "KIN_GEMINI_OAUTH_CLOUD_CLIENT_ID": "cid-cloud",
        "KIN_GEMINI_OAUTH_CLOUD_CLIENT_SECRET": "csec-cloud",
    }
    for second_status, second_payload in (
        (401, {"error": "unauthorized_client", "error_description": "Unauthorized"}),
        (400, {"error": "invalid_client", "error_description": "The OAuth client was not found."}),
        (502, {"_transport_error": "proxy reset"}),
    ):
        with patch.object(
            account_mod,
            "post_form_json",
            side_effect=[
                (400, {"error": "invalid_grant", "error_description": "Token has been expired or revoked."}),
                (second_status, second_payload),
            ],
        ):
            r = account_mod.refresh_oauth_token(
                PROXY,
                "1//06RevokedPrimaryToken",
                oauth_client_id="cid-consumer",
                oauth_clients=multi_clients,
            )
            assert r["state"] == "reauth_required", (second_status, second_payload, r)
            assert r.get("error_kind") == "grant_revoked", r
            assert r.get("error") == "invalid_grant", r
            assert r.get("http_status") == 400, r
            assert "expired or revoked" in (r.get("error_message") or ""), r

    # 2b'. ... including when the fallback client is merely rate limited: the owner's verdict stands.
    with (
        patch.object(account_mod, "OAUTH_REFRESH_429_BACKOFF_SECS", 0),
        patch.object(
            account_mod,
            "post_form_json",
            side_effect=[
                (400, {"error": "invalid_grant", "error_description": "Token has been expired or revoked."}),
                (429, {"error": "rate_limit_exceeded"}),
                (429, {"error": "rate_limit_exceeded"}),
            ],
        ),
    ):
        r = account_mod.refresh_oauth_token(
            PROXY,
            "1//06RevokedThenRateLimited",
            oauth_client_id="cid-consumer",
            oauth_clients=multi_clients,
        )
        assert r["state"] == "reauth_required" and r.get("error_kind") == "grant_revoked", r

    # 2c. Primary invalid_grant still allows fallback 200 recovery if another client genuinely owns the RT
    with patch.object(
        account_mod,
        "post_form_json",
        side_effect=[
            (400, {"error": "invalid_grant", "error_description": "Token has been expired or revoked."}),
            (200, {"access_token": "ya29.recovered-fallback", "expires_in": 3600, "token_type": "Bearer"}),
        ],
    ):
        r_ok = account_mod.refresh_oauth_token(
            PROXY,
            "1//06FallbackValidToken",
            oauth_client_id="cid-consumer",
            oauth_clients=multi_clients,
        )
        assert r_ok["state"] == "ok", r_ok
        assert r_ok["token_doc"]["token"]["access_token"] == "ya29.recovered-fallback"

    # 2d. Only the client that minted the token (the recorded oauth_client_id) is authoritative. With no
    #     recorded owner, the first client's invalid_grant is just "not this client's token" (the reason the
    #     fallback exists), so a later transient failure or client mismatch must keep its own classification
    #     instead of being rewritten into a revoked grant.
    revoked_reply = (400, {"error": "invalid_grant", "error_description": "Bad Request"})
    for second_replies, exp_state, exp_kind in (
        ([(502, {"_transport_error": "proxy reset"})], "error", "transient"),
        ([(429, {"error": "rate_limit_exceeded"}), (429, {"error": "rate_limit_exceeded"})], "error", "rate_limited"),
        ([(401, {"error": "unauthorized_client", "error_description": "Unauthorized"})], "error", "oauth_client_mismatch"),
    ):
        with (
            patch.object(account_mod, "OAUTH_REFRESH_429_BACKOFF_SECS", 0),
            patch.object(account_mod, "post_form_json", side_effect=[revoked_reply, *second_replies]),
        ):
            r = account_mod.refresh_oauth_token(PROXY, "1//06UnhintedToken", oauth_clients=multi_clients)
            assert r["state"] == exp_state, (second_replies, r)
            assert r.get("error_kind") == exp_kind, (second_replies, r)
    # ... and a recorded owner that is not the first client tried never makes a later client's invalid_grant sticky.
    with (
        patch.object(account_mod, "OAUTH_REFRESH_INVALID_GRANT_BACKOFF_SECS", 0),
        patch.object(
            account_mod,
            "post_form_json",
            side_effect=[
                (401, {"error": "unauthorized_client", "error_description": "Unauthorized"}),
                revoked_reply,
                (502, {"_transport_error": "proxy reset"}),
            ],
        ),
    ):
        r = account_mod.refresh_oauth_token(
            PROXY,
            "1//06OwnerFirstToken",
            oauth_client_id="cid-cloud",
            oauth_clients={
                **multi_clients,
                "KIN_GEMINI_OAUTH_ENTERPRISE_CLIENT_ID": "cid-enterprise",
                "KIN_GEMINI_OAUTH_ENTERPRISE_CLIENT_SECRET": "csec-enterprise",
            },
        )
        assert r["state"] == "error" and r.get("error_kind") == "transient", r

    # 3. probe_oauth with expired AT and transient refresh failure returns error (never calls probe_oauth_token with expired AT -> false 401)
    with tempfile.TemporaryDirectory(prefix="gemini-contract-a-") as tmp:
        profile = Path(tmp) / "p1"
        cli = profile / "home" / ".gemini" / "antigravity-cli"
        cli.mkdir(parents=True)
        expired_doc = {
            "token": {
                "access_token": "ya29.expired-at",
                "refresh_token": "1//06ExpiredRefreshToken",
                "expiry": "2020-01-01T00:00:00Z",
            }
        }
        token_file = cli / "antigravity-oauth-token"
        token_file.write_text(json.dumps(expired_doc), encoding="utf-8")
        os.chmod(token_file, 0o600)

        with (
            patch.object(account_mod, "post_form_json", return_value=(502, {"_transport_error": "proxy reset"})),
            patch.object(account_mod, "probe_oauth_token", side_effect=AssertionError("must not probe expired AT after transient refresh error")),
        ):
            res = account_mod.probe_oauth(PROXY, str(profile), oauth_clients=fixture_clients)
            assert res["state"] == "error", res
            assert res["error_code"] == "gemini_proxy_error"

        # 3b. refresh_profile_oauth_token refreshes expiring AT and writes back atomically
        with patch.object(
            account_mod,
            "post_form_json",
            return_value=(200, {"access_token": "ya29.pre-refreshed", "expires_in": 3600, "token_type": "Bearer"}),
        ):
            ref = account_mod.refresh_profile_oauth_token(
                PROXY, str(profile), oauth_clients=fixture_clients, skew_seconds=600
            )
            assert ref["state"] == "ok" and ref["refreshed"] is True, ref
            assert isinstance(ref.get("expires_at"), int)
            saved_doc = json.loads(token_file.read_text(encoding="utf-8"))
            assert saved_doc["token"]["access_token"] == "ya29.pre-refreshed"

    # 4. Host refresh_account: 500ms 2nd-confirm recovers + periodic debounce + call_models preserved + token-refresh + idempotent enable
    class ContractAFixtureHost(host_mod.Host):
        def ensure_payload(self, legacy_install=False):
            return {"state": "installed", "mode": "legacy"}

        def recover_network(self, env_dir, slot):
            pass

        def oauth_runtime_issue(self):
            return None

    with tempfile.TemporaryDirectory(prefix="gemini-host-contract-a-") as tmp:
        directory = Path(tmp)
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
        env_id = "gemini-" + "c" * 24
        profile_id = "4" * 32
        env_dir = directory / env_id
        prof_dir = env_dir / profile_id
        cli_dir = prof_dir / "home" / ".gemini" / "antigravity-cli"
        cli_dir.mkdir(parents=True)
        tok_path = cli_dir / "antigravity-oauth-token"
        tok_path.write_text(
            json.dumps(
                {
                    "token": {
                        "access_token": "ya29.initial",
                        "refresh_token": "1//06ValidRefreshToken",
                        "expiry": "2030-01-01T00:05:00Z",
                    }
                }
            ),
            encoding="utf-8",
        )
        os.chmod(tok_path, 0o600)
        records = {
            env_id: {
                "id": env_id,
                "name": "contract-a-env",
                "proxy_id": "px-1",
                "auth_state": "authorized",
                "auth_method": "oauth",
                "profile": profile_id,
                "call_models": ["gemini-4-neon"],
                "account": {
                    "state": "ok",
                    "checked_at": "2030-01-01T00:00:00+00:00",
                    "email": "a@example.test",
                },
                "updated_at": "2030-01-01T00:00:00+00:00",
                "slot": 0,
            }
        }
        (directory / "environments.json").write_text(json.dumps(records))

        with (
            patch.object(host_mod, "check_root_owned"),
            patch.object(host_mod, "REAUTH_CONFIRM_DELAY_SECS", 0),
            patch.object(ContractAFixtureHost, "_profile_token_state", return_value=(True, False)),
            patch.object(
                ContractAFixtureHost,
                "_profile_credential_health",
                return_value={"present": True, "state": "fresh", "has_access": True, "has_refresh": True, "needs_refresh": False, "expires_at": None},
            ),
        ):
            host = ContractAFixtureHost(args)
            env = host.environments[env_id]

            # 4a. 1st periodic grant_revoked (even after 2nd confirm) is debounced to state="error" while keeping auth_state="authorized"
            revoked_res = {
                "state": "reauth_required",
                "error_kind": "grant_revoked",
                "error_code": "gemini_oauth_required",
                "http_status": 401,
                "checked_at": "2030-01-01T00:05:00+00:00",
            }
            with patch.object(host_mod, "read_account", side_effect=[revoked_res, revoked_res]):
                first = host.refresh_account(env, PROXY, auto_pull_models=False, periodic=True)
                assert first["auth_state"] == "authorized"
                assert first["account"]["state"] == "error"
                assert host.environments[env_id]["call_models"] == ["gemini-4-neon"]

            # 4b. 2nd consecutive periodic grant_revoked transitions to reauth_required AND preserves call_models
            with patch.object(host_mod, "read_account", side_effect=[revoked_res, revoked_res]):
                second = host.refresh_account(env, PROXY, auto_pull_models=False, periodic=True)
                assert second["auth_state"] == "reauth_required"
                assert host.environments[env_id]["call_models"] == ["gemini-4-neon"]

            # 4c. token-refresh updates expires_at without touching checked_at or call_models and recovers reauth_required
            prev_checked = host.environments[env_id]["account"]["checked_at"]
            with patch.object(
                host_mod,
                "read_account",
                return_value={"state": "ok", "refreshed": True, "skipped": False, "expires_at": 1999999999000},
            ):
                tref = host.request(
                    "token-refresh",
                    {"id": env_id, "proxy_id": "px-1", "proxy_url": PROXY, "periodic": True},
                )
                assert tref["ok"] is True and tref["refreshed"] is True
                assert host.environments[env_id]["auth_state"] == "authorized"
                assert host.environments[env_id]["account"]["checked_at"] == prev_checked
                assert host.environments[env_id]["account"]["expires_at"] == 1999999999000
                assert host.environments[env_id]["call_models"] == ["gemini-4-neon"]

            # 4d. disable + idempotent enable (offline, no proxy required)
            host._request("disable", {"id": env_id})
            assert host.environments[env_id]["auth_state"] == "disabled"
            en1 = host._request("enable", {"id": env_id})
            assert en1["enabled"] is True and en1["already_enabled"] is False
            assert en1["environment"]["auth_state"] == "authorized"
            en2 = host._request("enable", {"id": env_id})
            assert en2["enabled"] is True and en2["already_enabled"] is True

            # 4e. Real oauth_client_mismatch surfaces immediately on periodic refresh (not suppressed as transient 503)
            mismatch_res = account_mod._refresh_error_account(
                {
                    "state": "error",
                    "error": "unauthorized_client",
                    "error_kind": "oauth_client_mismatch",
                    "http_status": 401,
                    "error_message": "Unauthorized",
                }
            )
            # The debounce only applies to a previously healthy account, so start from one: the first periodic
            # check that finds the mismatch has to surface it instead of being absorbed as a transient error.
            host.environments[env_id]["account"] = {
                "state": "ok",
                "checked_at": "2030-01-01T00:00:00+00:00",
                "data_at": "2030-01-01T00:00:00+00:00",
            }
            with patch.object(host_mod, "read_account", return_value=mismatch_res):
                mm = host.refresh_account(env, PROXY, auto_pull_models=False, periodic=True)
                assert mm["auth_state"] == "authorized"
                assert mm["account"]["state"] == "error", mm
                assert mm["account"]["error_code"] == "gemini_oauth_client_mismatch", mm
                assert host.environments[env_id]["account"].get("error_kind") == "oauth_client_mismatch"


def test_credential_json_export_and_in_place_rt_reauthorization():
    class RtFixtureHost(host_mod.Host):
        def ensure_payload(self, legacy_install=False):
            return {"state": "installed", "mode": "legacy"}

        def recover_network(self, env_dir, slot):
            pass

        def oauth_runtime_issue(self):
            return None

    with tempfile.TemporaryDirectory(prefix="gemini-rt-json-export-") as tmp:
        directory = Path(tmp)
        args = SimpleNamespace(
            state=directory,
            uid_base=os.getuid(),
            payload=directory / "payload",
            payload_source=None,
            public_key=None,
            default_public_key=None,
            default_release_verifier=None,
            release_verifier=None,
            egress=directory / "kin-egress",
        )
        env_id = "gemini-" + "d" * 24
        api_id = "gemini-" + "e" * 24
        old_profile = "a" * 32
        tok_doc = {
            "token": {
                "access_token": "ya29.exported-access",
                "refresh_token": "1//06ExportedRefreshToken12345",
                "token_type": "Bearer",
                "expiry": "2030-06-01T00:00:00Z",
            },
            "auth_method": "consumer",
            "oauth_client_key": "consumer",
        }
        old_prof_dir = directory / env_id / old_profile
        cli_dir = old_prof_dir / "home" / ".gemini" / "antigravity-cli"
        cli_dir.mkdir(parents=True)
        tok_path = cli_dir / "antigravity-oauth-token"
        tok_path.write_text(json.dumps(tok_doc), encoding="utf-8")
        os.chmod(tok_path, 0o600)
        (directory / api_id).mkdir(parents=True)
        (directory / api_id / "credential.json").write_text(
            json.dumps({"api_key": "AIzaSy" + "1" * 33}), encoding="utf-8"
        )
        records = {
            env_id: {
                "id": env_id,
                "name": "rt-slot",
                "proxy_id": "px-1",
                "auth_state": "reauth_required",
                "auth_method": "oauth",
                "profile": old_profile,
                "account": {
                    "state": "reauth_required",
                    "email": "old@example.test",
                    "project_id": "proj-old",
                },
                "updated_at": "2030-01-01T00:00:00+00:00",
                "slot": 2,
            },
            api_id: {
                "id": api_id,
                "name": "api-slot",
                "proxy_id": "px-1",
                "auth_state": "authorized",
                "auth_method": "api_key",
                "account": {"state": "ok"},
                "updated_at": "2030-01-01T00:00:00+00:00",
                "slot": 3,
            },
        }
        (directory / "environments.json").write_text(json.dumps(records))

        with (
            patch.object(host_mod, "check_root_owned"),
            patch.object(
                host_mod,
                "profile_secrets",
                side_effect=lambda prof, uid, include_raw=False: (
                    (("ya29.exported-access", "1//06ExportedRefreshToken12345"), (Path(prof) / "home/.gemini/antigravity-cli/antigravity-oauth-token").read_bytes())
                    if (Path(prof) / "home/.gemini/antigravity-cli/antigravity-oauth-token").is_file()
                    else None
                ),
            ),
            patch.object(host_mod.os, "chown", lambda *a, **kw: None),
        ):
            host = RtFixtureHost(args)

            # 1. Read-only raw JSON export returns full raw token with RT + metadata
            exported = host._request("credential-json", {"id": env_id})
            assert exported["id"] == env_id
            assert exported["format"] == "antigravity_oauth_token"
            assert exported["has_refresh_token"] is True
            assert exported["credential"]["token"]["refresh_token"] == "1//06ExportedRefreshToken12345"
            assert exported["credential"]["token"]["access_token"] == "ya29.exported-access"
            assert exported["credential"]["email"] == "old@example.test"
            assert exported["credential"]["project_id"] == "proj-old"

            # 2. API Key env rejects credential-json with 409 gemini_credential_json_oauth_only
            try:
                host._request("credential-json", {"id": api_id})
                raise AssertionError("expected Failure 409 for api_key")
            except host_mod.Failure as err:
                assert err.status == 409 and err.code == "gemini_credential_json_oauth_only"

            # 3. authorize-rt rejects invalid RT atomically without mutating existing profile/auth_state
            try:
                host._request(
                    "authorize-rt",
                    {"id": env_id, "proxy_id": "px-1", "proxy_url": PROXY, "oauth_account": {"refresh_token": "bad-rt"}},
                )
                raise AssertionError("expected Failure 400 for invalid RT")
            except host_mod.Failure as err:
                assert err.status == 400 and err.code == "gemini_oauth_import_invalid"
            assert host.environments[env_id]["profile"] == old_profile
            assert host.environments[env_id]["auth_state"] == "reauth_required"

            # 4. authorize-rt rejects revoked RT without mutating existing profile/auth_state
            with patch.object(
                host,
                "probe_refresh_imported_account",
                return_value={"account": {"state": "reauth_required", "error_message": "invalid_grant"}},
            ):
                try:
                    host._request(
                        "authorize-rt",
                        {
                            "id": env_id,
                            "proxy_id": "px-1",
                            "proxy_url": PROXY,
                            "oauth_account": {"refresh_token": "1//06RevokedRefreshToken999"},
                        },
                    )
                    raise AssertionError("expected Failure 400 for rejected RT")
                except host_mod.Failure as err:
                    assert err.status == 400 and err.code == "gemini_oauth_import_rejected"
            assert host.environments[env_id]["profile"] == old_profile
            assert old_prof_dir.is_dir()

            # 5. authorize-rt succeeds in-place on SAME env_id, writes fresh profile, removes old profile, and round-trips export
            new_token_doc = {
                "token": {
                    "access_token": "ya29.new-reauth-access",
                    "refresh_token": "1//06NewReauthRefreshToken999",
                    "token_type": "Bearer",
                    "expiry": "2031-01-01T00:00:00Z",
                },
                "auth_method": "consumer",
                "oauth_client_key": "consumer",
            }
            with (
                patch.object(
                    host,
                    "probe_refresh_imported_account",
                    return_value={
                        "account": {
                            "state": "ok",
                            "email": "new@example.test",
                            "project_id": "proj-new",
                            "models": ["gemini-4-neon"],
                            "checked_at": "2030-01-02T00:00:00+00:00",
                        },
                        "token_doc": new_token_doc,
                    },
                ),
                patch.object(host, "_schedule_provision_locked"),
                patch.object(host, "_schedule_warm_locked"),
            ):
                reauthed = host._request(
                    "authorize-rt",
                    {
                        "id": env_id,
                        "proxy_id": "px-1",
                        "proxy_url": PROXY,
                        "oauth_account": {"refresh_token": "1//06NewReauthRefreshToken999"},
                    },
                )
            assert reauthed["id"] == env_id
            assert host.environments[env_id]["slot"] == 2
            assert host.environments[env_id]["auth_state"] == "authorized"
            assert host.environments[env_id]["profile"] != old_profile
            assert not old_prof_dir.exists()
            assert host.environments[env_id]["call_models"] == ["gemini-4-neon"]

            re_exported = host._request("credential-json", {"id": env_id})
            assert re_exported["has_refresh_token"] is True
            assert re_exported["credential"]["token"]["refresh_token"] == "1//06NewReauthRefreshToken999"
            assert re_exported["credential"]["email"] == "new@example.test"

            # 6. Missing credential after logout returns 404 gemini_credential_not_found
            host._request("logout", {"id": env_id})
            try:
                host._request("credential-json", {"id": env_id})
                raise AssertionError("expected Failure 404 after logout")
            except host_mod.Failure as err:
                assert err.status == 404 and err.code == "gemini_credential_not_found"


def test_strict_proxy_antigravity_ua_daily_first_and_429_backoff():
    # 1. Strict proxy normalization fails closed on empty/invalid URLs and normalizes socks5:// -> socks5h://
    assert account_mod._normalize_strict_proxy_url(None) is None
    assert account_mod._normalize_strict_proxy_url("") is None
    assert account_mod._normalize_strict_proxy_url("   ") is None
    assert account_mod._normalize_strict_proxy_url("ftp://198.51.100.1:21") is None
    assert account_mod._normalize_strict_proxy_url("http://") is None
    assert account_mod._normalize_strict_proxy_url("socks5h://") is None
    assert account_mod._normalize_strict_proxy_url("socks5://198.51.100.1") is None
    assert account_mod._normalize_strict_proxy_url("http://198.51.100.1:99999") is None
    assert account_mod._normalize_strict_proxy_url("socks5://198.51.100.1:1080\n--url=evil") is None
    assert (
        account_mod._normalize_strict_proxy_url("socks5://u:p@198.51.100.1:1080")
        == "socks5h://u:p@198.51.100.1:1080"
    )
    assert (
        account_mod._normalize_strict_proxy_url("http://u:p@198.51.100.1:8080")
        == "http://u:p@198.51.100.1:8080"
    )

    curl_called = []

    def fail_if_called(*_args, **_kwargs):
        curl_called.append(True)
        raise AssertionError("curl must not be spawned when proxy_url is missing or invalid")

    with patch.object(account_mod.subprocess, "run", side_effect=fail_if_called):
        st1, d1 = account_mod.get_json("", account_mod.GOOGLE_USERINFO)
        st2, d2 = account_mod.post_form_json(None, account_mod.GOOGLE_OAUTH_TOKEN_URL, {"grant_type": "refresh_token"})
    assert st1 == 0 and "proxy_url" in d1.get("_transport_error", "")
    assert st2 == 0 and "proxy_url" in d2.get("_transport_error", "")
    assert curl_called == []

    # 2. Both post_form_json and get_json inject Go-http-client/1.1 UA + --http1.1 (never fake vscode/1.X.X) and socks5h://
    seen_curl_configs = []
    seen_curl_cmds = []

    def fake_curl_run(cmd, *, input=None, **_kwargs):
        seen_curl_cmds.append(list(cmd))
        seen_curl_configs.append(input.decode("utf-8"))
        return SimpleNamespace(returncode=0, stdout=b'{"ok":true}\n200', stderr=b"")

    with patch.object(account_mod.subprocess, "run", side_effect=fake_curl_run):
        st_post, _ = account_mod.post_form_json(
            "socks5://198.51.100.10:1080",
            account_mod.GOOGLE_OAUTH_TOKEN_URL,
            {"grant_type": "refresh_token", "refresh_token": "1//06Test"},
        )
        st_get, _ = account_mod.get_json(
            "socks5://198.51.100.10:1080",
            account_mod.GOOGLE_USERINFO,
            "Authorization: Bearer ya29.test",
        )
    assert st_post == 200 and st_get == 200
    assert account_mod.NATIVE_OAUTH_USER_AGENT == "Go-http-client/1.1"
    assert len(seen_curl_configs) == 2
    for cmd, cfg in zip(seen_curl_cmds, seen_curl_configs):
        assert "--http1.1" in cmd, f"expected --http1.1 in curl cmd: {cmd}"
        assert 'proxy = "socks5h://198.51.100.10:1080"' in cfg
        assert f"User-Agent: {account_mod.NATIVE_OAUTH_USER_AGENT}" in cfg

    # 3. probe_oauth_token hits CODE_ASSIST_DAILY first with paired Hub UA + windows platform,
    #    and on 429 NEVER rotates UA or fires 5 requests (at most Daily -> Sandbox with identical UA).
    load_calls = []

    def fake_get_json_429(proxy_url, url, header=None, body=None, *, timeout=10):
        if url == account_mod.GOOGLE_USERINFO:
            return 200, {"email": "win@example.test"}
        if url.endswith("loadCodeAssist"):
            load_calls.append((url, list(header or []), body))
            return 429, {"error": {"code": 429, "status": "RESOURCE_EXHAUSTED", "message": "rate limited"}}
        raise AssertionError(f"unexpected URL during 429 test: {url}")

    with (
        patch.object(account_mod, "get_json", side_effect=fake_get_json_429),
        patch.object(account_mod.time, "sleep") as sleep_mock,
    ):
        acc = account_mod.probe_oauth_token(
            PROXY,
            {"token": {"access_token": "ya29.test-429"}, "auth_method": "consumer"},
            platform="windows",
        )
    assert len(load_calls) == 2, f"expected at most Daily + Sandbox on 429, got {len(load_calls)}"
    assert load_calls[0][0] == account_mod.CODE_ASSIST_DAILY + "loadCodeAssist"
    assert load_calls[1][0] == account_mod.CODE_ASSIST_SANDBOX + "loadCodeAssist"
    # A consumer token checks eligibility with the AGY CLI identity, as AGY 1.6 does.
    expected_win_ua = account_mod.AGY_CONSUMER_USER_AGENT.format(os_type="windows")
    assert f"User-Agent: {expected_win_ua}" in load_calls[0][1]
    assert f"User-Agent: {expected_win_ua}" in load_calls[1][1]
    assert load_calls[0][2] == {"metadata": {"ideType": "ANTIGRAVITY"}}
    assert sleep_mock.called
    assert acc["state"] == "error", f"userinfo=200 + loadCodeAssist=429 must be state=error, got {acc}"
    assert acc["http_status"] == 429
    assert acc["error_code"] == "gemini_quota_exhausted"
    assert acc["error_kind"] == "rate_limited"

    # 3b. probe_oauth_refresh_import when token=200 + userinfo=200 + loadCodeAssist=429 must NOT return token_doc!
    oauth_ok_cfg = {
        "KIN_GEMINI_OAUTH_CONSUMER_CLIENT_ID": "cid-consumer.apps.googleusercontent.com",
        "KIN_GEMINI_OAUTH_CONSUMER_CLIENT_SECRET": "sec-consumer",
    }
    with (
        patch.object(
            account_mod,
            "post_form_json",
            return_value=(200, {"access_token": "ya29.ok-at", "expires_in": 3600, "token_type": "Bearer"}),
        ),
        patch.object(account_mod, "get_json", side_effect=fake_get_json_429),
        patch.object(account_mod.time, "sleep"),
    ):
        res_load_429 = account_mod.probe_oauth_refresh_import(
            PROXY,
            {"refresh_token": "1//06LoadAssist429Rt_12345"},
            oauth_clients=oauth_ok_cfg,
            platform="windows",
        )
    assert "token_doc" not in res_load_429
    assert res_load_429["http_status"] == 429
    assert res_load_429["error_kind"] == "rate_limited"
    assert res_load_429["account"]["state"] == "error"

    # 3c. retrieveUserQuotaSummary 403 TOS_VIOLATION surfaces eligibility='ineligible' even when fetchAvailableModels=200
    def fake_summary_403(proxy_url, url, header=None, body=None, *, timeout=10):
        if url == account_mod.GOOGLE_USERINFO:
            return 200, {"email": "tos-summary@example.test"}
        if url.endswith("loadCodeAssist"):
            return 200, {"cloudaicompanionProject": "proj-tos", "currentTier": {"id": "free-tier"}}
        if url.endswith("fetchAvailableModels"):
            return 200, {"models": {"gemini-3-pro": {}}}
        if url.endswith("retrieveUserQuotaSummary"):
            return 403, {"error": {"code": 403, "message": "Terms of service violation", "details": [{"reason": "TOS_VIOLATION"}]}}
        raise AssertionError(f"unexpected URL: {url}")

    with patch.object(account_mod, "get_json", side_effect=fake_summary_403):
        tos_acc = account_mod.probe_oauth_token(
            PROXY,
            {"token": {"access_token": "ya29.tos-summary"}, "auth_method": "consumer"},
            platform="windows",
        )
    assert tos_acc["eligibility"] == "ineligible"
    assert tos_acc["upstream_reason"] == "TOS_VIOLATION"
    assert tos_acc["error_code"] == "gemini_account_ineligible"

    # 3d. Antigravity-Manager oauth_client_key='antigravity_gcp' prioritizes 'cloud',
    #     _refresh_error_account maps 429/rate_limited -> gemini_quota_exhausted,
    #     and build_hub_fallback_user_agents('windows') stays on windows OS.
    assert account_mod._oauth_client_order(oauth_client_key="antigravity_gcp")[0] == "cloud"
    assert account_mod._oauth_client_order(oauth_client_key="vertex_corp")[0] == "cloud"
    ref_429_acc = account_mod._refresh_error_account(
        {"state": "error", "error": "rate_limited", "error_kind": "rate_limited", "http_status": 429}
    )
    assert ref_429_acc["error_code"] == "gemini_quota_exhausted"
    assert ref_429_acc["http_status"] == 429
    assert all("linux" not in ua for ua in account_mod.build_hub_fallback_user_agents("windows"))

    # 4. refresh_oauth_token honors oauth_client_id hint and backs off once on 429 without cycling clients,
    #    and probe_oauth_refresh_import preserves http_status=429 and error_kind="rate_limited".
    oauth_cfg = {
        "KIN_GEMINI_OAUTH_CONSUMER_CLIENT_ID": "cid-consumer.apps.googleusercontent.com",
        "KIN_GEMINI_OAUTH_CONSUMER_CLIENT_SECRET": "sec-consumer",
        "KIN_GEMINI_OAUTH_ENTERPRISE_CLIENT_ID": "cid-enterprise.apps.googleusercontent.com",
        "KIN_GEMINI_OAUTH_ENTERPRISE_CLIENT_SECRET": "sec-enterprise",
    }
    tried_clients = []

    def fake_post_429(proxy_url, url, form_fields, *, timeout=10):
        tried_clients.append(form_fields.get("client_id"))
        return 429, {"error": "rate_limit_exceeded", "error_description": "Too Many Requests"}

    with (
        patch.object(account_mod, "post_form_json", side_effect=fake_post_429),
        patch.object(account_mod.time, "sleep") as sleep_mock,
    ):
        res_429 = account_mod.probe_oauth_refresh_import(
            PROXY,
            {
                "refresh_token": "1//06RateLimitedRt_12345",
                "oauth_client_id": "cid-enterprise.apps.googleusercontent.com",
            },
            oauth_clients=oauth_cfg,
            platform="windows",
        )
    assert tried_clients == [
        "cid-enterprise.apps.googleusercontent.com",
        "cid-enterprise.apps.googleusercontent.com",
    ], f"expected oauth_client_id prioritized and no client cycling on 429, got {tried_clients}"
    assert sleep_mock.called
    assert res_429["http_status"] == 429
    assert res_429["error_kind"] == "rate_limited"
    assert res_429["account"]["http_status"] == 429
    assert res_429["account"]["error_kind"] == "rate_limited"

    # 5. Host create & authorize-rt forward computer_profile.platform, surface 429 gemini_quota_exhausted,
    #    and skip duplicate background _schedule_provision_locked when call_models + ok state already populated.
    class PlatformFixtureHost(host_mod.Host):
        def payload_config(self):
            return self.payload, True, self.public_key, None, "0.4.13"

        def payload_identity(self, source, public_key, digest):
            return digest

        def verify_payload(self, source, public_key, install=False):
            return "0.4.13"

        def recover_network(self, env_dir, slot):
            pass

        def oauth_runtime_issue(self):
            return None

    with tempfile.TemporaryDirectory(prefix="gemini-rt-429-platform-") as temporary:
        directory = Path(temporary)
        args = SimpleNamespace(
            state=directory,
            uid_base=1000,
            payload=directory / "payload",
            payload_source=None,
            public_key=None,
            default_public_key=None,
            default_release_verifier=None,
            release_verifier=None,
            egress=None,
        )
        seen_platforms = []

        def fake_read_account_ok(uid, proxy_url, method, **kwargs):
            seen_platforms.append((method, kwargs.get("platform")))
            return {
                "account": {
                    "state": "ok",
                    "email": "win-rt@example.test",
                    "project_id": "proj-win",
                    "models": ["gemini-3-pro"],
                    "checked_at": "2026-12-08T00:00:00+00:00",
                },
                "token_doc": {
                    "token": {
                        "access_token": "ya29.win",
                        "refresh_token": "1//06WinPlatformRt_12345",
                        "token_type": "Bearer",
                        "expiry": "2035-01-01T00:00:00Z",
                    },
                    "auth_method": "consumer",
                },
            }

        with (
            patch.object(host_mod, "check_root_owned"),
            patch.object(host_mod, "read_account", side_effect=fake_read_account_ok),
            patch.object(host_mod.os, "chown"),
        ):
            host = PlatformFixtureHost(args)
            created = host._request(
                "create",
                {
                    "name": "win-rt@example.test",
                    "proxy_id": "px-1",
                    "proxy_url": PROXY,
                    "auth_method": "oauth",
                    "oauth_account": {"refresh_token": "1//06WinPlatformRt_12345"},
                    "computer_profile": {
                        "schema_version": 1,
                        "platform": "windows",
                        "fingerprint_rev": 1,
                        "egress": {"bound_ip": "198.51.100.10", "request_ip_address": "198.51.100.10"},
                        "device": {
                            "hostname": "DESKTOP-WINRT1",
                            "machine_id": "a" * 32,
                            "hardware_uuid": "11111111-1111-4111-8111-111111111111",
                            "installation_id": "22222222-2222-4222-8222-222222222222",
                        },
                        "account": {},
                        "telemetry": {"enabled": True},
                    },
                },
            )
            env_id = created["id"]
            assert seen_platforms == [("oauth_refresh_import", "windows")]
            # Already has call_models + state == "ok" -> must NOT queue duplicate background provision even when egress is set
            host.egress = Path("/bin/true")
            assert host._schedule_provision_locked(env_id, PROXY) is False
            assert env_id not in getattr(host, "_provisioning", set())

            # authorize-rt also passes platform="windows", propagates 429 cleanly even on partial state,
            # AND atomic proxy switch leaves existing proxy_id/account/call_models untouched on failure!
            host.environments[env_id]["call_models"] = ["gemini-3-pro"]
            with patch.object(
                host,
                "probe_refresh_imported_account",
                return_value={
                    "account": {
                        "state": "partial",
                        "error_code": "gemini_quota_exhausted",
                        "error_kind": "rate_limited",
                        "http_status": 429,
                        "checked_at": "2026-12-08T00:00:00+00:00",
                    },
                    "error_kind": "rate_limited",
                    "http_status": 429,
                },
            ) as probe_mock:
                try:
                    host._request(
                        "authorize-rt",
                        {
                            "id": env_id,
                            "previous_proxy_id": "px-1",
                            "proxy_id": "px-2",
                            "proxy_url": "http://user:pass@198.51.100.20:8080",
                            "request_ip_address": "198.51.100.20",
                            "oauth_account": {"refresh_token": "1//06WinPlatformRt_99999"},
                        },
                    )
                    raise AssertionError("expected Failure 429 on rate-limited authorize-rt")
                except host_mod.Failure as err:
                    assert err.status == 429 and err.code == "gemini_quota_exhausted"
                assert probe_mock.call_args.kwargs.get("platform") == "windows"
            # Existing env must be 100% intact after failed atomic proxy-switch authorize-rt!
            assert host.environments[env_id]["proxy_id"] == "px-1"
            assert host.environments[env_id]["account"]["email"] == "win-rt@example.test"
            assert host.environments[env_id]["call_models"] == ["gemini-3-pro"]

            # Atomic proxy switch inside authorize-rt succeeds and updates proxy_id + computer_profile egress
            with (
                patch.object(
                    host,
                    "probe_refresh_imported_account",
                    return_value={
                        "account": {
                            "state": "ok",
                            "email": "switched@example.test",
                            "project_id": "proj-switched",
                            "models": ["gemini-3-pro"],
                            "checked_at": "2026-12-08T00:01:00+00:00",
                        },
                        "token_doc": {
                            "token": {
                                "access_token": "ya29.switched",
                                "refresh_token": "1//06SwitchedRt_12345",
                                "token_type": "Bearer",
                                "expiry": "2035-01-01T00:00:00Z",
                            },
                            "auth_method": "consumer",
                        },
                    },
                ),
                patch.object(host, "_schedule_warm_locked"),
            ):
                switched = host._request(
                    "authorize-rt",
                    {
                        "id": env_id,
                        "previous_proxy_id": "px-1",
                        "proxy_id": "px-2",
                        "proxy_url": "http://user:pass@198.51.100.20:8080",
                        "request_ip_address": "198.51.100.20",
                        "computer_profile": {
                            "schema_version": 1,
                            "platform": "windows",
                            "fingerprint_rev": 1,
                            "egress": {"bound_ip": "198.51.100.10", "request_ip_address": "198.51.100.20"},
                            "device": {
                                "hostname": "DESKTOP-WINRT1",
                                "machine_id": "a" * 32,
                                "hardware_uuid": "11111111-1111-4111-8111-111111111111",
                                "installation_id": "22222222-2222-4222-8222-222222222222",
                            },
                            "account": {},
                            "telemetry": {"enabled": True},
                        },
                        "oauth_account": {"refresh_token": "1//06SwitchedRt_12345"},
                    },
                )
            assert switched["proxy_id"] == "px-2"
            assert host.environments[env_id]["proxy_id"] == "px-2"
            assert host.environments[env_id]["computer_profile"]["egress"]["request_ip_address"] == "198.51.100.20"

            # _schedule_provision_locked must NOT queue background provision when account is 429 or ineligible
            host.environments[env_id]["call_models"] = []
            host.environments[env_id]["account"] = {"state": "partial", "http_status": 429, "error_code": "gemini_quota_exhausted"}
            assert host._schedule_provision_locked(env_id, PROXY) is False
            host.environments[env_id]["account"] = {"state": "partial", "eligibility": "ineligible"}
            assert host._schedule_provision_locked(env_id, PROXY) is False

            # 6. Access-token-only import (`create` with access_token, no refresh_token) must raise 429
            #    when probe_imported_account hits 429 on loadCodeAssist OR fetchAvailableModels!
            env_count_before = len(host.environments)
            for acc_429 in (
                {
                    "state": "error",
                    "http_status": 429,
                    "error_code": "gemini_quota_exhausted",
                    "error_kind": "rate_limited",
                    "checked_at": "2026-12-08T00:00:00+00:00",
                },
                {
                    "state": "partial",
                    "http_status": 429,
                    "error_code": "gemini_quota_exhausted",
                    "error_kind": "rate_limited",
                    "checked_at": "2026-12-08T00:00:00+00:00",
                },
            ):
                with patch.object(host, "probe_imported_account", return_value=acc_429):
                    try:
                        host._request(
                            "create",
                            {
                                "name": "at-only-429@example.test",
                                "proxy_id": "px-1",
                                "proxy_url": PROXY,
                                "auth_method": "oauth",
                                "oauth_account": {
                                    "access_token": "ya29.access-only-429-token",
                                    "expiry_timestamp": 4102444800,
                                },
                            },
                        )
                        raise AssertionError("expected Failure 429 on access-token-only import")
                    except host_mod.Failure as err:
                        assert err.status == 429 and err.code == "gemini_quota_exhausted"
            assert len(host.environments) == env_count_before

    # 7. probe_oauth_token(..., imported=True) sets error_kind='rate_limited' on 429,
    #    and probe_oauth_token detects 429 across ALL four endpoints (user, assist, model, summary)
    #    while falling back Daily -> Sandbox (never Prod) for fetchAvailableModels & retrieveUserQuotaSummary.
    with (
        patch.object(account_mod, "get_json", side_effect=fake_get_json_429),
        patch.object(account_mod.time, "sleep"),
    ):
        imp_429 = account_mod.probe_oauth_token(
            PROXY,
            {"token": {"access_token": "ya29.imp-429"}, "auth_method": "consumer"},
            imported=True,
            platform="windows",
        )
    assert imp_429["state"] == "error"
    assert imp_429["http_status"] == 429
    assert imp_429["error_code"] == "gemini_quota_exhausted"
    assert imp_429["error_kind"] == "rate_limited"

    # 7a. fetchAvailableModels & retrieveUserQuotaSummary fall back Daily -> Sandbox (never Prod) on 429/503
    fallback_urls = []

    def fake_daily_to_sandbox_ok(proxy_url, url, header=None, body=None, *, timeout=10):
        fallback_urls.append(url)
        if url == account_mod.GOOGLE_USERINFO:
            return 200, {"email": "sandbox@example.test"}
        if url.endswith("loadCodeAssist"):
            return 200, {"cloudaicompanionProject": "proj-sb", "currentTier": {"id": "free-tier"}}
        if url == account_mod.CODE_ASSIST_DAILY + "fetchAvailableModels":
            return 429, {"error": {"code": 429, "message": "daily models 429"}}
        if url == account_mod.CODE_ASSIST_SANDBOX + "fetchAvailableModels":
            return 200, {"models": {"gemini-3-pro": {"modelProvider": "MODEL_PROVIDER_GOOGLE"}}}
        if url == account_mod.CODE_ASSIST_DAILY + "retrieveUserQuotaSummary":
            return 503, {"error": {"code": 503, "message": "daily summary 503"}}
        if url == account_mod.CODE_ASSIST_SANDBOX + "retrieveUserQuotaSummary":
            return 200, {
                "groups": [
                    {
                        "displayName": "Gemini",
                        "buckets": [
                            {"bucketId": "gemini-5h", "window": "5h", "remainingFraction": 0.9}
                        ],
                    }
                ]
            }
        raise AssertionError(f"unexpected URL (must not hit Prod for quota APIs): {url}")

    with (
        patch.object(account_mod, "get_json", side_effect=fake_daily_to_sandbox_ok),
        patch.object(account_mod.time, "sleep") as sb_sleep,
    ):
        sb_ok = account_mod.probe_oauth_token(
            PROXY,
            {"token": {"access_token": "ya29.sb-ok"}, "auth_method": "consumer"},
            platform="windows",
        )
    assert sb_ok["state"] == "ok"
    assert sb_ok["models"] == ["gemini-3-pro"]
    assert len(sb_ok["quota_groups"]) == 1
    assert sb_sleep.called
    assert not any(u.startswith(account_mod.CODE_ASSIST) for u in fallback_urls)

    # 7b. 429 on fetchAvailableModels (Daily + Sandbox both 429) -> state='error', http_status=429, error_kind='rate_limited'
    def fake_model_429(proxy_url, url, header=None, body=None, *, timeout=10):
        if url == account_mod.GOOGLE_USERINFO:
            return 200, {"email": "m429@example.test"}
        if url.endswith("loadCodeAssist"):
            return 200, {"cloudaicompanionProject": "proj-m429", "currentTier": {"id": "free-tier"}}
        if url.endswith("fetchAvailableModels"):
            assert not url.startswith(account_mod.CODE_ASSIST), f"must not hit Prod: {url}"
            return 429, {"error": {"code": 429, "message": "models rate limited"}}
        if url.endswith("retrieveUserQuotaSummary"):
            return 200, {"groups": []}
        raise AssertionError(f"unexpected URL: {url}")

    with (
        patch.object(account_mod, "get_json", side_effect=fake_model_429),
        patch.object(account_mod.time, "sleep"),
    ):
        m429 = account_mod.probe_oauth_token(
            PROXY,
            {"token": {"access_token": "ya29.m429"}, "auth_method": "consumer"},
            platform="windows",
        )
    assert m429["state"] == "error"
    assert m429["http_status"] == 429
    assert m429["error_code"] == "gemini_quota_exhausted"
    assert m429["error_kind"] == "rate_limited"

    # 7c. 429 on retrieveUserQuotaSummary (Daily + Sandbox both 429, while user/assist/models=200)
    #     must NOT be silently dropped -> state='error', http_status=429, error_kind='rate_limited'
    summary_429_urls = []

    def fake_summary_429(proxy_url, url, header=None, body=None, *, timeout=10):
        if url == account_mod.GOOGLE_USERINFO:
            return 200, {"email": "s429@example.test"}
        if url.endswith("loadCodeAssist"):
            return 200, {"cloudaicompanionProject": "proj-s429", "currentTier": {"id": "free-tier"}}
        if url.endswith("fetchAvailableModels"):
            return 200, {"models": {"gemini-3-pro": {}}}
        if url.endswith("retrieveUserQuotaSummary"):
            summary_429_urls.append(url)
            return 429, {"error": {"code": 429, "message": "summary rate limited"}}
        raise AssertionError(f"unexpected URL: {url}")

    with (
        patch.object(account_mod, "get_json", side_effect=fake_summary_429),
        patch.object(account_mod.time, "sleep") as sum_sleep,
    ):
        s429 = account_mod.probe_oauth_token(
            PROXY,
            {"token": {"access_token": "ya29.s429"}, "auth_method": "consumer"},
            platform="windows",
        )
    assert summary_429_urls == [
        account_mod.CODE_ASSIST_DAILY + "retrieveUserQuotaSummary",
        account_mod.CODE_ASSIST_SANDBOX + "retrieveUserQuotaSummary",
    ]
    assert sum_sleep.called
    assert s429["state"] == "error"
    assert s429["http_status"] == 429
    assert s429["error_code"] == "gemini_quota_exhausted"
    assert s429["error_kind"] == "rate_limited"

    # 7d. 429 on userinfo (while assist/models=200) -> state='error', http_status=429, error_kind='rate_limited'
    def fake_user_429(proxy_url, url, header=None, body=None, *, timeout=10):
        if url == account_mod.GOOGLE_USERINFO:
            return 429, {"error": {"code": 429, "message": "userinfo rate limited"}}
        if url.endswith("loadCodeAssist"):
            return 200, {"cloudaicompanionProject": "proj-u429", "currentTier": {"id": "free-tier"}}
        if url.endswith("fetchAvailableModels"):
            return 200, {"models": {"gemini-3-pro": {}}}
        if url.endswith("retrieveUserQuotaSummary"):
            return 200, {"groups": []}
        raise AssertionError(f"unexpected URL: {url}")

    with patch.object(account_mod, "get_json", side_effect=fake_user_429):
        u429 = account_mod.probe_oauth_token(
            PROXY,
            {"token": {"access_token": "ya29.u429"}, "auth_method": "consumer"},
            platform="windows",
        )
    assert u429["state"] == "error"
    assert u429["http_status"] == 429
    assert u429["error_code"] == "gemini_quota_exhausted"
    assert u429["error_kind"] == "rate_limited"

    # 7e. 429 on onboardUser must immediately fail with 429 WITHOUT firing fetchAvailableModels/retrieveUserQuotaSummary
    onboard_429_calls = []

    def fake_onboard_429(proxy_url, url, header=None, body=None, *, timeout=10):
        onboard_429_calls.append(url)
        if url == account_mod.GOOGLE_USERINFO:
            return 200, {"email": "onboard429@example.test"}
        if url.endswith("loadCodeAssist"):
            return 200, {"allowedTiers": [{"id": "free-tier", "isDefault": True}]}
        if url.endswith("onboardUser"):
            return 429, {"error": {"code": 429, "message": "onboard rate limited"}}
        raise AssertionError(f"must not call {url} after onboardUser 429")

    with patch.object(account_mod, "get_json", side_effect=fake_onboard_429):
        ob429 = account_mod.probe_oauth_token(
            PROXY,
            {"token": {"access_token": "ya29.ob429"}, "auth_method": "consumer"},
            platform="windows",
        )
    assert ob429["state"] == "error"
    assert ob429["http_status"] == 429
    assert ob429["error_code"] == "gemini_quota_exhausted"
    assert ob429["error_kind"] == "rate_limited"
    assert not any(u.endswith("fetchAvailableModels") or u.endswith("retrieveUserQuotaSummary") for u in onboard_429_calls)


def test_proactive_one_minute_refresh_window_locking_backoff_and_live_sync():
    assert account_mod.DEFAULT_TOKEN_REFRESH_SKEW_SECONDS == 60
    assert host_mod.TOKEN_REFRESH_SKEW_SECONDS == 60

    fixture_clients = {
        "KIN_GEMINI_OAUTH_CONSUMER_CLIENT_ID": "cid-consumer",
        "KIN_GEMINI_OAUTH_CONSUMER_CLIENT_SECRET": "sec-consumer",
    }

    with tempfile.TemporaryDirectory(prefix="gemini-1m-window-") as tmp:
        profile = Path(tmp) / "profile"
        cli_dir = profile / "home" / ".gemini" / "antigravity-cli"
        cli_dir.mkdir(parents=True)
        token_file = cli_dir / "antigravity-oauth-token"

        def write_tok(access_token, offset_secs):
            doc = {
                "token": {
                    "access_token": access_token,
                    "token_type": "Bearer",
                    "refresh_token": "1//06OneMinuteWindowRefreshToken",
                    "expiry": int((time.time() + offset_secs) * 1000),
                },
                "auth_method": "consumer",
                "oauth_client_key": "consumer",
            }
            token_file.write_text(json.dumps(doc), encoding="utf-8")
            os.chmod(token_file, 0o600)

        # 1. Default 60s window: 65s remaining skips, 55s remaining refreshes once, immediate repeat skips
        token_calls = 0

        def fake_post_once(proxy_url, url, form, *, timeout=10):
            nonlocal token_calls
            token_calls += 1
            return 200, {
                "access_token": f"ya29.win-{token_calls}",
                "expires_in": 3600,
                "token_type": "Bearer",
            }

        write_tok("ya29.fresh-65s", 65)
        with patch.object(account_mod, "post_form_json", side_effect=fake_post_once):
            r_skip = account_mod.refresh_profile_oauth_token(
                PROXY, str(profile), oauth_clients=fixture_clients
            )
            assert r_skip["state"] == "ok" and r_skip["refreshed"] is False
            assert r_skip["skipped"] is True and r_skip["reason"] == "token_fresh"
            assert token_calls == 0

            write_tok("ya29.expiring-55s", 55)
            r_ref = account_mod.refresh_profile_oauth_token(
                PROXY, str(profile), oauth_clients=fixture_clients
            )
            assert r_ref["state"] == "ok" and r_ref["refreshed"] is True and r_ref["skipped"] is False
            assert token_calls == 1

            r_again = account_mod.refresh_profile_oauth_token(
                PROXY, str(profile), oauth_clients=fixture_clients
            )
            assert r_again["state"] == "ok" and r_again["refreshed"] is False and r_again["skipped"] is True
            assert r_again["reason"] == "token_fresh"
            assert token_calls == 1

        # 2. Concurrent refresh_profile_oauth_token under profile lock serializes and refreshes once
        write_tok("ya29.concurrent-45s", 45)
        concurrent_calls = 0
        barrier = threading.Barrier(2)

        def fake_post_slow(proxy_url, url, form, *, timeout=10):
            nonlocal concurrent_calls
            concurrent_calls += 1
            time.sleep(0.05)
            return 200, {
                "access_token": f"ya29.concurrent-{concurrent_calls}",
                "expires_in": 3600,
                "token_type": "Bearer",
            }

        results = []
        errors = []

        def worker():
            try:
                barrier.wait(timeout=5)
                results.append(
                    account_mod.refresh_profile_oauth_token(
                        PROXY, str(profile), oauth_clients=fixture_clients
                    )
                )
            except BaseException as exc:  # pragma: no cover - surfaced via assertion below
                errors.append(exc)

        with patch.object(account_mod, "post_form_json", side_effect=fake_post_slow):
            threads = [threading.Thread(target=worker) for _ in range(2)]
            for th in threads:
                th.start()
            for th in threads:
                th.join(timeout=10)

        assert not errors, f"unexpected worker exceptions: {errors!r}"
        assert len(results) == 2
        assert concurrent_calls == 1, f"expected 1 upstream /token call, got {concurrent_calls}"
        assert sum(1 for r in results if r.get("refreshed") is True) == 1, results
        assert (
            sum(1 for r in results if r.get("skipped") is True and r.get("reason") == "token_fresh")
            == 1
        ), results
        lock_file = cli_dir / ".oauth-refresh.lock"
        assert lock_file.is_file()
        assert (lock_file.stat().st_mode & 0o777) == 0o600

        # 3. _write_token returning False fails explicitly instead of reporting ok/refreshed
        write_tok("ya29.write-fail-45s", 45)
        with (
            patch.object(
                account_mod,
                "post_form_json",
                return_value=(200, {"access_token": "ya29.unsaved", "expires_in": 3600, "token_type": "Bearer"}),
            ),
            patch.object(account_mod, "_write_token", return_value=False),
        ):
            r_write_fail = account_mod.refresh_profile_oauth_token(
                PROXY, str(profile), oauth_clients=fixture_clients
            )
            assert r_write_fail["state"] == "error"
            assert r_write_fail["refreshed"] is False
            assert r_write_fail["token_refresh_failed"] is True
            assert r_write_fail["http_status"] == 500

        # 4. probe_oauth boundary & explicit token_refreshed / token_refresh_failed flags
        probe_post_calls = 0

        def fake_probe_post(proxy_url, url, form, *, timeout=10):
            nonlocal probe_post_calls
            probe_post_calls += 1
            return 200, {"access_token": "ya29.probe-new", "expires_in": 3600, "token_type": "Bearer"}

        write_tok("ya29.probe-fresh-65s", 65)
        with (
            patch.object(account_mod, "post_form_json", side_effect=fake_probe_post),
            patch.object(
                account_mod,
                "probe_oauth_token",
                return_value={"state": "ok", "email": "p@example.test"},
            ),
        ):
            p_fresh = account_mod.probe_oauth(PROXY, str(profile), oauth_clients=fixture_clients)
            assert p_fresh["state"] == "ok"
            assert "token_refreshed" not in p_fresh
            assert probe_post_calls == 0

            write_tok("ya29.probe-expiring-45s", 45)
            p_ref = account_mod.probe_oauth(PROXY, str(profile), oauth_clients=fixture_clients)
            assert p_ref["state"] == "ok" and p_ref.get("token_refreshed") is True
            assert probe_post_calls == 1

        write_tok("ya29.probe-expired", -10)
        with patch.object(
            account_mod,
            "post_form_json",
            return_value=(502, {"_transport_error": "proxy down"}),
        ):
            p_err = account_mod.probe_oauth(PROXY, str(profile), oauth_clients=fixture_clients)
            assert p_err["state"] == "error" and p_err.get("token_refresh_failed") is True

    # 5. Host 60s health boundary, fast-skip, failure backoff, transient flag stripping, and live shard/session sync
    class WindowFixtureHost(host_mod.Host):
        def ensure_payload(self, legacy_install=False):
            return {"state": "installed", "mode": "legacy"}

        def recover_network(self, env_dir, slot):
            pass

        def oauth_runtime_issue(self):
            return None

    with tempfile.TemporaryDirectory(prefix="gemini-host-1m-window-") as tmp:
        directory = Path(tmp)
        args = SimpleNamespace(
            state=directory,
            uid_base=os.getuid(),
            payload=directory / "payload",
            payload_source=None,
            public_key=None,
            default_public_key=None,
            default_release_verifier=None,
            release_verifier=None,
            egress=directory / "kin-egress",
        )
        env_id = "gemini-" + "f" * 24
        profile_id = "9" * 32
        prof_dir = directory / env_id / profile_id
        cli_dir = prof_dir / "home" / ".gemini" / "antigravity-cli"
        cli_dir.mkdir(parents=True)
        tok_path = cli_dir / host_mod.TOKEN_NAME

        def write_host_tok(access_token, offset_secs):
            raw = json.dumps(
                {
                    "token": {
                        "access_token": access_token,
                        "token_type": "Bearer",
                        "refresh_token": "1//06HostSyncRefreshToken",
                        "expiry": int((time.time() + offset_secs) * 1000),
                    },
                    "auth_method": "consumer",
                    "oauth_client_key": "consumer",
                }
            ).encode("utf-8")
            tok_path.write_bytes(raw)
            os.chmod(tok_path, 0o600)
            return raw

        write_host_tok("ya29.host-65s", 65)
        records = {
            env_id: {
                "id": env_id,
                "name": "window-sync-env",
                "proxy_id": "px-1",
                "auth_state": "authorized",
                "auth_method": "oauth",
                "profile": profile_id,
                "call_models": ["gemini-4-neon"],
                "account": {
                    "state": "ok",
                    "checked_at": "2030-01-01T00:00:00+00:00",
                    "email": "host@example.test",
                },
                "updated_at": "2030-01-01T00:00:00+00:00",
                "slot": 0,
            }
        }
        (directory / "environments.json").write_text(json.dumps(records), encoding="utf-8")

        def fake_host_profile_secrets(prof, uid, include_raw=False):
            p = Path(prof) / "home" / ".gemini" / "antigravity-cli" / host_mod.TOKEN_NAME
            if not p.is_file():
                return None
            raw = p.read_bytes()
            tok = json.loads(raw)["token"]
            secrets_tuple = (tok["access_token"], tok["refresh_token"])
            return (secrets_tuple, raw) if include_raw else secrets_tuple

        with (
            patch.object(host_mod, "check_root_owned"),
            patch.object(host_mod, "REAUTH_CONFIRM_DELAY_SECS", 0),
            patch.object(host_mod, "profile_secrets", side_effect=fake_host_profile_secrets),
            patch.object(host_mod.os, "chown", lambda *a, **kw: None),
        ):
            host = WindowFixtureHost(args)
            env = host.environments[env_id]

            shard = host_mod.CragDaemonShard.__new__(host_mod.CragDaemonShard)
            shard.host = host
            shard.shard_id = "shard-0"
            shard.uid = host.env_uid(env)
            shard.accounts_root = directory / "_shards" / "shard-0" / "accounts"
            shard.members = {env_id: {}}
            shard.process = None
            shard._pg_relay = None
            shard._health_failures = 0
            shard._ever_ready = False
            shard._last_health = None
            shard._last_health_at = 0.0
            shard._lock = threading.RLock()
            host.daemon_shards = {"shard-0": shard}
            host._account_shard_map = {env_id: "shard-0"}

            session_dir = directory / "sessions" / env_id
            session_dir.mkdir(parents=True)
            session = SimpleNamespace(
                directory=session_dir,
                home=session_dir / "home",
                uid=host.env_uid(env),
                is_alive=lambda: False,
                is_severely_unhealthy=lambda: False,
            )
            host.native_sessions[env_id] = session

            # 5a. _profile_credential_health 60s boundary
            h65 = host._profile_credential_health(env)
            assert h65["present"] is True and h65["state"] == "fresh" and h65["needs_refresh"] is False
            write_host_tok("ya29.host-45s", 45)
            h45 = host._profile_credential_health(env)
            assert h45["present"] is True and h45["state"] == "refresh_window" and h45["needs_refresh"] is True

            # 5b. Fast-skip on fresh authorized env without spawning read_account
            write_host_tok("ya29.host-120s", 120)
            with patch.object(
                host_mod,
                "read_account",
                side_effect=AssertionError("fresh authorized env must fast-skip before read_account"),
            ):
                skip_res = host.token_refresh_request(
                    {"id": env_id, "proxy_id": "px-1", "proxy_url": PROXY, "periodic": True}
                )
                assert skip_res["ok"] is True and skip_res["refreshed"] is False
                assert skip_res["skipped"] is True and skip_res["reason"] == "token_fresh"

            # 5c. Transient error arms backoff; repeat periodic attempt skips without hitting read_account; force=True bypasses backoff & syncs live token
            write_host_tok("ya29.host-30s", 30)
            with patch.object(
                host_mod,
                "read_account",
                return_value={"state": "error", "error_code": "gemini_proxy_error", "http_status": 502},
            ):
                err_res = host.token_refresh_request(
                    {"id": env_id, "proxy_id": "px-1", "proxy_url": PROXY, "periodic": True}
                )
                assert err_res["ok"] is False and err_res["state"] == "error"
                assert env_id in host._token_refresh_backoff

            with patch.object(
                host_mod,
                "read_account",
                side_effect=AssertionError("backed-off periodic refresh must skip read_account"),
            ):
                backoff_res = host.token_refresh_request(
                    {"id": env_id, "proxy_id": "px-1", "proxy_url": PROXY, "periodic": True}
                )
                assert backoff_res["ok"] is True and backoff_res["refreshed"] is False
                assert backoff_res["skipped"] is True and backoff_res["reason"] == "backoff"

            synced_holder = {"bytes": None}

            def fake_token_refresh_ok(*a, **kw):
                synced_holder["bytes"] = write_host_tok("ya29.host-synced-force", 3600)
                return {
                    "state": "ok",
                    "refreshed": True,
                    "skipped": False,
                    "expires_at": int((time.time() + 3600) * 1000),
                }

            with patch.object(host_mod, "read_account", side_effect=fake_token_refresh_ok):
                ok_res = host.token_refresh_request(
                    {"id": env_id, "proxy_id": "px-1", "proxy_url": PROXY, "force": True}
                )
                assert ok_res["ok"] is True and ok_res["refreshed"] is True
                assert env_id not in host._token_refresh_backoff
                shard_tok = shard.accounts_root / env_id / "home" / ".gemini" / "antigravity-cli" / host_mod.TOKEN_NAME
                session_tok = session.home / ".gemini" / "antigravity-cli" / host_mod.TOKEN_NAME
                assert shard_tok.read_bytes() == synced_holder["bytes"]
                assert session_tok.read_bytes() == synced_holder["bytes"]

            # 5d. In-flight dedup
            write_host_tok("ya29.host-inflight-30s", 30)
            host._token_refreshing.add(env_id)
            try:
                inflight_res = host.token_refresh_request(
                    {"id": env_id, "proxy_id": "px-1", "proxy_url": PROXY, "periodic": True}
                )
                assert inflight_res["ok"] is True and inflight_res["skipped"] is True and inflight_res["reason"] == "in_flight"
            finally:
                host._token_refreshing.discard(env_id)

            # 5e. refresh_account skips pre-pull_models when oauth_clients configured, strips transient flags from storage, and syncs live token
            write_host_tok("ya29.host-35s", 35)
            acc_synced = {"bytes": None}

            def fake_account_probe(*a, **kw):
                acc_synced["bytes"] = write_host_tok("ya29.host-synced-refresh-account", 3600)
                return {
                    "state": "ok",
                    "email": "host@example.test",
                    "checked_at": "2030-01-01T00:10:00+00:00",
                    "token_refreshed": True,
                }

            with (
                patch.object(host_mod, "_resolve_host_oauth_clients", return_value=fixture_clients),
                patch.object(
                    WindowFixtureHost,
                    "pull_models",
                    side_effect=AssertionError("must not call pull_models before probe_oauth when oauth_clients configured"),
                ),
                patch.object(host_mod, "read_account", side_effect=fake_account_probe),
            ):
                ra_view = host.refresh_account(env, PROXY, auto_pull_models=True)
                assert ra_view.get("token_refreshed") is True
                assert "token_refreshed" not in host.environments[env_id]["account"]
                assert "token_refresh_failed" not in host.environments[env_id]["account"]
                assert shard_tok.read_bytes() == acc_synced["bytes"]
                assert session_tok.read_bytes() == acc_synced["bytes"]


def test_imported_oauth_onboard_user_and_guards():
    # 1. imported=True un-onboarded account triggers onboardUser + re-checks loadCodeAssist
    calls = []
    load_count = 0

    def fake_imported_onboard_ok(proxy_url, url, header=None, body=None, *, timeout=10):
        nonlocal load_count
        calls.append((url, body, timeout))
        if url == account_mod.GOOGLE_USERINFO:
            return 200, {"email": "imported-new@example.test"}
        if url.endswith("loadCodeAssist"):
            load_count += 1
            if load_count == 1:
                return 200, {
                    "allowedTiers": [
                        {"id": "free-tier", "name": "Google AI Standard", "isDefault": True}
                    ]
                }
            assert timeout == 10
            return 200, {
                "cloudaicompanionProject": "proj-imported-onboarded",
                "currentTier": {"id": "free-tier", "name": "Google AI Standard"},
                "paidTier": {"id": "g1-pro-tier", "name": "Google AI Pro"},
            }
        if url.endswith("onboardUser"):
            assert timeout == 10
            assert body["tierId"] == "free-tier"
            assert body["metadata"]["ideType"] == "ANTIGRAVITY"
            return 200, {"done": True, "response": {"cloudaicompanionProject": {"id": "proj-imported-onboarded"}}}
        if url.endswith("fetchAvailableModels"):
            assert body == {"project": "proj-imported-onboarded"}
            return 200, {"models": {"gemini-3-pro": {"modelProvider": "MODEL_PROVIDER_GOOGLE"}}}
        if url.endswith("retrieveUserQuotaSummary"):
            assert body == {"project": "proj-imported-onboarded"}
            return 200, {"groups": []}
        raise AssertionError(f"unexpected URL: {url}")

    with patch.object(account_mod, "get_json", side_effect=fake_imported_onboard_ok):
        res_ok = account_mod.probe_oauth_token(
            PROXY,
            {"token": {"access_token": "ya29.imported-new", "expiry": "2035-01-01T00:00:00Z"}},
            imported=True,
        )
    assert res_ok["state"] == "ok", res_ok
    assert res_ok["email"] == "imported-new@example.test"
    assert res_ok["project_id"] == "proj-imported-onboarded"
    assert res_ok["plan"] == "Google AI Pro"
    assert res_ok["plan_id"] == "g1-pro-tier"
    assert res_ok["tos_accepted"] is True
    assert res_ok["models"] == ["gemini-3-pro"]
    assert load_count == 2
    assert sum(1 for url, _, _ in calls if url.endswith("onboardUser")) == 1

    # 2. imported=True onboardUser 429 -> error + rate_limited without firing models/summary
    calls_429 = []

    def fake_imported_onboard_429(proxy_url, url, header=None, body=None, *, timeout=10):
        calls_429.append(url)
        if url == account_mod.GOOGLE_USERINFO:
            return 200, {"email": "imported-429@example.test"}
        if url.endswith("loadCodeAssist"):
            return 200, {"allowedTiers": [{"id": "free-tier", "isDefault": True}]}
        if url.endswith("onboardUser"):
            return 429, {"error": {"code": 429, "message": "onboard rate limited"}}
        raise AssertionError(f"unexpected URL after imported onboardUser 429: {url}")

    with patch.object(account_mod, "get_json", side_effect=fake_imported_onboard_429):
        res_429 = account_mod.probe_oauth_token(
            PROXY,
            {"token": {"access_token": "ya29.imported-429", "expiry": "2035-01-01T00:00:00Z"}},
            imported=True,
        )
    assert res_429["state"] == "error"
    assert res_429["http_status"] == 429
    assert res_429["error_code"] == "gemini_quota_exhausted"
    assert res_429["error_kind"] == "rate_limited"
    assert not any(u.endswith("fetchAvailableModels") or u.endswith("retrieveUserQuotaSummary") for u in calls_429)

    # 2b. imported=True re-check loadCodeAssist 429 after onboardUser 200 -> rate_limited without firing models/summary
    recheck_count = 0

    def fake_imported_recheck_429(proxy_url, url, header=None, body=None, *, timeout=10):
        nonlocal recheck_count
        if url == account_mod.GOOGLE_USERINFO:
            return 200, {"email": "imported-recheck429@example.test"}
        if url.endswith("loadCodeAssist"):
            recheck_count += 1
            if recheck_count == 1:
                return 200, {"allowedTiers": [{"id": "free-tier", "isDefault": True}]}
            return 429, {"error": {"code": 429, "message": "recheck rate limited"}}
        if url.endswith("onboardUser"):
            return 200, {"done": True}
        raise AssertionError(f"unexpected URL after recheck 429: {url}")

    with patch.object(account_mod, "get_json", side_effect=fake_imported_recheck_429):
        res_recheck_429 = account_mod.probe_oauth_token(
            PROXY,
            {"token": {"access_token": "ya29.imported-recheck429", "expiry": "2035-01-01T00:00:00Z"}},
            imported=True,
        )
    assert res_recheck_429["state"] == "error"
    assert res_recheck_429["http_status"] == 429
    assert res_recheck_429["error_kind"] == "rate_limited"

    # 3. imported=True onboardUser 401/403 -> reauth_required (preserving 403 eligibility metadata)
    for status_code, payload, expected_code, expected_elig in (
        (401, {"error": {"code": 401, "message": "revoked"}}, "gemini_oauth_required", None),
        (
            403,
            {"error": {"code": 403, "message": "ToS disabled", "details": [{"reason": "TOS_VIOLATION"}]}},
            "gemini_account_ineligible",
            "ineligible",
        ),
    ):
        def fake_onboard_auth_err(proxy_url, url, header=None, body=None, *, timeout=10, _st=status_code, _pl=payload):
            if url == account_mod.GOOGLE_USERINFO:
                return 200, {"email": "imported-autherr@example.test"}
            if url.endswith("loadCodeAssist"):
                return 200, {"allowedTiers": [{"id": "free-tier", "isDefault": True}]}
            if url.endswith("onboardUser"):
                return _st, _pl
            raise AssertionError(f"must not call {url} after onboardUser {_st}")

        with patch.object(account_mod, "get_json", side_effect=fake_onboard_auth_err):
            res_auth = account_mod.probe_oauth_token(
                PROXY,
                {"token": {"access_token": "ya29.imported-autherr", "expiry": "2035-01-01T00:00:00Z"}},
                imported=True,
            )
        assert res_auth["state"] == "reauth_required", res_auth
        assert res_auth["http_status"] == status_code
        assert res_auth["error_code"] == expected_code
        assert res_auth.get("eligibility") == expected_elig

    # 4. imported=True with existing paidTier or currentTier must NOT call onboardUser
    for tier_payload in (
        {"paidTier": {"id": "g1-pro-tier", "name": "Google AI Pro"}, "allowedTiers": [{"id": "free-tier", "isDefault": True}]},
        {"currentTier": {"id": "free-tier", "name": "Google AI Standard"}, "allowedTiers": [{"id": "free-tier", "isDefault": True}]},
    ):
        seen_urls = []

        def fake_already_onboarded(proxy_url, url, header=None, body=None, *, timeout=10, _tp=tier_payload):
            seen_urls.append(url)
            if url == account_mod.GOOGLE_USERINFO:
                return 200, {"email": "already@example.test"}
            if url.endswith("loadCodeAssist"):
                return 200, {"cloudaicompanionProject": "proj-existing", **_tp}
            if url.endswith("fetchAvailableModels"):
                return 200, {"models": {"gemini-3-pro": {}}}
            if url.endswith("retrieveUserQuotaSummary"):
                return 200, {"groups": []}
            raise AssertionError(f"unexpected URL for already-onboarded imported account: {url}")

        with patch.object(account_mod, "get_json", side_effect=fake_already_onboarded):
            res_existing = account_mod.probe_oauth_token(
                PROXY,
                {"token": {"access_token": "ya29.imported-existing", "expiry": "2035-01-01T00:00:00Z"}},
                imported=True,
            )
        assert res_existing["state"] == "ok"
        assert not any(u.endswith("onboardUser") for u in seen_urls)

    # 5. imported=True blocked by ineligibleTiers must NOT call onboardUser and preserves classification
    valid_url = "https://accounts.google.com/v3/signin/continue?plt=imported-verify"
    for ineligible_entry, expected_elig, expected_url in (
        ({"reasonCode": "VALIDATION_REQUIRED", "validationUrl": valid_url}, "verification_required", valid_url),
        ({"reasonCode": "UNSUPPORTED_REGION"}, "location_unsupported", None),
        ({"reasonCode": "TOS_VIOLATION"}, "ineligible", None),
    ):
        seen_urls = []

        def fake_ineligible_imported(proxy_url, url, header=None, body=None, *, timeout=10, _ie=ineligible_entry):
            seen_urls.append(url)
            if url == account_mod.GOOGLE_USERINFO:
                return 200, {"email": "blocked-imp@example.test"}
            if url.endswith("loadCodeAssist"):
                return 200, {
                    "allowedTiers": [{"id": "free-tier", "isDefault": True}],
                    "ineligibleTiers": [_ie],
                }
            if url.endswith("fetchAvailableModels"):
                return 200, {"models": {}}
            raise AssertionError(f"unexpected URL for blocked imported account: {url}")

        with patch.object(account_mod, "get_json", side_effect=fake_ineligible_imported):
            res_blocked = account_mod.probe_oauth_token(
                PROXY,
                {"token": {"access_token": "ya29.imported-blocked", "expiry": "2035-01-01T00:00:00Z"}},
                imported=True,
            )
        assert res_blocked["state"] == "ok"
        assert res_blocked["eligibility"] == expected_elig
        assert res_blocked.get("validation_url") == expected_url
        assert not any(u.endswith("onboardUser") for u in seen_urls)

    # 6. probe_oauth_refresh_import on an un-onboarded RT triggers onboardUser + persists tos_accepted=True
    rt_calls = []
    rt_loads = 0

    def fake_rt_onboard(proxy_url, url, header=None, body=None, *, timeout=10):
        nonlocal rt_loads
        rt_calls.append(url)
        if url == account_mod.GOOGLE_USERINFO:
            return 200, {"email": "rt-fresh@example.test"}
        if url.endswith("loadCodeAssist"):
            rt_loads += 1
            if rt_loads == 1:
                return 200, {"allowedTiers": [{"id": "free-tier", "isDefault": True}]}
            return 200, {
                "cloudaicompanionProject": "proj-rt-onboarded",
                "currentTier": {"id": "free-tier", "name": "Google AI Standard"},
            }
        if url.endswith("onboardUser"):
            return 200, {"done": True, "response": {"cloudaicompanionProject": {"id": "proj-rt-onboarded"}}}
        if url.endswith("fetchAvailableModels"):
            return 200, {"models": {"gemini-3-pro": {}}}
        if url.endswith("retrieveUserQuotaSummary"):
            return 200, {"groups": []}
        raise AssertionError(f"unexpected URL in RT onboard test: {url}")

    oauth_cfg = {
        "KIN_GEMINI_OAUTH_CONSUMER_CLIENT_ID": "cid-consumer.apps.googleusercontent.com",
        "KIN_GEMINI_OAUTH_CONSUMER_CLIENT_SECRET": "sec-consumer",
    }
    with (
        patch.object(
            account_mod,
            "post_form_json",
            return_value=(200, {"access_token": "ya29.rt-fresh", "expires_in": 3600, "token_type": "Bearer"}),
        ),
        patch.object(account_mod, "get_json", side_effect=fake_rt_onboard),
    ):
        rt_res = account_mod.probe_oauth_refresh_import(
            PROXY,
            {"refresh_token": "1//06FreshOnboardRt_12345"},
            oauth_clients=oauth_cfg,
        )
    assert rt_res["account"]["state"] == "ok"
    assert rt_res["account"]["project_id"] == "proj-rt-onboarded"
    assert rt_res["token_doc"]["tos_accepted"] is True
    assert rt_loads == 2
    assert any(u.endswith("onboardUser") for u in rt_calls)

    # 7. Host.probe_imported_account passes timeout=OAUTH_ACCOUNT_READ_TIMEOUT
    host = host_mod.Host.__new__(host_mod.Host)
    host.uid_base = 1000
    seen_timeout = {}

    def fake_read_account(*args, **kwargs):
        seen_timeout["value"] = kwargs.get("timeout")
        return {"state": "ok"}

    with patch.object(host_mod, "read_account", side_effect=fake_read_account):
        host.probe_imported_account(
            0,
            PROXY,
            {"access_token": "ya29.valid", "expiry": time.time() + 3600},
        )
    assert seen_timeout["value"] == host_mod.OAUTH_ACCOUNT_READ_TIMEOUT


if __name__ == "__main__":
    test_account_antigravity_ua_and_auto_onboard()
    test_account_skips_onboard_when_validation_required()
    test_realistic_login_settlement_hostname_and_headless_device_inheritance()
    test_post_oauth_auto_pulls_models_and_refreshes_expired_token()
    test_unsupported_client_fallback_and_distinct_classification()
    test_refresh_token_import_exchanges_and_creates_standard_profile()
    test_default_oauth_elf64_extraction_env_override_and_transport_redaction()
    test_real_account_identity_metadata_and_firebase_redaction()
    test_tier_id_keeps_only_well_formed_google_tier_ids()
    test_read_account_timeout_and_periodic_transient_tolerance()
    test_contract_a_oauth_refresh_classification_pre_refresh_debounce_and_enable()
    test_credential_json_export_and_in_place_rt_reauthorization()
    test_strict_proxy_antigravity_ua_daily_first_and_429_backoff()
    test_proactive_one_minute_refresh_window_locking_backoff_and_live_sync()
    test_imported_oauth_onboard_user_and_guards()
    print("OK")
