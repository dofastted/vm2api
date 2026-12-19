//! Environment reads: `toEnvView` (routes.mjs:3838-3876), the inventory `GET /api/panel/gemini`
//! with its short stale-while-revalidate cache and per-row reprojection (:4238-4438), and
//! `GET /api/panel/gemini/environments/:id` (:5103-5132).

use super::{GeminiPanel, PANEL_PATH};
use crate::answer::{PRIVATE_NO_CACHE, PanelAnswer};
use crate::envview::{EnvViewInput, environment_view, inventory_proxy_url, sha256_hex};
use crate::error::PanelError;
use crate::etag::{compute_etag, derive_etag, matches_etag};
use crate::inventory::{inventory_key_of, normalize_owner_id};
use crate::jsv::{empty, truthy};
use crate::request::PanelRequest;
use crate::view::{gemini_usage_view, index_billing};
use futures_util::FutureExt;
use futures_util::future::{BoxFuture, Shared};
use serde_json::{Map, Value};
use std::collections::HashMap;
use std::sync::Arc;

const PAYLOAD_STATES: &[&str] = &[
    "installed",
    "install_on_create",
    "awaiting_redemption",
    "not_configured",
    "invalid",
];
const PAYLOAD_ISSUES: &[&str] = &[
    "gemini_public_key_missing",
    "gemini_payload_source_missing",
    "gemini_payload_incomplete",
    "gemini_payload_invalid",
    "gemini_payload_not_installed",
    "gemini_release_not_configured",
    "gemini_release_invalid",
    "gemini_release_payload_mismatch",
];
const OAUTH_ISSUES: &[&str] = &[
    "gemini_oauth_tools_missing",
    "gemini_egress_unavailable",
    "gemini_ipv4_forwarding_unavailable",
    "gemini_sandbox_apparmor_restricted",
    "gemini_sandbox_unavailable",
];

/// Billing rows of one inventory load (`billingByEnvId` + `.lifetimeByAccountId`).
#[derive(Debug, Default)]
pub struct BillingIndex {
    pub by_env: Vec<(String, Value)>,
    pub lifetime: Vec<(String, Value)>,
}

impl BillingIndex {
    pub fn get(&self, env_id: &str) -> Option<&Value> {
        self.by_env
            .iter()
            .find(|(k, _)| k == env_id)
            .map(|(_, v)| v)
    }
}

/// Options of `toEnvView(value, opts)`; unset = `toEnvView`'s own default.
#[derive(Default)]
pub struct ToEnvOpts<'a> {
    pub id: Option<&'a str>,
    pub proxy_id: Option<&'a str>,
    pub with_proxy_ready: bool,
    pub usage: Value,
    pub lifetime: Option<&'a [(String, Value)]>,
    pub owner_user_id: Option<Option<String>>,
    pub supplier_tag: Option<Option<Value>>,
    pub credential_lifecycle: Option<Value>,
    pub credential_aggregate: Option<Value>,
    pub credential_history: Option<Value>,
}

/// One cached inventory projection (`inventoryCache` entry).
pub struct InvEntry {
    at: i64,
    raw_view: Arc<Value>,
    subscription: Option<Value>,
    billing: Arc<BillingIndex>,
    overlay_stamp: String,
    overlay_global: String,
    overlay_rows: HashMap<String, String>,
    views_by_id: HashMap<String, Value>,
    pub body: Value,
    pub etag: String,
}

type SharedLoad = Shared<BoxFuture<'static, Result<Arc<InvEntry>, PanelError>>>;

#[derive(Default)]
pub(crate) struct InvState {
    cache: Option<Arc<InvEntry>>,
    inflight: Option<SharedLoad>,
    refresh_bg: bool,
    pub(crate) epoch: u64,
}

impl InvState {
    /// `invalidateInventoryCache`.
    pub(crate) fn invalidate(&mut self) {
        self.epoch += 1;
        self.cache = None;
        self.inflight = None;
    }
}

struct Overlay {
    stamp: String,
    global: String,
    rows: HashMap<String, String>,
}

/// `sendCachedJson(req, res, status, payload, { etag, cacheStatus })`.
pub fn send_cached_json(
    req: &PanelRequest,
    body: Value,
    etag: Option<String>,
    cache_status: Option<&str>,
) -> PanelAnswer {
    let tag = etag.unwrap_or_else(|| compute_etag(&body));
    let mut answer = PanelAnswer::json(200, body);
    answer.set_header("ETag", tag.clone());
    answer.set_header("Cache-Control", PRIVATE_NO_CACHE.to_owned());
    if let Some(c) = cache_status {
        answer.set_header("X-Snapshot-Cache", c.to_owned());
    }
    if let Some(inm) = req.header("if-none-match")
        && matches_etag(inm, &tag)
    {
        answer.status = 304;
        answer.body = None;
    }
    answer
}

impl GeminiPanel {
    /// `envOwnerOf(envId)`.
    pub(crate) fn env_owner_of(&self, env_id: &str) -> Option<String> {
        self.deps.owners.as_ref().and_then(|o| o.get_owner(env_id))
    }

    fn supplier_of(&self, env_id: &str) -> Option<Value> {
        self.deps
            .supplier_tags
            .as_ref()
            .map(|s| s.get(env_id).unwrap_or(Value::Null))
    }

    /// `toEnvView(value, opts)`.
    pub(crate) fn to_env_view(
        &self,
        value: &Value,
        opts: ToEnvOpts<'_>,
    ) -> Result<Value, PanelError> {
        let id = value.get("id").and_then(Value::as_str).unwrap_or("");
        let runtime = self.deps.scheduler.environment_restriction(id);
        let rf = |k: &str| runtime.get(k).cloned().unwrap_or(Value::Null);
        let truthy_or_null = |v: Value| if truthy(&v) { v } else { Value::Null };
        let supplier_tag = match opts.supplier_tag {
            Some(t) => self
                .deps
                .supplier_tags
                .as_ref()
                .map(|_| t.unwrap_or(Value::Null)),
            None => self.supplier_of(id),
        };
        let slot_identity = self.deps.slot_sync.slot_identity(id);
        let credential_lifecycle = match opts.credential_lifecycle {
            Some(v) => Some(v),
            None if self.deps.slot_sync.has_lifecycle() => Some(
                self.deps
                    .slot_sync
                    .lifecycle_summary(id)
                    .unwrap_or(Value::Null),
            ),
            None => None,
        };
        let prefs = &self.deps.prefs;
        let mut pref = prefs.resolved(id);
        if let Value::Object(m) = &mut pref {
            m.insert(
                "subscription_expires_account".into(),
                prefs.get(id)["subscription_expires_account"].clone(),
            );
        }
        let owner = match opts.owner_user_id {
            Some(o) => o,
            None => self.env_owner_of(id),
        };
        let pool = self.deps.proxy_pool.as_deref();
        let input = EnvViewInput {
            id: opts.id,
            proxy_id: opts.proxy_id,
            proxy_pool: pool,
            with_proxy_ready: opts.with_proxy_ready,
            billing_ready: self.deps.billing.is_some(),
            owner_user_id: owner,
            usage: opts.usage,
            inflight: self.deps.scheduler.inflight_of(id),
            scheduler: Some(self.deps.scheduler.as_ref()),
            now_ms: self.now(),
            slot_pref: Some(pref),
            global_config: Some(prefs.get_config()),
            restriction: rf("restriction"),
            circuit: rf("circuit"),
            live_unschedulable: truthy_or_null(rf("liveUnschedulable")),
            live_node: truthy_or_null(rf("liveNode")),
            supplier_tag,
            slot_identity,
            credential_lifecycle,
            credential_aggregate: opts.credential_aggregate,
            credential_history: opts.credential_history,
            lifetime_accounts: opts.lifetime,
            catalog: self.deps.catalog.as_ref(),
            profiles: self.deps.profiles.as_ref(),
        };
        let mut patched_env_storage = None;
        if !id.is_empty() && self.resolved_action_urls.lock().contains_key(id) {
            let mut cloned = value.clone();
            if self.apply_cached_action_urls(id, &mut cloned, None) {
                patched_env_storage = Some(cloned);
            }
        }
        let effective_value = patched_env_storage.as_ref().unwrap_or(value);
        environment_view(effective_value, &input)
    }

    /// `indexGeminiBillingAccountsAsync(requestLog, { bypass, envIds })`.
    pub(crate) async fn billing_index(&self, bypass: bool, env_ids: &[String]) -> BillingIndex {
        let Some(b) = self.deps.billing.as_ref() else {
            return BillingIndex::default();
        };
        let stats = b.billing_stats(bypass).await;
        let (by_env, lifetime) = index_billing(stats.as_ref(), env_ids);
        BillingIndex { by_env, lifetime }
    }

    fn compute_overlay(&self, raw_envs: &Value) -> Overlay {
        let global = Value::Bool(
            self.deps.prefs.get_config()["telemetry_enabled"]
                .as_bool()
                .unwrap_or(false),
        );
        let mut items = vec![global.clone()];
        let mut rows = HashMap::new();
        for raw in raw_envs.as_array().map(Vec::as_slice).unwrap_or_default() {
            let Some(id) = raw.get("id").filter(|v| truthy(v)) else {
                continue;
            };
            let id = crate::jsv::to_js_string(id);
            let owner = normalize_owner_id(self.env_owner_of(&id).as_deref());
            let supplier = self
                .deps
                .supplier_tags
                .as_ref()
                .and_then(|s| s.get(&id))
                .unwrap_or(Value::Null);
            let runtime = self.deps.scheduler.environment_restriction(&id);
            let rf = |k: &str| runtime.get(k).cloned().unwrap_or(Value::Null);
            let (cached_run_id, cached_v_url, cached_a_url) = self.cached_action_urls_stamp(&id);
            let proxy_digest = self.deps.proxy_pool.as_deref().and_then(|pool| {
                inventory_proxy_url(
                    Some(pool),
                    raw.get("proxy_id").and_then(Value::as_str).unwrap_or(""),
                    owner.as_deref(),
                )
            });
            let row = Value::Array(vec![
                Value::from(id.clone()),
                owner.map_or(Value::Null, Value::from),
                supplier,
                proxy_digest.map_or(Value::Null, |u| Value::from(sha256_hex(&u))),
                self.deps.scheduler.inflight_of(&id).unwrap_or(Value::Null),
                self.deps.prefs.resolved(&id),
                self.deps.prefs.get(&id)["subscription_expires_account"].clone(),
                rf("restriction"),
                rf("circuit"),
                rf("liveUnschedulable"),
                rf("liveNode"),
                cached_run_id.map_or(Value::Null, Value::from),
                cached_v_url.map_or(Value::Null, Value::from),
                cached_a_url.map_or(Value::Null, Value::from),
            ]);
            rows.insert(id, row.to_string());
            items.push(row);
        }
        Overlay {
            stamp: Value::Array(items).to_string(),
            global: global.to_string(),
            rows,
        }
    }

    fn project_entry(
        &self,
        at: i64,
        raw_view: Arc<Value>,
        subscription: Option<Value>,
        billing: Arc<BillingIndex>,
        overlay: Overlay,
        previous: Option<&InvEntry>,
    ) -> Result<InvEntry, PanelError> {
        let envs = raw_view
            .get("environments")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        self.deps.slot_sync.sync_for_read(&envs, true);
        let reuse = previous.filter(|p| {
            Arc::ptr_eq(&p.raw_view, &raw_view)
                && Arc::ptr_eq(&p.billing, &billing)
                && p.overlay_global == overlay.global
        });
        let mut views_by_id = HashMap::new();
        let mut env_views = Vec::with_capacity(envs.len());
        for value in &envs {
            let id = value
                .get("id")
                .filter(|v| truthy(v))
                .map(crate::jsv::to_js_string);
            if let (Some(r), Some(id)) = (reuse, id.as_deref())
                && let Some(kept) = r.views_by_id.get(id)
                && r.overlay_rows.get(id) == overlay.rows.get(id)
            {
                views_by_id.insert(id.to_owned(), kept.clone());
                env_views.push(kept.clone());
                continue;
            }
            let env_id = id.clone().unwrap_or_default();
            let view = self.to_env_view(
                value,
                ToEnvOpts {
                    with_proxy_ready: true,
                    usage: gemini_usage_view(billing.get(&env_id)),
                    lifetime: Some(&billing.lifetime),
                    ..ToEnvOpts::default()
                },
            )?;
            if let Some(id) = id {
                views_by_id.insert(id, view.clone());
            }
            env_views.push(view);
        }
        let mut inv = Map::new();
        inv.insert("available".into(), Value::Bool(true));
        let pick = |k: &str, set: &[&str]| {
            raw_view
                .get(k)
                .and_then(Value::as_str)
                .filter(|s| set.contains(s))
                .map(Value::from)
        };
        inv.insert(
            "payload_state".into(),
            pick("payload_state", PAYLOAD_STATES).unwrap_or_else(|| Value::from("unknown")),
        );
        if raw_view.get("payload_mode").and_then(Value::as_str) == Some("crag_subscription") {
            inv.insert("payload_mode".into(), Value::from("crag_subscription"));
        }
        inv.insert(
            "payload_issue".into(),
            pick("payload_issue", PAYLOAD_ISSUES).unwrap_or(Value::Null),
        );
        inv.insert(
            "release_activated".into(),
            match raw_view.get("release_activated") {
                Some(Value::Bool(b)) => Value::Bool(*b),
                _ => Value::Null,
            },
        );
        inv.insert(
            "oauth_runtime_issue".into(),
            pick("oauth_runtime_issue", OAUTH_ISSUES).unwrap_or(Value::Null),
        );
        if let Some(s) = subscription.as_ref().filter(|s| truthy(s)) {
            inv.insert("crag_subscription".into(), s.clone());
        }
        inv.insert("environments".into(), Value::Array(env_views));
        let mut body = Map::new();
        body.insert("ok".into(), Value::Bool(true));
        body.insert("data".into(), Value::Object(inv));
        let body = Value::Object(body);
        let etag = compute_etag(&body);
        Ok(InvEntry {
            at,
            raw_view,
            subscription,
            billing,
            overlay_stamp: overlay.stamp,
            overlay_global: overlay.global,
            overlay_rows: overlay.rows,
            views_by_id,
            body,
            etag,
        })
    }

    fn swr_ms(&self) -> i64 {
        self.deps.inventory_swr_ms.map_or(2_000, |v| v.max(0))
    }

    fn stale_ms(&self) -> i64 {
        let swr = self.swr_ms();
        if swr > 0 { (swr * 2).max(4_000) } else { 0 }
    }

    /// `loadBaseInventory(forceRefresh)`.
    async fn load_base_inventory(
        self: Arc<Self>,
        force_refresh: bool,
    ) -> Result<Arc<InvEntry>, PanelError> {
        let load_epoch = self.inv.lock().epoch;
        let crag = self.deps.crag.clone();
        if let Some(sub) = crag.as_ref().filter(|s| s.has_sync_pending()) {
            let _ = sub.recover().await;
        }
        let mut view = self.deps.host.call("list", empty()).await?;
        if !matches!(view.get("environments"), Some(Value::Array(_))) {
            return Err(PanelError::protocol());
        }
        if let Some(sub) = crag.as_ref() {
            if view.get("payload_mode").and_then(Value::as_str) == Some("crag_subscription") {
                let envs = view["environments"].as_array().cloned().unwrap_or_default();
                let bound = sub
                    .reconcile_environment_seats(&envs, Some("crag_subscription"))
                    .await;
                if !bound.is_empty() {
                    view = self.deps.host.call("list", empty()).await?;
                    if !matches!(view.get("environments"), Some(Value::Array(_))) {
                        return Err(PanelError::protocol());
                    }
                }
            }
        }
        let env_ids: Vec<String> = view["environments"]
            .as_array()
            .map(|l| {
                l.iter()
                    .map(|e| {
                        e.get("id")
                            .map(crate::jsv::to_js_string)
                            .unwrap_or_default()
                    })
                    .collect()
            })
            .unwrap_or_default();
        let (subscription, billing) = futures_util::future::join(
            async {
                match crag.as_ref() {
                    Some(sub) => sub.status(false).await.ok(),
                    None => None,
                }
            },
            self.billing_index(force_refresh, &env_ids),
        )
        .await;
        let billing = Arc::new(billing);
        let overlay = self.compute_overlay(&view["environments"]);
        let entry = Arc::new(self.project_entry(
            self.now(),
            Arc::new(view),
            subscription,
            billing,
            overlay,
            None,
        )?);
        let mut st = self.inv.lock();
        if self.swr_ms() > 0 && load_epoch == st.epoch {
            st.cache = Some(entry.clone());
        }
        Ok(entry)
    }

    /// `GET /api/panel/gemini`.
    pub(super) async fn inventory(
        self: &Arc<Self>,
        req: &PanelRequest,
    ) -> Result<PanelAnswer, PanelError> {
        let bypass = req.query("refresh").as_deref() == Some("1");
        let filter_owner = match req.query("owner_user_id") {
            Some(raw) if !raw.is_empty() => normalize_owner_id(Some(&raw)),
            _ => None,
        };
        let filter_supplier = match req.query("supplier_id") {
            Some(raw) if !raw.is_empty() => Some(crate::jsv::trim(&raw).to_owned()),
            _ => None,
        };
        let swr = self.swr_ms();
        let (mut base, cache_status): (Arc<InvEntry>, &str) = if swr > 0 && !bypass {
            enum Plan {
                Use(Arc<InvEntry>, &'static str, bool),
                Await(SharedLoad),
                Load,
            }
            let plan = {
                let mut st = self.inv.lock();
                let now = self.now();
                let age = st.cache.as_ref().map(|c| (now - c.at).max(0));
                match (st.cache.clone(), age) {
                    (Some(c), Some(a)) if a <= swr => Plan::Use(c, "hit", false),
                    (Some(c), Some(a)) if a <= self.stale_ms() => {
                        let spawn = !st.refresh_bg;
                        if spawn {
                            st.refresh_bg = true;
                        }
                        Plan::Use(c, "stale", spawn)
                    }
                    _ => match &st.inflight {
                        Some(f) => Plan::Await(f.clone()),
                        None => Plan::Load,
                    },
                }
            };
            match plan {
                Plan::Use(entry, status, spawn) => {
                    if spawn {
                        let me = self.clone();
                        tokio::spawn(async move {
                            let _ = me.clone().load_base_inventory(false).await;
                            me.inv.lock().refresh_bg = false;
                        });
                    }
                    (entry, status)
                }
                Plan::Await(f) => (f.await?, "hit"),
                Plan::Load => {
                    let fut: SharedLoad = self.clone().load_base_inventory(false).boxed().shared();
                    self.inv.lock().inflight = Some(fut.clone());
                    let out = fut.clone().await;
                    {
                        let mut st = self.inv.lock();
                        if st.inflight.as_ref().is_some_and(|f| f.ptr_eq(&fut)) {
                            st.inflight = None;
                        }
                    }
                    (out?, "miss")
                }
            }
        } else {
            if bypass {
                let mut st = self.inv.lock();
                st.epoch += 1;
                st.inflight = None;
            }
            let entry = self.clone().load_base_inventory(bypass).await?;
            (entry, if bypass { "bypass" } else { "miss" })
        };
        if cache_status == "hit" || cache_status == "stale" {
            let current = self.compute_overlay(&base.raw_view["environments"]);
            if current.stamp != base.overlay_stamp {
                let re = Arc::new(self.project_entry(
                    base.at,
                    base.raw_view.clone(),
                    base.subscription.clone(),
                    base.billing.clone(),
                    current,
                    Some(&base),
                )?);
                let mut st = self.inv.lock();
                if st.cache.as_ref().is_some_and(|c| Arc::ptr_eq(c, &base)) {
                    st.cache = Some(re.clone());
                }
                drop(st);
                base = re;
            }
        }
        let full = base.body["data"].clone();
        let (inventory, body, etag) = if filter_owner.is_some() || filter_supplier.is_some() {
            let envs = full["environments"].as_array().cloned().unwrap_or_default();
            let visible: Vec<Value> = envs
                .into_iter()
                .filter(|env| {
                    let id = env.get("id").and_then(Value::as_str).unwrap_or("");
                    filter_owner
                        .as_ref()
                        .is_none_or(|o| self.env_owner_of(id).as_ref() == Some(o))
                        && filter_supplier.as_ref().is_none_or(|s| {
                            self.deps
                                .supplier_tags
                                .as_ref()
                                .and_then(|t| t.get(id))
                                .and_then(|t| {
                                    t.get("supplier_id")
                                        .and_then(Value::as_str)
                                        .map(str::to_owned)
                                })
                                .as_deref()
                                == Some(s.as_str())
                        })
                })
                .collect();
            let mut inv = full.as_object().cloned().unwrap_or_default();
            inv.insert("environments".into(), Value::Array(visible));
            let inv = Value::Object(inv);
            let mut body = Map::new();
            body.insert("ok".into(), Value::Bool(true));
            body.insert("data".into(), inv.clone());
            let etag = derive_etag(
                &base.etag,
                "f",
                &[
                    filter_owner.as_deref().unwrap_or(""),
                    filter_supplier.as_deref().unwrap_or(""),
                ],
            );
            (inv, Value::Object(body), etag)
        } else {
            (full, base.body.clone(), Some(base.etag.clone()))
        };
        self.last_good
            .remember(inventory_key_of(&req.raw_url), self.now(), inventory);
        Ok(send_cached_json(req, body, etag, Some(cache_status)))
    }

    /// `GET /api/panel/gemini/environments/:id`.
    pub(super) async fn environment_detail(
        &self,
        req: &PanelRequest,
        id: &str,
    ) -> Result<PanelAnswer, PanelError> {
        let bypass = req.query("refresh").as_deref() == Some("1");
        let host_env = self
            .deps
            .host
            .call("get", crate::answer::obj([("id", Value::from(id))]))
            .await?;
        let mut heal_wrap = crate::answer::obj([("environment", host_env)]);
        self.heal_environment_action_urls(id, &mut heal_wrap).await;
        let host_env = heal_wrap.get("environment").cloned().unwrap_or(Value::Null);
        let billing = self.billing_index(bypass, &[id.to_owned()]).await;
        self.deps
            .slot_sync
            .sync_for_read(std::slice::from_ref(&host_env), false);
        let view = self.to_env_view(
            &host_env,
            ToEnvOpts {
                id: Some(id),
                with_proxy_ready: true,
                usage: gemini_usage_view(billing.get(id)),
                lifetime: Some(&billing.lifetime),
                ..ToEnvOpts::default()
            },
        )?;
        let mut body = Map::new();
        body.insert("ok".into(), Value::Bool(true));
        body.insert("data".into(), view);
        Ok(send_cached_json(req, Value::Object(body), None, None))
    }
}

pub(super) fn is_inventory(req: &PanelRequest) -> bool {
    req.method == "GET" && req.path == PANEL_PATH
}
