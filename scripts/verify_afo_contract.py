#!/usr/bin/env python3
"""Repeatable dual-end contract & E2E verification for vm2api <-> AFO remediation & pool-mortality.

Modes:
  --mode static     (default) Verify source-level contract constants across vm2api and AFO repos.
  --mode self-test  Run an in-process loopback end-to-end test covering signed webhook delivery,
                    replay/signature rejection, idempotency, task creation, recheck -> recover
                    callback, and pool-mortality JSON schema validation.
  --mode e2e        Run the live E2E chain against running AFO and vm2api endpoints:
                      1) unsigned/bad-sig/expired webhook rejected (401)
                      2) signed Class-B event ingested (200, duplicate=false)
                      3) duplicate event_id ignored (200, duplicate=true)
                      4) GET /api/provider/remediation-tasks?status=open finds task
                      5) POST /api/provider/remediation-tasks/{id}/recheck triggers recover on vm2api
                      6) GET /api/integration/v1/analytics/pool-mortality?window=24h returns valid schema
                      7) signed account.recovered event ingested idempotently
"""

from __future__ import annotations

import argparse
import hashlib
import hmac
import http.server
import json
import os
import re
import sys
import threading
import time
import urllib.error
import urllib.request
from pathlib import Path
from typing import Any


REQUIRED_POOL_MORTALITY_TOP_KEYS = {
    "window",
    "from",
    "to",
    "generated_at",
    "pools",
    "proxy_subnets",
    "email_domains",
    "subscription_plans",
    "age_migrations",
}

REQUIRED_POOL_KEYS = {
    "pool_id",
    "pool_name",
    "system_prompt_mode",
    "alive_accounts",
    "dead_accounts",
    "auth_dead_count",
    "realtime_ban_count",
    "delayed_discovery_count",
    "other_death_count",
    "total_inbound_reqs",
    "upstream_200_reqs",
    "refusal_guard_400_reqs",
    "upstream_refusal_count",
    "total_cost_usd",
    "peak_concurrency_median",
    "peak_concurrency_max",
    "peak_rpm_max",
    "session_spill_busy_count",
    "cache_1h_write_reqs",
    "cache_1h_write_tokens",
    "cache_5m_write_tokens",
}

REQUIRED_PROXY_SUBNET_KEYS = {
    "pool_id",
    "pool_name",
    "isp",
    "subnet_24",
    "total_accounts",
    "dead_accounts",
    "total_cost_usd",
}

REQUIRED_EMAIL_DOMAIN_KEYS = {
    "pool_id",
    "pool_name",
    "domain_group",
    "total_accounts",
    "dead_accounts",
    "upstream_200_reqs",
    "total_cost_usd",
}

REQUIRED_PLAN_KEYS = {
    "pool_id",
    "pool_name",
    "plan",
    "total_accounts",
    "dead_accounts",
    "upstream_200_reqs",
    "total_cost_usd",
}

REQUIRED_AGE_MIGRATION_KEYS = {
    "pool_id",
    "pool_name",
    "age_bucket",
    "migration_source",
    "total_accounts",
    "dead_accounts",
    "upstream_200_reqs",
    "total_cost_usd",
}


def compute_signature(secret: str, timestamp: str, event_id: str, raw_body: bytes) -> str:
    mac = hmac.new(secret.encode("utf-8"), digestmod=hashlib.sha256)
    mac.update(timestamp.encode("utf-8"))
    mac.update(b".")
    mac.update(event_id.encode("utf-8"))
    mac.update(b".")
    mac.update(raw_body)
    return "sha256=" + mac.hexdigest()


def verify_signature(
    secret: str,
    timestamp: str,
    event_id: str,
    sig_header: str,
    raw_body: bytes,
    now_secs: float | None = None,
    replay_window_secs: int = 300,
) -> tuple[bool, str]:
    if not secret:
        return False, "webhook secret not configured"
    if not timestamp or not event_id or not sig_header:
        return False, "missing required signature headers"
    try:
        ts_val = int(timestamp)
    except ValueError:
        return False, "invalid timestamp header"
    now = time.time() if now_secs is None else now_secs
    if abs(now - ts_val) > replay_window_secs:
        return False, "timestamp outside replay window"
    if not sig_header.lower().startswith("sha256="):
        return False, "invalid signature format"
    expected = compute_signature(secret, timestamp, event_id, raw_body)
    if not hmac.compare_digest(sig_header.lower(), expected.lower()):
        return False, "signature mismatch"
    return True, ""


def http_json(
    method: str,
    url: str,
    headers: dict[str, str] | None = None,
    body: bytes | None = None,
    timeout: int = 15,
) -> tuple[int, Any]:
    req = urllib.request.Request(url, data=body, method=method)
    for k, v in (headers or {}).items():
        req.add_header(k, v)
    try:
        with urllib.request.urlopen(req, timeout=timeout) as resp:
            raw = resp.read().decode("utf-8")
            return resp.status, json.loads(raw) if raw else None
    except urllib.error.HTTPError as e:
        raw = e.read().decode("utf-8")
        try:
            parsed = json.loads(raw) if raw else None
        except json.JSONDecodeError:
            parsed = raw
        return e.code, parsed


def assert_pool_mortality_schema(payload: dict[str, Any]) -> None:
    data = payload.get("data", payload) if isinstance(payload, dict) else {}
    missing_top = REQUIRED_POOL_MORTALITY_TOP_KEYS - set(data.keys())
    assert not missing_top, f"pool-mortality missing top-level keys: {sorted(missing_top)}"
    for key in ("pools", "proxy_subnets", "email_domains", "subscription_plans", "age_migrations"):
        assert isinstance(data[key], list), f"{key} must be a JSON array"
    for row in data["pools"]:
        missing = REQUIRED_POOL_KEYS - set(row.keys())
        assert not missing, f"pool row missing keys: {sorted(missing)}"
    for row in data["proxy_subnets"]:
        missing = REQUIRED_PROXY_SUBNET_KEYS - set(row.keys())
        assert not missing, f"proxy_subnets row missing keys: {sorted(missing)}"
    for row in data["email_domains"]:
        missing = REQUIRED_EMAIL_DOMAIN_KEYS - set(row.keys())
        assert not missing, f"email_domains row missing keys: {sorted(missing)}"
    for row in data["subscription_plans"]:
        missing = REQUIRED_PLAN_KEYS - set(row.keys())
        assert not missing, f"subscription_plans row missing keys: {sorted(missing)}"
    for row in data["age_migrations"]:
        missing = REQUIRED_AGE_MIGRATION_KEYS - set(row.keys())
        assert not missing, f"age_migrations row missing keys: {sorted(missing)}"


def run_static_checks(vm2_root: Path, afo_root: Path, afo_rem_root: Path) -> None:
    vm2_rem = (vm2_root / "crates/gateway/gateway-bin/src/cp_wire/remediation.rs").read_text()
    vm2_rem_h = (vm2_root / "crates/control-plane/vm2-panel/src/handlers/remediation.rs").read_text()
    vm2_analytics = (vm2_root / "crates/control-plane/vm2-panel/src/handlers/analytics.rs").read_text()
    vm2_int_v1 = (vm2_root / "crates/gateway/gateway-bin/src/cp_routes/integration_v1.rs").read_text()
    vm2_int_h = (vm2_root / "crates/control-plane/vm2-panel/src/handlers/integration.rs").read_text()
    afo_events = (afo_rem_root / "internal/httpapi/handlers_vm2api_events.go").read_text()
    afo_server = (afo_rem_root / "internal/httpapi/server.go").read_text()
    afo_int = (afo_rem_root / "internal/adapter/external_vm_api/integration.go").read_text()
    afo_pm = (afo_root / "internal/adapter/external_vm_api/vm2api_pool_mortality.go").read_text()

    checks: list[tuple[str, bool]] = [
        ("AFO webhook route POST /api/integration/v1/events", 'Post("/api/integration/v1/events", s.vm2apiRemediationEvent)' in afo_server),
        ("Header X-VM2-Timestamp aligned", '"X-VM2-Timestamp"' in vm2_rem and '"X-VM2-Timestamp"' in afo_events),
        ("Header X-VM2-Event-Id aligned", '"X-VM2-Event-Id"' in vm2_rem and '"X-VM2-Event-Id"' in afo_events),
        ("Header X-VM2-Signature aligned", '"X-VM2-Signature"' in vm2_rem and '"X-VM2-Signature"' in afo_events),
        ("HMAC format {ts}.{event_id}.{body} with sha256=", 'format!("{timestamp}.{event_id}.{body}")' in vm2_rem and 'format!("sha256={hex_sig}")' in vm2_rem and 'const prefix = "sha256="' in afo_events),
        ("AFO replay window is 5 minutes", bool(re.search(r"vm2EventReplayWindow\s*=\s*5\s*\*\s*time\.Minute", afo_events))),
        ("Event types aligned", all(t in vm2_rem and t in afo_events for t in ("account.class_a_banned", "account.class_b_action_required", "account.recovered"))),
        ("Payload fields aligned", all(f'"{k}"' in vm2_rem and f'json:"{k}"' in afo_events for k in (
            "event_id", "event_type", "platform", "pool", "external_id", "node_id", "vm_id",
            "email_masked", "ownership_type", "supplier_user_id", "supplier_id", "supplier_name",
            "severity_class", "reason_code", "evidence_summary", "action_url",
            "remediation_action", "actions_taken", "pool_active", "pool_total", "pool_watermark",
        ))),
        ("Recover endpoint route aligned", '"/api/panel/remediation/recover"' in vm2_rem_h and '["remediation", "recover"]' in vm2_rem and '"/remediation/recover"' in afo_int),
        ("Recover request body fields aligned", all(k in vm2_rem_h and f'"{k}"' in afo_int for k in ("platform", "node_id", "trigger_recheck"))),
        ("Outbox pauses when webhook secret is empty", "cfg.secret.trim().is_empty()" in vm2_rem),
        ("Pool mortality route mounted on integration v1", '"/analytics/pool-mortality"' in vm2_int_v1 and '"/api/panel/analytics/pool-mortality"' in vm2_analytics and '"/analytics/pool-mortality"' in afo_pm),
        ("Pool mortality accepts overview:read or analytics:read", '"analytics:read"' in vm2_int_h and 'any_of_scopes: &["overview:read", "analytics:read"]' in vm2_int_v1),
        ("Pool mortality response fields match AFO parser", all(
            f"pub {k}" in vm2_analytics and f'json:"{k}' in afo_pm
            for k in (
                "window", "from", "to", "generated_at", "pools", "proxy_subnets",
                "email_domains", "subscription_plans", "age_migrations",
                "pool_id", "pool_name", "system_prompt_mode", "alive_accounts",
                "dead_accounts", "auth_dead_count", "realtime_ban_count",
                "delayed_discovery_count", "other_death_count", "total_inbound_reqs",
                "upstream_200_reqs", "refusal_guard_400_reqs", "upstream_refusal_count",
                "total_cost_usd", "peak_concurrency_median", "peak_concurrency_max",
                "peak_rpm_max", "session_spill_busy_count", "cache_1h_write_reqs",
                "cache_1h_write_tokens", "cache_5m_write_tokens",
                "isp", "subnet_24", "domain_group", "plan", "age_bucket", "migration_source",
            )
        )),
        ("Pool mortality excludes refusal_guard from upstream_200_reqs", bool(re.search(r"intercept.*<> 'refusal_guard'", vm2_analytics))),
    ]
    failed = [name for name, ok in checks if not ok]
    for name, ok in checks:
        print(f"[{'PASS' if ok else 'FAIL'}] {name}")
    if failed:
        raise SystemExit(f"Static contract checks failed: {failed}")
    print(f"All {len(checks)} static contract checks passed.")


def run_self_test() -> None:
    secret = "whsec_self_test_only"
    int_token = "sk-int-self-test-token-123456"
    state: dict[str, Any] = {
        "events": set(),
        "tasks": {},
        "recover_calls": [],
    }
    vm2_url_holder = {"url": ""}

    class MockHandler(http.server.BaseHTTPRequestHandler):
        def log_message(self, format: str, *args: Any) -> None:  # noqa: A002
            return

        def _send(self, status: int, body: dict[str, Any]) -> None:
            raw = json.dumps(body).encode("utf-8")
            self.send_response(status)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(raw)))
            self.end_headers()
            self.wfile.write(raw)

        def do_POST(self) -> None:
            length = int(self.headers.get("Content-Length", "0"))
            raw = self.rfile.read(length)
            if self.path == "/api/integration/v1/events":
                ts = self.headers.get("X-VM2-Timestamp", "")
                eid = self.headers.get("X-VM2-Event-Id", "")
                sig = self.headers.get("X-VM2-Signature", "")
                ok, why = verify_signature(secret, ts, eid, sig, raw)
                if not ok:
                    self._send(401, {"error": "UNAUTHORIZED", "message": why})
                    return
                ev = json.loads(raw.decode("utf-8"))
                if eid in state["events"]:
                    self._send(200, {"ok": True, "duplicate": True, "event_id": eid})
                    return
                state["events"].add(eid)
                if ev["event_type"] == "account.class_b_action_required":
                    tid = "rt_selftest_1"
                    state["tasks"][tid] = {
                        "id": tid,
                        "event_id": eid,
                        "platform": ev["platform"],
                        "external_id": ev["external_id"],
                        "task_type": "verify_required",
                        "status": "pending",
                        "reason_code": ev["reason_code"],
                    }
                    self._send(200, {"ok": True, "duplicate": False, "event_id": eid, "ownership_type": "supplier", "task_id": tid})
                elif ev["event_type"] == "account.recovered":
                    for t in state["tasks"].values():
                        if t["external_id"] == ev["external_id"]:
                            t["status"] = "resolved"
                    self._send(200, {"ok": True, "duplicate": False, "event_id": eid, "ownership_type": "supplier", "task_id": ""})
                else:
                    self._send(200, {"ok": True, "duplicate": False, "event_id": eid, "ownership_type": "owned", "task_id": ""})
                return

            if self.path == "/api/integration/v1/remediation/recover":
                if self.headers.get("Authorization") != f"Bearer {int_token}":
                    self._send(401, {"ok": False, "error": {"code": "invalid_integration_token", "message": "Invalid"}})
                    return
                body = json.loads(raw.decode("utf-8"))
                state["recover_calls"].append(body)
                self._send(200, {
                    "ok": True,
                    "data": {
                        "platform": body["platform"],
                        "node_id": body["node_id"],
                        "vm_id": None,
                        "resolved_actions": 1,
                        "cleared_health_rows": 1,
                        "reenabled": True,
                        "event_id": "rec_selftest_1",
                    },
                })
                return

            m = re.fullmatch(r"/api/provider/remediation-tasks/([^/]+)/recheck", self.path)
            if m:
                tid = m.group(1)
                task = state["tasks"].get(tid)
                if not task:
                    self._send(404, {"error": "NOT_FOUND"})
                    return
                req_body = json.dumps({
                    "platform": task["platform"],
                    "node_id": task["external_id"],
                    "trigger_recheck": True,
                }).encode("utf-8")
                code, _ = http_json(
                    "POST",
                    f"{vm2_url_holder['url']}/api/integration/v1/remediation/recover",
                    headers={"Content-Type": "application/json", "Authorization": f"Bearer {int_token}"},
                    body=req_body,
                )
                assert code == 200, f"recover callback failed: {code}"
                task["status"] = "resolved"
                self._send(200, {"ok": True, "task": task})
                return

            self._send(404, {"error": "NOT_FOUND"})

        def do_GET(self) -> None:
            if self.path.startswith("/api/provider/remediation-tasks"):
                items = [t for t in state["tasks"].values() if t["status"] in ("pending", "in_progress", "rechecking")]
                self._send(200, {"items": items})
                return
            if self.path.startswith("/api/integration/v1/analytics/pool-mortality"):
                self._send(200, {
                    "ok": True,
                    "data": {
                        "window": "24h",
                        "from": "2026-12-23T04:00:00Z",
                        "to": "2026-12-24T04:00:00Z",
                        "generated_at": "2026-12-24T04:00:05Z",
                        "pools": [{
                            "pool_id": "pool_1", "pool_name": "P1", "system_prompt_mode": "passthrough",
                            "alive_accounts": 10, "dead_accounts": 1, "auth_dead_count": 1,
                            "realtime_ban_count": 1, "delayed_discovery_count": 0, "other_death_count": 0,
                            "total_inbound_reqs": 1100, "upstream_200_reqs": 1000, "refusal_guard_400_reqs": 100,
                            "upstream_refusal_count": 2, "total_cost_usd": 80.5,
                            "peak_concurrency_median": 2.0, "peak_concurrency_max": 4, "peak_rpm_max": 15.0,
                            "session_spill_busy_count": 12, "cache_1h_write_reqs": 100,
                            "cache_1h_write_tokens": 50000, "cache_5m_write_tokens": 100000,
                        }],
                        "proxy_subnets": [{"pool_id": "pool_1", "pool_name": "P1", "isp": "Cogent", "subnet_24": "38.142.88.0/24", "total_accounts": 2, "dead_accounts": 1, "total_cost_usd": 40.0}],
                        "email_domains": [{"pool_id": "pool_1", "pool_name": "P1", "domain_group": "gmail.com", "total_accounts": 5, "dead_accounts": 1, "upstream_200_reqs": 600, "total_cost_usd": 50.0}],
                        "subscription_plans": [{"pool_id": "pool_1", "pool_name": "P1", "plan": "max_20x", "total_accounts": 8, "dead_accounts": 1, "upstream_200_reqs": 900, "total_cost_usd": 75.0}],
                        "age_migrations": [{"pool_id": "pool_1", "pool_name": "P1", "age_bucket": "7-30d", "migration_source": "created_in_pool", "total_accounts": 6, "dead_accounts": 1, "upstream_200_reqs": 700, "total_cost_usd": 60.0}],
                    },
                })
                return
            self._send(404, {"error": "NOT_FOUND"})

    srv = http.server.ThreadingHTTPServer(("127.0.0.1", 0), MockHandler)
    port = srv.server_address[1]
    base = f"http://127.0.0.1:{port}"
    vm2_url_holder["url"] = base
    t = threading.Thread(target=srv.serve_forever, daemon=True)
    t.start()
    try:
        run_live_e2e(base, base, secret, int_token, "mock-supplier-token")
    finally:
        srv.shutdown()
        srv.server_close()
    assert len(state["recover_calls"]) == 1, f"expected 1 recover call, got {state['recover_calls']}"
    assert state["recover_calls"][0] == {"platform": "gemini", "node_id": "env_verify_1", "trigger_recheck": True}
    print("[PASS] Self-test loopback chain passed.")


def run_live_e2e(
    afo_url: str,
    vm2_url: str,
    webhook_secret: str,
    integration_token: str,
    supplier_token: str,
    platform: str = "gemini",
    external_id: str = "env_verify_1",
) -> None:
    afo_url = afo_url.rstrip("/")
    vm2_url = vm2_url.rstrip("/")
    now_ts = str(int(time.time()))
    event_id = f"e2e_rem_{int(time.time() * 1000)}"
    payload = {
        "event_id": event_id,
        "event_type": "account.class_b_action_required",
        "platform": platform,
        "pool": "e2e-pool",
        "node_type": "gemini_env" if platform == "gemini" else "account",
        "node_id": external_id,
        "external_id": external_id,
        "email_masked": "e2***@example.com",
        "ownership_type": "supplier",
        "severity_class": "B",
        "reason_code": "verify_account",
        "evidence_summary": "source=e2e_contract_verify",
        "action_url": "https://accounts.google.com/ServiceLogin",
        "remediation_action": "schedulable=0",
        "actions_taken": ["schedulable=0"],
        "pool_active": 4,
        "pool_total": 5,
        "pool_watermark": {"active": 4, "total": 5},
    }
    raw = json.dumps(payload).encode("utf-8")

    # 1. Invalid signature -> 401
    code, _ = http_json(
        "POST",
        f"{afo_url}/api/integration/v1/events",
        headers={
            "Content-Type": "application/json",
            "X-VM2-Timestamp": now_ts,
            "X-VM2-Event-Id": event_id,
            "X-VM2-Signature": "sha256=" + "0" * 64,
        },
        body=raw,
    )
    assert code == 401, f"bad signature expected 401, got {code}"

    # 2. Expired timestamp -> 401
    old_ts = str(int(time.time()) - 600)
    old_sig = compute_signature(webhook_secret, old_ts, event_id, raw)
    code, _ = http_json(
        "POST",
        f"{afo_url}/api/integration/v1/events",
        headers={
            "Content-Type": "application/json",
            "X-VM2-Timestamp": old_ts,
            "X-VM2-Event-Id": event_id,
            "X-VM2-Signature": old_sig,
        },
        body=raw,
    )
    assert code == 401, f"expired timestamp expected 401, got {code}"

    # 3. Valid signed Class-B event -> 200 duplicate=false
    sig = compute_signature(webhook_secret, now_ts, event_id, raw)
    headers = {
        "Content-Type": "application/json",
        "X-VM2-Timestamp": now_ts,
        "X-VM2-Event-Id": event_id,
        "X-VM2-Signature": sig,
    }
    code, res = http_json("POST", f"{afo_url}/api/integration/v1/events", headers=headers, body=raw)
    assert code == 200 and res.get("ok") is True and res.get("duplicate") is False, f"unexpected ingest: {code} {res}"
    task_id = res.get("task_id")

    # 4. Replay same event_id -> 200 duplicate=true
    code, dup = http_json("POST", f"{afo_url}/api/integration/v1/events", headers=headers, body=raw)
    assert code == 200 and dup.get("duplicate") is True, f"expected duplicate=true, got {code} {dup}"

    # 5. Query open remediation tasks & trigger recheck -> recover callback
    if task_id:
        auth_h = {"Authorization": f"Bearer {supplier_token}"}
        code, task_list = http_json("GET", f"{afo_url}/api/provider/remediation-tasks?status=open", headers=auth_h)
        assert code == 200, f"list tasks failed: {code} {task_list}"
        assert any(t.get("id") == task_id for t in task_list.get("items", [])), f"task {task_id} missing in open list"

        code, rc = http_json("POST", f"{afo_url}/api/provider/remediation-tasks/{task_id}/recheck", headers=auth_h)
        assert code == 200 and rc.get("ok") is True and rc.get("task", {}).get("status") == "resolved", f"recheck failed: {code} {rc}"

    # 6. Query pool-mortality analytics contract
    code, pm = http_json(
        "GET",
        f"{vm2_url}/api/integration/v1/analytics/pool-mortality?window=24h",
        headers={"Authorization": f"Bearer {integration_token}"},
    )
    assert code == 200, f"pool-mortality failed: {code} {pm}"
    assert_pool_mortality_schema(pm)

    # 7. Deliver signed account.recovered event
    rec_id = f"rec_{event_id}"
    rec_payload = {
        "event_id": rec_id,
        "event_type": "account.recovered",
        "platform": platform,
        "pool": "e2e-pool",
        "node_type": "gemini_env" if platform == "gemini" else "account",
        "node_id": external_id,
        "external_id": external_id,
        "evidence_summary": "operator_recovery; force_unban=false, trigger_recheck=true",
        "remediation_action": "auth_state=enabled,schedulable=1,recheck_passed",
        "actions_taken": ["auth_state=enabled", "schedulable=1", "recheck_passed"],
        "pool_active": 5,
        "pool_total": 5,
        "pool_watermark": {"active": 5, "total": 5},
    }
    rec_raw = json.dumps(rec_payload).encode("utf-8")
    rec_sig = compute_signature(webhook_secret, now_ts, rec_id, rec_raw)
    code, rec_res = http_json(
        "POST",
        f"{afo_url}/api/integration/v1/events",
        headers={
            "Content-Type": "application/json",
            "X-VM2-Timestamp": now_ts,
            "X-VM2-Event-Id": rec_id,
            "X-VM2-Signature": rec_sig,
        },
        body=rec_raw,
    )
    assert code == 200 and rec_res.get("ok") is True and rec_res.get("duplicate") is False, f"recovered failed: {code} {rec_res}"
    print("[PASS] E2E chain passed (401 guards, ingest, idempotency, recheck->recover, pool-mortality schema, recovered).")


def main() -> int:
    parser = argparse.ArgumentParser(description="Verify vm2api <-> AFO remediation & pool-mortality contracts.")
    parser.add_argument("--mode", choices=("static", "self-test", "e2e"), default="static")
    parser.add_argument("--vm2-root", default=str(Path(__file__).resolve().parent.parent))
    parser.add_argument("--afo-root", default="/Users/panjinhe/developer/heyroute-ai/afo-claudify")
    parser.add_argument("--afo-rem-root", default="/Users/panjinhe/developer/heyroute-ai/afo-claudify-remediation")
    parser.add_argument("--afo-url", default=os.environ.get("AFO_BASE_URL", ""))
    parser.add_argument("--vm2-url", default=os.environ.get("VM2API_BASE_URL", ""))
    parser.add_argument("--webhook-secret", default=os.environ.get("VM2API_EVENT_WEBHOOK_SECRET", ""))
    parser.add_argument("--integration-token", default=os.environ.get("VM2API_INTEGRATION_TOKEN", ""))
    parser.add_argument("--supplier-token", default=os.environ.get("AFO_SUPPLIER_TOKEN", ""))
    parser.add_argument("--platform", default="gemini")
    parser.add_argument("--external-id", default="env_verify_1")
    args = parser.parse_args()

    if args.mode == "static":
        run_static_checks(Path(args.vm2_root), Path(args.afo_root), Path(args.afo_rem_root))
    elif args.mode == "self-test":
        run_self_test()
    else:
        missing = [
            name for name, val in (
                ("--afo-url", args.afo_url),
                ("--vm2-url", args.vm2_url),
                ("--webhook-secret", args.webhook_secret),
                ("--integration-token", args.integration_token),
                ("--supplier-token", args.supplier_token),
            ) if not val
        ]
        if missing:
            parser.error(f"e2e mode requires: {', '.join(missing)}")
        run_live_e2e(
            args.afo_url,
            args.vm2_url,
            args.webhook_secret,
            args.integration_token,
            args.supplier_token,
            platform=args.platform,
            external_id=args.external_id,
        )
    return 0


if __name__ == "__main__":
    sys.exit(main())
