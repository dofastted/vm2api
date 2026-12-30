//! Panel RBAC, a line-by-line port of `src/lib/admin/panel-acl.mjs` (whole file, lines 11-296).
//!
//! * `admin` — full console + user management
//! * `super` — overview / cluster / logs / statistics + VM page (schedule only)
//! * `user`  — tenant: vm (view, no reauth) / keys / billing / logs / statistics
//!
//! Equivalence: `tests/acl_golden.rs` replays Node's `authorizePanelRoute` over every inventory
//! endpoint (plus edge paths) x methods x roles.

use crate::jscompat_local::js_trim;
use crate::shop_route::{crag_shop_route, gemini_crag_shop_route};
use regex::Regex;
use serde::Serialize;
use std::sync::LazyLock;

/// `PANEL_VIEWS` aligned 1:1 with `src/lib/admin/panel-acl.mjs:11-33`.
pub const PANEL_VIEWS: &[&str] = &[
    "overview",
    "cluster",
    "vm",
    "import",
    "pools",
    "specs",
    "proxies",
    "models",
    "risk",
    "system",
    "keys",
    "api",
    "anthropic",
    "logs",
    "statistics",
    "database",
    "settings",
    "plugins",
    "users",
    "wrap",
    "billing",
    "crag-subscription",
    "machines",
];

/// Retired views (empty: `api` and `anthropic` are active in [`PANEL_VIEWS`]).
pub const RETIRED_VIEWS: &[&str] = &[];

const USER_VIEWS: &[&str] = &[
    "vm",
    "specs",
    "keys",
    "billing",
    "logs",
    "statistics",
    "crag-subscription",
];
const SUPER_VIEWS: &[&str] = &[
    "overview",
    "cluster",
    "logs",
    "statistics",
    "vm",
    "specs",
    "crag-subscription",
];

const USER_CAPS: &[&str] = &[
    "panel.read",
    "vm.read",
    "vm.schedule",
    "vm.create",
    "keys.write",
    "billing.read",
];
const SUPER_CAPS: &[&str] = &["panel.read", "vm.read", "vm.schedule"];
const ADMIN_CAPS: &[&str] = &["*"];

/// Normalized panel role (`normalizePanelRole`).
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub enum PanelRole {
    Admin,
    Super,
    User,
    Unknown,
    Extension(&'static crate::ext::RoleSpec),
}

impl Serialize for PanelRole {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

impl PanelRole {
    pub fn as_str(self) -> &'static str {
        match self {
            PanelRole::Admin => "admin",
            PanelRole::Super => "super",
            PanelRole::User => "user",
            Self::Unknown => "unknown",
            Self::Extension(spec) => spec.name,
        }
    }
}

/// Only explicit built-in roles have implicit access.
pub fn normalize_panel_role(role: Option<&str>) -> PanelRole {
    let lowered = js_trim(role.unwrap_or("")).to_lowercase();
    match lowered.as_str() {
        "admin" => PanelRole::Admin,
        "super" => PanelRole::Super,
        "user" => PanelRole::User,
        _ => PanelRole::Unknown,
    }
}

/// `viewsForRole(role)`.
pub fn views_for_role(role: PanelRole) -> &'static [&'static str] {
    match role {
        PanelRole::Admin => PANEL_VIEWS,
        PanelRole::Super => SUPER_VIEWS,
        PanelRole::User => USER_VIEWS,
        PanelRole::Unknown => &[],
        PanelRole::Extension(spec) => spec.views,
    }
}

/// `capabilitiesForRole(role)`.
pub fn capabilities_for_role(role: PanelRole) -> &'static [&'static str] {
    match role {
        PanelRole::Admin => ADMIN_CAPS,
        PanelRole::Super => SUPER_CAPS,
        PanelRole::User => USER_CAPS,
        PanelRole::Unknown => &[],
        PanelRole::Extension(spec) => spec.capabilities,
    }
}

/// `canViewPage(role, view)`.
pub fn can_view_page(role: PanelRole, view: &str) -> bool {
    views_for_role(role).contains(&view)
}

/// Result of `authorizePanelRoute`: `{ ok, role, code?, message? }`.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct AclDecision {
    pub ok: bool,
    pub role: PanelRole,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub code: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message: Option<&'static str>,
}

impl AclDecision {
    pub fn allow(role: PanelRole) -> Self {
        Self {
            ok: true,
            role,
            code: None,
            message: None,
        }
    }

    pub fn deny(role: PanelRole, message: &'static str) -> Self {
        Self {
            ok: false,
            role,
            code: Some("forbidden"),
            message: Some(message),
        }
    }
}

pub const MSG_FORBIDDEN_DEFAULT: &str = "当前权限无法执行此操作";
const MSG_MIGRATION: &str = "只有管理员可以迁移槽位";
const MSG_ARTIFACTS: &str = "只有管理员可以管理制品下载";
const MSG_KERNELS: &str = "只有管理员可以管理内核";
const MSG_EVIDENCE: &str = "只有管理员可以查看问题请求证据";

const USER_EXACT_GET: &[&str] = &[
    "/api/panel/me",
    "/api/panel/onboarding",
    "/api/panel/vms",
    "/api/panel/vms/create-options",
    "/api/panel/credentials/lifecycles",
    "/api/panel/credentials/lifecycles/events",
    "/api/panel/pool/stream",
    "/api/panel/api-keys",
    "/api/panel/request-logs",
    "/api/panel/request-logs/export",
    "/api/panel/request-logs/stats",
    "/api/panel/billing",
    "/api/panel/test-schedule/default",
    "/api/panel/test-models",
];

const USER_EXACT_POST: &[&str] = &["/api/panel/vms/create", "/api/panel/test-schedule/sync"];

fn is_siwc_terms_route(method: &str, path: &str) -> bool {
    matches!(
        (method, path),
        ("GET", "/api/panel/siwc/terms") | ("POST", "/api/panel/siwc/terms/accept")
    )
}

const USER_VM_DENIED: &[&str] = &[
    "account-import",
    "fleet-status",
    "fleet-update",
    "create-options",
    "reconcile-fingerprints",
    "official-cc-bootstrap",
    "wrap-cli",
    "reset-fingerprint",
    "reconcile-fingerprint",
    "seed-settings",
    "owner",
];

/// Scrolling log page + statistics: read-only, owner-scoped server-side for `user`.
const LOG_STATS_GET: &[&str] = &[
    "/api/panel/usage-logs",
    "/api/panel/usage-logs/stream",
    "/api/panel/usage-logs/summary",
    "/api/panel/usage-logs/filter-options",
    "/api/panel/usage-logs/session-suggestions",
    "/api/panel/usage-logs/active-sessions",
    "/api/panel/usage-logs/overview",
    "/api/panel/statistics",
    "/api/panel/statistics/leaderboard",
];

fn re(pattern: &str) -> Regex {
    Regex::new(pattern).expect("static ACL regex")
}

static RE_REQUEST_LOG_ID: LazyLock<Regex> =
    LazyLock::new(|| re(r"^/api/panel/request-logs/[^/]+$"));
static RE_REQUEST_LOG_ATTEMPTS: LazyLock<Regex> =
    LazyLock::new(|| re(r"^/api/panel/request-logs/[^/]+/attempts$"));
static RE_VM_ONE: LazyLock<Regex> = LazyLock::new(|| re(r"^/api/panel/vms/[^/]+$"));
static RE_VM_SCHEDULABLE: LazyLock<Regex> =
    LazyLock::new(|| re(r"^/api/panel/vms/[^/]+/schedulable$"));
static RE_VM_SIWC_ENABLED: LazyLock<Regex> =
    LazyLock::new(|| re(r"^/api/panel/vms/[^/]+/siwc/enabled$"));
static RE_VM_COOLDOWN: LazyLock<Regex> =
    LazyLock::new(|| re(r"^/api/panel/vms/[^/]+/cooldown/clear$"));
static RE_VM_CIRCUIT: LazyLock<Regex> =
    LazyLock::new(|| re(r"^/api/panel/vms/[^/]+/circuit/reset$"));
// JS `.` does not match line terminators; mirror that explicitly.
static RE_VM_PATH: LazyLock<Regex> =
    LazyLock::new(|| re(r"^/api/panel/vms/([^/]+)(?:/([^\n\r\u{2028}\u{2029}]*))?$"));
static RE_KEY_ONE: LazyLock<Regex> = LazyLock::new(|| re(r"^/api/panel/api-keys/[^/]+$"));
static RE_KEY_REVEAL: LazyLock<Regex> = LazyLock::new(|| re(r"^/api/panel/api-keys/[^/]+/reveal$"));
static RE_KEY_STATS: LazyLock<Regex> = LazyLock::new(|| re(r"^/api/panel/api-keys/[^/]+/stats$"));
static RE_KEY_RESET_QUOTA: LazyLock<Regex> =
    LazyLock::new(|| re(r"^/api/panel/api-keys/[^/]+/reset-quota$"));
static RE_KEY_ROTATE: LazyLock<Regex> = LazyLock::new(|| re(r"^/api/panel/api-keys/[^/]+/rotate$"));
static RE_GEMINI_AUTO_STOP_CANCEL: LazyLock<Regex> =
    LazyLock::new(|| re(r"^/api/panel/gemini/environments/[^/]+/auto-stop/cancel$"));
static RE_MIGRATION: LazyLock<Regex> =
    LazyLock::new(|| re(r"^/api/panel/vms/[^/]+/migration(?:/|$)"));
static RE_GEMINI_ENV_USAGE: LazyLock<Regex> =
    LazyLock::new(|| re(r"^/api/panel/gemini/environments/[^/]+/usage$"));
static RE_COMPUTER_SPEC_ONE: LazyLock<Regex> =
    LazyLock::new(|| re(r"^/api/panel/computer-specs/[^/]+$"));
static RE_COMPUTER_DB_ONE: LazyLock<Regex> =
    LazyLock::new(|| re(r"^/api/panel/computer-databases/[^/]+$"));

/// The `/specs` page's shared spec list and shared computer database: open to every signed-in
/// panel role (`admin`, `user`, `super`), with no per-account scoping. `GET/PUT
/// /api/panel/routing`, the global defaults, stay admin-only.
fn is_computer_specs_route(m: &str, p: &str) -> bool {
    match p {
        "/api/panel/computer-specs" | "/api/panel/computer-databases" => m == "GET" || m == "POST",
        "/api/panel/computer-databases/validate" | "/api/panel/computer-databases/clear" => {
            m == "POST"
        }
        "/api/panel/computer-databases/template" => m == "GET",
        _ if RE_COMPUTER_SPEC_ONE.is_match(p) => m == "PUT" || m == "DELETE",
        _ if RE_COMPUTER_DB_ONE.is_match(p) => m == "DELETE",
        _ => false,
    }
}

fn is_request_log_path(path: &str) -> bool {
    path == "/api/panel/request-logs"
        || path == "/api/panel/request-logs/export"
        || path == "/api/panel/request-logs/stats"
        || RE_REQUEST_LOG_ID.is_match(path)
        || RE_REQUEST_LOG_ATTEMPTS.is_match(path)
}

fn is_super_vm_read(path: &str) -> bool {
    if path == "/api/panel/vms/fleet-status"
        || path == "/api/panel/vms/create-options"
        || path == "/api/panel/vms/account-import"
    {
        return false;
    }
    RE_VM_ONE.is_match(path)
}

fn is_super_schedule(method: &str, path: &str) -> bool {
    if method != "POST" {
        return false;
    }
    RE_VM_SCHEDULABLE.is_match(path)
        || RE_VM_COOLDOWN.is_match(path)
        || RE_VM_CIRCUIT.is_match(path)
}

fn is_siwc_admin_route(method: &str, path: &str) -> bool {
    method == "POST" && RE_VM_SIWC_ENABLED.is_match(path)
}

fn user_vm_path_allowed(method: &str, path: &str) -> bool {
    let Some(caps) = RE_VM_PATH.captures(path) else {
        return false;
    };
    let id = caps.get(1).map_or("", |m| m.as_str());
    let rest = caps.get(2).map_or("", |m| m.as_str());
    let head = rest.split('/').next().unwrap_or("");
    if USER_VM_DENIED.contains(&id)
        || USER_VM_DENIED.contains(&head)
        || rest.starts_with("wrap-cli")
    {
        return false;
    }
    match method {
        "GET" => {
            if rest.is_empty() {
                return true;
            }
            if rest == "oauth/credential" || rest == "package" {
                return false;
            }
            matches!(
                rest,
                "test-schedule"
                    | "probe"
                    | "count-tokens"
                    | "test-chat"
                    | "diagnose"
                    | "official-cc-bootstrap"
            )
        }
        "POST" => {
            if id == "create" {
                return true;
            }
            if rest.is_empty() {
                return false;
            }
            if head == "official-cc-bootstrap" || head == "wrap-cli" || head == "reset-fingerprint"
            {
                return false;
            }
            if head == "owner" {
                return false;
            }
            matches!(
                rest,
                "schedulable"
                    | "cooldown/clear"
                    | "circuit/reset"
                    | "usage/query"
                    | "probe"
                    | "test-chat"
                    | "count-tokens"
                    | "start"
                    | "stop"
                    | "auto-stop/cancel"
                    | "recover"
                    | "openai-quota/refresh"
                    | "openai-quota/reset"
                    | "claude-reset/query"
                    | "claude-reset/redeem"
            )
        }
        "PUT" | "DELETE" => rest == "test-schedule",
        _ => false,
    }
}

fn user_proxy_path_allowed() -> bool {
    false
}

fn user_key_path_allowed(method: &str, path: &str) -> bool {
    if path == "/api/panel/api-keys" {
        return method == "GET" || method == "POST";
    }
    if path == crate::mutation::KEY_SCOPE_PREVIEW {
        return method == "POST";
    }
    if RE_KEY_ONE.is_match(path) {
        return method == "GET" || method == "PATCH" || method == "DELETE";
    }
    if RE_KEY_REVEAL.is_match(path) && method == "POST" {
        return true;
    }
    if RE_KEY_STATS.is_match(path) && method == "GET" {
        return true;
    }
    if RE_KEY_RESET_QUOTA.is_match(path) && method == "POST" {
        return true;
    }
    // The handler already 404s keys the tenant does not own (denyIfUserMissesKey).
    if RE_KEY_ROTATE.is_match(path) && method == "POST" {
        return true;
    }
    false
}

fn is_user_allowed(m: &str, p: &str) -> bool {
    if m == "GET"
        && (USER_EXACT_GET.contains(&p) || is_request_log_path(p) || LOG_STATS_GET.contains(&p))
    {
        return true;
    }
    if m == "PUT" && p == "/api/panel/onboarding" {
        return true;
    }
    if m == "POST" && USER_EXACT_POST.contains(&p) {
        return true;
    }
    if p.starts_with("/api/panel/vms") {
        return user_vm_path_allowed(m, p);
    }
    if m == "POST" && RE_GEMINI_AUTO_STOP_CANCEL.is_match(p) {
        return true;
    }
    if p.starts_with("/api/panel/proxies") {
        return user_proxy_path_allowed();
    }
    if p.starts_with("/api/panel/api-keys") {
        return user_key_path_allowed(m, p);
    }
    false
}

/// `String(method || 'GET').toUpperCase()`.
pub fn normalize_method(method: &str) -> String {
    if method.is_empty() {
        "GET".to_owned()
    } else {
        method.to_uppercase()
    }
}

/// `authorizePanelRoute(method, path, role)`.
pub fn authorize_panel_route(method: &str, path: &str, role: Option<&str>) -> AclDecision {
    let r = normalize_panel_role(role);
    if r == PanelRole::Unknown {
        return AclDecision::deny(r, MSG_FORBIDDEN_DEFAULT);
    }
    if r == PanelRole::Admin {
        return AclDecision::allow(r);
    }
    let m = normalize_method(method);
    let m = m.as_str();
    let p = path;

    let shop_route = crag_shop_route(m, p).or_else(|| gemini_crag_shop_route(m, p));
    if shop_route == Some("apply-renewal") {
        return AclDecision::deny(r, "Forbidden");
    }
    if shop_route.is_some() {
        return AclDecision::allow(r);
    }

    if RE_MIGRATION.is_match(p) {
        return AclDecision::deny(r, MSG_MIGRATION);
    }

    // Kernel cache, license inventory and installation are operator-only, like /wrap-cli.
    if p == "/api/panel/artifacts" || p.starts_with("/api/panel/artifacts/") {
        return AclDecision::deny(r, MSG_ARTIFACTS);
    }
    if p == "/api/panel/kernels" || p.starts_with("/api/panel/kernels/") {
        return AclDecision::deny(r, MSG_KERNELS);
    }
    // Problem-request evidence holds full request bodies; operator-only.
    if p == "/api/panel/evidence" || p.starts_with("/api/panel/evidence/") {
        return AclDecision::deny(r, MSG_EVIDENCE);
    }
    if p == "/api/panel/test-schedule/default" && m == "PUT" {
        return AclDecision::deny(r, MSG_FORBIDDEN_DEFAULT);
    }
    if is_siwc_admin_route(m, p) {
        return AclDecision::deny(r, MSG_FORBIDDEN_DEFAULT);
    }
    // Gemini `/usage` probe status, batch trigger, and per-environment probe are admin-only.
    if p == "/api/panel/gemini/usage-probe" || RE_GEMINI_ENV_USAGE.is_match(p) {
        return AclDecision::deny(r, MSG_FORBIDDEN_DEFAULT);
    }

    // Shared specs / computer database: every signed-in role.
    if is_computer_specs_route(m, p) {
        return AclDecision::allow(r);
    }
    if r == PanelRole::User && is_user_allowed(m, p) {
        return AclDecision::allow(r);
    }
    if is_siwc_terms_route(m, p) {
        return AclDecision::allow(r);
    }
    if p == "/api/panel/onboarding" && (m == "GET" || m == "PUT") {
        return AclDecision::allow(r);
    }
    if r == PanelRole::Super
        && m == "GET"
        && (p == "/api/panel/dashboard"
            || p == "/api/panel/usage"
            || p == "/api/panel/vms"
            || p == "/api/panel/credentials/lifecycles"
            || p == "/api/panel/credentials/lifecycles/events"
            || p == "/api/panel/pool/stream"
            || p == "/api/panel/cluster/nodes"
            || p == "/api/panel/cluster/local"
            || p == "/api/panel/test-models"
            || is_request_log_path(p)
            || LOG_STATS_GET.contains(&p))
    {
        return AclDecision::allow(r);
    }
    if r == PanelRole::Super && m == "GET" && is_super_vm_read(p) {
        return AclDecision::allow(r);
    }
    if r == PanelRole::Super && is_super_schedule(m, p) {
        return AclDecision::allow(r);
    }

    AclDecision::deny(r, MSG_FORBIDDEN_DEFAULT)
}

/// Who is calling (`panelIdentity`).
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PanelIdentity {
    pub user: Option<String>,
    pub role: PanelRole,
    /// `"master_key"` or `"session"`.
    pub source: &'static str,
}

/// `mePayload(req)`: `{ user, role, views, capabilities, vm_create_quota }`.
#[derive(Clone, Debug, Serialize, PartialEq)]
pub struct MePayload {
    pub user: Option<String>,
    pub role: PanelRole,
    pub views: Vec<&'static str>,
    pub capabilities: Vec<&'static str>,
    pub vm_create_quota: serde_json::Number,
}

/// `mePayload` from an identity and the raw `vm_create_quota` (`Number(x) || 0`).
pub fn me_payload(identity: &PanelIdentity, vm_create_quota: Option<f64>) -> MePayload {
    let quota = match vm_create_quota {
        Some(q) if q.is_finite() && q != 0.0 => q,
        _ => 0.0,
    };
    let quota = if quota.fract() == 0.0 && quota.abs() < 9.007_199_254_740_992e15 {
        serde_json::Number::from(quota as i64)
    } else {
        serde_json::Number::from_f64(quota).unwrap_or_else(|| serde_json::Number::from(0))
    };
    MePayload {
        user: identity.user.clone(),
        role: identity.role,
        views: views_for_role(identity.role).to_vec(),
        capabilities: capabilities_for_role(identity.role).to_vec(),
        vm_create_quota: quota,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SPEC_ROUTES: &[(&str, &str)] = &[
        ("GET", "/api/panel/computer-specs"),
        ("POST", "/api/panel/computer-specs"),
        ("PUT", "/api/panel/computer-specs/cs_0123456789abcdef"),
        ("DELETE", "/api/panel/computer-specs/cs_0123456789abcdef"),
        ("GET", "/api/panel/computer-databases"),
        ("POST", "/api/panel/computer-databases"),
        ("POST", "/api/panel/computer-databases/validate"),
        ("POST", "/api/panel/computer-databases/clear"),
        (
            "DELETE",
            "/api/panel/computer-databases/ce_0123456789abcdef",
        ),
        ("GET", "/api/panel/computer-databases/template"),
    ];

    fn allowed(m: &str, p: &str, role: &str) -> bool {
        authorize_panel_route(m, p, Some(role)).ok
    }

    #[test]
    fn computer_spec_routes_matrix() {
        for (m, p) in SPEC_ROUTES {
            for role in ["admin", "user", "super"] {
                assert!(allowed(m, p, role), "{role} {m} {p}");
            }
        }
        // Methods / shapes outside the table stay forbidden for non-admins.
        for (m, p) in [
            ("DELETE", "/api/panel/computer-specs"),
            ("GET", "/api/panel/computer-specs/cs_0123456789abcdef"),
            ("PATCH", "/api/panel/computer-specs/cs_0123456789abcdef"),
            ("PUT", "/api/panel/computer-databases/ce_0123456789abcdef"),
            ("GET", "/api/panel/computer-databases/validate"),
            ("GET", "/api/panel/computer-databases/clear"),
            ("POST", "/api/panel/computer-databases/template"),
            ("DELETE", "/api/panel/computer-specs/a/b"),
        ] {
            assert!(!allowed(m, p, "user"), "user {m} {p}");
            assert!(!allowed(m, p, "super"), "super {m} {p}");
        }
    }

    #[test]
    fn slot_maintenance_is_admin_only() {
        let path = "/api/panel/vms/vm-a-01/maintain";
        assert!(allowed("POST", path, "admin"));
        for role in ["user", "super"] {
            assert!(!allowed("POST", path, role), "{role}");
        }
    }

    #[test]
    fn proxy_pool_is_admin_only() {
        for (m, p) in [
            ("GET", "/api/panel/proxies"),
            ("GET", "/api/panel/proxies/config"),
            ("PUT", "/api/panel/proxies/config"),
            ("POST", "/api/panel/proxies/import"),
        ] {
            assert!(allowed(m, p, "admin"), "admin {m} {p}");
            assert!(!allowed(m, p, "user"), "user {m} {p}");
            assert!(!allowed(m, p, "super"), "super {m} {p}");
        }
    }

    #[test]
    fn global_routing_stays_admin_only_and_every_role_sees_specs() {
        for m in ["GET", "PUT"] {
            assert!(allowed(m, "/api/panel/routing", "admin"));
            assert!(!allowed(m, "/api/panel/routing", "user"));
            assert!(!allowed(m, "/api/panel/routing", "super"));
        }
        for role in [PanelRole::Admin, PanelRole::User, PanelRole::Super] {
            assert!(can_view_page(role, "specs"), "{role:?}");
        }
        // Non-admins already had create-options and create; nothing else changed for them.
        assert!(allowed("GET", "/api/panel/vms/create-options", "user"));
        assert!(allowed("POST", "/api/panel/vms/create", "user"));
        assert!(!allowed("GET", "/api/panel/vms/create-options", "super"));
    }

    #[test]
    fn siwc_terms_are_available_to_signed_in_panel_roles() {
        for role in ["admin", "user", "super"] {
            assert!(allowed("GET", "/api/panel/siwc/terms", role), "{role}");
            assert!(
                allowed("POST", "/api/panel/siwc/terms/accept", role),
                "{role}"
            );
        }
        assert!(!allowed("DELETE", "/api/panel/siwc/terms", "user"));
    }

    #[test]
    fn siwc_slot_enablement_is_admin_only() {
        let path = "/api/panel/vms/vm-siwc/siwc/enabled";
        assert!(allowed("POST", path, "admin"));
        assert!(!allowed("POST", path, "super"));
        assert!(!allowed("POST", path, "user"));
        assert!(!allowed("GET", path, "admin"));
    }

    #[test]
    fn machines_are_admin_only() {
        for r in crate::routes::machines::ROUTES {
            let (m, p) = (r.method.as_str(), r.path.replace(':', "x"));
            assert!(allowed(m, &p, "admin"), "admin {m} {p}");
            assert!(!allowed(m, &p, "user"), "user {m} {p}");
            assert!(!allowed(m, &p, "super"), "super {m} {p}");
        }
        assert!(can_view_page(PanelRole::Admin, "machines"));
        assert!(!can_view_page(PanelRole::User, "machines"));
        assert!(!can_view_page(PanelRole::Super, "machines"));
    }

    #[test]
    fn account_import_routes_are_admin_only() {
        for (m, p) in [
            ("GET", "/api/panel/vms/account-import"),
            ("POST", "/api/panel/vms/account-import/auth-url"),
            ("POST", "/api/panel/vms/account-import/exchange"),
            ("POST", "/api/panel/vms/account-import/commit"),
        ] {
            assert!(allowed(m, p, "admin"), "admin {m} {p}");
            assert!(!allowed(m, p, "user"), "user {m} {p}");
            assert!(!allowed(m, p, "super"), "super {m} {p}");
        }
    }

    #[test]
    fn every_spec_route_is_in_the_route_table() {
        for (m, p) in SPEC_ROUTES {
            let pattern = p
                .replace("cs_0123456789abcdef", ":id")
                .replace("ce_0123456789abcdef", ":id");
            assert!(
                crate::routes::all_routes()
                    .any(|r| r.method.as_str() == *m && r.path == pattern && r.implemented),
                "{m} {pattern} missing from routes/"
            );
        }
    }
}
