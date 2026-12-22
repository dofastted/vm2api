//! One `claude_vm` node + its virtual-pool member (scheduler-runtime.mjs:3243-3394, v2.0.203), the
//! loop body of `buildConfigSnapshot` for a Claude slot summary.

use crate::js::{
    Js, clamp_int, coalesce, is_integer_number, is_nullish, n, opt_num, optional_positive_int,
    path, positive_int_or_null, prop, to_js_string, truthy,
};
use crate::tier::{claude_schedule_level_at, resolve_claude_plan_tier};
use serde_json::{Map, Value, json};
use vm2_core::jscompat_local::string::js_trim;
use vm2_sched_helpers::slot::engine::CragOpts;
use vm2_sched_helpers::slot::env::SlotEnv;
use vm2_sched_helpers::slot::jscompat_local::json::JsValue;
use vm2_sched_helpers::slot::json_bridge::from_serde;

/// `formatNodeKey(type, id)`.
pub fn format_node_key(node_type: &str, node_id: &str) -> String {
    let t = js_trim(node_type);
    let id = js_trim(node_id);
    if t.is_empty() || id.is_empty() {
        return String::new();
    }
    format!("{t}:{id}")
}

/// What the loop body needs besides the summary itself.
pub struct SlotCtx<'a> {
    pub routing: &'a Value,
    pub routing_js: &'a JsValue,
    pub env: &'a SlotEnv,
    pub project_root: &'a str,
    pub process_arch: &'a str,
    /// Filesystem reader for the CRAG manifest cold-start fallback (injected; this crate does no IO).
    pub manifest_fs: &'a dyn vm2_sched_helpers::slot::kernel_config::ManifestFs,
    /// Cached kernel health per slot id (`peekRustHealth`), when the caller has one.
    pub health: Option<&'a Map<String, Value>>,
    pub now: f64,
    pub reset_priority: bool,
    pub default_vm_conc: f64,
    pub default_vm_rpm: Option<f64>,
    pub default_primary_sessions: Option<f64>,
    pub default_subagents: Option<f64>,
}

/// The node, the member and the auto-tier part (`Some` in auto mode).
pub struct SlotOut {
    pub node: Value,
    pub member: Value,
    pub auto_tier_part: Option<String>,
}

/// `findAccountForVm(vm, lookup)` (:1078): by `claude.account_uuid`, `account_uuid`, `id`, then the
/// first account whose `vm_id` is this slot.
pub fn find_account_for_vm<'a>(vm: &Value, accounts: &'a [Value]) -> Option<&'a Value> {
    let v = Some(vm);
    let id_of = |a: &Value| {
        let raw = coalesce(&[
            prop(Some(a), "account_id").filter(|x| truthy(Some(x))),
            prop(Some(a), "id").filter(|x| truthy(Some(x))),
        ]);
        js_trim(&if truthy(raw) {
            to_js_string(raw)
        } else {
            String::new()
        })
        .to_owned()
    };
    // byId keeps the last account with a given id (Map#set overwrites).
    for k in [
        path(v, &["claude", "account_uuid"]),
        prop(v, "account_uuid"),
        prop(v, "id"),
    ] {
        if !truthy(k) {
            continue;
        }
        let key = to_js_string(k);
        if let Some(hit) = accounts.iter().rev().find(|a| {
            let id = id_of(a);
            !id.is_empty() && id == key
        }) {
            return Some(hit);
        }
    }
    let vm_id = to_js_string(prop(v, "id"));
    // byVmId keeps the first account per vm_id.
    accounts.iter().find(|a| {
        let raw = prop(Some(a), "vm_id");
        let s = if truthy(raw) {
            js_trim(&to_js_string(raw)).to_owned()
        } else {
            String::new()
        };
        !s.is_empty() && s == vm_id
    })
}

/// `isConcurrencyPinned(policy)` (pool/tier-limits.mjs:24).
pub(crate) fn is_concurrency_pinned(policy: Js<'_>) -> bool {
    match prop(policy, "concurrencyOverride") {
        Some(Value::Bool(true)) => true,
        Some(Value::Bool(false)) => false,
        _ => !is_nullish(prop(policy, "maxConcurrency")),
    }
}

/// CRAG accepts dispatch `cache_ttl: "none"` (zero synthetic breakpoints, caller markers only).
pub const CAP_REQUEST_CACHE_TTL_NONE: &str = "request_cache_ttl_none";
/// CRAG aligns `# Memory` to `caller_cwd` instead of the legacy slot `effective_work_root`.
pub const CAP_CALLER_CWD_MEMORY_ALIGN_V1: &str = "caller_cwd_memory_align_v1";
/// CRAG (vm2api#4806) shows the caller cwd exactly as forwarded on every OS pairing, never
/// re-roots it under the slot work root, and takes `# Memory` from a forwarded client memory dir.
pub const CAP_CALLER_PATHS_VERBATIM_V1: &str = "caller_paths_verbatim_v1";
/// Capabilities for which the current worker can withdraw an installed feature.
pub const CRAG_WORKER_CAPS: [&str; 3] = [
    CAP_REQUEST_CACHE_TTL_NONE,
    CAP_CALLER_CWD_MEMORY_ALIGN_V1,
    CAP_CALLER_PATHS_VERBATIM_V1,
];

fn cached_health<'a>(id: &str, ctx: &'a SlotCtx<'_>) -> Option<&'a Value> {
    if ctx.project_root.is_empty() {
        None
    } else {
        ctx.health.and_then(|h| h.get(id))
    }
}

/// `collectVmHealthCapabilities(vm, projectRoot, null, routing)` (:1413): the cached kernel health
/// (`peekRustHealth`, 60 s), the record's capability lists, the headless transport, then the
/// installed CRAG manifest.
pub fn collect_vm_health_capabilities(vm: &Value, ctx: &SlotCtx<'_>) -> Vec<String> {
    let v = Some(vm);
    let id = to_js_string(prop(v, "id"));
    let health = cached_health(&id, ctx);
    let mut caps: Vec<String> = Vec::new();
    let mut add = |list: Js<'_>| {
        if let Some(Value::Array(items)) = list {
            for e in items {
                let s = if truthy(Some(e)) {
                    js_trim(&to_js_string(Some(e))).to_owned()
                } else {
                    String::new()
                };
                if !s.is_empty() && !caps.contains(&s) {
                    caps.push(s);
                }
            }
        }
    };
    add(prop(health, "capabilities"));
    add(path(v, &["workerStatus", "capabilities"]));
    add(path(v, &["worker_status", "capabilities"]));
    add(path(v, &["runtime", "capabilities"]));
    add(path(v, &["kernel_installation", "capabilities"]));
    add(prop(v, "capabilities"));
    let transport = [
        prop(health, "transport"),
        path(v, &["workerStatus", "transport"]),
        path(v, &["worker_status", "transport"]),
        path(v, &["runtime", "transport"]),
    ]
    .into_iter()
    .find(|t| truthy(*t))
    .flatten();
    if transport.and_then(Value::as_str) == Some("headless_bridge")
        && !caps.iter().any(|c| c == "headless_claude_bridge_v1")
    {
        caps.push("headless_claude_bridge_v1".into());
    }
    if caps.is_empty() && !ctx.project_root.is_empty() {
        let js = from_serde(vm);
        let crag_like =
            vm2_sched_helpers::slot::kind::is_custom_os_slot(&js, &Default::default(), ctx.env)
                || vm2_sched_helpers::slot::engine::resolve_kernel_dataplane(&js, ctx.routing_js)
                    == Some("crag");
        if !vm2_sched_helpers::slot::kind::is_codex_vm(&js) && crag_like {
            let home = format!("{}/vms/{id}/cli-home", ctx.project_root);
            if let Some(manifest) =
                vm2_sched_helpers::slot::kernel_config::active_crag_manifest_for_slot(
                    ctx.manifest_fs,
                    ctx.project_root,
                    &js,
                    &home,
                    ctx.env,
                    ctx.process_arch,
                )
            {
                if let Some(JsValue::Array(items)) = manifest.get("capabilities") {
                    for e in items {
                        let s = if e.truthy() {
                            js_trim(&e.to_js_string()).to_owned()
                        } else {
                            String::new()
                        };
                        if !s.is_empty() && !caps.contains(&s) {
                            caps.push(s);
                        }
                    }
                }
            }
        }
    }
    caps
}

/// `buildVmRuntimeCapabilities(vm, { projectRoot, routing })` (:1463): health capabilities as
/// `true`, the custom-OS flags, then the record's explicit boolean map; `None` when empty.
pub fn build_vm_runtime_capabilities(
    vm: &Value,
    ctx: &SlotCtx<'_>,
    env: &SlotEnv,
) -> Option<Value> {
    let mut caps = Map::new();
    let js = from_serde(vm);
    let is_codex = vm2_sched_helpers::slot::kind::is_codex_vm(&js);
    if !is_codex {
        for c in collect_vm_health_capabilities(vm, ctx) {
            caps.insert(c, Value::Bool(true));
        }
    }
    let kernel = prop(Some(vm), "kernel")
        .filter(|k| truthy(Some(k)))
        .map(|k| to_js_string(Some(k)))
        .unwrap_or_default();
    if vm2_sched_helpers::slot::kind::is_crag_debian13_kernel(&kernel) {
        caps.insert("os_crag_debian13".into(), Value::Bool(true));
    }
    let opts = Default::default();
    if vm2_sched_helpers::slot::kind::is_custom_os_slot(&js, &opts, env) {
        caps.insert("os_custom_store_ro".into(), Value::Bool(true));
    }
    if vm2_sched_helpers::slot::kind::is_kvm_runtime(&js)
        && vm2_sched_helpers::slot::kind::is_custom_kvm_mode(&js, &opts, env)
    {
        caps.insert("os_custom_erofs".into(), Value::Bool(true));
        caps.insert("os_kvm_native_smbios".into(), Value::Bool(true));
    }
    if let Some(Value::Object(m)) = prop(Some(vm), "runtime_capabilities") {
        for (k, v) in m {
            let key = js_trim(k).to_owned();
            if !key.is_empty() {
                if let Value::Bool(b) = v {
                    caps.insert(key, Value::Bool(*b));
                }
            }
        }
    }
    // A topology snapshot can seed a new scheduler before its first direct probe. Keep
    // omissions in an actual worker report distinct from a missing report (#4718).
    if !is_codex
        && let Some(live) = cached_health(&to_js_string(prop(Some(vm), "id")), ctx)
            .and_then(|h| h.get("capabilities"))
            .and_then(Value::as_array)
    {
        for key in CRAG_WORKER_CAPS {
            let supported = live.iter().any(|v| v.as_str().map(str::trim) == Some(key));
            caps.insert(key.into(), Value::Bool(supported));
        }
    }
    // vm2api#4806: verbatim caller paths come only from the running worker's fresh probe answer
    // (`apply_probe_answer`), never from install records, persisted lists or replayed health.
    caps.remove(CAP_CALLER_PATHS_VERBATIM_V1);
    (!caps.is_empty()).then_some(Value::Object(caps))
}

/// `normalizeModelAllowlist(vm)` (:747).
pub fn normalize_model_allowlist(vm: &Value) -> Vec<String> {
    let raw = coalesce(&[
        path(Some(vm), &["policy", "allowed_models"]),
        prop(Some(vm), "allowed_models"),
    ]);
    let Some(Value::Array(items)) = raw else {
        return Vec::new();
    };
    let mut out: Vec<String> = Vec::new();
    for m in items {
        let s = if truthy(Some(m)) {
            js_trim(&to_js_string(Some(m))).to_owned()
        } else {
            String::new()
        };
        if !s.is_empty() && !out.contains(&s) {
            out.push(s);
        }
    }
    out
}

/// `buildActiveHoursWindow(vm, now)` (:753).
pub fn build_active_hours_window(vm: &Value, now: f64) -> Option<Value> {
    let ah = vm2_sched_helpers::panel::slots::summary::active_hours_of(vm);
    if !ah.is_object() {
        return None;
    }
    let tz = vm2_sched_helpers::panel::slots::summary::active_hours_zone_of(&ah, vm);
    let z = vm2_sched_helpers::panel::tz::zone(&tz);
    let (y, mo, d, h, mi, _) = vm2_sched_helpers::panel::tz::zoned_parts(&z, now as i64);
    let wall_ms = days_from_civil(y, mo, d) * 86_400_000 + h * 3_600_000 + mi * 60_000;
    let floor_min = (now / 60_000.0).floor() * 60_000.0;
    let offset = ((wall_ms as f64 - floor_min) / 60_000.0).round();
    let mut m = Map::new();
    m.insert(
        "start".into(),
        ah.get("start").cloned().unwrap_or(Value::Null),
    );
    m.insert("end".into(), ah.get("end").cloned().unwrap_or(Value::Null));
    m.insert("timezone".into(), Value::String(tz));
    if let Some(Value::Array(days)) = ah.get("days") {
        if !days.is_empty() {
            m.insert("days".into(), Value::Array(days.clone()));
        }
    }
    m.insert("utc_offset_minutes".into(), n(offset));
    Some(Value::Object(m))
}

/// Proleptic Gregorian day number of `y-m-d` (Howard Hinnant's algorithm), `Date.UTC` compatible.
fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// `resolveAccountSessionKey(vm)` (pool/daily-session-gate.mjs:206).
pub fn resolve_account_session_key(vm: &Value) -> String {
    let v = Some(vm);
    let uuid = crate::js::or(
        path(v, &["claude", "account_uuid"]),
        prop(v, "account_uuid"),
    );
    let a = if truthy(uuid) {
        js_trim(&to_js_string(uuid)).to_owned()
    } else {
        String::new()
    };
    if !a.is_empty() {
        return a;
    }
    let id = prop(v, "id");
    if truthy(id) {
        js_trim(&to_js_string(id)).to_owned()
    } else {
        String::new()
    }
}

/// `isQuotaParkReason || isQuotaWindowReason` (`isSoftQuotaTempParkReason`, :717).
pub fn is_soft_quota_temp_park_reason(reason: &str) -> bool {
    if reason.is_empty() {
        return false;
    }
    static PARK: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r"(?i)^quota_\d+[mhd]|account_quota_exhausted|^rate_limited$")
            .unwrap_or_else(|e| panic!("park regex: {e}"))
    });
    static WINDOW: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r"^quota_\d+[mhd]").unwrap_or_else(|e| panic!("window regex: {e}"))
    });
    PARK.is_match(reason) || WINDOW.is_match(reason)
}

/// `tempUnschedulableState(vm, now)` (:722) → `(active, until, reason)`.
pub fn temp_unschedulable_state(vm: &Value, now: f64) -> (bool, Option<f64>, Option<String>) {
    let (until, reason) = vm2_sched_helpers::panel::slots::summary::read_vm_temp_park(vm, now);
    let until = until.as_f64();
    let active = until.is_some_and(|u| u > now);
    (
        active,
        if active { until } else { None },
        reason.as_str().map(str::to_owned),
    )
}

/// The loop body for one Claude slot summary (scheduler-runtime.mjs:3243-3394, v2.0.203): `i` = its
/// index in `listVms` (Claude and Codex slots interleaved, Node's `member_order`);
/// `live_reset_7d_ms` = `liveResetByKey.get(node_key)` (the engine's `/internal/v1/live`
/// `quota_reset_7d_at_ms` when `> 0`, else `None`).
pub fn build_claude_node(
    vm: &Value,
    i: usize,
    acct: Option<&Value>,
    live_reset_7d_ms: Option<f64>,
    ctx: &SlotCtx<'_>,
) -> Option<SlotOut> {
    let v = Some(vm);
    if !truthy(prop(v, "id")) {
        return None;
    }
    let node_id = to_js_string(prop(v, "id"));
    let node_key = format_node_key("claude_vm", &node_id);
    let (level, auto) =
        claude_schedule_level_at(vm, acct, live_reset_7d_ms, ctx.now, ctx.reset_priority);
    let auto_tier_part =
        auto.then(|| format!("{node_key}:{}", crate::js::to_js_string(Some(&n(level)))));
    let owner = {
        let raw = prop(v, "owner_user_id");
        let s = if truthy(raw) {
            js_trim(&to_js_string(raw)).to_owned()
        } else {
            String::new()
        };
        if s.is_empty() {
            crate::PLATFORM_OWNER_SENTINEL.to_owned()
        } else {
            s
        }
    };
    let policy = prop(v, "policy");
    let policy_conc_pinned = is_concurrency_pinned(policy)
        || (prop(policy, "concurrencyOverride") != Some(&Value::Bool(false))
            && positive_int_or_null(prop(policy, "max_concurrency")).is_some());
    let explicit_max_conc = (if policy_conc_pinned {
        positive_int_or_null(coalesce(&[
            prop(policy, "max_concurrency"),
            prop(policy, "maxConcurrency"),
        ]))
    } else {
        None
    })
    .or_else(|| positive_int_or_null(prop(v, "max_concurrency")))
    .or_else(|| positive_int_or_null(prop(acct, "max_concurrency")));
    let has_explicit_override_flag = prop(policy, "sessionSlotsOverride").is_some()
        || prop(v, "session_slots_override").is_some()
        || prop(policy, "sessionsOverride").is_some()
        || prop(v, "max_sessions_override").is_some();
    let policy_sess_pinned = if has_explicit_override_flag {
        [
            prop(policy, "sessionSlotsOverride"),
            prop(v, "session_slots_override"),
            prop(policy, "sessionsOverride"),
            prop(v, "max_sessions_override"),
        ]
        .iter()
        .any(|x| *x == Some(&Value::Bool(true)))
    } else {
        true
    };
    let explicit_max_sessions = if policy_sess_pinned {
        positive_int_or_null(coalesce(&[
            prop(policy, "session_slots"),
            prop(policy, "sessionSlots"),
            prop(policy, "max_sessions"),
            prop(policy, "maxSessions"),
            prop(v, "session_slots"),
            prop(v, "max_sessions"),
        ]))
    } else {
        None
    };
    let js_vm = from_serde(vm);
    let caps = collect_vm_health_capabilities(vm, ctx);
    let caps_js = JsValue::Array(caps.iter().map(|c| JsValue::String(c.clone())).collect());
    let caps_opt = CragOpts::caps(Some(&caps_js));
    let use_v4 = vm2_sched_helpers::slot::engine::is_headless_bridge_slot(Some(&js_vm), &caps_opt)
        || vm2_sched_helpers::slot::kind::is_custom_os_slot(&js_vm, &Default::default(), ctx.env)
        || vm2_sched_helpers::slot::engine::resolve_kernel_dataplane(&js_vm, ctx.routing_js)
            == Some("crag");
    let caps_for_count = if caps.is_empty() {
        CragOpts::none()
    } else {
        CragOpts::caps(Some(&caps_js))
    };
    let v4_capacity = use_v4.then(|| {
        vm2_sched_helpers::slot::capacity::effective_slot_count(
            &js_vm,
            ctx.routing_js,
            &caps_for_count,
            ctx.env,
        )
    });
    let fallback_conc = v4_capacity.unwrap_or(ctx.default_vm_conc);
    let max_conc = clamp_int(explicit_max_conc.map(n).as_ref(), 1.0, 256.0, fallback_conc);
    let session_slots_default = vm2_sched_helpers::slot::engine::resolve_session_slots(
        &JsValue::Object(Default::default()),
        ctx.routing_js,
    );
    let fallback_max_sessions = match v4_capacity {
        Some(cap) => session_slots_default.min(cap),
        None => session_slots_default.min(max_conc.max(
            vm2_sched_helpers::slot::capacity::effective_slot_count(
                &js_vm,
                ctx.routing_js,
                &CragOpts::none(),
                ctx.env,
            ),
        )),
    };
    let max_sessions = clamp_int(
        explicit_max_sessions.map(n).as_ref(),
        1.0,
        256.0,
        fallback_max_sessions,
    );
    let primary_ov_off = coalesce(&[
        prop(policy, "maxPrimarySessionsOverride"),
        prop(v, "max_primary_sessions_override"),
    ]) == Some(&Value::Bool(false));
    let max_primary = if primary_ov_off {
        None
    } else {
        optional_positive_int(coalesce(&[
            prop(policy, "max_primary_sessions"),
            prop(policy, "maxPrimarySessions"),
            prop(v, "max_primary_sessions"),
        ]))
    }
    .or(ctx.default_primary_sessions);
    let sub_ov_off = coalesce(&[
        prop(policy, "maxSubagentsPerSessionOverride"),
        prop(v, "max_subagents_per_session_override"),
    ]) == Some(&Value::Bool(false));
    let raw_sub = if sub_ov_off {
        None
    } else {
        coalesce(&[
            prop(policy, "max_subagents_per_session"),
            prop(policy, "maxSubagentsPerSession"),
            prop(v, "max_subagents_per_session"),
        ])
    };
    let max_subagents = if !is_nullish(raw_sub) && is_integer_number(raw_sub) {
        Some(crate::js::to_number(raw_sub).max(0.0))
    } else {
        ctx.default_subagents
    };
    let rpm_src = coalesce(&[
        prop(policy, "max_rpm"),
        prop(policy, "maxRpm"),
        prop(v, "max_rpm"),
        prop(acct, "max_rpm"),
    ]);
    let max_rpm = if is_nullish(rpm_src) {
        ctx.default_vm_rpm
    } else {
        optional_positive_int(rpm_src)
    };
    // `clampInt(vm?.policy?.weight ?? vm?.weight, 1, 1000, 10)` (v2.0.203: no effectiveSlotWeight).
    let sub_weight = clamp_int(
        coalesce(&[prop(policy, "weight"), prop(v, "weight")]),
        1.0,
        1000.0,
        10.0,
    );
    let status_lower = if truthy(prop(v, "status")) {
        to_js_string(prop(v, "status")).to_lowercase()
    } else {
        String::new()
    };
    let enabled = status_lower != "deleted" && status_lower != "disabled";
    let plan_tier = resolve_claude_plan_tier(vm, acct);
    let quota_override = vm2_sched_helpers::panel::slots::quota::vm_quota_override_of(v);
    let allowlist = normalize_model_allowlist(vm);
    let active_hours = build_active_hours_window(vm, ctx.now);
    let account_session_key = resolve_account_session_key(vm);

    let mut node = Map::new();
    node.insert("node_key".into(), json!(node_key));
    node.insert("node_type".into(), json!("claude_vm"));
    node.insert("node_id".into(), json!(node_id));
    node.insert("provider".into(), json!("anthropic"));
    node.insert("protocol".into(), json!("anthropic"));
    node.insert("owner_id".into(), json!(owner));
    node.insert("plan_tier".into(), json!(plan_tier));
    // `schedInfo.mode === 'auto' && resetPriority` gates both (v2.0.203).
    let auto_reset = auto && ctx.reset_priority;
    node.insert(
        "weight_tier_mode".into(),
        json!(if auto_reset { "auto7d_reset" } else { "manual" }),
    );
    node.insert(
        "weight_tier".into(),
        n(clamp_int(Some(&n(level)), 1.0, 10.0, 5.0)),
    );
    node.insert(
        "auto_weight_tier".into(),
        if auto_reset {
            n(clamp_int(Some(&n(level)), 1.0, 7.0, 1.0))
        } else {
            Value::Null
        },
    );
    node.insert("sub_weight".into(), n(sub_weight));
    node.insert("supported_models".into(), json!([]));
    if let Some(q) = quota_override {
        node.insert("quota_override".into(), q);
    }
    if !allowlist.is_empty() {
        node.insert("model_allowlist".into(), json!(allowlist));
    }
    if let Some(w) = active_hours {
        node.insert("active_hours_window".into(), w);
    }
    if !account_session_key.is_empty() {
        node.insert("account_session_key".into(), json!(account_session_key));
    }
    node.insert(
        "capacity".into(),
        json!({
            "max_concurrency": n(max_conc),
            "max_sessions": n(max_sessions),
            "max_primary_sessions": opt_num(max_primary),
            "max_subagents_per_session": opt_num(max_subagents),
            "max_rpm": opt_num(max_rpm),
        }),
    );
    node.insert("enabled".into(), json!(enabled));
    let (_, park_until, park_reason) = temp_unschedulable_state(vm, ctx.now);
    if let Some(until) = park_until {
        let soft = park_reason
            .as_deref()
            .is_some_and(is_soft_quota_temp_park_reason);
        if !soft {
            node.insert("temp_unschedulable_until_ms".into(), n(until));
            if let Some(r) = park_reason.filter(|r| !r.is_empty()) {
                node.insert("temp_unschedulable_reason".into(), json!(r));
            }
        }
    }
    let member = json!({
        "node_key": node_key,
        "node_type": "claude_vm",
        "node_id": node_id,
        "enabled": enabled,
        "member_role": "active",
        "weight_tier_override": null,
        "sub_weight_override": null,
        "member_order": i,
    });
    Some(SlotOut {
        node: Value::Object(node),
        member,
        auto_tier_part,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn vm_with_active_hours(tz: &str) -> Value {
        json!({ "policy": { "active_hours": {
            "start": "09:00", "end": "18:00", "timezone": tz, "days": [1, 2, 3, 4, 5]
        } } })
    }

    #[test]
    fn active_hours_window_uses_the_configured_non_utc_zone() {
        // 2026-12-17T16:00:00Z = 2026-12-18 00:00 Asia/Shanghai.
        let now = 1_797_523_200_000.0;
        let w = build_active_hours_window(&vm_with_active_hours("Asia/Shanghai"), now).unwrap();
        assert_eq!(w["timezone"], "Asia/Shanghai");
        assert_eq!(w["utc_offset_minutes"].as_f64(), Some(480.0));
        assert_eq!(w["start"], "09:00");
        assert_eq!(w["end"], "18:00");
        assert_eq!(w["days"], json!([1, 2, 3, 4, 5]));

        // DST-observing zone: EST in winter, EDT in summer (2026-07-01T12:00:00Z).
        let ny = vm_with_active_hours("America/New_York");
        let winter = build_active_hours_window(&ny, now).unwrap();
        assert_eq!(winter["utc_offset_minutes"].as_f64(), Some(-300.0));
        let summer = build_active_hours_window(&ny, 1_782_907_200_000.0).unwrap();
        assert_eq!(summer["utc_offset_minutes"].as_f64(), Some(-240.0));
    }

    #[test]
    fn active_hours_window_falls_back_to_utc_for_invalid_zones() {
        let now = 1_797_523_200_000.0;
        for tz in ["../../etc/passwd", "Not/AZone", ""] {
            let w = build_active_hours_window(&vm_with_active_hours(tz), now).unwrap();
            assert_eq!(w["timezone"], "UTC", "{tz:?}");
            assert_eq!(w["utc_offset_minutes"].as_f64(), Some(0.0), "{tz:?}");
        }
    }

    #[test]
    fn session_seat_overrides_respect_override_flags_and_inherit_pool_defaults() {
        let now = 1_797_523_200_000.0;
        let input = crate::TopologyInput::default();
        let routing_js = vm2_sched_helpers::slot::json_bridge::from_serde(&input.routing);
        let ctx = SlotCtx {
            routing: &input.routing,
            routing_js: &routing_js,
            env: &input.slot_env,
            project_root: &input.project_root,
            process_arch: "x86_64",
            manifest_fs: input.manifest_fs.as_ref(),
            health: None,
            now,
            reset_priority: true,
            default_vm_conc: 4.0,
            default_vm_rpm: None,
            default_primary_sessions: Some(2.0),
            default_subagents: Some(3.0),
        };
        let vm_stale = json!({
            "id": "vm-stale-ov",
            "status": "running",
            "policy": {
                "maxPrimarySessionsOverride": false,
                "maxPrimarySessions": 9,
                "maxSubagentsPerSessionOverride": false,
                "maxSubagentsPerSession": 8
            }
        });
        let out = build_claude_node(&vm_stale, 0, None, None, &ctx).expect("claude node");
        assert_eq!(out.node["capacity"]["max_primary_sessions"], json!(2));
        assert_eq!(out.node["capacity"]["max_subagents_per_session"], json!(3));

        let vm_ov = json!({
            "id": "vm-explicit-ov",
            "status": "running",
            "policy": {
                "maxPrimarySessionsOverride": true,
                "maxPrimarySessions": 5,
                "maxSubagentsPerSessionOverride": true,
                "maxSubagentsPerSession": 4
            }
        });
        let out_ov = build_claude_node(&vm_ov, 0, None, None, &ctx).expect("claude node ov");
        assert_eq!(out_ov.node["capacity"]["max_primary_sessions"], json!(5));
        assert_eq!(
            out_ov.node["capacity"]["max_subagents_per_session"],
            json!(4)
        );
    }
}
