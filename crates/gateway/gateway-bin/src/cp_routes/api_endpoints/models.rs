use super::*;

const FETCH_MODELS_TIMEOUT: Duration = Duration::from_secs(30);

fn skip_openai_model(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    [
        "whisper",
        "tts-",
        "dall-e",
        "chatgpt-image",
        "gpt-image",
        "text-embedding",
        "text-moderation",
        "omni-moderation",
        "davinci",
        "babbage",
        "curie",
    ]
    .iter()
    .any(|prefix| lower.starts_with(prefix))
}

fn parse_upstream_models(payload: &Value, protocol: &str) -> Vec<Value> {
    let rows = payload
        .get("data")
        .and_then(Value::as_array)
        .or_else(|| payload.get("models").and_then(Value::as_array))
        .or_else(|| payload.as_array());
    let Some(rows) = rows else {
        return Vec::new();
    };
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for row in rows {
        if protocol == "gemini" {
            if let Some(methods) = row
                .get("supportedGenerationMethods")
                .and_then(Value::as_array)
            {
                let supported = methods.iter().any(|m| {
                    matches!(
                        m.as_str(),
                        Some("generateContent") | Some("streamGenerateContent")
                    )
                });
                if !supported {
                    continue;
                }
            }
        }
        let raw_name = match row {
            Value::String(s) => s.trim().to_owned(),
            Value::Object(o) => o
                .get("id")
                .or_else(|| o.get("name"))
                .and_then(Value::as_str)
                .map(str::trim)
                .unwrap_or("")
                .to_owned(),
            _ => String::new(),
        };
        let name = if protocol == "gemini" {
            raw_name
                .strip_prefix("models/")
                .or_else(|| raw_name.strip_prefix("MODELS/"))
                .unwrap_or(&raw_name)
                .to_owned()
        } else {
            raw_name
        };
        if name.is_empty() || (protocol == "openai" && skip_openai_model(&name)) {
            continue;
        }
        let key = name.to_ascii_lowercase();
        if !seen.insert(key) {
            continue;
        }
        let display_name = row
            .get("displayName")
            .or_else(|| row.get("display_name"))
            .or_else(|| row.get("id"))
            .and_then(Value::as_str)
            .unwrap_or(&name);
        out.push(json!({
            "name": name,
            "alias": name,
            "display_name": display_name,
        }));
    }
    out
}

pub(super) struct FetchModelsError {
    pub(super) status: u16,
    pub(super) code: String,
    pub(super) message: String,
}

pub(super) async fn fetch_upstream_models(
    preset: ResolvedPreset,
    api_key: &str,
    proxy_url: &str,
    headers: &Map<String, Value>,
    auth_scheme: Option<&str>,
) -> Result<Value, FetchModelsError> {
    let key = api_key.trim();
    if key.len() < 4 {
        return Err(FetchModelsError {
            status: 400,
            code: "key_required".into(),
            message: "需要上游 key 才能获取模型".into(),
        });
    }
    if !is_http_url(&preset.base_url) {
        return Err(FetchModelsError {
            status: 400,
            code: "invalid_base_url".into(),
            message: "base_url must be http(s)".into(),
        });
    }
    let client =
        channel_http_client(proxy_url, FETCH_MODELS_TIMEOUT).map_err(|e| FetchModelsError {
            status: 400,
            code: "invalid_proxy_url".into(),
            message: e,
        })?;
    let mut req_headers = build_upstream_auth_headers(&preset.protocol, key, headers, auth_scheme);
    req_headers.insert(
        reqwest::header::ACCEPT,
        reqwest::header::HeaderValue::from_static("application/json"),
    );

    let mut models = Vec::new();
    if preset.protocol == "gemini" {
        let mut page_token = String::new();
        let mut fallback_v1 = false;
        for page in 0..8 {
            let mut url = format!("{}/v1beta/models", preset.base_url);
            if !page_token.is_empty() {
                let enc: String =
                    url::form_urlencoded::byte_serialize(page_token.as_bytes()).collect();
                url.push_str(&format!("?pageToken={enc}"));
            }
            let resp = client
                .get(&url)
                .headers(req_headers.clone())
                .send()
                .await
                .map_err(|e| FetchModelsError {
                    status: 502,
                    code: "fetch_models_failed".into(),
                    message: e.to_string().chars().take(300).collect(),
                })?;
            let status = resp.status().as_u16();
            let text = hide_key(resp.text().await.unwrap_or_default(), key);
            let payload: Option<Value> = serde_json::from_str(&text).ok();
            let is_obj = payload.as_ref().is_some_and(Value::is_object);
            if page == 0 && (!is_obj || status == 404 || status == 405) {
                fallback_v1 = true;
                break;
            }
            if status >= 400 {
                let msg = payload
                    .as_ref()
                    .and_then(|p| {
                        p.get("error")
                            .and_then(|e| e.get("message"))
                            .or_else(|| p.get("message"))
                            .and_then(Value::as_str)
                    })
                    .map(str::to_owned)
                    .unwrap_or_else(|| format!("upstream {status}"));
                return Err(FetchModelsError {
                    status,
                    code: "fetch_models_failed".into(),
                    message: msg.chars().take(300).collect(),
                });
            }
            if let Some(ref p) = payload {
                models.extend(parse_upstream_models(p, "gemini"));
                if let Some(tok) = p
                    .get("nextPageToken")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                {
                    page_token = tok.to_owned();
                    continue;
                }
            }
            break;
        }
        if !fallback_v1 {
            return Ok(json!({
                "kind": preset.kind,
                "protocol": preset.protocol,
                "base_url": preset.base_url,
                "models": models,
            }));
        }
    }

    let mut after_id = String::new();
    for _ in 0..8 {
        let mut url = format!("{}/v1/models", preset.base_url);
        if !after_id.is_empty() {
            let enc: String = url::form_urlencoded::byte_serialize(after_id.as_bytes()).collect();
            url.push_str(&format!("?after_id={enc}"));
        }
        let resp = client
            .get(&url)
            .headers(req_headers.clone())
            .send()
            .await
            .map_err(|e| FetchModelsError {
                status: 502,
                code: "fetch_models_failed".into(),
                message: e.to_string().chars().take(300).collect(),
            })?;
        let status = resp.status().as_u16();
        let text = hide_key(resp.text().await.unwrap_or_default(), key);
        let payload: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
        if status >= 400 {
            let msg = payload
                .get("error")
                .and_then(|e| e.get("message"))
                .or_else(|| payload.get("message"))
                .and_then(Value::as_str)
                .map(str::to_owned)
                .unwrap_or_else(|| format!("upstream {status}"));
            return Err(FetchModelsError {
                status,
                code: "fetch_models_failed".into(),
                message: msg.chars().take(300).collect(),
            });
        }
        models.extend(parse_upstream_models(&payload, &preset.protocol));
        let has_more = payload
            .get("has_more")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let last_id = payload.get("last_id").and_then(Value::as_str).unwrap_or("");
        if !has_more || last_id.is_empty() || last_id == after_id {
            break;
        }
        after_id = last_id.to_owned();
    }

    Ok(json!({
        "kind": preset.kind,
        "protocol": preset.protocol,
        "base_url": preset.base_url,
        "models": models,
    }))
}

pub(super) async fn fetch_models_for_endpoint(
    Extension(cp): Extension<Arc<CpRoutesState>>,
    Extension(meta): Extension<RequestMeta>,
    body: Body,
) -> Response {
    let id = meta.path.split('/').nth(4).unwrap_or("").to_owned();
    let body = read_json_body_or_empty(body, 8192).await;
    let repo = cp.vm2_store.api_endpoints();
    let Some(ep) = repo.get_hydrated(&id).await.ok().flatten() else {
        return panel_json(
            StatusCode::NOT_FOUND,
            &json!({ "ok": false, "error": { "message": "endpoint not found" } }),
        );
    };
    let req_key_id = body.get("key_id").and_then(Value::as_str);
    let Some(key) = ep
        .api_key_entries
        .iter()
        .find(|k| !k.disabled && req_key_id.is_none_or(|want| k.id == want))
        .cloned()
    else {
        return panel_json(
            StatusCode::BAD_REQUEST,
            &json!({ "ok": false, "error": { "message": "需要上游 key 才能获取模型", "code": "key_required" } }),
        );
    };

    let proxy_url = match channel_proxy_url(&cp.vm2_store, &key.proxy_id, &key.proxy_url).await {
        Ok(url) => url,
        Err(e) => return proxy_error_response(e),
    };
    let fetched_res = match fetch_upstream_models(
        resolve_preset(Some(&ep.kind), Some(&ep.protocol), Some(&ep.base_url), None),
        &key.api_key,
        &proxy_url,
        &ep.headers,
        None,
    )
    .await
    {
        Ok(v) => v,
        Err(e) => {
            let status = if e.status > 0 && e.status < 600 {
                StatusCode::from_u16(e.status).unwrap_or(StatusCode::BAD_REQUEST)
            } else {
                StatusCode::BAD_REQUEST
            };
            return panel_json(
                status,
                &json!({ "ok": false, "error": { "message": e.message, "code": e.code } }),
            );
        }
    };
    let models = fetched_res
        .get("models")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let apply = body.get("apply").and_then(Value::as_bool) != Some(false);
    let saved = if apply {
        let Some(current) = repo.get_hydrated(&id).await.ok().flatten() else {
            return panel_json(
                StatusCode::NOT_FOUND,
                &json!({ "ok": false, "error": { "message": "endpoint not found" } }),
            );
        };
        let current_key = current
            .api_key_entries
            .iter()
            .find(|k| k.id == key.id && !k.disabled);
        let unchanged = current.base_url == ep.base_url
            && current.kind == ep.kind
            && current.protocol == ep.protocol
            && current.headers == ep.headers
            && current_key.is_some_and(|ck| {
                ck.api_key == key.api_key
                    && ck.proxy_id == key.proxy_id
                    && ck.proxy_url == key.proxy_url
            });
        if !unchanged {
            return panel_json(
                StatusCode::CONFLICT,
                &json!({ "ok": false, "error": { "message": "渠道配置已变更，请重新获取模型", "code": "endpoint_changed" } }),
            );
        }
        let merged = merge_model_lists(&id, &current.models, &models);
        if let Ok(c) = repo.replace_models(&id, &merged).await {
            c.publish(cp.vm2_store.cache().as_ref());
        }
        cp.notify_topology_resync("api_endpoints_fetch_models", &["api_endpoint_models"]);
        repo.get_hydrated(&id)
            .await
            .ok()
            .flatten()
            .unwrap_or(current)
    } else {
        ep
    };

    panel_json(
        StatusCode::OK,
        &json!({
            "ok": true,
            "fetched": models.len(),
            "item": public_endpoint_view(&saved, false),
            "models": models,
        }),
    )
}
