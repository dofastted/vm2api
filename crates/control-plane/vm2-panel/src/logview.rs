use serde_json::{Map, Value, json};
use std::collections::{BTreeMap, HashMap};
use vm2_store::Store;
use vm2_store::jscompat_local::{
    iso_from_ms, js_trim, number_value, parse_date_ms, to_js_string, to_number, truthy,
};
use vm2_store::repos::slot_identities::SlotIdentity;

pub const DEFAULT_VIA: &str = "go-worker-pool";
pub const THIRD_PARTY_CLIENT_SESSION_ID: &str = "第三方";
const SESSION_ID_MAX: usize = 200;
const ATTEMPT_CLOCK_SLACK_MS: f64 = 1000.0;
const TOOL_CONTINUATIONS_LIKE: &str = "\"tool_continuations\"";

pub fn num(v: Option<&Value>) -> f64 {
    match v {
        None => 0.0,
        Some(v) => {
            let n = to_number(v);
            if n.is_finite() { n } else { 0.0 }
        }
    }
}

pub fn nullable_num(v: Option<&Value>) -> Value {
    match v {
        None | Some(Value::Null) => Value::Null,
        Some(v) => {
            let n = to_number(v);
            if n.is_finite() {
                number_value(n)
            } else {
                Value::Null
            }
        }
    }
}

pub fn or_null(row: &Value, k: &str) -> Value {
    row.get(k).cloned().unwrap_or(Value::Null)
}

pub fn truthy_or_null(row: &Value, k: &str) -> Value {
    match row.get(k) {
        Some(v) if truthy(v) => v.clone(),
        _ => Value::Null,
    }
}

fn bool_or_null(row: &Value, k: &str) -> Value {
    match row.get(k) {
        None | Some(Value::Null) => Value::Null,
        Some(v) => Value::Bool(truthy(v)),
    }
}

fn id_str(v: Option<&Value>) -> Option<String> {
    v.filter(|v| truthy(v)).map(to_js_string)
}

pub fn uniq_ids<'a>(values: impl IntoIterator<Item = Option<&'a Value>>) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for v in values.into_iter().flatten() {
        if v.is_null() || v.as_str() == Some("") {
            continue;
        }
        let s = to_js_string(v);
        if !out.contains(&s) {
            out.push(s);
        }
    }
    out
}

fn iso_or_null(v: Option<&Value>) -> Value {
    match v {
        None | Some(Value::Null) => Value::Null,
        Some(Value::String(s)) if s.is_empty() => Value::Null,
        Some(v) => parse_date_ms(&to_js_string(v))
            .map(|ms| Value::String(iso_from_ms(ms)))
            .unwrap_or(Value::Null),
    }
}

pub fn client_session_id_of(v: Option<&Value>) -> Value {
    let raw = match v {
        None | Some(Value::Null) => String::new(),
        Some(v) => to_js_string(v),
    };
    let s = js_trim(&raw);
    if s.is_empty() {
        return Value::Null;
    }
    let cut: String = vm2_store::jscompat_local::utf16_prefix(s, SESSION_ID_MAX).into_owned();
    if cut == THIRD_PARTY_CLIENT_SESSION_ID {
        Value::Null
    } else {
        Value::String(cut)
    }
}

pub fn total_tokens(row: &Value) -> f64 {
    let f = |k: &str| {
        let n = row.get(k).map(to_number).unwrap_or(f64::NAN);
        if n.is_nan() { 0.0 } else { n }
    };
    f("input_tokens") + f("output_tokens") + f("cache_read_tokens") + f("cache_creation_tokens")
}

const REJECT_CODES: [&str; 7] = [
    "policy_blocked",
    "distill_blocked",
    "refusal_guard",
    "policy_judge_busy",
    "policy_review_incomplete",
    "sensitive_capture_blocked",
    "sensitive_population_blocked",
];
const REJECT_VIAS: [&str; 4] = ["hard-regex", "jev", "distill-detect", "refusal-guard"];
const REJECT_STATES: [&str; 6] = [
    "policy_blocked",
    "policy_review_incomplete",
    "distill_blocked",
    "refusal_guard",
    "refusal_similar",
    "refusal_device",
];
const INCOMPLETE_CODES: [&str; 2] = ["policy_judge_busy", "policy_review_incomplete"];
const INCOMPLETE_KEYWORDS: [&str; 3] = [
    "unavailable",
    "tool_evidence_incomplete",
    "context_incomplete",
];

fn parse_verdict(raw: Option<&Value>) -> Option<Map<String, Value>> {
    let raw = raw.filter(|v| truthy(v))?;
    let text = to_js_string(raw);
    let data: Value = serde_json::from_str(&text).ok()?;
    let obj = data.as_object()?;
    match obj.get("kind").and_then(Value::as_str) {
        Some("block") | Some("pass") => Some(obj.clone()),
        _ => None,
    }
}

fn str_in(v: Option<&Value>, list: &[&str]) -> bool {
    v.and_then(Value::as_str).is_some_and(|s| list.contains(&s))
}

pub fn gate_outcome(row: &Value) -> &'static str {
    if let Some(o) = row.get("outcome").and_then(Value::as_str) {
        for k in ["block", "pass", "incomplete", "unreviewed"] {
            if o == k {
                return k;
            }
        }
    }
    let verdict = parse_verdict(row.get("intercept"));
    let vs = |k: &str| {
        verdict
            .as_ref()
            .and_then(|v| v.get(k))
            .and_then(Value::as_str)
            .map(str::to_owned)
    };
    let kind = vs("kind");
    let by = vs("by");
    if str_in(row.get("error_code"), &INCOMPLETE_CODES)
        || (kind.as_deref() == Some("block")
            && by.as_deref() == Some("jev")
            && verdict
                .as_ref()
                .and_then(|v| v.get("keyword"))
                .and_then(Value::as_str)
                .is_some_and(|k| INCOMPLETE_KEYWORDS.contains(&k)))
    {
        return "incomplete";
    }
    let blocked = row
        .get("blocked")
        .map(|v| {
            let n = to_number(v);
            n != 0.0 && !n.is_nan()
        })
        .unwrap_or(false);
    if kind.as_deref() == Some("block")
        || blocked
        || str_in(row.get("error_code"), &REJECT_CODES)
        || str_in(row.get("via"), &REJECT_VIAS)
        || str_in(row.get("final_state"), &REJECT_STATES)
    {
        return "block";
    }
    if kind.as_deref() == Some("pass") && by.as_deref() != Some("scope-wait") {
        return "pass";
    }
    "unreviewed"
}

#[derive(Default, Debug, Clone)]
pub struct Names {
    pub users: HashMap<String, String>,
    pub keys: HashMap<String, String>,
    pub vms: HashMap<String, String>,
    pub vm_created: HashMap<String, i64>,
    pub accounts: HashMap<String, String>,
    pub slots: BTreeMap<String, SlotIdentity>,
}

#[derive(Default, Debug)]
pub struct NameIds {
    pub user_ids: Vec<String>,
    pub key_ids: Vec<String>,
    pub vm_ids: Vec<String>,
    pub account_ids: Vec<String>,
}

pub fn is_gemini_raw_id(s: &str) -> bool {
    let s = js_trim(s);
    s.starts_with("gemini:") || s.starts_with("gemini-") || s.starts_with("gmock-")
}

fn raw_id_from_slot_id(s: &str) -> String {
    let s = js_trim(s);
    s.strip_prefix("gemini:").unwrap_or(s).to_owned()
}

pub fn expand_slot_lookup_ids(ids: &[String]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let mut add = |s: String| {
        let t = js_trim(&s).to_owned();
        if !t.is_empty() && !out.contains(&t) {
            out.push(t);
        }
    };
    for id in ids {
        let s = js_trim(id);
        if s.is_empty() {
            continue;
        }
        add(s.to_owned());
        if s.starts_with("gemini:") {
            add(raw_id_from_slot_id(s));
        } else if !s.contains(':') {
            add(format!("gemini:{s}"));
        }
    }
    out
}

async fn load_entity_names(
    store: &Store,
    table: &str,
    ids: &[String],
) -> vm2_store::Result<HashMap<String, String>> {
    let mut map = HashMap::new();
    if ids.is_empty() {
        return Ok(map);
    }
    let (sql, cols): (&str, &[&str]) = match table {
        "users" => (
            "SELECT id, username, email FROM users WHERE id = ANY($1::text[])",
            &["username", "email"],
        ),
        "api_keys" => (
            "SELECT id, name FROM api_keys WHERE id = ANY($1::text[])",
            &["name"],
        ),
        _ => (
            "SELECT id, email, name FROM accounts WHERE id = ANY($1::text[])",
            &["email", "name"],
        ),
    };
    let c = store.db().heavy().await?;
    let st = c.prepare_cached(sql).await?;
    for r in c.query(&st, &[&ids]).await? {
        let id: String = r.try_get("id").unwrap_or_default();
        let mut name: Option<String> = None;
        for col in cols {
            let v: Option<String> = r.try_get(*col).ok().flatten();
            if let Some(v) = v.filter(|v| !v.is_empty()) {
                name = Some(v);
                break;
            }
        }
        let name = name.unwrap_or_else(|| id.clone());
        map.insert(id, name);
    }
    Ok(map)
}

async fn load_vm_names(
    store: &Store,
    ids: &[String],
) -> vm2_store::Result<(HashMap<String, String>, HashMap<String, i64>)> {
    let mut names = HashMap::new();
    let mut created = HashMap::new();
    if !ids.is_empty() {
        let c = store.db().heavy().await?;
        let st = c
            .prepare_cached("SELECT id, name, created_at FROM vms WHERE id = ANY($1::text[])")
            .await?;
        for row in c.query(&st, &[&ids]).await? {
            let id: String = row.get("id");
            if let Some(ms) = row
                .get::<_, Option<&str>>("created_at")
                .and_then(parse_date_ms)
            {
                created.insert(id.clone(), ms);
            }
            let name = row
                .get::<_, Option<String>>("name")
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| id.clone());
            names.insert(id, name);
        }
    }
    Ok((names, created))
}

pub async fn lookup_names(store: &Store, ids: &NameIds) -> vm2_store::Result<Names> {
    let mut slot_query: Vec<String> = ids.vm_ids.clone();
    slot_query.extend(
        ids.account_ids
            .iter()
            .filter(|a| is_gemini_raw_id(a))
            .cloned(),
    );
    let slot_ids = expand_slot_lookup_ids(&slot_query);
    let (users, keys, vms, accounts, slots) = tokio::join!(
        load_entity_names(store, "users", &ids.user_ids),
        load_entity_names(store, "api_keys", &ids.key_ids),
        load_vm_names(store, &ids.vm_ids),
        load_entity_names(store, "accounts", &ids.account_ids),
        async {
            if slot_ids.is_empty() {
                BTreeMap::new()
            } else {
                store
                    .slot_identities()
                    .list_by_ids(&slot_ids)
                    .await
                    .unwrap_or_default()
            }
        }
    );
    let (vms, vm_created) = vms?;
    Ok(Names {
        users: users?,
        keys: keys?,
        vms,
        vm_created,
        accounts: accounts?,
        slots,
    })
}

pub fn lookup_slot<'a>(
    slots: &'a BTreeMap<String, SlotIdentity>,
    vm_id: Option<&str>,
    account_id: Option<&str>,
) -> Option<&'a SlotIdentity> {
    if slots.is_empty() {
        return None;
    }
    let try_key = |val: Option<&str>| -> Option<&'a SlotIdentity> {
        let s = js_trim(val?);
        if s.is_empty() {
            return None;
        }
        if let Some(d) = slots.get(s) {
            return Some(d);
        }
        if s.starts_with("gemini:") {
            return slots.get(&raw_id_from_slot_id(s));
        }
        slots.get(&format!("gemini:{s}"))
    };
    if let Some(v) = try_key(vm_id) {
        return Some(v);
    }
    if account_id.is_some_and(is_gemini_raw_id) {
        return try_key(account_id);
    }
    None
}

pub struct SlotView {
    pub display_vm_code: Value,
    pub vm_code: Value,
    pub vm_email: Value,
    pub vm_display_name: Value,
    pub vm_name: Value,
    pub provider_name: Value,
}

fn nonempty(s: Option<&str>) -> Option<&str> {
    s.filter(|s| !s.is_empty())
}

pub fn resolve_log_slot_at(
    vm_id: Option<&Value>,
    account_id: Option<&Value>,
    names: &Names,
    at: Option<&Value>,
) -> SlotView {
    let id = vm_id.and_then(Value::as_str).unwrap_or_default();
    let time = at.and_then(Value::as_str).and_then(parse_date_ms);
    let dates = names.vm_created.get(id).zip(time);
    if dates.is_some_and(|(start, t)| t < *start)
        && !is_gemini_raw_id(id)
        && !lookup_slot(&names.slots, Some(id), None).is_some_and(|s| s.provider == "gemini")
    {
        let account = account_id.filter(|v| truthy(v)).map(to_js_string);
        let provider = account
            .as_ref()
            .filter(|key| key.as_str() != id)
            .and_then(|key| names.accounts.get(key))
            .filter(|name| !name.is_empty())
            .cloned()
            .or(account);
        return SlotView {
            vm_name: json!(id),
            provider_name: json!(provider),
            vm_code: Value::Null,
            display_vm_code: Value::Null,
            vm_email: Value::Null,
            vm_display_name: Value::Null,
        };
    }
    let mut view = resolve_log_slot_view(vm_id, account_id, names);
    if dates.is_none() {
        view.display_vm_code = Value::Null;
    }
    view
}

pub fn resolve_log_slot_view(
    vm_id: Option<&Value>,
    account_id: Option<&Value>,
    names: &Names,
) -> SlotView {
    let vm_s = vm_id.filter(|v| !v.is_null()).map(to_js_string);
    let acc_s = account_id.filter(|v| !v.is_null()).map(to_js_string);
    let vm_truthy = vm_id.is_some_and(truthy);
    let acc_truthy = account_id.is_some_and(truthy);
    let slot = lookup_slot(&names.slots, vm_s.as_deref(), acc_s.as_deref());
    let vm_code = slot
        .and_then(|s| nonempty(Some(&s.slot_code)))
        .map(str::to_owned);
    let raw_vm_name = if vm_truthy {
        vm_s.as_ref().and_then(|v| names.vms.get(v)).cloned()
    } else {
        None
    };
    let raw_account_name = if acc_truthy {
        acc_s.as_ref().and_then(|a| names.accounts.get(a)).cloned()
    } else {
        None
    };
    let slot_dn = slot
        .and_then(|s| nonempty(s.display_name.as_deref()))
        .map(str::to_owned);
    let slot_email = slot
        .and_then(|s| nonempty(s.email.as_deref()))
        .map(str::to_owned);
    let vm_display_name = slot_dn.clone().or_else(|| {
        raw_vm_name
            .as_ref()
            .filter(|n| !n.is_empty() && !is_gemini_raw_id(n))
            .cloned()
    });
    let vm_email = slot_email.clone().or_else(|| {
        raw_account_name
            .as_ref()
            .filter(|n| !n.is_empty() && n.contains('@'))
            .cloned()
    });
    let vm_name = if vm_truthy {
        raw_vm_name
            .clone()
            .or_else(|| slot_dn.clone())
            .or_else(|| vm_code.clone())
            .or_else(|| vm_s.clone())
    } else {
        slot_dn.clone().or_else(|| vm_code.clone())
    };
    let provider_name = if acc_truthy {
        if let Some(n) = raw_account_name.as_ref().filter(|n| !n.is_empty()) {
            Some(n.clone())
        } else if let Some(e) = &slot_email {
            Some(e.clone())
        } else if acc_s.as_deref().is_some_and(is_gemini_raw_id)
            && (slot_dn.is_some() || vm_code.is_some())
        {
            slot_dn.clone().or_else(|| vm_code.clone())
        } else {
            acc_s.clone()
        }
    } else {
        slot_email.clone()
    };
    let s = |v: Option<String>| v.map(Value::String).unwrap_or(Value::Null);
    SlotView {
        display_vm_code: s(slot
            .filter(|i| i.active && Some(&i.raw_id) == vm_s.as_ref())
            .and_then(|i| vm2_slot::slot_code::display_slot_number(&i.raw_id, &i.provider))
            .map(|(code, _)| code)),
        vm_code: s(vm_code),
        vm_email: s(vm_email),
        vm_display_name: s(vm_display_name),
        vm_name: s(vm_name),
        provider_name: s(provider_name),
    }
}

fn cache_ttl_applied(row: &Value) -> Value {
    let short = num(row.get("cache_creation_5m_tokens"));
    let long = num(row.get("cache_creation_1h_tokens"));
    if short > 0.0 && long > 0.0 {
        return json!("mixed");
    }
    if long > 0.0 {
        return json!("1h");
    }
    if short > 0.0 {
        return json!("5m");
    }
    Value::Null
}

fn cost_breakdown(row: &Value) -> Value {
    let keys = [
        "input_cost",
        "output_cost",
        "cache_read_cost",
        "cache_creation_cost",
        "total_cost",
    ];
    let snapshot = row["image_billing_snapshot"].as_object();
    if snapshot.is_none() && keys.iter().all(|k| row.get(*k).is_none_or(Value::is_null)) {
        return Value::Null;
    }
    let mut result = json!({
        "input": nullable_num(row.get("input_cost")),
        "output": nullable_num(row.get("output_cost")),
        "cacheRead": nullable_num(row.get("cache_read_cost")),
        "cacheCreation": nullable_num(row.get("cache_creation_cost")),
        "baseTotal": nullable_num(row.get("total_cost")),
        "groupMultiplier": nullable_num(row.get("rate_multiplier")),
        "pricingModel": or_null(row, "pricing_model"),
    });
    if let Some(snapshot) = snapshot {
        let mut fields = serde_json::Map::new();
        for name in [
            "v",
            "locked",
            "key_mode",
            "mode",
            "operation",
            "model",
            "requested_n",
            "delivered_images",
            "billed_units",
            "charged_requests",
            "unit_price_usd",
            "price_source",
            "price_version",
            "rate_multiplier",
            "usage_present",
            "delivery",
            "outcome",
            "base_usd",
            "actual_usd",
            "size",
            "quality",
            "resolution",
            "reference_count",
        ] {
            if let Some(v) = snapshot
                .get(name)
                .filter(|v| !v.is_object() && !v.is_array())
            {
                fields.insert(name.to_owned(), v.clone());
            }
        }
        if let Some(usage) = row["image_usage"]
            .as_str()
            .and_then(|s| serde_json::from_str::<Value>(s).ok())
            .or_else(|| row["image_usage"].as_object().cloned().map(Value::Object))
        {
            let mut counts = serde_json::Map::new();
            for key in [
                "input",
                "image_input",
                "cached",
                "cached_image",
                "output",
                "image_output",
                "thoughts",
            ] {
                if let Some(n) = usage[key].as_u64() {
                    counts.insert(key.into(), json!(n));
                }
            }
            fields.insert("usage".into(), Value::Object(counts));
        }
        result["imageBilling"] = Value::Object(fields);
    }
    result
}

pub fn effective_model_mismatch(row: &Value) -> Value {
    let Some(mm) = row.get("model_mismatch").filter(|v| !v.is_null()) else {
        return Value::Null;
    };
    let stored = to_number(mm);
    if stored != 1.0 {
        return number_value(stored);
    }
    let requested = id_str(row.get("requested_model")).or_else(|| id_str(row.get("model")));
    let upstream = id_str(row.get("upstream_model"));
    if let (Some(r), Some(u)) = (requested, upstream) {
        if vm2_store::usage_logs_view::model_mismatch(&r, &u) == Some(0) {
            return json!(0);
        }
    }
    number_value(stored)
}

fn special_settings(row: &Value) -> Value {
    let mut out: Vec<Value> = Vec::new();
    let s = |k: &str| row.get(k).and_then(Value::as_str);
    if row.get("stream").is_some_and(truthy) {
        out.push(json!({ "key": "stream", "label": "流式" }));
    }
    if row.get("has_tools").is_some_and(truthy) {
        out.push(json!({ "key": "tools", "label": "工具调用" }));
    }
    if s("log_mode") == Some("debug") {
        out.push(json!({ "key": "debug", "label": "调试采样" }));
    }
    if effective_model_mismatch(row) == json!(1) {
        let v = format!(
            "{} → {}",
            row.get("requested_model")
                .map(js_template)
                .unwrap_or_else(|| "undefined".into()),
            row.get("upstream_model")
                .map(js_template)
                .unwrap_or_else(|| "undefined".into())
        );
        out.push(json!({ "key": "mismatch", "label": "模型重定向", "value": v }));
    }
    if s("speed") == Some("fast") {
        out.push(json!({ "key": "fast", "label": "Fast 模式", "value": row["speed"] }));
    }
    match s("service_tier") {
        Some("priority") => {
            out.push(json!({ "key": "priority", "label": "Priority", "value": "priority" }))
        }
        Some("ultrafast") => {
            out.push(json!({ "key": "ultrafast", "label": "Ultrafast", "value": "ultrafast" }))
        }
        _ => {}
    }
    let error_details = parse_error_details(row.get("error_details"));
    let st_trace = error_details
        .get("service_tier_trace")
        .and_then(Value::as_object);
    let trace_outbound = st_trace
        .and_then(|t| t.get("outbound"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|v| !v.is_empty());
    let trace_policy = st_trace
        .and_then(|t| t.get("policy"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|v| !v.is_empty());
    let trace_fallback_reason = st_trace
        .and_then(|t| t.get("fallback_reason"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|v| !v.is_empty());
    let upstream_echo = s("upstream_service_tier");
    let outbound_is_priority = matches!(trace_outbound, Some("priority" | "fast"))
        || matches!(s("service_tier"), Some("priority" | "fast" | "ultrafast"));
    if let Some(policy) = trace_policy {
        match policy {
            "force_fast" => out.push(json!({
                "key": "pool_service_tier_policy",
                "label": "池策略: 强制 Fast",
                "value": "force_fast"
            })),
            "force_standard" => out.push(json!({
                "key": "pool_service_tier_policy",
                "label": "池策略: 强制 Standard",
                "value": "force_standard"
            })),
            _ => {}
        }
    }
    if let Some(reason) = trace_fallback_reason {
        let label = match reason {
            "model_unsupported" => "模型不支持 Fast，已回退标准档",
            "endpoint_unsupported" => "端点不支持 Fast，已回退标准档",
            "account_unsupported" => "账号不支持 Fast，已回退标准档",
            _ => "不支持 Fast，已回退标准档",
        };
        out.push(json!({
            "key": "service_tier_fallback",
            "label": label,
            "value": reason
        }));
    }
    if outbound_is_priority {
        if let Some(up) = upstream_echo {
            let up_lower = up.to_ascii_lowercase();
            let val = if up_lower == "default" || up_lower == "standard" {
                format!("{up}（上游回显回落）")
            } else {
                up.to_owned()
            };
            out.push(json!({
                "key": "upstream_service_tier",
                "label": "上游档位回显",
                "value": val
            }));
        } else if st_trace.is_some() {
            out.push(json!({
                "key": "upstream_service_tier",
                "label": "上游档位回显",
                "value": "未知"
            }));
        }
    }
    if row
        .get("long_context")
        .is_some_and(|v| v.as_f64() == Some(1.0))
    {
        out.push(json!({ "key": "context1m", "label": "1M 上下文" }));
    }
    if error_details.get("codex_degraded") == Some(&Value::Bool(true)) {
        let mut item = Map::new();
        item.insert("key".into(), json!("codex_degraded"));
        item.insert("label".into(), json!("模型降级"));
        if let Some(detail) = error_details
            .get("codex_degraded_detail")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            item.insert("value".into(), json!(detail));
        }
        out.push(Value::Object(item));
    }
    if row.get("via").is_some_and(truthy) && s("via") != Some(DEFAULT_VIA) {
        out.push(json!({ "key": "via", "label": "路由", "value": row["via"] }));
    }
    Value::Array(out)
}

fn js_template(v: &Value) -> String {
    to_js_string(v)
}

fn blocked_by(row: &Value) -> Value {
    let st = row.get("final_state").and_then(Value::as_str).unwrap_or("");
    let mapped = match st {
        "distill_blocked" => Some("distill"),
        "refusal_guard" | "refusal_similar" | "refusal_device" | "refusal_session" => {
            Some("refusal_guard")
        }
        "policy_blocked" => Some("policy"),
        "policy_review_incomplete" => Some("review_incomplete"),
        _ => None,
    };
    if let Some(m) = mapped {
        return json!(m);
    }
    if row.get("error_class").and_then(Value::as_str) == Some("distill") {
        return json!("distill");
    }
    Value::Null
}

pub fn parse_error_details(v: Option<&Value>) -> Value {
    match v {
        None | Some(Value::Null) => Value::Null,
        Some(Value::String(s)) if s.is_empty() => Value::Null,
        Some(Value::Object(o)) => Value::Object(o.clone()),
        Some(v) => match serde_json::from_str::<Value>(&to_js_string(v)) {
            Ok(Value::Object(o)) => Value::Object(o),
            _ => Value::Null,
        },
    }
}

fn normalize_tool_continuations_items(raw: &[Value]) -> Vec<Value> {
    let trimmed_str = |v: Option<&Value>| -> Value {
        match v.and_then(Value::as_str).map(js_trim) {
            Some(t) if !t.is_empty() => json!(t),
            _ => Value::Null,
        }
    };
    let mut out = Vec::new();
    for item in raw {
        let Some(obj) = item.as_object() else {
            continue;
        };
        let tools: Vec<Value> = match obj.get("tools").and_then(Value::as_array) {
            Some(list) => list
                .iter()
                .map(|t| t.as_str().map(js_trim).unwrap_or("").to_owned())
                .filter(|t| !t.is_empty())
                .map(Value::String)
                .collect(),
            None => Vec::new(),
        };
        out.push(json!({
            "requestId": trimmed_str(obj.get("request_id")),
            "ts": iso_or_null(obj.get("ts")),
            "durationMs": nullable_num(obj.get("duration_ms")),
            "conversationId": trimmed_str(obj.get("conversation_id")),
            "tools": tools,
        }));
    }
    out
}

pub fn parse_tool_continuations_array(continuations_json: &str) -> Vec<Value> {
    if continuations_json.is_empty() {
        return Vec::new();
    }
    let Ok(Value::Array(raw)) = serde_json::from_str::<Value>(continuations_json) else {
        return Vec::new();
    };
    normalize_tool_continuations_items(&raw)
}

pub fn parse_tool_continuations(record_json: &str) -> Vec<Value> {
    if record_json.is_empty() {
        return Vec::new();
    }
    let Ok(rec) = serde_json::from_str::<Value>(record_json) else {
        return Vec::new();
    };
    let Some(raw) = rec
        .get("hop_meta")
        .and_then(|h| h.get("tool_continuations"))
        .and_then(Value::as_array)
    else {
        return Vec::new();
    };
    normalize_tool_continuations_items(raw)
}

pub async fn load_tool_continuations(store: &Store, rows: &[Value]) -> HashMap<String, Vec<Value>> {
    let mut map = HashMap::new();
    let ids = uniq_ids(
        rows.iter()
            .filter(|r| {
                r.get("request_id").is_some_and(truthy)
                    && r.get("via").and_then(Value::as_str) == Some("craggemini")
            })
            .map(|r| r.get("request_id")),
    );
    if ids.is_empty() {
        return map;
    }
    let Ok(c) = store.db().heavy().await else {
        return map;
    };
    const EXTRACT_SQL: &str = "SELECT request_id, \
        CASE WHEN pg_input_is_valid(record_json, 'jsonb') \
             THEN (record_json::jsonb #> '{hop_meta,tool_continuations}')::text \
             ELSE NULL END AS continuations_json, \
        CASE WHEN NOT pg_input_is_valid(record_json, 'jsonb') \
             THEN record_json END AS unparsed_record \
        FROM request_log_debug \
        WHERE request_id = ANY($1::text[]) \
          AND strpos(record_json, $2) > 0";
    match c
        .query(EXTRACT_SQL, &[&ids, &TOOL_CONTINUATIONS_LIKE])
        .await
    {
        Ok(res) => {
            for r in res {
                let id: Option<String> = r.try_get("request_id").ok().flatten();
                let cont: Option<String> = r.try_get("continuations_json").ok().flatten();
                // `jsonb` rejects `\u0000` and lone surrogates that serde_json accepts.
                let list = match r.try_get::<_, Option<String>>("unparsed_record") {
                    Ok(Some(rec)) => parse_tool_continuations(&rec),
                    _ => parse_tool_continuations_array(cont.as_deref().unwrap_or("")),
                };
                if !list.is_empty() {
                    map.insert(id.unwrap_or_else(|| "null".into()), list);
                }
            }
            return map;
        }
        Err(err) if err.code() == Some(&tokio_postgres::error::SqlState::UNDEFINED_FUNCTION) => {
            // PostgreSQL < 16 lacks `pg_input_is_valid`; fall back to client-side JSON parsing.
        }
        Err(_) => return map,
    }
    let Ok(res) = c
        .query(
            "SELECT request_id, record_json FROM request_log_debug WHERE request_id = ANY($1::text[]) AND strpos(record_json, $2) > 0",
            &[&ids, &TOOL_CONTINUATIONS_LIKE],
        )
        .await
    else {
        return map;
    };
    for r in res {
        let id: Option<String> = r.try_get("request_id").ok().flatten();
        let rec: Option<String> = r.try_get("record_json").ok().flatten();
        let list = parse_tool_continuations(rec.as_deref().unwrap_or(""));
        if !list.is_empty() {
            map.insert(id.unwrap_or_else(|| "null".into()), list);
        }
    }
    map
}

fn usage_input_total(u: &Value) -> Option<f64> {
    let o = u.as_object()?;
    let present = |k: &str| o.get(k).filter(|v| !v.is_null());
    let details = present("input_tokens_details")
        .filter(|v| truthy(v))
        .or_else(|| present("prompt_tokens_details").filter(|v| truthy(v)));
    let dget = |k: &str| details.and_then(|d| d.get(k)).filter(|v| !v.is_null());
    let input = present("input_tokens")
        .or_else(|| present("tokens_in"))
        .or_else(|| present("prompt_tokens"));
    let cache_read = present("cache_read_tokens")
        .or_else(|| present("cache_read_input_tokens"))
        .or_else(|| dget("cached_tokens"));
    let cache_write = present("cache_creation_tokens")
        .or_else(|| present("cache_creation_input_tokens"))
        .or_else(|| dget("cache_creation_tokens"))
        .or_else(|| dget("cache_write_tokens"));
    let pos = |v: Option<&Value>| {
        let n = v.map(to_number).unwrap_or(f64::NAN);
        if n.is_nan() { 0.0 } else { n.max(0.0) }
    };
    let total = pos(input) + pos(cache_read) + pos(cache_write);
    (total > 0.0).then_some(total)
}

pub fn raw_attempt_input_tokens(attempts: &[&Value]) -> Option<f64> {
    let mut chosen: Option<&Value> = None;
    for a in attempts.iter().rev() {
        if !a.get("usage_json").is_some_and(truthy) {
            continue;
        }
        if a.get("downstream_committed").is_some_and(truthy) {
            chosen = Some(a);
            break;
        }
        if chosen.is_none() {
            chosen = Some(a);
        }
    }
    let raw = chosen?.get("usage_json")?;
    let parsed: Value = match raw {
        Value::String(s) => serde_json::from_str(s).ok()?,
        v => v.clone(),
    };
    usage_input_total(&parsed)
}

pub fn attempt_within_row(attempt: &Value, row: &Value) -> bool {
    let started = attempt
        .get("started_at")
        .map(to_js_string)
        .and_then(|s| parse_date_ms(&s));
    let finished = row
        .get("created_at")
        .map(to_js_string)
        .and_then(|s| parse_date_ms(&s));
    let (Some(started), Some(finished)) = (started, finished) else {
        return false;
    };
    let (started, finished) = (started as f64, finished as f64);
    if started > finished + ATTEMPT_CLOCK_SLACK_MS {
        return false;
    }
    let dur = row.get("duration_ms").filter(|v| !v.is_null());
    let Some(dur) = dur else { return true };
    let d = to_number(dur);
    if !d.is_finite() {
        return true;
    }
    started >= finished - d - ATTEMPT_CLOCK_SLACK_MS
}

pub fn to_provider_chain_item(r: &Value, names: &Names) -> Value {
    let error_details = parse_error_details(r.get("error_details_json"));
    let sv = resolve_log_slot_at(
        r.get("vm_id"),
        r.get("account_id"),
        names,
        r.get("started_at"),
    );
    let upstream_type = match r.get("upstream_type") {
        Some(v) if !v.is_null() => v.clone(),
        _ => error_details
            .get("upstream_type")
            .cloned()
            .unwrap_or(Value::Null),
    };
    json!({
        "attemptNumber": number_value(num(r.get("attempt_no"))),
        "vmId": or_null(r, "vm_id"),
        "vmName": sv.vm_name,
        "vmCode": sv.vm_code,
        "displayVmCode": sv.display_vm_code,
        "vmEmail": sv.vm_email,
        "vmDisplayName": sv.vm_display_name,
        "accountId": or_null(r, "account_id"),
        "providerName": sv.provider_name,
        "model": or_null(r, "model"),
        "selectionReason": or_null(r, "selection_reason"),
        "upstreamStatus": nullable_num(r.get("upstream_status")),
        "errorScope": or_null(r, "error_scope"),
        "errorCode": or_null(r, "error_code"),
        "upstreamType": upstream_type,
        "errorDetails": error_details,
        "terminalState": or_null(r, "terminal_state"),
        "action": or_null(r, "action"),
        "downstreamCommitted": r.get("downstream_committed").is_some_and(truthy),
        "hopRequestId": or_null(r, "hop_request_id"),
        "providerRunId": or_null(r, "provider_run_id"),
        "providerTurnId": or_null(r, "provider_turn_id"),
        "providerAttemptId": nullable_num(r.get("provider_attempt_id")),
        "providerRequestId": or_null(r, "provider_request_id"),
        "waitMs": nullable_num(r.get("wait_ms")),
        "queueWaitMs": nullable_num(r.get("queue_wait_ms")),
        "schedulingMs": nullable_num(r.get("scheduling_ms")),
        "ttftMs": nullable_num(r.get("ttft_ms")),
        "latencyMs": nullable_num(r.get("latency_ms")),
        "startedAt": or_null(r, "started_at"),
        "completedAt": or_null(r, "completed_at"),
    })
}

fn extract_cooldown_meta(row: &Value, error_details: &Value, raw_attempts: &[&Value]) -> Value {
    let str_field = |obj: &Value, key: &str| -> Option<String> {
        obj.get(key)
            .and_then(Value::as_str)
            .map(js_trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
    };
    let pos_u64 = |v: Option<&Value>| -> Option<u64> {
        let v = v?;
        if let Some(n) = v.as_u64() {
            return (n > 0).then_some(n);
        }
        let f = to_number(v);
        if f.is_finite() && f > 0.0 {
            Some(f.round() as u64)
        } else {
            None
        }
    };
    let parse_until_ms = |v: Option<&Value>| -> Option<i64> {
        let v = v?;
        match v {
            Value::String(s) if !js_trim(s).is_empty() => parse_date_ms(js_trim(s)).or_else(|| {
                let f = to_number(v);
                (f.is_finite() && f > 0.0).then_some(f.trunc() as i64)
            }),
            Value::Number(_) => {
                let f = to_number(v);
                (f.is_finite() && f > 0.0).then_some(f.trunc() as i64)
            }
            _ => None,
        }
    };
    let has_cooldown_signal = |details: &Value| -> bool {
        str_field(details, "cooldown_source").is_some()
            || str_field(details, "error_scope").as_deref() == Some("principal_cooldown")
    };

    let matched_attempt = raw_attempts.iter().rev().find_map(|attempt| {
        let details = parse_error_details(attempt.get("error_details_json"));
        has_cooldown_signal(&details).then_some((*attempt, details))
    });
    let row_has_signal = has_cooldown_signal(error_details);
    if !row_has_signal && matched_attempt.is_none() {
        return Value::Null;
    }

    let attempt_details = matched_attempt.as_ref().map(|(_, d)| d);
    let pick_str = |key: &str| -> Option<String> {
        str_field(error_details, key).or_else(|| attempt_details.and_then(|d| str_field(d, key)))
    };
    let scope = pick_str("error_scope");
    let source = pick_str("cooldown_source").or_else(|| {
        (scope.as_deref() == Some("principal_cooldown")).then(|| "principal_cooldown".to_owned())
    });
    let Some(source) = source else {
        return Value::Null;
    };

    let remaining_sec = pos_u64(error_details.get("cooldown_remaining_sec"))
        .or_else(|| attempt_details.and_then(|d| pos_u64(d.get("cooldown_remaining_sec"))))
        .or_else(|| pos_u64(error_details.get("retry_after_sec")))
        .or_else(|| attempt_details.and_then(|d| pos_u64(d.get("retry_after_sec"))));

    let explicit_until_ms = parse_until_ms(error_details.get("cooldown_until"))
        .or_else(|| parse_until_ms(error_details.get("cooldown_until_ms")))
        .or_else(|| attempt_details.and_then(|d| parse_until_ms(d.get("cooldown_until"))))
        .or_else(|| attempt_details.and_then(|d| parse_until_ms(d.get("cooldown_until_ms"))))
        .or_else(|| {
            matched_attempt
                .as_ref()
                .and_then(|(a, _)| parse_until_ms(a.get("cooldown_until")))
        });

    let (until, until_estimated) = if let Some(ms) = explicit_until_ms {
        (Value::String(iso_from_ms(ms)), false)
    } else if let Some(sec) = remaining_sec {
        let base_ms = matched_attempt
            .as_ref()
            .and_then(|(a, _)| {
                a.get("completed_at")
                    .or_else(|| a.get("started_at"))
                    .and_then(Value::as_str)
                    .and_then(parse_date_ms)
            })
            .or_else(|| {
                row.get("created_at")
                    .and_then(Value::as_str)
                    .and_then(parse_date_ms)
            });
        match base_ms {
            Some(base) => (
                Value::String(iso_from_ms(
                    base.saturating_add((sec as i64).saturating_mul(1000)),
                )),
                true,
            ),
            None => (Value::Null, false),
        }
    } else {
        (Value::Null, false)
    };

    let attempt_number = matched_attempt
        .as_ref()
        .map(|(a, _)| number_value(num(a.get("attempt_no"))))
        .unwrap_or(Value::Null);
    let status_ok = row
        .get("status")
        .map(to_number)
        .is_some_and(|s| s.is_finite() && (200.0..400.0).contains(&s));
    let attempt_switched = matched_attempt
        .as_ref()
        .and_then(|(a, _)| a.get("action").and_then(Value::as_str))
        == Some("switch");
    let switched = status_ok || attempt_switched;

    json!({
        "source": source,
        "scope": scope.map(Value::String).unwrap_or(Value::Null),
        "remainingSec": remaining_sec.map(Value::from).unwrap_or(Value::Null),
        "until": until,
        "untilEstimated": until_estimated,
        "attemptNumber": attempt_number,
        "switched": switched,
    })
}

pub fn to_usage_log_row(
    row: &Value,
    names: &Names,
    chain: Vec<Value>,
    tool_continuations: &[Value],
    raw_attempts: &[&Value],
) -> Value {
    let account_id = truthy_or_null(row, "final_account_id");
    let account_id = if account_id.is_null() {
        truthy_or_null(row, "account_id")
    } else {
        account_id
    };
    let input_tokens = num(row.get("input_tokens"));
    let output_tokens = num(row.get("output_tokens"));
    let cache_creation = nullable_num(row.get("cache_creation_tokens"));
    let cache_read = num(row.get("cache_read_tokens"));
    let billed = input_tokens + cache_creation.as_f64().unwrap_or(0.0) + cache_read;
    let from_live = nullable_num(row.get("actual_input_tokens"))
        .as_f64()
        .unwrap_or(0.0);
    let from_attempt = raw_attempt_input_tokens(raw_attempts).unwrap_or(0.0);
    let actual_input = billed.max(from_live).max(from_attempt);
    let blocked = blocked_by(row);
    let error_details = parse_error_details(row.get("error_details"));
    let sv = resolve_log_slot_at(
        row.get("vm_id"),
        Some(&account_id),
        names,
        row.get("created_at"),
    );
    let name_of = |k: &str, map: &HashMap<String, String>| -> Value {
        match row.get(k) {
            Some(v) if truthy(v) => map
                .get(&to_js_string(v))
                .map(|n| Value::String(n.clone()))
                .unwrap_or(Value::Null),
            _ => Value::Null,
        }
    };
    let log_mode = match row.get("log_mode").and_then(Value::as_str) {
        Some(m @ ("debug" | "normal")) => json!(m),
        _ => Value::Null,
    };
    let upstream_type = match row.get("upstream_type") {
        Some(v) if !v.is_null() => v.clone(),
        _ => error_details
            .get("upstream_type")
            .cloned()
            .unwrap_or(Value::Null),
    };
    let blocked_reason = if blocked.is_null() {
        Value::Null
    } else {
        let m = truthy_or_null(row, "error_message");
        if m.is_null() {
            truthy_or_null(row, "error_label")
        } else {
            m
        }
    };
    let context_1m = match row.get("long_context") {
        None | Some(Value::Null) => Value::Null,
        Some(v) => Value::Bool(v.as_f64() == Some(1.0)),
    };
    let mut o = Map::new();
    o.insert("id".into(), or_null(row, "id"));
    o.insert("requestId".into(), or_null(row, "request_id"));
    o.insert("createdAt".into(), or_null(row, "created_at"));
    o.insert("userId".into(), or_null(row, "user_id"));
    o.insert("userName".into(), name_of("user_id", &names.users));
    o.insert("keyId".into(), or_null(row, "api_key_id"));
    o.insert("keyName".into(), name_of("api_key_id", &names.keys));
    o.insert("sessionId".into(), or_null(row, "outbound_session_id"));
    o.insert(
        "clientSessionId".into(),
        client_session_id_of(row.get("session_id")),
    );
    o.insert("providerName".into(), sv.provider_name);
    o.insert("accountId".into(), account_id);
    o.insert("vmId".into(), or_null(row, "vm_id"));
    o.insert("vmName".into(), sv.vm_name);
    o.insert("vmCode".into(), sv.vm_code);
    o.insert("displayVmCode".into(), sv.display_vm_code);
    o.insert("vmEmail".into(), sv.vm_email);
    o.insert("vmDisplayName".into(), sv.vm_display_name);
    o.insert("model".into(), or_null(row, "model"));
    o.insert("originalModel".into(), or_null(row, "requested_model"));
    o.insert("actualResponseModel".into(), or_null(row, "upstream_model"));
    o.insert("modelMismatch".into(), effective_model_mismatch(row));
    o.insert("endpoint".into(), or_null(row, "path"));
    o.insert("protocol".into(), or_null(row, "protocol"));
    o.insert("method".into(), or_null(row, "method"));
    o.insert("statusCode".into(), nullable_num(row.get("status")));
    o.insert("logMode".into(), log_mode);
    o.insert("inputTokens".into(), number_value(input_tokens));
    o.insert("actualInputTokens".into(), number_value(actual_input));
    o.insert("outputTokens".into(), number_value(output_tokens));
    o.insert("cacheCreationInputTokens".into(), cache_creation);
    o.insert("cacheReadInputTokens".into(), number_value(cache_read));
    o.insert(
        "cacheCreation5mInputTokens".into(),
        number_value(num(row.get("cache_creation_5m_tokens"))),
    );
    o.insert(
        "cacheCreation1hInputTokens".into(),
        number_value(num(row.get("cache_creation_1h_tokens"))),
    );
    o.insert("cacheTtlApplied".into(), cache_ttl_applied(row));
    o.insert("totalTokens".into(), number_value(total_tokens(row)));
    o.insert("costUsd".into(), nullable_num(row.get("total_cost")));
    o.insert("actualCostUsd".into(), nullable_num(row.get("actual_cost")));
    o.insert(
        "groupCostMultiplier".into(),
        nullable_num(row.get("rate_multiplier")),
    );
    o.insert("costBreakdown".into(), cost_breakdown(row));
    o.insert("durationMs".into(), nullable_num(row.get("duration_ms")));
    o.insert("ttftMs".into(), nullable_num(row.get("first_token_ms")));
    o.insert("firstByteMs".into(), nullable_num(row.get("first_byte_ms")));
    o.insert(
        "generationMs".into(),
        nullable_num(row.get("generation_ms")),
    );
    o.insert("stopReason".into(), or_null(row, "stop_reason"));
    o.insert(
        "attemptCount".into(),
        nullable_num(row.get("attempt_count")),
    );
    o.insert("finalState".into(), or_null(row, "final_state"));
    o.insert("via".into(), or_null(row, "via"));
    o.insert("stream".into(), bool_or_null(row, "stream"));
    o.insert("hasTools".into(), bool_or_null(row, "has_tools"));
    o.insert("serviceTier".into(), or_null(row, "service_tier"));
    o.insert(
        "upstreamServiceTier".into(),
        or_null(row, "upstream_service_tier"),
    );
    o.insert("speed".into(), or_null(row, "speed"));
    o.insert("context1mApplied".into(), context_1m);
    o.insert("reasoningEffort".into(), or_null(row, "reasoning_effort"));
    o.insert(
        "actualReasoningEffort".into(),
        or_null(row, "actual_reasoning_effort"),
    );
    o.insert("inboundDeviceId".into(), or_null(row, "inbound_device_id"));
    o.insert(
        "upstreamStatus".into(),
        nullable_num(row.get("upstream_status")),
    );
    o.insert(
        "upstream400Message".into(),
        or_null(row, "upstream_400_message"),
    );
    o.insert(
        "intercept".into(),
        parse_error_details(row.get("intercept")),
    );
    o.insert("jevState".into(), truthy_or_null(row, "jev_state"));
    o.insert("errorClass".into(), or_null(row, "error_class"));
    o.insert("errorLabel".into(), or_null(row, "error_label"));
    o.insert("errorOwner".into(), or_null(row, "error_owner"));
    o.insert("errorCode".into(), truthy_or_null(row, "error_code"));
    o.insert("errorMessage".into(), truthy_or_null(row, "error_message"));
    o.insert("upstreamType".into(), upstream_type);
    let codex_degradation = if error_details.get("codex_degraded") == Some(&Value::Bool(true)) {
        json!({
            "degraded": true,
            "reason": error_details.get("codex_degraded_reason").cloned().unwrap_or(Value::Null),
            "detail": error_details.get("codex_degraded_detail").cloned().unwrap_or(Value::Null),
            "model": error_details.get("codex_degraded_model").cloned().unwrap_or(Value::Null),
            "safetyBufferingEnabled": error_details.get("codex_safety_buffering_enabled").cloned().unwrap_or(Value::Null),
            "safetyBufferingFasterModel": error_details.get("codex_safety_buffering_faster_model").cloned().unwrap_or(Value::Null),
            "observedTopP": error_details.get("codex_observed_top_p").cloned().unwrap_or(Value::Null),
            "transport": error_details.get("codex_transport").cloned().unwrap_or(Value::Null),
        })
    } else {
        Value::Null
    };
    let service_tier_trace = error_details
        .get("service_tier_trace")
        .and_then(Value::as_object)
        .map(|t| {
            let outbound = t
                .get("outbound")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|v| !v.is_empty());
            let upstream = row
                .get("upstream_service_tier")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|v| !v.is_empty());
            let outbound_priority = outbound.is_some_and(|v| {
                v.eq_ignore_ascii_case("priority") || v.eq_ignore_ascii_case("fast")
            });
            let upstream_fallback = outbound_priority
                && upstream.is_some_and(|v| {
                    v.eq_ignore_ascii_case("default") || v.eq_ignore_ascii_case("standard")
                });
            json!({
                "policy": t.get("policy").cloned().unwrap_or(Value::Null),
                "client": t.get("client").cloned().unwrap_or(Value::Null),
                "outbound": t.get("outbound").cloned().unwrap_or(Value::Null),
                "upstream": upstream.map(Value::from).unwrap_or(Value::Null),
                "fallbackReason": t.get("fallback_reason").cloned().unwrap_or(Value::Null),
                "upstreamFallback": upstream_fallback,
                "upstreamUnknown": upstream.is_none(),
            })
        })
        .unwrap_or(Value::Null);
    o.insert("serviceTierTrace".into(), service_tier_trace);
    o.insert("codexDegradation".into(), codex_degradation);
    o.insert(
        "cooldown".into(),
        extract_cooldown_meta(row, &error_details, raw_attempts),
    );
    o.insert("errorDetails".into(), error_details);
    o.insert("blockedBy".into(), blocked);
    o.insert("auditOutcome".into(), Value::from(gate_outcome(row)));
    o.insert("blockedReason".into(), blocked_reason);
    o.insert("userAgent".into(), truthy_or_null(row, "user_agent"));
    o.insert("clientIp".into(), truthy_or_null(row, "ip_address"));
    o.insert(
        "apiKeyPresented".into(),
        truthy_or_null(row, "api_key_presented"),
    );
    o.insert("specialSettings".into(), special_settings(row));
    o.insert("providerChain".into(), Value::from(chain));
    if !tool_continuations.is_empty() {
        o.insert(
            "toolContinuations".into(),
            Value::Array(tool_continuations.to_vec()),
        );
    }
    Value::Object(o)
}

pub fn hydrate_with_names(
    rows: &[Value],
    attempts: &[Value],
    names: &Names,
    continuations: &HashMap<String, Vec<Value>>,
) -> Vec<Value> {
    let mut chains: HashMap<String, Vec<&Value>> = HashMap::new();
    for a in attempts {
        let key = a
            .get("request_id")
            .map(to_js_string)
            .unwrap_or_else(|| "undefined".into());
        chains.entry(key).or_default().push(a);
    }
    rows.iter()
        .map(|row| {
            let own: Vec<&Value> = match row.get("request_id").filter(|v| truthy(v)) {
                Some(id) => chains.get(&to_js_string(id)).cloned().unwrap_or_default(),
                None => Vec::new(),
            };
            let within: Vec<&Value> = own
                .into_iter()
                .filter(|a| attempt_within_row(a, row))
                .collect();
            let chain: Vec<Value> = within
                .iter()
                .map(|a| to_provider_chain_item(a, names))
                .collect();
            let merged: &[Value] = match row.get("request_id").filter(|v| truthy(v)) {
                Some(id) => continuations
                    .get(&to_js_string(id))
                    .map(Vec::as_slice)
                    .unwrap_or(&[]),
                None => &[],
            };
            to_usage_log_row(row, names, chain, merged, &within)
        })
        .collect()
}

pub fn page_name_ids(rows: &[Value], attempts: &[Value]) -> NameIds {
    let acc = |r: &Value| -> Option<Value> {
        match r.get("final_account_id") {
            Some(v) if truthy(v) => Some(v.clone()),
            _ => r.get("account_id").cloned(),
        }
    };
    let accounts: Vec<Option<Value>> = rows
        .iter()
        .map(acc)
        .chain(attempts.iter().map(|a| a.get("account_id").cloned()))
        .collect();
    NameIds {
        user_ids: uniq_ids(rows.iter().map(|r| r.get("user_id"))),
        key_ids: uniq_ids(rows.iter().map(|r| r.get("api_key_id"))),
        vm_ids: uniq_ids(
            rows.iter()
                .map(|r| r.get("vm_id"))
                .chain(attempts.iter().map(|a| a.get("vm_id"))),
        ),
        account_ids: uniq_ids(accounts.iter().map(|v| v.as_ref())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn display_slot_log_preserves_recorded_code_and_skips_unknown_generations() {
        let mut names = Names::default();
        names.slots.insert(
            "vm-70".into(),
            SlotIdentity {
                slot_id: "vm-70".into(),
                raw_id: "vm-70".into(),
                provider: "anthropic".into(),
                slot_seq: 19,
                slot_code: "vm-a-19".into(),
                active: true,
                email: None,
                display_name: None,
                created_at: "2026-12-21T00:00:00Z".into(),
                updated_at: "2026-12-21T00:00:00Z".into(),
            },
        );
        let options =
            crate::handlers::usage_logs::build_vm_filter_options(&["vm-70".into()], &names);
        assert_eq!(options[0]["code"], "vm-a-19");
        assert_eq!(options[0]["displayCode"], "vm-a-70");
        let old = to_provider_chain_item(
            &json!({"vm_id":"vm-70","started_at":"2026-12-20T00:00:00Z"}),
            &names,
        );
        assert!(old["displayVmCode"].is_null());
        assert_eq!(old["vmId"], "vm-70");
        assert_eq!(old["vmCode"], "vm-a-19");
        names.vm_created.insert(
            "vm-70".into(),
            parse_date_ms("2026-12-23T00:00:00Z").unwrap(),
        );
        names.vms.insert("vm-70".into(), "new tenant".into());
        names.accounts.insert("vm-70".into(), "new account".into());
        names
            .accounts
            .insert("other".into(), "separate account".into());
        let before = to_provider_chain_item(
            &json!({"vm_id":"vm-70","account_id":"vm-70","started_at":"2026-12-22T00:00:00Z"}),
            &names,
        );
        assert!(before["vmCode"].is_null());
        assert_eq!(before["vmName"], "vm-70");
        assert_eq!(before["providerName"], "vm-70");
        let independent = to_provider_chain_item(
            &json!({"vm_id":"vm-70","account_id":"other","started_at":"2026-12-22T00:00:00Z"}),
            &names,
        );
        assert_eq!(independent["providerName"], "separate account");
        assert_eq!(independent["vmName"], "vm-70");
        let after = to_provider_chain_item(
            &json!({"vm_id":"vm-70","started_at":"2026-12-24T00:00:00Z"}),
            &names,
        );
        assert_eq!(after["vmCode"], "vm-a-19");
        assert_eq!(after["displayVmCode"], "vm-a-70");
    }

    #[test]
    fn to_usage_log_row_projects_codex_degradation_and_special_setting() {
        let row = json!({
            "id": "log_deg_1",
            "request_id": "req_deg_1",
            "created_at": "2026-12-20T00:00:00.000Z",
            "status": 200,
            "model": "gpt-6.3-astra",
            "requested_model": "gpt-6.3-astra",
            "upstream_model": "gpt-6.3-astra",
            "error_details": json!({
                "codex_degraded": true,
                "codex_degraded_reason": "safety_buffering_absent_and_top_p_098",
                "codex_degraded_detail": "HTTP 响应缺少 x-codex-safety-buffering-enabled 且 top_p=0.98",
                "codex_degraded_model": "gpt-6.3-astra",
                "codex_safety_buffering_enabled": null,
                "codex_observed_top_p": 0.98,
                "codex_transport": "http-sse"
            }).to_string(),
        });
        let hydrated = to_usage_log_row(&row, &Names::default(), Vec::new(), &[], &[]);
        assert_eq!(hydrated["codexDegradation"]["degraded"], true);
        assert_eq!(hydrated["codexDegradation"]["observedTopP"], 0.98);
        assert_eq!(hydrated["codexDegradation"]["transport"], "http-sse");
        let settings = hydrated["specialSettings"].as_array().unwrap();
        assert!(
            settings
                .iter()
                .any(|s| s["key"] == "codex_degraded" && s["label"] == "模型降级"),
            "specialSettings must include codex_degraded badge: {settings:?}"
        );
    }

    #[test]
    fn parse_tool_continuations_array_matches_record_json_and_handles_invalid_inputs() {
        let array_val = json!([
            {
                "request_id": "  req-1  ",
                "ts": "2026-12-22T00:00:00Z",
                "duration_ms": 120,
                "conversation_id": " conv-1 ",
                "tools": [" read_file ", "", "  ", "bash"]
            },
            "not-an-object",
            {
                "request_id": "",
                "ts": null,
                "duration_ms": null,
                "conversation_id": "",
                "tools": "invalid"
            }
        ]);
        let record_val = json!({
            "hop_meta": {
                "tool_continuations": array_val
            },
            "giant_blob": "x".repeat(4096)
        });
        let from_record = parse_tool_continuations(&record_val.to_string());
        let from_array = parse_tool_continuations_array(&array_val.to_string());
        assert_eq!(from_array, from_record);
        assert_eq!(from_array.len(), 2);
        assert_eq!(from_array[0]["requestId"], "req-1");
        assert_eq!(from_array[0]["conversationId"], "conv-1");
        assert_eq!(from_array[0]["durationMs"], 120);
        assert_eq!(from_array[0]["tools"], json!(["read_file", "bash"]));
        assert_eq!(from_array[1]["requestId"], Value::Null);
        assert_eq!(from_array[1]["tools"], json!([]));

        assert!(parse_tool_continuations_array("").is_empty());
        assert!(parse_tool_continuations_array("{not-json").is_empty());
        assert!(parse_tool_continuations_array("{\"a\":1}").is_empty());
        assert!(parse_tool_continuations_array("null").is_empty());
    }

    #[test]
    fn to_usage_log_row_projects_cooldown_from_historical_attempt_without_usage_error_details() {
        let row = json!({
            "id": "log_cd_1",
            "request_id": "req_cd_1",
            "created_at": "2026-12-23T10:00:00.000Z",
            "status": 429,
            "error_code": "rate_limit_error",
            "error_message": "principal upstream rate limit active; retry after 577s",
        });
        let attempt = json!({
            "request_id": "req_cd_1",
            "attempt_no": 1,
            "upstream_status": 429,
            "error_scope": "upstream",
            "action": "stop",
            "completed_at": "2026-12-23T10:00:00.000Z",
            "error_details_json": json!({
                "error_scope": "principal_cooldown",
                "cooldown_source": "crag_local_gate",
                "cooldown_remaining_sec": 577,
            }).to_string(),
        });
        let hydrated = to_usage_log_row(&row, &Names::default(), Vec::new(), &[], &[&attempt]);
        assert_eq!(hydrated["cooldown"]["source"], "crag_local_gate");
        assert_eq!(hydrated["cooldown"]["scope"], "principal_cooldown");
        assert_eq!(hydrated["cooldown"]["remainingSec"], 577);
        assert_eq!(hydrated["cooldown"]["until"], "2026-12-23T10:09:37.000Z");
        assert_eq!(hydrated["cooldown"]["untilEstimated"], true);
        assert_eq!(hydrated["cooldown"]["attemptNumber"], 1);
        assert_eq!(hydrated["cooldown"]["switched"], false);
    }

    #[test]
    fn to_usage_log_row_projects_exact_cooldown_until_and_switched_failover() {
        let row = json!({
            "id": "log_cd_2",
            "request_id": "req_cd_2",
            "created_at": "2026-12-23T10:00:05.000Z",
            "status": 200,
        });
        let attempt_1 = json!({
            "request_id": "req_cd_2",
            "attempt_no": 1,
            "upstream_status": 429,
            "action": "switch",
            "completed_at": "2026-12-23T10:00:01.000Z",
            "cooldown_until": 1798020577000_i64,
            "error_details_json": json!({
                "error_scope": "principal_cooldown",
                "cooldown_source": "crag_local_gate",
                "cooldown_remaining_sec": 576,
            }).to_string(),
        });
        let attempt_2 = json!({
            "request_id": "req_cd_2",
            "attempt_no": 2,
            "upstream_status": 200,
            "action": "ok",
            "completed_at": "2026-12-23T10:00:05.000Z",
        });
        let hydrated = to_usage_log_row(
            &row,
            &Names::default(),
            Vec::new(),
            &[],
            &[&attempt_1, &attempt_2],
        );
        assert_eq!(hydrated["cooldown"]["source"], "crag_local_gate");
        assert_eq!(hydrated["cooldown"]["scope"], "principal_cooldown");
        assert_eq!(hydrated["cooldown"]["remainingSec"], 576);
        assert_eq!(hydrated["cooldown"]["until"], "2026-12-23T10:09:37.000Z");
        assert_eq!(hydrated["cooldown"]["untilEstimated"], false);
        assert_eq!(hydrated["cooldown"]["attemptNumber"], 1);
        assert_eq!(hydrated["cooldown"]["switched"], true);
    }

    #[test]
    fn to_usage_log_row_leaves_cooldown_null_for_plain_upstream_429() {
        let row = json!({
            "id": "log_429_plain",
            "request_id": "req_429_plain",
            "created_at": "2026-12-23T10:00:00.000Z",
            "status": 429,
            "error_code": "rate_limit_error",
        });
        let attempt = json!({
            "request_id": "req_429_plain",
            "attempt_no": 1,
            "upstream_status": 429,
            "error_scope": "upstream",
            "action": "stop",
            "error_details_json": json!({
                "upstream_status": 429,
                "upstream_type": "rate_limit_error",
            }).to_string(),
        });
        let hydrated = to_usage_log_row(&row, &Names::default(), Vec::new(), &[], &[&attempt]);
        assert!(hydrated["cooldown"].is_null());
    }

    #[test]
    fn to_usage_log_row_projects_service_tier_trace_and_upstream_fallback() {
        let row = json!({
            "id": "log_st_1",
            "request_id": "req_st_1",
            "created_at": "2027-01-01T10:00:00.000Z",
            "status": 200,
            "service_tier": "standard",
            "upstream_service_tier": "default",
            "error_details": json!({
                "service_tier_trace": {
                    "policy": "force_fast",
                    "outbound": "priority"
                }
            }).to_string(),
        });
        let hydrated = to_usage_log_row(&row, &Names::default(), Vec::new(), &[], &[]);
        assert_eq!(hydrated["serviceTierTrace"]["policy"], "force_fast");
        assert!(hydrated["serviceTierTrace"]["client"].is_null());
        assert_eq!(hydrated["serviceTierTrace"]["outbound"], "priority");
        assert_eq!(hydrated["serviceTierTrace"]["upstream"], "default");
        assert_eq!(hydrated["serviceTierTrace"]["upstreamFallback"], true);
        assert_eq!(hydrated["serviceTierTrace"]["upstreamUnknown"], false);
        let settings = hydrated["specialSettings"].as_array().unwrap();
        assert!(
            settings
                .iter()
                .any(|s| s["key"] == "pool_service_tier_policy")
        );
        assert!(settings.iter().any(
            |s| s["key"] == "upstream_service_tier" && s["value"] == "default（上游回显回落）"
        ));

        let unknown_echo_row = json!({
            "id": "log_st_2",
            "request_id": "req_st_2",
            "created_at": "2027-01-01T10:00:01.000Z",
            "status": 200,
            "service_tier": "fast",
            "error_details": json!({
                "service_tier_trace": {
                    "policy": "force_fast",
                    "client": "default",
                    "outbound": "priority"
                }
            }).to_string(),
        });
        let hydrated2 =
            to_usage_log_row(&unknown_echo_row, &Names::default(), Vec::new(), &[], &[]);
        assert_eq!(hydrated2["serviceTierTrace"]["upstreamUnknown"], true);
        assert_eq!(hydrated2["serviceTierTrace"]["upstreamFallback"], false);
        assert!(
            hydrated2["specialSettings"]
                .as_array()
                .unwrap()
                .iter()
                .any(|s| s["key"] == "upstream_service_tier" && s["value"] == "未知")
        );
    }
}
