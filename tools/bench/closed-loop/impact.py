from contextlib import ExitStack
import json
import shlex
import time

from gate import check_execution, check_state, compare, decode, idle
from lab import require_injection
from cases import TEXT


KEY_CLOCK = """
local scores = redis.call('ZRANGE', KEYS[1], 0, 0, 'WITHSCORES')
return cjson.encode({now=tonumber(redis.call('TIME')[1]), oldest=tonumber(scores[2]),
                     key_ms=redis.call('PTTL', KEYS[1]),session_ms=redis.call('PTTL', KEYS[2])})
"""


def clock(lab):
    return json.loads(
        lab.redis_cmd(
            "6380", "EVAL", KEY_CLOCK, "2", "loop:conc:slot:key:anthropic", "loop:live:sess:conc:loop-kill-gateway"
        )
    )


def crash(lab, name):
    limits = lab.sql("SELECT max_concurrency,quota_requests FROM api_keys WHERE id='anthropic';")
    require_injection(
        limits == ("1|100" if name in ("key", "expiry", "lease") else "4|2" if name == "quota" else "4|100"),
        "key limits",
    )
    require_injection(lab.seed["slot_limit"] == (1 if name == "slot" else 4), "slot limit")
    before = lab.snapshot()
    require_injection(not check_state(before) and not before["ops"] and not before["usage"], "fresh ledger")
    session = "kill-gateway" if name == "session" else None
    active = lab.ask({"case": "kill-gateway", "session": session})
    mid = lab.snapshot()
    require_injection(
        active["arrived"] and active["active"]["active_leases"] == 1 and len(mid["holds"]) == 1 and mid["holds"][0][3],
        "no live dispatch",
    )
    require_injection(not check_execution(mid, "claude_vm", "vm-loop-a"), "first execution slot")
    if session:
        require_injection(active["active"]["active_session_gates"] == 1, "same-session gate not held")
    result = lab.ask("release")
    proof = result["proof"]
    require_injection(
        proof["exit"] == -9 and proof["restarted"] == "leader" and not result["failure"],
        "gateway did not restart after SIGKILL",
    )
    after, final = lab.drain(mid)
    errors = compare(502, result["response"]["status"], "crash status") + compare(
        1, len(result["calls"]), "crash calls"
    )
    errors += compare(1, final["calls"], "crash upstream total") + idle(final["stats"])
    errors += compare(
        dict(holds=mid["holds"], unresolved=[mid["holds"][0][2]], usage=[], attempts=[], ops=[], keys=before["keys"]),
        after,
        "unknown dispatch",
    )
    return dict(
        case=name,
        limits=limits,
        slot_limit=lab.seed["slot_limit"],
        session=session,
        board=lab.board,
        mid=mid,
        active=active,
        proof=proof,
        status=result["response"]["status"],
        after=after,
        final=final,
        clock=clock(lab),
        errors=errors,
        probes=[],
    )


def probe(lab, row, phase):
    probes = row["probes"]
    before = probes[-1]["after"] if probes else row["after"]
    timing = clock(lab)
    active = lab.ask({"case": "claude-json", "session": row["session"], "probe_id": phase})
    mid = lab.snapshot()
    result = lab.ask("release")
    require_injection(not result["failure"], "probe upstream failed")
    after, final = lab.drain(mid)
    response = result["response"]
    status = response["status"]
    count = len(result["calls"])
    paid = int(status == 200)
    errors = idle(final["stats"]) + compare(paid, count, "probe calls")
    errors += compare(1 + sum(p["calls"] for p in probes) + count, final["calls"], "probe upstream total")
    errors += compare(row["mid"]["holds"], after["holds"], "original reservation")
    errors += compare(row["after"]["unresolved"], after["unresolved"], "unknown dispatch")
    debit = {k: v - before["keys"]["anthropic"][k] for k, v in after["keys"]["anthropic"].items()}
    errors += compare(
        dict(debited=paid, requests=paid, cost=960000 * paid, input=120 * paid, output=40 * paid, read=0, write=0),
        debit,
        "probe debit",
    )
    added = {k: [r for r in after[k] if r not in before[k]] for k in ("usage", "attempts", "ops")}
    code = None
    if paid:
        errors += compare(
            {"text": "".join(TEXT), "stop": "end_turn"}, decode("anthropic", False, response["raw"]), "probe answer"
        )
        new = [h for h in mid["holds"] if h not in before["holds"]]
        errors += compare(1, len(new), "probe new hold")
        if len(new) == 1:
            rid, key, op, armed = new[0]
            errors += compare(["anthropic", True], [key, armed], "probe dispatch")
            errors += compare([[key, op]], added["ops"], "probe settlement")
            for table in ("usage", "attempts"):
                errors += compare([(rid, "vm-loop-a")], [(r["request_id"], r["vm_id"]) for r in added[table]], table)
            errors += compare(960000, after["6379"]["loop:live:recent:req:" + rid]["cost"], "probe Redis cost")
    else:
        errors += compare([], added["ops"], "rejected debit") + compare([], added["attempts"], "rejected dispatch")
        if response["media"] == "application/json":
            code = json.loads(response["raw"])["error"]["code"]
    for usage in added["usage"]:
        recent = after["6379"]["loop:live:recent:req:" + usage["request_id"]]
        errors += compare(
            {k: v for k, v in usage.items() if v is not None and k != "error_code"}, recent, "probe usage mirror"
        )
        errors += compare(False, recent["in_flight"], "probe complete")
        errors += compare(paid, usage["attempt_count"], "probe attempts")
        errors += compare(960000 * paid, usage["cost"] or 0, "probe usage charge")
    if phase in ("over-quota", "quota-later"):
        errors += compare([429, "api_key_quota_exhausted"], [status, code], "reserved quota")
    else:
        errors += compare(200, status, "post-restart availability")
    sent = active["sent_at"]
    end = result["calls"][0]["at"] if count else active["observed_at"]
    probes.append(
        dict(
            phase=phase,
            clock=timing,
            since_restart_ms=round(1000 * (sent - row["proof"]["ready_at"])),
            wait_ms=round(1000 * (end - sent)),
            status=status,
            code=code,
            calls=count,
            debit=debit,
            active=active,
            mid=mid,
            after=after,
            final=final,
            errors=errors,
        )
    )
    row["errors"].extend(phase + ": " + err for err in errors)
    print(
        f"board={lab.board} {row['case']} {phase}: HTTP {status} {code} wait_ms={probes[-1]['wait_ms']} upstream={count} debits={debit['debited']}",
        flush=True,
    )


def ttl_schedule(delayed):
    steps = []
    for lab, row in delayed:
        first = row["clock"]
        require_injection(first["key_ms"] > 0 and "oldest" in first, "no live concurrency lease")
        if row["case"] == "lease":
            steps.append((first["oldest"] + 288, lab, row, "before-lease"))
            steps.append((first["oldest"] + 301, lab, row, "after-lease"))
        else:
            target = first["now"] + first["key_ms"] / 1000 + 2
            phase = "quota-later" if row["case"] == "quota" else "after-" + row["case"]
            steps.append((target, lab, row, phase))
    return sorted(steps, key=lambda step: step[0])


def observe_ttl(target, lab, row, phase):
    first = row["clock"]
    remaining = target - clock(lab)["now"]
    require_injection(remaining <= 420, "unexpected key lease duration")
    time.sleep(max(0, remaining))
    current = clock(lab)
    if phase == "before-lease":
        require_injection(current["now"] + 4 < first["oldest"] + 300, "no time for a pre-expiry admission window")
        probe(lab, row, phase)
        row["before_end"] = clock(lab)
        require_injection(row["before_end"]["now"] < first["oldest"] + 300, "probe crossed lease expiry")
        return
    if phase == "after-lease":
        require_injection(
            current["now"] - first["oldest"] >= 300
            and current.get("oldest") == first["oldest"]
            and current["key_ms"] > 0,
            "did not observe stale member before key expiry",
        )
    elif row["case"] == "expiry":
        require_injection(current["key_ms"] == -2 and "oldest" not in current, "key not expired")
    row["expiry"] = current
    probe(lab, row, phase)


def measure(args, command, target, architecture, identity, lab_type):
    started = time.monotonic()
    boards = ("local", "redis") if args.board in (None, "both") else (args.board,)
    names = ("lease", "expiry", "quota", "slot") if args.impact == "ttl" else ("session", "key", "quota", "slot")
    rows = []
    with ExitStack() as pending:
        delayed = []
        for name in names:
            for board in boards:
                with ExitStack() as stack:
                    lab = lab_type(stack, args.binary, args.image, "impact-" + name, args.arch, board=board)
                    row = crash(lab, name)
                    row["replay"] = shlex.join([*command, "--board", board, "--impact", args.impact])
                    rows.append(row)
                    probe(lab, row, "immediate")
                    if name == "quota":
                        probe(lab, row, "over-quota")
                    if args.impact == "ttl":
                        delayed.append((lab, row))
                        pending.enter_context(stack.pop_all())
                    else:
                        lab.close()
        for scheduled_time, lab, row, phase in ttl_schedule(delayed):
            observe_ttl(scheduled_time, lab, row, phase)
            if phase != "before-lease":
                lab.close()
    for row in rows:
        row["residual"] = check_state(row["probes"][-1]["after"])
    report = dict(
        board=args.board or "both",
        impact=args.impact,
        target=target,
        architecture=architecture,
        identity=identity,
        seconds=round(time.monotonic() - started, 3),
        results=rows,
    )
    if args.report:
        args.report.write_text(json.dumps(report, indent=2, ensure_ascii=False) + "\n")
    return int(any(r["errors"] or r["residual"] for r in rows))
