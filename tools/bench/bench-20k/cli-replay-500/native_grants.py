"""Verify single-grant runs from native gateway logs and the Redis AOF ledger.

Use only when the replay-only grant trace is absent. Never overwrite the original
trace or infer a grant from a successful HTTP response.
"""
import argparse
import csv
import re
from pathlib import Path
from uuid import UUID

from flow_windows import owner_lifetimes, rows, unique


def insert(table, key, value):
    if not key or key in table:
        raise ValueError(f"empty or duplicate identity {key}")
    table[key] = value


def reconcile(out, source):
    inputs = unique(rows(source))
    joined = unique(rows(out / "joined.csv"))
    ledger = list(rows(out / "joint-owners.csv"))
    claims, aliases, ends, handoffs, owners = {}, {}, {}, {}, {}
    markers = {
        "gateway_execution: ": claims,
        "gateway_dispatch::identity: ": aliases,
        "gateway_dispatch::scheduler_end: ": ends,
        "gateway_dispatch::handoff: ": handoffs,
    }
    for log in sorted((out / "gw").glob("gw-*.log")):
        with log.open() as stream:
            for line in stream:
                for marker, table in markers.items():
                    if marker not in line:
                        continue
                    fields = dict(re.findall(r"(\w+)=([^ ]+)", line.strip()))
                    if table is claims and int(fields["outcome"]) != 1:
                        break
                    insert(table, fields["request_id"], fields)
                    break

    for event in ledger:
        if event["cmd"] == "HSET":
            owner = event["owner"]
            if not re.fullmatch("[0-9a-f]{64}", owner):
                raise ValueError("invalid owner")
            insert(owners, owner[:32], event)

    ids = inputs.keys()
    if not ids or ids != joined.keys() or ids != ends.keys() or ids != handoffs.keys() or aliases.keys() - ids:
        raise ValueError("incomplete or orphan ingress records")
    verified, leases = {}, set()
    for rid, row in inputs.items():
        if any(row[k] != "0" for k in ("grants", "bound", "matched")) or row["owners"] or row["endpoints"]:
            raise ValueError("existing grant evidence must be audited directly")
        sid = aliases[rid]["scheduler_id"] if rid in aliases else rid
        event = owners.pop(UUID(sid).hex, None)
        claim = claims.pop(sid, None)
        if not event or not claim:
            raise ValueError(f"missing or reused claim for {rid}")
        ep = event["ep"]
        lease = row["lease"]
        if not ep or not lease or lease in leases or row["handoff"] != "1":
            raise ValueError(f"invalid handoff for {rid}")
        leases.add(lease)
        if any(e["node"] != f"api_endpoint:{ep}" for e in (claim, ends[rid], handoffs[rid])):
            raise ValueError(f"endpoint mismatch for {rid}")
        if ends[rid]["lease"] != lease or handoffs[rid]["lease"] != lease:
            raise ValueError(f"lease mismatch for {rid}")
        if joined[rid]["endpoint"] != ep or joined[rid]["lease"] != lease:
            raise ValueError(f"joined identity mismatch for {rid}")
        verified[rid] = dict(row, owners=event["owner"], endpoints=ep, grants=1,
                             bound=1, matched=1, evidence="claim+aof+scheduler_end+handoff")
    if claims or owners:
        raise ValueError("orphan claims or owners")
    owner_lifetimes(ledger, verified)
    return list(verified.values())


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("out", type=Path)
    parser.add_argument("source", type=Path)
    args = parser.parse_args()
    result = reconcile(args.out, args.source)
    with (args.out / "grants.csv").open("x", newline="") as stream:
        writer = csv.DictWriter(stream, fieldnames=result[0].keys())
        writer.writeheader()
        writer.writerows(result)
    print(f"verified single grant, binding, handoff and release for {len(result)} requests")
