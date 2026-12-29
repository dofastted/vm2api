use super::*;
use gateway_store::{ApiKeyAuthRecord, PLATFORM_OWNER_SENTINEL, UNOWNED_DENY_SENTINEL};
use scheduler_proto::{ConfigSnapshot, NodeType};
use std::collections::BTreeSet;

const PLATFORMS: [&str; 3] = ["anthropic", "openai", "google"];

pub(super) async fn owner_roles(
    data: &PanelData,
    records: &HashMap<String, Value>,
) -> HashMap<String, String> {
    if records.values().all(|r| r["user_id"].is_null()) {
        return HashMap::new();
    }
    match data.store.users().list().await {
        Ok(users) => users.into_iter().map(|u| (u.id, u.role)).collect(),
        Err(error) => {
            tracing::warn!(%error, "key summary owner roles unavailable");
            HashMap::new()
        }
    }
}

#[derive(Default, PartialEq)]
struct Resources {
    accounts: BTreeSet<String>,
    channels: BTreeSet<String>,
}

impl Resources {
    fn collect(key: &ApiKeyAuthRecord, snapshot: &ConfigSnapshot) -> Self {
        let mut result = Self::default();
        let routes = key.resource_routes(snapshot, None, None, false);
        let owner = key.resolve_scheduler_owner_scope(false).0;
        let bound = key.default_bound_pool_id();
        let group = key.effective_group_type();
        let image = key.policy_str("key_mode") == Some("image_only");
        for node in snapshot.nodes.iter().filter(|n| n.enabled) {
            if Some(
                node.owner_id
                    .as_deref()
                    .filter(|s| !s.is_empty())
                    .unwrap_or(PLATFORM_OWNER_SENTINEL),
            ) != owner.as_deref()
            {
                continue;
            }
            let authorized = if key.has_resource_scope() {
                routes.iter().any(|r| r.node_keys.contains(&node.node_key))
            } else if image || key.has_pool_binding() {
                snapshot.pools.iter().any(|p| {
                    p.enabled
                        && (if image {
                            key.policy_str("pool_binding_mode") == Some("all_resources")
                                || key.allowed_pool_ids.contains(&p.id)
                        } else {
                            bound.as_ref() == Some(&p.id)
                        })
                        && p.members
                            .iter()
                            .any(|m| m.enabled && m.node_key == node.node_key)
                })
            } else {
                let pins = match node.node_type {
                    NodeType::ApiEndpoint
                        if key.effective_category() == "api" || key.is_resource_tier() =>
                    {
                        key.constrained_endpoint_pins()
                    }
                    NodeType::ApiEndpoint => continue,
                    NodeType::GeminiEnv => key.constrained_gemini_env_pins(),
                    NodeType::ClaudeVm if group == "openai" => continue,
                    NodeType::CodexVm if group == "anthropic" => continue,
                    _ => key.constrained_vm_pins(),
                };
                pins.is_none_or(|ids| ids.contains(&node.node_id) || ids.contains(&node.node_key))
            };
            if !authorized {
                continue;
            }
            if node.node_type == NodeType::ApiEndpoint {
                if !image {
                    result.channels.insert(node.node_id.to_string());
                }
            } else if !image || matches!(node.node_type, NodeType::CodexVm | NodeType::GeminiEnv) {
                result.accounts.insert(
                    node.account_session_key
                        .as_ref()
                        .unwrap_or(&node.node_key)
                        .to_string(),
                );
            }
        }
        result
    }

    /// (accounts, channels) that `self` has and `other` lacks.
    fn beyond(&self, other: &Self) -> (usize, usize) {
        (
            self.accounts.difference(&other.accounts).count(),
            self.channels.difference(&other.channels).count(),
        )
    }

    fn extend(&mut self, other: &Self) {
        self.accounts.extend(other.accounts.iter().cloned());
        self.channels.extend(other.channels.iter().cloned());
    }
}

/// The stored row as the gateway would authenticate it.
fn auth_record(raw: &Value, ids: &[String], role: Option<&str>) -> ApiKeyAuthRecord {
    let mut policy = json!({});
    for k in [
        "key_mode",
        "access_mode",
        "platforms",
        "permission_tier",
        "category",
        "group_type",
        "pool_binding_mode",
        "default_pool_id",
        "api_endpoint_id",
    ] {
        policy[k] = raw[k].clone();
    }
    policy["owner_id"] = json!(ks::normalize_key_owner_id(raw.get("owner_id")));
    for k in ["allowed_gemini_envs", "allowed_endpoints"] {
        policy[k] = json!(ks::parse_allowed_vms(raw.get(k)));
    }
    let mut key = ApiKeyAuthRecord {
        id: raw["id"].as_str().unwrap_or_default().into(),
        role: role.unwrap_or("user").into(),
        owner_id: raw["user_id"].as_str().map(Into::into),
        allowed_pool_ids: ids.iter().map(|s| s.as_str().into()).collect(),
        allowed_vms: ks::parse_allowed_vms(raw.get("allowed_vms"))
            .into_iter()
            .map(Into::into)
            .collect(),
        tier_policy: Some(policy),
        ..Default::default()
    };
    if !key.has_resource_scope()
        && !key.has_pool_binding()
        && key.effective_group_type() != "gemini"
        && let Some(pool) = raw["vm_pool_id"].as_str()
    {
        key.allowed_pool_ids.push(pool.into());
    }
    key
}

/// The tier every new-rule save stores; it decides whose resources the key may use.
fn saved_tier(owner_id: Option<&str>) -> &'static str {
    if owner_id.is_some() {
        "tenant"
    } else {
        "platform"
    }
}

/// Why a legacy key's scope is not exactly its suggested conversion; `None` = identical now and
/// for resources added later. Anything not proven identical gets a reason. Selection order is
/// not part of the scope.
fn conversion_reason(
    key: &ApiKeyAuthRecord,
    mode: &str,
    platforms: &BTreeSet<&str>,
    snapshot: &ConfigSnapshot,
) -> Option<&'static str> {
    if key.resolve_scheduler_owner_scope(false).0.as_deref() == Some(UNOWNED_DENY_SENTINEL) {
        return Some("no_resources");
    }
    if key.effective_category() == "api" {
        return Some("channel_only");
    }
    if key.is_resource_tier()
        || !key.allowed_vms.is_empty()
        || key.policy_str("api_endpoint_id").is_some()
        || !key.policy_string_list("allowed_endpoints").is_empty()
        || !key.policy_string_list("allowed_gemini_envs").is_empty()
    {
        return Some("pinned_resources");
    }
    if key.has_pool_binding() {
        let ids: BTreeSet<_> = key
            .allowed_pool_ids
            .iter()
            .cloned()
            .chain(key.default_bound_pool_id())
            .collect();
        if ids.is_empty() {
            return Some("no_resources");
        }
        if ids.len() > 1 {
            return Some("multiple_pools");
        }
        if ids.iter().any(|id| {
            id.starts_with("__virtual_")
                || !key.allowed_pool_ids.contains(id)
                || !snapshot.pools.iter().any(|p| p.id == *id)
        }) {
            return Some("pool_missing");
        }
        if key.effective_group_type() != "all" {
            return Some("pool_with_platform");
        }
    } else if key.effective_group_type() == "all" && mode != "all" {
        return Some("google_included");
    } else if mode != "all" && platforms.is_empty() {
        return Some("no_resources");
    }
    // Legacy keys may use a trusted downgrade pool's channels; resource scopes only its accounts.
    let downgrade_channel = snapshot
        .pools
        .iter()
        .filter(|p| p.enabled && snapshot.trusted_downgrade_pool_ids.contains(&p.id))
        .flat_map(|p| p.members.iter().filter(|m| m.enabled))
        .any(|m| {
            snapshot.nodes.iter().any(|n| {
                n.enabled && n.node_key == m.node_key && n.node_type == NodeType::ApiEndpoint
            })
        });
    downgrade_channel.then_some("downgrade_channels")
}

pub(super) fn summary(
    raw: &Value,
    ids: &[String],
    role: Option<&str>,
    snapshot: Option<&ConfigSnapshot>,
) -> Value {
    let mut key = auth_record(raw, ids, role);
    let image = raw["key_mode"] == "image_only";
    let kind = if image {
        "image_only"
    } else if key.has_resource_scope() {
        "new"
    } else {
        "legacy"
    };
    let mut result = json!({
        "kind":kind, "access_mode":raw["access_mode"], "platforms":raw["platforms"],
        "owner_id":key.resolve_scheduler_owner_scope(false).0,
        "allowed_vms":key.allowed_vms,
        "pool_ids":key.allowed_pool_ids, "account_count":null, "channel_count":null, "conversion":null
    });
    let Some(snapshot) = snapshot.filter(|_| role.is_some() || raw["user_id"].is_null()) else {
        return result;
    };
    let before = Resources::collect(&key, snapshot);
    result["account_count"] = json!(before.accounts.len());
    result["channel_count"] = json!(before.channels.len());
    if kind == "legacy" {
        let mut platforms = BTreeSet::new();
        let mut mode = "scoped";
        if !key.has_pool_binding() && key.effective_category() != "api" {
            match key.effective_group_type() {
                "all" if key.is_resource_tier() => {
                    for node in &snapshot.nodes {
                        if before.accounts.contains(
                            node.account_session_key
                                .as_ref()
                                .unwrap_or(&node.node_key)
                                .as_str(),
                        ) && let Some(platform) = node.resolved_main_pool()
                        {
                            platforms.insert(platform.as_str());
                        }
                    }
                }
                "all" if role.is_some() && !key.is_master_or_admin_role() => {
                    platforms.extend(["anthropic", "openai"]);
                }
                "all" => mode = "all",
                "gemini" => {
                    platforms.insert("google");
                }
                group => {
                    platforms.insert(group);
                }
            }
        }
        let mut reason = conversion_reason(&key, mode, &platforms, snapshot);
        let owner = key.resolve_scheduler_owner_scope(false).0;
        let tier = saved_tier(key.policy_str("owner_id"));
        if let Some(policy) = &mut key.tier_policy {
            policy["access_mode"] = json!(mode);
            policy["platforms"] = json!(platforms);
            policy["permission_tier"] = json!(tier);
        }
        let after = Resources::collect(&key, snapshot);
        // Counts alone cannot prove it: with no accounts yet, any two owners look the same.
        let same_owner = key.resolve_scheduler_owner_scope(false).0 == owner;
        if reason.is_none() && (!same_owner || after != before) {
            reason = Some("scope_differs");
        }
        let (accounts_added, channels_added) = after.beyond(&before);
        let (accounts_removed, channels_removed) = before.beyond(&after);
        result["conversion"] = json!({
            "access_mode":mode, "platforms":platforms, "allowed_vms":key.allowed_vms,
            "allowed_pool_ids":key.allowed_pool_ids,
            "default_pool_id":key.policy_str("default_pool_id"),
            "requires_selection": mode == "scoped"
                && platforms.is_empty()
                && key.allowed_pool_ids.is_empty()
                && key.allowed_vms.is_empty(),
            "equivalent":reason.is_none(), "reason":reason,
            "accounts_added":accounts_added, "accounts_removed":accounts_removed,
            "channels_added":channels_added, "channels_removed":channels_removed
        });
    }
    result
}

fn invalid() -> KeyError {
    KeyError::new(
        "invalid_resource_scope",
        "请选择有效的平台或分组池，优先池必须在已选池中",
    )
    .with_status(400)
}

fn list(value: &Value) -> Result<Vec<String>, KeyError> {
    let mut result: Vec<String> = serde_json::from_value(value.clone()).map_err(|_| invalid())?;
    result.sort();
    result.dedup();
    Ok(result)
}

pub(super) fn normalize(
    body: &mut Value,
    admin: bool,
    current: &Value,
    bound: &[String],
    pools: &[String],
    allow_empty: bool,
) -> Result<(), KeyError> {
    let mode = body.get("access_mode").unwrap_or(&current["access_mode"]);
    let mut platforms = match body.get("platforms") {
        Some(value) => list(value)?,
        None if mode == "all" || current["platforms"].is_null() => Vec::new(),
        None => list(&current["platforms"])?,
    };
    if platforms.iter().any(|p| !PLATFORMS.contains(&p.as_str()))
        || (mode == "all" && !platforms.is_empty())
    {
        return Err(invalid());
    }
    let ids = match body.get("allowed_pool_ids") {
        Some(value) => list(value)?,
        None => bound.to_vec(),
    };
    let allowed_vms = match body.get("allowed_vms") {
        Some(value) => list(value)?,
        None => ks::parse_allowed_vms(current.get("allowed_vms")),
    };
    if !admin
        && (!ids.is_empty()
            || !bound.is_empty()
            || platforms.iter().any(|p| p == "google")
            || current["platforms"]
                .as_array()
                .is_some_and(|ps| ps.iter().any(|p| p == "google")))
    {
        return Err(
            KeyError::new("key_scope_forbidden", "只有管理员可以设置 Google 和分组池")
                .with_status(403),
        );
    }
    let mode = match mode.as_str() {
        Some("all") if admin => "all",
        Some("all") => {
            platforms = vec!["anthropic".into(), "openai".into()];
            "scoped"
        }
        Some("scoped")
            if allow_empty
                || !platforms.is_empty()
                || !ids.is_empty()
                || !allowed_vms.is_empty() =>
        {
            "scoped"
        }
        _ => return Err(invalid()),
    };
    if ids
        .iter()
        .any(|p| p.starts_with("__virtual_") || !pools.contains(p))
    {
        return Err(invalid());
    }
    let priority = match body.get("default_pool_id") {
        None => current["default_pool_id"]
            .as_str()
            .filter(|p| ids.iter().any(|id| id == p)),
        Some(Value::Null) => None,
        Some(Value::String(id)) if ids.contains(id) => Some(id.as_str()),
        _ => return Err(invalid()),
    };
    let priority = json!(priority);
    let owner = if admin {
        body.get("owner_id").unwrap_or(&current["owner_id"])
    } else {
        &current["owner_id"]
    };
    let owner = ks::normalize_key_owner_id(Some(owner));
    body["permission_tier"] = json!(saved_tier(owner.as_deref()));
    body["owner_id"] = json!(owner);
    body["access_mode"] = json!(mode);
    body["platforms"] = json!(platforms);
    body["allowed_pool_ids"] = json!(ids);
    body["default_pool_id"] = priority;
    body["category"] = json!("oauth");
    body["group_type"] = json!("all");
    body["api_endpoint_id"] = Value::Null;
    body["vm_pool_id"] = Value::Null;
    body["allowed_vms"] = json!(allowed_vms);
    for key in ["allowed_endpoints", "allowed_gemini_envs"] {
        body[key] = json!([]);
    }
    Ok(())
}

pub(super) fn binding(body: &Value) -> Result<PoolBinding, KeyError> {
    Ok(PoolBinding {
        pool_binding_mode: "strict_pool".into(),
        default_pool_id: body["default_pool_id"].as_str().map(str::to_owned),
        allowed_pool_ids: list(&body["allowed_pool_ids"])?,
    })
}

pub(super) fn legacy_binding(default: Option<String>, mode: &str) -> PoolBinding {
    PoolBinding {
        pool_binding_mode: mode.into(),
        allowed_pool_ids: default.iter().cloned().collect(),
        default_pool_id: default,
    }
}

pub(super) fn apply(
    record: &mut ApiKeyRecord,
    input: &Value,
    binding: Option<&PoolBinding>,
) -> Result<(), KeyError> {
    if let Some(binding) = binding {
        record.default_pool_id.clone_from(&binding.default_pool_id);
        record.pool_binding_mode = Some(binding.pool_binding_mode.clone());
    }
    if let Some(mode) = input["access_mode"].as_str() {
        if record.access_mode.is_none() {
            let hash = record
                .key_hash
                .as_deref()
                .filter(|h| !h.is_empty())
                .ok_or_else(invalid)?;
            record.key = format!("{HASH_MARKER}{hash}");
        }
        record.access_mode = Some(mode.into());
        record.platforms = Some(input["platforms"].clone());
        record.vm_pool_id = None;
    }
    Ok(())
}

/// `POST /api/panel/api-keys/scope-preview { key_id?, access_mode, platforms?, allowed_pool_ids?,
/// default_pool_id?, owner_id? }`: what the selection would grant once saved. Saves nothing.
///
/// Permissions follow create / update (the caller's), counts follow the key's owner. An empty
/// selection answers zero here and is still refused on save.
pub(super) async fn preview(
    State(state): State<PanelState>,
    Extension(auth): Extension<AuthContext>,
    body: Body,
) -> Response {
    let data = match data_of(&state) {
        Ok(d) => d,
        Err(e) => return e.into_response(),
    };
    let body = match image::read_body(body).await {
        Ok(body) => body,
        Err(e) => return key_failure(e, None),
    };
    let current = match body["key_id"].as_str() {
        Some(id) => match owned(data, &auth, id).await {
            Ok(record) => record,
            Err(response) => return *response,
        },
        None => Value::Null,
    };
    match preview_inner(data, &auth, body, current).await {
        Ok(result) => json(StatusCode::OK, &result),
        Err(e) => key_failure(e, None),
    }
}

async fn preview_inner(
    data: &PanelData,
    auth: &AuthContext,
    mut body: Value,
    current: Value,
) -> Result<Value, KeyError> {
    if current["key_mode"] == "image_only" {
        return Err(invalid());
    }
    let admin = auth.identity().role.as_str() == "admin";
    let repo = data.store.scheduler_pools();
    let (pools, _) = pool_exists_maps(data).await?;
    let bound: Vec<String> = match current["id"].as_str() {
        Some(id) => repo
            .list_bindings_by_key(id)
            .await
            .map_err(store_err)?
            .into_iter()
            .map(|b| b.pool_id)
            .collect(),
        None => Vec::new(),
    };
    normalize(&mut body, admin, &current, &bound, &pools, true)?;
    let ids = list(&body["allowed_pool_ids"])?;
    let mut raw = current.clone();
    if current.is_null() {
        raw = json!({"user_id": normalize_panel_api_key_input(&body, auth, admin)["user_id"]});
    }
    for field in [
        "access_mode",
        "platforms",
        "permission_tier",
        "owner_id",
        "category",
        "group_type",
        "default_pool_id",
        "api_endpoint_id",
        "vm_pool_id",
        "allowed_vms",
        "allowed_endpoints",
        "allowed_gemini_envs",
    ] {
        raw[field] = body[field].clone();
    }
    raw["pool_binding_mode"] = json!("strict_pool");
    let roles = owner_roles(data, &HashMap::from([(String::new(), raw.clone())])).await;
    let role = raw["user_id"]
        .as_str()
        .and_then(|id| roles.get(id))
        .map(String::as_str);
    let platforms = &PLATFORMS[..if admin { 3 } else { 2 }];
    let snapshot = data.key_snapshot.as_ref().map(|read| read());
    let Some(snapshot) = snapshot.filter(|_| role.is_some() || raw["user_id"].is_null()) else {
        let unknown: Map<String, Value> = platforms
            .iter()
            .map(|p| ((*p).to_owned(), Value::Null))
            .collect();
        return Ok(json!({
            "ok":true, "account_count":null, "channel_count":null,
            "platforms":unknown, "pools":[], "change":null
        }));
    };
    let reach = |mode: &str, platforms: &[&str], ids: &[String]| {
        let mut raw = raw.clone();
        raw["access_mode"] = json!(mode);
        raw["platforms"] = json!(platforms);
        Resources::collect(&auth_record(&raw, ids, role), &snapshot)
    };
    let selected = Resources::collect(&auth_record(&raw, &ids, role), &snapshot);
    let by_platform: Map<String, Value> = platforms
        .iter()
        .map(|p| {
            let found = reach("scoped", &[p], &[]);
            ((*p).to_owned(), json!(found.accounts.len()))
        })
        .collect();
    let mut by_pool = Vec::new();
    if admin {
        let own: Vec<_> = pools
            .iter()
            .map(|id| (id, reach("scoped", &[], std::slice::from_ref(id))))
            .collect();
        let chosen: Vec<&str> = body["platforms"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .collect();
        let base = reach(
            body["access_mode"].as_str().unwrap_or("scoped"),
            &chosen,
            &[],
        );
        for (id, found) in &own {
            let mut rest = Resources::default();
            rest.extend(&base);
            for (other, resources) in &own {
                if other != id && ids.contains(other) {
                    rest.extend(resources);
                }
            }
            let (accounts_extra, channels_extra) = found.beyond(&rest);
            by_pool.push(json!({
                "id":id, "account_count":found.accounts.len(), "channel_count":found.channels.len(),
                "accounts_extra":accounts_extra, "channels_extra":channels_extra
            }));
        }
    }
    let change = (!current.is_null()).then(|| {
        let before = Resources::collect(&auth_record(&current, &bound, role), &snapshot);
        let (accounts_added, channels_added) = selected.beyond(&before);
        let (accounts_removed, channels_removed) = before.beyond(&selected);
        json!({
            "accounts_added":accounts_added, "accounts_removed":accounts_removed,
            "channels_added":channels_added, "channels_removed":channels_removed
        })
    });
    Ok(json!({
        "ok":true, "account_count":selected.accounts.len(), "channel_count":selected.channels.len(),
        "platforms":by_platform, "pools":by_pool, "change":change
    }))
}
