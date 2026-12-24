#!/usr/bin/env python3
import json
import os
import subprocess
import sys
import urllib.request

ROUTING_OVERRIDE_PATH = os.environ.get(
    "VM2API_ROUTING_OVERRIDE_PATH", "/opt/vm2api/data/routing.override.json"
)
REFUSAL_OVERRIDE_PATH = os.environ.get(
    "VM2API_REFUSAL_OVERRIDE_PATH", "/opt/vm2api/data/refusal-guard.override.json"
)
_DEFAULT_API_BASES = (
    "http://127.0.0.1:8787",
    "http://127.0.0.1:8788",
    "http://127.0.0.1:8789",
)
API_BASES = tuple(
    b.strip().rstrip("/")
    for b in os.environ.get("VM2API_API_BASES", "").split(",")
    if b.strip()
) or _DEFAULT_API_BASES


def find_api_key() -> str:
    env_key = os.environ.get("VM2API_API_KEY", "").strip()
    if env_key:
        return env_key
    for name in ("vm2api-blue", "vm2api-green", "vm2api"):
        try:
            out = subprocess.check_output(
                ["docker", "exec", name, "printenv", "VM2API_API_KEY"],
                stderr=subprocess.DEVNULL,
                timeout=5,
            ).decode().strip()
            if out:
                return out
        except Exception:
            continue
    return ""


def compute_diff(desired, actual, prefix=""):
    patch = {}
    drifted = []
    if not isinstance(desired, dict):
        return patch, drifted
    actual = actual if isinstance(actual, dict) else {}
    for k, want in desired.items():
        path = f"{prefix}.{k}" if prefix else k
        have = actual.get(k)
        if isinstance(want, dict):
            sub_patch, sub_drifted = compute_diff(want, have, path)
            if sub_patch:
                patch[k] = sub_patch
                drifted.extend(sub_drifted)
        else:
            if have != want:
                patch[k] = want
                drifted.append(f"{path}: {have!r} -> {want!r}")
    return patch, drifted


def api_call(base: str, method: str, path: str, key: str, body=None):
    data = json.dumps(body).encode("utf-8") if body is not None else None
    req = urllib.request.Request(
        f"{base}{path}",
        data=data,
        method=method,
        headers={
            "Authorization": f"Bearer {key}",
            "Content-Type": "application/json",
        },
    )
    with urllib.request.urlopen(req, timeout=15) as resp:
        return resp.status, json.loads(resp.read().decode("utf-8"))


def find_working_base(key: str):
    last_err = None
    for base in API_BASES:
        try:
            st, resp = api_call(base, "GET", "/api/panel/routing", key)
            if st == 200:
                return base, resp
            last_err = f"{base} status={st}"
        except Exception as e:
            last_err = f"{base}: {e}"
    return None, last_err


def reconcile_endpoint(
    base: str, key: str, label: str, endpoint: str, override_path: str, prefetched=None
) -> int:
    if not os.path.exists(override_path):
        return 0
    with open(override_path, "r", encoding="utf-8") as f:
        desired = json.load(f)
    if not isinstance(desired, dict) or not desired:
        return 0

    if prefetched is None:
        st, resp = api_call(base, "GET", endpoint, key)
        if st != 200:
            print(f"skip ({label}): GET {endpoint} status={st}", flush=True)
            return 0
    else:
        resp = prefetched

    live = resp.get("data", resp)
    patch, drifted = compute_diff(desired, live)
    if not drifted:
        print(f"ok ({label} @ {base}): no drift", flush=True)
        return 0

    st2, _ = api_call(base, "PUT", endpoint, key, patch)
    if st2 != 200:
        print(
            f"error ({label} @ {base}): PUT {endpoint} status={st2} drifted={drifted}",
            file=sys.stderr,
            flush=True,
        )
        return 1

    print(f"reconciled ({label} @ {base}): {'; '.join(drifted)}", flush=True)
    return 0


def main() -> int:
    key = find_api_key()
    if not key:
        print("skip: no running vm2api container with VM2API_API_KEY", flush=True)
        return 0

    base, routing_resp = find_working_base(key)
    if not base:
        print(f"skip: GET /api/panel/routing failed ({routing_resp})", flush=True)
        return 0

    rc = 0
    rc |= reconcile_endpoint(
        base, key, "routing", "/api/panel/routing", ROUTING_OVERRIDE_PATH, prefetched=routing_resp
    )
    rc |= reconcile_endpoint(
        base, key, "refusal-guards", "/api/panel/refusal-guards", REFUSAL_OVERRIDE_PATH
    )
    return rc


if __name__ == "__main__":
    sys.exit(main())
