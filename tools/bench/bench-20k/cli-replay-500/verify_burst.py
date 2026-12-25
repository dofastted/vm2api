"""Validate short holds with a single ramp. Never certifies long streams."""
import argparse
from collections import Counter
import json
from pathlib import Path
import re

from admission_report import report
from flow_windows import quantiles, owner_lifetimes, unique
from verify import capture, rows, PROFILES
from verify_match import audit
from verify_p13 import trace


def check(folder):
    out, run, start, events, sends, _ = capture(folder)
    with (out / f"{run}.jsonl").open() as stream:
        mode = json.loads(next(stream))["mode"]
    if mode not in ("burst", "windows", "minutes", "steady"):
        raise ValueError("expected short holds")
    expected = {"steady": 30100, "minutes": 15100, "windows": 5100, "burst": 600}[mode]
    summary = audit(folder, None, burst=True, require_monotonic=True)
    table = unique(rows(out / "joined.csv"))
    grants = unique(rows(out / "grants.csv"))
    owners = owner_lifetimes(rows(out / f"{run}-owners.csv"), grants)
    upstream = [json.loads(x) for x in (out / "upstream.jsonl").read_text().splitlines()]
    calls = [x for x in upstream if x["ev"] == "start"]
    admission = report(folder)
    slots = admission["slots"]
    stamps, ingress, warnings = trace(out, table)
    waits = {}
    for path in (out / "gw").glob("gw-*.log"):
        with path.open() as src:
            for line in src:
                if "gateway_dispatch::admission:" in line:
                    fields = dict(re.findall(r"(\w+)=([^ ]+)", line))
                    rid = fields["request_id"]
                    waits[rid] = waits.get(rid, 0) + int(fields["wait_us"])
    checks = {
        **summary["issued_checks"],
        "plan": len(sends) == expected and all(
            r["i"] == i and r["port"] == 13970 + i % 2 and r["profile"] == PROFILES[i % 5]
            and r["turn"] == 100 and r["stream"] is True
            and r["due"] == start + (120*i if i < 100 else 12000 + 12*(i-100))
            for i, r in enumerate(sends)),
        "no_stop": not (out / "halt-issuance").exists() and not any(
            r["ev"] == "safety-stop" for r in events),
        "features": len(calls) == len(sends) and all(
            r["round"] == 199 and r["stream"] and r["tools"] and r["hold"] == 2000 for r in calls),
        "owners": owners["max_per_request"] == 1 and not owners["requests_with_overlap"],
        "handoff": ingress.keys() == waits.keys() == stamps.keys() == table.keys()
                   and all(float(x["reserved"]) <= float(x["handoff"]) for x in table.values()),
        "board_first": slots.get("exact_bindings") == expected and slots.get("returned_before_board_free") == 0,
        "admission": admission["all"]["status"] == {1: len(sends)} and not warnings
                     and slots["INCR"] == len(sends) and slots["same_tokens"]
                     and (out / "admission-final.txt").read_text().split() == ["0"]*3
                     and all(slots[k+"_issued"] == slots[k+"_released"] == len(sends)
                             and not slots.get(k+"_expired") and not slots[k+"_remaining"]
                             for k in ("user", "key")),
    }
    groups = {}
    for name, group, lo, hi in [("ramp", sends[:100], start, start+12000),
                                (mode, sends[100:], start+12000, start+12000+12*(expected-100))]:
        ids = {r["id"] for r in group}
        cohort = [x for x in table.values() if x["id"] in ids]
        if not cohort:
            continue
        groups[name] = {
            "sent": len(group), "profiles": dict(Counter(x["profile"] for x in group)),
            "within_slot": sum(lo <= r["t"] < hi for r in group),
            "received_in_slot": sum(lo <= float(x["entered"]) < hi for x in cohort),
            "handoffs_in_slot": sum(lo <= float(x["handoff"]) < hi for x in cohort),
            "terminal_in_slot": sum(lo <= float(x["complete"]) < hi for x in cohort),
            "success": sum(x["ok"] == "1" for x in cohort),
            "settled": sum(bool(x["settled"]) for x in cohort),
            "queued": sum(int(x["was_queued"]) for x in cohort),
            "late_ms": quantiles(x["late"] for x in group),
            "ingress_ms": quantiles(ingress[x["rid"]] for x in cohort),
            "admission_wait_ms": quantiles(waits[x["rid"]]/1000 for x in cohort),
            **{k: quantiles(float(x[k]) for x in cohort)
               for k in ("pre_pg_ms", "pg_ms", "byte_ms", "text_ms", "complete_ms", "settled_ms")},
        }
    return dict(issued_ok=all(checks.values()), sustained=False, checks=checks, groups=groups)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("folder", type=Path)
    result = check(parser.parse_args().folder)
    print(json.dumps(result, indent=2))
    raise SystemExit(0 if result["issued_ok"] else 1)
