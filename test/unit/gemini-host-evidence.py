import json
import tempfile
from hashlib import sha256
from importlib.util import module_from_spec, spec_from_file_location
from pathlib import Path
from types import SimpleNamespace
from unittest.mock import Mock, patch

ROOT = Path(__file__).resolve().parents[2]
spec = spec_from_file_location("gemini_host", ROOT / "scripts/gemini-host.py")
impl = module_from_spec(spec)
spec.loader.exec_module(impl)

API = "gemini-" + "1" * 24
OAUTH = "gemini-" + "2" * 24
PROFILE = "a" * 32
MODEL = "gemini-3-pro"
PROXY = "socks5h://fixture:private-proxy@192.0.2.11:1080"
KEY = "fixture-api-key-not-real"
OAUTH_TOKEN = "fixture-private-oauth-token"
PROMPT, REPLY = "private prompt", "private reply"
STARTED = "2030-01-01T00:00:00+00:00"
FINISHED = "2030-01-01T00:00:01+00:00"
CANCELLED = "gemini_inference_cancelled"
COMPLETION = {"state": "completed", "text": REPLY, "usage": {"total_tokens": 19}}


class FixtureHost(impl.Host):
    fixture_version = "fixture-1"

    def payload_config(self):
        return self.payload, True, self.public_key, None, self.fixture_version

    def payload_identity(self, source, public_key, digest):
        return digest

    def verify_payload(self, source, public_key, install=False):
        return self.fixture_version

    def recover_network(self, env_dir, slot):
        pass

    def oauth_runtime_issue(self):
        return None


def rejects(callback, status, code=None):
    try:
        callback()
    except impl.Failure as error:
        assert (error.status, error.code) == (status, code)
    else:
        raise AssertionError("host accepted a rejected operation")


def evidence(host, identifier=API):
    return host.request("get", {"id": identifier})["last_inference"]


def bound(host, operation, identifier=API, **fields):
    # Test the host operation without the root-only maintenance lock.
    return host._request(
        operation,
        {
            "id": identifier,
            "proxy_id": host.environments[identifier]["proxy_id"],
            "proxy_url": PROXY,
            **fields,
        },
    )


def start(host, identifier=API):
    return {
        "id": identifier,
        **bound(host, "test-chat", identifier, model=MODEL, prompt=PROMPT),
    }


def failure(code):
    return {"state": "failed", "text": "", "error": {"code": code, "message": REPLY}}


with tempfile.TemporaryDirectory(prefix="gemini-evidence-") as temporary:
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
    records = {
        API: {
            "id": API,
            "name": "API",
            "proxy_id": "first",
            "auth_state": "authorized",
            "auth_method": "api_key",
            "updated_at": STARTED,
            "slot": 0,
        },
        OAUTH: {
            "id": OAUTH,
            "name": "OAuth",
            "proxy_id": "first",
            "auth_state": "authorized",
            "auth_method": "oauth",
            "profile": PROFILE,
            "call_models": [MODEL],
            "updated_at": STARTED,
            "slot": 1,
        },
    }
    state_file = directory / "environments.json"
    state_file.write_text(json.dumps(records))
    (directory / API).mkdir()
    (directory / API / "credential.json").write_text(json.dumps({"api_key": KEY}))
    (directory / OAUTH / PROFILE).mkdir(parents=True)

    with (
        patch.object(
            impl, "check_root_owned"
        ),  # Local temp files need not be root-owned.
        patch.object(
            impl, "read_root_file", side_effect=lambda path, limit: path.read_bytes()
        ),
        patch.object(
            impl, "profile_secrets", return_value=((OAUTH_TOKEN,), b"private token")
        ),
        patch.object(impl, "read_account") as upstream,
        patch.object(impl, "invocation_module") as invocation,
        patch.object(impl, "NativeSession") as native_session,
        patch.object(impl, "ResidentTestChatRun") as native,
        patch.object(impl, "Terminal") as login_terminal,
        patch.object(impl, "now", return_value=STARTED) as clock,
    ):
        host = FixtureHost(args)
        api_worker = invocation.return_value.Invocation
        process = Mock()
        process.poll.return_value = {"state": "running", "text": ""}
        api_worker.return_value = process
        native.return_value = process
        warm_session = Mock()
        warm_session.max_concurrency = 1
        warm_session.proxy_hash = sha256(PROXY.encode()).digest()
        warm_session.is_alive.return_value = True
        warm_session.is_severely_unhealthy.return_value = False
        warm_session._last_health_at = float("inf")
        native_session.return_value = warm_session
        initial = host.request("list", {})["environments"]
        assert all(
            e["runtime_ready"] is False and e["last_inference"] is None for e in initial
        )
        upstream.assert_not_called()
        rejects(lambda: start(host), 409, "gemini_model_unavailable")
        api_worker.assert_not_called()
        assert evidence(host) is None

        upstream.return_value = {
            "state": "ok",
            "models": [MODEL],
            "checked_at": STARTED,
        }
        assert bound(host, "models")["last_inference"] is None
        run = start(host)
        running = {
            "state": "running",
            "model": MODEL,
            "started_at": STARTED,
            "finished_at": None,
            "error_code": None,
        }
        assert evidence(host) == running
        assert evidence(host, OAUTH) is None
        rejects(lambda: start(host), 409, "gemini_operation_busy")
        api_worker.assert_called_once()
        assert evidence(host) == running
        listing = host.request("list", {})["environments"]
        assert listing[0]["last_inference"] == running
        first_digest = sha256(PROXY.encode()).hexdigest()
        assert listing[0]["last_inference_proxy_sha256"] == first_digest
        assert "last_inference_proxy_sha256" not in listing[1]
        process.poll.assert_not_called()
        upstream.assert_called_once()  # Only explicit model discovery did upstream work.

        process.poll.return_value = COMPLETION
        clock.return_value = FINISHED
        assert host.request("test-chat-status", run) == COMPLETION
        completed = {**running, "state": "completed", "finished_at": FINISHED}
        assert evidence(host) == completed
        process.close.assert_called_once()
        rejects(
            lambda: bound(host, "test-chat", model="missing-model", prompt=PROMPT),
            409,
            "gemini_model_unavailable",
        )
        assert evidence(host) == completed
        host.runs[API]["deadline"] = 0
        host.cleanup()
        rejects(
            lambda: host.request("test-chat-status", run), 404, "gemini_run_not_found"
        )
        assert evidence(host) == completed

        explicit = "gemini_native_tty_unavailable"
        native.side_effect = impl.Failure(503, explicit)
        rejects(lambda: start(host, OAUTH), 503, explicit)
        assert evidence(host, OAUTH) == {
            **completed,
            "state": "failed",
            "started_at": FINISHED,
            "error_code": explicit,
        }
        assert evidence(host) == completed
        native.side_effect = None

        for code, state, projected in (
            ("gemini_location_unsupported", "failed", "gemini_location_unsupported"),
            (OAUTH_TOKEN, "failed", None),
            (CANCELLED, "cancelled", CANCELLED),
        ):
            run = start(host, OAUTH)
            process.poll.return_value = failure(code)
            host.cleanup()
            assert evidence(host, OAUTH)["state"] == state
            assert evidence(host, OAUTH)["error_code"] == projected
            assert host.request("test-chat-status", run) == failure(
                code
            )  # Existing wire outcome.
            assert host.request("test-chat-cancel", run) == {"cancelled": True}
            assert evidence(host, OAUTH)["state"] == state

        run = start(host)
        process.poll.return_value = {"state": "running", "text": ""}
        host.runs[API]["deadline"] = 0
        assert (
            host.request("test-chat-status", run)["error"]["code"]
            == "gemini_inference_timeout"
        )
        assert evidence(host)["error_code"] == "gemini_inference_timeout"
        run = start(host)
        rejects(
            lambda: host.request("test-chat-cancel", {**run, "run_id": "wrong"}),
            404,
            "gemini_run_not_found",
        )
        assert evidence(host)["state"] == "running"
        assert host.request("test-chat-cancel", run) == {"cancelled": True}
        cancelled = evidence(host)
        assert (
            cancelled["state"] == "cancelled" and cancelled["error_code"] == CANCELLED
        )
        assert cancelled["finished_at"] == FINISHED
        rejects(
            lambda: host.request("test-chat-status", run), 404, "gemini_run_not_found"
        )

        snapshot = json.dumps(host.request("list", {}))
        for private in (
            KEY,
            OAUTH_TOKEN,
            PROMPT,
            REPLY,
            "private-proxy",
            PROFILE,
            run["run_id"],
            "total_tokens",
            "last_inference_binding",
        ):
            assert private not in snapshot
        assert "last_inference" not in state_file.read_text()
        assert FixtureHost(args).request("get", {"id": API})["last_inference"] is None
        assert evidence(host) == cancelled

        rebound = bound(
            host, "proxy-bind", previous_proxy_id="first", proxy_id="second"
        )
        assert rebound["proxy_id"] == "second" and rebound["last_inference"] is None
        assert evidence(host, OAUTH)["state"] == "cancelled"
        assert bound(host, "models")["last_inference"] is None
        run = start(host)
        # A payload version change invalidates active as well as completed evidence.
        host.fixture_version = "fixture-2"
        assert evidence(host) is None and evidence(host, OAUTH) is None
        host.fixture_version = "fixture-1"
        process.poll.return_value = COMPLETION
        assert host.request("test-chat-status", run) == COMPLETION
        assert (
            evidence(host) is None
        )  # An in-flight old binding cannot restore evidence.

        rotated = PROXY.replace("private-proxy", "rotated-proxy")
        run = {
            "id": API,
            **bound(host, "test-chat", model=MODEL, prompt=PROMPT, proxy_url=rotated),
        }
        assert host.request("test-chat-status", run) == COMPLETION
        assert evidence(host)["state"] == "completed"
        assert (
            host.request("get", {"id": API})["last_inference_proxy_sha256"]
            == sha256(rotated.encode()).hexdigest()
        )
        assert host.environments[API]["updated_at"] == FINISHED
        rediscovered = bound(host, "models")
        assert rediscovered["updated_at"] == FINISHED
        assert rediscovered["last_inference"] is None

        run = start(host, OAUTH)
        assert host.request("test-chat-status", run) == COMPLETION
        assert evidence(host, OAUTH)["state"] == "completed"
        oauth_binding = host.view(host.environments[OAUTH])["inference_binding"]
        with patch.object(host, "_profile_token_state", return_value=(True, False)):
            bound(host, "refresh", OAUTH)
        assert host.view(host.environments[OAUTH])["inference_binding"] == oauth_binding
        attempt = "b" * 32
        session_id = "c" * 32
        term_inst = login_terminal.return_value
        term_inst.attempt = attempt
        term_inst.session_id = session_id
        term_inst.deadline = float("inf")
        term_inst.proxy_url = PROXY
        term_inst.login = True
        term_inst.login_committed = False
        term_inst.directory = directory / OAUTH / attempt
        term_inst.directory.mkdir(parents=True, exist_ok=True)
        term_inst.alive.return_value = True
        term_inst.live_profile.return_value = True
        term_inst.relay.return_value = ""
        term_inst.login_ready.return_value = False
        assert (
            host._request(
                "terminal-start",
                {
                    "id": OAUTH,
                    "session_id": session_id,
                    "cols": 80,
                    "rows": 24,
                    "login": True,
                    "proxy_id": "first",
                    "proxy_url": PROXY,
                    "proxy_sha256": sha256(PROXY.encode()).hexdigest(),
                },
            )
            == {"ok": True}
        )
        assert (
            host._request("terminal-io", {"id": OAUTH, "session_id": session_id})
            == {"data": "", "closed": False}
        )
        assert host.view(host.environments[OAUTH])["inference_binding"] == oauth_binding
        term_inst.login_ready.return_value = True
        done_io = host._request("terminal-io", {"id": OAUTH, "session_id": session_id})
        assert done_io["closed"] is True
        assert done_io["login_complete"] is True
        assert host.request("get", {"id": OAUTH})["auth_state"] == "authorized"
        assert evidence(host, OAUTH) is None
        assert host.environments[OAUTH]["profile"] == attempt
        completed_binding = host.view(host.environments[OAUTH])["inference_binding"]
        assert completed_binding != oauth_binding

        start(host)
        assert evidence(host)["state"] == "running"
        host._request("delete", {"id": API})
        assert API not in host.last_inference
        assert [e["id"] for e in host.request("list", {})["environments"]] == [OAUTH]
        rejects(lambda: evidence(host), 404)

# Persistent business evidence has a separate authorization generation: routine
# account checks/model discovery must not erase it, while same-second changes do.
with tempfile.TemporaryDirectory(prefix="gemini-business-evidence-") as temporary:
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
    legacy = {
        "id": API,
        "name": "API",
        "proxy_id": "first",
        "slot": 0,
        "auth_state": "authorized",
        "auth_method": "api_key",
        "call_models": [MODEL],
        "updated_at": STARTED,
    }
    state_file = directory / "environments.json"
    state_file.write_text(json.dumps({API: legacy}))
    (directory / API).mkdir()
    (directory / API / "credential.json").write_text(json.dumps({"api_key": KEY}))
    with (
        patch.object(impl, "check_root_owned"),
        patch.object(
            impl, "read_root_file", side_effect=lambda path, limit: path.read_bytes()
        ),
        patch.object(
            impl,
            "read_account",
            return_value={"state": "ok", "models": [MODEL], "checked_at": FINISHED},
        ),
        patch.object(impl, "now", return_value=FINISHED),
    ):
        host = FixtureHost(args)

        def digest(instance=None):
            return (instance or host).request("get", {"id": API})["inference_binding"]

        before = digest()
        # Actually execute normal account refresh, not only the digest helper.
        bound(host, "refresh")
        assert digest() == before, "normal account refresh invalidated business evidence"
        bound(host, "models")
        assert digest() == before, "model discovery invalidated business evidence"
        host._request("concurrency-set", {"id": API, "max_concurrency": 2})
        assert digest() == before, "concurrency adjustment invalidated business evidence"
        persisted = json.loads(state_file.read_text())[API]
        assert isinstance(persisted.get("business_evidence_generation"), str)
        assert len(persisted["business_evidence_generation"]) == 32
        restarted = FixtureHost(args)
        assert digest(restarted) == before, "process restart invalidated business evidence"

        # Timestamp is deliberately frozen throughout the remaining changes.
        bound(host, "proxy-bind", previous_proxy_id="first", proxy_id="second")
        rebound = digest()
        assert rebound != before
        bound(host, "proxy-bind", previous_proxy_id="second", proxy_id="first")
        assert digest() != before, "same-second round trip resurrected old evidence"
        stable = digest()
        bound(host, "proxy-bind", previous_proxy_id="first", proxy_id="first")
        assert digest() == stable, "no-op proxy bind changed evidence generation"
        rotated = PROXY.replace("private-proxy", "rotated-proxy")
        bound(
            host,
            "proxy-bind",
            previous_proxy_id="first",
            proxy_id="first",
            proxy_url=rotated,
        )
        assert digest() != stable, "same-ID proxy credential change retained evidence"
        assert digest(FixtureHost(args)) == digest()

        # Runtime cache disappears across restarts, but its egress identity must not.
        host = FixtureHost(args)
        before_restart_rebind = digest()
        bound(host, "proxy-bind", previous_proxy_id="first", proxy_id="first")
        assert digest() != before_restart_rebind, "restart hid same-ID proxy change"
        original_egress_binding = digest()
        host = FixtureHost(args)
        bound(
            host,
            "proxy-bind",
            previous_proxy_id="first",
            proxy_id="first",
            proxy_url=rotated,
        )
        assert digest() != before_restart_rebind, (
            "restart round trip resurrected prior proof"
        )
        host = FixtureHost(args)
        bound(host, "proxy-bind", previous_proxy_id="first", proxy_id="first")
        assert digest() != original_egress_binding
        unchanged = digest()
        host = FixtureHost(args)
        bound(host, "refresh")
        assert digest() == unchanged, "same egress refresh after restart invalidated proof"
        host = FixtureHost(args)
        bound(host, "refresh", egress_options={"domain_forward": True})
        assert digest() != unchanged, "same URL changed egress options retained proof"
        inference_snapshot = dict(host.environments[API])
        before_infer = digest()
        host._remember_runtime_proxy(inference_snapshot, rotated)
        after_infer = digest()
        assert after_infer != before_infer, (
            "inference snapshot did not update persisted generation"
        )
        assert digest(FixtureHost(args)) == after_infer
        host._remember_runtime_proxy(inference_snapshot, PROXY)
        assert digest() == after_infer, (
            "stale inference snapshot changed newer authorization binding"
        )
        assert host._runtime_proxy_entry(API)[1] == rotated
        snapshot = json.dumps(host.request("list", {}))
        assert "business_evidence_egress" not in snapshot
        assert "private-proxy" not in state_file.read_text()
        assert "rotated-proxy" not in state_file.read_text()

        generation = host.environments[API]["business_evidence_generation"]
        host.touch_environment(host.environments[API])
        host.save()
        assert host.environments[API]["business_evidence_generation"] != generation
        assert digest(FixtureHost(args)) == digest()
        host._request("disable", {"id": API})
        assert digest() != stable

        # Verify view() keeps models empty when models_discovered is False,
        # OAuth pull_models updates checked_at/data_at even when account.state == "ok",
        # and refresh_account syncs account.models into empty call_models.
        fresh_ts = "2026-12-02T12:34:56Z"
        (directory / OAUTH / PROFILE).mkdir(parents=True, exist_ok=True)
        host.environments[OAUTH] = {
            "id": OAUTH,
            "name": "OAuth",
            "proxy_id": "first",
            "slot": 1,
            "auth_state": "authorized",
            "auth_method": "oauth",
            "profile": PROFILE,
            "call_models": [],
            "updated_at": STARTED,
            "account": {
                "state": "ok",
                "checked_at": STARTED,
                "data_at": STARTED,
                "models": [MODEL],
                "quotas": [],
                "quota_groups": [],
                "credits": [],
            },
        }
        unpulled_view = host.view(host.environments[OAUTH])
        assert unpulled_view["models_discovered"] is False
        assert unpulled_view["models"] == [], (
            f"expected empty models when undiscovered: {unpulled_view['models']}"
        )

        class _FakeModelsRun:
            def __init__(self, models_list):
                self._models_list = models_list
                self.closed = False

            def poll(self):
                return {"state": "completed", "models": list(self._models_list)}

            def close(self):
                self.closed = True

        agy_run = _FakeModelsRun([MODEL, "claude-opus-5-5-high"])
        with (
            patch.object(impl, "now", return_value=fresh_ts),
            patch.object(impl, "profile_secrets", return_value=({"access_token": OAUTH_TOKEN}, b"{}")),
            patch.object(host, "_profile_token_state", return_value=(True, False)),
            patch.object(impl, "Headless", return_value=agy_run) as headless_mock,
            patch.object(host, "_sync_profile_token"),
        ):
            pulled = bound(host, "models", OAUTH)
            assert headless_mock.call_count == 1
            assert agy_run.closed is True
            assert pulled["models_discovered"] is True
            assert pulled["models"] == [MODEL, "claude-opus-5-5-high"]
            assert pulled["account"]["checked_at"] == fresh_ts
            assert pulled["account"]["data_at"] == fresh_ts
            assert host.environments[OAUTH]["account"]["models_source"] == "agy_models"

        # Subsequent refresh_account preserves authoritative agy_models list instead of clobbering with fetchAvailableModels.
        with (
            patch.object(impl, "now", return_value=fresh_ts),
            patch.object(host, "_profile_token_state", return_value=(True, False)),
            patch.object(
                impl,
                "read_account",
                return_value={
                    "state": "ok",
                    "models": ["gemini-legacy-from-api"],
                    "checked_at": fresh_ts,
                    "data_at": fresh_ts,
                },
            ),
        ):
            kept = bound(host, "refresh", OAUTH)
            assert kept["models"] == [MODEL, "claude-opus-5-5-high"]
            assert host.environments[OAUTH]["account"]["models"] == [MODEL, "claude-opus-5-5-high"]
            assert host.environments[OAUTH]["account"]["models_source"] == "agy_models"

        # Reset call_models empty and verify refresh_account populates call_models from account.models when agy cannot run.
        host.environments[OAUTH]["call_models"] = []
        host.environments[OAUTH]["account"].pop("models_source", None)
        with (
            patch.object(impl, "now", return_value=fresh_ts),
            patch.object(host, "_profile_token_state", return_value=(True, False)),
            patch.object(
                impl,
                "read_account",
                return_value={
                    "state": "ok",
                    "models": [MODEL],
                    "checked_at": fresh_ts,
                    "data_at": fresh_ts,
                },
            ),
        ):
            refreshed = bound(host, "refresh", OAUTH)
            assert refreshed["models_discovered"] is True
            assert refreshed["models"] == [MODEL]

        # `agy models` lists text/agent models only. Image-output models that the upstream
        # catalog/quotas list must survive agy model pulls and later account refreshes;
        # call_models feeds both the gateway catalog and the host infer-target gate.
        image_model = "gemini-3.1-flash-image"
        agy_models = [MODEL, "claude-opus-5-5-high"]
        with_image = [*agy_models, image_model]
        upstream_quotas = [
            {"model": MODEL, "remaining_fraction": 0.5, "reset_at": None},
            {"model": image_model, "remaining_fraction": 0.5, "reset_at": None},
            {"model": "gemini-3.1-flash-image-disabled", "remaining_fraction": 1, "reset_at": None},
        ]
        saved_oauth = {key: host.environments[OAUTH][key] for key in ("call_models", "account")}
        host.environments[OAUTH]["call_models"] = []
        host.environments[OAUTH]["account"] = {
            "state": "ok",
            "checked_at": STARTED,
            "data_at": STARTED,
            "models": [MODEL, image_model, "gemini-legacy-from-api"],
            "quotas": upstream_quotas,
        }

        def pull_agy_models(listed):
            with (
                patch.object(impl, "now", return_value=fresh_ts),
                patch.object(impl, "profile_secrets", return_value=({"access_token": OAUTH_TOKEN}, b"{}")),
                patch.object(host, "_profile_token_state", return_value=(True, False)),
                patch.object(impl, "Headless", return_value=_FakeModelsRun(listed)),
                patch.object(host, "_sync_profile_token"),
            ):
                return bound(host, "models", OAUTH)

        def refresh_upstream(upstream):
            with (
                patch.object(impl, "now", return_value=fresh_ts),
                patch.object(host, "_profile_token_state", return_value=(True, False)),
                patch.object(
                    impl,
                    "read_account",
                    return_value={"state": "ok", "checked_at": fresh_ts, "data_at": fresh_ts, **upstream},
                ),
            ):
                return bound(host, "refresh", OAUTH)

        # An empty `agy models` result still fails; upstream image models never mask it.
        rejects(lambda: pull_agy_models([]), 502, "gemini_models_empty")
        assert host.environments[OAUTH]["call_models"] == []

        pulled = pull_agy_models(agy_models)
        assert pulled["models"] == with_image, pulled["models"]
        assert host.environments[OAUTH]["call_models"] == with_image
        oauth_account = host.environments[OAUTH]["account"]
        assert oauth_account["models"] == with_image
        assert oauth_account["models_source"] == "agy_models"
        assert oauth_account["quotas"] == upstream_quotas
        assert {row["id"]: row for row in oauth_account["model_catalog"]}[image_model] == {
            "id": image_model,
            "provider": "google",
            "quota_group": "gemini",
        }

        # A quota-only image model must survive both an agy pull and an upstream refresh.
        host.environments[OAUTH]["call_models"] = agy_models.copy()
        host.environments[OAUTH]["account"]["models"] = agy_models.copy()
        quota_only = pull_agy_models(agy_models)
        assert quota_only["models"] == with_image, quota_only["models"]
        assert host.environments[OAUTH]["call_models"] == with_image
        assert image_model in {row["id"] for row in host.environments[OAUTH]["account"]["model_catalog"]}

        quota_only = refresh_upstream({"models": [MODEL], "quotas": upstream_quotas})
        assert quota_only["models"] == with_image, quota_only["models"]
        assert host.environments[OAUTH]["call_models"] == with_image
        assert image_model in {row["id"] for row in host.environments[OAUTH]["account"]["model_catalog"]}

        # Refresh keeps the agy text list and the image model the upstream read still lists.
        kept = refresh_upstream({"models": [MODEL, image_model, "gemini-legacy-from-api"], "quotas": upstream_quotas})
        assert kept["models"] == with_image, kept["models"]
        assert host.environments[OAUTH]["account"]["models"] == with_image
        assert host.environments[OAUTH]["account"]["models_source"] == "agy_models"

        # A partial read without the upstream model list leaves call_models alone.
        kept = refresh_upstream({"state": "partial"})
        assert kept["models"] == with_image, kept["models"]

        # Upstream stops listing the image model: only it is dropped.
        dropped = refresh_upstream({"models": [MODEL], "quotas": upstream_quotas[:1]})
        assert dropped["models"] == agy_models, dropped["models"]
        assert host.environments[OAUTH]["call_models"] == agy_models

        # An account whose earlier agy pull dropped the image model recovers it on refresh.
        healed = refresh_upstream({"models": [MODEL, image_model], "quotas": upstream_quotas})
        assert healed["models"] == with_image, healed["models"]
        assert host.environments[OAUTH]["call_models"] == with_image
        assert pull_agy_models(agy_models)["models"] == with_image
        host.environments[OAUTH].update(saved_oauth)
        host.save()

        # Verify parse_models & model_catalog_from_slugs on real agy 1.5.22 `agy models` output
        inf_mod = impl.invocation_module()
        real_agy_models_stdout = (
            "Fetching available models...\n"
            "gemini-4-neon-high\tGemini 4 Neon (High)\n"
            "gemini-4-carbon-high\tGemini 4 Carbon (High)\n"
            "gemini-pro-orchestrator-argon\tOrchestrator (Argon)\n"
            "claude-opus-5-5-high\tClaude Opus 5.5 (High)\n"
            "claude-sonnet-5-5-medium\tClaude Sonnet 5.5 (Medium)\n"
        )
        parsed_slugs = inf_mod.parse_models(real_agy_models_stdout)
        assert parsed_slugs == [
            "gemini-4-neon-high",
            "gemini-4-carbon-high",
            "gemini-pro-orchestrator-argon",
            "claude-opus-5-5-high",
            "claude-sonnet-5-5-medium",
        ]
        parsed_cat = {r["id"]: r for r in inf_mod.model_catalog_from_slugs(parsed_slugs)}
        assert parsed_cat["claude-opus-5-5-high"] == {
            "id": "claude-opus-5-5-high",
            "provider": "anthropic",
            "quota_group": "3p",
        }
        assert parsed_cat["gemini-pro-orchestrator-argon"] == {
            "id": "gemini-pro-orchestrator-argon",
            "provider": "google",
            "quota_group": "gemini-argon-wtu",
        }

        # Pro -> Ultra tier upgrade (and force_pull_models=True) must re-pull via agy models
        # or unlock newly returned upstream models instead of keeping frozen Pro call_models.
        import copy as _copy
        saved_upgrade = _copy.deepcopy(host.environments[OAUTH])
        saved_egress = host.egress
        pro_models = ["gemini-3.1-pro-low", "gemini-3.1-pro-high"]
        ultra_models = [*pro_models, "gemini-4-argon-high", "claude-opus-4-6-thinking"]
        host.environments[OAUTH]["call_models"] = pro_models.copy()
        host.environments[OAUTH]["account"] = {
            "state": "ok",
            "plan": "Google AI Pro",
            "plan_id": "g1-pro-tier",
            "models": pro_models.copy(),
            "models_source": "agy_models",
            "model_catalog": [{"id": m, "provider": "google", "quota_group": "gemini"} for m in pro_models],
            "quotas": [],
        }
        agy_ultra_run = _FakeModelsRun(ultra_models)
        with (
            patch.object(impl, "now", return_value=fresh_ts),
            patch.object(impl, "profile_secrets", return_value=({"access_token": OAUTH_TOKEN}, b"{}")),
            patch.object(host, "_profile_token_state", return_value=(True, False)),
            patch.object(host, "oauth_runtime_issue", return_value=None),
            patch.object(
                impl,
                "read_account",
                return_value={
                    "state": "ok",
                    "plan": "Google AI Ultra",
                    "plan_id": "g1-ultra-tier",
                    "models": [*pro_models, "gemini-4-argon-high"],
                    "checked_at": fresh_ts,
                    "data_at": fresh_ts,
                },
            ),
            patch.object(impl, "Headless", return_value=agy_ultra_run) as headless_upgrade_mock,
            patch.object(host, "_sync_profile_token"),
        ):
            host.egress = object()
            upgraded = bound(host, "refresh", OAUTH)
            assert headless_upgrade_mock.call_count == 1
            assert upgraded["models"] == ultra_models, upgraded["models"]
            assert host.environments[OAUTH]["call_models"] == ultra_models
            assert host.environments[OAUTH]["account"]["plan_id"] == "g1-ultra-tier"

        # When agy runtime is unavailable during tier upgrade, merge newly unlocked upstream models.
        host.environments[OAUTH]["call_models"] = pro_models.copy()
        host.environments[OAUTH]["account"] = {
            "state": "ok",
            "plan": "Google AI Pro",
            "plan_id": "g1-pro-tier",
            "models": pro_models.copy(),
            "models_source": "agy_models",
            "model_catalog": [{"id": m, "provider": "google", "quota_group": "gemini"} for m in pro_models],
        }
        with (
            patch.object(impl, "now", return_value=fresh_ts),
            patch.object(host, "_profile_token_state", return_value=(True, False)),
            patch.object(host, "oauth_runtime_issue", return_value="missing"),
            patch.object(
                impl,
                "read_account",
                return_value={
                    "state": "ok",
                    "plan": "Google AI Ultra",
                    "plan_id": "g1-ultra-tier",
                    "models": [*pro_models, "gemini-4-argon-high", "gemini-pro-orchestrator-argon"],
                    "model_catalog": [
                        {"id": "gemini-4-argon-high", "provider": "google", "quota_group": "gemini-argon-wtu"},
                        {"id": "gemini-pro-orchestrator-argon", "provider": "google", "quota_group": "gemini-argon-wtu"},
                    ],
                    "checked_at": fresh_ts,
                    "data_at": fresh_ts,
                },
            ),
        ):
            fallback_upgraded = bound(host, "refresh", OAUTH)
            assert "gemini-4-argon-high" in fallback_upgraded["models"]
            assert "gemini-pro-orchestrator-argon" in fallback_upgraded["models"]
            assert "gemini-4-argon-high" in host.environments[OAUTH]["call_models"]
        host.egress = saved_egress
        host.environments[OAUTH].update(saved_upgrade)
        host.save()

        # Verify POST /usage-probe:
        # 1. Parses real #23 `agy -p /usage --output-format json` payload, persists canonical quota_groups,
        #    preserves existing quotas/models/business_evidence_generation, and syncs refreshed OAuth token.
        # 2. Streaming stderr auth-required immediately kills subprocess (< 1s vs 60s hang), returns 401,
        #    preserves previous quota_groups/quotas, and records usage_probe_error.
        # 3. Failure/timeout preserves previous quota_groups/quotas and records usage_probe_error.
        import subprocess as _sub
        import sys as _sys
        import time as _time

        usage_sample = {
            "status": "SUCCESS",
            "command": {
                "name": "usage",
                "data": {
                    "description": "Quota resets automatically",
                    "groups": [
                        {
                            "name": "Gemini Models",
                            "description": "Models within this group: Gemini 4 Hydrogen",
                            "buckets": [
                                {
                                    "id": "gemini-weekly",
                                    "name": "Weekly Limit Remaining",
                                    "description": "refreshes in 6 days",
                                    "window": "weekly",
                                    "remaining_fraction": 0.9764115810394287,
                                    "reset_time": "2030-12-08T06:24:40Z",
                                },
                                {
                                    "id": "gemini-5h",
                                    "name": "Five Hour Limit Remaining",
                                    "description": "refreshes in 23 minutes",
                                    "window": "5h",
                                    "remaining_fraction": 0.85,
                                    "reset_time": "2030-12-02T07:24:40Z",
                                },
                            ],
                        }
                    ],
                },
            },
        }

        class _FakeUsageRun:
            def __init__(self, proc):
                self.directory = directory / OAUTH / PROFILE
                self.egress = None
                self.host = host
                self._proc = proc
                self._group_stopped = False
                self._stdout_buf = bytearray()
                self._stderr_buf = bytearray()
                self._stderr_line_buf = bytearray()
                self._snapshot = None
                for pipe in (proc.stdout, proc.stderr):
                    if pipe is not None:
                        impl.os.set_blocking(pipe.fileno(), False)

            _kill_proc = impl.UsageProbeHeadless._kill_proc
            _fail_probe = impl.UsageProbeHeadless._fail_probe
            _drain_stream = impl.UsageProbeHeadless._drain_stream
            poll = impl.UsageProbeHeadless.poll

            def close(self, preserve=False):
                self._kill_proc()

        def _spawn_py(code):
            return _sub.Popen(
                [_sys.executable, "-c", code],
                start_new_session=True,
                bufsize=0,
                stdin=_sub.DEVNULL,
                stdout=_sub.PIPE,
                stderr=_sub.PIPE,
            )

        probe_ts = "2026-12-02T15:30:00Z"
        prev_checked_at = host.environments[OAUTH]["account"].get("checked_at")
        host.environments[OAUTH]["account"]["quotas"] = [
            {"model": MODEL, "remaining_fraction": 0.77, "reset_at": "2030-12-03T00:00:00Z"}
        ]
        host.environments[OAUTH]["account"]["state"] = "error"
        before_usage_binding = host.view(host.environments[OAUTH])["inference_binding"]
        synced_tokens = []

        with (
            patch.object(impl, "now", return_value=probe_ts),
            patch.object(
                impl, "profile_secrets", return_value=({"access_token": OAUTH_TOKEN}, b"{}")
            ),
            patch.object(
                host,
                "_sync_profile_token",
                side_effect=lambda env, run, *, initial_bytes: synced_tokens.append((env["id"], initial_bytes)) or True,
            ),
            patch.object(
                host,
                "_start_usage_probe_run",
                side_effect=lambda env, proxy_url, auth, egress_options=None: _FakeUsageRun(
                    _spawn_py(f"import json; print(json.dumps({usage_sample!r}))")
                ),
            ),
        ):
            probe_res = host.request(
                "usage-probe",
                {"id": OAUTH, "proxy_url": PROXY, "timeout_ms": 15000},
            )
            assert probe_res["ok"] is True
            assert probe_res["id"] == OAUTH
            assert probe_res["source"] == "agy_usage"
            assert probe_res["checked_at"] == prev_checked_at
            assert probe_res["data_at"] == probe_ts
            assert probe_res["usage_probed_at"] == probe_ts
            assert len(probe_res["quota_groups"]) == 1
            assert probe_res["quota_groups"][0]["name"] == "Gemini Models"
            assert [w["id"] for w in probe_res["quota_groups"][0]["windows"]] == [
                "gemini-5h",
                "gemini-weekly",
            ]
            assert [w["period"] for w in probe_res["quota_groups"][0]["windows"]] == [
                "5h",
                "weekly",
            ]
            assert probe_res["groups"][0]["description"] == (
                "Models within this group: Gemini 4 Hydrogen"
            )
            assert synced_tokens == [(OAUTH, b"{}")]
            persisted_acc = host.environments[OAUTH]["account"]
            assert persisted_acc["usage_source"] == "agy_usage"
            assert persisted_acc["checked_at"] == prev_checked_at
            assert persisted_acc["state"] == "error"
            assert persisted_acc["usage_probe_error"] is None
            assert persisted_acc["quotas"][0]["remaining_fraction"] == 0.77
            assert host.environments[OAUTH]["call_models"] == [MODEL]
            assert host.view(host.environments[OAUTH])["inference_binding"] == before_usage_binding

        # 2. Auth-required stderr kills 60s blocking child immediately (< 2s) and preserves previous quota_groups!
        auth_err_ts = "2026-12-02T15:31:00Z"
        saved_groups = list(host.environments[OAUTH]["account"]["quota_groups"])
        t0 = _time.monotonic()
        with (
            patch.object(impl, "now", return_value=auth_err_ts),
            patch.object(
                impl, "profile_secrets", return_value=({"access_token": OAUTH_TOKEN}, b"{}")
            ),
            patch.object(
                host,
                "_start_usage_probe_run",
                side_effect=lambda env, proxy_url, auth, egress_options=None: _FakeUsageRun(
                    _spawn_py(
                        "import sys, time; "
                        "sys.stderr.write('Authentication required. Please visit the URL to log in:\\n'); "
                        "sys.stderr.flush(); time.sleep(60)"
                    )
                ),
            ),
        ):
            rejects(
                lambda: host.request("usage-probe", {"id": OAUTH, "proxy_url": PROXY}),
                401,
                "gemini_oauth_required",
            )
        elapsed = _time.monotonic() - t0
        assert elapsed < 3.0, f"auth-required stderr should kill immediately, took {elapsed:.2f}s"
        assert host.environments[OAUTH]["account"]["quota_groups"] == saved_groups
        assert host.environments[OAUTH]["account"]["quotas"][0]["remaining_fraction"] == 0.77
        assert host.environments[OAUTH]["account"]["usage_probe_error"] == {
            "code": "gemini_oauth_required",
            "message": "Sign in to Gemini again to run this diagnostic.",
            "at": auth_err_ts,
        }

        # 3. Non-auth failure preserves previous quota_groups/quotas and records usage_probe_error.
        fail_ts = "2026-12-02T15:32:00Z"
        with (
            patch.object(impl, "now", return_value=fail_ts),
            patch.object(
                impl, "profile_secrets", return_value=({"access_token": OAUTH_TOKEN}, b"{}")
            ),
            patch.object(
                host,
                "_start_usage_probe_run",
                side_effect=lambda env, proxy_url, auth, egress_options=None: _FakeUsageRun(
                    _spawn_py("import sys; sys.stderr.write('proxy connection refused\\n'); sys.exit(1)")
                ),
            ),
        ):
            rejects(
                lambda: host.request("usage-probe", {"id": OAUTH, "proxy_url": PROXY}),
                502,
                "gemini_proxy_error",
            )
        assert host.environments[OAUTH]["account"]["quota_groups"] == saved_groups
        assert host.environments[OAUTH]["account"]["usage_probe_error"]["code"] == "gemini_proxy_error"
        assert host.environments[OAUTH]["account"]["usage_probe_error"]["at"] == fail_ts

        # 4. Hard outer timeout_ms kills hanging child, returns 504 gemini_inference_timeout,
        #    preserves previous quota_groups/quotas, and records usage_probe_error.
        timeout_ts = "2026-12-02T15:33:00Z"
        mono_ticks = iter([1000.0, 1025.0, 1025.0, 1025.0])
        with (
            patch.object(impl, "now", return_value=timeout_ts),
            patch.object(impl.time, "monotonic", side_effect=lambda: next(mono_ticks, 1025.0)),
            patch.object(
                impl, "profile_secrets", return_value=({"access_token": OAUTH_TOKEN}, b"{}")
            ),
            patch.object(
                host,
                "_start_usage_probe_run",
                side_effect=lambda env, proxy_url, auth, egress_options=None: _FakeUsageRun(
                    _spawn_py("import time; time.sleep(60)")
                ),
            ),
        ):
            rejects(
                lambda: host.request("usage-probe", {"id": OAUTH, "proxy_url": PROXY, "timeout_ms": 5000}),
                504,
                "gemini_inference_timeout",
            )
        assert host.environments[OAUTH]["account"]["quota_groups"] == saved_groups
        assert host.environments[OAUTH]["account"]["quotas"][0]["remaining_fraction"] == 0.77
        assert host.environments[OAUTH]["account"]["usage_probe_error"]["code"] == "gemini_inference_timeout"
        assert host.environments[OAUTH]["account"]["usage_probe_error"]["at"] == timeout_ts

        # 5. _sync_profile_token must NOT clobber a concurrently rotated token on disk when
        #    subprocess did not change its copy (initial_bytes == new_bytes) or has an older expiry.
        token_dir = directory / OAUTH / PROFILE / "home" / ".gemini" / "antigravity-cli"
        token_dir.mkdir(parents=True, exist_ok=True)
        run_dir = directory / "usage-run-sync-test"
        run_token_dir = run_dir / "home" / ".gemini" / "antigravity-cli"
        run_token_dir.mkdir(parents=True, exist_ok=True)
        old_bytes = json.dumps(
            {
                "token": {
                    "access_token": "ya29.old-access",
                    "refresh_token": "1//old-refresh",
                    "expiry": "2030-01-01T01:00:00Z",
                }
            }
        ).encode()
        newer_bytes = json.dumps(
            {
                "token": {
                    "access_token": "ya29.new-access",
                    "refresh_token": "1//rotated-refresh",
                    "expiry": "2030-01-01T02:00:00Z",
                }
            }
        ).encode()
        newest_bytes = json.dumps(
            {
                "token": {
                    "access_token": "ya29.newest-access",
                    "refresh_token": "1//newest-refresh",
                    "expiry": "2030-01-01T03:00:00Z",
                }
            }
        ).encode()
        (token_dir / impl.TOKEN_NAME).write_bytes(newer_bytes)
        (run_token_dir / impl.TOKEN_NAME).write_bytes(old_bytes)
        for cli in (token_dir, run_token_dir):
            (cli / impl.TOKEN_NAME).chmod(0o600)
        fake_run = SimpleNamespace(directory=run_dir)
        env_obj = host.environments[OAUTH]
        # This unprivileged fixture owns both profiles. Keep the real file and layout checks.
        token_directory = impl.token_directory
        with (
            patch.object(host, "env_uid", return_value=impl.os.getuid()),
            patch.object(impl, "token_directory", side_effect=lambda p, *, host_uid: token_directory(p)),
            patch.object(impl.os, "chown"),
            patch.object(impl.os, "fchown"),
        ):
            # 5a. Subprocess did not touch token (new_bytes == initial_bytes): must NOT clobber newer disk token.
            assert host._sync_profile_token(env_obj, fake_run, initial_bytes=old_bytes) is False
            assert (token_dir / impl.TOKEN_NAME).read_bytes() == newer_bytes

            # 5b. Subprocess rotated to a token that is still older than concurrent disk refresh: keep disk token.
            slightly_newer = json.dumps(
                {
                    "token": {
                        "access_token": "ya29.mid-access",
                        "refresh_token": "1//mid-refresh",
                        "expiry": "2030-01-01T01:30:00Z",
                    }
                }
            ).encode()
            (run_token_dir / impl.TOKEN_NAME).write_bytes(slightly_newer)
            assert host._sync_profile_token(env_obj, fake_run, initial_bytes=old_bytes) is False
            assert (token_dir / impl.TOKEN_NAME).read_bytes() == newer_bytes

            # 5c. Subprocess rotated to a strictly newer expiry: persist to disk.
            (run_token_dir / impl.TOKEN_NAME).write_bytes(newest_bytes)
            assert host._sync_profile_token(env_obj, fake_run, initial_bytes=old_bytes) is True
            assert (token_dir / impl.TOKEN_NAME).read_bytes() == newest_bytes

            # A markerless profile can recover with just its refresh token.
            refresh_only = json.dumps({"token": {"refresh_token": "1//valid-refresh-token"}}).encode()
            (token_dir / impl.TOKEN_NAME).write_bytes(refresh_only)
            assert host._profile_token_state(env_obj) == (True, True) and host._sync_profile_token(
                env_obj, fake_run, initial_bytes=refresh_only
            )

        # 6. refresh_account preserves agy_usage usage_groups on same tier and does NOT spawn
        #    pull_models (kin-egress) when OAuth refresh fails with grant_revoked.
        ws_groups = [
            {"name": "Gemini Models", "description": "Admin managed", "buckets": []},
            {"name": "Third-Party Models", "description": "Pay-as-you-go", "buckets": []},
        ]
        host.environments[OAUTH]["account"] = {
            "state": "ok",
            "plan": "Gemini Teams Premium",
            "plan_id": "ws-gemini-teams-premium-tier",
            "checked_at": "2030-01-01T00:00:00Z",
            "usage_source": "agy_usage",
            "usage_probed_at": "2030-01-01T00:05:00Z",
            "quota_groups": [],
            "usage_groups": ws_groups,
        }
        with (
            patch.object(host, "_profile_token_state", return_value=(True, False)),
            patch.object(
                impl,
                "read_account",
                return_value={
                    "state": "ok",
                    "plan": "Gemini Teams Premium",
                    "plan_id": "ws-gemini-teams-premium-tier",
                    "checked_at": "2030-01-01T00:10:00Z",
                    "quota_groups": [],
                    "quotas": [{"model": "tab_flash_lite_preview", "remaining_fraction": 1}],
                    "models": ["gemini-4-neon"],
                },
            ),
        ):
            host.refresh_account(host.environments[OAUTH], PROXY, auto_pull_models=False)
        assert host.environments[OAUTH]["account"]["usage_source"] == "agy_usage"
        assert host.environments[OAUTH]["account"]["usage_groups"] == ws_groups
        assert host.environments[OAUTH]["account"]["usage_probed_at"] == "2030-01-01T00:05:00Z"

        # 6b. Confirmed grant_revoked must NEVER spawn pull_models (no kin-egress churn),
        #     and periodic refresh on already reauth_required must skip redundant 2nd confirm.
        host.environments[OAUTH]["auth_state"] = "reauth_required"
        pull_mock = Mock(side_effect=AssertionError("pull_models must not run on grant_revoked"))
        read_mock = Mock(
            return_value={
                "state": "reauth_required",
                "error_code": "gemini_oauth_required",
                "error_kind": "grant_revoked",
                "http_status": 400,
                "checked_at": "2030-01-01T00:15:00Z",
            }
        )
        with (
            patch.object(host, "_profile_token_state", return_value=(True, False)),
            patch.object(host, "pull_models", pull_mock),
            patch.object(impl, "read_account", read_mock),
        ):
            host.refresh_account(
                host.environments[OAUTH], PROXY, auto_pull_models=False, periodic=True
            )
        assert pull_mock.call_count == 0
        assert read_mock.call_count == 1
        assert host.environments[OAUTH]["account"]["error_kind"] == "grant_revoked"

        # 6c. CragDaemonShard.sync_account_token returns False on OSError instead of raising.
        bad_shard = impl.CragDaemonShard.__new__(impl.CragDaemonShard)
        bad_shard._lock = impl.threading.RLock()
        bad_shard.members = {OAUTH}
        bad_shard.accounts_root = Path(temporary) / "missing-accounts-root"
        bad_shard.uid = impl.os.geteuid()
        with patch.object(
            impl, "_open_or_create_dir_fd", side_effect=OSError("permission denied")
        ):
            assert bad_shard.sync_account_token(host.environments[OAUTH], b"{}") is False

        # 6d. _sync_live_runtime_token_status reports (synced_any, all_ok), checks directory inode
        #     equivalence for mounted profiles, and recycles idle workers when requested.
        profile_root = host.directory / OAUTH / host.environments[OAUTH]["profile"]
        profile_alias = Path(temporary) / "profile-alias-link"
        if not profile_alias.exists():
            profile_alias.symlink_to(profile_root)
        lifecycle_calls = []
        fake_shard = SimpleNamespace(
            sync_account_token=Mock(return_value=True),
            account_lifecycle=lambda env_id, action: lifecycle_calls.append(
                ("shard", env_id, action)
            ),
        )
        fake_session = SimpleNamespace(
            profile=profile_alias,
            directory=None,
            home=None,
            account_lifecycle=lambda env_id, action: lifecycle_calls.append(
                ("session", env_id, action)
            ),
        )
        host._account_shard_map = {OAUTH: "shard-1"}
        host.daemon_shards = {"shard-1": fake_shard}
        host.native_sessions = {OAUTH: fake_session}
        with patch.object(impl, "profile_secrets", return_value=(("tok",), b"{}")):
            assert host._sync_live_runtime_token_status(
                host.environments[OAUTH], recycle=True
            ) == (True, True)
        assert ("shard", OAUTH, "recycle") in lifecycle_calls
        assert ("session", OAUTH, "recycle") in lifecycle_calls

        lifecycle_calls.clear()
        fake_shard.sync_account_token.return_value = False
        with patch.object(impl, "profile_secrets", return_value=(("tok",), b"{}")):
            assert host._sync_live_runtime_token_status(
                host.environments[OAUTH], recycle=True
            ) == (True, False)
        assert lifecycle_calls == []

        # 6e. token_refresh_request forwards recycle=(force and recycle) and reports runtime_synced.
        host._account_shard_map = {}
        host.daemon_shards = {}
        host.native_sessions = {}
        host.environments[OAUTH]["auth_state"] = "authorized"
        sync_calls = []

        def fake_sync_status(env_arg, *, recycle=False):
            sync_calls.append((env_arg["id"], recycle))
            return True, False

        with (
            patch.object(
                host,
                "pull_models",
                return_value={"token_refreshed": True, "id": OAUTH},
            ),
            patch.object(host, "_sync_live_runtime_token_status", side_effect=fake_sync_status),
            patch.object(impl, "verify_proxy_sha256"),
            patch.object(impl, "proxy_config"),
        ):
            resp_non_force = host.token_refresh_request(
                {
                    "id": OAUTH,
                    "proxy_id": host.environments[OAUTH]["proxy_id"],
                    "proxy_url": PROXY,
                    "force": False,
                    "recycle": True,
                }
            )
            resp_force = host.token_refresh_request(
                {
                    "id": OAUTH,
                    "proxy_id": host.environments[OAUTH]["proxy_id"],
                    "proxy_url": PROXY,
                    "force": True,
                    "recycle": True,
                }
            )
        assert resp_non_force["runtime_synced"] is False
        assert resp_force["runtime_synced"] is False
        assert sync_calls == [(OAUTH, False), (OAUTH, True)]
