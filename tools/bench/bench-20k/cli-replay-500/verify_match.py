"""Read-only alignment audit. A drained prefix must still fail the duration gate."""

import argparse
import json
import math
from collections import Counter
from pathlib import Path

from verify import POOLS, PROFILES, capture, duration, rows


def counts(table, *columns):
    return Counter(tuple(row[k] for k in columns) for row in table)


def monotonic_holds(sends, upstream, expected_duration=duration):
    expected = {r["id"]: expected_duration(r["i"]) for r in sends}
    ends = [r for r in upstream if r["ev"] == "end"]
    if not sends or len(expected) != len(sends) or counts(ends, "id") != counts(sends, "id"):
        return False
    for r in ends:
        elapsed = r.get("held_ms")
        if type(elapsed) not in (int, float) or not math.isfinite(elapsed) or elapsed < expected[r["id"]]:
            return False
    return True


def audit(folder, baseline, *, require_monotonic=False, burst=False):
    # A burst can pass issued-request checks only. The sustained gates below
    # remain mandatory even when all short requests have been reconciled.
    expected_duration = (lambda _: 2000) if burst else duration
    out, run, start, events, sends, plan = capture(folder)
    results = [r for r in events if r["ev"] == "result"]
    joined = rows(out / "joined.csv")
    grants = rows(out / "grants.csv")
    owners = rows(out / f"{run}-owners.csv")
    holds = rows(out / f"{run}-holds.csv")
    attempts = rows(out / f"{run}-attempts.csv")
    usage = rows(out / f"{run}-usage.csv")
    ops = rows(out / f"{run}-ops.csv")
    total, = rows(out / f"{run}-totals.csv")
    with (out / "upstream.jsonl").open() as src:
        upstream = [json.loads(line) for line in src]
    n = len(sends)
    by_id = {r["id"]: r for r in joined}
    claimed = [r for r in owners if r["cmd"] == "HSET"]
    freed = [r for r in owners if r["cmd"] == "HDEL"]
    bindings = counts(joined, "rid", "op")
    request_node = counts(joined, "rid", "endpoint")
    wire = counts(joined, "id", "endpoint")
    checks = {
        "unique_ids": n > 0 and len(by_id) == len(joined) == len(counts(joined, "rid")) == n
                      and counts(sends, "id") == counts(joined, "id") == counts(results, "id"),
        "sessions": len({r["sid"] for r in sends}) == n
                    and counts(sends, "id", "sid") == counts(joined, "id", "session")
                    and all(r["endpoint"].startswith(POOLS[r["profile"]] + "-") for r in joined),
        "terminal": events[-1]["ev"] == "done"
                    and counts(results, "id", "ingress") == counts(joined, "id", "rid")
                    and all(r.get("status") == 200 and r.get("token") is not None and r["echo"]
                            and r["done"] and not r["streamError"] and not r["err"] for r in results)
                    and all(r["ok"] == "1" and not r["flags"] and r["handoff"] and r["success"]
                            and r["settled"] and r["logged"] for r in joined),
        "upstream": wire == counts([r for r in upstream if r["ev"] == "start"], "id", "ep")
                    == counts([r for r in upstream if r["ev"] == "end"], "id", "ep")
                    and all(r["ok"] for r in upstream if r["ev"] == "end")
                    and not any(r["ev"] == "failure" for r in upstream)
                    and all(int(by_id[r["id"]]["up_ms"] or 0) >= expected_duration(r["i"]) for r in sends if r["id"] in by_id),
        "one_lease": len({r["lease"] for r in joined if r["lease"]}) == n
                     and counts(joined, "rid", "lease", "endpoint") == counts(grants, "rid", "lease", "endpoints")
                     and all(r["matched"] == r["bound"] == r["grants"] == r["handoff"] == "1" for r in grants),
        "redis_membership": len({r["owner"] for r in claimed}) == len(claimed) == n
                            and counts(grants, "endpoints", "owners") == counts(claimed, "ep", "owner")
                            == counts(freed, "ep", "owner")
                            and all(r["limit"] == "5" for r in claimed)
                            and all(0 <= int(r["active"]) <= 5 for r in owners)
                            and json.loads((out / f"{run}-final.json").read_text())["total"] == 0,
        "pg_attempts": request_node == counts(attempts, "request_id", "account_id")
                       == counts(usage, "request_id", "account_id")
                       and all(r["terminal_state"] == "verified" and r["attempt_no"] == "1"
                               and r["upstream_status"] == "200" and not r["error_code"] for r in attempts)
                       and all(r["status"] == "200" and r["log_commit"] for r in usage),
        "pg_reservations": len(holds) == 2*n and all(r["hold_commit"] for r in holds)
                           and all(bindings == counts([r for r in holds if r["event"] == ev], "req", "op")
                                   for ev in ("reserve", "retire")),
        "pg_charges": total["quota_requests"] == "100000" and total["unresolved"] == "0"
                      and total["ops"] == total["requests"] == total["quota_requests_used"] == str(n)
                      and len({r["op_id"] for r in ops if r["billing_commit"]}) == n
                      and counts(joined, "op") == counts(ops, "op_id"),
    }
    if require_monotonic:
        checks["monotonic_holds"] = monotonic_holds(sends, upstream, expected_duration)
    windows = Counter((r["t"] - start) // 60000 for r in sends)
    measure = [(i, t - 300000, *rest) for i, t, *rest in plan[2500:]]
    # An interrupted aggregate report must fail the load gate without hiding
    # per-request PG, board, and terminal checks on a drained prefix.
    steady = out / "steady.json"
    collector = json.loads(steady.read_text())["checks"] if steady.is_file() else {}
    gates = {
        "uninterrupted": not (out / "halt-issuance").exists()
                         and not any(r["ev"] == "safety-stop" for r in events),
        "all_windows": windows == Counter({w: 500 for w in range(15)}),
        "full_plan": not burst and n == 7500 and measure == capture(baseline)[-1]
                     and all(r[:4] == ((i + 5000) % 7500, i * 120, i % 2, PROFILES[i % 5])
                             and r[6:8] == (100, True) for i, r in enumerate(plan)),
        "collector": bool(collector) and all(collector.values()),
    }
    return {"sent": n, "windows": dict(windows), "returned": len(results), "charges": len(ops),
            "grants": len(claimed), "released": len(freed), "issued_checks": checks, "load_checks": gates,
            "passed": all(checks.values()) and all(gates.values())}


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("folder", type=Path)
    parser.add_argument("--baseline", required=True, type=Path)
    parser.add_argument("--require-monotonic", action="store_true",
                        help="Also require a full monotonic hold for every request (P0-12 and newer)")
    args = parser.parse_args()
    report = audit(args.folder, args.baseline, require_monotonic=args.require_monotonic)
    print(json.dumps(report, indent=2))
    raise SystemExit(0 if report["passed"] else 1)
