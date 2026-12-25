"""Split local quota waiting from checkout, locking and commit per send window."""
import argparse
import csv
import json
from datetime import datetime
import re
from pathlib import Path
import sys

from flow_windows import quantiles, unique
from verify import capture, rows
from verify_p13 import trace

STEPS = ("pg_start", "pg_checkout", "pg_connected", "pg_prepared", "pg_locked",
         "pg_written", "pg_committed", "pg_end")
LABELS = ("lane", "pool", "prepare", "lock", "write", "commit", "return")


def split(stamps):
    spans = {}
    for name, a, b in zip(LABELS, STEPS[:-1], STEPS[1:], strict=True):
        elapsed = (stamps[b] - stamps[a]).total_seconds() * 1000
        if elapsed < 0:
            raise ValueError(f"reversed PG event {a} -> {b}")
        spans[name] = elapsed
    spans["total"] = sum(spans.values())
    return spans


def report(folder):
    out, run, start, _, sends, _ = capture(folder)
    with (out / f"{run}.jsonl").open() as f:
        mode = json.loads(next(f))["mode"]
    offset, width = {"steady": (12000, 60000), "minutes": (12000, 60000), "windows": (12000, 6000), "sustain": (300000, 60000)}[mode]
    table = unique(rows(out / "joined.csv"))
    actual = {s["id"]: s["t"] for s in sends}
    if len(actual) != len(sends) or len(table) != len(sends) or {r["id"] for r in table.values()} != actual.keys():
        raise ValueError("missing or duplicate sends")
    stamps, _, _ = trace(out, table)
    # The older trace reader predates the separate checkout event.
    if not any("pg_checkout" in r for r in stamps.values()):
        for log in (out / "gw").glob("gw-*.log"):
            with log.open() as stream:
                for line in stream:
                    if "gateway_dispatch::pg_checkout:" in line:
                        rid = re.search(r"request_id=(\S+)", line)[1]
                        if "pg_checkout" in stamps[rid]:
                            raise ValueError("duplicate PG checkout")
                        stamps[rid]["pg_checkout"] = datetime.fromisoformat(line.split()[0])
    groups = [[] for _ in range(6 if mode == "steady" else 3 if mode == "minutes" else 10)]
    for rid, row in table.items():
        sent = actual[row["id"]]
        if float(row["sent"]) != sent:
            raise ValueError("send time mismatch")
        if sent >= start + offset:
            groups[int((sent - start - offset) // width)].append(split(stamps[rid]))
    for index, group in enumerate(groups, 1):
        result = {"window": index, "sent": len(group)}
        if len(group) != (5000 if mode in ("minutes", "steady") else 500):
            raise ValueError(f"incomplete window {index}")
        for label in (*LABELS, "total"):
            _, p95, p99, _ = quantiles(r[label] for r in group)
            result[label + "_p95_ms"] = p95
            result[label + "_p99_ms"] = p99
        total = sum(r["total"] for r in group)
        result["lane_share_pct"] = round(100 * sum(r["lane"] for r in group) / total, 2)
        yield result


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("folder", type=Path)
    records = list(report(parser.parse_args().folder))
    writer = csv.DictWriter(sys.stdout, fieldnames=records[0].keys(), lineterminator="\n")
    writer.writeheader()
    writer.writerows(records)
