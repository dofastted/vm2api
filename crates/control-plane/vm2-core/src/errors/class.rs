//! Request-log error taxonomy (admin/error-class.mjs): derived from status / error_code / message so
//! historical rows classify without a migration. Rows are JSON objects shaped like usage_logs rows.

use super::{
    is_third_party_client_message, is_unanswerable_prompt_message, is_upstream_billing_message, re,
};
use crate::jscompat_local::string::{js_lower, js_trim, utf16_prefix};
use crate::jscompat_local::value::{
    Js, prop, set, spread, to_js_string, to_js_string_or_empty, to_number, truthy,
};
use regex::Regex;
use serde_json::{Map, Value, json};
use std::collections::HashMap;
use std::sync::LazyLock;

/// `ERROR_CLASSES` in declaration order: (id, owner, label).
pub const ERROR_CLASSES: [(&str, &str, &str); 15] = [
    ("auth", "client", "认证"),
    ("request", "client", "请求格式"),
    ("signature", "client", "思考签名"),
    ("rate_limit", "provider", "限流"),
    ("quota", "platform", "额度"),
    ("overloaded", "provider", "过载排队"),
    ("unavailable", "platform", "无可用账号"),
    ("timeout", "provider", "超时"),
    ("credential", "platform", "凭证"),
    ("proxy", "platform", "代理"),
    ("upstream", "provider", "上游"),
    ("gateway_protocol", "platform", "网关协议"),
    ("other", "platform", "其它"),
    ("distill", "platform", "蒸馏拦截"),
    ("refusal", "provider", "拒答拦截"),
];

/// `CODE_MAP` in declaration order (the SQL helpers list it in this order).
pub const CODE_MAP: &[(&str, &str)] = &[
    ("auth_failed", "auth"),
    ("invalid_api_key", "auth"),
    ("missing_api_key", "auth"),
    ("api_key_disabled", "auth"),
    ("api_key_expired", "auth"),
    ("key_group_mismatch", "request"),
    ("vm_pool_unavailable", "request"),
    ("api_key_model_not_allowed", "request"),
    ("claude_code_only", "request"),
    ("client_blocked", "request"),
    ("client_version_outdated", "request"),
    ("third_party_client", "request"),
    ("invalid_json", "request"),
    ("body_too_large", "request"),
    ("image_too_large", "request"),
    ("empty_body", "request"),
    ("missing_field", "request"),
    ("invalid_field", "request"),
    ("invalid_messages", "request"),
    ("invalid_content", "request"),
    ("invalid_request", "request"),
    ("model_required", "request"),
    ("model_not_supported", "request"),
    ("protocol_unsupported", "request"),
    ("convert_failed", "request"),
    ("vm_workspace_removed", "request"),
    ("upstream_invalid_request", "request"),
    ("upstream_billing_required", "quota"),
    ("poison_abort", "request"),
    ("gateway_rate_limit", "rate_limit"),
    ("api_key_rate_limit", "rate_limit"),
    ("upstream_rate_limit", "rate_limit"),
    ("quota_5h_safety", "quota"),
    ("quota_7d_safety", "quota"),
    ("quota_guard_request_too_large", "quota"),
    ("api_key_quota_exhausted", "quota"),
    ("concurrency_limit", "quota"),
    ("api_key_concurrency_limit", "quota"),
    ("pool_overloaded", "overloaded"),
    ("pool_wait_queue_full", "overloaded"),
    ("pool_queue_timeout", "overloaded"),
    ("pool_overload_cooldown", "overloaded"),
    ("pool_rate_limited", "rate_limit"),
    ("fable_requires_max", "rate_limit"),
    ("daily_session_limit", "rate_limit"),
    ("hourly_session_limit", "rate_limit"),
    ("user_concurrency_limit", "quota"),
    ("account_pool_exhausted", "unavailable"),
    ("api_pool_exhausted", "unavailable"),
    ("no_eligible_accounts", "unavailable"),
    ("no_available_account", "unavailable"),
    ("pool_unavailable", "unavailable"),
    ("agent_session_slot_unavailable", "unavailable"),
    ("risk_route_unavailable", "unavailable"),
    ("server_overloaded", "overloaded"),
    ("server_is_overloaded", "overloaded"),
    ("overloaded_error", "overloaded"),
    ("upstream_overloaded", "overloaded"),
    ("provider_overloaded", "overloaded"),
    ("runtime_queue_full", "overloaded"),
    ("runtime_queue_timeout", "overloaded"),
    ("slot_busy", "overloaded"),
    ("session_busy", "other"),
    ("session_in_flight", "other"),
    ("session_queue_full", "other"),
    ("session_queue_timeout", "other"),
    ("session_node_busy", "other"),
    ("continuation_storage_error", "other"),
    ("tool_grant_storage_error", "other"),
    ("tool_grant_wal_error", "other"),
    ("storage_unavailable", "other"),
    ("worker_process_exit", "other"),
    ("scheduler_unavailable", "other"),
    ("codex_kernel_unavailable", "other"),
    ("gemini_host_unavailable", "other"),
    ("kernel_unavailable", "other"),
    ("restore_in_progress", "other"),
    ("wrap_connection_error", "other"),
    ("upstream_timeout", "timeout"),
    ("stream_incomplete", "timeout"),
    ("client_cancelled", "timeout"),
    ("request_cancelled", "timeout"),
    ("client_aborted", "timeout"),
    ("selection_cancelled", "timeout"),
    ("gemini_inference_cancelled", "timeout"),
    ("ECONNRESET", "timeout"),
    ("aborted", "timeout"),
    ("upstream_auth_error", "credential"),
    ("oauth_need_reimport", "credential"),
    ("oauth_refresh_failed", "credential"),
    ("token_revoked", "credential"),
    ("oauth_revoked", "credential"),
    ("oauth_invalid_grant", "credential"),
    ("usage_limit_reached", "quota"),
    ("image_generation_unavailable", "request"),
    ("gemini_oauth_required", "credential"),
    ("gemini_auth_failed", "credential"),
    ("gemini_account_suspended", "credential"),
    ("gemini_account_ineligible", "credential"),
    ("gemini_location_unsupported", "credential"),
    ("gemini_account_verification_required", "credential"),
    ("gemini_proxy_error", "proxy"),
    ("gemini_proxy_unavailable", "proxy"),
    ("gemini_quota_exhausted", "quota"),
    ("gemini_content_rejected", "refusal"),
    ("gemini_session_conflict", "request"),
    ("gemini_invalid_request", "request"),
    ("gemini_unsupported_turn", "request"),
    ("license_required", "other"),
    ("license_expired", "other"),
    ("license_not_yet_valid", "other"),
    ("license_invalid", "other"),
    ("license_binding_mismatch", "other"),
    ("license_payload_key_mismatch", "other"),
    ("license_unconfigured", "other"),
    ("license_crag_host_over_quota", "other"),
    ("local_slot_storage", "other"),
    ("local_slot_worker", "other"),
    ("upstream_error", "upstream"),
    ("upstream_server_error", "upstream"),
    ("distill_blocked", "distill"),
    ("refusal_guard", "refusal"),
    ("content_filter_refusal", "refusal"),
    ("policy_blocked", "refusal"),
    ("policy_review_incomplete", "request"),
    ("sensitive_capture_blocked", "refusal"),
    ("sensitive_population_blocked", "refusal"),
    ("risk_tool_blocked", "refusal"),
    ("system_prompt_rewrite_blocked", "refusal"),
];

fn code_map() -> &'static HashMap<&'static str, &'static str> {
    static M: LazyLock<HashMap<&'static str, &'static str>> =
        LazyLock::new(|| CODE_MAP.iter().copied().collect());
    &M
}

pub const IGNORED_ERROR_CODES: [&str; 5] = [
    "client_cancelled",
    "request_cancelled",
    "client_aborted",
    "selection_cancelled",
    "gemini_inference_cancelled",
];

pub const INGRESS_AUTH_ERROR_CODES: [&str; 5] = [
    "auth_failed",
    "invalid_api_key",
    "missing_api_key",
    "api_key_disabled",
    "api_key_expired",
];

const SLA_OK_EXTRA: &[&str] = &[
    "upstream_rate_limit",
    "gateway_rate_limit",
    "api_key_rate_limit",
    "quota_5h_safety",
    "quota_7d_safety",
    "quota_guard_request_too_large",
    "daily_session_limit",
    "hourly_session_limit",
    "api_key_quota_exhausted",
    "concurrency_limit",
    "api_key_concurrency_limit",
    "distill_blocked",
    "refusal_guard",
    "content_filter_refusal",
    "policy_blocked",
    "sensitive_capture_blocked",
    "sensitive_population_blocked",
    "risk_tool_blocked",
    "system_prompt_rewrite_blocked",
    "key_group_mismatch",
    "vm_pool_unavailable",
    "api_key_model_not_allowed",
    "claude_code_only",
    "client_blocked",
    "client_version_outdated",
    "third_party_client",
    "pool_overloaded",
    "pool_wait_queue_full",
    "pool_queue_timeout",
    "pool_overload_cooldown",
    // Codex media: the tool ran and refused what it was asked to do. `mcp_error` stays out: the
    // kernel turns every upstream JSON-RPC error into one code, real outages included.
    "mcp_tool_error",
];

/// `SLA_OK_ERROR_CODES` in Set insertion order.
pub fn sla_ok_error_codes() -> Vec<&'static str> {
    let mut out: Vec<&'static str> = Vec::new();
    for c in IGNORED_ERROR_CODES
        .iter()
        .chain(INGRESS_AUTH_ERROR_CODES.iter())
        .chain(SLA_OK_EXTRA.iter())
    {
        if !out.contains(c) {
            out.push(c);
        }
    }
    out
}

fn sql_list(codes: &[&str]) -> String {
    codes
        .iter()
        .map(|c| format!("'{c}'"))
        .collect::<Vec<_>>()
        .join(", ")
}

pub fn ignored_error_sql_list() -> String {
    sql_list(&IGNORED_ERROR_CODES)
}

pub fn sla_ok_error_sql_list() -> String {
    sql_list(&sla_ok_error_codes())
}

/// `final_state` values on HTTP 2xx rows that denote a successful completion.
/// Includes historical local 200 short-circuits that wrote `via` into `final_state`.
pub const OK_FINAL_STATES: [&str; 4] = [
    "verified",
    "health-cache",
    "warmup-intercept",
    "desktop-connection-probe",
];

pub fn is_ok_final_state(final_state: &str) -> bool {
    OK_FINAL_STATES.contains(&final_state)
}

pub fn ok_final_state_sql_list() -> String {
    sql_list(&OK_FINAL_STATES)
}

pub const DEFAULT_MUTED_ERROR_CLASSES: [&str; 1] = ["auth"];

/// `normalizeMutedErrorClasses` / `resolveMutedErrorClasses` (`None` = field missing → default mute).
pub fn resolve_muted_error_classes(raw: Js<'_>) -> Vec<String> {
    if matches!(raw, None | Some(Value::Null)) {
        return DEFAULT_MUTED_ERROR_CLASSES
            .iter()
            .map(|s| (*s).to_owned())
            .collect();
    }
    let list: Vec<String> = match raw {
        Some(Value::Array(items)) => items.iter().map(|v| to_js_string(Some(v))).collect(),
        other => to_js_string_or_empty(other)
            .split(',')
            .map(str::to_owned)
            .collect(),
    };
    let mut out: Vec<String> = Vec::new();
    for s in list {
        let id = js_trim(&s).to_owned();
        if ERROR_CLASSES.iter().any(|(c, _, _)| *c == id) && !out.contains(&id) {
            out.push(id);
        }
    }
    out
}

pub fn ingress_auth_sql() -> String {
    let codes = sql_list(&INGRESS_AUTH_ERROR_CODES);
    let cred = "'upstream_auth_error','oauth_need_reimport','oauth_refresh_failed'";
    format!(
        "(\n    IFNULL(error_code, '') IN ({codes})\n    OR (\n      status IN (401, 403)\n      AND IFNULL(vm_id, '') = ''\n      AND IFNULL(error_code, '') NOT IN ({cred})\n    )\n  )"
    )
}

fn muted_auth_sql() -> String {
    let classified = CODE_MAP
        .iter()
        .filter(|(_, v)| *v != "auth")
        .map(|(k, _)| format!("'{k}'"))
        .collect::<Vec<_>>()
        .join(",");
    let ingress = sql_list(&INGRESS_AUTH_ERROR_CODES);
    format!(
        "({} AND IFNULL(error_code, '') NOT IN ({classified}) AND (IFNULL(error_code, '') = '' OR IFNULL(error_code, '') IN ({ingress})))",
        ingress_auth_sql()
    )
}

/// `excludeErrorClassSql(classes)` (SQLite dialect, translated by the store like Node's sql-compat).
pub fn exclude_error_class_sql(classes: Js<'_>) -> String {
    let list: Vec<String> = match classes {
        Some(Value::Array(items)) => items.iter().map(|v| to_js_string(Some(v))).collect(),
        other => to_js_string_or_empty(other)
            .split(',')
            .map(|s| js_trim(s).to_owned())
            .filter(|s| !s.is_empty())
            .collect(),
    };
    let parts: Vec<String> = list
        .iter()
        .filter(|id| *id == "auth")
        .map(|_| format!("NOT {}", muted_auth_sql()))
        .collect();
    if parts.is_empty() {
        String::new()
    } else {
        format!("({})", parts.join(" AND "))
    }
}

static THINKING_SIGNATURE: LazyLock<Regex> = LazyLock::new(|| {
    re(
        r#"thought[._\s-]?signature|thinking[._\s-]?signature|signature[`'"]?\s+(?:in|for|of)\s+[`'"]?(?:redacted_)?thinking|thinking[`'"]?\s+block|must contain thinking"#,
    )
});
static ADVISOR: LazyLock<Regex> = LazyLock::new(|| {
    re(
        r"(?i)(?:tools\.\d+\.advisor_\w+\.input_schema:\s*extra inputs are not permitted|input tag 'advisor_\w+' found using 'type' does not match)",
    )
});
static CANCEL_TEXT: LazyLock<Regex> = LazyLock::new(|| {
    re(r"(?i)client_aborted|request_cancelled|selection_cancelled|context canceled")
});
static LOCAL_OR_LICENSE: LazyLock<Regex> = LazyLock::new(|| re(r"^(?:license|local_slot)_"));
static OAUTHISH: LazyLock<Regex> =
    LazyLock::new(|| re(r"oauth|reimport|revoked|access token|refresh_token|invalid_grant"));
static PROXYISH: LazyLock<Regex> = LazyLock::new(|| re(r"socks|proxy|cloudflare|just a moment"));

fn m(r: &str) -> Regex {
    re(r)
}

fn hay(row: Js<'_>) -> String {
    js_lower(&format!(
        "{} {}",
        to_js_string_or_empty(prop(row, "error_code")),
        to_js_string_or_empty(prop(row, "error_message"))
    ))
}

fn status_of(row: Js<'_>) -> f64 {
    let n = to_number(prop(row, "status"));
    if n.is_nan() { 0.0 } else { n }
}

fn str_field(row: Js<'_>, k: &str) -> String {
    js_trim(&to_js_string_or_empty(prop(row, k))).to_owned()
}

fn is_local_or_license(c: &str, sub: &str) -> bool {
    LOCAL_OR_LICENSE.is_match(c) || LOCAL_OR_LICENSE.is_match(sub)
}

fn is_api_endpoint_upstream_row(row: Js<'_>) -> bool {
    truthy(prop(row, "endpoint_id"))
        || truthy(prop(row, "endpointId"))
        || prop(row, "via").and_then(Value::as_str) == Some("api-kernel")
}

fn is_oauth_credential_failure(row: Js<'_>, text: &str, c: &str) -> bool {
    let sub = js_trim(&to_js_string_or_empty(prop(
        prop(row, "error_details"),
        "sub_category",
    )))
    .to_owned();
    if is_local_or_license(c, &sub) {
        return false;
    }
    if matches!(
        c,
        "upstream_auth_error" | "oauth_need_reimport" | "oauth_refresh_failed"
    ) {
        return true;
    }
    if truthy(prop(row, "vm_id")) {
        return true;
    }
    let status = status_of(row);
    if status == 401.0 || status == 403.0 {
        if is_api_endpoint_upstream_row(row) {
            return true;
        }
        if !c.is_empty() && !INGRESS_AUTH_ERROR_CODES.contains(&c) {
            return true;
        }
    }
    OAUTHISH.is_match(text)
}

/// `isIgnoredClientCancel(row)`.
pub fn is_ignored_client_cancel(row: Js<'_>) -> bool {
    let status = status_of(row);
    let c = str_field(row, "error_code");
    if status >= 400.0 && status != 499.0 {
        return false;
    }
    if IGNORED_ERROR_CODES.contains(&c.as_str()) {
        return true;
    }
    CANCEL_TEXT.is_match(&hay(row))
}

/// `isErrorRow(row)`.
pub fn is_error_row(row: Js<'_>) -> bool {
    if is_ignored_client_cancel(row) {
        return false;
    }
    let status = status_of(row);
    if status > 0.0 && status < 400.0 {
        return false;
    }
    status >= 400.0 || truthy(prop(row, "error_code"))
}

/// `classifyRequestError(row)` → `{ error_class, error_owner, error_label, error_code }` or `None`.
pub fn classify_request_error(row: Js<'_>) -> Option<Value> {
    if !is_error_row(row) {
        return None;
    }
    let status = status_of(row);
    let c = str_field(row, "error_code");
    let sub = js_trim(&to_js_string_or_empty(prop(
        prop(row, "error_details"),
        "sub_category",
    )))
    .to_owned();
    let text = hay(row);
    let msg = to_js_string_or_empty(prop(row, "error_message"));
    let local = is_local_or_license(&c, &sub);
    let map = code_map();
    let mut id: Option<&str> = if local {
        Some("other")
    } else {
        map.get(c.as_str())
            .or_else(|| map.get(sub.as_str()))
            .copied()
    };

    if !local {
        static OVERLOAD: LazyLock<Regex> = LazyLock::new(|| m("overload|负载过高"));
        static LOADHIGH: LazyLock<Regex> = LazyLock::new(|| m("负载过高"));
        static NONE_AVAIL: LazyLock<Regex> =
            LazyLock::new(|| m("no eligible|无可用账号|没有可用账号"));
        if THINKING_SIGNATURE.is_match(&text) {
            id = Some("signature");
        } else if ((id == Some("upstream") || (id.is_none() && status == 503.0))
            && OVERLOAD.is_match(&text))
            || (id.is_none() && LOADHIGH.is_match(&text))
        {
            id = Some("overloaded");
        } else if id.is_none() && NONE_AVAIL.is_match(&text) {
            id = Some("unavailable");
        }
        let msg_for_pred = msg.as_str();
        if !matches!(id, Some("auth" | "credential" | "refusal"))
            && is_upstream_billing_message(msg_for_pred)
        {
            id = Some("quota");
        }
        if id != Some("auth")
            && id != Some("credential")
            && is_unanswerable_prompt_message(msg_for_pred)
            && !is_oauth_credential_failure(row, &text, &c)
        {
            id = Some("refusal");
        }
        if c == "gateway_protocol_error"
            || (id == Some("request") && status == 400.0 && ADVISOR.is_match(&text))
        {
            id = Some("gateway_protocol");
        }
        if id != Some("auth")
            && id != Some("credential")
            && is_third_party_client_message(msg_for_pred)
        {
            id = Some("request");
        }
        if matches!(id, Some("auth" | "upstream"))
            && (status == 401.0 || status == 403.0)
            && !PROXYISH.is_match(&text)
            && is_oauth_credential_failure(row, &text, &c)
        {
            id = Some("credential");
        }
        if id.is_none() {
            static POISON: LazyLock<Regex> = LazyLock::new(|| m("poison request aborted"));
            static QUOTA_WORDS: LazyLock<Regex> =
                LazyLock::new(|| m("extra usage|entitlement|quota|5h|7d"));
            static QUOTA_USAGE: LazyLock<Regex> = LazyLock::new(|| m("quota|usage"));
            static TIMEOUTISH: LazyLock<Regex> =
                LazyLock::new(|| m("timeout|aborted|incomplete|deadline"));
            static KEYISH: LazyLock<Regex> = LazyLock::new(|| {
                m("missing_api|invalid_api|api[_-]?key|missing credentials|invalid credentials")
            });
            static OAUTH_SHORT: LazyLock<Regex> = LazyLock::new(|| m("oauth|reimport|revoked"));
            static OVERLOAD2: LazyLock<Regex> = LazyLock::new(|| m("overload|负载过高"));
            static NO_ELIGIBLE: LazyLock<Regex> = LazyLock::new(|| m("no eligible"));
            let cred_or_auth = |row: Js<'_>| {
                if is_oauth_credential_failure(row, &text, &c) {
                    "credential"
                } else {
                    "auth"
                }
            };
            id = Some(if POISON.is_match(&text) {
                "request"
            } else if QUOTA_WORDS.is_match(&text)
                && (status == 429.0 || QUOTA_USAGE.is_match(&text))
            {
                "quota"
            } else if PROXYISH.is_match(&text) {
                "proxy"
            } else if TIMEOUTISH.is_match(&text) || status == 408.0 || status == 504.0 {
                "timeout"
            } else if INGRESS_AUTH_ERROR_CODES.contains(&c.as_str())
                || KEYISH.is_match(&text)
                || status == 401.0
                || status == 403.0
                || OAUTH_SHORT.is_match(&text)
            {
                cred_or_auth(row)
            } else if status == 429.0 {
                "rate_limit"
            } else if status == 529.0 || OVERLOAD2.is_match(&text) {
                "overloaded"
            } else if status == 503.0 || NO_ELIGIBLE.is_match(&text) {
                "unavailable"
            } else if status == 400.0 || status == 422.0 {
                "request"
            } else if status >= 500.0 {
                "upstream"
            } else {
                "other"
            });
        }
    }

    let meta = ERROR_CLASSES
        .iter()
        .find(|(cid, _, _)| Some(*cid) == id)
        .or_else(|| ERROR_CLASSES.iter().find(|(cid, _, _)| *cid == "other"))
        .copied()
        .unwrap_or(("other", "platform", "其它"));
    let code_out = if !c.is_empty() {
        c
    } else if status == 0.0 {
        "http_err".to_owned()
    } else {
        format!(
            "http_{}",
            crate::jscompat_local::number::number_to_string(status)
        )
    };
    Some(json!({
        "error_class": meta.0,
        "error_owner": meta.1,
        "error_label": meta.2,
        "error_code": code_out,
    }))
}

/// `enrichLogRow(row)`.
pub fn enrich_log_row(row: &Value) -> Value {
    let mut out = spread(Some(row));
    match classify_request_error(Some(row)) {
        None => {
            set(&mut out, "error_class", Value::Null);
            set(&mut out, "error_owner", Value::Null);
            set(&mut out, "error_label", Value::Null);
        }
        Some(Value::Object(cls)) => {
            for (k, v) in cls {
                set(&mut out, &k, v);
            }
        }
        Some(_) => {}
    }
    Value::Object(out)
}

fn resolve_vm_code(vm_id: &str, slot_map: &HashMap<String, String>) -> Value {
    let s = js_trim(vm_id);
    if s.is_empty() {
        return Value::Null;
    }
    if let Some(c) = slot_map.get(s) {
        return json!(c);
    }
    if let Some(rest) = s.strip_prefix("gemini:") {
        return slot_map.get(rest).map_or(Value::Null, |c| json!(c));
    }
    if s.starts_with("gemini-") || s.starts_with("gmock-") {
        return slot_map
            .get(&format!("gemini:{s}"))
            .map_or(Value::Null, |c| json!(c));
    }
    Value::Null
}

/// Approximation of `String#localeCompare` (ICU root) for slot ids: case-insensitive first,
/// lowercase before uppercase on ties (see DIFFERENCES.md).
fn locale_compare(a: &str, b: &str) -> std::cmp::Ordering {
    let key = |s: &str| {
        s.chars()
            .map(|c| c.to_lowercase().collect::<String>())
            .collect::<String>()
    };
    key(a).cmp(&key(b)).then_with(|| b.cmp(a))
}

/// `collectErrors(rows, { slotMap })` with an already-resolved slot code map.
pub fn collect_errors(rows: &[Value], slot_map: &HashMap<String, String>) -> Value {
    struct Group {
        g: Map<String, Value>,
        vms: Vec<(String, u64)>,
    }
    let mut by_class: Vec<(String, Map<String, Value>)> = Vec::new();
    let mut by_code: Vec<(String, Group)> = Vec::new();
    let mut recent = Vec::new();
    for raw in rows {
        let row = enrich_log_row(raw);
        let r = Some(&row);
        let Some(class_id) = prop(r, "error_class")
            .and_then(Value::as_str)
            .map(str::to_owned)
        else {
            continue;
        };
        let vm_id = if truthy(prop(r, "vm_id")) {
            Some(to_js_string(prop(r, "vm_id")))
        } else {
            None
        };
        let vm_code = vm_id
            .as_deref()
            .map_or(Value::Null, |v| resolve_vm_code(v, slot_map));
        let label = prop(r, "error_label").cloned().unwrap_or(Value::Null);
        let owner = prop(r, "error_owner").cloned().unwrap_or(Value::Null);
        let ecode = prop(r, "error_code").cloned().unwrap_or(Value::Null);
        match by_class.iter_mut().find(|(k, _)| *k == class_id) {
            Some((_, c)) => {
                let n = c.get("count").and_then(Value::as_u64).unwrap_or(0) + 1;
                c.insert("count".into(), json!(n));
            }
            None => {
                let mut c = Map::new();
                c.insert("id".into(), json!(class_id));
                c.insert("label".into(), label.clone());
                c.insert("owner".into(), owner.clone());
                c.insert("count".into(), json!(1));
                by_class.push((class_id.clone(), c));
            }
        }
        let key = format!("{class_id}:{}", to_js_string(Some(&ecode)));
        let idx = match by_code.iter().position(|(k, _)| *k == key) {
            Some(i) => i,
            None => {
                let g = json!({
                    "error_class": class_id, "error_label": label, "error_owner": owner, "error_code": ecode,
                    "count": 0, "last_ts": null, "last_message": null, "last_status": null, "last_model": null,
                    "last_vm_id": null, "last_vm_code": null,
                });
                let Value::Object(g) = g else { continue };
                by_code.push((key.clone(), Group { g, vms: Vec::new() }));
                by_code.len() - 1
            }
        };
        let grp = &mut by_code[idx].1;
        let n = grp.g.get("count").and_then(Value::as_u64).unwrap_or(0) + 1;
        grp.g.insert("count".into(), json!(n));
        if let Some(v) = &vm_id {
            match grp.vms.iter_mut().find(|(k, _)| k == v) {
                Some((_, n)) => *n += 1,
                None => grp.vms.push((v.clone(), 1)),
            }
        }
        let ts = to_js_string_or_empty(prop(r, "ts"));
        let last_ts = to_js_string_or_empty(grp.g.get("last_ts"));
        let message = |r: Js<'_>| {
            if truthy(prop(r, "error_message")) {
                json!(utf16_prefix(&to_js_string(prop(r, "error_message")), 180))
            } else {
                Value::Null
            }
        };
        let model = |r: Js<'_>| {
            if truthy(prop(r, "upstream_model")) {
                prop(r, "upstream_model").cloned().unwrap_or(Value::Null)
            } else if truthy(prop(r, "model")) {
                prop(r, "model").cloned().unwrap_or(Value::Null)
            } else {
                Value::Null
            }
        };
        if !truthy(grp.g.get("last_ts")) || ts > last_ts {
            grp.g.insert(
                "last_ts".into(),
                if truthy(prop(r, "ts")) {
                    prop(r, "ts").cloned().unwrap_or(Value::Null)
                } else {
                    Value::Null
                },
            );
            grp.g.insert("last_message".into(), message(r));
            grp.g.insert(
                "last_status".into(),
                prop(r, "status").cloned().unwrap_or(Value::Null),
            );
            grp.g.insert("last_model".into(), model(r));
            grp.g.insert(
                "last_vm_id".into(),
                vm_id.clone().map_or(Value::Null, Value::String),
            );
            grp.g.insert("last_vm_code".into(), vm_code.clone());
        } else if !truthy(grp.g.get("last_vm_id")) && vm_id.is_some() {
            grp.g.insert(
                "last_vm_id".into(),
                vm_id.clone().map_or(Value::Null, Value::String),
            );
            grp.g.insert("last_vm_code".into(), vm_code.clone());
        }
        if recent.len() < 30 {
            // `undefined` fields (ts/request_id/status missing on the row) are dropped by JSON.stringify.
            let mut item = Map::new();
            for k in ["ts", "request_id", "status"] {
                if let Some(v) = prop(r, k) {
                    item.insert(k.into(), v.clone());
                }
            }
            item.insert("model".into(), model(r));
            item.insert(
                "vm_id".into(),
                vm_id.clone().map_or(Value::Null, Value::String),
            );
            item.insert("vm_code".into(), vm_code);
            item.insert("error_class".into(), json!(class_id));
            for k in ["error_label", "error_owner", "error_code"] {
                item.insert(k.into(), prop(r, k).cloned().unwrap_or(Value::Null));
            }
            item.insert("error_message".into(), message(r));
            recent.push(Value::Object(item));
        }
    }
    let mut code_list: Vec<Value> = by_code
        .into_iter()
        .map(|(_, mut grp)| {
            grp.vms.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| locale_compare(&a.0, &b.0)));
            let top: Vec<Value> = grp
                .vms
                .iter()
                .take(3)
                .map(|(vm, n)| json!({ "vm_id": vm, "vm_code": resolve_vm_code(vm, slot_map), "count": n }))
                .collect();
            grp.g.insert("top_vms".into(), Value::Array(top));
            Value::Object(grp.g)
        })
        .collect();
    let count = |v: &Value| v.get("count").and_then(Value::as_u64).unwrap_or(0);
    code_list.sort_by_key(|v| std::cmp::Reverse(count(v)));
    code_list.truncate(20);
    let mut classes: Vec<Value> = by_class
        .into_iter()
        .map(|(_, c)| Value::Object(c))
        .collect();
    let total: u64 = classes.iter().map(count).sum();
    classes.sort_by_key(|v| std::cmp::Reverse(count(v)));
    json!({ "total": total, "by_class": classes, "by_code": code_list, "recent": recent })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ok_final_state_includes_verified_and_legacy_short_circuits() {
        for s in OK_FINAL_STATES {
            assert!(is_ok_final_state(s), "{s} should be an ok final_state");
            assert!(ok_final_state_sql_list().contains(&format!("'{s}'")));
        }
        for bad in ["rejected", "incomplete", "exhausted", "error", ""] {
            assert!(!is_ok_final_state(bad), "{bad} must not be ok final_state");
        }
    }

    #[test]
    fn a_media_tool_refusing_its_arguments_is_an_error_but_not_an_outage() {
        let sla_ok = sla_ok_error_codes();
        for (code, ok) in [
            ("mcp_error", false),
            ("mcp_tool_error", true),
            ("upstream_invalid_body", false),
            ("upstream_error", false),
            ("client_version_outdated", true),
        ] {
            assert_eq!(sla_ok.contains(&code), ok, "{code}");
            assert!(is_error_row(Some(
                &json!({ "status": 502, "error_code": code })
            )));
        }
        let classified = classify_request_error(Some(&json!({
            "status": 403,
            "error_code": "client_version_outdated",
            "error_message": "outdated client",
        })))
        .expect("classified");
        assert_eq!(classified["error_class"], "request");
        assert_eq!(classified["error_owner"], "client");
    }
}
