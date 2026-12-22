import errno
import hashlib
import importlib.machinery
import importlib.util
import json
import os
import tempfile
from importlib.util import module_from_spec, spec_from_file_location
from pathlib import Path
from types import SimpleNamespace
from unittest.mock import Mock, patch

ROOT = Path(__file__).resolve().parents[4]
spec = spec_from_file_location("gemini_host", ROOT / "scripts/gemini-host.py")
impl = module_from_spec(spec)
spec.loader.exec_module(impl)

PROXY = "socks5h://fixture:private-proxy@192.0.2.11:1080"


class FixtureHost(impl.Host):
    def payload_config(self):
        return self.payload, True, self.public_key, None, "fixture-1"

    def payload_identity(self, source, public_key, digest):
        return digest

    def verify_payload(self, source, public_key, install=False):
        return "fixture-1"

    def recover_network(self, env_dir, slot):
        pass

    def oauth_runtime_issue(self):
        return None


def make_env(idx):
    env_id = f"gemini-{idx:024x}"
    return env_id, {
        "id": env_id,
        "name": f"Acc {idx}",
        "proxy_id": "px-1",
        "auth_state": "authorized",
        "auth_method": "oauth",
        "profile": "a" * 32,
        "call_models": ["gemini-3-pro"],
        "updated_at": "2030-01-01T00:00:00+00:00",
        "slot": idx,
    }


# 1. Policy normalization accepts both nested routing.json shape and flat shape.
pol = impl.normalize_runtime_policy(
    {
        "pool": {
            "strategy": "fill",
            "accounts_per_daemon": 50,
            "daemon_fault_isolation": True,
            "max_concurrency_per_account": 4,
            "min_warm_slots": 2,
            "circuit_failure_threshold": 5,
        },
        "sticky": {"enabled": True, "ttl_seconds": 1800},
        "shm": {"require_shm": True, "request_mb": 8, "response_mb": 32},
    }
)
assert pol["strategy"] == "fill"
assert pol["accounts_per_daemon"] == 50
assert pol["max_concurrency_per_account"] == 4
assert pol["min_warm_slots"] == 2
assert pol["sticky_ttl_secs"] == 1800
assert pol["shm_request_mb"] == 8
assert pol["shm_response_mb"] == 32

# IMG-6: sharded daemon work_dir (/accounts/<env_id>/work/.craggemini-media) is allowlisted alongside /work.
assert impl.CLI_SETTINGS["verbosity"] == "high", "CLI_SETTINGS must default verbosity to high"
assert impl.NATIVE_CLI_SETTINGS["verbosity"] == "high", "NATIVE_CLI_SETTINGS must default verbosity to high"
allow_rules = set(impl.NATIVE_CLI_SETTINGS["permissions"]["allow"])
for expected_rule in (
    "read_file(/work/.craggemini-media)",
    "read_file(/work/.craggemini-media/*)",
    "read_file(/work/.craggemini-media/**)",
    "read_file(/accounts/*/work/.craggemini-media)",
    "read_file(/accounts/*/work/.craggemini-media/*)",
    "read_file(/accounts/*/work/.craggemini-media/**)",
):
    assert expected_rule in allow_rules, f"missing NATIVE_CLI_SETTINGS allow rule: {expected_rule}"

with tempfile.TemporaryDirectory(prefix="gemini-shards-") as temporary:
    directory = Path(temporary)
    # Create 55 OAuth accounts -> expects 2 shards at default accounts_per_daemon=50.
    records = dict(make_env(i) for i in range(55))
    (directory / "environments.json").write_text(json.dumps(records))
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

    with (
        patch.object(impl, "check_root_owned"),
        patch.object(impl, "read_root_file", side_effect=lambda p, limit: p.read_bytes()),
    ):
        host = FixtureHost(args)
        assert host.runtime_policy["accounts_per_daemon"] == 50
        assert host._use_sharded_daemon() is True
        # UID mapping stays strictly inside [uid_base, uid_base + MAX_NETNS_SLOTS).
        for env in host.environments.values():
            uid = host.env_uid(env)
            assert 1000 <= uid < 1000 + impl.MAX_NETNS_SLOTS

        # 55 accounts deterministically shard into shard-0 (50) and shard-1 (5).
        ids = sorted(records.keys())
        shard0 = [host._shard_id_for_account(eid) for eid in ids[:50]]
        shard1 = [host._shard_id_for_account(eid) for eid in ids[50:]]
        assert set(shard0) == {"shard-0"}
        assert set(shard1) == {"shard-1"}

        # Attach a mock shard and verify apply-policy + daemon-status + daemon-action.
        mock_shard = Mock()
        mock_shard.members = {ids[0]: {}}
        mock_shard.is_alive.return_value = True
        mock_shard.apply_policy.return_value = True
        mock_shard.account_lifecycle.return_value = {"account_id": ids[0], "enabled": False}
        mock_shard.status_view.return_value = {
            "shard_id": "shard-0",
            "kind": "shard",
            "alive": True,
            "ready": True,
            "pid": 4242,
            "capacity": 50,
            "account_count": 1,
            "account_ids": [ids[0]],
            "active_slots": 1,
            "idle_slots": 2,
            "total_slots": 3,
            "circuit_open_accounts": 0,
            "shm_enabled": True,
            "shm_ring_stats": {
                "requests_total": 10,
                "responses_total": 40,
                "request_bytes_total": 4096,
                "response_bytes_total": 16384,
                "crc_errors_total": 0,
                "backpressure_waits_total": 1,
            },
            "policy": impl.runtime_policy_to_kernel_patch(host.runtime_policy),
            "accounts": [],
            "fault_isolated": False,
            "restart_count": 0,
        }
        host.daemon_shards["shard-0"] = mock_shard

        applied = host._request(
            "apply-policy",
            {"policy": {"pool": {"strategy": "round_robin", "accounts_per_daemon": 50}}},
        )
        assert applied["ok"] is True
        assert applied["shards_updated"] == 1
        assert applied["policy"]["strategy"] == "round_robin"
        assert (directory / "runtime-policy.json").exists()
        mock_shard.apply_policy.assert_called_once()

        status = host._request("daemon-status", {})
        assert status["mode"] == "sharded"
        assert status["planned_shards"] == 2
        assert status["authorized_oauth_accounts"] == 55
        assert status["total_active_slots"] == 1
        assert status["total_idle_slots"] == 2
        assert status["shm_ring_stats"]["requests_total"] == 10

        lc = host._request(
            "daemon-action",
            {
                "action": "account_lifecycle",
                "account_id": ids[0],
                "lifecycle_action": "pause",
            },
        )
        assert lc["ok"] is True
        assert lc["result"]["enabled"] is False

        restarted = host._request(
            "daemon-action", {"action": "restart_shard", "shard_id": "shard-0"}
        )
        assert restarted["ok"] is True
        mock_shard.close.assert_called_once()
        assert "shard-0" not in host.daemon_shards

        # Fault isolation: failing shard-0 isolates shard-0 and returns None for fallback,
        # without isolating shard-1.
        with patch.object(
            impl,
            "CragDaemonShard",
            side_effect=impl.Failure(503, "gemini_native_worker_unavailable"),
        ):
            ctx0 = {
                "identifier": ids[0],
                "env": records[ids[0]],
                "proxy_url": PROXY,
                "auth": (("tok",), b"{}"),
                "model": "gemini-3-pro",
            }
            shard, sid = host._acquire_shard_for_account(ctx0)
            assert shard is None
            assert sid == "shard-0"
            assert host._is_shard_isolated("shard-0") is True
            assert host._is_shard_isolated("shard-1") is False

        # Switching accounts_per_daemon=1 enters per_account mode.
        single = host._request("apply-policy", {"policy": {"pool": {"accounts_per_daemon": 1}}})
        assert single["policy"]["accounts_per_daemon"] == 1
        assert host._use_sharded_daemon() is False

        # New accounts inherit Starter capacity until a plan is known.
        assert host.runtime_policy["max_concurrency_per_account"] == 2
        assert host.runtime_policy["max_sessions_per_account"] == 2
        assert impl.env_concurrency({}) == 2
        env0 = host.environments[ids[0]]
        view0 = host.view(env0)
        assert view0["max_concurrency"] == 2
        assert view0["max_sessions"] == 2
        host._request("concurrency-set", {"id": ids[0], "max_concurrency": 2, "max_sessions": 8})
        table = {**impl.CAPACITY_DEFAULTS, "gemini_starter": {"max_concurrency": 4, "max_sessions": 4}}
        stats = host._request("apply-policy", {"policy": {"capacity_defaults": table}, "apply_capacity": True})
        assert stats["capacity_skipped"] == 1
        assert host.view(env0)["max_concurrency"] == 2 and host.view(env0)["max_sessions"] == 8
        host._request("concurrency-set", {"id": ids[0], "max_concurrency": None, "max_sessions": None})
        assert host.view(env0)["max_concurrency"] == 4 and host.view(env0)["max_sessions"] == 4
        host._request("apply-policy", {"policy": {"capacity_defaults": impl.CAPACITY_DEFAULTS}, "apply_capacity": False})

        # An active request below the concurrency cap leaves room for another request.
        host.active_infers[ids[0]] = {"req-live-1": {"cancel_event": Mock()}}
        with patch.object(impl, "profile_secrets", return_value=(("tok",), b"{}")):
            uid, key, auth = host.operation_account(env0, allow_concurrent_infer=True)
            assert key is None and auth is not None
        host.active_infers.pop(ids[0], None)

        # Successful inference clears stale VALIDATION_REQUIRED eligibility & validation_url
        # and prevents refresh_account from re-poisoning the verified account.
        env0["account"] = {
            "state": "ok",
            "eligibility": "verification_required",
            "validation_url": "https://accounts.google.com/v3/signin/continue?plt=1",
            "checked_at": "2030-01-01T00:00:00+00:00",
        }
        cleared = host._clear_eligibility_on_inference_success_locked(ids[0])
        assert cleared is True
        assert "eligibility" not in env0["account"]
        assert "validation_url" not in env0["account"]
        assert "eligibility_verified_at" in env0["account"]

        # Refreshing a verified paid-tier account must not resurrect an advisory
        # validation_url from alternative tiers, while preserving non-verification blocks.
        with (
            patch.object(host, "_profile_token_state", return_value=(False, False)),
            patch.object(
                impl,
                "read_account",
                return_value={
                    "state": "ok",
                    "validation_url": "https://accounts.google.com/v3/signin/continue?plt=paid",
                    "checked_at": "2030-01-01T00:05:00+00:00",
                },
            ),
        ):
            host.refresh_account(env0, PROXY, auto_pull_models=False)
        assert "validation_url" not in env0["account"]
        assert "eligibility_verified_at" in env0["account"]

        with (
            patch.object(host, "_profile_token_state", return_value=(False, False)),
            patch.object(
                impl,
                "read_account",
                return_value={
                    "state": "ok",
                    "eligibility": "location_unsupported",
                    "validation_url": "https://accounts.google.com/v3/signin/continue?plt=loc",
                    "checked_at": "2030-01-01T00:06:00+00:00",
                },
            ),
        ):
            host.refresh_account(env0, PROXY, auto_pull_models=False)
        assert env0["account"].get("eligibility") == "location_unsupported"

        # Periodic eligibility probe clears stale VALIDATION_REQUIRED when inference probe succeeds.
        env1 = host.environments[ids[1]]
        env1["account"] = {
            "state": "ok",
            "eligibility": "verification_required",
            "validation_url": "https://accounts.google.com/v3/signin/continue?plt=2",
            "checked_at": "2030-01-01T00:00:00+00:00",
        }
        host._remember_runtime_proxy(env1, PROXY)
        with (
            patch.object(impl, "profile_secrets", return_value=(("tok",), b"{}")),
            patch.object(host, "refresh_account"),
            patch.object(
                host, "_probe_eligibility_via_inference", return_value=(True, None)
            ) as probe_mock,
        ):
            scheduled = host._schedule_eligibility_probe_locked(ids[1])
            assert scheduled is True
            # Wait briefly for daemon probe thread to finish.
            import time as _t

            deadline = _t.monotonic() + 3.0
            while ids[1] in getattr(host, "_eligibility_probing", set()) and _t.monotonic() < deadline:
                _t.sleep(0.02)
            probe_mock.assert_called_once()
        assert "eligibility" not in env1["account"]
        assert "validation_url" not in env1["account"]
        assert host.last_inference[ids[1]][1]["state"] == "completed"

        # The probe also runs when only account.models knows the models (call_models not pulled yet).
        host._eligibility_probe_next_at.pop(ids[1], None)
        env1["call_models"] = []
        env1["account"] = {
            "state": "ok",
            "eligibility": "verification_required",
            "validation_url": "https://accounts.google.com/v3/signin/continue?plt=3",
            "models": [{"id": "gemini-4-neon"}],
            "checked_at": "2030-01-01T00:00:00+00:00",
        }
        with (
            patch.object(impl, "profile_secrets", return_value=(("tok",), b"{}")),
            patch.object(host, "refresh_account"),
            patch.object(
                host, "_probe_eligibility_via_inference", return_value=(True, None)
            ) as models_only_probe,
        ):
            assert host._schedule_eligibility_probe_locked(ids[1]) is True
            deadline = _t.monotonic() + 3.0
            while ids[1] in getattr(host, "_eligibility_probing", set()) and _t.monotonic() < deadline:
                _t.sleep(0.02)
            models_only_probe.assert_called_once()
        assert "eligibility" not in env1["account"]

        # `clear-eligibility`: the panel's recover (verified=false) and a successful test-chat (verified=true).
        blocked = {
            "state": "ok",
            "eligibility": "verification_required",
            "error_code": "gemini_account_verification_required",
            "error_message": "Verify your account to continue.",
            "http_status": 403,
            "validation_url": "https://accounts.google.com/v3/signin/continue?plt=4",
            "upstream_reason": "VALIDATION_REQUIRED",
            "models": [{"id": "gemini-4-neon"}],
        }
        env1["account"] = dict(blocked)
        recovered = host._request("clear-eligibility", {"id": ids[1], "verified": False})
        assert recovered["cleared"] is True
        for key in ("eligibility", "error_code", "error_message", "http_status", "validation_url", "upstream_reason"):
            assert key not in env1["account"], key
        assert env1["account"]["models"] == [{"id": "gemini-4-neon"}]
        # recover does not claim the account was verified, and on a clean account it does nothing
        assert "eligibility_verified_at" not in env1["account"]
        assert host._request("clear-eligibility", {"id": ids[1], "verified": False})["cleared"] is False
        env1["account"] = dict(blocked)
        assert host._request("clear-eligibility", {"id": ids[1], "verified": True})["cleared"] is True
        assert "eligibility_verified_at" in env1["account"]
        # A successful test-chat vouches for the account even when nothing was marked blocked.
        env1["account"] = {"state": "ok", "models": [{"id": "gemini-4-neon"}]}
        assert host._request("clear-eligibility", {"id": ids[1], "verified": True})["cleared"] is True
        assert "eligibility_verified_at" in env1["account"]
        # An unknown environment is a 404, not a silent success.
        try:
            host._request("clear-eligibility", {"id": "gemini-" + "f" * 24, "verified": True})
            raise AssertionError("expected Failure(404)")
        except impl.Failure as failure:
            assert 404 in failure.args or getattr(failure, "status", None) == 404, failure.args
        # Inference success also clears a residue that is only a 403 status (no eligibility, no known code).
        env1["account"] = {"state": "ok", "http_status": 403, "models": [{"id": "gemini-4-neon"}]}
        assert host._clear_eligibility_on_inference_success_locked(ids[1]) is True
        assert "http_status" not in env1["account"]
        # The HTTP control surface accepts the operation.
        host_source = (ROOT / "scripts/gemini-host.py").read_text()
        allow_list = host_source[host_source.index('if operation not in {\n                "list",\n                "redeem",') :][:1500]
        assert '"clear-eligibility"' in allow_list


# 2. The kernel policy keys #1704 added are withheld from a payload read as older
# than 0.4.5, which is the combination that broke v1.4.193+ against the pinned
# 0.4.4 payload (#1729).
assert impl.kernel_policy_rejected_by_payload("0.4.4") is True
assert impl.kernel_policy_rejected_by_payload("0.4.3") is True
assert impl.kernel_policy_rejected_by_payload("0.3.0") is True
assert impl.kernel_policy_rejected_by_payload("0.4.5") is False
assert impl.kernel_policy_rejected_by_payload("0.4.6") is False
assert impl.kernel_policy_rejected_by_payload("0.5.0") is False
assert impl.kernel_policy_rejected_by_payload("1.0.0") is False
# Double-digit components compare numerically, not lexically.
assert impl.kernel_policy_rejected_by_payload("0.4.10") is False
assert impl.kernel_policy_rejected_by_payload("0.10.0") is False
# A prerelease sorts below its own release, so 0.4.5-rc is not yet 0.4.5.
assert impl.kernel_policy_rejected_by_payload("0.4.5-rc.1") is True
assert impl.kernel_policy_rejected_by_payload("0.4.6-rc.1") is False
# An absent or unreadable version keeps today's behaviour rather than degrading:
# payload_failure() nulls payload_version on a healthy host.
assert impl.kernel_policy_rejected_by_payload(None) is False
assert impl.kernel_policy_rejected_by_payload("") is False
assert impl.kernel_policy_rejected_by_payload("fixture-1") is False
assert impl.kernel_policy_rejected_by_payload("0.4") is False
assert impl.kernel_policy_rejected_by_payload(404) is False

_BASE_CFG = {
    "run_dir": "/tmp/craggemini",
    "timeout_ms": 120000,
    "vm_id": "gemini-1",
    "shm_request_bytes": 4194304,
    "shm_response_bytes": 16777216,
    "strategy": "fill",
    "max_accounts": 1,
    "sticky_enabled": True,
    "sticky_ttl_secs": 1800,
    "require_shm": True,
    "circuit_failure_threshold": 5,
    "circuit_open_ms": 30000,
}

old = impl.strip_unsupported_kernel_policy(dict(_BASE_CFG), "0.4.4")
assert set(old) == {"run_dir", "timeout_ms", "vm_id"}
for field in impl.KERNEL_POLICY_FIELDS:
    assert field not in old
# Keys that already existed before #1704 survive the strip.
assert old["timeout_ms"] == 120000

kept = impl.strip_unsupported_kernel_policy(dict(_BASE_CFG), "0.4.5")
assert kept == _BASE_CFG

# 3. A payload older than 0.4.5 also turns off the shard path rather than being
# handed a shard config with its scheduling keys removed.
with tempfile.TemporaryDirectory(prefix="gemini-gate-") as temporary:
    directory = Path(temporary)
    (directory / "environments.json").write_text(json.dumps(dict([make_env(0)])))
    gate_args = SimpleNamespace(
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
    with (
        patch.object(impl, "check_root_owned"),
        patch.object(impl, "read_root_file", side_effect=lambda p, limit: p.read_bytes()),
    ):
        gate_host = FixtureHost(gate_args)
    assert gate_host.runtime_policy["accounts_per_daemon"] > 1
    gate_host.payload_version = "0.4.5"
    assert gate_host._use_sharded_daemon() is True
    gate_host.payload_version = "0.4.4"
    assert gate_host._use_sharded_daemon() is False
    # An unreadable version leaves the topology as it is today.
    gate_host.payload_version = None
    assert gate_host._use_sharded_daemon() is True

# 4. NativeSession.apply_policy() and CragDaemonShard.apply_policy() must hot-propagate
# session_idle_ttl_secs and min_warm_slots via POST /internal/v1/accounts/<id>/scale.
fake_calls = []


def _fake_worker_json_request(sock, token, method, path, payload=None, timeout=5.0):
    fake_calls.append((method, path, payload))
    return 200, {"ok": True}


with patch.object(impl, "native_module", return_value=SimpleNamespace(worker_json_request=_fake_worker_json_request)):
    # 4a. NativeSession (pool_mode=True)
    ns = impl.NativeSession.__new__(impl.NativeSession)
    ns.host = SimpleNamespace(runtime_policy=dict(impl.DEFAULT_RUNTIME_POLICY))
    ns.environment = {"id": "gemini-111111111111111111111111", "max_concurrency": 3}
    ns.max_concurrency = 3
    ns.pool_mode = True
    ns.native_dir = Path("/tmp/ns-test")
    ns.native_token = "tok"
    ns.is_alive = lambda: True
    assert ns.apply_policy({"pool": {"session_idle_ttl_secs": 90, "min_warm_slots": 1}}) is True
    assert len(fake_calls) == 2
    assert fake_calls[0][0] == "PUT" and fake_calls[0][1] == "/internal/v1/policy"
    assert fake_calls[1][0] == "POST"
    assert fake_calls[1][1] == "/internal/v1/accounts/gemini-111111111111111111111111/scale"
    assert fake_calls[1][2] == {
        "runnable_slots": 3,
        "max_concurrency": 3,
        "min_warm_slots": 1,
        "idle_ttl_secs": 90,
    }

    # 4b. CragDaemonShard (2 members with distinct max_concurrency, clamping min_warm_slots)
    fake_calls.clear()
    import threading as _th

    sh = impl.CragDaemonShard.__new__(impl.CragDaemonShard)
    sh._lock = _th.RLock()
    sh.policy = dict(impl.DEFAULT_RUNTIME_POLICY)
    sh.native_dir = Path("/tmp/sh-test")
    sh.native_token = "tok"
    sh.is_alive = lambda: True
    sh.members = {
        "gemini-222222222222222222222222": {"max_concurrency": 3},
        "gemini-333333333333333333333333": {"max_concurrency": 1},
    }
    assert sh.apply_policy({"pool": {"session_idle_ttl_secs": 90, "min_warm_slots": 2}}) is True
    assert len(fake_calls) == 3
    assert fake_calls[0][0] == "PUT" and fake_calls[0][1] == "/internal/v1/policy"
    scale_by_path = {path: body for method, path, body in fake_calls[1:] if method == "POST"}
    assert scale_by_path["/internal/v1/accounts/gemini-222222222222222222222222/scale"] == {
        "runnable_slots": 3,
        "max_concurrency": 3,
        "min_warm_slots": 2,
        "idle_ttl_secs": 90,
    }
    assert scale_by_path["/internal/v1/accounts/gemini-333333333333333333333333/scale"] == {
        "runnable_slots": 1,
        "max_concurrency": 1,
        "min_warm_slots": 1,
        "idle_ttl_secs": 90,
    }

# 5. License status stat-fingerprinted caching, invalidation, and Google 429 error parsing.
import time as _time

with tempfile.TemporaryDirectory(prefix="gemini-host-lic-cache-") as lic_tmp:
    lic_root = Path(lic_tmp)
    env_id = "gemini-444444444444444444444444"
    lic_dir = lic_root / env_id / "crag-license"
    host_dir = lic_root / "crag-host"
    lic_dir.mkdir(parents=True)
    host_dir.mkdir(parents=True)
    reg_file = lic_dir / "registration.code"
    reg_file.write_text("CRAGS1.v1", encoding="utf-8")

    ch = impl.Host.__new__(impl.Host)
    ch.directory = lic_root
    ch.crag_host_dir = host_dir
    ch.payload_mode = "crag_subscription"
    ch.verified_payload = "v1"
    ch.lock = _th.RLock()
    ch.environments = {
        env_id: {
            "id": env_id,
            "name": "Cache Env",
            "proxy_id": "px-1",
            "slot": 0,
            "auth_method": "oauth",
            "auth_state": "authorized",
            "account": {"state": "ok"},
        }
    }
    ch.native_sessions = {}
    ch.daemon_shards = {}
    ch._account_shard_map = {}
    ch.active_infers = {}
    ch.last_inference = {}
    ch.runtime_policy = dict(impl.DEFAULT_RUNTIME_POLICY)
    ch.payload_state = "installed"
    ch.payload_issue = None
    ch.payload_version = "0.4.10"
    ch.inspect_payload = lambda: None
    ch.oauth_runtime_issue = lambda: None
    ch._profile_credential_health = lambda _env: None
    ch.last_inference_view = lambda _env: {}

    cli_calls = [0]

    def fake_cli(_env, _args, input_code=None):
        cli_calls[0] += 1
        return {"status": "valid", "valid": True, "seat": 1, "expires_at": int(_time.time()) + 3600}

    ch.run_craggemini_license_cli = fake_cli
    res1 = ch.request("list", {})
    res2 = ch.request("list", {})
    assert cli_calls[0] == 1, f"expected cached license_status hit, got {cli_calls[0]} CLI calls"
    assert res1["environments"][0]["crag_license"]["valid"] is True
    assert res2["environments"][0]["crag_license"]["valid"] is True

    # Modifying registration.code changes lstat fingerprint and triggers fresh verification.
    reg_file.write_text("CRAGS1.v2-longer", encoding="utf-8")
    ch.request("list", {})
    assert cli_calls[0] == 2, f"expected cache invalidation on stat change, got {cli_calls[0]}"

    # Google JSON 429 parsing (quotaResetDelay, reason, and content_rejected).
    ms, reason, rejected = impl.Host._parse_google_quota_error(
        {
            "error": {
                "code": 429,
                "status": "RESOURCE_EXHAUSTED",
                "details": [{"reason": "QUOTA_EXHAUSTED", "metadata": {"quotaResetDelay": "1m15s"}}],
            }
        }
    )
    assert (ms, reason, rejected) == (75_000, "QUOTA_EXHAUSTED", False)

    ms2, reason2, rejected2 = impl.Host._parse_google_quota_error(
        {"error": {"code": 429, "status": "RESOURCE_EXHAUSTED", "message": "Resource exhausted"}}
    )
    assert (ms2, reason2, rejected2) == (None, None, True)

# 6. Native body control-char regex fast path & Unix HTTP/1.1 keep-alive connection pool reuse.
clean_body = {"contents": [{"role": "user", "parts": [{"text": "hello\tworld\nline2"}]}]}
extracted = impl.Host._extract_native_turn_body("gemini-3-pro", clean_body)
assert extracted is not None and extracted["contents"][0]["parts"][0]["text"] == "hello\tworld\nline2"
assert impl.Host._extract_native_turn_body(
    "gemini-3-pro", {"contents": [{"role": "user", "parts": [{"text": "bad\x07bell"}]}]}
) is None

import socket as _sock

with patch.object(impl, "check_root_owned"):
    native_mod = impl.native_module()
with tempfile.TemporaryDirectory(prefix="gemini-keepalive-") as ka_tmp:
    sock_path = str(Path(ka_tmp) / "kernel.sock")
    accepted = [0]
    served = [0]
    stop_ka = _th.Event()
    srv = _sock.socket(_sock.AF_UNIX, _sock.SOCK_STREAM)
    srv.bind(sock_path)
    srv.listen(4)
    srv.settimeout(0.5)

    def _serve_keepalive():
        body = b'{"ready":true,"native_pid":42}'
        resp = (
            b"HTTP/1.1 200 OK\r\n"
            b"Content-Type: application/json\r\n"
            b"Connection: keep-alive\r\n"
            + f"Content-Length: {len(body)}\r\n\r\n".encode("ascii")
            + body
        )
        while not stop_ka.is_set():
            try:
                conn, _ = srv.accept()
            except TimeoutError:
                continue
            except OSError:
                break
            accepted[0] += 1
            conn.settimeout(1.0)
            try:
                while not stop_ka.is_set():
                    data = conn.recv(4096)
                    if not data:
                        break
                    served[0] += 1
                    conn.sendall(resp)
            except OSError:
                pass
            finally:
                conn.close()

    t = _th.Thread(target=_serve_keepalive, daemon=True)
    t.start()
    try:
        tok = "a" * 32
        r1 = native_mod.worker_status(sock_path, tok, timeout=1.0)
        r2 = native_mod.worker_status(sock_path, tok, timeout=1.0)
        assert r1 == {"ready": True, "native_pid": 42}
        assert r2 == {"ready": True, "native_pid": 42}
        assert served[0] == 2
        assert accepted[0] == 1, f"expected keep-alive socket reuse (1 accept), got {accepted[0]}"
    finally:
        stop_ka.set()
        srv.close()
        t.join(timeout=2.0)

# 7. P2-A & P2-B: crag_subscription CragDaemonShard per-account license staging/sync + /infer-target.
with tempfile.TemporaryDirectory(prefix="gemini-p2-shard-") as p2_tmp:
    p2_root = Path(p2_tmp)
    env_a_id, env_a = make_env(10)
    env_b_id, env_b = make_env(11)
    for eid, code_val in ((env_a_id, "CRAGS1.seat-a"), (env_b_id, "CRAGS1.seat-b")):
        ldir = p2_root / eid / "crag-license"
        ldir.mkdir(parents=True)
        (ldir / "device.json").write_text('{"device_id":"dev-1"}', encoding="utf-8")
        (ldir / "registration.code").write_text(code_val, encoding="utf-8")

    sh_sub = impl.CragDaemonShard.__new__(impl.CragDaemonShard)
    sh_sub._lock = _th.RLock()
    sh_sub.uid = os.getuid()
    sh_sub.policy = dict(impl.DEFAULT_RUNTIME_POLICY)
    sh_sub.accounts_root = p2_root / "_shards" / "shard-0" / "accounts"
    sh_sub.host = SimpleNamespace(
        directory=p2_root,
        payload_mode="crag_subscription",
    )
    sh_sub.members = {env_a_id: {}, env_b_id: {}}

    with patch.object(impl.os, "chown"):
        sh_sub._sync_account_license_files(env_a)
        sh_sub._sync_account_license_files(env_b)
    staged_a = sh_sub.accounts_root / env_a_id / "crag-license"
    staged_b = sh_sub.accounts_root / env_b_id / "crag-license"
    assert (staged_a / "registration.code").read_text(encoding="utf-8") == "CRAGS1.seat-a"
    assert (staged_b / "registration.code").read_text(encoding="utf-8") == "CRAGS1.seat-b"

    binding_a = sh_sub._account_binding_payload(env_a, PROXY, "gemini-3-pro")
    assert binding_a["vm_id"] == env_a_id
    assert binding_a["license_dir"] == f"/accounts/{env_a_id}/crag-license"

    # Clearing host registration.code for env_a removes ONLY env_a's staged permit; env_b stays intact.
    (p2_root / env_a_id / "crag-license" / "registration.code").unlink()
    with patch.object(impl.os, "chown"):
        sh_sub.sync_account_license(env_a)
    assert not (staged_a / "registration.code").exists()
    assert (staged_b / "registration.code").read_text(encoding="utf-8") == "CRAGS1.seat-b"

    # /infer-target returns direct=True with Unix socket target for warm per-account pool
    # under crag_subscription (sharded daemon is disabled because each environment has its
    # own /etc/machine-id bound to device.json), and direct=True kind=shard under non-subscription.
    sock_file = p2_root / "kernel.sock"
    direct_srv = _sock.socket(_sock.AF_UNIX, _sock.SOCK_STREAM)
    direct_srv.bind(str(sock_file))
    direct_srv.listen(2)
    try:
        p2_host = impl.Host.__new__(impl.Host)
        p2_host.directory = p2_root
        p2_host.payload_mode = "crag_subscription"
        p2_host.payload_version = "0.4.12"
        p2_host.lock = _th.RLock()
        p2_host.environments = {env_a_id: env_a}
        p2_host.runtime_policy = dict(impl.DEFAULT_RUNTIME_POLICY)
        p2_host.daemon_shards = {}
        p2_host.native_sessions = {}
        p2_host._account_shard_map = {}
        p2_host._shard_faults = {}
        p2_host.active_infers = {}
        p2_host.runs = {}
        p2_host.terminals = {}
        p2_host.pending = {}
        p2_host.gateway_gid = None
        p2_host.socket_path = None
        p2_host.operation_account = lambda env, **kw: (os.getuid(), None, (("tok",), b"{}"))

        assert p2_host._use_sharded_daemon() is False
        sub_status = p2_host.daemon_status()
        assert sub_status["mode"] == "per_account"
        assert sub_status["planned_shards"] == 1

        warm_session = SimpleNamespace(
            uid=os.getuid(),
            socket_path=str(sock_file),
            native_token="s" * 40,
            attempt="epoch-session-1",
            pool_mode=True,
            _ever_ready=True,
            is_alive=lambda: True,
            is_severely_unhealthy=lambda: False,
        )
        p2_host._acquire_native_session = lambda ctx: warm_session
        sub_target = p2_host.request(
            "infer-target",
            {
                "id": env_a_id,
                "proxy_id": "px-1",
                "proxy_url": PROXY,
                "model": "gemini-3-pro",
            },
        )
        assert sub_target["direct"] is True
        assert sub_target["kind"] == "session"
        assert sub_target["socket_path"] == str(sock_file)
        assert sub_target["token"] == "s" * 40
        assert sub_target["message_path"] == f"/internal/v1/accounts/{env_a_id}/messages"
        assert sub_target["cancel_path"] == f"/internal/v1/accounts/{env_a_id}/cancel"
        assert sub_target["account_id"] == env_a_id

        p2_host.payload_mode = "signed_manifest"
        assert p2_host._use_sharded_daemon() is True
        warm_shard = SimpleNamespace(
            uid=os.getuid(),
            socket_path=str(sock_file),
            native_token="t" * 40,
            attempt="epoch-direct-1",
            _ever_ready=True,
            is_alive=lambda: True,
            is_severely_unhealthy=lambda: False,
        )
        p2_host._acquire_shard_for_account = lambda ctx: (warm_shard, "shard-0")

        target_info = p2_host.request(
            "infer-target",
            {
                "id": env_a_id,
                "proxy_id": "px-1",
                "proxy_url": PROXY,
                "model": "gemini-3-pro",
            },
        )
        assert target_info["direct"] is True
        assert target_info["kind"] == "shard"
        assert target_info["socket_path"] == str(sock_file)
        assert target_info["token"] == "t" * 40
        assert target_info["message_path"] == f"/internal/v1/accounts/{env_a_id}/messages"
        assert target_info["cancel_path"] == f"/internal/v1/accounts/{env_a_id}/cancel"
        assert target_info["account_id"] == env_a_id
    finally:
        direct_srv.close()

    # Direct runtime directory permissions:
    # 1) _allocate_native_dir creates direct_root with 0o711 (so unprivileged bwrap UIDs
    #    can traverse it) and native_dir with 0o700 (uid:uid) so craggemini's startup
    #    run_dir==0700 check succeeds.
    # 2) _expose_direct_socket transitions native_dir to 0o710 (uid:gateway_gid) and
    #    kernel.sock to 0o660 (uid:gateway_gid) once the worker is ready.
    perm_root = p2_root / "run-gemini"
    perm_root.mkdir(mode=0o755)
    perm_host = impl.Host.__new__(impl.Host)
    perm_host.socket_path = perm_root / "control.sock"
    perm_host.gateway_gid = 995
    chown_calls = []

    def _record_chown(target, uid_val, gid_val):
        chown_calls.append((Path(target), uid_val, gid_val))

    with (
        patch.object(impl, "check_root_owned"),
        patch.object(impl.os, "geteuid", return_value=0),
        patch.object(impl.os, "chown", side_effect=_record_chown),
    ):
        allocated_dir, owns_dir = perm_host._allocate_native_dir(
            os.getuid(), p2_root / "fallback-native", "sh-shard-0-deadbeef01"
        )
        assert owns_dir is True
        assert allocated_dir == perm_root / "d" / "sh-shard-0-deadbeef01"
        assert ((perm_root / "d").stat().st_mode & 0o7777) == 0o711
        assert (allocated_dir.stat().st_mode & 0o7777) == 0o700
        assert (perm_root / "d", 0, 995) in chown_calls
        assert (allocated_dir, os.getuid(), os.getuid()) in chown_calls

        alloc_sock = allocated_dir / "kernel.sock"
        alloc_srv = _sock.socket(_sock.AF_UNIX, _sock.SOCK_STREAM)
        alloc_srv.bind(str(alloc_sock))
        alloc_srv.listen(1)
        try:
            os.chmod(alloc_sock, 0o600)
            chown_calls.clear()
            exposed = perm_host._expose_direct_socket(
                SimpleNamespace(uid=os.getuid(), socket_path=str(alloc_sock))
            )
            assert exposed is True
            assert (allocated_dir.stat().st_mode & 0o7777) == 0o710
            assert (alloc_sock.stat().st_mode & 0o7777) == 0o660
            assert (allocated_dir, os.getuid(), 995) in chown_calls
            assert (alloc_sock, os.getuid(), 995) in chown_calls
        finally:
            alloc_srv.close()

# 8. Startup shard crash keeps exponential backoff and transparently falls back to per-account session.
with tempfile.TemporaryDirectory(prefix="gemini-shard-fallback-") as fb_tmp:
    fb_root = Path(fb_tmp)
    fb_id, fb_env = make_env(20)
    (fb_root / "environments.json").write_text(json.dumps({fb_id: fb_env}))
    fb_args = SimpleNamespace(
        state=fb_root,
        uid_base=1000,
        payload=fb_root / "payload",
        payload_source=None,
        public_key=None,
        default_public_key=None,
        default_release_verifier=None,
        release_verifier=None,
        egress=None,
    )
    with (
        patch.object(impl, "check_root_owned"),
        patch.object(impl, "read_root_file", side_effect=lambda p, limit: p.read_bytes()),
    ):
        fb_host = FixtureHost(fb_args)
        fb_host.payload_mode = "signed_manifest"
        fb_host.payload_version = "0.4.12"

        # 8a. Respawning after a prior fault must NOT reset failures until shard becomes ready.
        ctx_fb = {
            "identifier": fb_id,
            "env": fb_env,
            "proxy_url": PROXY,
            "auth": (("tok",), b"{}"),
            "model": "gemini-3-pro",
            "request_id": "req-fb-1",
            "native_body": {"contents": [{"role": "user", "parts": [{"text": "hi"}]}]},
            "entry": {"cancel_event": _th.Event(), "cancel_fn": None},
        }
        fb_host._record_shard_fault("shard-0")
        assert fb_host._shard_faults["shard-0"]["failures"] == 1
        # Simulate isolation window expiring.
        fb_host._shard_faults["shard-0"]["isolated_until"] = 0.0

        dead_shard = Mock()
        dead_shard.members = {fb_id: {}}
        dead_shard.is_alive.return_value = False
        dead_shard.is_severely_unhealthy.return_value = True
        dead_shard.open_stream.side_effect = native_mod.NativeFailure(
            "gemini_native_worker_unavailable", 503
        )

        class _FakeResp:
            def __init__(self):
                self._chunks = [b'data: {"candidates":[{"finishReason":"STOP"}]}\n\n', b""]

            def read1(self, _n):
                return self._chunks.pop(0) if self._chunks else b""

        class _FakeHandler:
            def __init__(self):
                self.sse_started = False
                self.chunks = []
                self.errors = []

            def begin_sse(self):
                self.sse_started = True

            def write_sse_chunk(self, chunk):
                self.chunks.append(chunk)

            def send_json_error(self, status, code=None, *args, **kwargs):
                self.errors.append((status, code))

        fallback_session = Mock()
        fallback_session.is_alive.return_value = True
        fallback_session.is_severely_unhealthy.return_value = False
        fallback_session.native_diagnostic = None
        fallback_session.open_stream.return_value = (Mock(), _FakeResp())

        handler = _FakeHandler()
        with (
            patch.object(impl, "CragDaemonShard", return_value=dead_shard),
            patch.object(fb_host, "_acquire_native_session", return_value=fallback_session),
            patch.object(impl, "native_module", return_value=native_mod),
            patch.object(impl, "session_diagnostic", return_value=None),
        ):
            state, err_code = fb_host._stream_native_infer(ctx_fb, handler)

        assert (state, err_code) == ("completed", None)
        assert handler.sse_started is True
        assert handler.errors == []
        assert len(handler.chunks) == 1
        assert "shard-0" not in fb_host.daemon_shards
        # failures escalated from 1 -> 2 instead of being reset to 0 on spawn.
        assert fb_host._shard_faults["shard-0"]["failures"] == 2
        assert fb_host._is_shard_isolated("shard-0") is True
        dead_shard.close.assert_called_once()
        fallback_session.open_stream.assert_called_once()

        # 8b. Once a shard succeeds open_stream, failures reset back to 0.
        fb_host._shard_faults["shard-0"]["isolated_until"] = 0.0
        healthy_shard = Mock()
        healthy_shard.members = {fb_id: {}}
        healthy_shard.is_alive.return_value = True
        healthy_shard.is_severely_unhealthy.return_value = False
        healthy_shard.open_stream.return_value = (Mock(), _FakeResp())
        handler2 = _FakeHandler()
        with (
            patch.object(impl, "CragDaemonShard", return_value=healthy_shard),
            patch.object(impl, "native_module", return_value=native_mod),
        ):
            state2, err_code2 = fb_host._stream_native_infer(ctx_fb, handler2)
        assert (state2, err_code2) == ("completed", None)
        assert fb_host._shard_faults["shard-0"]["failures"] == 0
        assert fb_host._is_shard_isolated("shard-0") is False

        # 8c (#2436). Both shard and single-slot _stream_native_infer paths forward strict-int limit/actual.
        ppl_err = native_mod.mapCragWorkerError(
            400,
            {
                "code": "prompt_part_too_long",
                "error": "prompt exceeds single-part limit",
                "limit": 190000,
                "actual": 196215,
            },
        )
        shard_err_calls = []

        class _CapturingHandler(_FakeHandler):
            def send_json_error(self, status, code=None, message=None, **kwargs):
                shard_err_calls.append((status, code, kwargs))

        ppl_shard = Mock()
        ppl_shard.members = {fb_id: {}}
        ppl_shard.is_alive.return_value = True
        ppl_shard.is_severely_unhealthy.return_value = False
        ppl_shard.open_stream.side_effect = ppl_err
        fb_host.daemon_shards["shard-0"] = ppl_shard
        with patch.object(impl, "native_module", return_value=native_mod):
            st_shard, ec_shard = fb_host._stream_native_infer(ctx_fb, _CapturingHandler())
        assert (st_shard, ec_shard) == ("failed", "gemini_invalid_request")
        assert len(shard_err_calls) == 1
        assert shard_err_calls[0][2]["worker_code"] == "prompt_part_too_long"
        assert shard_err_calls[0][2]["limit"] == 190000
        assert shard_err_calls[0][2]["actual"] == 196215

        # Single-slot sibling path (isolate shard so _stream_native_infer falls through to _acquire_native_session).
        fb_host.daemon_shards.pop("shard-0", None)
        fb_host._shard_faults["shard-0"]["isolated_until"] = _time.monotonic() + 300.0
        single_err_calls = []

        class _CapturingSingleHandler(_FakeHandler):
            def send_json_error(self, status, code=None, message=None, **kwargs):
                single_err_calls.append((status, code, kwargs))

        ppl_session = Mock()
        ppl_session.is_alive.return_value = True
        ppl_session.is_severely_unhealthy.return_value = False
        ppl_session.native_diagnostic = None
        ppl_session.open_stream.side_effect = ppl_err
        with (
            patch.object(fb_host, "_acquire_native_session", return_value=ppl_session),
            patch.object(impl, "native_module", return_value=native_mod),
            patch.object(impl, "session_diagnostic", return_value=None),
        ):
            st_single, ec_single = fb_host._stream_native_infer(ctx_fb, _CapturingSingleHandler())
        assert (st_single, ec_single) == ("failed", "gemini_invalid_request")
        assert len(single_err_calls) == 1
        assert single_err_calls[0][2]["worker_code"] == "prompt_part_too_long"
        assert single_err_calls[0][2]["limit"] == 190000
        assert single_err_calls[0][2]["actual"] == 196215

# 9. Step 2: 1800s default TTL alignment + 4-path capability gating against 0.5.7
# #[serde(deny_unknown_fields)] schemas and V2 capabilities (account_rules_v1, acp_process_per_session_v1).
assert impl.NATIVE_SESSION_TTL == 1800
assert impl.DEFAULT_RUNTIME_POLICY["session_idle_ttl_secs"] == 1800
assert impl.DEFAULT_RUNTIME_POLICY["sticky_ttl_secs"] == 1800
assert impl.normalize_runtime_policy()["session_idle_ttl_secs"] == 1800
assert impl.normalize_runtime_policy()["sticky_ttl_secs"] == 1800

with tempfile.TemporaryDirectory(prefix="gemini-cap-gate-4paths-") as cap_tmp:
    cap_root = Path(cap_tmp)
    payload_dir = cap_root / "payload"
    payload_dir.mkdir(parents=True)
    for fname in ("agy", "craggemini", "libagy_bridge.so"):
        (payload_dir / fname).write_text("bin", encoding="utf-8")
    manifest_file = payload_dir / "manifest.json"
    manifest_file.write_text(
        json.dumps({"version": "0.5.7", "capabilities": ["account_pool_v1", "live_control_v1"]}),
        encoding="utf-8",
    )

    cap_env_id, cap_env = make_env(30)
    cap_env["rules_mode"] = "official"
    cap_env["rules_text"] = "Always answer concisely in Markdown."

    cap_policy = impl.normalize_runtime_policy(
        {
            "pool": {
                "max_sessions_per_account": 20,
                "max_live_acp_sessions_per_account": 12,
                "rules_mode": "official",
                "rules_text": "Default policy rules text.",
            }
        }
    )
    assert cap_policy["max_live_acp_sessions_per_account"] == 12
    assert cap_policy["rules_mode"] == "official"
    assert cap_policy["rules_text"] == "Default policy rules text."

    # Zero mode omits rules_text; >24000 UTF-8 bytes or control chars are rejected/omitted.
    zero_pol = impl.normalize_runtime_policy(
        {"pool": {"rules_mode": "zero", "rules_text": "ignored"}}
    )
    assert zero_pol["rules_mode"] == "zero" and "rules_text" not in zero_pol
    assert impl.extract_account_rules_fields({"rules_mode": "official", "rules_text": "x" * 24001}) == {
        "rules_mode": "official"
    }
    assert impl.extract_account_rules_fields({"rules_mode": "official", "rules_text": "bad\x07ctrl"}) == {
        "rules_mode": "official"
    }

    with (
        patch.object(impl, "check_root_owned"),
        patch.object(impl, "read_root_file", side_effect=lambda p, limit: Path(p).read_bytes()),
        patch.object(impl.os, "chown"),
        patch.object(impl, "resolve_bwrap_argv0", return_value="/usr/bin/bwrap"),
    ):
        cap_host = impl.Host.__new__(impl.Host)
        cap_host.directory = cap_root
        cap_host.payload = payload_dir
        cap_host.payload_version = "0.5.7"
        cap_host.payload_mode = "signed_manifest"
        cap_host.crag_host_dir = None
        cap_host.socket_path = None
        cap_host.gateway_gid = None
        cap_host.runtime_policy = dict(cap_policy)
        cap_host.installed_agy_sha256 = lambda: "f" * 64
        cap_host._initial_session_model = lambda _env: "gemini-3.8-flash-medium"
        cap_host.ensure_env_license_dir = lambda env: (
            (cap_root / env["id"] / "crag-license").mkdir(parents=True, exist_ok=True)
            or (cap_root / env["id"] / "crag-license")
        )
        cap_host.spawn = lambda _fn: SimpleNamespace(pid=43210, poll=lambda: None)
        assert cap_host.payload_capabilities() == frozenset({"account_pool_v1", "live_control_v1"})

        class _StubDiag:
            def __init__(self, *_a, **_kw):
                pass

            def close(self):
                pass

        fake_http_calls = []

        def _cap_worker_json_request(_sock, _tok, method, path, payload=None, timeout=5.0):
            fake_http_calls.append((method, path, json.loads(json.dumps(payload))))
            return 200, {"ok": True}

        fake_native_mod = SimpleNamespace(
            ELIGIBILITY_LOG_FILE="eligibility.log",
            EligibilityDiagnostic=_StubDiag,
            read_launcher_exit_detail=lambda *_a: None,
            worker_json_request=_cap_worker_json_request,
        )

        with patch.object(impl, "native_module", return_value=fake_native_mod):
            # Path 1: NativeAgy.launch_cli (0.5.7 without capabilities -> strips new keys).
            na_057 = impl.NativeAgy.__new__(impl.NativeAgy)
            na_057.host = cap_host
            na_057.environment = dict(cap_env)
            na_057.proxy_url = PROXY
            na_057.model = "gemini-3.8-flash-medium"
            na_057.max_concurrency = 4
            na_057.pool_mode = True
            na_057.uid = os.getuid()
            na_057.slot = 0
            na_057.attempt = "attempt057aa"
            na_057.directory = cap_root / "na-057"
            na_057.directory.mkdir(parents=True)
            na_057.launch_cli([], None)
            cfg_057 = json.loads((na_057.native_dir / "kernel.json").read_text(encoding="utf-8"))
            assert set(cfg_057.keys()) <= impl.KERNEL_BASE_CONFIG_FIELDS, set(cfg_057.keys()) - impl.KERNEL_BASE_CONFIG_FIELDS
            assert "max_live_acp_sessions_per_account" not in cfg_057
            assert set(cfg_057["accounts"][0].keys()) <= impl.ACCOUNT_BINDING_BASE_FIELDS
            assert "rules_mode" not in cfg_057["accounts"][0]
            assert "rules_text" not in cfg_057["accounts"][0]
            assert cfg_057["accounts"][0]["session_idle_ttl_secs"] == 1800
            assert cfg_057["sticky_ttl_secs"] == 1800

            # Path 2: CragDaemonShard._start (0.5.7 without capabilities -> strips new keys).
            sh_057 = impl.CragDaemonShard.__new__(impl.CragDaemonShard)
            sh_057._lock = _th.RLock()
            sh_057.host = cap_host
            sh_057.shard_id = "shard-057"
            sh_057.uid = os.getuid()
            sh_057.attempt = "shard057aaaa"
            sh_057.native_token = "t" * 64
            sh_057.policy = dict(cap_policy)
            sh_057.directory = cap_root / "_shards" / "shard-057"
            sh_057.accounts_root = sh_057.directory / "accounts"
            sh_057.members = {}
            sh_057._stage_account_files = lambda *_a, **_kw: None
            sh_057._start([(dict(cap_env), PROXY, (("tok",), b"{}"), "gemini-3.8-flash-medium")])
            sh_cfg_057 = json.loads((sh_057.native_dir / "kernel.json").read_text(encoding="utf-8"))
            assert set(sh_cfg_057.keys()) <= impl.KERNEL_BASE_CONFIG_FIELDS
            assert "max_live_acp_sessions_per_account" not in sh_cfg_057
            assert set(sh_cfg_057["accounts"][0].keys()) <= impl.ACCOUNT_BINDING_BASE_FIELDS
            assert "rules_mode" not in sh_cfg_057["accounts"][0]
            assert "rules_text" not in sh_cfg_057["accounts"][0]

            # Path 3 & 4 under 0.5.7: apply_policy PUT /internal/v1/policy + sync_account POST /internal/v1/accounts.
            fake_http_calls.clear()
            assert sh_057.apply_policy(cap_policy) is True
            put_057 = [b for m, p, b in fake_http_calls if m == "PUT" and p == "/internal/v1/policy"][0]
            assert set(put_057.keys()) == impl.KERNEL_BASE_POLICY_PATCH_FIELDS

            ns_057 = impl.NativeSession.__new__(impl.NativeSession)
            ns_057.host = cap_host
            ns_057.environment = dict(cap_env)
            ns_057.max_concurrency = 4
            ns_057.pool_mode = True
            ns_057.native_dir = cap_root / "ns-057"
            ns_057.native_token = "tok"
            ns_057.is_alive = lambda: True
            fake_http_calls.clear()
            assert ns_057.apply_policy(cap_policy) is True
            ns_put_057 = [b for m, p, b in fake_http_calls if m == "PUT" and p == "/internal/v1/policy"][0]
            assert set(ns_put_057.keys()) == impl.KERNEL_BASE_POLICY_PATCH_FIELDS

            _, sync_env = make_env(31)
            sync_env["rules_mode"] = "official"
            sync_env["rules_text"] = "Per-account rules for hot upsert."
            fake_http_calls.clear()
            sh_057.sync_account(sync_env, PROXY, (("tok",), b"{}"), "gemini-3.8-flash-medium")
            post_acc_057 = [b for m, p, b in fake_http_calls if m == "POST" and p == "/internal/v1/accounts"][0]
            assert post_acc_057["auto_calibrate"] is False
            assert set(post_acc_057.keys()) <= (impl.ACCOUNT_BINDING_BASE_FIELDS | {"auto_calibrate"})
            assert "rules_mode" not in post_acc_057
            assert "rules_text" not in post_acc_057

            # Upgrade manifest.json to declare V2 capabilities -> stat cache invalidates automatically
            # and all 4 paths emit capability-gated fields cleanly!
            manifest_file.write_text(
                json.dumps(
                    {
                        "version": "0.6.0",
                        "capabilities": [
                            "account_pool_v1",
                            "live_control_v1",
                            "account_rules_v1",
                            "acp_process_per_session_v1",
                        ],
                    }
                ),
                encoding="utf-8",
            )
            cap_host.set_payload_version("0.6.0")
            assert "account_rules_v1" in cap_host.payload_capabilities()
            assert "acp_process_per_session_v1" in cap_host.payload_capabilities()

            # Path 1 (V2): NativeAgy.launch_cli preserves max_live_acp_sessions_per_account + rules_mode/rules_text.
            na_v2 = impl.NativeAgy.__new__(impl.NativeAgy)
            na_v2.host = cap_host
            na_v2.environment = dict(cap_env)
            na_v2.proxy_url = PROXY
            na_v2.model = "gemini-3.8-flash-medium"
            na_v2.max_concurrency = 4
            na_v2.pool_mode = True
            na_v2.uid = os.getuid()
            na_v2.slot = 1
            na_v2.attempt = "attemptv2aaa"
            na_v2.directory = cap_root / "na-v2"
            na_v2.directory.mkdir(parents=True)
            na_v2.launch_cli([], None)
            cfg_v2 = json.loads((na_v2.native_dir / "kernel.json").read_text(encoding="utf-8"))
            assert cfg_v2["max_live_acp_sessions_per_account"] == 12
            assert cfg_v2["accounts"][0]["rules_mode"] == "official"
            assert cfg_v2["accounts"][0]["rules_text"] == "Always answer concisely in Markdown."

            # High-concurrency regression: max_sessions / max_live_acp_sessions decouple up to 256
            # (matching CRAGGemini 1..=256), while NativeAgy max_queue stays <= 64 even when max_concurrency=64.
            hi_pol = impl.normalize_runtime_policy(
                {
                    "pool": {
                        "max_concurrency_per_account": 64,
                        "max_sessions_per_account": 256,
                        "max_live_acp_sessions_per_account": 300,
                        "max_queue": 64,
                    }
                }
            )
            assert hi_pol["max_concurrency_per_account"] == 64
            assert hi_pol["max_sessions_per_account"] == 256
            assert hi_pol["max_live_acp_sessions_per_account"] == 256
            assert hi_pol["max_queue"] == 64
            cap_host.runtime_policy = dict(hi_pol)
            na_hi = impl.NativeAgy.__new__(impl.NativeAgy)
            na_hi.host = cap_host
            na_hi.environment = dict(cap_env)
            na_hi.proxy_url = PROXY
            na_hi.model = "gemini-3.8-flash-medium"
            na_hi.max_concurrency = 64
            na_hi.pool_mode = True
            na_hi.uid = os.getuid()
            na_hi.slot = 2
            na_hi.attempt = "attempthiq64"
            na_hi.directory = cap_root / "na-hi64"
            na_hi.directory.mkdir(parents=True)
            na_hi.launch_cli([], None)
            cfg_hi = json.loads((na_hi.native_dir / "kernel.json").read_text(encoding="utf-8"))
            assert cfg_hi["max_queue"] == 64, f"max_queue must stay <= 64, got {cfg_hi['max_queue']}"
            assert cfg_hi["max_live_acp_sessions_per_account"] == 256
            unit_example = (ROOT / "deploy" / "gemini-host.service.example").read_text(encoding="utf-8")
            assert "LimitNOFILE=65535:524288" in unit_example
            cap_host.runtime_policy = dict(cap_policy)

            # Path 2 (V2): CragDaemonShard._start preserves top-level & account capability keys.
            sh_v2 = impl.CragDaemonShard.__new__(impl.CragDaemonShard)
            sh_v2._lock = _th.RLock()
            sh_v2.host = cap_host
            sh_v2.shard_id = "shard-v2"
            sh_v2.uid = os.getuid()
            sh_v2.attempt = "shardv2aaaaa"
            sh_v2.native_token = "t" * 64
            sh_v2.policy = dict(cap_policy)
            sh_v2.directory = cap_root / "_shards" / "shard-v2"
            sh_v2.accounts_root = sh_v2.directory / "accounts"
            sh_v2.members = {}
            sh_v2._stage_account_files = lambda *_a, **_kw: None
            sh_v2._start([(dict(cap_env), PROXY, (("tok",), b"{}"), "gemini-3.8-flash-medium")])
            sh_cfg_v2 = json.loads((sh_v2.native_dir / "kernel.json").read_text(encoding="utf-8"))
            assert sh_cfg_v2["max_live_acp_sessions_per_account"] == 12
            assert sh_cfg_v2["accounts"][0]["rules_mode"] == "official"
            assert sh_cfg_v2["accounts"][0]["rules_text"] == "Always answer concisely in Markdown."

            # Path 3 & 4 (V2): live worker _last_health capabilities control PUT /internal/v1/policy & POST /internal/v1/accounts.
            sh_v2._last_health = {
                "ready": True,
                "capabilities": ["account_rules_v1", "acp_process_per_session_v1"],
            }
            fake_http_calls.clear()
            assert sh_v2.apply_policy(cap_policy) is True
            put_v2 = [b for m, p, b in fake_http_calls if m == "PUT" and p == "/internal/v1/policy"][0]
            assert put_v2["max_live_acp_sessions_per_account"] == 12
            assert put_v2["session_idle_ttl_secs"] == 1800
            assert "rules_mode" not in put_v2 and "rules_text" not in put_v2

            fake_http_calls.clear()
            sh_v2.sync_account(sync_env, PROXY, (("tok",), b"{}"), "gemini-3.8-flash-medium")
            post_acc_v2 = [b for m, p, b in fake_http_calls if m == "POST" and p == "/internal/v1/accounts"][0]
            assert post_acc_v2["auto_calibrate"] is False
            assert post_acc_v2["rules_mode"] == "official"
            assert post_acc_v2["rules_text"] == "Per-account rules for hot upsert."

print("OK")

# New worker health fields, old compatibility, explicit zero and unknowns.
for pool, active, idle in [
    ({"total_active_slots": 4, "total_idle_slots": 3}, 4, 3),
    ({"active_slots": 2, "idle_slots": 1}, 2, 1),
    ({"total_active_slots": 0, "active_slots": 8, "total_idle_slots": 0, "idle_slots": 9}, 0, 0),
    ({}, None, None),
    ({"total_active_slots": "4", "active_slots": 8, "total_idle_slots": -1}, None, None),
    ({"total_active_slots": True, "total_idle_slots": 1.5}, None, None),
]:
    shard = impl.CragDaemonShard.__new__(impl.CragDaemonShard)
    shard.shard_id = "fixture"
    shard.policy = {"accounts_per_daemon": 50}
    shard.members = {"env-a": {}}
    shard.process = SimpleNamespace(pid=123)
    shard.started_at = "2026-11-29T00:00:00Z"
    shard.is_alive = lambda: True
    shard.health = lambda **kwargs: {"ready": True, "pool": {**pool, "policy": {"strategy": "fill"}}}
    result = shard.status_view()
    assert result["active_slots"] == active, result
    assert result["idle_slots"] == idle, result
    host = impl.Host.__new__(impl.Host)
    host.daemon_shards = {"fixture": shard}
    host._shard_faults = {}
    host.native_sessions = {"env-b": SimpleNamespace(
        is_alive=lambda: True,
        health=lambda **kwargs: {"pool": {**pool, "policy": {"strategy": "fill"}}},
        native_tui=SimpleNamespace(pid=124),
    )}
    host.environments = {}
    host.runtime_policy = impl.normalize_runtime_policy({})
    host._use_sharded_daemon = lambda: True
    result = host.daemon_status()
    assert result["total_active_slots"] == (2 * active if active is not None else None), result
    assert result["total_idle_slots"] == (2 * idle if idle is not None else None), result

# Unified Windows computer identity: capability gate (account_identity_env_v1),
# atomic persistence, installation_id pre-provisioning, bwrap mounts & legacy fallback,
# Strategy 2A proxy-bind, fingerprint-reset, telemetry-set, and egress IP drift observation.
with tempfile.TemporaryDirectory() as td_id:
    root_id = Path(td_id)
    env_id_u = "gemini-" + "a" * 24
    env_dir_u = root_id / env_id_u
    env_dir_u.mkdir(mode=0o711)
    install_id_v1 = "33333333-3333-4333-8333-333333333301"
    install_id_v2 = "44444444-4444-4444-8444-444444444402"
    profile_v1 = {
        "schema_version": 1,
        "platform": "windows",
        "env_id": env_id_u,
        "seed_id": f"{env_id_u}:198.51.100.10:v1",
        "fingerprint_rev": 1,
        "egress": {
            "bound_ip": "198.51.100.10",
            "request_ip_address": "198.51.100.10",
            "geo": {
                "country": "United States",
                "iso3166": "US",
                "region": "New York",
                "city": "New York",
                "timezone": "America/New_York",
                "locale": "en-US",
                "source": "proxy_geo",
            },
        },
        "device": {
            "hostname": "DESKTOP-WIN01",
            "machine_id": "a" * 32,
            "mac_address": "00:1a:2b:3c:4d:01",
            "hardware_uuid": "11111111-1111-4111-8111-111111111101",
            "hardware_identifier": "22222222-2222-4222-8222-222222222201",
            "device_fingerprint": "f" * 64,
            "installation_id": install_id_v1,
            "clearcut_device_id": install_id_v1,
            "source_profile": "dell-win11",
        },
        "account": {
            "principal_email": "alice@example.test",
            "oauth_client_id": "123.apps.googleusercontent.com",
            "tos_accepted": True,
            "is_gcp_tos": False,
            "has_firebase_id_token": True,
            "firebase_id_token": "SECRET_MUST_BE_STRIPPED",
        },
        "telemetry": {"enabled": True, "mode": "inherit", "clearcut_per_device_sampling": True},
    }
    sysfiles_v1 = {
        "hostname": "DESKTOP-WIN01",
        "machine_id": "a" * 32,
        "timezone": "America/New_York",
        "locale": "en_US.UTF-8",
        "dmi": {"sys_vendor": "Dell Inc.", "../escape": "bad"},
        "hardware": {"en0_mac": "00:1a:2b:3c:4d:01"},
    }
    # Seed host-locked CRAGM1 license machine-id before any computer profile persistence.
    host_license_mid_path = env_dir_u / "machine-id"
    host_license_mid_bytes = ("0" * 32 + "\n").encode("ascii")
    host_license_mid_path.write_bytes(host_license_mid_bytes)
    host_license_mid_path.chmod(0o644)
    host_license_mid_hash = hashlib.sha256(host_license_mid_bytes).hexdigest()

    sanitized_p = impl._persist_computer_files(
        env_dir_u, computer_profile=profile_v1, system_files=sysfiles_v1
    )
    assert "SECRET_MUST_BE_STRIPPED" not in json.dumps(sanitized_p)
    assert "firebase_id_token" not in sanitized_p["account"]
    assert sanitized_p["account"]["has_firebase_id_token"] is True
    assert (env_dir_u / "computer" / "computer-profile.json").is_file()
    assert (env_dir_u / "computer" / "system" / "etc" / "hostname").read_text().strip() == "DESKTOP-WIN01"
    assert (env_dir_u / "computer" / "system" / "etc" / "machine-id").read_text().strip() == "a" * 32
    # CRAGM1 license machine-id at env_dir/machine-id must remain byte-for-byte untouched.
    assert host_license_mid_path.read_bytes() == host_license_mid_bytes
    assert hashlib.sha256(host_license_mid_path.read_bytes()).hexdigest() == host_license_mid_hash
    assert (env_dir_u / "computer" / "system" / "etc" / "timezone").read_text().strip() == "America/New_York"
    assert (env_dir_u / "computer" / "system" / "dmi" / "id" / "sys_vendor").read_text().strip() == "Dell Inc."
    assert not (env_dir_u / "computer" / "system" / "dmi" / "escape").exists()
    # Path traversal timezone is rejected cleanly
    assert impl._valid_iana_timezone("../../etc/passwd") is None
    assert impl._resolve_zoneinfo_file("../../etc/passwd") is None

    # Capability gate: account_identity_env_v1 passes all 6 fields when supported, strips all 6 on legacy payload
    env_obj = {
        "id": env_id_u,
        "name": "u-test",
        "proxy_id": "px-1",
        "slot": 0,
        "max_concurrency": 4,
        "auth_method": "oauth",
        "auth_state": "authorized",
        "computer_profile": sanitized_p,
        "telemetry_enabled": True,
    }
    shard_u = impl.CragDaemonShard.__new__(impl.CragDaemonShard)
    shard_u.shard_id = "shard-u"
    shard_u.uid = os.getuid()
    shard_u.accounts_root = root_id / "accounts"
    shard_u.accounts_root.mkdir(mode=0o700)
    shard_u.policy = impl.DEFAULT_RUNTIME_POLICY
    shard_u.host = SimpleNamespace(directory=root_id, payload_mode="legacy_release", env_uid=lambda _e: os.getuid())

    # Stage account files -> writes installation_id (strict 36B raw ASCII UUID, no \n) to BOTH
    # antigravity-cli & antigravity-ide + stages computer/
    shard_u._stage_account_files(env_obj, (("tok",), b'{"token":{}}'))
    cli_id_file = shard_u.accounts_root / env_id_u / "home" / ".gemini" / "antigravity-cli" / "installation_id"
    ide_id_file = shard_u.accounts_root / env_id_u / "home" / ".gemini" / "antigravity-ide" / "installation_id"
    cli_id_raw = cli_id_file.read_bytes()
    ide_id_raw = ide_id_file.read_bytes()
    assert len(cli_id_raw) == 36 and b"\n" not in cli_id_raw and b"\r" not in cli_id_raw
    assert len(ide_id_raw) == 36 and b"\n" not in ide_id_raw and b"\r" not in ide_id_raw
    assert cli_id_raw == install_id_v1.encode("ascii")
    assert ide_id_raw == install_id_v1.encode("ascii")
    assert (cli_id_file.stat().st_mode & 0o777) == 0o600
    assert (ide_id_file.stat().st_mode & 0o777) == 0o600
    assert (shard_u.accounts_root / env_id_u / "computer" / "computer-profile.json").is_file()

    binding_new = shard_u._account_binding_payload(
        env_obj, PROXY, "gemini-3-pro", capabilities=["account_identity_env_v1"]
    )
    assert binding_new["timezone"] == "America/New_York"
    assert binding_new["locale"] == "en_US.UTF-8"
    assert binding_new["request_ip_address"] == "198.51.100.10"
    assert binding_new["computer_profile_path"] == f"/accounts/{env_id_u}/computer/computer-profile.json"
    assert binding_new["computer_system_dir"] == f"/accounts/{env_id_u}/computer/system"
    assert binding_new["enable_telemetry"] is True

    binding_legacy = shard_u._account_binding_payload(
        env_obj, PROXY, "gemini-3-pro", capabilities=["shm_ring_v2"]
    )
    for k in (
        "timezone",
        "locale",
        "request_ip_address",
        "computer_profile_path",
        "computer_system_dir",
        "enable_telemetry",
    ):
        assert k not in binding_legacy, f"legacy payload must strip {k}"

    # Host operations: Strategy 2A bind_proxy keeps device.*, reset_fingerprint replaces it,
    # set_telemetry toggles enable_telemetry, _observe_egress_ip tracks drift non-fatally.
    h_u = impl.Host.__new__(impl.Host)
    h_u.directory = root_id
    h_u.state_file = root_id / "environments.json"
    h_u.uid_base = os.getuid()
    h_u.environments = {env_id_u: env_obj}
    h_u.runs = {}
    h_u.terminals = {}
    h_u.pending = {}
    h_u.active_infers = {}
    h_u.last_inference = {}
    h_u.native_sessions = {}
    h_u.daemon_shards = {}
    h_u._account_shard_map = {}
    h_u._runtime_proxies = {}
    h_u._egress_ip_observations = {}
    h_u.payload_mode = "legacy_release"
    h_u.payload_version = "0.6.0"
    h_u.runtime_policy = impl.DEFAULT_RUNTIME_POLICY
    h_u._schedule_warm_locked = lambda *_a, **_kw: None
    h_u.save = lambda: None

    # Imported profile gets strict 36B installation_id pre-written (no trailing newline)
    prof_id = h_u._write_imported_profile(
        env_dir_u, os.getuid(), {"token": {"access_token": "ya29.x"}}, installation_id=install_id_v1
    )
    env_obj["profile"] = prof_id
    prof_cli_id_raw = (env_dir_u / prof_id / "home" / ".gemini" / "antigravity-cli" / "installation_id").read_bytes()
    prof_ide_id_raw = (env_dir_u / prof_id / "home" / ".gemini" / "antigravity-ide" / "installation_id").read_bytes()
    assert len(prof_cli_id_raw) == 36 and b"\n" not in prof_cli_id_raw and prof_cli_id_raw == install_id_v1.encode("ascii")
    assert len(prof_ide_id_raw) == 36 and b"\n" not in prof_ide_id_raw and prof_ide_id_raw == install_id_v1.encode("ascii")

    # Strategy 2A bind_proxy updates IP/TZ, preserves device & installation_id
    h_u.bind_proxy(
        env_obj,
        {
            "proxy_id": "px-2",
            "previous_proxy_id": "px-1",
            "proxy_url": PROXY,
            "computer_profile": {
                **sanitized_p,
                "egress": {
                    **sanitized_p["egress"],
                    "request_ip_address": "198.51.100.20",
                    "geo": {**sanitized_p["egress"]["geo"], "timezone": "America/Los_Angeles"},
                },
                "device": {**sanitized_p["device"], "installation_id": "99999999-9999-4999-8999-999999999999"},
            },
            "system_files": {"timezone": "America/Los_Angeles"},
        },
    )
    assert impl.env_effective_request_ip(env_obj) == "198.51.100.20"
    assert impl.env_effective_timezone(env_obj) == "America/Los_Angeles"
    assert impl.env_installation_id(env_obj) == install_id_v1

    # Explicit fingerprint-reset replaces device & installation_id on disk and active profile
    h_u.reset_fingerprint(
        env_obj,
        {
            "computer_profile": {
                **sanitized_p,
                "fingerprint_rev": 2,
                "device": {
                    **sanitized_p["device"],
                    "hostname": "DESKTOP-WIN02",
                    "machine_id": "b" * 32,
                    "installation_id": install_id_v2,
                    "clearcut_device_id": install_id_v2,
                },
            },
            "system_files": {"hostname": "DESKTOP-WIN02", "machine_id": "b" * 32, "timezone": "America/Los_Angeles"},
        },
    )
    assert impl.env_installation_id(env_obj) == install_id_v2
    reset_cli_id_raw = (env_dir_u / prof_id / "home" / ".gemini" / "antigravity-cli" / "installation_id").read_bytes()
    reset_ide_id_raw = (env_dir_u / prof_id / "home" / ".gemini" / "antigravity-ide" / "installation_id").read_bytes()
    assert len(reset_cli_id_raw) == 36 and b"\n" not in reset_cli_id_raw and reset_cli_id_raw == install_id_v2.encode("ascii")
    assert len(reset_ide_id_raw) == 36 and b"\n" not in reset_ide_id_raw and reset_ide_id_raw == install_id_v2.encode("ascii")
    assert (env_dir_u / "computer" / "system" / "etc" / "hostname").read_text().strip() == "DESKTOP-WIN02"
    assert (env_dir_u / "computer" / "system" / "etc" / "machine-id").read_text().strip() == "b" * 32
    # fingerprint/reset must NEVER overwrite or drift top-level CRAGM1 env_dir/machine-id.
    assert host_license_mid_path.read_bytes() == host_license_mid_bytes
    assert hashlib.sha256(host_license_mid_path.read_bytes()).hexdigest() == host_license_mid_hash

    # Outer bwrap (Agy.start) must always mount env_dir/machine-id (NOT computer/system/etc/machine-id)
    # to /etc/machine-id so craggemini CRAGM1 license verification never fails after fingerprint/reset,
    # while keeping non-CRAGM1 computer mounts (/etc/timezone, /etc/kin-dmi, /etc/kin-hardware, /etc/kin-computer).
    captured_bwrap_argv = []
    fake_agy = impl.Agy.__new__(impl.Agy)
    fake_agy.host = SimpleNamespace(
        directory=root_id,
        egress_uid=os.getuid(),
        payload=root_id / "payload",
        ensure_env_machine_id=lambda _e: host_license_mid_path,
        acquire_slot_network=lambda *a, **kw: {
            "lock": None,
            "egress": SimpleNamespace(poll=lambda: None),
            "relay": None,
        },
    )
    fake_agy.environment = env_obj
    fake_agy.slot = 0
    fake_agy.uid = os.getuid()
    fake_agy.directory = env_dir_u / ("terminal-" + "e" * 32)
    fake_agy.profile = env_dir_u / prof_id
    fake_agy.owns_directory = False
    fake_agy.network = ["0", str(os.getuid()), "192.0.2.11", "1080"]
    fake_agy.namespace = "vm2agy0"
    fake_agy.proxy_hash = b"0" * 32
    fake_agy.egress_options = {}
    fake_agy.launch_cli = lambda argv, _size: captured_bwrap_argv.extend(argv)
    fake_agy.start(PROXY, (80, 24))

    ro_binds = {}
    idx = 0
    while idx < len(captured_bwrap_argv) - 2:
        if captured_bwrap_argv[idx] == "--ro-bind":
            ro_binds[captured_bwrap_argv[idx + 2]] = captured_bwrap_argv[idx + 1]
            idx += 3
        else:
            idx += 1
    assert ro_binds.get("/etc/machine-id") == str(host_license_mid_path), (
        f"outer bwrap must bind env_dir/machine-id, got {ro_binds.get('/etc/machine-id')!r}"
    )
    assert ro_binds.get("/etc/machine-id") != str(env_dir_u / "computer" / "system" / "etc" / "machine-id")
    assert ro_binds.get("/etc/timezone") == str(env_dir_u / "computer" / "system" / "etc" / "timezone")
    assert ro_binds.get("/etc/kin-dmi") == str(env_dir_u / "computer" / "system" / "dmi" / "id")
    assert ro_binds.get("/etc/kin-hardware") == str(env_dir_u / "computer" / "system" / "hardware")
    assert ro_binds.get("/etc/kin-computer") == str(env_dir_u / "computer")
    hn_idx = captured_bwrap_argv.index("--hostname")
    assert captured_bwrap_argv[hn_idx + 1] == "DESKTOP-WIN02"

    # telemetry-set toggles enable_telemetry
    h_u.set_telemetry({"id": env_id_u, "telemetry_enabled": False, "telemetry_mode": "disabled"})
    assert impl.env_effective_telemetry(env_obj) is False
    h_u.set_telemetry({"updates": [{"id": env_id_u, "telemetry_enabled": True, "telemetry_mode": "inherit"}]})
    assert impl.env_effective_telemetry(env_obj) is True

    # Egress IP observation logs drift without failing
    h_u._observe_egress_ip(env_obj, {"request_ip_address": "203.0.113.99"})
    assert h_u._egress_ip_observations[env_id_u]["mismatch"] is True
    assert h_u._egress_ip_observations[env_id_u]["observed_ip"] == "203.0.113.99"

    # Legacy env without computer_profile backfilled via bind_proxy preserves full DMI/hardware system files
    legacy_id = "gemini-legacy000000000000000000"
    legacy_dir = root_id / legacy_id
    legacy_dir.mkdir(mode=0o711)
    legacy_env = {
        "id": legacy_id,
        "name": "legacy-no-cp",
        "proxy_id": "px-old",
        "slot": 2,
        "auth_method": "oauth",
        "auth_state": "authorized",
        "account": {"email": "legacy-user@gmail.com"},
        "created_at": impl.now(),
        "updated_at": impl.now(),
    }
    h_u.environments[legacy_id] = legacy_env
    h_u.bind_proxy(
        legacy_env,
        {
            "proxy_id": "px-new",
            "previous_proxy_id": "px-old",
            "proxy_url": PROXY,
            "computer_profile": sanitized_p,
            "system_files": {
                "hostname": "DESKTOP-WIN01",
                "machine_id": "a" * 32,
                "timezone": "America/New_York",
                "locale": "en_US.UTF-8",
                "dmi": {"sys_vendor": "Dell Inc.", "product_name": "OptiPlex 7090"},
                "hardware": {"mac": "02:11:22:33:44:55"},
            },
        },
    )
    assert isinstance(legacy_env.get("computer_profile"), dict)
    assert legacy_env["computer_profile"]["account"]["principal_email"] == "legacy-user@gmail.com"
    assert (legacy_dir / "computer" / "computer-profile.json").is_file()
    assert (legacy_dir / "computer" / "system" / "dmi" / "id" / "sys_vendor").read_text().strip() == "Dell Inc."
    assert (legacy_dir / "computer" / "system" / "hardware" / "mac").read_text().strip() == "02:11:22:33:44:55"

# 10. Security regression: FD-level O_NOFOLLOW / dir_fd symlink refusal in
# _write_agy_installation_ids, _copy_computer_tree_for_uid, and CragDaemonShard._stage_account_files.
import errno as _errno

with tempfile.TemporaryDirectory(prefix="gemini-symlink-sec-") as sec_tmp:
    sec_root = Path(sec_tmp)
    sentinel_dir = sec_root / "host-sentinel-dir"
    sentinel_dir.mkdir(mode=0o750)
    os.chmod(sentinel_dir, 0o750)
    sentinel_keep = sentinel_dir / "keep.txt"
    sentinel_keep.write_text("HOST-DIR-SENTINEL\n", encoding="utf-8")
    os.chmod(sentinel_keep, 0o640)

    sentinel_file = sec_root / "host-sentinel-file"
    sentinel_file.write_text("HOST-FILE-SENTINEL\n", encoding="utf-8")
    os.chmod(sentinel_file, 0o640)

    sentinel_dir_ino = sentinel_dir.stat().st_ino
    sentinel_file_ino = sentinel_file.stat().st_ino
    sec_install_id = "55555555-5555-4555-8555-555555555501"

    def _assert_sentinels_untouched():
        assert (sentinel_dir.stat().st_mode & 0o777) == 0o750
        assert sorted(p.name for p in sentinel_dir.iterdir()) == ["keep.txt"]
        assert sentinel_keep.read_text(encoding="utf-8") == "HOST-DIR-SENTINEL\n"
        assert (sentinel_keep.stat().st_mode & 0o777) == 0o640
        assert sentinel_file.read_text(encoding="utf-8") == "HOST-FILE-SENTINEL\n"
        assert (sentinel_file.stat().st_mode & 0o777) == 0o640

    def _assert_eloop(fn):
        try:
            fn()
        except OSError as err:
            assert err.errno == _errno.ELOOP, f"expected ELOOP, got {err!r}"
        else:
            raise AssertionError("expected ELOOP symlink refusal, but call succeeded")

    fchown_inodes = []

    def _spy_fchown(fd, uid_val, gid_val):
        fchown_inodes.append((os.fstat(fd).st_ino, uid_val, gid_val))

    def _forbid_path_chown(*args, **kwargs):
        raise AssertionError(f"path-based os.chown must not be called: {args!r}")

    with (
        patch.object(impl.os, "geteuid", return_value=0),
        patch.object(impl.os, "chown", side_effect=_forbid_path_chown),
        patch.object(impl.os, "fchown", side_effect=_spy_fchown),
    ):
        # Case 1a: guest home itself is a symlink to host sentinel dir
        home_sym = sec_root / "home-sym"
        home_sym.symlink_to(sentinel_dir)
        _assert_eloop(lambda: impl._write_agy_installation_ids(home_sym, 2001, sec_install_id))
        _assert_sentinels_untouched()

        # Case 1b: guest home/.gemini is a symlink to host sentinel dir
        home_1b = sec_root / "home-1b"
        home_1b.mkdir(mode=0o700)
        (home_1b / ".gemini").symlink_to(sentinel_dir)
        _assert_eloop(lambda: impl._write_agy_installation_ids(home_1b, 2001, sec_install_id))
        _assert_sentinels_untouched()

        # Case 1c: guest home/.gemini/antigravity-cli is a symlink to host sentinel dir
        home_1c = sec_root / "home-1c"
        (home_1c / ".gemini").mkdir(parents=True, mode=0o700)
        (home_1c / ".gemini" / "antigravity-cli").symlink_to(sentinel_dir)
        _assert_eloop(lambda: impl._write_agy_installation_ids(home_1c, 2001, sec_install_id))
        _assert_sentinels_untouched()

        # Case 1d: target installation_id file is a symlink to host sentinel file
        home_1d = sec_root / "home-1d"
        (home_1d / ".gemini" / "antigravity-cli").mkdir(parents=True, mode=0o700)
        (home_1d / ".gemini" / "antigravity-cli" / "installation_id").symlink_to(sentinel_file)
        _assert_eloop(lambda: impl._write_agy_installation_ids(home_1d, 2001, sec_install_id))
        _assert_sentinels_untouched()

        # Case 2: _copy_computer_tree_for_uid refuses destination symlinks & skips source symlinks
        src_comp = sec_root / "src-computer"
        (src_comp / "system" / "etc").mkdir(parents=True, mode=0o755)
        (src_comp / "computer-profile.json").write_text('{"schema_version":1}\n', encoding="utf-8")
        (src_comp / "system" / "etc" / "hostname").write_text("DESKTOP-SEC01\n", encoding="utf-8")
        # Plant symlinks in src tree: must never be followed or copied
        (src_comp / "evil-src-file").symlink_to(sentinel_file)
        (src_comp / "evil-src-dir").symlink_to(sentinel_dir)

        # Case 2a: destination computer dir itself is a symlink to host sentinel dir
        dst_2a = sec_root / "dst-2a-computer"
        dst_2a.symlink_to(sentinel_dir)
        _assert_eloop(lambda: impl._copy_computer_tree_for_uid(src_comp, dst_2a, 2001))
        _assert_sentinels_untouched()

        # Case 2b: destination computer/system subdir is a symlink to host sentinel dir
        dst_2b = sec_root / "dst-2b-computer"
        dst_2b.mkdir(mode=0o755)
        (dst_2b / "system").symlink_to(sentinel_dir)
        _assert_eloop(lambda: impl._copy_computer_tree_for_uid(src_comp, dst_2b, 2001))
        _assert_sentinels_untouched()

        # Case 2c: destination file computer/computer-profile.json is a symlink to host sentinel file
        dst_2c = sec_root / "dst-2c-computer"
        dst_2c.mkdir(mode=0o755)
        (dst_2c / "computer-profile.json").symlink_to(sentinel_file)
        _assert_eloop(lambda: impl._copy_computer_tree_for_uid(src_comp, dst_2c, 2001))
        _assert_sentinels_untouched()

        # Case 2d: stale symlink in dst_dir is unlinked safely without touching target,
        # and symlinks in src_dir are never copied.
        dst_2d = sec_root / "dst-2d-computer"
        dst_2d.mkdir(mode=0o755)
        (dst_2d / "stale-dir-link").symlink_to(sentinel_dir)
        assert impl._copy_computer_tree_for_uid(src_comp, dst_2d, 2001) is True
        assert not (dst_2d / "stale-dir-link").exists() and not (dst_2d / "stale-dir-link").is_symlink()
        assert not (dst_2d / "evil-src-file").exists()
        assert not (dst_2d / "evil-src-dir").exists()
        assert (dst_2d / "system" / "etc" / "hostname").read_text(encoding="utf-8") == "DESKTOP-SEC01\n"
        _assert_sentinels_untouched()

        # Case 2e: CragDaemonShard._stage_account_files refuses symlinked computer & .gemini dirs,
        # and stages clean computer trees root-owned (without fchown to sandbox uid).
        sec_env_id = "gemini-" + "b" * 24
        sec_host_dir = sec_root / "host-state"
        (sec_host_dir / sec_env_id / "computer" / "system" / "etc").mkdir(parents=True, mode=0o755)
        (sec_host_dir / sec_env_id / "computer" / "computer-profile.json").write_text(
            '{"schema_version":1}\n', encoding="utf-8"
        )
        (sec_host_dir / sec_env_id / "computer" / "system" / "etc" / "hostname").write_text(
            "DESKTOP-SEC02\n", encoding="utf-8"
        )
        sec_env = {
            "id": sec_env_id,
            "name": "sec-test",
            "proxy_id": "px-1",
            "slot": 0,
            "auth_method": "oauth",
            "auth_state": "authorized",
            "computer_profile": {"device": {"installation_id": sec_install_id}},
        }
        sec_shard = impl.CragDaemonShard.__new__(impl.CragDaemonShard)
        sec_shard.shard_id = "shard-sec"
        sec_shard.uid = 2001
        sec_shard.accounts_root = sec_root / "shard-accounts"
        sec_shard.accounts_root.mkdir(mode=0o700)
        sec_shard.host = SimpleNamespace(
            directory=sec_host_dir,
            payload_mode="legacy_release",
            env_uid=lambda _e: 2001,
        )
        # Plant symlink at /accounts/<env_id>/computer -> sentinel_dir
        (sec_shard.accounts_root / sec_env_id).mkdir(mode=0o700)
        (sec_shard.accounts_root / sec_env_id / "computer").symlink_to(sentinel_dir)
        _assert_eloop(lambda: sec_shard._stage_account_files(sec_env, (("tok",), b'{"token":{}}')))
        _assert_sentinels_untouched()

        # Remove symlink -> clean staging succeeds, and staged computer files are NOT fchowned to sandbox uid.
        (sec_shard.accounts_root / sec_env_id / "computer").unlink()
        fchown_inodes.clear()
        sec_shard._stage_account_files(sec_env, (("tok",), b'{"token":{}}'))
        staged_comp_file = sec_shard.accounts_root / sec_env_id / "computer" / "computer-profile.json"
        assert staged_comp_file.is_file()
        assert staged_comp_file.stat().st_ino not in {ino for ino, _, _ in fchown_inodes}
        assert sentinel_dir_ino not in {ino for ino, _, _ in fchown_inodes}
        assert sentinel_file_ino not in {ino for ino, _, _ in fchown_inodes}
        _assert_sentinels_untouched()

print("UNIFIED_IDENTITY_HOST_OK")

# ---------------------------------------------------------------------------
# 11. PostgreSQL 18 CRAGGEMINI_PG_URL pass-through, host AF_UNIX relay,
#     credential isolation from bwrap argv / agy, redaction & unit upgrade
# ---------------------------------------------------------------------------
import socket as _sock

with patch.object(impl, "check_root_owned", lambda _p: None):
    real_native_mod = impl.native_module()

# 11a. Single-rule validation counterexamples on parse_pg_target (each violates ONE rule)
assert real_native_mod.parse_pg_target(None) is None
assert real_native_mod.parse_pg_target("") is None
assert real_native_mod.parse_pg_target("   ") is None
assert real_native_mod.parse_pg_target("http://u:p@127.0.0.1:5432/db") is None  # bad scheme only
assert real_native_mod.parse_pg_target("postgres://u:p@127.0.0.1:5432/db\nEVIL=1") is None  # control char only
assert real_native_mod.parse_pg_target("postgres://u:p@127.0.0.1:5432/db#frag") is None  # fragment only
assert real_native_mod.parse_pg_target("postgres://u:p@127.0.0.1:70000/db") is None  # port > 65535 only
assert real_native_mod.parse_pg_target("postgres://u:p@127.0.0.1:0/db") is None  # port 0 only
assert real_native_mod.parse_pg_target("postgresql://u:p@/db?host=/var/run/../etc") is None  # traversal only
assert real_native_mod.parse_pg_target("postgres://:pass@127.0.0.1:5432/db") is None  # empty user only
assert real_native_mod.parse_pg_target("postgres://u:p@127.0.0.1:5432/" + "a" * 2048) is None  # >2048 len only

valid_tcp = real_native_mod.parse_pg_target(
    "postgres://cg_user:S3cr3t!Pass@127.0.0.1:55438/cg_hot?schema=public&application_name=vm2api_cg"
)
assert valid_tcp is not None
assert valid_tcp["kind"] == "tcp"
assert valid_tcp["host"] == "127.0.0.1"
assert valid_tcp["port"] == 55438
assert valid_tcp["dbname"] == "cg_hot"
assert valid_tcp["params"] == (("application_name", "vm2api_cg"),)
rewritten_u = real_native_mod.rewrite_pg_url_for_unix_dir(
    valid_tcp, "/run/kin/crag-pg", sandbox_port=5432
)
assert (
    rewritten_u
    == "postgresql://cg_user:S3cr3t%21Pass@/cg_hot?host=/run/kin/crag-pg&port=5432&application_name=vm2api_cg"
), rewritten_u

valid_unix = real_native_mod.parse_pg_target(
    "postgresql://cg_user:pw@/cg_hot?host=/var/run/postgresql&port=5433"
)
assert valid_unix is not None and valid_unix["kind"] == "unix"
assert valid_unix["host"] == "/var/run/postgresql" and valid_unix["port"] == 5433

# 11b. Error sanitizer scrubs postgres:// and postgresql:// credentials in both modules
leaked_err = "connect failed: postgres://cg_user:S3cr3t!Pass@127.0.0.1:55438/cg_hot timeout"
assert "S3cr3t" not in real_native_mod._sanitize_error_detail(leaked_err)
assert "[redacted]" in real_native_mod._sanitize_error_detail(leaked_err)
leaked_err2 = "fatal postgresql://admin:TopSecret99@db.internal:5432/prod?sslmode=disable"
assert "TopSecret99" not in impl._sanitize_host_error_detail(leaked_err2)
assert "[redacted]" in impl._sanitize_host_error_detail(leaked_err2)

# 11c. Telemetry sanitizer keeps safe counters & strips target/pg_url
sanitized_tel = impl._sanitize_pg_accel_telemetry(
    {
        "enabled": True,
        "target": "postgresql://cg_user:***@127.0.0.1:55438/cg_hot",
        "pg_url": "postgresql://cg_user:S3cr3t@127.0.0.1:55438/cg_hot",
        "namespace": "ns_deadbeefcafebabe",
        "server_version_num": 180007,
        "uuidv7_supported": True,
        "returning_old_new_supported": True,
        "io_method": "worker",
        "io_combine_limit": "256kB",
        "pool_connections": 4,
        "enqueued": 120,
        "flushed_rows": 118,
        "batches": 5,
        "pipelined_ops": 32,
        "invalidation_sent": 2,
        "invalidation_received": 1,
        "dropped_overflow": 0,
        "errors": 0,
    }
)
assert sanitized_tel["enabled"] is True
assert sanitized_tel["server_version_num"] == 180007
assert sanitized_tel["uuidv7_supported"] is True
assert sanitized_tel["flushed_rows"] == 118
assert "target" not in sanitized_tel and "pg_url" not in sanitized_tel

# 11d. End-to-end no-op fallback, env/file resolution, NativeAgy + CragDaemonShard wiring,
#      live AF_UNIX -> TCP relay + SO_PEERCRED guard, and real _launch_native child env check
with tempfile.TemporaryDirectory(prefix="cg-pg18-") as pg_tmp:
    pg_root = Path(pg_tmp)
    pg_state = pg_root / "state"
    pg_payload = pg_root / "payload"
    pg_payload.mkdir(parents=True)
    for fname in (
        "agy",
        "craggemini",
        "libagy_bridge.so",
        "craggemini.payload.enc",
        "manifest.json",
        "crag-license-public.pem",
    ):
        (pg_payload / fname).write_text("stub", encoding="utf-8")

    # Start a live TCP server simulating host PostgreSQL 18 (e.g. Docker 127.0.0.1:<port>)
    tcp_received = []
    tcp_srv = _sock.socket(_sock.AF_INET, _sock.SOCK_STREAM)
    tcp_srv.bind(("127.0.0.1", 0))
    tcp_srv.listen(8)
    tcp_port = tcp_srv.getsockname()[1]
    tcp_stop = _th.Event()

    def _tcp_echo_loop():
        tcp_srv.settimeout(0.2)
        while not tcp_stop.is_set():
            try:
                c, _ = tcp_srv.accept()
            except TimeoutError:
                continue
            except OSError:
                break
            try:
                data = c.recv(4096)
                if data:
                    tcp_received.append(data)
                    c.sendall(b"PG18_ACK:" + data)
            finally:
                c.close()

    tcp_thread = _th.Thread(target=_tcp_echo_loop, daemon=True)
    tcp_thread.start()

    try:
        spawned_argvs = []

        def _capture_spawn(fn):
            proc = SimpleNamespace(pid=54321, poll=lambda: None, wait=lambda timeout=None: 0, kill=lambda: None)
            return proc

        pg_host = impl.Host.__new__(impl.Host)
        pg_host.directory = pg_state
        pg_host.payload = pg_payload
        pg_host.payload_mode = "crag_subscription"
        pg_host.payload_version = "0.6.8"
        pg_host.crag_host_dir = None
        pg_host.socket_path = None
        pg_host.gateway_gid = None
        pg_host.runtime_policy = impl.normalize_runtime_policy({})
        pg_host.installed_agy_sha256 = lambda: "a" * 64
        pg_host._initial_session_model = lambda _e: "gemini-3.8-flash-medium"
        pg_host.ensure_env_license_dir = lambda env: (
            (pg_state / env["id"] / "crag-license").mkdir(parents=True, exist_ok=True)
            or (pg_state / env["id"] / "crag-license")
        )
        pg_host._allocate_native_dir = impl.Host._allocate_native_dir.__get__(pg_host, impl.Host)
        pg_host.gemini_postgres_env_file = pg_root / "missing-postgres.env"
        pg_host.spawn = _capture_spawn

        _, pg_env = make_env(41)

        # (i) Unset fallback: 100% no-op
        clean_environ = {
            k: v
            for k, v in os.environ.items()
            if k
            not in (
                "CRAGGEMINI_PG_URL",
                "VM2API_GEMINI_PG_URL",
                "CRAGGEMINI_PG_NAMESPACE",
                "VM2API_GEMINI_PG_NAMESPACE",
            )
        }
        with patch.object(impl, "check_root_owned", lambda _p: None), patch.dict(os.environ, clean_environ, clear=True):
            assert impl.resolve_host_pg_config(pg_host) is None
            na_noop = impl.NativeAgy.__new__(impl.NativeAgy)
            na_noop.host = pg_host
            na_noop.environment = dict(pg_env)
            na_noop.proxy_url = PROXY
            na_noop.model = "gemini-3.8-flash-medium"
            na_noop.max_concurrency = 2
            na_noop.pool_mode = True
            na_noop.uid = os.getuid()
            na_noop.slot = 0
            na_noop.attempt = "noopattempt01"
            na_noop.directory = pg_root / "na-noop"
            na_noop.directory.mkdir(parents=True)
            noop_argv = []
            na_noop.launch_cli(noop_argv, None)
            try:
                assert na_noop._pg_relay is None
                assert impl.SANDBOX_PG_SOCK_DIR not in noop_argv
                assert not (na_noop.native_dir / real_native_mod.PG_BOOTSTRAP_FILE).exists()
            finally:
                if na_noop.native_diagnostic is not None:
                    na_noop.native_diagnostic.close()

        # (ii) /etc/vm2api/gemini-postgres.env file resolution + permission/symlink guards
        env_file = pg_root / "gemini-postgres.env"
        secret_dsn = f"postgres://cg_user:S3cr3t!Pass@127.0.0.1:{tcp_port}/cg_hot?application_name=cg_file"
        env_file.write_text(
            f"# Gemini PG18 config\nexport VM2API_GEMINI_PG_URL='{secret_dsn}'\nVM2API_GEMINI_PG_NAMESPACE=\"prod:gemini-01\"\n",
            encoding="utf-8",
        )
        env_file.chmod(0o660)  # group-writable MUST be rejected
        pg_host.gemini_postgres_env_file = env_file
        with patch.object(impl, "check_root_owned", lambda _p: None), patch.dict(os.environ, clean_environ, clear=True):
            assert impl.resolve_host_pg_config(pg_host) is None, "group-writable env file must be rejected"
            env_file.chmod(0o600)
            symlink_env = pg_root / "symlink-postgres.env"
            symlink_env.symlink_to(env_file)
            pg_host.gemini_postgres_env_file = symlink_env
            assert impl.resolve_host_pg_config(pg_host) is None, "symlink env file must be rejected"
            pg_host.gemini_postgres_env_file = env_file
            resolved_from_file = impl.resolve_host_pg_config(pg_host)
            assert resolved_from_file is not None
            assert resolved_from_file["target"]["port"] == tcp_port
            assert resolved_from_file["namespace"] == "prod:gemini-01"

        # (iii) NativeAgy (netns worker) + CragDaemonShard (shard worker) live relay & bootstrap unlink
        with patch.object(impl, "check_root_owned", lambda _p: None), patch.dict(
            os.environ,
            {
                **clean_environ,
                "CRAGGEMINI_PG_URL": f"postgres://cg_user:S3cr3t!Pass@127.0.0.1:{tcp_port}/cg_hot?schema=public&application_name=cg_live",
            },
            clear=True,
        ):
            na_pg = impl.NativeAgy.__new__(impl.NativeAgy)
            na_pg.host = pg_host
            na_pg.environment = dict(pg_env)
            na_pg.proxy_url = PROXY
            na_pg.model = "gemini-3.8-flash-medium"
            na_pg.max_concurrency = 2
            na_pg.pool_mode = True
            na_pg.uid = os.getuid()
            na_pg.slot = 1
            na_pg.attempt = "pgattempt001"
            na_pg.directory = pg_root / "na-pg"
            na_pg.directory.mkdir(parents=True)
            na_argv = []
            na_pg.launch_cli(na_argv, None)

            sh_captured_argv = []

            def _shard_spawn(fn):
                return SimpleNamespace(pid=54322, poll=lambda: None, wait=lambda timeout=None: 0, kill=lambda: None)

            pg_host.spawn = _shard_spawn
            sh_pg = impl.CragDaemonShard.__new__(impl.CragDaemonShard)
            sh_pg._lock = _th.RLock()
            sh_pg.host = pg_host
            sh_pg.shard_id = "shard-0"
            sh_pg.uid = os.getuid()
            sh_pg.attempt = "shardpg00001"
            sh_pg.native_token = "t" * 64
            sh_pg.policy = dict(pg_host.runtime_policy)
            sh_pg.directory = pg_root / "_shards" / "shard-0"
            sh_pg.accounts_root = sh_pg.directory / "accounts"
            sh_pg.members = {}
            sh_pg._stage_account_files = lambda *_a, **_kw: None
            with patch.object(
                impl.subprocess,
                "Popen",
                side_effect=lambda argv, **_kw: (
                    sh_captured_argv.extend(argv)
                    or SimpleNamespace(pid=54322, poll=lambda: None, wait=lambda timeout=None: 0, kill=lambda: None)
                ),
            ):
                pg_host.spawn = lambda fn: fn()
                sh_pg._start([(dict(pg_env), PROXY, (("tok",), b"{}"), "gemini-3.8-flash-medium")])

            try:
                # Zero credentials in bwrap argv (ps aux / /proc/*/cmdline safe)
                joined_na_argv = " ".join(na_argv)
                joined_sh_argv = " ".join(sh_captured_argv)
                for joined in (joined_na_argv, joined_sh_argv):
                    assert "S3cr3t" not in joined
                    assert "cg_user" not in joined
                    assert "CRAGGEMINI_PG_URL" not in joined
                    assert impl.SANDBOX_PG_SOCK_DIR in joined

                # Live AF_UNIX (.s.PGSQL.5432) -> host TCP PG18 roundtrip
                assert na_pg._pg_relay is not None and na_pg._pg_relay.sock_path.exists()
                with _sock.socket(_sock.AF_UNIX, _sock.SOCK_STREAM) as cli_sock:
                    cli_sock.settimeout(3.0)
                    cli_sock.connect(str(na_pg._pg_relay.sock_path))
                    cli_sock.sendall(b"SELECT_UUIDV7")
                    reply = cli_sock.recv(1024)
                assert reply == b"PG18_ACK:SELECT_UUIDV7", reply
                assert tcp_received[-1] == b"SELECT_UUIDV7"

                # SO_PEERCRED UID mismatch MUST be rejected without dialing upstream
                prev_count = len(tcp_received)
                live_target = {"kind": "tcp", "host": "127.0.0.1", "port": tcp_port}
                wrong_uid_relay = impl._PgUnixRelay(
                    live_target, os.getuid() + 1, pg_root / "wrong-uid-native"
                )
                try:
                    bad_reply = b""
                    try:
                        with _sock.socket(_sock.AF_UNIX, _sock.SOCK_STREAM) as bad_cli:
                            bad_cli.settimeout(2.0)
                            bad_cli.connect(str(wrong_uid_relay.sock_path))
                            bad_cli.sendall(b"FORBIDDEN")
                            bad_reply = bad_cli.recv(64)
                    except (ConnectionResetError, BrokenPipeError):
                        bad_reply = b""
                    assert bad_reply == b"", f"wrong UID peer must be closed immediately, got {bad_reply!r}"
                    assert len(tcp_received) == prev_count
                finally:
                    wrong_uid_relay.close()

                # Bootstrap file exists as 0600 before _launch_native, then is IMMEDIATELY unlinked
                bs_na = na_pg.native_dir / real_native_mod.PG_BOOTSTRAP_FILE
                bs_sh = sh_pg.native_dir / real_native_mod.PG_BOOTSTRAP_FILE
                assert bs_na.is_file() and (bs_na.stat().st_mode & 0o777) == 0o600
                assert bs_sh.is_file() and (bs_sh.stat().st_mode & 0o777) == 0o600

                w_env_na, t_env_na = real_native_mod.consume_pg_worker_env(
                    na_pg.native_dir,
                    {
                        "PATH": "/usr/bin:/bin",
                        "CRAGGEMINI_SESSION_ID": "s1",
                        "VM2API_GEMINI_PG_URL": "postgres://stale:stale@127.0.0.1:5432/stale",
                    },
                )
                assert not bs_na.exists(), "bootstrap file must be unlinked immediately before worker/agy spawn"
                assert (
                    w_env_na["CRAGGEMINI_PG_URL"]
                    == "postgresql://cg_user:S3cr3t%21Pass@/cg_hot?host=/run/kin/crag-pg&port=5432&application_name=cg_live"
                )
                assert "VM2API_GEMINI_PG_URL" not in w_env_na
                for forbidden in (
                    "CRAGGEMINI_PG_URL",
                    "CRAGGEMINI_PG_NAMESPACE",
                    "VM2API_GEMINI_PG_URL",
                    "VM2API_GEMINI_PG_NAMESPACE",
                ):
                    assert forbidden not in t_env_na, f"agy tui_env leaked {forbidden}"

                w_env_sh, _ = real_native_mod.consume_pg_worker_env(sh_pg.native_dir, {"PATH": "/usr/bin:/bin"})
                assert not bs_sh.exists()
                # NativeAgy (per-env) and CragDaemonShard (per-shard) must receive distinct,
                # deterministic PG18 namespaces rather than sharing a single global host namespace.
                base_ns = impl.resolve_host_pg_config(pg_host)["namespace"]
                assert w_env_na["CRAGGEMINI_PG_NAMESPACE"] != w_env_sh["CRAGGEMINI_PG_NAMESPACE"]
                assert w_env_na["CRAGGEMINI_PG_NAMESPACE"] == impl.scope_pg_namespace(
                    base_ns,
                    f"env:{pg_env['id']}",
                )
                assert w_env_sh["CRAGGEMINI_PG_NAMESPACE"] == impl.scope_pg_namespace(
                    base_ns,
                    f"shard:{sh_pg.shard_id}",
                )
                assert impl.scope_pg_namespace("prod:gemini-01", "env:acct-a") != impl.scope_pg_namespace(
                    "prod:gemini-01", "env:acct-b"
                )
                assert len(impl.scope_pg_namespace("x" * 64, "env:acct-a")) <= 64

                # Nested bwrap passthrough + identity mount anchors + bounded /tmp tmpfs on CragDaemonShard
                assert "--unshare-cgroup-try" in sh_captured_argv
                tmpfs_idx = sh_captured_argv.index("--tmpfs")
                assert sh_captured_argv[tmpfs_idx - 2 : tmpfs_idx] == [
                    "--size",
                    str(impl.SANDBOX_TMPFS_MAX_BYTES),
                ]
                for anchor in (
                    "/etc/hostname",
                    "/etc/machine-id",
                    "/var/lib/dbus/machine-id",
                    "/etc/timezone",
                    "/etc/localtime",
                    "/etc/kin-dmi",
                    "/etc/kin-hardware",
                    "/sys/class/dmi/id",
                ):
                    assert anchor in sh_captured_argv, f"shard bwrap missing anchor {anchor}"
                assert "CRAGGEMINI_BWRAP_BIN" in sh_captured_argv
                # Managed AppArmor bwrap entry resolves to CRAGGEMINI_BWRAP_BIN=/usr/local/lib/vm2api-gemini/exec/bwrap
                managed_args = impl._sandbox_nested_bwrap_args("/usr/local/lib/vm2api-gemini/exec/bwrap")
                assert managed_args[-2:] == ["CRAGGEMINI_BWRAP_BIN", "/usr/local/lib/vm2api-gemini/exec/bwrap"]
                custom_bwrap = pg_root / "custom-bwrap"
                custom_bwrap.write_text("#!/bin/sh\n", encoding="utf-8")
                custom_bwrap.chmod(0o755)
                custom_args = impl._sandbox_nested_bwrap_args(str(custom_bwrap))
                assert custom_args == [
                    "--ro-bind",
                    str(custom_bwrap),
                    "/opt/craggemini-bwrap",
                    "--setenv",
                    "CRAGGEMINI_BWRAP_BIN",
                    "/opt/craggemini-bwrap",
                ]

                # Real _launch_native child process test (single-turn mode spawns BOTH worker and agy):
                # verify worker receives CRAGGEMINI_PG_URL & CRAGGEMINI_PG_NAMESPACE while agy receives NEITHER,
                # and .pg-env.json is already deleted before worker/agy execute!
                launch_dir = pg_root / "real-launch"
                launch_dir.mkdir(mode=0o700)
                (launch_dir / "kernel.json").write_text('{"max_accounts":0}\n', encoding="utf-8")
                impl.private_json(
                    launch_dir / real_native_mod.PG_BOOTSTRAP_FILE,
                    {
                        "pg_url": "postgresql://cg_user:S3cr3t%21Pass@/cg_hot?host=/run/kin/crag-pg&port=5432",
                        "pg_namespace": "ns_real_launch",
                    },
                )
                worker_stub = pg_root / "stub-craggemini.py"
                worker_stub.write_text(
                    "#!/usr/bin/env python3\n"
                    "import json, os, pathlib, sys, time\n"
                    "d = pathlib.Path(sys.argv[sys.argv.index('--config') + 1]).parent\n"
                    "(d / 'worker-env.json').write_text(json.dumps({\n"
                    "    'pg_url': os.environ.get('CRAGGEMINI_PG_URL'),\n"
                    "    'pg_ns': os.environ.get('CRAGGEMINI_PG_NAMESPACE'),\n"
                    "    'bootstrap_exists': (d / '.pg-env.json').exists(),\n"
                    "}))\n"
                    "(d / 'kernel.sock').write_text('s')\n"
                    "(d / 'native.sock').write_text('s')\n"
                    "time.sleep(5)\n",
                    encoding="utf-8",
                )
                worker_stub.chmod(0o755)
                agy_stub = pg_root / "stub-agy.py"
                agy_stub.write_text(
                    "#!/usr/bin/env python3\n"
                    "import json, os, pathlib, sys\n"
                    "d = pathlib.Path(sys.argv[1])\n"
                    "(d / 'agy-env.json').write_text(json.dumps({\n"
                    "    'pg_url': os.environ.get('CRAGGEMINI_PG_URL'),\n"
                    "    'pg_ns': os.environ.get('CRAGGEMINI_PG_NAMESPACE'),\n"
                    "    'bootstrap_exists': (d / '.pg-env.json').exists(),\n"
                    "}))\n"
                    "raise SystemExit(0)\n",
                    encoding="utf-8",
                )
                agy_stub.chmod(0o755)
                with patch.dict(
                    os.environ,
                    {**clean_environ, "CRAGGEMINI_SESSION_ID": "sess-real-01"},
                    clear=True,
                ):
                    rc_launch = real_native_mod._launch_native(
                        [str(agy_stub), str(launch_dir)],
                        worker_bin=str(worker_stub),
                        directory=str(launch_dir),
                        startup_timeout=3,
                    )
                assert rc_launch == 0, rc_launch
                worker_dump = json.loads((launch_dir / "worker-env.json").read_text(encoding="utf-8"))
                agy_dump = json.loads((launch_dir / "agy-env.json").read_text(encoding="utf-8"))
                assert (
                    worker_dump["pg_url"]
                    == "postgresql://cg_user:S3cr3t%21Pass@/cg_hot?host=/run/kin/crag-pg&port=5432"
                )
                assert worker_dump["pg_ns"] == "ns_real_launch"
                assert worker_dump["bootstrap_exists"] is False
                assert agy_dump["pg_url"] is None
                assert agy_dump["pg_ns"] is None
                assert agy_dump["bootstrap_exists"] is False
            finally:
                na_sock_dir = na_pg._pg_relay.sock_dir if na_pg._pg_relay else None
                sh_sock_dir = sh_pg._pg_relay.sock_dir if sh_pg._pg_relay else None
                if na_pg.native_diagnostic is not None:
                    na_pg.native_diagnostic.close()
                if na_pg._pg_relay is not None:
                    na_pg._pg_relay.close()
                sh_pg.close()
                assert na_sock_dir is not None and not na_sock_dir.exists()
                assert sh_sock_dir is not None and not sh_sock_dir.exists()
    finally:
        tcp_stop.set()
        tcp_srv.close()
        tcp_thread.join(timeout=1.0)

# 11e. Systemd unit template & legacy unit upgrade path (Rule 14)
svc_template = (ROOT / "deploy" / "gemini-host.service.example").read_text(encoding="utf-8")
assert "EnvironmentFile=-/etc/vm2api/gemini-postgres.env" in svc_template
maint_spec = spec_from_file_location("gemini_maint_pg_test", ROOT / "scripts/gemini-maintenance.py")
maint_mod = module_from_spec(maint_spec)
maint_spec.loader.exec_module(maint_mod)
maint_obj = maint_mod.Maintenance.__new__(maint_mod.Maintenance)
legacy_unit = (
    b"[Unit]\nDescription=legacy\n\n[Service]\nType=notify\nEnvironmentFile=-/etc/vm2api/gemini-oauth.env\nExecStart=/bin/true\n\n[Install]\nWantedBy=multi-user.target\n"
)
upgraded_once = maint_obj.attach_unit_oauth_env_file(legacy_unit)
assert b"EnvironmentFile=-/etc/vm2api/gemini-oauth.env\n" in upgraded_once
assert b"EnvironmentFile=-/etc/vm2api/gemini-postgres.env\n" in upgraded_once
assert maint_obj.attach_unit_oauth_env_file(upgraded_once) == upgraded_once

print("PG18_PASSTHROUGH_OK")

# 12. 256-slot netns addressing (198.18.252.0/22) matches gemini-host-egress.sh with zero collisions
assert impl.MAX_NETNS_SLOTS == 256
seen_addrs = set()
for slot_idx in range(impl.MAX_NETNS_SLOTS):
    gw, guest = impl.slot_network_addrs(slot_idx)
    assert gw not in seen_addrs and guest not in seen_addrs and gw != guest
    seen_addrs.add(gw)
    seen_addrs.add(guest)
    # Verify exact /22 math matching scripts/gemini-host-egress.sh
    expected_octet3 = 252 + (slot_idx // 64)
    expected_base = 4 * (slot_idx % 64)
    assert gw == f"198.18.{expected_octet3}.{expected_base + 1}"
    assert guest == f"198.18.{expected_octet3}.{expected_base + 2}"
    # Interface name fits Linux IFNAMSIZ (<=15 chars)
    assert len(f"vm2agy{slot_idx}h") <= 15
assert impl.slot_network_addrs(0) == ("198.18.252.1", "198.18.252.2")
assert impl.slot_network_addrs(7) == ("198.18.252.29", "198.18.252.30")
assert impl.slot_network_addrs(8) == ("198.18.252.33", "198.18.252.34")
assert impl.slot_network_addrs(255) == ("198.18.255.253", "198.18.255.254")
for bad_slot in (-1, 256):
    try:
        impl.slot_network_addrs(bad_slot)
    except ValueError:
        pass
    else:
        raise AssertionError(f"expected ValueError for slot {bad_slot}")
print("NETNS_256_SLOTS_OK")

# 13. #2912 non-authorize egress probe / stage failures emit gemini_egress_setup_failed + stage + sanitized stderr
import io

probe_host = impl.Host.__new__(impl.Host)
probe_host.egress_uid = 65534
probe_host._host_egress_argv = lambda: []

for leg_name, side_effects in (
    ("proxy_tcp", [impl.subprocess.TimeoutExpired(cmd=["python3"], timeout=6)]),
    ("relay_probe", [SimpleNamespace(returncode=0), impl.subprocess.TimeoutExpired(cmd=["python3"], timeout=5)]),
):
    captured_stderr = io.StringIO()
    with (
        patch.object(impl.subprocess, "run", side_effect=side_effects),
        patch.object(impl.sys, "stderr", captured_stderr),
    ):
        try:
            probe_host._probe_egress_target(
                "192.0.2.15", 1080, "198.18.252.1", 41234, lambda _uid: ["ip", "netns", "exec", "vm2agy0"]
            )
        except impl.Failure as err:
            assert err.status == 503
            assert err.code == "gemini_egress_setup_failed"
            assert err.stage == "proxy_probe"
            assert err.reason == "timeout"
        else:
            raise AssertionError(f"expected Failure for leg={leg_name}")
    err_out = captured_stderr.getvalue()
    assert f"leg={leg_name} reason=timeout" in err_out, err_out
    assert "192.0.2.15" not in err_out
    assert "198.18.252.1" not in err_out

handler_stderr = io.StringIO()
fake_handler = impl.ControlHandler.__new__(impl.ControlHandler)
fake_handler.path = "/models"
fake_handler.headers = {"Content-Length": "16"}
fake_handler.rfile = io.BytesIO(b'{"id":"env-001"}')
fake_handler.wfile = io.BytesIO()
fake_handler._headers_sent = False
sent_status = []
fake_handler.send_response = lambda code: sent_status.append(code)
fake_handler.send_header = lambda *_a: None
fake_handler.end_headers = lambda: None
fake_handler.server = SimpleNamespace(
    host=SimpleNamespace(request=Mock(side_effect=impl.Failure(503, stage="proxy_probe", reason="timeout")))
)
with patch.object(impl.sys, "stderr", handler_stderr):
    fake_handler.do_POST()
assert sent_status == [503]
resp_payload = json.loads(fake_handler.wfile.getvalue().decode("utf-8"))
assert resp_payload == {"code": "gemini_egress_setup_failed", "stage": "proxy_probe"}, resp_payload
assert "Gemini host op=models failed status=503 code=gemini_egress_setup_failed stage=proxy_probe reason=timeout" in handler_stderr.getvalue()
print("EGRESS_STAGE_2912_OK")

# 14. #2912 failure-reason classification and the usage-probe error field for a stage-only 503.
#     Each reason kind is a separate branch of _classify_failure_reason; the stderr line and the public `reason`
#     are the only places they show up, so pin all four.
assert impl._classify_failure_reason(impl.subprocess.TimeoutExpired(cmd=["x"], timeout=1)) == "timeout"
assert impl._classify_failure_reason(impl.subprocess.CalledProcessError(7, ["x"])) == "exit_code=7"
assert impl._classify_failure_reason(OSError("boom")) == "os_error"
assert impl._classify_failure_reason(RuntimeError("anything else")) == "failed"
assert impl._classify_failure_reason(impl.Failure(503, reason="exit_code=9")) == "exit_code=9"
# A reason outside the safe allowlist must not be echoed: Failure drops it, so the classifier falls through.
assert impl._classify_failure_reason(impl.Failure(503, reason="secret 192.0.2.1")) == "failed"

usage_handler = impl.ControlHandler.__new__(impl.ControlHandler)
usage_handler.path = "/usage-probe"
usage_handler.headers = {"Content-Length": "16"}
usage_handler.rfile = io.BytesIO(b'{"id":"env-001"}')
usage_handler.wfile = io.BytesIO()
usage_handler._headers_sent = False
usage_status = []
usage_handler.send_response = lambda code: usage_status.append(code)
usage_handler.send_header = lambda *_a: None
usage_handler.end_headers = lambda: None
usage_handler.server = SimpleNamespace(
    host=SimpleNamespace(request=Mock(side_effect=impl.Failure(503, stage="proxy_probe", reason="timeout")))
)
with patch.object(impl.sys, "stderr", io.StringIO()):
    usage_handler.do_POST()
usage_payload = json.loads(usage_handler.wfile.getvalue().decode("utf-8"))
assert usage_status == [503]
assert usage_payload == {
    "code": "gemini_egress_setup_failed",
    "stage": "proxy_probe",
    "ok": False,
    "error": "gemini_egress_setup_failed",
}, usage_payload
print("EGRESS_REASON_2912_OK")

# 15. Outbound alignment: machine-id unification (new seed + rev<=1 self-heal, preserving rev>=2),
#     jetski_state.pbtxt installation_uuid alignment, default Linux platform, and no redundant SSH_CONNECTION.
with tempfile.TemporaryDirectory(prefix="gemini-outbound-align-") as oa_tmp:
    oa_root = Path(oa_tmp)
    h_oa = impl.Host.__new__(impl.Host)
    h_oa.directory = oa_root

    # 15a. Missing platform defaults to "linux"
    assert impl._sanitize_computer_profile({"schema_version": 1})["platform"] == "linux"
    assert impl._sanitize_computer_profile({"schema_version": 1, "platform": "windows"})["platform"] == "windows"

    # 15b. New env without env_dir/machine-id seeds from computer/system/etc/machine-id
    env_new_id = "gemini-newmid000000000000000000"
    env_new_dir = oa_root / env_new_id
    (env_new_dir / "computer" / "system" / "etc").mkdir(parents=True)
    comp_mid = "c" * 32
    (env_new_dir / "computer" / "system" / "etc" / "machine-id").write_text(comp_mid + "\n", encoding="ascii")
    env_new = {"id": env_new_id, "computer_profile": {"fingerprint_rev": 1, "device": {"machine_id": comp_mid}}}
    seeded_mid_path = h_oa.ensure_env_machine_id(env_new)
    assert seeded_mid_path.read_text(encoding="ascii").strip() == comp_mid

    # 15c. Existing env_dir/machine-id self-heals mismatched computer/system/etc/machine-id when rev<=1
    env_old_id = "gemini-oldmid000000000000000000"
    env_old_dir = oa_root / env_old_id
    (env_old_dir / "computer" / "system" / "etc").mkdir(parents=True)
    env_mid_file = env_old_dir / "machine-id"
    env_mid_file.write_text("d" * 32 + "\n", encoding="ascii")
    (env_old_dir / "computer" / "system" / "etc" / "machine-id").write_text("e" * 32 + "\n", encoding="ascii")
    (env_old_dir / "computer" / "computer-profile.json").write_text(
        json.dumps({"fingerprint_rev": 1, "device": {"machine_id": "e" * 32}}) + "\n", encoding="utf-8"
    )
    h_oa._align_computer_machine_id_to_env(
        env_old_dir, {"id": env_old_id, "computer_profile": {"fingerprint_rev": 1}}, env_mid_file
    )
    assert (env_old_dir / "computer" / "system" / "etc" / "machine-id").read_text(encoding="ascii").strip() == "d" * 32
    assert json.loads((env_old_dir / "computer" / "computer-profile.json").read_text(encoding="utf-8"))["device"]["machine_id"] == "d" * 32

    # 15d. Explicit reset (fingerprint_rev >= 2) is NOT overwritten
    (env_old_dir / "computer" / "system" / "etc" / "machine-id").write_text("f" * 32 + "\n", encoding="ascii")
    h_oa._align_computer_machine_id_to_env(
        env_old_dir, {"id": env_old_id, "computer_profile": {"fingerprint_rev": 2}}, env_mid_file
    )
    assert (env_old_dir / "computer" / "system" / "etc" / "machine-id").read_text(encoding="ascii").strip() == "f" * 32

    # 15e. _write_agy_installation_ids aligns jetski_state.pbtxt installation_uuid while preserving other lines
    home_oa = oa_root / "home"
    cli_dir = home_oa / ".gemini" / "antigravity-cli"
    cli_dir.mkdir(parents=True)
    (cli_dir / "jetski_state.pbtxt").write_text(
        'first_run: false\ninstallation_uuid: "00000000-0000-4000-8000-000000000000"\n',
        encoding="utf-8",
    )
    uid_oa = os.getuid()
    new_iid = "66666666-6666-4666-8666-666666666601"
    assert impl._write_agy_installation_ids(home_oa, uid_oa, new_iid, anchor_dir=oa_root) is True
    pbtxt = (cli_dir / "jetski_state.pbtxt").read_text(encoding="utf-8")
    assert f'installation_uuid: "{new_iid}"' in pbtxt
    assert "first_run: false" in pbtxt

    # 15f. No redundant SSH_CONNECTION=127.0.0.1 12345 127.0.0.1 22 in gemini-host.py
    host_src = (ROOT / "scripts" / "gemini-host.py").read_text(encoding="utf-8")
    assert "127.0.0.1 12345 127.0.0.1 22" not in host_src
print("OUTBOUND_ALIGN_HOST_OK")

# 16. Nested bwrap inode preservation hotfix + default_system_prompt_mode + coding-agent validation
with tempfile.TemporaryDirectory() as tmp_ino:
    ino_dir = Path(tmp_ino)
    dir_fd = impl._open_dir_fd_nofollow(ino_dir)
    try:
        # 16a. Same-content write preserves exact inode (prevents st_nlink=0 ENOENT in nested bwrap)
        impl._atomic_write_bytes_in_dir_fd(dir_fd, "timezone", b"UTC\n", mode=0o644)
        st1 = os.lstat("timezone", dir_fd=dir_fd)
        impl._atomic_write_bytes_in_dir_fd(dir_fd, "timezone", b"UTC\n", mode=0o644)
        st2 = os.lstat("timezone", dir_fd=dir_fd)
        assert st1.st_ino == st2.st_ino, f"expected preserved inode: {st1.st_ino} != {st2.st_ino}"

        # Mode reconciliation on identical bytes still preserves inode
        impl._atomic_write_bytes_in_dir_fd(dir_fd, "timezone", b"UTC\n", mode=0o640)
        st3 = os.lstat("timezone", dir_fd=dir_fd)
        assert st3.st_ino == st1.st_ino
        assert (st3.st_mode & 0o777) == 0o640

        # Changed content replaces atomically and updates bytes
        impl._atomic_write_bytes_in_dir_fd(dir_fd, "timezone", b"America/New_York\n", mode=0o644)
        assert (ino_dir / "timezone").read_bytes() == b"America/New_York\n"

        # Symlink target is still refused with ELOOP
        (ino_dir / "real-target").write_bytes(b"UTC\n")
        os.symlink("real-target", ino_dir / "link-tz")
        try:
            impl._atomic_write_bytes_in_dir_fd(dir_fd, "link-tz", b"UTC\n", mode=0o644)
            raise AssertionError("expected ELOOP on symlink target")
        except OSError as err:
            assert err.errno == errno.ELOOP, err
    finally:
        os.close(dir_fd)

    # 16b. default_system_prompt_mode policy normalization, kernel.json gating, and /internal/v1/policy patch
    pol_zero = impl.normalize_runtime_policy({"default_system_prompt_mode": "zero"})
    assert pol_zero["default_system_prompt_mode"] == "zero"
    pol_off = impl.normalize_runtime_policy({"default_system_prompt_mode": "official_full"})
    assert pol_off["default_system_prompt_mode"] == "official_full"

    patch_with_cap = impl.runtime_policy_to_kernel_patch(
        pol_zero, capabilities=["acp_custom_agent_v1"], version="0.6.40"
    )
    assert patch_with_cap.get("default_system_prompt_mode") == "zero"
    patch_without_cap = impl.runtime_policy_to_kernel_patch(
        pol_zero, capabilities=["acp_admission_v1"], version="0.6.40"
    )
    assert "default_system_prompt_mode" not in patch_without_cap

    kcfg_with = {"run_dir": "/tmp/craggemini", "default_system_prompt_mode": "zero"}
    impl.strip_unsupported_kernel_policy(kcfg_with, "0.6.40", capabilities=["acp_custom_agent_v1"])
    assert kcfg_with.get("default_system_prompt_mode") == "zero"
    kcfg_without = {"run_dir": "/tmp/craggemini", "default_system_prompt_mode": "zero"}
    impl.strip_unsupported_kernel_policy(kcfg_without, "0.6.40", capabilities=["acp_admission_v1"])
    assert "default_system_prompt_mode" not in kcfg_without

    # 16c. coding-agent and regular slugs accepted; crag* and third-party brand slugs rejected
    native_loader = importlib.machinery.SourceFileLoader(
        "gemini_host_native_check", str(ROOT / "scripts" / "gemini_host_native.py")
    )
    native_spec = importlib.util.spec_from_loader(native_loader.name, native_loader)
    native_mod = importlib.util.module_from_spec(native_spec)
    native_loader.exec_module(native_mod)
    for ok_slug in ("coding-agent", "helper-bot", "review_agent_2"):
        assert impl._valid_acp_agent_name(ok_slug), ok_slug
        assert native_mod._valid_custom_agent_profile(ok_slug), ok_slug
    for bad_slug in ("crag-software-agent", "crag-terminal-agent", "crag-general-agent", "crag", "claude-bot", "codex-agent", "default", "coordinator-1"):
        assert not impl._valid_acp_agent_name(bad_slug), bad_slug
        assert not native_mod._valid_custom_agent_profile(bad_slug), bad_slug

    # 16d. default_custom_agent_profile: shared golden vectors, policy normalization, and the
    #      acp_custom_agent_profile_v1 gate (PolicyPatch is deny_unknown_fields on older payloads).
    golden = json.loads(
        (ROOT / "test" / "fixtures" / "gemini-custom-agent-profile-golden.json").read_text()
    )
    assert len(golden["vectors"]) == 15
    for vec in golden["vectors"]:
        assert impl.normalize_custom_agent_profile(vec["input"]) == vec["normalized"], vec["id"]
        assert native_mod._valid_custom_agent_profile(vec["input"]) == (
            vec["problem"] is None
        ), vec["id"]
        pol_vec = impl.normalize_runtime_policy(
            {"default_custom_agent_profile": vec["input"]}
        )
        assert pol_vec["default_custom_agent_profile"] == vec["normalized"], vec["id"]
    assert impl.normalize_runtime_policy({})["default_custom_agent_profile"] == "coding-agent"
    assert impl.normalize_runtime_policy(
        {"default_custom_agent_profile": 7}
    )["default_custom_agent_profile"] == "coding-agent"
    pol_named = impl.normalize_runtime_policy(
        {"default_system_prompt_mode": "zero", "default_custom_agent_profile": "team-helper"}
    )
    # A later patch without the key keeps the stored name (base merge).
    assert impl.normalize_runtime_policy(
        {"default_system_prompt_mode": "zero"}, base=pol_named
    )["default_custom_agent_profile"] == "team-helper"
    patch_named = impl.runtime_policy_to_kernel_patch(
        pol_named,
        capabilities=["acp_custom_agent_v1", "acp_custom_agent_profile_v1"],
        version="0.6.43",
    )
    assert patch_named.get("default_custom_agent_profile") == "team-helper"
    patch_old = impl.runtime_policy_to_kernel_patch(
        pol_named, capabilities=["acp_custom_agent_v1"], version="0.6.42"
    )
    assert "default_custom_agent_profile" not in patch_old
    assert patch_old.get("default_system_prompt_mode") == "zero"
    kcfg_named = {"run_dir": "/tmp/craggemini", "default_custom_agent_profile": "team-helper"}
    impl.strip_unsupported_kernel_policy(
        kcfg_named, "0.6.43", capabilities=["acp_custom_agent_profile_v1"]
    )
    assert kcfg_named.get("default_custom_agent_profile") == "team-helper"
    kcfg_old = {"run_dir": "/tmp/craggemini", "default_custom_agent_profile": "team-helper"}
    impl.strip_unsupported_kernel_policy(kcfg_old, "0.6.42", capabilities=["acp_custom_agent_v1"])
    assert "default_custom_agent_profile" not in kcfg_old
print("INODE_AND_CODING_AGENT_POLICY_OK")
