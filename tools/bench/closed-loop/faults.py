import json
from pathlib import Path
import subprocess
import tempfile
import time

from cases import PAIRED, TEXT, key_id
from gate import check_execution, check_state, compare, decode, events, idle, reconcile
from lab import require_injection


def wal_fixture(stack, here):
    temp = Path(stack.enter_context(tempfile.TemporaryDirectory()))
    lib = temp / "wal-delay.so"
    subprocess.run(
        ["cc", "-shared", "-fPIC", "-Wall", "-Werror", str(here / "wal-delay.c"), "-ldl", "-o", str(lib)],
        check=True,
        timeout=20,
    )
    return [
        "-v",
        f"{lib}:/wal-delay.so:ro",
        "-e",
        "LD_PRELOAD=/wal-delay.so",
        "postgres:18",
        "-c",
        "fsync=on",
        "-c",
        "synchronous_commit=on",
        "-c",
        "wal_sync_method=fsync",
    ]


def wait_for(read, condition, description, seconds=4):
    until = time.monotonic() + seconds
    while True:
        value = read()
        if condition(value):
            return value
        require_injection(time.monotonic() < until, description)
        time.sleep(0.04)


def send_while_blocked(lab, case, docker, evidence, lock_seconds=None):
    if case == "pg-pause":
        docker("pause", lab.pg)
        try:
            evidence["paused"] = docker("inspect", "-f", "{{.State.Paused}}", lab.pg) == "true"
            require_injection(evidence["paused"], "PG not paused")
            lab.ask({"case": case})
            time.sleep(0.3)
            evidence["blocked"] = lab.ask("blocked")
        finally:
            docker("unpause", lab.pg)
    else:
        if lock_seconds:
            evidence["quota"] = lab.sql(
                "UPDATE api_keys SET quota=0,quota_requests=0 WHERE id='anthropic' "
                "RETURNING key_mode,quota_requests,quota;"
            )
            require_injection(evidence["quota"] == "standard|0|0", "unlimited standard key")
        lab.pg_cmd("touch", "/tmp/loop-delay")
        try:
            if lock_seconds:
                docker(
                    "exec", "-d", lab.pg, "psql", "-Xq", "-U", "postgres", "-c",
                    "BEGIN; SET LOCAL synchronous_commit=on; "
                    "SELECT pg_advisory_xact_lock(hashtextextended('vm2api:request_budget:anthropic',0)); "
                    "UPDATE api_keys SET updated_at=clock_timestamp()::text WHERE id='direct'; COMMIT;",
                )
                evidence["lock_owner"] = wait_for(
                    lambda: lab.sql(
                        "SELECT pid FROM pg_stat_activity JOIN pg_locks USING(pid) "
                        "WHERE locktype='advisory' AND granted AND application_name='psql' "
                        "AND lower(wait_event) IN ('walsync','walwrite');"
                    ),
                    bool,
                    "quota lock not held across WAL sync",
                    2,
                )
            lab.ask({"case": case})
            deadline = time.monotonic() + 2
            marker = wait_for(
                lambda: lab.pg_cmd("sh", "-c", "if test -s /tmp/loop-blocked; then cat /tmp/loop-blocked; fi"),
                bool,
                "no WAL fsync entered",
                2,
            )
            pid, begin = map(int, marker.splitlines()[0].split())
            evidence["sync_pid"] = pid
            samples = evidence["wal_samples"] = []

            def sample():
                rows = lab.sql(
                    "SELECT pid,backend_type,wait_event FROM pg_stat_activity "
                    "WHERE lower(wait_event) IN ('walsync','walwrite') "
                    f"AND (pid={pid} OR client_addr IS NOT NULL OR pid={int(evidence.get('lock_owner', 0))}) ORDER BY pid;"
                ).splitlines()
                samples.append(rows)
                return rows

            owner = evidence.get("lock_owner")
            evidence["wal_waiters"] = wait_for(
                sample,
                lambda rows: any(row.startswith(f"{pid}|") for row in rows)
                and (not owner or any(row.startswith(f"{owner}|") for row in rows))
                and any("|client backend|wal" in row.lower() for row in rows),
                "no overlapping WAL sync and client wait",
                deadline - time.monotonic(),
            )
            time.sleep(max(0, begin / 1000 + (lock_seconds or 3) - time.monotonic()))
            evidence["blocked"] = lab.ask("blocked")
            evidence["release_ms"] = int(time.monotonic() * 1000)
        finally:
            lab.pg_cmd("rm", "-f", "/tmp/loop-delay")
    if case == "pg-pause":
        require_injection(evidence["blocked"]["pending"], "request did not overlap PG pause")
    active = lab.ask("continue")
    if case == "slow-disk":
        log = lab.pg_cmd("cat", "/tmp/loop-sync")
        evidence["wal_sync_ms"] = [
            b - a
            for p, a, b, result in (map(int, line.split()) for line in log.splitlines())
            if result == 0 and p == pid
        ]
        duration = max(evidence["wal_sync_ms"], default=0)
        require_injection(
            (lock_seconds or 3) * 1000 <= duration < (15000 if lock_seconds else 10000), "unverified WAL barrier"
        )
    return active


def disconnect(lab, case, evidence):
    if case == "pg-disconnect":
        clients = "SELECT pid FROM pg_stat_activity WHERE datname=current_database() AND backend_type='client backend' AND client_addr IS NOT NULL"
        counts = lab.sql(f"SELECT count(*) FROM ({clients}) c WHERE pg_terminate_backend(pid,1000);")
        evidence["terminated"] = int(counts)
        require_injection(int(counts) > 0, "PG connection termination")
        return
    for port in lab.redis:

        def ids():
            return {
                int(line.split()[0][3:])
                for line in lab.redis_cmd(port, "CLIENT", "LIST").splitlines()
                if "cmd=client|list" not in line
            }

        old = ids()
        killed = sum(int(lab.redis_cmd(port, "CLIENT", "KILL", "ID", str(cid))) for cid in old)
        evidence[port] = {"old": sorted(old), "disconnected": killed}
        require_injection(killed == len(old) > 0 and old.isdisjoint(ids()), f"Redis {port} clients")


def tickets(state):
    return {k: v for k, v in state["6380"].items() if ":queue:n:" in k or ":queue:t:" in k}


def contend(lab, case, evidence):
    lab.ask("second")

    def ready(state):
        if lab.board == "local":
            live = state["scheduler"]
            return (
                len(state["holds"]) == 2
                and live["active_leases"] == live["inflight"] == live["session_waiters"] == 1
                and live["global_queue_depth"] == int(case != "same-session")
            )
        return len(state["holds"]) == 2 and (case == "same-session" or any(":queue:n:" in k for k in tickets(state)))

    mid = wait_for(lab.snapshot, ready, "second quota hold and queue position")
    evidence["contended"] = mid
    probe = lab.ask("observe")
    evidence["probe"] = probe
    require_injection(
        probe["calls"] == 1 and probe["pending"] and probe["active"]["active_leases"] == 1,
        "second request did not wait",
    )
    if case == "same-session":
        require_injection(probe["active"]["active_session_gates"] == 1, "session gate not held")
    elif lab.board == "local":
        require_injection(mid["scheduler"]["limit"] == 1, "local slot limit not saturated")
    else:
        queue = tickets(mid)
        require_injection(
            len(queue) == 2
            and any(":queue:t:" in key for key in queue)
            and any(key.endswith(":queue:n:claude_vm:vm-loop-a") and val == ["zset", 1] for key, val in queue.items()),
            "no live queue ticket",
        )
    if case == "queue-cancel":
        evidence["cancel"] = lab.ask("cancel")["cancelled"]
        require_injection(evidence["cancel"]["status"] == 0, "queued client not disconnected")

        def withdrawn(state):
            if len(state["holds"]) != 1 or tickets(state):
                return False
            if lab.board == "redis":
                return True
            live = state["scheduler"]
            return (
                live["active_leases"] == live["inflight"] == 1
                and live["global_queue_depth"] == live["session_waiters"] == 0
            )

        evidence["withdrawn"] = wait_for(lab.snapshot, withdrawn, "queue still occupied after cancellation")
    evidence["advance"] = lab.ask("advance")
    if case != "queue-cancel":
        evidence["second_active"] = wait_for(
            lab.snapshot, lambda s: len(s["ops"]) >= 1, "first settlement missing while second request held"
        )


def check_client(case, result, evidence):
    response = result["response"]
    calls = result["calls"]
    errors = compare(0, result["panics"], "gateway.panics")
    if case == "kill-gateway":
        require_injection(evidence["exit"] == -9 and evidence["restarted"] == "leader", "SIGKILL and restart")
        return errors + compare(502, response["status"], "ingress.status")
    if case in ("stream-drop", "client-cancel"):
        proof = "truncated" if case == "stream-drop" else "peer_closed"
        require_injection(evidence["partial"] and evidence["cut"] and calls[0].get(proof), proof)
        frames = list(events(response["raw"]))
        errors += compare(
            ["message_start", "content_block_start", "content_block_delta"],
            [obj["type"] for obj in frames],
            "partial.events",
        )
        errors += compare(TEXT[0], frames[-1]["delta"]["text"], "partial.text")
        return errors + compare(200, response["status"], "partial.status")
    if case.startswith("upstream-"):
        require_injection(calls and calls[0].get("injected") == int(case[9:]), "upstream HTTP fault")
    if case in ("slow-disk", "pg-pause"):
        errors += compare({"pending": True, "calls": 0}, evidence["blocked"], "request during stall")
        if case == "slow-disk" and calls:
            errors += compare(True, calls[0]["at"] * 1000 >= evidence["release_ms"], "WAL barrier")
    if case == "blue-green":
        require_injection(evidence.get("roles") == ["leader", "standby", "draining", "leader"], "blue-green roles")
        errors += compare("gateway", response.get("server"), "old ingress")
    if case in PAIRED:
        errors += compare(1, evidence["pre_release_calls"], "concurrent upstream calls before release")
    replies = [response]
    if case in ("same-session", "slot-queue"):
        replies.append(evidence["second"])
    for i, item in enumerate(replies):
        errors += compare(200, item["status"], f"client.{i}.status")
        if item["status"] == 200:
            errors += compare(
                {"text": "".join(TEXT), "stop": "end_turn"}, decode("anthropic", False, item["raw"]), f"client.{i}"
            )
    return errors


def check_ledger(case, before, mid, after, evidence, calls):
    held = mid["holds"]
    paired = case in ("same-session", "slot-queue")
    if paired:
        held = held + [h for h in evidence["contended"]["holds"] if h not in held]
    n = 1 + int(paired)
    count = 0 if case == "kill-gateway" else n
    key = key_id(case)
    statuses = [int(case[9:]), 200] if case.startswith("upstream-") else [200]
    errors = compare(n, len(held), "reserved requests")
    errors += compare(n * len(statuses), len(calls), "upstream.received")
    for i, call in enumerate(calls):
        message = call["body"]["messages"][-1]["content"][0]["text"]
        errors += compare(
            f"{case} 请返回三个片段🌱" + (" second" if paired and i == 1 else ""), message, "upstream.request"
        )
    errors += compare(count, len(after["usage"]), "PG.usage")
    errors += compare(count * len(statuses), len(after["attempts"]), "PG.attempts")
    errors += compare(sorted([[key, h[2]] for h in held]) if count else [], sorted(after["ops"]), "PG.settlement")
    out = 1 if case in ("stream-drop", "client-cancel") else 40
    cost = 120 * 3000 + out * 15000
    if paired:
        split = evidence["second_active"]
        errors += compare([[key, held[0][2]]], split["ops"], "first request settlement before second response")
        errors += compare(
            dict(cost=cost, requests=1, debited=1, input=120, output=out, read=0, write=0),
            split["keys"][key],
            "first debit",
        )
    if case == "queue-cancel":
        errors += compare(held, evidence["withdrawn"]["holds"], "only the original hold survives cancellation")
        errors += compare(before["keys"], evidence["withdrawn"]["keys"], "cancelled key counters")
    debit = {k: v - before["keys"][key][k] for k, v in after["keys"][key].items()}
    errors += compare(
        dict(cost=count * cost, requests=count, debited=count, input=count * 120, output=count * out, read=0, write=0),
        debit,
        "PG.key",
    )
    for other in before["keys"]:
        if other != key:
            errors += compare(before["keys"][other], after["keys"][other], f"PG.{other}")
    for i, (rid, owner, op, armed) in enumerate(held):
        errors += compare(key, owner, "PG.owner")
        snapshot = mid if i == 0 else evidence["second_active"]
        errors += compare(True, [rid, key, op, True] in snapshot["holds"], "PG.dispatch")
        errors += compare(before["epochs"], snapshot["epochs"], "PG.active.epoch")
        errors += compare({"loop:live:req:" + rid: ["string", "present"]}, snapshot["6379"], "live request")
        if not count:
            errors += check_execution(snapshot, "claude_vm", "vm-loop-a")
            errors += compare(held, after["holds"], "unknown dispatch quarantine")
            errors += compare([op], after["unresolved"], "unknown dispatch terminal state")
            continue
        rows = [r for r in after["usage"] if r["request_id"] == rid]
        attempts = [r for r in after["attempts"] if r["request_id"] == rid]
        errors += compare(1, len(rows), f"{rid}.usage")
        errors += compare(statuses, [r["upstream_status"] for r in attempts], f"{rid}.dispatch")
        if not rows or not attempts:
            continue
        errors += check_execution(snapshot, "claude_vm", attempts[0]["vm_id"])
        slot = attempts[-1]["vm_id"]
        if len(statuses) == 2:
            errors += compare(["vm-loop-a", "vm-loop-b"], sorted(a["vm_id"] for a in attempts), "failover slots")
        else:
            errors += compare("vm-loop-a", slot, "assigned slot")
        row = rows[0]
        if case == "stream-drop":
            errors += compare("incomplete", after["states"][rid], "PG.stream state")
        expected = dict(
            api_key_id=key,
            status=499 if case == "client-cancel" else 200,
            vm_id=slot,
            account_id="acct-" + slot,
            attempt_count=len(statuses),
            input_tokens=120,
            output_tokens=out,
            cache_read_tokens=0,
            total=cost,
            cost=cost,
            error_code={"stream-drop": "upstream_stream_error", "client-cancel": "client_cancelled"}.get(case),
        )
        errors += compare(expected, row, f"{rid}.usage")
        recent = after["6379"].get(f"loop:live:recent:req:{rid}")
        expected_recent = {k: v for k, v in row.items() if v is not None and k != "error_code"}
        errors += compare(dict(expected_recent, in_flight=False), recent, f"{rid}.redis")
    bindings = [["loop-same-session", key, "claude_vm", "vm-loop-a", 2]] if case == "same-session" else []
    errors += compare(bindings, after["sticky"], "PG.sticky")
    if case in PAIRED:
        errors += compare([], list(tickets(after)), "remaining tickets")
    return errors


def check_dispatch(case, active, mid):
    errors = compare({"arrived": True, "active": {"active_leases": 1}}, active, "dispatch")
    errors += compare(1, len(mid["holds"]), "dispatch.holds")
    if case not in ("slow-disk", "pg-pause"):
        require_injection(not errors, "no active upstream and reservation")
    return errors


def exercise(lab, case, docker, lock_seconds=None):
    before = lab.snapshot()
    require_injection(
        not check_state(before) and not any(before[k] for k in ("usage", "ops", "attempts", "sticky")), "clean baseline"
    )
    evidence = {}
    if case in ("slow-disk", "pg-pause"):
        active = send_while_blocked(lab, case, docker, evidence, lock_seconds)
    else:
        active = lab.ask({"case": case})
    mid = lab.snapshot()
    errors = check_dispatch(case, active, mid)
    if case in PAIRED:
        contend(lab, case, evidence)
    elif case in ("pg-disconnect", "redis-disconnect"):
        disconnect(lab, case, evidence)
    elif case == "config-change":
        lab.sql("UPDATE api_keys SET quota_requests=1,updated_at=clock_timestamp()::text WHERE id='anthropic';")
        evidence["limit"] = lab.sql("SELECT quota_requests FROM api_keys WHERE id='anthropic';")
        require_injection(evidence["limit"] == "1", "quota configuration")
    result = lab.ask("release")
    require_injection(not result["failure"], f"upstream fixture {result['failure']}")
    evidence.update(result["proof"])
    after, final = lab.drain(mid)
    calls = result["calls"]
    errors += check_client(case, result, evidence)
    errors += check_ledger(case, before, mid, after, evidence, calls)
    errors += idle(final["stats"]) + check_state(after)
    if final["old"]:
        errors += idle(final["old"])
    errors += compare(before["epochs"], after["epochs"], "execution epoch")
    errors += compare(len(calls), final["calls"], "all calls")
    probe = None
    if case == "config-change":
        trace = lab.run("quota-probe", None)
        probe = trace["result"]["response"]
        errors += compare(429, probe["status"], "updated quota")
        errors += compare(
            {"error": {"type": "rate_limit_error", "code": "api_key_quota_exhausted"}},
            json.loads(probe["raw"]),
            "updated quota code",
        )
        errors += compare(0, len(trace["result"]["calls"]), "over-budget calls")
        errors += compare({k: after[k] for k in ("ops", "keys", "attempts")}, trace["after"], "over-budget accounting")
        errors += check_state(trace["after"]) + idle(trace["final"]["stats"])
        evidence["after_probe"] = trace["after"]
    else:
        probe_case = "claude-json" if case in ("kill-gateway", "blue-green") else "claude-short"
        trace = lab.run(probe_case, None)
        probe = reconcile(probe_case, after, trace)
        errors.extend(f"probe: {e}" for e in probe["errors"])
        if case == "kill-gateway":
            evidence["after_probe"] = trace["after"]
            evidence["ttl_ms"] = {
                key: int(lab.redis_cmd(port, "PTTL", key))
                for port in lab.redis
                for key in after[port]
                if not key.endswith(":epoch")
            }
        if case == "blue-green":
            require_injection(trace["result"]["response"].get("server") == "green", "green ingress")
            evidence["cutover"] = "green"
    errors += compare(
        len(calls) + len(trace["result"]["calls"]), trace["final"]["calls"], "upstream total including probe"
    )
    return dict(
        case=case,
        errors=errors,
        evidence=evidence,
        active=active,
        mid=mid,
        after=after,
        final=final,
        calls=[{k: v for k, v in c.items() if k != "body"} for c in calls],
        response=result["response"],
        probe=probe,
    )
