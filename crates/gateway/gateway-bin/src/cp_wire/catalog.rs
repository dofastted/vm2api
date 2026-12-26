//! Model policy store (`PolicyStore` + `GptPolicyCache`), synchronous PG settings persistence,
//! kernel config sync (`syncClaudeKernelConfigs`), and live upstream `CatalogSyncs` for Claude
//! (`POST /api/panel/model-policy/sync-worker`) and Gemini (`POST /api/panel/model-policy/sync-gemini`).
//!
//! Ported from vm2d `wire/catalog.rs` and extended to:
//! - await real PostgreSQL writes in `PgPolicySettings::set` (no fire-and-forget);
//! - preserve `Platform::OpenAi` via PR #4294's `GptPolicyCache`;
//! - wire real `GatewayCatalogSyncs` so Claude and Gemini sync buttons never report
//!   `catalog_sync_unwired`.

use crate::cp_routes::codex_cred_runtime::GptPolicyCache;
use crate::cp_wire::refresh_record::oauth_slot_ref;
use crate::cp_wire::slots::SlotPlane;
use async_trait::async_trait;
use gateway_upstream::pricing::{PriceCatalog as GatewayPriceCatalog, PricingPlatform};
use serde_json::{Map, Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, OnceLock};
use std::time::Duration;
use vm2_catalog::{PolicySettings, PolicyStore, Which};
use vm2_gemini_admin::host_api::HostApi;
use vm2_panel::p10::{ModelCatalog, Platform, PriceCatalog as PanelPriceCatalog};

/// `admin/catalog-monitor.mjs` `CATALOG_SYNC_KEY`.
pub const CATALOG_SYNC_KEY: &str = "model_catalog_sync";
/// The settings rows the store owns.
pub const KEYS: [&str; 3] = [
    vm2_catalog::claude::SETTINGS_KEY,
    vm2_catalog::gemini::SETTINGS_KEY,
    CATALOG_SYNC_KEY,
];

const CLAUDE_ACCOUNTS_PER_SYNC: usize = 3;
const GEMINI_SLOTS_PER_SYNC: usize = 2;

/// `new Date().toISOString()`.
fn now_iso() -> String {
    vm2_store::jscompat_local::iso_from_ms(vm2_jscompat::time::now_millis() as i64)
}

/// Settings rows loaded once from PG and written synchronously via `store.settings().set`
/// (with `GatewayCache` invalidation so every reader sees the persisted update immediately).
pub struct PgPolicySettings {
    rows: parking_lot::Mutex<Map<String, Value>>,
    store: vm2_store::Store,
    gateway_store: Arc<gateway_store::GatewayStore>,
    handle: tokio::runtime::Handle,
}

impl PgPolicySettings {
    pub async fn load(
        store: &vm2_store::Store,
        gateway_store: Arc<gateway_store::GatewayStore>,
    ) -> Arc<Self> {
        let repo = store.settings();
        let mut rows = Map::new();
        for k in KEYS {
            match repo.get(k).await {
                Ok(Some(v)) => {
                    rows.insert(k.to_owned(), v);
                }
                Ok(None) => {}
                Err(e) => {
                    tracing::warn!(key = k, error = %e, "[model-policy] settings read failed");
                }
            }
        }
        Arc::new(Self {
            rows: parking_lot::Mutex::new(rows),
            store: store.clone(),
            gateway_store,
            handle: tokio::runtime::Handle::current(),
        })
    }
}

impl PolicySettings for PgPolicySettings {
    fn get(&self, key: &str) -> Option<Value> {
        self.rows.lock().get(key).cloned()
    }

    fn set(&self, key: &str, value: &Value) -> Result<(), String> {
        self.rows.lock().insert(key.to_owned(), value.clone());
        let st = self.store.clone();
        let gw = Arc::clone(&self.gateway_store);
        let k = key.to_owned();
        let v = value.clone();
        let h = self.handle.clone();
        let res = if h.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread {
            tokio::task::block_in_place(move || {
                h.block_on(async move {
                    let r = st
                        .settings()
                        .set(&k, &v)
                        .await
                        .map(|_| ())
                        .map_err(|e| e.to_string());
                    if r.is_ok() {
                        let prefixes = vm2_store::cache::table_prefixes(&["settings"]);
                        let _ = gw
                            .cache
                            .invalidate_prefixes_async(&prefixes, Some("model_policy_set"))
                            .await;
                        gw.cache.publish_invalidation(&prefixes, Some(&gw.db)).await;
                    }
                    r
                })
            })
        } else {
            return Err("settings persistence requires multi-thread tokio runtime".to_owned());
        };
        if let Err(ref e) = res {
            tracing::warn!(key = %key, error = %e, "[model-policy] persist failed");
        }
        res
    }
}

/// Load the store from PostgreSQL (before panel build).
pub async fn load(
    store: &vm2_store::Store,
    gateway_store: Arc<gateway_store::GatewayStore>,
) -> Arc<PolicyStore> {
    let settings = PgPolicySettings::load(store, gateway_store).await;
    Arc::new(PolicyStore::load(settings, Arc::new(now_iso)))
}

/// Push every change to `HostPlane.model_policy_models` so kernel.json `model_effort` stays
/// synced immediately on every policy mutation.
pub fn attach(models: &Arc<PolicyStore>, host: &Arc<crate::cp_wire::host::HostPlane>) {
    *host.model_policy_models.write() = models.claude_doc().get("models").cloned();
    let host = Arc::downgrade(host);
    models.on_change(move |which, s| {
        if matches!(which, Which::Claude) {
            if let Some(h) = host.upgrade() {
                *h.model_policy_models.write() = s.claude_doc().get("models").cloned();
            }
        }
    });
}

/// `syncClaudeKernelConfigs(projectRoot, routing)`.
pub type KernelSync = Arc<dyn Fn() + Send + Sync>;

/// Rewrite `kernel.json` for every non-Codex Claude slot record after a Claude policy save/reset.
pub fn kernel_sync(
    vm_store: Arc<vm2_slot::vm_file::VmStore>,
    exec: Arc<vm2_hostports::execution::ExecDeps>,
) -> KernelSync {
    Arc::new(move || {
        let ops = vm2_hostports::execution::HostInstallOps {
            deps: exec.clone(),
            bind: false,
        };
        for (_, rec) in vm2_slot::vm_file::scan_vm_records(&vm_store.vms_dir()).0 {
            let js = vm2_slot::jscompat_local::json::JsValue::Object(rec);
            if vm2_slot::kind::is_codex_vm(&js) {
                continue;
            }
            let vm = vm2_slot::json_bridge::to_serde(&js);
            if let Err(e) = vm2_kernelops::install::InstallOps::write_kernel_config(&ops, &vm) {
                tracing::error!(
                    target: "gateway_bin::catalog",
                    "{}",
                    json!({ "event": "kernel_persona_sync_failed", "vm_id": vm.get("id"), "error": e })
                );
            }
        }
    })
}

/// The upstream catalogue syncs behind the panel buttons (`sync-worker` / `sync-gemini`).
#[async_trait]
pub trait CatalogSyncs: Send + Sync {
    /// `syncClaudeCatalog({ projectRoot })` → `{ at, status, added, error }`.
    async fn sync_claude(&self) -> Value;
    /// `syncGeminiCatalog({ ..., refreshModelsDev: true })` → `{ ok, error?, synced, added, sources }`.
    async fn sync_gemini(&self) -> Value;
}

/// `readCatalogSync()`.
pub fn read_catalog_sync(settings: &dyn PolicySettings) -> Value {
    let mut out = json!({ "claude": null, "codex": null, "gemini": null });
    if let Some(Value::Object(m)) = settings.get(CATALOG_SYNC_KEY) {
        for (k, v) in m {
            out[k] = v;
        }
    }
    out
}

/// `writeCatalogSync(platform, status)` → status.
pub fn write_catalog_sync(settings: &dyn PolicySettings, platform: &str, status: Value) -> Value {
    let mut cur = read_catalog_sync(settings);
    cur[platform] = status.clone();
    let _ = settings.set(CATALOG_SYNC_KEY, &cur);
    status
}

/// `syncStatus(status, { added, error })`.
pub fn sync_status(status: &str, added: &[String], error: Option<&str>) -> Value {
    json!({ "at": now_iso(), "status": status, "added": added, "error": error })
}

// --------------------------------------------------------------------------- live upstream syncs

/// Live `CatalogSyncs` implementation for Claude (`POST /api/panel/model-policy/sync-worker`)
/// and Gemini (`POST /api/panel/model-policy/sync-gemini`), ported from
/// `src/lib/admin/catalog-monitor.mjs`.
pub struct GatewayCatalogSyncs {
    pub policy_store: Arc<PolicyStore>,
    pub slots: Arc<SlotPlane>,
    pub store: vm2_store::Store,
    pub price_catalog: Arc<GatewayPriceCatalog>,
    pub panel_prices: Arc<dyn PanelPriceCatalog>,
    pub gemini_host: Arc<OnceLock<Arc<dyn HostApi>>>,
    pub kernel_sync: KernelSync,
    pub on_change: Arc<dyn Fn(&str) + Send + Sync>,
    pub http_client: reqwest::Client,
}

#[derive(Clone, Default)]
struct DiscoveredGemini {
    id: String,
    display_name: String,
    context: Option<u64>,
    supported_efforts: Vec<String>,
    default_enabled: bool,
}

fn models_dev_lookup(
    catalog: &GatewayPriceCatalog,
    provider: &str,
    model_id: &str,
) -> Option<(Option<String>, Option<u64>)> {
    let plat = PricingPlatform::from_key(provider)?;
    let snap = catalog.snapshot();
    let raw = snap.models_dev_raw.as_ref()?;
    let parsed = gateway_upstream::pricing::parse_models_dev_json(raw);
    let stripped = vm2_catalog::gemini_policy::model_ids::strip_antigravity_prefix(model_id);
    for cand in gateway_upstream::pricing::catalog_id_candidates(stripped, Some(plat)) {
        if let Some(row) = parsed.get(plat, &cand) {
            return Some((row.name.clone(), row.context));
        }
    }
    None
}

fn models_dev_provider_for_policy_id(id: &str) -> &'static str {
    let core = vm2_catalog::gemini_policy::model_ids::strip_antigravity_prefix(id.trim())
        .to_ascii_lowercase();
    if core.starts_with("claude-") {
        "anthropic"
    } else if core.starts_with("gpt-")
        || core.starts_with("chatgpt-")
        || core.starts_with("codex-")
        || (core.starts_with('o')
            && core
                .as_bytes()
                .get(1)
                .is_some_and(|b| (b'1'..=b'9').contains(b))
            && (core.len() == 2 || core.as_bytes().get(2) == Some(&b'-')))
    {
        "openai"
    } else {
        "google"
    }
}

fn merge_discovered_gemini(
    out: &mut BTreeMap<String, DiscoveredGemini>,
    catalog: &GatewayPriceCatalog,
    id: &str,
    display_name: &str,
    context: Option<u64>,
    supported_efforts: &[String],
    default_enabled: bool,
) {
    let key = id.to_ascii_lowercase();
    let provider = models_dev_provider_for_policy_id(id);
    let meta = models_dev_lookup(catalog, provider, id);
    let existing = out.get(&key);
    let mut combined_efforts: Vec<String> = existing
        .map(|e| e.supported_efforts.clone())
        .unwrap_or_default();
    combined_efforts.extend(supported_efforts.iter().cloned());
    let sorted: Vec<String> =
        vm2_catalog::gemini_policy::model_ids::sort_efforts(&combined_efforts)
            .into_iter()
            .map(str::to_owned)
            .collect();
    let merged_name = existing
        .map(|e| e.display_name.as_str())
        .filter(|s| !s.is_empty())
        .or_else(|| (!display_name.is_empty()).then_some(display_name))
        .or_else(|| meta.as_ref().and_then(|(n, _)| n.as_deref()))
        .unwrap_or("")
        .to_owned();
    let merged_ctx = existing
        .and_then(|e| e.context)
        .or(context)
        .or_else(|| meta.and_then(|(_, c)| c));
    let merged_id = existing
        .map(|e| e.id.clone())
        .unwrap_or_else(|| id.to_owned());
    let merged_enabled = existing.is_some_and(|e| e.default_enabled) || default_enabled;
    out.insert(
        key,
        DiscoveredGemini {
            id: merged_id,
            display_name: merged_name,
            context: merged_ctx,
            supported_efforts: sorted,
            default_enabled: merged_enabled,
        },
    );
}

fn collect_gemini_slot_models(
    env: &Value,
    catalog: &GatewayPriceCatalog,
    out: &mut BTreeMap<String, DiscoveredGemini>,
) {
    let Some(obj) = env.as_object() else {
        return;
    };
    let idx = vm2_catalog::gemini_policy::catalog::index_account_model_catalog(obj.get("account"));
    let raw_models: Vec<String> = obj
        .get("models")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|v| {
                    v.as_str()
                        .or_else(|| v.get("id").and_then(Value::as_str))
                        .or_else(|| v.get("name").and_then(Value::as_str))
                        .map(str::to_owned)
                })
                .collect()
        })
        .unwrap_or_default();
    let collapsed =
        vm2_catalog::gemini_policy::catalog::collapse_antigravity_models(&raw_models, &idx);
    let default_enabled = obj.get("auth_method").and_then(Value::as_str) != Some("api_key");
    for item in collapsed {
        if vm2_catalog::gemini_policy::model_ids::is_blocked_upstream_gemini_model(&item.public_id)
            || !vm2_catalog::gemini::is_syncable(&item.public_id)
        {
            continue;
        }
        merge_discovered_gemini(
            out,
            catalog,
            &item.public_id,
            "",
            None,
            &item.supported_efforts,
            default_enabled,
        );
    }
}

fn has_claude_credential(vm: &Value) -> bool {
    let Some(claude) = vm.get("claude").and_then(Value::as_object) else {
        return false;
    };
    let non_empty = |k: &str| {
        claude
            .get(k)
            .and_then(Value::as_str)
            .is_some_and(|s| !s.trim().is_empty())
    };
    non_empty("access_token")
        || non_empty("refresh_token")
        || claude.get("has_access") == Some(&Value::Bool(true))
        || claude.get("has_refresh") == Some(&Value::Bool(true))
}

impl GatewayCatalogSyncs {
    async fn resolve_gemini_proxy_url(&self, proxy_id: &str) -> Option<String> {
        let ctl = self.slots.proxies.ctl.lock().await;
        let ipv6 = ctl.pool.config.get("ipv6_enabled")
            == Some(&vm2_slot::jscompat_local::json::JsValue::Bool(true));
        let row = ctl.pool.rows().iter().find(|r| {
            r.get("id")
                .map(vm2_slot::jscompat_local::json::JsValue::to_js_string)
                .as_deref()
                == Some(proxy_id)
        })?;
        let rv = vm2_slot::jscompat_local::json::JsValue::Object(row.clone());
        if vm2_slot::naming::is_local_egress_proxy(Some(&rv)) {
            return Some(String::new());
        }
        let with_auth = vm2_slot::exit_control::with_auth(row);
        let av = vm2_slot::jscompat_local::json::JsValue::Object(with_auth);
        vm2_slot::socks::bound_proxy_url(Some(&av), ipv6)
            .ok()
            .filter(|s| !s.is_empty())
    }

    async fn fetch_gemini_endpoint_models(
        &self,
        ep: &vm2_store::repos::api_endpoints::ApiEndpointRecord,
    ) -> Result<Vec<Value>, String> {
        let active_key = ep
            .api_key_entries
            .iter()
            .find(|k| !k.disabled && !k.api_key.trim().is_empty())
            .ok_or_else(|| "no_active_key".to_owned())?;
        let base = ep.base_url.trim().trim_end_matches('/');
        if base.is_empty() {
            return Err("empty_base_url".to_owned());
        }
        let url = if base.ends_with("/v1beta") {
            format!("{base}/models")
        } else {
            format!("{base}/v1beta/models")
        };
        let client = if !active_key.proxy_url.trim().is_empty() {
            let px = active_key.proxy_url.trim();
            let normalized = if let Some(rest) = px.strip_prefix("socks5://") {
                format!("socks5h://{rest}")
            } else {
                px.to_owned()
            };
            reqwest::Client::builder()
                .timeout(Duration::from_secs(15))
                .proxy(reqwest::Proxy::all(&normalized).map_err(|e| e.to_string())?)
                .build()
                .map_err(|e| e.to_string())?
        } else {
            self.http_client.clone()
        };
        let mut req = client
            .get(&url)
            .header("x-goog-api-key", active_key.api_key.trim());
        for (k, v) in &ep.headers {
            if let Some(val) = v.as_str() {
                if !k.eq_ignore_ascii_case("authorization")
                    && !k.eq_ignore_ascii_case("x-goog-api-key")
                {
                    req = req.header(k.as_str(), val);
                }
            }
        }
        let resp = req.send().await.map_err(|e| e.to_string())?;
        if !resp.status().is_success() {
            return Err(format!("http_{}", resp.status().as_u16()));
        }
        let body: Value = resp.json().await.map_err(|e| e.to_string())?;
        let models = body
            .get("models")
            .or_else(|| body.get("data"))
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        Ok(models)
    }
}

#[async_trait]
impl CatalogSyncs for GatewayCatalogSyncs {
    async fn sync_claude(&self) -> Value {
        let mut targets: Vec<Value> = Vec::new();
        for (_, rec) in vm2_slot::vm_file::scan_vm_records(&self.slots.vm_store.vms_dir()).0 {
            let js = vm2_slot::jscompat_local::json::JsValue::Object(rec);
            if vm2_slot::kind::is_codex_vm(&js) {
                continue;
            }
            let vm = vm2_slot::json_bridge::to_serde(&js);
            let st = vm
                .get("status")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim()
                .to_ascii_lowercase();
            if matches!(st.as_str(), "stopped" | "dead" | "error" | "disabled") {
                continue;
            }
            if !has_claude_credential(&vm) {
                continue;
            }
            if oauth_slot_ref(&self.slots.project_root, &vm).is_none() {
                continue;
            }
            targets.push(vm);
        }
        if targets.is_empty() {
            return write_catalog_sync(
                self.policy_store.settings().as_ref(),
                "claude",
                sync_status("skipped", &[], Some("no_claude_slot")),
            );
        }
        let mut ids: BTreeSet<String> = BTreeSet::new();
        let mut successes = 0usize;
        let mut last_error: Option<String> = None;
        for vm in &targets {
            if successes >= CLAUDE_ACCOUNTS_PER_SYNC {
                break;
            }
            let Some(slot) = oauth_slot_ref(&self.slots.project_root, vm) else {
                continue;
            };
            let res = self
                .slots
                .refresh
                .run_oauth_op(
                    &slot,
                    vm2_oauth::worker::WorkerOp::Models,
                    &vm2_oauth::worker::WorkerCall {
                        timeout_ms: Some(30_000),
                        ..Default::default()
                    },
                    true,
                )
                .await;
            let ok = res.get("ok") == Some(&Value::Bool(true));
            let list = res.pointer("/body/data").and_then(Value::as_array);
            if !ok || list.is_none() {
                let code = res
                    .pointer("/body/error/code")
                    .and_then(Value::as_str)
                    .map(str::to_owned)
                    .unwrap_or_else(|| {
                        format!(
                            "http_{}",
                            res.get("status").and_then(Value::as_u64).unwrap_or(0)
                        )
                    });
                last_error = Some(code);
                continue;
            }
            successes += 1;
            for row in list.unwrap_or(&Vec::new()) {
                if let Some(id) = row
                    .get("id")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                {
                    ids.insert(id.to_owned());
                }
            }
        }
        if successes == 0 {
            return write_catalog_sync(
                self.policy_store.settings().as_ref(),
                "claude",
                sync_status(
                    "error",
                    &[],
                    Some(last_error.as_deref().unwrap_or("models_failed")),
                ),
            );
        }
        let id_vec: Vec<String> = ids.into_iter().collect();
        let catalog = Arc::clone(&self.price_catalog);
        let added = self.policy_store.sync_claude_ids(&id_vec, &|id| {
            models_dev_lookup(&catalog, "anthropic", id).and_then(|(name, _)| name)
        });
        self.policy_store.seed_catalog();
        (self.kernel_sync)();
        (self.on_change)("claude_catalog_sync");
        write_catalog_sync(
            self.policy_store.settings().as_ref(),
            "claude",
            sync_status("ok", &added, None),
        )
    }

    async fn sync_gemini(&self) -> Value {
        let mut discovered: BTreeMap<String, DiscoveredGemini> = BTreeMap::new();
        let mut sources: Vec<String> = Vec::new();
        let mut last_error: Option<String> = None;

        // 1. Live authorized Gemini slots via HostApi `list` / `models`.
        if let Some(host) = self.gemini_host.get().cloned() {
            match host.call("list", json!({})).await {
                Ok(view) => {
                    let envs = view
                        .get("environments")
                        .and_then(Value::as_array)
                        .cloned()
                        .unwrap_or_default();
                    let mut live_fetched = 0usize;
                    let before = discovered.len();
                    for env in &envs {
                        if env.get("auth_state").and_then(Value::as_str) != Some("authorized")
                            || env.get("auth_method").and_then(Value::as_str) == Some("api_key")
                            || env.get("oauth_imported") == Some(&Value::Bool(true))
                        {
                            continue;
                        }
                        if env.get("models_discovered") == Some(&Value::Bool(true))
                            && env
                                .get("models")
                                .and_then(Value::as_array)
                                .is_some_and(|a| !a.is_empty())
                        {
                            collect_gemini_slot_models(env, &self.price_catalog, &mut discovered);
                        }
                        if live_fetched >= GEMINI_SLOTS_PER_SYNC {
                            continue;
                        }
                        let env_id = env.get("id").and_then(Value::as_str).unwrap_or("");
                        let proxy_id = env.get("proxy_id").and_then(Value::as_str).unwrap_or("");
                        if env_id.is_empty() || proxy_id.is_empty() {
                            continue;
                        }
                        let Some(proxy_url) = self.resolve_gemini_proxy_url(proxy_id).await else {
                            continue;
                        };
                        match host
                            .call(
                                "models",
                                json!({
                                    "id": env_id,
                                    "proxy_id": proxy_id,
                                    "proxy_url": proxy_url,
                                }),
                            )
                            .await
                        {
                            Ok(refreshed) => {
                                collect_gemini_slot_models(
                                    &refreshed,
                                    &self.price_catalog,
                                    &mut discovered,
                                );
                                live_fetched += 1;
                            }
                            Err(e) => {
                                last_error = Some(e.code().to_owned());
                            }
                        }
                    }
                    if discovered.len() > before {
                        sources.push("gemini_slot".to_owned());
                    }
                }
                Err(e) => {
                    last_error = Some(e.code().to_owned());
                }
            }
        }

        // 2. Enabled Gemini API endpoints via `/v1beta/models`.
        if let Ok(endpoints) = self.store.api_endpoints().list_hydrated().await {
            let mut api_hit = false;
            for ep in endpoints
                .iter()
                .filter(|ep| {
                    !ep.disabled
                        && (ep.protocol.eq_ignore_ascii_case("gemini")
                            || ep.kind.eq_ignore_ascii_case("gemini"))
                })
                .take(2)
            {
                match self.fetch_gemini_endpoint_models(ep).await {
                    Ok(models) => {
                        for row in &models {
                            let raw_id = row
                                .as_str()
                                .or_else(|| row.get("id").and_then(Value::as_str))
                                .or_else(|| row.get("name").and_then(Value::as_str))
                                .unwrap_or("")
                                .trim();
                            if raw_id.is_empty()
                                || vm2_catalog::gemini_policy::model_ids::is_blocked_upstream_gemini_model(raw_id)
                            {
                                continue;
                            }
                            let stripped = raw_id
                                .strip_prefix("models/")
                                .or_else(|| raw_id.strip_prefix("MODELS/"))
                                .unwrap_or(raw_id)
                                .trim();
                            let (id, is_tiered, effort) =
                                if vm2_catalog::gemini_policy::model_ids::is_google_gemini_base(
                                    stripped,
                                ) {
                                    let abs = vm2_catalog::gemini_policy::model_ids::abstract_google_model_id(stripped);
                                    (abs.base_id, abs.is_tiered, abs.effort)
                                } else {
                                    (stripped.to_owned(), false, "")
                                };
                            if vm2_catalog::gemini_policy::model_ids::is_blocked_upstream_gemini_model(&id)
                                || !vm2_catalog::gemini::is_syncable(&id)
                            {
                                continue;
                            }
                            let dn = if !is_tiered {
                                row.get("displayName")
                                    .or_else(|| row.get("display_name"))
                                    .and_then(Value::as_str)
                                    .unwrap_or("")
                            } else {
                                ""
                            };
                            let efforts: Vec<String> = if effort.is_empty() {
                                Vec::new()
                            } else {
                                vec![effort.to_owned()]
                            };
                            merge_discovered_gemini(
                                &mut discovered,
                                &self.price_catalog,
                                &id,
                                dn,
                                None,
                                &efforts,
                                false,
                            );
                        }
                        if !models.is_empty() {
                            api_hit = true;
                        }
                    }
                    Err(e) => {
                        last_error = Some(e);
                    }
                }
            }
            if api_hit {
                sources.push("gemini_api".to_owned());
            }
        }

        // 3. `models.dev` google provider snapshot (refresh via PanelPriceCatalog).
        let read_md_google =
            |cat: &GatewayPriceCatalog| -> Vec<(String, Option<String>, Option<u64>)> {
                let snap = cat.snapshot();
                let Some(raw) = snap.models_dev_raw.as_ref() else {
                    return Vec::new();
                };
                let parsed = gateway_upstream::pricing::parse_models_dev_json(raw);
                parsed.by_platform[2]
                    .iter()
                    .map(|(id, row)| (id.clone(), row.name.clone(), row.context))
                    .collect()
            };
        let mut md_google = read_md_google(&self.price_catalog);
        if md_google.is_empty() {
            let md_res = self.panel_prices.sync_models_dev().await;
            if let Some(err) = md_res.get("error").and_then(Value::as_str) {
                last_error = Some(err.to_owned());
            }
            md_google = read_md_google(&self.price_catalog);
        } else {
            // Refresh models.dev when requested by panel button (`refreshModelsDev: true`).
            let md_res = self.panel_prices.sync_models_dev().await;
            if let Some(err) = md_res.get("error").and_then(Value::as_str) {
                if last_error.is_none() {
                    last_error = Some(err.to_owned());
                }
            } else {
                md_google = read_md_google(&self.price_catalog);
            }
        }
        if !md_google.is_empty() {
            for (raw_id, dn, ctx) in md_google {
                if raw_id.is_empty()
                    || vm2_catalog::gemini_policy::model_ids::is_blocked_upstream_gemini_model(
                        &raw_id,
                    )
                {
                    continue;
                }
                let (id, is_tiered, effort) =
                    if vm2_catalog::gemini_policy::model_ids::is_google_gemini_base(&raw_id) {
                        let abs = vm2_catalog::gemini_policy::model_ids::abstract_google_model_id(
                            &raw_id,
                        );
                        (abs.base_id, abs.is_tiered, abs.effort)
                    } else {
                        (raw_id, false, "")
                    };
                if vm2_catalog::gemini_policy::model_ids::is_blocked_upstream_gemini_model(&id)
                    || !vm2_catalog::gemini::is_syncable(&id)
                {
                    continue;
                }
                let name = if !is_tiered {
                    dn.as_deref().unwrap_or("")
                } else {
                    ""
                };
                let efforts: Vec<String> = if effort.is_empty() {
                    Vec::new()
                } else {
                    vec![effort.to_owned()]
                };
                merge_discovered_gemini(
                    &mut discovered,
                    &self.price_catalog,
                    &id,
                    name,
                    ctx,
                    &efforts,
                    false,
                );
            }
            sources.push("models.dev".to_owned());
        }

        if discovered.is_empty() {
            let err_code = last_error.as_deref().unwrap_or("no_google_models");
            let st_kind = if last_error.is_some() {
                "error"
            } else {
                "skipped"
            };
            let status = write_catalog_sync(
                self.policy_store.settings().as_ref(),
                "gemini",
                sync_status(st_kind, &[], Some(err_code)),
            );
            return json!({
                "ok": false,
                "error": err_code,
                "synced": 0,
                "added": [],
                "sources": sources,
                "status": status,
            });
        }

        let items: Vec<Value> = discovered
            .values()
            .map(|e| {
                json!({
                    "id": e.id,
                    "display_name": e.display_name,
                    "context": e.context,
                    "supported_efforts": e.supported_efforts,
                    "default_enabled": e.default_enabled,
                })
            })
            .collect();
        let catalog = Arc::clone(&self.price_catalog);
        let source_label = sources.join("+");
        let sync_res = self.policy_store.sync_gemini_ids(
            &items,
            &|id| {
                let prov = models_dev_provider_for_policy_id(id);
                models_dev_lookup(&catalog, prov, id).and_then(|(n, _)| n)
            },
            &|id| {
                let prov = models_dev_provider_for_policy_id(id);
                models_dev_lookup(&catalog, prov, id).and_then(|(_, c)| c.map(|v| v as f64))
            },
            &source_label,
        );
        let added: Vec<String> = sync_res
            .get("added")
            .and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .filter_map(Value::as_str)
                    .map(str::to_owned)
                    .collect()
            })
            .unwrap_or_default();
        let synced = sync_res
            .get("synced")
            .and_then(Value::as_u64)
            .unwrap_or(items.len() as u64);
        let status = write_catalog_sync(
            self.policy_store.settings().as_ref(),
            "gemini",
            sync_status("ok", &added, None),
        );
        (self.on_change)("gemini_catalog_sync");
        json!({
            "ok": true,
            "synced": synced,
            "added": added,
            "sources": sources,
            "status": status,
        })
    }
}

/// The panel's P10 `ModelCatalog` over `PolicyStore` (Anthropic + Google) + `GptPolicyCache`
/// (OpenAI/Codex) + live `CatalogSyncs`.
pub struct PanelModelCatalog {
    pub store: Arc<PolicyStore>,
    pub gpt_policy: Arc<GptPolicyCache>,
    pub routing: Option<Arc<dyn Fn() -> Value + Send + Sync>>,
    pub kernel_sync: Option<KernelSync>,
    pub syncs: Option<Arc<dyn CatalogSyncs>>,
    pub on_change: Option<crate::cp_wire::slots::ResyncCallback>,
    pub engine: Arc<scheduler_core::SchedulerEngine>,
    pub fleet: Arc<gateway_store::GatewayStore>,
}

impl PanelModelCatalog {
    /// The Google policy over what the accounts were probed to offer, as `GET /v1/models` lists it.
    fn probed_gemini(&self) -> Option<vm2_catalog::gemini::ProbedCatalog> {
        crate::p2_routes::probed_gemini_accounts(
            &self.engine,
            self.fleet.runtime_view.as_ref(),
            &self.store.gemini_doc(),
            self.engine.config_snapshot().raw.nodes.iter(),
        )
        .map(|probed| probed.catalog)
    }
}

// Apply the same constraints as a save. A raw seed can contain legacy actions
// that normalize back to passthrough, leaving a perpetual diff in the editor.
fn editable_claude_presets() -> Value {
    vm2_catalog::claude::normalize(&json!({}), "")["models"].take()
}

#[async_trait]
impl ModelCatalog for PanelModelCatalog {
    fn claude_presets(&self) -> Value {
        editable_claude_presets()
    }

    fn policy(&self, platform: Platform) -> Value {
        match platform {
            Platform::Anthropic => (*self.store.claude_doc()).clone(),
            // Discovered models get an editable row here; saving the editor keeps it.
            Platform::Google => self
                .probed_gemini()
                .map_or_else(|| (*self.store.gemini_doc()).clone(), |c| c.policy),
            Platform::OpenAi => self.gpt_policy.policy(),
        }
    }

    fn save_policy(&self, platform: Platform, next: &Value) -> Value {
        let out = match platform {
            Platform::Anthropic => self.store.save_claude(next),
            Platform::Google => {
                self.store.save_gemini(next);
                self.policy(platform)
            }
            Platform::OpenAi => self.gpt_policy.save_policy(next),
        };
        if let Some(ref cb) = self.on_change {
            cb("panel_model_policy_save");
        }
        out
    }

    fn reset_policy(&self, platform: Platform) -> Value {
        let out = match platform {
            Platform::Anthropic => self.store.reset_claude(),
            Platform::Google => {
                self.store.reset_gemini();
                self.policy(platform)
            }
            Platform::OpenAi => self.gpt_policy.reset_policy(),
        };
        if let Some(ref cb) = self.on_change {
            cb("panel_model_policy_reset");
        }
        out
    }

    fn policy_models(&self, platform: Platform) -> Value {
        match platform {
            Platform::Anthropic => self.store.claude_models(),
            Platform::Google => self
                .probed_gemini()
                .map_or_else(|| self.store.gemini_models(), |c| c.list_models()),
            Platform::OpenAi => self.gpt_policy.models(),
        }
    }

    fn available_models(&self, platform: Platform) -> Option<Vec<String>> {
        if platform != Platform::Google {
            return None;
        }
        let ids: std::collections::BTreeSet<String> = self
            .probed_gemini()?
            .accounts
            .into_iter()
            .flatten()
            .collect();
        Some(ids.into_iter().collect())
    }

    fn image_tools(&self) -> Value {
        self.gpt_policy.image_tools()
    }

    fn official_models(&self) -> Value {
        self.store.official_models()
    }

    fn after_claude_policy_change(&self) {
        self.store.seed_catalog();
        if let Some(ref k) = self.kernel_sync {
            k();
        }
        if let Some(ref cb) = self.on_change {
            cb("claude_policy_changed");
        }
    }

    fn policy_catalog_ids(&self) -> Vec<String> {
        let mut ids = self.store.claude_catalog_ids();
        let gemini = vm2_catalog::gemini::catalog_ids(&self.policy(Platform::Google), false);
        for g in gemini {
            if !ids.contains(&g) {
                ids.push(g);
            }
        }
        for c in self.gpt_policy.catalog_ids() {
            if !ids.contains(&c) {
                ids.push(c);
            }
        }
        ids
    }

    fn catalog_sync(&self) -> Value {
        read_catalog_sync(self.store.settings().as_ref())
    }

    async fn sync_claude(&self) -> Value {
        match &self.syncs {
            Some(s) => s.sync_claude().await,
            None => write_catalog_sync(
                self.store.settings().as_ref(),
                "claude",
                sync_status("skipped", &[], Some("catalog_sync_unwired")),
            ),
        }
    }

    async fn sync_gemini(&self) -> Value {
        match &self.syncs {
            Some(s) => s.sync_gemini().await,
            None => {
                let status = write_catalog_sync(
                    self.store.settings().as_ref(),
                    "gemini",
                    sync_status("error", &[], Some("catalog_sync_unwired")),
                );
                json!({ "ok": false, "error": "catalog_sync_unwired", "synced": 0, "added": [], "status": status })
            }
        }
    }

    async fn worker_models(&self) -> Value {
        let gpt_policy = self.gpt_policy.policy();
        let official = self.store.official_models();
        let mapping_keys = self
            .routing
            .as_ref()
            .map(|r| crate::cp_routes::codex_catalog::extract_codex_mapping_keys(&r()))
            .unwrap_or_default();
        crate::cp_routes::codex_catalog::build_gateway_model_catalog_with_mappings(
            &gpt_policy,
            official.as_array().map(Vec::as_slice),
            &mapping_keys,
        )
    }
}

#[test]
fn claude_editor_presets_survive_policy_normalization() {
    let models = editable_claude_presets();
    let saved = vm2_catalog::claude::normalize(&json!({ "models": models }), "");
    for (id, action) in [
        ("claude-sonnet-5-5", "passthrough"),
        ("claude-opus-5-6", "convert_to_adaptive"),
    ] {
        assert_eq!(models[id]["params"]["on_enabled"], action);
        assert_eq!(models[id]["params"], saved["models"][id]["params"]);
    }
}
