"""Read-only send cohorts, event throughput and HTTP-to-handoff latency, for both lab plans."""
import argparse
from collections import Counter, defaultdict
import json
from pathlib import Path
import re

from flow_windows import quantiles, unique
from verify import capture, rows


def timings(out, table):
    http = {}
    ingress = {}
    checkout = {}
    wait = defaultdict(int)
    for path in (out / "gw").glob("gw-*.log"):
        with path.open() as trace:
            for line in trace:
                if "gateway_dispatch::" not in line:
                    continue
                stage = line.split("gateway_dispatch::", 1)[1].split(":", 1)[0]
                if stage not in ("http", "admission", "handoff", "pg_connected"):
                    continue
                fields = dict(re.findall(r"(\w+)=([^ ]+)", line.strip()))
                rid = fields["request_id"]
                if stage == "pg_connected":
                    # Shared receipts have no independent checkout or poll.
                    if "wait_us" in fields:
                        if rid in checkout or rid not in table:
                            raise ValueError("unexpected PG checkout")
                        checkout[rid] = fields
                elif stage == "admission":
                    wait[rid] += int(fields["wait_us"])
                elif stage == "http" and rid not in http:
                    http[rid] = fields
                elif stage == "handoff" and rid not in ingress:
                    ingress[rid] = int(fields["ingress_us"])
                else:
                    raise ValueError(f"duplicate {stage} in replay")
    if not table or not (table.keys() == http.keys() == ingress.keys() == wait.keys()):
        raise ValueError("incomplete ingress, admission or dispatch evidence")
    return http, ingress, wait, checkout


def ingress_breakdown(ids, http, ingress, checkout):
    # Historical captures have only the complete ingress clock. Do not
    # estimate router arrival from client wall time or add auth twice.
    times = {}
    route = [int(http[i]["route_to_http_us"]) for i in ids if "route_to_http_us" in http[i]]
    if route:
        if len(route) != len(ids) or any(
            not 0 <= int(http[i]["credentials_us"]) <= elapsed <= ingress[i]
            for i, elapsed in zip(ids, route)
        ):
            raise ValueError("incomplete or reversed router timing")
        times["router_to_http"] = quantiles(v / 1000 for v in route)
        times["after_http_to_handoff"] = quantiles(
            (ingress[i] - elapsed) / 1000 for i, elapsed in zip(ids, route))
    writers = [checkout[i] for i in ids if i in checkout]
    if writers:
        for part in ("wait", "runnable", "poll"):
            times["pg_checkout_" + part] = quantiles(int(w[part + "_us"]) / 1000 for w in writers)
    return times


def report(folder):
    out, run, start, _, sends, _ = capture(folder)
    with (out / f"{run}.jsonl").open() as f:
        mode = json.loads(next(f))["mode"]
    table = unique(rows(out / "joined.csv"))
    if Counter(r["id"] for r in table.values()) != Counter(s["id"] for s in sends):
        raise ValueError("send/ledger mismatch")
    http, ingress, wait, checkout = timings(out, table)
    events = ("sent", "entered", "handoff", "upstream", "first_byte", "first_text",
              "complete", "success", "failure", "settled")

    def window(lo, hi):
        def within(value):
            return bool(value) and start + lo <= float(value) < start + hi

        cohort = [r for r in table.values() if within(r["sent"])]
        counts = {k: sum(within(r[k]) for r in table.values()) for k in events}
        if not cohort:
            return {"events": counts, "sent": 0}
        ids = [r["rid"] for r in cohort]
        same = {k: sum(within(r[k]) for r in cohort) for k in events}
        times = {
            "http_to_handoff": quantiles(ingress[i] / 1000 for i in ids),
            "lookup": quantiles(int(http[i]["lookup_us"]) / 1000 for i in ids),
            "admission_wait": quantiles(wait[i] / 1000 for i in ids),
            "sender_late": quantiles(float(r["late_ms"]) for r in cohort),
            **ingress_breakdown(ids, http, ingress, checkout),
        }
        for a, b in (("sent", "entered"), ("entered", "pg_start"), ("pg_start", "pg_end"),
                     ("pg_end", "matched"), ("matched", "handoff"), ("handoff", "upstream"),
                     ("upstream_end", "complete"), ("sent", "first_byte"), ("sent", "first_text"),
                     ("sent", "complete"), ("sent", "settled")):
            times[f"{a}_to_{b}"] = quantiles(float(r[b]) - float(r[a]) for r in cohort)
        return {
            "events": counts,
            "same_cohort_in_window": same,
            "sent": len(cohort),
            "final_ok": sum(r["ok"] == "1" and not r["flags"] and bool(r["first_text"]) for r in cohort),
            "final_settled": sum(bool(r["settled"]) for r in cohort),
            "queued": sum(int(r["was_queued"]) for r in cohort),
            "measured_pg_checkouts": sum(i in checkout for i in ids),
            "credential_counts": dict(Counter(
                f"{http[i]['presented']}->{http[i]['lookups']}" if "lookups" in http[i] else "unknown"
                for i in ids)),
            "lookup_share_pct": round(100 * sum(int(http[i]["lookup_us"]) for i in ids)
                                      / sum(ingress[i] for i in ids), 2),
            "ms": times,
        }

    if mode == "burst":
        return {"ramp": window(0, 12000), "burst": window(12000, 18000)}
    if mode == "steady":
        return {"ramp": window(0, 12000), "formal": window(12000, 372000),
                "original": window(12000, 192000), "steady": window(192000, 372000),
                "windows": [window(lo, lo + 60000) for lo in range(12000, 372000, 60000)]}
    if mode == "minutes":
        return {"ramp": window(0, 12000), "formal": window(12000, 192000),
                "windows": [window(lo, lo + 60000) for lo in range(12000, 192000, 60000)]}
    if mode == "windows":
        return {"ramp": window(0, 12000), "formal": window(12000, 72000),
                "windows": [window(lo, lo + 6000) for lo in range(12000, 72000, 6000)]}
    if mode != "sustain":
        raise ValueError("unrecognized mode")
    return {"formal": window(300000, 900000),
            "minutes": [window(w * 60000, (w + 1) * 60000) for w in range(15)]}


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("folder", type=Path)
    print(json.dumps(report(parser.parse_args().folder), indent=2))
