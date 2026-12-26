//! CRAG shop (`admin/crag-shop.mjs` `createCragShopHandler` / `createGeminiCragShopHandler`):
//! catalog with ETag + settings snapshot, quotes, orders (reserve → submit → paid → fulfilled →
//! claimed / applied / activated), the anonymous device checkout, receipt-key references to the
//! supplier, and the three leader-only polling tasks ([`jobs`]).
//!
//! Concurrency (plan S8): every transition is a compare-and-set statement on the order row
//! ([`repo`]), and transitions on the same order are additionally serialized in-process (one
//! async lock per order id / per `(owner, request_id)`), so N concurrent requests on one order
//! apply it exactly once — Node only got this from its single thread between awaits.

pub mod jobs;
pub mod receipt;
pub mod repo;
pub mod supplier;
pub mod view;

use crate::env::HostEnv;
use crate::error::{CragError, CragResult};
use crate::js;
use repo::{NewOrder, OrderRow, Reflect, ShopRepo};
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use supplier::{ORDER_STATES, PlansReply, ShopError, ShopResult, Supplier};
use view::*;

pub const GEMINI_SHOP_OWNER_PREFIX: &str = "craggemini:";
pub const GEMINI_CATALOG_CACHE_KEY: &str = "crag_gemini_shop_catalog_cache_v1";
pub const CATALOG_CACHE_KEY: &str = "crag_shop_catalog_cache_v1";
const DEVICE_COOKIE: &str = "kin_crag_device_checkout";
const PAGE_SIZE: i64 = 100;
pub const ACTIVATION_WINDOW: i64 = 24 * 60 * 60;
pub const ACTIVATION_LEASE: i64 = 120;
pub const PAYMENT_WINDOW: i64 = 30 * 60;
/// Orders one credit-sync tick handles per shop.
const CREDIT_BATCH: usize = 5;
pub const CATALOG_FRESH_MS: i64 = 60_000;
const CATALOG_REVALIDATE_COOLDOWN_MS: i64 = 3_000;
pub const ACCESS_PASS_FRESH_MS: i64 = 30_000;

pub type BoxFut<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// What the shop asks of the host subscription (crag-subscription.mjs / gemini subscription).
pub trait ShopSubscription: Send + Sync {
    /// `purchaseDeviceId()`.
    fn purchase_device_id(&self) -> CragResult<String>;
    /// `status({ sync })`.
    fn status(&self) -> BoxFut<'_, CragResult<Value>>;
    /// Fetch the host's current rights from the Authority and store them here. `Ok` only when
    /// the Authority answered and this host holds unexpired rights with nothing left pending.
    fn sync_credit(&self) -> BoxFut<'_, CragResult<()>>;
    fn renewal_proof(&self) -> BoxFut<'_, CragResult<String>>;
    fn pin_order_target<'a>(&'a self, vm_id: &'a str) -> BoxFut<'a, CragResult<String>>;
    /// `None` = the subscription has no `listOrderTargets`.
    fn list_order_targets(&self) -> Option<BoxFut<'_, CragResult<Vec<String>>>>;
    /// The running slots the purchase page shows; `None` = the subscription has no slots here.
    fn slots_summary(&self) -> Option<BoxFut<'_, CragResult<Value>>> {
        None
    }
    fn is_redemption_applied(&self, host_id: &str, digest: &str) -> CragResult<bool>;
    fn redeem_device_order<'a>(
        &'a self,
        host_id: &'a str,
        voucher: &'a str,
        order_id: &'a str,
    ) -> BoxFut<'a, CragResult<()>>;
    fn redeem_renewal<'a>(&'a self, voucher: &'a str) -> BoxFut<'a, CragResult<Value>>;
    fn activate_order(&self, req: ActivateOrder) -> BoxFut<'_, CragResult<Value>>;
}

pub type AsyncCheck = Arc<dyn Fn() -> BoxFut<'static, CragResult<()>> + Send + Sync>;
pub type AsyncClaim = Arc<dyn Fn() -> BoxFut<'static, CragResult<String>> + Send + Sync>;

/// `subscription.activateOrder({ orderId, target, authorize, claim, redeemed, onRedeemed })`.
#[derive(Clone)]
pub struct ActivateOrder {
    pub order_id: Option<String>,
    pub vm_id: String,
    pub fingerprint: String,
    pub redeemed: bool,
    pub authorize: Option<AsyncCheck>,
    pub claim: AsyncClaim,
    pub on_redeemed: Option<AsyncCheck>,
}

/// The panel identity seams (`isCurrentAdmin`, `isActivationAdmin`, `allowDeviceRequest`,
/// `panelCookieSecure`).
pub trait ShopAuth: Send + Sync {
    fn is_current_admin(&self, req: &ShopRequest) -> bool;
    fn is_activation_admin(&self, owner: Option<&str>) -> bool;
    fn allow_device_request(&self) -> bool;
    fn panel_cookie_secure(&self, req: &ShopRequest) -> bool;
}

#[derive(Clone, Debug)]
pub struct ShopConfig {
    /// `VM2API_CRAG_SHOP_RECEIPT_DIR || dataDir`.
    pub receipt_dir: PathBuf,
    pub public_base_url: Option<String>,
    pub activation_enabled: bool,
    pub device_enabled: bool,
    /// `''` (CRAG) or `craggemini:`.
    pub owner_prefix: String,
    pub catalog_cache_key: String,
    pub catalog_cache_ttl_ms: i64,
    pub access_pass_cache_ttl_ms: i64,
    pub gemini_paths: bool,
    /// `VM2API_CRAG_SHOP_PILOT_TOKEN_FILE` set (warm the pilot catalog too).
    pub pilot_enabled: bool,
}

impl ShopConfig {
    /// `createCragShopHandler` defaults.
    pub fn crag(
        data_dir: PathBuf,
        public_base_url: Option<String>,
        activation_enabled: bool,
    ) -> Self {
        Self {
            receipt_dir: std::env::var_os("VM2API_CRAG_SHOP_RECEIPT_DIR")
                .map(PathBuf::from)
                .unwrap_or(data_dir),
            public_base_url,
            activation_enabled,
            device_enabled: true,
            owner_prefix: String::new(),
            catalog_cache_key: CATALOG_CACHE_KEY.into(),
            catalog_cache_ttl_ms: CATALOG_FRESH_MS,
            access_pass_cache_ttl_ms: ACCESS_PASS_FRESH_MS,
            gemini_paths: false,
            pilot_enabled: std::env::var_os("VM2API_CRAG_SHOP_PILOT_TOKEN_FILE").is_some(),
        }
    }
    /// `createGeminiCragShopHandler`.
    pub fn gemini(data_dir: PathBuf, public_base_url: Option<String>) -> Self {
        Self {
            activation_enabled: false,
            device_enabled: false,
            owner_prefix: GEMINI_SHOP_OWNER_PREFIX.into(),
            catalog_cache_key: GEMINI_CATALOG_CACHE_KEY.into(),
            gemini_paths: true,
            ..Self::crag(data_dir, public_base_url, false)
        }
    }
}

/// A JSON response (`json(res, status, body)`), or a bare 304.
#[derive(Clone, Debug, PartialEq)]
pub struct ShopResponse {
    pub status: u16,
    /// `Cache-Control`, `ETag`, `X-Snapshot-Cache`, `Set-Cookie` (CORS headers are the panel's).
    pub headers: Vec<(String, String)>,
    pub body: Option<Value>,
}

#[derive(Clone, Debug)]
struct CatalogEntry {
    catalog: Value,
    hash: String,
    etag: String,
    fetched_at: i64,
    checked_at: i64,
}

#[derive(Default)]
struct Caches {
    catalog: HashMap<&'static str, CatalogEntry>,
    hydrated: bool,
    access_pass: HashMap<String, (Value, i64)>,
    access_pass_gen: u64,
}

/// `createCragShopHandler(options)`.
pub struct ShopService {
    cfg: ShopConfig,
    env: HostEnv,
    repo: ShopRepo,
    supplier: Supplier,
    sub: Arc<dyn ShopSubscription>,
    auth: Arc<dyn ShopAuth>,
    caches: Mutex<Caches>,
    catalog_flight: tokio::sync::Mutex<()>,
    order_locks: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
    expiring: tokio::sync::Mutex<()>,
    processing: tokio::sync::Mutex<()>,
    crediting: tokio::sync::Mutex<()>,
}

impl std::fmt::Debug for ShopService {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ShopService")
            .field("owner_prefix", &self.cfg.owner_prefix)
            .finish()
    }
}

fn shop_err(e: &CragError) -> ShopError {
    let mut s = ShopError::new(e.status.unwrap_or(500), &e.code, &e.message);
    s.authority_request_id = e.authority_request_id.clone();
    s
}

/// Node's outer catch: anything that is not a `ShopError` becomes 503 `shop_unavailable`.
fn opaque() -> ShopError {
    ShopError::new(
        503,
        "shop_unavailable",
        "CRAG shop unavailable; try again later",
    )
}

fn to_crag(e: ShopError) -> CragError {
    let mut c = CragError::new(&e.code, e.status).with_message(&e.message);
    c.authority_request_id = e.authority_request_id;
    c
}

/// Shop failures raised inside subscription callbacks travel as `CragError` with this marker.
fn is_shop_code(code: &str) -> bool {
    code.starts_with("shop_")
}

fn sha_hex(s: &str) -> String {
    hex::encode(Sha256::digest(s.as_bytes()))
}

fn ok_body(data: Value) -> ShopResponse {
    ShopResponse {
        status: 200,
        headers: Vec::new(),
        body: Some(serde_json::json!({ "ok": true, "data": data })),
    }
}

/// The supplier credited the host directly instead of issuing a voucher.
fn is_direct_credit(order: &Map<String, Value>) -> bool {
    order.get("direct_credit") == Some(&Value::Bool(true))
}

fn merge_form(mut v: Value, form: Option<Value>) -> Value {
    if let (Some(o), Some(Value::Object(f))) = (v.as_object_mut(), form) {
        for (k, x) in f {
            o.insert(k, x);
        }
    }
    v
}

impl ShopService {
    pub fn new(
        cfg: ShopConfig,
        env: HostEnv,
        repo: ShopRepo,
        supplier: Supplier,
        sub: Arc<dyn ShopSubscription>,
        auth: Arc<dyn ShopAuth>,
    ) -> Arc<Self> {
        Arc::new(Self {
            cfg,
            env,
            repo,
            supplier,
            sub,
            auth,
            caches: Mutex::new(Caches::default()),
            catalog_flight: tokio::sync::Mutex::new(()),
            order_locks: Mutex::new(HashMap::new()),
            expiring: tokio::sync::Mutex::new(()),
            processing: tokio::sync::Mutex::new(()),
            crediting: tokio::sync::Mutex::new(()),
        })
    }

    pub fn config(&self) -> &ShopConfig {
        &self.cfg
    }
    pub fn repo(&self) -> &ShopRepo {
        &self.repo
    }

    fn now_s(&self) -> i64 {
        self.env.now_s()
    }

    fn caches(&self) -> std::sync::MutexGuard<'_, Caches> {
        self.caches.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// One async lock per key; transitions on the same order run one at a time.
    async fn order_lock(&self, key: String) -> tokio::sync::OwnedMutexGuard<()> {
        let m = {
            let mut g = self.order_locks.lock().unwrap_or_else(|e| e.into_inner());
            if g.len() > 4096 {
                g.retain(|_, v| Arc::strong_count(v) > 1);
            }
            g.entry(key)
                .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
                .clone()
        };
        m.lock_owned().await
    }

    fn project(&self, row: &OrderRow) -> Value {
        view(row, self.cfg.activation_enabled)
    }

    async fn receipt_key(&self, known_has_orders: bool) -> ShopResult<Vec<u8>> {
        let repo = self.repo.clone();
        receipt::load_order_receipt_key(&self.cfg.receipt_dir, &self.env, async move {
            known_has_orders || repo.has_orders().await.unwrap_or(false)
        })
        .await
        .map_err(|_| unavailable_storage())
    }

    // ------------------------------------------------------------------ catalog

    fn scope_name(allow_pilot: bool) -> &'static str {
        if allow_pilot { "pilot" } else { "public" }
    }

    async fn hydrate_catalog(&self) {
        if self.caches().hydrated {
            return;
        }
        let raw = self
            .repo
            .setting(&self.cfg.catalog_cache_key)
            .await
            .ok()
            .flatten();
        let mut c = self.caches();
        c.hydrated = true;
        let Some(raw) = raw else { return };
        let Some(parsed) = js::parse(&raw) else {
            return;
        };
        let Some(obj) = parsed.as_object() else {
            return;
        };
        for scope in ["public", "pilot"] {
            let Some(saved) = obj.get(scope).and_then(Value::as_object) else {
                continue;
            };
            let Some(catalog) = saved.get("catalog").filter(|c| is_cached_catalog(c)) else {
                continue;
            };
            if c.catalog.contains_key(scope) {
                continue;
            }
            let hash = catalog_hash(catalog);
            let etag = saved
                .get("etag")
                .and_then(Value::as_str)
                .filter(|e| !e.is_empty())
                .map(str::to_string)
                .unwrap_or_else(|| format!("\"{hash}\""));
            let fetched_at = saved
                .get("fetched_at")
                .and_then(Value::as_f64)
                .map(|f| f as i64)
                .unwrap_or(0);
            c.catalog.insert(
                scope,
                CatalogEntry {
                    catalog: catalog.clone(),
                    hash,
                    etag,
                    fetched_at,
                    checked_at: 0,
                },
            );
        }
    }

    async fn persist_catalog(&self) {
        let snapshot = {
            let c = self.caches();
            let mut m = Map::new();
            for scope in ["public", "pilot"] {
                if let Some(e) = c.catalog.get(scope) {
                    m.insert(
                        scope.into(),
                        serde_json::json!({ "catalog": e.catalog, "hash": e.hash, "etag": e.etag, "fetched_at": e.fetched_at }),
                    );
                }
            }
            Value::Object(m)
        };
        let iso = iso_millis(self.env.now_ms());
        let _ = self
            .repo
            .put_setting(&self.cfg.catalog_cache_key, &js::stringify(&snapshot), &iso)
            .await;
    }

    async fn revalidate_catalog(
        &self,
        scope: &'static str,
        force: bool,
    ) -> ShopResult<CatalogEntry> {
        self.hydrate_catalog().await;
        let _flight = self.catalog_flight.lock().await;
        let existing = self.caches().catalog.get(scope).cloned();
        if !force {
            if let Some(e) = &existing {
                if e.checked_at > 0
                    && self.env.now_ms() - e.checked_at < CATALOG_REVALIDATE_COOLDOWN_MS
                {
                    return Ok(e.clone());
                }
            }
        }
        let if_none_match = existing.as_ref().map(|e| {
            if e.etag.is_empty() {
                format!("\"{}\"", e.hash)
            } else {
                e.etag.clone()
            }
        });
        let reply = self
            .supplier
            .fetch_plans(scope == "pilot", if_none_match.as_deref())
            .await?;
        let now = self.env.now_ms();
        match (reply, existing) {
            (PlansReply::NotModified { etag }, Some(e)) => {
                let next = etag.unwrap_or_else(|| e.etag.clone());
                let changed = next != e.etag;
                let updated = CatalogEntry {
                    etag: next,
                    checked_at: now,
                    ..e
                };
                self.caches().catalog.insert(scope, updated.clone());
                if changed {
                    self.persist_catalog().await;
                }
                Ok(updated)
            }
            (PlansReply::NotModified { .. }, None) => Err(supplier::invalid_reply()),
            (PlansReply::Ok { catalog, etag }, existing) => {
                let hash = catalog_hash(&catalog);
                let next = etag.unwrap_or_else(|| format!("\"{hash}\""));
                if let Some(e) = existing.filter(|e| e.hash == hash) {
                    let changed = next != e.etag;
                    let updated = CatalogEntry {
                        etag: next,
                        checked_at: now,
                        ..e
                    };
                    self.caches().catalog.insert(scope, updated.clone());
                    if changed {
                        self.persist_catalog().await;
                    }
                    return Ok(updated);
                }
                let updated = CatalogEntry {
                    catalog,
                    hash,
                    etag: next,
                    fetched_at: now,
                    checked_at: now,
                };
                self.caches().catalog.insert(scope, updated.clone());
                self.persist_catalog().await;
                Ok(updated)
            }
        }
    }

    /// `resolveCatalog` → (entry, stale, cache status).
    async fn resolve_catalog(
        self: &Arc<Self>,
        allow_pilot: bool,
        force: bool,
    ) -> ShopResult<(CatalogEntry, bool, &'static str)> {
        let scope = Self::scope_name(allow_pilot);
        let now = self.env.now_ms();
        let ttl = self.cfg.catalog_cache_ttl_ms;
        let local = self.caches().catalog.get(scope).cloned();
        if let Some(l) = &local {
            if !force && l.checked_at > 0 && (now - l.checked_at).max(0) < ttl {
                return Ok((l.clone(), false, "hit"));
            }
        }
        self.hydrate_catalog().await;
        let cached = self.caches().catalog.get(scope).cloned();
        if let Some(c) = cached.clone() {
            if !force {
                if c.checked_at <= 0 || (self.env.now_ms() - c.checked_at).max(0) >= ttl {
                    let me = Arc::clone(self);
                    tokio::spawn(async move {
                        let _ = me.revalidate_catalog(scope, false).await;
                    });
                    return Ok((c, false, "stale"));
                }
                return Ok((c, false, "hit"));
            }
            return match self.revalidate_catalog(scope, true).await {
                Ok(e) => Ok((e, false, "bypass")),
                Err(_) => Ok((c, true, "stale")),
            };
        }
        let e = self.revalidate_catalog(scope, force).await?;
        Ok((e, false, if force { "bypass" } else { "miss" }))
    }

    async fn serve_plans(
        self: &Arc<Self>,
        req: &ShopRequest,
        allow_pilot: bool,
        mut headers: Vec<(String, String)>,
    ) -> ShopResult<ShopResponse> {
        let force = req.query("refresh") == Some("1");
        let (entry, stale, cache_status) = self.resolve_catalog(allow_pilot, force).await?;
        let etag = format!("\"{}\"", entry.hash);
        headers.retain(|(k, _)| k != "Cache-Control");
        headers.push(("ETag".into(), etag.clone()));
        headers.push(("Cache-Control".into(), "private, no-cache".into()));
        headers.push(("X-Snapshot-Cache".into(), cache_status.into()));
        if etag_matches(req.header("if-none-match"), &entry.hash) {
            return Ok(ShopResponse {
                status: 304,
                headers,
                body: None,
            });
        }
        let client = req.query("hash");
        let data = if client.is_some_and(|h| is_catalog_hash(h) && h == entry.hash) {
            let mut d = serde_json::json!({ "unchanged": true, "catalog_hash": entry.hash });
            if stale {
                d["stale"] = Value::Bool(true);
            }
            d
        } else {
            let mut d = entry.catalog.clone();
            d["catalog_hash"] = Value::String(entry.hash.clone());
            if stale {
                d["stale"] = Value::Bool(true);
            }
            d
        };
        let mut r = ok_body(data);
        r.headers = headers;
        Ok(r)
    }

    /// `warmPlans()` (5-minute job).
    pub async fn warm_plans(self: &Arc<Self>) {
        let mut scopes = vec!["public"];
        if self.cfg.pilot_enabled {
            scopes.push("pilot");
        }
        for s in scopes {
            let _ = self.revalidate_catalog(s, false).await;
        }
    }

    // ------------------------------------------------------------------ access pass

    fn invalidate_access_pass(&self, host_id: Option<&str>) {
        let mut c = self.caches();
        c.access_pass_gen += 1;
        match host_id {
            Some(h) => {
                c.access_pass.remove(h);
            }
            None => c.access_pass.clear(),
        }
    }

    async fn access_pass(self: &Arc<Self>, host_id: &str, force: bool) -> ShopResult<Value> {
        let fresh = self.cfg.access_pass_cache_ttl_ms.max(0);
        if fresh <= 0 {
            return self.supplier.access_pass_status(host_id).await;
        }
        let stale_ms = (fresh * 3).max(90_000);
        let now = self.env.now_ms();
        if !force {
            let local = self.caches().access_pass.get(host_id).cloned();
            if let Some((v, at)) = local {
                let age = (now - at).max(0);
                if age < fresh {
                    return Ok(v);
                }
                if age < stale_ms {
                    let me = Arc::clone(self);
                    let h = host_id.to_string();
                    tokio::spawn(async move {
                        let _ = me.fetch_access_pass(&h).await;
                    });
                    return Ok(v);
                }
            }
        }
        self.fetch_access_pass(host_id).await
    }

    async fn fetch_access_pass(&self, host_id: &str) -> ShopResult<Value> {
        let gen0 = self.caches().access_pass_gen;
        let v = self.supplier.access_pass_status(host_id).await?;
        let mut c = self.caches();
        if c.access_pass_gen == gen0 {
            c.access_pass
                .insert(host_id.to_string(), (v.clone(), self.env.now_ms()));
        }
        Ok(v)
    }

    // ------------------------------------------------------------------ identity helpers

    fn device_identity(&self) -> ShopResult<String> {
        match self.sub.purchase_device_id() {
            Ok(h) if crate::subscription::is_digest(&h) => Ok(h),
            Ok(_) => Err(unavailable_device()),
            Err(e) => Err(host_checkout_error(&e).unwrap_or_else(unavailable_device)),
        }
    }

    fn try_host_id(&self) -> Option<String> {
        self.sub
            .purchase_device_id()
            .ok()
            .filter(|h| crate::subscription::is_digest(h))
    }

    fn require_admin(&self, req: &ShopRequest) -> ShopResult<()> {
        if buyer_owner(req).is_none() || !self.auth.is_current_admin(req) {
            return Err(failure(
                403,
                "shop_admin_required",
                "Sign in as a panel administrator to renew the host subscription",
            ));
        }
        Ok(())
    }

    fn require_activation_admin(&self, owner: Option<&str>) -> ShopResult<()> {
        if !self.auth.is_activation_admin(owner) {
            return Err(failure(
                403,
                "shop_admin_required",
                "Sign in as a panel administrator to manage order activation",
            ));
        }
        Ok(())
    }

    async fn renewal_proof(&self, req: &ShopRequest, sku: &str) -> ShopResult<Option<String>> {
        if sku != "renewal" {
            return Ok(None);
        }
        self.require_admin(req)?;
        match self.sub.renewal_proof().await {
            Ok(p)
                if !p.is_empty()
                    && p.encode_utf16().count() <= 16384
                    && !p.chars().any(char::is_control) =>
            {
                Ok(Some(p))
            }
            Ok(_) => Err(failure(
                409,
                "shop_renewal_unavailable",
                "The host subscription is not available for renewal",
            )),
            Err(e) => Err(host_checkout_error(&e).unwrap_or_else(|| {
                failure(
                    409,
                    "shop_renewal_unavailable",
                    "The host subscription is not available for renewal",
                )
            })),
        }
    }

    fn unavailable_target() -> ShopError {
        failure(
            409,
            "shop_activation_target_unavailable",
            "The selected CRAG activation target is unavailable",
        )
    }

    async fn pin_target(&self, owner: Option<&str>, vm_id: &str) -> ShopResult<String> {
        self.require_activation_admin(owner)?;
        if !self.cfg.activation_enabled {
            return Err(Self::unavailable_target());
        }
        match self.sub.pin_order_target(vm_id).await {
            Ok(fp) => {
                self.require_activation_admin(owner)?;
                if !crate::subscription::is_digest(&fp) {
                    return Err(Self::unavailable_target());
                }
                Ok(fp)
            }
            Err(e) if is_shop_code(&e.code) => Err(shop_err(&e)),
            Err(e) => Err(host_checkout_error(&e).unwrap_or_else(Self::unavailable_target)),
        }
    }

    // ------------------------------------------------------------------ order helpers

    /// `reflectOrder(db, owner, order)`.
    async fn reflect(&self, owner: &str, order: &Map<String, Value>) -> ShopResult<OrderRow> {
        let order_id = order.get("order_id").and_then(Value::as_str).unwrap_or("");
        let amount = order.get("amount_minor").and_then(js::safe_int);
        let previous = self.repo.find(owner, order_id).await?;
        let opt_i = |k: &str| order.get(k).filter(|v| !v.is_null()).and_then(js::safe_int);
        let Some(prev) = previous else {
            return Err(supplier::invalid_reply());
        };
        let mismatch =
            |p: Option<i64>, k: &str| p.is_some() && order.get(k).is_some() && p != opt_i(k);
        if prev
            .expected_amount_minor
            .is_some_and(|e| Some(e) != amount)
            || mismatch(prev.months.map(i64::from), "months")
            || mismatch(prev.subtotal_minor, "subtotal_minor")
            || mismatch(prev.discount_minor, "discount_minor")
        {
            return Err(supplier::invalid_reply());
        }
        let status = order.get("status").and_then(Value::as_str).unwrap_or("");
        let slot_limit = match order.get("slot_limit") {
            Some(Value::String(s)) => s.clone(),
            Some(v) => js::stringify(v),
            None => String::new(),
        };
        let r = Reflect {
            state_rank: ORDER_STATES
                .iter()
                .position(|s| *s == status)
                .map(|i| i as i32)
                .unwrap_or(-1),
            status: status.into(),
            created_at: order.get("created_at").and_then(js::safe_int).unwrap_or(0),
            term: order
                .get("term")
                .and_then(Value::as_str)
                .unwrap_or("")
                .into(),
            amount_minor: amount.unwrap_or(0),
            slot_limit,
            months: opt_i("months").map(|m| m as i32),
            subtotal_minor: opt_i("subtotal_minor"),
            discount_minor: opt_i("discount_minor"),
            remaining: opt_i("remaining"),
            renewable: order
                .get("renewable")
                .and_then(Value::as_bool)
                .map(i32::from),
        };
        let row = self.repo.reflect(owner, order_id, &r).await?;
        let Some(row) = row else {
            return Err(supplier::invalid_reply());
        };
        let back = |v: Option<i64>, k: &str| order.get(k).is_some() && v != opt_i(k);
        if row.created_at != order.get("created_at").and_then(js::safe_int)
            || row.term.as_deref() != order.get("term").and_then(Value::as_str)
            || row.amount_minor != amount
            || normalize_slot_limit(row.slot_limit.as_deref())
                != *order.get("slot_limit").unwrap_or(&Value::Null)
            || back(row.months.map(i64::from), "months")
            || back(row.subtotal_minor, "subtotal_minor")
            || back(row.discount_minor, "discount_minor")
        {
            return Err(supplier::invalid_reply());
        }
        Ok(row)
    }

    /// `syncDirectCredit(db, owner, row, order)`: the supplier credited the host directly, so the
    /// order is active once this host holds the credited rights. A failed sync keeps the order not
    /// active with its reason and the time of the next attempt; until then only `force` (a manual
    /// retry) tries again.
    async fn sync_direct_credit(
        &self,
        row: OrderRow,
        order: &Map<String, Value>,
        force: bool,
    ) -> ShopResult<OrderRow> {
        if !is_direct_credit(order)
            || order.get("status").and_then(Value::as_str) != Some("fulfilled")
            || row.activation_vm_id.is_some()
            || row.activation_phase == "active"
            || row.is_closed()
        {
            return Ok(row);
        }
        let waiting = row.activation_error_code.is_some()
            && row.activation_next_at.is_none_or(|t| t > self.now_s());
        if waiting && !force {
            return Ok(row);
        }
        self.invalidate_access_pass(
            order
                .get("host_id")
                .and_then(Value::as_str)
                .filter(|h| !h.is_empty()),
        );
        // Detached: dropping a half-done rights change (client gone, job timeout) would leave the
        // subscription marked busy.
        let sub = Arc::clone(&self.sub);
        let synced = tokio::spawn(async move { sub.sync_credit().await })
            .await
            .unwrap_or_else(|_| Err(CragError::unavailable()));
        let saved = match synced {
            Ok(()) => {
                self.repo
                    .mark_direct_credit_active(&row.owner, &row.order_id)
                    .await?
            }
            Err(e) => {
                tracing::warn!(target: "crag-shop", order = %row.order_id, code = %e.code, "direct credit not synced");
                let (code, recovery, request_id) = sanitize_activation_failure(
                    &e.code,
                    e.recovery.as_deref(),
                    e.authority_request_id.as_deref(),
                );
                self.fail_credit(
                    &row,
                    code.as_deref().unwrap_or("shop_credit_sync_failed"),
                    recovery.as_deref(),
                    request_id.as_deref(),
                )
                .await?
            }
        };
        match saved {
            Some(r) => Ok(r),
            None => Ok(self
                .repo
                .find(&row.owner, &row.order_id)
                .await?
                .unwrap_or(row)),
        }
    }

    async fn fail_credit(
        &self,
        row: &OrderRow,
        code: &str,
        recovery: Option<&str>,
        request_id: Option<&str>,
    ) -> ShopResult<Option<OrderRow>> {
        let now = self.now_s();
        let deadline = row.activation_deadline.unwrap_or(now + ACTIVATION_WINDOW);
        let delay = 300i64.min(5 * 2i64.pow(row.activation_attempts.clamp(0, 6) as u32));
        let next = (now < deadline).then(|| (now + delay).min(deadline));
        Ok(self
            .repo
            .record_credit_failure(row, next, deadline, code, recovery, request_id)
            .await?)
    }

    fn needs_device_reconcile(row: &OrderRow) -> bool {
        row.owner.starts_with("device:")
            && row.status == "fulfilled"
            && row.activation_phase != "active"
            && row.redemption_sha256.is_some()
            && !row.is_closed()
    }

    fn redemption_applied(
        &self,
        row: &OrderRow,
        host_id: &str,
        tolerant: bool,
    ) -> ShopResult<bool> {
        match self
            .sub
            .is_redemption_applied(host_id, row.redemption_sha256.as_deref().unwrap_or(""))
        {
            Ok(b) => Ok(b),
            Err(_) if tolerant => Ok(false),
            Err(e) => Err(host_checkout_error(&e)
                .or_else(|| device_apply_failure(&e))
                .unwrap_or_else(opaque)),
        }
    }

    async fn reconcile_device_orders(
        &self,
        rows: Vec<OrderRow>,
        host_id: &str,
        tolerant: bool,
    ) -> ShopResult<Vec<OrderRow>> {
        let mut applied = Vec::new();
        for r in &rows {
            if Self::needs_device_reconcile(r) && self.redemption_applied(r, host_id, tolerant)? {
                applied.push(r.clone());
            }
        }
        if applied.is_empty() {
            return Ok(rows);
        }
        let items: Vec<(String, String, String)> = applied
            .iter()
            .map(|r| {
                (
                    r.owner.clone(),
                    r.order_id.clone(),
                    r.redemption_sha256.clone().unwrap_or_default(),
                )
            })
            .collect();
        let mut by_id: HashMap<String, OrderRow> = HashMap::new();
        for u in self.repo.mark_redeemed_active(&items).await? {
            by_id.insert(u.order_id.clone(), u);
        }
        if by_id.len() < applied.len() {
            let missing: Vec<String> = applied
                .iter()
                .filter(|r| !by_id.contains_key(&r.order_id))
                .map(|r| r.order_id.clone())
                .collect();
            for c in self.repo.find_many(&applied[0].owner, &missing).await? {
                by_id.insert(c.order_id.clone(), c);
            }
        }
        Ok(rows
            .into_iter()
            .map(|r| by_id.remove(&r.order_id).unwrap_or(r))
            .collect())
    }

    async fn reconcile_device_order(
        &self,
        row: OrderRow,
        host_id: &str,
        tolerant: bool,
    ) -> ShopResult<OrderRow> {
        let mut v = self
            .reconcile_device_orders(vec![row], host_id, tolerant)
            .await?;
        Ok(v.remove(0))
    }

    /// `recoverDeviceOrder(db, orderId, hostId, owner)`.
    async fn recover_device_order(
        &self,
        order_id: &str,
        host_id: &str,
        owner: &str,
    ) -> ShopResult<OrderRow> {
        let row = self.repo.find_by_id(order_id).await?;
        let Some(row) = row.filter(|r| r.owner.starts_with("device:")) else {
            return Err(missing_order());
        };
        if row.owner == owner {
            return Ok(row);
        }
        match self
            .repo
            .rebind_owner(order_id, &row.owner, owner, host_id)
            .await
        {
            Ok(_) => {}
            Err(e) if e.is_unique_violation() => {
                return Err(failure(
                    409,
                    "shop_order_recover_conflict",
                    "This browser already holds an order from the same checkout",
                ));
            }
            Err(e) => return Err(e.into()),
        }
        self.repo
            .find(owner, order_id)
            .await?
            .ok_or_else(missing_order)
    }

    /// `reserve(db, owner, input, pinTarget, deviceHost)`.
    async fn reserve(
        &self,
        owner: &str,
        raw_owner: Option<&str>,
        input: &CreateInput,
        purchase_json: &str,
        device_host: Option<&str>,
    ) -> ShopResult<(OrderRow, bool)> {
        let mut row = self.repo.find_by_request(owner, &input.request_id).await?;
        let mut existing = true;
        if row.is_none() {
            let fingerprint = match &input.vm_id {
                Some(id) => Some(self.pin_target(raw_owner, id).await?),
                None => None,
            };
            let now = self.now_s();
            let n = NewOrder {
                order_id: self.env.random_uuid(),
                owner: owner.into(),
                request_id: input.request_id.clone(),
                sku: input.sku.clone(),
                payment_method: input.payment_method.clone(),
                reserved_at: now,
                purchase_json: purchase_json.into(),
                expected_amount_minor: input.expected_amount_minor,
                activation_vm_id: input.vm_id.clone(),
                activation_next_at: fingerprint.as_ref().map(|_| now),
                activation_deadline: fingerprint.as_ref().map(|_| now + ACTIVATION_WINDOW),
                activation_fingerprint: fingerprint,
                device_host: device_host.map(str::to_string),
            };
            existing = !self.repo.insert(&n).await?;
            row = self.repo.find_by_request(owner, &input.request_id).await?;
        }
        let Some(row) = row else {
            return Err(missing_order());
        };
        let stored_purchase = row
            .purchase_json
            .clone()
            .unwrap_or_else(|| js::stringify(&serde_json::json!({ "sku": row.sku })));
        if row.sku != input.sku
            || row.payment_method != input.payment_method
            || stored_purchase != purchase_json
            || row.expected_amount_minor != input.expected_amount_minor
            || row.activation_vm_id != input.vm_id
        {
            return Err(failure(
                409,
                "shop_request_conflict",
                "Request ID already used for different order input",
            ));
        }
        Ok((row, existing))
    }

    // ------------------------------------------------------------------ the handler

    /// `handleCragShop(req, res, url, route)`; `route` from [`crag_shop_route`] /
    /// [`gemini_crag_shop_route`].
    pub async fn handle(self: &Arc<Self>, req: &ShopRequest, route: Option<&str>) -> ShopResponse {
        let mut resp = match self.handle_inner(req, route).await {
            Ok(r) => r,
            Err(error) => {
                let mut e = serde_json::json!({ "code": error.code, "message": error.message });
                if let Some(id) = &error.authority_request_id {
                    e["details"] = serde_json::json!({ "authority_request_id": id });
                }
                ShopResponse {
                    status: error.status,
                    headers: Vec::new(),
                    body: Some(serde_json::json!({ "ok": false, "error": e })),
                }
            }
        };
        if !resp.headers.iter().any(|(k, _)| k == "Cache-Control") {
            resp.headers
                .insert(0, ("Cache-Control".into(), "no-store".into()));
        }
        resp
    }

    async fn read_input(
        &self,
        req: &ShopRequest,
        empty_allowed: bool,
    ) -> ShopResult<Map<String, Value>> {
        match req.body_status {
            Some(413) => {
                return Err(failure(
                    413,
                    "shop_body_too_large",
                    "CRAG shop request too large",
                ));
            }
            Some(_) => return Err(bad_body()),
            None => {}
        }
        if empty_allowed && req.body.is_empty() {
            return Ok(Map::new());
        }
        let ct = req.header("content-type");
        if !ct.is_some_and(js::is_json_content_type) {
            return Err(failure(
                415,
                "shop_json_required",
                "Expected application/json",
            ));
        }
        let text = crate::fsx::decode_utf8_fatal(&req.body).ok_or_else(bad_body)?;
        match js::parse(&text) {
            Some(Value::Object(m)) => Ok(m),
            _ => Err(bad_body()),
        }
    }

    async fn handle_inner(
        self: &Arc<Self>,
        req: &ShopRequest,
        route: Option<&str>,
    ) -> ShopResult<ShopResponse> {
        let device = self.cfg.device_enabled && is_crag_device_shop_path(&req.path);
        let raw_owner = buyer_owner(req);
        let mut owner = raw_owner
            .as_ref()
            .map(|o| format!("{}{o}", self.cfg.owner_prefix));
        if !device && route == Some("plans") {
            return self
                .serve_plans(
                    req,
                    raw_owner.is_some(),
                    vec![("Cache-Control".into(), "no-store".into())],
                )
                .await;
        }
        if !device && raw_owner.is_none() {
            if req.api_key_kind.as_deref().is_none_or(str::is_empty)
                && req.panel_user.as_deref().is_some_and(|u| !u.is_empty())
            {
                return Err(failure(
                    403,
                    "shop_session_stale",
                    "Sign in again to refresh this panel session",
                ));
            }
            return Err(failure(
                403,
                "shop_login_required",
                "Sign in to the panel to access CRAG shop",
            ));
        }
        let Some(route) = route else {
            return Err(missing_order());
        };
        let origin_required = req.method == "POST"
            || (device
                && (req.header("origin").is_some() || req.header("sec-fetch-site").is_some()));
        if origin_required && !same_origin_post(req, self.cfg.public_base_url.as_deref()) {
            return Err(failure(
                403,
                "shop_origin_denied",
                "CRAG shop requires a same-origin request",
            ));
        }
        let allow_pilot = !device;
        let mut host_id: Option<String> = None;
        let device_option_denied = || {
            failure(
                403,
                "shop_admin_required",
                "Device checkout only supports new host subscriptions",
            )
        };
        if device {
            if !self.auth.allow_device_request() {
                return Err(failure(
                    429,
                    "shop_rate_limited",
                    "Too many CRAG checkout requests",
                ));
            }
            let token = device_cookie(req.header("cookie"));
            if route == "plans" {
                let mut headers = vec![("Cache-Control".to_string(), "no-store".to_string())];
                if token.is_none() {
                    let secure = if self.auth.panel_cookie_secure(req) {
                        "; Secure"
                    } else {
                        ""
                    };
                    headers.push((
                        "Set-Cookie".into(),
                        format!(
                            "{DEVICE_COOKIE}={}; Path={DEVICE_ROOT}; Max-Age=31536000; HttpOnly; SameSite=Strict{secure}",
                            js::b64url(&self.env.random_bytes(32))
                        ),
                    ));
                }
                return self.serve_plans(req, allow_pilot, headers).await;
            }
            let Some(token) = token else {
                return match route {
                    "list" => Ok(ok_body(
                        serde_json::json!({ "orders": [], "next_offset": null }),
                    )),
                    "quote" | "create" => Err(failure(
                        409,
                        "shop_device_checkout_required",
                        "Open the device checkout before creating an order",
                    )),
                    "recover" => Err(failure(
                        409,
                        "shop_device_checkout_required",
                        "Reload the device checkout before recovering an order",
                    )),
                    _ => Err(missing_order()),
                };
            };
            let h = self.device_identity()?;
            owner = Some(format!("device:{}", sha_hex(&format!("{h}:{token}"))));
            host_id = Some(h);
        }
        let owner = owner.unwrap_or_default();
        if route == "activation-targets" {
            let admin = self.auth.is_activation_admin(raw_owner.as_deref());
            let mut targets = Vec::new();
            if self.cfg.activation_enabled && admin {
                if let Some(f) = self.sub.list_order_targets() {
                    targets = f.await.map_err(|_| opaque())?;
                }
            }
            let list: Vec<Value> = if admin { targets } else { Vec::new() }
                .into_iter()
                .filter(|id| crate::subscription::is_crag_order_vm_id(id))
                .map(|id| serde_json::json!({ "vm_id": id }))
                .collect();
            return Ok(ok_body(serde_json::json!({ "targets": list })));
        }
        if route == "slots" {
            self.require_activation_admin(raw_owner.as_deref())?;
            let Some(summary) = self.sub.slots_summary() else {
                return Err(missing_order());
            };
            return Ok(ok_body(summary.await.map_err(|e| shop_err(&e))?));
        }
        if route == "access-pass" {
            let direct = if self.cfg.owner_prefix.is_empty() {
                self.try_host_id()
            } else {
                Some(self.device_identity()?)
            };
            let Some(h) = direct else {
                return Ok(ok_body(
                    serde_json::json!({ "required": false, "owned": false, "bonus_slots": 0 }),
                ));
            };
            let force = req.query("refresh") == Some("1");
            return Ok(ok_body(self.access_pass(&h, force).await?));
        }
        if route == "quote" {
            let input = purchase_input(&self.read_input(req, false).await?, false)?;
            let sku = input
                .get("sku")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            if device && sku == "renewal" {
                return Err(device_option_denied());
            }
            if sku == "renewal" && input.contains_key("renew_order_id") {
                self.require_admin(req)?;
                let h = self.device_identity()?;
                let mut q = input.clone();
                q.insert("host_id".into(), Value::String(h));
                return Ok(ok_body(Value::Object(
                    self.supplier.quote(&q, None, allow_pilot).await?,
                )));
            }
            let needs_host = sku == "access_pass"
                || input.get("include_access_pass") == Some(&Value::Bool(true));
            let qh = if needs_host {
                Some(self.device_identity()?)
            } else if !self.cfg.owner_prefix.is_empty() {
                self.try_host_id()
            } else {
                None
            };
            let mut q = input.clone();
            if let Some(h) = qh {
                q.insert("host_id".into(), Value::String(h));
            }
            let proof = self.renewal_proof(req, &sku).await?;
            return Ok(ok_body(Value::Object(
                self.supplier
                    .quote(&q, proof.as_deref(), allow_pilot)
                    .await?,
            )));
        }
        if route == "list" {
            let offset = req.query("offset").unwrap_or("0");
            if offset.is_empty() || offset.len() > 9 || !offset.bytes().all(|b| b.is_ascii_digit())
            {
                return Err(bad_body());
            }
            let off: i64 = offset.parse().unwrap_or(0);
            let rows = self.repo.list(&owner, PAGE_SIZE + 1, off).await?;
            let next = if rows.len() as i64 > PAGE_SIZE {
                Value::from(off + PAGE_SIZE)
            } else {
                Value::Null
            };
            let page: Vec<OrderRow> = rows.into_iter().take(PAGE_SIZE as usize).collect();
            let orders = if device {
                self.reconcile_device_orders(page, host_id.as_deref().unwrap_or(""), true)
                    .await?
            } else {
                page
            };
            let list: Vec<Value> = orders.iter().map(|r| self.project(r)).collect();
            return Ok(ok_body(
                serde_json::json!({ "orders": list, "next_offset": next }),
            ));
        }
        if route == "create" {
            return self
                .create(
                    req,
                    &owner,
                    raw_owner.as_deref(),
                    device,
                    host_id.as_deref(),
                )
                .await;
        }
        let order_id = match_order_path(&req.path, self.cfg.gemini_paths).map(|(id, _)| id);
        let Some(order_id) = order_id.filter(|id| supplier::is_order_id(id)) else {
            return Err(missing_order());
        };
        let _guard = self.order_lock(format!("order:{order_id}")).await;
        if route == "recover" {
            let body = self.read_input(req, true).await?;
            if !body.is_empty() {
                return Err(bad_body());
            }
            let h = host_id.clone().unwrap_or_default();
            let row = self.recover_device_order(&order_id, &h, &owner).await?;
            let r = self.reconcile_device_order(row, &h, true).await?;
            return Ok(ok_body(self.project(&r)));
        }
        let mut row = self
            .repo
            .find(&owner, &order_id)
            .await?
            .ok_or_else(missing_order)?;
        if device {
            row = self
                .reconcile_device_order(row, host_id.as_deref().unwrap_or(""), false)
                .await?;
        }
        if [
            "claim",
            "resume",
            "cancel",
            "apply",
            "apply-renewal",
            "retry-activation",
        ]
        .contains(&route)
        {
            let input = self.read_input(req, true).await?;
            if !input.is_empty() {
                return Err(bad_body());
            }
        }
        if route == "cancel" {
            if row.dispatch_state == "submitted" {
                if !is_unpaid(&row.status) {
                    return Err(failure(
                        409,
                        "shop_order_paid",
                        "This order was already paid and cannot be cancelled",
                    ));
                }
                if row.status != "reserved" {
                    let mut current = row.clone();
                    let key = self.receipt_key(true).await?;
                    let receipt = receipt::derive_order_receipt(&key, &row.order_id);
                    match self.supplier.status(&row.row_ref(), &receipt).await {
                        Ok(order) => current = self.reflect(&owner, &order).await?,
                        Err(e) if e.code == "shop_order_not_found" => {}
                        Err(e) => return Err(e),
                    }
                    if !is_unpaid(&current.status) {
                        return Err(failure(
                            409,
                            "shop_order_paid",
                            "This order was already paid and cannot be cancelled",
                        ));
                    }
                }
            }
            self.repo.close(&owner, &row.order_id, self.now_s()).await?;
            let current = self.repo.find(&owner, &order_id).await?;
            let Some(current) = current.filter(OrderRow::is_closed) else {
                return Err(failure(
                    409,
                    "shop_order_cannot_cancel",
                    "This order can no longer be cancelled",
                ));
            };
            return Ok(ok_body(self.project(&current)));
        }
        if row.is_closed() {
            if route == "status" {
                return Ok(ok_body(self.project(&row)));
            }
            return Err(failure(
                409,
                "shop_order_cancelled",
                "This order was cancelled",
            ));
        }
        if row.dispatch_state == "unsent" && route == "status" {
            return Ok(ok_body(self.project(&row)));
        }
        if route == "apply" {
            return self
                .apply(&owner, row, host_id.as_deref().unwrap_or(""))
                .await;
        }
        if route == "retry-activation" {
            if row.activation_vm_id.is_none() {
                return self.retry_credit(row).await;
            }
            self.require_activation_admin(raw_owner.as_deref())?;
            if !self.cfg.activation_enabled {
                return Err(failure(
                    503,
                    "shop_activation_disabled",
                    "Automatic CRAG activation is disabled",
                ));
            }
            let now = self.now_s();
            self.repo
                .rearm_activation(&owner, &row.order_id, now, now + ACTIVATION_WINDOW)
                .await?;
            let r = self
                .repo
                .find(&owner, &row.order_id)
                .await?
                .ok_or_else(missing_order)?;
            return Ok(ok_body(self.project(&r)));
        }
        if route == "claim" && row.activation_vm_id.is_some() {
            return Err(failure(
                409,
                "shop_activation_pinned",
                "This order uses automatic activation",
            ));
        }
        if route == "claim" && row.sku == "renewal" {
            return Err(failure(
                403,
                "shop_renewal_apply_required",
                "Apply this renewal from the administrator panel",
            ));
        }
        if route == "apply-renewal" {
            self.require_admin(req)?;
            if row.sku != "renewal" {
                return Err(failure(
                    409,
                    "shop_not_renewal",
                    "Order is not a host subscription renewal",
                ));
            }
        }
        if device && route == "status" && row.activation_phase == "active" {
            return Ok(ok_body(self.project(&row)));
        }
        if route == "status"
            && row.activation_vm_id.is_some()
            && ((self.cfg.activation_enabled && row.activation_next_at.is_some())
                || row.status == "fulfilled")
        {
            return Ok(ok_body(self.project(&row)));
        }
        let key = self.receipt_key(true).await?;
        let receipt = receipt::derive_order_receipt(&key, &row.order_id);
        if route == "resume" {
            let (order, form) = self
                .supplier
                .resume(&row.row_ref(), &receipt, allow_pilot)
                .await?;
            let current = self.reflect(&owner, &order).await?;
            let form = if current.status == "pending" {
                form
            } else {
                None
            };
            return Ok(ok_body(merge_form(self.project(&current), form)));
        }
        if route == "claim" || route == "apply-renewal" {
            let mut remote: Option<Map<String, Value>> = None;
            if row.status == "reserved" || row.redemption_sha256.is_none() {
                let o = self.supplier.status(&row.row_ref(), &receipt).await?;
                row = self.reflect(&owner, &o).await?;
                remote = Some(o);
            }
            if let Some(o) = remote.as_ref().filter(|o| is_direct_credit(o)) {
                if row.status != "fulfilled" {
                    return Err(failure(
                        409,
                        "shop_claim_not_ready",
                        "The CRAG shop order has not been fulfilled",
                    ));
                }
                let synced = self
                    .sync_direct_credit(row.clone(), o, route == "apply-renewal")
                    .await?;
                if route == "apply-renewal" {
                    if synced.activation_phase != "active" {
                        return Err(failure(
                            503,
                            synced
                                .activation_error_code
                                .as_deref()
                                .unwrap_or("shop_credit_sync_failed"),
                            "The renewal was credited, but this host could not sync it yet; it will be retried",
                        ));
                    }
                    return Ok(ok_body(self.sub.status().await.map_err(|_| opaque())?));
                }
                return Err(failure(
                    409,
                    "shop_direct_credit_no_voucher",
                    "This order was credited directly to your host subscription and does not issue a separate voucher code.",
                ));
            }
            let code = self.supplier.claim(&row.row_ref(), &receipt).await?;
            let mut host_status = Value::Null;
            if route == "apply-renewal" {
                host_status = match self.sub.redeem_renewal(&code).await {
                    Ok(v) => v,
                    Err(e) => {
                        return Err(host_checkout_error(&e).unwrap_or_else(|| {
                            failure(503, "shop_renewal_failed", "Could not apply the renewal; refresh subscription status before retrying")
                        }))
                    }
                };
            }
            self.repo.mark_fulfilled(&owner, &row.order_id).await?;
            self.invalidate_access_pass(None);
            return Ok(ok_body(if route == "apply-renewal" {
                host_status
            } else {
                serde_json::json!({ "order_id": row.order_id, "redemption_code": code })
            }));
        }
        // status
        let order = match self.supplier.status(&row.row_ref(), &receipt).await {
            Ok(o) => o,
            Err(e) if e.code == "shop_order_not_found" && row.status == "reserved" => {
                let r = self.repo.find(&owner, &row.order_id).await?.unwrap_or(row);
                return Ok(ok_body(self.project(&r)));
            }
            Err(e) => return Err(e),
        };
        let reflected = match self.reflect(&owner, &order).await {
            Ok(r) => r,
            Err(e) if e.code == "shop_order_not_found" && row.status == "reserved" => {
                let r = self.repo.find(&owner, &row.order_id).await?.unwrap_or(row);
                return Ok(ok_body(self.project(&r)));
            }
            Err(e) => return Err(e),
        };
        if reflected.status == "fulfilled" && row.status != "fulfilled" {
            self.invalidate_access_pass(
                order
                    .get("host_id")
                    .and_then(Value::as_str)
                    .filter(|h| !h.is_empty()),
            );
        }
        let synced = self.sync_direct_credit(reflected, &order, false).await?;
        Ok(ok_body(self.project(&synced)))
    }

    async fn create(
        self: &Arc<Self>,
        req: &ShopRequest,
        owner: &str,
        raw_owner: Option<&str>,
        device: bool,
        host_id: Option<&str>,
    ) -> ShopResult<ShopResponse> {
        let input = create_input(&self.read_input(req, false).await?)?;
        if !self.cfg.owner_prefix.is_empty() && input.vm_id.is_some() {
            return Err(bad_body());
        }
        if device && (input.sku == "renewal" || input.vm_id.is_some()) {
            return Err(failure(
                403,
                "shop_admin_required",
                "Device checkout only supports new host subscriptions",
            ));
        }
        if input.sku == "renewal" {
            self.require_admin(req)?;
        }
        if input.vm_id.is_some() {
            self.require_activation_admin(raw_owner)?;
        }
        let key = self.receipt_key(false).await?;
        let mut selection = input.purchase.clone();
        let coupon = selection.shift_remove("coupon");
        if let Some(Value::String(c)) = coupon {
            selection.insert(
                "coupon_digest".into(),
                Value::String(receipt::coupon_digest(&key, &c)),
            );
        }
        let purchase_json = js::stringify(&Value::Object(selection));
        let _guard = self
            .order_lock(format!("req:{owner}\u{0}{}", input.request_id))
            .await;
        let (row, existing) = self
            .reserve(
                owner,
                raw_owner,
                &input,
                &purchase_json,
                if device { host_id } else { None },
            )
            .await?;
        let _order_guard = self.order_lock(format!("order:{}", row.order_id)).await;
        if row.is_closed() {
            return Ok(ok_body(self.project(&row)));
        }
        let receipt = receipt::derive_order_receipt(&key, &row.order_id);
        let allow_pilot = !device;
        if existing && row.dispatch_state != "unsent" {
            match self
                .supplier
                .resume(&row.row_ref(), &receipt, allow_pilot)
                .await
            {
                Ok((order, form)) => return self.create_result(owner, &order, form).await,
                Err(e) => {
                    let still_reserved = self
                        .repo
                        .find(owner, &row.order_id)
                        .await?
                        .is_some_and(|r| r.status == "reserved");
                    if e.code != "shop_order_not_found" || !still_reserved {
                        return Err(e);
                    }
                }
            }
        }
        let locked_renewal = row.sku == "renewal" && input.purchase.contains_key("renew_order_id");
        let needs_host = locked_renewal
            || row.sku == "access_pass"
            || input.purchase.get("include_access_pass") == Some(&Value::Bool(true));
        let direct = if needs_host {
            Some(self.device_identity()?)
        } else if row.activation_vm_id.is_none() {
            if device {
                host_id.map(str::to_string)
            } else {
                self.try_host_id()
            }
        } else {
            None
        };
        let mut supplier_purchase = input.purchase.clone();
        if let Some(h) = direct {
            supplier_purchase.insert("host_id".into(), Value::String(h));
        }
        let proof = if locked_renewal {
            None
        } else {
            self.renewal_proof(req, &row.sku).await?
        };
        if let Some(expected) = row.expected_amount_minor {
            let quote = self
                .supplier
                .quote(&supplier_purchase, proof.as_deref(), allow_pilot)
                .await?;
            if quote.get("amount_minor").and_then(js::safe_int) != Some(expected) {
                return Err(failure(
                    409,
                    "shop_price_changed",
                    "Price changed; request a new quote and use a new request ID",
                ));
            }
        }
        if let Some(vm) = &row.activation_vm_id {
            if Some(self.pin_target(raw_owner, vm).await?) != row.activation_fingerprint {
                return Err(Self::unavailable_target());
            }
        }
        if self.repo.mark_submitted(owner, &row.order_id).await? == 0 {
            let r = self
                .repo
                .find(owner, &row.order_id)
                .await?
                .ok_or_else(missing_order)?;
            return Ok(ok_body(self.project(&r)));
        }
        let (order, form) = self
            .supplier
            .create(
                &row.row_ref(),
                &receipt,
                proof.as_deref(),
                &supplier_purchase,
                allow_pilot,
            )
            .await?;
        self.create_result(owner, &order, form).await
    }

    async fn create_result(
        &self,
        owner: &str,
        order: &Map<String, Value>,
        form: Option<Value>,
    ) -> ShopResult<ShopResponse> {
        let reflected = self.reflect(owner, order).await?;
        let current = self.sync_direct_credit(reflected, order, false).await?;
        let form = if current.status == "pending" {
            form
        } else {
            None
        };
        Ok(ok_body(merge_form(self.project(&current), form)))
    }

    async fn apply(&self, owner: &str, row: OrderRow, host_id: &str) -> ShopResult<ShopResponse> {
        if row.activation_phase == "active" {
            return Ok(ok_body(self.project(&row)));
        }
        let key = self.receipt_key(true).await?;
        let receipt = receipt::derive_order_receipt(&key, &row.order_id);
        let remote = if row.status == "fulfilled" && row.redemption_sha256.is_some() {
            None
        } else {
            Some(self.supplier.status(&row.row_ref(), &receipt).await?)
        };
        let current = match &remote {
            Some(o) => self.reflect(owner, o).await?,
            None => row.clone(),
        };
        if current.status != "fulfilled" {
            return Err(failure(
                409,
                "shop_claim_not_ready",
                "The CRAG shop order has not been fulfilled",
            ));
        }
        if let Some(o) = remote.as_ref().filter(|o| is_direct_credit(o)) {
            let synced = self.sync_direct_credit(current, o, true).await?;
            return Ok(ok_body(self.project(&synced)));
        }
        let code = self.supplier.claim(&row.row_ref(), &receipt).await?;
        let digest = sha_hex(&code);
        if row
            .redemption_sha256
            .as_deref()
            .is_some_and(|d| d != digest)
        {
            return Err(failure(
                409,
                "shop_redemption_changed",
                "The supplier returned a different voucher for this order. Ask the administrator to reconcile it.",
            ));
        }
        if self
            .repo
            .associate_redemption(owner, &row.order_id, &digest)
            .await?
            != 1
        {
            return Err(failure(
                409,
                "shop_redemption_changed",
                "The voucher association changed while applying this order. Check the original order before retrying.",
            ));
        }
        if let Err(e) = self
            .sub
            .redeem_device_order(host_id, &code, &row.order_id)
            .await
        {
            if e.code == "crag_subscription_host_package_unready" {
                return Err(failure(
                    409,
                    "shop_device_package_unready",
                    "No trusted host CRAG package available to apply the order",
                ));
            }
            return Err(host_checkout_error(&e)
                .or_else(|| device_apply_failure(&e))
                .unwrap_or_else(|| {
                    failure(
                        409,
                        "shop_device_apply_failed",
                        "Could not apply this order to the host; retry the same order",
                    )
                }));
        }
        self.repo
            .mark_active_by_digest(owner, &row.order_id, &digest)
            .await?;
        self.invalidate_access_pass(Some(host_id));
        let r = self
            .repo
            .find(owner, &row.order_id)
            .await?
            .ok_or_else(missing_order)?;
        Ok(ok_body(self.project(&r)))
    }

    // ------------------------------------------------------------------ polling (jobs)

    /// `pollOrderExpiry()`: close one unpaid checkout older than the payment window per tick,
    /// after the supplier confirms it is still unpaid.
    pub async fn poll_order_expiry(&self) -> ShopResult<()> {
        let Ok(_g) = self.expiring.try_lock() else {
            return Ok(());
        };
        let cutoff = self.now_s() - PAYMENT_WINDOW;
        let Some(row) = self
            .repo
            .next_expired(&self.cfg.owner_prefix, cutoff)
            .await?
        else {
            return Ok(());
        };
        let _lock = self.order_lock(format!("order:{}", row.order_id)).await;
        if row.status != "reserved" {
            let key = self.receipt_key(true).await?;
            let receipt = receipt::derive_order_receipt(&key, &row.order_id);
            let mut current = row.clone();
            match self.supplier.status(&row.row_ref(), &receipt).await {
                Ok(o) => match self.reflect(&row.owner, &o).await {
                    Ok(r) => current = r,
                    Err(e) if e.code == "shop_order_not_found" => {}
                    Err(_) => return Ok(()),
                },
                Err(e) if e.code == "shop_order_not_found" => {}
                Err(_) => return Ok(()),
            }
            if !is_unpaid(&current.status) {
                return Ok(());
            }
        }
        self.repo.expire(&row.order_id, self.now_s()).await?;
        Ok(())
    }

    /// `retry-activation` of an unpinned order: a fresh retry window and an immediate check. The
    /// answer is the order as it stands, synced or not.
    async fn retry_credit(&self, row: OrderRow) -> ShopResult<ShopResponse> {
        if row.activation_phase == "active" {
            return Ok(ok_body(self.project(&row)));
        }
        let key = self.receipt_key(true).await?;
        let receipt = receipt::derive_order_receipt(&key, &row.order_id);
        let order = self.supplier.status(&row.row_ref(), &receipt).await?;
        let row = self.reflect(&row.owner, &order).await?;
        if is_unpaid(&row.status) {
            return Err(failure(
                409,
                "shop_claim_not_ready",
                "The CRAG shop order has not been fulfilled",
            ));
        }
        if row.status == "fulfilled" && !is_direct_credit(&order) {
            return Err(failure(
                409,
                "shop_activation_not_pinned",
                "This order uses manual activation",
            ));
        }
        let now = self.now_s();
        let row = self
            .repo
            .rearm_credit(&row, now, now + ACTIVATION_WINDOW)
            .await?
            .unwrap_or(row);
        let synced = self.sync_direct_credit(row, &order, true).await?;
        Ok(ok_body(self.project(&synced)))
    }

    /// Follow unpinned orders without anyone looking at the page: payment, then the credit's sync
    /// onto this host, with retries. Pinned orders are [`Self::poll_activation`]'s.
    pub async fn poll_credit(&self) -> ShopResult<()> {
        let Ok(_g) = self.crediting.try_lock() else {
            return Ok(());
        };
        for _ in 0..CREDIT_BATCH {
            let now = self.now_s();
            let Some(row) = self
                .repo
                .next_credit(&self.cfg.owner_prefix, now, now - ACTIVATION_WINDOW)
                .await?
            else {
                break;
            };
            self.check_credit(row).await?;
        }
        Ok(())
    }

    async fn check_credit(&self, row: OrderRow) -> ShopResult<()> {
        let now = self.now_s();
        let lease = now + ACTIVATION_LEASE;
        if self
            .repo
            .take_credit_lease(&row, lease, now + ACTIVATION_WINDOW)
            .await?
            == 0
        {
            return Ok(());
        }
        let _lock = self.order_lock(format!("order:{}", row.order_id)).await;
        let Some(row) = self.repo.find(&row.owner, &row.order_id).await? else {
            return Ok(());
        };
        if row.activation_next_at != Some(lease) || row.is_closed() {
            return Ok(());
        }
        let key = self.receipt_key(true).await?;
        let receipt = receipt::derive_order_receipt(&key, &row.order_id);
        let order = match self.supplier.status(&row.row_ref(), &receipt).await {
            Ok(o) => Some(o),
            Err(e) => {
                tracing::debug!(target: "crag-shop", order = %row.order_id, code = %e.code, "order status deferred");
                None
            }
        };
        let row = match &order {
            Some(o) => match self.reflect(&row.owner, o).await {
                Ok(r) => r,
                Err(e) => {
                    tracing::warn!(target: "crag-shop", order = %row.order_id, code = %e.code, "order reply not applied");
                    row
                }
            },
            None => row,
        };
        if let Some(o) = order.as_ref().filter(|_| row.status == "fulfilled") {
            if is_direct_credit(o) {
                self.sync_direct_credit(row, o, true).await?;
            } else {
                // A voucher order: the buyer claims the code, nothing left to follow.
                self.repo.finish_lease(&row.order_id, lease, None).await?;
            }
            return Ok(());
        }
        let now = self.now_s();
        let deadline = row.activation_deadline.unwrap_or(0);
        if now >= deadline && !is_unpaid(&row.status) && row.activation_error_code.is_none() {
            self.fail_credit(&row, "shop_fulfillment_timeout", None, None)
                .await?;
            return Ok(());
        }
        let delay = match now - row.reserved_at {
            ..120 => 5,
            120..PAYMENT_WINDOW => 20,
            _ => 300,
        };
        let next = (now < deadline).then(|| (now + delay).min(deadline));
        self.repo.finish_lease(&row.order_id, lease, next).await?;
        Ok(())
    }

    /// `pollActivation()`: lease one due pinned order (CAS on `activation_next_at`), advance it
    /// to fulfilled, claim + redeem through the subscription, then activate on the pinned slot.
    pub async fn poll_activation(self: &Arc<Self>) -> ShopResult<()> {
        if !self.cfg.activation_enabled {
            return Ok(());
        }
        let Ok(_g) = self.processing.try_lock() else {
            return Ok(());
        };
        let now = self.now_s();
        let Some(row) = self
            .repo
            .next_activation(&self.cfg.owner_prefix, now)
            .await?
        else {
            return Ok(());
        };
        let Some(next_at) = row.activation_next_at else {
            return Ok(());
        };
        let lease = now + ACTIVATION_LEASE;
        if self.repo.take_lease(&row.order_id, next_at, lease).await? == 0 {
            return Ok(());
        }
        let _lock = self.order_lock(format!("order:{}", row.order_id)).await;
        let delay = 300i64.min(5 * 2i64.pow(row.activation_attempts.clamp(0, 6) as u32));
        let deadline = row.activation_deadline.unwrap_or(0);
        let next_retry = |me: &Self| {
            let n = me.now_s();
            if n >= deadline {
                None
            } else {
                Some((n + delay).min(deadline))
            }
        };
        if now >= deadline {
            self.repo.finish_lease(&row.order_id, lease, None).await?;
            return Ok(());
        }
        let result = self.activate_leased(&row, lease).await;
        match result {
            Ok(()) => {
                self.invalidate_access_pass(None);
                Ok(())
            }
            Err(e) if e.code == "shop_activation_superseded" => {
                self.repo
                    .finish_lease(&row.order_id, lease, next_retry(self))
                    .await?;
                Ok(())
            }
            Err(e) => {
                let terminal = is_terminal_activation_error(&e.code)
                    && !(e.code == "auth_forbidden"
                        && e.recovery.as_deref() == Some("unavailable"));
                let (code, recovery, rid) = sanitize_activation_failure(
                    &e.code,
                    e.recovery.as_deref(),
                    e.authority_request_id.as_deref(),
                );
                let next = if terminal { None } else { next_retry(self) };
                self.repo
                    .record_failure(
                        &row.order_id,
                        lease,
                        next,
                        code.as_deref(),
                        recovery.as_deref(),
                        rid.as_deref(),
                    )
                    .await?;
                Ok(())
            }
        }
    }

    /// `dbForLease()`: the lease is still ours and unexpired.
    async fn check_lease(&self, row: &OrderRow, lease: i64) -> CragResult<()> {
        let current = self
            .repo
            .find(&row.owner, &row.order_id)
            .await
            .map_err(|e| to_crag(e.into()))?;
        if self.now_s() >= lease || current.and_then(|r| r.activation_next_at) != Some(lease) {
            return Err(to_crag(failure(
                409,
                "shop_activation_superseded",
                "Order activation was deferred",
            )));
        }
        Ok(())
    }

    async fn activate_leased(self: &Arc<Self>, row: &OrderRow, lease: i64) -> CragResult<()> {
        if row.status != "fulfilled" {
            let key = self.receipt_key(true).await.map_err(to_crag)?;
            let receipt = receipt::derive_order_receipt(&key, &row.order_id);
            let order = self
                .supplier
                .status(&row.row_ref(), &receipt)
                .await
                .map_err(to_crag)?;
            self.check_lease(row, lease).await?;
            if self
                .reflect(&row.owner, &order)
                .await
                .map_err(to_crag)?
                .status
                != "fulfilled"
            {
                self.repo
                    .finish_lease(&row.order_id, lease, {
                        let n = self.now_s();
                        let deadline = row.activation_deadline.unwrap_or(0);
                        let delay =
                            300i64.min(5 * 2i64.pow(row.activation_attempts.clamp(0, 6) as u32));
                        if n >= deadline {
                            None
                        } else {
                            Some((n + delay).min(deadline))
                        }
                    })
                    .await
                    .map_err(|e| to_crag(e.into()))?;
                return Ok(());
            }
        }
        let authorize: AsyncCheck = {
            let me = Arc::clone(self);
            let r = row.clone();
            Arc::new(move || {
                let me = Arc::clone(&me);
                let r = r.clone();
                Box::pin(async move {
                    me.check_lease(&r, lease).await?;
                    me.require_activation_admin(Some(&r.owner)).map_err(to_crag)
                })
            })
        };
        authorize().await?;
        let claim: AsyncClaim = {
            let me = Arc::clone(self);
            let r = row.clone();
            Arc::new(move || {
                let me = Arc::clone(&me);
                let r = r.clone();
                Box::pin(async move {
                    me.check_lease(&r, lease).await?;
                    let key = me.receipt_key(false).await.map_err(to_crag)?;
                    let receipt = receipt::derive_order_receipt(&key, &r.order_id);
                    me.supplier
                        .claim(&r.row_ref(), &receipt)
                        .await
                        .map_err(to_crag)
                })
            })
        };
        let on_redeemed: AsyncCheck = {
            let me = Arc::clone(self);
            let r = row.clone();
            Arc::new(move || {
                let me = Arc::clone(&me);
                let r = r.clone();
                Box::pin(async move {
                    me.check_lease(&r, lease).await?;
                    me.repo
                        .mark_phase_redeemed(&r.order_id)
                        .await
                        .map_err(|e| to_crag(e.into()))?;
                    Ok(())
                })
            })
        };
        self.sub
            .activate_order(ActivateOrder {
                order_id: Some(row.order_id.clone()),
                vm_id: row.activation_vm_id.clone().unwrap_or_default(),
                fingerprint: row.activation_fingerprint.clone().unwrap_or_default(),
                redeemed: row.activation_phase == "redeemed",
                authorize: Some(authorize),
                claim,
                on_redeemed: Some(on_redeemed),
            })
            .await?;
        self.check_lease(row, lease).await?;
        self.repo
            .mark_phase_active(&row.order_id)
            .await
            .map_err(|e| to_crag(e.into()))?;
        Ok(())
    }
}

fn is_cached_catalog(v: &Value) -> bool {
    v.get("plans").is_some_and(Value::is_array)
        && v.get("payment_methods").is_some_and(Value::is_array)
}

/// The device checkout cookie (`/(?:^|;\s*)kin_crag_device_checkout=([A-Za-z0-9_-]{43})(?:;|$)/`).
pub fn device_cookie(header: Option<&str>) -> Option<String> {
    let h = header?;
    let needle = format!("{DEVICE_COOKIE}=");
    let mut start = 0;
    while let Some(i) = h[start..].find(&needle) {
        let at = start + i;
        let before_ok = at == 0 || {
            let pre = h[..at].trim_end_matches(|c: char| js::is_js_space(c));
            pre.ends_with(';')
        };
        let v = &h[at + needle.len()..];
        let tok: String = v.chars().take(43).collect();
        let after = &v[tok.len()..];
        if before_ok
            && tok.len() == 43
            && tok
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
            && (after.is_empty() || after.starts_with(';'))
        {
            return Some(tok);
        }
        start = at + needle.len();
    }
    None
}

/// `new Date(ms).toISOString()`.
pub fn iso_millis(ms: i64) -> String {
    let days = ms.div_euclid(86_400_000);
    let rem = ms.rem_euclid(86_400_000);
    let (y, m, d) = civil(days);
    format!(
        "{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}.{:03}Z",
        rem / 3_600_000,
        (rem / 60_000) % 60,
        (rem / 1000) % 60,
        rem % 1000
    )
}

fn civil(z: i64) -> (i64, i64, i64) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    (if m <= 2 { y + 1 } else { y }, m, d)
}

/// The CRAG shop over the real host subscription (server.mjs:2118 `subscription: cragSubscription`).
impl ShopSubscription for crate::subscription::HostSubscription {
    fn purchase_device_id(&self) -> CragResult<String> {
        self.identity()
    }
    fn status(&self) -> BoxFut<'_, CragResult<Value>> {
        Box::pin(async move { Ok(crate::subscription::HostSubscription::status(self).await) })
    }
    fn sync_credit(&self) -> BoxFut<'_, CragResult<()>> {
        Box::pin(crate::subscription::HostSubscription::sync_credit(self))
    }
    fn renewal_proof(&self) -> BoxFut<'_, CragResult<String>> {
        Box::pin(crate::subscription::HostSubscription::renewal_proof(self))
    }
    fn pin_order_target<'a>(&'a self, vm_id: &'a str) -> BoxFut<'a, CragResult<String>> {
        Box::pin(crate::subscription::HostSubscription::pin_order_target(
            self, vm_id,
        ))
    }
    fn list_order_targets(&self) -> Option<BoxFut<'_, CragResult<Vec<String>>>> {
        Some(Box::pin(
            crate::subscription::HostSubscription::list_order_targets(self),
        ))
    }
    fn slots_summary(&self) -> Option<BoxFut<'_, CragResult<Value>>> {
        Some(Box::pin(
            crate::subscription::HostSubscription::slots_summary(self),
        ))
    }
    fn is_redemption_applied(&self, host_id: &str, digest: &str) -> CragResult<bool> {
        crate::subscription::HostSubscription::is_redemption_applied(self, host_id, digest)
    }
    fn redeem_device_order<'a>(
        &'a self,
        host_id: &'a str,
        voucher: &'a str,
        order_id: &'a str,
    ) -> BoxFut<'a, CragResult<()>> {
        Box::pin(crate::subscription::HostSubscription::redeem_device_order(
            self,
            host_id,
            voucher,
            Some(order_id),
        ))
    }
    fn redeem_renewal<'a>(&'a self, voucher: &'a str) -> BoxFut<'a, CragResult<Value>> {
        Box::pin(async move {
            Ok(self
                .redeem(voucher, true, None, None)
                .await?
                .unwrap_or(Value::Null))
        })
    }
    fn activate_order(&self, req: ActivateOrder) -> BoxFut<'_, CragResult<Value>> {
        Box::pin(async move {
            let bound = crate::subscription::HostSubscription::activate_order(
                self,
                crate::subscription::redeem::OrderActivation {
                    order_id: req.order_id,
                    vm_id: req.vm_id,
                    fingerprint: req.fingerprint,
                    redeemed: req.redeemed,
                    authorize: req.authorize,
                    claim: req.claim,
                    on_redeemed: req.on_redeemed,
                },
            )
            .await?;
            Ok(serde_json::json!({ "seat": bound.seat, "activated": bound.activated.map(|l| l.0) }))
        })
    }
}
