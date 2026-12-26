"""Offline audit of host isolation for an existing two-gateway replay capture.

An exit code of 0 confirms the measurement window only. Request-level accounting,
response validation, and matched workload checks are independent requirements.
"""
import argparse
import json
from pathlib import Path
import re


COMPILERS = frozenset("""
    rustc clippy-driver rust-lld rustdoc cc cc1 cc1plus gcc g++ clang clang++
    ld ld.lld ld.mold mold ninja make cmake build-script-bu build-script-ma
    go compile link javac swiftc zig webpack vite tsc as cc1obj nvcc ld.bfd
""".split())


def is_compiler(name):
    return name in COMPILERS or bool(re.fullmatch(
        r"(?:clang(?:\+\+)?|gcc|g\+\+|ld\.lld|rustc)-[0-9.]+", name))


def gate_streak(rows):
    streak = 0
    previous = None
    for row in rows:
        if previous is not None and not 4000 <= row["t"] - previous <= 6000:
            streak = 0
        previous = row["t"]
        ok = (row["mem"] >= 12950 and row["cpu"] <= 35 and row["wait"] <= 3
              and row["cpu_psi"] <= 5 and row["io_psi"] <= 3
              and row["disk_gib"] >= 7 and not row["builds"])
        streak = streak + 1 if ok else 0
    return streak


def check_interval(rows, lease, start, end):
    samples = [row for row in rows if start <= row["t"] <= end]
    times = [start] + [row["t"] for row in samples] + [end]
    gaps = [b - a for a, b in zip(times, times[1:])]
    names = [{proc[1] for proc in row["procs"]} for row in samples]
    active = sum(any(is_compiler(name) for name in seen) for seen in names)
    errors = sum(row["leases"] != [lease] or row.get("owned") != lease for row in samples)
    cache_errors = sum(row.get("cache_held") is not True for row in samples)
    invalid = sum(bool(row.get("blocked")) for row in samples)
    # A scheduler queue does not prove a compiler ran. Count raw Cargo separately.
    covered = (len(samples) >= 2 and start < end and min(gaps) >= 0
               and max(gaps) <= 1500 and len(set(times[1:-1])) == len(samples))
    return dict(samples=len(samples), max_gap_ms=max(gaps), lease_errors=errors,
                cache_errors=cache_errors, blocked_samples=invalid,
                compiler_samples=active, cargo_samples=sum("cargo" in seen for seen in names),
                clean=covered and not active and not errors and not invalid and not cache_errors)


def records(path):
    with path.open() as stream:
        return [json.loads(line) for line in stream]


def audit(root, prestart):
    output = root / "live/joint/out"
    gates = records(output / prestart)
    rows = records(root / "guard.jsonl")
    begin = int((root / "reserve.begin").read_text())
    end = int((root / "reserve.done").read_text())
    owner = (root / "lease-owner").read_text().strip()
    lock = (root / "start.locks").read_text().split()
    if len(lock) != 5 or lock[:4] != ["mbx", owner, "FLOCK", "WRITE"]:
        raise ValueError("missing or ambiguous reservation lock")
    lease = Path(lock[-1]).name
    if not lease.startswith(owner + "-"):
        raise ValueError("reservation lock owner mismatch")
    streak = gate_streak(gates)
    report = dict(eligible=False, final_streak=streak, started=False,
                  reservation=check_interval(rows, lease, begin, end))
    events = output / "joint.jsonl"
    if not events.is_file():
        return report
    log = records(events)
    if not log or log[0]["ev"] != "start":
        raise ValueError("missing client start record")
    report["started"] = any(r["ev"] == "send" for r in log)
    if streak < 18 or not report["started"]:
        return report
    start, finish = log[0]["t0"], log[-1]["t"]
    gate_start = gates[-18]["t"] - 5000
    if not begin <= gate_start < gates[-1]["t"] <= start < finish <= end:
        raise ValueError("reservation does not cover the qualified window")
    # Include the quiet period, startup, warm-up and drain. Exclude builds that
    # finished before the final 18 checks, and work after the last response.
    window = check_interval(rows, lease, gate_start, finish)
    report["window"] = window
    probes = [r for r in records(root / "lease-details.jsonl")
              if gate_start <= r["t"] <= finish]
    times = [gate_start] + [r["t"] for r in probes] + [finish]
    probe_ok = (bool(probes) and all(0 <= b - a <= 6500 for a, b in zip(times, times[1:]))
                and all(r["lease"] == lease and not r["other"] for r in probes))
    report["probe_coverage"] = probe_ok
    report["unconfirmed_probes"] = sum(bool(r["unconfirmed"]) for r in probes)
    report["eligible"] = (window["clean"] and probe_ok and report["unconfirmed_probes"] == 0
                          and log[-1]["ev"] == "done"
                          and (output / "client-ended").is_file()
                          and not any(r["ev"] == "safety-stop" for r in log)
                          and int((root / "controller.exit").read_text()) == 0
                          and int((root / "reserve.exit").read_text()) == 0)
    return report


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("capture", type=Path)
    parser.add_argument("--prestart", default="prestart.log")
    args = parser.parse_args()
    try:
        result = audit(args.capture, args.prestart)
    except (OSError, KeyError, ValueError, TypeError, IndexError) as error:
        parser.error(f"invalid capture ({type(error).__name__})")
    print(json.dumps(result, indent=2))
    raise SystemExit(0 if result["eligible"] else 1)
