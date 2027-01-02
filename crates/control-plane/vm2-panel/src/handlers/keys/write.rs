use super::*;

fn parse_device_id_trust_input(v: Option<&Value>) -> Result<&'static str, KeyError> {
    match v {
        None | Some(Value::Null) => Ok("trusted"),
        Some(Value::String(s)) => {
            let t = s.trim();
            if t.is_empty() || t.eq_ignore_ascii_case("trusted") {
                Ok("trusted")
            } else if t.eq_ignore_ascii_case("untrusted") {
                Ok("untrusted")
            } else {
                Err(KeyError::new(
                    "invalid_device_id_trust",
                    "device_id_trust 只能是 trusted 或 untrusted",
                ))
            }
        }
        Some(_) => Err(KeyError::new(
            "invalid_device_id_trust",
            "device_id_trust 只能是 trusted 或 untrusted",
        )),
    }
}

fn category_text(v: Option<&Value>) -> String {
    if truthy(v) {
        js_trim(&js_string(v)).to_lowercase()
    } else {
        String::new()
    }
}

async fn validate_key_endpoint(
    data: &PanelData,
    value: Option<&Value>,
    allows_endpoint: bool,
    previous: Option<&str>,
) -> Result<Option<String>, KeyError> {
    if is_nullish(value) {
        return Ok(None);
    }
    let id = match value {
        Some(Value::String(s)) => js_trim(s).to_owned(),
        _ => String::new(),
    };
    if id.is_empty() || !allows_endpoint {
        return Err(KeyError::new(
            "invalid_api_endpoint_id",
            "请选择有效的 API 渠道",
        ));
    }
    if previous != Some(id.as_str()) {
        let ep = data
            .store
            .api_endpoints()
            .get_hydrated(&id)
            .await
            .map_err(store_err)?;
        if ep.is_none_or(|e| e.disabled) {
            return Err(KeyError::new(
                "api_endpoint_unavailable",
                "所选 API 渠道不存在或已停用",
            ));
        }
    }
    Ok(Some(id))
}

async fn api_endpoints_raw(data: &PanelData) -> Result<Vec<Value>, KeyError> {
    let rows = data
        .store
        .api_endpoints()
        .list_hydrated()
        .await
        .map_err(store_err)?;
    Ok(rows
        .into_iter()
        .filter_map(|ep| serde_json::to_value(ep).ok())
        .collect())
}

fn clamp_int(v: Option<&Value>, min: f64, max: f64, fallback: Value) -> Value {
    let n = to_number(v);
    if !n.is_finite() {
        return fallback;
    }
    num(n.floor().clamp(min, max))
}

fn num(n: f64) -> Value {
    if n.fract() == 0.0 && n.abs() < 9.0e15 {
        json!(n as i64)
    } else {
        json!(n)
    }
}

fn non_neg(v: Option<&Value>) -> Value {
    let n = to_number(v);
    let n = if n.is_nan() || n == 0.0 { 0.0 } else { n };
    num(n.max(0.0))
}

fn key_scope_vms(vms: &[Value], role: &str, user_id: Option<&str>) -> Vec<Value> {
    if role == "admin" || role == "super" {
        return vms.to_vec();
    }
    let Some(owner) = user_id.map(js_trim).filter(|s| !s.is_empty()) else {
        return Vec::new();
    };
    vms.iter()
        .filter(|vm| normalize_owner_id(get(vm, "owner_user_id")).as_deref() == Some(owner))
        .cloned()
        .collect()
}

pub(super) async fn rotate_key(
    State(state): State<PanelState>,
    Extension(auth): Extension<AuthContext>,
    Path(id): Path<String>,
) -> Response {
    let data = match data_of(&state) {
        Ok(d) => d,
        Err(e) => return e.into_response(),
    };
    let rec = match owned(data, &auth, &id).await {
        Ok(r) => r,
        Err(r) => return *r,
    };
    let repo = data.store.api_keys();
    let key = generate_api_key();
    let key_hash = hash_key(&hash_secret(&state.config.env), &key);
    let fail = |e: KeyError| key_failure(e, Some("rotate_failed"));
    match repo.get_by_hash(&key_hash).await {
        Ok(Some(_)) => return fail(KeyError::new("key_exists", "key already exists")),
        Ok(None) => {}
        Err(e) => return fail(store_err(e)),
    }
    let mut next = rec.clone();
    let o = next.as_object_mut().expect("record object");
    o.insert("key".into(), json!(format!("{HASH_MARKER}{key_hash}")));
    o.insert("key_hash".into(), json!(key_hash));
    o.insert("key_prefix".into(), json!(slice_start(&key, 10)));
    o.insert("key_suffix".into(), json!(slice_end(&key, 4)));
    o.insert(
        "key_secret".into(),
        json!(data.store.secret().maybe_encrypt(Some(&key))),
    );
    o.insert("updated_at".into(), json!(data.store.now_iso()));
    let Some(rec_t) = rec_from_json(&next) else {
        return crate::response::internal_error();
    };
    let stored = match repo.update_key_material(&rec_t).await {
        Ok(Some(s)) => s,
        Ok(None) => return not_found(),
        Err(e) => return fail(store_err(e)),
    };
    let mut out = rec_json(&stored);
    if let Some(o) = out.as_object_mut() {
        o.insert("key".into(), json!(key));
        o.insert("_plain_key".into(), json!(key));
    }
    json(
        StatusCode::OK,
        &json!({ "ok": true, "item": Value::Object(public_key_view(&out, true, data)) }),
    )
}

pub(super) async fn reset_quota(
    State(state): State<PanelState>,
    Extension(auth): Extension<AuthContext>,
    Path(id): Path<String>,
) -> Response {
    let data = match data_of(&state) {
        Ok(d) => d,
        Err(e) => return e.into_response(),
    };
    let rec = match owned(data, &auth, &id).await {
        Ok(r) => r,
        Err(r) => return *r,
    };
    match apply_update(data, &rec, &json!({ "reset_quota": true }), None).await {
        Ok(Some(updated)) => json(
            StatusCode::OK,
            &json!({ "ok": true, "item": Value::Object(public_key_view(&updated, false, data)) }),
        ),
        Ok(None) => not_found(),
        Err(e) => key_failure(e, None),
    }
}

fn prepare_key_write(
    state: &PanelState,
    data: &PanelData,
    auth: &AuthContext,
    existing: Option<&Value>,
    body: &mut Value,
    deleting: bool,
) -> Result<PanelData, KeyError> {
    let mut prepared = data.clone();
    if let Some(ext) = &state.extension
        && let Some(hook) = ext.prepare_key(
            crate::ext::KeyWriteContext {
                auth,
                existing,
                deleting,
            },
            body,
        )?
    {
        prepared.store = data.store.with_key_hook(hook);
    }
    Ok(prepared)
}

pub(super) async fn delete_key(
    State(state): State<PanelState>,
    Extension(auth): Extension<AuthContext>,
    Extension(meta): Extension<RequestMeta>,
    Path(id): Path<String>,
) -> Response {
    let data = match data_of(&state) {
        Ok(d) => d,
        Err(e) => return e.into_response(),
    };
    let current = match owned(data, &auth, &id).await {
        Ok(r) => r,
        Err(r) => return *r,
    };
    let data = match prepare_key_write(&state, data, &auth, Some(&current), &mut Value::Null, true)
    {
        Ok(d) => d,
        Err(e) => return key_failure(e, None),
    };
    let repo = data.store.api_keys();
    let deleted = if is_delegated(&auth) && current["key_mode"] == "image_only" {
        let (key, pools) = match repo.panel_keys(Some(&id)).await {
            Ok(mut keys) => match keys.pop() {
                Some(row) => row,
                None => return not_found(),
            },
            Err(_) => return key_failure(image::unavailable(), None),
        };
        let version = key.image_config_version(&pools);
        if let Err(e) = image::check_version(&state, &auth, &version, meta.headers.get("if-match"))
        {
            return key_failure(e, None);
        }
        repo.remove_with_version(&id, Some(&version)).await
    } else {
        repo.remove(&id).await
    };
    match deleted {
        Ok(true) => {}
        Ok(false) => return not_found(),
        Err(e @ vm2_store::StoreError::Rejected { .. }) => return key_failure(store_err(e), None),
        Err(_) => return crate::response::internal_error(),
    }
    if let Ok(c) = data
        .store
        .scheduler_pools()
        .delete_bindings_for_key(&id)
        .await
    {
        c.publish(data.store.cache().as_ref());
    }
    json(StatusCode::OK, &json!({ "ok": true, "deleted": id }))
}

pub(super) fn build_record(
    state: &PanelState,
    data: &PanelData,
    input: &Value,
) -> Result<(ApiKeyRecord, String), KeyError> {
    let name_in = get(input, "name");
    let name_raw = if truthy(name_in) {
        js_string(name_in)
    } else {
        "default".into()
    };
    let name = {
        let t = slice_start(js_trim(&name_raw), 100);
        if t.is_empty() {
            "default".to_owned()
        } else {
            t
        }
    };
    let key = match get(input, "key").filter(|v| truthy(Some(v))) {
        Some(k) => js_trim(&js_string(Some(k))).to_owned(),
        None => generate_api_key(),
    };
    if js_len(&key) < 16 {
        return Err(KeyError::new("key_too_short", "key too short"));
    }
    if !key
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
    {
        return Err(KeyError::new("key_invalid", "key has invalid characters"));
    }
    let key_hash = hash_key(&hash_secret(&state.config.env), &key);
    let tier = ks::normalize_multi_tier_key_config(input, false, None)?;
    let category = tier.category.clone();
    let mut scope_in = Map::new();
    scope_in.insert(
        "group_type".into(),
        get(input, "group_type").cloned().unwrap_or(Value::Null),
    );
    if let Some(v) = get(input, "allowed_vms") {
        scope_in.insert("allowed_vms".into(), v.clone());
    }
    scope_in.insert("category".into(), json!(category));
    scope_in.insert("permission_tier".into(), json!(tier.permission_tier));
    scope_in.insert("owner_id".into(), json!(tier.owner_id));
    if has_own(input, "vm_pool_id") {
        scope_in.insert(
            "vm_pool_id".into(),
            get(input, "vm_pool_id").cloned().unwrap_or(Value::Null),
        );
    }
    let scope = ks::normalize_key_scope(&Value::Object(scope_in), false, None, category == "api")?
        .unwrap_or(Scope {
            group_type: "all".into(),
            allowed_vms: Vec::new(),
            vm_pool_id: None,
        });
    let allowed_models = ks::normalize_key_allowed_models(get(input, "allowed_models"))?;
    let device_id_trust = parse_device_id_trust_input(get(input, "device_id_trust"))?;
    let expires_at = match get(input, "expires_at").filter(|v| truthy(Some(v))) {
        Some(v) => Some(to_iso(v)?),
        None => None,
    };
    let now = data.store.now_iso();
    let default_conc = get(input, "default_concurrency")
        .cloned()
        .unwrap_or(json!(20));
    let rec = json!({
        "id": format!("key_{}", hex::encode(crate::jscompat_local::random_bytes::<6>())),
        "name": name,
        "key": format!("{HASH_MARKER}{key_hash}"),
        "key_hash": key_hash,
        "key_prefix": slice_start(&key, 10),
        "key_suffix": slice_end(&key, 4),
        "key_secret": data.store.secret().maybe_encrypt(Some(&key)),
        "status": "active",
        "max_concurrency": clamp_int(get(input, "max_concurrency"), 0.0, 128.0, default_conc),
        "quota_requests": clamp_int(get(input, "quota_requests"), 0.0, 1e9, json!(0)),
        "quota_requests_used": 0,
        "quota": non_neg(get(input, "quota")),
        "quota_used": 0,
        "rate_limit_5h": non_neg(get(input, "rate_limit_5h")),
        "rate_limit_1d": non_neg(get(input, "rate_limit_1d")),
        "rate_limit_7d": non_neg(get(input, "rate_limit_7d")),
        "user_id": or_default(input, "user_id", Value::Null),
        "group_id": or_default(input, "group_id", json!(1)),
        "rpm": clamp_int(get(input, "rpm"), 0.0, 1e6, json!(0)),
        "expires_at": expires_at,
        "created_at": now,
        "updated_at": now,
        "last_used_at": null,
        "requests": 0,
        "tokens_in": 0,
        "tokens_out": 0,
        "category": category,
        "permission_tier": tier.permission_tier,
        "owner_id": tier.owner_id,
        "allowed_endpoints": json_text(&tier.allowed_endpoints),
        "allowed_gemini_envs": json_text(&tier.allowed_gemini_envs),
        "group_type": scope.group_type,
        "allowed_vms": json_text(&scope.allowed_vms),
        "vm_pool_id": scope.vm_pool_id,
        "api_endpoint_id": if category == "api" || category == "all" { or_default(input, "api_endpoint_id", Value::Null) } else { Value::Null },
        "allowed_models": json_text(&allowed_models),
        "device_id_trust": device_id_trust,
        "key_mode": "standard",
        "pool_binding_mode": "legacy_scope",
    });
    Ok((coerce_record(&rec)?, key))
}

async fn create_record(
    state: &PanelState,
    data: &PanelData,
    input: &Value,
    binding: Option<&PoolBinding>,
) -> Result<(ApiKeyRecord, String), KeyError> {
    let (mut rec_t, key) = build_record(state, data, input)?;
    let key_hash = rec_t
        .key_hash
        .as_deref()
        .ok_or_else(|| KeyError::plain("missing key hash"))?;
    let repo = data.store.api_keys();
    let (by_hash, by_key) = tokio::join!(repo.get_by_hash(key_hash), repo.get_by_key(&key));
    if by_hash.map_err(store_err)?.is_some() || by_key.map_err(store_err)?.is_some() {
        return Err(KeyError::new("key_exists", "key already exists"));
    }
    resources::apply(&mut rec_t, input, binding)?;
    let stored = repo
        .insert_with_bindings(&rec_t, binding.map(|b| b.allowed_pool_ids.as_slice()))
        .await
        .map_err(store_err)?
        .ok_or_else(|| KeyError::plain("insert returned no row"))?;
    Ok((stored, key))
}

fn coerce_record(v: &Value) -> Result<ApiKeyRecord, KeyError> {
    let int_text = |k: &str| -> Result<(), KeyError> {
        match get(v, k) {
            None | Some(Value::Null) | Some(Value::Number(_)) => Ok(()),
            Some(other) => {
                let s = js_string(Some(other));
                if s.trim().parse::<i64>().is_ok() {
                    Ok(())
                } else {
                    Err(KeyError {
                        code: Some("22P02".into()),
                        message: format!("invalid input syntax for type bigint: \"{s}\""),
                        status: None,
                    })
                }
            }
        }
    };
    int_text("group_id")?;
    let mut fixed = v.clone();
    if let Some(o) = fixed.as_object_mut() {
        if let Some(Value::String(s)) = o.get("group_id").cloned() {
            if let Ok(n) = s.trim().parse::<i64>() {
                o.insert("group_id".into(), json!(n));
            }
        }
        for k in ["max_concurrency", "rpm"] {
            if let Some(Value::Number(n)) = o.get(k).cloned() {
                if let Some(f) = n.as_f64() {
                    o.insert(k.into(), json!(f as i64));
                }
            }
        }
    }
    rec_from_json(&fixed).ok_or_else(|| KeyError::plain("invalid api key record"))
}

pub(super) async fn create_key(
    State(state): State<PanelState>,
    Extension(auth): Extension<AuthContext>,
    permissions: Option<Extension<crate::app::IntegrationPermissions>>,
    body: Body,
) -> Response {
    let data = match data_of(&state) {
        Ok(d) => d,
        Err(e) => return e.into_response(),
    };
    let scoped = scoped_data(data, permissions);
    let data = scoped.as_ref().unwrap_or(data);
    let mut body = match image::read_body(body).await {
        Ok(body) => body,
        Err(e) => return key_failure(e, None),
    };
    let prepared = match prepare_key_write(&state, data, &auth, None, &mut body, false) {
        Ok(d) => d,
        Err(e) => return key_failure(e, None),
    };
    let data = &prepared;
    if body["key_mode"] == "image_only" {
        return image::save(&state, data, &auth, body, None)
            .await
            .unwrap_or_else(|e| key_failure(e, None));
    }
    if let Err(e) = image::standard(&body) {
        return key_failure(e, None);
    }
    let ident = auth.identity();
    let admin = ident.role.as_str() == "admin";
    let gt = get(&body, "group_type");
    if !admin && ks::normalize_group_type(gt, Some("all")).as_deref() == Some("gemini") {
        return forbidden("gemini_key_forbidden", "只有管理员可以生成 Gemini 密钥");
    }
    let non_empty = |k: &str| {
        let v = get(&body, k);
        !is_nullish(v) && !js_trim(&js_string(v)).is_empty()
    };
    let has_admin_pool = non_empty("vm_pool_id")
        || non_empty("default_pool_id")
        || get(&body, "allowed_pool_ids")
            .and_then(Value::as_array)
            .is_some_and(|a| !a.is_empty())
        || get(&body, "pool_binding_mode") == Some(&json!("strict_pool"));
    if !admin && has_admin_pool {
        return forbidden("key_pool_forbidden", "只有管理员可以设置账号池");
    }
    let cat = category_text(get(&body, "category"));
    if !admin && (cat == "api" || cat == "all") {
        return forbidden("key_category_forbidden", "只有管理员可以创建 API 直连密钥");
    }
    let input = normalize_panel_api_key_input(&body, &auth, admin);
    if is_nullish(get(&input, "user_id")) && !is_master_req(&auth) {
        return forbidden("key_owner_required", "API key owner is required");
    }
    match create_inner(&state, data, &auth, admin, &body, &input).await {
        Ok(r) => r,
        Err(e) => key_failure(e, Some("create_failed")),
    }
}

fn legacy_scope_allowed_vms(body: &Value, strict: bool) -> Option<Value> {
    if strict {
        Some(json!([]))
    } else {
        get(body, "allowed_vms").cloned()
    }
}

fn restore_member_pool_binding(scope: &mut Scope, current: &Value) {
    if truthy(get(current, "vm_pool_id")) {
        scope.vm_pool_id = get(current, "vm_pool_id")
            .and_then(Value::as_str)
            .map(str::to_owned);
        scope.allowed_vms.clear();
    }
}

async fn create_inner(
    state: &PanelState,
    data: &PanelData,
    auth: &AuthContext,
    admin: bool,
    body: &Value,
    input: &Value,
) -> Result<Response, KeyError> {
    let (sched_ids, legacy_ids) = pool_exists_maps(data).await?;
    let sched_exists = |id: &str| sched_ids.iter().any(|p| p == id);
    let has_unified = has_own(body, "pool_binding_mode")
        || has_own(body, "default_pool_id")
        || has_own(body, "allowed_pool_ids");
    let mut prepared;
    let body = if !body["access_mode"].is_null() || !body["platforms"].is_null() {
        prepared = body.clone();
        resources::normalize(&mut prepared, admin, &Value::Null, &[], &sched_ids, false)?;
        &prepared
    } else {
        body
    };
    let binding: Option<PoolBinding> = if body["access_mode"].is_string() {
        Some(resources::binding(body)?)
    } else if admin && has_unified {
        ks::normalize_key_pool_binding_input(body, None, &[], false, &sched_exists)?
    } else {
        None
    };
    let user_id = get(input, "user_id").cloned().unwrap_or(Value::Null);
    let tier = if admin {
        let mut t_in = body.as_object().cloned().unwrap_or_default();
        t_in.insert("user_id".into(), user_id.clone());
        ks::normalize_multi_tier_key_config(&Value::Object(t_in), false, None)?
    } else {
        ks::TierConfig {
            permission_tier: "platform".into(),
            owner_id: None,
            category: "oauth".into(),
            allowed_endpoints: Vec::new(),
            allowed_gemini_envs: Vec::new(),
        }
    };
    let is_api = tier.category == "api";
    let allows_endpoint = tier.category == "api" || tier.category == "all";
    let req_gt = ks::normalize_group_type(get(body, "group_type"), Some("all"));
    let strict = binding
        .as_ref()
        .is_some_and(|b| b.pool_binding_mode == "strict_pool");
    let mut scope_in = Map::new();
    scope_in.insert(
        "group_type".into(),
        if strict && req_gt.as_deref() != Some("gemini") {
            json!("all")
        } else {
            get(body, "group_type").cloned().unwrap_or(Value::Null)
        },
    );
    if let Some(v) = legacy_scope_allowed_vms(body, strict) {
        scope_in.insert("allowed_vms".into(), v.clone());
    }
    scope_in.insert("category".into(), json!(tier.category));
    scope_in.insert("permission_tier".into(), json!(tier.permission_tier));
    scope_in.insert("owner_id".into(), json!(tier.owner_id));
    if admin {
        if let Some(b) = &binding {
            let pool = b.default_pool_id.clone().filter(|d| {
                body["access_mode"].is_null()
                    && req_gt.as_deref() != Some("gemini")
                    && ks::is_pool_id(d)
            });
            scope_in.insert("vm_pool_id".into(), json!(pool));
        } else if has_own(body, "vm_pool_id") {
            scope_in.insert(
                "vm_pool_id".into(),
                get(body, "vm_pool_id").cloned().unwrap_or(Value::Null),
            );
        }
    }
    let scope =
        ks::normalize_key_scope(&Value::Object(scope_in), false, None, is_api)?.unwrap_or(Scope {
            group_type: "all".into(),
            allowed_vms: Vec::new(),
            vm_pool_id: None,
        });
    let valid_endpoint_id =
        validate_key_endpoint(data, get(input, "api_endpoint_id"), allows_endpoint, None).await?;
    let vms = data.slots.list_views().await;
    if !is_api {
        if let Some(p) = &scope.vm_pool_id {
            if !sched_exists(p) && !legacy_ids.iter().any(|l| l == p) {
                return Err(KeyError::new("vm_pool_unknown", "账号池不存在"));
            }
        } else if binding
            .as_ref()
            .and_then(|b| b.default_pool_id.as_ref())
            .is_none()
        {
            let ident = auth.identity();
            let visible = key_scope_vms(&vms, ident.role.as_str(), auth.user_id.as_deref());
            ks::assert_vm_scope(&visible, &scope)?;
        }
    }
    let enforce = is_delegated(auth)
        || has_own(body, "permission_tier")
        || has_own(body, "owner_id")
        || !tier.allowed_endpoints.is_empty()
        || !tier.allowed_gemini_envs.is_empty()
        || valid_endpoint_id.is_some();
    if admin && enforce {
        let policy = ks::key_tier_policy_from_record(Some(&json!({
            "permission_tier": tier.permission_tier,
            "owner_id": tier.owner_id,
            "category": tier.category,
            "group_type": scope.group_type,
            "allowed_vms": scope.allowed_vms,
            "vm_pool_id": scope.vm_pool_id,
            "api_endpoint_id": valid_endpoint_id,
            "allowed_endpoints": tier.allowed_endpoints,
            "allowed_gemini_envs": tier.allowed_gemini_envs,
        })));
        let owner_scope = ks::owner_scope_from_api_key(
            policy.owner_id.as_deref(),
            Some(&user_id),
            &policy.permission_tier,
            auth.identity().role.as_str(),
        );
        let (endpoints, owners) =
            tokio::try_join!(api_endpoints_raw(data), gemini_owner_map(data))?;
        ks::assert_key_resource_ownership(
            &vms,
            &endpoints,
            &owners,
            &policy,
            binding.as_ref().and_then(|b| b.default_pool_id.as_deref()),
            binding
                .as_ref()
                .map(|b| b.allowed_pool_ids.as_slice())
                .unwrap_or(&[]),
            &owner_scope,
        )?;
    }
    let default_conc = data.effective_default_key_concurrency();
    let mut create_in = Map::new();
    create_in.insert(
        "name".into(),
        get(body, "name").cloned().unwrap_or(Value::Null),
    );
    let custom = get(body, "key")
        .filter(|v| truthy(Some(v)))
        .or_else(|| get(body, "custom_key").filter(|v| truthy(Some(v))));
    if let Some(k) = custom {
        create_in.insert("key".into(), k.clone());
    }
    create_in.insert("category".into(), json!(tier.category));
    create_in.insert("permission_tier".into(), json!(tier.permission_tier));
    create_in.insert("owner_id".into(), json!(tier.owner_id));
    create_in.insert("api_endpoint_id".into(), json!(valid_endpoint_id));
    create_in.insert("allowed_endpoints".into(), json!(tier.allowed_endpoints));
    create_in.insert(
        "allowed_gemini_envs".into(),
        json!(tier.allowed_gemini_envs),
    );
    create_in.insert("user_id".into(), user_id);
    create_in.insert(
        "group_id".into(),
        get(input, "group_id").cloned().unwrap_or(Value::Null),
    );
    create_in.insert("group_type".into(), json!(scope.group_type));
    create_in.insert("allowed_vms".into(), json!(scope.allowed_vms));
    create_in.insert("vm_pool_id".into(), json!(scope.vm_pool_id));
    if let Some(m) = get(body, "allowed_models") {
        create_in.insert("allowed_models".into(), m.clone());
    }
    if let Some(t) = get(body, "device_id_trust") {
        create_in.insert("device_id_trust".into(), t.clone());
    }
    create_in.insert(
        "max_concurrency".into(),
        match get(body, "max_concurrency") {
            None | Some(Value::Null) => num(default_conc),
            Some(v) => v.clone(),
        },
    );
    create_in.insert("default_concurrency".into(), num(default_conc));
    for k in ["quota_requests", "quota"] {
        if let Some(v) = get(input, k) {
            create_in.insert(k.into(), v.clone());
        }
    }
    for k in ["rate_limit_5h", "rate_limit_1d", "rate_limit_7d"] {
        if let Some(v) = get(body, k) {
            create_in.insert(k.into(), v.clone());
        }
    }
    let rpm = match get(body, "rpm") {
        None | Some(Value::Null) => get(body, "rate_limit_rpm").cloned(),
        Some(v) => Some(v.clone()),
    };
    if let Some(v) = rpm {
        create_in.insert("rpm".into(), v);
    }
    let expires = if truthy(get(body, "expires_at")) {
        get(body, "expires_at").cloned()
    } else if truthy(get(body, "expires_in_days")) {
        let days = to_number(get(body, "expires_in_days"));
        let ms = data.store.now_ms() as f64 + days * 86_400_000.0;
        if !ms.is_finite() {
            return Err(KeyError::plain("Invalid time value"));
        }
        Some(json!(
            vm2_store::jscompat_local::try_iso_from_ms(ms as i64)
                .ok_or_else(|| KeyError::plain("Invalid time value"))?
        ))
    } else {
        None
    };
    if let Some(e) = expires {
        create_in.insert("expires_at".into(), e);
    }
    if body["access_mode"].is_string() {
        create_in.insert("access_mode".into(), body["access_mode"].clone());
        create_in.insert("platforms".into(), body["platforms"].clone());
    }
    let binding = binding.or_else(|| {
        scope
            .vm_pool_id
            .filter(|p| admin && scope.group_type != "gemini" && sched_exists(p))
            .map(|p| resources::legacy_binding(Some(p), "legacy_scope"))
    });
    let (latest, plain) =
        create_record(state, data, &Value::Object(create_in), binding.as_ref()).await?;
    data.key_list_cache.clear();
    let mut latest_json = rec_json(&latest);
    if let Some(o) = latest_json.as_object_mut() {
        o.insert("_plain_key".into(), json!(plain));
    }
    let view = public_key_view(&latest_json, true, data);
    let raw = HashMap::from([(latest.id.clone(), rec_json(&latest))]);
    let item = enrich_with_pools(data, vec![view], &raw)
        .await
        .into_iter()
        .next()
        .map(Value::Object)
        .unwrap_or(Value::Null);
    Ok(json(
        StatusCode::CREATED,
        &json!({
            "ok": true,
            "item": item,
            "note": "plaintext stays recoverable via POST /api/panel/api-keys/:id/reveal",
        }),
    ))
}

async fn gemini_owner_map(data: &PanelData) -> Result<BTreeMap<String, String>, KeyError> {
    data.store
        .gemini_owners()
        .owner_map()
        .await
        .map_err(store_err)
}

async fn apply_update(
    data: &PanelData,
    current: &Value,
    patch: &Value,
    binding: Option<&PoolBinding>,
) -> Result<Option<Value>, KeyError> {
    let mut rec = current.as_object().cloned().unwrap_or_default();
    let p = |k: &str| get(patch, k);
    let set = |rec: &mut Map<String, Value>, k: &str, v: Value| {
        rec.insert(k.into(), v);
    };
    if !is_nullish(p("name")) {
        let t = slice_start(js_trim(&js_string(p("name"))), 100);
        if !t.is_empty() {
            set(&mut rec, "name", json!(t));
        }
    }
    if !is_nullish(p("status")) {
        let st = js_string(p("status")).to_lowercase();
        if st != "active" && st != "disabled" {
            return Err(KeyError::new("invalid_status", "invalid status"));
        }
        set(&mut rec, "status", json!(st));
    }
    let cur = |rec: &Map<String, Value>, k: &str| rec.get(k).cloned().unwrap_or(Value::Null);
    if !is_nullish(p("max_concurrency")) {
        let fb = cur(&rec, "max_concurrency");
        set(
            &mut rec,
            "max_concurrency",
            clamp_int(p("max_concurrency"), 0.0, 128.0, fb),
        );
    }
    if !is_nullish(p("quota_requests")) {
        let fb = cur(&rec, "quota_requests");
        set(
            &mut rec,
            "quota_requests",
            clamp_int(p("quota_requests"), 0.0, 1e9, fb),
        );
    }
    for k in ["quota", "rate_limit_5h", "rate_limit_1d", "rate_limit_7d"] {
        if !is_nullish(p(k)) {
            set(&mut rec, k, non_neg(p(k)));
        }
    }
    if !is_nullish(p("group_id")) {
        let n = to_number(p("group_id"));
        set(
            &mut rec,
            "group_id",
            if n.is_nan() || n == 0.0 {
                json!(1)
            } else {
                num(n)
            },
        );
    }
    if !is_nullish(p("user_id")) {
        set(
            &mut rec,
            "user_id",
            p("user_id").cloned().unwrap_or(Value::Null),
        );
    }
    if !is_nullish(p("rpm")) {
        let fb = cur(&rec, "rpm");
        set(&mut rec, "rpm", clamp_int(p("rpm"), 0.0, 1e6, fb));
    }
    match p("expires_at") {
        Some(Value::Null) => set(&mut rec, "expires_at", Value::Null),
        None => {}
        Some(v) => {
            let iso = to_iso(v)?;
            set(&mut rec, "expires_at", json!(iso));
        }
    }
    if current["key_mode"] == "image_only" {
        let record = coerce_record(&Value::Object(rec))?;
        let updated = data
            .store
            .api_keys()
            .update_metadata(&record, p("reset_quota") == Some(&Value::Bool(true)))
            .await
            .map_err(store_err)?;
        return Ok(updated.as_ref().map(rec_json));
    }
    let current_v = Value::Object(rec.clone());
    let tier = ks::normalize_multi_tier_key_config(patch, true, Some(&current_v))?;
    set(&mut rec, "category", json!(tier.category));
    set(&mut rec, "permission_tier", json!(tier.permission_tier));
    set(&mut rec, "owner_id", json!(tier.owner_id));
    set(
        &mut rec,
        "allowed_endpoints",
        json!(json_text(&tier.allowed_endpoints)),
    );
    set(
        &mut rec,
        "allowed_gemini_envs",
        json!(json_text(&tier.allowed_gemini_envs)),
    );
    if tier.category != "api" && tier.category != "all" {
        set(&mut rec, "api_endpoint_id", Value::Null);
    } else if has_own(patch, "api_endpoint_id") {
        set(
            &mut rec,
            "api_endpoint_id",
            p("api_endpoint_id").cloned().unwrap_or(Value::Null),
        );
    }
    let mut scope_in = patch.as_object().cloned().unwrap_or_default();
    scope_in.insert("category".into(), json!(tier.category));
    scope_in.insert("permission_tier".into(), json!(tier.permission_tier));
    scope_in.insert("owner_id".into(), json!(tier.owner_id));
    let current_v = Value::Object(rec.clone());
    if let Some(scope) = ks::normalize_key_scope(
        &Value::Object(scope_in),
        true,
        Some(&current_v),
        tier.category == "api",
    )? {
        set(&mut rec, "group_type", json!(scope.group_type));
        set(
            &mut rec,
            "allowed_vms",
            json!(json_text(&scope.allowed_vms)),
        );
        set(&mut rec, "vm_pool_id", json!(scope.vm_pool_id));
    }
    if has_own(patch, "allowed_models") {
        let m = ks::normalize_key_allowed_models(p("allowed_models"))?;
        set(&mut rec, "allowed_models", json!(json_text(&m)));
    }
    if has_own(patch, "device_id_trust") {
        let trust = parse_device_id_trust_input(p("device_id_trust"))?;
        set(&mut rec, "device_id_trust", json!(trust));
    }
    set(&mut rec, "updated_at", json!(data.store.now_iso()));
    let reset_quota = p("reset_quota") == Some(&Value::Bool(true));
    let mut rec_t = coerce_record(&Value::Object(rec))?;
    if patch["access_mode"].is_string()
        && !rec_t.key.starts_with(HASH_MARKER)
        && rec_t.key_secret.is_none()
    {
        rec_t.key_secret = data.store.secret().maybe_encrypt(Some(&rec_t.key));
    }
    resources::apply(&mut rec_t, patch, binding)?;
    let expected = coerce_record(current)?;
    let updated = data
        .store
        .api_keys()
        .update_with_bindings(
            &rec_t,
            reset_quota,
            binding.map(|b| b.allowed_pool_ids.as_slice()),
            Some(&expected),
        )
        .await
        .map_err(store_err)?;
    Ok(updated.as_ref().map(rec_json))
}

fn scoped_data(
    data: &PanelData,
    permissions: Option<Extension<crate::app::IntegrationPermissions>>,
) -> Option<PanelData> {
    let guard = permissions?.0.key_scope_guard?;
    Some(PanelData {
        store: data.store.with_key_scope_guard(guard),
        ..data.clone()
    })
}

pub(super) async fn update_key(
    State(state): State<PanelState>,
    Extension(auth): Extension<AuthContext>,
    Extension(meta): Extension<RequestMeta>,
    permissions: Option<Extension<crate::app::IntegrationPermissions>>,
    Path(id): Path<String>,
    body: Body,
) -> Response {
    let data = match data_of(&state) {
        Ok(d) => d,
        Err(e) => return e.into_response(),
    };
    let scoped = scoped_data(data, permissions);
    let data = scoped.as_ref().unwrap_or(data);
    // Derive the PATCH exclusively from one row + bindings snapshot. Bind both this read and
    // the dispatcher's earlier approval to the locked preimage, including for global editors.
    let mut snapshot_data;
    let (data, current, bound) = if is_delegated(&auth) {
        let (key, ids) = match data.store.api_keys().panel_keys(Some(&id)).await {
            Ok(mut rows) => match rows.pop() {
                Some(row) => row,
                None => return not_found(),
            },
            Err(_) => return crate::response::internal_error(),
        };
        let current = rec_json(&key);
        if !panel_owns_key(&auth, &current) {
            return not_found();
        }
        snapshot_data = data.clone();
        snapshot_data.store = data.store.with_key_edit_snapshot(key, ids.clone());
        (&snapshot_data, current, ids)
    } else {
        // Read before the row, so that a later change to either is noticed under the lock.
        let pools = data.store.scheduler_pools().list_bindings_by_key(&id).await;
        let Ok(pools) = pools else {
            return crate::response::internal_error();
        };
        let current = match owned(data, &auth, &id).await {
            Ok(r) => r,
            Err(r) => return *r,
        };
        let ids = pools.into_iter().map(|b| b.pool_id).collect();
        (data, current, ids)
    };
    let mut body = match image::read_body(body).await {
        Ok(body) => body,
        Err(e) => return key_failure(e, None),
    };
    let prepared = match prepare_key_write(&state, data, &auth, Some(&current), &mut body, false) {
        Ok(d) => d,
        Err(e) => return key_failure(e, None),
    };
    let data = &prepared;
    if body
        .get("key_mode")
        .is_some_and(|mode| mode != &current["key_mode"])
    {
        return key_failure(
            KeyError::new("key_mode_reissue_required", "密钥用途不可修改，请另行签发")
                .with_status(409),
            None,
        );
    }
    if current["key_mode"] == "image_only" {
        // Legacy quota-only USD PATCH cannot alter model or price policy.
        if !is_delegated(&auth)
            && body.as_object().is_some_and(|map| map.len() == 1)
            && body["quota"].as_f64().is_some_and(|v| v >= 0.)
            && meta.headers.get("if-match").is_none()
        {
            return match apply_update(data, &current, &body, None).await {
                Ok(Some(updated)) => {
                    data.key_list_cache.clear();
                    json(
                        StatusCode::OK,
                        &json!({"ok":true,"item":public_key_view(&updated,false,data)}),
                    )
                }
                Ok(None) => not_found(),
                Err(e) => key_failure(e, None),
            };
        }
        return image::save(
            &state,
            data,
            &auth,
            body,
            Some((&id, meta.headers.get("if-match"))),
        )
        .await
        .unwrap_or_else(|e| key_failure(e, None));
    }
    if let Err(e) = image::standard(&body) {
        return key_failure(e, None);
    }
    let ident = auth.identity();
    let admin = ident.role.as_str() == "admin";
    if !admin
        && (ks::normalize_group_type(get(&body, "group_type"), Some("all")).as_deref()
            == Some("gemini")
            || get(&current, "group_type") == Some(&json!("gemini")))
    {
        return forbidden("gemini_key_forbidden", "只有管理员可以修改 Gemini 密钥");
    }
    let non_empty = |k: &str| {
        let v = get(&body, k);
        !is_nullish(v) && !js_trim(&js_string(v)).is_empty()
    };
    let touches_binding = has_own(&body, "pool_binding_mode")
        || has_own(&body, "default_pool_id")
        || has_own(&body, "allowed_pool_ids");
    let has_admin_pool = non_empty("vm_pool_id")
        || non_empty("default_pool_id")
        || get(&body, "allowed_pool_ids")
            .and_then(Value::as_array)
            .is_some_and(|a| !a.is_empty())
        || get(&body, "pool_binding_mode") == Some(&json!("strict_pool"))
        || (get(&current, "pool_binding_mode") == Some(&json!("strict_pool")) && touches_binding);
    if !admin && has_admin_pool {
        return forbidden("key_pool_forbidden", "只有管理员可以设置账号池");
    }
    let cat = category_text(get(&body, "category"));
    if !admin && (cat == "api" || cat == "all") {
        return forbidden("key_category_forbidden", "只有管理员可以创建 API 直连密钥");
    }
    match update_inner(data, &auth, admin, &id, &current, &body, bound).await {
        Ok(r) => r,
        Err(e) => key_failure(e, None),
    }
}

async fn update_inner(
    data: &PanelData,
    auth: &AuthContext,
    admin: bool,
    id: &str,
    current: &Value,
    body: &Value,
    bound: Vec<String>,
) -> Result<Response, KeyError> {
    let (sched_ids, legacy_ids) = pool_exists_maps(data).await?;
    let sched_exists = |pid: &str| sched_ids.iter().any(|p| p == pid);
    let touches_binding = has_own(body, "pool_binding_mode")
        || has_own(body, "default_pool_id")
        || has_own(body, "allowed_pool_ids");
    let mut prepared;
    let resource_edit = !body["access_mode"].is_null()
        || !body["platforms"].is_null()
        || current["access_mode"].is_string();
    let touches_scope = touches_binding
        || [
            "access_mode",
            "platforms",
            "group_type",
            "allowed_vms",
            "vm_pool_id",
            "category",
            "api_endpoint_id",
            "owner_id",
            "permission_tier",
            "allowed_endpoints",
            "allowed_gemini_envs",
        ]
        .iter()
        .any(|key| has_own(body, key));
    let body = if resource_edit && touches_scope {
        prepared = body.clone();
        resources::normalize(&mut prepared, admin, current, &bound, &sched_ids, false)?;
        &prepared
    } else {
        body
    };
    let binding = if resource_edit {
        (touches_binding || current["access_mode"].is_null())
            .then(|| resources::binding(body))
            .transpose()?
    } else if admin && touches_binding {
        ks::normalize_key_pool_binding_input(body, Some(current), &bound, true, &sched_exists)?
    } else {
        None
    };
    let mut input = normalize_panel_api_key_input(body, auth, admin);
    if resource_edit {
        input["user_id"] = current["user_id"].clone();
    }
    let tier = if admin {
        let mut t_in = body.as_object().cloned().unwrap_or_default();
        t_in.insert(
            "user_id".into(),
            get(current, "user_id").cloned().unwrap_or(Value::Null),
        );
        Some(ks::normalize_multi_tier_key_config(
            &Value::Object(t_in),
            true,
            Some(current),
        )?)
    } else {
        None
    };
    let effective_category = match &tier {
        Some(t) => t.category.clone(),
        None => match get(body, "category") {
            None | Some(Value::Null) => js_string(get(current, "category")),
            v => js_string(v),
        },
    };
    let eff_cat = js_trim(&effective_category).to_lowercase();
    let is_api = eff_cat == "api";
    let allows_endpoint = eff_cat == "api" || eff_cat == "all";
    if has_own(&input, "api_endpoint_id") {
        let prev = get(current, "api_endpoint_id")
            .and_then(Value::as_str)
            .map(js_trim)
            .filter(|s| !s.is_empty());
        let validated =
            validate_key_endpoint(data, get(&input, "api_endpoint_id"), allows_endpoint, prev)
                .await?;
        if let Some(o) = input.as_object_mut() {
            o.insert("api_endpoint_id".into(), json!(validated));
        }
    }
    let req_gt = ks::normalize_group_type(
        match get(body, "group_type") {
            None | Some(Value::Null) => get(current, "group_type"),
            v => v,
        },
        Some("all"),
    );
    let strict = binding
        .as_ref()
        .is_some_and(|b| b.pool_binding_mode == "strict_pool");
    let mut scope_in = Map::new();
    scope_in.insert(
        "group_type".into(),
        if strict && req_gt.as_deref() != Some("gemini") {
            json!("all")
        } else {
            get(body, "group_type").cloned().unwrap_or(Value::Null)
        },
    );
    if let Some(v) = legacy_scope_allowed_vms(body, strict) {
        scope_in.insert("allowed_vms".into(), v.clone());
    }
    scope_in.insert(
        "category".into(),
        json!(if effective_category.is_empty() {
            "oauth".to_owned()
        } else {
            effective_category.clone()
        }),
    );
    if let Some(t) = &tier {
        scope_in.insert("permission_tier".into(), json!(t.permission_tier));
        scope_in.insert("owner_id".into(), json!(t.owner_id));
    }
    if admin {
        if let Some(b) = &binding {
            let pool = b.default_pool_id.clone().filter(|d| {
                body["access_mode"].is_null()
                    && req_gt.as_deref() != Some("gemini")
                    && ks::is_pool_id(d)
            });
            scope_in.insert("vm_pool_id".into(), json!(pool));
        } else if has_own(body, "vm_pool_id") {
            scope_in.insert(
                "vm_pool_id".into(),
                get(body, "vm_pool_id").cloned().unwrap_or(Value::Null),
            );
        }
    }
    let scope = ks::normalize_key_scope(&Value::Object(scope_in), true, Some(current), is_api)?;
    let vms = data.slots.list_views().await;
    let mut scope = scope;
    if let Some(sc) = scope.as_mut() {
        if !admin {
            restore_member_pool_binding(sc, current);
        }
        if !is_api {
            if let Some(p) = &sc.vm_pool_id {
                if !sched_exists(p) && !legacy_ids.iter().any(|l| l == p) {
                    return Err(KeyError::new("vm_pool_unknown", "账号池不存在"));
                }
            } else if binding
                .as_ref()
                .and_then(|b| b.default_pool_id.as_ref())
                .is_none()
            {
                let ident = auth.identity();
                let visible = key_scope_vms(&vms, ident.role.as_str(), auth.user_id.as_deref());
                ks::assert_vm_scope(&visible, sc)?;
            }
        }
        if let Some(o) = input.as_object_mut() {
            o.insert("group_type".into(), json!(sc.group_type));
            o.insert("allowed_vms".into(), json!(sc.allowed_vms));
            o.insert("vm_pool_id".into(), json!(sc.vm_pool_id));
        }
    }
    if let Some(t) = &tier {
        if let Some(o) = input.as_object_mut() {
            o.insert("permission_tier".into(), json!(t.permission_tier));
            o.insert("owner_id".into(), json!(t.owner_id));
            o.insert("category".into(), json!(t.category));
            o.insert("allowed_endpoints".into(), json!(t.allowed_endpoints));
            o.insert("allowed_gemini_envs".into(), json!(t.allowed_gemini_envs));
        }
        let cur_tier = get(current, "permission_tier");
        let enforce = is_delegated(auth)
            || has_own(body, "permission_tier")
            || has_own(body, "owner_id")
            || has_own(body, "allowed_endpoints")
            || has_own(body, "allowed_gemini_envs")
            || has_own(body, "api_endpoint_id")
            || truthy(get(current, "owner_id"))
            || (truthy(cur_tier) && cur_tier != Some(&json!("platform")));
        if enforce {
            let mut merged = current.as_object().cloned().unwrap_or_default();
            for (k, v) in input.as_object().cloned().unwrap_or_default() {
                merged.insert(k, v);
            }
            let pick = |k: &str| -> Value {
                match get(&input, k) {
                    None | Some(Value::Null) => get(current, k).cloned().unwrap_or(Value::Null),
                    Some(v) => v.clone(),
                }
            };
            merged.insert("group_type".into(), pick("group_type"));
            merged.insert("allowed_vms".into(), pick("allowed_vms"));
            merged.insert(
                "vm_pool_id".into(),
                if has_own(&input, "vm_pool_id") {
                    get(&input, "vm_pool_id").cloned().unwrap_or(Value::Null)
                } else {
                    get(current, "vm_pool_id").cloned().unwrap_or(Value::Null)
                },
            );
            merged.insert(
                "api_endpoint_id".into(),
                if has_own(&input, "api_endpoint_id") {
                    get(&input, "api_endpoint_id")
                        .cloned()
                        .unwrap_or(Value::Null)
                } else {
                    get(current, "api_endpoint_id")
                        .cloned()
                        .unwrap_or(Value::Null)
                },
            );
            let policy = ks::key_tier_policy_from_record(Some(&Value::Object(merged)));
            let owner_scope = ks::owner_scope_from_api_key(
                policy.owner_id.as_deref(),
                get(current, "user_id"),
                &policy.permission_tier,
                auth.identity().role.as_str(),
            );
            let (endpoints, owners) =
                tokio::try_join!(api_endpoints_raw(data), gemini_owner_map(data))?;
            let default_pool = binding
                .as_ref()
                .and_then(|b| b.default_pool_id.clone())
                .or_else(|| {
                    get(current, "default_pool_id")
                        .and_then(Value::as_str)
                        .map(str::to_owned)
                });
            ks::assert_key_resource_ownership(
                &vms,
                &endpoints,
                &owners,
                &policy,
                default_pool.as_deref(),
                binding
                    .as_ref()
                    .map(|b| b.allowed_pool_ids.as_slice())
                    .unwrap_or(&[]),
                &owner_scope,
            )?;
        }
    }
    let binding = if resource_edit || !admin || binding.is_some() {
        binding
    } else if has_own(body, "vm_pool_id") {
        let legacy = scope
            .as_ref()
            .filter(|sc| sc.group_type != "gemini")
            .and_then(|sc| sc.vm_pool_id.clone());
        let mode = current["pool_binding_mode"]
            .as_str()
            .unwrap_or("legacy_scope");
        legacy
            .as_ref()
            .is_none_or(|id| sched_exists(id))
            .then(|| resources::legacy_binding(legacy, mode))
    } else {
        let manual_change = scope.as_ref().is_some_and(|sc| {
            sc.vm_pool_id.is_none()
                && ((has_own(body, "group_type") && sc.group_type != "all")
                    || (has_own(body, "allowed_vms") && !sc.allowed_vms.is_empty()))
        });
        let bound = current["pool_binding_mode"] == "strict_pool"
            || truthy(get(current, "default_pool_id"))
            || truthy(get(current, "vm_pool_id"));
        (manual_change && bound).then(|| resources::legacy_binding(None, "legacy_scope"))
    };
    // The pools are written as one list. Do not undo what another edit made of it in between.
    let mut checked;
    let data = match &binding {
        Some(new) if !is_delegated(auth) => {
            let new = new.allowed_pool_ids.clone();
            let is = |now: &[String], ids: &[String]| {
                now.len() == ids.len() && now.iter().all(|id| ids.contains(id))
            };
            let guard = move |phase: KeyScopePhase, _: &ApiKeyRecord, now: &[String]| {
                !matches!(phase, KeyScopePhase::Locked) || is(now, &bound) || is(now, &new)
            };
            checked = data.clone();
            checked.store = data.store.with_key_scope_guard(std::sync::Arc::new(guard));
            &checked
        }
        _ => data,
    };
    let Some(latest) = apply_update(data, current, &input, binding.as_ref()).await? else {
        return Ok(not_found());
    };
    data.key_list_cache.clear();
    let rec_id = id.to_owned();
    let view = public_key_view(&latest, false, data);
    let raw = HashMap::from([(rec_id, latest)]);
    let item = enrich_with_pools(data, vec![view], &raw)
        .await
        .into_iter()
        .next()
        .map(Value::Object)
        .unwrap_or(Value::Null);
    Ok(json(StatusCode::OK, &json!({ "ok": true, "item": item })))
}

#[cfg(test)]
mod tests;
