//! PANELWB (PRODV A12 / A5): the public lifecycle row shape of credential-lifecycle-tracker.mjs.
//!
//! - [`format_lifecycle_summary`] = `formatLifecycleSummary(row, nowMs)` (credential-lifecycle-tracker.mjs:200):
//!   the list rows of `GET /api/panel/credentials/lifecycles` (`overlayLifecyclesList` maps every row through
//!   it) and the per-slot `credential_lifecycle` of the slot list (`prefetchSlotLifecycleSummariesAsync`).
//! - [`with_slot_name`] = `withSlotName(row)` (:744): `slot_name` from the slot registry's `display_name`.
//!
//! Golden: `tests/panelwb_golden.rs` against Node's exported `formatLifecycleSummary`
//! (`tests/golden/gen/panelwb_lifecycle.mjs`, synthetic rows).

use super::js;
use serde_json::{Map, Value};

/// `cleanStr(val)`: `null`/`undefined` → null; `String(val).trim()` or null when empty.
fn clean_str(v: Option<&Value>) -> Value {
    match v {
        None | Some(Value::Null) => Value::Null,
        Some(x) => {
            let s = js::string(Some(x));
            let t = js::trim(&s);
            if t.is_empty() {
                Value::Null
            } else {
                Value::String(t.to_owned())
            }
        }
    }
}

/// `nonNegInt(val)`.
fn non_neg_int(v: Option<&Value>) -> f64 {
    let n = js::number(v);
    if !n.is_finite() || n <= 0.0 {
        return 0.0;
    }
    n.floor()
}

/// `nonNegNum(val)`.
fn non_neg_num(v: Option<&Value>) -> f64 {
    let n = js::number(v);
    if !n.is_finite() || n <= 0.0 {
        return 0.0;
    }
    n
}

/// `parseMs(iso)`: falsy → null; `Date.parse(String(iso))`.
fn parse_ms(v: Option<&Value>) -> Option<f64> {
    if !js::truthy(v) {
        return None;
    }
    js::date_parse(&js::string(v)).filter(|n| n.is_finite())
}

/// `formatLifecycleSummary(row, nowMs)`; `None` for a row without `lifecycle_id` (Node `null`).
pub fn format_lifecycle_summary(row: &Value, now_ms: f64) -> Option<Value> {
    let o = row.as_object()?;
    if !js::truthy(o.get("lifecycle_id")) {
        return None;
    }
    let g = |k: &str| o.get(k);
    let loaded_ms = parse_ms(g("loaded_at"));
    let ended_ms = parse_ms(g("ended_at"));
    let end_ref = ended_ms.unwrap_or(now_ms);
    let total_ms = loaded_ms.map_or(0.0, |l| (end_ref - l).max(0.0));

    let mut active_ms = non_neg_int(g("active_ms"));
    if g("status").and_then(Value::as_str) == Some("active") && js::truthy(g("active_since")) {
        if let Some(since) = parse_ms(g("active_since")) {
            if now_ms > since {
                active_ms += (now_ms - since).floor();
            }
        }
    }
    let input = non_neg_int(g("input_tokens"));
    let output = non_neg_int(g("output_tokens"));
    let cache_read = non_neg_int(g("cache_read_tokens"));
    let cache_creation = non_neg_int(g("cache_creation_tokens"));
    let requests = non_neg_int(g("requests"));
    let duration_sum = non_neg_int(g("duration_ms_sum"));
    let ttft_sum = non_neg_int(g("ttft_ms_sum"));
    let ttft_count = non_neg_int(g("ttft_count"));
    let string = |k: &str| Value::String(js::string(g(k)));
    let n = js::num;

    let mut m = Map::new();
    m.insert("lifecycle_id".into(), string("lifecycle_id"));
    m.insert("credential_key".into(), string("credential_key"));
    m.insert("provider".into(), string("provider"));
    m.insert(
        "auth_method".into(),
        match clean_str(g("auth_method")) {
            Value::Null => Value::String("oauth".into()),
            v => v,
        },
    );
    m.insert("slot_id".into(), string("slot_id"));
    for k in [
        "slot_code",
        "email",
        "owner_user_id",
        "load_source",
        "actor",
    ] {
        m.insert(k.into(), clean_str(g(k)));
    }
    m.insert(
        "status".into(),
        match clean_str(g("status")) {
            Value::Null => Value::String("active".into()),
            v => v,
        },
    );
    m.insert("loaded_at".into(), string("loaded_at"));
    for k in [
        "first_used_at",
        "last_used_at",
        "ended_at",
        "end_reason",
        "end_detail",
        "last_reason",
        "last_detail",
    ] {
        m.insert(k.into(), clean_str(g(k)));
    }
    m.insert("active_ms".into(), n(active_ms));
    m.insert("total_ms".into(), n(total_ms));
    m.insert("refresh_count".into(), n(non_neg_int(g("refresh_count"))));
    m.insert(
        "refresh_fail_count".into(),
        n(non_neg_int(g("refresh_fail_count"))),
    );
    m.insert(
        "last_refreshed_at".into(),
        clean_str(g("last_refreshed_at")),
    );
    m.insert("requests".into(), n(requests));
    for k in [
        "success_requests",
        "error_requests",
        "status_429_count",
        "status_401_count",
        "status_403_count",
        "status_5xx_count",
        "status_529_count",
        "attempt_errors",
    ] {
        m.insert(k.into(), n(non_neg_int(g(k))));
    }
    m.insert("input_tokens".into(), n(input));
    m.insert("output_tokens".into(), n(output));
    m.insert("cache_read_tokens".into(), n(cache_read));
    m.insert("cache_creation_tokens".into(), n(cache_creation));
    m.insert(
        "total_tokens".into(),
        n(input + output + cache_read + cache_creation),
    );
    m.insert("total_cost".into(), n(non_neg_num(g("total_cost"))));
    m.insert("actual_cost".into(), n(non_neg_num(g("actual_cost"))));
    m.insert(
        "avg_duration_ms".into(),
        n(if requests > 0.0 {
            js::round(duration_sum / requests)
        } else {
            0.0
        }),
    );
    m.insert(
        "avg_ttft_ms".into(),
        n(if ttft_count > 0.0 {
            js::round(ttft_sum / ttft_count)
        } else {
            0.0
        }),
    );
    Some(Value::Object(m))
}

/// `compareLifecycleRows(a, b, sort)` (credential-lifecycle-tracker.mjs): `overlayLifecyclesList`
/// re-sorts the PG page with it, so rows tied on the SQL order come out by `lifecycle_id` (desc).
/// Sorts the raw rows (before [`format_lifecycle_summary`], which drops `created_at`).
pub fn sort_lifecycle_rows(rows: &mut [Value], sort: Option<&str>) {
    use std::cmp::Ordering;
    let s = js::trim(sort.unwrap_or("")).to_lowercase();
    let st = |v: &Value, k: &str| -> Option<String> {
        v.get(k)
            .filter(|x| js::truthy(Some(x)))
            .map(|x| js::string(Some(x)))
    };
    // JS `a < b` on strings (UTF-16 order; ids and ISO times are ASCII).
    let lt_desc = |a: &str, b: &str| -> Ordering { b.cmp(a) };
    rows.sort_by(|a, b| {
        if s == "ended_at_desc" {
            let (ae, be) = (st(a, "ended_at"), st(b, "ended_at"));
            match (&ae, &be) {
                (None, Some(_)) => return Ordering::Greater,
                (Some(_), None) => return Ordering::Less,
                (Some(x), Some(y)) if x != y => return lt_desc(x, y),
                _ => {}
            }
        } else if s == "total_cost_desc" {
            let d = non_neg_num(b.get("total_cost")) - non_neg_num(a.get("total_cost"));
            if d != 0.0 {
                return if d > 0.0 {
                    Ordering::Greater
                } else {
                    Ordering::Less
                };
            }
        } else if s == "requests_desc" {
            let d = non_neg_int(b.get("requests")) - non_neg_int(a.get("requests"));
            if d != 0.0 {
                return if d > 0.0 {
                    Ordering::Greater
                } else {
                    Ordering::Less
                };
            }
        }
        let (al, bl) = (
            js::string(a.get("loaded_at")),
            js::string(b.get("loaded_at")),
        );
        if al != bl {
            return lt_desc(&al, &bl);
        }
        let ac = st(a, "created_at")
            .or_else(|| st(a, "loaded_at"))
            .unwrap_or_default();
        let bc = st(b, "created_at")
            .or_else(|| st(b, "loaded_at"))
            .unwrap_or_default();
        if ac != bc {
            return lt_desc(&ac, &bc);
        }
        crate::handlers::jsval::locale_compare(
            &js::string_or_empty(b.get("lifecycle_id")),
            &js::string_or_empty(a.get("lifecycle_id")),
        )
    });
}

/// `normalizeTestPlatform(platform)` (vm-test-chat.mjs:82).
pub fn normalize_test_platform(p: &str) -> &'static str {
    match js::trim(p).to_lowercase().as_str() {
        "openai" | "gpt" | "codex" | "chatgpt" => "openai",
        "anthropic" | "claude" => "anthropic",
        _ => "all",
    }
}

/// `isGptSeriesId(id)` (gpt-ids.mjs:8): `/^gpt/i` minus the non-chat families.
fn is_gpt_series_id(id: &str) -> bool {
    let s = js::trim(id).to_lowercase();
    const SKIP: [&str; 11] = [
        "whisper",
        "tts-",
        "dall-e",
        "chatgpt-image",
        "gpt-image",
        "text-embedding",
        "text-moderation",
        "omni-moderation",
        "davinci",
        "babbage",
        "curie",
    ];
    s.starts_with("gpt") && !SKIP.iter().any(|p| s.starts_with(p))
}

/// `testModelsView(kind)` + `source` (vm-test-chat.mjs:137 / :396 `resolveTestModels`) for the
/// Claude side: `official` = `listOfficialModels()`, `policy` = `listPolicyModels()` (used when the
/// official list is empty). vm2d has no GPT / Codex: `openai` lists no model (Node lists the GPT
/// policy; vm2 Rust has none, PRODV A7 / CATALOG-05).
pub fn test_models_view(kind: &str, official: &Value, policy: &Value) -> Value {
    let kind = normalize_test_platform(kind);
    // `rank(id)` for Claude ids (GPT ids are filtered out before sorting).
    let rank = |id: &str| -> i32 {
        let s = id.to_lowercase();
        if s.contains("haiku") {
            0
        } else if s.contains("sonnet") {
            1
        } else if s.contains("opus") {
            2
        } else {
            3
        }
    };
    let map = |m: &Value, source: &str| -> Value {
        let id = m.get("id").cloned().unwrap_or(Value::Null);
        let id_s = js::string(m.get("id"));
        let label = js::or(&[m.get("label"), m.get("display_name"), m.get("id")])
            .cloned()
            .unwrap_or(Value::Null);
        let family = match m.get("family").filter(|v| js::truthy(Some(v))) {
            Some(f) => f.clone(),
            None => Value::String(if is_gpt_series_id(&id_s) {
                "codex".into()
            } else {
                String::new()
            }),
        };
        serde_json::json!({ "id": id, "label": label, "family": family, "source": source })
    };
    let items: Vec<Value> = if kind == "openai" {
        Vec::new()
    } else {
        let arr = |v: &Value| v.as_array().cloned().unwrap_or_default();
        let effective: Vec<Value> = arr(official).iter().map(|m| map(m, "effective")).collect();
        let list = if effective.is_empty() {
            arr(policy)
                .iter()
                .filter(|m| m.get("enabled") != Some(&Value::Bool(false)))
                .map(|m| map(m, "policy"))
                .collect()
        } else {
            effective
        };
        let mut filtered: Vec<Value> = list
            .into_iter()
            .filter(|m| {
                let fam = js::string_or_empty(m.get("family")).to_lowercase();
                !(fam == "codex" || is_gpt_series_id(&js::string(m.get("id"))))
            })
            .collect();
        filtered.sort_by(|a, b| {
            let (ia, ib) = (js::string(a.get("id")), js::string(b.get("id")));
            rank(&ia)
                .cmp(&rank(&ib))
                .then_with(|| crate::handlers::jsval::locale_compare(&ia, &ib))
        });
        filtered
    };
    let (protocol, inbound) = match kind {
        "openai" => (
            Value::from("openai.responses"),
            Value::from("/v1/responses"),
        ),
        "anthropic" => (
            Value::from("anthropic.messages"),
            Value::from("/v1/messages"),
        ),
        _ => (Value::Null, Value::Null),
    };
    serde_json::json!({
        "items": items,
        "platform": kind,
        "protocol": protocol,
        "inbound_path": inbound,
        "source": "policy",
    })
}

/// `withSlotName(row)`: `{ ...row, slot_name }` (`slot_name` = the registry's `display_name` or null).
/// Non-object rows pass through unchanged (Node returns them as they are).
pub fn with_slot_name(row: Value, slot_name: Option<&str>) -> Value {
    match row {
        Value::Object(mut m) => {
            let name = slot_name
                .map(js::trim)
                .filter(|s| !s.is_empty())
                .map_or(Value::Null, |s| Value::String(s.to_owned()));
            m.insert("slot_name".into(), name);
            Value::Object(m)
        }
        other => other,
    }
}
