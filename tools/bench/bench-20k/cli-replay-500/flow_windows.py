"""Offline diagnostics for an already reconciled warm run. Does not issue traffic."""
import argparse
from collections import Counter
import csv
from datetime import datetime
import json
import math
from pathlib import Path
import re
import sys

from resource_samples import coverage, metric, replay_mib
from verify import capture, rows


def quantiles(items):
    values = sorted(items)
    if not values:
        raise ValueError("no observations")
    return [round(values[math.ceil(len(values) * p) - 1], 3) for p in (0.50, 0.95, 0.99, 1)]


def optional_phase(values):
    """Legacy risk stages vary by protocol and can finish after the old gate."""
    accepted = []
    missing = invalid = 0
    for raw in values:
        if raw is None or raw == "":
            missing += 1
            continue
        value = float(raw)
        if not math.isfinite(value) or value < 0:
            invalid += 1
            continue
        accepted.append(value)
    counts = {"valid": len(accepted), "missing": missing, "invalid": invalid}
    # Do not present a provider subset as latency or total time for the whole cohort.
    if missing or invalid or not accepted:
        return None, None, counts
    return quantiles(accepted), round(sum(accepted), 3), counts


def unique(table):
    index = {row["rid"]: row for row in table}
    if "" in index or len(index) != len(table):
        raise ValueError("missing or duplicate ingress identity")
    return index


def owner_lifetimes(ledger, grants):
    # A queued release is not yet Redis-visible. Replay HSET/HDEL in AOF order.
    owner_key = {}
    for rid, g in grants.items():
        owners, endpoints = g["owners"].split(), g["endpoints"].split()
        if len(owners) != len(endpoints) or len(owners) != int(g["grants"]):
            raise ValueError("incomplete grant details")
        for owner, ep in zip(owners, endpoints):
            if owner in owner_key:
                raise ValueError("owner reused")
            owner_key[owner] = (rid, ep)
    seen, active, overlapping = set(), set(), set()
    held = Counter()
    maximum = 0
    for row in ledger:
        owner = row["owner"]
        rid, ep = owner_key[owner]
        if row["ep"] != ep:
            raise ValueError("owner endpoint mismatch")
        if row["cmd"] == "HSET" and owner not in seen:
            seen.add(owner)
            active.add(owner)
            held[rid] += 1
            maximum = max(maximum, held[rid])
            if held[rid] > 1:
                overlapping.add(rid)
        elif row["cmd"] == "HDEL" and owner in active:
            active.remove(owner)
            held[rid] -= 1
        else:
            raise ValueError("unexpected board transition")
    if active or seen != owner_key.keys():
        raise ValueError("missing or outstanding owners")
    return {"owners": len(seen), "max_per_request": maximum,
            "requests_with_overlap": len(overlapping), "overlap_ids": sorted(overlapping)}


def summarize(folder):
    out, run, start, _, sends, _ = capture(folder)
    phase = unique(rows(out / "phase.csv"))
    joined = unique(rows(out / "joined.csv"))
    grants = unique(rows(out / "grants.csv"))
    windows = rows(out / "windows.csv")
    samples = out / "host.jsonl"
    host = [json.loads(line) for line in samples.read_text().splitlines()] if samples.is_file() else []
    if joined.keys() != phase.keys() or joined.keys() != grants.keys() or len(joined) != len(sends):
        raise ValueError("incomplete stage join")
    for rid, row in joined.items():
        if row["id"] != phase[rid]["id"] or abs(float(row["dispatch_ms"]) - float(phase[rid]["dispatch"])) > 0.01:
            raise ValueError(f"handoff mismatch for {rid}")

    # Board debug lines lack request IDs. Count busy responses by clock only.
    claims = []
    for log in sorted((out / "gw").glob("gw-*.log")):
        with log.open() as src:
            for line in src:
                if "gateway_execution: " not in line or "outcome=" not in line:
                    continue
                fields = dict(re.findall(r"(\w+)=([^ ]+)", line.strip()))
                stamp = datetime.fromisoformat(line.split()[0].replace("Z", "+00:00"))
                claims.append((stamp.timestamp() * 1000, int(fields["outcome"]), int(fields["claim_us"])))
    if sum(v == 1 for _, v, _ in claims) != sum(int(r["grants"]) for r in grants.values()):
        raise ValueError("board and grant counts differ")

    def cohort(ids):
        stats = {"size": len(ids)}
        for k in ("pre_pg", "reserve", "match", "handoff", "dispatch"):
            stats[k] = quantiles(float(phase[i][k]) for i in ids)
        stats["risk_coverage"] = {}
        for k in ("hard", "review"):
            stats[k], _, stats["risk_coverage"][k] = optional_phase(phase[i].get(k) for i in ids)
        for k in ("byte_ms", "text_ms", "complete_ms", "settled_ms"):
            stats[k] = quantiles(float(joined[i][k]) for i in ids)
        for k in ("queued", "grants", "bound", "refresh", "deferred"):
            stats[k] = sum(int(grants[i][k]) for i in ids)
        stats["extra"] = stats["grants"] - stats["bound"]
        return stats

    def select(first, last):
        return [i for i, r in joined.items() if first <= int(r["send_window"]) <= last]

    formal = select(6, 15)
    if len(formal) != 5000:
        raise ValueError("requires the full ten-minute run")
    report = {"formal": cohort(formal), "formal_8_to_10": cohort(select(13, 15)),
              "elapsed_8_to_10": cohort(select(8, 10))}
    report["profiles"] = {k: cohort([i for i in formal if joined[i]["profile"] == k])
                          for k in sorted({joined[i]["profile"] for i in formal})}
    tail = sorted(formal, key=lambda i: -float(phase[i]["dispatch"]))[:50]
    report["slowest_50"] = cohort(tail)
    report["slowest_50"]["sum_ms"] = {
        k: round(sum(float(phase[i][k]) for i in tail), 3)
        for k in ("dispatch", "pre_pg", "reserve", "match", "handoff")
    }
    for k in ("hard", "review"):
        _, total, _ = optional_phase(phase[i].get(k) for i in tail)
        report["slowest_50"]["sum_ms"][k] = total
    report["samples"] = len(host)
    report["resource_coverage"] = coverage(host)
    observed = [h["procs"] for h in host if isinstance(h.get("procs"), dict)]
    report["build_samples"] = (sum(bool(h.get("rustc") or h.get("cargo")) for h in observed)
                               if observed else None)
    report["replay_peak_mib"] = replay_mib(host)
    report["replay_swap_peak_mib"] = replay_mib(host, 1)
    report["mem_min_mib"] = min((v for h in host if (v := metric(h, "mem_mib")) is not None),
                                default=None)
    report["claim_count"] = len(claims)
    report["busy"] = sum(v == 0 for _, v, _ in claims)
    report["claim_us"] = quantiles(us for _, _, us in claims)
    report["owner_lifetimes"] = owner_lifetimes(rows(out / f"{run}-owners.csv"), grants)
    report["recheck_lines"] = dict(Counter(k for g in grants.values() for k in g["rejected_at"].split()))
    extra = [rid for rid, g in grants.items() if int(g["grants"]) > int(g["bound"])]
    report["requests_with_extra"] = cohort(extra) if extra else {"size": 0}
    report["deferred_requests"] = sum(int(grants[i]["deferred"]) > 0 for i in formal)

    by_window = []
    for w in windows[:15]:
        number = int(w["window"])
        lo = start + (number - 1) * 60000
        hi = lo + 60000
        ids = select(number, number)
        if len(ids) != 500:
            raise ValueError("incomplete sending minute")
        group = cohort(ids)
        sampled = [h for h in host if (t := metric(h, "t")) is not None and lo <= t < hi]
        row = {"period": "warm" if number <= 5 else "formal", "minute": number if number <= 5 else number - 5}
        for k in ("sent", "entered", "queued", "handoff", "first_byte", "first_text", "complete",
                  "success", "failure", "settled", "queue_end", "on_wire_end", "inflight_end",
                  "cpu_pct", "io_wait_pct", "avail_min_mib", "rustc_peak", "gateways_rss_max_mib"):
            row[k] = w[k]
        row["replay_peak_mib"] = replay_mib(sampled)
        row["resource_complete"] = coverage(sampled)["complete"]
        row["busy"] = sum(lo <= t < hi and v == 0 for t, v, _ in claims)
        row["cohort_ok"] = sum(joined[i]["ok"] == "1" for i in ids)
        row["cohort_settled"] = sum(bool(joined[i]["settled"]) for i in ids)
        for k in ("grants", "extra", "refresh", "deferred"):
            row["cohort_" + k] = group[k]
        for k in ("pre_pg", "reserve", "match", "handoff", "dispatch"):
            for p, val in zip(("p50", "p95", "p99", "max"), group[k]):
                row[f"cohort_{k}_{p}"] = val
        by_window.append(row)
    return report, by_window


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("folder", type=Path)
    parser.add_argument("--csv", action="store_true")
    args = parser.parse_args()
    summary, trace = summarize(args.folder)
    if args.csv:
        writer = csv.DictWriter(sys.stdout, fieldnames=trace[0], lineterminator="\n")
        writer.writeheader()
        writer.writerows(trace)
    else:
        print(json.dumps(summary, indent=2))
