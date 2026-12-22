"""Audit the synthetic triple-header plan without treating send rate as dispatch rate."""
import argparse
import json
from pathlib import Path

from flow_windows import quantiles, unique
from replay_stages import report as stages
from verify import capture, rows
from verify_burst import check as check_burst
from verify_p13 import report as check_long, trace


def in_slot(send, start, burst):
    # A minute with 500 sends can still hide IDs that crossed a boundary.
    due = send["due"] - start
    if burst:
        end = 12000 if due < 12000 else 18000
    else:
        end = (due // 60000 + 1) * 60000
    return send["due"] <= send["t"] < start + end


def report(folder, baseline):
    out, run, start, _, sends, _ = capture(folder)
    with (out / f"{run}.jsonl").open() as f:
        mode = json.loads(next(f))["mode"]
    burst = mode == "burst"
    if burst:
        audit = check_burst(folder)
        valid = audit["issued_ok"]
        lo, hi = start + 12000, start + 18000
    elif mode == "sustain" and baseline:
        audit = check_long(folder, baseline)
        valid = audit["passed"]
        lo, hi = start + 300000, start + 900000
    else:
        raise ValueError("expected burst or sustain with --baseline")

    data = stages(folder)
    groups = (data["ramp"], data["burst"]) if burst else data["minutes"]
    issued = [g for g in groups if g["sent"]]
    formal = data["burst" if burst else "formal"]
    table = unique(rows(out / "joined.csv"))
    by_id = {s["id"]: s for s in sends}
    checks = {
        "original": valid,
        "actual_send_times": len(by_id) == len(sends) and all(
            in_slot(s, start, burst) for s in sends) and all(
            float(r["sent"]) == by_id[r["id"]]["t"] for r in table.values()),
        "credentials": bool(issued) and all(
            g["credential_counts"] == {"3->1": g["sent"]} for g in issued),
        "final_by_send": bool(issued) and all(
            g["sent"] == g["final_ok"] == g["final_settled"] for g in issued),
    }
    cohort = {rid: r for rid, r in table.items() if lo <= float(r["sent"]) < hi}
    if not cohort:
        raise ValueError("no actual measurement sends")
    stamps, _, _ = trace(out, table)
    phases = ("pg_start", "pg_connected", "pg_prepared", "pg_locked",
              "pg_written", "pg_committed", "pg_end")
    for a, b in zip(phases, phases[1:]):
        formal["ms"][f"{a}_to_{b}"] = quantiles(
            (stamps[i][b] - stamps[i][a]).total_seconds() * 1000 for i in cohort)
    by_deadline = formal["same_cohort_in_window"]["handoff"]
    full_load = checks["actual_send_times"] and len(cohort) == (500 if burst else 5000)
    last = max(float(r["handoff"]) for r in cohort.values())
    return {
        "mode": mode, "checks": checks, "closure_ok": all(checks.values()),
        "all_handed_off_in_window": full_load and by_deadline == len(cohort),
        "handoff_backlog_at_end": len(cohort) - by_deadline if full_load else None,
        "last_handoff_relative_to_end_ms": round(last - hi, 3) if full_load else None,
        "window_handoff_rpm": formal["events"]["handoff"] * 60000 / (hi - lo) if full_load else None,
        "cohort_handoff_rpm_through_last": (
            round(len(cohort) * 60000 / (last - lo), 2) if full_load else None),
        "observations": formal,
    }


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("folder", type=Path)
    parser.add_argument("--baseline", type=Path)
    args = parser.parse_args()
    result = report(args.folder, args.baseline)
    print(json.dumps(result, indent=2))
    raise SystemExit(0 if result["closure_ok"] else 1)
