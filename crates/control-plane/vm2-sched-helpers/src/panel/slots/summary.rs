//! `summarizeVm(rawVm, projectRoot, routing)` (src/lib/vm/vm-registry.mjs:180) for Claude and Codex
//! slots, and the small record readers it uses (`readVmTempPark`, `summarizeAutoStop`,
//! `activeHoursOf`, `resolveEffectiveSubscriptionExpiry`, `canClaudeResetCredits`, `vmOriginOf`, ...).

use super::js::{
    Obj, at, coalesce, date_parse, iso, num, number, or, or_null, path, string, string_or_empty,
    trim, truthy,
};
use super::quota::{is_pro_rate_limit_tier, manual_schedule_level_of, vm_quota_override_of};
use serde_json::{Map, Value, json};

/// `hasAccessPresence(claude)`.
pub fn has_access_presence(c: Option<&Value>) -> bool {
    [
        "has_access",
        "has_api_key",
        "access_token",
        "accessToken",
        "api_key",
        "apiKey",
    ]
    .iter()
    .any(|k| truthy(at(c, k)))
}

/// `hasRefreshPresence(claude)`.
pub fn has_refresh_presence(c: Option<&Value>) -> bool {
    ["has_refresh", "refresh_token", "refreshToken"]
        .iter()
        .any(|k| truthy(at(c, k)))
}

fn parse_temp_park_until_ms(raw: Option<&Value>) -> f64 {
    match raw {
        None | Some(Value::Null) => 0.0,
        Some(Value::String(s)) if s.is_empty() => 0.0,
        _ => {
            let n = number(raw);
            if n.is_finite() && n > 0.0 {
                return n.floor();
            }
            if let Some(Value::String(s)) = raw {
                if let Some(p) = date_parse(s) {
                    if p > 0.0 {
                        return p.floor();
                    }
                }
            }
            0.0
        }
    }
}

/// `readVmTempPark(vm, { now })` → `(until, reason)`.
pub fn read_vm_temp_park(vm: &Value, now: f64) -> (Value, Value) {
    let cu = parse_temp_park_until_ms(path(Some(vm), &["claude", "temp_unschedulable_until"]));
    let tu = parse_temp_park_until_ms(vm.get("temp_unschedulable_until"));
    let txt = |v: Option<&Value>| {
        let t = trim(&string_or_empty(v)).to_owned();
        if t.is_empty() { None } else { Some(t) }
    };
    let cr = txt(path(Some(vm), &["claude", "temp_unschedulable_reason"]));
    let tr = txt(vm.get("temp_unschedulable_reason"));
    let (until, reason) = if cu > now && tu > now {
        if cu >= tu {
            (cu, cr.or(tr))
        } else {
            (tu, tr.or(cr))
        }
    } else if cu > now {
        (cu, cr.or(tr))
    } else if tu > now {
        (tu, tr.or(cr))
    } else {
        (if cu != 0.0 { cu } else { tu }, cr.or(tr))
    };
    (
        if until > 0.0 { num(until) } else { Value::Null },
        reason.map(Value::String).unwrap_or(Value::Null),
    )
}

fn clean_detail(v: Option<&Value>) -> Option<String> {
    let raw = match v {
        None | Some(Value::Null) => return None,
        Some(Value::String(s)) => s.clone(),
        Some(Value::Object(_)) => string_or_empty(or(&[
            at(v, "message"),
            at(v, "detail"),
            at(v, "error"),
            at(v, "description"),
            at(v, "code"),
        ])),
        Some(other) => string(Some(other)),
    };
    let s = trim(&raw);
    if s.is_empty() {
        None
    } else {
        Some(String::from_utf16_lossy(
            &s.encode_utf16().take(300).collect::<Vec<u16>>(),
        ))
    }
}

fn to_iso_or_null(v: Option<&Value>) -> Option<String> {
    match v {
        Some(Value::String(s)) if !trim(s).is_empty() => date_parse(trim(s)).map(iso),
        Some(Value::Number(n)) => n
            .as_f64()
            .filter(|f| f.is_finite() && *f > 0.0)
            .map(|f| iso(f.floor())),
        _ => None,
    }
}

fn clamp_seconds(v: Option<&Value>, min: f64, max: f64, fallback: f64) -> f64 {
    let n = number(v);
    if !n.is_finite() || n <= 0.0 {
        return fallback;
    }
    let c = n.clamp(min, max);
    if c >= 1.0 { super::js::round(c) } else { c }
}

fn clean_str64(v: Option<&Value>) -> Option<String> {
    if !super::js::present(v) {
        return None;
    }
    let s = trim(&string(v)).to_owned();
    if s.is_empty() {
        None
    } else {
        Some(String::from_utf16_lossy(
            &s.encode_utf16().take(64).collect::<Vec<u16>>(),
        ))
    }
}

/// `sanitizeAutoStop(raw)` (dead-slot-reaper.mjs:282): the full normalized record.
pub fn sanitize_auto_stop(raw: Option<&Value>) -> Option<Value> {
    let Some(Value::Object(_)) = raw else {
        return None;
    };
    let state = match at(raw, "state") {
        Some(Value::String(s)) => trim(s).to_lowercase(),
        _ => String::new(),
    };
    if !matches!(state.as_str(), "pending" | "completed" | "cancelled") {
        return None;
    }
    let reason = match at(raw, "reason") {
        Some(Value::String(s)) => trim(s).to_lowercase(),
        _ => String::new(),
    };
    let ok_reason = !reason.is_empty()
        && reason.len() <= 64
        && reason.as_bytes()[0].is_ascii_alphanumeric()
        && reason.bytes().all(|c| {
            c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, b'.' | b'_' | b'-')
        });
    if !ok_reason {
        return None;
    }
    let detected = to_iso_or_null(at(raw, "detected_at"))?;
    let due = to_iso_or_null(at(raw, "due_at"))?;
    let attempts = match at(raw, "attempts") {
        Some(Value::Number(n)) => n
            .as_f64()
            .filter(|f| f.fract() == 0.0 && *f >= 0.0 && *f <= 9_007_199_254_740_991.0)
            .map(num),
        _ => None,
    }
    .unwrap_or(json!(0));
    let mut o = Obj::new();
    o.set("state", state)
        .set("reason", reason)
        .set("detected_at", detected)
        .set("due_at", due)
        .set(
            "delay_sec",
            num(clamp_seconds(
                at(raw, "delay_sec"),
                0.01,
                30.0 * 86_400.0,
                3600.0,
            )),
        )
        .set("attempts", attempts)
        .set(
            "last_attempt_at",
            to_iso_or_null(at(raw, "last_attempt_at")),
        )
        .set("last_error", clean_detail(at(raw, "last_error")))
        .set("stopped_at", to_iso_or_null(at(raw, "stopped_at")))
        .set("cancelled_at", to_iso_or_null(at(raw, "cancelled_at")));
    if let Some(d) = clean_detail(at(raw, "detail")) {
        o.set("detail", d);
    }
    if let Some(u) = to_iso_or_null(at(raw, "unschedulable_at")) {
        o.set("unschedulable_at", u);
    }
    if let Some(c) = clean_str64(at(raw, "cancelled_by")) {
        o.set("cancelled_by", c);
    }
    if let Some(c) = clean_str64(at(raw, "cancel_reason")) {
        o.set("cancel_reason", c);
    }
    Some(o.build())
}

/// `summarizeAutoStop(autoStop, now)` (dead-slot-reaper.mjs:420).
pub fn summarize_auto_stop(raw: Option<&Value>, now: f64) -> Value {
    let Some(Value::Object(_)) = raw else {
        return Value::Null;
    };
    let state = match at(raw, "state") {
        Some(Value::String(s)) => trim(s).to_lowercase(),
        _ => String::new(),
    };
    if !matches!(state.as_str(), "pending" | "completed" | "cancelled") {
        return Value::Null;
    }
    let reason = match at(raw, "reason") {
        Some(Value::String(s)) => trim(s).to_lowercase(),
        _ => String::new(),
    };
    let ok_reason = !reason.is_empty()
        && reason.len() <= 64
        && reason.as_bytes()[0].is_ascii_alphanumeric()
        && reason.bytes().all(|c| {
            c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, b'.' | b'_' | b'-')
        });
    if !ok_reason {
        return Value::Null;
    }
    let (Some(detected), Some(due)) = (
        to_iso_or_null(at(raw, "detected_at")),
        to_iso_or_null(at(raw, "due_at")),
    ) else {
        return Value::Null;
    };
    let remaining = if state == "pending" {
        let due_ms = date_parse(&due).unwrap_or(f64::NAN);
        if due_ms.is_finite() {
            num(((due_ms - now) / 1000.0).ceil().max(0.0))
        } else {
            json!(0)
        }
    } else {
        Value::Null
    };
    let attempts = match at(raw, "attempts") {
        Some(Value::Number(n)) => n
            .as_f64()
            .filter(|f| f.fract() == 0.0 && *f >= 0.0 && *f <= 9_007_199_254_740_991.0)
            .map(num),
        _ => None,
    }
    .unwrap_or(json!(0));
    json!({
        "state": state,
        "reason": reason,
        "detected_at": detected,
        "due_at": due,
        "remaining_sec": remaining,
        "stopped_at": to_iso_or_null(at(raw, "stopped_at")),
        "cancelled_at": to_iso_or_null(at(raw, "cancelled_at")),
        "attempts": attempts,
        "last_error": clean_detail(at(raw, "last_error")),
    })
}

fn minutes_of(v: Option<&Value>) -> Option<u32> {
    let s = trim(&string_or_empty(v)).to_owned();
    let b = s.as_bytes();
    if b.len() != 5 || b[2] != b':' {
        return None;
    }
    let h: u32 = s[0..2].parse().ok()?;
    let m: u32 = s[3..5].parse().ok()?;
    if !b[0..2].iter().chain(&b[3..5]).all(u8::is_ascii_digit) || h > 23 || m > 59 {
        return None;
    }
    Some(h * 60 + m)
}

fn hhmm(m: u32) -> String {
    format!("{:02}:{:02}", m / 60, m % 60)
}

fn normalize_days(raw: Option<&Value>) -> Option<Vec<i64>> {
    let Some(Value::Array(a)) = raw else {
        return None;
    };
    let mut out: Vec<i64> = Vec::new();
    for d in a {
        let n = number(Some(d));
        if n.fract() == 0.0 && (0.0..=6.0).contains(&n) && !out.contains(&(n as i64)) {
            out.push(n as i64);
        }
    }
    if out.is_empty() {
        return None;
    }
    out.sort_unstable();
    Some(out)
}

/// `validTimezone(value)`.
pub fn valid_timezone(v: Option<&Value>) -> Option<String> {
    let s = string_or_empty(v);
    let z = vm2_core::routing::tz::valid_timezone_str(&s);
    if z.is_empty() { None } else { Some(z) }
}

/// `activeHoursOf(rawRecord)` (raw record: `policy.active_hours`).
pub fn active_hours_of(vm: &Value) -> Value {
    let raw = if vm.get("policy").is_some_and(|p| truthy(Some(p))) {
        path(Some(vm), &["policy", "active_hours"])
    } else {
        vm.get("active_hours")
    };
    let Some(Value::Object(_)) = raw else {
        return Value::Null;
    };
    let (Some(start), Some(end)) = (minutes_of(at(raw, "start")), minutes_of(at(raw, "end")))
    else {
        return Value::Null;
    };
    if start == end {
        return Value::Null;
    }
    let mut o = Obj::new();
    o.set("start", hhmm(start)).set("end", hhmm(end));
    if let Some(z) = valid_timezone(at(raw, "timezone")) {
        o.set("timezone", z);
    }
    if let Some(d) = normalize_days(at(raw, "days")) {
        o.set("days", json!(d));
    }
    o.build()
}

/// `evaluateActiveHours(config, now, fallbackTz)` → `(active, until)`.
pub fn evaluate_active_hours(
    config: &Value,
    now: f64,
    fallback_tz: Option<&Value>,
) -> (bool, Option<f64>) {
    let (Some(s), Some(e)) = (
        minutes_of(config.get("start")),
        minutes_of(config.get("end")),
    ) else {
        return (true, None);
    };
    if s == e {
        return (true, None);
    }
    let days = normalize_days(config.get("days"));
    let zone_name = valid_timezone(config.get("timezone"))
        .or_else(|| valid_timezone(fallback_tz))
        .unwrap_or_else(|| "UTC".to_owned());
    let z = super::tz::zone(&zone_name);
    let now_i = now as i64;
    let parts = super::tz::zoned_parts(&z, now_i);
    let wall_of = |ms: i64| {
        let (y, m, d, h, mi, _) = super::tz::zoned_parts(&z, ms);
        date_utc(y, m, d, h, mi)
    };
    let offset_at = |ms: i64| wall_of(ms) - ms.div_euclid(60_000) * 60_000;
    let hour = 3_600_000i64;
    let day_ms = 86_400_000i64;
    let weekday_of = |off: i64| -> i64 {
        let days_ = days_from_civil(parts.0, parts.1, parts.2 + off);
        (days_ + 4).rem_euclid(7)
    };
    let allowed = |off: i64| days.as_ref().is_none_or(|d| d.contains(&weekday_of(off)));
    let wall_to_instant = |wall: i64| -> i64 {
        let early = wall - offset_at(wall - day_ms);
        let late = wall - offset_at(wall + day_ms);
        let hits: Vec<i64> = [early, late]
            .into_iter()
            .filter(|ms| wall_of(*ms) == wall)
            .collect();
        if let Some(m) = hits.iter().min() {
            return *m;
        }
        let (mut lo, mut hi) = (early.min(late), early.max(late));
        while hi - lo > 60_000 {
            let mid = lo + ((hi - lo) / 120_000) * 60_000;
            if wall_of(mid) >= wall {
                hi = mid;
            } else {
                lo = mid;
            }
        }
        hi
    };
    let window_on = |off: i64| -> (bool, i64, i64) {
        let day = date_utc(parts.0, parts.1, parts.2 + off, 0, 0);
        let end_day = if s > e { day + day_ms } else { day };
        (
            allowed(off),
            wall_to_instant(day + i64::from(s) * 60_000),
            wall_to_instant(end_day + i64::from(e) * 60_000),
        )
    };
    let stable = offset_at(now_i - 36 * hour) == offset_at(now_i + 36 * hour);
    let active = if stable {
        let t = (parts.3 * 60 + parts.4) as u32;
        let overnight = s > e;
        let in_window = if overnight {
            t >= s || t < e
        } else {
            t >= s && t < e
        };
        let start_off = if overnight && t < e { -1 } else { 0 };
        in_window && allowed(start_off)
    } else {
        [-1, 0].iter().any(|off| {
            let (ok, st, en) = window_on(*off);
            ok && (st as f64) <= now && now < en as f64
        })
    };
    if active {
        return (true, None);
    }
    for off in 0..=8 {
        let (ok, st, _) = window_on(off);
        if ok && st as f64 > now {
            return (false, Some(st as f64));
        }
    }
    (false, Some(now + day_ms as f64))
}

fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let ym = y * 12 + (m - 1);
    let (y, m) = (ym.div_euclid(12), ym.rem_euclid(12) + 1);
    let yy = if m <= 2 { y - 1 } else { y };
    let era = yy.div_euclid(400);
    let yoe = yy - era * 400;
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468 + (d - 1)
}

/// `Date.UTC(y, m-1, d, h, mi)` with day overflow.
fn date_utc(y: i64, m: i64, d: i64, h: i64, mi: i64) -> i64 {
    days_from_civil(y, m, d) * 86_400_000 + h * 3_600_000 + mi * 60_000
}

/// `activeHoursZoneOf(config, vm)`.
pub fn active_hours_zone_of(config: &Value, vm: &Value) -> String {
    valid_timezone(config.get("timezone"))
        .or_else(|| valid_timezone(vm.get("timezone")))
        .unwrap_or_else(|| "UTC".into())
}

fn normalize_subscription_type(v: Option<&Value>) -> Value {
    let k = trim(&string_or_empty(v)).to_lowercase();
    if matches!(k.as_str(), "free" | "pro" | "max" | "team" | "enterprise") {
        json!(k)
    } else {
        Value::Null
    }
}

fn normalize_subscription_account_key(v: Option<&Value>) -> Option<String> {
    let Some(Value::String(s)) = v else {
        return None;
    };
    let t = trim(s);
    if t.is_empty() || t.encode_utf16().count() > 254 {
        return None;
    }
    Some(if t.contains('@') {
        t.to_lowercase()
    } else {
        t.to_owned()
    })
}

pub(super) fn credential_mode(raw: Option<&Value>) -> &'static str {
    let s = trim(&string_or_empty(raw)).to_lowercase().replace('_', "-");
    match s.as_str() {
        "official-setup-token" | "office-setup-token" | "claude-setup-token" | "inference" => {
            "official-setup-token"
        }
        "setup-token" => "setup-token",
        "apikey" | "api-key" | "console" | "console-key" => "apikey",
        _ => "oauth",
    }
}

/// `canClaudeResetCredits(vm, { hasToken })` for a Claude record.
fn can_claude_reset_credits(vm: &Value, has_token: bool) -> bool {
    let mode = credential_mode(or(&[
        vm.get("credential_mode"),
        path(Some(vm), &["claude", "mode"]),
        vm.get("claude_mode"),
    ]));
    if mode == "apikey" || mode == "official-setup-token" {
        return false;
    }
    if !has_token {
        return false;
    }
    let scopes = match path(Some(vm), &["claude", "scopes"]) {
        Some(Value::Array(a)) => a
            .iter()
            .map(|v| string(Some(v)))
            .collect::<Vec<_>>()
            .join(" "),
        _ => String::new(),
    };
    let parts: Vec<String> = [
        string_or_empty(path(Some(vm), &["claude", "scope"])),
        scopes,
        string_or_empty(vm.get("oauth_scope")),
    ]
    .into_iter()
    .filter(|s| !s.is_empty())
    .collect();
    let scope = parts.join(" ");
    if scope
        .split(|c: char| super::js::is_js_space(c))
        .any(|w| w == "user:profile")
    {
        return true;
    }
    mode != "setup-token"
}

/// `vmOriginOf(vm)`.
pub fn vm_origin_of(vm: &Value) -> &'static str {
    match trim(&string_or_empty(vm.get("origin"))) {
        "admin_assigned" => "admin_assigned",
        "user_created" => "user_created",
        "platform" => "platform",
        _ => {
            if normalize_owner(vm.get("owner_user_id")).is_some() {
                "admin_assigned"
            } else {
                "platform"
            }
        }
    }
}

/// `normalizeOwnerId(id)`.
pub fn normalize_owner(v: Option<&Value>) -> Option<String> {
    let s = trim(&string_or_empty(v)).to_owned();
    if s.is_empty() { None } else { Some(s) }
}

fn shallow(v: Option<&Value>) -> Value {
    match v {
        Some(Value::Object(m)) => Value::Object(m.clone()),
        _ => Value::Null,
    }
}

/// `toPublicSlotMachineProfile(profile)` (identity/slot-machine-profile.mjs:1468).
fn public_machine_profile(p: &Value) -> Value {
    let Value::Object(m) = p else {
        return Value::Null;
    };
    let non_linux = p.get("os_family").and_then(Value::as_str) != Some("linux");
    let mut out = Map::new();
    for (k, v) in m {
        if matches!(
            k.as_str(),
            "tool_id_seed" | "session_id_seed" | "cwd_seed" | "account_key"
        ) {
            continue;
        }
        if non_linux && k.starts_with("linux_") {
            continue;
        }
        if k == "git_persona" {
            if let Value::Object(g) = v {
                let mut g = g.clone();
                g.remove("feistel_seed");
                out.insert(k.clone(), Value::Object(g));
                continue;
            }
        }
        if k == "hardware" {
            if let Value::Object(h) = v {
                let mut h = h.clone();
                if let Some(Value::Object(d)) = h.get("dmi").cloned() {
                    h.insert("dmi".into(), Value::Object(d));
                }
                out.insert(k.clone(), Value::Object(h));
                continue;
            }
        }
        out.insert(k.clone(), v.clone());
    }
    Value::Object(out)
}

/// `effectiveSlotWeight(policy)`.
pub(crate) fn effective_slot_weight(policy: Option<&Value>) -> Value {
    let w = at(policy, "weight");
    if w == Some(&json!(1)) && at(policy, "weightPinned") != Some(&Value::Bool(true)) {
        return json!(10);
    }
    coalesce(&[w]).cloned().unwrap_or(json!(10))
}

fn is_codex_label(v: &str) -> bool {
    matches!(
        v,
        "openai" | "codex" | "codex_vm" | "openai_oauth" | "gpt" | "chatgpt"
    )
}

fn is_claude_label(v: &str) -> bool {
    matches!(v, "anthropic" | "claude" | "claude_vm")
}

/// `isCodexVm(vm)` on `serde_json::Value` (parity with `vm2_slot::kind::is_codex_vm`).
pub fn is_codex_vm_val(vm: &Value) -> bool {
    let label = |k: &str| trim(&string_or_empty(vm.get(k))).to_lowercase();
    let platform = label("platform");
    let family = label("family");
    let mut kind = label("kind");
    if kind.is_empty() {
        kind = label("credential_kind");
    }
    if kind.is_empty() {
        kind = label("node_type");
    }
    if is_codex_label(&platform) || is_codex_label(&family) || is_codex_label(&kind) {
        return true;
    }
    if is_claude_label(&platform) || is_claude_label(&family) || is_claude_label(&kind) {
        return false;
    }
    if vm.get("codex_kernel") == Some(&Value::Bool(true))
        || (matches!(vm.get("codex"), Some(Value::Object(_) | Value::Array(_)))
            && !truthy(vm.get("claude")))
    {
        return true;
    }
    if label("inference_engine") == "codex" {
        return true;
    }
    let rt_ck = path(Some(vm), &["runtime", "codex_kernel"]);
    if rt_ck == Some(&Value::Bool(true)) || trim(&string_or_empty(rt_ck)) == "1" {
        return true;
    }
    false
}

/// `codexWindowOverride(vm)` (`src/lib/pool/openai-quota-policy.mjs:121`, #4053):
/// `limit_5h` / `limit_7d` in `[0.3, 1.0]` and optional `daily_image_limit` in `0..=100000`.
pub fn codex_window_override(vm: &Value) -> Option<Value> {
    let raw = path(Some(vm), &["policy", "quota"])
        .filter(|v| v.is_object())
        .or_else(|| vm.get("quota_override").filter(|v| v.is_object()))?;
    let mut out = Map::new();
    for key in ["limit_5h", "limit_7d"] {
        if let Some(Value::Number(n)) = raw.get(key) {
            if let Some(f) = n.as_f64() {
                if f.is_finite() && (0.3..=1.0).contains(&f) {
                    out.insert(key.to_owned(), num(f));
                }
            }
        }
    }
    if let Some(Value::Number(n)) = raw.get("daily_image_limit") {
        if let Some(f) = n.as_f64() {
            if f.is_finite() && f.fract() == 0.0 && (0.0..=100_000.0).contains(&f) {
                out.insert("daily_image_limit".to_owned(), num(f));
            }
        }
    }
    if out.is_empty() {
        None
    } else {
        Some(Value::Object(out))
    }
}

/// `normalizeOpenAIQuotaPolicy(raw)` (`src/lib/pool/openai-quota-policy.mjs:55`).
pub fn normalize_openai_quota_policy(raw: Option<&Value>) -> Value {
    let src = raw.filter(|v| v.is_object());
    let ratio = |k: &str, def: f64| -> f64 {
        match at(src, k) {
            Some(Value::Number(n)) => n
                .as_f64()
                .filter(|f| f.is_finite())
                .map(|f| f.clamp(0.3, 1.0))
                .unwrap_or(def),
            _ => def,
        }
    };
    let int_clamp = |k: &str, min: f64, max: f64, def: f64| -> f64 {
        match at(src, k) {
            Some(Value::Number(n)) => n
                .as_f64()
                .filter(|f| f.is_finite() && f.fract() == 0.0)
                .map(|f| f.clamp(min, max))
                .unwrap_or(def),
            _ => def,
        }
    };
    let mut result = json!({
        "limit_5h": num(ratio("limit_5h", 1.0)),
        "limit_7d": num(ratio("limit_7d", 1.0)),
        "max_concurrency": num(int_clamp("max_concurrency", 1.0, 256.0, vm2_core::routing::capacity::STANDARD["openai_plus"]["max_concurrency"].as_f64().expect("standard concurrency"))),
        "max_rpm": num(int_clamp("max_rpm", 0.0, 1_000_000.0, 0.0)),
        "max_sessions": num(int_clamp("max_sessions", 0.0, 256.0, 0.0)),
    });
    if let Some(value) = at(src, "new_session_ratio")
        .and_then(Value::as_f64)
        .filter(|v| (0.3..=1.0).contains(v))
    {
        result["new_session_ratio"] = num(value);
    }
    if let Some(value) = at(src, "daily_session_limit")
        .and_then(Value::as_f64)
        .filter(|v| v.fract() == 0.0 && (1.0..=100000.0).contains(v))
    {
        result["daily_session_limit"] = num(value);
    }
    if let Some(value) = at(src, "daily_image_limit")
        .and_then(Value::as_f64)
        .filter(|v| v.fract() == 0.0 && (1.0..=100000.0).contains(v))
    {
        result["daily_image_limit"] = num(value);
    }
    if let Some(pg) = at(src, "prefill_guard").and_then(Value::as_object) {
        result["prefill_guard"] = Value::Object(pg.clone());
    }
    result
}

/// `effectiveOpenAIPolicy(vm, globalPolicy)` (`src/lib/pool/openai-quota-policy.mjs:161`).
pub fn effective_openai_policy(vm: &Value, global_raw: Option<&Value>) -> Value {
    let global = normalize_openai_quota_policy(global_raw);
    let policy = vm.get("policy");
    let int_ge0 = |v: Option<&Value>| -> Option<f64> {
        match v {
            Some(Value::Number(n)) => n
                .as_f64()
                .filter(|f| f.is_finite() && f.fract() == 0.0 && *f >= 0.0),
            _ => None,
        }
    };
    let g_conc = number(global.get("max_concurrency"));
    let g_rpm = number(global.get("max_rpm"));
    let g_sess = number(global.get("max_sessions"));

    let raw_conc = coalesce(&[at(policy, "maxConcurrency"), vm.get("max_concurrency")]);
    let own_conc = coalesce(&[
        at(policy, "concurrencyOverride"),
        vm.get("concurrency_override"),
        vm.get("max_concurrency_override"),
    ]);
    let max_concurrency = if own_conc != Some(&Value::Bool(false)) {
        match int_ge0(raw_conc) {
            Some(n) if n > 0.0 => n,
            _ => g_conc,
        }
    } else {
        g_conc
    };

    let raw_rpm = coalesce(&[at(policy, "maxRpm"), vm.get("max_rpm")]);
    let own_rpm = coalesce(&[
        at(policy, "rpmOverride"),
        vm.get("rpm_override"),
        vm.get("max_rpm_override"),
    ]);
    let max_rpm = if own_rpm != Some(&Value::Bool(false)) {
        int_ge0(raw_rpm).unwrap_or(g_rpm)
    } else {
        g_rpm
    };

    let raw_sess = coalesce(&[at(policy, "maxSessions"), vm.get("max_sessions")]);
    let own_sess = coalesce(&[
        at(policy, "sessionsOverride"),
        vm.get("max_sessions_override"),
    ]);
    let max_sessions = if own_sess != Some(&Value::Bool(false)) {
        int_ge0(raw_sess).unwrap_or(g_sess)
    } else {
        g_sess
    };

    let conc_override = at(policy, "concurrencyOverride") == Some(&Value::Bool(true))
        || vm.get("max_concurrency_override") == Some(&Value::Bool(true))
        || vm.get("concurrency_override") == Some(&Value::Bool(true))
        || (at(policy, "concurrencyOverride").is_none_or(Value::is_null)
            && int_ge0(at(policy, "maxConcurrency")).is_some_and(|n| n > 0.0));

    let rpm_override = at(policy, "rpmOverride") == Some(&Value::Bool(true))
        || vm.get("max_rpm_override") == Some(&Value::Bool(true))
        || vm.get("rpm_override") == Some(&Value::Bool(true))
        || (at(policy, "rpmOverride").is_none_or(Value::is_null)
            && int_ge0(at(policy, "maxRpm")).is_some_and(|n| n != g_rpm));

    let sess_override = at(policy, "sessionsOverride") == Some(&Value::Bool(true))
        || vm.get("max_sessions_override") == Some(&Value::Bool(true))
        || (at(policy, "sessionsOverride").is_none_or(Value::is_null)
            && int_ge0(at(policy, "maxSessions")).is_some_and(|n| n > 0.0));

    let mut out = Map::new();
    if let Some(Value::Object(ov)) = codex_window_override(vm) {
        for (k, v) in ov {
            out.insert(k, v);
        }
    }
    out.insert("max_concurrency".into(), num(max_concurrency));
    out.insert("max_rpm".into(), num(max_rpm));
    out.insert("max_sessions".into(), num(max_sessions));
    out.insert("concurrency_override".into(), Value::Bool(conc_override));
    out.insert("rpm_override".into(), Value::Bool(rpm_override));
    out.insert("sessions_override".into(), Value::Bool(sess_override));
    Value::Object(out)
}

fn codex_quota_util(quota: Option<&Value>, key: &str, pct_key: &str) -> Value {
    if let Some(v) = at(quota, key).filter(|v| !v.is_null()) {
        return v.clone();
    }
    if let Some(Value::Number(n)) = at(quota, pct_key) {
        if let Some(p) = n.as_f64().filter(|f| f.is_finite()) {
            return num((p / 100.0).clamp(0.0, 1.0));
        }
    }
    Value::Null
}

pub(super) fn verified_claude_profile(claude: &Value) -> Option<&Value> {
    let profile = claude.get("subscription_profile")?;
    (truthy(profile.get("account_uuid"))
        && truthy(profile.get("org_uuid"))
        && profile.get("account_uuid") == claude.get("account_uuid")
        && profile.get("org_uuid") == claude.get("org_uuid"))
    .then_some(profile)
}

/// `summarizeVm(raw)` for Claude and Codex slots (vm-registry.mjs:180-373).
pub fn summarize_vm(vm: &Value, now: f64) -> Value {
    summarize_vm_with_routing(vm, now, None)
}

/// `summarizeVm(raw, projectRoot, routing)` with optional routing config for Codex inherited policy.
pub fn summarize_vm_with_routing(vm: &Value, now: f64, routing: Option<&Value>) -> Value {
    let is_codex = is_codex_vm_val(vm);
    let c = vm.get("claude");
    let cx = vm.get("codex");
    let (park_until, park_reason) = read_vm_temp_park(vm, now);
    let verified = if let Some(profile) = c.filter(|_| !is_codex).and_then(verified_claude_profile)
    {
        json!({
            "subscription_type": profile.get("subscription_type"),
            "rate_limit_tier": profile.get("rate_limit_tier"),
            "seat_tier": profile.get("seat_tier"),
        })
    } else {
        Value::Null
    };
    let manual_at = match vm.get("subscription_expires_at") {
        Some(Value::String(s)) if !trim(s).is_empty() => Some(trim(s).to_owned()),
        _ => None,
    };
    let saved = normalize_subscription_account_key(vm.get("subscription_expires_account"));
    let oauth_sub_until = if is_codex {
        or_null(&[
            at(cx, "chatgpt_subscription_active_until"),
            vm.get("chatgpt_subscription_active_until"),
        ])
    } else {
        Value::Null
    };
    let live_key = if is_codex {
        [
            at(cx, "chatgpt_account_id"),
            at(cx, "account_id"),
            at(cx, "email"),
            vm.get("email"),
        ]
        .iter()
        .find_map(|v| normalize_subscription_account_key(*v))
    } else {
        [at(c, "account_uuid"), at(c, "email"), vm.get("email")]
            .iter()
            .find_map(|v| normalize_subscription_account_key(*v))
    };
    let (sub_at, sub_src) = match manual_at {
        Some(m) if saved.is_none() || live_key == saved => (json!(m), json!("manual")),
        _ if !oauth_sub_until.is_null() => (oauth_sub_until.clone(), json!("oauth")),
        _ => (Value::Null, Value::Null),
    };
    let has_token = if is_codex {
        has_access_presence(cx) || truthy(at(cx, "has_token")) || truthy(vm.get("has_token"))
    } else {
        has_access_presence(c)
    };
    let has_refresh = if is_codex {
        has_refresh_presence(cx) || truthy(vm.get("has_refresh"))
    } else {
        has_refresh_presence(c)
    };
    let global_openai = normalize_openai_quota_policy(path(routing, &["codex", "quota"]));
    let openai_eff = if is_codex {
        Some(effective_openai_policy(vm, Some(&global_openai)))
    } else {
        None
    };
    let codex_usage = if is_codex {
        or_null(&[at(cx, "usage"), vm.get("codex_usage")])
    } else {
        Value::Null
    };
    let codex_quota = if is_codex {
        codex_usage.get("quota")
    } else {
        None
    };
    let ki = vm.get("kernel_installation");
    let kernel_installation = if truthy(ki) {
        let mut o = Obj::new();
        o.opt("kernel", at(ki, "kernel").cloned());
        o.set(
            "version",
            coalesce(&[at(ki, "version")])
                .cloned()
                .unwrap_or(Value::Null),
        );
        if truthy(at(ki, "payload_tag")) {
            o.set(
                "payload_tag",
                at(ki, "payload_tag").cloned().unwrap_or_default(),
            );
        }
        if let Some(Value::Array(a)) = at(ki, "capabilities") {
            if !a.is_empty() {
                o.set("capabilities", Value::Array(a.clone()));
            }
        }
        if super::js::is_integer(at(ki, "kernel_generation")) {
            o.set(
                "kernel_generation",
                at(ki, "kernel_generation").cloned().unwrap_or_default(),
            );
        }
        if truthy(at(ki, "transport")) {
            o.set(
                "transport",
                at(ki, "transport").cloned().unwrap_or_default(),
            );
        }
        o.opt("installed_at", at(ki, "installed_at").cloned());
        o.build()
    } else {
        Value::Null
    };
    let policy = vm.get("policy");
    let allowed_models = match at(policy, "allowed_models") {
        Some(Value::Array(a)) if !a.is_empty() => {
            let v: Vec<Value> = a
                .iter()
                .map(|x| trim(&string_or_empty(Some(x))).to_owned())
                .filter(|s| !s.is_empty())
                .map(Value::String)
                .collect();
            Value::Array(v)
        }
        _ => Value::Null,
    };
    let proxy = match vm.get("proxy") {
        Some(p) if truthy(Some(p)) => {
            let mut m = super::js::clone_obj(Some(p));
            let pw = if truthy(p.get("password")) {
                json!("***")
            } else {
                coalesce(&[p.get("password")])
                    .cloned()
                    .unwrap_or(Value::Null)
            };
            m.insert("password".into(), pw);
            Value::Object(m)
        }
        _ => Value::Null,
    };
    let slot_code = match vm.get("slot_code") {
        Some(Value::String(s)) if !trim(s).is_empty() => json!(trim(s)),
        _ => Value::Null,
    };
    let slot_seq = match vm.get("slot_seq") {
        Some(v) if super::js::is_integer(Some(v)) && number(Some(v)) >= 1.0 => v.clone(),
        _ => Value::Null,
    };
    let oauth_registration = if at(c, "oauth_registration").and_then(Value::as_str)
        == Some("console")
        || (!truthy(at(c, "oauth_registration"))
            && matches!(
                at(c, "source").and_then(Value::as_str),
                Some("claude-setup-token" | "oauth-setup-token")
            )) {
        "console"
    } else {
        "oauth"
    };
    let unsched = match vm.get("unschedulable") {
        Some(Value::Object(m)) => Value::Object(m.clone()),
        v => or_null(&[v]),
    };
    let hold = match vm.get("schedule_hold") {
        Some(Value::Object(m)) => Value::Object(m.clone()),
        v => or_null(&[v]),
    };
    let mut o = Obj::new();
    o.opt("id", vm.get("id").cloned())
        .opt("name", vm.get("name").cloned())
        .set("slot_code", slot_code)
        .set("slot_seq", slot_seq)
        .set(
            "status",
            or(&[vm.get("status")])
                .filter(|v| truthy(Some(v)))
                .cloned()
                .unwrap_or(json!("unknown")),
        )
        .set("kernel", or_null(&[vm.get("kernel")]))
        .set("runtime_type", runtime_kind(vm))
        .set(
            "migration_pending",
            matches!(
                path(Some(vm), &["slot_migration", "status"]).and_then(Value::as_str),
                Some("running" | "needs_attention")
            ),
        )
        .set("machine", shallow(vm.get("machine")))
        .set("inference_engine", or_null(&[vm.get("inference_engine")]))
        .set("persona_preset", or_null(&[vm.get("persona_preset")]))
        .set("dataplane", or_null(&[vm.get("dataplane")]))
        .set(
            "crag_kernel_version",
            or_null(&[vm.get("crag_kernel_version")]),
        );
    if truthy(vm.get("shm_profile")) {
        o.set("shm_profile", vm["shm_profile"].clone());
    }
    if let Some(b @ Value::Bool(_)) = vm.get("native_multisession") {
        o.set("native_multisession", b.clone());
    }
    if truthy(vm.get("native_multisession_memory")) {
        o.set(
            "native_multisession_memory",
            vm["native_multisession_memory"].clone(),
        );
    }
    o.set("kernel_installation", kernel_installation)
        .set("seed_policy", shallow(vm.get("seed_policy")))
        .set("region", or_null(&[vm.get("region"), vm.get("zone")]))
        .set("node_id", or_null(&[vm.get("node_id")]))
        .set("note", or_null(&[vm.get("note")]))
        .set("platform", if is_codex { "openai" } else { "anthropic" })
        .set("family", if is_codex { "codex" } else { "claude" })
        .set("codex_kernel", is_codex)
        .set(
            "email",
            if is_codex {
                or_null(&[at(cx, "email"), vm.get("email")])
            } else {
                or_null(&[at(c, "email"), vm.get("email")])
            },
        )
        .set(
            "account_uuid",
            if is_codex {
                Value::Null
            } else {
                or_null(&[at(c, "account_uuid")])
            },
        )
        .set(
            "org_uuid",
            if is_codex {
                or_null(&[
                    at(cx, "chatgpt_account_id"),
                    at(cx, "account_id"),
                    vm.get("org_uuid"),
                ])
            } else {
                or_null(&[at(c, "org_uuid")])
            },
        )
        .set("has_token", has_token)
        .set(
            "expires_at",
            if is_codex {
                or_null(&[at(cx, "expires_at"), vm.get("expires_at")])
            } else {
                or_null(&[at(c, "expires_at")])
            },
        )
        .set(
            "refreshed_at",
            if is_codex {
                or_null(&[
                    path(cx, &["usage", "snapshot", "updated_at"]),
                    path(cx, &["usage", "updated_at"]),
                    at(cx, "refreshed_at"),
                    vm.get("refreshed_at"),
                ])
            } else {
                or_null(&[at(c, "refreshed_at")])
            },
        )
        .set(
            "oauth_source",
            if is_codex {
                json!("codex-credentials")
            } else {
                or_null(&[at(c, "source")])
            },
        )
        .set(
            "oauth_registration",
            if is_codex {
                "oauth"
            } else {
                oauth_registration
            },
        )
        .set(
            "credential_mode",
            if is_codex {
                json!("oauth")
            } else {
                or(&[at(c, "mode")])
                    .filter(|v| truthy(Some(v)))
                    .cloned()
                    .unwrap_or(json!("oauth"))
            },
        )
        .set(
            "can_claude_reset",
            !is_codex && can_claude_reset_credits(vm, has_token),
        )
        .set(
            "auth_scheme",
            if is_codex {
                Value::Null
            } else {
                or_null(&[at(c, "auth_scheme")])
            },
        )
        .set(
            "account_tier_source",
            if is_codex {
                Value::Null
            } else {
                or_null(&[at(c, "account_tier_source")])
            },
        )
        .set("has_refresh", has_refresh)
        .set(
            "refresh_error",
            if is_codex {
                or_null(&[at(cx, "refresh_error"), vm.get("refresh_error")])
            } else {
                or_null(&[at(c, "refresh_error")])
            },
        )
        .set(
            "account_tier",
            if is_codex {
                json!("codex")
            } else if truthy(at(c, "account_tier")) {
                at(c, "account_tier").cloned().unwrap_or_default()
            } else if has_token {
                json!("pro")
            } else {
                Value::Null
            },
        )
        .set(
            "subscription_type",
            if is_codex {
                Value::Null
            } else {
                normalize_subscription_type(at(c, "subscription_type"))
            },
        )
        .set("verified_subscription", verified)
        .set(
            "rate_limit_tier",
            if is_codex {
                Value::Null
            } else {
                or_null(&[at(c, "rate_limit_tier")])
            },
        )
        .set("has_session_key", false)
        .set(
            "max_concurrency",
            if let Some(ref eff) = openai_eff {
                eff.get("max_concurrency").cloned().unwrap_or(json!(2))
            } else {
                coalesce(&[at(policy, "maxConcurrency")])
                    .cloned()
                    .unwrap_or(json!(2))
            },
        )
        .set(
            "max_concurrency_override",
            if let Some(ref eff) = openai_eff {
                eff.get("concurrency_override") == Some(&Value::Bool(true))
            } else {
                at(policy, "concurrencyOverride") == Some(&Value::Bool(true))
            },
        )
        .set(
            "max_rpm",
            if let Some(ref eff) = openai_eff {
                eff.get("max_rpm").cloned().unwrap_or(json!(0))
            } else {
                coalesce(&[at(policy, "maxRpm")])
                    .cloned()
                    .unwrap_or(json!(0))
            },
        )
        .set(
            "max_rpm_override",
            if let Some(ref eff) = openai_eff {
                eff.get("rpm_override") == Some(&Value::Bool(true))
            } else {
                at(policy, "rpmOverride") == Some(&Value::Bool(true))
            },
        )
        .set(
            "max_sessions",
            if let Some(ref eff) = openai_eff {
                eff.get("max_sessions").cloned().unwrap_or(json!(0))
            } else {
                Value::Null
            },
        )
        .set(
            "max_sessions_override",
            openai_eff
                .as_ref()
                .is_some_and(|eff| eff.get("sessions_override") == Some(&Value::Bool(true))),
        )
        .set(
            "session_slots",
            if is_codex {
                Value::Null
            } else {
                coalesce(&[at(policy, "sessionSlots")])
                    .cloned()
                    .unwrap_or(Value::Null)
            },
        )
        .set(
            "session_slots_override",
            !is_codex && at(policy, "sessionSlotsOverride") == Some(&Value::Bool(true)),
        )
        .set(
            "max_primary_sessions",
            at(policy, "maxPrimarySessions")
                .cloned()
                .unwrap_or(Value::Null),
        )
        .set(
            "max_primary_sessions_override",
            at(policy, "maxPrimarySessionsOverride") == Some(&Value::Bool(true)),
        )
        .set(
            "max_subagents_per_session",
            at(policy, "maxSubagentsPerSession")
                .cloned()
                .unwrap_or(Value::Null),
        )
        .set(
            "max_subagents_per_session_override",
            at(policy, "maxSubagentsPerSessionOverride") == Some(&Value::Bool(true)),
        )
        .set(
            "scheduling_inherited",
            if is_codex {
                json!({
                    "max_concurrency": global_openai["max_concurrency"],
                    "max_rpm": global_openai["max_rpm"],
                    "max_sessions": global_openai["max_sessions"],
                    "session_slots": null,
                })
            } else {
                Value::Null
            },
        )
        .set(
            "quota_override",
            if is_codex {
                codex_window_override(vm).unwrap_or(Value::Null)
            } else {
                vm_quota_override_of(Some(vm)).unwrap_or(Value::Null)
            },
        )
        .set("allowed_models", allowed_models)
        .set("weight", effective_slot_weight(policy))
        .set(
            "schedule_level_manual",
            manual_schedule_level_of(Some(vm))
                .filter(|_| !is_codex)
                .map(num)
                .unwrap_or(Value::Null),
        )
        .set("active_hours", active_hours_of(vm))
        .set("timezone", or_null(&[vm.get("timezone")]))
        .set(
            "timezone_source",
            or(&[vm.get("timezone_source")])
                .filter(|v| truthy(Some(v)))
                .cloned()
                .unwrap_or(json!("auto")),
        )
        .set("locale", or_null(&[vm.get("locale")]))
        .set("proxy", proxy)
        .set(
            "claude_code_version",
            or_null(&[vm.get("claude_code_version")]),
        )
        .set(
            "stats",
            match vm.get("stats") {
                Some(Value::Object(m)) => Value::Object(m.clone()),
                _ => json!({}),
            },
        )
        .set("fingerprint", shallow(vm.get("fingerprint")));
    if !is_codex && truthy(vm.get("machine_profile")) {
        o.set(
            "machine_profile",
            public_machine_profile(&vm["machine_profile"]),
        );
    }
    let codex_quota_policy = if let Some(ref eff) = openai_eff {
        let mut qp = global_openai.as_object().cloned().unwrap_or_default();
        if let Some(em) = eff.as_object() {
            for (k, v) in em {
                qp.insert(k.clone(), v.clone());
            }
        }
        qp.insert("reason".into(), Value::Null);
        qp.insert("restricted_until".into(), Value::Null);
        Value::Object(qp)
    } else {
        Value::Null
    };
    o.set(
        "schedulable",
        vm.get("schedulable") != Some(&Value::Bool(false)),
    )
    .set(
        "schedule_manual",
        vm.get("schedule_manual") == Some(&Value::Bool(true)),
    )
    .set(
        "schedule_disabled_reason",
        or_null(&[vm.get("schedule_disabled_reason")]),
    )
    .set(
        "schedule_off",
        vm.get("schedule_off") == Some(&Value::Bool(true)),
    )
    .set("unschedulable", unsched)
    .set("schedule_hold", hold)
    .set("auto_stop", summarize_auto_stop(vm.get("auto_stop"), now))
    .set("temp_unschedulable_until", park_until)
    .set("temp_unschedulable_reason", park_reason)
    .set(
        "owner_user_id",
        normalize_owner(vm.get("owner_user_id"))
            .map(Value::String)
            .unwrap_or(Value::Null),
    )
    .set("origin", vm_origin_of(vm))
    .set("proxy_id", or_null(&[path(Some(vm), &["proxy", "id"])]))
    .set("proxy_cli_enabled", truthy(vm.get("proxy_cli_enabled")))
    .set("created_at", or_null(&[vm.get("created_at")]))
    .set("runtime", shallow(vm.get("runtime")))
    .set("ip", or_null(&[path(Some(vm), &["runtime", "ip"])]))
    .set("pid", or_null(&[path(Some(vm), &["runtime", "pid"])]))
    .set(
        "container",
        or_null(&[path(Some(vm), &["runtime", "container"])]),
    )
    .set(
        "utilization_5h",
        if is_codex {
            let u = codex_quota_util(codex_quota, "utilization_5h", "used_5h_percent");
            if u.is_null() {
                coalesce(&[vm.get("utilization_5h")])
                    .cloned()
                    .unwrap_or(Value::Null)
            } else {
                u
            }
        } else {
            Value::Null
        },
    )
    .set(
        "utilization_7d",
        if is_codex {
            let u = codex_quota_util(codex_quota, "utilization_7d", "used_7d_percent");
            if u.is_null() {
                coalesce(&[vm.get("utilization_7d")])
                    .cloned()
                    .unwrap_or(Value::Null)
            } else {
                u
            }
        } else {
            Value::Null
        },
    )
    .set(
        "reset_5h",
        if is_codex {
            coalesce(&[at(codex_quota, "reset_5h"), vm.get("reset_5h")])
                .cloned()
                .unwrap_or(Value::Null)
        } else {
            Value::Null
        },
    )
    .set(
        "reset_7d",
        if is_codex {
            coalesce(&[at(codex_quota, "reset_7d"), vm.get("reset_7d")])
                .cloned()
                .unwrap_or(Value::Null)
        } else {
            Value::Null
        },
    )
    .set(
        "status_5h",
        if is_codex {
            coalesce(&[at(codex_quota, "status_5h"), vm.get("status_5h")])
                .cloned()
                .unwrap_or(Value::Null)
        } else {
            Value::Null
        },
    )
    .set(
        "status_7d",
        if is_codex {
            coalesce(&[at(codex_quota, "status_7d"), vm.get("status_7d")])
                .cloned()
                .unwrap_or(Value::Null)
        } else {
            Value::Null
        },
    )
    .set("codex_usage", codex_usage.clone())
    .set("quota_policy", codex_quota_policy)
    .set(
        "reset_credits",
        if is_codex {
            match or(&[at(cx, "reset_credits"), vm.get("reset_credits")]) {
                Some(Value::Object(m)) => Value::Object(m.clone()),
                v => or_null(&[v]),
            }
        } else {
            Value::Null
        },
    )
    .set(
        "codex_credits",
        if is_codex {
            match or(&[at(cx, "credits"), vm.get("codex_credits")]) {
                Some(Value::Object(m)) => Value::Object(m.clone()),
                v => or_null(&[v]),
            }
        } else {
            Value::Null
        },
    )
    .set(
        "plan_type",
        if is_codex {
            or_null(&[
                at(cx, "plan_type"),
                at(cx, "chatgpt_plan_type"),
                codex_usage.get("plan_type"),
                vm.get("plan_type"),
                vm.get("chatgpt_plan_type"),
            ])
        } else {
            Value::Null
        },
    )
    .set("chatgpt_subscription_active_until", oauth_sub_until)
    .set("subscription_expires_at", sub_at)
    .set("subscription_expires_source", sub_src)
    .set(
        "chatgpt_plan_type",
        if is_codex {
            or_null(&[
                at(cx, "chatgpt_plan_type"),
                at(cx, "plan_type"),
                codex_usage.get("plan_type"),
                vm.get("chatgpt_plan_type"),
                vm.get("plan_type"),
            ])
        } else {
            Value::Null
        },
    )
    .set(
        "claude_reset_credits",
        if is_codex {
            Value::Null
        } else {
            match vm.get("claude_reset_credits") {
                Some(Value::Object(m)) => Value::Object(m.clone()),
                v => or_null(&[v]),
            }
        },
    );
    o.build()
}

/// `runtimeKind(vm)`.
pub fn runtime_kind(vm: &Value) -> &'static str {
    let raw = or(&[path(Some(vm), &["runtime", "type"]), vm.get("runtime_type")]);
    match trim(&string_or_empty(raw)).to_lowercase().as_str() {
        "kvm" | "qemu" | "libvirt" => "kvm",
        "host" | "host-kernel" => "host",
        _ => "docker",
    }
}

/// `isProRateLimitTier` re-export for the enrich layer.
pub fn is_pro_tier(v: Option<&Value>) -> bool {
    is_pro_rate_limit_tier(v)
}
