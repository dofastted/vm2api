"""Run a local replay controller under mbx and an all-or-nothing cache reservation.

The existing harness supplies park.py, guard.py and reserve-body.sh. No signal
is sent to a build. The only child with a timeout is our unadmitted mbx waiter.
"""
import json
import os
from pathlib import Path
import subprocess
import sys
import time

import cache_guard as cache

POOL = Path.home() / ".cache/mbx/scheduler"
MBX = Path.home() / ".local/share/mise/installs/mr-boxington/2.0.0/mbx"
START = Path("reserve.begin")
REGISTRY = Path("cache-lock.json")
HOMES = Path("observed-caches.json")
LIMIT = 1490  # leave ten seconds to release both reservations


def ms():
    return time.time_ns() // 1_000_000


def log(event, **fields):
    print(json.dumps(dict(event=event, t=ms(), **fields)), flush=True)


def build_activity(cargo, jobs, previous, proc=Path("/proc")):
    # A Cargo parent waiting for a test child need not have a compiler alive.
    # Keep process identity across samples, without recording command lines.
    current = {}
    disappeared = 0
    for pid, name in jobs:
        try:
            raw = (proc / str(pid) / "stat").read_text()
        except (FileNotFoundError, ProcessLookupError):
            disappeared += 1
            continue
        if raw.split("(", 1)[1].rsplit(")", 1)[0] != name:
            disappeared += 1
            continue
        fields = raw.rsplit(")", 1)[1].split()
        key = (pid, int(fields[19]), name)
        current[key] = int(fields[11]) + int(fields[12])
    ticks = sum(max(0, value - previous.get(key, value)) for key, value in current.items())
    waits = [dict(pid=r["pid"], wait=r["wait"], children=sorted({name for name, _ in r["children"]}))
             for r in cargo]
    return current, dict(compiler_ticks=ticks, unsampled=disappeared, cargo_wait=waits)


def occupied_leases(pool, proc=Path("/proc")):
    # mbx may leave a lease file after its owner exits. Only discount that
    # file before calling mbx. Never edit it or relax inside()'s lock proof.
    leases = list(pool.iterdir())
    if not leases:
        return 0
    try:
        locked = {token for line in (proc / "locks").read_text().splitlines()
                  for token in line.split() if token.count(":") == 2}
        stale = []
        for path in leases:
            pid, sep, _ = path.name.partition("-")
            if not sep or not pid.isdecimal() or int(pid) <= 0 or path.is_symlink():
                continue
            stat = path.stat()
            if stat.st_uid != os.getuid() or cache.identity(stat) in locked:
                continue
            try:
                (proc / pid).stat()
            except FileNotFoundError:
                stale.append(pid)
        if stale:
            log("orphan_lease_files", pids=stale)
        return len(leases) - len(stale)
    except OSError:
        return len(leases)


def probe_lock():
    if not REGISTRY.exists():
        return False, []
    return cache.probe(json.loads(REGISTRY.read_text()))


def launch(stamp, owner, held):
    from park import probe
    records = [{"path": str(path), "key": key} for path, (_, key) in held.items()]
    meta = dict(key=records[0]["key"], pid=os.getpid(), locks=records, t=ms())
    if any(probe()) or not cache.probe(meta)[0] or time.monotonic() - stamp > 1.5:
        return 75
    with REGISTRY.open("x") as f:
        json.dump(meta, f)
    Path("lease-owner").write_text(str(owner))
    START.write_text(str(meta["t"]))
    log("acquired", owner=owner, cache=meta["pid"], keys=[r["key"] for r in records],
        elapsed=time.monotonic() - stamp)
    with open("driver.log", "xb") as out:
        driver = subprocess.Popen(["bash", "reserve-body.sh"], start_new_session=True,
                                  stdin=subprocess.DEVNULL, stdout=out, stderr=subprocess.STDOUT,
                                  close_fds=True)
    try:
        return driver.wait(timeout=LIMIT - (time.monotonic() - stamp))
    except subprocess.TimeoutExpired:
        log("deadline", driver=driver.pid)
        Path("lease-expired").write_text(str(ms()))
        return 74


def inside(stamp):
    from park import probe, pool
    if time.monotonic() - stamp > 1.5 or any(probe()):
        return 75
    owner = os.getppid()
    leases = list(pool.iterdir())
    if len(leases) != 1 or not leases[0].name.startswith(str(owner) + "-"):
        return 75
    meta = json.loads(leases[0].read_text())
    if meta["cpu"] != 12 or meta["weight"] != 12:
        return 75
    key = cache.identity(leases[0].stat())
    if not cache.check({key}, owner, Path("/proc/locks").read_text())[0]:
        return 75
    try:
        held = cache.acquire(cache.paths(map(Path, json.loads(HOMES.read_text()))))
    except (BlockingIOError, FileNotFoundError):
        return 75
    try:
        return launch(stamp, owner, held)
    finally:
        cache.release(held)
        log("cache_released", elapsed=time.monotonic() - stamp)


def start(*, paired=False, no_wait=False):
    from park import probe, pool
    if no_wait and not paired:
        raise ValueError("no-wait requires a functional pair")
    if START.exists() or REGISTRY.exists() or Path("joint/out/started").exists():
        raise RuntimeError("refusing to reuse a previous capture")
    if len(os.sched_getaffinity(0)) != 12:
        raise RuntimeError("unexpected CPU allocation")
    if paired and not Path("pair-controller.sh").is_file():
        raise RuntimeError("paired run needs its own controller and resource checks")
    until = time.monotonic() + 600
    observed = set()
    previous = {}
    idle_since = None
    while time.monotonic() < until:
        cargo, work = probe()
        previous, activity = build_activity(cargo, work, previous)
        observed.update(cache.observe(cargo))
        leases = occupied_leases(pool)
        waiters = len(list((POOL / "waiters").glob("*")))
        mem = int(next(x.split()[1] for x in Path("/proc/meminfo").read_text().splitlines()
                       if x.startswith("MemAvailable:"))) // 1024
        log("probe", cargo=[x["pid"] for x in cargo], jobs=work, leases=leases, waiters=waiters,
            mem=mem, observed=len(observed), **activity)
        # A single functional reservation covers both workloads. Acquire at
        # the first idle gap and run resource checks inside the reservation.
        # The original paired performance comparison still requires quiet time.
        busy = bool(cargo or work or leases or waiters)
        if busy or ((no_wait or not paired) and mem < 12950):
            if no_wait:
                log("window_unavailable", reason="busy" if busy else "memory", mem=mem)
                return 73
            idle_since = None
        elif idle_since is None:
            idle_since = time.monotonic()
        if idle_since is None or (not paired and time.monotonic() - idle_since < 30):
            time.sleep(.25 if paired else 2)
            continue
        HOMES.write_text(json.dumps(sorted(map(str, observed))))
        stamp = time.monotonic()
        p = subprocess.Popen([str(MBX), "reserve", "--cpus", "12", "--", sys.executable,
                              "-Bu", __file__, "inner", str(stamp)], start_new_session=True,
                             close_fds=True)
        while not START.exists() and p.poll() is None and time.monotonic() - stamp < 2.5:
            time.sleep(.03)
        if not START.exists() and p.poll() is None:
            # The child refuses expired admissions before writing the start marker.
            p.terminate()
            p.wait(timeout=5)
            log("lost_race", elapsed=time.monotonic() - stamp)
        rc = p.wait()
        if START.exists():
            log("released", elapsed=time.monotonic() - stamp, rc=rc)
            return rc
        log("no_admission", rc=rc)
        if rc not in (75, -15, 143):
            return 77
        if no_wait:
            return 73
        idle_since = None
    return 73


if __name__ == "__main__":
    if len(sys.argv) == 3 and sys.argv[1] == "inner":
        raise SystemExit(inside(float(sys.argv[2])))
    if sys.argv[1:] not in ([], ["--functional-pair"], ["--functional-pair", "--no-wait"]):
        raise SystemExit("expected --functional-pair [--no-wait] or no arguments")
    raise SystemExit(start(paired=bool(sys.argv[1:]), no_wait="--no-wait" in sys.argv))
