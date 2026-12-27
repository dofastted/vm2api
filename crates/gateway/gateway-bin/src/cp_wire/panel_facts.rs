//! Live scheduler facts and control plane bridges (`node_penalty_map`, `kernel_fault_map`,
//! `EngineSchedulerControl`, and `spawn_event_forwarder`), ported from `vm2d/src/wire/panel_facts.rs`
//! onto `kin-gateway`'s shared `SchedulerEngine`, `GatewayStore`, `vm2_store::Store`, and
//! `vm2-sched-helpers::dataplane::gemini`.
//!
//! Key adaptations for `vm2api`:
//! - Zero `vm2-dataplane` and zero `vm2-gemini` imports;
//! - Zero raw SQL DML (unrest penalty deletion goes through `vm2_store::Store::scheduler_pools()`
//!   `delete_node_penalties`);
//! - Real key authentication via `gateway_store::AuthStore::authenticate_api_key`;
//! - Real key-pool access resolution over PG `scheduler_pools`, `key_pool_bindings`,
//!   `scheduler_pool_members`, `VmStore` owners, and `gemini_owners` (replacing the old stub!).

use crate::cp_wire::slots::ResyncCallback;
use async_trait::async_trait;
use gateway_store::{AuthStore as _, GatewayStore};
use scheduler_core::SchedulerEngine;
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;
use vm2_core::role::RoleCell;
use vm2_panel::p10::{SchedulerControl, SchedulerFailure};
use vm2_slot::vm_file::{VmStore, scan_vm_records};

fn num(v: f64) -> Value {
    vm2_panel::handlers::slots::js::num(v)
}

// ------------------------------------------------------------------------------ node penalties

pub struct PenaltyRow {
    pub node_type: String,
    pub node_id: String,
    pub model_scope: String,
    pub reason: String,
    pub cooldown_until_ms: f64,
    pub ladder_step: f64,
}

pub struct LivePenaltyNode {
    pub node_type: String,
    pub node_id: String,
    pub permanent_unschedulable: bool,
    pub node_cooldown_until_ms: f64,
    pub node_cooldown_reason: Option<String>,
    pub consecutive_failures: f64,
}

#[derive(Clone, Debug, PartialEq)]
pub struct NodePenalty {
    pub until: f64,
    pub reason: String,
    pub ladder_step: f64,
    pub node_type: String,
}

const PERMANENT_PENALTY_THRESHOLD_MS: f64 = 8e15;

/// `activeNodePenalties(nowMs)`: collect active PG penalty rows overlaid with live engine cooldowns.
pub fn active_node_penalties(
    rows: &[PenaltyRow],
    live: Option<&[LivePenaltyNode]>,
    now: f64,
) -> HashMap<String, NodePenalty> {
    const ALLOWED: [&str; 3] = ["claude_vm", "codex_vm", "gemini_env"];
    let mut out: HashMap<String, NodePenalty> = HashMap::new();
    for row in rows {
        let scope = if row.model_scope.is_empty() {
            "*"
        } else {
            row.model_scope.as_str()
        };
        if !ALLOWED.contains(&row.node_type.as_str()) || scope != "*" {
            continue;
        }
        let until = if row.cooldown_until_ms.is_finite() {
            row.cooldown_until_ms
        } else {
            0.0
        };
        if until <= now || until >= PERMANENT_PENALTY_THRESHOLD_MS {
            continue;
        }
        if out.get(&row.node_id).is_some_and(|p| p.until >= until) {
            continue;
        }
        out.insert(
            row.node_id.clone(),
            NodePenalty {
                until,
                reason: if row.reason.is_empty() {
                    "cooldown".into()
                } else {
                    row.reason.clone()
                },
                ladder_step: if row.ladder_step.is_finite() {
                    row.ladder_step
                } else {
                    0.0
                },
                node_type: row.node_type.clone(),
            },
        );
    }
    for n in live.unwrap_or(&[]) {
        if !ALLOWED.contains(&n.node_type.as_str()) {
            continue;
        }
        let id = n.node_id.trim().to_owned();
        if id.is_empty() || n.permanent_unschedulable {
            continue;
        }
        let until = if n.node_cooldown_until_ms.is_finite() {
            n.node_cooldown_until_ms
        } else {
            0.0
        };
        if until <= now {
            out.remove(&id);
            continue;
        }
        if until >= PERMANENT_PENALTY_THRESHOLD_MS {
            continue;
        }
        if out.get(&id).is_some_and(|p| p.until >= until) {
            continue;
        }
        out.insert(
            id,
            NodePenalty {
                until,
                reason: n
                    .node_cooldown_reason
                    .clone()
                    .filter(|r| !r.is_empty())
                    .unwrap_or_else(|| "cooldown".into()),
                ladder_step: n.consecutive_failures,
                node_type: n.node_type.clone(),
            },
        );
    }
    out
}

pub fn penalty_values(
    rows: &[PenaltyRow],
    live: Option<&[LivePenaltyNode]>,
    now: f64,
) -> HashMap<String, Value> {
    active_node_penalties(rows, live, now)
        .into_iter()
        .map(|(id, p)| {
            (
                id,
                json!({
                    "until": num(p.until),
                    "reason": p.reason,
                    "ladder_step": num(p.ladder_step),
                    "node_type": p.node_type,
                }),
            )
        })
        .collect()
}

pub fn live_penalty_nodes(engine: &Arc<SchedulerEngine>) -> Vec<LivePenaltyNode> {
    engine
        .live_snapshot()
        .nodes
        .iter()
        .map(|n| LivePenaltyNode {
            node_type: n.node_type.as_str().to_owned(),
            node_id: n.node_id.to_string(),
            permanent_unschedulable: n.permanent_unschedulable,
            node_cooldown_until_ms: n.node_cooldown_until_ms as f64,
            node_cooldown_reason: n.node_cooldown_reason.as_ref().map(|r| r.to_string()),
            consecutive_failures: f64::from(n.consecutive_failures),
        })
        .collect()
}

pub async fn node_penalty_map(
    store: &vm2_store::Store,
    engine: &Arc<SchedulerEngine>,
    now: f64,
) -> HashMap<String, Value> {
    let rows: Vec<PenaltyRow> = store
        .scheduler_pools()
        .list_active_node_penalties(Some(now as i64))
        .await
        .unwrap_or_default()
        .into_iter()
        .map(|r| PenaltyRow {
            node_type: r.node_type,
            node_id: r.node_id,
            model_scope: r.model_scope,
            reason: r.reason,
            cooldown_until_ms: r.cooldown_until_ms as f64,
            ladder_step: r.ladder_step as f64,
        })
        .collect();
    let live = live_penalty_nodes(engine);
    penalty_values(&rows, Some(&live), now)
}

// ------------------------------------------------------------------------------ kernel faults

pub fn kernel_fault_map(
    faults: &vm2_slotjobs::common::KernelFaults,
    records: &[Value],
) -> HashMap<String, Value> {
    records
        .iter()
        .filter_map(|r| r.get("id").and_then(Value::as_str))
        .filter_map(|id| faults.get(id).map(|f| (id.to_owned(), Value::String(f))))
        .collect()
}

// ------------------------------------------------------------------------------ scheduler control

/// `SchedulerControl` over the shared `SchedulerEngine`, `GatewayStore`, `vm2_store::Store`,
/// and `VmStore` (real key authentication + real pool access resolution + real explain & unrest).
pub struct EngineSchedulerControl {
    pub engine: Arc<SchedulerEngine>,
    pub store: vm2_store::Store,
    pub gateway_store: Arc<GatewayStore>,
    pub role: Arc<RoleCell>,
    pub vm_store: Arc<VmStore>,
    pub routing: Arc<dyn Fn() -> Value + Send + Sync>,
    pub on_resync: ResyncCallback,
}

fn s(v: Option<&Value>) -> Option<&str> {
    v.and_then(Value::as_str)
}

fn trimmed(v: Option<&Value>) -> Option<String> {
    let t = match v {
        None | Some(Value::Null) => return None,
        Some(Value::String(x)) => x.trim().to_owned(),
        Some(x) => x.to_string(),
    };
    (!t.is_empty()).then_some(t)
}

fn normalize_owner_id(raw: Option<&str>) -> Option<String> {
    let t = raw?.trim();
    if t.is_empty() || t.eq_ignore_ascii_case("null") || t.eq_ignore_ascii_case("undefined") {
        None
    } else {
        Some(t.to_owned())
    }
}

fn pool_id_of(raw: Option<&str>) -> Option<String> {
    let t = raw?.trim();
    if t.is_empty() || t.eq_ignore_ascii_case("default") || t.eq_ignore_ascii_case("all") {
        None
    } else {
        Some(t.to_owned())
    }
}

fn parse_key_allowed_models(raw: Option<&Value>) -> Vec<String> {
    let mut out = Vec::new();
    match raw {
        Some(Value::Array(arr)) => {
            for v in arr {
                if let Some(m) = trimmed(Some(v)) {
                    if !out.contains(&m) {
                        out.push(m);
                    }
                }
            }
        }
        Some(Value::String(text)) => {
            let t = text.trim();
            if t.starts_with('[') {
                if let Ok(Value::Array(arr)) = serde_json::from_str::<Value>(t) {
                    for v in arr {
                        if let Some(m) = trimmed(Some(&v)) {
                            if !out.contains(&m) {
                                out.push(m);
                            }
                        }
                    }
                }
            } else if !t.is_empty() {
                for part in t.split(',') {
                    let p = part.trim();
                    if !p.is_empty() && !out.iter().any(|x| x == p) {
                        out.push(p.to_owned());
                    }
                }
            }
        }
        _ => {}
    }
    out
}

fn key_allows_model(allowed: &[String], requested: &str) -> bool {
    if allowed.is_empty() {
        return true;
    }
    let req = requested.trim();
    if req.is_empty() {
        return true;
    }
    let req_lower = req.to_ascii_lowercase();
    let req_canon = vm2_catalog::store::canonicalize_dotted_claude_id(&req_lower);
    for pat in allowed {
        let p = pat.trim().to_ascii_lowercase();
        if p.is_empty() {
            continue;
        }
        if p == "*" || p == req_lower || p == req_canon {
            return true;
        }
        let p_canon = vm2_catalog::store::canonicalize_dotted_claude_id(&p);
        if p_canon == req_canon {
            return true;
        }
        if let Some(prefix) = p.strip_suffix('*') {
            if req_lower.starts_with(prefix) || req_canon.starts_with(prefix) {
                return true;
            }
        }
    }
    false
}

fn is_fable_model(model: &str) -> bool {
    model.trim().to_ascii_lowercase().contains("fable")
}

#[derive(Clone, Debug)]
enum OwnerScopeKind {
    Any,
    Platform,
    User(String),
    None,
}

fn parse_owner_scope(v: &Value) -> OwnerScopeKind {
    match s(v.get("type")) {
        Some("any") => OwnerScopeKind::Any,
        Some("platform") => OwnerScopeKind::Platform,
        Some("user") => match normalize_owner_id(s(v.get("userId"))) {
            Some(u) => OwnerScopeKind::User(u),
            None => OwnerScopeKind::None,
        },
        _ => OwnerScopeKind::None,
    }
}

fn owner_matches(scope: &OwnerScopeKind, owner: Option<&str>) -> bool {
    let norm = normalize_owner_id(owner);
    match scope {
        OwnerScopeKind::Any => true,
        OwnerScopeKind::Platform => norm.is_none(),
        OwnerScopeKind::User(uid) => norm.as_deref() == Some(uid.as_str()),
        OwnerScopeKind::None => false,
    }
}

impl EngineSchedulerControl {
    async fn fallback_chain(&self, origin: &str) -> Vec<String> {
        let mut seen = Vec::new();
        let mut cur = Some(origin.to_owned()).filter(|o| !o.is_empty());
        while let Some(id) = cur.take() {
            if seen.contains(&id) || seen.len() >= 4 {
                break;
            }
            seen.push(id.clone());
            cur = self
                .store
                .scheduler_pools()
                .get(&id)
                .await
                .ok()
                .flatten()
                .and_then(|p| p.fallback_pool_id)
                .map(|f| f.trim().to_owned())
                .filter(|f| !f.is_empty());
        }
        seen
    }

    async fn api_key_scope(&self, p: &Value) -> Value {
        if let Some(scope) = p.pointer("/poolAccess/resourceScope") {
            return scope.clone();
        }
        let rec = p.get("apiKeyRecord").filter(|v| !v.is_null());
        let access = p.get("poolAccess").filter(|v| !v.is_null());
        let is_master =
            s(p.get("apiKeyKind")) == Some("master") || (rec.is_none() && access.is_none());
        let (owner_id, strict_tenant_only) = match p.get("ownerScope").filter(|v| !v.is_null()) {
            None if is_master => (json!("__platform__"), true),
            None => (json!("__unowned_deny__"), true),
            Some(o) => match s(o.get("type")) {
                Some("any") => (Value::Null, false),
                Some("platform") => (json!("__platform__"), true),
                Some("user") => match normalize_owner_id(s(o.get("userId"))) {
                    Some(u) => (json!(u), true),
                    None => (json!("__unowned_deny__"), true),
                },
                _ => (json!("__unowned_deny__"), true),
            },
        };
        let strict = access.and_then(|a| s(a.get("mode"))) == Some("strict_pool")
            || (!is_master
                && rec.and_then(|r| s(r.get("pool_binding_mode"))) == Some("strict_pool"));
        let mut allowed: Vec<String> = Vec::new();
        let add = |id: String, a: &mut Vec<String>| {
            if !id.is_empty() && !a.contains(&id) {
                a.push(id);
            }
        };
        for list in [
            access.and_then(|a| a.get("allowedPoolIds")),
            rec.and_then(|r| r.get("allowed_pool_ids")),
        ] {
            for id in list.and_then(Value::as_array).into_iter().flatten() {
                if let Some(t) = trimmed(Some(id)) {
                    add(t, &mut allowed);
                }
            }
        }
        let legacy = if is_master
            || rec
                .and_then(|r| s(r.get("group_type")))
                .is_some_and(|g| g.trim().eq_ignore_ascii_case("gemini"))
        {
            None
        } else {
            pool_id_of(rec.and_then(|r| s(r.get("vm_pool_id"))))
        };
        let origin = trimmed(p.get("originPoolId"));
        let explicit = access
            .and_then(|a| a.pointer("/originPool/id"))
            .and_then(|v| trimmed(Some(v)))
            .or_else(|| {
                if is_master {
                    None
                } else {
                    trimmed(rec.and_then(|r| r.get("default_pool_id"))).or(legacy)
                }
            });
        let default_pool = explicit.or_else(|| origin.clone());
        if let Some(d) = &default_pool {
            add(d.clone(), &mut allowed);
        }
        if !strict {
            if let Some(o) = &origin {
                add(o.clone(), &mut allowed);
                for id in self.fallback_chain(o).await {
                    add(id, &mut allowed);
                }
            }
        }
        let raw_models: Vec<String> = match access
            .and_then(|a| a.get("allowedModels"))
            .and_then(Value::as_array)
        {
            Some(a) => a.iter().filter_map(|m| trimmed(Some(m))).collect(),
            None if is_master => Vec::new(),
            None => parse_key_allowed_models(rec.and_then(|r| r.get("allowed_models"))),
        };
        let mut models = raw_models.clone();
        let req_model = trimmed(p.get("model")).unwrap_or_default();
        if !req_model.is_empty()
            && !raw_models.is_empty()
            && key_allows_model(&raw_models, &req_model)
            && !raw_models
                .iter()
                .any(|m| m == "*" || m.eq_ignore_ascii_case(&req_model))
        {
            models.push(req_model);
        }
        json!({
            "api_key_id": if is_master { "master".to_owned() } else { rec.and_then(|r| trimmed(r.get("id"))).unwrap_or_else(|| "anonymous".into()) },
            "pool_binding_mode": if strict { "strict_pool" } else { "legacy_scope" },
            "default_pool_id": default_pool,
            "allowed_pool_ids": allowed,
            "allowed_models": models,
            "owner_id": owner_id,
            "strict_tenant_only": strict_tenant_only,
            "allowed_node_keys": [],
        })
    }

    async fn acquire_request(&self, p: &Value) -> Value {
        let model = trimmed(p.get("model")).unwrap_or_default();
        let protocol = trimmed(p.get("protocol")).unwrap_or_default();
        let family = s(p.get("modelFamily"))
            .filter(|f| matches!(*f, "claude" | "openai" | "gemini"))
            .unwrap_or("other");
        let resolved_protocol = if !protocol.is_empty() {
            protocol
        } else {
            match family {
                "claude" => "anthropic",
                "openai" => "openai",
                "gemini" => "google",
                _ => "http",
            }
            .to_owned()
        };
        let routing = (self.routing)();
        let vendor = match family {
            "openai" => "openai",
            "gemini" => "google",
            _ => "anthropic",
        };
        let affinity = routing
            .get("vendors")
            .and_then(|v| v.get(vendor))
            .and_then(|v| v.get("session"))
            .and_then(|s| s.get("session_affinity_first"))
            .or_else(|| routing.pointer("/pool/session_affinity_first"));
        let session_affinity_first = match affinity {
            None | Some(Value::Null) => true,
            Some(v) => v == &Value::Bool(true),
        };
        json!({
            "request_id": uuid::Uuid::new_v4().to_string(),
            "attempt_no": 1,
            "origin_pool_id": trimmed(p.get("originPoolId")).unwrap_or_default(),
            "api_key_scope": self.api_key_scope(p).await,
            "model": model,
            "model_family": family,
            "protocol": resolved_protocol,
            "machine_id": trimmed(p.get("machineId")),
            "session_id": trimmed(p.get("sessionId")).unwrap_or_else(|| uuid::Uuid::new_v4().to_string()),
            "parent_session_id": trimmed(p.get("parentSessionId")),
            "session_affinity_first": session_affinity_first,
            "is_fable_model": family == "claude" && is_fable_model(&model),
        })
    }

    async fn vm_owner_map(&self) -> HashMap<String, Option<String>> {
        let vm_store = self.vm_store.clone();
        tokio::task::spawn_blocking(move || {
            scan_vm_records(&vm_store.vms_dir())
                .0
                .into_iter()
                .map(|(id, vm)| {
                    let owner = vm
                        .get("owner_user_id")
                        .and_then(|v| v.as_str())
                        .and_then(|s| normalize_owner_id(Some(s)));
                    (id, owner)
                })
                .collect()
        })
        .await
        .unwrap_or_default()
    }
}

/// Turn an engine `pool_exhausted` explain into the specific cause code Node reports.
pub fn remap_exhausted_explain(
    r: &scheduler_proto::ExplainResponse,
    gemini_request: bool,
) -> Option<&'static str> {
    use scheduler_proto::ExcludeReason as R;
    if r.ok || r.error_code != Some(scheduler_proto::ErrorCode::PoolExhausted) {
        return None;
    }
    let e = &r.explain;
    let has_detail = |needles: &[&str], allowed: &[R]| {
        if !e.order.is_empty() || e.excluded.is_empty() {
            return false;
        }
        if e.excluded
            .iter()
            .any(|x| matches!(x.reason, R::NodeCooldown | R::ModelCooldown))
        {
            return false;
        }
        e.excluded.iter().any(|x| {
            allowed.contains(&x.reason) && {
                let d = x.detail.to_lowercase();
                needles.iter().any(|n| d.contains(n))
            }
        })
    };
    if has_detail(
        &["fable_requires_max"],
        &[R::ModelUnsupported, R::QuotaExhausted],
    ) {
        return Some("fable_requires_max");
    }
    if has_detail(
        &["quota_guard_request_too_large", "large_cold"],
        &[R::QuotaExhausted, R::NewSessionBlocked],
    ) {
        return Some("quota_guard_request_too_large");
    }
    let any_gemini_node = e.excluded.iter().any(|x| x.node.starts_with("gemini_env:"));
    if (gemini_request || any_gemini_node)
        && vm2_sched_helpers::dataplane::gemini::gemini_quota_exhausted_from_explain(e)
    {
        return Some("gemini_quota_exhausted");
    }
    None
}

fn failure(e: &scheduler_proto::ScheduleError) -> SchedulerFailure {
    SchedulerFailure::Api {
        status: e.http_status_code(),
        code: serde_json::to_value(e.code())
            .ok()
            .and_then(|v| v.as_str().map(str::to_owned))
            .unwrap_or_default(),
        message: e.to_string(),
        retry_after_sec: e.retry_after_sec().map(|s| s as f64),
        explain: e
            .explain()
            .and_then(|x| serde_json::to_value(x).ok())
            .map(Box::new),
    }
}

#[async_trait]
impl SchedulerControl for EngineSchedulerControl {
    async fn api_key_by_id(&self, id: &str) -> Option<Value> {
        let rec = self.store.api_keys().get_by_id(id).await.ok().flatten()?;
        serde_json::to_value(rec).ok()
    }

    /// Authenticate a raw API key via `GatewayStore::auth` (same hash + owner status rules as the
    /// data plane), returning the full PG API key row.
    async fn authenticate_key(&self, raw: &str) -> Option<Value> {
        let token = raw.trim();
        if token.is_empty() {
            return None;
        }
        let rec = self
            .gateway_store
            .auth
            .authenticate_api_key(token)
            .await
            .ok()
            .flatten()?;
        if rec.key_mode == gateway_store::KeyMode::ImageOnly
            || gateway_store::auth::is_synthetic_auth_key_id(&rec.id)
        {
            return None;
        }
        self.api_key_by_id(&rec.id).await
    }

    /// Real key-pool access resolution matching `key-scope.mjs:936` (`resolvePoolAccessForKey`)
    /// over PG `scheduler_pools`, `key_pool_bindings`, `scheduler_pool_members`, slot owners, and
    /// Gemini owners.
    async fn pool_access(
        &self,
        key: Option<&Value>,
        api_key_kind: &str,
        requested_pool_id: Option<&str>,
        model: &str,
        owner_scope: &Value,
    ) -> Value {
        let is_master = api_key_kind == "master" || key.is_none();
        let req_pool = requested_pool_id
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        let req_model = model.trim();
        let scope = parse_owner_scope(owner_scope);

        let key_id = key.and_then(|k| trimmed(k.get("id"))).unwrap_or_default();
        if key.is_some_and(|k| k["access_mode"].is_string()) {
            let denied = || json!({"ok":false,"status":403,"code":"pool_forbidden","message":"当前密钥没有可用的授权资源"});
            let Ok(Some(auth)) = self
                .gateway_store
                .auth
                .load_key_by_id_from_db(&key_id)
                .await
            else {
                return denied();
            };
            if !req_model.is_empty() && !auth.allows_model(req_model) {
                return denied();
            }
            let family = match vm2_panel::p10::scheduler::infer_model_family(req_model, "") {
                "claude" => scheduler_proto::ModelFamily::Claude,
                "openai" => scheduler_proto::ModelFamily::Openai,
                "gemini" => scheduler_proto::ModelFamily::Gemini,
                _ => scheduler_proto::ModelFamily::Other,
            };
            let routes = auth.resource_routes(
                &self.engine.config_snapshot().raw,
                req_pool.as_deref(),
                Some(family),
                false,
            );
            if routes.is_empty() {
                return denied();
            }
            let (origin, scope) = auth.resource_scheduler_scope(
                routes,
                scheduler_proto::ApiKeyScope {
                    allowed_models: auth.effective_scheduler_allowed_models(req_model),
                    ..Default::default()
                },
            );
            return json!({"ok":true,"status":200,"mode":"strict_pool","legacy":false,"isDowngraded":false,
                "originPool":{"id":origin},"effectivePool":{"id":origin},"allowedPoolIds":scope.allowed_pool_ids,
                "allowedModels":scope.allowed_models,"resourceScope":scope});
        }
        let allowed_models = if is_master {
            Vec::new()
        } else {
            parse_key_allowed_models(key.and_then(|k| k.get("allowed_models")))
        };
        let strict =
            !is_master && key.and_then(|k| s(k.get("pool_binding_mode"))) == Some("strict_pool");
        let mode = if strict {
            "strict_pool"
        } else {
            "legacy_scope"
        };

        let mut bindings = if !is_master && !key_id.is_empty() {
            self.store
                .scheduler_pools()
                .list_bindings_by_key(&key_id)
                .await
                .unwrap_or_default()
        } else {
            Vec::new()
        };
        bindings.sort_by(|a, b| {
            b.is_default
                .cmp(&a.is_default)
                .then_with(|| a.pool_id.cmp(&b.pool_id))
        });

        let mut allowed_pool_ids: Vec<String> = Vec::new();
        for b in &bindings {
            if !b.pool_id.is_empty() && !allowed_pool_ids.contains(&b.pool_id) {
                allowed_pool_ids.push(b.pool_id.clone());
            }
        }
        let legacy_pool = if is_master
            || key
                .and_then(|k| s(k.get("group_type")))
                .is_some_and(|g| g.trim().eq_ignore_ascii_case("gemini"))
        {
            None
        } else {
            pool_id_of(key.and_then(|k| s(k.get("vm_pool_id"))))
        };
        let default_pool = if is_master {
            None
        } else {
            key.and_then(|k| trimmed(k.get("default_pool_id")))
                .or_else(|| {
                    bindings
                        .iter()
                        .find(|b| b.is_default)
                        .map(|b| b.pool_id.clone())
                })
                .or(legacy_pool)
        };
        if let Some(d) = &default_pool {
            if !allowed_pool_ids.contains(d) {
                allowed_pool_ids.push(d.clone());
            }
        }

        // Determine target pool id: requested > default > first allowed.
        let target_pool_id = req_pool
            .clone()
            .or_else(|| default_pool.clone())
            .or_else(|| allowed_pool_ids.first().cloned());

        // Legacy key without any pool binding and no requested pool -> legacy_scope pass-through.
        if !strict && target_pool_id.is_none() {
            if !req_model.is_empty()
                && !allowed_models.is_empty()
                && !key_allows_model(&allowed_models, req_model)
            {
                return json!({
                    "ok": false,
                    "status": 403,
                    "code": "pool_unavailable",
                    "reason": "model_not_allowed",
                    "message": format!("API 密钥不允许使用模型 {req_model}"),
                    "originPool": null,
                    "effectivePool": null,
                });
            }
            return json!({
                "ok": true,
                "status": 200,
                "code": null,
                "mode": "legacy_scope",
                "legacy": true,
                "isDowngraded": false,
                "originPool": null,
                "effectivePool": null,
                "allowedPoolIds": [],
                "allowedModels": allowed_models,
            });
        }

        // Strict pool mode requires at least one bound pool.
        let Some(pool_id) = target_pool_id else {
            return json!({
                "ok": false,
                "status": 403,
                "code": "pool_unbound",
                "message": "API 密钥未绑定任何可用账号池",
                "originPool": null,
                "effectivePool": null,
            });
        };

        // Check whether this key is allowed to access the requested pool.
        if !is_master
            && strict
            && !pool_id.starts_with("__virtual_")
            && !allowed_pool_ids.iter().any(|p| p == &pool_id)
        {
            return json!({
                "ok": false,
                "status": 403,
                "code": "pool_forbidden",
                "message": format!("API 密钥无权访问账号池 {pool_id}"),
                "originPool": null,
                "effectivePool": null,
            });
        }

        // Validate key-level allowed_models.
        if !req_model.is_empty()
            && !allowed_models.is_empty()
            && !key_allows_model(&allowed_models, req_model)
        {
            return json!({
                "ok": false,
                "status": 403,
                "code": "pool_unavailable",
                "reason": "model_not_allowed",
                "message": format!("API 密钥不允许使用模型 {req_model}"),
                "originPool": null,
                "effectivePool": null,
            });
        }

        // Virtual pools bypass named PG pool lookup.
        if pool_id.starts_with("__virtual_") {
            let pool_ref = json!({ "id": pool_id });
            return json!({
                "ok": true,
                "status": 200,
                "code": null,
                "mode": mode,
                "legacy": false,
                "isDowngraded": false,
                "originPool": pool_ref,
                "effectivePool": pool_ref,
                "allowedPoolIds": allowed_pool_ids,
                "allowedMembers": [],
                "allowedModels": allowed_models,
                "allowUnprefixedGemini3p": false,
            });
        }

        let pool = match self.store.scheduler_pools().get(&pool_id).await {
            Ok(Some(p)) => p,
            _ => {
                return json!({
                    "ok": false,
                    "status": 404,
                    "code": "pool_not_found",
                    "message": format!("账号池 {pool_id} 不存在"),
                    "originPool": null,
                    "effectivePool": null,
                });
            }
        };
        if !pool.enabled {
            return json!({
                "ok": false,
                "status": 403,
                "code": "pool_disabled",
                "message": format!("账号池 {pool_id} 已禁用"),
                "originPool": null,
                "effectivePool": null,
            });
        }

        let members = self
            .store
            .scheduler_pools()
            .list_members(&pool.id)
            .await
            .unwrap_or_default();
        let vm_owners = self.vm_owner_map().await;
        let gemini_owners: BTreeMap<String, String> = self
            .store
            .gemini_owners()
            .owner_map()
            .await
            .unwrap_or_default();

        let mut allowed_members = Vec::new();
        for m in &members {
            let member_owner: Option<&str> = match m.node_type.as_str() {
                "claude_vm" | "codex_vm" => vm_owners.get(&m.node_id).and_then(|o| o.as_deref()),
                "gemini_env" => gemini_owners.get(&m.node_id).map(String::as_str),
                _ => None,
            };
            if is_master || owner_matches(&scope, member_owner) {
                allowed_members.push(json!({
                    "node_type": m.node_type,
                    "node_id": m.node_id,
                    "enabled": m.enabled,
                }));
            }
        }

        let allow_unprefixed_gemini_3p = pool.provider_scope.eq_ignore_ascii_case("gemini");
        let pool_ref = json!({ "id": pool.id, "name": pool.name, "slug": pool.slug });
        json!({
            "ok": true,
            "status": 200,
            "code": null,
            "mode": mode,
            "legacy": false,
            "isDowngraded": false,
            "originPool": pool_ref,
            "effectivePool": pool_ref,
            "allowedPoolIds": allowed_pool_ids,
            "allowedMembers": allowed_members,
            "allowedModels": allowed_models,
            "allowUnprefixedGemini3p": allow_unprefixed_gemini_3p,
        })
    }

    async fn explain_dispatch(&self, req: &Value) -> Result<Value, SchedulerFailure> {
        let body = self.acquire_request(req).await;
        let acq: scheduler_proto::AcquireRequest =
            serde_json::from_value(body).map_err(|e| SchedulerFailure::Api {
                status: 400,
                code: "bad_request".into(),
                message: e.to_string(),
                retry_after_sec: None,
                explain: None,
            })?;
        let gemini = acq.model_family == scheduler_proto::ModelFamily::Gemini
            || acq.protocol.starts_with("google");
        match self.engine.explain(acq).await {
            Ok(r) => {
                let mut v = serde_json::to_value(&r)
                    .map_err(|e| SchedulerFailure::Unavailable(e.to_string()))?;
                if let Some(code) = remap_exhausted_explain(&r, gemini) {
                    v["error_code"] = json!(code);
                }
                Ok(v)
            }
            Err(e) => Err(failure(&e)),
        }
    }

    fn config_version(&self) -> Value {
        json!(self.engine.health().config_version)
    }

    /// Engine unrest + (leader only) PG penalty row cleanup via `vm2_store::Store::scheduler_pools()`
    /// (zero raw SQL DML in `gateway-bin`).
    async fn unrest_node(
        &self,
        node_key: &str,
        model_scope: Option<String>,
    ) -> Result<Value, SchedulerFailure> {
        let key = node_key.trim().to_owned();
        let req: scheduler_proto::UnrestRequest = serde_json::from_value(json!({
            "node_key": key,
            "model_scope": model_scope,
            "clear_ban": true,
        }))
        .map_err(|e| SchedulerFailure::Unavailable(e.to_string()))?;
        let grant = self
            .engine
            .config_snapshot()
            .codex_grant(&key)
            .unwrap_or_default();
        let res = self.engine.unrest_for_grant(req, &grant);
        let mut db_cleared: u64 = 0;
        if self.role.is_leader() {
            if let Some((node_type, node_id)) = key.split_once(':') {
                let deleted = self
                    .store
                    .scheduler_pools()
                    .delete_node_penalties(node_type, node_id, model_scope.as_deref(), &grant)
                    .await;
                match deleted {
                    Ok(n) => db_cleared = n,
                    Err(e) => {
                        tracing::warn!(node_key = %key, error = %e, "unrest_db_clear failed")
                    }
                }
                // Lifting a Claude / Codex ban by hand also undoes the automatic stop. A Gemini
                // environment stays off until its own switch is turned on.
                if res.ok && matches!(node_type, "claude_vm" | "codex_vm") {
                    match self
                        .store
                        .remediation()
                        .finish_manual_enable(node_type, node_id, None)
                        .await
                    {
                        Ok(c) => {
                            if c.publish(self.store.cache().as_ref()) {
                                (self.on_resync)("manual_enable");
                            }
                        }
                        Err(e) => {
                            tracing::warn!(node_key = %key, error = %e, "manual enable was not recorded")
                        }
                    }
                }
            }
        }
        let mut out = serde_json::to_value(&res).unwrap_or_else(|_| json!({}));
        if let Some(o) = out.as_object_mut() {
            o.insert("unrested".into(), json!(res.ok));
            o.insert("db_cleared".into(), json!(db_cleared));
        }
        Ok(out)
    }
}

// ------------------------------------------------------------------------------ event stream

pub fn hub_event(ev: &scheduler_proto::SchedulerEvent) -> vm2_panel::streams::SchedulerEvent {
    vm2_panel::streams::SchedulerEvent {
        kind: serde_json::to_value(ev.kind)
            .ok()
            .and_then(|v| v.as_str().map(str::to_owned))
            .unwrap_or_default(),
        ts_ms: Some(ev.ts_ms as i64),
        pool_id: ev.pool_id.as_ref().map(|p| p.to_string()),
        node_key: ev.node_key.as_ref().map(|k| k.to_string()),
        request_id: ev.request_id.as_ref().map(|r| r.to_string()),
        detail: ev.detail.clone(),
        code: None,
        message: None,
    }
}

pub fn spawn_event_forwarder(
    rt: &tokio::runtime::Handle,
    engine: Arc<SchedulerEngine>,
    hub: Arc<vm2_panel::streams::SchedulerEventHub>,
    panel_state: Option<Arc<std::sync::OnceLock<vm2_panel::PanelState>>>,
) -> tokio::task::JoinHandle<()> {
    use tokio::sync::broadcast::error::RecvError;
    rt.spawn(async move {
        loop {
            let mut rx = match engine.subscribe_events(None) {
                Ok((backlog, rx)) => {
                    for ev in backlog {
                        hub.hub.publish(hub_event(&ev));
                    }
                    rx
                }
                Err(e) => {
                    tracing::warn!(error = %e, "scheduler event subscribe failed; retrying");
                    tokio::time::sleep(std::time::Duration::from_secs(1)).await;
                    continue;
                }
            };
            loop {
                match rx.recv().await {
                    Ok(ev) => {
                        let _ = hub.hub.publish(hub_event(&ev));
                        if let Some(ps) = panel_state.as_ref().and_then(|s| s.get()) {
                            ps.pool_stream.notify_seat_change();
                        }
                    }
                    Err(RecvError::Lagged(_)) => continue,
                    Err(RecvError::Closed) => break,
                }
            }
            tokio::time::sleep(std::time::Duration::from_secs(1)).await;
        }
    })
}
