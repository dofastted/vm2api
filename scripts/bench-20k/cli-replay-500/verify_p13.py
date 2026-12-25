"""Read-only final checks for the isolated warm 500 RPM replay."""
import argparse
from collections import Counter, defaultdict
from datetime import datetime
import json
from pathlib import Path
import re

from admission_report import report as admission
from flow_windows import owner_lifetimes, quantiles, unique
from resource_samples import coverage as resource_coverage
from verify import capture, rows
from verify_match import audit


def trace(out, ids):
    stamps = defaultdict(dict)
    ingress = {}
    events = {"pg_start", "pg_checkout", "pg_connected", "pg_prepared", "pg_locked", "pg_written",
              "pg_committed", "pg_end", "handoff"}
    warnings = 0
    for log in sorted((out / "gw").glob("gw-*.log")):
        with log.open() as src:
            for line in src:
                if "gateway_dispatch::lease:" in line and "renewed" not in line:
                    warnings += 1
                if "gateway_dispatch::" not in line:
                    continue
                event = line.split("gateway_dispatch::", 1)[1].split(":")[0]
                if event not in events:
                    continue
                fields = dict(re.findall(r"(\w+)=([^ ]+)", line.strip()))
                rid = fields["request_id"]
                if rid not in ids or event in stamps[rid]:
                    raise ValueError(f"unexpected or repeated {event} for {rid}")
                stamps[rid][event] = datetime.fromisoformat(line.split()[0].replace("Z", "+00:00"))
                if event == "handoff" and "ingress_us" in fields:
                    ingress[rid] = int(fields["ingress_us"]) / 1000
    if stamps.keys() != ids.keys():
        raise ValueError("incomplete request coverage")
    if any("pg_checkout" in v for v in stamps.values()) and not all(
            "pg_checkout" in v and v["pg_start"] <= v["pg_checkout"] <= v["pg_connected"]
            for v in stamps.values()):
        raise ValueError("missing or out-of-order PG checkout")
    return stamps, ingress, warnings


def report(folder, baseline):
    result = audit(folder, baseline, require_monotonic=True)
    out, run, start, _, _, _ = capture(folder)
    joined = unique(rows(out / "joined.csv"))
    owners = owner_lifetimes(rows(out / f"{run}-owners.csv"), unique(rows(out / "grants.csv")))
    adm = admission(folder)
    slots = adm["slots"]
    stamps, ingress, warnings = trace(out, joined)
    n = len(joined)
    checks = {
        "original_audit": result["passed"],
        "one_owner_at_a_time": owners["max_per_request"] == 1,
        "one_decision": adm["all"]["round_trips"] == n and adm["all"]["status"] == {1: n},
        "rpm": slots["INCR"] == n and not slots.get("DECR"),
        "leases": slots["same_tokens"] and not warnings and all(
            slots[k + "_issued"] == slots[k + "_released"] == n
            and not slots.get(k + "_expired") and not slots[k + "_remaining"]
            and 0 < slots[k + "_max_gap_s"] < 300 for k in ("key", "user")
        ) and not slots["renewals_per_permit"].get(0),
        "board_first": slots.get("exact_bindings") == n and slots.get("returned_before_board_free") == 0,
        "empty_scopes": (out / "admission-final.txt").read_text().split() == ["0", "0", "0"],
        "pg_before_handoff": all(float(r["reserved"]) <= float(r["handoff"]) for r in joined.values()),
        "both_gateways": Counter(r["port"] for r in joined.values()) == {"13970": 3750, "13971": 3750},
    }
    phases = {"pool": ("pg_start", "pg_connected"), "lock_query": ("pg_prepared", "pg_locked"),
              "insert": ("pg_locked", "pg_written"), "commit": ("pg_written", "pg_committed"),
              "post_commit": ("pg_committed", "pg_end")}
    if any("pg_checkout" in v for v in stamps.values()):
        phases["key_wait"] = ("pg_start", "pg_checkout")
        phases["pool"] = ("pg_checkout", "pg_connected")
    # Legacy captures lack these fields. Do not approximate them with the
    # later unified handler timestamp or the detached task's join timestamp.
    coverage = len(ingress) == n and all("pg_committed" in v for v in stamps.values())

    def cohort(first, last):
        ids = [i for i, r in joined.items() if first <= int(r["send_window"]) <= last]
        obj = {"sent": len(ids), "terminal": sum(joined[i]["ok"] == "1" and
               bool(joined[i]["first_text"]) and not joined[i]["flags"] for i in ids),
               "settled": sum(bool(joined[i]["settled"]) for i in ids)}
        if coverage and ids:
            obj["ingress_ms"] = quantiles(ingress[i] for i in ids)
            for key, (a, b) in phases.items():
                obj[key + "_ms"] = quantiles((stamps[i][b] - stamps[i][a]).total_seconds() * 1000
                                            for i in ids)
        return obj

    windows = [cohort(w, w) for w in range(6, 16)]
    checks["cohorts"] = all(w["sent"] == w["terminal"] == w["settled"] == 500 for w in windows)
    checks["complete_timing"] = coverage
    telemetry = out / "host.jsonl"
    host = [json.loads(line) for line in telemetry.read_text().splitlines()] if telemetry.is_file() else []
    samples = [h["pg_wait_io_wal"] for h in host
               if isinstance(h.get("t"), (int, float)) and start + 300000 <= h["t"] < start + 900000
               and isinstance(h.get("pg_wait_io_wal"), list) and len(h["pg_wait_io_wal"]) >= 3
               and all(isinstance(v, int) for v in h["pg_wait_io_wal"][:3])]
    return dict(passed=all(checks.values()), checks=checks, original=result, owners=owners,
                resource_coverage=resource_coverage(host),
                warnings=warnings, admission_slots=slots, formal=cohort(6, 15),
                late=cohort(13, 15), minutes=windows, pg_samples=len(samples),
                observed_wait_samples=[sum(s[k] > 0 for s in samples) for k in range(3)] if samples else None)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("folder", type=Path)
    parser.add_argument("--baseline", required=True, type=Path)
    args = parser.parse_args()
    data = report(args.folder, args.baseline)
    print(json.dumps(data, indent=2))
    raise SystemExit(0 if data["passed"] else 1)
