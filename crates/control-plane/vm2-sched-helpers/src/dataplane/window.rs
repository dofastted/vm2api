//! Quota window helpers on the account JSON (Node's `acc` object): the parts of
//! pool/quota-window.mjs, pool/window-history.mjs and pool/quota-observation.mjs that header
//! ingestion uses. Values keep JS semantics (truthiness, `Number()`, `Date.parse`, key order).

use serde_json::{Map, Value, json};
use vm2_core::jscompat_local::json::num;
use vm2_core::jscompat_local::number::math_round;
use vm2_core::jscompat_local::string::js_trim;
use vm2_core::jscompat_local::time::{date_parse, iso_millis};
use vm2_core::jscompat_local::value::{to_js_string, to_number, truthy};

pub const WINDOW_5H_MS: f64 = 5.0 * 3_600_000.0;
pub const WINDOW_7D_MS: f64 = 7.0 * 24.0 * 3_600_000.0;
const RESET_DROP: f64 = 0.02;
pub const REJECT_WITHOUT_RESET_EXPIRED: &str = "reject_without_reset_expired";
const OFFICIAL_SOURCES: [&str; 2] = ["vm-oauth-usage", "official-cc-usage"];

pub fn history_window_ms(key: &str) -> f64 {
    if key == "5h" {
        WINDOW_5H_MS
    } else {
        WINDOW_7D_MS
    }
}

pub fn iso(ms: f64) -> String {
    iso_millis(ms).unwrap_or_default()
}

/// `v?.[k]` on a JSON value.
pub fn at<'a>(v: Option<&'a Value>, k: &str) -> Option<&'a Value> {
    v.and_then(|x| x.as_object()).and_then(|m| m.get(k))
}

/// `a ?? b`.
pub fn nn(v: Option<&Value>) -> Option<&Value> {
    v.filter(|x| !x.is_null())
}

/// `x || null` as a value.
pub fn or_null(v: Option<&Value>) -> Value {
    match v {
        Some(x) if truthy(Some(x)) => x.clone(),
        _ => Value::Null,
    }
}

/// `String(v || '').toLowerCase()`.
pub fn lower_or_empty(v: Option<&Value>) -> String {
    if truthy(v) {
        to_js_string(v).to_lowercase()
    } else {
        String::new()
    }
}

fn is_digits_dec(s: &str) -> bool {
    // /^\d+(\.\d+)?$/
    let (a, b) = match s.split_once('.') {
        Some((a, b)) => (a, Some(b)),
        None => (s, None),
    };
    !a.is_empty()
        && a.bytes().all(|c| c.is_ascii_digit())
        && b.is_none_or(|b| !b.is_empty() && b.bytes().all(|c| c.is_ascii_digit()))
}

/// `parseResetMs(reset)` (NaN when unparsable).
pub fn parse_reset_ms(reset: Option<&Value>) -> f64 {
    match reset {
        None | Some(Value::Null) => f64::NAN,
        Some(Value::String(s)) if s.is_empty() => f64::NAN,
        Some(Value::Number(n)) => {
            let x = n.as_f64().unwrap_or(f64::NAN);
            if x.is_finite() {
                if x < 10_000_000_000.0 { x * 1000.0 } else { x }
            } else {
                f64::NAN
            }
        }
        Some(v) => {
            let s = to_js_string(Some(v));
            let t = js_trim(&s);
            if t.is_empty() {
                return f64::NAN;
            }
            if is_digits_dec(t) {
                let n = to_number(Some(&json!(t)));
                if !n.is_finite() || n <= 0.0 {
                    return f64::NAN;
                }
                return if n < 10_000_000_000.0 { n * 1000.0 } else { n };
            }
            date_parse(t).unwrap_or(f64::NAN)
        }
    }
}

/// `parseTimestampMs(value)` (account-quota.mjs:2929).
pub fn parse_timestamp_ms(v: Option<&Value>) -> Option<f64> {
    match v {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) if s.is_empty() => None,
        Some(Value::Number(n)) => n.as_f64().filter(|x| x.is_finite()),
        Some(x) => date_parse(&to_js_string(Some(x))).filter(|x| x.is_finite()),
    }
}

/// `windowHasData(window)`.
pub fn window_has_data(w: Option<&Value>) -> bool {
    let Some(Value::Object(m)) = w else {
        return false;
    };
    nn(m.get("utilization")).is_some()
        || truthy(m.get("status"))
        || truthy(m.get("reset"))
        || truthy(m.get("resets_at"))
}

fn empty_window(util: Value, status: Value) -> Value {
    json!({"utilization": util, "reset": null, "status": status})
}

/// `officialWindow(unified, key)`.
pub fn official_window(unified: Option<&Value>, key: &str) -> Value {
    let off = at(at(unified, "official"), key);
    if window_has_data(off) {
        return off.cloned().unwrap_or(Value::Null);
    }
    let src = |v: Option<&Value>| OFFICIAL_SOURCES.contains(&to_js_string_or_empty(v).as_str());
    let legacy = src(at(unified, "source")) || src(at(at(unified, "last_probe"), "source"));
    if legacy && window_has_data(at(unified, key)) {
        return at(unified, key).cloned().unwrap_or(Value::Null);
    }
    empty_window(json!(0), json!("active"))
}

/// `String(v || '')`.
fn to_js_string_or_empty(v: Option<&Value>) -> String {
    if truthy(v) {
        to_js_string(v)
    } else {
        String::new()
    }
}

/// `headerWindow(unified, key)`.
pub fn header_window(unified: Option<&Value>, key: &str) -> Value {
    let h = at(at(unified, "headers"), key);
    if window_has_data(h) {
        return h.cloned().unwrap_or(Value::Null);
    }
    empty_window(Value::Null, Value::Null)
}

/// `isLiftedNoResetReject(window)`.
pub fn is_lifted_no_reset_reject(w: Option<&Value>) -> bool {
    at(w, "stale_reason").and_then(Value::as_str) == Some(REJECT_WITHOUT_RESET_EXPIRED)
}

/// `headerWindowOrEmpty(unified, key, {now})`.
pub fn header_window_or_empty(unified: Option<&Value>, key: &str, now: f64) -> Value {
    let raw = header_window(unified, key);
    if !window_has_data(Some(&raw)) {
        return empty_window(Value::Null, Value::Null);
    }
    let reset_ms = parse_reset_ms(raw.get("reset"));
    if reset_ms.is_finite() && reset_ms <= now {
        return json!({
            "utilization": 0, "status": "active", "reset": nn(raw.get("reset")).cloned().unwrap_or(Value::Null),
            "stale": true, "stale_reason": "reset_elapsed",
        });
    }
    json!({
        "utilization": if is_lifted_no_reset_reject(Some(&raw)) { Value::Null } else { nn(raw.get("utilization")).cloned().unwrap_or(Value::Null) },
        "reset": nn(raw.get("reset")).cloned().unwrap_or(Value::Null),
        "status": nn(raw.get("status")).cloned().unwrap_or(Value::Null),
    })
}

/// `wipeElapsedWindow(window, now)`.
pub fn wipe_elapsed_window(w: Option<&Value>, now: f64) -> Option<Value> {
    if !window_has_data(w) {
        return None;
    }
    let w = w?;
    let reset_ms = parse_reset_ms(w.get("reset"));
    if !reset_ms.is_finite() || reset_ms > now {
        return None;
    }
    let mut o = Map::new();
    o.insert("utilization".into(), json!(0));
    o.insert("status".into(), json!("active"));
    o.insert(
        "reset".into(),
        nn(w.get("reset")).cloned().unwrap_or(Value::Null),
    );
    o.insert("stale".into(), json!(true));
    o.insert("stale_reason".into(), json!("reset_elapsed"));
    if truthy(w.get("sampled_at")) {
        o.insert("sampled_at".into(), w["sampled_at"].clone());
    }
    Some(Value::Object(o))
}

fn util_ratio(v: Option<&Value>) -> Option<f64> {
    match v {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) if s.is_empty() => None,
        Some(x) => {
            let n = to_number(Some(x));
            if !n.is_finite() || n < 0.0 {
                None
            } else if n > 1.5 {
                Some(n / 100.0)
            } else {
                Some(n)
            }
        }
    }
}

fn is_percent_reading(v: Option<&Value>) -> bool {
    let n = to_number(v);
    n.is_finite() && n > 1.5
}

/// quota-window.mjs `isLimited(status, utilization)`.
pub fn is_limited(status: Option<&Value>, util: Option<&Value>) -> bool {
    let ratio = util_ratio(util);
    if is_percent_reading(util) && ratio.is_some_and(|r| r < 1.0) {
        return false;
    }
    let s = lower_or_empty(status);
    if s == "rejected" || s == "rate_limited" {
        return true;
    }
    ratio.is_some_and(|r| r >= 1.0)
}

/// `isOfficialWindowLimited(window, {now})`.
pub fn is_official_window_limited(w: &Value, now: f64) -> bool {
    if !is_limited(w.get("status"), w.get("utilization")) {
        return false;
    }
    let reset_ms = parse_reset_ms(w.get("reset"));
    !(reset_ms.is_finite() && reset_ms <= now)
}

/// `toPercentUsed(value)`.
pub fn to_percent_used(v: Option<&Value>) -> Option<f64> {
    match v {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) if s.is_empty() => None,
        Some(x) => {
            let n = to_number(Some(x));
            if !n.is_finite() {
                None
            } else if n < 0.0 {
                Some(0.0)
            } else if n <= 1.0 {
                Some(math_round(n * 10000.0) / 100.0)
            } else if n > 100.0 {
                Some(100.0)
            } else {
                Some(n)
            }
        }
    }
}

/// `rollWindowHistory(history, readings, now)`; `readings[key]` = `None` for a null reading.
pub fn roll_window_history(
    history: Option<&Value>,
    readings: &[(&str, Option<Value>)],
    now: f64,
) -> Value {
    let mut out: Map<String, Value> = match history {
        Some(Value::Object(m)) => m.clone(),
        _ => Map::new(),
    };
    let mut changed_any = false;
    for (key, r) in readings {
        let r = r.as_ref();
        let reset_ms = parse_reset_ms(at(r, "reset"));
        let pct = to_percent_used(at(r, "utilization"));
        if !reset_ms.is_finite() || reset_ms <= now || pct.is_none() {
            continue;
        }
        let used = pct.unwrap_or(0.0) / 100.0;
        let dur = history_window_ms(key);
        let slot = out.get(*key).cloned().unwrap_or(json!({}));
        let cur = slot.get("current").filter(|c| truthy(Some(c)));
        let cur_ms = parse_reset_ms(at(cur, "reset"));
        let reading = json!({"reset": iso(reset_ms), "used_ratio": num(used)});
        let cur_used = to_number(at(cur, "used_ratio"));
        let next = if cur.is_none() || !cur_ms.is_finite() {
            let mut s = slot.as_object().cloned().unwrap_or_default();
            s.insert("current".into(), reading);
            Value::Object(s)
        } else if reset_ms - cur_ms > dur / 2.0
            || (reset_ms > cur_ms && used + RESET_DROP < cur_used)
        {
            let end = cur_ms.min((reset_ms - dur).max(cur_ms - dur));
            json!({
                "current": reading,
                "prev": {"start": iso(cur_ms - dur), "end": iso(end), "used_ratio": num(cur_used), "closed_at": iso(now)},
            })
        } else if at(cur, "reset") != reading.get("reset") || cur_used != used {
            let mut s = slot.as_object().cloned().unwrap_or_default();
            s.insert("current".into(), reading);
            Value::Object(s)
        } else {
            continue;
        };
        out.insert((*key).to_string(), next);
        changed_any = true;
    }
    if !changed_any {
        if let Some(h) = history.filter(|h| truthy(Some(h))) {
            return h.clone();
        }
    }
    Value::Object(out)
}

/// Rolls Codex 5H / 7D `window_history` from merged quota readings (`used_*_pct` in 0–100 and
/// `reset_*_at` ISO strings). Preserves `existing` untouched when no active future window reading
/// is present, and transitions `current -> prev` when either cycle rolls over.
pub fn roll_codex_window_history(
    existing: Option<&Value>,
    used_5h_pct: Option<f64>,
    reset_5h_at: Option<&str>,
    used_7d_pct: Option<f64>,
    reset_7d_at: Option<&str>,
    now_ms: f64,
) -> Option<Value> {
    // Convert Codex 0–100 percentages to [0.0, 1.0] ratios before handing to `roll_window_history`
    // because `to_percent_used` treats any value `<= 1.0` as a ratio and multiplies by 100
    // (which would otherwise turn 0.5% / 1% into 50% / 100% and trigger false rollovers).
    let reading = |pct: Option<f64>, reset: Option<&str>| -> Option<Value> {
        let u = pct.filter(|v| v.is_finite())?.clamp(0.0, 100.0) / 100.0;
        let r = reset.map(str::trim).filter(|s| !s.is_empty())?;
        Some(json!({ "utilization": num(u), "reset": r }))
    };
    let r5 = reading(used_5h_pct, reset_5h_at);
    let r7 = reading(used_7d_pct, reset_7d_at);
    if r5.is_none() && r7.is_none() {
        return existing.filter(|v| truthy(Some(v))).cloned();
    }
    let readings = [("5h", r5), ("7d", r7)];
    let rolled = roll_window_history(existing, &readings, now_ms);
    if rolled.as_object().is_some_and(|m| !m.is_empty()) {
        Some(rolled)
    } else {
        existing.filter(|v| truthy(Some(v))).cloned()
    }
}

/// Detects `"5h"` / `"7d"` quota windows whose `prev` entry was newly created or advanced by
/// [`roll_window_history`] / [`roll_codex_window_history`]. Used to trigger best-effort async
/// sealing into `credential_window_summaries` only on real cycle rollovers (zero overhead on
/// steady-state quota ticks).
pub fn rolled_prev_windows(before: Option<&Value>, after: Option<&Value>) -> Vec<&'static str> {
    let mut rolled = Vec::new();
    for key in ["5h", "7d"] {
        let Some(after_prev) = after
            .and_then(|h| h.get(key))
            .and_then(|s| s.get("prev"))
            .filter(|v| v.is_object())
        else {
            continue;
        };
        let end_after = after_prev.get("end").and_then(Value::as_str).unwrap_or("");
        if end_after.is_empty() {
            continue;
        }
        let start_after = after_prev
            .get("start")
            .and_then(Value::as_str)
            .unwrap_or("");
        let prev_before = before
            .and_then(|h| h.get(key))
            .and_then(|s| s.get("prev"))
            .filter(|v| v.is_object());
        let end_before = prev_before
            .and_then(|v| v.get("end"))
            .and_then(Value::as_str)
            .unwrap_or("");
        let start_before = prev_before
            .and_then(|v| v.get("start"))
            .and_then(Value::as_str)
            .unwrap_or("");
        if end_after != end_before || start_after != start_before {
            rolled.push(key);
        }
    }
    rolled
}

const LABELS: [&str; 2] = ["5h", "7d"];
const SOURCES: [(&str, &str); 2] = [("headers", "sampled_at"), ("official", "updated_at")];

/// `(m[k] ||= {})` (a missing key is appended; an existing falsy one keeps its position). A truthy
/// non-object is replaced too — in JS the writes into it would be lost; never seen in data.
pub fn obj_mut<'a>(m: &'a mut Map<String, Value>, k: &str) -> &'a mut Map<String, Value> {
    let slot = m.entry(k.to_string()).or_insert(Value::Null);
    if !slot.is_object() {
        *slot = Value::Object(Map::new());
    }
    let Value::Object(o) = slot else {
        unreachable!("slot was just made an object")
    };
    o
}

/// `unified(acc)`: `acc.unified ||= {}`.
pub fn unified_mut(acc: &mut Map<String, Value>) -> &mut Map<String, Value> {
    obj_mut(acc, "unified")
}

/// `preserveQuotaObservationTimes(acc)`.
pub fn preserve_quota_observation_times(acc: &mut Map<String, Value>) {
    let unified = unified_mut(acc);
    let snapshot = Value::Object(unified.clone());
    let times = obj_mut(unified, "quota_observed_at");
    for (source, clock) in SOURCES {
        let group = obj_mut(times, source);
        for label in LABELS {
            if !group.contains_key(label) {
                let src = at(Some(&snapshot), source);
                let v = if truthy(at(src, label)) {
                    nn(at(src, clock))
                        .or_else(|| nn(snapshot.get("updated_at")))
                        .cloned()
                        .unwrap_or(Value::Null)
                } else {
                    Value::Null
                };
                group.insert(label.into(), v);
            }
        }
    }
}

/// `recordQuotaObservation(acc, source, label, at)`.
pub fn record_quota_observation(
    acc: &mut Map<String, Value>,
    source: &str,
    label: &str,
    when: Option<&str>,
) {
    preserve_quota_observation_times(acc);
    let unified = unified_mut(acc);
    let times = obj_mut(unified, "quota_observed_at");
    let group = obj_mut(times, source);
    group.insert(label.into(), when.map(|s| json!(s)).unwrap_or(Value::Null));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roll_codex_window_history_tracks_and_rolls_5h_and_7d_cycles() {
        let t0 = date_parse("2026-12-20T10:00:00.000Z").unwrap();
        let h1 = roll_codex_window_history(
            None,
            Some(62.0),
            Some("2026-12-20T14:00:00.000Z"),
            Some(45.0),
            Some("2026-12-25T00:00:00.000Z"),
            t0,
        )
        .expect("initial history");
        assert_eq!(h1["5h"]["current"]["used_ratio"], json!(0.62));
        assert_eq!(h1["7d"]["current"]["used_ratio"], json!(0.45));
        assert!(h1["5h"].get("prev").is_none());

        // Same 5h window with 30s upstream jitter stays in `current` and updates ratio.
        let t1 = date_parse("2026-12-20T12:00:00.000Z").unwrap();
        let h2 = roll_codex_window_history(
            Some(&h1),
            Some(88.0),
            Some("2026-12-20T14:00:30.000Z"),
            Some(50.0),
            Some("2026-12-25T00:01:00.000Z"),
            t1,
        )
        .expect("updated history");
        assert_eq!(h2["5h"]["current"]["used_ratio"], json!(0.88));
        assert!(h2["5h"].get("prev").is_none());

        // Next 5h cycle rolls previous into `prev`, while 7d stays current.
        let t2 = date_parse("2026-12-20T15:00:00.000Z").unwrap();
        let h3 = roll_codex_window_history(
            Some(&h2),
            Some(12.0),
            Some("2026-12-20T19:00:00.000Z"),
            Some(55.0),
            Some("2026-12-25T00:01:00.000Z"),
            t2,
        )
        .expect("rolled 5h");
        assert_eq!(h3["5h"]["current"]["used_ratio"], json!(0.12));
        assert_eq!(h3["5h"]["prev"]["used_ratio"], json!(0.88));
        assert_eq!(h3["5h"]["prev"]["start"], json!("2026-12-20T09:00:30.000Z"));
        assert_eq!(h3["5h"]["prev"]["end"], json!("2026-12-20T14:00:00.000Z"));
        assert!(h3["7d"].get("prev").is_none());

        // Next 7d cycle rolls 7d previous into `prev`.
        let t3 = date_parse("2026-12-26T02:00:00.000Z").unwrap();
        let h4 = roll_codex_window_history(
            Some(&h3),
            None,
            None,
            Some(15.0),
            Some("2027-01-01T00:00:00.000Z"),
            t3,
        )
        .expect("rolled 7d");
        assert_eq!(h4["7d"]["current"]["used_ratio"], json!(0.15));
        assert_eq!(h4["7d"]["prev"]["used_ratio"], json!(0.55));
        assert_eq!(h4["7d"]["prev"]["start"], json!("2026-12-18T00:01:00.000Z"));
    }

    #[test]
    fn roll_codex_window_history_preserves_low_percentages_without_false_rollover() {
        let t0 = date_parse("2026-12-20T10:00:00.000Z").unwrap();
        let h0 = roll_codex_window_history(
            None,
            Some(0.5),
            Some("2026-12-20T15:00:00.000Z"),
            Some(1.0),
            Some("2026-12-27T00:00:00.000Z"),
            t0,
        )
        .expect("low pct initial");
        assert_eq!(h0["5h"]["current"]["used_ratio"], json!(0.005));
        assert_eq!(h0["7d"]["current"]["used_ratio"], json!(0.01));
        assert!(h0["5h"].get("prev").is_none());
        assert!(h0["7d"].get("prev").is_none());

        // Moving from 0.5% -> 2.0% and 1.0% -> 2.5% with slight reset jitter MUST NOT roll over.
        let t1 = date_parse("2026-12-20T10:15:00.000Z").unwrap();
        let h1 = roll_codex_window_history(
            Some(&h0),
            Some(2.0),
            Some("2026-12-20T15:00:05.000Z"),
            Some(2.5),
            Some("2026-12-27T00:00:05.000Z"),
            t1,
        )
        .expect("low pct progression");
        assert_eq!(h1["5h"]["current"]["used_ratio"], json!(0.02));
        assert_eq!(h1["7d"]["current"]["used_ratio"], json!(0.025));
        assert!(h1["5h"].get("prev").is_none());
        assert!(h1["7d"].get("prev").is_none());

        // 100% still maps cleanly to 1.0.
        let t2 = date_parse("2026-12-20T12:00:00.000Z").unwrap();
        let h2 = roll_codex_window_history(
            Some(&h1),
            Some(100.0),
            Some("2026-12-20T15:00:05.000Z"),
            Some(0.0),
            Some("2026-12-27T00:00:05.000Z"),
            t2,
        )
        .expect("boundary 0 and 100");
        assert_eq!(h2["5h"]["current"]["used_ratio"], json!(1));
        assert_eq!(h2["7d"]["current"]["used_ratio"], json!(0));
    }

    #[test]
    fn rolled_prev_windows_detects_only_actual_rollovers() {
        let t0 = date_parse("2026-12-20T10:00:00.000Z").unwrap();
        let h1 = roll_codex_window_history(
            None,
            Some(25.0),
            Some("2026-12-20T14:00:00.000Z"),
            Some(40.0),
            Some("2026-12-25T00:00:00.000Z"),
            t0,
        )
        .unwrap();
        assert!(rolled_prev_windows(None, Some(&h1)).is_empty());

        let t1 = date_parse("2026-12-20T12:00:00.000Z").unwrap();
        let h2 = roll_codex_window_history(
            Some(&h1),
            Some(70.0),
            Some("2026-12-20T14:00:15.000Z"),
            Some(45.0),
            Some("2026-12-25T00:00:00.000Z"),
            t1,
        )
        .unwrap();
        assert!(rolled_prev_windows(Some(&h1), Some(&h2)).is_empty());

        let t2 = date_parse("2026-12-20T15:00:00.000Z").unwrap();
        let h3 = roll_codex_window_history(
            Some(&h2),
            Some(10.0),
            Some("2026-12-20T19:00:00.000Z"),
            Some(48.0),
            Some("2026-12-25T00:00:00.000Z"),
            t2,
        )
        .unwrap();
        assert_eq!(rolled_prev_windows(Some(&h2), Some(&h3)), vec!["5h"]);
        assert!(rolled_prev_windows(Some(&h3), Some(&h3)).is_empty());

        let t3 = date_parse("2026-12-26T01:00:00.000Z").unwrap();
        let h4 = roll_codex_window_history(
            Some(&h3),
            Some(5.0),
            Some("2026-12-26T06:00:00.000Z"),
            Some(12.0),
            Some("2027-01-01T00:00:00.000Z"),
            t3,
        )
        .unwrap();
        assert_eq!(rolled_prev_windows(Some(&h3), Some(&h4)), vec!["5h", "7d"]);
    }
}
