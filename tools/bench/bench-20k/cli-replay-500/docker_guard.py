"""Read-only, local Docker process sampling for the WSL replay reservation.

The WSL PID namespace may not include Docker Desktop's build containers.
Never log arguments, environment, labels or raw engine responses.
"""
import http.client
import json
import re
import socket
import threading
import time
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path

# A sample stays valid for FRESH_MS after it completes. A cycle shares one
# deadline, and period plus budget stay below that line. A slow engine answer
# is used rather than abandoned and requested again every two seconds.
FRESH_MS = 6000
PERIOD = 2.0
CYCLE_BUDGET = 3.9
WORKERS = 4
FAULTS = (OSError, http.client.HTTPException, LookupError, TypeError, ValueError)


class Engine(http.client.HTTPConnection):
    def connect(self):
        self.sock = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        self.sock.settimeout(self.timeout)
        self.sock.connect("/var/run/docker.sock")

    def read(self, path, timeout):
        self.timeout = timeout
        if self.sock is not None:
            self.sock.settimeout(timeout)
        self.request("GET", "/v1.47/containers/" + path)
        response = self.getresponse()
        data = response.read(8 * 1024 * 1024 + 1)
        if response.status in (404, 409) and "/top?" in path:
            # May have exited since enumeration. sample() requires a fresh
            # enumeration to tell that race from an unavailable top endpoint.
            return None
        if response.status != 200 or len(data) > 8 * 1024 * 1024:
            raise ValueError("unavailable Docker process sample")
        return json.loads(data)


class Session:
    """One bounded cycle. Each worker thread owns its connection."""
    def __init__(self, budget=CYCLE_BUDGET, connect=Engine):
        self.deadline = time.monotonic() + budget
        self.connect = connect
        self.local = threading.local()
        self.engines = []

    def read(self, path):
        left = self.deadline - time.monotonic()
        if left <= 0:
            raise TimeoutError("Docker sample budget exhausted")
        engine = getattr(self.local, "engine", None)
        if engine is None:
            engine = self.local.engine = self.connect("localhost")
            self.engines.append(engine)
        try:
            return engine.read(path, left)
        except FAULTS:
            engine.close()
            raise

    def close(self):
        for engine in self.engines:
            engine.close()


def identities(containers):
    ids = [c["Id"] for c in containers]
    if not all(re.fullmatch(r"[0-9a-f]{64}", cid) for cid in ids):
        raise ValueError("invalid container identity")
    return ids


def processes(cid, top, compiler):
    jobs = []
    cargo = 0
    columns = [v.upper() for v in top["Titles"]]
    pid, comm, status = [columns.index(k) for k in ("PID", "COMMAND", "STAT")]
    for proc in top["Processes"]:
        if proc[status].startswith("Z"):
            continue
        name = proc[comm]
        if name == "cargo":
            cargo += 1
        elif compiler(name):
            jobs.append([cid[:12], int(proc[pid]), name])
    return cargo, jobs


def sample(read, compiler, turn, seen=None):
    """Return one row. Any request that failed leaves "error" in the row.

    `seen` holds fixtures already inspected by this watcher. It keeps a slow
    first full scan from starting over, and is never evidence for this row.
    """
    seen = set() if seen is None else seen
    row = dict(count=0, checked=0, cargo=0, jobs=[])
    failed = []

    def fault(stage, err, start, cid=None):
        failed.append(dict(stage=stage, error=type(err).__name__, id=cid and cid[:12],
                           ms=int((time.monotonic() - start) * 1000)))

    def finish():
        if failed:
            row.update(error=failed[0]["error"], stage=failed[0]["stage"],
                       failed=len(failed), faults=failed[:5])
        return row

    start = time.monotonic()
    try:
        containers = read("json")
        ids = identities(containers)
    except FAULTS as err:
        fault("list", err, start)
        return finish()
    row.update(count=len(ids), list_ms=int((time.monotonic() - start) * 1000))
    seen.intersection_update(ids)

    # Scan every independent workload every cycle, and first. Stagger known
    # synthetic fixtures to avoid hundreds of ps invocations per second.
    independent, fixtures = [], []
    for cid, c in zip(ids, containers):
        names = c.get("Names") or []
        fixture = len(names) == 1 and re.fullmatch(
            r"/p14(?:pg|cli|state|node|cache)[a-z]?[0-9]+", names[0])
        if not fixture:
            independent.append(cid)
        elif cid not in seen or int(cid[:8], 16) % 30 == turn % 30:
            fixtures.append(cid)

    def inspect(cid):
        begin = time.monotonic()
        try:
            top = read(cid + "/top?ps_args=-eo%20pid,comm,stat")
            found = None if top is None else processes(cid, top, compiler)
            return cid, begin, found, None
        except FAULTS as err:
            return cid, begin, None, err

    gone = []
    with ThreadPoolExecutor(WORKERS) as pool:
        for cid, begin, found, err in pool.map(inspect, independent + fixtures):
            if err is not None:
                fault("top", err, begin, cid)
            elif found is None:
                gone.append(cid)
            else:
                row["checked"] += 1
                row["cargo"] += found[0]
                row["jobs"] += found[1]
                if cid in fixtures:
                    seen.add(cid)
    if gone:
        start = time.monotonic()
        try:
            alive = set(identities(read("json")))
            for cid in gone:
                if cid in alive:
                    fault("top", ValueError(), start, cid)
        except FAULTS as err:
            fault("relist", err, start)
    return finish()


class Watch:
    """Do not put Docker RPCs on the 500 ms lease sampler's thread."""
    def __init__(self, compiler, log):
        self.compiler = compiler
        self.log = Path(log)
        self.latest = None
        self.lock = threading.Lock()
        self.pending = set()
        threading.Thread(target=self.run, daemon=True).start()

    def run(self):
        turn = 0
        seen = set()
        with self.log.open("a") as out:
            while not (self.log.name == "docker-before.jsonl" and Path("reserve.begin").exists()):
                start = time.monotonic()
                session = Session()
                try:
                    row = sample(session.read, self.compiler, turn, seen)
                    turn += "error" not in row
                finally:
                    session.close()
                row.update(t=time.time_ns() // 1_000_000,
                           duration_ms=int((time.monotonic() - start) * 1000))
                print(json.dumps(row), file=out, flush=True)
                flags = classify(row, row["t"])
                with self.lock:
                    self.latest = row
                    self.pending.update(flags)
                time.sleep(max(.1, PERIOD - (time.monotonic() - start)))

    def reasons(self):
        with self.lock:
            flags = self.pending | set(classify(self.latest, time.time_ns() // 1_000_000))
            self.pending.clear()
        return sorted(flags)


def classify(row, now):
    if not row or not 0 <= now - row["t"] <= FRESH_MS:
        return ["docker_unobserved"]
    flags = {"docker:" + job[2] for job in row["jobs"]}
    # A partial scan can prove a compiler is running, never that none is.
    if "error" in row:
        flags.add("docker_unobserved")
    return sorted(flags)


def instrument(name, raw):
    """Use the same check before mbx and during each protected group."""
    if name == "reserve_window.py":
        anchor = b"    last_panel = None\n"
        check = b"        if busy or mem < 12950:\n"
        if raw.count(anchor) != 1 or raw.count(check) != 1:
            raise ValueError("unknown Docker preflight contract")
        raw = raw.replace(anchor, anchor + b'''    from docker_guard import Watch
    from verify_window import is_compiler
    docker = Watch(is_compiler, "docker-before.jsonl")
    docker_quiet = None
''')
        return raw.replace(check, b'''        if docker.reasons():
            docker_quiet = None
        elif docker_quiet is None:
            docker_quiet = time.monotonic()
        if docker_quiet is None or time.monotonic() - docker_quiet < 10:
            busy = True
''' + check)
    if name == "window.py":
        anchor = b"def account(s,last):\n"
        check = b"    s['blocked']=classify(s,s['owned'],last)\n"
        if raw.count(anchor) != 1 or raw.count(check) != 1:
            raise ValueError("unknown Docker monitor contract")
        return raw.replace(anchor, b'''from docker_guard import Watch
docker = None
''' + anchor).replace(check, check + b'''    global docker
    if docker is None:
        docker = Watch(is_compiler, "docker-during.jsonl")
    s['blocked'].extend(docker.reasons())
''')
    return raw
