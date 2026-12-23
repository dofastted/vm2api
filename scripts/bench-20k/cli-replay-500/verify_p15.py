"""Audit the synthetic triple-header plan without treating send rate as dispatch rate."""
import argparse
from collections import Counter
import json
import math
from pathlib import Path

from flow_windows import quantiles, unique
from replay_stages import report as stages
from verify import capture, rows
from verify_burst import check as check_burst
from verify_p13 import report as check_long, trace


def in_slot(send, start, burst, windows=False):
    # A minute with 500 sends can still hide IDs that crossed a boundary.
    due = send["due"] - start
    if windows:
        end = 12000 if due < 12000 else 12000 + ((due - 12000) // 6000 + 1) * 6000
    elif burst:
        end = 12000 if due < 12000 else 18000
    else:
        end = (due // 60000 + 1) * 60000
    return send["due"] <= send["t"] < start + end


def dispatch_deadline(cohort, start, end):
    """Select by send time first. A late receipt never counts for an earlier window."""
    stages = ("entered", "pg_start", "pg_end", "matched", "handoff", "upstream")
    delayed = Counter()
    late = []
    fastest = math.inf
    last = None
    for row in cohort:
        at = {key: float(row[key]) for key in stages}
        if not all(math.isfinite(v) and v > 0 for v in at.values()):
            raise ValueError("missing dispatch evidence")
        sent = float(row["sent"])
        if not start <= sent < end or at["upstream"] < sent:
            raise ValueError("invalid send window or receipt precedes send")
        fastest = min(fastest, at["upstream"] - sent)
        if at["upstream"] >= end:
            pending = next(key for key in stages if at[key] >= end)
            delayed[pending] += 1
            late.append({
                "id": row["id"], "remaining_ms": end - sent, "next_event": pending,
                **{key + "_vs_end_ms": round(at[key] - end, 3) for key in stages},
            })
        last = at["upstream"] if last is None else max(last, at["upstream"])
    if last is None:
        raise ValueError("empty dispatch cohort")
    # Compare only after observing the full cohort. Its minimum is descriptive,
    # not a latency floor or a reason to exempt a miss from the deadline.
    for entry in late:
        entry["below_batch_min"] = entry["remaining_ms"] < fastest
    return {
        "min_send_to_receipt_ms": fastest,
        "late_receipts": sorted(late, key=lambda entry: -entry["remaining_ms"]),
        "pending_by_next_event": dict(delayed),
        "upstream_backlog_at_end": sum(delayed.values()),
        "last_upstream_relative_to_end_ms": round(last - end, 3),
    }


def window_counts(table, lo, hi):
    # Include carry-in in event throughput, but never in same-cohort success.
    rows = list(table)
    result = []
    for start in range(lo, hi, 6000):
        end = start + 6000
        cohort = [r for r in rows if start <= float(r["sent"]) < end]
        counts = {"window": len(result)+1, "sent": len(cohort)}
        for event in ("handoff", "upstream"):
            counts[event] = sum(start <= float(r[event]) < end for r in rows)
            counts[event+"_same"] = sum(start <= float(r[event]) < end for r in cohort)
            counts[event+"_pending"] = sum(float(r["sent"]) < end <= float(r[event]) for r in rows)
        result.append(counts)
    return result


def report(folder, baseline):
    out, run, start, _, sends, _ = capture(folder)
    with (out / f"{run}.jsonl").open() as f:
        mode = json.loads(next(f))["mode"]
    burst = mode == "burst"
    windows = mode == "windows"
    if burst or windows:
        audit = check_burst(folder)
        valid = audit["issued_ok"]
        lo, hi = start + 12000, start + (72000 if windows else 18000)
    elif mode == "sustain" and baseline:
        audit = check_long(folder, baseline)
        valid = audit["passed"]
        lo, hi = start + 300000, start + 900000
    else:
        raise ValueError("expected burst or sustain with --baseline")

    data = stages(folder)
    if windows:
        groups = [data["ramp"], *data["windows"]]
    else:
        groups = (data["ramp"], data["burst"]) if burst else data["minutes"]
    issued = [g for g in groups if g["sent"]]
    formal = data["burst" if burst else "formal"]
    table = unique(rows(out / "joined.csv"))
    by_id = {s["id"]: s for s in sends}
    checks = {
        "original": valid,
        "actual_send_times": len(by_id) == len(sends) and all(
            in_slot(s, start, burst, windows) for s in sends) and all(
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
    if any("pg_checkout" in v for v in stamps.values()):
        phases = ("pg_start", "pg_checkout", *phases[1:])
    for a, b in zip(phases, phases[1:]):
        formal["ms"][f"{a}_to_{b}"] = quantiles(
            (stamps[i][b] - stamps[i][a]).total_seconds() * 1000 for i in cohort)
    by_deadline = formal["same_cohort_in_window"]["handoff"]
    full_load = checks["actual_send_times"] and len(cohort) == (500 if burst else 5000)
    last = max(float(r["handoff"]) for r in cohort.values())
    deadline = dispatch_deadline(cohort.values(), lo, hi) if full_load else {}
    if windows:
        intervals = window_counts(table.values(), lo, hi)
        for counts, group in zip(intervals, data["windows"], strict=True):
            counts["final_ok"] = group.get("final_ok", 0)
            counts["final_settled"] = group.get("final_settled", 0)
            counts["events"] = group["events"]
            counts["ms"] = group.get("ms")
        deadline["windows"] = intervals
        deadline["every_window_at_rate"] = full_load and all(
            x["sent"] == 500 and x["handoff"] >= 500 and x["upstream"] >= 500
            for x in intervals)
        deadline["every_cohort_in_window"] = full_load and all(
            x["sent"] == x["handoff_same"] == x["upstream_same"] == 500 for x in intervals)
    if full_load and formal["same_cohort_in_window"]["upstream"] != len(cohort) - deadline["upstream_backlog_at_end"]:
        raise ValueError("cohort upstream count disagrees with receipt timestamps")
    return {
        "mode": mode, "checks": checks, "closure_ok": all(checks.values()),
        **deadline,
        "all_received_in_window": full_load and deadline["upstream_backlog_at_end"] == 0,
        "window_upstream_rpm": formal["events"]["upstream"] * 60000 / (hi - lo) if full_load else None,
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
    parser.add_argument("--require-window", action="store_true",
                        help="also require every formal handoff and upstream receipt before the deadline")
    args = parser.parse_args()
    result = report(args.folder, args.baseline)
    print(json.dumps(result, indent=2))
    timely = (result["all_handed_off_in_window"] and result["all_received_in_window"]
              and result.get("every_cohort_in_window", True))
    raise SystemExit(0 if result["closure_ok"] and (timely or not args.require_window) else 1)
