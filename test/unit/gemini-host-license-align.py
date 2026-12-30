import base64
import json
import tempfile
from importlib.util import module_from_spec, spec_from_file_location
from pathlib import Path
from types import SimpleNamespace
from unittest.mock import patch

ROOT = Path(__file__).resolve().parents[2]
spec = spec_from_file_location("gemini_host", ROOT / "scripts/gemini-host.py")
impl = module_from_spec(spec)
spec.loader.exec_module(impl)

native_spec = spec_from_file_location("gemini_host_native", ROOT / "scripts/gemini_host_native.py")
native_impl = module_from_spec(native_spec)
native_spec.loader.exec_module(native_impl)

KEY_A = "a" * 64
KEY_B = "b" * 64


def make_permit(payload_key_id, version=1):
    body = json.dumps({"version": version, "product": "craggemini", "payload_key_id": payload_key_id}).encode("utf-8")
    encoded = base64.urlsafe_b64encode(body).decode("ascii").rstrip("=")
    return f"CRAGS1.{encoded}.{'A' * 86}"


# 1. CLI error classification preserves structured JSON codes, stderr semantics, and sync-pending.
assert impl.classify_craggemini_license_cli_error(
    json.dumps({"code": "license_payload_key_mismatch"}), ""
) == (403, "license_payload_key_mismatch")
assert impl.classify_craggemini_license_cli_error(
    json.dumps({"code": "license_format_superseded"}), ""
) == (403, "license_format_superseded")
assert impl.classify_craggemini_license_cli_error(
    "", "craggemini: license format superseded"
) == (403, "license_format_superseded")
assert impl.classify_craggemini_license_cli_error(
    json.dumps({"code": "license_invalid"}), "", sync_pending=True
) == (503, "gemini_subscription_sync_pending")
assert impl.classify_craggemini_license_cli_error(
    "", "craggemini: The CRAGGemini license payload key does not match the installed package."
) == (403, "license_payload_key_mismatch")
assert impl.classify_craggemini_license_cli_error(
    "", "craggemini: This CRAGGemini permit belongs to a different instance, seat, or host."
) == (403, "license_binding_mismatch")
assert impl.classify_craggemini_license_cli_error(
    "", "craggemini: The CRAGGemini license has expired."
) == (403, "license_expired")
assert impl.classify_craggemini_license_cli_error(
    "", "craggemini: The CRAGGemini license is not valid yet."
) == (403, "license_not_yet_valid")
assert impl.classify_craggemini_license_cli_error(
    "", "craggemini: CRAGGemini license trust is unconfigured."
) == (403, "license_unconfigured")
assert impl.classify_craggemini_license_cli_error(
    "", "craggemini: A CRAG subscription permit or registration code is required for craggemini."
) == (403, "license_required")
assert impl.classify_craggemini_license_cli_error(
    "", "craggemini: The CRAGGemini license or encrypted package is invalid.", sync_pending=True
) == (503, "gemini_subscription_sync_pending")
assert impl.classify_craggemini_license_cli_error(
    "", "craggemini: The CRAGGemini license or encrypted package is invalid.", sync_pending=False
) == (403, "license_invalid")

assert impl.classify_craggemini_license_cli_error(
    "",
    "bwrap: Can't find source path /opt/vm2api/share/gemini/current/craggemini: Permission denied",
) == (503, "gemini_sandbox_unavailable")
assert impl.classify_craggemini_license_cli_error(
    "", "bwrap: Can't bind mount on /usr/var/www/bwrap-test: Permission denied"
) == (503, "gemini_sandbox_unavailable")
assert impl.classify_craggemini_license_cli_error(
    "", "bwrap: Can't mount proc on /newroot/proc: Operation not permitted"
) == (503, "gemini_sandbox_unavailable")
assert impl.classify_craggemini_license_cli_error(
    "", "bwrap: execvp /opt/craggemini: Permission denied"
) == (503, "gemini_sandbox_unavailable")
assert impl.classify_craggemini_license_cli_error(
    "",
    "bwrap: Warning: hiding non-empty subdir /tmp\n"
    "craggemini: The CRAGGemini license or encrypted package is invalid.",
    sync_pending=False,
) == (403, "license_invalid")
assert impl.classify_craggemini_license_cli_error(
    "",
    "bwrap: Can't find source path /opt/vm2api/share/gemini/current/craggemini: Permission denied",
    sync_pending=True,
) == (503, "gemini_sandbox_unavailable")
with patch.object(impl, "_apparmor_sandbox_evidence", return_value=True):
    assert impl.classify_craggemini_license_cli_error(
        "", "bwrap: setting up uid map: Permission denied"
    ) == (503, "gemini_sandbox_apparmor_restricted")
with patch.object(impl, "_apparmor_sandbox_evidence", return_value=False):
    assert impl.classify_craggemini_license_cli_error(
        "", "bwrap: failed to setup new user namespace: Operation not permitted"
    ) == (503, "gemini_sandbox_unavailable")

# 1b. bwrap failures on crag_host_dir distinguish permission denied vs missing path.
assert impl.classify_craggemini_license_cli_error(
    "",
    "bwrap: Can't find source path /opt/vm2api/data/crag-gemini-subscription/public: Permission denied",
    crag_host_dir="/opt/vm2api/data/crag-gemini-subscription/public",
) == (503, "gemini_crag_host_dir_permission_denied")
assert impl.classify_craggemini_license_cli_error(
    "",
    "bwrap: Can't find source path /opt/vm2api/data/crag-gemini-subscription/public: No such file or directory",
    crag_host_dir="/opt/vm2api/data/crag-gemini-subscription/public",
) == (503, "gemini_crag_host_dir_missing")

# 2. Permit payload_key_id extraction & status reconciliation (including v0.4.10 and v0.6.0 v2 permit compatibility).
assert impl.extract_permit_payload_key_id(make_permit(KEY_A, version=1)) == KEY_A
assert impl.extract_permit_payload_key_id(make_permit(KEY_B, version=2)) == KEY_B
assert impl.extract_permit_payload_key_id("invalid-token") is None

reconciled_sync = impl.reconcile_craggemini_license_status(
    {"product": "craggemini", "status": "invalid", "valid": False, "code": "license_invalid"},
    sync_pending=True,
)
assert reconciled_sync["valid"] is False
assert reconciled_sync["status"] == "sync_pending"
assert reconciled_sync["code"] == "gemini_subscription_sync_pending"
assert reconciled_sync["sync_pending"] is True

reconciled_mismatch = impl.reconcile_craggemini_license_status(
    {"product": "craggemini", "status": "valid", "valid": True, "seat": 2},
    expected_payload_key_id=KEY_B,
    permit_payload_key_id=KEY_A,
    sync_pending=False,
)
assert reconciled_mismatch["valid"] is False
assert reconciled_mismatch["status"] == "invalid"
assert reconciled_mismatch["code"] == "license_payload_key_mismatch"
assert reconciled_mismatch["payload_key_id"] == KEY_A

reconciled_match = impl.reconcile_craggemini_license_status(
    {"product": "craggemini", "status": "valid", "valid": True, "seat": 2},
    expected_payload_key_id=KEY_B,
    permit_payload_key_id=KEY_B,
    sync_pending=False,
)
assert reconciled_match["valid"] is True
assert reconciled_match.get("code") is None

# 3. Host.license_status reads manifest.json, registration.code, and sync-pending end-to-end.
with tempfile.TemporaryDirectory(prefix="gemini-license-align-") as tmp:
    root = Path(tmp)
    payload_dir = root / "payload"
    payload_dir.mkdir()
    (payload_dir / "manifest.json").write_text(json.dumps({"payload": {"key_id": KEY_B}}))
    host_dir = root / "host-public"
    host_dir.mkdir()
    env_id = "gemini-env-1"
    lic_dir = root / env_id / "crag-license"
    lic_dir.mkdir(parents=True)
    (lic_dir / "registration.code").write_text(make_permit(KEY_A) + "\n")

    host = object.__new__(impl.Host)
    host.directory = root
    host.payload = payload_dir
    host.payload_mode = "crag_subscription"
    host.crag_host_dir = host_dir
    env = {"id": env_id, "auth_method": "oauth"}

    with patch.object(
        host,
        "run_craggemini_license_cli",
        return_value={"product": "craggemini", "status": "valid", "valid": True, "seat": 1},
    ):
        status = host.license_status(env)
    assert status["valid"] is False
    assert status["code"] == "license_payload_key_mismatch"
    assert status["payload_key_id"] == KEY_A
    assert status["seat_required"] is True

    (host_dir / "sync-pending").write_text("pending\n")
    with patch.object(
        host,
        "run_craggemini_license_cli",
        return_value={"product": "craggemini", "status": "invalid", "valid": False, "code": "license_invalid"},
    ):
        sync_status = host.license_status(env)
    assert sync_status["valid"] is False
    assert sync_status["code"] == "gemini_subscription_sync_pending"
    assert sync_status["sync_pending"] is True

    with patch.object(
        host,
        "run_craggemini_license_cli",
        side_effect=impl.Failure(503, "gemini_sandbox_unavailable"),
    ):
        sandbox_status = host.license_status(env, use_cache=False)
    assert sandbox_status["valid"] is False
    assert sandbox_status["code"] == "gemini_sandbox_unavailable"

# 4. Native worker error mapping preserves new codes with aligned HTTP statuses.
err_key = native_impl._map_worker_error(403, {"code": "license_payload_key_mismatch", "error": "mismatch"})
assert (err_key.code, err_key.status) == ("license_payload_key_mismatch", 403)
err_sup = native_impl._map_worker_error(403, {"code": "license_format_superseded", "error": "superseded"})
assert (err_sup.code, err_sup.status) == ("license_format_superseded", 403)
err_sync = native_impl._map_worker_error(503, {"code": "gemini_subscription_sync_pending", "error": "syncing"})
assert (err_sync.code, err_sync.status) == ("gemini_subscription_sync_pending", 503)

err_ctx_code = native_impl._map_worker_error(
    502,
    {"code": "context_length_exceeded", "error": "context window full", "retryable": True, "failoverable": True},
)
assert (err_ctx_code.code, err_ctx_code.status, err_ctx_code.retryable, err_ctx_code.failoverable, err_ctx_code.upstream_status) == (
    "gemini_invalid_request",
    400,
    False,
    False,
    400,
)
err_ctx_traj = native_impl._map_worker_error(
    502,
    {
        "code": "acp_executor_error",
        "error": "agent executor error: generating and executing: serializing trajectory: no messages fit in token budget",
    },
)
assert (err_ctx_traj.code, err_ctx_traj.status, err_ctx_traj.retryable, err_ctx_traj.failoverable, err_ctx_traj.upstream_status) == (
    "gemini_invalid_request",
    400,
    False,
    False,
    400,
)

# 5. >50 OAuth environments: parallel bounded prewarm, SWR on entitlement roster update,
#    and fail-closed invalidation when entitlement.code is removed or revoked is added.
import threading
import time as _time

with tempfile.TemporaryDirectory(prefix="gemini-license-scale-") as tmp:
    root = Path(tmp)
    payload_dir = root / "payload"
    payload_dir.mkdir()
    (payload_dir / "manifest.json").write_text(json.dumps({"payload": {"key_id": KEY_B}}))
    (payload_dir / "craggemini").write_bytes(b"bin")
    (payload_dir / "craggemini.payload.enc").write_bytes(b"enc")
    (payload_dir / "crag-license-public.pem").write_text("pem")
    host_dir = root / "host-public"
    host_dir.mkdir()
    ent_file = host_dir / "entitlement.code"
    ent_file.write_text("CRAGH2.v1\n")

    host = object.__new__(impl.Host)
    host.directory = root
    host.payload = payload_dir
    host.payload_mode = "crag_subscription"
    host.verified_payload = "0.6.14"
    host.crag_host_dir = host_dir

    envs = []
    for idx in range(55):
        eid = f"gemini-{idx:024x}"
        lic_dir = root / eid / "crag-license"
        lic_dir.mkdir(parents=True)
        (lic_dir / "registration.code").write_text(make_permit(KEY_B) + "\n")
        (lic_dir / "device.json").write_text("{}")
        envs.append({"id": eid, "auth_method": "oauth"})

    stats = {"active": 0, "peak": 0, "total": 0}
    call_lock = threading.Lock()

    def fake_cli(env, extra_args, input_code=None):
        with call_lock:
            stats["active"] += 1
            stats["total"] += 1
            if stats["active"] > stats["peak"]:
                stats["peak"] = stats["active"]
        _time.sleep(0.015)
        with call_lock:
            stats["active"] -= 1
        return {
            "product": "craggemini",
            "status": "valid",
            "valid": True,
            "seat": 1,
            "payload_key_id": KEY_B,
            "expires_at": int(_time.time()) + 3600,
        }

    with patch.object(host, "run_craggemini_license_cli", side_effect=fake_cli):
        # Cold prewarm runs concurrently across >50 envs.
        host._prewarm_license_cache_unlocked(envs, allow_swr=True)
        assert stats["total"] == 55
        assert stats["peak"] >= 2, f"expected parallel prewarm, got peak={stats['peak']}"

        # Adding a 56th env updates entitlement.code; list SWR serves the 55 existing
        # envs synchronously without re-forking them on the request path, while verifying
        # only the newly added env synchronously.
        new_eid = f"gemini-{55:024x}"
        new_lic = root / new_eid / "crag-license"
        new_lic.mkdir(parents=True)
        (new_lic / "registration.code").write_text(make_permit(KEY_B) + "\n")
        (new_lic / "device.json").write_text("{}")
        new_env = {"id": new_eid, "auth_method": "oauth"}
        envs_56 = [*envs, new_env]
        ent_file.write_text("CRAGH2.v2-with-56-seats\n")

        bg_scheduled = []
        with patch.object(
            host,
            "_schedule_bg_license_refresh",
            side_effect=lambda stale: bg_scheduled.extend(e["id"] for e in stale),
        ):
            before = stats["total"]
            host._prewarm_license_cache_unlocked(envs_56, allow_swr=True)
            assert stats["total"] - before == 1, f"expected only 1 blocking check for new env, got {stats['total'] - before}"
            assert len(bg_scheduled) == 55
            # Cached view under allow_swr=True succeeds with zero extra CLI forks.
            for item in envs_56:
                st = host.license_status(item, use_cache=True, allow_swr=True)
                assert st["valid"] is True
            assert stats["total"] - before == 1

        # Fail-closed: deleting entitlement.code invalidates SWR immediately.
        ent_file.unlink()
        cached_after_del, _ = host._get_cached_license_status(envs[0], allow_swr=True)
        assert cached_after_del is None, "deleting entitlement.code must invalidate SWR immediately"

        # Fail-closed: adding revoked file invalidates SWR immediately.
        ent_file.write_text("CRAGH2.v3\n")
        host.license_status(envs[0], use_cache=True, allow_swr=False)
        (host_dir / "revoked").write_text("1\n")
        cached_after_revoke, _ = host._get_cached_license_status(envs[0], allow_swr=True)
        assert cached_after_revoke is None, "creating revoked marker must invalidate SWR immediately"

print("gemini-host-license-align: ok")
