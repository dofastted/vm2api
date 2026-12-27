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

pub const MAX_VMS_PER_PROXY: f64 = 5.0;
pub const BIND_LIMIT_MIN: f64 = 1.0;
pub const BIND_LIMIT_MAX: f64 = 32.0;
pub const CODEX_BIND_LIMIT_DEFAULT: f64 = 1.0;
pub const GEMINI_BIND_LIMIT_DEFAULT: f64 = 1.0;

/// Slot platform used when enforcing per-platform proxy binding limits
/// (`bind_limit_codex`, `bind_limit_gemini`, falling back to global `bind_limit`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BindPlatform {
    Claude,
    Codex,
    Gemini,
}

/// Clamp a per-platform bind limit (`bind_limit_codex` allows `0..=32`, `bind_limit_gemini` `1..=32`).
/// Null or empty string falls back to `fallback`.
pub fn clamp_platform_bind_limit(value: &JsValue, min: f64, fallback: f64) -> f64 {
    if matches!(value, JsValue::Null) || matches!(value, JsValue::String(s) if s.trim().is_empty())
    {
        return fallback;
    }
    let n = match value {
        JsValue::Number(n) => *n,
        JsValue::String(s) => jsjson::js_string_to_number(s),
        JsValue::Bool(b) => f64::from(u8::from(*b)),
        _ => f64::NAN,
    };
    if !n.is_finite() || n.fract() != 0.0 || n < min || n > BIND_LIMIT_MAX {
        return fallback;
    }
    n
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
    pub bind_limit_codex: JsValue,
    pub bind_limit_gemini: JsValue,
    pub ipv6_enabled: bool,
    /// Rows kept for degraded accounts (`degraded_pool_ids`): never auto-allocated.
    pub degraded_pool_ids: Vec<String>,
}

/// In-memory proxy rows with Node's binding semantics. Rows are kept as JSON
/// objects so every column the store package persists survives untouched.
/// `vmNodeOf(vmId)`: the cluster node a slot runs on.
pub type VmNodeOf = Box<dyn Fn(&str) -> Option<String> + Send + Sync>;

/// Optional platform classifier (`vmId` -> `BindPlatform`) so `ProxyPool::bind()`
/// enforces `bind_limit_codex` / `bind_limit_gemini` when platform metadata is available.
pub type VmPlatformOf = Box<dyn Fn(&str) -> Option<BindPlatform> + Send + Sync>;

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
    /// Optional platform resolver for `vmId`; when unset (`None`), falls back to global `bind_limit`.
    pub vm_platform_of: VmPlatformOf,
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
            vm_platform_of: Box::new(|_| None),
            now_ms: Box::new(|| {
                use crate::util::Clock as _;
                crate::util::SystemClock.now_ms()
            }),
        }
    }

    pub fn bind_limit(&self) -> f64 {
        clamp_bind_limit(&self.config.bind_limit, MAX_VMS_PER_PROXY)
    }

    pub fn bind_limit_codex(&self) -> f64 {
        clamp_platform_bind_limit(&self.config.bind_limit_codex, 0.0, CODEX_BIND_LIMIT_DEFAULT)
    }

    pub fn bind_limit_gemini(&self) -> f64 {
        clamp_platform_bind_limit(
            &self.config.bind_limit_gemini,
            BIND_LIMIT_MIN,
            GEMINI_BIND_LIMIT_DEFAULT,
        )
    }

    pub fn bind_limit_for(&self, platform: Option<BindPlatform>) -> f64 {
        match platform {
            Some(BindPlatform::Codex) => self.bind_limit_codex(),
            Some(BindPlatform::Gemini) => self.bind_limit_gemini(),
            Some(BindPlatform::Claude) | None => self.bind_limit(),
        }
    }

    /// Slots of `own` that count against the limit of `platform`. A slot of unknown platform counts:
    /// it may be the one that holds the exclusive seat.
    fn same_platform_count<F>(own: &[String], platform: BindPlatform, classify: &F) -> usize
    where
        F: Fn(&str) -> Option<BindPlatform>,
    {
        own.iter()
            .filter(|id| classify(id).is_none_or(|other| other == platform))
            .count()
    }

    fn check_bind_capacity<F>(
        &self,
        own: &[String],
        platform: Option<BindPlatform>,
        classify: &F,
    ) -> Result<(), BindError>
    where
        F: Fn(&str) -> Option<BindPlatform>,
    {
        let global_limit = self.bind_limit();
        match platform {
            Some(p @ (BindPlatform::Codex | BindPlatform::Gemini)) => {
                let plat_limit = self.bind_limit_for(Some(p));
                if Self::same_platform_count(own, p, classify) as f64 >= plat_limit {
                    return Err(BindError::BindLimit {
                        max: plat_limit as u32,
                    });
                }
                if own.len() as f64 >= global_limit {
                    return Err(BindError::BindLimit {
                        max: global_limit as u32,
                    });
                }
                Ok(())
            }
            Some(BindPlatform::Claude) | None => {
                if own.len() as f64 >= global_limit {
                    return Err(BindError::BindLimit {
                        max: global_limit as u32,
                    });
                }
                Ok(())
            }
        }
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
    /// Uses `self.vm_platform_of` when configured to enforce per-platform bind limits
    /// (`bind_limit_codex` / `bind_limit_gemini`), falling back to global `bind_limit` otherwise.
    pub fn bind(
        &mut self,
        proxy_id: &str,
        vm_id: &str,
        force: bool,
    ) -> Result<JsObject, BindError> {
        let vm = jsjson::js_trim(vm_id);
        let platform = (!vm.is_empty())
            .then(|| (self.vm_platform_of)(vm))
            .flatten();
        self.bind_with_platform(proxy_id, vm_id, force, platform)
    }

    /// Explicit bind with an explicit target `platform`, falling back to `self.vm_platform_of`
    /// to classify already-bound slots on the target proxy.
    pub fn bind_with_platform(
        &mut self,
        proxy_id: &str,
        vm_id: &str,
        force: bool,
        platform: Option<BindPlatform>,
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
            let effective_platform = platform.or_else(|| (self.vm_platform_of)(&vm));
            let classify = |id: &str| (self.vm_platform_of)(id);
            self.check_bind_capacity(&own, effective_platform, &classify)?;
        }
        self.commit_bind(idx, &vm, own);
        Ok(self.rows[idx].clone())
    }

    /// Explicit bind where the caller supplies a custom platform classifier for both the
    /// incoming slot and any already-bound slots on the proxy row.
    pub fn bind_with_classifier<F>(
        &mut self,
        proxy_id: &str,
        vm_id: &str,
        force: bool,
        platform: Option<BindPlatform>,
        classify: F,
    ) -> Result<JsObject, BindError>
    where
        F: Fn(&str) -> Option<BindPlatform>,
    {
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
            let effective_platform = platform
                .or_else(|| classify(&vm))
                .or_else(|| (self.vm_platform_of)(&vm));
            let combined = |id: &str| classify(id).or_else(|| (self.vm_platform_of)(id));
            self.check_bind_capacity(&own, effective_platform, &combined)?;
        }
        self.commit_bind(idx, &vm, own);
        Ok(self.rows[idx].clone())
    }

    fn commit_bind(&mut self, idx: usize, vm: &str, own: Vec<String>) {
        for (i, x) in self.rows.iter_mut().enumerate() {
            if i == idx {
                continue;
            }
            let ids = bound_vm_ids_of(x);
            if ids.iter().any(|id| id == vm) {
                let next: Vec<String> = ids.into_iter().filter(|id| id != vm).collect();
                set_bound_vm_ids(x, &next);
            }
        }
        if !own.iter().any(|id| id == vm) {
            let mut next = own;
            next.push(vm.to_string());
            set_bound_vm_ids(&mut self.rows[idx], &next);
        }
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

    /// Whether auto-allocation may use this row for a new slot of `owner`, seats aside.
    fn allocatable(&self, p: &JsObject, owner: Option<&str>, local_target: &str) -> bool {
        if self
            .eligibility
            .as_ref()
            .is_some_and(|e| e.reserved(p, owner))
        {
            return false;
        }
        if self
            .config
            .degraded_pool_ids
            .contains(&str_or_empty(p.get("id")))
        {
            return false;
        }
        if is_local_egress_proxy(Some(&row_value(p))) && str_or_empty(p.get("id")) != local_target {
            return false;
        }
        let st = status(p);
        if !enabled(p) || st == "dead" || st == "fail" {
            return false;
        }
        self.blocked(p).is_none()
    }

    /// Slots of `platform` a controller-local, platform-owned create can still bind: on one
    /// picked row (the `bind` rules), or over every row auto-allocation may use.
    pub fn open_seats(&self, proxy_id: Option<&str>, platform: BindPlatform) -> usize {
        let free = |p: &JsObject| {
            let own = bound_vm_ids_of(p);
            let mut room = self.bind_limit() - own.len() as f64;
            if platform != BindPlatform::Claude {
                let used = Self::same_platform_count(&own, platform, &self.vm_platform_of);
                room = room.min(self.bind_limit_for(Some(platform)) - used as f64);
            }
            room.max(0.0) as usize
        };
        match proxy_id {
            Some(id) => self
                .row(id)
                .filter(|p| enabled(p) && status(p) != "dead" && self.blocked(p).is_none())
                .map_or(0, free),
            None => self
                .rows
                .iter()
                .filter(|p| owner_of(p).is_none() && self.allocatable(p, None, LOCAL_EGRESS_ID))
                .map(free)
                .sum(),
        }
    }

    /// `allocateForVm(vmId, { ownerUserId, allowPlatformFallback })` — healthy row with room,
    /// same owner first (platform rows as fallback when allowed), `ok` before `unknown`,
    /// then fewest bound slots; stable order otherwise.
    pub fn allocate_for_vm(
        &mut self,
        vm_id: &str,
        owner_user_id: Option<&str>,
        allow_platform_fallback: bool,
    ) -> Option<JsObject> {
        let empty = std::collections::HashSet::new();
        self.allocate_for_vm_with_filter(
            vm_id,
            owner_user_id,
            allow_platform_fallback,
            &empty,
            false,
        )
    }

    /// Like `allocate_for_vm`, additionally rejecting any exit whose IPv4 `/24` is in
    /// `forbidden_subnets` and (when `forbid_datacenter` is true) any high-risk datacenter ISP.
    pub fn allocate_for_vm_with_filter(
        &mut self,
        vm_id: &str,
        owner_user_id: Option<&str>,
        allow_platform_fallback: bool,
        forbidden_subnets: &std::collections::HashSet<String>,
        forbid_datacenter: bool,
    ) -> Option<JsObject> {
        let platform = (self.vm_platform_of)(vm_id);
        self.allocate_for_vm_with_filter_and_platform(
            vm_id,
            owner_user_id,
            allow_platform_fallback,
            forbidden_subnets,
            forbid_datacenter,
            platform,
            |_| None,
        )
    }

    /// Like `allocate_for_vm_with_filter`, additionally enforcing per-platform exclusivity
    /// limits (`bind_limit_codex` / `bind_limit_gemini`) using `platform` and `classify`.
    #[allow(clippy::too_many_arguments)]
    pub fn allocate_for_vm_with_filter_and_platform<F>(
        &mut self,
        vm_id: &str,
        owner_user_id: Option<&str>,
        allow_platform_fallback: bool,
        forbidden_subnets: &std::collections::HashSet<String>,
        forbid_datacenter: bool,
        platform: Option<BindPlatform>,
        classify: F,
    ) -> Option<JsObject>
    where
        F: Fn(&str) -> Option<BindPlatform>,
    {
        if vm_id.is_empty() {
            return None;
        }
        let owner = owner_user_id
            .map(jsjson::js_trim)
            .filter(|o| !o.is_empty())
            .map(str::to_string);
        let owner_compatible = |row: &JsObject| -> bool {
            let row_owner = owner_of(row);
            match (row_owner.as_deref(), owner.as_deref()) {
                (Some(po), Some(vo)) => po == vo,
                (Some(_), None) => false,
                (None, Some(_)) => allow_platform_fallback,
                (None, None) => true,
            }
        };
        if self
            .rows
            .iter()
            .any(|p| bound_vm_ids_of(p).iter().any(|v| v == vm_id) && self.blocked(p).is_some())
        {
            return None;
        }
        if let Some(existing) = self.rows.iter().find(|p| {
            enabled(p)
                && self.blocked(p).is_none()
                && owner_compatible(p)
                && bound_vm_ids_of(p).iter().any(|v| v == vm_id)
        }) {
            return Some(existing.clone());
        }
        let effective_platform = platform
            .or_else(|| classify(vm_id))
            .or_else(|| (self.vm_platform_of)(vm_id));
        let node = self.node_of(vm_id);
        let local_target = local_egress_id_for_node(node.as_deref().unwrap_or(""));
        if local_target != LOCAL_EGRESS_ID && self.row_index(LOCAL_EGRESS_ID).is_some() {
            let n = local_egress_node_id(&local_target);
            self.ensure_local_for_node(n.as_deref());
        }
        let combined = |id: &str| classify(id).or_else(|| (self.vm_platform_of)(id));
        let isp_tier = |p: &JsObject| {
            crate::proxy_risk::classify_proxy_isp_tier(
                p.get("geo_isp").and_then(JsValue::as_str),
                p.get("geo_asn")
                    .or_else(|| p.get("asn"))
                    .and_then(JsValue::as_str),
                p.get("label").and_then(JsValue::as_str),
                p.get("host").and_then(JsValue::as_str),
            )
            .0
        };
        let row_subnet = |p: &JsObject| {
            p.get("geo_ip")
                .and_then(JsValue::as_str)
                .and_then(crate::proxy_risk::ipv4_slash24)
                .or_else(|| {
                    p.get("host")
                        .and_then(JsValue::as_str)
                        .and_then(crate::proxy_risk::ipv4_slash24)
                })
        };
        let eligible = |p: &JsObject| {
            if forbid_datacenter
                && isp_tier(p) == crate::proxy_risk::ProxyIspTier::DatacenterHighRisk
            {
                return false;
            }
            if !forbidden_subnets.is_empty() {
                if let Some(sub) = row_subnet(p) {
                    if forbidden_subnets.contains(&sub) {
                        return false;
                    }
                }
            }
            self.allocatable(p, owner.as_deref(), &local_target)
                && self
                    .check_bind_capacity(&bound_vm_ids_of(p), effective_platform, &combined)
                    .is_ok()
        };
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
                .then(isp_tier(a).alloc_rank().cmp(&isp_tier(b).alloc_rank()))
                .then(bound_vm_ids_of(a).len().cmp(&bound_vm_ids_of(b).len()))
        });
        let pick = str_or_empty(candidates.first()?.get("id"));
        self.bind_with_classifier(&pick, vm_id, false, effective_platform, classify)
            .ok()
    }
}

#[cfg(test)]
mod risk_alloc_tests {
    use super::*;
    use std::collections::HashSet;

    fn mk_proxy(id: &str, host: &str, isp: &str) -> JsObject {
        let mut o = JsObject::new();
        o.set("id", id);
        o.set("host", host);
        o.set("port", 1080.0);
        o.set("enabled", true);
        o.set("status", "ok");
        o.set("geo_ip", host);
        o.set("geo_isp", isp);
        o
    }

    #[test]
    fn allocate_prefers_residential_and_respects_subnet_and_dc_filters() {
        let mut pool = ProxyPool::new(
            vec![
                mk_proxy("px-dc", "192.0.2.218", "Cogent Communications"),
                mk_proxy("px-unk", "203.0.113.10", "Regional Fiber"),
                mk_proxy("px-res", "198.18.0.30", "AT&T Enterprises, LLC"),
            ],
            PoolConfig::default(),
        );

        // Residential ISP is chosen first even when listed last.
        let p = pool.allocate_for_vm("vm-a", None, false).unwrap();
        assert_eq!(str_or_empty(p.get("id")), "px-res");

        // Excluding residential's /24 and forbidding datacenter picks unknown over Cogent DC.
        let mut forbidden = HashSet::new();
        forbidden.insert("198.18.0.0/24".to_owned());
        let p2 = pool
            .allocate_for_vm_with_filter("vm-b", None, false, &forbidden, true)
            .unwrap();
        assert_eq!(str_or_empty(p2.get("id")), "px-unk");

        // Excluding both residential & unknown /24 while forbidding DC yields None (rejects Cogent).
        forbidden.insert("203.0.113.0/24".to_owned());
        assert!(
            pool.allocate_for_vm_with_filter("vm-c", None, false, &forbidden, true)
                .is_none()
        );
    }

    #[test]
    fn pool_config_of_forwards_platform_bind_limits_and_enforces_codex_gemini_exclusivity() {
        let mut cfg_js = crate::proxy_pool::default_pool_config();
        cfg_js.set("bind_limit", 5.0);
        cfg_js.set("bind_limit_codex", 1.0);
        cfg_js.set("bind_limit_gemini", 1.0);
        let parsed = crate::proxy_pool::pool_config_of(&cfg_js);
        assert_eq!(parsed.bind_limit, JsValue::from(5.0));
        assert_eq!(parsed.bind_limit_codex, JsValue::from(1.0));
        assert_eq!(parsed.bind_limit_gemini, JsValue::from(1.0));

        // Codex 1:1 exclusivity via vm_platform_of on ProxyPool::bind().
        let mut pool = ProxyPool::new(
            vec![mk_proxy("px-1", "198.18.0.10", "AT&T Enterprises, LLC")],
            parsed.clone(),
        );
        pool.vm_platform_of = Box::new(|id| {
            if id.starts_with("codex-") {
                Some(BindPlatform::Codex)
            } else if id.starts_with("gem-") {
                Some(BindPlatform::Gemini)
            } else if id.starts_with("claude-") {
                Some(BindPlatform::Claude)
            } else {
                None
            }
        });

        assert!(pool.bind("px-1", "codex-1", false).is_ok());
        assert_eq!(
            pool.bind("px-1", "codex-2", false),
            Err(BindError::BindLimit { max: 1 })
        );
        // Gemini on the same proxy has its own 1:1 cap, second Gemini is rejected.
        assert!(pool.bind("px-1", "gem-1", false).is_ok());
        assert_eq!(
            pool.bind("px-1", "gem-2", false),
            Err(BindError::BindLimit { max: 1 })
        );
        // Claude still follows global bind_limit (5).
        assert!(pool.bind("px-1", "claude-1", false).is_ok());
        assert!(pool.bind("px-1", "claude-2", false).is_ok());
        assert!(pool.bind("px-1", "claude-3", false).is_ok());
        // Now total bound is 5 == global bind_limit -> 6th slot rejected.
        assert_eq!(
            pool.bind("px-1", "claude-4", false),
            Err(BindError::BindLimit { max: 5 })
        );

        // Legacy callers without platform info fall back to global bind_limit.
        let mut legacy_pool = ProxyPool::new(
            vec![mk_proxy("px-2", "198.18.0.11", "AT&T Enterprises, LLC")],
            parsed,
        );
        assert!(legacy_pool.bind("px-2", "vm-1", false).is_ok());
        assert!(legacy_pool.bind("px-2", "vm-2", false).is_ok());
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
/// object (connection fields and egress policy) and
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
            // Boot builds the helper from vm.proxy, while a live edit uses the pool row.
            for flag in ["domain_forward", "dns_disable_svcb_https"] {
                if p.get(flag) == Some(&JsValue::Bool(true)) {
                    o.set(flag, true);
                }
            }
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
    fn degraded_pool_rows_are_bound_by_hand_only() {
        let row = |id: &str, bound: &str| {
            obj(&format!(
                r#"{{"id":"{id}","enabled":true,"status":"ok","host":"192.0.2.1","bound_vm_ids":[{bound}]}}"#
            ))
        };
        let mut pool = ProxyPool::new(
            vec![row("kept", r#""vm-a""#), row("shared", "")],
            PoolConfig {
                bind_limit: JsValue::from(2.0),
                degraded_pool_ids: vec!["kept".into()],
                ..PoolConfig::default()
            },
        );
        let id = |r: Option<JsObject>| r.map(|r| str_or_empty(r.get("id")));
        assert_eq!(pool.open_seats(None, BindPlatform::Claude), 2);
        assert_eq!(pool.open_seats(Some("kept"), BindPlatform::Claude), 1);
        // The slot already on the row stays there; new slots go elsewhere until none is left.
        assert_eq!(
            id(pool.allocate_for_vm("vm-a", None, true)).as_deref(),
            Some("kept")
        );
        for vm in ["vm-b", "vm-c"] {
            assert_eq!(
                id(pool.allocate_for_vm(vm, None, true)).as_deref(),
                Some("shared")
            );
        }
        assert!(pool.allocate_for_vm("vm-d", None, true).is_none());
        assert!(pool.bind("kept", "vm-d", false).is_ok());
    }

    #[test]
    fn open_seats_counts_only_rows_a_new_slot_can_bind() {
        let mut pool = ProxyPool::new(
            vec![
                obj(
                    r#"{"id":"p1","enabled":true,"status":"ok","host":"1.2.3.4","bound_vm_ids":["vm-a"]}"#,
                ),
                obj(r#"{"id":"p2","enabled":true,"status":"unknown","host":"1.2.3.5"}"#),
                obj(r#"{"id":"dead","enabled":true,"status":"dead","host":"1.2.3.6"}"#),
                obj(r#"{"id":"off","enabled":false,"status":"ok","host":"1.2.3.7"}"#),
                obj(
                    r#"{"id":"owned","enabled":true,"status":"ok","host":"1.2.3.8","owner_user_id":"u1"}"#,
                ),
            ],
            PoolConfig {
                bind_limit: JsValue::from(2.0),
                ..PoolConfig::default()
            },
        );
        let claude = BindPlatform::Claude;
        assert_eq!(pool.open_seats(None, claude), 3);
        assert_eq!(pool.open_seats(Some("p1"), claude), 1);
        assert_eq!(pool.open_seats(Some("dead"), claude), 0);
        assert_eq!(pool.open_seats(Some("missing"), claude), 0);

        // A Codex slot takes the only Codex seat of a row; a Claude slot leaves it open.
        let codex = BindPlatform::Codex;
        for (bound, open) in [(BindPlatform::Codex, 0), (BindPlatform::Claude, 1)] {
            pool.vm_platform_of = Box::new(move |id| (id == "vm-a").then_some(bound));
            assert_eq!(pool.open_seats(Some("p1"), codex), open);
            assert_eq!(pool.open_seats(None, codex), open + 1);
            assert_eq!(
                pool.check_bind_capacity(&["vm-a".to_owned()], Some(codex), &pool.vm_platform_of)
                    .is_ok(),
                open > 0
            );
        }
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

    #[test]
    fn allocate_for_vm_with_filter_and_platform_rejects_cross_tenant_existing_binding() {
        let mut pool = ProxyPool::new(
            vec![
                obj(
                    r#"{"id":"px-tenant-a","enabled":true,"status":"ok","host":"1.2.3.4","owner_user_id":"user-a","bound_vm_ids":["vm-b"]}"#,
                ),
                obj(
                    r#"{"id":"px-tenant-b","enabled":true,"status":"ok","host":"5.6.7.8","owner_user_id":"user-b"}"#,
                ),
            ],
            PoolConfig::default(),
        );
        let empty = std::collections::HashSet::new();
        let allocated = pool
            .allocate_for_vm_with_filter_and_platform(
                "vm-b",
                Some("user-b"),
                false,
                &empty,
                false,
                Some(BindPlatform::Claude),
                |_| Some(BindPlatform::Claude),
            )
            .expect("should allocate tenant-b's own proxy rather than cross-tenant existing");
        assert_eq!(str_or_empty(allocated.get("id")), "px-tenant-b");

        // Platform VM (`owner = None`) must not reuse a tenant-owned proxy either.
        let mut pool2 = ProxyPool::new(
            vec![obj(
                r#"{"id":"px-tenant-a","enabled":true,"status":"ok","host":"1.2.3.4","owner_user_id":"user-a","bound_vm_ids":["vm-plat"]}"#,
            )],
            PoolConfig::default(),
        );
        assert!(
            pool2
                .allocate_for_vm_with_filter_and_platform(
                    "vm-plat",
                    None,
                    true,
                    &empty,
                    false,
                    Some(BindPlatform::Claude),
                    |_| Some(BindPlatform::Claude),
                )
                .is_none(),
            "platform VM must not reuse tenant-owned proxy"
        );
    }
}
