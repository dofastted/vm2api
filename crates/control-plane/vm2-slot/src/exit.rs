//! Slot exits (proxy bindings) — the "never silently rebind" rule.
//!
//! Ports of the binding half of `vm/proxy-pool.mjs` (`parseBoundVmIds` /
//! `encodeBoundVmIds` :237-283, `clampBindLimit` :162, `allocateForVm` :1584,
//! `bind` :1625, `unbind` :1670, `unbindVm` :1681, `resolveLocalTarget` :1401,
//! `ensureLocalForNode` :1309, `getProxyForVm` :2992) and `bindVmProxy`
//! (`vm/vm-registry.mjs:1250`).
//!
//! **Behaviour (design D5, user rule):** a bound exit is never replaced.
//! Aligned with Node where Node keeps the exit: a bound proxy that is enabled
//! but probed `fail`/`dead` is kept and the slot boots normally (Node reaches
//! the same row through `allocateForVm`'s `existing` lookup, which ignores the
//! probe status). Where Node's `ensureBoundToVm` (:1568) would move the slot —
//! the proxy was disabled by an operator, or its id no longer exists in the
//! pool — [`ensure_exit`] returns [`ExitError::ProxyUnavailable`] instead and
//! leaves the pool untouched; a blocked (IPv6-disabled) proxy is refused as in
//! Node. Allocation only happens for a slot that has no exit at all and
//! through the explicit [`ProxyPool::bind`] of the panel's rebind endpoints.
//! [`assert_exit_change_allowed`] is the runtime check the slot actor applies
//! before every vm.json write.

use crate::jscompat_local::json::{self as jsjson, JsObject, JsValue};
use crate::jscompat_local::time::iso_from_ms;
use crate::kind::{str_or_empty, trimmed};
use crate::naming::{
    LOCAL_EGRESS_ID, has_bound_exit, is_local_egress_id, is_local_egress_proxy,
    local_egress_id_for_node, local_egress_node_id,
};
use crate::socks::proxy_blocked_reason;
use std::collections::HashSet;

pub const MAX_VMS_PER_PROXY: f64 = 5.0;
pub const BIND_LIMIT_MIN: f64 = 1.0;
pub const BIND_LIMIT_MAX: f64 = 32.0;

const SUPPLIER_MARK: &str = "供应商占用";

/// Parse `proxies.retired_for` (JSON array or single object, stored as string or value).
pub fn parse_retired_for(value: Option<&serde_json::Value>) -> Option<Vec<serde_json::Value>> {
    let v = value?;
    if v.is_null() {
        return None;
    }
    let parsed: serde_json::Value = match v {
        serde_json::Value::String(s) => {
            let trimmed = s.trim();
            if trimmed.is_empty() {
                return None;
            }
            serde_json::from_str(trimmed).ok()?
        }
        serde_json::Value::Array(_) | serde_json::Value::Object(_) => v.clone(),
        _ => return None,
    };
    let list: Vec<serde_json::Value> = match parsed {
        serde_json::Value::Array(arr) => arr.into_iter().filter(|e| e.is_object()).collect(),
        serde_json::Value::Object(_) => vec![parsed],
        _ => Vec::new(),
    };
    if list.is_empty() { None } else { Some(list) }
}

/// Parse `proxies.retired_for` from a `JsValue` (JSON string, array, or single object).
pub fn parse_retired_for_js(value: Option<&JsValue>) -> Option<Vec<JsValue>> {
    let v = value?;
    let parsed = match v {
        JsValue::Null => return None,
        JsValue::String(s) => {
            let t = s.trim();
            if t.is_empty() {
                return None;
            }
            jsjson::parse(t).ok()?
        }
        JsValue::Array(_) | JsValue::Object(_) => v.clone(),
        _ => return None,
    };
    let list: Vec<JsValue> = match parsed {
        JsValue::Array(arr) => arr
            .into_iter()
            .filter(|e| matches!(e, JsValue::Object(_)))
            .collect(),
        JsValue::Object(_) => vec![parsed],
        _ => Vec::new(),
    };
    if list.is_empty() { None } else { Some(list) }
}

/// Whether a proxy row is reserved for one or more retired accounts.
pub fn proxy_has_retired_for(row: &JsObject) -> bool {
    parse_retired_for_js(row.get("retired_for")).is_some()
}

/// Whether a proxy row is marked as supplier-reserved (`供应商占用`).
pub fn is_supplier_reserved(row: &JsObject) -> bool {
    str_or_empty(row.get("label")).starts_with(SUPPLIER_MARK)
}

/// Whether a proxy host belongs to the local supplier batch (`167.253.154.<octet>`).
pub fn is_supplier_batch_host(host: &str) -> bool {
    let Some(rest) = host.trim().strip_prefix("167.253.154.") else {
        return false;
    };
    !rest.is_empty() && rest.len() <= 3 && rest.bytes().all(|b| b.is_ascii_digit())
}

fn retired_account_key(entry: &JsValue) -> String {
    let provider = str_or_empty(entry.get("provider"));
    let uuid = str_or_empty(entry.get("account_uuid"));
    let id = if !uuid.is_empty() {
        uuid
    } else {
        str_or_empty(entry.get("email")).to_lowercase()
    };
    format!("{provider}:{id}")
}

/// `clampBindLimit(value, fallback)`.
pub fn clamp_bind_limit(value: &JsValue, fallback: f64) -> f64 {
    let n = match value {
        JsValue::Number(n) => *n,
        JsValue::String(s) => jsjson::js_string_to_number(s),
        JsValue::Bool(b) => f64::from(u8::from(*b)),
        JsValue::Null => 0.0,
        _ => f64::NAN,
    };
    if !n.is_finite() || n.fract() != 0.0 {
        return fallback;
    }
    n.clamp(BIND_LIMIT_MIN, BIND_LIMIT_MAX)
}

fn normalize_vm_ids(list: &[JsValue]) -> Vec<String> {
    let cap = BIND_LIMIT_MAX as usize;
    let mut out: Vec<String> = Vec::new();
    for item in list {
        let id = crate::kind::trimmed(Some(item));
        if id.is_empty() || out.contains(&id) {
            continue;
        }
        out.push(id);
        if out.len() >= cap {
            break;
        }
    }
    out
}

/// `parseBoundVmIds(value)`: array, `{ids}`, JSON text, comma list or single id.
pub fn parse_bound_vm_ids(value: Option<&JsValue>) -> Vec<String> {
    match value {
        None | Some(JsValue::Null) => Vec::new(),
        Some(JsValue::Array(a)) => normalize_vm_ids(a),
        Some(JsValue::Object(o)) => match o.get("ids") {
            Some(JsValue::Array(a)) => normalize_vm_ids(a),
            _ => parse_text(&JsValue::Object(o.clone()).to_js_string()),
        },
        Some(JsValue::String(s)) if s.is_empty() => Vec::new(),
        Some(v) => parse_text(&v.to_js_string()),
    }
}

fn parse_text(raw: &str) -> Vec<String> {
    let raw = jsjson::js_trim(raw);
    if raw.is_empty() {
        return Vec::new();
    }
    if raw.starts_with('[') {
        return match jsjson::parse(raw) {
            Ok(JsValue::Array(a)) => normalize_vm_ids(&a),
            Ok(JsValue::String(s)) => normalize_vm_ids(&[JsValue::String(s)]),
            _ => Vec::new(),
        };
    }
    if raw.contains(',') {
        let parts: Vec<JsValue> = raw.split(',').map(JsValue::from).collect();
        return normalize_vm_ids(&parts);
    }
    normalize_vm_ids(&[JsValue::from(raw)])
}

/// `encodeBoundVmIds(ids)` — the PG `proxies.bound_vm_id` column encoding:
/// `null`, the single id, or a JSON array text.
pub fn encode_bound_vm_ids(ids: &[String]) -> Option<String> {
    let arr: Vec<JsValue> = ids.iter().map(|s| JsValue::from(s.as_str())).collect();
    let next = normalize_vm_ids(&arr);
    match next.len() {
        0 => None,
        1 => Some(next[0].clone()),
        _ => Some(jsjson::stringify(&JsValue::Array(
            next.into_iter().map(JsValue::from).collect(),
        ))),
    }
}

/// `boundVmIdsOf(proxy)`.
pub fn bound_vm_ids_of(row: &JsObject) -> Vec<String> {
    match row.get("bound_vm_ids") {
        Some(JsValue::Array(a)) if !a.is_empty() => parse_bound_vm_ids(row.get("bound_vm_ids")),
        _ => parse_bound_vm_ids(row.get("bound_vm_id")),
    }
}

fn set_bound_vm_ids(row: &mut JsObject, ids: &[String]) {
    let arr: Vec<JsValue> = ids.iter().map(|s| JsValue::from(s.as_str())).collect();
    let next = normalize_vm_ids(&arr);
    // `proxy.bound_vm_ids = next; proxy.bound_vm_id = next[0] || null` (key order for new rows).
    let first = next.first().cloned();
    row.set(
        "bound_vm_ids",
        JsValue::Array(next.into_iter().map(JsValue::from).collect()),
    );
    row.set("bound_vm_id", JsValue::from(first));
}

/// Errors of the pool operations (Node's `{ ok: false, error }` codes).
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum BindError {
    #[error("proxy_not_found")]
    NotFound,
    #[error("proxy_disabled")]
    Disabled,
    #[error("{0}")]
    Blocked(String),
    #[error("vm_id_required")]
    VmIdRequired,
    #[error("proxy_bind_limit")]
    BindLimit { max: u32 },
    #[error("local_proxy_node_mismatch")]
    LocalNodeMismatch { expected: String },
}

/// Pool config fields the binding logic reads (`settings.proxy_pool_config`).
#[derive(Clone, Debug, Default)]
pub struct PoolConfig {
    pub bind_limit: JsValue,
    pub ipv6_enabled: bool,
}

/// In-memory proxy rows with Node's binding semantics. Rows are kept as JSON
/// objects so every column the store package persists survives untouched.
/// `vmNodeOf(vmId)`: the cluster node a slot runs on.
pub type VmNodeOf = Box<dyn Fn(&str) -> Option<String> + Send + Sync>;

pub trait ProxyEligibility: Send + Sync {
    fn reserved(&self, _proxy: &JsObject, _owner: Option<&str>) -> bool {
        false
    }
}

pub struct ProxyPool {
    pub eligibility: Option<std::sync::Arc<dyn ProxyEligibility>>,
    pub rows: Vec<JsObject>,
    pub config: PoolConfig,
    /// `vmNodeOf(vmId)` — the cluster node a slot runs on.
    pub vm_node_of: VmNodeOf,
    /// Clock for rows created on the fly (`created_at`).
    pub now_ms: Box<dyn Fn() -> i64 + Send + Sync>,
}

fn row_value(row: &JsObject) -> JsValue {
    JsValue::Object(row.clone())
}

fn status(row: &JsObject) -> String {
    str_or_empty(row.get("status"))
}

fn enabled(row: &JsObject) -> bool {
    row.get("enabled").is_some_and(JsValue::truthy)
}

fn owner_of(row: &JsObject) -> Option<String> {
    let o = trimmed(row.get("owner_user_id"));
    (!o.is_empty()).then_some(o)
}

impl ProxyPool {
    pub fn new(rows: Vec<JsObject>, config: PoolConfig) -> Self {
        Self {
            eligibility: None,
            rows,
            config,
            vm_node_of: Box::new(|_| None),
            now_ms: Box::new(|| {
                use crate::util::Clock as _;
                crate::util::SystemClock.now_ms()
            }),
        }
    }

    pub fn bind_limit(&self) -> f64 {
        clamp_bind_limit(&self.config.bind_limit, MAX_VMS_PER_PROXY)
    }

    fn blocked(&self, row: &JsObject) -> Option<&'static str> {
        proxy_blocked_reason(Some(&row_value(row)), self.config.ipv6_enabled)
    }

    pub fn row(&self, id: &str) -> Option<&JsObject> {
        self.rows.iter().find(|r| str_or_empty(r.get("id")) == id)
    }

    fn row_index(&self, id: &str) -> Option<usize> {
        self.rows
            .iter()
            .position(|r| str_or_empty(r.get("id")) == id)
    }

    /// The row that lists `vm_id` (`_rawByVmId`: first match).
    pub fn row_for_vm(&self, vm_id: &str) -> Option<&JsObject> {
        if vm_id.is_empty() {
            return None;
        }
        self.rows
            .iter()
            .find(|r| bound_vm_ids_of(r).iter().any(|v| v == vm_id))
    }

    /// `getProxyForVm(vmId)`: the slot's row if it is usable (enabled, not dead, not blocked).
    pub fn usable_proxy_for_vm(&self, vm_id: &str) -> Option<&JsObject> {
        let p = self.row_for_vm(vm_id)?;
        (enabled(p) && status(p) != "dead" && self.blocked(p).is_none()).then_some(p)
    }

    fn node_of(&self, vm_id: &str) -> Option<String> {
        (self.vm_node_of)(vm_id).filter(|n| !n.is_empty())
    }

    /// `ensureLocalForNode(nodeId)`: one local row per machine, inserted after the last local row.
    pub fn ensure_local_for_node(&mut self, node_id: Option<&str>) -> String {
        let id = local_egress_id_for_node(node_id.unwrap_or(""));
        if self.row_index(&id).is_some() {
            return id;
        }
        let mut row = JsObject::new();
        row.set("id", id.clone());
        row.set("scheme", "local");
        row.set("kind", "local");
        row.set("host", "local");
        row.set("port", 0.0);
        row.set("username", JsValue::Null);
        row.set("password", JsValue::Null);
        row.set("raw", "local");
        row.set("enabled", true);
        row.set("status", "ok");
        row.set("bound_vm_ids", JsValue::Array(Vec::new()));
        row.set("created_at", iso_from_ms((self.now_ms)()));
        let after = self
            .rows
            .iter()
            .enumerate()
            .filter(|(_, r)| is_local_egress_proxy(Some(&row_value(r))))
            .map(|(i, _)| i + 1)
            .next_back()
            .unwrap_or(0);
        self.rows.insert(after, row);
        id
    }

    /// `resolveLocalTarget(proxyId, nodeId)`.
    pub fn resolve_local_target(
        &mut self,
        proxy_id: &str,
        node_id: Option<&str>,
    ) -> Result<String, BindError> {
        let target = local_egress_id_for_node(node_id.unwrap_or(""));
        if proxy_id != target && proxy_id != LOCAL_EGRESS_ID {
            return Err(BindError::LocalNodeMismatch { expected: target });
        }
        if let Some(n) = local_egress_node_id(&target) {
            self.ensure_local_for_node(Some(&n));
        }
        Ok(target)
    }

    /// `bind(proxyId, vmId, { force })` — explicit (re)bind; moves the slot off any other row.
    pub fn bind(
        &mut self,
        proxy_id: &str,
        vm_id: &str,
        force: bool,
    ) -> Result<JsObject, BindError> {
        let vm = jsjson::js_trim(vm_id).to_string();
        let mut proxy_id = proxy_id.to_string();
        if is_local_egress_id(&proxy_id) && !vm.is_empty() {
            let node = self.node_of(&vm);
            proxy_id = self.resolve_local_target(&proxy_id, node.as_deref())?;
        }
        let idx = self.row_index(&proxy_id).ok_or(BindError::NotFound)?;
        let p = &self.rows[idx];
        if !force && (!enabled(p) || status(p) == "dead") {
            return Err(BindError::Disabled);
        }
        if let Some(b) = self.blocked(p) {
            return Err(BindError::Blocked(b.into()));
        }
        if vm.is_empty() {
            return Err(BindError::VmIdRequired);
        }
        let own = bound_vm_ids_of(p);
        if !force && !own.contains(&vm) {
            let limit = self.bind_limit();
            if own.len() as f64 >= limit {
                return Err(BindError::BindLimit { max: limit as u32 });
            }
        }
        for (i, x) in self.rows.iter_mut().enumerate() {
            if i == idx {
                continue;
            }
            let ids = bound_vm_ids_of(x);
            if ids.contains(&vm) {
                let next: Vec<String> = ids.into_iter().filter(|id| *id != vm).collect();
                set_bound_vm_ids(x, &next);
            }
        }
        if !own.contains(&vm) {
            let mut next = own;
            next.push(vm);
            set_bound_vm_ids(&mut self.rows[idx], &next);
        }
        Ok(self.rows[idx].clone())
    }

    /// `unbind(proxyId, vmId)`; `None` vm = clear the row.
    pub fn unbind(
        &mut self,
        proxy_id: &str,
        vm_id: Option<&str>,
    ) -> Result<Vec<String>, BindError> {
        let idx = self.row_index(proxy_id).ok_or(BindError::NotFound)?;
        let ids = bound_vm_ids_of(&self.rows[idx]);
        let target = vm_id
            .map(|v| jsjson::js_trim(v).to_string())
            .filter(|v| !v.is_empty());
        let (removed, keep): (Vec<String>, Vec<String>) = match &target {
            Some(t) => ids.into_iter().partition(|id| id == t),
            None => (ids, Vec::new()),
        };
        set_bound_vm_ids(&mut self.rows[idx], &keep);
        Ok(removed)
    }

    /// `unbindVm(vmId)`: drop the slot from every row.
    pub fn unbind_vm(&mut self, vm_id: &str) {
        let vm = jsjson::js_trim(vm_id).to_string();
        if vm.is_empty() {
            return;
        }
        for row in &mut self.rows {
            let ids = bound_vm_ids_of(row);
            if ids.contains(&vm) {
                let next: Vec<String> = ids.into_iter().filter(|id| *id != vm).collect();
                set_bound_vm_ids(row, &next);
            }
        }
    }

    /// Reserve this exit for the account whose slot was retired (`proxy-pool.mjs:markRetired`).
    /// A slot that never logged in has no account to protect: returns `Ok(None)`.
    pub fn mark_retired(
        &mut self,
        proxy_id: &str,
        entry: &JsObject,
        now_iso: &str,
    ) -> Result<Option<JsObject>, &'static str> {
        let has_email = !str_or_empty(entry.get("email")).is_empty();
        let has_uuid = !str_or_empty(entry.get("account_uuid")).is_empty();
        if !has_email && !has_uuid {
            return Ok(None);
        }
        let Some(idx) = self.row_index(proxy_id) else {
            return Err("proxy_not_found");
        };
        if is_local_egress_proxy(Some(&row_value(&self.rows[idx]))) {
            return Err("local_egress");
        }
        let mut next = entry.clone();
        if str_or_empty(next.get("at")).is_empty() {
            next.set("at", now_iso);
        }
        let next_val = JsValue::Object(next);
        let next_key = retired_account_key(&next_val);
        let mut list: Vec<JsValue> = parse_retired_for_js(self.rows[idx].get("retired_for"))
            .unwrap_or_default()
            .into_iter()
            .filter(|e| retired_account_key(e) != next_key)
            .collect();
        list.push(next_val);
        self.rows[idx].set("retired_for", JsValue::Array(list));
        Ok(Some(self.rows[idx].clone()))
    }

    /// Claim one free address from the supplier batch (`167.253.154.*`) and mark its label.
    pub fn claim_supplier_proxy(
        &mut self,
        user: &str,
        used_proxy_ids: Option<&HashSet<String>>,
        used_egress_ips: Option<&HashSet<String>>,
    ) -> Option<JsObject> {
        let idx = self.rows.iter().position(|p| {
            let host = str_or_empty(p.get("host"));
            if !is_supplier_batch_host(&host) {
                return false;
            }
            if !enabled(p) || status(p) != "ok" {
                return false;
            }
            if !str_or_empty(p.get("label")).is_empty() {
                return false;
            }
            if owner_of(p).is_some() || !bound_vm_ids_of(p).is_empty() {
                return false;
            }
            if proxy_has_retired_for(p) {
                return false;
            }
            if let Some(used) = used_proxy_ids
                && used.contains(&str_or_empty(p.get("id")))
            {
                return false;
            }
            if let Some(used_ips) = used_egress_ips {
                let geo_ip = str_or_empty(p.get("geo_ip"));
                let nested_ip = p
                    .get("geo")
                    .and_then(|g| g.get("ip"))
                    .map(|v| str_or_empty(Some(v)))
                    .unwrap_or_default();
                let ip = if !geo_ip.is_empty() {
                    geo_ip
                } else {
                    nested_ip
                }
                .trim()
                .to_lowercase();
                if !ip.is_empty() && used_ips.contains(&ip) {
                    return false;
                }
            }
            if self.blocked(p).is_some() {
                return false;
            }
            // Skip proxies whose Anthropic probe explicitly failed.
            if p.get("anthropic_ok") == Some(&JsValue::Bool(false)) {
                return false;
            }
            true
        })?;
        let label: String = format!("{SUPPLIER_MARK} {user}").chars().take(64).collect();
        self.rows[idx].set("label", label);
        Some(self.rows[idx].clone())
    }

    /// `allocateForVm(vmId, { ownerUserId, allowPlatformFallback })` — healthy row with room,
    /// same owner first (platform rows or supplier batch as fallback), `ok` before `unknown`,
    /// then fewest bound slots; stable order otherwise.
    pub fn allocate_for_vm(
        &mut self,
        vm_id: &str,
        owner_user_id: Option<&str>,
        allow_platform_fallback: bool,
    ) -> Option<JsObject> {
        if vm_id.is_empty() {
            return None;
        }
        if self
            .rows
            .iter()
            .any(|p| bound_vm_ids_of(p).iter().any(|v| v == vm_id) && self.blocked(p).is_some())
        {
            return None;
        }
        if let Some(existing) = self.rows.iter().find(|p| {
            enabled(p) && self.blocked(p).is_none() && bound_vm_ids_of(p).iter().any(|v| v == vm_id)
        }) {
            return Some(existing.clone());
        }
        let limit = self.bind_limit();
        let owner = owner_user_id
            .map(jsjson::js_trim)
            .filter(|o| !o.is_empty())
            .map(str::to_string);
        let node = self.node_of(vm_id);
        let local_target = local_egress_id_for_node(node.as_deref().unwrap_or(""));
        if local_target != LOCAL_EGRESS_ID && self.row_index(LOCAL_EGRESS_ID).is_some() {
            let n = local_egress_node_id(&local_target);
            self.ensure_local_for_node(n.as_deref());
        }
        let eligible = |p: &JsObject| {
            if self
                .eligibility
                .as_ref()
                .is_some_and(|e| e.reserved(p, owner.as_deref()))
            {
                return false;
            }
            if is_local_egress_proxy(Some(&row_value(p)))
                && str_or_empty(p.get("id")) != local_target
            {
                return false;
            }
            let st = status(p);
            if !enabled(p) || st == "dead" || st == "fail" {
                return false;
            }
            if is_supplier_reserved(p) || proxy_has_retired_for(p) {
                return false;
            }
            if self.blocked(p).is_some() {
                return false;
            }
            (bound_vm_ids_of(p).len() as f64) < limit
        };
        let pick = {
            let mut candidates: Vec<&JsObject> = self
                .rows
                .iter()
                .filter(|p| eligible(p) && owner_of(p) == owner)
                .collect();
            if candidates.is_empty() && owner.is_some() && allow_platform_fallback {
                candidates = self
                    .rows
                    .iter()
                    .filter(|p| eligible(p) && owner_of(p).is_none())
                    .collect();
            }
            let score = |p: &JsObject| match status(p).as_str() {
                "ok" => 0,
                "unknown" => 1,
                _ => 2,
            };
            candidates.sort_by(|a, b| {
                score(a)
                    .cmp(&score(b))
                    .then(bound_vm_ids_of(a).len().cmp(&bound_vm_ids_of(b).len()))
            });
            candidates.first().map(|c| str_or_empty(c.get("id")))
        };
        if let Some(pick) = pick {
            return self.bind(&pick, vm_id, false).ok();
        }
        if owner.is_some() && !allow_platform_fallback {
            let has_proxy = self
                .rows
                .iter()
                .any(|p| bound_vm_ids_of(p).iter().any(|v| v == vm_id));
            if !has_proxy && let Some(claimed) = self.claim_supplier_proxy(vm_id, None, None) {
                let pick = str_or_empty(claimed.get("id"));
                return self.bind(&pick, vm_id, false).ok();
            }
        }
        None
    }
}

// ---------------------------------------------------------------------------
// The rule

/// Why the exit is being resolved.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ExitPurpose {
    /// A brand-new slot (`POST /vms/create`): allocation allowed.
    Create {
        owner_user_id: Option<String>,
        allow_platform_fallback: bool,
    },
    /// Start / recover / restart / automatic revive / migration start / reset rebuild.
    Boot {
        owner_user_id: Option<String>,
        allow_platform_fallback: bool,
    },
}

/// Outcome of resolving an exit.
#[derive(Clone, Debug, PartialEq)]
pub enum ExitDecision {
    /// The slot keeps its bound proxy (possibly re-attached to the same row).
    Keep(JsObject),
    /// The slot had no exit and one was allocated (record must be updated via `bindVmProxy`).
    Assigned(JsObject),
    /// No exit and nothing allocatable (Node: create proceeds stopped / `proxy_required`).
    NoneAvailable,
}

#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum ExitError {
    /// The slot's bound proxy is missing, disabled, dead, blocked or full. Never rebound.
    #[error("proxy_unavailable")]
    ProxyUnavailable { proxy_id: String, reason: String },
    /// A command that may not change exits tried to write a different `vm.proxy`.
    #[error("exit_change_forbidden")]
    ExitChangeForbidden {
        from: Option<String>,
        to: Option<String>,
    },
}

impl ExitError {
    /// Detail stored in `unschedulable` (`proxy_required`) so a Node rollback still reads it.
    pub fn unschedulable_detail(&self) -> String {
        match self {
            ExitError::ProxyUnavailable { proxy_id, .. } => {
                format!("bound_proxy_unavailable:{proxy_id}")
            }
            ExitError::ExitChangeForbidden { .. } => "exit_change_forbidden".into(),
        }
    }
}

/// The proxy id a record is bound to (`vm.proxy.id`). Any recorded id counts,
/// even on a record whose host/port drifted away: the rule protects the id.
/// `resolveProxyGeoAndIp(proxyPool, proxyId, fallbackProxy)` (identity/unified-identity.mjs:996)
/// over the pool row of the exit (`row`) and the record's `proxy` (`fallback`) →
/// `(proxyGeo, ip)`: a nested `geo` object (row first), else the flat `geo_*` columns; the IP is
/// `proxyGeo.ip`, the row's / record's `geo_ip` / `exit_ip` / `ip`, else an IP-literal `host`.
/// `vm.proxy` itself (`bindVmProxy`) carries neither, so the pool row is the source.
pub fn resolve_proxy_geo_and_ip(
    row: Option<&JsObject>,
    fallback: Option<&JsValue>,
) -> (Option<JsValue>, Option<String>) {
    let fallback = fallback.and_then(JsValue::as_object);
    let truthy = |v: Option<&JsValue>| v.is_some_and(JsValue::truthy);
    let src = row.or(fallback);
    let flat = src.filter(|s| {
        [
            "geo_country_code",
            "geo_country",
            "geo_timezone",
            "geo_city",
            "geo_ip",
        ]
        .iter()
        .any(|k| truthy(s.get(k)))
    });
    let flat_geo = flat.map(|s| {
        let g = |k: &str| {
            s.get(k)
                .filter(|v| v.truthy())
                .cloned()
                .unwrap_or(JsValue::Null)
        };
        let mut o = JsObject::new();
        o.set("ip", g("geo_ip"));
        o.set("country", g("geo_country"));
        o.set("iso3166", g("geo_country_code"));
        o.set("country_code", g("geo_country_code"));
        o.set("region", g("geo_region"));
        o.set("city", g("geo_city"));
        o.set("timezone", g("geo_timezone"));
        JsValue::Object(o)
    });
    let nested = |v: Option<&JsObject>| {
        v.and_then(|p| p.get("geo"))
            .filter(|g| matches!(g, JsValue::Object(_)))
            .cloned()
    };
    let proxy_geo = nested(row).or_else(|| nested(fallback)).or(flat_geo);
    let raw_host = row
        .and_then(|r| r.get("host"))
        .filter(|v| v.truthy())
        .or_else(|| fallback.and_then(|f| f.get("host")))
        .map(|v| str_or_empty(Some(v)))
        .unwrap_or_default();
    let raw_host = raw_host.trim();
    let host_ip = (!raw_host.is_empty()
        && raw_host
            .bytes()
            .all(|b| b.is_ascii_hexdigit() || b == b':' || b == b'.')
        && (raw_host.contains('.') || raw_host.contains(':')))
    .then(|| raw_host.to_owned());
    let pick = |v: Option<&JsObject>, k: &str| -> Option<String> {
        v.and_then(|o| o.get(k))
            .filter(|x| x.truthy())
            .map(JsValue::to_js_string)
    };
    let geo_obj = proxy_geo.as_ref().and_then(JsValue::as_object);
    let ip = pick(geo_obj, "ip")
        .or_else(|| pick(row, "geo_ip"))
        .or_else(|| pick(row, "exit_ip"))
        .or_else(|| pick(row, "ip"))
        .or_else(|| pick(fallback, "geo_ip"))
        .or_else(|| pick(fallback, "exit_ip"))
        .or_else(|| pick(fallback, "ip"))
        .or(host_ip)
        .map(|s| s.trim().to_owned());
    (proxy_geo, ip)
}

pub fn bound_proxy_id(vm: &JsValue) -> Option<String> {
    let p = vm.get("proxy").filter(|p| p.truthy())?;
    let id = trimmed(p.get("id"));
    (!id.is_empty()).then_some(id)
}

/// Resolve the exit a slot boots with. A bound slot keeps its proxy or fails;
/// only an exit-less slot being created gets an allocation (a boot never allocates).
pub fn ensure_exit(
    pool: &mut ProxyPool,
    vm: &JsValue,
    purpose: &ExitPurpose,
) -> Result<ExitDecision, ExitError> {
    let vm_id = str_or_empty(vm.get("id"));
    let (owner, fallback) = match purpose {
        ExitPurpose::Create {
            owner_user_id,
            allow_platform_fallback,
        }
        | ExitPurpose::Boot {
            owner_user_id,
            allow_platform_fallback,
        } => (owner_user_id.clone(), *allow_platform_fallback),
    };
    if let Some(proxy_id) = bound_proxy_id(vm) {
        return keep_bound(pool, &vm_id, &proxy_id).map(ExitDecision::Keep);
    }
    // A local-egress record without an id: its exit is the machine's own route.
    if is_local_egress_proxy(vm.get("proxy")) {
        let local = pool.ensure_local_for_node(pool.node_of(&vm_id).as_deref());
        return keep_bound(pool, &vm_id, &local).map(ExitDecision::Keep);
    }
    // A SOCKS exit recorded without an id (very old records): keep only a row that
    // already lists this slot at the same endpoint; never guess another row.
    if has_bound_exit(vm.get("proxy")) {
        let want = crate::socks::socks_proxy_endpoint(vm.get("proxy"));
        let row = pool.row_for_vm(&vm_id).cloned();
        return match row {
            Some(r)
                if want.is_some()
                    && crate::socks::socks_proxy_endpoint(Some(&row_value(&r))) == want =>
            {
                let id = str_or_empty(r.get("id"));
                keep_bound(pool, &vm_id, &id).map(ExitDecision::Keep)
            }
            _ => Err(ExitError::ProxyUnavailable {
                proxy_id: String::new(),
                reason: "proxy_id_missing".into(),
            }),
        };
    }
    // No exit at all. A boot never allocates (SAFEFIX M1, DIFFERENCES D20): "no exit" cannot be
    // told apart from "had one and lost it" (Node unbind / proxy delete, a package write-back
    // without proxy, a washed marker), so an exit-less boot answers `NoneAvailable` (409
    // `proxy_required`). Only create allocates — a row that already lists this slot wins (Node
    // `allocateForVm` does the same); the operator's allocate / bind commands are explicit.
    if matches!(purpose, ExitPurpose::Boot { .. }) {
        return Ok(ExitDecision::NoneAvailable);
    }
    Ok(
        match pool.allocate_for_vm(&vm_id, owner.as_deref(), fallback) {
            Some(row) => ExitDecision::Assigned(row),
            None => ExitDecision::NoneAvailable,
        },
    )
}

/// Keep `proxy_id` for `vm_id`: usable as is, or re-attachable to the *same* row.
fn keep_bound(pool: &mut ProxyPool, vm_id: &str, proxy_id: &str) -> Result<JsObject, ExitError> {
    let unavailable = |reason: &str| ExitError::ProxyUnavailable {
        proxy_id: proxy_id.to_string(),
        reason: reason.into(),
    };
    let Some(row) = pool.row(proxy_id) else {
        return Err(unavailable("proxy_not_found"));
    };
    // An operator disable stops the boot; a probe quarantine (`enabled: false,
    // status: dead` *with* a probe error — Node's own "autoDead" test,
    // proxy-pool.mjs:2433) does not: the probe only judges health, it never
    // takes a slot's exit away (plan §6.2, DIFFERENCES.md D13).
    if !enabled(row) && !probe_quarantined(row) {
        return Err(unavailable("proxy_disabled"));
    }
    if let Some(b) = pool.blocked(row) {
        return Err(unavailable(b));
    }
    // Probe status (`ok` / `unknown` / `fail` / `dead`) does not matter: an
    // enabled exit stays the slot's exit, as in Node.
    if bound_vm_ids_of(row).iter().any(|v| v == vm_id) {
        return Ok(row.clone());
    }
    // The row lost the slot (stale pool write, or the slot is listed under another
    // row). Re-attach to the same row only — forced, because a dead status or a
    // full row must not move the slot elsewhere (Node would allocate another exit).
    match pool.bind(proxy_id, vm_id, true) {
        Ok(r) if str_or_empty(r.get("id")) == proxy_id => Ok(r),
        Ok(_) => Err(unavailable("local_target_changed")),
        Err(e) => Err(unavailable(&e.to_string())),
    }
}

/// A row the probe loop parked (`enabled: false`, `status: dead`, non-empty
/// `last_error`), as opposed to an operator disable (`last_error: null`).
pub fn probe_quarantined(row: &JsObject) -> bool {
    !enabled(row) && status(row) == "dead" && row.get("last_error").is_some_and(JsValue::truthy)
}

/// Which commands may change `vm.proxy`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExitChange {
    /// Create, or assignment to a slot that had no exit.
    AssignWhenUnbound,
    /// Panel: proxies bind/unbind/allocate-proxy, `PUT /proxies/:id`, egress reprovision.
    Explicit,
    /// Everything else (start, recover, revive, reset, migrate, patch, background jobs).
    Forbidden,
}

/// Runtime assertion before any vm.json write: compares the bound proxy ids.
pub fn assert_exit_change_allowed(
    old: &JsValue,
    new: &JsValue,
    change: ExitChange,
) -> Result<(), ExitError> {
    let from = bound_proxy_id(old);
    let to = bound_proxy_id(new);
    if from == to {
        return Ok(());
    }
    match change {
        ExitChange::Explicit => Ok(()),
        ExitChange::AssignWhenUnbound if from.is_none() && !has_bound_exit(old.get("proxy")) => {
            Ok(())
        }
        _ => Err(ExitError::ExitChangeForbidden { from, to }),
    }
}

/// `bindVmProxy(projectRoot, id, proxyInfo)`'s record mutation: the `proxy`
/// object (`id, host, port, scheme, url, username, password`) and
/// `proxy_cli_enabled = hasBoundExit(proxy)`.
pub fn apply_bind_vm_proxy(vm: &mut JsObject, proxy: Option<&JsObject>) {
    let value = match proxy {
        Some(p) => {
            let mut o = JsObject::new();
            o.set("id", p.get("id").cloned().unwrap_or(JsValue::Null));
            o.set("host", p.get("host").cloned().unwrap_or(JsValue::Null));
            o.set("port", p.get("port").cloned().unwrap_or(JsValue::Null));
            let scheme = match p.get("scheme").filter(|v| v.truthy()) {
                Some(s) => s.clone(),
                None => p
                    .get("kind")
                    .filter(|v| v.truthy())
                    .cloned()
                    .unwrap_or_else(|| JsValue::from("socks5")),
            };
            o.set("scheme", scheme);
            o.set(
                "url",
                p.get("url")
                    .filter(|v| v.truthy())
                    .cloned()
                    .unwrap_or(JsValue::Null),
            );
            o.set(
                "username",
                p.get("username")
                    .filter(|v| v.truthy())
                    .cloned()
                    .unwrap_or(JsValue::Null),
            );
            o.set(
                "password",
                match p.get("password") {
                    None | Some(JsValue::Null) => JsValue::Null,
                    Some(v) => v.clone(),
                },
            );
            JsValue::Object(o)
        }
        None => JsValue::Null,
    };
    vm.set("proxy", value);
    let bound = has_bound_exit(vm.get("proxy"));
    vm.set("proxy_cli_enabled", bound);
}

/// The exit rule of each lifecycle operation. Only `Create` may allocate for a
/// slot without an exit; every other operation keeps the bound proxy or fails
/// with [`ExitError::ProxyUnavailable`] / `proxy_required`. Explicit rebinds are not lifecycle
/// operations — they come from the proxy endpoints with [`ExitChange::Explicit`].
pub fn exit_change_for(op: &crate::state::LifecycleOp) -> ExitChange {
    match op {
        crate::state::LifecycleOp::Create { .. } => ExitChange::AssignWhenUnbound,
        // SAFEFIX M1: a boot never gives an exit-less slot its first exit (409
        // `proxy_required`); a bound slot is protected by `ensure_exit` + the write assertion.
        crate::state::LifecycleOp::Start
        | crate::state::LifecycleOp::Recover
        | crate::state::LifecycleOp::Restart
        | crate::state::LifecycleOp::Reset
        | crate::state::LifecycleOp::Migrate
        | crate::state::LifecycleOp::Stop
        | crate::state::LifecycleOp::Reload
        | crate::state::LifecycleOp::Delete => ExitChange::Forbidden,
    }
}

#[cfg(test)]
mod proxy_geo_tests {
    use super::*;

    fn obj(src: &str) -> JsObject {
        match jsjson::parse(src).unwrap() {
            JsValue::Object(o) => o,
            _ => unreachable!(),
        }
    }

    #[test]
    fn proxy_eligibility_only_filters_new_allocations_when_installed() {
        struct Reserved;
        impl ProxyEligibility for Reserved {
            fn reserved(&self, proxy: &JsObject, _: Option<&str>) -> bool {
                str_or_empty(proxy.get("id")) == "p1"
            }
        }
        let mut pool = ProxyPool::new(
            vec![obj(
                r#"{"id":"p1","enabled":true,"status":"ok","host":"1.2.3.4"}"#,
            )],
            PoolConfig::default(),
        );
        assert!(pool.allocate_for_vm("vm-a", None, true).is_some());
        pool.eligibility = Some(std::sync::Arc::new(Reserved));
        assert!(pool.allocate_for_vm("vm-a", None, true).is_some());
        assert!(pool.allocate_for_vm("vm-b", None, true).is_none());
    }

    #[test]
    fn nested_row_geo_wins_and_supplies_the_ip() {
        let row =
            obj(r#"{"id":"px-1","host":"1.2.3.4","geo":{"ip":"9.9.9.9","timezone":"Asia/Tokyo"}}"#);
        let fallback = JsValue::Object(obj(r#"{"id":"px-1","geo":{"ip":"8.8.8.8"}}"#));
        let (geo, ip) = resolve_proxy_geo_and_ip(Some(&row), Some(&fallback));
        assert_eq!(
            geo.unwrap().get("timezone").and_then(JsValue::as_str),
            Some("Asia/Tokyo")
        );
        assert_eq!(ip.as_deref(), Some("9.9.9.9"));
    }

    #[test]
    fn flat_geo_columns_and_ip_literal_host() {
        let row = obj(
            r#"{"id":"px-2","host":"5.6.7.8","geo_country_code":"JP","geo_timezone":"Asia/Tokyo"}"#,
        );
        let (geo, ip) = resolve_proxy_geo_and_ip(Some(&row), None);
        let geo = geo.unwrap();
        assert_eq!(
            geo.get("country_code").and_then(JsValue::as_str),
            Some("JP")
        );
        assert_eq!(geo.get("ip"), Some(&JsValue::Null));
        // No geo / exit IP: an IP-literal host is the request IP; a hostname never is.
        assert_eq!(ip.as_deref(), Some("5.6.7.8"));
        let named = obj(r#"{"id":"px-3","host":"proxy.example.com"}"#);
        assert_eq!(resolve_proxy_geo_and_ip(Some(&named), None), (None, None));
    }
}
