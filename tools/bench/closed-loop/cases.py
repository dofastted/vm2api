import json


CLAUDE = "claude-sonnet-4-6"
GPT = "gpt-5.2"
GEMINI = "gemini-2.5-pro"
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
    "retry-veto": ("anthropic", False),
}


def key_id(case):
    return {"retry-veto": "veto", "claude-short": "direct", "codex-sse": "codex"}.get(case, CASES[case][0])


def request(case, tool):
    platform, stream = CASES[case]
    prompt = f"{case} 请返回三个片段🌱"
    if platform == "openai":
        return "/v1/responses", {"model": GPT, "input": prompt, "stream": stream}
    if platform == "gemini":
        action = "streamGenerateContent?alt=sse" if stream else "generateContent"
        return f"/v1beta/models/{GEMINI}:{action}", {"contents": [{"role": "user", "parts": [{"text": prompt}]}]}
    messages = [{"role": "user", "content": prompt}]
    body = {"model": CLAUDE, "messages": messages, "max_tokens": 256, "stream": stream}
    if case in ("claude-json", "claude-tool", "claude-resume", "claude-cache"):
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
    tool = case == "claude-tool"
    block = dict(TOOL, input={}) if tool else {"type": "text", "text": ""}
    yield {"type": "content_block_start", "index": 0, "content_block": block}
    parts = TEXT
    if case in ("unicode-sse", "unicode-json", "windows-json"):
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


def openai_events(case):
    response = {"id": "resp_lab_1", "object": "response", "status": "in_progress", "model": GPT, "output": []}
    yield {"type": "response.created", "response": response}
    item = {"id": "msg_1", "type": "message", "role": "assistant", "status": "in_progress", "content": []}
    yield {"type": "response.output_item.added", "item": item, "output_index": 0}
    index = {"output_index": 0, "content_index": 0, "item_id": "msg_1"}
    part = {"type": "output_text", "text": "", "annotations": []}
    yield {"type": "response.content_part.added", **index, "part": part}
    for text in TEXT:
        yield {"type": "response.output_text.delta", **index, "delta": text}
    text = "".join(TEXT)
    yield {"type": "response.output_text.done", **index, "text": text}
    part = dict(part, text=text)
    yield {"type": "response.content_part.done", **index, "part": part}
    item = dict(item, status="completed", content=[part])
    yield {"type": "response.output_item.done", "output_index": 0, "item": item}
    usage = {"input_tokens": 120, "output_tokens": 40, "total_tokens": 160}
    if case == "openai-cache":
        usage["input_tokens_details"] = {
            "cached_tokens": 40,
            "cache_write_tokens": 64,
            "cache_write_tokens_details": {"ttl_30m_tokens": 16, "ttl_12h_tokens": 48},
        }
    yield {"type": "response.completed", "response": dict(response, status="completed", output=[item], usage=usage)}


def gemini_events():
    for i, text in enumerate(TEXT):
        candidate = {"index": 0, "content": {"role": "model", "parts": [{"text": text}]}}
        result = {"candidates": [candidate], "modelVersion": GEMINI}
        if i == len(TEXT) - 1:
            candidate["finishReason"] = "STOP"
            result["usageMetadata"] = {"promptTokenCount": 120, "candidatesTokenCount": 40, "totalTokenCount": 160}
        yield result


def reply(case, outbound):
    platform = CASES[case][0]
    if platform == "openai":
        events = list(openai_events(case))
        if not outbound.get("stream"):
            return "application/json", json.dumps(events[-1]["response"]).encode()
    elif platform == "gemini":
        events = gemini_events()
    else:
        events = claude_events(case, outbound)
    data = []
    for event in events:
        if "type" in event:
            data.append(f"event: {event['type']}\n")
        data.append(f"data: {json.dumps(event, ensure_ascii=False)}\n\n")
    return "text/event-stream", "".join(data).encode()
