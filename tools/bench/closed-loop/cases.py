import json


CLAUDE = "claude-sonnet-4-6"
GPT = "gpt-5.2"
GEMINI = "gemini-2.5-pro"
HOST_MODEL = "gemini-4-neon"
TEXT = ["第一块🌱", "第二块🍎", "第三块🌙"]
TOOL = {"type": "tool_use", "id": "toolu_read_1", "name": "read_file", "input": {"path": "中文/🌱.txt"}}
WINDOWS = r"C:\Users\alice\中文\项目"
WIN_TEXT = f"文件 {WINDOWS} 🧪 JSON " + json.dumps({"path": WINDOWS}, ensure_ascii=False)
POSIX_TEXT = "读取 /tmp/claude-501/-Users-中文/工具/文件.txt 和 /Users/alice/中文/项目 🧪"
CASES = {
    "claude-json": ("anthropic", False),
    "claude-tool": ("anthropic", True),
    "claude-resume": ("anthropic", False),
    "claude-cache": ("anthropic", False),
    "claude-short": ("anthropic", False),
    "unicode-json": ("anthropic", False),
    "unicode-sse": ("anthropic", True),
    "windows-json": ("anthropic", False),
    "openai-json": ("openai", False),
    "openai-cache": ("openai", True),
    "codex-sse": ("openai", True),
    "gemini-json": ("gemini", False),
    "gemini-sse": ("gemini", True),
}
PAIRS = {"claude-resume": "claude-tool"}
for provider in ("claude", "openai", "codex", "gemini"):
    for mode in ("sse", "json"):
        for step in ("tool", "resume", "windows"):
            name = f"{provider}-{step}-{mode}"
            CASES[name] = ({"claude": "anthropic", "codex": "openai"}.get(provider, provider), mode == "sse")
        PAIRS[f"{provider}-resume-{mode}"] = f"{provider}-tool-{mode}"
CASES["host-sse"] = ("gemini", True)
CASES["host-json"] = ("gemini", False)
CASES["retry-veto"] = ("anthropic", False)
QUICK = tuple(CASES)
PAIRED = ("same-session", "slot-queue", "queue-cancel")
FAULTS = (
    *PAIRED,
    "upstream-429",
    "upstream-503",
    "stream-drop",
    "client-cancel",
    "pg-pause",
    "pg-disconnect",
    "slow-disk",
    "redis-disconnect",
    "kill-gateway",
    "blue-green",
    "config-change",
)
for fault in FAULTS:
    CASES[fault] = ("anthropic", fault in ("stream-drop", "client-cancel"))
CASES["quota-probe"] = ("anthropic", False)
ARGS = {"path": WINDOWS + "\\🌱.txt"}
RESULT = "读取完毕🌙"
SCHEMA = {"type": "object", "properties": {"path": {"type": "string"}}, "required": ["path"]}


def is_tool(case):
    return case == "claude-tool" or "-tool-" in case


def tool_value(case):
    if case.startswith("claude-"):
        return TOOL
    return {"name": "read_file", "id": "call_lab_1", "input": ARGS}


def key_id(case):
    if case in ("upstream-429", "upstream-503"):
        return "veto"
    if case.startswith(("codex-", "host-")):
        return case.split("-")[0]
    return {"retry-veto": "veto", "claude-short": "direct"}.get(case, CASES[case][0])


def request(case, tool):
    platform, stream = CASES[case]
    prompt = WIN_TEXT if "-windows-" in case else f"{PAIRS.get(case, case)} 请返回三个片段🌱"
    with_tool = is_tool(case) or case in PAIRS
    if platform == "openai":
        body = {"model": GPT, "input": prompt, "stream": stream}
        if with_tool:
            body["tools"] = [{"type": "function", "name": "read_file", "parameters": SCHEMA}]
        if case in PAIRS:
            body["input"] = [
                {"role": "user", "content": prompt},
                {
                    "type": "function_call",
                    "name": tool["name"],
                    "call_id": tool["id"],
                    "arguments": json.dumps(tool["input"], ensure_ascii=False),
                },
                {"type": "function_call_output", "call_id": tool["id"], "output": RESULT},
            ]
        return "/v1/responses", body
    if platform == "gemini":
        action = "streamGenerateContent?alt=sse" if stream else "generateContent"
        body = {"contents": [{"role": "user", "parts": [{"text": prompt}]}]}
        if with_tool:
            body["tools"] = [{"functionDeclarations": [{"name": "read_file", "parameters": SCHEMA}]}]
        if case in PAIRS:
            ref = {"name": tool["name"], "id": tool["id"]}
            body["contents"].extend(
                [
                    {"role": "model", "parts": [{"functionCall": dict(ref, args=tool["input"])}]},
                    {"role": "user", "parts": [{"functionResponse": dict(ref, response={"output": RESULT})}]},
                ]
            )
        model = HOST_MODEL if key_id(case) == "host" else GEMINI
        return f"/v1beta/models/{model}:{action}", body
    if case.startswith("claude-windows-"):
        case = "windows-json"
    elif case.startswith("claude-tool-"):
        case = "claude-tool"
    elif case.startswith("claude-resume-"):
        case = "claude-resume"
    messages = [{"role": "user", "content": prompt}]
    body = {"model": CLAUDE, "messages": messages, "max_tokens": 256, "stream": stream}
    if case in ("claude-json", "claude-tool", "claude-resume", "claude-cache", "same-session"):
        messages[:0] = [{"role": "user", "content": "开始测试"}, {"role": "assistant", "content": "好"}]
    if case in ("windows-json", "unicode-json", "unicode-sse"):
        windows = case != "unicode-sse"
        cwd = r"C:\Users\alice\项目\工具目录" if windows else "/Users/alice/项目/工具目录"
        system = f"# Environment\n - Primary working directory: {cwd}\n - Platform: "
        body["system"] = [{"type": "text", "text": system + ("win32" if windows else "darwin")}]
        messages[0]["content"] = f"打开 {cwd} 和 🧪"
        current = {"windows-json": WIN_TEXT, "unicode-json": WINDOWS, "unicode-sse": POSIX_TEXT}
        messages.extend([{"role": "assistant", "content": "好"}, {"role": "user", "content": current[case]}])
    if case in ("claude-tool", "claude-resume"):
        body["tools"] = [
            {
                "name": TOOL["name"],
                "description": "Read a file",
                "input_schema": {"type": "object", "properties": {"path": {"type": "string"}}},
            }
        ]
        messages[-1]["content"] = "请读取 中文/🌱.txt"
        if case == "claude-resume":
            messages.extend(
                [
                    {"role": "assistant", "content": [tool]},
                    {
                        "role": "user",
                        "content": [{"type": "tool_result", "tool_use_id": tool["id"], "content": "读取完毕🌙"}],
                    },
                ]
            )
    if case == "claude-short":
        body["system"] = [{"type": "text", "text": "默认时长", "cache_control": {"type": "ephemeral"}}]
    if case == "claude-cache":
        body["system"] = [{"type": "text", "text": "缓存样例", "cache_control": {"type": "ephemeral", "ttl": "1h"}}]
    return "/v1/messages", body


def claude_events(case, outbound):
    if case == "retry-veto":
        yield {
            "type": "error",
            "error": {"type": "api_error", "message": "interrupted", "details": {"retryable": False}},
        }
        return
    usage = {"input_tokens": 120, "output_tokens": 1}
    if case in ("claude-cache", "claude-short"):
        usage["cache_creation_input_tokens"] = 1000
    yield {
        "type": "message_start",
        "message": {
            "id": "msg_lab",
            "type": "message",
            "role": "assistant",
            "model": CLAUDE,
            "content": [],
            "usage": usage,
        },
    }
    tool = is_tool(case)
    block = dict(TOOL, input={}) if tool else {"type": "text", "text": ""}
    yield {"type": "content_block_start", "index": 0, "content_block": block}
    parts = TEXT
    if case in ("unicode-sse", "unicode-json", "windows-json") or case.startswith("claude-windows-"):
        text = outbound["messages"][-1]["content"]
        if isinstance(text, list):
            text = "".join(item["text"] for item in text if item["type"] == "text")
        parts = [text[:12], text[12:26], text[26:]]
    if tool:
        args = json.dumps(TOOL["input"], ensure_ascii=False)
        parts = [args[:5], args[5:11], args[11:]]
    for part in parts:
        delta = {"type": "input_json_delta", "partial_json": part} if tool else {"type": "text_delta", "text": part}
        yield {"type": "content_block_delta", "index": 0, "delta": delta}
    yield {"type": "content_block_stop", "index": 0}
    yield {
        "type": "message_delta",
        "delta": {"stop_reason": "tool_use" if tool else "end_turn"},
        "usage": {"output_tokens": 40},
    }
    yield {"type": "message_stop"}


def text_parts(case, outbound):
    if "-windows-" not in case:
        return TEXT
    values = []

    def visit(value):
        if isinstance(value, dict):
            for child in value.values():
                visit(child)
        elif isinstance(value, list):
            for child in value:
                visit(child)
        elif isinstance(value, str) and "文件 " in value:
            values.append(value)

    visit(outbound)
    (text,) = values
    return [text[:10], text[10:25], text[25:]]


def openai_events(case, outbound):
    response = {"id": "resp_lab_1", "object": "response", "status": "in_progress", "model": GPT, "output": []}
    yield {"type": "response.created", "response": response}
    usage = {"input_tokens": 120, "output_tokens": 40, "total_tokens": 160}
    if is_tool(case):
        item = {
            "id": "fc_lab",
            "type": "function_call",
            "name": "read_file",
            "call_id": "call_lab_1",
            "arguments": "",
            "status": "in_progress",
        }
        yield {"type": "response.output_item.added", "item": item, "output_index": 0}
        args = json.dumps(ARGS, ensure_ascii=False)
        for piece in (args[:5], args[5:]):
            yield {
                "type": "response.function_call_arguments.delta",
                "output_index": 0,
                "item_id": "fc_lab",
                "delta": piece,
            }
        yield {
            "type": "response.function_call_arguments.done",
            "output_index": 0,
            "item_id": "fc_lab",
            "arguments": args,
        }
        item = dict(item, arguments=args, status="completed")
        yield {"type": "response.output_item.done", "item": item, "output_index": 0}
        yield {"type": "response.completed", "response": dict(response, status="completed", output=[item], usage=usage)}
        return
    item = {"id": "msg_1", "type": "message", "role": "assistant", "status": "in_progress", "content": []}
    yield {"type": "response.output_item.added", "item": item, "output_index": 0}
    index = {"output_index": 0, "content_index": 0, "item_id": "msg_1"}
    part = {"type": "output_text", "text": "", "annotations": []}
    yield {"type": "response.content_part.added", **index, "part": part}
    parts = text_parts(case, outbound)
    for text in parts:
        yield {"type": "response.output_text.delta", **index, "delta": text}
    text = "".join(parts)
    yield {"type": "response.output_text.done", **index, "text": text}
    part = dict(part, text=text)
    yield {"type": "response.content_part.done", **index, "part": part}
    item = dict(item, status="completed", content=[part])
    yield {"type": "response.output_item.done", "output_index": 0, "item": item}
    if case == "openai-cache":
        usage["input_tokens_details"] = {
            "cached_tokens": 40,
            "cache_write_tokens": 64,
            "cache_write_tokens_details": {"ttl_30m_tokens": 16, "ttl_12h_tokens": 48},
        }
    yield {"type": "response.completed", "response": dict(response, status="completed", output=[item], usage=usage)}


def gemini_events(case, outbound):
    parts = [{"text": text} for text in text_parts(case, outbound)]
    if is_tool(case):
        parts = [{"functionCall": {"id": "call_lab_1", "name": "read_file", "args": ARGS}}]
    for i, part in enumerate(parts):
        candidate = {"index": 0, "content": {"role": "model", "parts": [part]}}
        result = {"candidates": [candidate], "modelVersion": HOST_MODEL if key_id(case) == "host" else GEMINI}
        if i == len(parts) - 1:
            candidate["finishReason"] = "STOP"
            result["usageMetadata"] = {"promptTokenCount": 120, "candidatesTokenCount": 40, "totalTokenCount": 160}
        yield result


def reply(case, outbound):
    platform = CASES[case][0]
    if platform == "openai":
        events = list(openai_events(case, outbound))
        if not outbound.get("stream"):
            return "application/json", json.dumps(events[-1]["response"]).encode()
    elif platform == "gemini":
        events = list(gemini_events(case, outbound))
        if not CASES[case][1] and not case.startswith("host-"):
            data = events[-1]
            if not is_tool(case):
                data["candidates"][0]["content"]["parts"] = [{"text": "".join(text_parts(case, outbound))}]
            return "application/json", json.dumps(data, ensure_ascii=False).encode()
    else:
        events = claude_events(case, outbound)
    data = []
    for event in events:
        if "type" in event:
            data.append(f"event: {event['type']}\n")
        data.append(f"data: {json.dumps(event, ensure_ascii=False)}\n\n")
    return "text/event-stream", "".join(data).encode()
