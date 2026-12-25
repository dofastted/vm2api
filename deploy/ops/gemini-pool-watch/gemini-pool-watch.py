#!/usr/bin/env python3
"""Proactive Gemini pool watcher & safe self-healer for vm2api host.

Runs periodically via systemd timer (`vm2api-gemini-pool-watch.timer`):
  1. Audits all Gemini environments via local panel API (`/api/panel/gemini` & `/api/panel/proxies`).
  2. Reports idle/zombie accounts (`gemini_proxy_unavailable`, `model_test_pending`,
     `reauth_required`, `verification_required`) and `/24` subnet collisions proactively.
  3. Optionally auto-heals safe cases when enabled in `/opt/vm2api/config/gemini-pool-watch.env`:
     - `AUTO_HEAL_PROXY=1`: rebinds `gemini_proxy_unavailable` authorized accounts to a clean,
       unused, /24-exclusive non-datacenter proxy (preferring residential ISPs), then runs
       a real test chat and re-enables scheduling only if the test passes.
     - `AUTO_HEAL_PENDING=1`: runs a real test chat on authorized `model_test_pending` accounts
       and enables scheduling only if the test passes.
"""

from __future__ import annotations

import ipaddress
import json
import os
import subprocess
import sys
import time
import urllib.error
import urllib.request
from datetime import datetime, timezone
from typing import Any

LOG_FILE = os.environ.get("GEMINI_WATCH_LOG", "/opt/vm2api/data/gemini-pool-watch.log")
STATE_FILE = os.environ.get("GEMINI_WATCH_STATE", "/opt/vm2api/data/gemini-pool-watch.last_alert")
COOLDOWN_SEC = int(os.environ.get("ALERT_COOLDOWN_SEC", "1800"))
MIN_AVAILABLE = int(os.environ.get("GEMINI_MIN_AVAILABLE", "20"))
AUTO_HEAL_PROXY = os.environ.get("AUTO_HEAL_PROXY", "0") == "1"
AUTO_HEAL_PENDING = os.environ.get("AUTO_HEAL_PENDING", "0") == "1"
AUTO_HEAL_MAX_PER_RUN = int(os.environ.get("AUTO_HEAL_MAX_PER_RUN", "5"))
TEST_MODEL = os.environ.get("GEMINI_TEST_MODEL", "gemini-4-neon")
ALERT_WEBHOOK_URL = os.environ.get("ALERT_WEBHOOK_URL", "").strip()

HIGH_RISK_DC_KEYWORDS = (
    "st network",
    "alibaba",
    "tencent",
    "cogent",
    "dmit",
    "zenlayer",
    "oxylabs",
    "decodo",
    "code200gtt",
    "m247",
    "datacamp",
    "vultr",
    "choopa",
    "hetzner",
    "digitalocean",
    "ovh",
    "leaseweb",
    "linode",
    "akamai",
    "contabo",
    "colocrossing",
    "hostpapa",
    "ringsquared",
    "innova",
    "google ireland",
)

RESIDENTIAL_ISP_KEYWORDS = (
    "centurylink",
    "comcast",
    "xfinity",
    "rcn",
    "at&t",
    "verizon",
    "charter",
    "spectrum",
    "cox communications",
    "frontier",
    "optimum",
    "rogers",
    "bell canada",
    "telus",
    "t-mobile",
)


def detect_api_key() -> str:
    key = os.environ.get("VM2API_API_KEY", "").strip()
    if key:
        return key
    for cname in ("vm2api-blue", "vm2api-green", "vm2api"):
        try:
            out = subprocess.check_output(
                ["docker", "exec", cname, "printenv", "API_KEY"],
                stderr=subprocess.DEVNULL,
                text=True,
                timeout=5,
            ).strip()
            if out:
                return out
        except Exception:
            continue
    return ""


def detect_base_url() -> str:
    bases = os.environ.get(
        "VM2API_API_BASES",
        "http://127.0.0.1:8787,http://127.0.0.1:8788,http://127.0.0.1:8789",
    )
    for base in (b.strip().rstrip("/") for b in bases.split(",") if b.strip()):
        try:
            with urllib.request.urlopen(f"{base}/health", timeout=3) as r:
                if r.status == 200:
                    return base
        except Exception:
            continue
    return "http://127.0.0.1:8787"


def api_req(
    base: str, api_key: str, method: str, path: str, body: dict[str, Any] | None = None, timeout: int = 20
) -> dict[str, Any]:
    data = json.dumps(body).encode("utf-8") if body is not None else None
    headers = {"x-api-key": api_key, "Accept": "application/json"}
    if data is not None:
        headers["Content-Type"] = "application/json"
    req = urllib.request.Request(f"{base}{path}", data=data, headers=headers, method=method)
    try:
        with urllib.request.urlopen(req, timeout=timeout) as resp:
            return json.loads(resp.read().decode("utf-8"))
    except urllib.error.HTTPError as exc:
        raw = exc.read().decode("utf-8", errors="replace")
        try:
            return json.loads(raw)
        except Exception:
            return {"ok": False, "error": {"code": f"http_{exc.code}", "message": raw[:200]}}


def ipv4_slash24(raw: Any) -> str | None:
    if not isinstance(raw, str) or not raw.strip():
        return None
    try:
        ip = ipaddress.IPv4Address(raw.strip())
        octets = str(ip).split(".")
        return f"{octets[0]}.{octets[1]}.{octets[2]}.0/24"
    except Exception:
        return None


def proxy_slash24(px: dict[str, Any]) -> str | None:
    geo = px.get("geo") if isinstance(px.get("geo"), dict) else {}
    for val in (geo.get("ip"), px.get("geo_ip"), px.get("host")):
        s24 = ipv4_slash24(val)
        if s24:
            return s24
    return None


def isp_tier(px: dict[str, Any]) -> int:
    """0=residential, 1=unknown/neutral, 2=high-risk DC."""
    geo = px.get("geo") if isinstance(px.get("geo"), dict) else {}
    text = " ".join(
        str(x or "") for x in (geo.get("isp"), px.get("label"), px.get("host"))
    ).lower()
    if any(k in text for k in HIGH_RISK_DC_KEYWORDS):
        return 2
    if any(k in text for k in RESIDENTIAL_ISP_KEYWORDS):
        return 0
    return 1


def run_test_chat(base: str, api_key: str, env_id: str) -> tuple[bool, str]:
    start = api_req(
        base,
        api_key,
        "POST",
        f"/api/panel/gemini/environments/{env_id}/test-chat",
        {"model": TEST_MODEL, "prompt": "reply ok"},
        timeout=20,
    )
    run_id = (start.get("data") or {}).get("run_id")
    if not start.get("ok") or not run_id:
        err = (start.get("error") or {}).get("code") or str(start)[:120]
        return False, f"start_failed:{err}"
    deadline = time.time() + 45
    while time.time() < deadline:
        time.sleep(2)
        poll = api_req(
            base,
            api_key,
            "GET",
            f"/api/panel/gemini/environments/{env_id}/test-chat/{run_id}",
            timeout=15,
        )
        data = poll.get("data") or {}
        state = data.get("state")
        if state == "completed":
            return True, "ok"
        if state == "failed":
            err = data.get("error")
            return False, f"test_failed:{str(err)[:120]}"
    return False, "test_timeout"


def send_alert(msg: str) -> None:
    if not ALERT_WEBHOOK_URL:
        return
    now = int(time.time())
    last = 0
    try:
        with open(STATE_FILE, "r", encoding="utf-8") as f:
            last = int(f.read().strip() or "0")
    except Exception:
        pass
    if now - last < COOLDOWN_SEC:
        return
    payload = json.dumps({"text": msg, "content": msg}).encode("utf-8")
    req = urllib.request.Request(
        ALERT_WEBHOOK_URL,
        data=payload,
        headers={"Content-Type": "application/json"},
        method="POST",
    )
    try:
        with urllib.request.urlopen(req, timeout=10):
            pass
        os.makedirs(os.path.dirname(STATE_FILE), exist_ok=True)
        with open(STATE_FILE, "w", encoding="utf-8") as f:
            f.write(str(now))
    except Exception as exc:
        print(f"alert webhook failed: {exc}", file=sys.stderr)


def main() -> int:
    api_key = detect_api_key()
    if not api_key:
        print("VM2API_API_KEY not found", file=sys.stderr)
        return 1
    base = detect_base_url()

    env_resp = api_req(base, api_key, "GET", "/api/panel/gemini", timeout=30)
    px_resp = api_req(base, api_key, "GET", "/api/panel/proxies", timeout=30)
    envs = (env_resp.get("data") or {}).get("environments") or []
    proxies_list = (px_resp.get("data") or {}).get("proxies") or []
    proxies = {p["id"]: p for p in proxies_list if isinstance(p, dict) and p.get("id")}

    available = []
    proxy_unavail = []
    pending_auth = []
    pending_disabled = []
    reauth = []
    verif = []
    s24_map: dict[str, list[str]] = {}

    for e in envs:
        eid = e.get("id") or ""
        avail = e.get("availability_state")
        sched = bool(e.get("schedulable"))
        auth = e.get("auth_state")
        reason = e.get("disabled_reason") or e.get("unschedulable_reason") or ""
        if avail == "available" and sched:
            available.append(e)
        if reason == "gemini_proxy_unavailable":
            proxy_unavail.append(e)
        elif reason == "model_test_pending":
            if auth == "authorized":
                pending_auth.append(e)
            else:
                pending_disabled.append(e)
        elif reason == "reauth_required":
            reauth.append(e)
        elif reason == "verification_required":
            verif.append(e)

        if auth != "disabled":
            px = proxies.get(e.get("proxy_id") or "")
            s24 = proxy_slash24(px) if px else None
            if s24:
                s24_map.setdefault(s24, []).append(eid)

    s24_conflicts = {k: v for k, v in s24_map.items() if len(v) > 1}
    used_s24 = set(s24_map.keys())
    used_px_ids = {e.get("proxy_id") for e in envs if e.get("auth_state") != "disabled" and e.get("proxy_id")}

    healed: list[str] = []
    heal_budget = AUTO_HEAL_MAX_PER_RUN

    if AUTO_HEAL_PROXY and heal_budget > 0:
        candidates = [
            p
            for p in proxies_list
            if p.get("enabled")
            and p.get("status") == "ok"
            and p.get("id") not in used_px_ids
            and isp_tier(p) < 2
            and proxy_slash24(p)
            and proxy_slash24(p) not in used_s24
        ]
        candidates.sort(
            key=lambda p: (
                isp_tier(p),
                0 if ((p.get("geo") or {}).get("country_code") in ("US", "CA")) else 1,
                p.get("latency_ms") or 9999,
            )
        )
        for e in proxy_unavail:
            if heal_budget <= 0 or not candidates:
                break
            if e.get("auth_state") != "authorized":
                continue
            eid = e["id"]
            cand = candidates.pop(0)
            res = api_req(
                base,
                api_key,
                "PUT",
                f"/api/panel/gemini/environments/{eid}/proxy",
                {"proxy_id": cand["id"]},
                timeout=20,
            )
            if not res.get("ok"):
                continue
            s24 = proxy_slash24(cand)
            if s24:
                used_s24.add(s24)
            ok_test, _ = run_test_chat(base, api_key, eid)
            if ok_test:
                api_req(
                    base,
                    api_key,
                    "PATCH",
                    f"/api/panel/gemini/environments/{eid}",
                    {"schedulable": True},
                    timeout=15,
                )
                healed.append(f"proxy:{eid}->{cand['id']}")
                heal_budget -= 1

    if AUTO_HEAL_PENDING and heal_budget > 0:
        for e in pending_auth:
            if heal_budget <= 0:
                break
            eid = e["id"]
            ok_test, _ = run_test_chat(base, api_key, eid)
            if ok_test:
                api_req(
                    base,
                    api_key,
                    "PATCH",
                    f"/api/panel/gemini/environments/{eid}",
                    {"schedulable": True},
                    timeout=15,
                )
                healed.append(f"pending:{eid}")
                heal_budget -= 1

    now_iso = datetime.now(timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ")
    reasons = []
    level = "OK"
    if len(available) < MIN_AVAILABLE:
        level = "WARNING"
        reasons.append(f"可用号不足({len(available)}<{MIN_AVAILABLE})")
    if proxy_unavail:
        level = "WARNING"
        reasons.append(f"代理离线假死={len(proxy_unavail)}")
    if pending_auth:
        level = "WARNING"
        reasons.append(f"已授权待测卡滞={len(pending_auth)}")
    if s24_conflicts:
        level = "CRITICAL"
        reasons.append(f"共享/24冲突段={len(s24_conflicts)}")
    if reauth or verif:
        if level == "OK":
            level = "WARNING"
        reasons.append(f"reauth={len(reauth)},verif={len(verif)}")

    line = (
        f"[{now_iso}] level={level} total={len(envs)} avail={len(available)} "
        f"proxy_unavail={len(proxy_unavail)} pending_auth={len(pending_auth)} "
        f"pending_disabled={len(pending_disabled)} reauth={len(reauth)} verif={len(verif)} "
        f"slash24_conflicts={len(s24_conflicts)} healed={len(healed)}"
    )
    if reasons:
        line += f' reasons="{"; ".join(reasons)}"'
    if healed:
        line += f' healed_items="{",".join(healed)}"'

    os.makedirs(os.path.dirname(LOG_FILE), exist_ok=True)
    with open(LOG_FILE, "a", encoding="utf-8") as f:
        f.write(line + "\n")
    print(line)

    if level != "OK" or healed:
        send_alert(f"[vm2api Gemini 号池巡检] {line}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
