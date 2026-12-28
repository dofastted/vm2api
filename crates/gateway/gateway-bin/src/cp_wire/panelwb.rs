//! Panel read paths, price catalog & repricing engine, outbound profile, evidence store,
//! lifecycle helpers, persona preview vars, and boot-time admin/lifecycle hydration.
//!
//! Ported from `vm2d/src/wire/panelwb.rs` onto `kin-gateway`'s authoritative crates:
//! - [`PanelPrices`] + [`GatewayPriceEngine`]: backed by `gateway_upstream::pricing::PriceCatalog`
//!   (single shared catalog with the data plane; zero `vm2-dataplane` dependency);
//! - [`OutboundProfile`]: backed by `gateway_proto::spec::SpecRegistry`;
//! - [`PersonaPreviewVars`]: backed by `vm2_sched_helpers::dataplane::persona_preview`;
//! - [`evidence_store`]: wired to `gateway_store.observability` live capture counters.

use gateway_proto::spec::SpecRegistry;
use gateway_store::GatewayStore;
use gateway_store::observability::GatewayObservabilityStore;
use gateway_upstream::pricing::{
    ImageUsageInput, ModelPriceSpec, PriceCatalog, PriceCatalogEntry, PriceCatalogSnapshot,
    PricingChannelContext, PricingPlatform, SETTINGS_KEY_MODELS_DEV, SETTINGS_KEY_OVERRIDES,
    UNPRICED_MODEL, UnifiedPricingInput, advisor_usage_from_iterations_json, is_valid_override_key,
    parse_models_dev_json, validate_price_json,
};
use serde_json::{Map, Value, json};
use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;
use vm2_panel::usage::{CostColumns, PriceEngine};

/// `fork.lifecycle_usage_history_backfill` (credential-lifecycle-tracker.mjs:340).
pub const USAGE_HISTORY_BACKFILL_KEY: &str = "fork.lifecycle_usage_history_backfill";

const DEFAULT_MODELS_DEV_URL: &str = "https://models.dev/api.json";

fn clean(v: Option<&Value>) -> Option<String> {
    match v {
        Some(Value::String(s)) => {
            let t = vm2_panel::handlers::slots::js::trim(s);
            (!t.is_empty()).then(|| t.to_owned())
        }
        Some(Value::Number(n)) => Some(n.to_string()),
        _ => None,
    }
}

/// `withNameSearch(filters)`: text search also matches slots whose registry `display_name`
/// contains `q` (`qSlotIds`).
pub async fn with_name_search(store: &vm2_store::Store, filters: &Value) -> Map<String, Value> {
    let mut f = filters.as_object().cloned().unwrap_or_default();
    let Some(q) = clean(f.get("q")).map(|q| q.to_lowercase()) else {
        return f;
    };
    let Ok(all) = store.slot_identities().list(None, false).await else {
        return f;
    };
    let ids: Vec<Value> = all
        .into_iter()
        .filter(|i| {
            i.display_name
                .as_deref()
                .map(vm2_panel::handlers::slots::js::trim)
                .filter(|s| !s.is_empty())
                .is_some_and(|d| d.to_lowercase().contains(&q))
        })
        .filter(|i| !i.slot_id.is_empty())
        .map(|i| Value::String(i.slot_id))
        .collect();
    if !ids.is_empty() {
        f.insert("qSlotIds".into(), Value::Array(ids));
    }
    f
}

/// `slotNameOf(slotId)` for many rows via PG `slot_identities`.
pub async fn slot_names(
    store: &vm2_store::Store,
    slot_ids: &[String],
) -> BTreeMap<String, Option<String>> {
    let mut keys: Vec<String> = slot_ids.to_vec();
    for id in slot_ids {
        if id.starts_with("gemini:") {
            keys.push(vm2_slot::slot_code::raw_id_from_slot_id(id));
        }
    }
    let found = store
        .slot_identities()
        .list_by_ids(&keys)
        .await
        .unwrap_or_default();
    let mut out = BTreeMap::new();
    for id in slot_ids {
        let key = vm2_panel::handlers::slots::js::trim(id).to_owned();
        let ident = found.get(&key).or_else(|| {
            key.starts_with("gemini:")
                .then(|| found.get(&vm2_slot::slot_code::raw_id_from_slot_id(&key)))
                .flatten()
        });
        let name = ident
            .and_then(|i| i.display_name.as_deref())
            .map(vm2_panel::handlers::slots::js::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        out.insert(id.clone(), name);
    }
    out
}

/// List rows (`formatLifecycleSummary` + `withSlotName`) or event rows (`withSlotName` only).
pub async fn lifecycle_rows(
    store: &vm2_store::Store,
    rows: Vec<Value>,
    format: bool,
) -> Vec<Value> {
    let now = vm2_jscompat::time::now_millis();
    let ids: Vec<String> = rows
        .iter()
        .filter_map(|r| clean(r.get("slot_id")))
        .collect();
    let names = slot_names(store, &ids).await;
    rows.into_iter()
        .filter_map(|r| {
            let r = if format {
                vm2_panel::handlers::slots::lifecycle_view::format_lifecycle_summary(&r, now)?
            } else {
                r
            };
            let name = clean(r.get("slot_id")).and_then(|id| names.get(&id).cloned().flatten());
            Some(vm2_panel::handlers::slots::lifecycle_view::with_slot_name(
                r,
                name.as_deref(),
            ))
        })
        .collect()
}

/// Panel evidence index (`PG evidence_files` + `<data_dir>/evidence`) wired with live capture
/// counters from [`GatewayObservabilityStore`] and optional hot `routing.evidence` config reader
/// preserving `KIN_EVIDENCE_ENABLED` overrides.
pub fn evidence_store(
    data_dir: &Path,
    env: &vm2_core::EnvMap,
    routing_doc: &Value,
    observability: Option<Arc<GatewayObservabilityStore>>,
    live_routing: Option<Arc<dyn Fn() -> Value + Send + Sync>>,
) -> Arc<vm2_panel::p5::EvidenceStore> {
    fn extract_evidence_raw(doc: &Value) -> Value {
        let raw = doc
            .get("evidence")
            .filter(|v| vm2_panel::handlers::slots::js::truthy(Some(v)))
            .cloned()
            .unwrap_or_else(|| Value::Object(Map::new()));
        if raw.is_object() {
            raw
        } else {
            Value::Object(Map::new())
        }
    }
    let env_enabled = env.get("KIN_EVIDENCE_ENABLED").map(str::to_owned);
    let raw = extract_evidence_raw(routing_doc);
    let mut store =
        vm2_panel::p5::EvidenceStore::new(data_dir.join("evidence"), &raw, env_enabled.as_deref());
    if let Some(routing_fn) = live_routing {
        store.live_config = Some(Arc::new(move || {
            let live_doc = routing_fn();
            let raw = extract_evidence_raw(&live_doc);
            vm2_panel::p5::EvidenceStore::normalize_evidence_config(&raw, env_enabled.as_deref())
        }));
    }
    if let Some(obs) = observability {
        store.stats = Arc::new(move || {
            let st = obs.stats();
            let (_lc_pending, ev_pending) = obs.pending_counts();
            json!({
                "written": st.evidence_written,
                "failed": st.evidence_failed,
                "dropped_pending": 0,
                "pinned": st.evidence_pinned,
                "pending_sessions": ev_pending,
                "pending_chars": 0,
            })
        });
    }
    Arc::new(store)
}

// ------------------------------------------------------------------------------ pricing catalog & engine

/// Resolve the `models.dev` catalog URL from env (`VM2API_MODELS_DEV_URL` /
/// `VM2D_MODELS_DEV_URL` / `MODELS_DEV_URL` or default).
pub fn models_dev_url(env: &vm2_core::EnvMap) -> String {
    env.get("VM2API_MODELS_DEV_URL")
        .or_else(|| env.get("VM2D_MODELS_DEV_URL"))
        .or_else(|| env.get("MODELS_DEV_URL"))
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| DEFAULT_MODELS_DEV_URL.to_owned())
}

/// Shared `ApplyModelsDev` callback updating the authoritative `PriceCatalog`, persisting
/// `price_catalog_modelsdev` to PG `settings`, and invalidating `GatewayStore`'s L1/Redis caches.
pub fn models_dev_apply(
    prices: Arc<PriceCatalog>,
    store: vm2_store::Store,
    gateway_store: Arc<GatewayStore>,
) -> vm2_jobports::catalog::ApplyModelsDev {
    Arc::new(move |fetched| {
        let (prices, store, gw) = (prices.clone(), store.clone(), gateway_store.clone());
        Box::pin(async move {
            let writer = prices.lock_settings_writer().await;
            let now = now_iso();
            let prev = prices.snapshot();
            let (next_raw, status) = match &fetched {
                Ok(raw) => {
                    let parsed = parse_models_dev_json(raw);
                    let mut root = Map::new();
                    root.insert("fetched_at".into(), json!(now));
                    root.insert("status".into(), json!("ok"));
                    root.insert("error".into(), Value::Null);
                    let mut total = 0usize;
                    for (plat_idx, plat) in PricingPlatform::ALL.into_iter().enumerate() {
                        let mut pm = Map::new();
                        for (id, row) in &parsed.by_platform[plat_idx] {
                            let mut entry = Map::new();
                            if let Some(name) = &row.name {
                                entry.insert("name".into(), json!(name));
                            }
                            if let Some(ctx) = row.context {
                                entry.insert("context".into(), json!(ctx));
                            }
                            if let Some(p) = &row.price {
                                if let Ok(pv) = serde_json::to_value(p) {
                                    entry.insert("price".into(), pv);
                                }
                            }
                            pm.insert(id.clone(), Value::Object(entry));
                            total += 1;
                        }
                        root.insert(plat.as_str().into(), Value::Object(pm));
                    }
                    let snap_v = Value::Object(root);
                    let st = json!({
                        "ok": true,
                        "status": "ok",
                        "fetched_at": now,
                        "models": total,
                        "error": null,
                    });
                    (snap_v, st)
                }
                Err(err) => {
                    let mut root = prev
                        .models_dev_raw
                        .as_ref()
                        .and_then(Value::as_object)
                        .cloned()
                        .unwrap_or_default();
                    root.insert("status".into(), json!("error"));
                    root.insert("error".into(), json!(err));
                    let snap_v = Value::Object(root);
                    let st = json!({
                        "ok": false,
                        "status": "error",
                        "fetched_at": prev
                            .models_dev_raw
                            .as_ref()
                            .and_then(|v| v.get("fetched_at"))
                            .cloned()
                            .unwrap_or(Value::Null),
                        "error": err,
                    });
                    (snap_v, st)
                }
            };

            if let Err(e) = store
                .settings()
                .set(SETTINGS_KEY_MODELS_DEV, &next_raw)
                .await
            {
                tracing::warn!(error = %e, "[pricing] models.dev snapshot not persisted");
                return json!({
                    "ok": false,
                    "status": "error",
                    "fetched_at": prev
                        .models_dev_raw
                        .as_ref()
                        .and_then(|v| v.get("fetched_at"))
                        .cloned()
                        .unwrap_or(Value::Null),
                    "error": "failed to persist models.dev snapshot",
                });
            }
            prices.update_snapshot(PriceCatalogSnapshot {
                overrides_raw: prev.overrides_raw.clone(),
                models_dev_raw: Some(next_raw),
            });
            drop(writer);
            let prefixes = vm2_store::cache::table_prefixes(&["settings"]);
            let _ = gw
                .cache
                .invalidate_prefixes_async(&prefixes, Some("models_dev_sync"))
                .await;
            gw.cache.publish_invalidation(&prefixes, Some(&gw.db)).await;
            status
        })
    })
}

fn block<T: Send>(f: impl std::future::Future<Output = T> + Send) -> Option<T> {
    match tokio::runtime::Handle::try_current() {
        Ok(h) if h.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread => {
            Some(tokio::task::block_in_place(|| h.block_on(f)))
        }
        _ => None,
    }
}

fn now_iso() -> String {
    vm2_slot::jscompat_local::time::iso_from_ms(vm2_jscompat::time::now_millis() as i64)
}

fn entry_to_json(e: &PriceCatalogEntry) -> Value {
    json!({
        "platform": e.platform.as_str(),
        "id": e.id,
        "name": e.name,
        "context": e.context,
        "effective": e.effective.as_ref().and_then(|p| serde_json::to_value(p).ok()),
        "source": e.source,
        "version": e.version,
        "mode_sources": e.mode_sources,
        "builtin": e.builtin.as_ref().and_then(|p| serde_json::to_value(p).ok()),
        "models_dev": e.models_dev.as_ref().and_then(|p| serde_json::to_value(p).ok()),
        "override": e.override_raw,
        "override_key": e.override_key,
        "diff": e.diff,
        "in_policy": false,
    })
}

/// P10 `PriceCatalog` backed by `kin-gateway`'s authoritative `gateway_upstream::pricing::PriceCatalog`.
pub struct PanelPrices {
    pub prices: Arc<PriceCatalog>,
    pub store: vm2_store::Store,
    pub gateway_store: Arc<GatewayStore>,
    pub models_dev_url: String,
}

impl PanelPrices {
    pub fn shared(
        prices: Arc<PriceCatalog>,
        store: vm2_store::Store,
        gateway_store: Arc<GatewayStore>,
        env: &vm2_core::EnvMap,
    ) -> Arc<dyn vm2_panel::p10::PriceCatalog> {
        Arc::new(Self {
            prices,
            store,
            gateway_store,
            models_dev_url: models_dev_url(env),
        })
    }

    fn invalidate_settings_cache(&self) {
        let gw = Arc::clone(&self.gateway_store);
        tokio::spawn(async move {
            let prefixes = vm2_store::cache::table_prefixes(&["settings"]);
            let _ = gw
                .cache
                .invalidate_prefixes_async(&prefixes, Some("pricing_update"))
                .await;
            gw.cache.publish_invalidation(&prefixes, Some(&gw.db)).await;
        });
    }
}

#[async_trait::async_trait]
impl vm2_panel::p10::PriceCatalog for PanelPrices {
    fn entries(&self) -> Vec<Value> {
        let now = vm2_jscompat::time::now_millis() as i64;
        self.prices
            .list_catalog(now)
            .iter()
            .map(entry_to_json)
            .collect()
    }

    fn resolve(&self, id: &str) -> Option<Value> {
        let now = vm2_jscompat::time::now_millis() as i64;
        let r = self.prices.resolve_panel_price(id, now)?;
        let oauth_multiplier = gateway_upstream::pricing::channel_billing_multiplier(
            &r.id,
            &PricingChannelContext {
                auth_method: Some("oauth".into()),
                via: None,
            },
        );
        Some(json!({
            "id": r.id,
            "platform": r.platform.as_str(),
            "source": r.source,
            "version": r.version,
            "oauth_multiplier": oauth_multiplier,
            "price": serde_json::to_value(&r.price).unwrap_or(Value::Null),
        }))
    }

    fn models_dev_status(&self) -> Value {
        let snap = self.prices.snapshot();
        match snap.models_dev_raw.as_ref() {
            None => json!({
                "fetched_at": null,
                "status": "never",
                "error": null,
                "models": 0,
            }),
            Some(raw) => {
                let parsed = parse_models_dev_json(raw);
                let count: usize = parsed.by_platform.iter().map(BTreeMap::len).sum();
                json!({
                    "fetched_at": parsed.fetched_at,
                    "status": parsed.status.unwrap_or_else(|| if count > 0 { "ok".into() } else { "empty".into() }),
                    "error": parsed.error,
                    "models": count,
                })
            }
        }
    }

    fn overrides(&self) -> Value {
        let snap = self.prices.snapshot();
        let mut out = Map::with_capacity(snap.overrides_raw.len());
        for (k, v) in &snap.overrides_raw {
            out.insert(k.clone(), v.clone());
        }
        Value::Object(out)
    }

    fn set_override(&self, key: &str, price: &Value) -> Result<(), String> {
        let clean_key = key.trim();
        if clean_key.is_empty() {
            return Err("override key is required".into());
        }
        // Reject unmatchable keys when setting an override (must match `pricing.rs`'s
        // `is_valid_override_key`: `<anthropic|openai|google|*>/<model|*>` in lowercase,
        // not `*/*`). Deleting (`price.is_null()`) still accepts legacy keys so operators can
        // clean up previously persisted malformed entries.
        if !price.is_null() && !is_valid_override_key(clean_key) {
            return Err(
                "invalid override key: expected lowercase <anthropic|openai|google|*>/<model|*> (not */*)"
                    .into(),
            );
        }
        let platform_hint = override_platform_hint(clean_key);

        block(async {
            let _writer = self.prices.lock_settings_writer().await;
            let snap = self.prices.snapshot();
            let next = if price.is_null() {
                None
            } else {
                let validated = validate_price_json(price, platform_hint)?;
                let mut row = validated_override_object(&validated);
                row.insert("updated_at".into(), json!(now_iso()));
                Some(Value::Object(row))
            };

            let saved = self
                .store
                .settings()
                .set_price_override(
                    SETTINGS_KEY_OVERRIDES,
                    clean_key,
                    snap.overrides_raw.get(clean_key),
                    next.as_ref(),
                )
                .await
                .map_err(|e| {
                    tracing::warn!(error = %e, "[pricing] price override not persisted");
                    "price_catalog_unavailable"
                })?;
            let seq = self.prices.begin_refresh();
            let Some(saved) = saved else {
                let latest = self
                    .store
                    .settings()
                    .read_entry(SETTINGS_KEY_OVERRIDES)
                    .await
                    .map_err(|_| "price_catalog_unavailable")?;
                self.prices.commit_settings_json(
                    seq,
                    Some(&latest.value),
                    snap.models_dev_raw.as_ref(),
                );
                return Err("image_config_conflict".to_owned());
            };
            self.prices
                .commit_settings_json(seq, Some(&saved), snap.models_dev_raw.as_ref());
            self.invalidate_settings_cache();
            Ok(())
        })
        .ok_or("price override persistence requires a multithreaded runtime")?
    }

    async fn sync_models_dev(&self) -> Value {
        let apply = models_dev_apply(
            self.prices.clone(),
            self.store.clone(),
            self.gateway_store.clone(),
        );
        let mut sync = vm2_jobports::catalog::CatalogSync::new(apply);
        sync.url = self.models_dev_url.clone();
        sync.models_dev().await
    }
}

fn override_platform_hint(clean_key: &str) -> Option<PricingPlatform> {
    clean_key
        .split_once('/')
        .and_then(|(p, id)| {
            PricingPlatform::from_key(p)
                .or_else(|| gateway_upstream::pricing::platform_of_model(id))
        })
        .or_else(|| gateway_upstream::pricing::platform_of_model(clean_key))
}

fn validated_override_object(spec: &ModelPriceSpec) -> Map<String, Value> {
    let mut out = Map::new();
    out.insert("input".into(), json!(spec.input));
    out.insert("output".into(), json!(spec.output));
    out.insert("cache_read".into(), json!(spec.cache_read));
    out.insert("cache_5m".into(), json!(spec.cache_5m));
    out.insert("cache_1h".into(), json!(spec.cache_1h));
    if !spec.tiers.is_empty() {
        let tiers: Vec<Value> = spec
            .tiers
            .iter()
            .map(|t| {
                if t.unpriced {
                    json!({ "above": t.above, "unpriced": true })
                } else {
                    json!({
                        "above": t.above,
                        "input": t.input,
                        "output": t.output,
                        "cache_read": t.cache_read,
                        "cache_5m": t.cache_5m,
                        "cache_1h": t.cache_1h,
                    })
                }
            })
            .collect();
        out.insert("tiers".into(), Value::Array(tiers));
    }
    if !spec.modes.is_empty() {
        let mut modes = Map::new();
        for (k, v) in &spec.modes {
            modes.insert(k.clone(), Value::Object(validated_override_object(v)));
        }
        out.insert("modes".into(), Value::Object(modes));
    }
    if let Some(rates) = spec.per_call {
        out.insert("per_call".into(), json!(rates));
    }
    if let Some(img) = spec.image {
        out.insert(
            "image".into(),
            json!({
                "input": img.input,
                "output": img.output,
                "cache_read": img.cache_read,
            }),
        );
    }
    out
}

fn parse_json_column(val: &Value) -> Option<Value> {
    match val {
        Value::Null => None,
        Value::String(s) => {
            let trimmed = s.trim();
            if trimmed.is_empty() {
                None
            } else {
                serde_json::from_str::<Value>(trimmed).ok()
            }
        }
        other => Some(other.clone()),
    }
}

/// `vm2_panel::usage::PriceEngine` over the shared `gateway_upstream::pricing::PriceCatalog`
/// so `POST /api/panel/pricing/reprice` uses the exact same pricing rules as the data plane.
pub struct GatewayPriceEngine(pub Arc<PriceCatalog>);

impl PriceEngine for GatewayPriceEngine {
    fn cost_columns(&self, row: &Value, model: &str, at_ms: i64) -> CostColumns {
        let mut input = UnifiedPricingInput::from_wire_usage_json(row);
        if let Some(ws) = row
            .get("web_search_requests")
            .and_then(Value::as_u64)
            .and_then(|v| u32::try_from(v).ok())
        {
            input.web_search_requests = ws;
        }
        if let Some(sp) = row
            .get("speed")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            input.speed = Some(sp.to_owned());
        }
        if let Some(tier) = row
            .get("service_tier")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            input.service_tier = Some(tier.to_owned());
        }
        if let Some(via) = row
            .get("via")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            if via.to_ascii_lowercase().starts_with("codex") {
                let has_fast_alias = [
                    Some(model),
                    row.get("requested_model").and_then(Value::as_str),
                    row.get("model").and_then(Value::as_str),
                    row.get("upstream_model").and_then(Value::as_str),
                ]
                .into_iter()
                .flatten()
                .any(|m| {
                    gateway_platform::codex_oauth::resolve_codex_fast_alias(m)
                        .1
                        .is_some()
                });
                if has_fast_alias {
                    input.service_tier = Some("priority".to_owned());
                }
            }
            input.channel = PricingChannelContext {
                via: Some(via.to_owned()),
                auth_method: row
                    .get("auth_method")
                    .and_then(Value::as_str)
                    .map(str::to_owned),
            };
        }
        let only =
            row.get("protocol").and_then(Value::as_str).map(str::trim) == Some("openai.images");
        let raw_image_usage = row.get("image_usage").filter(|v| match v {
            Value::Null => false,
            Value::String(s) => !s.trim().is_empty(),
            _ => true,
        });
        if raw_image_usage.is_some() || only {
            let img_model = row
                .get("image_model")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned);
            let img_model = img_model.or_else(|| only.then(|| model.to_owned()));
            let parsed_img = raw_image_usage
                .and_then(parse_json_column)
                .unwrap_or(Value::Null);
            input.image = Some(ImageUsageInput::from_usage_json(
                &parsed_img,
                img_model,
                only,
            ));
        }
        if let Some(raw_adv) = row.get("advisor_usage").filter(|v| !v.is_null()) {
            if let Some(val) = parse_json_column(raw_adv) {
                let wrapped = match val {
                    Value::Array(_) => json!({ "advisor_usage": val }),
                    Value::Object(_) => val,
                    _ => Value::Null,
                };
                let parsed = advisor_usage_from_iterations_json(&wrapped);
                if !parsed.is_empty() {
                    input.advisor_usage = parsed;
                }
            }
        } else if let Some(raw_iters) = row.get("iterations").filter(|v| !v.is_null()) {
            if let Some(val) = parse_json_column(raw_iters) {
                let wrapped = match val {
                    Value::Array(_) => json!({ "iterations": val }),
                    Value::Object(_) => val,
                    _ => Value::Null,
                };
                let parsed = advisor_usage_from_iterations_json(&wrapped);
                if !parsed.is_empty() {
                    input.advisor_usage = parsed;
                }
            }
        }
        let mut cols = self.0.cost_columns_from_usage(model, &input, at_ms);
        if cols.pricing_model == UNPRICED_MODEL || cols.total_cost.is_none() {
            for key in ["upstream_model", "model", "requested_model"] {
                let Some(candidate) = row
                    .get(key)
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty() && *s != model)
                else {
                    continue;
                };
                let alt = self.0.cost_columns_from_usage(candidate, &input, at_ms);
                if alt.pricing_model != UNPRICED_MODEL && alt.total_cost.is_some() {
                    cols = alt;
                    break;
                }
            }
        }
        CostColumns {
            input_cost: cols.input_cost,
            output_cost: cols.output_cost,
            cache_read_cost: cols.cache_read_cost,
            cache_creation_cost: cols.cache_creation_cost,
            web_search_cost: cols.web_search_cost,
            image_cost: cols.image_cost,
            advisor_cost: cols.advisor_cost,
            total_cost: cols.total_cost,
            pricing_model: cols.pricing_model,
            price_source: cols.price_source,
            price_version: cols.price_version,
            long_context: cols.long_context,
        }
    }
}

// ------------------------------------------------------------------------------ scope slots

fn is_gemini_slot(raw: &Value) -> bool {
    raw.get("gemini").is_some()
        || raw.get("node_type").and_then(Value::as_str) == Some("gemini_env")
        || ["platform", "family"].iter().any(|k| {
            raw.get(k)
                .and_then(Value::as_str)
                .is_some_and(|v| matches!(v.to_ascii_lowercase().as_str(), "gemini" | "google"))
        })
}

/// A slot file as the risk scope reads it: the panel summary plus account id, platform and quota.
/// The panel inventory and the data plane both use it, so they agree on platform and plan.
pub fn scope_slot(raw: &Value, unified: Option<&Value>, now: f64) -> Value {
    let mut summary = vm2_panel::handlers::slots::summary::summarize_vm(raw, now);
    if let Value::Object(m) = &mut summary {
        let account_id = if is_gemini_slot(raw) {
            m.insert("platform".into(), "google".into());
            m.insert("family".into(), "gemini".into());
            raw.pointer("/gemini/account_id")
                .or_else(|| raw.pointer("/gemini/email"))
        } else {
            raw.pointer("/codex/chatgpt_account_id")
                .or_else(|| raw.pointer("/claude/account_uuid"))
        };
        m.insert(
            "account_id".into(),
            account_id
                .or_else(|| raw.get("account_id"))
                .cloned()
                .unwrap_or(Value::Null),
        );
        m.insert("quota".into(), unified.cloned().unwrap_or(Value::Null));
    }
    summary
}

/// The risk page's scope inventory slots (`jevScopeInventory`).
pub struct ScopeSlots {
    pub vm_store: Arc<vm2_slot::vm_file::VmStore>,
    pub state: std::sync::OnceLock<vm2_panel::PanelState>,
}

#[async_trait::async_trait]
impl vm2_panel::p5::ScopeVms for ScopeSlots {
    async fn vms_with_quota(&self) -> Vec<Value> {
        let snap = match self.state.get().and_then(|s| s.p10.clone()) {
            Some(d) => d.accounts.snapshot().await,
            None => Value::Object(Map::new()),
        };
        let now = vm2_jscompat::time::now_millis();
        // The environment list knows the plan of a Gemini slot; its slot file does not.
        let envs = self.gemini_envs().await;
        vm2_slot::vm_file::scan_vm_records(&self.vm_store.vms_dir())
            .0
            .iter()
            .map(|(_, vm)| {
                let full = vm2_slot::json_bridge::to_serde(
                    &vm2_slot::jscompat_local::json::JsValue::Object(vm.clone()),
                );
                let summary = vm2_panel::handlers::slots::summary::summarize_vm(&full, now);
                let quota = vm2_panel::p10::pools::find_account_in(&snap, &summary)
                    .and_then(|a| a.get("unified"))
                    .filter(|u| vm2_panel::handlers::slots::js::truthy(Some(u)));
                scope_slot(&full, quota, now)
            })
            .filter(|slot| {
                slot["platform"] != "google" || !envs.iter().any(|env| env["id"] == slot["id"])
            })
            .collect()
    }

    async fn gemini_envs(&self) -> Vec<Value> {
        self.state
            .get()
            .and_then(|s| s.p10.clone())
            .map(|d| d.pool_live.gemini_envs())
            .unwrap_or_default()
    }
}

// ------------------------------------------------------------------------------ outbound profile

/// P7's `RoutingView` = `buildOutboundProfile(ctx.routingConfig)` backed by `gateway-proto`'s
/// three-tier `SpecRegistry` (zero `vm2-dataplane` dependency), plus cached client release views.
pub struct OutboundProfile {
    pub routing: Arc<dyn Fn() -> Value + Send + Sync>,
    pub spec_registry: Arc<SpecRegistry>,
    pub client_releases: Option<Arc<crate::cp_wire::client_releases::ClientReleaseTracker>>,
}

const SAMPLE_MODEL: &str = "claude-opus-5-5";

fn is_legacy_haiku(model: &str) -> bool {
    let lower = model.trim().to_ascii_lowercase();
    lower.contains("haiku-3") || lower.contains("3-5-haiku") || lower.contains("3-haiku")
}

#[async_trait::async_trait]
impl vm2_panel::p7::RoutingView for OutboundProfile {
    fn outbound_profile(&self) -> Value {
        let routing = (self.routing)();
        let js = vm2_slot::json_bridge::from_serde(&routing);
        let preset = vm2_slot::kernel_config::resolve_slot_persona_preset(
            &vm2_slot::jscompat_local::json::JsValue::Object(Default::default()),
            &js,
        );
        let cli_version = vm2_slot::kernel_config::profile_cli_version(preset);
        let entrypoint = vm2_slot::kernel_config::cc_entrypoint_from_routing(&js);
        let spec = self.spec_registry.spec();
        let beta_key = if is_legacy_haiku(SAMPLE_MODEL) {
            "haiku_legacy"
        } else {
            "default"
        };
        let betas = spec
            .wire_defaults
            .default_betas
            .get(beta_key)
            .or_else(|| spec.wire_defaults.default_betas.get("default"))
            .map(|list| list.join(","))
            .unwrap_or_default();
        let ua = format!("claude-cli/{cli_version} (external, {entrypoint})");
        json!({
            "preset": preset,
            "cli_version": cli_version,
            "cc_entrypoint": entrypoint,
            "user_agent": ua,
            "anthropic_beta": betas,
            "beta_sample_model": SAMPLE_MODEL,
        })
    }

    async fn client_releases(&self) -> Value {
        let routing = (self.routing)();
        match &self.client_releases {
            Some(tracker) => tracker.panel_payload(&routing),
            None => gateway_risk::client_release_guard::build_client_releases_payload(
                None,
                &routing,
                vm2_jscompat::time::now_millis() as i64,
            ),
        }
    }

    async fn refresh_client_releases(&self) -> Value {
        let routing = (self.routing)();
        match &self.client_releases {
            Some(tracker) => {
                let snap = tracker.refresh().await;
                gateway_risk::client_release_guard::build_client_releases_payload(
                    Some(&snap),
                    &routing,
                    vm2_jscompat::time::now_millis() as i64,
                )
            }
            None => gateway_risk::client_release_guard::build_client_releases_payload(
                None,
                &routing,
                vm2_jscompat::time::now_millis() as i64,
            ),
        }
    }
}

/// Leader startup hydration: backfill missing lifecycle owner IDs and bootstrap the env admin
/// (`KIN_ADMIN_USER` / `KIN_ADMIN_PASSWORD`) into PG `users` before anyone signs in.
pub async fn boot(store: &vm2_store::Store, state: &vm2_panel::PanelState) {
    if let Err(e) = store
        .credential_lifecycles()
        .backfill_missing_owner_user_ids()
        .await
    {
        tracing::warn!(error = %e, "[lifecycle] owner backfill failed");
    }
    let admin = &state.config.admin;
    if admin.password.is_empty() {
        return;
    }
    let _ = vm2_panel::auth::bootstrap_env_admin(
        state,
        &admin.username,
        &admin.password,
        vm2_jscompat::time::now_millis() as i64,
    )
    .await;
    // Host-side recovery for #4436: an install still on the public factory password can no longer
    // sign in, so a new VM2API_ADMIN_PASSWORD in the 0600 .env plus a restart rotates it here.
    vm2_panel::auth::rotate_public_default_admin_password(state).await;
}

/// Per-slot active lifecycle summaries for `/api/panel/vms`, and the slots whose billing restarted
/// with a change of tenant and when that was (`None`: the change is not recorded yet). A lifecycle
/// that still names another owner is not shown as the slot's.
pub async fn slot_lifecycles(
    store: &vm2_store::Store,
    records: &[Value],
) -> Option<(
    std::collections::HashMap<String, Value>,
    std::collections::HashMap<String, Option<i64>>,
)> {
    use vm2_panel::handlers::slots::js::date_parse;
    let mut ids: Vec<String> = Vec::new();
    let mut slots = std::collections::HashMap::new();
    for r in records {
        if let Some(id) = clean(r.get("id")) {
            if !ids.contains(&id) {
                slots.insert(id.clone(), r);
                ids.push(id);
            }
        }
    }
    let repo = store.credential_lifecycles();
    let mut found = repo.list_active_by_slots(&ids).await.ok()?;
    let changes = repo.owner_changes_by_slot(&ids).await.ok()?;
    let mut restarted = std::collections::HashMap::new();
    for (id, slot) in slots {
        let owner = clean(slot.get("owner_user_id"));
        let foreign = found.get(&id).is_some_and(|l| {
            super::owner_change::owned_by_another(l.owner_user_id.as_deref(), owner.as_deref())
        });
        if foreign {
            found.remove(&id);
        }
        // Slot ids are reused: a change from before this slot was created is not about it.
        let created = clean(slot.get("created_at")).and_then(|at| date_parse(&at));
        let changed = changes
            .get(&id)
            .map(|at| date_parse(at))
            .filter(|at| *at >= created);
        if foreign || changed.is_some() {
            let at = changed.flatten().filter(|_| !foreign);
            restarted.insert(id, at.map(|ms| ms as i64));
        }
    }
    let now = vm2_jscompat::time::now_millis();
    Some((
        ids.into_iter()
            .map(|id| {
                let v = found
                    .get(&id)
                    .and_then(|l| serde_json::to_value(l).ok())
                    .and_then(|row| {
                        vm2_panel::handlers::slots::lifecycle_view::format_lifecycle_summary(
                            &row, now,
                        )
                    })
                    .unwrap_or(Value::Null);
                (id, v)
            })
            .collect(),
        restarted,
    ))
}

/// Slot drawer lifecycle detail (`credential_lifecycle` / `credential_aggregate` / `credential_history`).
pub async fn slot_lifecycle_detail(
    store: &vm2_store::Store,
    slot_id: &str,
    now_ms: f64,
) -> Option<Value> {
    use vm2_panel::handlers::slots::lifecycle_view::format_lifecycle_summary;
    let canonical = clean(Some(&Value::String(slot_id.to_owned())))?;
    let repo = store.credential_lifecycles();
    let to_v =
        |l: &vm2_store::repos::credential_lifecycles::Lifecycle| serde_json::to_value(l).ok();
    let active = repo.get_active_by_slot(&canonical).await.ok()?;
    let active_v = active.as_ref().and_then(to_v);
    let credential_lifecycle = active_v
        .as_ref()
        .and_then(|r| format_lifecycle_summary(r, now_ms))
        .unwrap_or(Value::Null);
    let mut rows: Vec<Value> = repo
        .list_by_slot(&canonical, false, Some(50.0), None)
        .await
        .ok()?
        .iter()
        .filter_map(to_v)
        .collect();
    rows.sort_by(|a, b| {
        let (x, y) = (
            a.get("loaded_at").and_then(Value::as_str).unwrap_or(""),
            b.get("loaded_at").and_then(Value::as_str).unwrap_or(""),
        );
        y.cmp(x)
    });
    rows.truncate(50);
    let history: Vec<Value> = rows
        .iter()
        .map(|r| format_lifecycle_summary(r, now_ms).unwrap_or(Value::Null))
        .collect();
    let agg_key = active
        .as_ref()
        .map(|a| a.credential_key.clone())
        .filter(|k| !k.is_empty())
        .or_else(|| {
            history
                .first()
                .and_then(|h| h.get("credential_key"))
                .and_then(Value::as_str)
                .filter(|k| !k.is_empty())
                .map(str::to_owned)
        });
    let credential_aggregate = match agg_key {
        None => Value::Null,
        Some(key) => {
            let db = repo.aggregate_by_credential_key(&key).await.ok()?;
            match db {
                None => Value::Null,
                Some(mut agg) => {
                    let mut seen = std::collections::HashSet::new();
                    let mut open_ms = 0i64;
                    for l in repo.list_active(None).await.ok()? {
                        if !seen.insert(l.slot_id.clone()) || l.credential_key != key {
                            continue;
                        }
                        let since = l
                            .active_since
                            .as_deref()
                            .filter(|s| !s.is_empty())
                            .and_then(vm2_panel::handlers::slots::js::date_parse)
                            .filter(|n| n.is_finite());
                        if let Some(s) = since
                            && l.status == "active"
                            && now_ms > s
                        {
                            open_ms += (now_ms - s).floor() as i64;
                        }
                    }
                    if open_ms > 0 {
                        let cur = agg.get("active_ms").and_then(Value::as_i64).unwrap_or(0);
                        agg["active_ms"] = Value::from(cur + open_ms);
                    }
                    agg
                }
            }
        }
    };
    Some(json!({
        "credential_lifecycle": credential_lifecycle,
        "credential_aggregate": credential_aggregate,
        "credential_history": history,
    }))
}

/// Prefetch PG `slot_identities` for the slot list.
pub async fn slot_identity_map(
    store: &vm2_store::Store,
    records: &[Value],
) -> Option<std::collections::HashMap<String, Value>> {
    let ids: Vec<String> = records.iter().filter_map(|r| clean(r.get("id"))).collect();
    let found = store.slot_identities().list_by_ids(&ids).await.ok()?;
    Some(
        ids.into_iter()
            .filter_map(|id| {
                let i = found.get(&id)?;
                Some((
                    id,
                    json!({
                        "slot_id": i.slot_id,
                        "raw_id": i.raw_id,
                        "provider": i.provider,
                        "slot_seq": i.slot_seq,
                        "slot_code": i.slot_code,
                        "email": i.email,
                        "display_name": i.display_name,
                        "active": i.active,
                        "created_at": i.created_at,
                        "updated_at": i.updated_at,
                    }),
                ))
            })
            .collect(),
    )
}

/// `GET /api/panel/persona/preview-vars` backed by `vm2-sched-helpers`.
pub struct PersonaPreviewVars;

impl vm2_panel::p10::PersonaPreview for PersonaPreviewVars {
    fn preview_vars(&self, timezone: &str, model: &str) -> Option<Value> {
        Some(vm2_sched_helpers::dataplane::persona_preview::persona_preview_vars(timezone, model))
    }
}

/// `getUsageHistoryBackfill()`: the settings row of the one-time backfill (`None` before it ran).
pub async fn usage_history(store: &vm2_store::Store) -> Option<Value> {
    store
        .settings()
        .get(USAGE_HISTORY_BACKFILL_KEY)
        .await
        .ok()
        .flatten()
        .filter(Value::is_object)
}

#[cfg(test)]
mod tests {
    use super::*;
    use vm2_panel::p10::PriceCatalog as _;
    use vm2_store::jscompat_local::json_stringify;

    async fn with_price_store(test: impl AsyncFnOnce(&PanelPrices)) {
        let base = gateway_store::test_pg_url().unwrap();
        let schema = format!(
            "prices_{}_{}",
            std::process::id(),
            uuid::Uuid::new_v4().simple()
        );
        let sep = if base.contains('?') { '&' } else { '?' };
        let root = std::env::temp_dir().join(&schema);
        std::fs::create_dir_all(&root).unwrap();
        let gateway_store = Arc::new(
            GatewayStore::open(&gateway_store::StoreConfig {
                project_root: root.clone(),
                data_dir: root.clone(),
                routing_file: root.join("routing.json"),
                db_driver: gateway_store::DbBackend::Postgres,
                database_url: Some(format!("{base}{sep}options=-csearch_path%3D{schema}")),
                pg_pool_max: 4,
                ..Default::default()
            })
            .await
            .unwrap(),
        );
        let store = vm2_store::Store::from_gateway(&gateway_store);
        let client = store.db().write().await.unwrap();
        client.batch_execute(&format!("CREATE SCHEMA {schema}; CREATE TABLE settings (key TEXT PRIMARY KEY, value TEXT NOT NULL, updated_at TEXT)")).await.unwrap();
        let panel = PanelPrices {
            prices: Arc::new(PriceCatalog::new()),
            store,
            gateway_store,
            models_dev_url: String::new(),
        };
        test(&panel).await;
        client
            .batch_execute(&format!("DROP SCHEMA {schema} CASCADE"))
            .await
            .unwrap();
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[ignore = "requires VM2API_TEST_PG_URL"]
    async fn price_pg_rejects_invalid_override_keys_but_allows_legacy_deletion() {
        with_price_store(async |panel| {
            let carbon = panel.resolve("gemini-4-carbon-high").unwrap();
            assert_eq!(carbon["oauth_multiplier"], 3.0);
            assert_eq!(panel.resolve("gpt-5.4").unwrap()["oauth_multiplier"], 1.0);
            let price = json!({"input": 1, "output": 2, "cache_read": 0.1});
            for key in ["fake-model", "openai/FAKE", "*/*"] {
                assert!(panel.set_override(key, &price).is_err(), "{key}");
            }
            let settings = panel.store.settings();
            assert!(
                !settings
                    .read_entry(SETTINGS_KEY_OVERRIDES)
                    .await
                    .unwrap()
                    .found
            );
            let legacy = json!({"fake-model": price});
            settings.set(SETTINGS_KEY_OVERRIDES, &legacy).await.unwrap();
            panel.prices.update_from_settings_json(Some(&legacy), None);
            panel.set_override("fake-model", &Value::Null).unwrap();
            assert_eq!(
                settings
                    .read_entry(SETTINGS_KEY_OVERRIDES)
                    .await
                    .unwrap()
                    .value,
                json!({})
            );
        })
        .await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[ignore = "requires VM2API_TEST_PG_URL"]
    async fn price_pg_failed_override_keeps_committed_snapshot() {
        with_price_store(async |panel| {
            let price = json!({"input": 1, "output": 2, "cache_read": 0.1});
            panel.set_override("openai/fake-model", &price).unwrap();
            let before = panel.overrides();
            assert_eq!(before["openai/fake-model"]["input"], 1.0);
            panel
                .store
                .db()
                .write()
                .await
                .unwrap()
                .batch_execute(
                    "ALTER TABLE settings ADD CONSTRAINT reject_write CHECK (false) NOT VALID",
                )
                .await
                .unwrap();
            assert!(
                panel
                    .set_override("openai/fake-model", &Value::Null)
                    .is_err()
            );
            assert_eq!(panel.overrides(), before);
            let stored = panel
                .store
                .settings()
                .read_entry(SETTINGS_KEY_OVERRIDES)
                .await
                .unwrap();
            // Settings use JS number formatting (1.0 serializes as 1).
            assert_eq!(json_stringify(&stored.value), json_stringify(&before));
        })
        .await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[ignore = "requires VM2API_TEST_PG_URL"]
    async fn price_pg_failed_models_dev_keeps_committed_snapshot() {
        with_price_store(async |panel| {
            let apply = models_dev_apply(
                panel.prices.clone(),
                panel.store.clone(),
                panel.gateway_store.clone(),
            );
            assert_eq!(apply(Ok(json!({}))).await["ok"], true);
            let before = panel.prices.snapshot().models_dev_raw.clone().unwrap();
            panel
                .store
                .db()
                .write()
                .await
                .unwrap()
                .batch_execute(
                    "ALTER TABLE settings ADD CONSTRAINT reject_write CHECK (false) NOT VALID",
                )
                .await
                .unwrap();
            let status = apply(Ok(
                json!({"openai": {"models": {"fake-model": {"name": "fake"}}}}),
            ))
            .await;
            assert_eq!(status["ok"], false);
            assert_eq!(status["fetched_at"], before["fetched_at"]);
            assert_eq!(
                panel.prices.snapshot().models_dev_raw.as_ref(),
                Some(&before)
            );
            assert_eq!(
                panel
                    .store
                    .settings()
                    .read_entry(SETTINGS_KEY_MODELS_DEV)
                    .await
                    .unwrap()
                    .value,
                before
            );
        })
        .await;
    }

    #[tokio::test]
    #[ignore = "requires VM2API_TEST_PG_URL"]
    async fn price_pg_unavailable_blocking_bridge_cannot_publish() {
        with_price_store(async |panel| {
            let price = json!({"input": 1, "output": 2, "cache_read": 0.1});
            assert!(panel.set_override("openai/fake-model", &price).is_err());
            assert_eq!(panel.overrides(), json!({}));
        })
        .await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[ignore = "requires VM2API_TEST_PG_URL"]
    async fn price_pg_concurrent_updates_preserve_both_layers() {
        with_price_store(async |panel| {
            let apply = models_dev_apply(
                panel.prices.clone(),
                panel.store.clone(),
                panel.gateway_store.clone(),
            );
            let mut writes = tokio::task::JoinSet::new();
            for index in 0..4 {
                let writer = PanelPrices::shared(
                    panel.prices.clone(),
                    panel.store.clone(),
                    panel.gateway_store.clone(),
                    &Default::default(),
                );
                writes.spawn_blocking(move || {
                    let price = json!({"input": 1, "output": 2, "cache_read": 0.1});
                    writer
                        .set_override(&format!("openai/fake-{index}"), &price)
                        .unwrap();
                });
            }
            assert_eq!(apply(Ok(json!({}))).await["ok"], true);
            writes.join_all().await;
            let settings = panel.store.settings();
            assert_eq!(panel.overrides().as_object().unwrap().len(), 4);
            let stored = settings.read_entry(SETTINGS_KEY_OVERRIDES).await.unwrap();
            assert_eq!(
                json_stringify(&stored.value),
                json_stringify(&panel.overrides())
            );
            assert_eq!(
                settings
                    .read_entry(SETTINGS_KEY_MODELS_DEV)
                    .await
                    .unwrap()
                    .value,
                panel.prices.snapshot().models_dev_raw.clone().unwrap()
            );
        })
        .await;
    }

    fn close(a: f64, b: f64) {
        assert!((a - b).abs() < 1e-9, "expected {a} == {b}");
    }

    #[test]
    fn image_price_overrides_round_trip_without_losing_search_or_modality() {
        let value = json!({"input":0.5,"output":3,"cache_read":0,"image":{"input":0.5,"output":60,"cache_read":0},"per_call":{"image_request":0.07,"image_output":0.03,"web_search":0.01}});
        let price = validate_price_json(&value, Some(PricingPlatform::Google)).unwrap();
        let saved = Value::Object(validated_override_object(&price));
        assert_eq!(saved["per_call"], value["per_call"]);
        assert_eq!(
            validate_price_json(&saved, Some(PricingPlatform::Google)).unwrap(),
            price
        );
        let catalog = PriceCatalog::new();
        catalog
            .update_from_settings_json(Some(&json!({"google/gemini-3.1-flash-image":saved})), None);
        assert_eq!(
            catalog
                .resolve_price("gemini-3.1-flash-image", 0)
                .unwrap()
                .price,
            price
        );
    }

    #[test]
    fn override_platform_hint_splits_on_slash_for_wildcard_cache_write_defaults() {
        assert_eq!(
            override_platform_hint("anthropic/*"),
            Some(PricingPlatform::Anthropic)
        );
        assert_eq!(
            override_platform_hint("google/*"),
            Some(PricingPlatform::Google)
        );
        assert_eq!(
            override_platform_hint("openai/*"),
            Some(PricingPlatform::OpenAi)
        );
        assert_eq!(
            override_platform_hint("*/claude-sonnet-5"),
            Some(PricingPlatform::Anthropic)
        );
        assert_eq!(
            override_platform_hint("*/gemini-4-neon"),
            Some(PricingPlatform::Google)
        );

        let ant = validate_price_json(
            &json!({ "input": 4.0, "output": 20.0, "cache_read": 0.4 }),
            override_platform_hint("anthropic/*"),
        )
        .unwrap();
        let ant_obj = validated_override_object(&ant);
        close(ant_obj["cache_5m"].as_f64().unwrap(), 5.0);
        close(ant_obj["cache_1h"].as_f64().unwrap(), 8.0);

        let goo = validate_price_json(
            &json!({ "input": 3.0, "output": 15.0, "cache_read": 0.15 }),
            override_platform_hint("google/*"),
        )
        .unwrap();
        let goo_obj = validated_override_object(&goo);
        close(goo_obj["cache_5m"].as_f64().unwrap(), 3.0);
        close(goo_obj["cache_1h"].as_f64().unwrap(), 3.0);
    }

    #[test]
    fn gateway_price_engine_parses_pg_json_strings_for_advisor_image_and_model_fallback() {
        let cat = Arc::new(PriceCatalog::new());
        let engine = GatewayPriceEngine(cat);

        // 1. PG TEXT JSON string `advisor_usage` is parsed and priced (not zeroed)
        let adv_json = serde_json::to_string(&json!([
            {
                "model": "claude-opus-5-5",
                "iterations": 2,
                "input_tokens": 1000,
                "output_tokens": 100
            }
        ]))
        .unwrap();
        let adv_row = json!({
            "upstream_model": "claude-sonnet-5",
            "model": "claude-sonnet-5",
            "input_tokens": 1000,
            "output_tokens": 200,
            "advisor_usage": adv_json,
        });
        let adv_cols = engine.cost_columns(&adv_row, "claude-sonnet-5", 0);
        assert_eq!(adv_cols.pricing_model, "claude-sonnet-5");
        let expected_adv = (1000.0 * 4.0 + 100.0 * 20.0) / 1e6;
        close(adv_cols.advisor_cost.expect("advisor_cost"), expected_adv);
        let expected_base = (1000.0 * 2.0 + 200.0 * 10.0) / 1e6;
        close(
            adv_cols.total_cost.expect("total_cost"),
            expected_base + expected_adv,
        );

        // 2. PG TEXT JSON string `image_usage` on mixed Responses row
        let img_json = serde_json::to_string(&json!({
            "input_tokens": 300,
            "output_tokens": 1000,
            "total_tokens": 1300,
            "input_tokens_details": {
                "text_tokens": 100,
                "image_tokens": 200,
                "cached_tokens": 0
            },
            "output_tokens_details": {
                "image_tokens": 1000,
                "text_tokens": 0
            }
        }))
        .unwrap();
        let mixed_row = json!({
            "protocol": "openai.responses",
            "upstream_model": "gpt-6-luna",
            "input_tokens": 1000,
            "output_tokens": 100,
            "image_model": "gpt-image-2.5-flare",
            "image_usage": img_json,
            "image_input_tokens": 300,
            "image_output_tokens": 1000,
        });
        let mixed_cols = engine.cost_columns(&mixed_row, "gpt-6-luna", 0);
        assert_eq!(mixed_cols.pricing_model, "gpt-6-luna");
        close(mixed_cols.image_cost.expect("image_cost"), 0.0321);
        close(
            mixed_cols.total_cost.expect("total_cost"),
            (1000.0 * 0.1 + 100.0 * 0.5) / 1e6 + 0.0321,
        );

        // 3. Dedicated `openai.images` row bills image alone
        let img_only_row = json!({
            "protocol": "openai.images",
            "upstream_model": "gpt-image-2.5-sunburst",
            "input_tokens": 0,
            "output_tokens": 0,
            "image_model": "gpt-image-2.5-sunburst",
            "image_usage": img_json,
            "image_input_tokens": 300,
            "image_output_tokens": 1000,
        });
        let only_cols = engine.cost_columns(&img_only_row, "gpt-image-2.5-sunburst", 0);
        assert_eq!(only_cols.pricing_model, "gpt-image-2.5-sunburst");
        close(only_cols.input_cost.unwrap(), 0.0);
        close(only_cols.image_cost.expect("image_cost"), 0.0321);
        close(only_cols.total_cost.expect("total_cost"), 0.0321);

        // 4. Model fallback: unpriced `upstream_model` falls back to `model` -> `requested_model`
        let fb_row = json!({
            "upstream_model": "custom-unpriced-vendor-id",
            "model": "another-unpriced-alias",
            "requested_model": "claude-sonnet-5",
            "input_tokens": 1000,
            "output_tokens": 200,
        });
        let fb_cols = engine.cost_columns(&fb_row, "custom-unpriced-vendor-id", 0);
        assert_eq!(fb_cols.pricing_model, "claude-sonnet-5");
        close(fb_cols.total_cost.expect("total_cost"), expected_base);

        // 5. Historical Codex `-fast` row with stale `service_tier = "standard"` reprices at priority.
        let codex_fast_row = json!({
            "via": "codex-kernel",
            "requested_model": "gpt-5.5-fast",
            "model": "gpt-5.5-fast",
            "upstream_model": "gpt-5.5",
            "service_tier": "standard",
            "input_tokens": 100_000,
            "output_tokens": 10_000,
            "cache_read_tokens": 20_000,
        });
        let fast_cols = engine.cost_columns(&codex_fast_row, "gpt-5.5", 0);
        assert_eq!(fast_cols.pricing_model, "gpt-5.5");
        close(fast_cols.total_cost.expect("total_cost"), 2.025);
    }

    #[test]
    fn override_key_guard() {
        assert!(is_valid_override_key("openai/gpt-6.3-astra"));
        assert!(is_valid_override_key("openai/*"));
        assert!(is_valid_override_key("*/gpt-6.3-astra"));
        assert!(!is_valid_override_key("gpt-6.3-astra"));
        assert!(!is_valid_override_key("openai/GPT-6.3-Astra"));
        assert!(!is_valid_override_key("*/*"));
    }

    #[test]
    fn codex_slot_account_id_parity() {
        let tmp = std::env::temp_dir();
        let codex_vm = json!({
            "id": "vm-07",
            "platform": "openai",
            "codex": { "chatgpt_account_id": "acct-codex-7" }
        });
        assert_eq!(
            crate::cp_wire::panel::slot_account_id(&codex_vm, &tmp, "vm-07"),
            "acct-codex-7"
        );
        let codex_no_acct = json!({ "id": "vm-08", "platform": "openai", "codex": {} });
        assert_eq!(
            crate::cp_wire::panel::slot_account_id(&codex_no_acct, &tmp, "vm-08"),
            "vm-08"
        );
        let fallback = json!({
            "platform": "openai",
            "codex": {"chatgpt_account_id": null, "account_id": " "},
            "org_uuid": "fake-org"
        });
        assert_eq!(
            crate::cp_wire::panel::slot_account_id(&fallback, &tmp, "vm-08"),
            "fake-org"
        );
    }

    #[test]
    fn live_evidence_config_preserves_env_override() {
        // Live evidence config tracks routing updates while honoring KIN_EVIDENCE_ENABLED override.
        let doc = Arc::new(parking_lot::RwLock::new(json!({
            "evidence": { "enabled": false, "pin_days": 45, "max_body_mb": 32 }
        })));
        let doc_reader = Arc::clone(&doc);
        let env = vm2_core::EnvMap::from_pairs([("KIN_EVIDENCE_ENABLED", "1")]);
        let ev = evidence_store(
            std::path::Path::new("/tmp/vm2-ev-test"),
            &env,
            &doc.read(),
            None,
            Some(Arc::new(move || doc_reader.read().clone())),
        );
        let c1 = ev.effective_config();
        assert_eq!(
            c1["enabled"],
            json!(true),
            "env override must force enabled=true"
        );
        assert_eq!(c1["pin_days"], json!(45));
        assert_eq!(c1["max_body_mb"], json!(32));

        *doc.write() = json!({
            "evidence": { "enabled": false, "pin_days": 75, "max_body_mb": 96 }
        });
        let c2 = ev.effective_config();
        assert_eq!(
            c2["enabled"],
            json!(true),
            "env override must persist across hot updates"
        );
        assert_eq!(c2["pin_days"], json!(75));
        assert_eq!(c2["max_body_mb"], json!(96));
    }
}
