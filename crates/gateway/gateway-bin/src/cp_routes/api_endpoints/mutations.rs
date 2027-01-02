use super::*;

pub(super) async fn create_endpoint(
    Extension(cp): Extension<Arc<CpRoutesState>>,
    delegated: Option<Extension<IntegrationDelegated>>,
    body: Body,
) -> Response {
    let body = read_json_body_or_empty(body, 1 << 20).await;
    let (channel_proxy_id, channel_proxy_url) =
        match key_proxy_from_body(&cp.vm2_store, &body).await {
            Ok((id, url)) => (id.unwrap_or_default(), url.unwrap_or_default()),
            Err(e) => return proxy_error_response(e),
        };
    let mut new_keys = Vec::new();
    for entry in body
        .get("api_key_entries")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        let api_key = entry
            .get("api_key")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("");
        if api_key.len() < 4 {
            return panel_json(
                StatusCode::BAD_REQUEST,
                &json!({ "ok": false, "error": { "message": "api_key too short", "code": "key_too_short" } }),
            );
        }
        let (proxy_id, proxy_url) = match key_proxy_from_body(&cp.vm2_store, entry).await {
            Ok((Some(id), Some(url))) => (id, url),
            Ok(_) => (channel_proxy_id.clone(), channel_proxy_url.clone()),
            Err(e) => return proxy_error_response(e),
        };
        new_keys.push(ApiEndpointKeyRecord {
            id: nid("ek_"),
            endpoint_id: String::new(),
            api_key: api_key.to_owned(),
            proxy_url,
            proxy_id,
            disabled: entry
                .get("disabled")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            cooldown_until: None,
            created_at: CpRoutesState::now_iso(),
        });
    }

    if let Some(rv) = body.get("risk_review_enabled") {
        if !rv.is_boolean() {
            return panel_json(
                StatusCode::BAD_REQUEST,
                &json!({ "ok": false, "error": { "message": "risk_review_enabled must be a boolean", "code": "invalid_risk_review" } }),
            );
        }
    }
    let body_policy = match body.get("body_policy") {
        None => "caller".to_owned(),
        Some(Value::String(s)) if s == "caller" || s == "persona" => s.clone(),
        _ => {
            return panel_json(
                StatusCode::BAD_REQUEST,
                &json!({ "ok": false, "error": { "message": "body_policy must be one of caller, persona", "code": "invalid_body_policy" } }),
            );
        }
    };

    let max_concurrency = match parse_max_concurrency(&body) {
        Ok(cap) => cap.unwrap_or(DEFAULT_MAX_CONCURRENCY as i32),
        Err(response) => return response,
    };

    let preset = match resolve_request_preset(&body, None, None, None) {
        Ok(preset) => preset,
        Err(response) => return response,
    };
    if !is_http_url(&preset.base_url) {
        return panel_json(
            StatusCode::BAD_REQUEST,
            &json!({ "ok": false, "error": { "message": "base_url must be http(s)", "code": "invalid_base_url" } }),
        );
    }

    let raw_headers = body
        .get("headers")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let scheme = body
        .get("auth_scheme")
        .or_else(|| body.get("authScheme"))
        .and_then(Value::as_str);
    let now_iso = CpRoutesState::now_iso();
    let ep_id = nid("ep_");
    let rec = ApiEndpointRecord {
        id: ep_id.clone(),
        name: preset.name,
        disabled: body
            .get("disabled")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        prefix: body
            .get("prefix")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("")
            .to_owned(),
        base_url: preset.base_url,
        headers: headers_with_auth_scheme(&raw_headers, scheme),
        disable_cooling: body
            .get("disable_cooling")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        priority: body.get("priority").and_then(Value::as_i64).unwrap_or(0) as i32,
        max_concurrency,
        kind: preset.kind,
        protocol: preset.protocol,
        risk_review_enabled: body
            .get("risk_review_enabled")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        body_policy,
        owner_user_id: body
            .get("owner_user_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned),
        created_at: now_iso.clone(),
        updated_at: now_iso.clone(),
        api_key_entries: Vec::new(),
        models: Vec::new(),
    };

    let repo = cp.vm2_store.api_endpoints();
    let supplier = match endpoint_supplier(&body, rec.owner_user_id.as_deref()) {
        Ok(change) => change,
        Err(response) => return response,
    };
    match repo.insert_endpoint(&rec).await {
        Ok(c) => {
            c.publish(cp.vm2_store.cache().as_ref());
        }
        Err(e) => {
            return panel_json(
                StatusCode::BAD_REQUEST,
                &json!({ "ok": false, "error": { "message": e.to_string(), "code": "create_failed" } }),
            );
        }
    }

    if let Some(models_arr) = body.get("models").and_then(Value::as_array) {
        if !models_arr.is_empty() {
            let parsed = parse_models_input(&ep_id, models_arr);
            if let Ok(c) = repo.replace_models(&ep_id, &parsed).await {
                c.publish(cp.vm2_store.cache().as_ref());
            }
        }
    }

    for mut key in new_keys {
        key.endpoint_id = ep_id.clone();
        match repo.insert_key(&key).await {
            Ok(c) => {
                c.publish(cp.vm2_store.cache().as_ref());
            }
            Err(e) => {
                return panel_json(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    &json!({ "ok": false, "error": { "message": e.to_string(), "code": "key_create_failed" } }),
                );
            }
        }
    }

    let hydrated = repo
        .get_hydrated(&ep_id)
        .await
        .ok()
        .flatten()
        .unwrap_or(rec);
    let saved_tag = save_endpoint_supplier(&cp.supplier_tags, &ep_id, supplier, &body);
    cp.notify_topology_resync(
        "api_endpoints_create",
        &["api_endpoints", "api_endpoint_keys", "api_endpoint_models"],
    );
    let reveal = delegated.is_none();
    panel_json(
        StatusCode::CREATED,
        &json!({ "ok": true, "item": attach_endpoint_supplier(public_endpoint_view(&hydrated, reveal), saved_tag) }),
    )
}

pub(super) async fn update_endpoint(
    Extension(cp): Extension<Arc<CpRoutesState>>,
    Extension(meta): Extension<RequestMeta>,
    body: Body,
) -> Response {
    let id = meta.path.rsplit('/').next().unwrap_or("").to_owned();
    let body = read_json_body_or_empty(body, 1 << 20).await;
    let (key_proxy_id, key_proxy_url) = match key_proxy_from_body(&cp.vm2_store, &body).await {
        Ok(v) => v,
        Err(e) => return proxy_error_response(e),
    };

    let repo = cp.vm2_store.api_endpoints();
    let Some(mut rec) = repo.get_hydrated(&id).await.ok().flatten() else {
        return panel_json(
            StatusCode::NOT_FOUND,
            &json!({ "ok": false, "error": { "message": "endpoint not found" } }),
        );
    };

    if let Some(name) = body.get("name").and_then(Value::as_str) {
        let t: String = name.trim().chars().take(80).collect();
        if !t.is_empty() {
            rec.name = t;
        }
    }
    if let Some(d) = body.get("disabled").and_then(Value::as_bool) {
        rec.disabled = d;
    }
    if let Some(rv) = body.get("risk_review_enabled") {
        let Some(b) = rv.as_bool() else {
            return panel_json(
                StatusCode::BAD_REQUEST,
                &json!({ "ok": false, "error": { "message": "risk_review_enabled must be a boolean", "code": "invalid_risk_review" } }),
            );
        };
        rec.risk_review_enabled = b;
    }
    if let Some(bp) = body.get("body_policy") {
        match bp.as_str() {
            Some("caller") | Some("persona") => rec.body_policy = bp.as_str().unwrap().to_owned(),
            _ => {
                return panel_json(
                    StatusCode::BAD_REQUEST,
                    &json!({ "ok": false, "error": { "message": "body_policy must be one of caller, persona", "code": "invalid_body_policy" } }),
                );
            }
        }
    }
    if let Some(pref) = body.get("prefix").and_then(Value::as_str) {
        rec.prefix = pref.trim().to_owned();
    }
    if body.get("kind").is_some()
        || body.get("protocol").is_some()
        || body.get("base_url").is_some()
    {
        let preset = match resolve_request_preset(
            &body,
            Some(&rec.kind),
            Some(&rec.protocol),
            Some(&rec.base_url),
        ) {
            Ok(preset) => preset,
            Err(response) => return response,
        };
        if !is_http_url(&preset.base_url) {
            return panel_json(
                StatusCode::BAD_REQUEST,
                &json!({ "ok": false, "error": { "message": "base_url must be http(s)", "code": "invalid_base_url" } }),
            );
        }
        rec.kind = preset.kind;
        rec.protocol = preset.protocol;
        rec.base_url = preset.base_url;
    }
    if let Some(hdrs) = body.get("headers").and_then(Value::as_object) {
        rec.headers = hdrs.clone();
    }
    if body.get("auth_scheme").is_some() || body.get("authScheme").is_some() {
        let s = body
            .get("auth_scheme")
            .or_else(|| body.get("authScheme"))
            .and_then(Value::as_str);
        rec.headers = headers_with_auth_scheme(&rec.headers, s);
    }
    if let Some(dc) = body.get("disable_cooling").and_then(Value::as_bool) {
        rec.disable_cooling = dc;
    }
    if let Some(p) = body.get("priority").and_then(Value::as_i64) {
        rec.priority = p as i32;
    }
    match parse_max_concurrency(&body) {
        Ok(Some(cap)) => rec.max_concurrency = cap,
        Ok(None) => {}
        Err(response) => return response,
    }
    if body
        .as_object()
        .is_some_and(|o| o.contains_key("owner_user_id"))
    {
        rec.owner_user_id = body
            .get("owner_user_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
    }
    rec.updated_at = CpRoutesState::now_iso();

    let supplier = match endpoint_supplier(&body, rec.owner_user_id.as_deref()) {
        Ok(change) => change,
        Err(response) => return response,
    };
    if let Err(e) = repo.update_endpoint(&rec).await {
        return panel_json(
            StatusCode::BAD_REQUEST,
            &json!({ "ok": false, "error": { "message": e.to_string() } }),
        );
    }

    if let Some(models_arr) = body.get("models").and_then(Value::as_array) {
        let parsed = parse_models_input(&id, models_arr);
        let _ = repo.replace_models(&id, &parsed).await;
    }
    if let Some(fetched) = body.get("fetched_models").and_then(Value::as_array) {
        if let Some(cur) = repo.get_hydrated(&id).await.ok().flatten() {
            let merged = merge_model_lists(&id, &cur.models, fetched);
            let _ = repo.replace_models(&id, &merged).await;
        }
    }

    let key_id = body
        .get("key_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("");
    let api_key = body
        .get("api_key")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("");
    if !key_id.is_empty() {
        let patch = ApiEndpointKeyPatch {
            api_key: (!api_key.is_empty()).then(|| api_key.to_owned()),
            proxy_url: key_proxy_url,
            proxy_id: key_proxy_id,
            disabled: None,
            cooldown_until: None,
        };
        let _ = repo.update_key(key_id, &patch).await;
    } else if api_key.len() >= 4 {
        let krec = ApiEndpointKeyRecord {
            id: nid("ek_"),
            endpoint_id: id.clone(),
            api_key: api_key.to_owned(),
            proxy_url: key_proxy_url.unwrap_or_default(),
            proxy_id: key_proxy_id.unwrap_or_default(),
            disabled: false,
            cooldown_until: None,
            created_at: CpRoutesState::now_iso(),
        };
        let _ = repo.insert_key(&krec).await;
    }

    let saved = repo.get_hydrated(&id).await.ok().flatten().unwrap_or(rec);
    let saved_tag = save_endpoint_supplier(&cp.supplier_tags, &id, supplier, &body);
    cp.notify_topology_resync(
        "api_endpoints_update",
        &["api_endpoints", "api_endpoint_keys", "api_endpoint_models"],
    );
    panel_json(
        StatusCode::OK,
        &json!({ "ok": true, "item": attach_endpoint_supplier(public_endpoint_view(&saved, false), saved_tag) }),
    )
}

pub(super) async fn delete_endpoint(
    Extension(cp): Extension<Arc<CpRoutesState>>,
    Extension(meta): Extension<RequestMeta>,
) -> Response {
    let id = meta.path.rsplit('/').next().unwrap_or("").to_owned();
    let repo = cp.vm2_store.api_endpoints();
    match repo.remove_endpoint(&id).await {
        Ok(c) if *c.value() => {
            c.publish(cp.vm2_store.cache().as_ref());
            let _ = cp.supplier_tags.remove("endpoint", &id);
            cp.notify_topology_resync(
                "api_endpoints_delete",
                &["api_endpoints", "api_endpoint_keys", "api_endpoint_models"],
            );
            panel_json(StatusCode::OK, &json!({ "ok": true, "deleted": id }))
        }
        Ok(_) => panel_json(
            StatusCode::NOT_FOUND,
            &json!({ "ok": false, "error": { "message": "endpoint not found" } }),
        ),
        Err(e) => panel_json(
            StatusCode::INTERNAL_SERVER_ERROR,
            &json!({ "ok": false, "error": { "message": e.to_string() } }),
        ),
    }
}

pub(super) async fn add_endpoint_key(
    Extension(cp): Extension<Arc<CpRoutesState>>,
    Extension(meta): Extension<RequestMeta>,
    delegated: Option<Extension<IntegrationDelegated>>,
    body: Body,
) -> Response {
    let id = meta.path.split('/').nth(4).unwrap_or("").to_owned();
    let body = read_json_body_or_empty(body, 8192).await;
    let repo = cp.vm2_store.api_endpoints();
    if repo.get_hydrated(&id).await.ok().flatten().is_none() {
        return panel_json(
            StatusCode::NOT_FOUND,
            &json!({ "ok": false, "error": { "message": "endpoint not found", "code": "endpoint_not_found" } }),
        );
    }
    let api_key = body
        .get("api_key")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("");
    if api_key.len() < 4 {
        return panel_json(
            StatusCode::BAD_REQUEST,
            &json!({ "ok": false, "error": { "message": "api_key too short", "code": "key_too_short" } }),
        );
    }
    let (proxy_id, proxy_url) = match key_proxy_from_body(&cp.vm2_store, &body).await {
        Ok(v) => v,
        Err(e) => return proxy_error_response(e),
    };
    let key_rec = ApiEndpointKeyRecord {
        id: nid("ek_"),
        endpoint_id: id.clone(),
        api_key: api_key.to_owned(),
        proxy_url: proxy_url.unwrap_or_default(),
        proxy_id: proxy_id.unwrap_or_default(),
        disabled: body
            .get("disabled")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        cooldown_until: None,
        created_at: CpRoutesState::now_iso(),
    };
    let inserted = match repo.insert_key(&key_rec).await {
        Ok(c) => {
            let val = c.value().clone();
            c.publish(cp.vm2_store.cache().as_ref());
            val
        }
        Err(e) => {
            return panel_json(
                StatusCode::BAD_REQUEST,
                &json!({ "ok": false, "error": { "message": e.to_string() } }),
            );
        }
    };
    cp.notify_topology_resync("api_endpoints_add_key", &["api_endpoint_keys"]);
    let reveal = delegated.is_none();
    let item = repo
        .get_hydrated(&id)
        .await
        .ok()
        .flatten()
        .and_then(|ep| {
            let view = public_endpoint_view(&ep, reveal);
            view.get("api_key_entries")
                .and_then(Value::as_array)
                .and_then(|arr| {
                    arr.iter()
                        .find(|k| k.get("id").and_then(Value::as_str) == Some(inserted.id.as_str()))
                        .cloned()
                })
        })
        .unwrap_or_else(|| json!(inserted));
    panel_json(StatusCode::CREATED, &json!({ "ok": true, "item": item }))
}

pub(super) async fn delete_endpoint_key(
    Extension(cp): Extension<Arc<CpRoutesState>>,
    Extension(meta): Extension<RequestMeta>,
) -> Response {
    let kid = meta.path.rsplit('/').next().unwrap_or("").to_owned();
    let repo = cp.vm2_store.api_endpoints();
    match repo.remove_key(&kid).await {
        Ok(c) if *c.value() => {
            c.publish(cp.vm2_store.cache().as_ref());
            cp.notify_topology_resync("api_endpoints_delete_key", &["api_endpoint_keys"]);
            panel_json(StatusCode::OK, &json!({ "ok": true, "deleted": kid }))
        }
        Ok(_) => panel_json(
            StatusCode::NOT_FOUND,
            &json!({ "ok": false, "error": { "message": "key not found" } }),
        ),
        Err(e) => panel_json(
            StatusCode::INTERNAL_SERVER_ERROR,
            &json!({ "ok": false, "error": { "message": e.to_string() } }),
        ),
    }
}

pub(super) async fn update_endpoint_key(
    Extension(cp): Extension<Arc<CpRoutesState>>,
    Extension(meta): Extension<RequestMeta>,
    body: Body,
) -> Response {
    let kid = meta.path.rsplit('/').next().unwrap_or("").to_owned();
    let body = read_json_body_or_empty(body, 8192).await;
    let obj = body.as_object();
    let (proxy_id, proxy_url) = match key_proxy_from_body(&cp.vm2_store, &body).await {
        Ok(v) => v,
        Err(e) => return proxy_error_response(e),
    };
    let patch = ApiEndpointKeyPatch {
        api_key: body
            .get("api_key")
            .and_then(Value::as_str)
            .map(str::to_owned),
        proxy_url,
        proxy_id,
        disabled: body.get("disabled").and_then(Value::as_bool),
        cooldown_until: if obj.is_some_and(|o| o.contains_key("cooldown_until")) {
            Some(
                body.get("cooldown_until")
                    .and_then(Value::as_str)
                    .map(str::to_owned),
            )
        } else {
            None
        },
    };
    let repo = cp.vm2_store.api_endpoints();
    let updated = match repo.update_key(&kid, &patch).await {
        Ok(c) => {
            let val = c.value().clone();
            c.publish(cp.vm2_store.cache().as_ref());
            val
        }
        Err(e) => {
            return panel_json(
                StatusCode::INTERNAL_SERVER_ERROR,
                &json!({ "ok": false, "error": { "message": e.to_string() } }),
            );
        }
    };
    let Some(krec) = updated else {
        return panel_json(
            StatusCode::NOT_FOUND,
            &json!({ "ok": false, "error": { "message": "key not found" } }),
        );
    };
    cp.notify_topology_resync("api_endpoints_update_key", &["api_endpoint_keys"]);
    let item = repo
        .get_hydrated(&krec.endpoint_id)
        .await
        .ok()
        .flatten()
        .and_then(|ep| {
            let view = public_endpoint_view(&ep, false);
            view.get("api_key_entries")
                .and_then(Value::as_array)
                .and_then(|arr| {
                    arr.iter()
                        .find(|k| k.get("id").and_then(Value::as_str) == Some(kid.as_str()))
                        .cloned()
                })
        })
        .unwrap_or(Value::Null);
    panel_json(StatusCode::OK, &json!({ "ok": true, "item": item }))
}
