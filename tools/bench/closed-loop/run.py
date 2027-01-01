import argparse
from contextlib import ExitStack, contextmanager
import hashlib
import json
from pathlib import Path
import select
import shlex
import signal
import subprocess
import sys
import time

from cases import CASES, PAIRS, QUICK, FAULTS
from gate import check_state, idle, reconcile
from lab import require_injection


HERE = Path(__file__).resolve().parent
ENV_ERRORS = (RuntimeError, OSError, subprocess.SubprocessError, ValueError, KeyError, IndexError, TypeError)
SNAPSHOT = (HERE / "snapshot.sql").read_text()
REDIS = """
local result = {}
for _,k in ipairs(redis.call('KEYS','*')) do
    local t = redis.call('TYPE',k).ok
    local cmd = {hash='HLEN', list='LLEN', zset='ZCARD', set='SCARD', string='GET', stream='XLEN'}
    local value = redis.call(cmd[t],k)
    if t == 'string' and not tonumber(value) and not string.match(k,':epoch$') then value = 'present' end
    if string.match(k,'^loop:live:recent:req:') then
        local row = cjson.decode(redis.call('GET',k))
        local keep = {}
        for _,field in ipairs({'request_id','api_key_id','status','vm_id','account_id','input_tokens',
            'output_tokens','cache_read_tokens','cache_creation_tokens','cache_creation_5m_tokens',
            'cache_creation_1h_tokens','attempt_count','in_flight'}) do keep[field] = row[field] end
        if row.actual_cost then keep.cost = math.floor(row.actual_cost*1e9+0.5) end
        if row.total_cost then keep.total = math.floor(row.total_cost*1e9+0.5) end
        result[k] = keep
    elseif string.match(k,'^loop:live:') or string.match(k,'^loop:conc:') or string.match(k,'{execution}') then
        result[k] = {t,value}
    end
end
return cjson.encode(result)
"""


def docker(*args, data=None):
    return subprocess.run(
        ["docker", *args], input=data, text=True, stdout=subprocess.PIPE, check=True, timeout=60
    ).stdout.strip()


def resolve_image(image, arch):
    runnable = docker("image", "inspect", "--format", "{{.Id}}", image)
    platform = ["--platform", f"linux/{arch}"] if arch else []
    platform_id, actual = docker(
        "image", "inspect", *platform, "--format", "{{.Id}} {{.Architecture}}", runnable
    ).split()
    if arch and actual != arch:
        raise RuntimeError(f"requested {arch}, got {actual}")
    return runnable, platform_id, actual


def terminate(signum, frame):
    raise SystemExit(2)


@contextmanager
def defer_termination():
    pending = False

    def mark_pending(signum, frame):
        nonlocal pending
        pending = True

    previous = signal.signal(signal.SIGTERM, mark_pending)
    try:
        yield
    finally:
        signal.signal(signal.SIGTERM, previous)
        if pending:
            raise SystemExit(2)


def remove_container(cid):
    with defer_termination():
        docker("rm", "-fv", cid)


def start(stack, *args):
    with defer_termination():
        cid = docker("run", "--pull=never", "-d", *args)
        stack.callback(remove_container, cid)
        return cid


def read(proc):
    if not select.select([proc.stdout], [], [], 30)[0]:
        raise TimeoutError("gateway lab stalled")
    line = proc.stdout.readline()
    if not line:
        raise RuntimeError("gateway lab stopped")
    return json.loads(line)


def ask(proc, command):
    proc.stdin.write((command if isinstance(command, str) else json.dumps(command)) + "\n")
    proc.stdin.flush()
    return read(proc)


def live_pending(previous, snapshot):
    cache = snapshot["6379"]
    pending = []
    for row in snapshot["usage"]:
        rid = row["request_id"]
        if rid not in previous and (f"loop:live:req:{rid}" in cache or f"loop:live:recent:req:{rid}" not in cache):
            pending.append(rid)
    if not pending and not snapshot["unresolved"] and any(k.startswith("loop:live:sess:") for k in snapshot["6380"]):
        pending.append("state:session")
    return pending


class Lab:
    def __init__(self, stack, binary, image, profile="quick", arch=None, *, board, quota_wait=False):
        self.board = board
        pg_args = ["postgres:18-alpine"]
        if profile == "slow-disk":
            from faults import wal_fixture

            pg_args = wal_fixture(stack, HERE)
        self.pg = start(stack, "--network=none", "-e", "POSTGRES_HOST_AUTH_METHOD=trust", *pg_args)
        net = "--network=container:" + self.pg
        start(stack, net, "-v", f"{HERE / 'haproxy.cfg'}:/usr/local/etc/haproxy/haproxy.cfg:ro", "haproxy:3.0-alpine")
        self.redis = {}
        for port, policy in [("6379", "volatile-lru"), ("6380", "noeviction")]:
            durability = ["--appendonly", "yes", "--appendfsync", "always"] if port == "6380" else []
            self.redis[port] = start(
                stack,
                net,
                "redis:8-alpine",
                "redis-server",
                "--port",
                port,
                "--save",
                "",
                "--maxmemory-policy",
                policy,
                *durability,
            )
        args = [net, "-v", f"{HERE}:/suite:ro", "--entrypoint", "sleep"]
        if binary:
            args.extend(["-v", f"{binary.resolve(strict=True)}:/gateway:ro"])
            image = docker("image", "inspect", "--format", "{{.Id}}", "python:3.13-slim-trixie")
        platform_args = ["--platform", f"linux/{arch}"] if arch else []
        gateway = start(stack, *args, *platform_args, image, "infinity")
        until = time.monotonic() + 15
        while subprocess.call(
            ["docker", "exec", self.pg, "pg_isready", "-qh", "localhost", "-U", "postgres"], timeout=3
        ):
            if time.monotonic() >= until:
                raise TimeoutError("PostgreSQL startup")
            time.sleep(0.1)
        binary_path = "/gateway" if binary else "/opt/vm2api/image-bin/kin-gateway"
        self.proc = subprocess.Popen(
            [
                "docker", "exec", "-i", *(["-e", "VM2API_QUOTA_WAIT=1"] if quota_wait else []),
                gateway, "python3", "-B", "/suite/lab.py", binary_path, profile, board,
            ],
            text=True,
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
        )
        if not read(self.proc)["schema"]:
            raise RuntimeError("gateway schema unavailable")
        self.sql((HERE / "seed.sql").read_text())
        if profile in ("impact-key", "impact-lease", "impact-expiry"):
            self.sql("UPDATE api_keys SET max_concurrency=1 WHERE id='anthropic';")
        if profile == "impact-quota":
            self.sql("UPDATE api_keys SET quota_requests=2 WHERE id='anthropic';")
        self.seed = ask(self.proc, "seeded")
        errors = idle(self.seed["ready"])
        if errors:
            raise RuntimeError(f"gateway not ready: {errors}")

    def sql(self, query):
        return docker("exec", "-i", self.pg, "psql", "-U", "postgres", "-XqAt", "-v", "ON_ERROR_STOP=1", data=query)

    def ask(self, command):
        return ask(self.proc, command)

    def redis_cmd(self, port, *args):
        return docker("exec", self.redis[port], "redis-cli", "-p", port, "--raw", *args)

    def pg_cmd(self, *args):
        return docker("exec", self.pg, *args)

    def snapshot(self):
        state = json.loads(self.sql(SNAPSHOT))
        state["board"] = self.board
        if self.board == "local":
            state["scheduler"] = self.ask("scheduler")
        for port in self.redis:
            state[port] = json.loads(self.redis_cmd(port, "EVAL", REDIS, "0"))
        return state

    def drain(self, mid):
        deadline = time.monotonic() + 5
        previous = {r["request_id"] for r in mid["usage"]}
        pending = []
        while True:
            final = ask(self.proc, {"case": "stats"})
            drained = not idle(final["stats"]) and (not final["old"] or not idle(final["old"]))
            if drained or time.monotonic() >= deadline:
                snapshot = self.snapshot()
                live = live_pending(previous, snapshot)
                if live:
                    pending.append(live)
                if not live or time.monotonic() >= deadline:
                    return snapshot, dict(final, live_pending=pending)
            time.sleep(0.05)

    def run(self, case, tool):
        active = self.ask({"case": case, "tool": tool})
        mid = self.snapshot()
        result = self.ask("release")
        require_injection(not result["failure"], f"mock failure {result['failure']}")
        after, final = self.drain(mid)
        if CASES[case][1] and result["calls"] and result["response"]["status"] == 200:
            for call in result["calls"]:
                wire = call.get("wire", {})
                require_injection(len(wire.get("lengths", [])) >= 2, f"{case} missing upstream chunks")
                if "-windows-" in case:
                    require_injection(
                        set(wire["cuts"]) == {"cjk", "emoji", "escape"}, f"{case} missing wire boundaries"
                    )
        return dict(case=case, active=active, mid=mid, result=result, after=after, final=final)

    def close(self):
        self.proc.stdin.close()
        if self.proc.wait(timeout=15):
            raise RuntimeError("lab shutdown failed")


def boards_for(tier, selection):
    selected = selection or ("local" if tier == "quick" else "both")
    return ("local", "redis") if selected == "both" else (selected,)


def main():
    started = time.monotonic()
    parser = argparse.ArgumentParser()
    target = parser.add_mutually_exclusive_group(required=True)
    target.add_argument("--binary", type=Path)
    target.add_argument("--image")
    parser.add_argument("--tier", choices=("quick", "full", "image"), default="quick")
    parser.add_argument("--arch", choices=("amd64", "arm64"))
    parser.add_argument("--board", choices=("local", "redis", "both"))
    parser.add_argument("--impact", choices=("now", "ttl"))
    parser.add_argument("--case", choices=(*QUICK, *FAULTS), action="append")
    parser.add_argument("--quota-wait", action="store_true")
    parser.add_argument("--quota-lock-seconds", type=int, choices=(3, 6, 10))
    parser.add_argument("--report", type=Path)
    args = parser.parse_args()
    if args.tier == "image" and not (args.image and args.arch):
        parser.error("image tier requires --image and --arch")
    if args.arch and not args.image:
        parser.error("--arch requires --image")
    if args.impact and (args.case or args.tier != "quick"):
        parser.error("--impact runs separately from --case and --tier")
    selected = set(args.case or (QUICK if args.tier == "quick" else (*QUICK, *FAULTS)))
    if args.quota_lock_seconds and selected != {"slow-disk"}:
        parser.error("--quota-lock-seconds requires --case slow-disk")
    if args.impact and args.quota_wait:
        parser.error("--quota-wait runs separately from --impact")
    if args.tier == "quick" and selected.intersection(FAULTS):
        args.tier = "full"
    selected.update({PAIRS[case] for case in selected if case in PAIRS})
    target_args = ["--binary", str(args.binary)] if args.binary else ["--image", args.image]
    command = ["python3", sys.argv[0], *target_args, *(["--arch", args.arch] if args.arch else [])]
    if args.quota_wait:
        command.append("--quota-wait")
    if args.quota_lock_seconds:
        command.extend(["--quota-lock-seconds", str(args.quota_lock_seconds)])
    if args.binary:
        platform_id = None
        with args.binary.open("rb") as stream:
            identity = "sha256:" + hashlib.file_digest(stream, "sha256").hexdigest()
        architecture = docker("image", "inspect", "--format", "{{.Architecture}}", "python:3.13-slim-trixie")
    else:
        identity, platform_id, architecture = resolve_image(args.image, args.arch)
        args.image = identity
    if args.impact:
        from impact import measure

        return measure(args, command, target_args[-1], architecture, identity, Lab)
    reports = {}
    for board in boards_for(args.tier, args.board):
        print(f"tier={args.tier} board={board} arch={architecture}", flush=True)
        replay = shlex.join([*command, "--board", board])
        begin = time.monotonic()
        rows = run_board(args, selected, board, replay)
        elapsed = round(time.monotonic() - begin, 3)
        passed = sum(not row["errors"] for row in rows)
        reports[board] = dict(board=board, passed=passed, seconds=elapsed, results=rows)
        print(f"board={board} {passed}/{len(rows)} passed in {elapsed}s", flush=True)
    rows = [row for report in reports.values() for row in report["results"]]
    passed = sum(report["passed"] for report in reports.values())
    elapsed = round(time.monotonic() - started, 3)
    mode = "both" if len(reports) > 1 else next(iter(reports))
    print(f"board={mode} {passed}/{len(rows)} passed in {elapsed}s")
    if args.report:
        report = dict(
            target=target_args[-1],
            tier=args.tier,
            architecture=architecture,
            identity=identity,
            platform_id=platform_id,
            board=mode,
            passed=passed,
            seconds=elapsed,
            cost_unit="0.000000001 USD",
        )
        if mode == "both":
            report["boards"] = reports
        else:
            report["results"] = rows
        args.report.write_text(json.dumps(report, indent=2, ensure_ascii=False) + "\n")
    return 2 if any(r.get("environment") for r in rows) else int(passed != len(rows))


def run_board(args, selected, board, replay):
    rows = []
    if selected.intersection(QUICK):
        with ExitStack() as stack:
            lab = Lab(stack, args.binary, args.image, arch=args.arch, board=board, quota_wait=args.quota_wait)
            before = lab.snapshot()
            if check_state(before) or any(before[k] for k in ("usage", "ops", "attempts", "sticky")):
                raise RuntimeError("dirty initial state")
            tools = {}
            calls = 0
            for case in QUICK:
                if case not in selected:
                    continue
                tool = tools.get(PAIRS.get(case))
                if case in PAIRS and not tool:
                    print(f"FAIL {case} missing prerequisite {PAIRS[case]}")
                    rows.append(
                        {
                            "case": case,
                            "errors": ["missing prerequisite tool call"],
                            "replay": f"{replay} --case {case}",
                        }
                    )
                    continue
                begin = time.monotonic()
                record = lab.run(case, tool)
                row = reconcile(case, before, record)
                calls += row["calls"]
                if calls != record["final"]["calls"]:
                    row["errors"].append("unattributed upstream calls")
                row["seconds"] = round(time.monotonic() - begin, 3)
                row["replay"] = f"{replay} --case {case}"
                rows.append(row)
                before = record["after"]
                if case in PAIRS.values():
                    tools[case] = row["client"].get("tool")
                label = "FAIL" if row["errors"] else "PASS"
                print(
                    f"{label} {case} HTTP {row['status']} upstream={row['calls']} usage={len(row['usage'])} "
                    f"ops={len(row['ops'])} debits={row['debit']['debited']} USD={row['debit']['cost'] / 1e9:.9f}",
                    flush=True,
                )
                if row["errors"]:
                    print("  " + "\n  ".join(row["errors"] + [row["replay"]]), flush=True)
            lab.close()
    for case in FAULTS:
        if case not in selected:
            continue
        from faults import exercise

        begin = time.monotonic()
        try:
            with ExitStack() as stack:
                lab = Lab(stack, args.binary, args.image, case, args.arch, board=board, quota_wait=args.quota_wait)
                row = exercise(lab, case, docker, args.quota_lock_seconds)
                lab.close()
        except ENV_ERRORS as exc:
            row = dict(case=case, environment=True, errors=[str(exc)])
        row.update(seconds=round(time.monotonic() - begin, 3), replay=f"{replay} --case {case}")
        rows.append(row)
        if row.get("environment"):
            print("ENV", case, row["seconds"], *row["errors"], flush=True)
        else:
            label = "FAIL" if row["errors"] else "PASS"
            after = row["after"]
            debits = sum(k["debited"] for k in after["keys"].values())
            cost = sum(k["cost"] for k in after["keys"].values())
            print(
                f"{label} {case} {row['seconds']}s HTTP {row['response']['status']} upstream={len(row['calls'])} "
                f"usage={len(after['usage'])} ops={len(after['ops'])} debits={debits} USD={cost / 1e9:.9f} "
                f"probe={row['probe']['status']}",
                flush=True,
            )
            if row["errors"]:
                print("  " + "\n  ".join(row["errors"]), flush=True)
        if row["errors"]:
            print(row["replay"], flush=True)
    return rows


if __name__ == "__main__":
    previous = signal.signal(signal.SIGTERM, terminate)
    try:
        sys.exit(main())
    except ENV_ERRORS as error:
        print(f"Lab error: {error}", file=sys.stderr)
        sys.exit(2)
    finally:
        signal.signal(signal.SIGTERM, previous)
