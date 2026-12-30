//! OAUTH2: the Claude official usage probe, its monitor, and the reset cards, ported from
//! `vm2d/src/wire/usage.rs` onto `vm2-sched-helpers::dataplane::{uds, window, quota_oauth}` and
//! `cp_wire::p6r::{P6Runtime, AccountQuotaBook}`.
//!
//! - [`Usage`] holds the process-wide usage cache (`getUsageCache()`), active-usage single flight,
//!   and monitor;
//! - [`ProbePorts`] implements `vm2_oauth::usage_probe::UsagePorts`: CRAG kernel
//!   `GET /internal/v1/oauth/usage` over `kernel.sock` (`vm2_sched_helpers::dataplane::uds`),
//!   `kin-worker oauth usage|profile` via `RefreshCoordinator::run_oauth_op`;
//! - [`ProbeHostImpl`] implements `vm2_oauth::probe_one::ProbeHost` backed by `AccountQuotaBook`
//!   + `QuotaFlusher`, slot queue patching, and `LifecycleTracker`;
//! - [`ResetPorts`] implements `ResetTransport` + `ResetHost` for reset-credit query/redeem.

use async_trait::async_trait;
use serde_json::{Map, Value, json};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use crate::cp_wire::p6r::{OauthIngestOpts, P6Runtime};
use compact_str::CompactString;
use scheduler_core::SchedulerEngine;
use scheduler_proto::{NodeTelemetryUpdate, TelemetryBatchRequest, TelemetrySource};
use vm2_oauth::probe_one::{ActiveUsageQuery, ProbeHost};
use vm2_oauth::usage_cache::{FetchMeta, UsageCache};
use vm2_oauth::usage_monitor::{UsageMonitorHost, UsageProbeMonitor};
use vm2_oauth::usage_probe::{ProbeExec, UsagePorts};
use vm2_sched_helpers::dataplane::uds::{KernelClient, TransportError, token_headers};

/// Push a hard official-quota admission fact into the scheduler engine as a `DataPlane`
/// telemetry batch: the official `/usage` probe observed rejected/100% on 5h/7d while no newer
/// traffic header sample exists. The existing quota gates (`anthropic_quota_gate`) then
/// exclude the node until its reset timestamp. This closes the loop where a slot's probe says
/// 100% but no fresh passive `anthropic-ratelimit-unified-*` sample arrives: an idle slot, or a
/// `wrap` 429 whose kernel error response carries none (successful `wrap` responses deliver
/// them in-stream as `event: response_headers`, #4590). Pure glue over
/// [`vm2_sched_helpers::dataplane::quota_oauth::official_quota_admission`].
pub fn push_official_quota_admission(
    engine: &SchedulerEngine,
    account: Option<&Map<String, Value>>,
) {
    let Some(acc) = account else { return };
    // The node key is the slot (`claude_vm:<vm_id>`), not the account UUID the row is
    // usually keyed by. The binding, not the ingest id, owns the node. Accounts without
    // `claude.account_uuid` are keyed by the slot id itself and their row is created with
    // `vm_id: null` (`ensure(id, None, None)`): fall back to that id; the configured-node
    // check below still rejects anything that is not a live slot.
    let non_empty = |k: &str| acc.get(k).and_then(Value::as_str).filter(|v| !v.is_empty());
    let Some(vm_id) = non_empty("vm_id").or_else(|| non_empty("account_id")) else {
        return;
    };
    // The node must be configured in the current snapshot: an unregistered key would be
    // silently dropped by the scheduler anyway, and checking here keeps a rebind race
    // from pushing the fact onto a node the account no longer backs.
    let node_key = CompactString::from(format!("claude_vm:{vm_id}"));
    let snapshot = engine.config_snapshot();
    let Some(node) = snapshot.get_node(&node_key) else {
        return;
    };
    if let Some(key) = node.account_session_key.as_deref()
        && non_empty("account_id").is_some_and(|id| id != key)
    {
        return;
    }
    let now_ms = now_ms() as u64;
    let Some(facts) = vm2_sched_helpers::dataplane::quota_oauth::official_quota_admission(
        acc.get("unified"),
        now_ms,
    ) else {
        return;
    };
    let update = NodeTelemetryUpdate {
        node_key,
        quota_util_5h_pct: facts.util_5h_pct,
        quota_util_7d_pct: facts.util_7d_pct,
        quota_reset_5h_at_ms: facts.reset_5h_at_ms.map(Some),
        quota_reset_7d_at_ms: facts.reset_7d_at_ms.map(Some),
        quota_official_probe: Some(true),
        ..Default::default()
    };
    let source = TelemetrySource::DataPlane;
    let _ = engine.update_telemetry_from(
        source,
        TelemetryBatchRequest {
            source,
            nodes: vec![update],
        },
    );
}

fn now_ms() -> i64 {
    vm2_jscompat::time::now_millis() as i64
}

fn truthy(v: Option<&Value>) -> bool {
    vm2_oauth::js::truthy(v)
}

/// The process-wide usage state.
pub struct Usage {
    pub cache: Arc<UsageCache>,
    pub active: Arc<ActiveUsageQuery>,
    pub monitor: std::sync::OnceLock<UsageProbeMonitor>,
    pub ports: Arc<ProbePorts>,
    pub host: Arc<ProbeHostImpl>,
}

impl Usage {
    pub fn new(rt: Arc<P6Runtime>) -> Arc<Self> {
        let ports = Arc::new(ProbePorts {
            rt: rt.clone(),
            client: KernelClient::default(),
            crs_mock: rt.crs_mock_flag(),
        });
        let host = Arc::new(ProbeHostImpl {
            rt,
            codex_quota: std::sync::OnceLock::new(),
        });
        Arc::new(Self {
            cache: Arc::new(UsageCache::production()),
            active: Arc::new(ActiveUsageQuery::default()),
            monitor: std::sync::OnceLock::new(),
            ports,
            host,
        })
    }

    /// `panel.buildProbeOne({ id, hop, force })`.
    pub async fn probe_one(&self, id: &str, hop: bool, force: bool) -> Value {
        vm2_oauth::probe_one::build_probe_one(
            &*self.host,
            &*self.ports,
            &self.cache,
            id,
            force,
            hop,
        )
        .await
    }

    /// `panel.buildProbeAll({ hop, force })` over every slot record.
    pub async fn probe_all(&self, hop: bool, force: bool) -> Value {
        let ids: Vec<String> = self
            .host
            .rt
            .slots
            .records()
            .iter()
            .filter_map(|r| r.get("id").and_then(|v| v.as_str()).map(str::to_owned))
            .collect();
        vm2_oauth::probe_one::build_probe_all(
            &*self.host,
            &*self.ports,
            &self.cache,
            &ids,
            hop,
            force,
        )
        .await
    }

    /// `queryActiveUsage({ vm, forceReconcile })`.
    pub async fn active_query(&self, vm: Option<&Value>, force: bool) -> Value {
        let host: Arc<dyn ProbeHost> = self.host.clone();
        let ports: Arc<dyn UsagePorts> = self.ports.clone();
        self.active
            .query(
                host,
                ports,
                self.cache.clone(),
                &self.host.rt.slots.project_root.to_string_lossy(),
                vm,
                force,
            )
            .await
    }

    /// The monitor (built once, on first use).
    pub fn monitor(self: &Arc<Self>) -> UsageProbeMonitor {
        self.monitor
            .get_or_init(|| {
                let cfg = (self.host.rt.host.routing)();
                UsageProbeMonitor::new(
                    Arc::new(MonitorHost {
                        usage: Arc::downgrade(self),
                    }),
                    cfg.get("usage_probe"),
                    None,
                )
            })
            .clone()
    }

    /// `probeUsageOne(vmId)` with Node's event reasons (post-import, unknown 429).
    pub fn probe_now(self: &Arc<Self>, vm_id: &str, reason: &'static str) {
        let m = self.monitor();
        let id = vm_id.to_owned();
        tokio::spawn(async move {
            let _ = m.probe_now(&id, reason).await;
        });
    }
}

// ------------------------------------------------------------------------------------------- ports

pub struct ProbePorts {
    rt: Arc<P6Runtime>,
    client: KernelClient,
    crs_mock: bool,
}

impl ProbePorts {
    fn kernel_paths(&self, exec: &ProbeExec) -> Option<(PathBuf, Option<String>)> {
        let js = vm2_slot::json_bridge::from_serde(&exec.vm);
        let paths = vm2_slot::naming::slot_paths(
            &self.rt.slots.project_root.to_string_lossy(),
            &exec.vm_id,
            &js,
            &self.rt.host.env,
        );
        let token = std::fs::read_to_string(&paths.token)
            .ok()
            .map(|t| t.trim().to_owned());
        Some((
            PathBuf::from(vm2_slot::naming::slot_kernel_socket(&js, &paths)),
            token,
        ))
    }
}

/// `publicHeaders(headers)` + `mergeRateLimitHeaders` (go-worker-client.mjs:706/:730).
fn public_headers(h: &http::HeaderMap) -> Map<String, Value> {
    let mut out = Map::new();
    for (k, v) in h {
        let lower = k.as_str().to_lowercase();
        if matches!(
            lower.as_str(),
            "set-cookie" | "authorization" | "x-api-key" | "x-kin-provider-result"
        ) {
            continue;
        }
        let text = String::from_utf8_lossy(v.as_bytes()).into_owned();
        match out.get_mut(&lower) {
            Some(Value::String(prev)) => {
                prev.push(',');
                prev.push_str(&text);
            }
            _ => {
                out.insert(lower, json!(text));
            }
        }
    }
    if let Some(Value::String(packed)) = out.get("x-rate-limit-headers").cloned() {
        if let Ok(Value::Object(m)) = serde_json::from_str::<Value>(&packed) {
            for (k, v) in m {
                if v.is_null() || v == json!("") {
                    continue;
                }
                let l = k.to_lowercase();
                if l.starts_with("anthropic-ratelimit-")
                    || matches!(
                        l.as_str(),
                        "retry-after"
                            | "request-id"
                            | "x-should-retry"
                            | "anthropic-organization-id"
                            | "anthropic-should-fallback"
                            | "cf-ray"
                    )
                {
                    out.insert(l, json!(vm2_oauth::js::to_string(Some(&v))));
                }
            }
        }
    }
    out
}

impl ProbePorts {
    async fn kernel_oauth_get(&self, exec: &ProbeExec, path: &str, timeout_ms: u64) -> Value {
        let transport = |code: &str, message: String| {
            json!({
                "ok": false,
                "status": 0,
                "body": { "error": { "code": code, "message": message.chars().take(300).collect::<String>() } },
                "headers": {},
                "via": "go-worker",
                "transportError": true,
            })
        };
        let Some((sock, token)) = self.kernel_paths(exec) else {
            return transport(
                "worker_socket_missing",
                "slot worker socket is not configured".into(),
            );
        };
        let headers = token_headers(token.as_deref());
        let hv: Vec<(&str, String)> = headers.iter().map(|(k, v)| (*k, v.clone())).collect();
        let d = Duration::from_millis(timeout_ms.max(1));
        let fut = async {
            let mut resp = self
                .client
                .request(
                    &sock,
                    http::Method::GET,
                    path,
                    &hv,
                    bytes::Bytes::new(),
                    Some(d),
                    Some(d),
                )
                .await?;
            let body = resp.body.collect(64 * 1024 * 1024).await?;
            Ok::<_, TransportError>((resp.status.as_u16(), resp.headers, body))
        };
        match tokio::time::timeout(d, fut).await {
            Err(_) => transport(
                "worker_timeout",
                format!("slot worker timeout after {timeout_ms}ms"),
            ),
            Ok(Err(e)) => transport(e.code(), e.message.clone()),
            Ok(Ok((status, headers, body))) => {
                let text = String::from_utf8_lossy(&body);
                let parsed = serde_json::from_str::<Value>(&text).unwrap_or_else(|_| {
                    json!({
                        "type": "error",
                        "error": {
                            "type": "worker_error",
                            "code": "worker_invalid_json",
                            "message": text.chars().take(400).collect::<String>(),
                        }
                    })
                });
                json!({
                    "ok": (200..300).contains(&status),
                    "status": status,
                    "body": parsed,
                    "headers": Value::Object(public_headers(&headers)),
                    "via": "go-worker",
                })
            }
        }
    }
}

#[async_trait]
impl UsagePorts for ProbePorts {
    fn crs_mock(&self) -> bool {
        self.crs_mock
    }

    fn crag_usage_kernel(&self, exec: &ProbeExec) -> bool {
        let Some((sock, _)) = self.kernel_paths(exec) else {
            return false;
        };
        if !sock.exists() {
            return false;
        }
        let rt = exec.vm.get("runtime");
        if rt
            .and_then(|r| r.get("kernel_socket"))
            .is_some_and(|v| truthy(Some(v)))
        {
            return true;
        }
        let plane = vm2_oauth::js::str_or_empty(exec.vm.get("dataplane")).to_lowercase();
        let version =
            vm2_oauth::js::str_or_empty(exec.vm.get("crag_kernel_version")).to_lowercase();
        (plane.is_empty() || plane == "crag") && (version.is_empty() || version == "v2")
    }

    async fn kernel_usage_get(&self, exec: &ProbeExec, timeout_ms: u64) -> Value {
        self.kernel_oauth_get(exec, "/internal/v1/oauth/usage", timeout_ms)
            .await
    }

    async fn kernel_profile_get(&self, exec: &ProbeExec, timeout_ms: u64) -> Option<Value> {
        Some(
            self.kernel_oauth_get(exec, "/internal/v1/oauth/profile", timeout_ms)
                .await,
        )
    }

    async fn slot_oauth(&self, exec: &ProbeExec, op: &str, timeout_ms: u64) -> Value {
        if self.crs_mock {
            return Value::Null;
        }
        let Some(op) = vm2_oauth::worker::WorkerOp::parse(op) else {
            return vm2_oauth::worker::failure(
                "worker_op_invalid",
                Some(&format!("unsupported oauth operation: {op}")),
            );
        };
        let Some(slot) = crate::cp_wire::refresh_record::oauth_slot_ref(
            &self.rt.slots.project_root,
            &exec.vm,
            &self.rt.slots.proxies,
        ) else {
            return vm2_oauth::worker::failure("proxy_required", Some("slot has no exit"));
        };
        self.rt
            .slots
            .refresh
            .run_oauth_op(
                &slot,
                op,
                &vm2_oauth::worker::WorkerCall {
                    timeout_ms: Some(timeout_ms),
                    ..Default::default()
                },
                true,
            )
            .await
    }

    fn fable_hop_available(&self, _exec: &ProbeExec) -> bool {
        false
    }

    async fn fable_hop(
        &self,
        _exec: &ProbeExec,
        _body: &Value,
        _identity: Option<&Value>,
        _timeout_ms: u64,
    ) -> Value {
        json!({ "status": 0, "transportError": true, "body": { "error": { "code": "fable_hop_unwired" } } })
    }
}

// ------------------------------------------------------------------------------------------- host

/// `queryOpenaiQuota({ vmId, rotate: true, ... })` for `buildProbeOne`'s GPT branch: the panel's
/// `openai-quota/refresh` hop (`cp_routes::vm_codex::query_openai_quota_for_slot`), bound once
/// the routes state exists.
pub type CodexQuotaQuery = Arc<
    dyn Fn(String) -> std::pin::Pin<Box<dyn std::future::Future<Output = Value> + Send>>
        + Send
        + Sync,
>;

pub struct ProbeHostImpl {
    pub rt: Arc<P6Runtime>,
    pub codex_quota: std::sync::OnceLock<CodexQuotaQuery>,
}

impl ProbeHostImpl {
    fn with_account_activity(&self, id: &str, opts: OauthIngestOpts) -> OauthIngestOpts {
        let account = self.rt.accounts.quota.account(id);
        let vm_id = account
            .as_ref()
            .and_then(|a| a.get("vm_id"))
            .and_then(Value::as_str)
            .unwrap_or(id);
        opts.with_activity(&self.rt.engine, vm_id, id)
    }

    /// `onWindowUpdate(acc)`: a probe wrote the account's windows; refresh the panel feed.
    fn notify_window(&self, id: &str, saved: Option<&Map<String, Value>>) {
        let vm_id = saved
            .and_then(|a| a.get("vm_id"))
            .and_then(Value::as_str)
            .filter(|v| !v.is_empty())
            .unwrap_or(id);
        self.rt.notify_quota_window(vm_id, id);
    }

    fn record(&self, id: &str) -> Option<Value> {
        self.rt.slots.vm_store.read(id).ok().flatten().map(|o| {
            vm2_slot::json_bridge::to_serde(&vm2_slot::jscompat_local::json::JsValue::Object(o))
        })
    }

    async fn patch_record(
        &self,
        id: &str,
        f: impl FnOnce(&mut Value) -> bool + Send + 'static,
    ) -> Option<Value> {
        let lc = self.rt.slots.lifecycle.clone();
        let exec = self.rt.slots.lifecycle.clone();
        let id2 = id.to_owned();
        exec.exec
            .run(id, move || async move {
                let mut out = None;
                let written = lc.deps.store.patch(&id2, |r| {
                    let mut v = vm2_slot::json_bridge::to_serde(
                        &vm2_slot::jscompat_local::json::JsValue::Object(r.clone()),
                    );
                    if !f(&mut v) {
                        return vm2_slot::vm_file::Patch::Skip;
                    }
                    if let vm2_slot::jscompat_local::json::JsValue::Object(o) =
                        vm2_slot::json_bridge::from_serde(&v)
                    {
                        *r = o;
                    }
                    out = Some(v);
                    vm2_slot::vm_file::Patch::Mutated
                });
                if written.is_err() {
                    tracing::warn!(vm = %id2, "could not persist usage probe state");
                    return None;
                }
                out
            })
            .await
            .ok()
            .flatten()
    }
}

#[async_trait]
impl ProbeHost for ProbeHostImpl {
    fn vm(&self, id: &str) -> Option<Value> {
        self.record(id)
    }

    fn account(&self, id: &str) -> Option<Value> {
        let mut acc = self.rt.accounts.get(id)?;
        if let Some(vm) = acc.get("vm_id").and_then(Value::as_str) {
            let samples = self
                .rt
                .engine
                .node_quota_samples(&format!("claude_vm:{vm}"), id);
            super::p6r::merge_passive_windows(&mut acc, samples, now_ms() as f64);
        }
        Some(Value::Object(acc))
    }

    fn ensure_account(
        &self,
        id: &str,
        vm_id: &str,
        email: Option<&str>,
        _mc: Option<&Value>,
        _rpm: &Value,
    ) {
        let row = self.rt.accounts.ensure(id, Some(vm_id), email);
        if self.rt.accounts.quota.account(id).is_none() {
            self.rt.accounts.quota.load(row);
        }
    }

    fn rebind_to_vm(&self, uuid: &str, vm_id: &str, email: Option<&str>) {
        crate::cp_wire::p6r::acct::rebind_to_vm(&self.rt.accounts, uuid, vm_id, email);
    }

    fn reset_generations(&self, id: &str) -> Value {
        self.rt.accounts.quota.reset_generations(id)
    }

    fn ingest_oauth_usage(&self, id: &str, result: &Value, meta: Option<&FetchMeta>) {
        let opts = OauthIngestOpts {
            started_at: meta.and_then(|m| m.started_at).map(|s| json!(s)),
            reset_generations: meta.and_then(|m| m.reset_generations.clone()),
            ..Default::default()
        };
        if self.rt.accounts.quota.account(id).is_none() {
            let row = self.rt.accounts.ensure(id, None, None);
            self.rt.accounts.quota.load(row);
        }
        let opts = self.with_account_activity(id, opts);
        let saved = self
            .rt
            .accounts
            .quota
            .ingest_oauth_usage(id, result, &opts, now_ms() as f64)
            .map(|(saved, _)| saved);
        // The probe's official windows are now persisted: surface a hard rejected/100%
        // reading to the scheduler so the quota gate stops dispatching until the reset.
        // Fail-closed: no push for healthy readings (the gate releases at the reset).
        push_official_quota_admission(&self.rt.engine, saved.as_ref());
        self.notify_window(id, saved.as_ref());
    }

    fn ingest_active(
        &self,
        id: &str,
        result: &Value,
        started_at: i64,
        gens: &Value,
        active: bool,
        force: bool,
    ) -> Option<Value> {
        let opts = OauthIngestOpts {
            now: Some(json!(now_ms())),
            started_at: Some(json!(started_at)),
            reset_generations: Some(gens.clone()),
            active_calibration: active,
            force_reconcile: force,
            ..Default::default()
        };
        if self.rt.accounts.quota.account(id).is_none() {
            let row = self.rt.accounts.ensure(id, None, None);
            self.rt.accounts.quota.load(row);
        }
        let opts = self.with_account_activity(id, opts);
        self.rt
            .accounts
            .quota
            .ingest_oauth_usage(id, result, &opts, now_ms() as f64)
            .map(|(saved, o)| {
                push_official_quota_admission(&self.rt.engine, Some(&saved));
                self.notify_window(id, Some(&saved));
                o.calibration
            })
            .filter(|c| !c.is_null())
    }

    fn set_account_tier(&self, id: &str, tier: &str, source: &str) {
        let Some(mut acc) = self.rt.accounts.get(id) else {
            return;
        };
        let u = acc.get("unified").cloned().unwrap_or(json!({}));
        if u.get("account_tier_source") == Some(&json!("profile"))
            && source != "profile"
            && source != "usage"
        {
            return;
        }
        if u.get("account_tier") == Some(&json!(tier))
            && u.get("account_tier_source").and_then(Value::as_str) == Some(source)
        {
            return;
        }
        let mut u = u.as_object().cloned().unwrap_or_default();
        u.insert("account_tier".into(), json!(tier));
        u.insert("account_tier_source".into(), json!(source));
        acc.insert("unified".into(), Value::Object(u));
        vm2_sched_helpers::dataplane::window::preserve_quota_observation_times(&mut acc);
        if let Some(Value::Object(u)) = acc.get_mut("unified") {
            u.insert(
                "updated_at".into(),
                json!(vm2_oauth::js::iso_from_ms(now_ms())),
            );
        }
        self.rt.accounts.save(acc);
    }

    fn save_account(&self, row: &Value) {
        if let Value::Object(m) = row {
            self.rt.accounts.save(m.clone());
        }
    }

    fn quota_config(&self) -> Value {
        (self.rt.host.routing)()
    }

    fn quota_from_account(&self, acc: Option<&Value>) -> Value {
        let routing = (self.rt.host.routing)();
        vm2_panel::handlers::slots::quota::quota_from_account(
            acc,
            routing.get("quota"),
            now_ms() as f64,
        )
    }

    fn infer_tier(&self, vm: &Value, quota: &Value) -> String {
        vm2_panel::handlers::slots::quota::infer_claude_tier(vm, quota).to_owned()
    }

    fn availability(&self, vm: &Value, account: &Value, quota: &Value, tier: &str) -> Value {
        use vm2_panel::handlers::slots::availability::{EvalInput, evaluate_account};
        use vm2_panel::handlers::slots::quota::{
            apply_vm_quota_config, apply_vm_quota_policy, quota_gate_of, resolve_tier_policy,
            vm_quota_override_of,
        };
        let routing = (self.rt.host.routing)();
        let ov = vm_quota_override_of(Some(vm));
        let mut policy = apply_vm_quota_policy(
            &resolve_tier_policy(routing.get("tiers"), tier),
            ov.as_ref(),
        );
        let vq = apply_vm_quota_config(routing.get("quota"), ov.as_ref());
        let g = quota_gate_of(Some(&vq));
        if let Some(m) = policy.as_object_mut() {
            m.insert("critical_band".into(), vm2_oauth::js::num(g.band));
            m.insert("gate_overshoot".into(), vm2_oauth::js::num(g.overshoot));
            m.insert(
                "block_on_5h".into(),
                json!(vq.get("block_on_5h") != Some(&Value::Bool(false))),
            );
            m.insert(
                "block_on_7d".into(),
                json!(vq.get("block_on_7d") != Some(&Value::Bool(false))),
            );
        }
        evaluate_account(&EvalInput {
            vm,
            account,
            has_token: true,
            has_refresh: truthy(vm.get("has_refresh"))
                || truthy(vm.get("claude").and_then(|c| c.get("has_refresh"))),
            schedulable: vm.get("schedulable") != Some(&Value::Bool(false)),
            schedule_disabled_reason: None,
            last_probe: quota.get("last_probe").filter(|v| truthy(Some(v))),
            probe_source: quota.get("probe_source"),
            worker_last_error: None,
            refresh_error: None,
            expires_at: None,
            refreshed_at: None,
            worker_credential: None,
            quota,
            policy: &policy,
            hard_block: None,
            cooldown_until: None,
            cooldown_reason: None,
            now: now_ms() as f64,
        })
    }

    fn cred_status(&self, availability: &Value) -> Value {
        vm2_panel::handlers::slots::availability::cred_status_from_availability(availability)
    }

    async fn mark_org_disabled(
        &self,
        id: &str,
        original: &Value,
        result: &Value,
        detail: Value,
    ) -> bool {
        let reap = vm2_oauth::revocation::normalize_dead_slot_reap_config(
            (self.rt.host.routing)().get("dead_slot_reap"),
        );
        let id2 = id.to_owned();
        let calls = Arc::new(parking_lot::Mutex::new(Vec::new()));
        let c2 = calls.clone();
        let (original, result) = (original.clone(), result.clone());
        let applies = Arc::new(std::sync::atomic::AtomicBool::new(true));
        let a2 = applies.clone();
        self.patch_record(id, move |vm| {
            if !vm2_oauth::probe_one::failure_applies(vm, &original, &result) {
                a2.store(false, std::sync::atomic::Ordering::SeqCst);
                return false;
            }
            let (changed, lc) = vm2_oauth::revocation::mark_unschedulable_record(
                vm,
                &id2,
                "organization_disabled",
                Some(detail),
                &reap,
                "system",
                now_ms(),
            );
            c2.lock().extend(lc);
            changed
        })
        .await;
        let drained: Vec<_> = calls.lock().drain(..).collect();
        for c in drained {
            vm2_oauth::lifecycle::LifecycleSink::call(&*self.rt.slots.tracker, c);
        }
        let applied = applies.load(std::sync::atomic::Ordering::SeqCst);
        if applied {
            if let Some(hook) = self.rt.claude_auth_dead_hook.get() {
                let nk = scheduler_proto::NodeKey::from(format!("claude_vm:{id}"));
                hook(&nk, "organization_disabled");
            }
        }
        applied
    }

    async fn force_refresh(&self, vm: &Value) -> Value {
        let Some(slot) = crate::cp_wire::refresh_record::oauth_slot_ref(
            &self.rt.slots.project_root,
            vm,
            &self.rt.slots.proxies,
        ) else {
            return vm2_oauth::worker::failure("proxy_required", Some("slot has no exit"));
        };
        self.rt
            .slots
            .refresh
            .ensure(
                &slot,
                &vm2_oauth::refresh::EnsureOptions {
                    force: true,
                    ..Default::default()
                },
            )
            .await
            .mapped
    }

    async fn mark_refresh_error(
        &self,
        id: &str,
        original: &Value,
        result: &Value,
        error: Value,
    ) -> bool {
        let reap = vm2_oauth::revocation::normalize_dead_slot_reap_config(
            (self.rt.host.routing)().get("dead_slot_reap"),
        );
        let id2 = id.to_owned();
        let calls = Arc::new(parking_lot::Mutex::new(Vec::new()));
        let c2 = calls.clone();
        let (original, result) = (original.clone(), result.clone());
        let applies = Arc::new(std::sync::atomic::AtomicBool::new(true));
        let a2 = applies.clone();
        let fatal_refresh_revoked = error
            .get("grant_rejected")
            .and_then(Value::as_bool)
            .unwrap_or(false)
            || matches!(
                error
                    .get("error")
                    .and_then(|e| e.get("code"))
                    .and_then(Value::as_str),
                Some("oauth_revoked" | "invalid_grant" | "invalid_refresh_token")
            );
        self.patch_record(id, move |vm| {
            if !vm2_oauth::probe_one::failure_applies(vm, &original, &result) {
                a2.store(false, std::sync::atomic::Ordering::SeqCst);
                return false;
            }
            let mark =
                vm2_oauth::revocation::mark_vm_refresh_error(vm, &id2, &error, &reap, now_ms());
            c2.lock().extend(mark.lifecycle);
            true
        })
        .await;
        for c in calls.lock().drain(..) {
            vm2_oauth::lifecycle::LifecycleSink::call(&*self.rt.slots.tracker, c);
        }
        let applied = applies.load(std::sync::atomic::Ordering::SeqCst);
        if applied && fatal_refresh_revoked {
            if let Some(hook) = self.rt.claude_auth_dead_hook.get() {
                let nk = scheduler_proto::NodeKey::from(format!("claude_vm:{id}"));
                hook(&nk, "oauth_refresh_revoked");
            }
        }
        applied
    }

    async fn persist_subscription_profile(
        &self,
        id: &str,
        profile: &Value,
        verified_usage: bool,
    ) -> Option<Value> {
        let p = profile.clone();
        let saved = Arc::new(parking_lot::Mutex::new(None));
        let s2 = saved.clone();
        self.patch_record(id, move |vm| {
            let changed = vm["claude"]["subscription_type"] != p["subscription_type"]
                || vm["claude"]["rate_limit_tier"] != p["rate_limit_tier"];
            let parked = !vm["unschedulable"].is_null();
            let Some(next) =
                vm2_oauth::probe_host::subscription_profile_update(vm, &p, verified_usage)
            else {
                return false;
            };
            *s2.lock() = Some((next, changed || (parked && vm["unschedulable"].is_null())));
            true
        })
        .await?;
        let (next, resync) = saved.lock().take()?;
        if resync {
            (self.rt.on_resync)("oauth_subscription");
        }
        Some(next)
    }

    async fn persist_subscription(
        &self,
        id: &str,
        profile: &Value,
        account_uuid: Option<&str>,
        org_uuid: Option<&str>,
    ) -> Option<Value> {
        let p = profile.clone();
        let (a, o) = (account_uuid.map(str::to_owned), org_uuid.map(str::to_owned));
        let matched = Arc::new(std::sync::atomic::AtomicBool::new(true));
        let m2 = matched.clone();
        let out = self
            .patch_record(id, move |vm| {
                let (ok, changed) =
                    vm2_oauth::probe_host::subscription_update(vm, &p, a.as_deref(), o.as_deref());
                m2.store(ok, std::sync::atomic::Ordering::SeqCst);
                changed
            })
            .await;
        if !matched.load(std::sync::atomic::Ordering::SeqCst) {
            return None;
        }
        out.or_else(|| self.record(id))
    }

    async fn persist_account_tier(&self, id: &str, tier: &str, source: &str) {
        let (t, s) = (tier.to_owned(), source.to_owned());
        let home = self
            .rt
            .slots
            .project_root
            .join("vms")
            .join(id)
            .join("cli-home");
        self.patch_record(id, move |vm| {
            vm2_oauth::probe_host::account_tier_update(vm, &t, &s, &home)
        })
        .await;
    }

    fn sync_slot_metadata(&self, id: &str, email: &str) {
        vm2_panel::handlers::slots::credw::port::SlotCredRuntime::sync_slot_metadata(
            &*self.rt,
            id,
            Some(email),
            false,
        );
    }

    fn lifecycle_summary(&self, id: &str) -> Option<Value> {
        self.rt
            .slots
            .tracker
            .active(id)
            .and_then(|r| serde_json::to_value(r).ok())
    }

    fn lifecycle_loaded(
        &self,
        id: &str,
        key: &Value,
        method: &Value,
        external: Option<&str>,
        email: &str,
    ) {
        vm2_oauth::lifecycle::LifecycleSink::call(
            &*self.rt.slots.tracker,
            vm2_oauth::lifecycle::TrackerCall::CredentialLoaded(
                vm2_oauth::lifecycle::CredentialLoaded {
                    slot_id: id.to_owned(),
                    provider: "anthropic".into(),
                    credential_key: vm2_oauth::js::str_or_empty(Some(key)),
                    auth_method: vm2_oauth::js::str_or_empty(Some(method)),
                    external_account_id: external.map(str::to_owned),
                    email: Some(email.to_owned()),
                    owner_user_id: None,
                    load_source: None,
                    actor: None,
                    slot_code: None,
                    healthy: true,
                },
            ),
        );
    }

    fn sync_tier_concurrency(&self, vm: &Value, id: &str, tier: &str) -> bool {
        let rt = self.rt.clone();
        let id2 = id.to_owned();
        let mut apply = move |conc: Option<f64>, rpm: Option<f64>| {
            let (rt, id) = (rt.clone(), id2.clone());
            tokio::spawn(async move { rt.apply_tier_limits(&id, conc, rpm).await });
        };
        vm2_oauth::probe_host::sync_tier_concurrency(
            &(self.rt.host.routing)(),
            vm,
            tier,
            &mut apply,
        )
    }

    fn worker_credential(&self, id: &str) -> Option<Value> {
        vm2_oauth::credfile::read_worker_credential_file(
            &self
                .rt
                .slots
                .project_root
                .join("vms")
                .join(id)
                .join("cli-home"),
        )
    }

    fn guard_usage_tier(&self, tier: &str, rate_limit_tier: Option<&str>) -> String {
        vm2_slot::official_cc::guard_usage_tier(tier, rate_limit_tier)
    }

    fn org_disabled(&self, result: &Value) -> bool {
        vm2_sched_helpers::dataplane::quota_oauth::is_organization_disabled_usage_result(result)
    }

    fn exec(&self, vm: &Value) -> ProbeExec {
        let id = vm2_oauth::js::str_or_empty(vm.get("id"));
        ProbeExec {
            home_dir: self
                .rt
                .slots
                .project_root
                .join("vms")
                .join(&id)
                .join("cli-home"),
            vm_id: id,
            vm: vm.clone(),
        }
    }

    fn now_ms(&self) -> i64 {
        now_ms()
    }

    fn is_codex_vm(&self, vm: &Value) -> bool {
        vm2_schedcfg::codex::is_codex_vm(vm)
    }

    async fn query_openai_quota(&self, id: &str) -> Value {
        match self.codex_quota.get() {
            Some(q) => q(id.to_owned()).await,
            None => json!({
                "ok": false,
                "status": 503,
                "error": "openai_quota_unwired",
                "message": "GPT quota probe not attached",
            }),
        }
    }

    fn record_last_probe(&self, id: &str, probe: &Value) {
        if self.rt.accounts.quota.account(id).is_none() {
            let row = self.rt.accounts.ensure(id, None, None);
            self.rt.accounts.quota.load(row);
        }
        self.rt.accounts.quota.record_last_probe(id, probe);
    }
}

// ------------------------------------------------------------------------------------------- monitor

struct MonitorHost {
    usage: std::sync::Weak<Usage>,
}

#[async_trait]
impl UsageMonitorHost for MonitorHost {
    async fn list_vms(&self) -> Vec<Value> {
        let Some(u) = self.usage.upgrade() else {
            return Vec::new();
        };
        let root = &u.host.rt.slots.project_root;
        let runtime_repo = u.host.rt.store.codex_slot_runtime();
        let now = now_ms() as f64;
        let mut out = Vec::new();
        for o in u.host.rt.slots.records() {
            let vm = vm2_slot::json_bridge::to_serde(
                &vm2_slot::jscompat_local::json::JsValue::Object(o),
            );
            let runtime = if vm2_schedcfg::codex::is_codex_vm(&vm) {
                let id = vm.get("id").and_then(Value::as_str).unwrap_or_default();
                runtime_repo
                    .get(id)
                    .await
                    .ok()
                    .flatten()
                    .and_then(|rec| serde_json::to_value(rec).ok())
            } else {
                None
            };
            out.push(monitor_slot_view(root, vm, runtime.as_ref(), now));
        }
        out
    }

    fn account_for_vm(&self, vm: &Value) -> Option<Value> {
        let u = self.usage.upgrade()?;
        if vm2_schedcfg::codex::is_codex_vm(vm) {
            return Some(codex_account_for_usage_probe(vm, now_ms() as f64));
        }
        let key = vm2_schedcfg::claude::resolve_account_session_key(vm);
        if vm2_sched_helpers::claude::scoped_identity(&key).is_some() {
            return vm2_sched_helpers::claude::lookup(&key, vm["id"].as_str()?, |k| {
                u.host.rt.accounts.get(k).map(Value::Object)
            });
        }
        for k in [
            vm.get("claude").and_then(|c| c.get("account_uuid")),
            vm.get("account_uuid"),
            vm.get("id"),
        ] {
            if let Some(k) = k.and_then(Value::as_str).filter(|s| !s.is_empty()) {
                if let Some(a) = u.host.rt.accounts.get(k) {
                    return Some(Value::Object(a));
                }
            }
        }
        let id = vm.get("id").and_then(Value::as_str)?;
        u.host
            .rt
            .accounts
            .list()
            .into_iter()
            .find(|a| a.get("vm_id").and_then(Value::as_str) == Some(id))
            .map(Value::Object)
    }

    fn is_active(&self, vm: &Value, account: Option<&Value>) -> bool {
        let Some(u) = self.usage.upgrade() else {
            return false;
        };
        let id = vm.get("id").and_then(Value::as_str).unwrap_or("");
        if vm2_schedcfg::codex::is_codex_vm(vm) {
            // `hasLiveStickyForNode('codex_vm:<id>')`: a pinned Codex slot burns its windows
            // mid-window, so it needs the same `stale_sec` coverage Claude slots get.
            return u.host.rt.codex_sticky_active(id);
        }
        let key = vm2_schedcfg::claude::resolve_account_session_key(vm);
        let acct = account
            .and_then(|a| a["account_id"].as_str())
            .unwrap_or(&key);
        u.host.rt.usage_active(id, acct)
    }

    fn reconcile(&self, _vm: &Value, _account: Option<&Value>) {}

    async fn probe_one(&self, vm: &Value) -> Value {
        let Some(u) = self.usage.upgrade() else {
            return json!({ "ok": false });
        };
        let id = vm.get("id").and_then(Value::as_str).unwrap_or("");
        u.probe_one(id, true, false).await
    }

    fn ipv6_enabled(&self) -> bool {
        self.usage.upgrade().is_some_and(|u| {
            crate::cp_wire::refresh_record::pool_ipv6_enabled(Some(&u.host.rt.slots.proxies))
        })
    }
}

/// The slot as the usage-probe monitor's `listVms` sees it (`summarizeVm`, vm-registry.mjs:171):
/// a Codex record is overlaid with its `codex_slot_runtime` row first (`mergeVmRuntime`), then
/// gets its credential presence.
///
fn monitor_slot_view(
    project_root: &std::path::Path,
    vm: Value,
    runtime: Option<&Value>,
    now: f64,
) -> Value {
    let mut vm = vm2_schedcfg::codex::merge_codex_runtime_into_vm(&vm, runtime, now);
    codex_target_presence(project_root, &mut vm);
    vm
}

/// `summarizeVm(vm).has_token` / `has_refresh` for a Codex record (the monitor's `listVms` reads
/// summaries; a raw Codex record keeps its tokens in `codex-credentials.json`, so without this
/// `isUsageProbeTarget` never selects a GPT slot).
fn codex_target_presence(project_root: &std::path::Path, vm: &mut Value) {
    if !vm2_schedcfg::codex::is_codex_vm(vm) {
        return;
    }
    let (has_token, has_refresh) =
        crate::cp_routes::vm_codex::codex_credential_presence(project_root, vm);
    if let Some(m) = vm.as_object_mut() {
        m.insert("has_token".into(), json!(has_token));
        m.insert("has_refresh".into(), json!(has_refresh));
    }
}

/// server.mjs `accountForVm` Codex branch: `{ vm_id, unified: codexUnifiedForUsageProbe(
/// vm.codex_usage) }` (the summary's `codex_usage` is `buildCodexUsageView(extra || usage)`).
fn codex_account_for_usage_probe(vm: &Value, now: f64) -> Value {
    let codex = vm.get("codex");
    let extra = codex
        .and_then(|c| c.get("extra"))
        .filter(|e| e.as_object().is_some_and(|m| !m.is_empty()));
    let source = extra.or_else(|| codex.and_then(|c| c.get("usage")));
    json!({
        "vm_id": vm.get("id").cloned().unwrap_or(Value::Null),
        "unified": vm2_schedcfg::codex::codex_unified_for_usage_probe(source, now),
    })
}

#[cfg(test)]
mod codex_monitor_tests {
    use super::*;

    const NOW: i64 = 1_800_000_000_000;

    #[test]
    fn codex_account_projects_reset_boundaries_and_sample_clock() {
        let vm = json!({
            "id": "vm-cx",
            "platform": "openai",
            "codex": { "extra": {
                "codex_usage_updated_at": "2027-01-15T04:00:00.000Z",
                "codex_primary_used_percent": 37, "codex_primary_window_minutes": 300,
                "codex_primary_reset_at": "2027-01-15T06:00:00.000Z",
                "codex_secondary_used_percent": 12, "codex_secondary_window_minutes": 10080,
                "codex_secondary_reset_at": "2027-01-18T00:00:00.000Z",
            } },
        });
        let acc = codex_account_for_usage_probe(&vm, NOW as f64);
        assert_eq!(acc["vm_id"], json!("vm-cx"));
        let u = &acc["unified"];
        assert_eq!(
            u["headers"]["sampled_at"],
            json!("2027-01-15T04:00:00.000Z")
        );
        assert_eq!(
            u["headers"]["5h"]["reset"],
            json!("2027-01-15T06:00:00.000Z")
        );
        assert_eq!(
            u["headers"]["7d"]["reset"],
            json!("2027-01-18T00:00:00.000Z")
        );
        assert_eq!(u["last_probe"]["at"], json!("2027-01-15T04:00:00.000Z"));
    }

    #[test]
    fn codex_slot_with_credentials_file_is_a_usage_probe_target() {
        let dir = std::env::temp_dir().join(format!("usage-codex-target-{}", std::process::id()));
        let slot = dir.join("vms").join("vm-cx");
        std::fs::create_dir_all(&slot).unwrap();
        std::fs::write(
            slot.join("codex-credentials.json"),
            r#"{"accounts":[{"access_token":"a","refresh_token":"r"}]}"#,
        )
        .unwrap();
        let mut vm = json!({
            "id": "vm-cx",
            "platform": "openai",
            "status": "running",
            "proxy": { "id": "px-local" },
            "codex": {},
        });
        assert!(!vm2_oauth::usage_monitor::is_usage_probe_target(&vm, false));
        codex_target_presence(&dir, &mut vm);
        assert_eq!(vm["has_token"], json!(true));
        assert!(vm2_oauth::usage_monitor::is_usage_probe_target(&vm, false));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The data plane records a dead grant on the `codex_slot_runtime` row only (vm.json keeps
    /// no `refresh_error`): the monitor's view merges the row, so the revoked slot stops being a
    /// usage-probe target like Node's `summarizeVm(mergeVmRuntime(vm))`.
    #[test]
    fn codex_slot_revoked_on_its_runtime_row_is_not_a_usage_probe_target() {
        let dir = std::env::temp_dir().join(format!("usage-codex-revoked-{}", std::process::id()));
        let slot = dir.join("vms").join("vm-cx");
        std::fs::create_dir_all(&slot).unwrap();
        std::fs::write(
            slot.join("codex-credentials.json"),
            r#"{"accounts":[{"access_token":"a","refresh_token":"r"}]}"#,
        )
        .unwrap();
        let vm = json!({
            "id": "vm-cx",
            "platform": "openai",
            "status": "running",
            "proxy": { "id": "px-local" },
            "codex": {},
        });
        let runtime = json!({
            "vm_id": "vm-cx",
            "extra": {},
            "refresh_error": "oauth_revoked",
            "refresh_error_at": "2027-01-15T04:00:00.000Z",
        });

        let view = monitor_slot_view(&dir, vm, Some(&runtime), NOW as f64);
        let _ = std::fs::remove_dir_all(&dir);

        assert_eq!(view["refresh_error"], json!("oauth_revoked"));
        assert!(!vm2_oauth::usage_monitor::is_usage_probe_target(
            &view, false
        ));
    }

    /// The data plane's per-slot refresh records a reused refresh token as a dead grant on the
    /// runtime row (`refresh_token_reused`): the slot is no usage-probe target either.
    #[test]
    fn codex_slot_with_a_reused_refresh_token_is_not_a_usage_probe_target() {
        let dir = std::env::temp_dir().join(format!("usage-codex-reused-{}", std::process::id()));
        let slot = dir.join("vms").join("vm-cx");
        std::fs::create_dir_all(&slot).unwrap();
        std::fs::write(
            slot.join("codex-credentials.json"),
            r#"{"accounts":[{"access_token":"a","refresh_token":"r"}]}"#,
        )
        .unwrap();
        let vm = json!({
            "id": "vm-cx",
            "platform": "openai",
            "status": "running",
            "proxy": { "id": "px-local" },
            "codex": {},
        });
        let runtime = json!({
            "vm_id": "vm-cx",
            "extra": {},
            "refresh_error": "refresh_token_reused",
            "refresh_error_at": "2027-01-15T04:00:00.000Z",
        });

        let view = monitor_slot_view(&dir, vm, Some(&runtime), NOW as f64);
        let _ = std::fs::remove_dir_all(&dir);

        assert_eq!(view["refresh_error"], json!("refresh_token_reused"));
        assert!(!vm2_oauth::usage_monitor::is_usage_probe_target(
            &view, false
        ));
    }

    /// P2-4 (#4635 review): `refresh_token_reused` is only a dead-grant marker on Codex slots (the
    /// data plane's per-slot refresh writes it). Node's `isUsageProbeTarget` does not know the
    /// code, so a Claude slot whose refresh failed with an error of that name stays a target.
    #[test]
    fn claude_slot_with_a_refresh_token_reused_error_stays_a_usage_probe_target() {
        let claude = json!({
            "id": "vm-cl",
            "status": "running",
            "proxy": { "id": "px-local" },
            "claude": { "has_refresh": true, "refresh_error": "refresh_token_reused" },
        });
        assert!(vm2_oauth::usage_monitor::is_usage_probe_target(
            &claude, false
        ));
        let mut revoked = claude.clone();
        revoked["claude"]["refresh_error"] = json!("invalid_grant");
        assert!(!vm2_oauth::usage_monitor::is_usage_probe_target(
            &revoked, false
        ));
    }

    /// P2-4 (#4649 review): the monitor's Codex test must be the slot-kind rule
    /// (`vm2_sched_helpers::slot::kind::normalize_vm_kind`). An explicit `anthropic` record with a
    /// leftover empty `codex` block and no `claude` block is Claude (stays a target on
    /// `refresh_token_reused`); a `kind: codex_vm` record is Codex (excluded).
    #[test]
    fn refresh_token_reused_classification_follows_the_slot_kind_rule() {
        let anthropic = json!({
            "id": "vm-an", "platform": "anthropic", "status": "running", "has_refresh": true,
            "proxy": { "id": "px-local" }, "codex": {},
            "refresh_error": "refresh_token_reused",
        });
        assert!(vm2_oauth::usage_monitor::is_usage_probe_target(
            &anthropic, false
        ));
        let codex_kind = json!({
            "id": "vm-ck", "kind": "codex_vm", "status": "running", "has_refresh": true,
            "proxy": { "id": "px-local" },
            "refresh_error": "refresh_token_reused",
        });
        assert!(!vm2_oauth::usage_monitor::is_usage_probe_target(
            &codex_kind,
            false
        ));
    }

    /// A healthy runtime row (the shape `codex_slot_runtime().get` decodes to) keeps the slot a
    /// usage-probe target: merging the row must not drop what `isUsageProbeTarget` reads.
    #[test]
    fn codex_slot_with_a_healthy_runtime_row_stays_a_usage_probe_target() {
        let dir = std::env::temp_dir().join(format!("usage-codex-healthy-{}", std::process::id()));
        let slot = dir.join("vms").join("vm-cx");
        std::fs::create_dir_all(&slot).unwrap();
        std::fs::write(
            slot.join("codex-credentials.json"),
            r#"{"accounts":[{"access_token":"a","refresh_token":"r"}]}"#,
        )
        .unwrap();
        let vm = json!({
            "id": "vm-cx",
            "platform": "openai",
            "status": "running",
            "proxy": { "id": "px-local" },
            "codex": { "chatgpt_account_id": "acct-cx" },
        });
        let runtime = serde_json::to_value(
            vm2_store::repos::codex_slot_runtime::CodexSlotRuntimeRecord {
                vm_id: "vm-cx".into(),
                extra: json!({
                    "codex_usage_updated_at": "2027-01-15T03:30:00.000Z",
                    "codex_primary_used_percent": 40, "codex_primary_window_minutes": 300,
                    "codex_primary_reset_at": "2027-01-15T08:30:00.000Z",
                }),
                usage_updated_at: Some("2027-01-15T03:30:00.000Z".into()),
                updated_at: "2027-01-15T03:30:00.000Z".into(),
                ..Default::default()
            },
        )
        .unwrap();

        let view = monitor_slot_view(&dir, vm, Some(&runtime), NOW as f64);
        let _ = std::fs::remove_dir_all(&dir);

        assert!(
            vm2_oauth::usage_monitor::is_usage_probe_target(&view, false),
            "{view}"
        );
    }

    /// A newer reading on the runtime row (passive traffic) is what the monitor's due check
    /// reads, not the stale vm.json extra.
    #[test]
    fn codex_monitor_view_reads_the_newer_runtime_reading() {
        let vm = json!({
            "id": "vm-cx",
            "platform": "openai",
            "codex": { "extra": {
                "codex_usage_updated_at": "2027-01-15T00:00:00.000Z",
                "codex_primary_used_percent": 100, "codex_primary_window_minutes": 300,
                "codex_primary_reset_at": "2027-01-15T03:00:00.000Z",
            } },
        });
        let runtime = json!({
            "vm_id": "vm-cx",
            "usage_updated_at": "2027-01-15T03:30:00.000Z",
            "extra": {
                "codex_usage_updated_at": "2027-01-15T03:30:00.000Z",
                "codex_primary_used_percent": 4, "codex_primary_window_minutes": 300,
                "codex_primary_reset_at": "2027-01-15T08:30:00.000Z",
            },
        });
        let now = vm2_oauth::js::date_parse("2027-01-15T04:00:00.000Z").unwrap() as f64;
        let view = monitor_slot_view(
            std::path::Path::new("/nonexistent"),
            vm,
            Some(&runtime),
            now,
        );
        let acc = codex_account_for_usage_probe(&view, now);
        assert_eq!(
            acc["unified"]["headers"]["5h"]["reset"],
            json!("2027-01-15T08:30:00.000Z")
        );
    }

    /// vm.json holds the newer probe reading (its PG upsert failed after the file write) and its
    /// 5h window has elapsed; the runtime row is older and still shows a future reset. The monitor
    /// must judge the newer reading: due for an elapsed window, not `probed_recently` off the
    /// row's old sample clock.
    #[test]
    fn codex_monitor_judges_a_newer_vm_reading_over_an_older_runtime_row() {
        let vm = json!({
            "id": "vm-cx",
            "platform": "openai",
            "codex": { "extra": {
                "codex_usage_updated_at": "2027-01-15T03:55:00.000Z",
                "codex_primary_used_percent": 100, "codex_primary_window_minutes": 300,
                "codex_primary_reset_at": "2027-01-15T03:58:00.000Z",
                "codex_secondary_used_percent": 12, "codex_secondary_window_minutes": 10080,
                "codex_secondary_reset_at": "2027-01-18T00:00:00.000Z",
            } },
        });
        let runtime = json!({
            "vm_id": "vm-cx",
            "usage_updated_at": "2027-01-15T03:50:00.000Z",
            "extra": {
                "codex_usage_updated_at": "2027-01-15T03:50:00.000Z",
                "codex_primary_used_percent": 40, "codex_primary_window_minutes": 300,
                "codex_primary_reset_at": "2027-01-15T08:50:00.000Z",
            },
        });
        let now = vm2_oauth::js::date_parse("2027-01-15T04:00:00.000Z").unwrap() as f64;

        let view = monitor_slot_view(
            std::path::Path::new("/nonexistent"),
            vm,
            Some(&runtime),
            now,
        );
        let acc = codex_account_for_usage_probe(&view, now);
        let (due, reason) = vm2_oauth::usage_monitor::is_usage_probe_due(
            &acc,
            now,
            Some(300_000.0),
            false,
            Some(&view),
        );

        assert_eq!((due, reason), (true, "extra_window_elapsed"));
    }

    #[test]
    fn codex_slot_past_its_5h_reset_is_due_for_a_probe() {
        let vm = json!({
            "id": "vm-cx",
            "platform": "openai",
            "codex": { "extra": {
                "codex_usage_updated_at": "2027-01-15T00:00:00.000Z",
                "codex_primary_used_percent": 100, "codex_primary_window_minutes": 300,
                "codex_primary_reset_at": "2027-01-15T03:00:00.000Z",
                "codex_secondary_used_percent": 12, "codex_secondary_window_minutes": 10080,
                "codex_secondary_reset_at": "2027-01-18T00:00:00.000Z",
            } },
        });
        let now = vm2_oauth::js::date_parse("2027-01-15T04:00:00.000Z").unwrap() as f64;
        let acc = codex_account_for_usage_probe(&vm, now);
        let (due, reason) = vm2_oauth::usage_monitor::is_usage_probe_due(
            &acc,
            now,
            Some(300_000.0),
            false,
            Some(&vm),
        );
        assert!(due, "{reason}");
        assert_eq!(reason, "extra_window_elapsed");
    }
}

// ------------------------------------------------------------------------------------------- reset cards

pub struct ResetPorts {
    pub rt: Arc<P6Runtime>,
}

#[async_trait]
impl vm2_oauth::reset_redeem::ResetTransport for ResetPorts {
    async fn call(
        &self,
        vm_id: &str,
        op: &str,
        body: Option<&Value>,
        timeout_ms: u64,
    ) -> Result<Value, ()> {
        let vm = self
            .rt
            .slots
            .vm_store
            .read(vm_id)
            .ok()
            .flatten()
            .ok_or(())?;
        let vm =
            vm2_slot::json_bridge::to_serde(&vm2_slot::jscompat_local::json::JsValue::Object(vm));
        let op = vm2_oauth::worker::WorkerOp::parse(op).ok_or(())?;
        let Some(slot) = crate::cp_wire::refresh_record::oauth_slot_ref(
            &self.rt.slots.project_root,
            &vm,
            &self.rt.slots.proxies,
        ) else {
            return Ok(vm2_oauth::worker::failure("proxy_required", None));
        };
        let call = vm2_oauth::worker::WorkerCall {
            body: body.cloned(),
            timeout_ms: Some(timeout_ms),
            ..Default::default()
        };
        Ok(self
            .rt
            .slots
            .refresh
            .run_oauth_op(&slot, op, &call, true)
            .await)
    }
}

impl vm2_oauth::reset_redeem::ResetHost for ResetPorts {
    fn vm(&self, vm_id: &str) -> Option<Value> {
        self.rt.slots.vm_store.read(vm_id).ok().flatten().map(|o| {
            vm2_slot::json_bridge::to_serde(&vm2_slot::jscompat_local::json::JsValue::Object(o))
        })
    }

    fn persist_credits(&self, vm_id: &str, persisted: &Value) {
        let lc = self.rt.slots.lifecycle.clone();
        let (id, p) = (
            vm_id.to_owned(),
            vm2_slot::json_bridge::from_serde(persisted),
        );
        tokio::spawn(async move {
            let exec = lc.exec.clone();
            let key = id.clone();
            let _ = exec
                .run(&key, move || async move {
                    let _ = lc.deps.store.patch(&id, |r| {
                        r.set("claude_reset_credits", p);
                        r.set("updated_at", vm2_jscompat::time::now_iso().as_str());
                        vm2_slot::vm_file::Patch::Mutated
                    });
                })
                .await;
        });
    }

    fn state_path(&self) -> PathBuf {
        self.rt
            .slots
            .project_root
            .join("data")
            .join("claude-reset-state.json")
    }

    fn now_ms(&self) -> i64 {
        now_ms()
    }
}

#[cfg(test)]
mod official_admission_push_tests {
    use super::*;

    fn boot_engine_with_node(node_key: &str, account: &str) -> SchedulerEngine {
        let engine = SchedulerEngine::new(scheduler_core::EngineOptions::default());
        engine.bootstrap(scheduler_proto::BootstrapRequest {
            controller_epoch: CompactString::const_new("ep-official-push-test"),
            role: scheduler_proto::Role::Leader,
            config_version: Some(1),
            config_snapshot: scheduler_proto::ConfigSnapshot {
                config_version: 1,
                nodes: vec![scheduler_proto::BackendNodeConfig {
                    node_key: CompactString::from(node_key),
                    node_type: scheduler_proto::NodeType::ClaudeVm,
                    node_id: CompactString::const_new("vm-test"),
                    provider: scheduler_proto::Provider::Anthropic,
                    protocol: None,
                    owner_id: None,
                    plan_tier: None,
                    weight_tier_mode: scheduler_proto::WeightTierMode::Manual,
                    weight_tier: 8,
                    auto_weight_tier: None,
                    sub_weight: 10,
                    supported_models: vec![],
                    capacity: scheduler_proto::NodeCapacityConfig {
                        max_concurrency: 2,
                        ..Default::default()
                    },
                    enabled: true,
                    temp_unschedulable_until_ms: None,
                    temp_unschedulable_reason: None,
                    quota_override: None,
                    model_allowlist: vec![],
                    active_hours_window: None,
                    account_session_key: Some(CompactString::from(account)),
                    has_spendable_credits: None,
                    codex_credits_expires_at_ms: None,
                    codex_credits_balance: None,
                    codex_trust_theta: None,
                    codex_plan_kappa: None,
                }],
                pools: vec![scheduler_proto::PoolConfig {
                    id: CompactString::const_new("__virtual_claude__"),
                    members: vec![scheduler_proto::PoolMemberConfig {
                        node_key: CompactString::from(node_key),
                        node_type: scheduler_proto::NodeType::ClaudeVm,
                        node_id: CompactString::const_new("vm-test"),
                        enabled: true,
                        member_role: scheduler_proto::MemberRole::Active,
                        weight_tier_override: None,
                        sub_weight_override: None,
                        prompt_mask_override: None,
                        member_order: 1,
                    }],
                    ..Default::default()
                }],
                ..Default::default()
            },
            active_sticky_bindings: vec![],
            active_penalties: vec![],
            initial_telemetry: vec![],
            sticky_reset_watermarks: vec![],
            ..Default::default()
        });
        engine
    }

    /// The ingest-side bridge is real glue: a persisted rejected probe row must reach the
    /// engine as a `DataPlane` batch, install the 100% reading on the node keyed by the
    /// row's `vm_id` binding (not the account UUID), and stay out of the passive sample
    /// cache (a probe sample would merge back into `unified.headers` and suppress the
    /// probe itself on every later round).
    #[test]
    fn push_official_quota_admission_installs_blocked_reading() {
        let node_key = "claude_vm:vm-test";
        let engine = boot_engine_with_node(node_key, "acct-push");
        let future_reset_ms = engine.now_ms() + 3_600_000;
        let reset_iso = vm2_sched_helpers::dataplane::window::iso(future_reset_ms as f64);
        let unified = json!({
            "official": { "5h": { "utilization": 1.0, "reset": reset_iso, "status": "rejected" } },
            "quota_observed_at": { "official": { "5h": reset_iso } },
        });
        // Row keyed by the account UUID, carrying the slot binding: production shape.
        let account = json!({
            "id": "acc-uuid-1",
            "vm_id": "vm-test",
            "unified": unified,
        });
        let account = account.as_object().cloned().unwrap();
        push_official_quota_admission(&engine, Some(&account));
        let live = engine.live_snapshot();
        let node = live
            .nodes
            .iter()
            .find(|n| n.node_key.as_str() == node_key)
            .expect("node present");
        assert_eq!(
            node.quota_util_5h_pct, 100.0,
            "blocked official probe must install the 100% reading"
        );
        assert!(
            engine
                .node_quota_samples(node_key, "acct-push")
                .iter()
                .all(Option::is_none),
            "official probe must not enter the passive quota sample cache"
        );
    }

    /// An account keyed by the slot id itself (no `account_uuid`, `vm_id: null`) still
    /// reaches its node.
    #[test]
    fn push_official_quota_admission_falls_back_to_slot_keyed_account_id() {
        let node_key = "claude_vm:vm-test";
        let engine = boot_engine_with_node(node_key, "vm-test");
        let future_reset_ms = engine.now_ms() + 3_600_000;
        let reset_iso = vm2_sched_helpers::dataplane::window::iso(future_reset_ms as f64);
        let account = json!({
            "account_id": "vm-test",
            "vm_id": null,
            "unified": {
                "official": { "5h": { "utilization": 1.0, "reset": reset_iso, "status": "rejected" } },
                "quota_observed_at": { "official": { "5h": reset_iso } },
            },
        });
        let account = account.as_object().cloned().unwrap();
        push_official_quota_admission(&engine, Some(&account));
        let live = engine.live_snapshot();
        let node = live
            .nodes
            .iter()
            .find(|n| n.node_key.as_str() == node_key)
            .expect("node present");
        assert_eq!(node.quota_util_5h_pct, 100.0);
    }

    /// An account whose bound VM is not configured yields no telemetry and must not panic.
    #[test]
    fn push_official_quota_admission_skips_unconfigured_node() {
        let engine = SchedulerEngine::new(scheduler_core::EngineOptions::default());
        let future_reset_ms = engine.now_ms() + 3_600_000;
        let reset_iso = vm2_sched_helpers::dataplane::window::iso(future_reset_ms as f64);
        let account = json!({
            "vm_id": "vm-ghost",
            "unified": {
                "official": { "5h": { "utilization": 1.0, "reset": reset_iso, "status": "rejected" } },
                "quota_observed_at": { "official": { "5h": reset_iso } },
            },
        });
        let account = account.as_object().cloned().unwrap();
        push_official_quota_admission(&engine, Some(&account));
        assert!(engine.live_snapshot().nodes.is_empty());
    }
}
