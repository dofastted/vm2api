import json

from cases import ARGS, CASES, PAIRS, POSIX_TEXT, RESULT, TEXT, TOOL, WINDOWS, WIN_TEXT, is_tool, key_id, tool_value
from lab import BUSY, CONNECTED


def expected_usage(case):
    platform = CASES[case][0]
    regular = {
        "anthropic": 120 * 3000 + 40 * 15000,
        "openai": 120 * 1750 + 40 * 14000,
        "gemini": 120 * 1250 + 40 * 10000,
    }
    cost = regular[platform]
    if key_id(case) == "host":
        cost = 120 * 3000 + 40 * 15000
    read = write = long_write = 0
    inputs = 120
    if case == "claude-cache":
        write = long_write = 1000
        cost += write * 6000
    if case == "claude-short":
        write = 1000
        cost += write * 3750
    if case == "openai-cache":
        read, write = 40, 64
        inputs -= read + write
        cost = (inputs + 16 * 5 // 4 + 48 * 5 // 2) * 1750 + read * 175 + 40 * 14000
    return dict(
        input_tokens=inputs,
        output_tokens=40,
        cache_read_tokens=read,
        cache_creation_tokens=write,
        cache_creation_5m_tokens=write if case == "claude-short" else 0,
        cache_creation_1h_tokens=long_write,
        total=cost,
        cost=cost,
    )


def expected_response(case):
    if case == "retry-veto":
        return {"type": "error", "error": {"type": "api_error", "code": "api_error", "message": "interrupted"}}
    platform = CASES[case][0]
    paths = {"windows-json": WIN_TEXT, "unicode-json": WINDOWS, "unicode-sse": POSIX_TEXT}
    stops = {"anthropic": "end_turn", "openai": "completed", "gemini": "STOP"}
    if is_tool(case):
        return {"tool": tool_value(case), "stop": "tool_use" if platform == "anthropic" else stops[platform]}
    if "-windows-" in case:
        return {"text": WIN_TEXT, "stop": stops[platform]}
    return {"text": paths.get(case, "".join(TEXT)), "stop": stops[platform]}


def compare(expected, observed, path=""):
    errors = []
    if isinstance(expected, dict) and isinstance(observed, dict):
        for key, value in expected.items():
            name = f"{path}.{key}" if path else key
            if key not in observed:
                errors.append(f"{name} missing")
            else:
                errors.extend(compare(value, observed[key], name))
    elif type(expected) is not type(observed) or expected != observed:
        errors.append(f"{path} expected {expected!r}, received {observed!r}")
    return errors


def events(raw):
    for frame in raw.replace("\r\n", "\n").split("\n\n"):
        lines = frame.split("\n")
        data = "\n".join(line[5:].lstrip(" ") for line in lines if line.startswith("data:"))
        if not data:
            continue
        if data == "[DONE]":
            yield {"type": "[DONE]"}
            continue
        obj = json.loads(data)
        if any(line[6:].strip() != obj["type"] for line in lines if line.startswith("event:")):
            raise ValueError("event name and payload type disagree")
        yield obj


def text_of(message):
    (block,) = message["content"]
    return block["text"]


def gemini_result(parts, stop):
    calls = [p["functionCall"] for p in parts if "functionCall" in p]
    if calls:
        (call,) = calls
        if len(parts) != 1:
            raise ValueError("unexpected extra Gemini parts")
        return {"tool": {"id": call["id"], "name": call["name"], "input": call["args"]}, "stop": stop}
    return {"text": "".join(p["text"] for p in parts), "stop": stop}


def openai_result(data):
    (item,) = data["output"]
    if item["type"] == "function_call":
        return {
            "tool": {"id": item["call_id"], "name": item["name"], "input": json.loads(item["arguments"])},
            "stop": data["status"],
        }
    return {"text": text_of(item), "stop": data["status"]}


def decode(platform, stream, raw):
    if not stream:
        data = json.loads(raw)
        if platform == "anthropic":
            if data["stop_reason"] == "tool_use":
                (tool,) = data["content"]
                return {"tool": tool, "stop": data["stop_reason"]}
            return {"text": text_of(data), "stop": data["stop_reason"]}
        if platform == "openai":
            return openai_result(data)
        (candidate,) = data["candidates"]
        return gemini_result(candidate["content"]["parts"], candidate["finishReason"])
    frames = list(events(raw))
    if not frames:
        raise ValueError("empty stream")
    if platform == "gemini":
        parts = []
        for i, frame in enumerate(frames):
            (candidate,) = frame["candidates"]
            if candidate.get("index", 0) != 0 or ("finishReason" in candidate and i != len(frames) - 1):
                raise ValueError("invalid candidate index or early finish")
            parts.extend(candidate["content"]["parts"])
        return gemini_result(parts, candidate["finishReason"])
    types = [f["type"] for f in frames]
    if platform == "openai":
        if "response.function_call_arguments.delta" in types:
            if (
                types[:3] != ["response.created", "response.in_progress", "response.output_item.added"]
                or any(t != "response.function_call_arguments.delta" for t in types[3:-3])
                or types[-3:]
                != ["response.function_call_arguments.done", "response.output_item.done", "response.completed"]
                or [f["sequence_number"] for f in frames] != list(range(len(frames)))
            ):
                raise ValueError(f"Responses tool event order {types}")
            args = "".join(f["delta"] for f in frames[3:-3])
            item = frames[-2]["item"]
            if not (
                args == frames[-3]["arguments"] == item["arguments"] and [item] == frames[-1]["response"]["output"]
            ):
                raise ValueError("Responses tool delta and final arguments disagree")
            return openai_result(frames[-1]["response"])
        expected = [
            "response.created",
            "response.in_progress",
            "response.output_item.added",
            "response.content_part.added",
            "response.output_text.delta",
            "response.output_text.done",
            "response.content_part.done",
            "response.output_item.done",
            "response.completed",
        ]
        compact = [
            t for i, t in enumerate(types) if not (i and t == "response.output_text.delta" and t == types[i - 1])
        ]
        if compact != expected or [f["sequence_number"] for f in frames] != list(range(len(frames))):
            raise ValueError(f"Responses event order {types}")
        text = "".join(f["delta"] for f in frames if f["type"] == "response.output_text.delta")
        terminal = frames[-1]["response"]
        if text != frames[-4]["text"] or text != text_of(terminal["output"][0]):
            raise ValueError("Responses delta and final output disagree")
        return {"text": text, "stop": terminal["status"]}
    if (
        len(types) < 6
        or types[:2] != ["message_start", "content_block_start"]
        or any(t != "content_block_delta" for t in types[2:-3])
        or types[-3:] != ["content_block_stop", "message_delta", "message_stop"]
        or any(f["index"] != 0 for f in frames[1:-2])
    ):
        raise ValueError(f"Messages event order {types}")
    block = frames[1]["content_block"]
    deltas = [f["delta"] for f in frames[2:-3]]
    stop = frames[-2]["delta"]["stop_reason"]
    if block["type"] == "tool_use":
        args = json.loads("".join(d["partial_json"] for d in deltas))
        return {"tool": dict(block, input=args), "stop": stop}
    return {"text": block["text"] + "".join(d["text"] for d in deltas), "stop": stop}


def outbound_checks(case, call):
    platform = CASES[case][0]
    paths = {
        "anthropic": "/v1/messages",
        "openai": "/openai/v1/responses",
        "gemini": "/gemini/v1beta/models/gemini-2.5-pro:streamGenerateContent"
        if CASES[case][1]
        else "/gemini/v1beta/models/gemini-2.5-pro:generateContent",
    }
    path = {
        "direct": "/direct/v1/messages",
        "codex": "/codex/responses",
        "host": "/host/v1beta/models/gemini-4-neon:streamGenerateContent",
    }.get(key_id(case), paths[platform])
    errors = compare(path, call["path"].split("?")[0], "upstream.route")
    payload = call["body"]
    if case in ("windows-json", "unicode-json", "unicode-sse") or case.startswith("claude-windows-"):
        text = payload["messages"][-1]["content"][0]["text"]
        if "/home/demo/中文/项目" not in text or "alice" in text:
            errors.append("upstream.home_path_unify missing")
        if case == "windows-json" or case.startswith("claude-windows-"):
            errors += compare({"path": "/home/demo/中文/项目"}, json.loads(text.split(" JSON ")[1]), "upstream.json")
    elif case in PAIRS and platform == "openai":
        previous, current = payload["input"][-2:]
        errors += compare(
            {"type": "function_call", "call_id": "call_lab_1", "name": "read_file"}, previous, "upstream.tool"
        )
        expected_args = {"path": "/home/user/中文/项目/🌱.txt"} if key_id(case) == "codex" else ARGS
        errors += compare(expected_args, json.loads(previous["arguments"]), "upstream.tool.args")
        errors += compare(
            {"type": "function_call_output", "call_id": "call_lab_1", "output": RESULT}, current, "upstream.result"
        )
    elif case in PAIRS and platform == "gemini":
        previous, current = payload["contents"][-2:]
        errors += compare({"name": "read_file", "args": ARGS}, previous["parts"][0]["functionCall"], "upstream.tool")
        errors += compare(
            {"name": "read_file", "response": {"result": RESULT}},
            current["parts"][0]["functionResponse"],
            "upstream.result",
        )
    elif case in PAIRS:
        previous, current = payload["messages"][-2:]
        errors += compare(
            {"id": TOOL["id"], "input": TOOL["input"], "type": "tool_use"}, previous["content"][0], "upstream.tool"
        )
        errors += compare(
            {"tool_use_id": TOOL["id"], "type": "tool_result", "content": "读取完毕🌙"},
            current["content"][0],
            "upstream.result",
        )
    elif case == "claude-short":
        control = payload["system"][0]["cache_control"]
        if control != {"type": "ephemeral"}:
            errors.append("upstream default TTL changed")
    elif case == "claude-cache":
        errors += compare("1h", payload["messages"][-1]["content"][0]["cache_control"]["ttl"], "upstream.ttl")
    return errors


def client_checks(case, result):
    errors = []
    response = result["response"]
    stream = CASES[case][1]
    status = 500 if case == "retry-veto" else 200
    errors += compare(
        {"status": status, "media": "text/event-stream" if stream else "application/json"}, response, "client"
    )
    decoded = {}
    try:
        if result["calls"]:
            errors += outbound_checks(case, result["calls"][0])
        raw = response["raw"]
        decoded = json.loads(raw) if case == "retry-veto" else decode(*CASES[case], raw)
        errors += compare(expected_response(case), decoded, "client")
        if case == "windows-json" or "-windows-" in case:
            errors += compare({"path": WINDOWS}, json.loads(decoded["text"].split(" JSON ")[1]), "client.embedded")
    except (ValueError, IndexError, KeyError, TypeError) as exc:
        errors.append(f"{case} invalid payload ({exc})")
    if response["status"] != status and response["media"] == "application/json":
        errors.append(f"client error: {response['raw'][:300]}")
    return decoded, errors


def idle(stats):
    return compare({**dict.fromkeys(BUSY, 0), **dict.fromkeys(CONNECTED, True)}, stats, "gateway")


def check_state(snapshot):
    epochs = snapshot["epochs"]
    board = None
    if snapshot["board"] == "local":
        errors = compare(None, epochs, "PG.local.epochs")
        expected = dict(active_leases=0, active_session_gates=0, global_queue_depth=0, inflight=0, session_waiters=0)
        live = snapshot["scheduler"]
        errors += compare(expected, {k: live[k] for k in expected}, "scheduler")
    elif not epochs or len(epochs) != 1:
        return ["PG execution board missing or ambiguous"]
    else:
        board, epoch = next(iter(epochs.items()))
        errors = compare({board + ":epoch": ["string", epoch]}, snapshot["6380"], "state Redis")
    errors += compare({"holds": [], "releases": 0, "reservations": 0}, snapshot, "PG")
    for port in ("6379", "6380"):
        for key in snapshot[port]:
            if port == "6379" and (key == "loop:live:recent" or key.startswith("loop:live:recent:req:")):
                continue
            if port == "6380" and board:
                if key in (board + ":epoch", board + ":queue:seq") or key.startswith(board + ":queue:g:"):
                    continue
            errors.append(f"Redis {port} residual {key}")
    return errors


def check_execution(snapshot, kind, node):
    if snapshot["board"] == "local":
        errors = compare(None, snapshot["epochs"], "PG.local.epochs")
        errors += compare([], [k for k in snapshot["6380"] if "{execution}" in k], "unexpected shared execution")
        expected = dict(active_leases=1, global_queue_depth=0, session_waiters=0)
        if kind == "claude_vm" and node == "vm-loop-a":
            expected["inflight"] = 1
        return errors + compare(expected, snapshot["scheduler"], "scheduler.active")
    (item,) = snapshot["epochs"].items()
    board, epoch = item
    expected = {
        board + ":epoch": ["string", epoch],
        board + ":owners": ["hash", 1],
        f"{board}:{kind}:{node}": ["hash", 2],
    }
    return compare(expected, snapshot["6380"], "state Redis.active")


def added_holds(before, active):
    previous = {(row[0], row[2]) for row in before}
    return [row for row in active if (row[0], row[2]) not in previous]


def reconcile(case, before, record):
    mid, after = record["mid"], record["after"]
    active, result, final = record["active"], record["result"], record["final"]
    decoded, errors = client_checks(case, result)
    failed = case == "retry-veto"
    key = key_id(case)
    managed_claude = key == "anthropic"
    sticky = managed_claude or is_tool(case) or case in PAIRS or "-windows-" in case
    paid = int(not failed)
    errors += compare(1, len(result["calls"]), "upstream.calls")
    errors += compare(0, result["panics"], "gateway.panics")
    errors += compare({"arrived": True, "active": {"active_leases": 1, "active_session_gates": int(sticky)}}, active)
    errors += idle(final["stats"]) + check_state(after)
    errors += compare(before["epochs"], after["epochs"], "PG.epoch")
    for table in ("keys", "ops", "usage", "attempts"):
        if before[table] != mid[table]:
            errors.append(f"PG.{table} changed before upstream replied")
    usage = [r for r in after["usage"] if r not in before["usage"]]
    attempts = [r for r in after["attempts"] if r not in before["attempts"]]
    ops = [r for r in after["ops"] if r not in before["ops"]]
    for table in ("usage", "attempts", "ops"):
        if any(r not in after[table] for r in before[table]):
            errors.append(f"PG.{table} lost an earlier entry")
    errors += compare(1, len(usage), "PG.usage_logs")
    errors += compare(1, len(attempts), "PG.request_attempts")
    errors += compare(paid, len(ops), "PG.billing_applied_ops")
    errors += compare(1, len(mid["holds"]), "PG.active_holds")
    current = added_holds(before["holds"], mid["holds"])
    errors += compare(1, len(current), "PG.new_holds")
    row = usage[0] if usage else {}
    node = row.get("vm_id") if failed else "vm-loop-a" if managed_claude else key
    if failed and node not in ("vm-loop-a", "vm-loop-b"):
        errors.append("unexpected retry-veto slot")
    if key == "codex":
        node = "vm-loop-c"
    if key == "host":
        node = "env-loop"
    account = f"acct-{node}" if failed or managed_claude or key == "codex" else node
    kind = {"codex": "codex_vm", "host": "gemini_env"}.get(
        key, "claude_vm" if managed_claude or failed else "api_endpoint"
    )
    recent = None
    if len(current) == 1:
        request_id, held_key, operation, armed = current[0]
        errors += compare([key, True], [held_key, armed], "PG.dispatch_intent")
        errors += compare([[key, operation]] if paid else [], ops, "PG.settlement")
        errors += compare(before["epochs"], mid["epochs"], "PG.active.epoch")
        errors += check_execution(mid, kind, node)
        errors += compare({f"loop:conc:slot:key:{key}": ["zset", 1]}, mid["6380"], "state Redis.active")
        errors += compare(
            {f"loop:live:req:{request_id}": ["string", "present"], "loop:live:inflight": ["zset", 1]},
            mid["6379"],
            "cache Redis.active",
        )
        identity = dict(request_id=request_id, vm_id=node, account_id=account)
        errors += compare(
            dict(
                identity,
                vm_id=f"gemini:{node}" if key == "host" else node,
                api_key_id=key,
                status=500 if failed else 200,
                attempt_count=1,
                error_code="api_error" if failed else None,
            ),
            row,
            "PG.usage",
        )
        if attempts:
            errors += compare(dict(identity, attempt_no=1, upstream_status=200), attempts[0], "PG.attempt")
        recent = after["6379"].get(f"loop:live:recent:req:{request_id}")
        projected = {k: v for k, v in row.items() if k != "error_code" and v is not None}
        if recent != dict(projected, in_flight=False):
            errors.append("cache Redis.live:recent differs from PG usage")
    expected_sticky = before["sticky"]
    if sticky:
        session = "loop-" + PAIRS.get(case, case)
        hits = 2 if case in PAIRS else 1
        binding = [session, "__virtual_api__" if kind == "api_endpoint" else key, kind, node, hits]
        expected_sticky = sorted([x for x in before["sticky"] if x[0] != session] + [binding])
    errors += compare(expected_sticky, after["sticky"], "PG.sticky")
    usage_expected = expected_usage(case) if paid else dict(cost=None, total=None, input_tokens=0, output_tokens=0)
    errors += compare(usage_expected, row, "PG.usage")
    delta = {field: value - before["keys"][key][field] for field, value in after["keys"][key].items()}
    for other, counters in before["keys"].items():
        if other != key and after["keys"][other] != counters:
            errors.append(f"unexpected change to PG.api_keys.{other}")
    errors += compare(
        dict(
            requests=paid,
            debited=paid,
            cost=usage_expected["cost"] or 0,
            input=usage_expected["input_tokens"],
            output=usage_expected["output_tokens"],
            read=usage_expected.get("cache_read_tokens", 0),
            write=usage_expected.get("cache_creation_tokens", 0),
        ),
        delta,
        "PG.api_keys",
    )
    evidence = dict(
        board=mid["board"],
        scheduler_active=mid.get("scheduler"),
        scheduler_final=after.get("scheduler"),
        active=active,
        active_state=mid["6380"],
        recent=recent,
        final_state=after["6380"],
        epochs=after["epochs"],
        holds=after["holds"],
        reservations=after["reservations"],
        releases=after["releases"],
        stats=final["stats"],
        live_pending=final["live_pending"],
    )
    return dict(
        case=case,
        errors=errors,
        client=decoded,
        status=result["response"]["status"],
        panics=result["panics"],
        calls=len(result["calls"]),
        wire=[call["wire"] for call in result["calls"] if "wire" in call],
        usage=usage,
        attempts=attempts,
        holds=mid["holds"],
        ops=ops,
        debit=delta,
        sticky=after["sticky"],
        state=evidence,
    )
