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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BindPlatform {
    Claude,
    Codex,
    Gemini,
}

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

pub fn clamp_bind_limit(value: &JsValue, fallback: f64) -> f64 {
    let n = match value {
        JsValue::Number(n) => *n,
        JsValue::String(s) => jsjson::js_string_to_number(s),
        JsValue::Bool(b) => f64::from(u8::from(*b)),
        _ => f64::NAN,
    };
    normalize_limit(n, fallback)
}

fn normalize_limit(n: f64, fallback: f64) -> f64 {
    if !n.is_finite() || n.fract() != 0.0 {
        return fallback;
    }
    n.clamp(BIND_LIMIT_MIN, BIND_LIMIT_MAX)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ProxySeats {
    pub used: usize,
    pub limit: usize,
}

pub struct GeminiBinding {
    pub used: usize,
    pub address_supported: bool,
    pub subnet_conflict: bool,
}

impl ProxySeats {
    pub fn new(used: usize, limit: f64) -> Self {
        Self {
            used,
            limit: normalize_limit(limit, MAX_VMS_PER_PROXY) as usize,
        }
    }

    pub fn remaining(self) -> usize {
        self.limit.saturating_sub(self.used)
    }

    pub fn check(self) -> Result<(), BindError> {
        if self.remaining() == 0 {
            return Err(BindError::BindLimit {
                max: self.limit as u32,
            });
        }
        Ok(())
    }
}

#[derive(Clone, Copy)]
pub struct ProxyState<'a> {
    pub enabled: bool,
    pub status: &'a str,
    pub blocked: Option<&'a str>,
    pub local: bool,
}

impl<'a> ProxyState<'a> {
    pub fn from_public(row: &'a serde_json::Value) -> Self {
        let text = |key: &str| {
            row.get(key)
                .and_then(serde_json::Value::as_str)
                .unwrap_or("")
        };
        let reason = text("blocked_reason");
        Self {
            enabled: row["enabled"] == true,
            status: text("status"),
            blocked: (!reason.is_empty()).then_some(reason),
            local: is_local_egress_id(text("id"))
                || ["host", "kind", "scheme"]
                    .iter()
                    .any(|k| text(k).eq_ignore_ascii_case("local")),
        }
    }

    pub fn check(self, allow_failed: bool) -> Result<(), BindError> {
        if !self.enabled || self.status == "dead" || (!allow_failed && self.status == "fail") {
            return Err(BindError::Disabled);
        }
        if let Some(reason) = self.blocked {
            return Err(BindError::Blocked(reason.into()));
        }
        Ok(())
    }

    pub fn new_binding_reason(
        self,
        platform: BindPlatform,
        vm: ProxySeats,
        gemini: Option<&GeminiBinding>,
    ) -> Option<&'static str> {
        if let Err(error) = self.check(platform == BindPlatform::Claude) {
            return Some(match error {
                BindError::Blocked(ref reason) if reason == "ipv6_disabled" => "IPv6 出口已关闭",
                BindError::Blocked(_) => "代理地址不可用",
                _ if !self.enabled => "代理已停用",
                _ => "代理探测失败",
            });
        }
        if self.local {
            return Some("本机出口须按槽位所在机器单独选择");
        }
        let seats = if platform == BindPlatform::Gemini {
            let Some(binding) = gemini else {
                return Some("Gemini 宿主清单不可用，请稍后重试");
            };
            if !binding.address_supported {
                return Some("Gemini 不支持该代理地址");
            }
            if binding.subnet_conflict && binding.used == 0 {
                return Some("Gemini 同一 /24 网段已有占用");
            }
            ProxySeats::new(binding.used, vm.limit as f64)
        } else {
            vm
        };
        seats.check().err().map(|_| "代理名额已满")
    }

    pub fn auto_rank(
        self,
        seats: ProxySeats,
        reserved: bool,
        risk_rank: u8,
        other_load: usize,
    ) -> Option<(u8, u8, usize)> {
        if self.local || reserved || seats.remaining() == 0 {
            return None;
        }
        self.check(false).ok()?;
        let health = match self.status {
            "ok" => 0,
            "unknown" => 1,
            _ => 2,
        };
        Some((health, risk_rank, seats.used.saturating_add(other_load)))
    }
}

pub fn public_vm_seats(row: &serde_json::Value) -> ProxySeats {
    let used = row["bound_vm_ids"].as_array().map_or_else(
        || row["bound_count"].as_f64().unwrap_or_default() as usize,
        Vec::len,
    );
    ProxySeats::new(
        used,
        row["bind_limit"].as_f64().unwrap_or(MAX_VMS_PER_PROXY),
    )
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

pub fn bound_vm_ids_of(row: &JsObject) -> Vec<String> {
    match row.get("bound_vm_ids") {
        Some(JsValue::Array(a)) if !a.is_empty() => parse_bound_vm_ids(row.get("bound_vm_ids")),
        _ => parse_bound_vm_ids(row.get("bound_vm_id")),
    }
}

fn has_vm(row: &JsObject, vm_id: &str) -> bool {
    if let Some(JsValue::Array(ids)) = row.get("bound_vm_ids")
        && !ids.is_empty()
        && ids.len() <= BIND_LIMIT_MAX as usize
        && ids.iter().all(|id| matches!(id, JsValue::String(_)))
    {
        return !vm_id.is_empty()
            && ids
                .iter()
                .any(|id| id.as_str().map(jsjson::js_trim) == Some(vm_id));
    }
    bound_vm_ids_of(row).iter().any(|v| v == vm_id)
}

fn set_bound_vm_ids(row: &mut JsObject, ids: &[String]) {
    let arr: Vec<JsValue> = ids.iter().map(|s| JsValue::from(s.as_str())).collect();
    let next = normalize_vm_ids(&arr);
    // Keep `bound_vm_ids` before `bound_vm_id` key order for new rows.
    let first = next.first().cloned();
    row.set(
        "bound_vm_ids",
        JsValue::Array(next.into_iter().map(JsValue::from).collect()),
    );
    row.set("bound_vm_id", JsValue::from(first));
}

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

#[derive(Clone, Debug, Default)]
pub struct PoolConfig {
    pub bind_limit: JsValue,
    pub ipv6_enabled: bool,
    pub degraded_pool_ids: Vec<String>,
}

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
    pub vm_node_of: VmNodeOf,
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

    pub(crate) fn state<'a>(&self, row: &'a JsObject) -> ProxyState<'a> {
        let value = row_value(row);
        ProxyState {
            enabled: enabled(row),
            status: row.get("status").and_then(JsValue::as_str).unwrap_or(""),
            blocked: proxy_blocked_reason(Some(&value), self.config.ipv6_enabled),
            local: is_local_egress_proxy(Some(&value)),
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

    pub fn row_for_vm(&self, vm_id: &str) -> Option<&JsObject> {
        if vm_id.is_empty() {
            return None;
        }
        self.rows.iter().find(|r| has_vm(r, vm_id))
    }

    pub fn usable_proxy_for_vm(&self, vm_id: &str) -> Option<&JsObject> {
        let p = self.row_for_vm(vm_id)?;
        self.state(p).check(true).ok().map(|_| p)
    }

    fn node_of(&self, vm_id: &str) -> Option<String> {
        (self.vm_node_of)(vm_id).filter(|n| !n.is_empty())
    }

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
        if !force {
            self.state(p).check(true)?;
        } else if let Some(reason) = self.blocked(p) {
            return Err(BindError::Blocked(reason.into()));
        }
        if vm.is_empty() {
            return Err(BindError::VmIdRequired);
        }
        let own = bound_vm_ids_of(p);
        if !force && !own.contains(&vm) {
            ProxySeats::new(own.len(), self.bind_limit()).check()?;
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

    fn reserved(&self, row: &JsObject, owner: Option<&str>) -> bool {
        self.eligibility
            .as_ref()
            .is_some_and(|e| e.reserved(row, owner))
            || self
                .config
                .degraded_pool_ids
                .contains(&str_or_empty(row.get("id")))
    }

    pub(crate) fn seats(&self, row: &JsObject) -> ProxySeats {
        ProxySeats::new(bound_vm_ids_of(row).len(), self.bind_limit())
    }

    pub fn import_candidate(&self) -> Option<&JsObject> {
        self.rows
            .iter()
            .filter_map(|row| {
                let id = row.get("id")?.as_str()?.trim();
                if id.is_empty() || owner_of(row).is_some() {
                    return None;
                }
                let rank =
                    self.state(row)
                        .auto_rank(self.seats(row), self.reserved(row, None), 0, 0)?;
                Some(((rank, id), row))
            })
            .min_by_key(|(key, _)| *key)
            .map(|(_, row)| row)
    }

    pub fn open_seats(&self, proxy_id: Option<&str>) -> usize {
        match proxy_id {
            Some(id) => self
                .row(id)
                .filter(|p| self.state(p).check(false).is_ok())
                .map_or(0, |p| self.seats(p).remaining()),
            None => self
                .rows
                .iter()
                .filter(|p| owner_of(p).is_none())
                .filter_map(|p| {
                    let seats = self.seats(p);
                    self.state(p)
                        .auto_rank(seats, self.reserved(p, None), 0, 0)?;
                    Some(seats.remaining())
                })
                .sum(),
        }
    }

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

    pub fn allocate_for_vm_with_filter(
        &mut self,
        vm_id: &str,
        owner_user_id: Option<&str>,
        allow_platform_fallback: bool,
        forbidden_subnets: &std::collections::HashSet<String>,
        forbid_datacenter: bool,
    ) -> Option<JsObject> {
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
            .any(|p| has_vm(p, vm_id) && self.blocked(p).is_some())
        {
            return None;
        }
        if let Some(existing) = self
            .rows
            .iter()
            .find(|p| has_vm(p, vm_id) && enabled(p) && owner_compatible(p))
        {
            return Some(existing.clone());
        }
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
        let (_, row) = self
            .rows
            .iter()
            .filter(|p| owner_compatible(p))
            .filter_map(|p| {
                let tier = isp_tier(p);
                if (forbid_datacenter
                    && tier == crate::proxy_risk::ProxyIspTier::DatacenterHighRisk)
                    || (!forbidden_subnets.is_empty()
                        && row_subnet(p).is_some_and(|s| forbidden_subnets.contains(&s)))
                {
                    return None;
                }
                let rank = self.state(p).auto_rank(
                    self.seats(p),
                    self.reserved(p, owner.as_deref()),
                    tier.alloc_rank(),
                    0,
                )?;
                Some(((owner_of(p) != owner, rank), p))
            })
            .min_by_key(|(rank, _)| *rank)?;
        let pick = str_or_empty(row.get("id"));
        self.bind(&pick, vm_id, false).ok()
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
    fn bound_lookup_accepts_legacy_rows_and_respects_the_id_cap() {
        let mut row = JsObject::new().with("bound_vm_id", "old");
        assert!(has_vm(&row, "old"));
        row.set(
            "bound_vm_ids",
            vec![JsValue::from(" abc "), JsValue::from("abc")],
        );
        assert!(has_vm(&row, "abc"));
        assert!(!has_vm(&row, "old"));
        row.set(
            "bound_vm_ids",
            (0..=32)
                .map(|i| JsValue::from(format!("vm-{i}")))
                .collect::<Vec<_>>(),
        );
        assert!(has_vm(&row, "vm-31"));
        assert!(!has_vm(&row, "vm-32"));
    }

    #[test]
    fn automatic_binding_never_spends_a_local_seat_when_external_pool_is_full() {
        let mut pool = ProxyPool::new(
            vec![mk_proxy("remote", "proxy.example.org", "")],
            PoolConfig {
                bind_limit: 0.0.into(),
                ..Default::default()
            },
        );
        let local = pool.ensure_local_for_node(None);
        assert_eq!(pool.bind_limit(), 1.0);
        pool.bind("remote", "claude", false).unwrap();
        assert!(pool.allocate_for_vm("codex", None, true).is_none());
        assert_eq!(pool.open_seats(None), 0);
        pool.bind(&local, "codex", false).unwrap();
        assert_eq!(
            pool.allocate_for_vm("codex", None, false)
                .unwrap()
                .get("id"),
            Some(&JsValue::from(local))
        );
    }

    #[test]
    fn failed_rebind_keeps_the_previous_seat_and_honours_ipv6() {
        let mut pool = ProxyPool::new(
            vec![
                mk_proxy("old", "proxy.example.org", ""),
                mk_proxy("new", "2001:db8::1", ""),
            ],
            PoolConfig {
                bind_limit: 1.0.into(),
                ..Default::default()
            },
        );
        pool.bind("old", "claude", false).unwrap();
        assert_eq!(
            pool.bind("new", "claude", false),
            Err(BindError::Blocked("ipv6_disabled".into()))
        );
        pool.config.ipv6_enabled = true;
        pool.bind("new", "codex", false).unwrap();
        assert_eq!(
            pool.bind("new", "claude", false),
            Err(BindError::BindLimit { max: 1 })
        );
        pool.unbind_vm("codex");
        pool.rows[1].set("enabled", false);
        assert_eq!(pool.bind("new", "claude", false), Err(BindError::Disabled));
        pool.rows.pop();
        assert_eq!(pool.bind("new", "claude", false), Err(BindError::NotFound));
        assert_eq!(bound_vm_ids_of(&pool.rows[0]), ["claude"]);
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

        let p = pool.allocate_for_vm("vm-a", None, false).unwrap();
        assert_eq!(str_or_empty(p.get("id")), "px-res");

        let mut forbidden = HashSet::new();
        forbidden.insert("198.18.0.0/24".to_owned());
        let p2 = pool
            .allocate_for_vm_with_filter("vm-b", None, false, &forbidden, true)
            .unwrap();
        assert_eq!(str_or_empty(p2.get("id")), "px-unk");

        forbidden.insert("203.0.113.0/24".to_owned());
        assert!(
            pool.allocate_for_vm_with_filter("vm-c", None, false, &forbidden, true)
                .is_none()
        );
    }

    #[test]
    fn pool_load_and_update_mirror_only_the_global_limit() {
        let legacy = JsObject::new()
            .with("bind_limit_codex", 1.0)
            .with("bind_limit_gemini", 1.0);
        let mut pool = crate::proxy_pool::Pool::load(&[], Some(&legacy), 0);
        for (patch, expected) in [
            (legacy.clone(), MAX_VMS_PER_PROXY),
            (legacy.with("bind_limit", 8.0), 8.0),
            (JsObject::new().with("bind_limit", 1.0), 1.0),
        ] {
            pool.update_config(&patch).unwrap();
            assert_eq!(pool.pool.bind_limit(), expected);
            for key in ["bind_limit", "bind_limit_codex", "bind_limit_gemini"] {
                assert_eq!(pool.config.get(key), Some(&JsValue::from(expected)));
            }
        }
    }

    #[test]
    fn legacy_platform_limits_do_not_reduce_shared_bind_capacity() {
        let mut cfg_js = crate::proxy_pool::default_pool_config();
        cfg_js.set("bind_limit", 5.0);
        cfg_js.set("bind_limit_codex", 1.0);
        cfg_js.set("bind_limit_gemini", 1.0);
        let mut loaded = crate::proxy_pool::Pool::load(
            &[mk_proxy("px-1", "198.18.0.10", "AT&T Enterprises, LLC")],
            Some(&cfg_js),
            0,
        );
        let pool = &mut loaded.pool;
        assert!(pool.bind("px-1", "codex-1", false).is_ok());
        pool.bind("px-1", "codex-2", false).unwrap();
        assert!(pool.bind("px-1", "gem-1", false).is_ok());
        assert!(pool.allocate_for_vm("gem-2", None, false).is_some());
        assert!(pool.bind("px-1", "claude-1", false).is_ok());
        assert_eq!(pool.open_seats(None), 0);
        assert!(pool.allocate_for_vm("gem-3", None, false).is_none());
        assert_eq!(
            pool.bind("px-1", "codex-3", false),
            Err(BindError::BindLimit { max: 5 })
        );
        pool.bind("px-1", "codex-1", false).unwrap();
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ExitPurpose {
    Create {
        owner_user_id: Option<String>,
        allow_platform_fallback: bool,
    },
    Boot {
        owner_user_id: Option<String>,
        allow_platform_fallback: bool,
    },
}

#[derive(Clone, Debug, PartialEq)]
pub enum ExitDecision {
    Keep(JsObject),
    Assigned(JsObject),
    NoneAvailable,
}

#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum ExitError {
    #[error("proxy_unavailable")]
    ProxyUnavailable { proxy_id: String, reason: String },
    #[error("exit_change_forbidden")]
    ExitChangeForbidden {
        from: Option<String>,
        to: Option<String>,
    },
}

impl ExitError {
    pub fn unschedulable_detail(&self) -> String {
        match self {
            ExitError::ProxyUnavailable { proxy_id, .. } => {
                format!("bound_proxy_unavailable:{proxy_id}")
            }
            ExitError::ExitChangeForbidden { .. } => "exit_change_forbidden".into(),
        }
    }
}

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
    if is_local_egress_proxy(vm.get("proxy")) {
        let local = pool.ensure_local_for_node(pool.node_of(&vm_id).as_deref());
        return keep_bound(pool, &vm_id, &local).map(ExitDecision::Keep);
    }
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
    // Boot never allocates an exit for an unbound slot: "never had one" cannot be distinguished
    // from "lost it", so return `NoneAvailable` (409 `proxy_required`); only Create allocates.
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

fn keep_bound(pool: &mut ProxyPool, vm_id: &str, proxy_id: &str) -> Result<JsObject, ExitError> {
    let unavailable = |reason: &str| ExitError::ProxyUnavailable {
        proxy_id: proxy_id.to_string(),
        reason: reason.into(),
    };
    let Some(row) = pool.row(proxy_id) else {
        return Err(unavailable("proxy_not_found"));
    };
    // Operator disable blocks boot, but probe quarantine (`dead` + `last_error`) does not:
    // health probes never take a slot's bound exit away.
    if !enabled(row) && !probe_quarantined(row) {
        return Err(unavailable("proxy_disabled"));
    }
    if let Some(b) = pool.blocked(row) {
        return Err(unavailable(b));
    }
    if bound_vm_ids_of(row).iter().any(|v| v == vm_id) {
        return Ok(row.clone());
    }
    // Re-attach forced to the same row only; never silently move the slot to another exit.
    match pool.bind(proxy_id, vm_id, true) {
        Ok(r) if str_or_empty(r.get("id")) == proxy_id => Ok(r),
        Ok(_) => Err(unavailable("local_target_changed")),
        Err(e) => Err(unavailable(&e.to_string())),
    }
}

pub fn probe_quarantined(row: &JsObject) -> bool {
    !enabled(row) && status(row) == "dead" && row.get("last_error").is_some_and(JsValue::truthy)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExitChange {
    AssignWhenUnbound,
    Explicit,
    Forbidden,
}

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
            // Boot builds the helper from `vm.proxy`, while a live edit uses the pool row.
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

pub fn exit_change_for(op: &crate::state::LifecycleOp) -> ExitChange {
    match op {
        crate::state::LifecycleOp::Create { .. } => ExitChange::AssignWhenUnbound,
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
        assert_eq!(pool.open_seats(None), 2);
        assert_eq!(pool.open_seats(Some("kept")), 1);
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
                obj(r#"{"id":"fail","enabled":true,"status":"fail","host":"1.2.3.9"}"#),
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
        assert_eq!(pool.open_seats(None), 3);
        assert_eq!(pool.open_seats(Some("p1")), 1);
        assert_eq!(pool.open_seats(Some("fail")), 0);
        assert_eq!(pool.open_seats(Some("dead")), 0);
        assert_eq!(pool.open_seats(Some("missing")), 0);
        pool.bind("p1", "vm-b", false).unwrap();
        assert_eq!(pool.open_seats(Some("p1")), 0);
        assert_eq!(pool.open_seats(None), 2);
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
        assert_eq!(ip.as_deref(), Some("5.6.7.8"));
        let named = obj(r#"{"id":"px-3","host":"proxy.example.com"}"#);
        assert_eq!(resolve_proxy_geo_and_ip(Some(&named), None), (None, None));
    }

    #[test]
    fn allocate_for_vm_with_filter_rejects_cross_tenant_existing_binding() {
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
            .allocate_for_vm_with_filter("vm-b", Some("user-b"), false, &empty, false)
            .expect("should allocate tenant-b's own proxy rather than cross-tenant existing");
        assert_eq!(str_or_empty(allocated.get("id")), "px-tenant-b");

        let mut pool2 = ProxyPool::new(
            vec![obj(
                r#"{"id":"px-tenant-a","enabled":true,"status":"ok","host":"1.2.3.4","owner_user_id":"user-a","bound_vm_ids":["vm-plat"]}"#,
            )],
            PoolConfig::default(),
        );
        assert!(
            pool2
                .allocate_for_vm_with_filter("vm-plat", None, true, &empty, false,)
                .is_none(),
            "platform VM must not reuse tenant-owned proxy"
        );
    }
}
