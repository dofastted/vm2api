use super::*;

pub(super) fn extract_text(body: Option<&Value>) -> String {
    let Some(b) = body.filter(|b| b.is_object()) else {
        return String::new();
    };
    let mut parts = Vec::new();
    if let Some(Value::Array(blocks)) = b.get("content") {
        for blk in blocks {
            if !blk.is_object() {
                continue;
            }
            if blk.get("type") == Some(&json!("text")) && truthy(blk.get("text")) {
                parts.push(string(blk.get("text")));
            } else if blk.get("type") == Some(&json!("thinking")) && truthy(blk.get("thinking")) {
                parts.push(format!(
                    "[thinking] {}",
                    vm2_core::jscompat_local::utf16_prefix(&string(blk.get("thinking")), 200)
                ));
            }
        }
    }
    if !parts.is_empty() {
        return parts.join("\n");
    }
    if let Some(Value::String(s)) = b.get("output_text").filter(|v| truthy(Some(v))) {
        return s.clone();
    }
    let responses_text = extract_responses_text(b);
    if !responses_text.is_empty() {
        return responses_text;
    }
    if let Some(e @ Value::Object(_)) = b.get("error") {
        let bits: Vec<String> = ["message", "type", "code"]
            .iter()
            .filter_map(|k| {
                e.get(*k)
                    .filter(|v| truthy(Some(v)))
                    .map(|v| string(Some(v)))
            })
            .filter(|s| s != "Error")
            .collect();
        if !bits.is_empty() {
            return bits.join(" · ");
        }
        return vm2_core::jscompat_local::utf16_prefix(&e.to_string(), 800).to_owned();
    }
    if let Some(Value::String(s)) = b.get("message") {
        if !s.is_empty() && s != "Error" {
            return s.clone();
        }
    }
    vm2_core::jscompat_local::utf16_prefix(&b.to_string(), 800).to_owned()
}

fn has_word(hay: &str, words: &[&str]) -> bool {
    let l = hay.to_lowercase();
    words.iter().any(|w| l.contains(w))
}

pub(super) fn extract_error(
    status: u16,
    headers: &Map<String, Value>,
    body: Option<&Value>,
    wrap_hop: bool,
) -> Value {
    let err = body
        .and_then(|b| b.get("error"))
        .filter(|e| e.is_object())
        .cloned()
        .unwrap_or(json!({}));
    let h = |k: &str| headers.get(k).filter(|v| truthy(Some(v))).cloned();
    let retry = h("retry-after").or_else(|| h("anthropic-ratelimit-requests-reset"));
    let request_id = h("request-id")
        .or_else(|| h("x-request-id"))
        .or_else(|| err.get("request_id").filter(|v| truthy(Some(v))).cloned());
    let mut message = extract_text(body);
    if message.is_empty() {
        message = "upstream error".into();
    }
    let code = str_or_empty(err.get("code"));
    let blob = format!("{code}{message}");
    let lb = blob.to_lowercase();
    if !wrap_hop
        && (lb.contains("enoent")
            || lb.contains("bin_missing")
            || lb.contains("codex-kernel")
            || lb.contains("codex_kernel"))
    {
        message = "Codex 内核未就绪（GPT 实例使用独立 Codex kernel，不走 cli-hop）。".into();
    } else if wrap_hop
        && (lb.contains("glibc_2.38")
            || lb.contains("glibc_2.39")
            || lb.contains("glibc 2.36")
            || (lb.contains("ld-linux") && lb.contains("not found")))
    {
        message = "本地 cli-hop 内核未就绪：当前系统 Debian 12 / glibc 2.36 不兼容该内核版本；为避免触发 OAuth 额外计费未降级直连。".into();
    } else if wrap_hop
        && has_word(
            &blob,
            &[
                "rust_unavailable",
                "bin_missing",
                "kernel_binary",
                "kernel_start_failed",
                "kernel_health",
                "kernel.sock",
            ],
        )
    {
        message = "本地 cli-hop 内核未就绪，请检查实例运行状态或尝试「恢复服务」；为避免触发 OAuth 额外计费未降级直连。".into();
    } else if wrap_hop && has_word(&blob, &["no free slot", "slot_busy"]) {
        message =
            "实例本地并发已占满（非 Anthropic 上游故障），通常因前序中断会话尚未释放并发位所致。"
                .into();
    } else if wrap_hop
        && lb.contains("provider error:")
        && lb[lb.find("provider error:").unwrap()..].contains("connection error")
    {
        message =
            "实例本地内核连接失败（非 Anthropic 上游故障），已清理异常进程，可直接重试。".into();
    } else if status == 429
        && (message == "Error"
            || message.to_lowercase().contains("rate_limit")
            || message == "upstream error")
    {
        message = if wrap_hop {
            "上游返回 429 限流（OAuth 额外计费限制或当前模型额度耗尽）。"
        } else {
            "上游返回 429 限流。"
        }
        .into();
    }
    let slot_busy = has_word(&blob, &["no free slot", "slot_busy"]);
    let wrap_conn = (lb.contains("provider error:")
        && lb[lb.find("provider error:").unwrap()..].contains("connection error"))
        || lb.contains("wrap_connection_error");
    let ty = err
        .get("type")
        .filter(|v| truthy(Some(v)))
        .cloned()
        .unwrap_or_else(|| {
            json!(if status == 429 {
                "rate_limit_error"
            } else if slot_busy {
                "overloaded_error"
            } else if wrap_conn {
                "api_error"
            } else {
                "upstream_error"
            })
        });
    let cd = err
        .get("code")
        .filter(|v| truthy(Some(v)))
        .cloned()
        .unwrap_or_else(|| {
            json!(if status == 429 {
                "upstream_rate_limit"
            } else if slot_busy {
                "slot_busy"
            } else if wrap_conn {
                "wrap_connection_error"
            } else {
                "upstream_error"
            })
        });
    let mut out = Map::new();
    out.insert("type".into(), ty);
    out.insert("code".into(), cd);
    out.insert("message".into(), json!(message));
    if let Some(r) = retry {
        out.insert("retry_after".into(), r);
    }
    if let Some(r) = request_id {
        out.insert("request_id".into(), r);
    }
    if status != 0 {
        out.insert("status".into(), json!(status));
    }
    if truthy(err.get("message")) && string(err.get("message")) != message {
        out.insert(
            "upstream_message".into(),
            json!(vm2_core::jscompat_local::utf16_prefix(
                &string(err.get("message")),
                400
            )),
        );
    }
    Value::Object(out)
}

pub(super) fn consume(reply: &ChatReply) -> Consumed {
    let text_body = String::from_utf8_lossy(&reply.body).into_owned();
    let st = reply.status;
    if !(200..300).contains(&st) {
        let body = serde_json::from_str::<Value>(&text_body)
            .unwrap_or_else(|_| json!({ "error": { "message": "upstream error" } }));
        return Consumed {
            ok: false,
            status: st,
            headers: reply.headers.clone(),
            body,
            text: String::new(),
            usage: Value::Null,
            stop_reason: Value::Null,
            model: Value::Null,
            vm_id: Value::Null,
        };
    }
    let ct = reply.content_type.to_lowercase();
    if !ct.contains("text/event-stream") && !ct.contains("text/plain") {
        let body = serde_json::from_str::<Value>(&text_body).unwrap_or(Value::Null);
        let text: String = body
            .get("content")
            .and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .filter(|b| b.get("type") == Some(&json!("text")))
                    .map(|b| str_or_empty(b.get("text")))
                    .collect()
            })
            .unwrap_or_default();
        return Consumed {
            ok: true,
            status: st,
            headers: reply.headers.clone(),
            text,
            usage: body
                .get("usage")
                .filter(|v| truthy(Some(v)))
                .cloned()
                .unwrap_or(Value::Null),
            stop_reason: body
                .get("stop_reason")
                .filter(|v| truthy(Some(v)))
                .cloned()
                .unwrap_or(Value::Null),
            model: body
                .get("model")
                .filter(|v| truthy(Some(v)))
                .cloned()
                .unwrap_or(Value::Null),
            vm_id: path(Some(&body), &["kin", "vm_id"])
                .filter(|v| truthy(Some(v)))
                .cloned()
                .unwrap_or(Value::Null),
            body,
        };
    }
    let mut blocks: Vec<Value> = Vec::new();
    let mut usage: Option<Map<String, Value>> = None;
    let (mut stop_reason, mut stop_seq, mut model, mut msg_id, mut last_err) = (
        Value::Null,
        Value::Null,
        Value::Null,
        Value::Null,
        None::<Value>,
    );
    for line in text_body.split('\n') {
        let line = line.strip_suffix('\r').unwrap_or(line);
        let Some(raw) = line.strip_prefix("data:") else {
            continue;
        };
        let raw = raw.trim();
        if raw.is_empty() || raw == "[DONE]" {
            continue;
        }
        let Ok(ev) = serde_json::from_str::<Value>(raw) else {
            continue;
        };
        if !ev.is_object() {
            continue;
        }
        let ty = ev.get("type").and_then(Value::as_str).unwrap_or("");
        if ty == "message_start" {
            if let Some(m) = ev.get("message").filter(|v| truthy(Some(v))) {
                if truthy(m.get("id")) {
                    msg_id = m["id"].clone();
                }
                if let Some(Value::Object(u)) = m.get("usage") {
                    let mut cur = usage.take().unwrap_or_default();
                    cur.extend(u.clone());
                    usage = Some(cur);
                }
                if truthy(m.get("model")) {
                    model = m["model"].clone();
                }
            }
        }
        if ty == "message_delta" {
            if let Some(d) = ev.get("delta") {
                if truthy(d.get("stop_reason")) {
                    stop_reason = d["stop_reason"].clone();
                }
                if d.as_object()
                    .is_some_and(|m| m.contains_key("stop_sequence"))
                {
                    stop_seq = d["stop_sequence"].clone();
                }
            }
            if let Some(Value::Object(u)) = ev.get("usage") {
                let mut cur = usage.take().unwrap_or_default();
                cur.extend(u.clone());
                usage = Some(cur);
            }
        }
        let idx = number(ev.get("index"));
        let i = if idx.is_finite() && idx >= 0.0 {
            idx as usize
        } else {
            usize::MAX
        };
        if ty == "content_block_start" && truthy(ev.get("content_block")) && i != usize::MAX {
            if blocks.len() <= i {
                blocks.resize(i + 1, Value::Null);
            }
            blocks[i] = ev["content_block"].clone();
        } else if ty == "content_block_delta" && i != usize::MAX {
            if blocks.len() <= i {
                blocks.resize(i + 1, Value::Null);
            }
            let mut b = if blocks[i].is_object() {
                blocks[i].clone()
            } else {
                json!({})
            };
            let d = ev.get("delta").cloned().unwrap_or(json!({}));
            match d.get("type").and_then(Value::as_str) {
                Some("text_delta") => {
                    b["text"] = json!(format!(
                        "{}{}",
                        str_or_empty(b.get("text")),
                        str_or_empty(d.get("text"))
                    ))
                }
                Some("thinking_delta") => {
                    b["thinking"] = json!(format!(
                        "{}{}",
                        str_or_empty(b.get("thinking")),
                        str_or_empty(d.get("thinking"))
                    ))
                }
                Some("signature_delta") if truthy(d.get("signature")) => {
                    b["signature"] = d["signature"].clone()
                }
                _ => {}
            }
            blocks[i] = b;
        } else if ty == "error" {
            last_err = Some(
                ev.get("error")
                    .filter(|v| truthy(Some(v)))
                    .cloned()
                    .unwrap_or(ev.clone()),
            );
        }
    }
    let compact: Vec<Value> = blocks.into_iter().filter(|b| truthy(Some(b))).collect();
    let text: String = compact
        .iter()
        .filter(|b| b.get("type") == Some(&json!("text")))
        .map(|b| str_or_empty(b.get("text")))
        .collect();
    let usage_v = usage.map(Value::Object).unwrap_or(Value::Null);
    if let Some(e) = last_err {
        return Consumed {
            ok: false,
            status: st,
            headers: reply.headers.clone(),
            body: json!({ "error": e }),
            text,
            usage: usage_v,
            stop_reason,
            model,
            vm_id: Value::Null,
        };
    }
    Consumed {
        ok: true,
        status: st,
        headers: reply.headers.clone(),
        body: json!({ "id": msg_id, "type": "message", "role": "assistant", "model": model, "content": compact, "stop_reason": stop_reason, "stop_sequence": stop_seq, "usage": usage_v }),
        text,
        usage: usage_v,
        stop_reason,
        model,
        vm_id: Value::Null,
    }
}
