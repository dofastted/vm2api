//! Static eligibility shared by the image catalog, key validation and inference planning.
use super::codex_vm_is_free_plan;
use crate::proxy::GatewayDataPlane;
use axum::Json;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use compact_str::CompactString;
use gateway_ir::{
    IMAGE_MODELS, ImageModelSpec, ImageOperation, ImageProvider, resolve_image_model,
};
use gateway_store::{ApiKeyAuthRecord, IMAGE_ALL_RESOURCES, ImageBilling, KeyMode};
use scheduler_core::admission::{
    PLATFORM_OWNER_SENTINEL, image_free_plan, image_member_matches, image_pool_supports_family,
    image_rules_match,
};
use scheduler_core::snapshot::IndexedSnapshot;
use scheduler_proto::{ModelFamily, NodeKey, NodeType, PoolId, ProviderScope};
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;
use vm2_panel::handlers::keys::image::ImageKeys;
use vm2_panel::handlers::keyscope::KeyError;
use vm2_store::repos::api_keys::{ApiKeyRecord, ImageWrite};

#[derive(Debug, PartialEq, Eq)]
pub enum ImageRouteError {
    InvalidHeader,
    PoolDenied,
    PoolModelMismatch,
    ModelDenied,
    Free,
    Unavailable,
    PolicyConflict,
    PolicyUnavailable,
}

impl IntoResponse for ImageRouteError {
    fn into_response(self) -> Response {
        let (status, code) = match self {
            Self::InvalidHeader => (StatusCode::BAD_REQUEST, "invalid_pool_header"),
            Self::PoolDenied => (StatusCode::FORBIDDEN, "image_pool_not_allowed"),
            Self::ModelDenied => (StatusCode::FORBIDDEN, "model_not_allowed"),
            Self::Free => (StatusCode::FORBIDDEN, "image_generation_unavailable"),
            Self::Unavailable | Self::PoolModelMismatch => {
                (StatusCode::SERVICE_UNAVAILABLE, "image_route_unavailable")
            }
            Self::PolicyConflict => (StatusCode::FORBIDDEN, "image_policy_conflict"),
            Self::PolicyUnavailable => {
                (StatusCode::SERVICE_UNAVAILABLE, "image_policy_unavailable")
            }
        };
        (status, Json(json!({"error":{"code":code,"message":code}}))).into_response()
    }
}

pub(super) fn requested_image_pool<'a>(
    key: &ApiKeyAuthRecord,
    config: &IndexedSnapshot,
    headers: &'a HeaderMap,
) -> Result<Option<&'a str>, ImageRouteError> {
    let mut values = headers.get_all("x-vm2api-pool").iter();
    let Some(value) = values.next() else {
        return Ok(None);
    };
    let id = value.to_str().map_err(|_| ImageRouteError::InvalidHeader)?;
    let all = key.policy_str("pool_binding_mode") == Some(IMAGE_ALL_RESOURCES);
    if values.next().is_some()
        || !(vm2_panel::handlers::keyscope::valid_image_pool_id(id)
            || (all && IndexedSnapshot::is_builtin_virtual_pool_id(id)))
    {
        return Err(ImageRouteError::InvalidHeader);
    }
    if !image_pool_ids(key, config).any(|p| p == id) {
        return Err(ImageRouteError::PoolDenied);
    }
    Ok(Some(id))
}

/// Pools an image key may route through: its bound pools, or for `all_resources` every pool of
/// the live snapshot (built-in virtual pools included). Family and member checks happen later.
fn image_pool_ids<'a>(
    key: &'a ApiKeyAuthRecord,
    config: &'a IndexedSnapshot,
) -> Box<dyn Iterator<Item = &'a PoolId> + 'a> {
    if key.policy_str("pool_binding_mode") == Some(IMAGE_ALL_RESOURCES) {
        Box::new(config.raw.pools.iter().map(|pool| &pool.id))
    } else {
        Box::new(key.allowed_pool_ids.iter())
    }
}

/// Fleet records leave platform ownership empty; snapshot nodes carry the platform sentinel.
/// Only `all_resources` keys normalise this; bound keys keep the exact comparison.
fn image_owner(owner: Option<&str>) -> Option<&str> {
    owner
        .map(str::trim)
        .filter(|o| !o.is_empty() && *o != PLATFORM_OWNER_SENTINEL)
}

#[derive(Default)]
struct ImageNode {
    free: bool,
    image_usage: bool,
    fleet_models: Vec<CompactString>,
    live_models: Vec<CompactString>,
    capabilities: BTreeMap<String, bool>,
}

pub(super) struct ImageSnapshot {
    config: Arc<IndexedSnapshot>,
    nodes: HashMap<NodeKey, ImageNode>,
    disabled: HashSet<&'static str>,
    requested: Option<PoolId>,
}

fn disabled_models(
    policy: Option<Value>,
    provider: ImageProvider,
) -> Result<HashSet<&'static str>, ImageRouteError> {
    let mut disabled = HashSet::new();
    let Some(doc) = policy else {
        return Ok(disabled);
    };
    let section = match provider {
        ImageProvider::Openai => "image_tools",
        ImageProvider::Google => "models",
    };
    let Some(rows) = doc
        .as_object()
        .ok_or(ImageRouteError::PolicyUnavailable)?
        .get(section)
    else {
        return Ok(disabled);
    };
    let mut seen = HashSet::new();
    for (id, row) in rows.as_object().ok_or(ImageRouteError::PolicyUnavailable)? {
        let Some(spec) = resolve_image_model(id) else {
            continue;
        };
        if spec.provider != provider
            || !seen.insert(spec.id)
            || row
                .get("id")
                .is_some_and(|v| v.as_str().and_then(resolve_image_model) != Some(spec))
        {
            return Err(ImageRouteError::PolicyUnavailable);
        }
        let enabled = match row {
            Value::Bool(enabled) => *enabled,
            Value::Object(obj) => match obj.get("enabled") {
                None => true,
                Some(v) => v.as_bool().ok_or(ImageRouteError::PolicyUnavailable)?,
            },
            _ => return Err(ImageRouteError::PolicyUnavailable),
        };
        if !enabled {
            disabled.insert(spec.id);
        }
    }
    Ok(disabled)
}

impl ImageSnapshot {
    pub(super) async fn load(
        dp: &GatewayDataPlane,
        key: &ApiKeyAuthRecord,
        headers: &HeaderMap,
    ) -> Result<Self, ImageRouteError> {
        let config = dp.engine.config_snapshot();
        let requested = requested_image_pool(key, &config, headers)?.map(PoolId::from);
        let (gpt, google) = dp
            .auth_store
            .image_model_policies()
            .await
            .map_err(|_| ImageRouteError::PolicyUnavailable)?;
        let mut disabled = disabled_models(gpt, ImageProvider::Openai)?;
        disabled.extend(disabled_models(google, ImageProvider::Google)?);
        let all = key.policy_str("pool_binding_mode") == Some(IMAGE_ALL_RESOURCES);
        let mut nodes = HashMap::new();
        for pool in image_pool_ids(key, &config).filter_map(|id| config.get_pool(id)) {
            for member in &pool.members {
                if nodes.contains_key(&member.node_key) {
                    continue;
                }
                let Some(node) = config.get_node(&member.node_key) else {
                    continue;
                };
                if !matches!(node.node_type, NodeType::CodexVm | NodeType::GeminiEnv) {
                    continue;
                }
                let vm = dp.fleet_store.get_vm(&node.node_id);
                // `all_resources` only: host-managed Gemini environments have no VM record and
                // the snapshot node is their only source of truth. Codex slots and bound keys
                // always need one.
                let mut facts = match &vm {
                    Some(vm) => {
                        if vm.node_key != node.node_key
                            || !vm.schedulable
                            || vm.account_id.as_ref().is_none_or(|id| id.trim().is_empty())
                            || if all {
                                image_owner(vm.owner_id.as_deref())
                                    != image_owner(node.owner_id.as_deref())
                            } else {
                                vm.owner_id != node.owner_id
                            }
                        {
                            continue;
                        }
                        ImageNode {
                            fleet_models: vm.allowed_models.clone(),
                            image_usage: vm.has_kernel_capability("image_usage_v1"),
                            ..Default::default()
                        }
                    }
                    None if all && node.node_type == NodeType::GeminiEnv => ImageNode::default(),
                    None => continue,
                };
                if let (NodeType::CodexVm, Some(vm)) = (node.node_type, &vm) {
                    facts.free =
                        image_free_plan(node.plan_tier.as_deref()) || codex_vm_is_free_plan(vm);
                    if !facts.free
                        && ![node.plan_tier.as_deref(), vm.plan_tier.as_deref()]
                            .into_iter()
                            .flatten()
                            .any(|t| !t.trim().is_empty() && !t.eq_ignore_ascii_case("unknown"))
                    {
                        continue;
                    }
                }
                if let Some(runtime) = config.get_node_rt(&node.node_key) {
                    let live = runtime.inner.lock();
                    if live.model_allowlist_live_authoritative {
                        facts.live_models.clone_from(&live.model_allowlist_live);
                    }
                    if node.node_type == NodeType::CodexVm && live.plan_tier_live_authoritative {
                        facts.free |= image_free_plan(live.plan_tier_override.as_deref());
                    }
                    facts.capabilities.clone_from(&live.runtime_capabilities);
                    if let Some(supported) = facts.capabilities.get("image_usage_v1") {
                        facts.image_usage = *supported;
                    }
                }
                nodes.insert(node.node_key.clone(), facts);
            }
        }
        Ok(Self {
            config,
            nodes,
            disabled,
            requested,
        })
    }
}

#[derive(Debug)]
pub(crate) struct ImageRoute {
    pub canonical_id: &'static str,
    pub family: ModelFamily,
    pub chosen_pool_id: PoolId,
    pub eligible_node_keys: Vec<NodeKey>,
    pub config_version: u64,
    pub model_ids: Vec<String>,
    pub owner: CompactString,
}

impl ImageRoute {
    pub(super) fn check_downgrade(
        &self,
        pool: Option<&str>,
        model: Option<&str>,
    ) -> Result<(), ImageRouteError> {
        if pool.is_some_and(|id| id != self.chosen_pool_id)
            || model.is_some_and(|id| id != self.canonical_id)
        {
            return Err(ImageRouteError::PolicyConflict);
        }
        Ok(())
    }
}

pub(super) fn eligible_image_routes(
    key: &ApiKeyAuthRecord,
    spec: &ImageModelSpec,
    op: ImageOperation,
    snapshot: &ImageSnapshot,
) -> Result<Vec<ImageRoute>, ImageRouteError> {
    let default = key.policy_str("default_pool_id");
    let bound = match key.policy_str("pool_binding_mode") {
        Some("strict_pool") => default.is_some_and(|d| key.allowed_pool_ids.iter().any(|p| p == d)),
        Some(IMAGE_ALL_RESOURCES) => default.is_none() && key.allowed_pool_ids.is_empty(),
        _ => false,
    };
    if key.key_mode != KeyMode::ImageOnly
        || key.policy_str("category") != Some("oauth")
        || key.policy_str("group_type") != Some("all")
        || !bound
        || key
            .allowed_pool_ids
            .iter()
            .any(|p| !vm2_panel::handlers::keyscope::valid_image_pool_id(p))
    {
        return Err(ImageRouteError::PolicyConflict);
    }
    let owner = match key.policy_str("permission_tier") {
        Some("platform") => PLATFORM_OWNER_SENTINEL,
        Some("tenant") => key
            .policy_str("owner_id")
            .filter(|id| !id.starts_with("__"))
            .ok_or(ImageRouteError::PolicyConflict)?,
        _ => return Err(ImageRouteError::PolicyConflict),
    };
    if !key.allowed_models.iter().any(|id| id == spec.id)
        || !spec.operations.contains(&op)
        || snapshot.disabled.contains(spec.id)
    {
        return Err(ImageRouteError::ModelDenied);
    }
    let family = match spec.provider {
        ImageProvider::Openai => ModelFamily::Openai,
        ImageProvider::Google => ModelFamily::Gemini,
    };
    let ids: Vec<_> = std::iter::once(spec.id)
        .chain(spec.aliases.iter().copied())
        .chain(spec.snapshots.iter().copied())
        .map(str::to_owned)
        .collect();
    let mut routes = Vec::new();
    let mut free = false;
    let mut model_filtered = false;
    let mut model_allowed = false;
    for id in image_pool_ids(key, &snapshot.config) {
        if snapshot.requested.as_ref().is_some_and(|p| p != id) {
            continue;
        }
        let Some(pool) = snapshot.config.get_pool(id) else {
            continue;
        };
        let compatible = image_pool_supports_family(pool, family);
        if !compatible || !image_rules_match(&pool.allowed_models, &ids) {
            if snapshot.requested.is_some() {
                return Err(ImageRouteError::PoolDenied);
            }
            model_filtered |= pool.enabled && compatible;
            continue;
        }
        if !pool.enabled {
            continue;
        }
        model_allowed = true;
        let mut eligible_node_keys = Vec::new();
        for member in &pool.members {
            let Some(node) = snapshot.config.get_node(&member.node_key) else {
                continue;
            };
            let Some(facts) = snapshot.nodes.get(&member.node_key) else {
                continue;
            };
            if !image_member_matches(member, node, family, &ids, owner)
                || !image_rules_match(&facts.fleet_models, &ids)
                || !image_rules_match(&facts.live_models, &ids)
                || !pool
                    .required_runtime_capabilities
                    .iter()
                    .all(|cap| facts.capabilities.get(cap) == Some(&true))
            {
                continue;
            }
            if facts.free {
                free = true;
                continue;
            }
            if matches!(key.image_billing, Some(ImageBilling::Actual)) && !facts.image_usage {
                continue;
            }
            eligible_node_keys.push(node.node_key.clone());
        }
        if eligible_node_keys.is_empty() {
            continue;
        }
        eligible_node_keys.sort();
        eligible_node_keys.dedup();
        routes.push((
            default.is_some_and(|d| id != d),
            pool.provider_scope == ProviderScope::Mixed,
            ImageRoute {
                canonical_id: spec.id,
                family,
                chosen_pool_id: id.clone(),
                eligible_node_keys,
                config_version: snapshot.config.config_version(),
                model_ids: ids.clone(),
                owner: owner.into(),
            },
        ));
    }
    if routes.is_empty() {
        if model_filtered && !model_allowed {
            return Err(ImageRouteError::PoolModelMismatch);
        }
        return Err(if free {
            ImageRouteError::Free
        } else {
            ImageRouteError::Unavailable
        });
    }
    routes.sort_by(|a, b| (a.0, a.1, &a.2.chosen_pool_id).cmp(&(b.0, b.1, &b.2.chosen_pool_id)));
    Ok(routes.into_iter().map(|(_, _, route)| route).collect())
}

pub(super) fn visible_image_models(
    key: &ApiKeyAuthRecord,
    snapshot: &ImageSnapshot,
) -> Vec<&'static ImageModelSpec> {
    let mut models: Vec<_> = IMAGE_MODELS
        .iter()
        .filter(|spec| {
            spec.operations
                .iter()
                .any(|&op| eligible_image_routes(key, spec, op, snapshot).is_ok())
        })
        .collect();
    models.sort_by_key(|spec| (spec.provider == ImageProvider::Google, spec.sort, spec.id));
    models
}

fn usage_supported(routes: &[ImageRoute], snapshot: &ImageSnapshot) -> bool {
    routes
        .iter()
        .flat_map(|r| &r.eligible_node_keys)
        .all(|id| snapshot.nodes.get(id).is_some_and(|n| n.image_usage))
}

async fn check_image_store(dp: &GatewayDataPlane) -> Result<(), KeyError> {
    let unavailable = || {
        KeyError::new(
            "image_billing_unavailable",
            "请检查生图计费迁移 044 与账单锁",
        )
        .with_status(503)
    };
    let pool = dp.auth_store.image_billing_pool().ok_or_else(unavailable)?;
    let c = pool.get().await.map_err(|_| unavailable())?;
    c.query_opt(
        "SELECT 1 FROM pg_trigger WHERE tgrelid='usage_logs'::regclass
         AND tgname='usage_logs_protect_image_billing' AND tgenabled IN ('O','A')
         AND to_regclass('image_billing_holds') IS NOT NULL",
        &[],
    )
    .await
    .map_err(|_| unavailable())?
    .ok_or_else(unavailable)?;
    Ok(())
}

fn image_scope(record: &ApiKeyRecord, pools: &[String], multiplier: f64) -> ApiKeyAuthRecord {
    ApiKeyAuthRecord {
        key_mode: KeyMode::ImageOnly,
        id: record.id.as_str().into(),
        rate_multiplier: multiplier,
        allowed_pool_ids: pools.iter().map(PoolId::from).collect(),
        tier_policy: Some(json!({
            "category":"oauth", "group_type":"all", "permission_tier":record.permission_tier,
            "owner_id":record.owner_id, "pool_binding_mode":record.pool_binding_mode, "default_pool_id":record.default_pool_id
        })),
        ..Default::default()
    }
}

#[async_trait::async_trait]
impl ImageKeys for GatewayDataPlane {
    async fn candidates(
        &self,
        record: &ApiKeyRecord,
        pools: &[String],
        multiplier: f64,
    ) -> Result<Value, KeyError> {
        check_image_store(self).await?;
        let mut key = image_scope(record, pools, multiplier);
        key.allowed_models = IMAGE_MODELS.iter().map(|s| s.id.into()).collect();
        let snapshot = ImageSnapshot::load(self, &key, &HeaderMap::new())
            .await
            .map_err(|_| {
                KeyError::new("image_registry_unavailable", "无法读取生图策略").with_status(503)
            })?;
        let mut models = Vec::new();
        let at = crate::proxy::current_time_ms() as i64;
        for spec in IMAGE_MODELS {
            key.image_billing = None;
            let routes = eligible_image_routes(&key, spec, ImageOperation::Generations, &snapshot);
            let reason = match &routes {
                _ if snapshot.disabled.contains(spec.id) => Some("model_disabled"),
                _ if pools.is_empty()
                    && key.policy_str("pool_binding_mode") != Some(IMAGE_ALL_RESOURCES) =>
                {
                    Some("select_pool")
                }
                Err(ImageRouteError::Free) => Some("free_only"),
                Err(ImageRouteError::PoolModelMismatch) => Some("image_pool_model_mismatch"),
                Err(_) => Some("no_eligible_pool"),
                Ok(_) => None,
            };
            let routes = routes.unwrap_or_default();
            let mut quote = |billing| {
                key.image_billing = Some(billing);
                self.price_catalog
                    .image_quote(&key, spec, u32::from(spec.max_n), at)
            };
            let per_image = quote(ImageBilling::PerImage {
                unit_price_usd: None,
                model_prices_usd: BTreeMap::new(),
            });
            let per_request = quote(ImageBilling::PerRequest {
                unit_price_usd: None,
                model_prices_usd: BTreeMap::new(),
            });
            let actual = quote(ImageBilling::Actual);
            let actual_reason = reason.or_else(|| {
                if actual.is_none() {
                    return Some("image_price_missing");
                }
                (!usage_supported(&routes, &snapshot)).then_some("image_usage_not_supported")
            });
            models.push(json!({
                "id":spec.id,"display_name":spec.display_name,"aliases":spec.aliases,"snapshots":spec.snapshots,
                "provider":if spec.provider==ImageProvider::Google {"google"} else {"openai"},
                "operations":["generations","edits"],"max_n":spec.max_n,"stream":spec.supports_stream,
                "available":reason.is_none(),"reason":reason,"pool_ids":routes.iter().map(|r|&r.chosen_pool_id).collect::<Vec<_>>(),
                "actual_available":actual_reason.is_none(),"actual_reason":actual_reason,
                "actual":actual,
                "per_image_usd":per_image.as_ref().and_then(|q|q.unit_price_usd),
                "per_request_usd":per_request.as_ref().and_then(|q|q.unit_price_usd),
                "per_image_final_usd":per_image.as_ref().and_then(|q|q.settle(1,None,false)).map(|a|a.actual as f64/1e8),
                "two_images_final_usd":per_image.and_then(|q|q.settle(2,None,false)).map(|a|a.actual as f64/1e8),
                "per_request_final_usd":per_request.and_then(|q|q.settle(1,None,false)).map(|a|a.actual as f64/1e8)
            }));
        }
        Ok(json!({"purpose":"image_only","rate_multiplier":multiplier,"models":models}))
    }

    async fn save(
        &self,
        store: &vm2_store::Store,
        record: &ApiKeyRecord,
        pools: &[String],
        write: ImageWrite,
    ) -> Result<ApiKeyRecord, KeyError> {
        check_image_store(self).await?;
        save_policy(self, store, record, pools, write).await
    }
}

pub async fn validate_and_save_image_policy(
    dp: &GatewayDataPlane,
    store: &vm2_store::Store,
    record: &vm2_store::repos::api_keys::ApiKeyRecord,
    pools: &[String],
    create: bool,
) -> Result<vm2_store::repos::api_keys::ApiKeyRecord, vm2_panel::handlers::keyscope::KeyError> {
    let write = if create {
        ImageWrite::Create
    } else {
        ImageWrite::Rebind
    };
    save_policy(dp, store, record, pools, write).await
}

async fn save_policy(
    dp: &GatewayDataPlane,
    store: &vm2_store::Store,
    record: &ApiKeyRecord,
    pools: &[String],
    write: ImageWrite,
) -> Result<ApiKeyRecord, KeyError> {
    use vm2_store::StoreError;
    vm2_panel::handlers::keyscope::image_pool_binding(
        record.pool_binding_mode.as_deref(),
        record.default_pool_id.as_deref(),
        pools,
    )?;
    let invalid = || KeyError::new("invalid_image_billing", "生图单价须为正数且最多八位小数");
    let multiplier = match &write {
        ImageWrite::Panel { multiplier, .. } => *multiplier,
        _ => 1.0,
    };
    if record.category.as_deref() != Some("oauth") || record.group_type.as_deref() != Some("all") {
        return Err(invalid());
    }
    let key = ApiKeyAuthRecord {
        allowed_models: serde_json::from_str(record.allowed_models.as_deref().ok_or_else(invalid)?)
            .map_err(|_| invalid())?,
        image_billing: Some(
            serde_json::from_value(record.image_billing.clone().ok_or_else(invalid)?)
                .map_err(|_| invalid())?,
        ),
        ..image_scope(record, pools, multiplier)
    };
    if !key.valid_key_policy() {
        return Err(invalid());
    }
    let snapshot = ImageSnapshot::load(dp, &key, &HeaderMap::new())
        .await
        .map_err(|_| {
            KeyError::new("image_policy_unavailable", "无法读取生图策略").with_status(503)
        })?;
    // Issuance checks every otherwise routable node. At dispatch, eligibility filters
    // out nodes that have subsequently lost metering capability.
    let mut routing_key = key.clone();
    routing_key.image_billing = None;
    vm2_panel::handlers::keys::save_image_policy(store, record, pools, write, |_, locked| {
        let stale =
            || StoreError::rejected("image_key_binding_conflict", "账号池配置已更新，请重新加载");
        if dp.engine.config_snapshot().config_version() != snapshot.config.config_version() {
            return Err(stale());
        }
        for row in locked {
            let pool = snapshot.config.get_pool(&row.id).ok_or_else(stale)?;
            if !matches!(
                pool.provider_scope,
                ProviderScope::Mixed | ProviderScope::Openai | ProviderScope::Google
            ) {
                return Err(StoreError::rejected(
                    "invalid_image_pool_binding",
                    "请选择 OpenAI、Gemini 或混合账号池",
                ));
            }
            if !row.enabled
                || !pool.enabled
                || pool.image_model_rules_invalid
                || serde_json::from_value::<scheduler_proto::ProviderScope>(json!(
                    row.provider_scope
                ))
                .ok()
                    != Some(pool.provider_scope)
                || serde_json::from_value::<scheduler_proto::PoolRole>(json!(row.pool_role)).ok()
                    != Some(pool.pool_role)
                || serde_json::from_str::<Vec<CompactString>>(&row.allowed_models_json)
                    .ok()
                    .as_ref()
                    != Some(&pool.allowed_models)
                || serde_json::from_str::<Vec<String>>(&row.required_runtime_capabilities_json)
                    .ok()
                    .as_ref()
                    != Some(&pool.required_runtime_capabilities)
                || pool.members.iter().any(|m| {
                    m.enabled
                        && m.member_role == scheduler_proto::MemberRole::Active
                        && !row.members.iter().any(|r| {
                            r.enabled
                                && r.node_id == m.node_id.as_str()
                                && r.node_type == m.node_type.as_str()
                                && r.member_role == "active"
                        })
                })
            {
                return Err(stale());
            }
        }
        for id in &key.allowed_models {
            let spec = resolve_image_model(id).ok_or_else(stale)?;
            let routes =
                eligible_image_routes(&routing_key, spec, ImageOperation::Generations, &snapshot)
                    .map_err(|err| {
                    StoreError::rejected(
                        if err == ImageRouteError::PoolModelMismatch {
                            "image_pool_model_mismatch"
                        } else {
                            "image_model_unroutable"
                        },
                        format!("没有可用的生图池成员: {}", spec.id),
                    )
                })?;
            let quote = dp
                .price_catalog
                .image_quote(
                    &key,
                    spec,
                    u32::from(spec.max_n),
                    crate::proxy::current_time_ms() as i64,
                )
                .ok_or_else(|| {
                    StoreError::rejected(
                        "image_price_missing",
                        format!("缺少有效价格：{}", spec.id),
                    )
                })?;
            if quote.rates.is_some() && !usage_supported(&routes, &snapshot) {
                return Err(StoreError::rejected(
                    "image_usage_not_supported",
                    format!("存在未声明 image_usage_v1 的可选节点：{}", spec.id),
                ));
            }
        }
        Ok(())
    })
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture() -> (ApiKeyAuthRecord, ImageSnapshot) {
        let node = json!({"node_type":"codex_vm", "node_id":"a", "node_key":"codex_vm:a", "provider":"openai", "plan_tier":"plus", "owner_id":"tenant-a"});
        let key = ApiKeyAuthRecord {
            key_mode: KeyMode::ImageOnly,
            owner_id: Some("creator".into()),
            allowed_models: vec!["gpt-image-2".into()],
            allowed_pool_ids: vec!["z".into(), "mixed".into(), "a".into()],
            tier_policy: Some(
                json!({"category":"oauth","group_type":"all","permission_tier":"tenant","owner_id":"tenant-a","pool_binding_mode":"strict_pool","default_pool_id":"mixed"}),
            ),
            ..Default::default()
        };
        let config = serde_json::from_value(json!({
            "config_version":8, "nodes":[node],
            "pools":[{"id":"mixed","members":[node]}, {"id":"z","provider_scope":"openai","members":[node]}, {"id":"a","provider_scope":"openai","members":[node]}]
        })).unwrap();
        let snapshot = ImageSnapshot {
            config: Arc::new(IndexedSnapshot::from_config(config)),
            nodes: HashMap::from([("codex_vm:a".into(), ImageNode::default())]),
            disabled: HashSet::new(),
            requested: None,
        };
        (key, snapshot)
    }

    #[test]
    fn image_route_order_owner_scope_and_policy_are_strict() {
        let (mut key, mut snapshot) = fixture();
        let spec = resolve_image_model("gpt-image-2").unwrap();
        let routes = |k: &ApiKeyAuthRecord, s: &ImageSnapshot| {
            eligible_image_routes(k, spec, ImageOperation::Generations, s)
        };
        let candidates = routes(&key, &snapshot).unwrap();
        assert_eq!(
            candidates
                .iter()
                .map(|r| r.chosen_pool_id.as_str())
                .collect::<Vec<_>>(),
            ["mixed", "a", "z"]
        );
        assert_eq!(candidates[0].owner, "tenant-a");
        key.tier_policy.as_mut().unwrap()["default_pool_id"] = json!("z");
        assert_eq!(
            routes(&key, &snapshot)
                .unwrap()
                .iter()
                .map(|r| r.chosen_pool_id.as_str())
                .collect::<Vec<_>>(),
            ["z", "a", "mixed"]
        );
        key.tier_policy.as_mut().unwrap()["default_pool_id"] = json!("mixed");
        assert!(
            candidates[0]
                .check_downgrade(Some("mixed"), Some(spec.id))
                .is_ok()
        );
        assert_eq!(
            candidates[0].check_downgrade(Some("a"), None),
            Err(ImageRouteError::PolicyConflict)
        );
        assert_eq!(
            candidates[0].check_downgrade(None, Some("gpt-image-2.6-flare")),
            Err(ImageRouteError::PolicyConflict)
        );
        let config = Arc::get_mut(&mut snapshot.config).unwrap();
        config.raw.pools[0].allowed_models = vec!["gpt-image-2.6-flare".into()];
        assert_eq!(routes(&key, &snapshot).unwrap()[0].chosen_pool_id, "a");
        snapshot.requested = Some("mixed".into());
        assert_eq!(
            routes(&key, &snapshot).unwrap_err(),
            ImageRouteError::PoolDenied
        );
        snapshot.requested = None;
        let mut single = key.clone();
        single.allowed_pool_ids = vec!["mixed".into()];
        assert_eq!(
            routes(&single, &snapshot).unwrap_err(),
            ImageRouteError::PoolModelMismatch
        );
        let config = Arc::get_mut(&mut snapshot.config).unwrap();
        config.raw.pools[2].members[0].enabled = false;
        config.raw.pools[1].image_model_rules_invalid = true;
        assert_eq!(
            routes(&key, &snapshot).unwrap_err(),
            ImageRouteError::Unavailable
        );
        let config = Arc::get_mut(&mut snapshot.config).unwrap();
        config.raw.pools[1].image_model_rules_invalid = false;
        config.raw.nodes[0].plan_tier = Some("free".into());
        snapshot.nodes.get_mut("codex_vm:a").unwrap().free = true;
        assert_eq!(routes(&key, &snapshot).unwrap_err(), ImageRouteError::Free);
        for (tier, owner) in [("tenant", "creator"), ("platform", "tenant-a")] {
            let policy = key.tier_policy.as_mut().unwrap();
            policy["permission_tier"] = json!(tier);
            policy["owner_id"] = json!(owner);
            assert_eq!(
                routes(&key, &snapshot).unwrap_err(),
                ImageRouteError::Unavailable
            );
        }
        key.allowed_pool_ids.clear();
        assert_eq!(
            routes(&key, &snapshot).unwrap_err(),
            ImageRouteError::PolicyConflict
        );
    }

    /// Production shape: no scheduler_pools rows, accounts only in the built-in virtual pools.
    #[test]
    fn all_resources_routes_through_builtin_virtual_pools() {
        let codex = json!({"node_type":"codex_vm","node_id":"c","node_key":"codex_vm:c","provider":"openai","plan_tier":"plus"});
        let gemini = json!({"node_type":"gemini_env","node_id":"g","node_key":"gemini_env:g","provider":"google"});
        let config = serde_json::from_value(json!({
            "config_version":3, "nodes":[codex, gemini],
            "pools":[
                {"id":"__virtual_claude__","provider_scope":"anthropic","members":[]},
                {"id":"__virtual_codex__","provider_scope":"openai","members":[codex]},
                {"id":"__virtual_gemini__","provider_scope":"google","members":[gemini]},
                {"id":"__virtual_all__","provider_scope":"mixed","members":[codex, gemini]}
            ]
        }))
        .unwrap();
        let snapshot = ImageSnapshot {
            config: Arc::new(IndexedSnapshot::from_config(config)),
            nodes: HashMap::from([
                ("codex_vm:c".into(), ImageNode::default()),
                ("gemini_env:g".into(), ImageNode::default()),
            ]),
            disabled: HashSet::new(),
            requested: None,
        };
        let mut key = ApiKeyAuthRecord {
            key_mode: KeyMode::ImageOnly,
            allowed_models: vec!["gpt-image-2".into(), "gemini-3.1-flash-image".into()],
            tier_policy: Some(
                json!({"category":"oauth","group_type":"all","permission_tier":"platform","pool_binding_mode":"strict_pool","default_pool_id":"__virtual_codex__"}),
            ),
            ..Default::default()
        };
        let pools = |key: &ApiKeyAuthRecord, model: &str| {
            eligible_image_routes(
                key,
                resolve_image_model(model).unwrap(),
                ImageOperation::Generations,
                &snapshot,
            )
            .map(|r| {
                r.iter()
                    .map(|r| r.chosen_pool_id.to_string())
                    .collect::<Vec<_>>()
            })
        };
        // A strict key cannot name a virtual pool, so an empty fleet leaves it unroutable.
        assert_eq!(
            pools(&key, "gpt-image-2").unwrap_err(),
            ImageRouteError::PolicyConflict
        );
        let policy = key.tier_policy.as_mut().unwrap();
        policy["pool_binding_mode"] = json!(IMAGE_ALL_RESOURCES);
        policy["default_pool_id"] = Value::Null;
        assert_eq!(
            pools(&key, "gpt-image-2").unwrap(),
            ["__virtual_codex__", "__virtual_all__"]
        );
        assert_eq!(
            pools(&key, "gemini-3.1-flash-image").unwrap(),
            ["__virtual_gemini__", "__virtual_all__"]
        );
        let route = &eligible_image_routes(
            &key,
            resolve_image_model("gpt-image-2").unwrap(),
            ImageOperation::Generations,
            &snapshot,
        )
        .unwrap()[0];
        assert_eq!(route.eligible_node_keys, ["codex_vm:c"]);
        assert_eq!(route.owner, PLATFORM_OWNER_SENTINEL);
        // Bound pools and a default contradict the mode.
        key.allowed_pool_ids = vec!["__virtual_codex__".into()];
        assert_eq!(
            pools(&key, "gpt-image-2").unwrap_err(),
            ImageRouteError::PolicyConflict
        );
        key.allowed_pool_ids.clear();
        let mut headers = HeaderMap::new();
        headers.insert("x-vm2api-pool", "__virtual_gemini__".parse().unwrap());
        assert_eq!(
            requested_image_pool(&key, &snapshot.config, &headers),
            Ok(Some("__virtual_gemini__"))
        );
        headers.insert("x-vm2api-pool", "missing".parse().unwrap());
        assert_eq!(
            requested_image_pool(&key, &snapshot.config, &headers),
            Err(ImageRouteError::PoolDenied)
        );
        let mut strict = key.clone();
        strict.tier_policy.as_mut().unwrap()["pool_binding_mode"] = json!("strict_pool");
        headers.insert("x-vm2api-pool", "__virtual_codex__".parse().unwrap());
        assert_eq!(
            requested_image_pool(&strict, &snapshot.config, &headers),
            Err(ImageRouteError::InvalidHeader)
        );
    }
}
