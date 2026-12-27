//! The VM test schedule (admin/vm-test-schedule.mjs `VmTestScheduleRunner`) and the Claude side of
//! its preheat gates (admin/vm-test-preheat-window.mjs).
//!
//! Plans live in the settings table (`vm_test_schedule:<id>`, `vm_test_schedule_default`,
//! `vm_test_renew_claim:<id>`) behind [`ScheduleSettings`]; slots, the test request, the window
//! probes and the model list come from [`ScheduleWorld`]. Each enabled plan is a croner job (here a
//! next-run instant from [`crate::cron`]); `due_runs` fires the ones whose instant passed and
//! re-arms them from now, like croner's timer. The auto-renew sweep runs once a minute while
//! `nextWindowEnd` is wired. A run never overlaps itself (`running`), a preheat never fires into a
//! live window or a parked slot, and a result is recorded only if the plan was not re-saved
//! meanwhile (`revision`).

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use parking_lot::Mutex;
use serde_json::{Map, Value, json};
use vm2_slotjobs::world::BoxFut;

use crate::cron;
use crate::js::{date_parse, is_integer, iso_ms, number, present, string, trim, truthy};

pub const VM_TEST_SCHEDULE_PREFIX: &str = "vm_test_schedule:";
pub const VM_TEST_SCHEDULE_DEFAULT_KEY: &str = "vm_test_schedule_default";
pub const VM_TEST_RENEW_CLAIM_PREFIX: &str = "vm_test_renew_claim:";

const MAX_CRON_LENGTH: usize = 120;
const MAX_MODEL_LENGTH: usize = 200;
const MAX_PROMPT_LENGTH: usize = 16_000;
const MAX_ERROR_LENGTH: usize = 300;
const REASONING_EFFORTS: [&str; 7] = ["none", "low", "medium", "high", "xhigh", "max", "ultra"];
const FREQUENCIES: [&str; 3] = ["hourly", "daily", "weekly"];
const SCHEDULE_MODES: [&str; 2] = ["test", "preheat"];
const DEFAULT_PROMPT: &str = "hello";
const DEFAULT_MAX_TOKENS: f64 = 64.0;
const DEFAULT_REASONING_EFFORT: &str = "medium";
/// `PREHEAT_RENEW_SWEEP_SEC`.
pub const PREHEAT_RENEW_SWEEP_SEC: i64 = 60;

pub fn renew_claim_key(vm_id: &str) -> String {
    format!("{VM_TEST_RENEW_CLAIM_PREFIX}{vm_id}")
}

fn key_for(vm_id: &str) -> String {
    format!("{VM_TEST_SCHEDULE_PREFIX}{vm_id}")
}

/// `VmTestScheduleError` (status / code) or another thrown error (`status` 500, empty `code`).
#[derive(Clone, Debug, PartialEq)]
pub struct ScheduleError {
    pub status: u16,
    pub code: String,
    pub message: String,
    /// `error instanceof VmTestScheduleError`.
    pub typed: bool,
}

impl ScheduleError {
    pub fn new(message: impl Into<String>) -> Self {
        Self::coded(message, "invalid_test_schedule", 400)
    }
    pub fn coded(message: impl Into<String>, code: &str, status: u16) -> Self {
        Self {
            status,
            code: code.to_owned(),
            message: message.into(),
            typed: true,
        }
    }
    /// A plain `TypeError` (Node answers 500 with the route's fallback code).
    pub fn type_error(message: impl Into<String>) -> Self {
        Self {
            status: 500,
            code: String::new(),
            message: message.into(),
            typed: false,
        }
    }
    pub fn to_json(&self) -> Value {
        json!({
            "name": if self.typed { "VmTestScheduleError" } else { "TypeError" },
            "code": if self.typed { json!(self.code) } else { Value::Null },
            "status": if self.typed { json!(self.status) } else { Value::Null },
            "message": self.message,
        })
    }
}

type R<T> = Result<T, ScheduleError>;

fn utf16_len(s: &str) -> usize {
    vm2_core::jscompat_local::utf16_len(s)
}

fn utf16_prefix(s: &str, n: usize) -> String {
    vm2_core::jscompat_local::utf16_prefix(s, n).to_owned()
}

/// `String(x || '')`.
fn str_or_empty(v: Option<&Value>) -> String {
    if truthy(v) { string(v) } else { String::new() }
}

/// `String(x ?? '')`.
fn str_nullish(v: Option<&Value>) -> String {
    if present(v) { string(v) } else { String::new() }
}

/// `x ?? null`.
fn or_null(v: Option<&Value>) -> Value {
    v.filter(|v| !v.is_null()).cloned().unwrap_or(Value::Null)
}

fn is_plain_object(v: Option<&Value>) -> bool {
    matches!(v, Some(Value::Object(_)))
}

/// `Object.hasOwn(input, k)` on an object value.
fn has_own(v: Option<&Value>, k: &str) -> bool {
    v.and_then(Value::as_object)
        .is_some_and(|m| m.contains_key(k))
}

fn parse_time(v: Option<&Value>) -> Option<(i64, i64)> {
    let s = str_or_empty(v);
    let t = trim(&s);
    let (h, m) = t.split_once(':')?;
    if h.is_empty() || h.len() > 2 || m.len() != 2 {
        return None;
    }
    if !h.bytes().all(|b| b.is_ascii_digit()) || !m.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let (hour, minute): (i64, i64) = (h.parse().ok()?, m.parse().ok()?);
    if !(0..=23).contains(&hour) || !(0..=59).contains(&minute) {
        return None;
    }
    Some((hour, minute))
}

fn format_time(hour: i64, minute: i64) -> String {
    format!("{hour:02}:{minute:02}")
}

/// `Number.isInteger(Number(raw))`.
fn int_of(v: &Value) -> Option<i64> {
    let n = number(Some(v));
    (n.is_finite() && n.fract() == 0.0).then_some(n as i64)
}

fn normalize_weekdays(values: Option<&Value>) -> R<Vec<i64>> {
    let list: Vec<&Value> = match values {
        None | Some(Value::Null) => return Ok(Vec::new()),
        Some(Value::Array(a)) => a.iter().collect(),
        Some(v) => vec![v],
    };
    let mut out: Vec<i64> = Vec::new();
    for raw in list {
        match int_of(raw) {
            Some(n) if (0..=6).contains(&n) => {
                if !out.contains(&n) {
                    out.push(n);
                }
            }
            _ => {
                return Err(ScheduleError::new(
                    "weekdays must be integers from 0 (Sunday) to 6 (Saturday)",
                ));
            }
        }
    }
    out.sort_unstable();
    if out.is_empty() {
        return Err(ScheduleError::new(
            "weekly schedule requires at least one weekday",
        ));
    }
    Ok(out)
}

/// `normalizeScheduleStructure(input)`.
pub fn normalize_schedule_structure(input: Option<&Value>) -> R<Value> {
    let input = match input {
        None => &Value::Null,
        Some(Value::Null) => {
            return Err(ScheduleError::type_error(
                "Cannot read properties of null (reading 'frequency')",
            ));
        }
        Some(v) => v,
    };
    let g = |k: &str| input.get(k);
    let frequency = trim(&str_or_empty(g("frequency"))).to_owned();
    if !FREQUENCIES.contains(&frequency.as_str()) {
        return Err(ScheduleError::new(
            "frequency must be hourly, daily, or weekly",
        ));
    }
    let timezone = vm2_core::routing::tz::valid_timezone_str(&str_or_empty(g("timezone")));
    if timezone.is_empty() {
        return Err(ScheduleError::new("timezone must be a valid IANA timezone"));
    }
    if frequency == "hourly" {
        let minute = match g("minute") {
            None | Some(Value::Null) => Some(0),
            Some(v) => int_of(v).filter(|m| (0..=59).contains(m)),
        };
        let Some(minute) = minute else {
            return Err(ScheduleError::new("minute must be an integer from 0 to 59"));
        };
        return Ok(json!({ "frequency": frequency, "minute": minute, "timezone": timezone }));
    }
    let Some((h, m)) = parse_time(g("time")) else {
        return Err(ScheduleError::new("time must be HH:MM in 24-hour format"));
    };
    if frequency == "daily" {
        return Ok(
            json!({ "frequency": frequency, "time": format_time(h, m), "timezone": timezone }),
        );
    }
    let weekdays = normalize_weekdays(g("weekdays"))?;
    Ok(
        json!({ "frequency": frequency, "time": format_time(h, m), "weekdays": weekdays, "timezone": timezone }),
    )
}

/// `compileStructuredSchedule(structure)`.
pub fn compile_structured_schedule(structure: Option<&Value>) -> R<String> {
    let n = normalize_schedule_structure(structure)?;
    if n["frequency"] == "hourly" {
        return Ok(format!("{} * * * *", n["minute"]));
    }
    let (h, m) = parse_time(n.get("time")).unwrap_or((0, 0));
    if n["frequency"] == "daily" {
        return Ok(format!("{m} {h} * * *"));
    }
    let days: Vec<String> = n["weekdays"]
        .as_array()
        .map(|a| a.iter().map(|d| d.to_string()).collect())
        .unwrap_or_default();
    Ok(format!("{m} {h} * * {}", days.join(",")))
}

fn token_is_int(v: &str) -> bool {
    !v.is_empty() && v.bytes().all(|b| b.is_ascii_digit())
}

/// `tryParseStructuredCron(cron)`.
fn try_parse_structured_cron(cron: &str) -> Option<Value> {
    let parts: Vec<&str> = trim(cron)
        .split(crate::js::is_ws)
        .filter(|s| !s.is_empty())
        .collect();
    if parts.len() != 5 {
        return None;
    }
    let (mi, h, dom, mon, dow) = (parts[0], parts[1], parts[2], parts[3], parts[4]);
    if dom != "*" || mon != "*" {
        return None;
    }
    if h == "*" && dow == "*" && token_is_int(mi) {
        let minute: i64 = mi.parse().ok()?;
        if !(0..=59).contains(&minute) {
            return None;
        }
        return Some(json!({ "frequency": "hourly", "minute": minute }));
    }
    if token_is_int(mi) && token_is_int(h) {
        let minute: i64 = mi.parse().ok()?;
        let hour: i64 = h.parse().ok()?;
        if !(0..=59).contains(&minute) || !(0..=23).contains(&hour) {
            return None;
        }
        if dow == "*" {
            return Some(json!({ "frequency": "daily", "time": format_time(hour, minute) }));
        }
        let mut days: Vec<i64> = Vec::new();
        for part in dow.split(',').map(trim).filter(|p| !p.is_empty()) {
            if !token_is_int(part) {
                return None;
            }
            let n: i64 = part.parse().ok()?;
            if !(0..=6).contains(&n) {
                return None;
            }
            if !days.contains(&n) {
                days.push(n);
            }
        }
        days.sort_unstable();
        if days.is_empty() {
            return None;
        }
        return Some(
            json!({ "frequency": "weekly", "time": format_time(hour, minute), "weekdays": days }),
        );
    }
    None
}

/// `assertCron(cron, timezone)`.
fn assert_cron(cron: &str, timezone: &str, now: i64) -> R<()> {
    let fields = trim(cron)
        .split(crate::js::is_ws)
        .filter(|s| !s.is_empty())
        .count();
    if utf16_len(cron) > MAX_CRON_LENGTH || fields != 5 {
        return Err(ScheduleError::new("cron must be a five-field expression"));
    }
    cron::validate(cron, timezone, now)
        .map(|_| ())
        .map_err(|e| ScheduleError::new(format!("invalid cron: {}", utf16_prefix(&e, 180))))
}

/// `{ ...a, ...b }` of two plain objects.
fn spread(parts: &[&Value]) -> Value {
    let mut m = Map::new();
    for p in parts {
        if let Value::Object(o) = p {
            for (k, v) in o {
                m.insert(k.clone(), v.clone());
            }
        }
    }
    Value::Object(m)
}

fn is_codex(vm: &Value) -> bool {
    vm2_slot::kind::is_codex_vm(&vm2_slot::json_bridge::from_serde(vm))
}

/// `explicitScheduleModeFields(input)`.
pub fn explicit_schedule_mode_fields(input: Option<&Value>) -> Value {
    let mut out = Map::new();
    if let Some(Value::Object(m)) = input {
        for k in ["mode", "auto_renew"] {
            if let Some(v) = m.get(k) {
                out.insert(k.into(), v.clone());
            }
        }
    }
    Value::Object(out)
}

/// `mergeVmTestSchedulePreserve(input, previous)`.
pub fn merge_vm_test_schedule_preserve(input: Option<&Value>, previous: Option<&Value>) -> Value {
    let prev = previous.filter(|p| is_plain_object(Some(p)));
    let mut out = match input {
        Some(Value::Object(m)) => m.clone(),
        Some(Value::Array(a)) => a
            .iter()
            .enumerate()
            .map(|(i, v)| (i.to_string(), v.clone()))
            .collect(),
        _ => Map::new(),
    };
    let pget = |k: &str| prev.and_then(|p| p.get(k));
    if out.get("mode").is_none_or(Value::is_null) {
        let prev_mode = str_or_empty(pget("mode"));
        if SCHEDULE_MODES.contains(&prev_mode.as_str()) {
            out.insert("mode".into(), json!(prev_mode));
        }
    }
    if !out.contains_key("auto_renew") && pget("auto_renew") == Some(&Value::Bool(true)) {
        let effective = match out.get("mode").filter(|m| !m.is_null()) {
            Some(m) => string(Some(m)),
            None => str_or_empty(pget("mode")),
        };
        if effective == "preheat" {
            out.insert("auto_renew".into(), Value::Bool(true));
        }
    }
    Value::Object(out)
}

/// `normalizeVmTestSchedule(input, vm)`.
pub fn normalize_vm_test_schedule(input: Option<&Value>, vm: &Value, now: i64) -> R<Value> {
    let input = match input {
        Some(v @ Value::Object(_)) => v,
        _ => return Err(ScheduleError::new("request body must be an object")),
    };
    let g = |k: &str| input.get(k);
    let enabled = match g("enabled") {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(_) => return Err(ScheduleError::new("enabled must be a boolean")),
    };
    let mode = match g("mode") {
        None | Some(Value::Null) => "test".to_owned(),
        v => string(v),
    };
    if !SCHEDULE_MODES.contains(&mode.as_str()) {
        return Err(ScheduleError::new("mode must be test or preheat"));
    }
    let auto_renew = g("auto_renew") == Some(&Value::Bool(true));
    if auto_renew && mode != "preheat" {
        return Err(ScheduleError::new("auto_renew requires mode=preheat"));
    }
    let structure = if present(g("frequency")) {
        normalize_schedule_structure(Some(input))?
    } else if present(g("cron")) {
        let tz = vm2_core::routing::tz::valid_timezone_str(&str_or_empty(g("timezone")));
        if tz.is_empty() {
            return Err(ScheduleError::new("timezone must be a valid IANA timezone"));
        }
        let parsed = try_parse_structured_cron(trim(&str_or_empty(g("cron")))).ok_or_else(|| {
            ScheduleError::new(
                "cron is not compatible with structured schedules; please re-select frequency and time",
            )
        })?;
        let mut p = parsed;
        p["timezone"] = json!(tz);
        normalize_schedule_structure(Some(&p))?
    } else {
        return Err(ScheduleError::new("frequency is required"));
    };
    let cron_expr = compile_structured_schedule(Some(&structure))?;
    assert_cron(
        &cron_expr,
        structure["timezone"].as_str().unwrap_or(""),
        now,
    )?;

    let model = trim(&str_or_empty(g("model"))).to_owned();
    if model.is_empty() || utf16_len(&model) > MAX_MODEL_LENGTH {
        return Err(ScheduleError::new(
            "model is required and must be at most 200 characters",
        ));
    }
    let prompt = trim(&str_nullish(g("prompt"))).to_owned();
    if prompt.is_empty() || utf16_len(&prompt) > MAX_PROMPT_LENGTH {
        return Err(ScheduleError::new(
            "prompt is required and must be at most 16000 characters",
        ));
    }
    let max_tokens = or_null(g("max_tokens"));
    if !max_tokens.is_null() {
        let ok = matches!(&max_tokens, Value::Number(n) if n.as_f64().is_some_and(|f| f.fract() == 0.0 && f.abs() <= 9_007_199_254_740_991.0 && (1.0..=128_000.0).contains(&f)));
        if !ok {
            return Err(ScheduleError::new(
                "max_tokens must be an integer from 1 to 128000",
            ));
        }
    }
    let mut effort = match g("reasoning_effort") {
        None | Some(Value::Null) => None,
        v => Some(trim(&string(v)).to_owned()),
    };
    if effort.as_deref() == Some("") {
        effort = None;
    }
    if let Some(e) = &effort {
        if !REASONING_EFFORTS.contains(&e.as_str()) {
            return Err(ScheduleError::new(
                "reasoning_effort must be none, low, medium, high, xhigh, max, or ultra",
            ));
        }
    }
    if is_codex(vm) {
        if !max_tokens.is_null() || effort.is_none() {
            return Err(ScheduleError::new(
                "Codex schedules require reasoning_effort and omit max_tokens",
            ));
        }
    } else if max_tokens.is_null() || effort.is_some() {
        return Err(ScheduleError::new(
            "Claude schedules require max_tokens and omit reasoning_effort",
        ));
    }
    let mut out = Map::new();
    out.insert("enabled".into(), json!(enabled));
    out.insert("mode".into(), json!(mode));
    out.insert("auto_renew".into(), json!(auto_renew));
    if let Value::Object(s) = &structure {
        for (k, v) in s {
            out.insert(k.clone(), v.clone());
        }
    }
    out.insert("cron".into(), json!(cron_expr));
    out.insert("model".into(), json!(model));
    out.insert("prompt".into(), json!(prompt));
    out.insert("max_tokens".into(), max_tokens);
    out.insert(
        "reasoning_effort".into(),
        effort.map_or(Value::Null, Value::String),
    );
    Ok(Value::Object(out))
}

/// `normalizeSyncTest(test, structure)`.
struct SyncTest {
    enabled: bool,
    codex: bool,
    explicit_mode: Value,
    mode: Value,
    auto_renew: Value,
    dialog: Value,
}

fn normalize_sync_test(test: &Value, structure: &Value, now: i64) -> R<SyncTest> {
    if !is_plain_object(Some(test)) {
        return Err(ScheduleError::new("test must be an object"));
    }
    let Some(Value::Bool(enabled)) = test.get("enabled") else {
        return Err(ScheduleError::new("test.enabled must be a boolean"));
    };
    let codex = present(test.get("reasoning_effort"))
        && !trim(&string(test.get("reasoning_effort"))).is_empty();
    let explicit = explicit_schedule_mode_fields(Some(test));
    let mut input = Map::new();
    input.insert("enabled".into(), json!(*enabled));
    if let Value::Object(s) = structure {
        for (k, v) in s {
            input.insert(k.clone(), v.clone());
        }
    }
    let put = |m: &mut Map<String, Value>, k: &str, v: Option<&Value>| match v {
        Some(v) => {
            m.insert(k.into(), v.clone());
        }
        None => {
            m.shift_remove(k);
        }
    };
    put(&mut input, "model", test.get("model"));
    put(&mut input, "prompt", test.get("prompt"));
    input.insert("max_tokens".into(), or_null(test.get("max_tokens")));
    input.insert(
        "reasoning_effort".into(),
        or_null(test.get("reasoning_effort")),
    );
    if let Value::Object(e) = &explicit {
        for (k, v) in e {
            input.insert(k.clone(), v.clone());
        }
    }
    let vm = json!({ "platform": if codex { "openai" } else { "anthropic" } });
    let c = normalize_vm_test_schedule(Some(&Value::Object(input)), &vm, now)?;
    Ok(SyncTest {
        enabled: c["enabled"] == true,
        codex,
        explicit_mode: explicit,
        mode: c["mode"].clone(),
        auto_renew: c["auto_renew"].clone(),
        dialog: json!({
            "model": c["model"], "prompt": c["prompt"],
            "max_tokens": c["max_tokens"], "reasoning_effort": c["reasoning_effort"],
        }),
    })
}

fn replace_ctl(s: &str) -> String {
    s.chars()
        .map(|c| {
            if matches!(c, '\r' | '\n' | '\t') {
                ' '
            } else {
                c
            }
        })
        .collect()
}

/// `compactError(error)`: `code: message`, 300 UTF-16 units.
pub fn compact_error(error: Option<&Value>) -> String {
    let code_raw = error
        .and_then(|e| e.get("code"))
        .filter(|v| truthy(Some(v)))
        .map(|v| string(Some(v)))
        .unwrap_or_else(|| "test_failed".into());
    let code = utf16_prefix(trim(&replace_ctl(&code_raw)), 64);
    let msg_raw = error
        .and_then(|e| e.get("message"))
        .filter(|v| truthy(Some(v)))
        .map(|v| string(Some(v)))
        .unwrap_or_else(|| "scheduled test failed".into());
    let message = trim(&replace_ctl(&msg_raw)).to_owned();
    utf16_prefix(&format!("{code}: {message}"), MAX_ERROR_LENGTH)
}

/// `nullableIso(value)`.
fn nullable_iso(v: Option<&Value>) -> Value {
    match v {
        Some(Value::String(s)) => match date_parse(s) {
            Some(ms) => {
                vm2_core::jscompat_local::time::iso_millis(ms).map_or(Value::Null, Value::String)
            }
            None => Value::Null,
        },
        _ => Value::Null,
    }
}

/// `Number.isSafeInteger(v)` (no coercion).
fn is_safe_int(v: Option<&Value>) -> bool {
    is_integer(v) && number(v).abs() <= 9_007_199_254_740_991.0
}

/// `savedResult(raw)`.
fn saved_result(raw: Option<&Value>) -> Value {
    let g = |k: &str| raw.and_then(|r| r.get(k));
    let dur = g("last_duration_ms");
    json!({
        "last_run_at": nullable_iso(g("last_run_at")),
        "last_ok": match g("last_ok") { Some(Value::Bool(b)) => json!(b), _ => Value::Null },
        "last_duration_ms": if is_safe_int(dur) && number(dur) >= 0.0 { dur.cloned().unwrap_or(Value::Null) } else { Value::Null },
        "last_error": if present(g("last_error")) { json!(utf16_prefix(&replace_ctl(&string(g("last_error"))), MAX_ERROR_LENGTH)) } else { Value::Null },
        "last_skipped": if present(g("last_skipped")) { json!(utf16_prefix(&string(g("last_skipped")), 64)) } else { Value::Null },
    })
}

/// `structureFromStored(raw)` → `Err(())` = `{ parse_error: true }`.
fn structure_from_stored(raw: &Value) -> Result<Value, ()> {
    let freq = raw.get("frequency");
    if truthy(freq) && FREQUENCIES.contains(&string(freq).as_str()) {
        let mut sub = Map::new();
        for k in ["frequency", "minute", "time", "weekdays", "timezone"] {
            if let Some(v) = raw.get(k) {
                sub.insert(k.into(), v.clone());
            }
        }
        return normalize_schedule_structure(Some(&Value::Object(sub))).map_err(|_| ());
    }
    let cron_s = trim(&str_or_empty(raw.get("cron"))).to_owned();
    let tz = vm2_core::routing::tz::valid_timezone_str(&str_or_empty(raw.get("timezone")));
    if cron_s.is_empty() || tz.is_empty() {
        return Err(());
    }
    let mut parsed = try_parse_structured_cron(&cron_s).ok_or(())?;
    parsed["timezone"] = json!(tz);
    normalize_schedule_structure(Some(&parsed)).map_err(|_| ())
}

fn public_structure(s: &Result<Value, ()>) -> Value {
    match s {
        Ok(v) => v.clone(),
        Err(()) => {
            json!({ "parse_error": true, "frequency": "daily", "time": "09:00", "timezone": "Asia/Shanghai" })
        }
    }
}

// ---- preheat window (Claude) -----------------------------------------------------------------

/// The account row of a slot (`accountQuota.snapshot().accounts.find(...)`).
pub fn find_account<'a>(vm: &Value, accounts: &'a [Value]) -> Option<&'a Value> {
    let id = vm.get("id");
    let key = vm2_sched_helpers::claude::account_session_key_for_vm(vm);
    if vm2_sched_helpers::claude::scoped_identity(&key).is_some() {
        return vm2_sched_helpers::claude::lookup(&key, id?.as_str()?, |k| {
            accounts.iter().find(|row| row["account_id"] == k)
        });
    }
    let uuid = crate::js::path(Some(vm), &["claude", "account_uuid"])
        .filter(|v| truthy(Some(v)))
        .or_else(|| vm.get("account_uuid"));
    accounts
        .iter()
        .find(|row| row.get("vm_id") == id || row.get("account_id") == uuid)
}

/// `unified5hFromAccount(acc)` / `unified7dFromAccount(acc)`.
fn unified_window(acc: Option<&Value>, key: &str) -> Value {
    let u = acc.and_then(|a| a.get("unified"));
    let h = crate::js::path(u, &["headers", key]).filter(|v| truthy(Some(v)));
    h.or_else(|| u.and_then(|u| u.get(key)).filter(|v| truthy(Some(v))))
        .cloned()
        .unwrap_or_else(|| json!({}))
}

fn parse_reset_ms(v: Option<&Value>) -> f64 {
    vm2_sched_helpers::dataplane::window::parse_reset_ms(v)
}

/// `truncateResetSec(reset)`.
fn truncate_reset_sec(v: Option<&Value>) -> Option<f64> {
    let ms = parse_reset_ms(v);
    ms.is_finite().then(|| (ms / 1000.0).floor())
}

/// `preheatRenewEpisodeKey(vm, { accountQuota })` (Claude).
pub fn preheat_renew_episode_key(vm: &Value, accounts: &[Value]) -> Value {
    if !truthy(vm.get("id")) {
        return Value::Null;
    }
    let pick = [
        crate::js::path(Some(vm), &["claude", "account_uuid"]),
        vm.get("account_uuid"),
        crate::js::path(Some(vm), &["codex", "account_id"]),
        vm.get("account_id"),
        vm.get("id"),
    ];
    let key = vm2_sched_helpers::claude::account_session_key_for_vm(vm);
    let account_id = if vm2_sched_helpers::claude::scoped_identity(&key).is_some() {
        key
    } else {
        string(pick.iter().copied().find(|v| truthy(*v)).flatten())
    };
    let acc = find_account(vm, accounts);
    let r5 = truncate_reset_sec(
        unified_window(acc, "5h")
            .get("reset")
            .filter(|v| !v.is_null()),
    );
    let r7 = truncate_reset_sec(
        unified_window(acc, "7d")
            .get("reset")
            .filter(|v| !v.is_null()),
    );
    if r5.is_none() && r7.is_none() {
        return Value::Null;
    }
    let fmt = |n: Option<f64>| n.map(crate::js::num_to_string).unwrap_or_default();
    json!({
        "key": format!("{}\u{1e}{account_id}\u{1e}{}\u{1e}{}", string(vm.get("id")), fmt(r5), fmt(r7)),
        "accountId": account_id,
        "reset5hSec": r5.map_or(Value::Null, crate::js::num),
        "reset7dSec": r7.map_or(Value::Null, crate::js::num),
    })
}

/// `extraIsLiveOpen(window, now)`.
fn extra_is_live_open(w: &Value, now: f64) -> bool {
    use vm2_sched_helpers::dataplane::window::{is_limited, window_has_data};
    if !window_has_data(Some(w)) {
        return false;
    }
    let reset = parse_reset_ms(w.get("reset"));
    if reset.is_finite() && reset <= now {
        return false;
    }
    !is_limited(w.get("status"), w.get("utilization"))
}

/// `preheatWindowState(vm, { accountQuota, now })` (Claude; Codex slots are not ported).
pub fn preheat_window_state(vm: &Value, accounts: &[Value], now: f64) -> Value {
    let has_credential = truthy(vm.get("has_token"))
        || truthy(crate::js::path(Some(vm), &["claude", "has_access"]))
        || truthy(crate::js::path(Some(vm), &["codex", "has_access"]));
    let schedulable = vm.get("schedulable") != Some(&Value::Bool(false));
    let w5 = unified_window(find_account(vm, accounts), "5h");
    if !truthy(w5.get("reset")) && !present(w5.get("utilization")) {
        return json!({ "hasCredential": has_credential, "schedulable": schedulable, "windowLive": false, "reason": null });
    }
    let reset = parse_reset_ms(w5.get("reset"));
    let live = extra_is_live_open(&w5, now)
        || (reset.is_finite() && reset > now && number(w5.get("utilization")) > 0.0);
    json!({
        "hasCredential": has_credential,
        "schedulable": schedulable,
        "windowLive": live,
        "reason": if live { json!("window_live") } else { Value::Null },
    })
}

/// `preheatNextWindowEnd(vm, { accountQuota })`.
pub fn preheat_next_window_end(vm: &Value, accounts: &[Value]) -> Option<f64> {
    let w5 = unified_window(find_account(vm, accounts), "5h");
    let ms = parse_reset_ms(w5.get("reset"));
    ms.is_finite().then_some(ms)
}

// ---- the runner --------------------------------------------------------------------------------

/// The settings table rows the runner owns (synchronous view, like Node's `SettingsRepo`).
pub trait ScheduleSettings: Send + Sync {
    fn get(&self, key: &str) -> Option<Value>;
    fn set(&self, key: &str, value: &Value);
    fn remove(&self, key: &str);
    /// Every row (the runner filters by prefix), in key order.
    fn all(&self) -> Vec<(String, Value)>;
}

/// The world outside the settings table.
pub trait ScheduleWorld: Send + Sync {
    /// `listVms()` (slot records / summaries with `id`).
    fn list(&self) -> Vec<Value>;
    /// `runTest(vmId, params)` → the result object (`Err` = thrown: `{ code?, message }`).
    fn run_test<'a>(&'a self, vm_id: &'a str, params: Value) -> BoxFut<'a, Result<Value, Value>>;
    /// `windowState(vmId)` (`Err` = it threw; `None` = no gate wired).
    fn window_state(&self, vm_id: &str) -> Option<Result<Value, ()>>;
    /// `nextWindowEnd(vmId)` (`None` = not wired: no auto-renew sweep).
    fn next_window_end(&self, vm_id: &str) -> Option<Result<Value, ()>>;
    /// `renewEpisodeKey(vmId)`.
    fn renew_episode_key(&self, vm_id: &str) -> Value;
    /// `onRenewGateSkip(event)`.
    fn renew_gate_skip(&self, _event: Value) {}
    /// `listTestableModels(platform)[0]?.id`.
    fn default_test_model(&self, codex: bool) -> Option<String>;
    /// Whether `nextWindowEnd` is wired (the renew sweep exists).
    fn has_window_end(&self) -> bool;
    /// `crypto.randomUUID()` for plan revisions.
    fn new_revision(&self) -> String;
}

#[derive(Default)]
struct State {
    /// vm id → next run (ms) of its croner job.
    jobs: HashMap<String, Job>,
    running: HashSet<String>,
    started: bool,
    sweep: bool,
    skip_notified: HashMap<String, (String, i64)>,
    skip_recorded: HashMap<String, String>,
}

#[derive(Clone, Debug)]
struct Job {
    spec: Arc<cron::CronSpec>,
    timezone: String,
    next: Option<i64>,
}

pub struct VmTestScheduleRunner {
    pub settings: Arc<dyn ScheduleSettings>,
    pub world: Arc<dyn ScheduleWorld>,
    now: Arc<dyn Fn() -> i64 + Send + Sync>,
    st: Mutex<State>,
}

#[derive(Clone, Copy, Debug, Default)]
pub struct RunOpts {
    pub auto_renew: bool,
    pub preheat_gate_checked: bool,
}

impl VmTestScheduleRunner {
    pub fn new(
        settings: Arc<dyn ScheduleSettings>,
        world: Arc<dyn ScheduleWorld>,
        now: Arc<dyn Fn() -> i64 + Send + Sync>,
    ) -> Arc<Self> {
        Arc::new(Self {
            settings,
            world,
            now,
            st: Mutex::new(State::default()),
        })
    }

    fn now(&self) -> i64 {
        (self.now)()
    }

    pub fn is_started(&self) -> bool {
        self.st.lock().started
    }

    /// `this._vm(vmId)`.
    fn vm(&self, vm_id: &str) -> Option<Value> {
        self.world
            .list()
            .into_iter()
            .find(|v| v.get("id").and_then(Value::as_str) == Some(vm_id))
    }

    fn default_dialog(&self, vm: &Value) -> R<Value> {
        let codex = is_codex(vm);
        let model = self.world.default_test_model(codex).unwrap_or_default();
        if model.is_empty() {
            return Err(ScheduleError::coded(
                "no test model available for this vm",
                "test_model_missing",
                400,
            ));
        }
        Ok(if codex {
            json!({ "model": model, "prompt": DEFAULT_PROMPT, "max_tokens": null, "reasoning_effort": DEFAULT_REASONING_EFFORT })
        } else {
            json!({ "model": model, "prompt": DEFAULT_PROMPT, "max_tokens": DEFAULT_MAX_TOKENS as i64, "reasoning_effort": null })
        })
    }

    /// `_stored(vmId)`.
    fn stored(&self, vm_id: &str) -> Option<Value> {
        let raw = self
            .settings
            .get(&key_for(vm_id))
            .filter(|r| r.is_object())?;
        self.vm(vm_id)?;
        let structure = structure_from_stored(&raw).ok()?;
        let cron_s = if truthy(raw.get("cron")) {
            string(raw.get("cron"))
        } else {
            compile_structured_schedule(Some(&structure)).ok()?
        };
        assert_cron(
            &cron_s,
            structure["timezone"].as_str().unwrap_or(""),
            self.now(),
        )
        .ok()?;
        let mode = string(raw.get("mode"));
        let mut out = Map::new();
        out.insert(
            "enabled".into(),
            json!(raw.get("enabled") == Some(&Value::Bool(true))),
        );
        out.insert(
            "mode".into(),
            json!(if SCHEDULE_MODES.contains(&mode.as_str()) {
                mode.as_str()
            } else {
                "test"
            }),
        );
        out.insert(
            "auto_renew".into(),
            json!(raw.get("auto_renew") == Some(&Value::Bool(true))),
        );
        if let Value::Object(s) = &structure {
            for (k, v) in s {
                out.insert(k.clone(), v.clone());
            }
        }
        out.insert("cron".into(), json!(cron_s));
        out.insert("model".into(), json!(str_or_empty(raw.get("model"))));
        out.insert("prompt".into(), json!(str_or_empty(raw.get("prompt"))));
        out.insert("max_tokens".into(), or_null(raw.get("max_tokens")));
        out.insert(
            "reasoning_effort".into(),
            or_null(raw.get("reasoning_effort")),
        );
        if let Value::Object(s) = saved_result(Some(&raw)) {
            for (k, v) in s {
                out.insert(k, v);
            }
        }
        out.insert("revision".into(), json!(str_or_empty(raw.get("revision"))));
        Some(Value::Object(out))
    }

    fn next_run_iso(&self, vm_id: &str, schedule: &Value) -> Value {
        if schedule.get("enabled") != Some(&Value::Bool(true)) {
            return Value::Null;
        }
        let job = self.st.lock().jobs.get(vm_id).cloned();
        let now = self.now();
        let next = match job {
            Some(j) => cron::next_run(&j.spec, cron::zone(&j.timezone).as_ref(), now),
            None => {
                let c = string(schedule.get("cron"));
                let tz = string(schedule.get("timezone"));
                cron::CronSpec::parse(&c)
                    .ok()
                    .and_then(|s| cron::next_run(&s, cron::zone(&tz).as_ref(), now))
            }
        };
        next.map_or(Value::Null, |ms| json!(iso_ms(ms)))
    }

    /// `_public(vmId, schedule, raw)`.
    fn public_view(&self, vm_id: &str, schedule: Option<&Value>, raw: Option<&Value>) -> Value {
        let running = self.st.lock().running.contains(vm_id);
        if let (None, Some(raw)) = (schedule, raw) {
            let structure = structure_from_stored(raw);
            let mut m = Map::new();
            m.insert("parse_error".into(), json!(structure.is_err()));
            if let Value::Object(s) = public_structure(&structure) {
                for (k, v) in s {
                    m.insert(k, v);
                }
            }
            let mode = string(raw.get("mode"));
            let dur = raw.get("last_duration_ms");
            m.insert(
                "enabled".into(),
                json!(raw.get("enabled") == Some(&Value::Bool(true))),
            );
            m.insert(
                "mode".into(),
                json!(if SCHEDULE_MODES.contains(&mode.as_str()) {
                    mode.as_str()
                } else {
                    "test"
                }),
            );
            m.insert(
                "auto_renew".into(),
                json!(raw.get("auto_renew") == Some(&Value::Bool(true))),
            );
            m.insert("model".into(), json!(str_or_empty(raw.get("model"))));
            m.insert("prompt".into(), json!(str_or_empty(raw.get("prompt"))));
            m.insert("max_tokens".into(), or_null(raw.get("max_tokens")));
            m.insert(
                "reasoning_effort".into(),
                or_null(raw.get("reasoning_effort")),
            );
            m.insert("last_run_at".into(), nullable_iso(raw.get("last_run_at")));
            m.insert(
                "last_ok".into(),
                match raw.get("last_ok") {
                    Some(Value::Bool(b)) => json!(b),
                    _ => Value::Null,
                },
            );
            m.insert(
                "last_duration_ms".into(),
                if is_safe_int(dur) && number(dur) >= 0.0 {
                    dur.cloned().unwrap_or(Value::Null)
                } else {
                    Value::Null
                },
            );
            m.insert("last_error".into(), or_null(raw.get("last_error")));
            m.insert(
                "last_skipped".into(),
                raw.get("last_skipped")
                    .filter(|v| truthy(Some(v)))
                    .cloned()
                    .unwrap_or(Value::Null),
            );
            m.insert("next_run_at".into(), Value::Null);
            m.insert("running".into(), json!(running));
            return Value::Object(m);
        }
        let Some(schedule) = schedule else {
            return Value::Null;
        };
        let mut m = schedule.as_object().cloned().unwrap_or_default();
        m.shift_remove("cron");
        m.shift_remove("revision");
        m.insert("parse_error".into(), json!(false));
        let skipped = schedule
            .get("last_skipped")
            .filter(|v| truthy(Some(v)))
            .cloned()
            .unwrap_or(Value::Null);
        m.insert("last_skipped".into(), skipped);
        m.insert("next_run_at".into(), self.next_run_iso(vm_id, schedule));
        m.insert("running".into(), json!(running));
        Value::Object(m)
    }

    /// `get(vmId)`.
    pub fn get(&self, vm_id: &str) -> Value {
        let raw = self.settings.get(&key_for(vm_id));
        if let Some(s) = self.stored(vm_id) {
            return self.public_view(vm_id, Some(&s), None);
        }
        match raw {
            Some(r @ (Value::Object(_) | Value::Array(_))) => {
                self.public_view(vm_id, None, Some(&r))
            }
            _ => Value::Null,
        }
    }

    fn previous(&self, vm_id: &str) -> Value {
        self.settings
            .get(&key_for(vm_id))
            .filter(|v| truthy(Some(v)))
            .unwrap_or_else(|| json!({}))
    }

    fn write_plan(&self, vm_id: &str, config: &Value, extra: &[(&str, Value)], previous: &Value) {
        let mut row = config.as_object().cloned().unwrap_or_default();
        for (k, v) in extra {
            row.insert((*k).into(), v.clone());
        }
        if let Value::Object(s) = saved_result(Some(previous)) {
            for (k, v) in s {
                row.insert(k, v);
            }
        }
        row.insert("revision".into(), json!(self.world.new_revision()));
        self.settings.set(&key_for(vm_id), &Value::Object(row));
    }

    /// `save(vmId, input)`.
    pub fn save(&self, vm_id: &str, input: &Value) -> R<Value> {
        if !vm2_slot::vm_file::is_valid_vm_id(vm_id) {
            return Err(ScheduleError::coded("invalid vm id", "invalid_vm_id", 400));
        }
        let vm = self
            .vm(vm_id)
            .ok_or_else(|| ScheduleError::coded("vm not found", "vm_not_found", 404))?;
        let previous = self.previous(vm_id);
        let merged = merge_vm_test_schedule_preserve(Some(input), Some(&previous));
        let config = normalize_vm_test_schedule(Some(&merged), &vm, self.now())?;
        self.write_plan(vm_id, &config, &[], &previous);
        if self.is_started() {
            self.sync_job(vm_id, &config);
        }
        Ok(self.get(vm_id))
    }

    /// `applyScheduleStructure(vmId, structure, { preserveDialog, modeSource })`.
    pub fn apply_schedule_structure(
        &self,
        vm_id: &str,
        structure: Option<&Value>,
        preserve_dialog: bool,
        mode_source: Option<&Value>,
    ) -> R<Value> {
        if !vm2_slot::vm_file::is_valid_vm_id(vm_id) {
            return Err(ScheduleError::coded("invalid vm id", "invalid_vm_id", 400));
        }
        let vm = self
            .vm(vm_id)
            .ok_or_else(|| ScheduleError::coded("vm not found", "vm_not_found", 404))?;
        let normalized = normalize_schedule_structure(structure)?;
        let c = compile_structured_schedule(Some(&normalized))?;
        assert_cron(
            &c,
            normalized["timezone"].as_str().unwrap_or(""),
            self.now(),
        )?;
        let previous = self.previous(vm_id);
        let dialog =
            if preserve_dialog && truthy(previous.get("model")) && truthy(previous.get("prompt")) {
                json!({
                    "model": previous["model"], "prompt": previous["prompt"],
                    "max_tokens": or_null(previous.get("max_tokens")),
                    "reasoning_effort": or_null(previous.get("reasoning_effort")),
                })
            } else {
                self.default_dialog(&vm)?
            };
        let enabled = previous.get("enabled") == Some(&Value::Bool(true));
        let overrides = explicit_schedule_mode_fields(mode_source);
        let merge_input = spread(&[
            &json!({ "enabled": enabled }),
            &normalized,
            &dialog,
            &overrides,
        ]);
        let merged = merge_vm_test_schedule_preserve(Some(&merge_input), Some(&previous));
        let config = normalize_vm_test_schedule(Some(&merged), &vm, self.now())?;
        self.write_plan(vm_id, &config, &[("enabled", json!(enabled))], &previous);
        if self.is_started() {
            self.sync_job(vm_id, &config);
        }
        Ok(self.get(vm_id))
    }

    /// `syncSchedules({ scope, vmIds, schedule, test })` (`body` is the route body).
    pub fn sync_schedules(&self, body: &Value) -> R<Value> {
        let schedule = body.get("schedule");
        let structure = normalize_schedule_structure(schedule)?;
        let now = self.now();
        let full = match body.get("test") {
            None | Some(Value::Null) => None,
            Some(t) => Some(normalize_sync_test(t, &structure, now)?),
        };
        let targets: Vec<String> = match body.get("scope").and_then(Value::as_str) {
            Some("all") => self
                .world
                .list()
                .iter()
                .map(|v| string(v.get("id")))
                .collect(),
            Some("ids") => {
                let ids = match body.get("vm_ids") {
                    None => Vec::new(),
                    Some(Value::Array(a)) => a.clone(),
                    Some(Value::Null) => {
                        return Err(ScheduleError::type_error(
                            "Cannot read properties of null (reading 'map')",
                        ));
                    }
                    Some(_) => {
                        return Err(ScheduleError::type_error("vmIds.map is not a function"));
                    }
                };
                let mut out: Vec<String> = Vec::new();
                for id in ids {
                    let s = trim(&str_or_empty(Some(&id))).to_owned();
                    if !s.is_empty() && !out.contains(&s) {
                        out.push(s);
                    }
                }
                if out.is_empty() {
                    return Err(ScheduleError::new("vm_ids is required when scope is ids"));
                }
                out
            }
            _ => return Err(ScheduleError::new("scope must be all or ids")),
        };
        let mut updated = Vec::new();
        let mut missing = Vec::new();
        for vm_id in targets {
            if self.vm(&vm_id).is_none() {
                missing.push(vm_id);
                continue;
            }
            if let Some(full) = &full {
                self.apply_full_test(&vm_id, &structure, full)?;
                updated.push(vm_id);
                continue;
            }
            let had_plan = self
                .settings
                .get(&key_for(&vm_id))
                .is_some_and(|v| truthy(Some(&v)));
            self.apply_schedule_structure(&vm_id, Some(&structure), had_plan, schedule)?;
            if !had_plan {
                if let Some(Value::Object(mut stored)) = self.settings.get(&key_for(&vm_id)) {
                    stored.insert("enabled".into(), json!(false));
                    self.settings.set(&key_for(&vm_id), &Value::Object(stored));
                    self.st.lock().jobs.remove(&vm_id);
                }
            }
            updated.push(vm_id);
        }
        Ok(json!({ "updated": updated, "missing": missing, "schedule": structure }))
    }

    fn apply_full_test(&self, vm_id: &str, structure: &Value, full: &SyncTest) -> R<()> {
        let vm = self.vm(vm_id).unwrap_or(Value::Null);
        let previous = self.previous(vm_id);
        let dialog = if is_codex(&vm) == full.codex {
            full.dialog.clone()
        } else if truthy(previous.get("model")) && truthy(previous.get("prompt")) {
            json!({
                "model": previous["model"], "prompt": previous["prompt"],
                "max_tokens": or_null(previous.get("max_tokens")),
                "reasoning_effort": or_null(previous.get("reasoning_effort")),
            })
        } else {
            self.default_dialog(&vm)?
        };
        let mut merge_input = spread(&[&json!({ "enabled": full.enabled }), structure, &dialog]);
        if has_own(Some(&full.explicit_mode), "mode") {
            merge_input["mode"] = full.mode.clone();
        }
        if has_own(Some(&full.explicit_mode), "auto_renew") {
            merge_input["auto_renew"] = full.auto_renew.clone();
        }
        let merged = merge_vm_test_schedule_preserve(Some(&merge_input), Some(&previous));
        let config = normalize_vm_test_schedule(Some(&merged), &vm, self.now())?;
        self.write_plan(vm_id, &config, &[], &previous);
        if self.is_started() {
            self.sync_job(vm_id, &config);
        }
        Ok(())
    }

    /// `remove(vmId)`.
    pub fn remove(&self, vm_id: &str) {
        self.st.lock().jobs.remove(vm_id);
        self.settings.remove(&key_for(vm_id));
        self.settings.remove(&renew_claim_key(vm_id));
    }

    /// `getDefaultTemplate()`.
    pub fn get_default_template(&self) -> Value {
        let Some(raw) = self
            .settings
            .get(VM_TEST_SCHEDULE_DEFAULT_KEY)
            .filter(Value::is_object)
        else {
            return Value::Null;
        };
        let Ok(structure) = normalize_schedule_structure(Some(&raw)) else {
            return Value::Null;
        };
        let mode = string(raw.get("mode"));
        let mode = if SCHEDULE_MODES.contains(&mode.as_str()) {
            mode
        } else {
            "test".into()
        };
        let auto_renew = mode == "preheat" && raw.get("auto_renew") == Some(&Value::Bool(true));
        spread(&[
            &structure,
            &json!({ "mode": mode, "auto_renew": auto_renew }),
        ])
    }

    /// `saveDefaultTemplate(input)`.
    pub fn save_default_template(&self, input: &Value) -> R<Value> {
        let structure = normalize_schedule_structure(Some(input))?;
        compile_structured_schedule(Some(&structure))?;
        let mode = match input.get("mode") {
            None | Some(Value::Null) => "test".to_owned(),
            v => string(v),
        };
        if !SCHEDULE_MODES.contains(&mode.as_str()) {
            return Err(ScheduleError::new("mode must be test or preheat"));
        }
        let auto_renew = input.get("auto_renew") == Some(&Value::Bool(true));
        if auto_renew && mode != "preheat" {
            return Err(ScheduleError::new("auto_renew requires mode=preheat"));
        }
        let saved = spread(&[
            &structure,
            &json!({ "mode": mode, "auto_renew": auto_renew }),
        ]);
        self.settings.set(VM_TEST_SCHEDULE_DEFAULT_KEY, &saved);
        Ok(saved)
    }

    /// `clearDefaultTemplate()`.
    pub fn clear_default_template(&self) {
        self.settings.remove(VM_TEST_SCHEDULE_DEFAULT_KEY);
    }

    /// `start()`.
    pub fn start(&self) {
        self.st.lock().started = true;
        self.reload();
        self.st.lock().sweep = self.world.has_window_end();
    }

    /// `stop()`.
    pub fn stop(&self) {
        let mut st = self.st.lock();
        st.started = false;
        st.jobs.clear();
        st.sweep = false;
    }

    /// `reload()`.
    pub fn reload(&self) {
        self.st.lock().jobs.clear();
        for (key, _) in self.settings.all() {
            let Some(vm_id) = key.strip_prefix(VM_TEST_SCHEDULE_PREFIX) else {
                continue;
            };
            if self.vm(vm_id).is_none() {
                self.settings.remove(&key);
                continue;
            }
            if let Some(s) = self.stored(vm_id) {
                if s["enabled"] == true {
                    self.sync_job(vm_id, &s);
                }
            }
        }
    }

    /// `_syncJob(vmId, schedule)`.
    fn sync_job(&self, vm_id: &str, schedule: &Value) {
        self.st.lock().jobs.remove(vm_id);
        if !self.is_started() || schedule["enabled"] != true || self.vm(vm_id).is_none() {
            return;
        }
        let Ok(spec) = cron::CronSpec::parse(&string(schedule.get("cron"))) else {
            return;
        };
        let timezone = string(schedule.get("timezone"));
        let next = cron::next_run(&spec, cron::zone(&timezone).as_ref(), self.now());
        self.st.lock().jobs.insert(
            vm_id.to_owned(),
            Job {
                spec: Arc::new(spec),
                timezone,
                next,
            },
        );
    }

    /// The jobs whose next run passed (each re-armed from `now`, croner's `schedule()`).
    pub fn due_runs(&self, now: i64) -> Vec<String> {
        let mut st = self.st.lock();
        let mut due = Vec::new();
        for (id, job) in st.jobs.iter_mut() {
            if job.next.is_some_and(|n| n <= now) {
                due.push(id.clone());
                job.next = cron::next_run(&job.spec, cron::zone(&job.timezone).as_ref(), now);
            }
        }
        due.sort();
        due
    }

    /// Every job's next run (ISO), for tests and the panel.
    pub fn jobs(&self) -> Vec<(String, Option<String>)> {
        let now = self.now();
        let st = self.st.lock();
        let mut out: Vec<(String, Option<String>)> = st
            .jobs
            .iter()
            .map(|(id, j)| {
                (
                    id.clone(),
                    cron::next_run(&j.spec, cron::zone(&j.timezone).as_ref(), now).map(iso_ms),
                )
            })
            .collect();
        out.sort();
        out
    }

    /// Include disabled schedules that have no active job.
    pub fn saved_vm_ids(&self) -> Vec<String> {
        let mut ids: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
        for (key, _) in self.settings.all() {
            if let Some(vm_id) = key.strip_prefix(VM_TEST_SCHEDULE_PREFIX)
                && !vm_id.is_empty()
            {
                ids.insert(vm_id.to_owned());
            }
        }
        ids.extend(self.st.lock().jobs.keys().cloned());
        ids.into_iter().collect()
    }

    pub fn running(&self) -> Vec<String> {
        let mut v: Vec<String> = self.st.lock().running.iter().cloned().collect();
        v.sort();
        v
    }

    fn is_claimed(&self, vm_id: &str, key: &Value) -> bool {
        self.settings
            .get(&renew_claim_key(vm_id))
            .is_some_and(|raw| raw.get("episode_key") == Some(key))
    }

    fn try_claim(&self, vm_id: &str, key: &Value) -> bool {
        if self.is_claimed(vm_id, key) {
            return false;
        }
        self.settings.set(
            &renew_claim_key(vm_id),
            &json!({ "episode_key": key, "claimed_at": iso_ms(self.now()) }),
        );
        true
    }

    fn note_skip(&self, vm_id: &str, reason: &str) {
        let now = self.now();
        {
            let mut st = self.st.lock();
            if let Some((r, at)) = st.skip_notified.get(vm_id) {
                if r == reason && now - at < PREHEAT_RENEW_SWEEP_SEC * 1000 {
                    return;
                }
            }
            st.skip_notified
                .insert(vm_id.to_owned(), (reason.to_owned(), now));
        }
        self.world
            .renew_gate_skip(json!({ "vmId": vm_id, "reason": reason, "at": now }));
    }

    fn maybe_record_skip(&self, vm_id: &str, reason: &str) {
        let normalized = if reason.is_empty() {
            "gate_blocked"
        } else {
            reason
        };
        if self.st.lock().skip_recorded.get(vm_id).map(String::as_str) == Some(normalized) {
            self.note_skip(vm_id, normalized);
            return;
        }
        let raw = self.settings.get(&key_for(vm_id));
        if raw.as_ref().and_then(|r| r.get("last_skipped")) == Some(&json!(normalized)) {
            self.st
                .lock()
                .skip_recorded
                .insert(vm_id.to_owned(), normalized.to_owned());
            self.note_skip(vm_id, normalized);
            return;
        }
        let Some(schedule) = self.stored(vm_id).filter(|s| s["enabled"] == true) else {
            return;
        };
        self.st
            .lock()
            .skip_recorded
            .insert(vm_id.to_owned(), normalized.to_owned());
        self.record_run(
            vm_id,
            &schedule,
            self.now(),
            &json!({ "ok": null, "skipped": normalized }),
        );
        self.note_skip(vm_id, normalized);
    }

    /// `_sweepElapsedWindows()`.
    pub async fn sweep_elapsed_windows(&self) {
        if !self.is_started() {
            return;
        }
        let now = self.now();
        for (key, raw) in self.settings.all() {
            let Some(vm_id) = key.strip_prefix(VM_TEST_SCHEDULE_PREFIX) else {
                continue;
            };
            if !truthy(Some(&raw))
                || raw.get("enabled") != Some(&Value::Bool(true))
                || raw.get("auto_renew") != Some(&Value::Bool(true))
            {
                continue;
            }
            if self.vm(vm_id).is_none() {
                continue;
            }
            let episode = self.world.renew_episode_key(vm_id);
            let Some(ek) = episode.get("key").filter(|k| truthy(Some(k))).cloned() else {
                continue;
            };
            if self.is_claimed(vm_id, &ek) {
                continue;
            }
            let end = match self.world.next_window_end(vm_id) {
                Some(Ok(v)) => v,
                _ => Value::Null,
            };
            let end_ms = match &end {
                Value::Number(n) => n.as_f64().unwrap_or(f64::NAN),
                _ => f64::NAN,
            };
            if !end_ms.is_finite() || end_ms <= 0.0 || end_ms > now as f64 {
                continue;
            }
            let (fire, reason) = self.preheat_gate(vm_id, true);
            if !fire {
                self.maybe_record_skip(vm_id, &reason);
                continue;
            }
            if !self.try_claim(vm_id, &ek) {
                continue;
            }
            self.run(
                vm_id,
                RunOpts {
                    auto_renew: true,
                    preheat_gate_checked: true,
                },
            )
            .await;
        }
    }

    /// Whether the auto-renew sweep is armed (started with `nextWindowEnd` wired).
    pub fn sweep_armed(&self) -> bool {
        let st = self.st.lock();
        st.started && st.sweep
    }

    /// `_preheatGate(vmId, { autoRenew })` → `(fire, reason)`.
    fn preheat_gate(&self, vm_id: &str, auto_renew: bool) -> (bool, String) {
        let probe = match self.world.window_state(vm_id) {
            Some(Ok(v)) => Some(v).filter(|v| truthy(Some(v))),
            _ => None,
        };
        if auto_renew
            && !probe
                .as_ref()
                .is_some_and(|p| p.is_object() || p.is_array())
        {
            return (false, "probe_unavailable".into());
        }
        if let Some(p) = &probe {
            if p.get("hasCredential") == Some(&Value::Bool(false)) {
                return (false, "no_credential".into());
            }
            if p.get("schedulable") == Some(&Value::Bool(false)) {
                return (false, "slot_not_schedulable".into());
            }
            if p.get("windowLive") == Some(&Value::Bool(true)) {
                let r = p.get("reason");
                let reason = if truthy(r) && !trim(&string(r)).is_empty() {
                    string(r)
                } else {
                    "window_live".into()
                };
                return (false, reason);
            }
        }
        (true, String::new())
    }

    /// `_run(vmId, opts)`.
    pub async fn run(&self, vm_id: &str, opts: RunOpts) {
        {
            let st = self.st.lock();
            if !st.started || st.running.contains(vm_id) {
                return;
            }
        }
        if self.vm(vm_id).is_none() {
            self.remove(vm_id);
            return;
        }
        let Some(schedule) = self.stored(vm_id).filter(|s| s["enabled"] == true) else {
            return;
        };
        let started_at = self.now();
        let preheat = schedule["mode"] == "preheat";
        if preheat && !opts.preheat_gate_checked {
            let (fire, reason) = self.preheat_gate(vm_id, opts.auto_renew);
            if !fire {
                self.record_run(
                    vm_id,
                    &schedule,
                    started_at,
                    &json!({ "ok": null, "skipped": reason }),
                );
                return;
            }
        }
        self.st.lock().running.insert(vm_id.to_owned());
        let params = json!({
            "model": schedule["model"],
            "prompt": schedule["prompt"],
            "max_tokens": schedule["max_tokens"],
            "reasoning_effort": schedule["reasoning_effort"],
            "requireCodexTerminal": preheat,
        });
        let result = match self.world.run_test(vm_id, params).await {
            Ok(r) => r,
            Err(e) => json!({ "ok": false, "error": e }),
        };
        let mut st = self.st.lock();
        st.running.remove(vm_id);
        if !st.started {
            return;
        }
        drop(st);
        self.record_run(vm_id, &schedule, started_at, &result);
    }

    /// `_recordRun(vmId, schedule, startedAt, result)`.
    fn record_run(&self, vm_id: &str, schedule: &Value, started_at: i64, result: &Value) {
        let Some(Value::Object(current)) = self.settings.get(&key_for(vm_id)) else {
            return;
        };
        if str_or_empty(current.get("revision")) != string(schedule.get("revision"))
            || self.vm(vm_id).is_none()
        {
            return;
        }
        let d = number(result.get("duration_ms"));
        let duration = if d.is_finite()
            && d.fract() == 0.0
            && d.abs() <= 9_007_199_254_740_991.0
            && d >= 0.0
        {
            crate::js::num(d)
        } else {
            json!((self.now() - started_at).max(0))
        };
        let skipped = result
            .get("skipped")
            .filter(|v| truthy(Some(v)))
            .cloned()
            .unwrap_or(Value::Null);
        let last_ok = if skipped.is_null() {
            json!(result.get("ok") == Some(&Value::Bool(true)))
        } else {
            Value::Null
        };
        if last_ok == true {
            self.st.lock().skip_recorded.remove(vm_id);
        }
        let last_error = if last_ok == false {
            json!(compact_error(result.get("error")))
        } else if !skipped.is_null() {
            json!(format!("skipped: {}", string(Some(&skipped))))
        } else {
            Value::Null
        };
        let mut row = current;
        row.insert("last_run_at".into(), json!(iso_ms(started_at)));
        row.insert("last_ok".into(), last_ok);
        row.insert("last_duration_ms".into(), duration);
        row.insert("last_error".into(), last_error);
        row.insert("last_skipped".into(), skipped);
        self.settings.set(&key_for(vm_id), &Value::Object(row));
    }
}

/// The S9 port: per-plan cron fires and the once-a-minute renew sweep.
pub struct TestSchedulePort {
    pub runner: Arc<VmTestScheduleRunner>,
}

impl vm2_slotjobs::misc::TestSchedulePort for TestSchedulePort {
    fn due_runs(&self, now_ms: i64) -> Vec<String> {
        // `start()` at leader activation (the job only ticks on the leader).
        if !self.runner.is_started() {
            self.runner.start();
        }
        self.runner.due_runs(now_ms)
    }
    fn run<'a>(&'a self, vm_id: &'a str) -> BoxFut<'a, ()> {
        Box::pin(self.runner.run(vm_id, RunOpts::default()))
    }
    fn renew_sweep<'a>(&'a self) -> BoxFut<'a, ()> {
        Box::pin(async move {
            if self.runner.sweep_armed() {
                self.runner.sweep_elapsed_windows().await;
            }
        })
    }
}
