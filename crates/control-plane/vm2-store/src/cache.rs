//! In-process caches with explicit invalidation, built on `gateway_store::cache::GatewayCache`
//! (L1 + negative L1, key prefixes / epochs / NOTIFY payload byte-compatible with Node's
//! `MultiTierCacheClient`). Production has no Redis, so only the L1 side is used; several
//! processes (Rust blue/green, or Node during a rollback window) stay coherent through
//! `LISTEN/NOTIFY vm2api_cache_invalidate` (`{"origin","keys","prefixes"}`, < 7500 bytes).
//!
//! Typed domains keep Node's logical key names and the TTLs Node actually ran with in L1-only
//! mode: EntityCache `l1TtlMs` 15 s (settings, users, pool access), groups 30 s, API keys 15 s
//! (negative 30 s), each with ±10 % jitter (min 500 ms) like `_applyJitter`.

use crate::config::CacheConfig;
use aes_gcm::aead::OsRng;
use aes_gcm::aead::rand_core::RngCore;
use gateway_store::cache::{GatewayCache, GatewayCacheConfig};
use gateway_store::db::StoreDatabase;
use gateway_store::traits::CacheInvalidator;
use parking_lot::RwLock;
use serde::Serialize;
use serde::de::DeserializeOwned;
use std::future::Future;
use std::marker::PhantomData;
use std::sync::Arc;
use std::time::Duration;

pub use gateway_store::cache::PG_NOTIFY_CHANNEL as NOTIFY_CHANNEL;

// Node logical key prefixes (src/lib/cache/entity-cache.mjs, api-key-cache.mjs, index.mjs).
pub const ENTITY_PREFIX: &str = "entity:";
pub const USER_PREFIX: &str = "entity:user:";
pub const USER_ID_PREFIX: &str = "entity:user:id:";
pub const USER_NAME_PREFIX: &str = "entity:user:name:";
pub const GROUP_PREFIX: &str = "entity:group:";
pub const GROUP_RATE_PREFIX: &str = "entity:group:rate:";
pub const SETTING_PREFIX: &str = "entity:setting:";
pub const POOL_PREFIX: &str = "entity:pool:";
/// Rust-only: `vm_pools.claude_client_policy` (Node read it uncached on every request).
pub const POOL_POLICY_PREFIX: &str = "entity:pool:client_policy:";
pub const APIKEY_PREFIX: &str = "apikey:";
pub use gateway_store::APIKEY_AUTH_PREFIX;
pub const RISK_GUARDS_PREFIX: &str = "risk:guards:";
pub const RISK_BANS_SESSION_PREFIX: &str = "risk:bans:session:";
pub const RISK_BANS_DEVICE_PREFIX: &str = "risk:bans:device:";

/// Effective L1 lifetimes in Node's L1-only mode.
pub const SETTING_TTL_MS: i64 = 15_000;
pub const USER_TTL_MS: i64 = 15_000;
pub const GROUP_TTL_MS: i64 = 30_000;
pub const POOL_TTL_MS: i64 = 15_000;
pub const API_KEY_NEG_TTL_MS: i64 = 30_000;

/// Usage a Codex lifecycle misses on its own row. New usage counts on the row itself, so a stale
/// entry only delays the recovered part.
pub const LIFECYCLE_RECOVERY_PREFIX: &str = "lifecycle:recovery:";
pub const LIFECYCLE_RECOVERY_TTL_MS: i64 = 60_000;

/// `_applyJitter(ttl, 0, true)`: ±10 %, never below 500 ms.
pub fn apply_jitter(ttl_ms: i64) -> i64 {
    if ttl_ms <= 0 {
        return 0;
    }
    let r = (OsRng.next_u32() as f64 / u32::MAX as f64) * 2.0 - 1.0;
    let delta = (r * ttl_ms as f64 * 0.1).round() as i64;
    (ttl_ms + delta).max(500)
}

fn jittered(ttl_ms: i64) -> Duration {
    Duration::from_millis(apply_jitter(ttl_ms) as u64)
}

/// One invalidation event (Node `{ keys, prefixes }`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
#[must_use]
pub struct Invalidation {
    pub keys: Vec<String>,
    pub prefixes: Vec<String>,
}

impl Invalidation {
    pub fn keys(keys: impl IntoIterator<Item = String>) -> Self {
        Self {
            keys: keys.into_iter().collect(),
            prefixes: Vec::new(),
        }
    }
    pub fn prefixes(prefixes: impl IntoIterator<Item = impl Into<String>>) -> Self {
        Self {
            keys: Vec::new(),
            prefixes: prefixes.into_iter().map(Into::into).collect(),
        }
    }
    pub fn is_empty(&self) -> bool {
        self.keys.is_empty() && self.prefixes.is_empty()
    }
}

/// A typed cache domain: values live in the shared L1 under `prefix + id`.
pub struct TypedCache<V> {
    gw: Arc<GatewayCache>,
    prefix: &'static str,
    ttl_ms: i64,
    enabled: bool,
    _v: PhantomData<fn() -> V>,
}

impl<V: Serialize + DeserializeOwned + Clone> TypedCache<V> {
    pub fn key(&self, id: &str) -> String {
        format!("{}{id}", self.prefix)
    }

    pub fn get(&self, id: &str) -> Option<V> {
        if !self.enabled {
            return None;
        }
        self.gw.get_l1::<V>(&self.key(id))
    }

    pub fn put(&self, id: &str, value: &V) {
        if self.enabled {
            self.gw.set_l1(self.key(id), value, jittered(self.ttl_ms));
        }
    }

    /// Read-through: cached value, or run `load` and cache its result (including `None`s).
    pub async fn get_or_load<F, Fut, E>(&self, id: &str, load: F) -> Result<V, E>
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = Result<V, E>>,
    {
        if !self.enabled {
            return load().await;
        }
        self.gw
            .get_or_load_l1(self.key(id), || jittered(self.ttl_ms), load)
            .await
    }

    pub fn remove(&self, id: &str) {
        self.gw.delete_l1(&self.key(id));
    }
}

/// Listener reason of invalidations the hub forwards into the bridged data-plane cache. It is the
/// peer-payload reason on purpose: data-plane listeners treat any other reason as a local write or
/// reconnect purge and reload whole snapshots (risk index, pool policies), but a control-plane
/// write only touches the prefixes it names. The inbound side skips it (peer payloads reach the
/// hub through the payload listener, forwarded ones were applied before forwarding).
pub const BRIDGE_REASON: &str = "remote_invalidation";

/// The process's data-plane cache (`GatewayStore.cache`) and pool the hub forwards to.
struct GatewayBridge {
    cache: Arc<GatewayCache>,
    db: StoreDatabase,
}

/// Registry of the store's cache domains plus routing of table mutations to invalidations.
pub struct CacheHub {
    pub config: CacheConfig,
    gw: Arc<GatewayCache>,
    publish_to: RwLock<Option<deadpool_postgres::Pool>>,
    bridge: RwLock<Option<GatewayBridge>>,
}

impl CacheHub {
    pub fn new(config: CacheConfig) -> Arc<Self> {
        let gw = Arc::new(GatewayCache::new(GatewayCacheConfig {
            l1_max_items: config.l1_max_items.max(64) as usize,
            neg_max_items: 4_096,
            redis_url: None,
            redis_state_url: None,
            ..GatewayCacheConfig::default()
        }));
        Arc::new(Self {
            config,
            gw,
            publish_to: RwLock::new(None),
            bridge: RwLock::new(None),
        })
    }

    /// Bridge the hub to the process's data-plane cache without sharing its L1 (the same
    /// `apikey:auth:v2:<hash>` key holds a `vm2_store` `ApiKeyRecord` here and a `gateway_store`
    /// `ApiKeyAuthRecord` there).
    /// - Outbound: every [`CacheHub::invalidate`] is also applied to `cache` (L1 + listeners
    ///   synchronously, Redis + peers asynchronously, see `GatewayCache::invalidate_and_publish`).
    /// - Inbound: invalidations `cache` applies itself (data-plane writes, Redis Pub/Sub,
    ///   PG NOTIFY, reconnect purges) clear the hub's L1 only, over the subscriptions `cache`
    ///   already runs (no second LISTEN connection) and without forwarding them back.
    pub fn bridge_gateway(self: &Arc<Self>, cache: Arc<GatewayCache>, db: StoreDatabase) {
        let weak = Arc::downgrade(self);
        cache.register_listener(move |prefixes, reason| {
            if reason == Some(BRIDGE_REASON) {
                return;
            }
            if let Some(hub) = weak.upgrade() {
                hub.apply_local(&Invalidation::prefixes(prefixes.iter().cloned()));
            }
        });
        let weak = Arc::downgrade(self);
        cache.register_remote_payload_listener(move |payload| {
            let Some(hub) = weak.upgrade() else { return };
            let mut inv = Invalidation {
                keys: payload.keys.clone(),
                prefixes: payload.prefixes.clone(),
            };
            inv.keys.extend(payload.bypass_l2_keys.iter().cloned());
            if payload.bypass_all_l2 {
                inv.prefixes.push(APIKEY_PREFIX.to_string());
            }
            hub.apply_local(&inv);
        });
        *self.bridge.write() = Some(GatewayBridge { cache, db });
    }

    pub fn enabled(&self) -> bool {
        !self.config.disabled
    }

    pub fn gateway(&self) -> &Arc<GatewayCache> {
        &self.gw
    }

    pub fn instance_id(&self) -> &str {
        self.gw.instance_id()
    }

    pub fn domain<V: Serialize + DeserializeOwned + Clone>(
        &self,
        prefix: &'static str,
        ttl_ms: i64,
    ) -> Arc<TypedCache<V>> {
        Arc::new(TypedCache {
            gw: self.gw.clone(),
            prefix,
            ttl_ms,
            enabled: self.enabled(),
            _v: PhantomData,
        })
    }

    /// Negative API-key entries (keyed by the bare hash, like Node and gateway-store).
    pub fn api_key_negative(&self, hash: &str) -> bool {
        self.enabled() && self.gw.is_neg_cached(hash)
    }
    pub fn set_api_key_negative(&self, hash: &str) {
        if self.enabled() {
            self.gw
                .set_neg_cached(hash.to_string(), jittered(API_KEY_NEG_TTL_MS));
        }
    }
    pub fn clear_api_key_negative(&self, hash: &str) {
        self.gw.delete_neg_cached(hash);
    }

    /// Subscribe local state (snapshots) to prefix invalidations, local and remote.
    pub fn register_listener<F>(&self, f: F)
    where
        F: Fn(&[String], Option<&str>) + Send + Sync + 'static,
    {
        self.gw.register_listener(f);
    }

    fn apply_local(&self, inv: &Invalidation) {
        for k in &inv.keys {
            self.gw.delete_l1(k);
            self.gw.delete_neg_cached(k);
            if let Some(hash) = k.strip_prefix(APIKEY_AUTH_PREFIX) {
                self.gw.delete_neg_cached(hash);
            }
        }
        if !inv.prefixes.is_empty() {
            self.gw.invalidate_prefixes(&inv.prefixes, Some("local"));
        }
    }

    /// Drop the entries locally, then in the bridged data-plane cache (which also tells peers) or,
    /// unbridged, through the NOTIFY bridge when it runs.
    pub fn invalidate(&self, inv: Invalidation) {
        if inv.is_empty() {
            return;
        }
        self.apply_local(&inv);
        let bridge = self
            .bridge
            .read()
            .as_ref()
            .map(|b| (Arc::clone(&b.cache), b.db.clone()));
        if let Some((cache, db)) = bridge {
            cache.invalidate_and_publish(inv.keys, inv.prefixes, Some(BRIDGE_REASON), Some(db));
            return;
        }
        let Some(pool) = self.publish_to.read().clone() else {
            return;
        };
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            let gw = self.gw.clone();
            handle.spawn(async move {
                gw.publish_invalidation_with_keys(
                    &inv.keys,
                    &inv.prefixes,
                    Some(&StoreDatabase::Postgres(pool)),
                )
                .await;
            });
        }
    }

    /// Apply a peer's NOTIFY payload (own events are ignored by origin).
    pub fn apply_remote(&self, payload: &str) -> usize {
        self.gw.apply_remote_invalidation(payload)
    }

    /// Clear every local entry and tell listeners (used after a NOTIFY reconnect).
    pub fn clear_all_local(&self, reason: &str) -> usize {
        self.gw.invalidate_all_after_reconnect(reason)
    }

    /// Table-level routing (`onDbTablesMutated`, `src/lib/cache/index.mjs:220`) for the domains
    /// the store caches. `api_keys:usage` (routine usage) deliberately invalidates nothing.
    pub fn on_tables_mutated(&self, tables: &[&str]) {
        let prefixes = table_prefixes(tables);
        if !prefixes.is_empty() {
            self.invalidate(Invalidation::prefixes(prefixes));
        }
    }

    /// The invalidation a write to `tables` must publish (same routing as
    /// [`CacheHub::on_tables_mutated`]), as the `vm2-core` type carried by `Committed<T>`.
    pub fn tables_invalidation(tables: &[&str]) -> vm2_core::Invalidation {
        vm2_core::Invalidation::prefixes(table_prefixes(tables))
    }
}

/// Scheduler domain / snapshot prefixes (`scheduler.bumpRevision`, scheduler-cache.mjs:18-19).
pub const SCHED_PREFIX: &str = "sched:";
pub const SCHED_SNAPSHOT_PREFIX: &str = "sched:snap:";
pub const BILLING_BALANCE_PREFIX: &str = "billing:bal:";
pub const BILLING_RATE_LIMIT_PREFIX: &str = "billing:rl:";
pub const POOL_ACCESS_PREFIX: &str = "entity:pool:access:";
pub const VM_OWNER_PREFIX: &str = "entity:vm:owner:";
pub const NAMES_PREFIX: &str = "entity:names:";
pub const OWNER_KEYS_PREFIX: &str = "entity:ownerkeys:";
pub const DASH_PREFIX: &str = "dash:";
/// Prefixes [`table_prefixes`] adds for Rust-only caches (not emitted by Node).
pub const RUST_ONLY_PREFIXES: &[&str] = &[POOL_POLICY_PREFIX, RISK_GUARDS_PREFIX];

/// Node `RISK_BAN_PREFIX` (intercept-gate.mjs:424): `invalidateRiskBanCache()` without a kind.
pub const RISK_BANS_PREFIX: &str = "risk:bans:";

/// `NAMESPACE_ALIASES` of dashboard-cache.mjs for the namespaces table writes touch.
fn dash_namespace(ns: &str) -> &'static [&'static str] {
    match ns {
        "panel" => &["panel", "panel-totals", "ops-window"],
        "filter-options" => &["filter-options"],
        _ => &[],
    }
}

/// `expandNamespacePrefixes(ns)` of dashboard-cache.mjs (`dashboard.invalidateNamespaces`):
/// the `dash:<alias>:` prefixes of one dashboard namespace (unknown names map to themselves).
pub fn dashboard_prefixes(ns: &str) -> Vec<String> {
    let aliases: &[&str] = match ns.trim() {
        "" => &[],
        "overview" => &["overview", "usage-overview"],
        "stats" => &[
            "stats",
            "statistics",
            "statistics-leaderboard",
            "stats-filtered",
        ],
        "panel" => &["panel", "panel-vms", "panel-totals", "ops-window"],
        other => return vec![format!("{DASH_PREFIX}{other}:")],
    };
    aliases
        .iter()
        .map(|a| format!("{DASH_PREFIX}{a}:"))
        .collect()
}

/// Node `onDbTablesMutated` (`src/lib/cache/index.mjs:220-340`) flattened into the cache prefixes
/// it invalidates (auth / billing / entity domains, display names, vm owners, risk bans,
/// scheduler revision `sched:` + `sched:snap:`, dashboard namespaces `dash:<ns>:`).
/// `api_keys:usage` and `<table>:hit` tokens route nowhere. Sorted and de-duplicated; covered by
/// a Node golden (tests/golden/cache_routing.json). Rust-only additions: `entity:pool:client_policy:`
/// and `risk:guards:` (RUST_ONLY_PREFIXES) for caches Node did not have, and the scheduler revision
/// for endpoint / cluster-node writes and `codex_slot_runtime` (as Node's later `bumpRevision` list).
pub fn table_prefixes(tables: &[&str]) -> Vec<String> {
    let set: std::collections::HashSet<String> = tables.iter().map(|t| t.to_lowercase()).collect();
    let has = |t: &str| set.contains(t);
    let mut out: Vec<String> = Vec::new();
    let mut panel_ns: Vec<&str> = Vec::new();
    {
        let mut push = |p: &str| {
            if !out.iter().any(|x| x == p) {
                out.push(p.to_string());
            }
        };
        if has("api_keys") {
            push(APIKEY_AUTH_PREFIX);
            push(BILLING_BALANCE_PREFIX);
            push(BILLING_RATE_LIMIT_PREFIX);
            push(&format!("{NAMES_PREFIX}api_keys:"));
            push(OWNER_KEYS_PREFIX);
            panel_ns.extend(["panel", "filter-options"]);
        } else if has("api_key_pool_bindings") {
            push(APIKEY_AUTH_PREFIX);
        }
        if [
            "api_key_pool_bindings",
            "scheduler_pools",
            "scheduler_pool_members",
            "vm_pools",
            "vm_pool_members",
        ]
        .iter()
        .any(|t| has(t))
        {
            push(POOL_ACCESS_PREFIX);
            // Rust-only: the cached `vm_pools.claude_client_policy` (DIFFERENCES.md #6).
            push(POOL_POLICY_PREFIX);
            panel_ns.push("panel");
        }
        if has("users") || has("groups") {
            // Rust-only: gateway auth records embed the owner's status / concurrency and the
            // group's rate multiplier (`LEFT JOIN users` / `groups`), so they go stale too.
            push(APIKEY_AUTH_PREFIX);
        }
        if has("users") {
            push(BILLING_BALANCE_PREFIX);
            push(BILLING_RATE_LIMIT_PREFIX);
            push(USER_PREFIX);
            push(&format!("{NAMES_PREFIX}users:"));
            panel_ns.extend(["panel", "filter-options"]);
        } else if has("redeem_codes") {
            push(BILLING_BALANCE_PREFIX);
            push(BILLING_RATE_LIMIT_PREFIX);
        }
        if has("groups") || has("account_groups") {
            push(GROUP_PREFIX);
            panel_ns.extend(["panel", "filter-options"]);
        }
        if has("settings") {
            push(SETTING_PREFIX);
            panel_ns.push("panel");
        }
        if has("vms") || has("vm_pools") || has("vm_pool_members") {
            push(VM_OWNER_PREFIX);
            push(&format!("{NAMES_PREFIX}vms:"));
            panel_ns.extend(["panel", "filter-options"]);
        } else if has("gemini_environment_owners") {
            push(VM_OWNER_PREFIX);
            panel_ns.extend(["panel", "filter-options"]);
        }
        if has("proxies") {
            panel_ns.push("panel");
        }
        if has("accounts") {
            push(&format!("{NAMES_PREFIX}accounts:"));
            panel_ns.extend(["panel", "filter-options"]);
        }
        if has("slot_identities") {
            push(&format!("{NAMES_PREFIX}vms:"));
            panel_ns.extend(["panel", "filter-options"]);
        }
        if has("credential_lifecycles") {
            panel_ns.push("panel");
        }
        if has("refusal_session_blocks") {
            push(RISK_BANS_SESSION_PREFIX);
        }
        if has("refusal_device_blocks") || has("risk_device_aliases") {
            push(RISK_BANS_DEVICE_PREFIX);
        }
        if has("refusal_guards") {
            // Rust-only: the guard snapshot listener (Node re-read the guards every 60 s).
            push(RISK_GUARDS_PREFIX);
        }
        if [
            "accounts",
            "account_runtime",
            "codex_slot_runtime",
            "account_groups",
            "groups",
            "vms",
            "gemini_environment_owners",
            "vm_pools",
            "vm_pool_members",
            "scheduler_pools",
            "scheduler_pool_members",
            "api_key_pool_bindings",
            "proxies",
            // Rust-only: Node re-read these on its own timers; here a write wakes the gateway's
            // metadata / topology sync (`should_wake_metadata_sync`) through the revision.
            "api_endpoints",
            "api_endpoint_keys",
            "api_endpoint_models",
            "cluster_nodes",
            "cluster_node_direct_links",
        ]
        .iter()
        .any(|t| has(t))
        {
            push(SCHED_SNAPSHOT_PREFIX);
            push(SCHED_PREFIX);
        }
        if has("usage_dashboard_hourly")
            || has("usage_dashboard_daily")
            || has("account_lifetime_usage_archive")
        {
            push(DASH_PREFIX);
        } else {
            for ns in &panel_ns {
                for n in dash_namespace(ns) {
                    push(&format!("{DASH_PREFIX}{n}:"));
                }
            }
        }
    }
    out.sort();
    out
}

/// A scheduler topology resync after writes to `tables`: their [`table_prefixes`] plus the
/// scheduler revision (`sched:` / `sched:snap:`), which wakes the gateway's metadata and topology
/// sync whatever the tables were.
pub fn topology_prefixes(tables: &[&str]) -> Vec<String> {
    let mut out = table_prefixes(tables);
    out.extend([SCHED_PREFIX, SCHED_SNAPSHOT_PREFIX].map(String::from));
    out.sort();
    out.dedup();
    out
}

impl vm2_core::InvalidationSink for CacheHub {
    fn publish(&self, inv: &vm2_core::Invalidation) {
        self.invalidate(Invalidation {
            keys: inv.keys.clone(),
            prefixes: inv.prefixes.clone(),
        });
    }
}

impl CacheHub {
    /// Start the NOTIFY bridge: publish local invalidations through the shared pool and listen on
    /// one dedicated LISTEN connection to `database_url` (gateway-store listener: heartbeat,
    /// backoff, full purge on reconnect). Send `true` on the returned channel to stop listening.
    pub fn start_notify_bridge(
        self: &Arc<Self>,
        db: &crate::pool::Db,
        database_url: String,
    ) -> (
        tokio::task::JoinHandle<()>,
        tokio::sync::watch::Sender<bool>,
    ) {
        *self.publish_to.write() = Some(db.pool(crate::pool::PoolRole::Write).clone());
        let (tx, rx) = tokio::sync::watch::channel(false);
        let handle =
            gateway_store::cache::spawn_pg_notify_listener(database_url, self.gw.clone(), rx);
        (handle, tx)
    }

    /// Stop publishing to peers (the listener is stopped through its watch channel).
    pub fn stop_publishing(&self) {
        *self.publish_to.write() = None;
    }
}

#[cfg(test)]
mod p1_tests {
    use super::*;

    #[tokio::test]
    async fn p1_late_db_result_cannot_repopulate_after_remote_write_or_recovery() {
        let hub = CacheHub::new(CacheConfig {
            disabled: false,
            ..CacheConfig::from_env()
        });
        let users = hub.domain::<String>(USER_ID_PREFIX, 60_000);
        for action in ["remote", "reconnect", "newer"] {
            users.remove("a");
            let result = users
                .get_or_load("a", || async {
                    // Simulate a write while the SELECT holds its older MVCC snapshot.
                    match action {
                        "remote" => {
                            hub.apply_remote(r#"{"origin":"peer","prefixes":["entity:user:"]}"#);
                        }
                        "reconnect" => {
                            hub.clear_all_local("redis_recovered");
                        }
                        _ => users.put("a", &"new".to_owned()),
                    }
                    Ok::<_, ()>("old".to_owned())
                })
                .await;
            assert_eq!(result.as_deref(), Ok("old"));
            assert_eq!(
                users.get("a").as_deref(),
                (action == "newer").then_some("new")
            );
        }
    }
}
