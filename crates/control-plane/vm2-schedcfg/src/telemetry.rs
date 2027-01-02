//! The record-derived part of `buildTelemetryBatch` (scheduler-runtime.mjs:3630-3843).
//!
//! The snapshot only marks a node `enabled` by status `deleted` / `disabled`; whether a running
//! slot may take work (stopped, `schedulable: false`, a hard temp park, an IPv6-blocked proxy, the
//! Gemini host prerequisites) reaches the engine through telemetry. Node pushes the full batch every 2 s
//! (45 s heartbeat); vm2d pushes this batch right after every topology push and on its resync tick.
//!
//! Ported per Claude slot: `schedulable` / `unschedulable_reason` from `vm.unschedulable`,
//! `schedulable === false` (not a leftover quota auto-off), hard-down status, hard temp park;
//! `active_hours_ok` / `active_hours_window`; `proxy_ready` (blocked IPv6 proxy); `plan_tier`;
//! `quota_override`; `model_allowlist`; the temp-park fields; `runtime_capabilities`.
//! Per Gemini environment: `schedulable` / `unschedulable_reason` from the host projection,
//! `host_memory_pressure`, `proxy_ready`, `crag_license_ok`.
//!
//! TELEM ([`build_telemetry_batch`] / [`claude_update_live`]): the live part over [`SlotLive`] /
//! [`LiveCtx`] the caller gathers — the 238 node gate ([`crate::gate`]), host memory pressure, CRAG
//! license, external in-flight, `daily_sessions_used`, the quota fields of
//! `extractQuotaDetailsForVm`, `kernel_busy` / `runtime_max_concurrency`, and Gemini dynamic quota
//! fields when Gemini is not dataplane-owned, in Node's key order.

use crate::claude::{
    build_active_hours_window, format_node_key, is_soft_quota_temp_park_reason,
    normalize_model_allowlist, temp_unschedulable_state,
};
use crate::gemini::env_node_id;
use crate::js::{is_nullish, prop, to_js_string, truthy};
use crate::tier::resolve_claude_plan_tier;
use serde_json::{Map, Value, json};

/// `isLeftoverQuotaScheduleOff(vm)` (pool/availability.mjs:560).
fn is_leftover_quota_schedule_off(vm: &Value) -> bool {
    let v = Some(vm);
    if prop(v, "schedule_manual") == Some(&Value::Bool(true)) {
        return false;
    }
    if prop(v, "schedulable") != Some(&Value::Bool(false)) {
        return false;
    }
    let reason = prop(v, "schedule_disabled_reason");
    let s = if is_nullish(reason) {
        String::new()
    } else {
        to_js_string(reason)
    };
    static RE: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r"^quota_\d+[mhd]").unwrap_or_else(|e| panic!("quota window regex: {e}"))
    });
    RE.is_match(&s)
}

/// Epoch ms of the slot's latest OAuth credential rotation (`vm.claude.refreshed_at`), or `None`
/// when the record has no parsable timestamp. The scheduler uses it to recognise a 401 that
/// only reports the token a rotation replaced (#4740).
fn credential_rotated_at_ms(vm: &Value) -> Option<u64> {
    let raw = crate::js::path(Some(vm), &["claude", "refreshed_at"])
        .or_else(|| prop(Some(vm), "refreshed_at"))?;
    let ms = vm2_core::jscompat_local::time::date_parse(&to_js_string(Some(raw)))?;
    (ms.is_finite() && ms > 0.0).then_some(ms as u64)
}

/// The proxy pool as `vmProxyReady` sees it (`readinessById` / `readinessByVmId`).
pub struct ProxyView<'a> {
    pub rows: &'a [vm2_sched_helpers::slot::jscompat_local::json::JsObject],
    pub ipv6_enabled: bool,
}

/// `vmProxyReady(vm, proxyPool, proxyBlockedReason(vm.proxy))` (:454).
fn proxy_ready(vm: &Value, ipv6_enabled: bool, pool: Option<&ProxyView<'_>>) -> bool {
    use vm2_sched_helpers::slot::jscompat_local::json::JsValue;
    let p = prop(Some(vm), "proxy").map(vm2_sched_helpers::slot::json_bridge::from_serde);
    if vm2_sched_helpers::slot::socks::proxy_blocked_reason(p.as_ref(), ipv6_enabled).is_some() {
        return false;
    }
    let Some(pool) = pool else {
        return true;
    };
    let pid = crate::js::or(
        crate::js::path(Some(vm), &["proxy", "id"]),
        prop(Some(vm), "proxy_id"),
    );
    // A stale reverse listing cannot stand in for a deleted, explicitly named exit.
    let hit = if truthy(pid) {
        let id = to_js_string(pid);
        pool.rows
            .iter()
            .find(|r| r.get("id").map(JsValue::to_js_string).as_deref() == Some(id.as_str()))
    } else {
        prop(Some(vm), "id")
            .and_then(Value::as_str)
            .and_then(|vid| {
                pool.rows.iter().find(|r| {
                    vm2_sched_helpers::slot::exit::bound_vm_ids_of(r)
                        .iter()
                        .any(|b| b == vid)
                })
            })
    };
    let Some(row) = hit else {
        return !truthy(pid);
    };
    let row_v = JsValue::Object(row.clone());
    if vm2_sched_helpers::slot::socks::proxy_blocked_reason(Some(&row_v), pool.ipv6_enabled)
        .is_some()
    {
        return false;
    }
    // PG row_to_json supplies INTEGER 0/1, the in-memory pool supplies booleans.
    let enabled = row.get("enabled").is_some_and(JsValue::truthy);
    if vm2_sched_helpers::slot::naming::is_local_egress_proxy(Some(&row_v)) {
        return enabled;
    }
    enabled && row.get("status").and_then(JsValue::as_str) != Some("dead")
}

/// `evaluateActiveHours(activeHoursOf(vm), now, vm.timezone).active`.
fn active_hours_ok(vm: &Value, now: f64) -> bool {
    let ah = vm2_sched_helpers::panel::slots::summary::active_hours_of(vm);
    if !ah.is_object() {
        return true;
    }
    // `evaluateActiveHours(config, now, vm.timezone)`: the fallback zone is validated inside.
    vm2_sched_helpers::panel::slots::summary::evaluate_active_hours(
        &ah,
        now,
        prop(Some(vm), "timezone"),
    )
    .0
}

/// The live state `buildTelemetryBatch` reads for one Claude slot besides its summary.
#[derive(Clone, Debug, Default)]
pub struct SlotLive {
    /// The 238 node gate inputs: `None` = Node's `!gateCtx.projectRoot` or no raw record in the
    /// scheduling snapshot (`#resolveClaudeGateInputs` → null): the gate is not consulted.
    pub gate: Option<SlotGate>,
    /// `hostMemoryPressure.levelForVm(vm) === 'critical'`.
    pub host_memory_critical: bool,
    /// `cragSubscription.isSlotAdmitted(vm)` for a CRAG-dataplane slot; `None` = no such method
    /// (Node production: crag-subscription.mjs:2525-2600 exports none → `true`).
    pub crag_admitted: Option<bool>,
    /// `externalVms[vm.id] ?? externalVms[node_key] ?? 0` (the peer's in-flight during handover).
    pub external_in_flight: f64,
    /// The cached kernel health for `kernel_busy` / `runtime_max_concurrency`
    /// (`healthCache.get(id)?.value`, any age; `None` = none cached).
    pub kernel_health: Option<Value>,
    /// `dailySessionGate.statusForVm(vm, now).used` (:3880): the sessions this slot's account
    /// created today in the gate's reset zone (PG `vm_daily_session_creations`). `None` = no live
    /// gate count (the field is then omitted, as Node does when `used` is not finite). Sent as a
    /// `TelemetrySource::ControlPlane` fact: the engine ignores it for data-plane-owned node types,
    /// whose ledger the data plane feeds itself, so the two writers never overwrite each other.
    pub daily_sessions_used: Option<u32>,
    /// Images generated today by this Codex slot's account in the gate's reset zone
    /// (hydrated from PG `usage_logs`). `None` = omitted (zero diff when off).
    pub daily_images_used: Option<u32>,
}

/// What `#resolveClaudeGateInputs` resolved plus the per-slot live gate state.
#[derive(Clone, Debug, Default)]
pub struct SlotGate {
    /// vm.json (`schedSnap.byVmId.get(id)`).
    pub raw: Value,
    /// `entry.account` (accounts row in `rowToAccount` shape), `None` = null.
    pub account: Option<Value>,
    /// `entry.state` (merged runtime state), `None` = null.
    pub state: Option<Value>,
    pub live: crate::gate::GateLive,
}

/// The process-wide part of the live inputs.
#[derive(Clone, Debug, Default)]
pub struct LiveCtx {
    /// `resolveRustDataplaneOwnedPlatforms().anthropic`: the data plane pushes the dynamic quota
    /// fields itself, the control plane omits them.
    pub omit_dynamic_quota: bool,
    /// `resolveRustDataplaneOwnedPlatforms().gemini`: when `true`, the Rust Gemini data plane owns
    /// dynamic quota / busy fields and the control plane omits them; when `false`, the control
    /// plane emits `kernel_busy`, `runtime_max_concurrency`, `model_group_quotas` and shared 5h/7d
    /// utilization (matching Node `scheduler-runtime.mjs:4006-4026`).
    pub omit_gemini_dynamic: bool,
    /// The pool settings of the gate (`None` = no gate anywhere).
    pub pool: Option<crate::gate::PoolCfg>,
}

/// One Claude slot's update (record-derived fields only, no live state: the TOPO baseline).
pub fn claude_update(
    vm: &Value,
    acct: Option<&Value>,
    now: f64,
    ipv6_enabled: bool,
    pool: Option<&ProxyView<'_>>,
    runtime_caps: Option<Value>,
) -> Option<Value> {
    let mut u = claude_update_live(
        vm,
        acct,
        now,
        ipv6_enabled,
        pool,
        runtime_caps,
        &SlotLive::default(),
        &LiveCtx {
            omit_dynamic_quota: true,
            omit_gemini_dynamic: true,
            pool: None,
        },
    )?;
    if let Value::Object(m) = &mut u {
        m.retain(|k, _| {
            !matches!(
                k.as_str(),
                "host_memory_pressure" | "crag_license_ok" | "external_in_flight"
            )
        });
    }
    Some(u)
}

/// One Claude slot's update with the live inputs, in Node's key order (scheduler-runtime.mjs
/// :3663-3797): the record-derived fields, the 238 node gate, host memory pressure, CRAG license,
/// external in-flight and (unless the data plane owns them) the quota fields of
/// `extractQuotaDetailsForVm`.
#[allow(clippy::too_many_arguments)]
pub fn claude_update_live(
    vm: &Value,
    acct: Option<&Value>,
    now: f64,
    ipv6_enabled: bool,
    pool: Option<&ProxyView<'_>>,
    runtime_caps: Option<Value>,
    live: &SlotLive,
    ctx: &LiveCtx,
) -> Option<Value> {
    let v = Some(vm);
    if !truthy(prop(v, "id")) {
        return None;
    }
    let node_key = format_node_key("claude_vm", &to_js_string(prop(v, "id")));
    let status = if truthy(prop(v, "status")) {
        to_js_string(prop(v, "status")).to_lowercase()
    } else {
        String::new()
    };
    let hard_down = matches!(status.as_str(), "stopped" | "dead" | "error" | "disabled");
    let sched_off =
        prop(v, "schedulable") == Some(&Value::Bool(false)) && !is_leftover_quota_schedule_off(vm);
    let mut schedulable = true;
    let mut reason: Option<String> = None;
    if truthy(prop(v, "unschedulable")) {
        schedulable = false;
        let u = prop(v, "unschedulable");
        reason = Some(match u {
            Some(Value::Object(_)) => {
                let r = crate::js::or(prop(u, "reason"), prop(u, "code"));
                if truthy(r) {
                    to_js_string(r)
                } else {
                    "unschedulable".into()
                }
            }
            other => to_js_string(other),
        });
    } else if sched_off {
        schedulable = false;
        reason = Some("schedulable_false".into());
    } else if hard_down {
        schedulable = false;
        reason = Some(format!("vm_status_{status}"));
    }
    let (park_active, park_until, park_reason) = temp_unschedulable_state(vm, now);
    let hard_park = park_active
        && !park_reason
            .as_deref()
            .is_some_and(is_soft_quota_temp_park_reason);
    if schedulable && hard_park {
        schedulable = false;
        reason = Some(
            park_reason
                .clone()
                .filter(|r| !r.is_empty())
                .unwrap_or_else(|| "temp_unschedulable".into()),
        );
    }
    // Hard-fault node gate only (account disabled, proxy unbound/mismatch, kernel fault, offline,
    // auth dead): `#resolveClaudeGateInputs` + `#claudeNodeGateReason` (:3707-3714).
    if schedulable {
        if let (Some(g), Some(pcfg)) = (&live.gate, &ctx.pool) {
            if let Some(r) = crate::gate::gate_reason(
                &g.raw,
                g.account.as_ref(),
                g.state.as_ref(),
                &g.live,
                pcfg,
                now,
            ) {
                schedulable = false;
                reason = Some(r);
            }
        }
    }
    let ext = live.external_in_flight;
    let mut m = Map::new();
    m.insert("node_key".into(), json!(node_key));
    m.insert("schedulable".into(), json!(schedulable));
    m.insert("unschedulable_reason".into(), json!(reason));
    m.insert("active_hours_ok".into(), json!(active_hours_ok(vm, now)));
    m.insert(
        "active_hours_window".into(),
        build_active_hours_window(vm, now).unwrap_or(Value::Null),
    );
    m.insert(
        "host_memory_pressure".into(),
        json!(live.host_memory_critical),
    );
    m.insert(
        "proxy_ready".into(),
        json!(proxy_ready(vm, ipv6_enabled, pool)),
    );
    m.insert(
        "crag_license_ok".into(),
        json!(live.crag_admitted.unwrap_or(true)),
    );
    m.insert(
        "external_in_flight".into(),
        crate::js::n(if ext.is_finite() && ext > 0.0 {
            ext.floor()
        } else {
            0.0
        }),
    );
    m.insert(
        "plan_tier".into(),
        json!(resolve_claude_plan_tier(vm, acct)),
    );
    if let Some(rotated_at_ms) = credential_rotated_at_ms(vm) {
        m.insert("credential_rotated_at_ms".into(), json!(rotated_at_ms));
    }
    m.insert(
        "model_allowlist".into(),
        json!(normalize_model_allowlist(vm)),
    );
    let quota = (!ctx.omit_dynamic_quota).then(|| crate::gate::quota_details(vm, acct, now));
    if let Some(q) = &quota {
        // `new_sessions_blocked = dailyGateFailClosed`: vm2d has no live daily-session gate
        // object (TOPO-07), so it is never hydrating / failed.
        m.insert("new_sessions_blocked".into(), json!(false));
        m.insert(
            "quota_reset_5h_at_ms".into(),
            crate::js::opt_num(q.reset_5h_ms),
        );
        m.insert(
            "quota_reset_7d_at_ms".into(),
            crate::js::opt_num(q.reset_7d_ms),
        );
    }
    m.insert(
        "quota_override".into(),
        crate::claude::claude_quota_override(vm),
    );
    if quota.is_some() {
        if let Some(used) = live.daily_sessions_used {
            m.insert("daily_sessions_used".into(), json!(used));
        }
    }
    if let Some(q) = &quota {
        m.insert("quota_util_5h_pct".into(), crate::js::n(q.u5));
        m.insert("quota_util_7d_pct".into(), crate::js::n(q.u7));
        m.insert("quota_fable_util_7d_pct".into(), crate::js::n(q.u_fable_7d));
    }
    // tempUnschedulableTelemetryFields (:862): soft quota parks and cleared parks send 0 / null.
    if hard_park {
        m.insert(
            "temp_unschedulable_until_ms".into(),
            crate::js::opt_num(park_until),
        );
        m.insert("temp_unschedulable_reason".into(), json!(park_reason));
    } else {
        m.insert("temp_unschedulable_until_ms".into(), json!(0));
        m.insert("temp_unschedulable_reason".into(), Value::Null);
    }
    // `poolScheduler.healthCache.get(vm.id)?.value ?? peekRustHealth(…, 30_000)?.health` (:3779).
    if quota.is_some() {
        if let Some(h @ Value::Object(_)) = &live.kernel_health {
            m.insert(
                "kernel_busy".into(),
                json!(crate::gate::kernel_admission_busy(Some(h))),
            );
            m.insert(
                "runtime_max_concurrency".into(),
                crate::gate::extract_kernel_max_concurrency(Some(h))
                    .map_or(Value::Null, |n| json!(n)),
            );
        }
    }
    if let Some(c) = runtime_caps {
        m.insert("runtime_capabilities".into(), c);
    }
    Some(Value::Object(m))
}

/// One Gemini environment's update (the record-derived fields). `allowlist` =
/// `geminiEnvModelAllowlists(envs).get(id) || []` (v203 :3984, a control-plane fact that is never
/// omitted: `[]` keeps the node a wildcard and clears a stale list).
pub fn gemini_update(env: &Value, allowlist: Option<&[String]>) -> Option<Value> {
    let id = env_node_id(env);
    if id.is_empty() {
        return None;
    }
    let e = Some(env);
    Some(json!({
        "node_key": format_node_key("gemini_env", &id),
        "schedulable": env["schedulable"],
        "unschedulable_reason": env["unschedulable_reason"],
        "active_hours_ok": true,
        "host_memory_pressure": prop(e, "memory_pressure") == Some(&Value::Bool(true))
            || prop(e, "host_memory_pressure") == Some(&Value::Bool(true)),
        "proxy_ready": prop(e, "proxy_ready") != Some(&Value::Bool(false)),
        "crag_license_ok": prop(e, "license_ok") != Some(&Value::Bool(false)),
        "model_allowlist": allowlist.unwrap_or(&[]),
    }))
}

/// The process-wide live inputs of one [`build_telemetry_batch`] call.
pub struct BatchLive<'a> {
    /// `settings.proxy_pool_config.ipv6_enabled === true`.
    pub ipv6_enabled: bool,
    /// The live proxy rows (`None` = no proxy pool, Node's `!proxyPool` branch).
    pub proxy_pool: Option<&'a ProxyView<'a>>,
    /// Anthropic / Gemini omit flags and the 238 gate's pool settings.
    pub ctx: &'a LiveCtx,
    /// `resolveRustDataplaneOwnedPlatforms().codex`.
    pub omit_codex_dynamic: bool,
    /// The per-slot live state (238 gate inputs, memory pressure, CRAG seat, in-flight,
    /// kernel health, today's `daily_sessions_used`), Claude and Codex slots alike.
    pub slot_live: &'a dyn Fn(&Value) -> SlotLive,
    /// `externalVms[node_key] ?? externalVms[node_id] ?? 0` of a Gemini environment.
    pub gemini_external: &'a dyn Fn(&str, &str) -> f64,
}

/// `buildTelemetryBatch({ now })` (scheduler-runtime.mjs:3794-4032): every slot of `listVms`
/// (Claude or Codex, in list order), then every Gemini environment, then every API endpoint, in
/// Node's key order. The result is pushed as `TelemetrySource::ControlPlane`: the engine keeps the
/// data plane's own fields (quota headers, `kernel_busy`, `runtime_max_concurrency`, the daily
/// ledger) for the node types the data plane owns, so the two writers never overwrite each other.
pub fn build_telemetry_batch(input: &crate::TopologyInput, live: &BatchLive<'_>) -> Vec<Value> {
    let now = input.now_ms;
    let mut out = Vec::new();
    let routing_js = vm2_sched_helpers::slot::json_bridge::from_serde(&input.routing);
    let sctx = crate::claude::SlotCtx {
        routing: &input.routing,
        routing_js: &routing_js,
        env: &input.slot_env,
        project_root: &input.project_root,
        process_arch: crate::process_arch(),
        manifest_fs: input.manifest_fs.as_ref(),
        health: input.kernel_health.as_ref(),
        now,
        reset_priority: true,
        default_vm_rpm: None,
        default_primary_sessions: None,
        default_subagents: None,
    };
    for vm in &input.vms {
        let acct = crate::claude::find_account_for_vm(vm, &input.accounts);
        let l = (live.slot_live)(vm);
        if crate::codex::is_codex_vm(vm) {
            let id = if truthy(prop(Some(vm), "id")) {
                to_js_string(prop(Some(vm), "id"))
            } else {
                String::new()
            };
            let ready = proxy_ready(vm, live.ipv6_enabled, live.proxy_pool);
            if let Some(mut u) = crate::codex::codex_telemetry_update(
                vm,
                input.codex_runtime.get(&id),
                acct,
                now,
                ready,
                l.host_memory_critical,
                l.external_in_flight,
                live.omit_codex_dynamic,
                &sctx,
                l.daily_sessions_used,
            ) {
                if let (Some(states), Value::Object(m)) = (input.openai_degraded.as_ref(), &mut u) {
                    m.insert(
                        "openai_degraded".into(),
                        Value::Bool(states.contains_key(&id)),
                    );
                    m.insert(
                        "openai_degraded_restricted".into(),
                        Value::Bool(states.get(&id) == Some(&true)),
                    );
                }
                if let (Some(warmups), Value::Object(m)) =
                    (input.openai_recovery_warmup.as_ref(), &mut u)
                {
                    let now_u64 = now.max(0.0) as u64;
                    let val = warmups
                        .get(&id)
                        .filter(|w| w.max_concurrency > 0 && w.until_ms > now_u64)
                        .map(|w| {
                            json!({
                                "max_concurrency": w.max_concurrency,
                                "until_ms": w.until_ms,
                            })
                        })
                        .unwrap_or(Value::Null);
                    m.insert("openai_recovery_warmup".into(), val);
                }
                if let (Some(used), Value::Object(m)) = (l.daily_images_used, &mut u) {
                    m.insert("daily_images_used".into(), json!(used));
                }
                out.push(u);
            }
            continue;
        }
        let caps = crate::claude::build_vm_runtime_capabilities(vm, &sctx, &input.slot_env);
        if let Some(u) = claude_update_live(
            vm,
            acct,
            now,
            live.ipv6_enabled,
            live.proxy_pool,
            caps,
            &l,
            live.ctx,
        ) {
            out.push(u);
        }
    }
    let allowlists = crate::gemini_models::gemini_env_model_allowlists(&input.gemini_envs);
    for env in &input.gemini_envs {
        let id = env_node_id(env);
        let allow = allowlists
            .iter()
            .find(|(k, _)| *k == id)
            .map(|(_, v)| v.as_slice());
        if let Some(mut u) = gemini_update(env, allow) {
            let key = u["node_key"].as_str().unwrap_or_default().to_owned();
            let ext = (live.gemini_external)(&key, &id);
            if let Value::Object(m) = &mut u {
                // `external_in_flight` sits before `model_allowlist` in Node's object.
                let allow_v = m.remove("model_allowlist").unwrap_or_else(|| json!([]));
                m.insert(
                    "external_in_flight".into(),
                    crate::js::n(if ext.is_finite() && ext > 0.0 {
                        ext.floor()
                    } else {
                        0.0
                    }),
                );
                m.insert("model_allowlist".into(), allow_v);
                if !live.ctx.omit_gemini_dynamic {
                    let e = Some(env);
                    let (u5, u7) =
                        crate::tier::gemini_shared_quota_util_pcts(prop(e, "account"), now);
                    let runtime_max_conc = {
                        let x = crate::js::to_number(prop(e, "runtime_max_concurrency"));
                        (x.is_finite() && x >= 1.0).then(|| x.floor().min(f64::from(u32::MAX)))
                    };
                    let kernel_busy = match prop(e, "kernel_busy") {
                        Some(Value::Bool(b)) => *b,
                        _ => {
                            let circuit_open = prop(e, "circuit_open") == Some(&Value::Bool(true));
                            let queued = crate::js::to_number(prop(e, "queued_turns"));
                            let active = crate::js::to_number(prop(e, "active_turns"));
                            let cap = runtime_max_conc
                                .or_else(|| {
                                    let x = crate::js::to_number(prop(e, "max_concurrency"));
                                    (x.is_finite() && x > 0.0).then_some(x)
                                })
                                .unwrap_or(1.0);
                            circuit_open || (queued > 0.0 && active >= cap)
                        }
                    };
                    let empty_models = json!([]);
                    let model_group_quotas = crate::tier::build_gemini_model_group_quotas(
                        prop(e, "account"),
                        prop(e, "models")
                            .filter(|v| truthy(Some(v)))
                            .or(Some(&empty_models)),
                        now,
                    );
                    m.insert("kernel_busy".into(), json!(kernel_busy));
                    // `null` clears the last value: a host without this field was rolled back.
                    m.insert(
                        "runtime_max_concurrency".into(),
                        runtime_max_conc.map_or(Value::Null, crate::js::n),
                    );
                    m.insert(
                        "model_group_quotas".into(),
                        Value::Object(model_group_quotas),
                    );
                    if let Some(pct) = u5 {
                        m.insert("quota_util_5h_pct".into(), crate::js::n(pct));
                    }
                    if let Some(pct) = u7 {
                        m.insert("quota_util_7d_pct".into(), crate::js::n(pct));
                    }
                    if let Some(reset_ms) = crate::tier::resolve_gemini_auto_reset_at_ms(e, now) {
                        m.insert("quota_reset_7d_at_ms".into(), crate::js::n(reset_ms));
                    }
                }
            }
            out.push(u);
        }
    }
    for ep in &input.api_endpoints {
        if let Some(u) = crate::api::api_endpoint_telemetry_update(ep, now) {
            out.push(u);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn codex_reload_keeps_weight_separate_from_restriction_and_quota() {
        let now = 1_800_000_000_000u64;
        let reset = now + 36 * 3_600_000;
        let mut input = crate::TopologyInput {
            now_ms: now as f64,
            vms: vec![
                json!({"id":"c", "platform":"openai", "status":"running", "codex":{}, "policy":{"priority":10}, "schedule_level_manual":8, "reset_7d":reset}),
            ],
            db_pools: vec![
                json!({"id":"p", "members":[{"node_type":"codex_vm","node_id":"c","weight_tier_override":9,"sub_weight_override":23}]}),
            ],
            routing: json!({"vendors":{"openai":{"scheduler":{"reset_priority":false}}}}),
            ..Default::default()
        };
        let live = BatchLive {
            ipv6_enabled: false,
            proxy_pool: None,
            ctx: &LiveCtx::default(),
            omit_codex_dynamic: true,
            slot_live: &|_| SlotLive::default(),
            gemini_external: &|_, _| 0.0,
        };
        for gate in [None, Some(false), Some(true), None] {
            input.openai_degraded = Some(gate.map(|r| ("c".to_string(), r)).into_iter().collect());
            let config = crate::build_config_snapshot(&input).snapshot;
            let node = &config["nodes"][0];
            assert_eq!(node["weight_tier"], if gate.is_some() { 1 } else { 6 });
            let pool = config["pools"]
                .as_array()
                .unwrap()
                .iter()
                .find(|p| p["id"] == "p")
                .unwrap();
            assert!(pool["members"][0]["weight_tier_override"].is_null());
            assert_eq!(pool["members"][0]["sub_weight_override"], 23);
            let row: scheduler_proto::NodeTelemetryUpdate =
                serde_json::from_value(build_telemetry_batch(&input, &live).remove(0)).unwrap();
            assert_eq!(row.openai_degraded, Some(gate.is_some()));
            assert_eq!(row.openai_degraded_restricted, Some(gate == Some(true)));
            assert_eq!(row.codex_weight_reset_7d_at_ms, Some(reset));
            assert_eq!(row.quota_reset_7d_at_ms, None);
        }
        input.openai_degraded = None;
        input.openai_recovery_warmup = None;
        let unknown = build_telemetry_batch(&input, &live).remove(0);
        assert!(unknown.get("openai_degraded").is_none());
        assert!(unknown.get("openai_degraded_restricted").is_none());
        assert!(unknown.get("openai_recovery_warmup").is_none());

        let active_warmup = scheduler_proto::RecoveryWarmupTelemetry {
            max_concurrency: 1,
            until_ms: now + 3_600_000,
        };
        input.openai_degraded = Some(std::collections::HashMap::new());
        input.openai_recovery_warmup =
            Some([("c".to_string(), active_warmup)].into_iter().collect());
        let warming_cfg = crate::build_config_snapshot(&input).snapshot;
        assert_eq!(warming_cfg["nodes"][0]["weight_tier"], 6);
        assert_eq!(warming_cfg["nodes"][0]["weight_tier_mode"], "auto7d_reset");
        input.vms[0]["policy"]["priorityPinned"] = json!(true);
        let pinned_cfg = crate::build_config_snapshot(&input).snapshot;
        assert_eq!(pinned_cfg["nodes"][0]["weight_tier"], 10);
        assert_eq!(pinned_cfg["nodes"][0]["weight_tier_mode"], "manual");
        input.openai_degraded = Some([("c".to_string(), false)].into_iter().collect());
        let pinned_deg = crate::build_config_snapshot(&input).snapshot;
        assert_eq!(pinned_deg["nodes"][0]["weight_tier"], 1);
        input.openai_degraded = Some(std::collections::HashMap::new());
        let pinned_rec = crate::build_config_snapshot(&input).snapshot;
        assert_eq!(pinned_rec["nodes"][0]["weight_tier"], 10);
        assert_eq!(pinned_rec["nodes"][0]["weight_tier_mode"], "manual");
        let warming_row: scheduler_proto::NodeTelemetryUpdate =
            serde_json::from_value(build_telemetry_batch(&input, &live).remove(0)).unwrap();
        assert_eq!(warming_row.openai_degraded, Some(false));
        assert_eq!(warming_row.openai_degraded_restricted, Some(false));
        assert_eq!(
            warming_row.openai_recovery_warmup,
            Some(Some(active_warmup))
        );

        let expired_warmup = scheduler_proto::RecoveryWarmupTelemetry {
            max_concurrency: 1,
            until_ms: now,
        };
        input.openai_recovery_warmup =
            Some([("c".to_string(), expired_warmup)].into_iter().collect());
        let expired_row: scheduler_proto::NodeTelemetryUpdate =
            serde_json::from_value(build_telemetry_batch(&input, &live).remove(0)).unwrap();
        assert_eq!(expired_row.openai_recovery_warmup, Some(None));
    }

    #[test]
    fn proxy_readiness_uses_reverse_bindings_only_for_legacy_slots() {
        use vm2_sched_helpers::slot::json_bridge::object_from_serde;
        let ready = |vm: &Value, row: Value| {
            let rows = [object_from_serde(&row).unwrap()];
            let pool = ProxyView {
                rows: &rows,
                ipv6_enabled: false,
            };
            claude_update(vm, None, 0., false, Some(&pool), None).unwrap()["proxy_ready"] == true
        };
        let vm = json!({"id":"vm-1", "status":"running", "proxy":{"id":"px-1"}});
        let stale = json!({"id":"px-2", "bound_vm_id":"vm-1", "enabled":1});
        assert!(!ready(&vm, stale));
        assert!(ready(&vm, json!({"id":"px-1", "enabled":1})));
        let legacy = json!({"id":"vm-1", "status":"running"});
        assert!(!ready(
            &legacy,
            json!({"id":"px-2", "bound_vm_id":"vm-1", "enabled":false})
        ));
    }

    fn update(vm: Value) -> Value {
        claude_update_live(
            &vm,
            None,
            0.,
            false,
            None,
            None,
            &SlotLive::default(),
            &LiveCtx::default(),
        )
        .expect("claude update")
    }

    /// `list_vms` summaries carry the Claude refresh time at the top level.
    #[test]
    fn credential_rotation_time_reaches_telemetry_from_the_slot_summary() {
        let u = update(json!({
            "id": "vm-1",
            "status": "running",
            "refreshed_at": "2026-12-23T17:01:06.581Z"
        }));
        assert_eq!(u["credential_rotated_at_ms"], json!(1_798_045_266_581u64));
    }

    /// A raw slot record keeps it under `claude`.
    #[test]
    fn credential_rotation_time_reads_the_raw_record_shape_too() {
        let u = update(json!({
            "id": "vm-1",
            "status": "running",
            "claude": {"refreshed_at": "2026-12-23T17:01:06.581Z"}
        }));
        assert_eq!(u["credential_rotated_at_ms"], json!(1_798_045_266_581u64));
    }

    #[test]
    fn credential_rotation_time_is_omitted_when_absent_or_unparsable() {
        for vm in [
            json!({"id": "vm-1", "status": "running"}),
            json!({"id": "vm-1", "status": "running", "refreshed_at": null}),
            json!({"id": "vm-1", "status": "running", "refreshed_at": "not a date"}),
        ] {
            let u = update(vm.clone());
            assert!(
                u.get("credential_rotated_at_ms").is_none(),
                "must omit for {vm}"
            );
        }
    }
}
