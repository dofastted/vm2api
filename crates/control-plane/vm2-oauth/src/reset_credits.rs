//! Claude rate-limit reset cards (cedar_ember): status projection and redeem mapping.
//!
//! Ports oauth/claude-reset-credits.mjs: `claudeResetOperationId`/`claudeResetOrgId`/`claudeResetCardRef`
//! (:65-79), `claudeResetGrantKind` (:83), `held` (:137), `claudeResetGrantRedeemable` (:152),
//! `projectClaudeResetCredits` (:179), `parseClaudeResetStatus` (:233), `workerProblem` (:372),
//! `canonicalUuid` (:404), the reset-redeem request (:441) and `claim`'s answer mapping (:441-468).
//! The worker calls go through [`RefreshCoordinator::run_oauth_op`] (`reset-status`, `profile`, `reset-redeem`).
//! The lease / fence file state machine (redeemClaudeResetCredit) is in [`crate::reset_redeem`].

use std::sync::LazyLock;

use regex::Regex;
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

use crate::js::{self, truthy};
use crate::refresh::{RefreshCoordinator, SlotRef};
use crate::worker::{WorkerCall, WorkerOp};

pub const CALL_TIMEOUT_MS: u64 = 25_000;
const PROXY_UNAVAILABLE: &str = "CLAUDE_RESET_PROXY_UNAVAILABLE";
const KNOWN_WINDOWS: [&str; 3] = ["five_hour", "seven_day", "seven_day_overage_included"];
const CLAIM_WINDOWS: [&str; 8] = [
    "five_hour",
    "seven_day",
    "seven_day_overage_included",
    "seven_day_opus",
    "seven_day_sonnet",
    "seven_day_cowork",
    "seven_day_omelette",
    "seven_day_oauth_apps",
];
const KNOWN_REASONS: [&str; 12] = [
    "no_grant",
    "unknown_grant",
    "not_next_grant",
    "grant_id_required",
    "tenure",
    "other_experiment",
    "stamp_indeterminate",
    "reset_unconfirmed",
    "authorization_rejected",
    "claim_unconfirmed",
    "upstream_unavailable",
    "result_persistence_failed",
];

static GRANT_ID: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[a-z0-9_-]{1,40}$").expect("regex"));
static UUID_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$")
        .expect("regex")
});

fn sha256_hex(s: &str) -> String {
    hex::encode(Sha256::digest(s.as_bytes()))
}

pub fn claude_reset_operation_id(vm_id: &str, idempotency_key: &str) -> String {
    sha256_hex(&format!("claude-reset:{vm_id}:{idempotency_key}"))
}

pub fn claude_reset_org_id(org_uuid: &str) -> String {
    sha256_hex(&format!("claude-org:{org_uuid}"))
}

/// Stable opaque per-slot handle for one grant; the grant id never leaves this module.
pub fn claude_reset_card_ref(vm_id: &str, grant_id: &str) -> String {
    sha256_hex(&format!("claude-grant:{vm_id}:{grant_id}"))[..24].to_string()
}

fn str_list(v: Option<&Value>) -> Vec<String> {
    match v {
        Some(Value::Array(a)) => a
            .iter()
            .filter_map(|x| x.as_str().map(str::to_string))
            .collect(),
        _ => vec![],
    }
}

/// `claudeResetGrantKind`: session | weekly | fable | full.
pub fn claude_reset_grant_kind(grant: &Value) -> String {
    if grant.get("gives_back_weekly") == Some(&json!(true)) {
        return "fable".into();
    }
    let clears: Vec<String> = str_list(grant.get("clears"))
        .into_iter()
        .filter(|c| CLAIM_WINDOWS.contains(&c.as_str()))
        .collect();
    let has = |w: &str| clears.iter().any(|c| c == w);
    if has("seven_day_overage_included") && !has("seven_day") {
        return "fable".into();
    }
    if let Some(Value::String(t)) = grant.get("type")
        && ["session", "weekly", "full"].contains(&t.as_str())
    {
        return t.clone();
    }
    let session = has("five_hour");
    let other = clears.iter().any(|c| c != "five_hour");
    if session && !other {
        "session".into()
    } else if other && !session {
        "weekly".into()
    } else {
        "full".into()
    }
}

/// `timeOf`: `None` = absent, `Some(None)` = unparsable (NaN), `Some(Some(ms))`.
fn time_of(v: Option<&Value>) -> Option<Option<i64>> {
    match v {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) if s.is_empty() => None,
        Some(Value::String(s)) => Some(js::date_parse(s)),
        Some(Value::Number(n)) => Some(js::date_parse(&js::number_to_string(
            n.as_f64().unwrap_or(f64::NAN),
        ))),
        Some(other) => Some(js::date_parse(&js::to_string(Some(other)))),
    }
}

fn iso(ms: i64) -> String {
    let s = js::iso_from_ms(ms);
    s.strip_suffix(".000Z")
        .map(|p| format!("{p}Z"))
        .unwrap_or(s)
}

fn requires_limit(grant: &Value) -> bool {
    matches!(
        grant.get("use_requires_limit"),
        None | Some(Value::Null) | Some(Value::Bool(true))
    )
}

/// `held(grant, now)` (the card filter of the redeem flow).
pub fn held_pub(grant: &Value, now: i64) -> bool {
    held(grant, now)
}

fn held(grant: &Value, now: i64) -> bool {
    if !grant.is_object() {
        return false;
    }
    if !GRANT_ID.is_match(&js::str_or_empty(grant.get("id"))) {
        return false;
    }
    let Some(Value::Array(clears)) = grant.get("clears") else {
        return false;
    };
    if clears.is_empty() && grant.get("gives_back_weekly") != Some(&json!(true)) {
        return false;
    }
    match grant.get("resets_left") {
        Some(Value::Number(n)) if n.as_f64().is_some_and(|f| f.fract() == 0.0 && f > 0.0) => {}
        _ => return false,
    }
    if grant.get("paused") == Some(&json!(true)) {
        return false;
    }
    match time_of(grant.get("starts_at")) {
        Some(None) => return false,
        Some(Some(s)) if now < s => return false,
        _ => {}
    }
    match time_of(grant.get("ends_at")) {
        Some(None) => return false,
        Some(Some(e)) if now >= e => return false,
        _ => {}
    }
    true
}

pub fn claude_reset_grant_redeemable(block: &Value, grant: &Value, now: i64) -> bool {
    if !truthy(Some(block)) || !held(grant, now) {
        return false;
    }
    let cooldown = time_of(block.get("cooldown_until"));
    if matches!(cooldown, Some(None)) {
        return false;
    }
    let blocking_empty = !matches!(grant.get("blocking"), Some(Value::Array(a)) if !a.is_empty());
    block.get("eligible") == Some(&json!(true))
        && grant.get("usable_now") == Some(&json!(true))
        && (!requires_limit(grant) || block.get("at_limit") == Some(&json!(true)))
        && blocking_empty
        && !matches!(cooldown, Some(Some(c)) if now < c)
}

fn known_windows(v: Option<&Value>) -> Vec<Value> {
    match v {
        Some(Value::Array(a)) => a
            .iter()
            .filter(|x| x.as_str().is_some_and(|s| KNOWN_WINDOWS.contains(&s)))
            .cloned()
            .collect(),
        _ => vec![],
    }
}

fn percent_used(v: Option<&Value>) -> Value {
    let mut out = Map::new();
    if let Some(Value::Object(m)) = v {
        for (k, raw) in m {
            if !KNOWN_WINDOWS.contains(&k.as_str()) {
                continue;
            }
            let n = js::to_number(Some(raw));
            if n.is_finite() && (0.0..=100.0).contains(&n) {
                out.insert(k.clone(), js::num(n));
            }
        }
    }
    Value::Object(out)
}

/// `projectClaudeResetCredits(block, now, vmId)`: the panel card list.
pub fn project_claude_reset_credits(block: Option<&Value>, now: i64, vm_id: &str) -> Value {
    let mut out = Map::new();
    out.insert("eligible".into(), json!(false));
    out.insert("available_count".into(), json!(0));
    out.insert("held_count".into(), json!(0));
    out.insert("credits".into(), json!([]));
    out.insert("fetched_at".into(), json!(iso(now)));
    let Some(block) = block.filter(|b| truthy(Some(b))) else {
        return Value::Object(out);
    };
    out.insert(
        "eligible".into(),
        json!(block.get("eligible") == Some(&json!(true))),
    );
    let cooldown = time_of(block.get("cooldown_until"));
    let cooling = matches!(cooldown, Some(Some(c)) if now < c);
    if cooling && let Some(Some(c)) = cooldown {
        out.insert("cooldown_until".into(), json!(iso(c)));
    }
    if let Some(Some(w)) = time_of(block.get("weekly_resets_at")) {
        out.insert("weekly_resets_at".into(), json!(iso(w)));
    }
    let grants: Vec<Value> = match block.get("grants") {
        Some(Value::Array(a)) => a.clone(),
        _ => vec![],
    };
    let grant_ids: Vec<Value> = grants
        .iter()
        .map(|g| g.get("id").cloned().unwrap_or(Value::Null))
        .collect();
    let mut credits: Vec<(f64, Value)> = Vec::new();
    let (mut available, mut shown) = (0f64, 0f64);
    for grant in &grants {
        if !held(grant, now) {
            continue;
        }
        let redeemable = claude_reset_grant_redeemable(block, grant, now);
        let blocked = matches!(grant.get("blocking"), Some(Value::Array(a)) if !a.is_empty());
        let state = if redeemable {
            "ready"
        } else if cooling && block.get("eligible") == Some(&json!(true)) && !blocked {
            "cooldown"
        } else {
            "unavailable"
        };
        let label = js::str_or_empty(grant.get("label"));
        let public_label = if label.is_empty() || grant_ids.contains(&json!(label)) {
            String::new()
        } else {
            label
        };
        let left = js::to_number(grant.get("resets_left"));
        let mut c = Map::new();
        if !vm_id.is_empty() {
            c.insert(
                "ref".into(),
                json!(claude_reset_card_ref(
                    vm_id,
                    &js::str_or_empty(grant.get("id"))
                )),
            );
        }
        c.insert("kind".into(), json!(claude_reset_grant_kind(grant)));
        c.insert("state".into(), json!(state));
        c.insert(
            "gives_back_weekly".into(),
            json!(grant.get("gives_back_weekly") == Some(&json!(true))),
        );
        c.insert("label".into(), json!(public_label));
        c.insert(
            "resets_left".into(),
            grant.get("resets_left").cloned().unwrap_or(Value::Null),
        );
        c.insert(
            "clears".into(),
            Value::Array(known_windows(grant.get("clears"))),
        );
        c.insert(
            "percent_used".into(),
            percent_used(grant.get("percent_used")),
        );
        c.insert(
            "blocking".into(),
            Value::Array(known_windows(grant.get("blocking"))),
        );
        c.insert("use_requires_limit".into(), json!(requires_limit(grant)));
        c.insert("redeemable".into(), json!(redeemable));
        if let Some(Some(s)) = time_of(grant.get("starts_at")) {
            c.insert("starts_at".into(), json!(iso(s)));
        }
        let mut sort_key = f64::INFINITY;
        if let Some(Some(e)) = time_of(grant.get("ends_at")) {
            c.insert("expires_at".into(), json!(iso(e)));
            sort_key = e as f64;
        }
        credits.push((sort_key, Value::Object(c)));
        if redeemable {
            available += left;
        }
        if state != "unavailable" {
            shown += left;
        }
    }
    // Array.prototype.sort is stable; Infinity - Infinity is NaN (treated as equal).
    credits.sort_by(|a, b| a.0.partial_cmp(&b.0).unwrap_or(std::cmp::Ordering::Equal));
    out.insert(
        "credits".into(),
        Value::Array(credits.into_iter().map(|(_, c)| c).collect()),
    );
    out.insert("available_count".into(), js::num(available));
    out.insert("held_count".into(), js::num(shown));
    Value::Object(out)
}

/// `parseClaudeResetStatus` said `{ error: 'invalid' }`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InvalidResetStatus;

/// `parseClaudeResetStatus(body)`: `Ok(None)` = no cedar_ember block.
pub fn parse_claude_reset_status(body: &Value) -> Result<Option<Value>, InvalidResetStatus> {
    let Value::Object(m) = body else {
        return Err(InvalidResetStatus);
    };
    if m.contains_key("error") {
        return Err(InvalidResetStatus);
    }
    let block = match m.get("cedar_ember") {
        None | Some(Value::Null) => return Ok(None),
        Some(b) => b,
    };
    let Value::Object(bm) = block else {
        return Err(InvalidResetStatus);
    };
    let Some(Value::Array(grants)) = bm.get("grants") else {
        return Err(InvalidResetStatus);
    };
    let invalid_time = |v: Option<&Value>| matches!(time_of(v), Some(None));
    if invalid_time(bm.get("cooldown_until")) || invalid_time(bm.get("weekly_resets_at")) {
        return Err(InvalidResetStatus);
    }
    for g in grants {
        if !g.is_object() && !g.is_array() {
            return Err(InvalidResetStatus);
        }
        if invalid_time(g.get("starts_at")) || invalid_time(g.get("ends_at")) {
            return Err(InvalidResetStatus);
        }
        match g.get("resets_left") {
            None | Some(Value::Null) => {}
            Some(Value::Number(n)) if n.as_f64().is_some_and(|f| f.fract() == 0.0) => {}
            _ => return Err(InvalidResetStatus),
        }
    }
    Ok(Some(block.clone()))
}

/// `workerProblem(res)`: `(code, message, http status)`.
pub fn worker_problem(res: &Value) -> Option<(&'static str, &'static str, u16)> {
    let err = js::get(res.get("body"), "error");
    let code = js::str_or_empty(js::get(err, "code"));
    let message = js::str_or_empty(js::get(err, "message"));
    if code == "credential_required" || code == "oauth_refresh_failed" || code == "refresh_failed" {
        return Some(("CLAUDE_RESET_TOKEN_UNAVAILABLE", "OAuth 凭证不可用", 503));
    }
    if code == "worker_op_invalid" || message.to_lowercase().contains("unknown oauth operation") {
        return Some((
            "CLAUDE_RESET_WORKER_UNSUPPORTED",
            "槽内 worker 不支持限额重置，需要更新 worker",
            503,
        ));
    }
    if code == "proxy_required" {
        return Some((PROXY_UNAVAILABLE, "槽出口不可用", 503));
    }
    None
}

pub fn canonical_uuid(v: Option<&Value>) -> String {
    let t = js::str_or_empty(v).trim().to_lowercase();
    if !UUID_RE.is_match(&t) || t == "00000000-0000-0000-0000-000000000000" {
        String::new()
    } else {
        t
    }
}

/// The `reset-redeem` stdin body.
pub fn redeem_body(org: &str, grant_id: &str, operation: &str) -> Value {
    json!({ "organization_uuid": org, "grant_id": grant_id, "request_id": operation })
}

/// A redeem that never left: the worker found no usable exit, which it only reports before it
/// writes the request. An upstream body may name the same code, so the worker's own mark decides.
pub fn claim_not_sent(res: &Value) -> Option<(&'static str, &'static str, u16)> {
    worker_problem(res)
        .filter(|p| p.0 == PROXY_UNAVAILABLE && res.get("transportError") == Some(&json!(true)))
}

/// `claim`'s mapping of the worker answer to an outcome.
pub fn claim_outcome(res: &Value) -> Value {
    let unknown = json!({ "outcome": "unknown", "reason": "claim_unconfirmed" });
    let status = js::num_or_zero(res.get("status"));
    if worker_problem(res).is_some() || truthy(res.get("transportError")) || status == 0.0 {
        return unknown;
    }
    if status == 401.0 || status == 403.0 {
        return json!({ "outcome": "ineligible", "reason": "authorization_rejected" });
    }
    let body = res.get("body");
    if status != 200.0 || !matches!(body, Some(Value::Object(_))) {
        return unknown;
    }
    let body = body.unwrap_or(&Value::Null);
    let reason = body
        .get("reason")
        .and_then(Value::as_str)
        .filter(|r| KNOWN_REASONS.contains(r))
        .unwrap_or("");
    if reason == "stamp_indeterminate" || reason == "reset_unconfirmed" {
        return unknown;
    }
    let result = js::str_or_empty(body.get("result"));
    if [
        "reset",
        "already_used",
        "not_limited",
        "cooldown",
        "ineligible",
    ]
    .contains(&result.as_str())
    {
        let mut out = Map::new();
        out.insert("outcome".into(), json!(result));
        if !reason.is_empty() {
            out.insert("reason".into(), json!(reason));
        }
        let cleared = known_windows(body.get("cleared"));
        if !cleared.is_empty() {
            out.insert("cleared".into(), Value::Array(cleared));
        }
        if let Some(Some(c)) = time_of(body.get("cooldown_until")) {
            out.insert("cooldown_until".into(), json!(iso(c)));
        }
        return Value::Object(out);
    }
    if result == "unavailable" {
        return json!({ "outcome": "unknown", "reason": "upstream_unavailable" });
    }
    unknown
}

/// Query: `reset-status` through the worker, projected (`queryClaudeResetCredits` without the cache write).
pub async fn query(
    coordinator: &RefreshCoordinator,
    slot: &SlotRef,
    now: i64,
) -> Result<Value, (&'static str, String, u16)> {
    let res = coordinator
        .run_oauth_op(
            slot,
            WorkerOp::ResetStatus,
            &WorkerCall {
                timeout_ms: Some(CALL_TIMEOUT_MS),
                ..Default::default()
            },
            true,
        )
        .await;
    if let Some((code, msg, status)) = worker_problem(&res) {
        return Err((code, msg.into(), status));
    }
    let status = js::num_or_zero(res.get("status"));
    if truthy(res.get("transportError")) || status == 0.0 {
        return Err((
            "CLAUDE_RESET_QUERY_FAILED",
            "限额重置状态查询失败".into(),
            502,
        ));
    }
    if status != 200.0 {
        return Err((
            "CLAUDE_RESET_QUERY_FAILED",
            format!("限额重置状态上游 HTTP {}", js::number_to_string(status)),
            502,
        ));
    }
    let block =
        parse_claude_reset_status(res.get("body").unwrap_or(&Value::Null)).map_err(|_| {
            (
                "CLAUDE_RESET_STATUS_INVALID",
                "限额重置状态无效".to_string(),
                502,
            )
        })?;
    Ok(project_claude_reset_credits(
        block.as_ref(),
        now,
        &slot.vm_id,
    ))
}

/// One redeem call (`claim`): `reset-redeem` with `{organization_uuid, grant_id, request_id}` on stdin.
pub async fn claim(
    coordinator: &RefreshCoordinator,
    slot: &SlotRef,
    org: &str,
    grant_id: &str,
    operation: &str,
) -> Value {
    let call = WorkerCall {
        body: Some(redeem_body(org, grant_id, operation)),
        timeout_ms: Some(CALL_TIMEOUT_MS),
        ..Default::default()
    };
    let res = coordinator
        .run_oauth_op(slot, WorkerOp::ResetRedeem, &call, true)
        .await;
    claim_outcome(&res)
}
