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

/// `parseUsedAtMs(value)`.
pub fn parse_used_at_ms(v: Option<f64>) -> f64 {
    match v {
        None => 0.0,
        Some(x) if x.is_finite() => {
            if x < 10_000_000_000.0 {
                x * 1000.0
            } else {
                x
            }
        }
        Some(_) => 0.0,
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

/// `effectiveRateWindow(window, opts).stale`.
pub fn effective_rate_window_stale(
    w: &Value,
    now: f64,
    last_used: Option<f64>,
    source: &str,
    duration: f64,
) -> bool {
    let utilization = nn(w.get("utilization")).map(|v| to_number(Some(v)));
    let reset_ms = parse_reset_ms(w.get("reset"));
    if reset_ms.is_finite() && reset_ms <= now {
        return true;
    }
    let util_v = utilization.map(num);
    if !is_limited(w.get("status"), util_v.as_ref()) {
        return false;
    }
    if !OFFICIAL_SOURCES.contains(&source) {
        return false;
    }
    let used_at = parse_used_at_ms(last_used);
    let start = if reset_ms.is_finite() {
        reset_ms - duration
    } else {
        f64::NAN
    };
    start.is_finite() && used_at != 0.0 && used_at < start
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

/// When each source last observed `key`: `(headers, official)`. `7d_oi` has no slot of its own
/// under `headers`; the official probe and Node also keep that window at `unified["7d_oi"]`,
/// which the panel reads first, so its stamp counts as a header observation.
pub fn window_observed_ms(u: &Value, key: &str) -> (Option<f64>, Option<f64>) {
    // Before per-window observations, Node wrote only the source clock. Never let a
    // sibling's later update advance a window that already has its own timestamp.
    let legacy = |source: &str, field: &str| {
        if u[source][key].is_object()
            && u["quota_observed_at"][source].get(key).is_none()
            && u[source][key].get("sampled_at").is_none()
        {
            parse_timestamp_ms(u[source].get(field))
        } else {
            None
        }
    };
    let headers = [
        legacy("headers", "sampled_at"),
        parse_timestamp_ms(u["headers"][key].get("sampled_at")),
        parse_timestamp_ms(u["quota_observed_at"]["headers"].get(key)),
        (key == "7d_oi")
            .then(|| parse_timestamp_ms(u[key].get("sampled_at")))
            .flatten(),
    ];
    let official = [
        legacy("official", "updated_at"),
        parse_timestamp_ms(u["official"][key].get("sampled_at")),
        parse_timestamp_ms(u["quota_observed_at"]["official"].get(key)),
    ];
    let newest = |v: &[Option<f64>]| v.iter().flatten().copied().reduce(f64::max);
    (newest(&headers), newest(&official))
}

fn probe_time(u: &Value) -> Option<f64> {
    let probe = &u["last_probe"];
    parse_timestamp_ms(probe.get("at")).or_else(|| parse_timestamp_ms(probe.get("probed_at")))
}

/// A second control plane can complete a probe between a cache read and a quota flush.
/// Keep that probe (including Fable and calibration metadata) but accept newer individual
/// windows from the other snapshot, even when its account timestamp predates the probe.
pub fn merge_quota(incoming: &mut Map<String, Value>, stored: &Map<String, Value>) {
    let Some(current) = stored.get("unified").filter(|u| u.is_object()) else {
        return;
    };
    let candidate = incoming.get("unified").unwrap_or(&Value::Null);
    if probe_time(current) > probe_time(candidate) {
        let mut merged = Map::from_iter([("unified".into(), current.clone())]);
        carry_newer_windows(&mut merged, incoming);
        incoming.extend(merged);
        incoming.insert("last_probe".into(), current["last_probe"].clone());
    } else {
        carry_newer_windows(incoming, stored);
    }
}

/// Copy every quota window `hot` observed strictly after `incoming` did.
fn carry_newer_windows(incoming: &mut Map<String, Value>, hot: &Map<String, Value>) {
    let Some(Value::Object(hot_u)) = hot.get("unified") else {
        return;
    };
    let hot_v = &hot["unified"];
    let stamp = |v: &Value| parse_timestamp_ms(v.get("sampled_at"));
    let in_v = incoming.get("unified").cloned().unwrap_or(Value::Null);
    let mut carried_headers = false;
    for key in ["5h", "7d", "7d_oi"] {
        let (hot_h, hot_o) = window_observed_ms(hot_v, key);
        let (in_h, in_o) = window_observed_ms(&in_v, key);
        let boundary = |u: &Value| {
            parse_timestamp_ms(u["reset_boundaries"][key].get("at_ms"))
                .or_else(|| parse_timestamp_ms(u["reset_boundaries"][key].get("at")))
        };
        let hot_reset = boundary(hot_v);
        let incoming_reset = boundary(&in_v);
        if hot_reset < incoming_reset {
            continue;
        }
        if hot_reset > incoming_reset {
            obj_mut(unified_mut(incoming), "reset_boundaries")
                .insert(key.into(), hot_v["reset_boundaries"][key].clone());
        }
        // An operator clear drops the sample stamp on purpose; it must win.
        let cleared = in_v["headers"][key]["stale_reason"] == "operator_clear";
        if !cleared && hot_h > in_h && hot_h >= in_o {
            let u = unified_mut(incoming);
            if let Some(w) = hot_u.get("headers").and_then(|h| h.get(key)) {
                obj_mut(u, "headers").insert(key.into(), w.clone());
            }
            if let Some(t) = hot_v["quota_observed_at"]["headers"].get(key) {
                let times = obj_mut(u, "quota_observed_at");
                obj_mut(times, "headers").insert(key.into(), t.clone());
            }
            carried_headers = true;
        }
        if hot_o > in_o {
            let u = unified_mut(incoming);
            if let Some(w) = hot_u.get("official").and_then(|o| o.get(key)) {
                obj_mut(u, "official").insert(key.into(), w.clone());
            }
            if let Some(t) = hot_v["quota_observed_at"]["official"].get(key) {
                let times = obj_mut(u, "quota_observed_at");
                obj_mut(times, "official").insert(key.into(), t.clone());
            }
            if key != "7d_oi" {
                if let Some(w) = hot_u.get(key) {
                    u.insert(key.into(), w.clone());
                }
            }
        }
        if key == "7d_oi"
            && let Some(w) = hot_u.get(key)
            && stamp(w) > stamp(&in_v[key])
        {
            unified_mut(incoming).insert(key.into(), w.clone());
        }
    }
    let u = unified_mut(incoming);
    if parse_timestamp_ms(hot_v.get("updated_at")) > parse_timestamp_ms(u.get("updated_at")) {
        u.insert("updated_at".into(), hot_v["updated_at"].clone());
    }
    if parse_timestamp_ms(hot_v["official"].get("updated_at"))
        > parse_timestamp_ms(u.get("official").and_then(|o| o.get("updated_at")))
    {
        obj_mut(u, "official").insert("updated_at".into(), hot_v["official"]["updated_at"].clone());
    }
    if carried_headers {
        let headers = obj_mut(unified_mut(incoming), "headers");
        let hot_h = &hot_v["headers"];
        if stamp(hot_h) > parse_timestamp_ms(headers.get("sampled_at")) {
            headers.insert("sampled_at".into(), hot_h["sampled_at"].clone());
        }
        if parse_timestamp_ms(hot_h.get("exhausted_at"))
            > parse_timestamp_ms(headers.get("exhausted_at"))
        {
            headers.insert("exhausted_at".into(), hot_h["exhausted_at"].clone());
        }
        let rejected = ["5h", "7d"].iter().any(|k| {
            matches!(
                lower_or_empty(headers.get(*k).and_then(|w| w.get("status"))).as_str(),
                "rejected" | "rate_limited"
            )
        });
        if !rejected && headers.get("exhausted_at").is_some_and(|v| !v.is_null()) {
            headers.insert("exhausted_at".into(), Value::Null);
        }
    }
}
