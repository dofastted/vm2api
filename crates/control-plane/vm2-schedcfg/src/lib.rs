//! vm2-schedcfg (TOPO): the scheduler topology builder of vm2d.
//!
//! Ports Node `SchedulerRuntime.buildConfigSnapshot` (src/lib/scheduler/scheduler-runtime.mjs:3024)
//! and the helpers it calls, as one pure function [`build_config_snapshot`] over a [`TopologyInput`]
//! (slot summaries, Gemini environments, pools, accounts, routing, the risk-audit setting, a clock).
//! The output is scheduler-proto's [`ConfigSnapshot`] as JSON with Node's field order, so a golden
//! sample compares field by field with what Node pushes to the engine.
//!
//! It also ports the pieces of the runtime that decide *when* to rebuild:
//! [`drift`] (`#computeAutoTierSignature` :4385, `#collectGeminiMembersById` :2739,
//! `#needsGeminiMembersConfigSync` :2751, the daily-session-gate comparison in `pushTelemetryNow`
//! :4453).
//!
//! Why a separate crate: the builder reads slot records, pool rows, account rows and routing, all
//! already typed by vm2-slot / vm2-store / vm2-panel; keeping it out of vm2d means the golden tests
//! run without the process (no PG, no sockets), and vm2d only gathers the inputs and pushes.
//!
//! Scope (Node v2.0.203+): all four node types — Claude slots (KVM / CRAG), Codex slots
//! (`codex_vm`, merged with their `codex_slot_runtime` row), Gemini environments and API direct
//! endpoints — and the five virtual pools `__virtual_{claude,codex,gemini,api,all}__`, plus the
//! pool 031 / 032 columns, `gemini_turn_bindings` and the `credential_health` policy.

pub mod api;
pub mod claude;
pub mod codex;
pub mod codex_quota_record;
pub mod credential_weight;
pub mod drift;
pub mod gate;
pub mod gemini;
pub mod gemini_envs;
pub mod gemini_models;
pub mod js;
pub mod pools;
pub mod telemetry;
pub mod tier;

use crate::js::{n, optional_positive_int, prop};
use serde_json::{Map, Value, json};

pub use scheduler_proto::ConfigSnapshot;

/// `PLATFORM_OWNER_SENTINEL` (scheduler-runtime.mjs:134).
pub const PLATFORM_OWNER_SENTINEL: &str = "__platform__";

/// What one build produced besides the snapshot: the state Node keeps for its drift checks.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct BuildOutput {
    /// The snapshot as JSON, Node's key order (`JSON.stringify` of Node's object).
    pub snapshot: Value,
    /// `#lastAutoTierSignature` (`<resetPriority 1|0>|<node_key:level,...>`).
    pub auto_tier_signature: String,
    /// `#lastGeminiMembersById` (`#collectGeminiMembersById(geminiEnvs)`, :2739).
    pub gemini_members: Vec<(String, bool)>,
    /// `#hasClaudeNodes`.
    pub has_claude_nodes: bool,
    /// `#hasCodexNodes`.
    pub has_codex_nodes: bool,
}

impl BuildOutput {
    /// The engine's typed snapshot.
    pub fn config_snapshot(&self) -> Result<ConfigSnapshot, serde_json::Error> {
        serde_json::from_value(self.snapshot.clone())
    }
}

/// `listVms(projectRoot, routing)` over raw slot records: `summarizeVm` (vm-registry.mjs:180, the
/// panel package's port) of every record with an id, Claude and Codex alike, in the given
/// (file-name) order; the builder branches on `isCodexVm` per record like Node. A Codex record
/// gets the Codex branch of `summarizeVm` for the fields the builder reads (see
/// [`codex_summary_overlay`]).
pub fn list_vms(records: &[Value], routing: &Value, now_ms: f64) -> Vec<Value> {
    records
        .iter()
        .filter(|r| r.get("id").is_some_and(|id| crate::js::truthy(Some(id))))
        .map(|r| {
            let mut summary = vm2_sched_helpers::panel::slots::summary::summarize_vm(r, now_ms);
            if codex::is_codex_vm(r) {
                codex_summary_overlay(&mut summary, r, routing);
            } else {
                vm2_core::routing::capacity::Capacity::resolve(routing, r, None, false)
                    .project(&mut summary, false);
            }
            summary
        })
        .collect()
}

/// `normalizeOpenAIQuotaPolicy(routing.codex.quota)` integer field (pool/openai-quota-policy.mjs:38,
/// non-strict): a JS number that is an integer, clamped to `[min, max]`, else the default.
fn openai_policy_int(routing: &Value, key: &str, min: f64, max: f64, default: f64) -> f64 {
    let q = crate::js::path(Some(routing), &["codex", "quota"]).filter(|v| v.is_object());
    match crate::js::prop(q, key) {
        Some(Value::Number(n)) => match n.as_f64() {
            Some(x) if x.is_finite() && x.fract() == 0.0 => x.clamp(min, max),
            _ => default,
        },
        _ => default,
    }
}

/// `openAIConcurrencyOf` / `openAIRpmOf` / `openAISessionsOf` (pool/openai-quota-policy.mjs:85-104):
/// the slot's own integer when it is not explicitly un-pinned, else the global policy.
fn openai_own(vm: &Value, raw_keys: [&[&str]; 2], own_keys: &[&[&str]], global: f64) -> f64 {
    let v = Some(vm);
    let raw = crate::js::coalesce(&[
        crate::js::path(v, raw_keys[0]),
        crate::js::path(v, raw_keys[1]),
    ]);
    let own = crate::js::coalesce(
        &own_keys
            .iter()
            .map(|k| crate::js::path(v, k))
            .collect::<Vec<_>>(),
    );
    match raw {
        Some(Value::Number(n)) if own != Some(&Value::Bool(false)) => match n.as_f64() {
            Some(x) if x.fract() == 0.0 && x >= 0.0 => x,
            _ => global,
        },
        _ => global,
    }
}

/// The Codex branch of `summarizeVm` (vm-registry.mjs:186-300) for the fields
/// `buildConfigSnapshot` / `buildTelemetryBatch` read off a Codex summary: identity
/// (`codex_kernel`, `email`, `account_uuid`, `org_uuid`, `account_tier`), the effective OpenAI
/// policy (`effectiveOpenAIPolicy(vm, normalizeOpenAIQuotaPolicy(routing.codex.quota))`) and the
/// Claude-only fields Codex nulls out. Retain the disk reading so the builder can compare
/// individual field times with the runtime row, including after a failed PG write.
pub fn codex_summary_overlay(summary: &mut Value, raw: &Value, routing: &Value) {
    let Value::Object(m) = summary else {
        return;
    };
    let r = Some(raw);
    let limits = vm2_core::routing::capacity::Capacity::resolve(routing, raw, None, true);
    let g_rpm = openai_policy_int(routing, "max_rpm", 0.0, 1_000_000.0, 0.0);
    let g_sess = openai_policy_int(routing, "max_sessions", 0.0, 256.0, 0.0);
    let rpm = openai_own(
        raw,
        [&["policy", "maxRpm"], &["max_rpm"]],
        &[
            &["policy", "rpmOverride"],
            &["rpm_override"],
            &["max_rpm_override"],
        ],
        g_rpm,
    );
    let sess = openai_own(
        raw,
        [&["policy", "maxSessions"], &["max_sessions"]],
        &[&["policy", "sessionsOverride"], &["max_sessions_override"]],
        g_sess,
    );
    let p = |k: &str| crate::js::path(r, &["policy", k]);
    let is_true = |v: Option<&Value>| v == Some(&Value::Bool(true));
    let int_pos = |v: Option<&Value>| {
        v.and_then(Value::as_f64)
            .is_some_and(|x| x.fract() == 0.0 && x > 0.0)
    };
    let rpm_override = is_true(p("rpmOverride"))
        || is_true(crate::js::prop(r, "max_rpm_override"))
        || is_true(crate::js::prop(r, "rpm_override"))
        || (crate::js::is_nullish(p("rpmOverride"))
            && p("maxRpm")
                .and_then(Value::as_f64)
                .is_some_and(|x| x.fract() == 0.0 && x != g_rpm));
    let sess_override = is_true(p("sessionsOverride"))
        || is_true(crate::js::prop(r, "max_sessions_override"))
        || (crate::js::is_nullish(p("sessionsOverride")) && int_pos(p("maxSessions")));
    let codex_obj = crate::js::prop(r, "codex");
    let email = crate::js::or(
        crate::js::prop(codex_obj, "email"),
        crate::js::prop(r, "email"),
    )
    .filter(|v| crate::js::truthy(Some(v)))
    .cloned()
    .unwrap_or(Value::Null);
    let org = crate::js::prop(codex_obj, "chatgpt_account_id")
        .filter(|v| crate::js::truthy(Some(v)))
        .cloned()
        .unwrap_or(Value::Null);
    if let Some(codex) = codex_obj {
        let mut quota = serde_json::Map::new();
        for key in [
            "chatgpt_account_id",
            "_token_version",
            "credits",
            "extra",
            "usage",
        ] {
            if let Some(value) = codex.get(key) {
                quota.insert(key.into(), value.clone());
            }
        }
        if !quota.is_empty() {
            m.insert("codex".into(), Value::Object(quota));
        }
    }
    m.insert("codex_kernel".into(), Value::Bool(true));
    m.insert("email".into(), email);
    m.insert("account_uuid".into(), Value::Null);
    m.insert("org_uuid".into(), org);
    m.insert("account_tier".into(), json!("codex"));
    m.insert("subscription_type".into(), Value::Null);
    m.insert("rate_limit_tier".into(), Value::Null);
    m.insert("max_concurrency".into(), limits.max_concurrency().clone());
    m.insert(
        "max_concurrency_override".into(),
        json!(limits.concurrency.is_some()),
    );
    m.insert("max_rpm".into(), n(rpm));
    m.insert("max_rpm_override".into(), json!(rpm_override));
    m.insert("max_sessions".into(), n(sess));
    m.insert("max_sessions_override".into(), json!(sess_override));
    m.insert("session_slots".into(), Value::Null);
    m.insert("session_slots_override".into(), json!(false));
    m.insert(
        "quota_override".into(),
        vm2_sched_helpers::panel::slots::summary::codex_window_override(raw).unwrap_or(Value::Null),
    );
}

/// `process.arch` of the control plane, for the CRAG manifest lookup.
pub fn process_arch() -> &'static str {
    if cfg!(target_arch = "aarch64") {
        "arm64"
    } else {
        "x64"
    }
}

/// `buildConfigSnapshot({ configVersion, dbPools, riskAuditPolicy })` (scheduler-runtime.mjs:3024).
pub fn build_config_snapshot(input: &TopologyInput) -> BuildOutput {
    let resolved = vm2_core::routing::vendors::project(&input.routing, "anthropic");
    let routing = &resolved;
    let vcfg = pools::VirtualCfg::from_routing(&input.routing);
    let r = Some(routing);
    let pool_routing = prop(r, "pool");
    let conc_routing = prop(r, "concurrency");
    let reset_priority = prop(pool_routing, "reset_priority") != Some(&Value::Bool(false));
    let now = input.now_ms;
    let routing_js = vm2_sched_helpers::slot::json_bridge::from_serde(routing);
    let default_vm_rpm = optional_positive_int(prop(conc_routing, "default_max_rpm"));
    let default_primary = optional_positive_int(prop(pool_routing, "max_primary_sessions"));
    let codex = vcfg.scheduler("openai");
    let google = vcfg.scheduler("google");

    let mut nodes: Vec<Value> = Vec::new();
    let mut auto_parts: Vec<String> = Vec::new();
    let mut claude_members: Vec<Value> = Vec::new();
    let mut codex_members: Vec<Value> = Vec::new();
    let mut gemini_members: Vec<Value> = Vec::new();
    let mut api_members: Vec<Value> = Vec::new();

    let slot_ctx = claude::SlotCtx {
        routing,
        routing_js: &routing_js,
        env: &input.slot_env,
        project_root: &input.project_root,
        process_arch: process_arch(),
        manifest_fs: input.manifest_fs.as_ref(),
        health: input.kernel_health.as_ref(),
        now,
        reset_priority,
        default_vm_rpm,
        default_primary_sessions: default_primary,
        default_subagents: None,
    };
    let codex_ctx = claude::SlotCtx {
        reset_priority: true,
        default_primary_sessions: optional_positive_int(codex.get("max_primary_sessions")),
        default_subagents: codex["max_subagents_per_session"].as_f64(),
        ..slot_ctx
    };
    let mut codex_grant_versions = Map::new();
    // Precompute email domain cluster sizes across all Codex VMs for trust prior calculation.
    let mut codex_domain_counts: std::collections::HashMap<String, usize> =
        std::collections::HashMap::new();
    for vm in &input.vms {
        if !codex::is_codex_vm(vm) {
            continue;
        }
        let id = vm
            .get("id")
            .filter(|v| crate::js::truthy(Some(v)))
            .map(|v| crate::js::to_js_string(Some(v)))
            .unwrap_or_default();
        let acct = claude::find_account_for_vm(vm, &input.accounts);
        let runtime = input.codex_runtime.get(&id);
        let merged = codex::merge_codex_runtime_into_vm(vm, runtime, now);
        if let Some(email) = codex::codex_vm_email(&merged, acct)
            && let Some(domain) = codex::extract_codex_email_domain(Some(&email))
        {
            *codex_domain_counts.entry(domain).or_insert(0) += 1;
        }
    }
    // One loop over `listVms` like Node (:3223): `member_order` is the index in the full list.
    for (i, vm) in input.vms.iter().enumerate() {
        let acct = claude::find_account_for_vm(vm, &input.accounts);
        let id = vm
            .get("id")
            .filter(|v| crate::js::truthy(Some(v)))
            .map(|v| crate::js::to_js_string(Some(v)))
            .unwrap_or_default();
        if codex::is_codex_vm(vm) {
            let live_reset = input
                .live_reset_7d_ms
                .get(&claude::format_node_key("codex_vm", &id))
                .copied();
            let runtime = input.codex_runtime.get(&id);
            let mut marked;
            let vm = if input
                .openai_degraded
                .as_ref()
                .is_some_and(|states| states.contains_key(&id))
            {
                marked = vm.clone();
                marked["openai_degradation"] = json!({"status":"degraded"});
                &marked
            } else {
                vm
            };
            let proxy_latency_ms = input.proxy_latency_ms_by_vm.get(&id).copied();
            let merged_email =
                codex::codex_vm_email(&codex::merge_codex_runtime_into_vm(vm, runtime, now), acct);
            let domain_cluster_size = codex::extract_codex_email_domain(merged_email.as_deref())
                .and_then(|d| codex_domain_counts.get(&d).copied())
                .unwrap_or(1);
            if let Some(out) = codex::build_codex_node_with_hints(
                vm,
                runtime,
                i,
                acct,
                live_reset,
                &codex_ctx,
                proxy_latency_ms,
                domain_cluster_size,
            ) {
                if let Some(version) = codex::grant_version(vm) {
                    codex_grant_versions
                        .insert(claude::format_node_key("codex_vm", &id), json!(version));
                }
                if let Some(p) = out.auto_tier_part {
                    auto_parts.push(p);
                }
                nodes.push(out.node);
                codex_members.push(out.member);
            }
            continue;
        }
        let live_reset = input
            .live_reset_7d_ms
            .get(&claude::format_node_key("claude_vm", &id))
            .copied();
        if let Some(out) = claude::build_claude_node(vm, i, acct, live_reset, &slot_ctx) {
            if let Some(p) = out.auto_tier_part {
                auto_parts.push(p);
            }
            nodes.push(out.node);
            claude_members.push(out.member);
        }
    }

    let gctx = gemini::GeminiCtx {
        prefs: &input.gemini_prefs,
        owners: input.gemini_owners.as_deref(),
        now,
        reset_priority: google["reset_priority"] != false,
        routing,
        default_primary_sessions: optional_positive_int(google.get("max_primary_sessions")),
        default_subagents: google["max_subagents_per_session"].as_f64(),
    };
    let gemini_allowlists = gemini_models::gemini_env_model_allowlists(&input.gemini_envs);
    let allowlist_of = |id: &str| -> Option<&[String]> {
        gemini_allowlists
            .iter()
            .find(|(k, _)| k == id)
            .map(|(_, v)| v.as_slice())
    };
    let mut gemini_turn_bindings = Map::new();
    for (i, env) in input.gemini_envs.iter().enumerate() {
        let id = gemini::env_node_id(env);
        if id.is_empty() {
            continue;
        }
        let key = claude::format_node_key("gemini_env", &id);
        gemini_turn_bindings.insert(key.clone(), gemini::gemini_turn_binding(env));
        let live_reset = input
            .live_reset_7d_ms
            .get(&key)
            .copied()
            .filter(|v| v.is_finite() && *v > 0.0);
        if let Some(out) = gemini::build_gemini_node(env, i, &gctx, allowlist_of(&id), live_reset) {
            if let Some(p) = out.auto_tier_part {
                auto_parts.push(p);
            }
            nodes.push(out.node);
            gemini_members.push(out.member);
        }
    }

    for (i, ep) in input.api_endpoints.iter().enumerate() {
        if let Some(out) = api::build_api_endpoint_node(ep, i) {
            nodes.push(out.node);
            api_members.push(out.member);
        }
    }

    let mut pools: Vec<Value> = input
        .db_pools
        .iter()
        .map(|p| pools::map_db_pool(p, pool_routing, &vcfg))
        .collect();
    let trusted = pools::trusted_downgrade_ids(&pools, routing, input.risk_audit_policy.as_ref());
    let has_claude_nodes = !claude_members.is_empty();
    let has_codex_nodes = !codex_members.is_empty();
    for vp in vcfg.virtual_pools(claude_members, codex_members, gemini_members, api_members) {
        let id = vp.get("id").cloned();
        if !pools.iter().any(|p| p.get("id") == id.as_ref()) {
            pools.push(vp);
        }
    }

    let mut snap = Map::new();
    snap.insert("config_version".into(), n(input.config_version as f64));
    snap.insert(
        "global_prompt_policy".into(),
        pools::resolve_global_prompt_policy(routing),
    );
    snap.insert("trusted_downgrade_pool_ids".into(), json!(trusted));
    snap.insert("pools".into(), Value::Array(pools));
    snap.insert("nodes".into(), Value::Array(nodes));
    snap.insert(
        "gemini_turn_bindings".into(),
        Value::Object(gemini_turn_bindings),
    );
    let openai_resolved = vm2_core::routing::vendors::project(&input.routing, "openai");
    snap.insert("codex_quota".into(), pools::codex_quota(&openai_resolved));
    if !codex_grant_versions.is_empty() {
        snap.insert(
            "codex_grant_versions".into(),
            Value::Object(codex_grant_versions),
        );
    }
    snap.insert(
        "anthropic_quota".into(),
        pools::anthropic_quota_policy(routing, input.daily_gate.as_ref()),
    );
    snap.insert(
        "credential_health".into(),
        pools::credential_health_policy(routing),
    );
    BuildOutput {
        snapshot: Value::Object(snap),
        auto_tier_signature: format!(
            "{}|{}",
            if reset_priority { "1" } else { "0" },
            auto_parts.join(",")
        ),
        gemini_members: input
            .gemini_envs
            .iter()
            .filter_map(drift::gemini_member)
            .fold(Vec::new(), drift::upsert),
        has_claude_nodes,
        has_codex_nodes,
    }
}

#[test]
fn snapshot_resolves_current_plan_after_summary_and_preserves_manual_limits() {
    let mut routing = json!({"capacity_defaults":*vm2_core::routing::capacity::STANDARD});
    routing["capacity_defaults"]["openai_pro_ultra"]["max_concurrency"] = json!(55);
    let raw = [
        json!({"id":"cc","platform":"anthropic","claude":{"rate_limit_tier":"default_claude_max_5x"},"policy":{"sessionSlots":17,"sessionSlotsOverride":false}}),
        json!({"id":"gpt","platform":"openai","family":"codex","codex":{"plan_type":"promax"},"policy":{"maxConcurrency":2,"concurrencyOverride":false,"maxSessions":9,"sessionsOverride":true}}),
    ];
    let input = TopologyInput {
        vms: list_vms(&raw, &routing, 0.),
        routing,
        gemini_envs: vec![
            json!({"id":"gem","account":{"plan_id":"g1-ultra-tier"},"max_concurrency":8,"concurrency_override":true,"max_sessions":10,"max_sessions_override":false}),
        ],
        ..Default::default()
    };
    let output = build_config_snapshot(&input);
    let nodes = &output.snapshot["nodes"];
    for (i, concurrency, sessions) in [(0, 6, 6), (1, 55, 9), (2, 8, 20)] {
        assert_eq!(nodes[i]["capacity"]["max_concurrency"], concurrency);
        assert_eq!(nodes[i]["capacity"]["max_sessions"], sessions);
    }
}

/// Shared handle to the injected CRAG manifest reader (defaults to "no manifests on disk").
#[derive(Clone)]
pub struct ManifestFsHandle(pub std::sync::Arc<dyn ManifestFs + Send + Sync>);

impl Default for ManifestFsHandle {
    fn default() -> Self {
        Self(std::sync::Arc::new(
            vm2_sched_helpers::slot::kernel_config::NoManifestFs,
        ))
    }
}

impl std::fmt::Debug for ManifestFsHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("ManifestFsHandle")
    }
}

impl AsRef<dyn ManifestFs> for ManifestFsHandle {
    fn as_ref(&self) -> &(dyn ManifestFs + 'static) {
        &*self.0
    }
}

pub use vm2_sched_helpers::slot::kernel_config::ManifestFs;

/// Everything `buildConfigSnapshot` reads, gathered by the caller.
#[derive(Clone, Debug, Default)]
pub struct TopologyInput {
    /// `listVms(projectRoot, routing)`: the slot summaries (vm-registry.mjs:180 `summarizeVm`, see
    /// [`list_vms`]), Claude and Codex, in file-name order.
    pub vms: Vec<Value>,
    /// `#resolveCodexRuntime(vmId)`: the decoded `codex_slot_runtime` row per Codex slot id (shape
    /// documented on [`codex::build_codex_node`]).
    /// `codex_slot_runtime` rows keyed by `vm_id`, ready for `vm2_schedcfg::TopologyInput`.
    pub codex_runtime: std::collections::HashMap<String, Value>,
    /// Probed proxy latency (`proxies.latency_ms`, positive ms) keyed by slot `vm_id`.
    /// When a Codex slot has no explicit manual weight, this feeds default `sub_weight`
    /// so new sessions prefer faster nearby proxies without touching sticky routing.
    pub proxy_latency_ms_by_vm: std::collections::HashMap<String, u32>,
    /// `liveResetByKey` (:3189): the engine's live `quota_reset_7d_at_ms` per node key (> 0 only).
    pub live_reset_7d_ms: std::collections::HashMap<String, f64>,
    /// `#loadApiEndpoints()`: the API direct endpoints in Node's `ep` shape (see [`api`]).
    pub api_endpoints: Vec<Value>,
    /// `accountQuota.snapshot().accounts` (account-quota.mjs:2508 `_formatSnapshot`).
    pub accounts: Vec<Value>,
    /// `geminiScheduler.listEnvironments()` (gemini/scheduler.mjs:4633).
    pub gemini_envs: Vec<Value>,
    /// `gemini_environment_owners` (`env_id -> owner_user_id`), `None` = no owners repo.
    pub gemini_owners: Option<Vec<(String, String)>>,
    /// `geminiSlotPrefs.all()` (id -> prefs object).
    pub gemini_prefs: serde_json::Map<String, Value>,
    /// `listSchedulerPoolsPgAsync` rows (scheduler-pools-repo.mjs:135 `rowToPool` shape, members
    /// included).
    pub db_pools: Vec<Value>,
    /// The loaded routing.json.
    pub routing: Value,
    /// `settings.risk_audit_policy` (`None` when absent / unreadable).
    pub risk_audit_policy: Option<Value>,
    /// `dailySessionGate.getConfig()` (`None` = no gate wired; the routing value is used).
    pub daily_gate: Option<Value>,
    /// `this.#cfg.paths.project` (cold-start CRAG manifest fallback for capabilities).
    pub project_root: String,
    /// The slot layer's environment (`KIN_SLOT_CAPACITY_DEFAULT_ENABLED`, `KIN_OS_RUNTIME_MODE`, ...).
    pub slot_env: vm2_sched_helpers::slot::env::SlotEnv,
    /// Reader for the CRAG manifest cold-start capability fallback (`activeCragManifestForSlot`).
    /// The caller injects a filesystem implementation; this crate does no IO.
    pub manifest_fs: ManifestFsHandle,
    /// Cached kernel health per slot id (`peekRustHealth(…, 60_000)`), `None` = no cache.
    pub kernel_health: Option<Map<String, Value>>,
    /// Slots awaiting recovery, mapped to the independent admission restriction bit.
    /// An unavailable schema must not clear either live decision.
    pub openai_degraded: Option<std::collections::HashMap<String, bool>>,
    /// The config version to stamp.
    pub config_version: u64,
    /// `Date.now()`.
    pub now_ms: f64,
}
