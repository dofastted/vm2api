//! Post-mutation hooks run after every successful panel write (`handlePanel`, panel-routes.mjs:12209-12226).
//!
//! Ports of the closures in `src/lib/admin/panel-routes.mjs`:
//! `shouldSyncSchedulerOnMutation` :2428, `isReadOnlyPanelPost` :2446 and the decision part of
//! `invalidateCachesForPanelMutation` :2472-2640. The decision is returned as a [`MutationPlan`];
//! executing it (cache invalidation, scheduler sync) belongs to the service layer behind
//! [`crate::services::MutationObserver`].

use regex::Regex;
use serde_json::{Value, json};
use std::sync::LazyLock;
use vm2_store::cache::Invalidation;

/// Computes a key's resource scope without saving it: no cache, scheduler or stream side effects.
pub const KEY_SCOPE_PREVIEW: &str = "/api/panel/api-keys/scope-preview";

fn is_read_method(method: &str) -> bool {
    matches!(method, "GET" | "HEAD" | "OPTIONS")
}

/// `shouldSyncSchedulerOnMutation(method, pathname)`.
pub fn should_sync_scheduler(method: &str, pathname: &str) -> bool {
    if is_read_method(method) || pathname == KEY_SCOPE_PREVIEW {
        return false;
    }
    pathname == "/admin/routing"
        || pathname == "/api/panel/routing"
        || pathname == "/api/panel/api-keys"
        || pathname.starts_with("/api/panel/api-keys/")
        || pathname == "/api/panel/api-endpoints"
        || pathname.starts_with("/api/panel/api-endpoints/")
        || pathname == "/api/panel/vms"
        || pathname.starts_with("/api/panel/vms/")
        || pathname == "/api/panel/refusal-guards"
        || pathname.starts_with("/api/panel/refusal-guards/")
        || pathname == "/api/panel/risk/dynamic-rules"
        || pathname == "/api/panel/jev-intercept"
        || pathname.starts_with("/api/panel/jev-intercept/")
}

static RO_KEY_REVEAL: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^/api/panel/api-keys/[^/]+/reveal$").unwrap());
static RO_PROXY_REVEAL: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^/api/panel/proxies/[^/]+/reveal$").unwrap());
static RO_EP_FETCH: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^/api/panel/api-endpoints/[^/]+/fetch-models$").unwrap());
static RO_VM_TICKETS: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^/api/panel/vms/[^/]+/(desktop-ticket|shell-ticket|test-chat|count-tokens)$")
        .unwrap()
});

/// `isReadOnlyPanelPost(method, pathname)`.
pub fn is_read_only_panel_post(method: &str, pathname: &str) -> bool {
    if method != "POST" {
        return false;
    }
    if matches!(
        pathname,
        "/api/panel/login"
            | "/api/panel/login/totp"
            | "/api/panel/logout"
            | "/api/panel/scheduler/explain"
            | "/api/panel/api-endpoints/fetch-models"
            | "/api/panel/api/messages"
            | "/api/panel/anthropic/messages"
            | "/api/panel/jev-intercept/models"
            | "/api/panel/jev-intercept/probe"
            | "/api/panel/jev-intercept/quota"
            | "/api/panel/notify/test"
            | "/api/panel/notify/check"
            | "/api/panel/vms/account-import/auth-url"
            | "/api/panel/vms/account-import/exchange"
            | KEY_SCOPE_PREVIEW
    ) {
        return true;
    }
    RO_KEY_REVEAL.is_match(pathname)
        || RO_PROXY_REVEAL.is_match(pathname)
        || RO_EP_FETCH.is_match(pathname)
        || RO_VM_TICKETS.is_match(pathname)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RiskBanScope {
    Session,
    All,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum NamesScope {
    All,
    Table(&'static str),
}

/// What `invalidateCachesForPanelMutation` would invalidate, in Node's call order.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MutationPlan {
    pub tables: Vec<&'static str>,
    pub namespaces: Vec<&'static str>,
    pub clear_billing: bool,
    pub clear_users: bool,
    pub clear_groups: bool,
    pub clear_pool_access: bool,
    pub risk_ban: Option<RiskBanScope>,
    /// `invalidateVmOwner(id)` (decoded path id).
    pub vm_owner: Option<String>,
    pub names: Option<NamesScope>,
}

impl MutationPlan {
    /// The cache calls Node makes, in order (golden comparison form).
    pub fn calls(&self) -> Vec<Value> {
        let mut out = vec![json!([
            "notifyDbTablesMutated",
            self.tables,
            { "skipDashboard": !self.namespaces.is_empty() }
        ])];
        if self.clear_billing {
            out.push(json!(["requestLog.invalidateBillingCache"]));
        }
        if !self.namespaces.is_empty() {
            out.push(json!(["dashboard.invalidateNamespaces", self.namespaces]));
        }
        if self.tables.contains(&"settings") {
            out.push(json!(["entity.invalidateSettings"]));
        }
        if self.clear_users {
            out.push(json!(["entity.invalidateUsers"]));
        }
        if self.clear_groups {
            out.push(json!(["entity.invalidateGroups"]));
        }
        if self.clear_pool_access {
            out.push(json!(["entity.invalidatePoolAccess"]));
        }
        match self.risk_ban {
            Some(RiskBanScope::Session) => {
                out.push(json!(["invalidateRiskBanCache", { "kind": "session" }]))
            }
            Some(RiskBanScope::All) => out.push(json!(["invalidateRiskBanCache"])),
            None => {}
        }
        if let Some(id) = &self.vm_owner {
            out.push(json!(["entity.invalidateVmOwner", id]));
        } else if self.tables.contains(&"vms") {
            out.push(json!(["entity.invalidateVmOwners"]));
        }
        match &self.names {
            Some(NamesScope::All) => out.push(json!(["entity.invalidateNames"])),
            Some(NamesScope::Table(t)) => out.push(json!(["entity.invalidateNames", t])),
            None => {}
        }
        out
    }

    /// The cache keys / prefixes [`MutationPlan::calls`] drop, as real cache-key prefixes
    /// (`table_prefixes` for the tables, `dash:<alias>:` for the namespaces, the entity / billing /
    /// risk domains of the `clear_*` flags), sorted and de-duplicated.
    pub fn invalidation(&self) -> Invalidation {
        use vm2_store::cache as c;
        let mut prefixes = c::table_prefixes(&self.tables);
        let mut namespaces = self.namespaces.clone();
        if self.clear_billing {
            // `billing.invalidateAll()` + `requestLog.invalidateBillingCache()` namespaces.
            prefixes.extend(
                [c::BILLING_BALANCE_PREFIX, c::BILLING_RATE_LIMIT_PREFIX].map(String::from),
            );
            namespaces.extend([
                "billing-stats",
                "panel",
                "stats",
                "stats-filtered",
                "overview",
                "logs-summary",
            ]);
        }
        prefixes.extend(namespaces.iter().flat_map(|ns| c::dashboard_prefixes(ns)));
        if self.clear_users {
            prefixes.push(c::USER_PREFIX.to_owned());
        }
        if self.clear_groups {
            prefixes.push(c::GROUP_PREFIX.to_owned());
        }
        if self.clear_pool_access {
            prefixes.push(c::POOL_ACCESS_PREFIX.to_owned());
        }
        match self.risk_ban {
            Some(RiskBanScope::Session) => prefixes.push(c::RISK_BANS_SESSION_PREFIX.to_owned()),
            Some(RiskBanScope::All) => prefixes.push(c::RISK_BANS_PREFIX.to_owned()),
            None => {}
        }
        let mut keys = Vec::new();
        if let Some(id) = &self.vm_owner {
            keys.push(format!("{}{id}", c::VM_OWNER_PREFIX));
        }
        match &self.names {
            Some(NamesScope::All) => {
                prefixes.extend([c::NAMES_PREFIX, c::OWNER_KEYS_PREFIX].map(String::from));
            }
            Some(NamesScope::Table(t)) => {
                prefixes.push(format!("{}{t}:", c::NAMES_PREFIX));
                if *t == "api_keys" {
                    prefixes.push(c::OWNER_KEYS_PREFIX.to_owned());
                }
            }
            None => {}
        }
        prefixes.sort();
        prefixes.dedup();
        Invalidation { keys, prefixes }
    }
}

const NON_VM_ID_SEGMENTS: &[&str] = &[
    "create",
    "import",
    "fleet-update",
    "slot-policy",
    "pool-policy",
    "package",
    "schedule",
    "reconcile-fingerprints",
];

static VM_SEGMENT: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^/api/panel/vms/([^/]+)").unwrap());
static BACKUP_RESTORE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^/api/panel/backups/[^/]+/restore$").unwrap());

/// Decision of `invalidateCachesForPanelMutation(method, pathname)`.
///
/// `Ok(None)`: nothing to do (reads, read-only POSTs, pool/scheduler routes).
/// `Err(())`: Node throws (`decodeURIComponent` on a malformed vm id) and does nothing.
#[allow(clippy::result_unit_err)]
pub fn mutation_plan(method: &str, pathname: &str) -> Result<Option<MutationPlan>, ()> {
    if is_read_method(method) || is_read_only_panel_post(method, pathname) {
        return Ok(None);
    }
    if pathname == "/api/panel/pools"
        || pathname.starts_with("/api/panel/pools/")
        || pathname.starts_with("/api/panel/scheduler/")
    {
        return Ok(None);
    }
    let mut p = MutationPlan {
        tables: vec!["settings"],
        namespaces: vec!["panel"],
        clear_billing: false,
        clear_users: false,
        clear_groups: false,
        clear_pool_access: false,
        risk_ban: None,
        vm_owner: None,
        names: None,
    };
    let starts = |prefix: &str| pathname.starts_with(prefix);
    if matches!(
        pathname,
        "/api/panel/probe" | "/api/panel/health-probe" | "/api/panel/usage-probe"
    ) {
        p.tables = vec!["account_runtime"];
        p.namespaces = vec!["panel"];
    } else if pathname == "/api/panel/vms"
        || starts("/api/panel/vms/")
        || starts("/admin/vms/")
        || starts("/admin/vm/")
        || pathname == "/api/panel/dataplane"
        || pathname == "/api/panel/fleet/reconcile"
        || starts("/api/panel/kernels/")
        || starts("/api/panel/wrap-cli/")
    {
        p.tables = vec!["vms", "accounts", "account_runtime"];
        p.namespaces = vec!["panel", "overview", "stats", "filter-options"];
        p.names = Some(NamesScope::Table("vms"));
        if let Some(caps) = VM_SEGMENT.captures(pathname) {
            let seg = crate::jscompat_local::decode_uri_component(&caps[1]).ok_or(())?;
            if !NON_VM_ID_SEGMENTS.contains(&seg.as_str()) {
                p.vm_owner = Some(seg);
            }
        }
    } else if pathname == "/api/panel/gemini" || starts("/api/panel/gemini/") {
        p.tables = vec!["vms", "accounts", "account_runtime", "settings"];
        p.namespaces = vec!["panel", "overview", "stats", "filter-options"];
        p.names = Some(NamesScope::Table("vms"));
    } else if pathname == "/api/panel/proxies" || starts("/api/panel/proxies/") {
        p.tables = vec!["proxies", "settings"];
        p.namespaces = vec!["panel"];
    } else if pathname == "/api/panel/api-keys" || starts("/api/panel/api-keys/") {
        p.tables = vec!["api_keys", "api_key_pool_bindings"];
        p.namespaces = vec!["panel", "stats", "filter-options"];
        p.clear_pool_access = true;
        p.names = Some(NamesScope::Table("api_keys"));
    } else if pathname == "/api/panel/vm-pools" || starts("/api/panel/vm-pools/") {
        p.tables = vec!["vm_pools", "scheduler_pools", "scheduler_pool_members"];
        p.namespaces = vec!["panel", "filter-options"];
        p.clear_pool_access = true;
    } else if pathname == "/api/panel/api-endpoints" || starts("/api/panel/api-endpoints/") {
        p.tables = vec!["api_endpoints", "api_endpoint_keys"];
        p.namespaces = vec!["panel"];
    } else if pathname == "/api/panel/users"
        || starts("/api/panel/users/")
        || starts("/api/panel/2fa")
        || starts("/api/panel/redeem")
        || starts("/api/panel/groups")
    {
        p.tables = vec!["users", "groups"];
        p.namespaces = vec!["panel", "stats", "stats-filtered", "filter-options"];
        p.clear_users = true;
        p.clear_groups = true;
        p.names = Some(NamesScope::Table("users"));
    } else if pathname == "/api/panel/pricing" || starts("/api/panel/pricing/") {
        p.tables = vec!["settings", "usage_logs"];
        p.namespaces = vec![
            "panel",
            "stats",
            "stats-filtered",
            "overview",
            "logs-summary",
        ];
        p.clear_billing = true;
    } else if pathname == "/api/panel/request-logs"
        || starts("/api/panel/request-logs/")
        || starts("/api/panel/usage-logs/")
    {
        p.tables = vec!["usage_logs", "settings"];
        p.namespaces = vec![
            "panel",
            "stats",
            "stats-filtered",
            "overview",
            "logs-summary",
            "active-sessions",
            "filter-options",
        ];
        p.clear_billing = true;
    } else if BACKUP_RESTORE.is_match(pathname) {
        p.tables = vec![
            "usage_logs",
            "users",
            "api_keys",
            "settings",
            "accounts",
            "account_runtime",
            "scheduler_pools",
        ];
        p.namespaces = vec![
            "panel",
            "stats",
            "stats-filtered",
            "overview",
            "logs-summary",
            "active-sessions",
            "filter-options",
            "metrics",
        ];
        p.clear_billing = true;
        p.clear_users = true;
        p.clear_groups = true;
        p.clear_pool_access = true;
        p.names = Some(NamesScope::All);
        p.risk_ban = Some(RiskBanScope::All);
    } else if starts("/api/panel/refusal-session-blocks") {
        p.tables = vec!["refusal_session_blocks", "refusal_device_blocks"];
        p.namespaces = vec!["panel"];
        p.risk_ban = Some(RiskBanScope::All);
    } else if starts("/api/panel/refusal-device-blocks") {
        p.tables = vec!["refusal_device_blocks", "refusal_session_blocks"];
        p.namespaces = vec!["panel"];
        p.risk_ban = Some(RiskBanScope::All);
    } else if starts("/api/panel/risk/dynamic-rules") || starts("/api/panel/refusal-guards") {
        p.tables = vec!["refusal_guards", "settings"];
        p.namespaces = vec!["panel"];
        p.risk_ban = Some(RiskBanScope::All);
    } else if pathname == "/api/panel/routing"
        || pathname == "/admin/routing"
        || starts("/api/panel/settings")
        || starts("/api/panel/model-policy")
        || starts("/api/panel/distill")
        || starts("/api/panel/refusal-")
        || starts("/api/panel/jev-intercept")
        || starts("/api/panel/notify")
        || pathname == "/api/panel/onboarding"
    {
        p.tables = vec!["settings"];
        p.namespaces = vec!["panel"];
    } else if pathname == "/api/panel/plugins" || starts("/api/panel/plugins/") {
        p.tables = vec!["plugins", "plugin_slot_states", "plugin_runs"];
        p.namespaces = vec!["panel"];
    }
    Ok(Some(p))
}
