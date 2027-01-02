use super::*;

const CONSOLE_TIMEOUT: Duration = Duration::from_secs(60);
const MAX_MESSAGE_CHARS: usize = 16_000;

pub(super) fn pick_scheduled_endpoint(
    endpoints: &[ApiEndpointRecord],
    requested_model: &str,
) -> Result<(ApiEndpointRecord, ApiEndpointKeyRecord, String), ConsoleError> {
    let want = requested_model.trim();
    if want.is_empty() {
        return Err(ConsoleError::new(400, "model_required", "先填模型"));
    }
    let now_iso = CpRoutesState::now_iso();
    let mut matched_model = false;
    for ep in endpoints {
        if ep.disabled {
            continue;
        }
        let upstream_model = ep.models.iter().find_map(|m| {
            let aliased = if ep.prefix.is_empty() {
                m.alias.clone()
            } else {
                format!("{}{}", ep.prefix, m.alias)
            };
            if aliased.eq_ignore_ascii_case(want)
                || m.alias.eq_ignore_ascii_case(want)
                || m.name.eq_ignore_ascii_case(want)
            {
                Some(m.name.clone())
            } else {
                None
            }
        });
        let Some(upstream_model) = upstream_model else {
            continue;
        };
        matched_model = true;
        if let Some(k) = available_key(ep, &now_iso) {
            return Ok((ep.clone(), k.clone(), upstream_model));
        }
    }
    if matched_model {
        Err(ConsoleError::new(
            503,
            "api_pool_exhausted",
            "没有可用的 API 上游",
        ))
    } else {
        Err(ConsoleError::new(
            404,
            "model_not_found",
            "未找到匹配的 API 模型",
        ))
    }
}

fn extract_reply_text(body: &Value) -> String {
    if let Some(content) = body.get("content") {
        if let Some(s) = content.as_str() {
            if !s.is_empty() {
                return s.to_owned();
            }
        }
        if let Some(arr) = content.as_array() {
            let joined: String = arr
                .iter()
                .filter_map(|b| b.get("text").and_then(Value::as_str))
                .collect();
            if !joined.is_empty() {
                return joined;
            }
        }
    }
    if let Some(output) = body.get("output").and_then(Value::as_array) {
        let mut s = String::new();
        for item in output {
            if let Some(c) = item.get("content").and_then(Value::as_str) {
                s.push_str(c);
            } else if let Some(arr) = item.get("content").and_then(Value::as_array) {
                for b in arr {
                    if let Some(t) = b.get("text").and_then(Value::as_str) {
                        s.push_str(t);
                    }
                }
            }
        }
        if !s.is_empty() {
            return s;
        }
    }
    if let Some(cands) = body.get("candidates").and_then(Value::as_array) {
        let mut s = String::new();
        for c in cands {
            if let Some(parts) = c
                .get("content")
                .and_then(|co| co.get("parts"))
                .and_then(Value::as_array)
            {
                for p in parts {
                    if p.get("thought").and_then(Value::as_bool) == Some(true) {
                        continue;
                    }
                    if let Some(t) = p.get("text").and_then(Value::as_str) {
                        s.push_str(t);
                    }
                }
            }
        }
        if !s.is_empty() {
            return s;
        }
    }
    String::new()
}

pub(super) struct ConsoleReq {
    url: String,
    fallback_url: Option<String>,
    headers: reqwest::header::HeaderMap,
    body: Value,
    proxy_url: String,
    api_key: String,
    meta: Map<String, Value>,
}

pub(super) async fn send_console_request(req: ConsoleReq) -> Result<Value, ConsoleError> {
    let client = channel_http_client(&req.proxy_url, CONSOLE_TIMEOUT)
        .map_err(|e| ConsoleError::new(502, "api_kernel_transport", e))?;

    let send_one = |url: String| {
        let c = client.clone();
        let hdrs = req.headers.clone();
        let payload = req.body.clone();
        let meta = req.meta.clone();
        let api_key = req.api_key.clone();
        async move {
            let resp = c
                .post(&url)
                .headers(hdrs)
                .json(&payload)
                .send()
                .await
                .map_err(|e| {
                    ConsoleError::new(
                        502,
                        "api_kernel_transport",
                        e.to_string().chars().take(300).collect::<String>(),
                    )
                })?;
            let status = resp.status().as_u16();
            let raw_text = hide_key(resp.text().await.unwrap_or_default(), &api_key);
            let parsed = serde_json::from_str::<Value>(&raw_text).ok();
            let is_json = parsed
                .as_ref()
                .is_some_and(|v| v.is_object() || v.is_array());
            let body = if is_json {
                parsed.unwrap()
            } else {
                json!({ "raw": raw_text })
            };
            let ok = (200..300).contains(&status) && is_json;
            let err_msg = if ok {
                String::new()
            } else {
                body.get("error")
                    .and_then(|e| e.get("message"))
                    .or_else(|| body.get("message"))
                    .and_then(Value::as_str)
                    .map(str::to_owned)
                    .unwrap_or_else(|| {
                        if !is_json {
                            format!("上游返回非 JSON 响应（HTTP {status}）")
                        } else {
                            format!("上游返回 {status}")
                        }
                    })
                    .chars()
                    .take(500)
                    .collect()
            };
            let mut out = meta;
            out.insert("ok".into(), json!(ok));
            out.insert("status".into(), json!(status));
            out.insert("text".into(), json!(extract_reply_text(&body)));
            out.insert("error".into(), json!(err_msg));
            out.insert("body".into(), body);
            Ok::<Value, ConsoleError>(Value::Object(out))
        }
    };

    let primary = send_one(req.url).await?;
    let p_ok = primary.get("ok").and_then(Value::as_bool).unwrap_or(false);
    let p_status = primary.get("status").and_then(Value::as_u64).unwrap_or(502);
    let p_raw = primary
        .get("body")
        .and_then(|b| b.get("raw"))
        .and_then(Value::as_str)
        .is_some();
    if let Some(fb_url) = req.fallback_url {
        if !p_ok && (p_status == 404 || p_status == 405 || p_raw) {
            let fallback = send_one(fb_url).await?;
            if fallback.get("ok").and_then(Value::as_bool) == Some(true) {
                return Ok(fallback);
            }
            let f_status = fallback
                .get("status")
                .and_then(Value::as_u64)
                .unwrap_or(502);
            let f_raw = fallback
                .get("body")
                .and_then(|b| b.get("raw"))
                .and_then(Value::as_str)
                .is_some();
            if f_status == 404 || f_status == 405 || f_raw {
                let mut merged = primary;
                if let Some(o) = merged.as_object_mut() {
                    o.insert(
                        "error".into(),
                        json!(format!(
                            "原生 Gemini 端点（/v1beta 与 /v1）均未返回有效响应（HTTP {p_status} / {f_status}），请检查反代是否转发 /v1beta/ 或升级上游网关"
                        )),
                    );
                }
                return Ok(merged);
            }
            return Ok(fallback);
        }
    }
    Ok(primary)
}

#[allow(clippy::too_many_arguments)]
pub(super) fn build_console_request(
    scheduled: bool,
    model: &str,
    requested_model: &str,
    message: &str,
    max_tokens: i64,
    protocol: &str,
    api_key: &str,
    explicit_scheme: Option<&str>,
    base_url: &str,
    proxy_url: String,
    extra_headers: &Map<String, Value>,
    endpoint_id: Option<&str>,
    endpoint_name: Option<&str>,
    key_id: Option<&str>,
) -> Result<ConsoleReq, ConsoleError> {
    if model.is_empty() {
        return Err(ConsoleError::new(400, "model_required", "先填模型"));
    }
    if message.is_empty() {
        return Err(ConsoleError::new(400, "message_required", "先填消息"));
    }
    if message.chars().count() > MAX_MESSAGE_CHARS {
        return Err(ConsoleError::new(400, "message_too_long", "消息过长"));
    }
    if !(1..=8192).contains(&max_tokens) {
        return Err(ConsoleError::new(
            400,
            "invalid_max_tokens",
            "max_tokens 需要 1 到 8192 的整数",
        ));
    }
    if !matches!(protocol, "anthropic" | "openai" | "gemini") {
        return Err(ConsoleError::new(
            400,
            "invalid_protocol",
            "不支持的 API 协议",
        ));
    }
    if api_key.is_empty() {
        return Err(ConsoleError::new(400, "api_key_required", "先填 API key"));
    }
    let norm_scheme = normalize_auth_scheme(explicit_scheme);
    let scheme = match protocol {
        "openai" => "authorization_bearer",
        "gemini" => norm_scheme.unwrap_or("x_goog_api_key"),
        _ => {
            if norm_scheme == Some("authorization_bearer") {
                "authorization_bearer"
            } else {
                "x_api_key"
            }
        }
    };
    let trimmed_base = trim_base_url(if base_url.trim().is_empty() {
        match protocol {
            "openai" => OPENAI_OFFICIAL_URL,
            "gemini" => GEMINI_OFFICIAL_URL,
            _ => CLAUDE_OFFICIAL_URL,
        }
    } else {
        base_url
    });
    if !is_http_url(&trimmed_base) {
        return Err(ConsoleError::new(
            400,
            "invalid_base_url",
            "地址必须是 http 或 https",
        ));
    }

    let mut headers = build_upstream_auth_headers(protocol, api_key, extra_headers, Some(scheme));
    headers.insert(
        reqwest::header::CONTENT_TYPE,
        reqwest::header::HeaderValue::from_static("application/json"),
    );
    headers.insert(
        reqwest::header::ACCEPT,
        reqwest::header::HeaderValue::from_static("application/json"),
    );

    let clean_gem_model = model
        .trim()
        .strip_prefix("models/")
        .or_else(|| model.trim().strip_prefix("MODELS/"))
        .unwrap_or(model.trim());
    let enc_gem: String =
        url::form_urlencoded::byte_serialize(clean_gem_model.as_bytes()).collect();
    let (url, fallback_url, body) = match protocol {
        "openai" => (
            format!("{trimmed_base}/v1/responses"),
            None,
            json!({
                "model": model,
                "max_output_tokens": max_tokens,
                "input": message,
                "stream": false,
            }),
        ),
        "gemini" => (
            format!("{trimmed_base}/v1beta/models/{enc_gem}:generateContent"),
            Some(format!(
                "{trimmed_base}/v1/models/{enc_gem}:generateContent"
            )),
            json!({
                "contents": [{ "role": "user", "parts": [{ "text": message }] }],
                "generationConfig": { "maxOutputTokens": max_tokens },
            }),
        ),
        _ => (
            format!("{trimmed_base}/v1/messages?beta=true"),
            None,
            json!({
                "model": model,
                "max_tokens": max_tokens,
                "messages": [{ "role": "user", "content": message }],
            }),
        ),
    };

    let mut meta = Map::new();
    meta.insert(
        "mode".into(),
        json!(if scheduled { "scheduled" } else { "direct" }),
    );
    meta.insert("protocol".into(), json!(protocol));
    meta.insert("auth_scheme".into(), json!(scheme));
    meta.insert("endpoint_id".into(), json!(endpoint_id));
    meta.insert("endpoint_name".into(), json!(endpoint_name));
    meta.insert("key_id".into(), json!(key_id));
    meta.insert("requested_model".into(), json!(requested_model));
    meta.insert("upstream_model".into(), json!(model));
    meta.insert("proxy".into(), json!(!proxy_url.is_empty()));

    Ok(ConsoleReq {
        url,
        fallback_url,
        headers,
        body,
        proxy_url,
        api_key: api_key.to_owned(),
        meta,
    })
}
