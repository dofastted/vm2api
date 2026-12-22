use super::*;
use gateway_ir::resolve_image_model;
use gateway_store::ImageBilling;

#[async_trait::async_trait]
pub trait ImageKeys: Send + Sync {
    async fn candidates(
        &self,
        record: &ApiKeyRecord,
        pools: &[String],
        multiplier: f64,
    ) -> Result<Value, KeyError>;
    async fn save(
        &self,
        store: &vm2_store::Store,
        record: &ApiKeyRecord,
        pools: &[String],
        write: ImageWrite,
    ) -> Result<ApiKeyRecord, KeyError>;
}

pub(crate) fn admin(auth: &AuthContext) -> bool {
    matches!(
        auth.kind,
        crate::auth::AuthKind::Session
            | crate::auth::AuthKind::Master
            | crate::auth::AuthKind::Integration
    ) && auth.identity().role.as_str() == "admin"
}

fn require_admin(auth: &AuthContext) -> Result<(), KeyError> {
    if !admin(auth) {
        return Err(
            KeyError::new("image_key_admin_required", "仅管理员可管理生图专属密钥")
                .with_status(403),
        );
    }
    Ok(())
}

pub(super) fn unavailable() -> KeyError {
    KeyError::new(
        "image_billing_unavailable",
        "无法核实生图计费能力，请检查数据库迁移和网关状态",
    )
    .with_status(503)
}

fn editor(state: &PanelState) -> Result<&dyn ImageKeys, KeyError> {
    state
        .p10
        .as_ref()
        .and_then(|d| d.image_keys.as_deref())
        .ok_or_else(|| {
            KeyError::new(
                "image_registry_unavailable",
                "请确认所有实例已升级、入口与调度已切至 Rust，并设置 KIN_IMAGE_KEY_FLEET_VERSION=1",
            )
            .with_status(503)
        })
}

pub(super) fn check_version(
    state: &PanelState,
    auth: &AuthContext,
    version: &str,
    header: Option<&str>,
) -> Result<(), KeyError> {
    if header != Some(version) && header != Some(format!("\"{version}\"").as_str()) {
        return Err(KeyError::new(
            "image_config_conflict",
            "密钥配置已更新，请刷新并重新打开编辑器",
        )
        .with_status(409));
    }
    if is_delegated(auth) {
        editor(state)?;
    }
    Ok(())
}

pub(super) async fn read_body(body: Body) -> Result<Value, KeyError> {
    let body = read_finite_json_body(body, API_KEY_BODY_MAX)
        .await
        .map_err(|e| {
            if e.status == StatusCode::PAYLOAD_TOO_LARGE {
                return KeyError::new("body_too_large", "密钥配置过大").with_status(413);
            }
            KeyError::new("invalid_json", "密钥配置不是有效的 JSON")
        })?;
    if !body.is_object() {
        return Err(KeyError::new("invalid_json", "密钥配置须为对象"));
    }
    Ok(body)
}

pub(super) fn standard(body: &Value) -> Result<(), KeyError> {
    if body.get("key_mode").is_some_and(|mode| mode != "standard")
        || !body["image_billing"].is_null()
    {
        return Err(KeyError::new(
            "invalid_key_mode",
            "普通密钥不支持生图计费配置",
        ));
    }
    Ok(())
}

pub(super) fn add_policy(view: &mut Map<String, Value>, record: &ApiKeyRecord, pools: &[String]) {
    view.insert("pool_binding_mode".into(), json!(record.pool_binding_mode));
    view.insert("default_pool_id".into(), json!(record.default_pool_id));
    view.insert("allowed_pool_ids".into(), json!(pools));
    view.insert(
        "image_config_version".into(),
        json!(record.image_config_version(pools)),
    );
    view.insert("vm_pool_id".into(), Value::Null);
    view.insert("vm_pool_name".into(), Value::Null);
}

fn invalid_scope() -> KeyError {
    KeyError::new(
        "invalid_image_scope",
        "生图密钥仅允许全部可用资源或严格账号池、指定模型与专属计费",
    )
}

fn binding_mode(value: &Value) -> Option<&'static str> {
    match value.as_str()? {
        "strict_pool" => Some("strict_pool"),
        gateway_store::IMAGE_ALL_RESOURCES => Some(gateway_store::IMAGE_ALL_RESOURCES),
        _ => None,
    }
}

fn canonical(raw: &str) -> Result<&'static str, KeyError> {
    resolve_image_model(raw)
        .map(|spec| spec.id)
        .ok_or_else(|| KeyError::new("invalid_allowed_models", "请选择注册表内的生图模型"))
}

fn models(value: &Value) -> Result<Vec<String>, KeyError> {
    let invalid = || KeyError::new("invalid_allowed_models", "请选择 1 到 200 个生图模型");
    let values = value
        .as_array()
        .filter(|v| (1..=200).contains(&v.len()))
        .ok_or_else(invalid)?;
    let mut ids = Vec::new();
    for raw in values {
        let id = canonical(raw.as_str().ok_or_else(invalid)?)?.to_owned();
        if !ids.contains(&id) {
            ids.push(id);
        }
    }
    Ok(ids)
}

fn billing(mut value: Value, ids: &[String]) -> Result<Value, KeyError> {
    let invalid = || KeyError::new("invalid_image_billing", "请检查计费方式、单价与模型覆盖");
    if value["mode"] == "actual" && value.as_object().is_none_or(|o| o.len() != 1) {
        return Err(invalid());
    }
    if let Some(prices) = value.get_mut("model_prices_usd") {
        let mut normalized = Map::new();
        for (raw, price) in prices.as_object().ok_or_else(invalid)? {
            let id = canonical(raw)?;
            if !ids.iter().any(|s| s == id)
                || normalized.insert(id.to_owned(), price.clone()).is_some()
            {
                return Err(KeyError::new(
                    "image_price_model_mismatch",
                    "每个已选模型只能设置一个覆盖价格",
                )
                .with_status(422));
            }
        }
        *prices = Value::Object(normalized);
    }
    let policy: ImageBilling = serde_json::from_value(value).map_err(|_| invalid())?;
    serde_json::to_value(policy).map_err(|_| invalid())
}

async fn scope(data: &PanelData, rec: &mut ApiKeyRecord, input: &Value) -> Result<f64, KeyError> {
    if let Some(tier) = input.get("permission_tier") {
        rec.permission_tier = Some(tier.as_str().ok_or_else(invalid_scope)?.into());
    }
    if let Some(owner) = input.get("owner_id") {
        rec.owner_id = serde_json::from_value(owner.clone()).map_err(|_| invalid_scope())?;
    }
    match (rec.permission_tier.as_deref(), rec.owner_id.as_deref()) {
        (Some("platform"), None) => (),
        (Some("tenant"), Some(id))
            if !id.is_empty() && id.trim() == id && !id.starts_with("__") =>
        {
            if !data
                .store
                .users()
                .get_by_id(id)
                .await
                .map_err(|_| unavailable())?
                .is_some_and(|u| u.enabled)
            {
                return Err(
                    KeyError::new("image_owner_forbidden", "租户不存在或已停用").with_status(403)
                );
            }
        }
        _ => return Err(invalid_scope()),
    }
    if let Some(id) = input.get("group_id") {
        rec.group_id = Some(id.as_i64().filter(|v| *v > 0).ok_or_else(invalid_scope)?);
    }
    let id = rec.group_id.ok_or_else(invalid_scope)?;
    data.store
        .groups()
        .get_by_id(id)
        .await
        .map_err(|_| unavailable())?
        .filter(|g| {
            g.status == "active" && g.rate_multiplier.is_finite() && g.rate_multiplier > 0.0
        })
        .map(|g| g.rate_multiplier)
        .ok_or_else(|| KeyError::new("invalid_image_group", "分组不存在、已停用或倍率无效"))
}

pub(crate) async fn candidates(
    state: &PanelState,
    auth: &AuthContext,
    meta: &RequestMeta,
) -> Response {
    let result = async {
        require_admin(auth)?;
        let port = editor(state)?;
        let data = data_of(state).map_err(|_| unavailable())?;
        let param = |name| search_param(&meta.search, name);
        let pools = param("pool_ids")
            .filter(|v| !v.is_empty())
            .map(|s| s.split(',').map(str::to_owned).collect::<Vec<_>>())
            .unwrap_or_default();
        if pools.len() > 200 || pools.iter().any(|id| !ks::valid_image_pool_id(id)) {
            return Err(invalid_scope());
        }
        let mode = binding_mode(&json!(
            param("pool_binding_mode").unwrap_or_else(|| "strict_pool".into())
        ))
        .filter(|m| *m == "strict_pool" || pools.is_empty())
        .ok_or_else(invalid_scope)?;
        let mut rec = ApiKeyRecord {
            permission_tier: Some(param("permission_tier").unwrap_or_else(|| "platform".into())),
            owner_id: param("owner_id"),
            group_id: Some(
                param("group_id")
                    .unwrap_or_else(|| "1".into())
                    .parse()
                    .map_err(|_| invalid_scope())?,
            ),
            pool_binding_mode: Some(mode.into()),
            default_pool_id: pools.first().cloned(),
            ..Default::default()
        };
        let multiplier = scope(data, &mut rec, &json!({})).await?;
        let mut result = port.candidates(&rec, &pools, multiplier).await?;
        let groups = data
            .store
            .groups()
            .list()
            .await
            .map_err(|_| unavailable())?;
        result["groups"] = Value::Array(
            groups
                .into_iter()
                .filter(|g| {
                    g.status == "active" && g.rate_multiplier.is_finite() && g.rate_multiplier > 0.
                })
                .map(|g| json!({"id":g.id,"name":g.name,"rate_multiplier":g.rate_multiplier}))
                .collect(),
        );
        Ok(result)
    }
    .await;
    match result {
        Ok(data) => json(StatusCode::OK, &crate::response::ok(data)),
        Err(e) => key_failure(e, None),
    }
}

fn check_fields(body: &Value) -> Result<(), KeyError> {
    for (name, value) in body.as_object().ok_or_else(invalid_scope)? {
        let valid = match name.as_str() {
            "key_mode" => value == "image_only",
            "category" => value == "oauth",
            "group_type" => value == "all",
            "pool_binding_mode" => binding_mode(value).is_some(),
            "vm_pool_id" | "api_endpoint_id" => value.is_null(),
            "allowed_vms" | "allowed_endpoints" | "allowed_gemini_envs" => {
                value.as_array().is_some_and(Vec::is_empty)
            }
            "name" => value.is_string(),
            "status" => value == "disabled" || value == "active",
            "max_concurrency" => value.as_u64().is_some_and(|n| n <= 128),
            "rpm" => value.as_u64().is_some_and(|n| n <= 1_000_000),
            "quota_requests" => value.as_u64().is_some_and(|n| n <= 1_000_000_000),
            "rate_limit_5h" | "rate_limit_1d" | "rate_limit_7d" | "quota_usd" => {
                value.as_f64().is_some_and(|v| v.is_finite() && v >= 0.)
            }
            "expires_at" => value.is_null() || value.is_string(),
            "expires_in_days" | "group_id" | "permission_tier" | "owner_id" | "default_pool_id"
            | "allowed_pool_ids" | "allowed_models" | "image_billing" => true,
            _ => false,
        };
        if !valid {
            return Err(invalid_scope());
        }
    }
    Ok(())
}

pub(super) async fn save(
    state: &PanelState,
    data: &PanelData,
    auth: &AuthContext,
    mut body: Value,
    edit: Option<(&str, Option<&str>)>,
) -> Result<Response, KeyError> {
    require_admin(auth)?;
    let repo = data.store.api_keys();
    if let Some((id, _)) = edit
        && !is_delegated(auth)
        && body == json!({"status":"disabled"})
    {
        let Some(record) = repo
            .disable_image_key(id)
            .await
            .map_err(|_| unavailable())?
        else {
            return Ok(not_found());
        };
        data.key_list_cache.clear();
        let mut view = public_key_view(&rec_json(&record), false, data);
        if let Ok(bindings) = data.store.scheduler_pools().list_bindings_by_key(id).await {
            let pools: Vec<_> = bindings.into_iter().map(|b| b.pool_id).collect();
            add_policy(&mut view, &record, &pools);
        }
        return Ok(json(StatusCode::OK, &json!({"ok":true,"item":view})));
    }
    if edit.is_some()
        && is_delegated(auth)
        && let Some(map) = body.as_object_mut()
        && let Some(quota) = map.remove("quota")
    {
        map.entry("quota_usd").or_insert(quota);
    }
    check_fields(&body)?;
    if let Some(days) = body.get("expires_in_days") {
        if body.get("expires_at").is_some() {
            return Err(invalid_scope());
        }
        let days = days
            .as_i64()
            .filter(|n| (1..=36500).contains(n))
            .ok_or_else(invalid_scope)?;
        body["expires_at"] = json!(
            vm2_store::jscompat_local::try_iso_from_ms(data.store.now_ms() + days * 86_400_000)
                .ok_or_else(invalid_scope)?
        );
    }
    let (mut rec, mut pools, expected, plain) = if let Some((id, header)) = edit {
        let Some((mut old, pools)) = repo
            .panel_keys(Some(id))
            .await
            .map_err(|_| unavailable())?
            .pop()
        else {
            return Ok(not_found());
        };
        let version = old.image_config_version(&pools);
        check_version(state, auth, &version, header)?;
        // An exact list replay is a versioned read. Avoid changing updated_at or billing.
        if is_delegated(auth) && body.as_object().is_some_and(|m| m.is_empty()) {
            let mut item = public_key_view(&rec_json(&old), false, data);
            add_policy(&mut item, &old, &pools);
            return Ok(json(StatusCode::OK, &json!({"ok":true,"item":item})));
        }
        if let Some(name) = body["name"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            old.name = Some(slice_start(name, 100));
        }
        if let Some(status) = body["status"].as_str() {
            old.status = Some(status.into());
        }
        if let Some(v) = body.get("expires_at") {
            old.expires_at = if v.is_null() { None } else { Some(to_iso(v)?) };
        }
        if let Some(n) = body["max_concurrency"].as_i64() {
            old.max_concurrency = Some(n as i32);
        }
        if let Some(n) = body["rpm"].as_i64() {
            old.rpm = Some(n as i32);
        }
        old.quota_requests = body["quota_requests"].as_i64().or(old.quota_requests);
        old.quota = body["quota_usd"].as_f64().or(old.quota);
        old.rate_limit_5h = body["rate_limit_5h"].as_f64().or(old.rate_limit_5h);
        old.rate_limit_1d = body["rate_limit_1d"].as_f64().or(old.rate_limit_1d);
        old.rate_limit_7d = body["rate_limit_7d"].as_f64().or(old.rate_limit_7d);
        (old, pools, Some(version), None)
    } else {
        let mode = binding_mode(&body["pool_binding_mode"]).ok_or_else(invalid_scope)?;
        if body.get("status").is_some_and(|s| s != "active") {
            return Err(invalid_scope());
        }
        let mut input = normalize_panel_api_key_input(&body, auth, true);
        if input["user_id"].is_null() && !is_master_req(auth) {
            return Err(invalid_scope());
        }
        input["default_concurrency"] = json!(data.effective_default_key_concurrency());
        input["allowed_models"] = json!(models(&body["allowed_models"])?);
        let (mut rec, plain) = build_record(state, data, &input)?;
        rec.key_mode = "image_only".into();
        rec.pool_binding_mode = Some(mode.into());
        (rec, Vec::new(), None, Some(plain))
    };
    if let Some(mode) = body.get("pool_binding_mode").and_then(binding_mode) {
        rec.pool_binding_mode = Some(mode.into());
    }
    if let Some(ids) = body.get("allowed_pool_ids") {
        pools = serde_json::from_value(ids.clone()).map_err(|_| invalid_scope())?;
    }
    if pools.len() > 200 {
        return Err(invalid_scope());
    }
    if let Some(id) = body.get("default_pool_id") {
        rec.default_pool_id = match id {
            Value::Null
                if rec.pool_binding_mode.as_deref() == Some(gateway_store::IMAGE_ALL_RESOURCES) =>
            {
                None
            }
            _ => Some(id.as_str().ok_or_else(invalid_scope)?.into()),
        };
    }
    let binding = ks::image_pool_binding(
        rec.pool_binding_mode.as_deref(),
        rec.default_pool_id.as_deref(),
        &pools,
    )?;
    let pools = binding.allowed_pool_ids;
    let ids = match body.get("allowed_models") {
        Some(value) => models(value)?,
        None => models(
            &serde_json::from_str(rec.allowed_models.as_deref().ok_or_else(invalid_scope)?)
                .map_err(|_| invalid_scope())?,
        )?,
    };
    rec.allowed_models = Some(json_text(&ids));
    rec.image_billing = Some(billing(
        body.get("image_billing")
            .cloned()
            .or(rec.image_billing)
            .unwrap_or(Value::Null),
        &ids,
    )?);
    let multiplier = scope(data, &mut rec, &body).await?;
    let stored = editor(state)?
        .save(
            &data.store,
            &rec,
            &pools,
            ImageWrite::Panel {
                expected,
                multiplier,
            },
        )
        .await?;
    data.key_list_cache.clear();
    if let Some(deps) = &state.p10 {
        deps.pool_cache.clear();
    }
    let mut item = public_key_view(&rec_json(&stored), false, data);
    add_policy(&mut item, &stored, &pools);
    if let Some(key) = plain {
        item.insert("key".into(), json!(key));
        return Ok(json(
            StatusCode::CREATED,
            &json!({"ok":true,"item":item,"note":"plaintext stays recoverable via POST /api/panel/api-keys/:id/reveal"}),
        ));
    }
    Ok(json(StatusCode::OK, &json!({"ok":true,"item":item})))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn delegated_integration_and_direct_admin_can_manage_image_policies() {
        assert!(admin(&AuthContext::master()));
        assert!(admin(&AuthContext::integration()));
        let mut session = AuthContext::master();
        session.kind = crate::auth::AuthKind::Session;
        assert!(admin(&session));
        session.role = Some("user".into());
        assert_eq!(require_admin(&session).unwrap_err().status, Some(403));
    }

    #[test]
    fn policy_aliases_and_nulls_cannot_escape_the_selected_scope() {
        let ids = models(&json!(["nano-banana-3", "models/gemini-nano-banana-3"])).unwrap();
        assert_eq!(ids, ["gemini-nano-banana-3"]);
        for bad in [
            json!({"mode":"actual","unit_price_usd":0.05}),
            json!({"mode":"per_image","unit_price_usd":null}),
            json!({"mode":"per_request","model_prices_usd":{"nano-banana-3":1,"gemini-nano-banana-3":2}}),
            json!({"mode":"per_image","model_prices_usd":{"nano-banana-2":1}}),
        ] {
            assert!(billing(bad, &ids).is_err());
        }
        for bad in [
            json!({"allowed_vms":["x"]}),
            json!({"pool_binding_mode":null}),
            json!({"group_type":"gemini"}),
            json!({"category":"api"}),
            json!({"custom_key":null}),
        ] {
            assert!(check_fields(&bad).is_err());
        }
        assert!(standard(&json!({})).is_ok());
        assert!(standard(&json!({"key_mode":null})).is_err());
        assert!(standard(&json!({"image_billing":{"mode":"actual"}})).is_err());
    }
}
