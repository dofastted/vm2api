//! `POST /api/panel/model-policy/sync-codex` + shared GPT model policy & catalog helpers
//! (also consumed by `POST /admin/models/refresh`).
//!
//! 1:1 port of:
//! - `src/lib/admin/panel-routes.mjs:11197-11247`
//! - `src/lib/admin/catalog-monitor.mjs:99-114`
//! - `src/lib/admin/vm-test-chat.mjs:198-381`
//! - `src/lib/protocol/codex-models.mjs`
//! - `src/lib/protocol/gpt-model-policy.mjs`

use super::CpRoutesState;
use super::codex_cred_runtime::GptPolicyCache;
use super::vm_codex::{
    codex_user_agent_override, decode_openai_jwt_claims, host_proxy_url_for_vm,
    is_local_egress_proxy, read_codex_accounts, refresh_codex_slot_tokens,
};
use axum::Extension;
use axum::body::Body;
use axum::response::Response;
use axum::routing::{MethodRouter, post};
use http::StatusCode;
use serde_json::{Map, Value, json};
use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;
use vm2_panel::body::read_json_body_or_empty;
use vm2_panel::handlers::RequestMeta;
use vm2_panel::response::{json as panel_json, ok as panel_ok};
use vm2_panel::routes::spec::Method;
use vm2_panel::state::PanelState;
use vm2_slot::jscompat_local::json::JsValue;
use vm2_slot::json_bridge::to_serde;
use vm2_slot::vm_file::{VmStore, scan_vm_records};

const GPT_POLICY_SETTINGS_KEY: &str = "gpt_model_policy";
const CATALOG_SYNC_SETTINGS_KEY: &str = "model_catalog_sync";
const CODEX_MODELS_URL: &str = "https://chatgpt.com/backend-api/codex/models";
const CODEX_CATALOG_ORIGINATOR: &str = "codex_cli_rs";
const CODEX_CATALOG_VERSION_URL: &str = "https://registry.npmjs.org/@openai%2fcodex/latest";
const CODEX_CATALOG_DEFAULT_VERSION: &str = "0.180.0";
const CODEX_CATALOG_VERSION_TTL_MS: i64 = 6 * 60 * 60 * 1000;
const GPT_SEED_VERSION: i64 = 3;

pub fn handlers() -> Vec<(Method, &'static str, MethodRouter<PanelState>)> {
    vec![(
        Method::Post,
        "/api/panel/model-policy/sync-codex",
        post(sync_codex),
    )]
}

fn is_semver3(v: &str) -> bool {
    let parts: Vec<&str> = v.split('.').collect();
    parts.len() == 3
        && parts
            .iter()
            .all(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()))
}

fn normalize_catalog_version(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    let stripped = trimmed
        .strip_prefix('v')
        .or_else(|| trimmed.strip_prefix('V'))
        .unwrap_or(trimmed);
    is_semver3(stripped).then(|| stripped.to_owned())
}

pub fn is_gpt_series_id(id: &str) -> bool {
    let lower = id.trim().to_ascii_lowercase();
    lower.starts_with("gpt-") || lower.starts_with("codex-") || lower.starts_with("chatgpt-")
}

fn is_syncable_gpt_catalog_id(id: &str) -> bool {
    let s = id.trim();
    if s.is_empty() || !is_gpt_series_id(s) {
        return false;
    }
    let lower = s.to_ascii_lowercase();
    if lower.starts_with("gpt-image")
        || lower.starts_with("chatgpt-image")
        || lower.contains("realtime")
        || lower.contains("audio")
        || lower.contains("transcribe")
        || lower.contains("tts")
    {
        return false;
    }
    s.bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_'))
}

fn default_cap_gpt() -> Value {
    json!({
        "context_window": 272000,
        "supports_1m": false,
        "thinking_mode": "enabled_only",
        "supports_adaptive": false,
        "requires_adaptive": false,
        "supports_interleaved": false,
        "supports_effort": false,
        "supports_context_management": false,
    })
}

fn seed_gpt_entry(
    id: &str,
    display_name: &str,
    sort: i64,
    context: Option<i64>,
    aliases: &[&str],
) -> Value {
    let mut cap = default_cap_gpt();
    if let Some(ctx) = context {
        if let Some(o) = cap.as_object_mut() {
            o.insert("context_window".into(), json!(ctx));
        }
    }
    json!({
        "id": id,
        "display_name": display_name,
        "family": "codex",
        "enabled": true,
        "sort": sort,
        "capabilities": cap,
        "params": { "max_tokens_default": 16384, "max_tokens_cap": 128000 },
        "aliases": aliases,
        "expose_fast": false,
    })
}

/// 1:1 port of `legacy/node/src/lib/protocol/image-tool-models.mjs` (`IMAGE_TOOL_MODELS`).
#[derive(Clone, Copy, Debug)]
pub struct ImageToolModelSpec {
    pub id: &'static str,
    pub display_name: &'static str,
    pub snapshots: &'static [&'static str],
    pub upstream_default: bool,
    pub sort: i64,
}

pub const IMAGE_TOOL_MODELS: &[ImageToolModelSpec] = &[
    ImageToolModelSpec {
        id: "gpt-image-2.6-flare",
        display_name: "GPT Image 2.6 Flare",
        snapshots: &[],
        upstream_default: true,
        sort: 10,
    },
    ImageToolModelSpec {
        id: "gpt-image-2.6-sunburst",
        display_name: "GPT Image 2.6 Sunburst",
        snapshots: &[],
        upstream_default: false,
        sort: 20,
    },
    ImageToolModelSpec {
        id: "gpt-image-2.5-flare",
        display_name: "GPT Image 2.5 Flare",
        snapshots: &["gpt-image-2.5-flare-2026-09-08"],
        upstream_default: false,
        sort: 30,
    },
    ImageToolModelSpec {
        id: "gpt-image-2.5-sunburst",
        display_name: "GPT Image 2.5 Sunburst",
        snapshots: &["gpt-image-2.5-sunburst-2026-09-08"],
        upstream_default: false,
        sort: 40,
    },
    ImageToolModelSpec {
        id: "gpt-image-2",
        display_name: "GPT Image 2",
        snapshots: &["gpt-image-2-2026-04-21"],
        upstream_default: false,
        sort: 50,
    },
];

/// Canonical id for a known image model or one of its snapshots; `None` otherwise.
/// Mirrors `canonicalImageToolModel` in `legacy/node/src/lib/protocol/image-tool-models.mjs`.
pub fn canonical_image_tool_model(id: &str) -> Option<&'static str> {
    let trimmed = id.trim();
    if trimmed.is_empty() {
        return None;
    }
    let bare = trimmed
        .split('/')
        .rfind(|s| !s.is_empty())
        .unwrap_or(trimmed);
    let lower = bare.to_ascii_lowercase();
    for spec in IMAGE_TOOL_MODELS {
        if spec.id == lower || spec.snapshots.iter().any(|s| *s == lower) {
            return Some(spec.id);
        }
    }
    None
}

fn extract_image_tool_enabled(row: &Value) -> Option<bool> {
    row.get("enabled")
        .and_then(Value::as_bool)
        .or_else(|| row.as_bool())
}

/// Normalize `image_tools` to known `IMAGE_TOOL_MODELS` keys only.
/// Mirrors `normalizeImageTools` in `legacy/node/src/lib/protocol/gpt-model-policy.mjs`:
/// legacy/unknown keys (such as `gpt-image-1*`) are dropped, existing `gpt-image-2*`
/// toggles in `base` are preserved unless overridden by `raw`, and newly added
/// `gpt-image-2*` models default to `enabled: true`.
pub fn normalize_image_tools(raw: Option<&Value>, base: Option<&Value>) -> Value {
    let mut out = Map::new();
    for spec in IMAGE_TOOL_MODELS {
        out.insert(spec.id.to_owned(), json!({ "enabled": true }));
    }
    if let Some(base_obj) = base.and_then(Value::as_object) {
        for (id, row) in base_obj {
            if let (Some(canonical), Some(en)) = (
                canonical_image_tool_model(id),
                extract_image_tool_enabled(row),
            ) {
                out.insert(canonical.to_owned(), json!({ "enabled": en }));
            }
        }
    }
    if let Some(raw_obj) = raw.and_then(Value::as_object) {
        for (id, row) in raw_obj {
            if let (Some(canonical), Some(en)) = (
                canonical_image_tool_model(id),
                extract_image_tool_enabled(row),
            ) {
                out.insert(canonical.to_owned(), json!({ "enabled": en }));
            }
        }
    }
    Value::Object(out)
}

/// Normalize `policy["image_tools"]` in place, returning `true` when it changed.
pub fn normalize_gpt_policy_image_tools(policy: &mut Value) -> bool {
    let Some(obj) = policy.as_object_mut() else {
        return false;
    };
    let normalized = normalize_image_tools(obj.get("image_tools"), None);
    if obj.get("image_tools") == Some(&normalized) {
        return false;
    }
    obj.insert("image_tools".into(), normalized);
    true
}

type BuiltinGptSpec<'a> = (&'a str, &'a str, i64, Option<i64>, &'a [&'a str]);

pub fn seed_gpt_policy() -> Value {
    let mut models = Map::new();
    let specs: &[BuiltinGptSpec<'_>] = &[
        ("gpt-6.3-astra", "GPT-6.3 Astra", 61, None, &[]),
        ("gpt-6.2-astra", "GPT-6.2 Astra", 62, None, &[]),
        ("gpt-6.2-sol", "GPT-6.2 Sol", 63, None, &[]),
        ("gpt-6-astra", "GPT-6 Astra", 66, None, &[]),
        ("gpt-6.1-sol", "GPT-6.1 Sol", 67, None, &[]),
        ("gpt-6.1-terra", "GPT-6.1 Terra", 68, Some(500000), &[]),
        ("gpt-6-sol", "GPT-6 Sol", 70, None, &[]),
        ("gpt-6-luna", "GPT-6 Luna", 71, None, &[]),
        ("gpt-5.6-sol", "GPT-5.6 Sol", 73, None, &[]),
        ("gpt-5.6-terra", "GPT-5.6 Terra", 74, None, &[]),
        ("gpt-5.6-luna", "GPT-5.6 Luna", 75, None, &[]),
        ("gpt-5.5", "GPT-5.5", 77, None, &[]),
        ("gpt-5.4", "GPT-5.4", 80, None, &["codex"]),
        ("gpt-5.4-mini", "GPT-5.4 Mini", 81, None, &[]),
        ("gpt-5.3-codex", "GPT-5.3 Codex", 82, None, &[]),
    ];
    for &(id, name, sort, ctx, aliases) in specs {
        models.insert(id.into(), seed_gpt_entry(id, name, sort, ctx, aliases));
    }
    json!({
        "version": 1,
        "seed_version": GPT_SEED_VERSION,
        "updated_at": CpRoutesState::now_iso(),
        "source": "seed",
        "platform": "openai",
        "models": models,
        "image_tools": normalize_image_tools(None, None),
    })
}

pub fn list_image_tool_models(policy: &Value) -> Vec<Value> {
    let normalized = normalize_image_tools(policy.get("image_tools"), None);
    let tools = normalized.as_object();
    IMAGE_TOOL_MODELS
        .iter()
        .map(|spec| {
            let enabled = tools
                .and_then(|t| t.get(spec.id))
                .and_then(|r| r.get("enabled"))
                .and_then(Value::as_bool)
                != Some(false);
            json!({
                "id": spec.id,
                "display_name": spec.display_name,
                "snapshots": spec.snapshots,
                "upstream_default": spec.upstream_default,
                "sort": spec.sort,
                "enabled": enabled,
            })
        })
        .collect()
}

pub async fn load_gpt_model_policy(cp: &CpRoutesState) -> Value {
    let stored = cp
        .vm2_store
        .settings()
        .get(GPT_POLICY_SETTINGS_KEY)
        .await
        .ok()
        .flatten();
    if let Some(mut val) = stored {
        if val.get("models").is_some_and(Value::is_object) {
            if normalize_gpt_policy_image_tools(&mut val) {
                let _ = cp
                    .vm2_store
                    .settings()
                    .set(GPT_POLICY_SETTINGS_KEY, &val)
                    .await;
            }
            return val;
        }
    }
    seed_gpt_policy()
}

pub fn list_gpt_policy_models(policy: &Value) -> Vec<Value> {
    let Some(models) = policy.get("models").and_then(Value::as_object) else {
        return Vec::new();
    };
    let mut rows: Vec<Value> = models
        .iter()
        .filter(|(id, row)| {
            is_gpt_series_id(id) && row.get("enabled").and_then(Value::as_bool) != Some(false)
        })
        .map(|(id, row)| {
            let mut m = row.as_object().cloned().unwrap_or_default();
            m.insert("id".into(), json!(id));
            m.insert("family".into(), json!("codex"));
            Value::Object(m)
        })
        .collect();
    rows.sort_by(|a, b| {
        let sa = a.get("sort").and_then(Value::as_i64).unwrap_or(80);
        let sb = b.get("sort").and_then(Value::as_i64).unwrap_or(80);
        sa.cmp(&sb).then_with(|| {
            let ia = a.get("id").and_then(Value::as_str).unwrap_or("");
            let ib = b.get("id").and_then(Value::as_str).unwrap_or("");
            ia.cmp(ib)
        })
    });
    rows
}

fn sanitize_codex_catalog_metadata(row: &Value) -> Map<String, Value> {
    let mut out = Map::new();
    let Some(obj) = row.as_object() else {
        return out;
    };
    let bounded = |k: &str, max_bytes: usize| -> Option<String> {
        let s = obj.get(k)?.as_str()?.trim();
        if !s.is_empty() && s.len() <= max_bytes {
            Some(s.to_owned())
        } else {
            None
        }
    };
    if let Some(desc) = bounded("description", 4096) {
        out.insert("description".into(), json!(desc));
    }
    if let Some(p) = obj.get("priority").and_then(Value::as_i64) {
        out.insert("priority".into(), json!(p));
    }
    if let Some(vis) = obj
        .get("visibility")
        .and_then(Value::as_str)
        .filter(|v| matches!(*v, "list" | "hide" | "none"))
    {
        out.insert("visibility".into(), json!(vis));
    }
    let ctx = obj
        .get("context_window")
        .and_then(Value::as_i64)
        .filter(|n| *n > 0);
    let max_ctx = obj
        .get("max_context_window")
        .and_then(Value::as_i64)
        .filter(|n| *n > 0);
    if !matches!((ctx, max_ctx), (Some(c), Some(m)) if c > m) {
        if let Some(c) = ctx {
            out.insert("context_window".into(), json!(c));
        }
        if let Some(m) = max_ctx {
            out.insert("max_context_window".into(), json!(m));
        }
    }
    if let Some(dr) = bounded("default_reasoning_level", 64) {
        out.insert("default_reasoning_level".into(), json!(dr));
    }
    if let Some(arr) = obj
        .get("supported_reasoning_levels")
        .and_then(Value::as_array)
    {
        let mut efforts = Vec::new();
        for lvl in arr {
            if let Some(eff) = lvl
                .get("effort")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty() && s.len() <= 64)
            {
                if !efforts.iter().any(|e| e == eff) {
                    efforts.push(eff.to_owned());
                }
            }
        }
        out.insert("supported_reasoning_levels".into(), json!(efforts));
    }
    if let Some(arr) = obj.get("service_tiers").and_then(Value::as_array) {
        let mut tiers = Vec::new();
        for t in arr {
            let tid = t
                .get("id")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty() && s.len() <= 64);
            let tname = t
                .get("name")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty() && s.len() <= 256);
            if let (Some(id), Some(name)) = (tid, tname) {
                let mut m = Map::new();
                m.insert("id".into(), json!(id));
                m.insert("name".into(), json!(name));
                if let Some(d) = t
                    .get("description")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty() && s.len() <= 4096)
                {
                    m.insert("description".into(), json!(d));
                }
                tiers.push(Value::Object(m));
            }
        }
        out.insert("service_tiers".into(), Value::Array(tiers));
    }
    if let Some(arr) = obj.get("input_modalities").and_then(Value::as_array) {
        let mods: Vec<&str> = arr
            .iter()
            .filter_map(Value::as_str)
            .filter(|m| !m.is_empty() && m.bytes().all(|b| b.is_ascii_lowercase() || b == b'_'))
            .collect();
        out.insert("input_modalities".into(), json!(mods));
    }
    for k in [
        "supports_search_tool",
        "supports_parallel_tool_calls",
        "supported_in_api",
    ] {
        if let Some(b) = obj.get(k).and_then(Value::as_bool) {
            out.insert(k.into(), json!(b));
        }
    }
    out
}

struct DiscoveredCodexModel {
    id: String,
    display_name: String,
    catalog: Map<String, Value>,
}

fn parse_codex_model_catalog(payload: &Value) -> Vec<DiscoveredCodexModel> {
    let Some(rows) = payload.get("models").and_then(Value::as_array) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for row in rows {
        let id = row
            .get("slug")
            .or_else(|| row.get("id"))
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("");
        if id.is_empty() || !is_syncable_gpt_catalog_id(id) || !seen.insert(id.to_ascii_lowercase())
        {
            continue;
        }
        let display_name = row
            .get("display_name")
            .or_else(|| row.get("title"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(id)
            .to_owned();
        out.push(DiscoveredCodexModel {
            id: id.to_owned(),
            display_name,
            catalog: sanitize_codex_catalog_metadata(row),
        });
    }
    out
}

/// Resolve the official Codex catalog client version without coupling it to `kin-codex-kernel`.
pub async fn resolve_codex_catalog_version_for(
    http_direct: &reqwest::Client,
    data_dir: &Path,
    configured: &str,
) -> Result<String, &'static str> {
    let trimmed = configured.trim();
    if !trimmed.is_empty() && !trimmed.eq_ignore_ascii_case("auto") {
        return normalize_catalog_version(trimmed).ok_or("invalid_catalog_version");
    }
    let cache_path = data_dir.join("codex-catalog-client.json");
    let cached = std::fs::read_to_string(&cache_path)
        .ok()
        .and_then(|s| serde_json::from_str::<Value>(&s).ok())
        .and_then(|v| {
            let ver = normalize_catalog_version(v.get("version")?.as_str()?)?;
            let fetched_ms =
                vm2_core::jscompat_local::time::date_parse(v.get("fetched_at")?.as_str()?)
                    .filter(|ms| ms.is_finite())
                    .map(|ms| ms as i64)?;
            Some((ver, fetched_ms))
        });
    let now_ms = CpRoutesState::now_ms();
    if let Some((ref ver, fetched_ms)) = cached {
        let age = now_ms - fetched_ms;
        if (0..CODEX_CATALOG_VERSION_TTL_MS).contains(&age) {
            return Ok(ver.clone());
        }
    }
    if let Ok(resp) = http_direct
        .get(CODEX_CATALOG_VERSION_URL)
        .header("accept", "application/json")
        .timeout(Duration::from_secs(5))
        .send()
        .await
    {
        if resp.status().is_success() {
            if let Ok(v) = resp.json::<Value>().await {
                if let Some(ver) = v
                    .get("version")
                    .and_then(Value::as_str)
                    .and_then(normalize_catalog_version)
                {
                    let _ = write_catalog_version_cache(&cache_path, &ver);
                    return Ok(ver);
                }
            }
        }
    }
    Ok(fallback_codex_catalog_version(cached.map(|(v, _)| v)))
}

async fn resolve_codex_catalog_version(
    cp: &CpRoutesState,
    configured: &str,
) -> Result<String, &'static str> {
    resolve_codex_catalog_version_for(&cp.http_direct, &cp.data_dir, configured).await
}

fn fallback_codex_catalog_version(cached: Option<String>) -> String {
    cached.unwrap_or_else(|| CODEX_CATALOG_DEFAULT_VERSION.to_owned())
}

fn write_catalog_version_cache(path: &Path, version: &str) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let body =
        json!({ "version": version, "fetched_at": CpRoutesState::now_iso() }).to_string() + "\n";
    vm2_core::routing::atomic_write(path, body.as_bytes(), 0o600)
}

async fn write_catalog_sync_entry(
    cp: &CpRoutesState,
    status: &str,
    error: Option<&str>,
    added: &[String],
) -> Value {
    let mut doc = cp
        .vm2_store
        .settings()
        .get(CATALOG_SYNC_SETTINGS_KEY)
        .await
        .ok()
        .flatten()
        .and_then(|v| v.as_object().cloned())
        .unwrap_or_default();
    let mut entry = Map::new();
    entry.insert("status".into(), json!(status));
    entry.insert("at".into(), json!(CpRoutesState::now_iso()));
    if let Some(e) = error {
        entry.insert("error".into(), json!(e));
    }
    if status == "ok" {
        entry.insert("added".into(), json!(added));
    }
    doc.insert("codex".into(), Value::Object(entry));
    let next = Value::Object(doc);
    let _ = cp
        .vm2_store
        .settings()
        .set(CATALOG_SYNC_SETTINGS_KEY, &next)
        .await;
    next
}

async fn read_catalog_sync(cp: &CpRoutesState) -> Value {
    cp.vm2_store
        .settings()
        .get(CATALOG_SYNC_SETTINGS_KEY)
        .await
        .ok()
        .flatten()
        .unwrap_or_else(|| {
            json!({
                "claude": { "status": "idle" },
                "codex": { "status": "idle" },
                "gemini": { "status": "idle" },
            })
        })
}

/// `POST /api/panel/model-policy/sync-codex`
async fn sync_codex(
    Extension(cp): Extension<Arc<CpRoutesState>>,
    Extension(meta): Extension<RequestMeta>,
    body: Body,
) -> Response {
    let body = read_json_body_or_empty(body, 8192).await;
    let query_vm = url::form_urlencoded::parse(meta.search.trim_start_matches('?').as_bytes())
        .find(|(k, _)| k == "vm_id")
        .map(|(_, v)| v.into_owned())
        .unwrap_or_default();
    let requested_vm_id = body
        .get("vm_id")
        .or_else(|| body.get("vmId"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .unwrap_or(query_vm);

    let routing = cp.routing.current();
    let configured_ver = body
        .get("catalog_client_version")
        .or_else(|| body.get("catalogClientVersion"))
        .and_then(Value::as_str)
        .or_else(|| {
            routing
                .get("codex")
                .and_then(|c| c.get("catalog_client_version"))
                .and_then(Value::as_str)
        })
        .unwrap_or("auto");
    let user_agent = codex_user_agent_override(&routing);

    // Collect Codex VM targets (prioritizing explicitly requested vm_id).
    let mut targets: Vec<(String, Value)> = Vec::new();
    if !requested_vm_id.is_empty() {
        if let Some(vm_obj) = cp.vm_store.read(&requested_vm_id).ok().flatten() {
            let jv = JsValue::Object(vm_obj);
            if vm2_slot::kind::is_codex_vm(&jv) {
                targets.push((requested_vm_id.clone(), to_serde(&jv)));
            }
        }
    }
    for (id, vm_obj) in scan_vm_records(&cp.vm_store.vms_dir()).0 {
        if targets.iter().any(|(tid, _)| tid == &id) {
            continue;
        }
        let jv = JsValue::Object(vm_obj);
        if vm2_slot::kind::is_codex_vm(&jv) {
            targets.push((id, to_serde(&jv)));
        }
    }
    if targets.is_empty() {
        let _ = write_catalog_sync_entry(&cp, "skipped", Some("no_codex_slot"), &[]).await;
        return panel_json(
            StatusCode::BAD_REQUEST,
            &json!({
                "ok": false,
                "error": { "code": "no_codex_slot", "message": "没有可用的 GPT OAuth 实例" },
                "data": { "vm_id": Value::Null, "catalog_version": Value::Null, "synced": 0 },
            }),
        );
    }

    let catalog_version = match resolve_codex_catalog_version(&cp, configured_ver).await {
        Ok(v) => v,
        Err(code) => {
            let _ = write_catalog_sync_entry(&cp, "error", Some(code), &[]).await;
            return panel_json(
                StatusCode::BAD_REQUEST,
                &json!({
                    "ok": false,
                    "error": { "code": code, "message": "无法获取 Codex catalog client 版本" },
                    "data": { "vm_id": Value::Null, "catalog_version": Value::Null, "synced": 0 },
                }),
            );
        }
    };

    let mut merged: HashMap<String, DiscoveredCodexModel> = HashMap::new();
    let mut used_vm: Option<String> = None;
    let mut last_err: Option<(String, String, String)> = None;

    for (vm_id, vm) in &targets {
        let direct = is_local_egress_proxy(vm.get("proxy"));
        let proxy_url = host_proxy_url_for_vm(vm);
        if proxy_url.is_none() && !direct {
            last_err = Some((
                "proxy_required".into(),
                "GPT 实例未绑定 SOCKS5".into(),
                vm_id.clone(),
            ));
            continue;
        }
        let accounts = read_codex_accounts(&cp.project_root, vm_id);
        let rows: Vec<Value> = if accounts.is_empty() {
            vec![vm.get("codex").cloned().unwrap_or_else(|| json!({}))]
        } else {
            accounts
        };
        let client = match cp.build_http_client(proxy_url.as_deref(), Duration::from_secs(15)) {
            Ok(c) => c,
            Err(_) => {
                last_err = Some((
                    "fetch_failed".into(),
                    "同步 GPT 目录失败".into(),
                    vm_id.clone(),
                ));
                continue;
            }
        };

        for account in rows {
            let mut access = account
                .get("access_token")
                .or_else(|| vm.get("codex").and_then(|c| c.get("access_token")))
                .and_then(Value::as_str)
                .map(str::trim)
                .unwrap_or("")
                .to_owned();
            let refresh_tok = account
                .get("refresh_token")
                .or_else(|| vm.get("codex").and_then(|c| c.get("refresh_token")))
                .and_then(Value::as_str)
                .map(str::trim)
                .unwrap_or("")
                .to_owned();
            let (jwt_acct, _, _, _) = decode_openai_jwt_claims(&access);
            let account_id = jwt_acct
                .or_else(|| {
                    account
                        .get("chatgpt_account_id")
                        .or_else(|| vm.get("codex").and_then(|c| c.get("chatgpt_account_id")))
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_owned)
                })
                .unwrap_or_default();

            let fetch_catalog = |tok: &str, acct: &str| {
                let c = client.clone();
                let ver = catalog_version.clone();
                let token_s = tok.to_owned();
                let acct_s = acct.to_owned();
                async move {
                    if token_s.is_empty() {
                        return Err(("missing_access_token".to_owned(), 400u16));
                    }
                    let ua = format!("{CODEX_CATALOG_ORIGINATOR}/{ver} (linux x86_64)");
                    let mut req = c
                        .get(format!("{CODEX_MODELS_URL}?client_version={ver}"))
                        .header("accept", "application/json")
                        .header("authorization", format!("Bearer {token_s}"))
                        .header("user-agent", ua)
                        .header("originator", CODEX_CATALOG_ORIGINATOR)
                        .header("version", &ver);
                    if !acct_s.is_empty() {
                        req = req.header("chatgpt-account-id", acct_s);
                    }
                    let resp = req.send().await.map_err(|e| {
                        if e.is_timeout() {
                            ("timeout".to_owned(), 502)
                        } else {
                            ("fetch_failed".to_owned(), 502)
                        }
                    })?;
                    let status = resp.status().as_u16();
                    if status == 401 || status == 403 {
                        return Err(("upstream_auth".to_owned(), status));
                    }
                    if status >= 400 {
                        return Err(("upstream_error".to_owned(), status));
                    }
                    let payload: Value = resp.json().await.unwrap_or(Value::Null);
                    let models = parse_codex_model_catalog(&payload);
                    if models.is_empty() {
                        return Err(("empty_catalog".to_owned(), status));
                    }
                    Ok(models)
                }
            };

            let mut res = fetch_catalog(&access, &account_id).await;
            if matches!(res, Err((ref code, _)) if code == "upstream_auth")
                && !refresh_tok.is_empty()
            {
                match refresh_codex_slot_tokens(
                    &cp,
                    vm_id,
                    vm,
                    &access,
                    &refresh_tok,
                    proxy_url.as_deref(),
                    user_agent.as_deref(),
                )
                .await
                {
                    Ok(outcome) => {
                        access = outcome.access_token;
                        res = fetch_catalog(&access, &account_id).await;
                    }
                    Err((code, _)) => {
                        last_err =
                            Some((code, "GPT OAuth 刷新失败，请重新登录".into(), vm_id.clone()));
                        continue;
                    }
                }
            }
            match res {
                Ok(models) => {
                    used_vm = Some(vm_id.clone());
                    for m in models {
                        merged.insert(m.id.to_ascii_lowercase(), m);
                    }
                }
                Err((code, _)) => {
                    let msg = if code == "upstream_auth" {
                        "GPT OAuth 已过期，请重新登录"
                    } else {
                        "同步 GPT 目录失败"
                    };
                    last_err = Some((code, msg.into(), vm_id.clone()));
                }
            }
        }
    }

    if merged.is_empty() {
        let (code, msg, failed_vm) = last_err.unwrap_or_else(|| {
            (
                "empty_catalog".into(),
                "同步 GPT 目录失败".into(),
                targets[0].0.clone(),
            )
        });
        let sync_state = if code == "no_codex_slot" || code == "proxy_required" {
            "skipped"
        } else {
            "error"
        };
        let _ = write_catalog_sync_entry(&cp, sync_state, Some(&code), &[]).await;
        let http_status = if matches!(
            code.as_str(),
            "no_codex_slot" | "proxy_required" | "invalid_request" | "invalid_catalog_version"
        ) {
            StatusCode::BAD_REQUEST
        } else {
            StatusCode::BAD_GATEWAY
        };
        return panel_json(
            http_status,
            &json!({
                "ok": false,
                "error": { "code": code, "message": msg },
                "data": {
                    "vm_id": failed_vm,
                    "catalog_version": catalog_version,
                    "synced": 0,
                },
            }),
        );
    }

    // Merge discovered Codex catalog into PG `settings` (`gpt_model_policy`).
    let now_iso = CpRoutesState::now_iso();
    let (current_policy, ids, added) = merge_discovered_codex_models_into_policy(
        load_gpt_model_policy(&cp).await,
        merged,
        &now_iso,
    );
    if cp
        .gpt_policy
        .persist_synced_policy(&current_policy)
        .await
        .is_err()
    {
        return panel_json(
            StatusCode::SERVICE_UNAVAILABLE,
            &json!({
                "ok": false,
                "error": { "code": "gpt_policy_persist_failed", "message": "无法保存 GPT 模型策略" },
                "data": { "vm_id": used_vm, "catalog_version": catalog_version, "synced": 0 },
            }),
        );
    }
    let catalog_sync = write_catalog_sync_entry(&cp, "ok", None, &added).await;
    cp.notify_topology_resync("model_policy_sync_codex", &["settings"]);

    let effective_models = list_gpt_policy_models(&current_policy);
    let image_tools = list_image_tool_models(&current_policy);
    let synced_count = ids.len();
    panel_json(
        StatusCode::OK,
        &panel_ok(json!({
            "policy": current_policy,
            "models": effective_models,
            "effective": effective_models,
            "image_tools": image_tools,
            "platform": "openai",
            "synced": synced_count,
            "source": "chatgpt",
            "vm_id": used_vm,
            "catalog_version": catalog_version,
            "ids": ids,
            "added": added,
            "catalog_sync": catalog_sync,
        })),
    )
}

/// Build a proxy-aware `reqwest::Client` matching `CpRoutesState::build_http_client`.
fn build_slot_catalog_http_client(
    proxy_url: Option<&str>,
    timeout: Duration,
) -> Result<reqwest::Client, String> {
    let px = proxy_url.map(str::trim).filter(|s| !s.is_empty()).map(|s| {
        if let Some(rest) = s.strip_prefix("socks5://") {
            format!("socks5h://{rest}")
        } else if let Some(rest) = s.strip_prefix("SOCKS5://") {
            format!("socks5h://{rest}")
        } else {
            s.to_owned()
        }
    });
    let mut builder = reqwest::Client::builder()
        .timeout(timeout)
        .redirect(reqwest::redirect::Policy::none());
    if let Some(proxy_str) = px {
        let proxy =
            reqwest::Proxy::all(&proxy_str).map_err(|e| format!("invalid proxy url: {e}"))?;
        builder = builder.proxy(proxy);
    }
    builder
        .build()
        .map_err(|e| format!("http client build failed: {e}"))
}

fn merge_discovered_codex_models_into_policy(
    mut current_policy: Value,
    merged: HashMap<String, DiscoveredCodexModel>,
    now_iso: &str,
) -> (Value, Vec<String>, Vec<String>) {
    let prev_models = current_policy
        .get("models")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let seed = seed_gpt_policy();
    let seed_enabled: HashSet<String> = seed
        .get("models")
        .and_then(Value::as_object)
        .map(|m| {
            m.iter()
                .filter(|(_, r)| r.get("enabled").and_then(Value::as_bool) != Some(false))
                .map(|(k, _)| k.to_ascii_lowercase())
                .collect()
        })
        .unwrap_or_default();

    let mut next_models = Map::new();
    let mut added = Vec::new();
    let mut ids = Vec::new();
    for row in merged.into_values() {
        let prev = prev_models.get(&row.id);
        if prev.is_none() {
            added.push(row.id.clone());
        }
        let enabled = match prev {
            Some(p) => p.get("enabled").and_then(Value::as_bool) != Some(false),
            None => seed_enabled.contains(&row.id.to_ascii_lowercase()),
        };
        let mut entry_obj = prev.and_then(Value::as_object).cloned().unwrap_or_default();
        entry_obj.insert("id".into(), json!(row.id));
        entry_obj.insert("family".into(), json!("codex"));
        entry_obj.insert(
            "display_name".into(),
            json!(if !row.display_name.is_empty() {
                row.display_name.clone()
            } else {
                entry_obj
                    .get("display_name")
                    .and_then(Value::as_str)
                    .unwrap_or(&row.id)
                    .to_owned()
            }),
        );
        entry_obj.insert("enabled".into(), json!(enabled));
        entry_obj.insert("source".into(), json!("codex"));
        entry_obj
            .entry("sort".to_owned())
            .or_insert_with(|| json!(80));
        entry_obj
            .entry("capabilities".to_owned())
            .or_insert_with(|| json!({}));
        entry_obj
            .entry("params".to_owned())
            .or_insert_with(|| json!({}));
        entry_obj
            .entry("aliases".to_owned())
            .or_insert_with(|| json!([]));
        entry_obj
            .entry("expose_fast".to_owned())
            .or_insert_with(|| json!(false));
        if !row.catalog.is_empty() {
            let mut cat = row.catalog;
            cat.insert("synced_at".into(), json!(now_iso));
            entry_obj.insert("catalog".into(), Value::Object(cat));
        }
        ids.push(row.id.clone());
        next_models.insert(row.id, Value::Object(entry_obj));
    }

    if let Some(obj) = current_policy.as_object_mut() {
        obj.insert("models".into(), Value::Object(next_models));
        obj.insert("platform".into(), json!("openai"));
        obj.insert("updated_at".into(), json!(now_iso));
        obj.insert("source".into(), json!("codex"));
    }
    normalize_gpt_policy_image_tools(&mut current_policy);
    (current_policy, ids, added)
}

/// Non-rotating Codex catalog refresh for `GET /api/panel/test-models?refresh=1`.
/// Mirrors `refreshCodexCatalogFromSlot` (`vm-test-chat.mjs:383-393`): hops ChatGPT
/// `/backend-api/codex/models` through the Codex slot proxy (`rotate: false` so 401 never
/// rotates OAuth tokens) and persists discovered models into `GptPolicyCache`.
/// Returns `true` when live ChatGPT models were synced (`source: "chatgpt"`), else `false`.
pub async fn refresh_codex_catalog_for_test_models(
    vm_store: &VmStore,
    project_root: &Path,
    data_dir: &Path,
    routing: &Value,
    gpt_policy: &Arc<GptPolicyCache>,
    http_direct: &reqwest::Client,
    requested_vm_id: &str,
) -> bool {
    let Some(next_policy) = fetch_and_merge_codex_catalog_for_test_models_with_url(
        vm_store,
        project_root,
        data_dir,
        routing,
        gpt_policy.policy(),
        http_direct,
        requested_vm_id,
        CODEX_MODELS_URL,
    )
    .await
    else {
        return false;
    };
    if gpt_policy
        .persist_synced_policy(&next_policy)
        .await
        .is_err()
    {
        // Still keep the refreshed in-memory catalog available even if PG write fails.
        gpt_policy.replace_in_memory(next_policy);
    }
    true
}

#[allow(clippy::too_many_arguments)]
async fn fetch_and_merge_codex_catalog_for_test_models_with_url(
    vm_store: &VmStore,
    project_root: &Path,
    data_dir: &Path,
    routing: &Value,
    current_policy: Value,
    http_direct: &reqwest::Client,
    requested_vm_id: &str,
    models_url: &str,
) -> Option<Value> {
    let mut targets: Vec<(String, Value)> = Vec::new();
    let req_id = requested_vm_id.trim();
    if !req_id.is_empty() {
        if let Some(vm_obj) = vm_store.read(req_id).ok().flatten() {
            let jv = JsValue::Object(vm_obj);
            if vm2_slot::kind::is_codex_vm(&jv) {
                targets.push((req_id.to_owned(), to_serde(&jv)));
            }
        }
    }
    for (id, vm_obj) in scan_vm_records(&vm_store.vms_dir()).0 {
        if targets.iter().any(|(tid, _)| tid == &id) {
            continue;
        }
        let jv = JsValue::Object(vm_obj);
        if vm2_slot::kind::is_codex_vm(&jv) {
            targets.push((id, to_serde(&jv)));
        }
    }
    if targets.is_empty() {
        return None;
    }

    let configured_ver = routing
        .get("codex")
        .and_then(|c| c.get("catalog_client_version"))
        .and_then(Value::as_str)
        .unwrap_or("auto");
    let Ok(catalog_version) =
        resolve_codex_catalog_version_for(http_direct, data_dir, configured_ver).await
    else {
        return None;
    };

    let mut merged: HashMap<String, DiscoveredCodexModel> = HashMap::new();
    for (vm_id, vm) in &targets {
        let direct = is_local_egress_proxy(vm.get("proxy"));
        let proxy_url = host_proxy_url_for_vm(vm);
        if proxy_url.is_none() && !direct {
            continue;
        }
        let Ok(client) =
            build_slot_catalog_http_client(proxy_url.as_deref(), Duration::from_secs(15))
        else {
            continue;
        };
        let accounts = read_codex_accounts(project_root, vm_id);
        let rows: Vec<Value> = if accounts.is_empty() {
            vec![vm.get("codex").cloned().unwrap_or_else(|| json!({}))]
        } else {
            accounts
        };
        for account in rows {
            let access = account
                .get("access_token")
                .or_else(|| vm.get("codex").and_then(|c| c.get("access_token")))
                .and_then(Value::as_str)
                .map(str::trim)
                .unwrap_or("");
            if access.is_empty() {
                continue;
            }
            let (jwt_acct, _, _, _) = decode_openai_jwt_claims(access);
            let account_id = jwt_acct
                .or_else(|| {
                    account
                        .get("chatgpt_account_id")
                        .or_else(|| vm.get("codex").and_then(|c| c.get("chatgpt_account_id")))
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_owned)
                })
                .unwrap_or_default();
            let ua = format!("{CODEX_CATALOG_ORIGINATOR}/{catalog_version} (linux x86_64)");
            let mut req = client
                .get(format!("{models_url}?client_version={catalog_version}"))
                .header("accept", "application/json")
                .header("authorization", format!("Bearer {access}"))
                .header("user-agent", ua)
                .header("originator", CODEX_CATALOG_ORIGINATOR)
                .header("version", &catalog_version);
            if !account_id.is_empty() {
                req = req.header("chatgpt-account-id", account_id);
            }
            let Ok(resp) = req.send().await else {
                continue;
            };
            if !resp.status().is_success() {
                continue;
            }
            let payload: Value = resp.json().await.unwrap_or(Value::Null);
            let models = parse_codex_model_catalog(&payload);
            if models.is_empty() {
                continue;
            }
            for m in models {
                merged.insert(m.id.to_ascii_lowercase(), m);
            }
        }
    }

    if merged.is_empty() {
        return None;
    }

    let now_iso = CpRoutesState::now_iso();
    let (next_policy, _, _) =
        merge_discovered_codex_models_into_policy(current_policy, merged, &now_iso);
    Some(next_policy)
}

/// Returns `true` when `row.catalog.service_tiers` contains an object with `id === "priority"`.
/// Mirrors `hasPriorityTier` (`legacy/node/src/lib/protocol/gpt-model-policy.mjs:63-68`).
pub fn has_priority_tier(row: &Value) -> bool {
    row.get("catalog")
        .and_then(|c| c.get("service_tiers"))
        .and_then(Value::as_array)
        .is_some_and(|tiers| {
            tiers.iter().any(|t| {
                t.as_object()
                    .and_then(|o| o.get("id"))
                    .and_then(Value::as_str)
                    == Some("priority")
            })
        })
}

fn bare_model_id_for_alias(id: &str) -> &str {
    let trimmed = id.trim();
    trimmed
        .split('/')
        .rfind(|s| !s.is_empty())
        .unwrap_or(trimmed)
}

/// Generate `<id>-fast` public model aliases for enabled `gpt-*` models with
/// `expose_fast === true` and a `priority` service tier, skipping collisions with
/// actual policy model ids or `codex.model_mappings` keys.
/// Mirrors `listGptFastAliases` (`legacy/node/src/lib/protocol/gpt-model-policy.mjs:95-122`).
pub fn list_gpt_fast_aliases(gpt_policy: &Value, mapping_keys: &[String]) -> Vec<Value> {
    let Some(models_obj) = gpt_policy.get("models").and_then(Value::as_object) else {
        return Vec::new();
    };
    let actual_ids: HashSet<String> = models_obj.keys().map(|k| k.to_ascii_lowercase()).collect();
    let mapped: HashSet<String> = mapping_keys
        .iter()
        .map(|k| bare_model_id_for_alias(k).to_ascii_lowercase())
        .filter(|s| !s.is_empty())
        .collect();

    let mut rows: Vec<(i64, &String, &Value)> = models_obj
        .iter()
        .map(|(id, row)| {
            let sort = row.get("sort").and_then(Value::as_i64).unwrap_or(100);
            (sort, id, row)
        })
        .collect();
    rows.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(b.1)));

    let mut out = Vec::new();
    for (_, id, row) in rows {
        let lower_id = id.to_ascii_lowercase();
        if !lower_id.starts_with("gpt-") {
            continue;
        }
        if row.get("enabled").and_then(Value::as_bool) == Some(false) {
            continue;
        }
        if row.get("expose_fast").and_then(Value::as_bool) != Some(true) {
            continue;
        }
        if !has_priority_tier(row) {
            continue;
        }
        let alias_lower = format!("{lower_id}-fast");
        if actual_ids.contains(&alias_lower) || mapped.contains(&alias_lower) {
            continue;
        }
        let display_name = row
            .get("display_name")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or(id.as_str());
        out.push(json!({
            "id": format!("{id}-fast"),
            "object": "model",
            "type": "model",
            "display_name": format!("{display_name} Fast"),
            "owned_by": "openai",
            "family": "codex",
            "enabled": true,
            "source": "gpt-model-policy",
            "alias_of": id,
            "service_tier": "priority",
        }));
    }
    out
}

/// Extract `codex.model_mappings` keys from a routing JSON document.
pub fn extract_codex_mapping_keys(routing: &Value) -> Vec<String> {
    routing
        .get("codex")
        .and_then(|c| c.get("model_mappings"))
        .and_then(Value::as_object)
        .map(|m| m.keys().cloned().collect())
        .unwrap_or_default()
}

/// Pure assembly helper for `build_gateway_model_catalog` including `-fast` aliases
/// (respecting `codex.model_mappings` keys), enabled GPT image tools, and Claude official models.
pub fn build_gateway_model_catalog_with_mappings(
    gpt_policy: &Value,
    claude_official: Option<&[Value]>,
    mapping_keys: &[String],
) -> Value {
    let mut data: Vec<Value> = list_gpt_policy_models(gpt_policy)
        .into_iter()
        .map(|m| {
            let id = m.get("id").and_then(Value::as_str).unwrap_or("").to_owned();
            let dn = m
                .get("display_name")
                .and_then(Value::as_str)
                .unwrap_or(&id)
                .to_owned();
            json!({
                "id": id,
                "object": "model",
                "type": "model",
                "display_name": dn,
                "owned_by": "openai",
                "family": "codex",
                "enabled": m.get("enabled").and_then(Value::as_bool) != Some(false),
                "source": "gpt-model-policy",
            })
        })
        .collect();
    data.extend(list_gpt_fast_aliases(gpt_policy, mapping_keys));
    for img in list_image_tool_models(gpt_policy) {
        if img.get("enabled").and_then(Value::as_bool) == Some(true) {
            data.push(json!({
                "id": img.get("id").cloned().unwrap_or(Value::Null),
                "object": "model",
                "type": "model",
                "display_name": img.get("display_name").cloned().unwrap_or(Value::Null),
                "owned_by": "openai",
                "family": "gpt-image",
                "enabled": true,
                "source": "gpt-model-policy",
            }));
        }
    }
    if let Some(claude_arr) = claude_official {
        data.extend(claude_arr.iter().cloned());
    }
    json!({
        "object": "list",
        "data": data,
        "source": "model-policy",
    })
}

/// Pure assembly helper for `build_gateway_model_catalog`.
pub fn build_gateway_model_catalog_from_policy(
    gpt_policy: &Value,
    claude_official: Option<&[Value]>,
) -> Value {
    build_gateway_model_catalog_with_mappings(gpt_policy, claude_official, &[])
}

/// Build the full `gatewayModelCatalog` (`{ object: "list", data: [...], source: "model-policy" }`)
/// combining GPT policy models, `-fast` aliases, GPT image tools, and Claude official models.
pub async fn build_gateway_model_catalog(cp: &CpRoutesState) -> Value {
    let gpt_policy = load_gpt_model_policy(cp).await;
    let routing = cp.routing.current();
    let mapping_keys = extract_codex_mapping_keys(&routing);
    build_gateway_model_catalog_with_mappings(
        &gpt_policy,
        cp.policy_store
            .official_models()
            .as_array()
            .map(Vec::as_slice),
        &mapping_keys,
    )
}

pub async fn read_catalog_sync_public(cp: &CpRoutesState) -> Value {
    read_catalog_sync(cp).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn catalog_default_version_matches_0_180_0_and_normalizes_semver() {
        assert_eq!(CODEX_CATALOG_DEFAULT_VERSION, "0.180.0");
        assert_eq!(fallback_codex_catalog_version(None), "0.180.0");
        assert_eq!(
            fallback_codex_catalog_version(Some("0.181.0".to_owned())),
            "0.181.0"
        );
        assert_eq!(
            normalize_catalog_version(" v0.180.0 ").as_deref(),
            Some("0.180.0")
        );
        assert_eq!(normalize_catalog_version("auto"), None);
    }

    #[test]
    fn seed_gpt_policy_contains_exact_five_gpt_image_2_models() {
        let seed = seed_gpt_policy();
        let tools = seed["image_tools"]
            .as_object()
            .expect("seed image_tools must be object");
        assert_eq!(tools.len(), 5);
        for id in [
            "gpt-image-2.6-flare",
            "gpt-image-2.6-sunburst",
            "gpt-image-2.5-flare",
            "gpt-image-2.5-sunburst",
            "gpt-image-2",
        ] {
            assert_eq!(tools.get(id), Some(&json!({ "enabled": true })), "{id}");
        }
        for legacy in ["gpt-image-1.5", "gpt-image-1", "gpt-image-1-mini"] {
            assert!(!tools.contains_key(legacy), "unexpected legacy {legacy}");
        }
    }

    #[test]
    fn list_image_tool_models_matches_image_tool_models_spec_and_toggles() {
        let seed = seed_gpt_policy();
        let items = list_image_tool_models(&seed);
        assert_eq!(
            items,
            vec![
                json!({
                    "id": "gpt-image-2.6-flare",
                    "display_name": "GPT Image 2.6 Flare",
                    "snapshots": [],
                    "upstream_default": true,
                    "sort": 10,
                    "enabled": true,
                }),
                json!({
                    "id": "gpt-image-2.6-sunburst",
                    "display_name": "GPT Image 2.6 Sunburst",
                    "snapshots": [],
                    "upstream_default": false,
                    "sort": 20,
                    "enabled": true,
                }),
                json!({
                    "id": "gpt-image-2.5-flare",
                    "display_name": "GPT Image 2.5 Flare",
                    "snapshots": ["gpt-image-2.5-flare-2026-09-08"],
                    "upstream_default": false,
                    "sort": 30,
                    "enabled": true,
                }),
                json!({
                    "id": "gpt-image-2.5-sunburst",
                    "display_name": "GPT Image 2.5 Sunburst",
                    "snapshots": ["gpt-image-2.5-sunburst-2026-09-08"],
                    "upstream_default": false,
                    "sort": 40,
                    "enabled": true,
                }),
                json!({
                    "id": "gpt-image-2",
                    "display_name": "GPT Image 2",
                    "snapshots": ["gpt-image-2-2026-04-21"],
                    "upstream_default": false,
                    "sort": 50,
                    "enabled": true,
                }),
            ]
        );

        let toggled = json!({
            "image_tools": {
                "gpt-image-1.5": { "enabled": false },
                "gpt-image-2": { "enabled": false },
                "gpt-image-2.5-flare": { "enabled": false }
            }
        });
        let listed = list_image_tool_models(&toggled);
        assert_eq!(listed.len(), 5);
        assert_eq!(listed[0]["enabled"], json!(true));
        assert_eq!(listed[1]["enabled"], json!(true));
        assert_eq!(listed[2]["enabled"], json!(false));
        assert_eq!(listed[3]["enabled"], json!(true));
        assert_eq!(listed[4]["enabled"], json!(false));
    }

    #[test]
    fn canonical_image_tool_model_resolves_ids_snapshots_and_rejects_legacy() {
        assert_eq!(
            canonical_image_tool_model("gpt-image-2.6-flare"),
            Some("gpt-image-2.6-flare")
        );
        assert_eq!(
            canonical_image_tool_model("gpt-image-2.5-flare-2026-09-08"),
            Some("gpt-image-2.5-flare")
        );
        assert_eq!(
            canonical_image_tool_model("gpt-image-2.5-sunburst-2026-09-08"),
            Some("gpt-image-2.5-sunburst")
        );
        assert_eq!(
            canonical_image_tool_model(" openai/GPT-IMAGE-2-2026-04-21/ "),
            Some("gpt-image-2")
        );
        for legacy in [
            "",
            "   ",
            "gpt-image-1.5",
            "gpt-image-1",
            "gpt-image-1-mini",
            "chatgpt-image-latest",
        ] {
            assert_eq!(canonical_image_tool_model(legacy), None, "{legacy}");
        }
    }

    #[test]
    fn normalize_image_tools_upgrades_legacy_policy_and_preserves_existing_toggles() {
        let legacy_only = json!({
            "gpt-image-1.5": { "enabled": false },
            "gpt-image-1": { "enabled": true },
            "gpt-image-1-mini": { "enabled": false }
        });
        let upgraded = normalize_image_tools(Some(&legacy_only), None);
        let obj = upgraded.as_object().unwrap();
        assert_eq!(obj.len(), 5);
        assert!(!obj.contains_key("gpt-image-1.5"));
        assert!(!obj.contains_key("gpt-image-1"));
        assert!(!obj.contains_key("gpt-image-1-mini"));
        for spec in IMAGE_TOOL_MODELS {
            assert_eq!(obj[spec.id], json!({ "enabled": true }));
        }

        let base = json!({
            "gpt-image-2": { "enabled": false },
            "gpt-image-2.6-sunburst": { "enabled": false },
            "gpt-image-1.5": { "enabled": false }
        });
        let next = json!({
            "gpt-image-2.5-sunburst": { "enabled": false },
            "gpt-image-2.6-sunburst": { "enabled": true }
        });
        let merged = normalize_image_tools(Some(&next), Some(&base));
        assert_eq!(merged["gpt-image-2"]["enabled"], json!(false));
        assert_eq!(merged["gpt-image-2.5-sunburst"]["enabled"], json!(false));
        assert_eq!(merged["gpt-image-2.6-sunburst"]["enabled"], json!(true));
        assert_eq!(merged["gpt-image-2.6-flare"]["enabled"], json!(true));
        assert_eq!(merged["gpt-image-2.5-flare"]["enabled"], json!(true));
        assert!(!merged.as_object().unwrap().contains_key("gpt-image-1.5"));
    }

    #[test]
    fn build_gateway_model_catalog_includes_enabled_gpt_image_2_models_only() {
        let mut legacy_policy = json!({
            "version": 1,
            "models": {
                "gpt-5.4": { "id": "gpt-5.4", "display_name": "GPT-5.4", "enabled": true, "sort": 80 }
            },
            "image_tools": {
                "gpt-image-1.5": { "enabled": true },
                "gpt-image-1": { "enabled": true },
                "gpt-image-1-mini": { "enabled": true }
            }
        });
        assert!(normalize_gpt_policy_image_tools(&mut legacy_policy));

        let catalog = build_gateway_model_catalog_from_policy(&legacy_policy, None);
        let data = catalog["data"].as_array().unwrap();
        let img_ids: Vec<&str> = data
            .iter()
            .filter(|row| row["family"] == "gpt-image")
            .filter_map(|row| row["id"].as_str())
            .collect();
        assert_eq!(
            img_ids,
            vec![
                "gpt-image-2.6-flare",
                "gpt-image-2.6-sunburst",
                "gpt-image-2.5-flare",
                "gpt-image-2.5-sunburst",
                "gpt-image-2",
            ]
        );
        assert!(
            data.iter()
                .filter(|row| row["family"] == "gpt-image")
                .all(|row| row["owned_by"] == "openai"
                    && row["source"] == "gpt-model-policy"
                    && row["enabled"] == json!(true))
        );

        let mut partial_disabled = legacy_policy;
        partial_disabled["image_tools"]["gpt-image-2"] = json!({ "enabled": false });
        let catalog2 = build_gateway_model_catalog_from_policy(&partial_disabled, None);
        let img_ids2: Vec<&str> = catalog2["data"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|row| row["family"] == "gpt-image")
            .filter_map(|row| row["id"].as_str())
            .collect();
        assert_eq!(
            img_ids2,
            vec![
                "gpt-image-2.6-flare",
                "gpt-image-2.6-sunburst",
                "gpt-image-2.5-flare",
                "gpt-image-2.5-sunburst",
            ]
        );
    }

    #[test]
    fn list_gpt_fast_aliases_requires_expose_fast_and_priority_tier_and_avoids_collisions() {
        let policy = json!({
            "models": {
                "gpt-5.4": {
                    "id": "gpt-5.4",
                    "display_name": "GPT-5.4",
                    "enabled": true,
                    "sort": 10,
                    "expose_fast": true,
                    "catalog": { "service_tiers": [{ "id": "priority", "name": "Priority" }] }
                },
                "gpt-5.5": {
                    "id": "gpt-5.5",
                    "display_name": "GPT-5.5",
                    "enabled": true,
                    "sort": 20,
                    "expose_fast": true,
                    "catalog": { "service_tiers": [{ "id": "default", "name": "Default" }] }
                },
                "gpt-5.6-sol": {
                    "id": "gpt-5.6-sol",
                    "display_name": "GPT-5.6 Sol",
                    "enabled": true,
                    "sort": 30,
                    "expose_fast": true,
                    "catalog": { "service_tiers": [{ "id": "priority", "name": "Priority" }] }
                },
                "gpt-5.3-codex": {
                    "id": "gpt-5.3-codex",
                    "display_name": "GPT-5.3 Codex",
                    "enabled": false,
                    "sort": 40,
                    "expose_fast": true,
                    "catalog": { "service_tiers": [{ "id": "priority", "name": "Priority" }] }
                }
            }
        });
        let mapping_keys = vec!["custom/gpt-5.6-sol-fast".to_owned()];
        let aliases = list_gpt_fast_aliases(&policy, &mapping_keys);
        assert_eq!(aliases.len(), 1);
        assert_eq!(aliases[0]["id"], "gpt-5.4-fast");
        assert_eq!(aliases[0]["display_name"], "GPT-5.4 Fast");
        assert_eq!(aliases[0]["alias_of"], "gpt-5.4");
        assert_eq!(aliases[0]["service_tier"], "priority");
        assert_eq!(aliases[0]["owned_by"], "openai");

        let claude = vec![json!({ "id": "claude-sonnet-4-6", "owned_by": "anthropic" })];
        let full = build_gateway_model_catalog_with_mappings(&policy, Some(&claude), &mapping_keys);
        let ids: Vec<&str> = full["data"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|r| r["id"].as_str())
            .collect();
        assert!(ids.contains(&"gpt-5.4"));
        assert!(ids.contains(&"gpt-5.4-fast"));
        assert!(!ids.contains(&"gpt-5.6-sol-fast"));
        assert!(ids.contains(&"gpt-image-2.6-flare"));
        assert!(ids.contains(&"claude-sonnet-4-6"));
    }

    #[tokio::test]
    async fn refresh_codex_catalog_for_test_models_fetches_live_and_never_rotates_on_401() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let project_root = std::env::temp_dir().join(format!(
            "vm2api-codex-refresh-test-{}",
            uuid::Uuid::new_v4()
        ));
        let vms_dir = project_root.join("vms");
        let data_dir = project_root.join("data");
        std::fs::create_dir_all(&vms_dir).unwrap();
        std::fs::create_dir_all(&data_dir).unwrap();

        let vm_store = VmStore::new(
            project_root.to_string_lossy().to_string(),
            Arc::new(vm2_slot::util::SystemClock),
        );
        let vm_record = json!({
            "id": "codex-vm-1",
            "platform": "openai",
            "codex_kernel": true,
            "proxy": { "id": "local" },
            "codex": {
                "access_token": "tok-live",
                "refresh_token": "rt-must-not-rotate",
                "chatgpt_account_id": "acct-1"
            }
        });
        std::fs::write(
            vms_dir.join("codex-vm-1.json"),
            serde_json::to_string_pretty(&vm_record).unwrap(),
        )
        .unwrap();

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            if let Ok(Ok((mut sock, _))) =
                tokio::time::timeout(Duration::from_secs(5), listener.accept()).await
            {
                let mut buf = [0u8; 2048];
                let _ = sock.read(&mut buf).await;
                let body = r#"{"models":[{"slug":"gpt-6.4-live","display_name":"GPT-6.4 Live","service_tiers":[{"id":"priority","name":"Priority"}]}]}"#;
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = sock.write_all(resp.as_bytes()).await;
            }
        });

        let routing = json!({ "codex": { "catalog_client_version": "0.180.0" } });
        let merged_policy = fetch_and_merge_codex_catalog_for_test_models_with_url(
            &vm_store,
            &project_root,
            &data_dir,
            &routing,
            seed_gpt_policy(),
            &reqwest::Client::new(),
            "codex-vm-1",
            &format!("http://{addr}/backend-api/codex/models"),
        )
        .await;
        server.await.unwrap();
        let merged_policy = merged_policy.expect("live refresh should succeed and return policy");
        assert!(
            merged_policy.pointer("/models/gpt-6.4-live").is_some(),
            "discovered model must be merged into policy"
        );

        let listener_401 = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr_401 = listener_401.local_addr().unwrap();
        let server_401 = tokio::spawn(async move {
            if let Ok(Ok((mut sock, _))) =
                tokio::time::timeout(Duration::from_secs(5), listener_401.accept()).await
            {
                let mut buf = [0u8; 2048];
                let _ = sock.read(&mut buf).await;
                let resp =
                    "HTTP/1.1 401 Unauthorized\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
                let _ = sock.write_all(resp.as_bytes()).await;
            }
        });
        let res_401 = fetch_and_merge_codex_catalog_for_test_models_with_url(
            &vm_store,
            &project_root,
            &data_dir,
            &routing,
            merged_policy,
            &reqwest::Client::new(),
            "codex-vm-1",
            &format!("http://{addr_401}/backend-api/codex/models"),
        )
        .await;
        server_401.await.unwrap();
        assert!(
            res_401.is_none(),
            "401 must return None so caller falls back to source=policy"
        );

        let _ = std::fs::remove_dir_all(&project_root);
    }
}
