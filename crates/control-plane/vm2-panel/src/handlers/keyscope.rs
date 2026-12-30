//! Key scope / tier / pool-binding normalization for the panel write paths, on JS values.
//!
//! Ports `src/lib/admin/key-scope.mjs`: `parseAllowedVms` (:49), `normalizeGroupType` (:75),
//! `parsePoolId`/`poolIdOf` (:86-98), `normalizeKeyCategory` (:100), `normalizePermissionTier`
//! (:107), `keyScopeFromRecord` (:118), `normalizeKeyScope` (:397), `assertVmScope` (:458),
//! `keyTierPolicyFromRecord` (:477), `normalizeMultiTierKeyConfig` (:562),
//! `assertKeyResourceOwnership` (:623), `normalizePoolBindingMode`/`normalizeKeyPoolBindingInput`
//! (:698-773); `src/lib/admin/key-models.mjs` (`parseKeyAllowedModels`, `normalizeKeyAllowedModels`);
//! `src/lib/admin/resource-owner.mjs` (`ownerScopeFromApiKey`, owner matching);
//! `src/lib/vm/vm-kind.mjs` (`isCodexVm` for `vmGroupType`).
//!
//! Records are JSON objects shaped like Node's `{ ...row }` so `rec.x ?? y` reads the same.

use super::jsval::{is_nullish, js_len};
use crate::jscompat_local::{js_string, js_trim, truthy};
use regex::Regex;
use serde_json::{Map, Value, json};
use std::collections::BTreeMap;
use std::sync::LazyLock;

/// A thrown `Object.assign(new Error(message), { code, status? })`.
#[derive(Clone, Debug, PartialEq)]
pub struct KeyError {
    pub code: Option<String>,
    pub message: String,
    pub status: Option<u16>,
}

impl KeyError {
    pub fn new(code: &str, message: impl Into<String>) -> Self {
        Self {
            code: Some(code.to_owned()),
            message: message.into(),
            status: None,
        }
    }
    pub fn with_status(mut self, status: u16) -> Self {
        self.status = Some(status);
        self
    }
    /// A plain `Error` without a code (e.g. `RangeError: Invalid time value`).
    pub fn plain(message: impl Into<String>) -> Self {
        Self {
            code: None,
            message: message.into(),
            status: None,
        }
    }
}

pub type KResult<T> = Result<T, KeyError>;

static POOL_ID_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^pool_[a-f0-9]{8}$").expect("pool id regex"));

pub fn is_pool_id(s: &str) -> bool {
    POOL_ID_RE.is_match(s) && !s.ends_with('\n')
}

pub fn get<'a>(o: &'a Value, k: &str) -> Option<&'a Value> {
    o.as_object().and_then(|m| m.get(k))
}

pub fn has_own(o: &Value, k: &str) -> bool {
    o.as_object().is_some_and(|m| m.contains_key(k))
}

/// `String(v || '').trim() || null`.
pub fn normalize_owner_id(v: Option<&Value>) -> Option<String> {
    if !truthy(v) {
        return None;
    }
    let s = js_trim(&js_string(v)).to_owned();
    (!s.is_empty()).then_some(s)
}

/// Keep legacy JS coercion for arrays and numbers, then match the key auth reader.
pub fn normalize_key_owner_id(v: Option<&Value>) -> Option<String> {
    if !truthy(v) {
        return None;
    }
    let raw = js_string(v);
    let owner = gateway_store::canonical_key_owner(&raw);
    (!owner.is_empty()).then(|| owner.to_owned())
}

fn empty_or_null(v: Option<&Value>) -> bool {
    matches!(v, None | Some(Value::Null)) || v == Some(&Value::String(String::new()))
}

/// `parseAllowedVms(value)`.
pub fn parse_allowed_vms(v: Option<&Value>) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let mut push = |s: String| {
        if !s.is_empty() && !out.contains(&s) {
            out.push(s);
        }
    };
    match v {
        Some(Value::Array(items)) => {
            for it in items {
                let s = if truthy(Some(it)) {
                    js_trim(&js_string(Some(it))).to_owned()
                } else {
                    String::new()
                };
                push(s);
            }
            out
        }
        _ if empty_or_null(v) => Vec::new(),
        Some(other) => {
            let text = js_trim(&js_string(Some(other))).to_owned();
            if text.is_empty() {
                return Vec::new();
            }
            if text.starts_with('[') {
                return match serde_json::from_str::<Value>(&text) {
                    Ok(parsed @ Value::Array(_)) => parse_allowed_vms(Some(&parsed)),
                    Ok(_) => text.split(',').map(|p| js_trim(p).to_owned()).fold(
                        Vec::new(),
                        |mut acc, s| {
                            if !s.is_empty() && !acc.contains(&s) {
                                acc.push(s);
                            }
                            acc
                        },
                    ),
                    Err(_) => Vec::new(),
                };
            }
            for p in text.split(',') {
                push(js_trim(p).to_owned());
            }
            out
        }
        None => Vec::new(),
    }
}

/// `normalizeGroupType(value, { fallback })`.
pub fn normalize_group_type(v: Option<&Value>, fallback: Option<&str>) -> Option<String> {
    if empty_or_null(v) {
        return fallback.map(str::to_owned);
    }
    if v == Some(&json!("pool")) {
        return None;
    }
    let s = js_trim(&js_string(v)).to_lowercase();
    match s.as_str() {
        "all" => Some("all".into()),
        "anthropic" | "claude" => Some("anthropic".into()),
        "openai" | "gpt" | "codex" => Some("openai".into()),
        "gemini" => Some("gemini".into()),
        _ => None,
    }
}

/// `parsePoolId(value)`.
fn parse_pool_id(v: Option<&Value>) -> KResult<Option<String>> {
    if empty_or_null(v) {
        return Ok(None);
    }
    let id = js_trim(&js_string(v)).to_owned();
    if !is_pool_id(&id) {
        return Err(KeyError::new("invalid_vm_pool_id", "账号池 id 无效"));
    }
    Ok(Some(id))
}

/// `poolIdOf(value)`.
pub fn pool_id_of(v: Option<&Value>) -> Option<String> {
    let id = if truthy(v) {
        js_trim(&js_string(v)).to_owned()
    } else {
        String::new()
    };
    is_pool_id(&id).then_some(id)
}

fn enum_of(v: Option<&Value>, fallback: Option<&str>, allowed: &[&str]) -> Option<String> {
    if empty_or_null(v) {
        return fallback.map(str::to_owned);
    }
    let s = js_trim(&js_string(v)).to_lowercase();
    allowed.contains(&s.as_str()).then_some(s)
}

/// `normalizeKeyCategory(value, { fallback })`.
pub fn normalize_key_category(v: Option<&Value>, fallback: Option<&str>) -> Option<String> {
    enum_of(v, fallback, &["oauth", "api", "all"])
}

/// `normalizePermissionTier(value, { fallback })`.
pub fn normalize_permission_tier(v: Option<&Value>, fallback: Option<&str>) -> Option<String> {
    enum_of(v, fallback, &["platform", "tenant", "resource"])
}

/// `normalizePoolBindingMode(value, { fallback })`.
pub fn normalize_pool_binding_mode(v: Option<&Value>, fallback: Option<&str>) -> Option<String> {
    enum_of(v, fallback, &["strict_pool", "legacy_scope"])
}

/// `keyScopeFromRecord(rec)` (permission_tier only when not platform).
pub fn key_scope_from_record(rec: Option<&Value>) -> Map<String, Value> {
    let mut out = Map::new();
    let Some(rec) = rec.filter(|r| r.is_object()) else {
        out.insert("group_type".into(), json!("all"));
        out.insert("allowed_vms".into(), json!([]));
        out.insert("vm_pool_id".into(), Value::Null);
        return out;
    };
    let group_type =
        normalize_group_type(get(rec, "group_type"), Some("all")).unwrap_or_else(|| "all".into());
    let vm_pool_id = pool_id_of(get(rec, "vm_pool_id"));
    let owner_id = normalize_key_owner_id(get(rec, "owner_id"));
    let explicit = normalize_permission_tier(get(rec, "permission_tier"), None);
    let mut tier = explicit.unwrap_or_else(|| {
        if owner_id.is_some() {
            "tenant".into()
        } else {
            "platform".into()
        }
    });
    if owner_id.is_some() && tier == "platform" {
        tier = "tenant".into();
    }
    let pinned = parse_allowed_vms(get(rec, "allowed_vms"));
    let keep_all = tier == "resource" && group_type == "all" && !pinned.is_empty();
    let vms =
        if vm_pool_id.is_some() || group_type == "gemini" || (group_type == "all" && !keep_all) {
            Vec::new()
        } else {
            pinned
        };
    out.insert("group_type".into(), json!(group_type));
    out.insert("allowed_vms".into(), json!(vms));
    out.insert("vm_pool_id".into(), json!(vm_pool_id));
    if tier != "platform" {
        out.insert("permission_tier".into(), json!(tier));
    }
    out
}

/// A normalized scope (`{ group_type, allowed_vms, vm_pool_id }`).
#[derive(Clone, Debug, PartialEq)]
pub struct Scope {
    pub group_type: String,
    pub allowed_vms: Vec<String>,
    pub vm_pool_id: Option<String>,
}

/// `normalizeKeyScope(input, { partial, current, isApi })`.
pub fn normalize_key_scope(
    input: &Value,
    partial: bool,
    current: Option<&Value>,
    is_api: bool,
) -> KResult<Option<Scope>> {
    let gt_in = get(input, "group_type");
    let has_type = !empty_or_null(gt_in);
    let has_vms = !is_nullish(get(input, "allowed_vms"));
    let has_pool = has_own(input, "vm_pool_id");
    let base = key_scope_from_record(current);
    let base_gt = base["group_type"].as_str().unwrap_or("all").to_owned();
    let base_vms: Vec<String> =
        serde_json::from_value(base["allowed_vms"].clone()).unwrap_or_default();
    let base_pool = base["vm_pool_id"].as_str().map(str::to_owned);
    let mut group_type = if !partial && !has_type {
        "all".to_owned()
    } else {
        base_gt
    };
    if has_type {
        match normalize_group_type(gt_in, None) {
            Some(g) => group_type = g,
            None => {
                return Err(KeyError::new(
                    "invalid_group_type",
                    "group_type 只能是 all、anthropic、openai 或 gemini",
                ));
            }
        }
    }
    let cat_text = |v: Option<&Value>| -> String {
        if truthy(v) {
            js_trim(&js_string(v)).to_lowercase()
        } else {
            String::new()
        }
    };
    let cat_src = if truthy(get(input, "category")) {
        get(input, "category")
    } else {
        current.and_then(|c| get(c, "category"))
    };
    let api_mode = is_api || cat_text(cat_src) == "api";
    let mixed_mode = cat_text(cat_src) == "all";
    let tier_src = if is_nullish(get(input, "permission_tier")) {
        current.and_then(|c| get(c, "permission_tier"))
    } else {
        get(input, "permission_tier")
    };
    let effective_tier = normalize_permission_tier(tier_src, Some("platform")).unwrap_or_default();
    if group_type == "gemini" {
        if api_mode || (has_vms && !parse_allowed_vms(get(input, "allowed_vms")).is_empty()) {
            return Err(KeyError::new(
                "invalid_gemini_key_scope",
                "Gemini 密钥只能使用宿主机 OAuth 账号，不能绑定 VM 或 API 渠道",
            ));
        }
        if partial && !has_type && !has_vms && !has_pool {
            return Ok(None);
        }
        let vm_pool_id = if has_pool {
            parse_pool_id(get(input, "vm_pool_id"))?
        } else if has_type {
            None
        } else {
            base_pool
        };
        return Ok(Some(Scope {
            group_type,
            allowed_vms: Vec::new(),
            vm_pool_id,
        }));
    }
    if partial && !has_type && !has_vms && !has_pool {
        return Ok(None);
    }
    let mut allowed_vms = if has_vms {
        parse_allowed_vms(get(input, "allowed_vms"))
    } else if !partial && !has_type {
        Vec::new()
    } else {
        base_vms
    };
    let mut vm_pool_id = if has_pool {
        parse_pool_id(get(input, "vm_pool_id"))?
    } else {
        base_pool
    };
    if api_mode {
        return Ok(Some(Scope {
            group_type,
            allowed_vms: Vec::new(),
            vm_pool_id: None,
        }));
    }
    let manual = (has_type && group_type != "all") || (has_vms && !allowed_vms.is_empty());
    if !has_pool && manual {
        vm_pool_id = None;
    }
    if vm_pool_id.is_some() {
        return Ok(Some(Scope {
            group_type,
            allowed_vms: Vec::new(),
            vm_pool_id,
        }));
    }
    if group_type == "all" && effective_tier != "resource" {
        allowed_vms.clear();
    }
    let owner_src = if is_nullish(get(input, "owner_id")) {
        current.and_then(|c| get(c, "owner_id"))
    } else {
        get(input, "owner_id")
    };
    let allow_tenant_empty =
        effective_tier == "tenant" && normalize_key_owner_id(owner_src).is_some();
    if group_type != "all" && allowed_vms.is_empty() && !allow_tenant_empty && !mixed_mode {
        return Err(KeyError::new(
            "key_vms_required",
            "选择 anthropic 或 openai 时至少勾选一台 VM",
        ));
    }
    Ok(Some(Scope {
        group_type,
        allowed_vms,
        vm_pool_id: None,
    }))
}

/// `vmGroupType(vm)` via `normalizeVmKind` (vm-kind.mjs:34).
pub fn vm_group_type(vm: &Value) -> &'static str {
    let label = |k: &str| -> String {
        let v = get(vm, k);
        if truthy(v) {
            js_trim(&js_string(v)).to_lowercase()
        } else {
            String::new()
        }
    };
    let codex = |s: &str| {
        matches!(
            s,
            "openai" | "codex" | "codex_vm" | "openai_oauth" | "gpt" | "chatgpt"
        )
    };
    let claude = |s: &str| matches!(s, "anthropic" | "claude" | "claude_vm");
    let platform = label("platform");
    let family = label("family");
    let kind = {
        let k = label("kind");
        if !k.is_empty() {
            k
        } else {
            let c = label("credential_kind");
            if !c.is_empty() { c } else { label("node_type") }
        }
    };
    if codex(&platform) || codex(&family) || codex(&kind) {
        return "openai";
    }
    if claude(&platform) || claude(&family) || claude(&kind) {
        return "anthropic";
    }
    if get(vm, "codex_kernel") == Some(&Value::Bool(true))
        || (get(vm, "codex").is_some_and(Value::is_object) && !truthy(get(vm, "claude")))
    {
        return "openai";
    }
    if label("inference_engine") == "codex" {
        return "openai";
    }
    let rt = get(vm, "runtime").and_then(|r| get(r, "codex_kernel"));
    if truthy(rt) && js_trim(&js_string(rt)) == "1" {
        return "openai";
    }
    "anthropic"
}

/// `assertVmScope(vms, scope)`.
pub fn assert_vm_scope(vms: &[Value], scope: &Scope) -> KResult<()> {
    if scope.group_type == "gemini" || scope.vm_pool_id.is_some() {
        return Ok(());
    }
    if scope.group_type == "all" && scope.allowed_vms.is_empty() {
        return Ok(());
    }
    for id in &scope.allowed_vms {
        let Some(vm) = vms
            .iter()
            .find(|v| get(v, "id").and_then(Value::as_str) == Some(id))
        else {
            return Err(KeyError::new("key_vm_unknown", "所选 VM 不存在"));
        };
        if scope.group_type != "all" && vm_group_type(vm) != scope.group_type {
            return Err(KeyError::new("key_vm_mismatch", "所选 VM 不属于该分组"));
        }
    }
    Ok(())
}

/// `keyTierPolicyFromRecord(rec)`.
#[derive(Clone, Debug, PartialEq)]
pub struct TierPolicy {
    pub permission_tier: String,
    pub owner_id: Option<String>,
    pub category: String,
    pub group_type: String,
    pub allowed_vms: Vec<String>,
    pub vm_pool_id: Option<String>,
    pub api_endpoint_id: Option<String>,
    pub allowed_endpoints: Vec<String>,
    pub allowed_gemini_envs: Vec<String>,
}

pub fn key_tier_policy_from_record(rec: Option<&Value>) -> TierPolicy {
    let Some(rec) = rec.filter(|r| r.is_object()) else {
        return TierPolicy {
            permission_tier: "platform".into(),
            owner_id: None,
            category: "oauth".into(),
            group_type: "all".into(),
            allowed_vms: Vec::new(),
            vm_pool_id: None,
            api_endpoint_id: None,
            allowed_endpoints: Vec::new(),
            allowed_gemini_envs: Vec::new(),
        };
    };
    let owner_id = normalize_key_owner_id(get(rec, "owner_id"));
    let category = normalize_key_category(get(rec, "category"), Some("oauth"))
        .unwrap_or_else(|| "oauth".into());
    let group_type =
        normalize_group_type(get(rec, "group_type"), Some("all")).unwrap_or_else(|| "all".into());
    let vm_pool_id = pool_id_of(get(rec, "vm_pool_id"));
    let allowed_vms = if vm_pool_id.is_some() || group_type == "gemini" {
        Vec::new()
    } else {
        parse_allowed_vms(get(rec, "allowed_vms"))
    };
    let ep_cat = category == "api" || category == "all";
    let api_endpoint_id = if ep_cat {
        normalize_owner_id(get(rec, "api_endpoint_id"))
    } else {
        None
    };
    let mut allowed_endpoints = if ep_cat {
        parse_allowed_vms(get(rec, "allowed_endpoints"))
    } else {
        Vec::new()
    };
    if let Some(ep) = &api_endpoint_id {
        allowed_endpoints = if allowed_endpoints.is_empty() {
            vec![ep.clone()]
        } else {
            allowed_endpoints.into_iter().filter(|x| x == ep).collect()
        };
    }
    let allowed_gemini_envs =
        if category == "api" || (group_type != "gemini" && group_type != "all") {
            Vec::new()
        } else {
            parse_allowed_vms(get(rec, "allowed_gemini_envs"))
        };
    let mut tier =
        normalize_permission_tier(get(rec, "permission_tier"), None).unwrap_or_else(|| {
            if owner_id.is_some() {
                "tenant".into()
            } else {
                "platform".into()
            }
        });
    if owner_id.is_some() && tier == "platform" {
        tier = "tenant".into();
    }
    let vms = if tier == "resource" || group_type != "all" {
        allowed_vms
    } else {
        Vec::new()
    };
    TierPolicy {
        permission_tier: tier,
        owner_id,
        category,
        group_type,
        allowed_vms: vms,
        vm_pool_id,
        api_endpoint_id,
        allowed_endpoints,
        allowed_gemini_envs,
    }
}

/// `normalizeMultiTierKeyConfig(input, { partial, current })`.
#[derive(Clone, Debug, PartialEq)]
pub struct TierConfig {
    pub permission_tier: String,
    pub owner_id: Option<String>,
    pub category: String,
    pub allowed_endpoints: Vec<String>,
    pub allowed_gemini_envs: Vec<String>,
}

pub fn normalize_multi_tier_key_config(
    input: &Value,
    partial: bool,
    current: Option<&Value>,
) -> KResult<TierConfig> {
    let cur = key_tier_policy_from_record(current);
    let has_tier =
        has_own(input, "permission_tier") && !empty_or_null(get(input, "permission_tier"));
    let has_owner = has_own(input, "owner_id");
    let has_cat = has_own(input, "category") && !empty_or_null(get(input, "category"));
    let has_endpoints = has_own(input, "allowed_endpoints");
    let has_gemini = has_own(input, "allowed_gemini_envs");
    let category = if has_cat {
        normalize_key_category(get(input, "category"), None)
    } else {
        Some(cur.category.clone())
    };
    let Some(category) = category else {
        return Err(KeyError::new(
            "invalid_key_category",
            "category 只能是 oauth、api 或 all",
        ));
    };
    let owner_id = if has_owner {
        normalize_key_owner_id(get(input, "owner_id"))
    } else {
        cur.owner_id.clone()
    };
    let tier = if has_tier {
        normalize_permission_tier(get(input, "permission_tier"), None)
    } else if partial {
        Some(cur.permission_tier.clone())
    } else if owner_id.is_some() {
        Some("tenant".into())
    } else {
        Some("platform".into())
    };
    let Some(mut tier) = tier else {
        return Err(KeyError::new(
            "invalid_permission_tier",
            "permission_tier 只能是 platform、tenant 或 resource",
        ));
    };
    if tier == "platform" && owner_id.is_some() {
        if has_tier {
            return Err(KeyError::new(
                "invalid_permission_tier",
                "platform 层级密钥不能绑定租户 owner_id",
            ));
        }
        tier = "tenant".into();
    }
    let user_src = if is_nullish(get(input, "user_id")) {
        current.and_then(|c| get(c, "user_id"))
    } else {
        get(input, "user_id")
    };
    if tier == "tenant" && owner_id.is_none() && normalize_owner_id(user_src).is_none() {
        return Err(KeyError::new(
            "key_owner_required",
            "tenant 层级密钥必须指定 owner_id",
        ));
    }
    let allowed_endpoints = if category == "oauth" {
        Vec::new()
    } else if has_endpoints {
        parse_allowed_vms(get(input, "allowed_endpoints"))
    } else {
        cur.allowed_endpoints.clone()
    };
    let eff_group_type = if has_own(input, "group_type") && !empty_or_null(get(input, "group_type"))
    {
        normalize_group_type(get(input, "group_type"), Some(&cur.group_type))
            .unwrap_or_else(|| cur.group_type.clone())
    } else if partial {
        cur.group_type.clone()
    } else {
        "all".to_owned()
    };
    let allowed_gemini_envs =
        if category == "api" || matches!(eff_group_type.as_str(), "openai" | "anthropic") {
            Vec::new()
        } else if has_gemini {
            parse_allowed_vms(get(input, "allowed_gemini_envs"))
        } else {
            cur.allowed_gemini_envs.clone()
        };
    Ok(TierConfig {
        permission_tier: tier,
        owner_id,
        category,
        allowed_endpoints,
        allowed_gemini_envs,
    })
}

/// `ownerScopeFromApiKey(record, { ownerRole })` -> `None` = platform, `Some(None)` = none,
/// `Some(Some(id))` = user.
#[derive(Clone, Debug, PartialEq)]
pub enum OwnerScope {
    Platform,
    Nobody,
    User(String),
}

pub fn owner_scope_from_api_key(
    owner_id: Option<&str>,
    user_id: Option<&Value>,
    permission_tier: &str,
    owner_role: &str,
) -> OwnerScope {
    if let Some(o) = owner_id
        .map(gateway_store::canonical_key_owner)
        .filter(|s| !s.is_empty())
    {
        return OwnerScope::User(o.to_owned());
    }
    let tier = js_trim(permission_tier).to_lowercase();
    let user = normalize_owner_id(user_id);
    let admin_role = matches!(
        js_trim(owner_role).to_lowercase().as_str(),
        "admin" | "super"
    );
    match user {
        None if tier == "tenant" => OwnerScope::Nobody,
        None => OwnerScope::Platform,
        Some(_) if admin_role && tier == "tenant" => OwnerScope::Nobody,
        Some(_) if admin_role => OwnerScope::Platform,
        Some(u) => OwnerScope::User(u),
    }
}

fn owner_matches(owner: Option<&str>, scope: &OwnerScope) -> bool {
    let owner = owner.map(js_trim).filter(|s| !s.is_empty());
    match scope {
        OwnerScope::Platform => owner.is_none(),
        OwnerScope::User(u) => owner == Some(u.as_str()),
        OwnerScope::Nobody => false,
    }
}

/// `assertKeyResourceOwnership({ vms, endpoints, geminiOwnerMap, policy, ownerScope })`.
pub fn assert_key_resource_ownership(
    vms: &[Value],
    endpoints: &[Value],
    gemini_owner_map: &BTreeMap<String, String>,
    policy: &TierPolicy,
    default_pool_id: Option<&str>,
    allowed_pool_ids: &[String],
    scope: &OwnerScope,
) -> KResult<()> {
    if policy.permission_tier == "resource" {
        let any = !policy.allowed_vms.is_empty()
            || policy.vm_pool_id.is_some()
            || default_pool_id.is_some_and(|d| !d.is_empty())
            || !allowed_pool_ids.is_empty()
            || policy.api_endpoint_id.is_some()
            || !policy.allowed_endpoints.is_empty()
            || !policy.allowed_gemini_envs.is_empty();
        if !any {
            return Err(KeyError::new(
                "key_resources_required",
                "resource 层级密钥必须至少绑定一个 VM、API 渠道或 Gemini 环境",
            )
            .with_status(400));
        }
    }
    for id in &policy.allowed_vms {
        let Some(vm) = vms
            .iter()
            .find(|v| get(v, "id").and_then(Value::as_str) == Some(id))
        else {
            return Err(
                KeyError::new("key_vm_unknown", format!("所选 VM 不存在: {id}")).with_status(400),
            );
        };
        let owner = normalize_owner_id(get(vm, "owner_user_id"));
        if !owner_matches(owner.as_deref(), scope) {
            return Err(KeyError::new(
                "scope_owner_mismatch",
                format!("无权绑定非本归属域的 VM: {id}"),
            )
            .with_status(403));
        }
    }
    let mut ep_ids: Vec<&String> = policy.allowed_endpoints.iter().collect();
    if let Some(ep) = &policy.api_endpoint_id {
        if !ep_ids.contains(&ep) {
            ep_ids.push(ep);
        }
    }
    for id in ep_ids {
        let Some(ep) = endpoints
            .iter()
            .find(|e| get(e, "id").and_then(Value::as_str) == Some(id.as_str()))
        else {
            return Err(KeyError::new(
                "api_endpoint_unavailable",
                format!("所选 API 渠道不存在: {id}"),
            )
            .with_status(400));
        };
        let owner = normalize_owner_id(get(ep, "owner_user_id"));
        if !owner_matches(owner.as_deref(), scope) {
            return Err(KeyError::new(
                "scope_owner_mismatch",
                format!("无权绑定非本归属域的 API 渠道: {id}"),
            )
            .with_status(403));
        }
    }
    for env in &policy.allowed_gemini_envs {
        let owner = gemini_owner_map.get(env).map(String::as_str);
        if !owner_matches(owner, scope) {
            return Err(KeyError::new(
                "scope_owner_mismatch",
                format!("无权绑定非本归属域的 Gemini 环境: {env}"),
            )
            .with_status(403));
        }
    }
    Ok(())
}

/// `normalizeKeyPoolBindingInput(body, { current, poolsRepo, partial })` output.
#[derive(Clone, Debug, PartialEq)]
pub struct PoolBinding {
    pub pool_binding_mode: String,
    pub default_pool_id: Option<String>,
    pub allowed_pool_ids: Vec<String>,
}

pub fn valid_image_pool_id(id: &str) -> bool {
    (1..=128).contains(&id.len())
        && id.as_bytes()[0].is_ascii_alphanumeric()
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'))
}

/// Validate the submitted set before legacy normalization can add a missing default.
/// `all_resources` binds no pool: the gateway routes over every image-capable pool it knows.
pub fn image_pool_binding(
    mode: Option<&str>,
    default: Option<&str>,
    pools: &[String],
) -> KResult<PoolBinding> {
    if mode == Some(gateway_store::IMAGE_ALL_RESOURCES) {
        if default.is_some() || !pools.is_empty() {
            return Err(KeyError::new(
                "invalid_image_pool_binding",
                "全部可用资源模式不能指定账号池",
            )
            .with_status(422));
        }
        return Ok(PoolBinding {
            pool_binding_mode: gateway_store::IMAGE_ALL_RESOURCES.into(),
            default_pool_id: None,
            allowed_pool_ids: Vec::new(),
        });
    }
    let default = default.unwrap_or_default();
    if mode != Some("strict_pool")
        || !pools.iter().any(|id| id == default)
        || pools.iter().any(|id| !valid_image_pool_id(id))
    {
        return Err(
            KeyError::new("invalid_image_pool_binding", "默认池必须在已选生图池中")
                .with_status(422),
        );
    }
    let mut allowed_pool_ids = pools.to_vec();
    allowed_pool_ids.sort();
    allowed_pool_ids.dedup();
    Ok(PoolBinding {
        pool_binding_mode: "strict_pool".into(),
        default_pool_id: Some(default.into()),
        allowed_pool_ids,
    })
}

/// `cur_bindings` = `poolsRepo.listBindingsByKey(current.id)` pool ids; `pool_exists` = `poolsRepo.get`.
pub fn normalize_key_pool_binding_input(
    body: &Value,
    current: Option<&Value>,
    cur_bindings: &[String],
    partial: bool,
    pool_exists: &dyn Fn(&str) -> bool,
) -> KResult<Option<PoolBinding>> {
    let empty = Value::Object(Map::new());
    let obj = if body.is_object() { body } else { &empty };
    let has_mode = has_own(obj, "pool_binding_mode");
    let has_default = has_own(obj, "default_pool_id");
    let has_allowed = has_own(obj, "allowed_pool_ids");
    let has_legacy = has_own(obj, "vm_pool_id");
    if partial && !has_mode && !has_default && !has_allowed && !has_legacy {
        return Ok(None);
    }
    let cur_default = {
        let d = current.and_then(|c| get(c, "default_pool_id"));
        let v = if truthy(d) {
            d
        } else {
            current.and_then(|c| get(c, "vm_pool_id"))
        };
        let s = if truthy(v) {
            js_trim(&js_string(v)).to_owned()
        } else {
            String::new()
        };
        if s.is_empty() {
            cur_bindings.first().cloned()
        } else {
            Some(s)
        }
    };
    let cur_mode = normalize_pool_binding_mode(
        current.and_then(|c| get(c, "pool_binding_mode")),
        Some("legacy_scope"),
    )
    .unwrap_or_else(|| "legacy_scope".into());
    let mode = if has_mode {
        normalize_pool_binding_mode(get(obj, "pool_binding_mode"), None)
    } else if partial {
        Some(cur_mode.clone())
    } else {
        Some("legacy_scope".into())
    };
    let Some(mode) = mode else {
        return Err(KeyError::new(
            "invalid_pool_binding_mode",
            "pool_binding_mode 只能是 strict_pool 或 legacy_scope",
        )
        .with_status(400));
    };
    let switching_to_legacy = has_mode
        && mode == "legacy_scope"
        && cur_mode == "strict_pool"
        && !has_default
        && !has_allowed
        && !has_legacy;
    let raw_default: Option<Value> = if switching_to_legacy {
        None
    } else if has_default {
        get(obj, "default_pool_id").cloned()
    } else if has_legacy {
        get(obj, "vm_pool_id").cloned()
    } else if partial {
        cur_default.map(Value::String)
    } else {
        None
    };
    let mut default_pool_id = match raw_default.as_ref() {
        None | Some(Value::Null) => None,
        Some(v) => {
            let s = js_trim(&js_string(Some(v))).to_owned();
            (!s.is_empty()).then_some(s)
        }
    };
    let mut allowed = if switching_to_legacy {
        Vec::new()
    } else if has_allowed {
        parse_allowed_vms(get(obj, "allowed_pool_ids"))
    } else if partial {
        cur_bindings.to_vec()
    } else {
        Vec::new()
    };
    if has_legacy && !has_allowed && !has_default {
        allowed = default_pool_id.iter().cloned().collect();
    }
    if let Some(d) = &default_pool_id {
        if !allowed.contains(d) {
            allowed.insert(0, d.clone());
        }
    }
    if default_pool_id.is_none() && !allowed.is_empty() {
        default_pool_id = Some(allowed[0].clone());
    }
    if mode == "strict_pool" && default_pool_id.is_none() && allowed.is_empty() {
        return Err(KeyError::new(
            "pool_binding_required",
            "strict_pool 模式下必须至少绑定一个分组池",
        )
        .with_status(400));
    }
    for pid in &allowed {
        if !pool_exists(pid) {
            return Err(
                KeyError::new("pool_not_found", format!("分组池不存在: {pid}")).with_status(400),
            );
        }
    }
    Ok(Some(PoolBinding {
        pool_binding_mode: mode,
        default_pool_id,
        allowed_pool_ids: allowed,
    }))
}

/// `parseKeyAllowedModels(value)`.
pub fn parse_key_allowed_models(v: Option<&Value>) -> Vec<String> {
    let parsed;
    let list = match v {
        Some(Value::String(s)) => {
            let text = if s.is_empty() { "[]" } else { s.as_str() };
            match serde_json::from_str::<Value>(text) {
                Ok(p) => {
                    parsed = p;
                    &parsed
                }
                Err(_) => return Vec::new(),
            }
        }
        Some(other) => other,
        None => return Vec::new(),
    };
    let Some(items) = list.as_array() else {
        return Vec::new();
    };
    dedupe_models(
        items
            .iter()
            .filter_map(Value::as_str)
            .map(|s| js_trim(s).to_owned())
            .filter(|s| !s.is_empty())
            .collect(),
    )
}

fn dedupe_models(names: Vec<String>) -> Vec<String> {
    let mut seen: Vec<String> = Vec::new();
    let mut out = Vec::new();
    for n in names {
        let k = n.to_lowercase();
        if seen.contains(&k) {
            continue;
        }
        seen.push(k);
        out.push(n);
    }
    out
}

/// `normalizeKeyAllowedModels(value)`.
pub fn normalize_key_allowed_models(v: Option<&Value>) -> KResult<Vec<String>> {
    let invalid = |m: &str| KeyError::new("invalid_allowed_models", m);
    let items = match v {
        None | Some(Value::Null) => return Ok(Vec::new()),
        Some(Value::Array(items)) => items,
        Some(_) => return Err(invalid("allowed_models 必须是字符串数组")),
    };
    let mut names = Vec::new();
    for it in items {
        let Some(s) = it.as_str() else {
            return Err(invalid("allowed_models 必须是字符串数组"));
        };
        let name = js_trim(s).to_owned();
        if name.is_empty() {
            continue;
        }
        if js_len(&name) > 128 {
            return Err(invalid("模型名不能超过 128 个字符"));
        }
        names.push(name);
    }
    let out = dedupe_models(names);
    if out.len() > 200 {
        return Err(invalid("allowed_models 最多 200 个"));
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalize_multi_tier_clears_stale_gemini_envs_for_openai_and_anthropic() {
        let current = json!({
            "category": "oauth",
            "group_type": "gemini",
            "permission_tier": "platform",
            "allowed_gemini_envs": ["gem-1", "gem-2"]
        });
        let patch = json!({
            "group_type": "openai",
            "allowed_gemini_envs": ["gem-1"]
        });
        let cfg = normalize_multi_tier_key_config(&patch, true, Some(&current))
            .expect("openai switch should normalize");
        assert!(cfg.allowed_gemini_envs.is_empty());

        let create_in = json!({
            "category": "oauth",
            "group_type": "anthropic",
            "allowed_gemini_envs": ["gem-1"]
        });
        let created = normalize_multi_tier_key_config(&create_in, false, None)
            .expect("anthropic create should normalize");
        assert!(created.allowed_gemini_envs.is_empty());

        let gem_in = json!({
            "category": "oauth",
            "group_type": "gemini",
            "allowed_gemini_envs": ["gem-1"]
        });
        let gem = normalize_multi_tier_key_config(&gem_in, false, None)
            .expect("gemini create should keep gemini envs");
        assert_eq!(gem.allowed_gemini_envs, vec!["gem-1"]);
    }

    #[test]
    fn switching_strict_pool_to_legacy_scope_clears_stale_pool_bindings() {
        let current = json!({
            "pool_binding_mode": "strict_pool",
            "default_pool_id": "pool_a1b2c3d4",
            "vm_pool_id": "pool_a1b2c3d4"
        });
        let cur_bindings = vec!["pool_a1b2c3d4".to_owned()];
        let patch = json!({
            "pool_binding_mode": "legacy_scope",
            "group_type": "openai",
            "allowed_vms": ["vm-05"]
        });
        let binding =
            normalize_key_pool_binding_input(&patch, Some(&current), &cur_bindings, true, &|pid| {
                pid == "pool_a1b2c3d4"
            })
            .expect("switch to legacy_scope should succeed")
            .expect("should produce binding update");
        assert_eq!(binding.pool_binding_mode, "legacy_scope");
        assert_eq!(binding.default_pool_id, None);
        assert!(binding.allowed_pool_ids.is_empty());
    }

    #[test]
    fn all_non_resource_scope_drops_vm_pins_but_single_vm_scopes_stay_valid() {
        let all = normalize_key_scope(
            &json!({
                "category": "oauth",
                "group_type": "all",
                "allowed_vms": ["vm-foreign"]
            }),
            false,
            None,
            false,
        )
        .unwrap()
        .unwrap();
        assert!(all.allowed_vms.is_empty());

        let openai = normalize_key_scope(
            &json!({
                "category": "oauth",
                "group_type": "openai",
                "allowed_vms": ["vm-own"]
            }),
            false,
            None,
            false,
        )
        .unwrap()
        .unwrap();
        assert_eq!(openai.group_type, "openai");
        assert_eq!(openai.allowed_vms, vec!["vm-own"]);

        let edited = normalize_key_scope(
            &json!({"allowed_vms":["vm-own"]}),
            true,
            Some(&json!({"category":"oauth","group_type":"openai","allowed_vms":["vm-old"]})),
            false,
        )
        .unwrap()
        .unwrap();
        assert_eq!(edited.group_type, "openai");
        assert_eq!(edited.allowed_vms, vec!["vm-own"]);

        let resource = normalize_key_scope(
            &json!({
                "category": "oauth",
                "permission_tier": "resource",
                "group_type": "all",
                "allowed_vms": ["vm-resource"]
            }),
            false,
            None,
            false,
        )
        .unwrap()
        .unwrap();
        assert_eq!(resource.allowed_vms, vec!["vm-resource"]);
    }
}
