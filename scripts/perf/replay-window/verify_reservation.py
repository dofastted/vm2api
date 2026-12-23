"""Fail-closed isolation check for a multi-cache, two-gateway replay receipt."""
import argparse
import json
from pathlib import Path
from verify_window import audit, records


def check_reservation(root):
    result = audit(root, "prestart.log")
    events = records(root / "dual.jsonl")
    lock = json.loads((root / "cache-lock.json").read_text())
    begin = int((root / "reserve.begin").read_text())
    done = int((root / "reserve.done").read_text())
    logs = [e for e in events if e["event"] != "probe" and e["t"] >= begin]
    if [e["event"] for e in logs] != ["acquired", "cache_released", "released"]:
        raise ValueError("missing release, expired or ambiguous reservation")
    take, drop, end = logs
    keys = [entry["key"] for entry in lock["locks"]]
    if (not keys or len(set(keys)) != len(keys) or keys != take["keys"]
            or take["cache"] != lock["pid"] or take["owner"] != int((root / "lease-owner").read_text())
            or lock["t"] != begin or not begin <= take["t"] <= done <= drop["t"] <= end["t"]):
        raise ValueError("reservation scope or identity mismatch")
    rows = records(root / "guard.jsonl")
    tracked = all(r.get("cache_count") == len(keys) and begin <= r["t"] <= done for r in rows)
    bounded = 0 <= take["elapsed"] <= drop["elapsed"] <= end["elapsed"] <= 1500
    span = result["reservation"]
    held = (tracked and span["samples"] >= 2 and span["max_gap_ms"] <= 1500
            and not span["lease_errors"] and not span["cache_errors"])
    output = root / "live/joint/out"
    resource = output / "sample-coverage.json"
    telemetry = resource.is_file() and json.loads(resource.read_text()).get("complete") is True
    if telemetry and result["started"]:
        log = records(output / "joint.jsonl")
        start, finish = log[0]["t0"], log[-1]["t"]
        times = [e["t"] for e in records(output / "host.jsonl")]
        telemetry = (len(times) >= 2 and times[0] <= start + 6500 and times[-1] >= finish - 6500
                     and all(0 < b - a <= 6500 for a, b in zip(times, times[1:])))
    result.update(held=held, locks=len(keys), elapsed=end["elapsed"], within_budget=bounded,
                  telemetry=telemetry, cache_wait_samples=sum(bool(r["cache_waiters"]) for r in rows))
    result["eligible"] = bool(result["eligible"] and held and bounded and telemetry and end["rc"] == 0)
    return result


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("root", type=Path)
    args = parser.parse_args()
    try:
        result = check_reservation(args.root)
    except (KeyError, ValueError, TypeError, OSError, IndexError) as exc:
        parser.error(f"incomplete evidence ({type(exc).__name__})")
    print(json.dumps(result, indent=2))
    raise SystemExit(0 if result["eligible"] else 1)
