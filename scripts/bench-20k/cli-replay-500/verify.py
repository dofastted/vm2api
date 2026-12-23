"""Offline acceptance test for the 10 x 500 CLI Replay capture. Python stdlib only."""

import argparse
import csv
import json
from collections import Counter
from pathlib import Path

PROFILES = ("claude", "codex", "agy", "omp", "pi")
POOLS = dict(zip(PROFILES, ("anthropic", "openai_responses", "gemini", "openai_chat", "openai_chat")))


def rows(path):
    with path.open(newline="") as f:
        return list(csv.DictReader(f))


def capture(folder):
    out = folder / "out"
    # macOS tar can add AppleDouble sidecars on Linux. Still reject two
    # real captures instead of silently choosing one of their plans.
    totals, = (p for p in out.glob("*-totals.csv") if not p.name.startswith("._"))
    run = totals.name.removesuffix("-totals.csv")
    with (out / f"{run}.jsonl").open() as f:
        start = json.loads(next(f))["t0"]
        events = [json.loads(line) for line in f]
    sends = [x for x in events if x["ev"] == "send"]
    plan = [(x["i"], x["due"] - start, x["port"] - sends[0]["port"], x["profile"],
             x["id"], x["sid"], x["turn"], x["stream"], x["bytes"]) for x in sends]
    return out, run, start, events, sends, plan


def duration(i):
    position = i % 500
    return 300000 if position < 5 else 240000 if position < 10 else 180000


def peaks(spans):
    # Ideal holds are half-open intervals. A slot can be reused at the end time.
    times = []
    for pool, begin, end in spans:
        times.extend([(begin, 1, pool), (end, -1, pool)])
    active, peak = Counter(), Counter()
    for _, delta, pool in sorted(times):
        for key in (pool, "all"):
            active[key] += delta
            peak[key] = max(peak[key], active[key])
    return dict(peak)


def verify(folder, baseline):
    out, run, start, events, sends, plan = capture(folder)
    joined = rows(out / "joined.csv")
    final = [x for x in events if x["ev"] == "result"]
    ids = Counter(x["id"] for x in sends)
    results = {x["id"]: x for x in final}
    index = {x["id"]: x for x in joined}
    attempts = rows(out / f"{run}-attempts.csv")
    holds = rows(out / f"{run}-holds.csv")
    ops = rows(out / f"{run}-ops.csv")
    totals, = rows(out / f"{run}-totals.csv")
    owners = rows(out / f"{run}-owners.csv")
    audit = json.loads((out / "checks.json").read_text())
    sent, ok, paid, failed_after_200 = Counter(), Counter(), Counter(), Counter()
    billed = Counter(x["op_id"] for x in ops if x["billing_commit"])
    actual = []
    for x in sends:
        minute = (x["t"] - start) // 60000 + 1
        sent[minute] += 1
        r = results.get(x["id"], {})
        j = index.get(x["id"], {})
        if j.get("upstream") and j.get("upstream_end"):
            actual.append((POOLS[x["profile"]], int(j["upstream"]), int(j["upstream_end"])))
        if (r.get("status") != 200 or r.get("err") or r.get("streamError") is not False
                or not r.get("echo") or not r.get("done") or not j.get("first_text")
                or not j.get("success") or j.get("flags") or not j.get("rid")
                or r.get("ingress") != j["rid"]):
            failed_after_200[minute] += int(r.get("status") == 200)
            continue
        ok[minute] += 1
        if (j.get("pg_status") == "200" and j.get("logged") and j.get("reserved")
                and j.get("settled") and j.get("retired") and billed[j["op"]] == 1):
            paid[minute] += 1

    goal = Counter({m: 500 for m in range(1, 11)})
    requests = Counter((x["rid"], x["op"]) for x in joined)
    reserves = Counter((x["req"], x["op"]) for x in holds if x["event"] == "reserve")
    retires = Counter((x["req"], x["op"]) for x in holds if x["event"] == "retire")
    claims = Counter((x["ep"], x["owner"]) for x in owners if x["cmd"] == "HSET")
    frees = Counter((x["ep"], x["owner"]) for x in owners if x["cmd"] == "HDEL")
    checks = {
        "same_schedule_and_payload_metadata": plan == capture(baseline)[-1],
        "fixed_open_loop": len(plan) == 5000 and all(
            row[:4] == (i, i * 120, i % 2, PROFILES[i % 5]) and row[6:8] == (100, True)
            for i, row in enumerate(plan)),
        "all_terminal": events[-1]["ev"] == "done" and len(ids) == 5000
                        and ids == Counter(x["id"] for x in final) == Counter(x["id"] for x in joined),
        "actual_send_cohorts": sent == goal,
        "successful_cohorts": ok == goal,
        "settled_cohorts": paid == goal,
        "all_holds_preserved": len(actual) == 5000 and all(
            index[x["id"]]["hold_target"] == str(duration(x["i"]))
            and int(index[x["id"]]["up_ms"]) >= duration(x["i"]) for x in sends),
        "unique_leases": len({x["lease"] for x in joined if x["lease"]}) == 5000,
        "distinct_synthetic_sessions": len({x["session"] for x in joined if x["session"]}) == 5000,
        "single_verified_attempt": len(attempts) == 5000 and all(
            a["attempt_no"] == "1" and a["terminal_state"] == "verified"
            and a["upstream_status"] == "200" and not a["error_code"] for a in attempts),
        "pg_one_hold_per_request": len(requests) == 5000 and requests == reserves == retires,
        "pg_one_commit_per_op": len(billed) == len(ops) == 5000
                                and billed == Counter(x["op"] for x in joined),
        "pg_quota": totals["quota_requests"] == "100000" and totals["unresolved"] == "0"
                    and totals["quota_requests_used"] == totals["requests"] == totals["ops"] == "5000",
        "redis_released": len(claims) >= 5000 and claims == frees
                          and all(0 <= int(x["active"]) <= 5 for x in owners),
        "reconciliation": {"gateway_unique", "pg_log_coverage", "successful_upstream_once",
                           "pg_attempts_for_successes", "redis_unique_owners_all_freed",
                           "redis_within_capacity", "redis_idle", "queue_balance",
                           "parse_flags"} <= audit.keys() and all(v is True for v in audit.values()),
    }
    ideal = peaks((POOLS[p], due, due + duration(i)) for i, due, _, p, *_ in plan)
    return {
        "passed": all(checks.values()),
        "failed_checks": [k for k, v in checks.items() if not v],
        "cohorts": [dict(minute=m, sent=sent[m], success=ok[m], paid=paid[m],
                         http_200_failed=failed_after_200[m]) for m in sorted(goal.keys() | sent.keys())],
        "ideal_concurrent": ideal, "actual_upstream_concurrent_ms_resolution": peaks(actual),
        "redis_peak": max(int(x["total"]) for x in owners),
        "redis_grants": sum(claims.values()), "redis_freed": sum(frees.values()),
    }


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("folder", type=Path)
    parser.add_argument("--baseline", type=Path, required=True)
    args = parser.parse_args()
    result = verify(args.folder, args.baseline)
    print(json.dumps(result, indent=2))
    raise SystemExit(0 if result["passed"] else 1)
