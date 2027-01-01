use crate::auth::{current_time_ms, ms_to_iso, parse_iso_to_ms};
use crate::cache::GatewayCache;
use crate::config::StoreConfig;
use crate::db::StoreDatabase;
use crate::endpoint_proxy::{KeyEgress, ProxyDirectory};
use crate::error::StoreError;
use crate::models::{
    ApiEndpointKeyRecord, ApiEndpointRecord, GeminiEnvHostProfile, ModelStateRecord,
    RoutingSnapshot, VmRuntimeRecord,
};
use crate::traits::FleetSnapshotStore;
use arc_swap::ArcSwap;
use compact_str::CompactString;
use dashmap::DashMap;
use notify::{Event, RecommendedWatcher, RecursiveMode, Watcher};
use parking_lot::Mutex;
use serde_json::Value;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, UNIX_EPOCH};

const RESERVED_VM_IDS: &[&str] = &["active", "create", "create-options", "import", "package"];
const DEFAULT_MTIME_FALLBACK_INTERVAL_MS: u64 = 2_000;
const MAX_CACHED_FILES: usize = 1_024;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct FileStatSig {
    len: u64,
    mtime_nanos: u128,
}

impl FileStatSig {
    fn from_path(path: &Path) -> Option<Self> {
        let meta = fs::metadata(path).ok()?;
        let len = meta.len();
        let mtime_nanos = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        Some(Self { len, mtime_nanos })
    }
}

#[derive(Clone, Debug)]
struct CachedFileEntry {
    text: Arc<str>,
    sig: FileStatSig,
}

pub fn is_reserved_vm_id(id: &str) -> bool {
    let lower = id.to_ascii_lowercase();
    lower.is_empty() || RESERVED_VM_IDS.contains(&lower.as_str()) || lower.ends_with("-chat")
}

pub fn is_vm_record_file(name: &str) -> bool {
    if !name.ends_with(".json") || name.starts_with('.') {
        return false;
    }
    let stem = &name[..name.len() - 5];
    !is_reserved_vm_id(stem)
}

#[derive(Clone, Debug)]
pub struct RuntimeViewConfig {
    pub project_root: PathBuf,
    pub routing_file: PathBuf,
    pub mtime_fallback_interval: Duration,
    pub enable_watcher: bool,
}

impl RuntimeViewConfig {
    pub fn from_store_config(cfg: &StoreConfig) -> Self {
        let routing_file = if cfg.routing_file.is_absolute() {
            cfg.routing_file.clone()
        } else {
            let candidate = cfg.project_root.join(&cfg.routing_file);
            if !candidate.exists()
                && cfg.routing_file == std::path::Path::new("config/routing.json")
            {
                let legacy = cfg
                    .project_root
                    .join("src")
                    .join("config")
                    .join("routing.json");
                if legacy.exists() { legacy } else { candidate }
            } else {
                candidate
            }
        };
        Self {
            project_root: cfg.project_root.clone(),
            routing_file,
            mtime_fallback_interval: Duration::from_millis(DEFAULT_MTIME_FALLBACK_INTERVAL_MS),
            enable_watcher: true,
        }
    }
}

struct RuntimeViewInner {
    project_root: PathBuf,
    routing_file: PathBuf,
    vms_dir: PathBuf,
    routing: ArcSwap<RoutingViews>,
    scheduler_routing: arc_swap::ArcSwapOption<RoutingSnapshot>,
    routing_sig: Mutex<Option<FileStatSig>>,
    routing_version: AtomicU64,
    vms: DashMap<CompactString, Arc<VmRuntimeRecord>>,
    vm_db_states: DashMap<CompactString, VmDbRuntimeOverlay>,
    vm_sigs: DashMap<PathBuf, FileStatSig>,
    api_endpoints: DashMap<CompactString, Arc<ApiEndpointRecord>>,
    /// Risk scope views by node key, replaced whole by every topology sync.
    scope_accounts: ArcSwap<HashMap<String, Arc<serde_json::Value>>>,
    /// Probed models of the Google accounts by node key, replaced whole by a topology sync.
    gemini_models: ArcSwap<HashMap<String, Arc<Vec<String>>>>,
    /// Runtime OS/home profiles of Gemini host environments by node key (`gemini_env:*`).
    gemini_host_profiles: ArcSwap<HashMap<String, Arc<GeminiEnvHostProfile>>>,
    file_cache: DashMap<PathBuf, CachedFileEntry>,
    watched_dirs: Mutex<HashSet<PathBuf>>,
    /// Parent dirs of newly cached files waiting for an inotify watch. They are registered off
    /// the request path (see `register_pending_watches`) because `Watcher::watch` blocks until
    /// the notify thread acknowledges it.
    pending_watch_dirs: Mutex<HashSet<PathBuf>>,
    watcher: Mutex<Option<RecommendedWatcher>>,
    refresh_dirty_ep: AtomicBool,
    refresh_dirty_vm: AtomicBool,
    refresh_wake: Arc<tokio::sync::Notify>,
    closed: AtomicBool,
}

/// Lock-free in-memory runtime state store for `routing.json`, `vms/*.json`,
/// `api_endpoints`, and cached credential/token files (`cli-home/credentials.json`,
/// `worker/config.json`) backed by `notify` (inotify) + mtime fallback.
///
/// Guarantees ZERO per-request synchronous disk I/O on hot paths.
pub struct RuntimeViewStore {
    pub overlay: std::sync::OnceLock<Arc<dyn crate::KeyScopeOverlay>>,
    inner: Arc<RuntimeViewInner>,
    db: Option<StoreDatabase>,
}

struct RoutingViews {
    source: Arc<RoutingSnapshot>,
    vendors: [Arc<RoutingSnapshot>; 3],
}

impl RoutingSnapshot {
    pub fn for_vendor(self: &Arc<Self>, vendor: &str) -> Arc<Self> {
        if self.raw.get("vendors").is_none() {
            return self.clone();
        }
        Arc::new(Self {
            version: self.version,
            loaded_at_ms: self.loaded_at_ms,
            raw: vm2_core::routing::vendors::project(&self.raw, vendor),
        })
    }
}

impl RoutingViews {
    fn new(snapshot: RoutingSnapshot) -> Self {
        let source = Arc::new(snapshot);
        let vendors = vm2_core::routing::vendors::NAMES.map(|name| source.for_vendor(name));
        Self { source, vendors }
    }
}

impl RuntimeViewStore {
    pub fn scheduler_routing(&self) -> Option<Arc<RoutingSnapshot>> {
        self.inner.scheduler_routing.load_full()
    }

    pub fn record_scheduler_routing(&self, snapshot: Arc<RoutingSnapshot>) {
        self.inner.scheduler_routing.store(Some(snapshot));
    }
    pub fn new(
        config: RuntimeViewConfig,
        db: Option<StoreDatabase>,
        cache: Option<Arc<GatewayCache>>,
    ) -> Result<Arc<Self>, StoreError> {
        let vms_dir = config.project_root.join("vms");
        let inner = Arc::new(RuntimeViewInner {
            project_root: config.project_root,
            routing_file: config.routing_file,
            vms_dir,
            routing: ArcSwap::from_pointee(RoutingViews::new(RoutingSnapshot {
                version: 0,
                loaded_at_ms: current_time_ms(),
                raw: serde_json::Value::Object(serde_json::Map::new()),
            })),
            routing_sig: Mutex::new(None),
            scheduler_routing: arc_swap::ArcSwapOption::empty(),
            routing_version: AtomicU64::new(0),
            vms: DashMap::new(),
            vm_db_states: DashMap::new(),
            vm_sigs: DashMap::new(),
            api_endpoints: DashMap::new(),
            scope_accounts: ArcSwap::default(),
            gemini_models: ArcSwap::default(),
            gemini_host_profiles: ArcSwap::default(),
            file_cache: DashMap::new(),
            watched_dirs: Mutex::new(HashSet::new()),
            pending_watch_dirs: Mutex::new(HashSet::new()),
            watcher: Mutex::new(None),
            refresh_dirty_ep: AtomicBool::new(false),
            refresh_dirty_vm: AtomicBool::new(false),
            refresh_wake: Arc::new(tokio::sync::Notify::new()),
            closed: AtomicBool::new(false),
        });

        let store = Arc::new(Self {
            overlay: std::sync::OnceLock::new(),
            inner: Arc::clone(&inner),
            db,
        });

        // Initial warm load from disk (startup only).
        inner.reload_routing_if_changed();
        inner.reload_all_vms();

        if config.enable_watcher {
            store.start_watcher();
        }

        // Start mtime fallback polling task if inside a Tokio runtime.
        if tokio::runtime::Handle::try_current().is_ok()
            && !config.mtime_fallback_interval.is_zero()
        {
            let poll_inner = Arc::clone(&inner);
            let interval = config
                .mtime_fallback_interval
                .max(Duration::from_millis(50));
            tokio::spawn(async move {
                let mut ticker = tokio::time::interval(interval);
                ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
                loop {
                    ticker.tick().await;
                    if poll_inner.closed.load(Ordering::Acquire) {
                        break;
                    }
                    let target = Arc::clone(&poll_inner);
                    let _ = tokio::task::spawn_blocking(move || {
                        target.poll_mtime_fallback();
                    })
                    .await;
                }
            });
        }

        // Wire cache invalidation listener with narrowed prefixes and a single coalesced
        // refresh worker so high-frequency `entity:evidence_files:` / bursts never spawn storms.
        if let Some(cache) = cache {
            if tokio::runtime::Handle::try_current().is_ok() {
                let worker_store = Arc::downgrade(&store);
                tokio::spawn(async move {
                    loop {
                        let Some(s) = worker_store.upgrade() else {
                            break;
                        };
                        if s.inner.closed.load(Ordering::Acquire) {
                            break;
                        }
                        let do_ep = s.inner.refresh_dirty_ep.swap(false, Ordering::AcqRel);
                        let do_vm = s.inner.refresh_dirty_vm.swap(false, Ordering::AcqRel);
                        if !do_ep && !do_vm {
                            let notified = Arc::clone(&s.inner.refresh_wake).notified_owned();
                            if s.inner.closed.load(Ordering::Acquire) {
                                break;
                            }
                            if s.inner.refresh_dirty_ep.load(Ordering::Acquire)
                                || s.inner.refresh_dirty_vm.load(Ordering::Acquire)
                            {
                                continue;
                            }
                            drop(s);
                            notified.await;
                            continue;
                        }
                        let ep_failed = do_ep
                            && match s.refresh_api_endpoints_from_db().await {
                                Ok(_) => false,
                                Err(e) => {
                                    tracing::warn!(error = %e, "api endpoint refresh failed, keeping the last view");
                                    true
                                }
                            };
                        let vm_failed = do_vm
                            && match s.refresh_vm_runtime_states_from_db().await {
                                Ok(_) => false,
                                Err(e) => {
                                    tracing::warn!(error = %e, "vm runtime refresh failed, keeping the last view");
                                    true
                                }
                            };
                        if ep_failed || vm_failed {
                            drop(s);
                            tokio::time::sleep(Duration::from_secs(1)).await;
                        }
                    }
                });
            }
            let store_weak = Arc::downgrade(&store);
            cache.register_listener(move |prefixes, _reason| {
                let hit_ep = prefixes.iter().any(|p| {
                    p.starts_with("sched:")
                        || p.starts_with("entity:api_endpoint")
                        || p.starts_with("api_endpoint")
                });
                let hit_vm = prefixes.iter().any(|p| {
                    p.starts_with("sched:")
                        || p.starts_with("vm:")
                        || p.starts_with("account:")
                        || p.starts_with("entity:vm")
                        || p.starts_with("entity:account")
                        || p.starts_with("entity:names:accounts:")
                        || p.starts_with("entity:names:vms:")
                        || p.starts_with("entity:gemini")
                        || p.starts_with("entity:prox")
                });
                if !hit_ep && !hit_vm {
                    return;
                }
                if let Some(s) = store_weak.upgrade() {
                    if hit_ep {
                        s.inner.refresh_dirty_ep.store(true, Ordering::Release);
                    }
                    if hit_vm {
                        s.inner.refresh_dirty_vm.store(true, Ordering::Release);
                    }
                    s.inner.refresh_wake.notify_one();
                }
            });
        }

        Ok(store)
    }

    fn start_watcher(&self) {
        let weak = Arc::downgrade(&self.inner);
        let watcher_res = notify::recommended_watcher(move |res: Result<Event, notify::Error>| {
            let Ok(event) = res else {
                return;
            };
            let Some(inner) = weak.upgrade() else {
                return;
            };
            if inner.closed.load(Ordering::Acquire) {
                return;
            }
            inner.handle_fs_event(&event);
        });

        match watcher_res {
            Ok(mut watcher) => {
                let mut watched = self.inner.watched_dirs.lock();
                if let Some(parent) = self.inner.routing_file.parent() {
                    if parent.exists() && watcher.watch(parent, RecursiveMode::NonRecursive).is_ok()
                    {
                        watched.insert(parent.to_path_buf());
                    }
                }
                // `vms/` holds one home tree per slot (>100k directories on production). A
                // recursive watch adds an inotify watch per directory and floods the notify thread,
                // so only the top level is watched here; credential directories are added lazily
                // by `watch_parent_dir`.
                if self.inner.vms_dir.exists()
                    && watcher
                        .watch(&self.inner.vms_dir, RecursiveMode::NonRecursive)
                        .is_ok()
                {
                    watched.insert(self.inner.vms_dir.clone());
                }
                *self.inner.watcher.lock() = Some(watcher);
            }
            Err(err) => {
                tracing::warn!(error = %err, "notify watcher unavailable, relying on mtime fallback");
            }
        }
    }

    /// Queue `path`'s parent directory for an inotify watch without waiting on the notify
    /// thread: this runs on the request path, where blocking would stall a Tokio worker. Until
    /// the watch is in place the mtime fallback keeps the cached file fresh.
    fn watch_parent_dir(&self, path: &Path) {
        let Some(parent) = path.parent() else {
            return;
        };
        if self.inner.watched_dirs.lock().contains(parent) {
            return;
        }
        if !self
            .inner
            .pending_watch_dirs
            .lock()
            .insert(parent.to_path_buf())
        {
            return;
        }
        let inner = Arc::clone(&self.inner);
        match tokio::runtime::Handle::try_current() {
            Ok(handle) => {
                drop(handle.spawn_blocking(move || inner.register_pending_watches()));
            }
            Err(_) => inner.register_pending_watches(),
        }
    }

    /// Trigger an immediate mtime check & reload across `routing.json`, `vms/*.json`,
    /// and all cached files (useful for explicit refreshes and deterministic tests).
    pub fn refresh_files_now(&self) {
        self.inner.poll_mtime_fallback();
    }

    /// Load hydrated `api_endpoints` + `api_endpoint_keys` + `api_endpoint_models` asynchronously from DB.
    /// On error the last view stays and the refresh worker tries again: a proxy that was edited or
    /// deleted must not stay in use until some later write.
    pub async fn refresh_api_endpoints_from_db(&self) -> Result<usize, StoreError> {
        let res = self.reload_api_endpoints().await;
        if res.is_err() {
            self.inner.refresh_dirty_ep.store(true, Ordering::Release);
            self.inner.refresh_wake.notify_one();
        }
        res
    }

    async fn reload_api_endpoints(&self) -> Result<usize, StoreError> {
        let Some(ref db) = self.db else {
            return Ok(self.inner.api_endpoints.len());
        };
        let records = match db {
            StoreDatabase::Postgres(pool) => load_api_endpoints_pg(pool).await?,
        };
        let count = records.len();
        let live_ids: HashSet<CompactString> = records.iter().map(|r| r.id.clone()).collect();
        for rec in records {
            self.inner
                .api_endpoints
                .insert(rec.id.clone(), Arc::new(rec));
        }
        self.inner
            .api_endpoints
            .retain(|id, _| live_ids.contains(id));
        Ok(count)
    }

    /// Persist `api_endpoint_keys.cooldown_until` (when DB-backed) and patch the in-memory
    /// `ApiEndpointRecord` immediately so upstream failover observes key cooldowns right away.
    pub async fn set_api_endpoint_key_cooldown(
        &self,
        key_id: &str,
        cooldown_until_ms: Option<u64>,
    ) -> Result<bool, StoreError> {
        let trimmed = key_id.trim();
        if trimmed.is_empty() {
            return Ok(false);
        }
        let db_updated = if let Some(ref db) = self.db {
            persist_api_endpoint_key_cooldown(db, trimmed, cooldown_until_ms).await?
        } else {
            false
        };
        let now_ms = current_time_ms();
        let mut mem_updated = false;
        let ep_ids: Vec<CompactString> = self
            .inner
            .api_endpoints
            .iter()
            .map(|e| e.key().clone())
            .collect();
        for ep_id in ep_ids {
            if let Some(mut entry) = self.inner.api_endpoints.get_mut(&ep_id) {
                let mut ep = (**entry).clone();
                let mut touched = false;
                for k in &mut ep.api_key_entries {
                    if k.id.as_str() == trimmed {
                        k.cooldown_until_ms = cooldown_until_ms;
                        touched = true;
                    }
                }
                if touched {
                    let (api_key, proxy_url) =
                        select_legacy_endpoint_key(&ep.api_key_entries, ep.disable_cooling, now_ms);
                    ep.api_key = api_key;
                    ep.proxy_url = proxy_url;
                    *entry = Arc::new(ep);
                    mem_updated = true;
                }
            }
        }
        Ok(db_updated || mem_updated)
    }

    /// Load `accounts.extra` (`unified.model_denied_until`, `allowed_models`, Gemini group fields)
    /// and `account_runtime.model_states_json` from DB, overlaying them onto in-memory `vms`.
    pub async fn refresh_vm_runtime_states_from_db(&self) -> Result<usize, StoreError> {
        let res = self.reload_vm_runtime_states().await;
        if res.is_err() {
            self.inner.refresh_dirty_vm.store(true, Ordering::Release);
            self.inner.refresh_wake.notify_one();
        }
        res
    }

    async fn reload_vm_runtime_states(&self) -> Result<usize, StoreError> {
        let Some(ref db) = self.db else {
            return Ok(self.inner.vms.len());
        };
        let overlays = match db {
            StoreDatabase::Postgres(pool) => load_vm_db_overlays_pg(pool).await?,
        };
        let count = overlays.len();
        let live_ids: HashSet<CompactString> = overlays.keys().cloned().collect();
        for (vm_id, overlay) in &overlays {
            self.inner
                .vm_db_states
                .insert(vm_id.clone(), overlay.clone());
            if let Some(mut existing) = self.inner.vms.get_mut(vm_id) {
                let mut rec = (**existing).clone();
                apply_vm_db_overlay(&mut rec, overlay);
                *existing = Arc::new(rec);
            } else if overlay.has_account_row {
                let routing = self.inner.routing.load();
                let rec = synthesize_vm_record_from_overlay(
                    &self.inner.project_root,
                    vm_id.as_str(),
                    overlay,
                    &routing.source.raw,
                );
                self.inner.vms.insert(vm_id.clone(), Arc::new(rec));
            }
        }
        self.inner
            .vm_db_states
            .retain(|id, _| live_ids.contains(id));
        Ok(count)
    }

    /// Read any cached file (e.g. `cli-home/credentials.json` or `worker/config.json`) without
    /// per-request disk syscalls once cached.
    pub fn read_file_cached(&self, path: &Path) -> Result<Arc<str>, StoreError> {
        if let Some(entry) = self.inner.file_cache.get(path) {
            return Ok(Arc::clone(&entry.text));
        }
        let sig = FileStatSig::from_path(path).ok_or_else(|| {
            StoreError::NotFound(format!("cached file not found: {}", path.display()))
        })?;
        let text: Arc<str> = Arc::from(fs::read_to_string(path)?);
        if self.inner.file_cache.len() >= MAX_CACHED_FILES {
            if let Some(victim) = self.inner.file_cache.iter().next().map(|e| e.key().clone()) {
                self.inner.file_cache.remove(&victim);
            }
        }
        self.inner.file_cache.insert(
            path.to_path_buf(),
            CachedFileEntry {
                text: Arc::clone(&text),
                sig,
            },
        );
        self.watch_parent_dir(path);
        Ok(text)
    }

    pub fn close(&self) {
        self.inner.closed.store(true, Ordering::Release);
        self.inner.refresh_wake.notify_waiters();
        *self.inner.watcher.lock() = None;
    }
}

impl Drop for RuntimeViewStore {
    fn drop(&mut self) {
        self.close();
    }
}

impl RuntimeViewStore {
    /// Publish the risk scope view of every slot account, keyed by node key.
    pub fn set_scope_accounts(&self, accounts: HashMap<String, Arc<serde_json::Value>>) {
        self.inner.scope_accounts.store(Arc::new(accounts));
    }

    /// Publish the probed models of every Google account, keyed by node key.
    pub fn set_gemini_models(&self, models: HashMap<String, Arc<Vec<String>>>) {
        self.inner.gemini_models.store(Arc::new(models));
    }

    /// Publish the runtime OS/home profiles reported by the Gemini host (`POST /list`),
    /// keyed by node key (`gemini_env:*`).
    pub fn set_gemini_host_profiles(&self, profiles: HashMap<String, Arc<GeminiEnvHostProfile>>) {
        self.inner.gemini_host_profiles.store(Arc::new(profiles));
    }
}

impl FleetSnapshotStore for RuntimeViewStore {
    fn scope_overlay(&self) -> Option<&dyn crate::KeyScopeOverlay> {
        self.overlay.get().map(Arc::as_ref)
    }
    fn routing(&self) -> Arc<RoutingSnapshot> {
        self.inner.routing.load().source.clone()
    }

    fn routing_for_vendor(
        &self,
        snapshot: Arc<RoutingSnapshot>,
        vendor: &str,
    ) -> Arc<RoutingSnapshot> {
        let views = self.inner.routing.load();
        if Arc::ptr_eq(&views.source, &snapshot)
            && let Some(i) = vm2_core::routing::vendors::NAMES
                .iter()
                .position(|v| *v == vendor)
        {
            return views.vendors[i].clone();
        }
        // A save raced with classification. Keep the original request version.
        snapshot.for_vendor(vendor)
    }

    fn routing_file_path(&self) -> Option<PathBuf> {
        Some(self.inner.routing_file.clone())
    }

    fn reload_routing_now(&self) {
        self.inner.reload_routing_forced();
    }

    fn get_vm(&self, vm_id: &str) -> Option<Arc<VmRuntimeRecord>> {
        self.inner.vms.get(vm_id).map(|e| Arc::clone(e.value()))
    }

    fn list_vms(&self) -> Vec<Arc<VmRuntimeRecord>> {
        self.inner
            .vms
            .iter()
            .map(|e| Arc::clone(e.value()))
            .collect()
    }

    fn get_api_endpoint(&self, id: &str) -> Option<Arc<ApiEndpointRecord>> {
        self.inner
            .api_endpoints
            .get(id)
            .map(|e| Arc::clone(e.value()))
    }

    fn list_api_endpoints(&self) -> Vec<Arc<ApiEndpointRecord>> {
        self.inner
            .api_endpoints
            .iter()
            .map(|e| Arc::clone(e.value()))
            .collect()
    }

    fn read_token_cached(&self, path: &Path) -> Result<Arc<str>, StoreError> {
        self.read_file_cached(path)
    }

    fn scope_account(&self, node_key: &str) -> Option<Arc<serde_json::Value>> {
        self.inner.scope_accounts.load().get(node_key).cloned()
    }

    fn gemini_models(&self, node_key: &str) -> Option<Arc<Vec<String>>> {
        self.inner.gemini_models.load().get(node_key).cloned()
    }

    fn gemini_host_profile(&self, node_key: &str) -> Option<Arc<GeminiEnvHostProfile>> {
        self.inner
            .gemini_host_profiles
            .load()
            .get(node_key)
            .cloned()
    }
}

impl RuntimeViewInner {
    /// Add inotify watches for the queued credential directories. Blocks on the notify thread,
    /// so it must only run on a blocking thread (or outside a runtime), never on a Tokio worker.
    /// `watched_dirs` is not held across `watch()` so the request path never waits on it.
    fn register_pending_watches(&self) {
        let dirs: Vec<PathBuf> = self.pending_watch_dirs.lock().drain().collect();
        for dir in dirs {
            if self.closed.load(Ordering::Acquire) {
                return;
            }
            if self.watched_dirs.lock().contains(&dir) || !dir.exists() {
                continue;
            }
            let watched = match self.watcher.lock().as_mut() {
                Some(watcher) => watcher.watch(&dir, RecursiveMode::NonRecursive).is_ok(),
                None => return,
            };
            if watched {
                self.watched_dirs.lock().insert(dir);
            }
        }
    }

    fn handle_fs_event(&self, event: &Event) {
        let mut routing_touched = false;

        // Only events that name a file we track do any work. Everything else a watched
        // directory emits (logs, sessions, `.tmp` files, subdirectories) is ignored: rescanning
        // every cached file per event saturates the notify thread. A renamed-over target is
        // reported under its own path, and `poll_mtime_fallback` covers whole-directory swaps.
        for path in &event.paths {
            if path == &self.routing_file
                || path.file_name() == self.routing_file.file_name()
                    && path.parent() == self.routing_file.parent()
            {
                routing_touched = true;
            }
            if path.parent() == Some(self.vms_dir.as_path())
                && path
                    .file_name()
                    .and_then(|n| n.to_str())
                    .map(is_vm_record_file)
                    .unwrap_or(false)
            {
                self.reload_single_vm_file(path);
            }
            if self.file_cache.contains_key(path) {
                self.refresh_cached_file(path);
            }
        }

        if routing_touched {
            self.reload_routing_if_changed();
        }
    }

    fn poll_mtime_fallback(&self) {
        self.reload_routing_if_changed();
        self.reload_all_vms();
        self.refresh_all_cached_files();
    }

    fn reload_routing_if_changed(&self) {
        self.reload_routing_inner(false);
    }

    fn reload_routing_forced(&self) {
        self.reload_routing_inner(true);
    }

    fn reload_routing_inner(&self, force: bool) {
        // A watcher that read the previous file must not publish it after a panel save.
        let mut previous = self.routing_sig.lock();
        let Some(sig) = FileStatSig::from_path(&self.routing_file) else {
            return;
        };
        if !force && *previous == Some(sig) {
            return;
        }
        let Ok(raw_text) = fs::read_to_string(&self.routing_file) else {
            return;
        };
        let Ok(parsed) = serde_json::from_str::<serde_json::Value>(&raw_text) else {
            return;
        };
        let version = self.routing_version.fetch_add(1, Ordering::AcqRel) + 1;
        *previous = Some(sig);
        let inherited_dataplane_changed =
            inherited_kernel_dataplane(&self.routing.load().source.raw)
                != inherited_kernel_dataplane(&parsed);
        self.routing
            .store(Arc::new(RoutingViews::new(RoutingSnapshot {
                version,
                loaded_at_ms: current_time_ms(),
                raw: parsed,
            })));
        drop(previous);
        if inherited_dataplane_changed {
            // VM records that omit `dataplane` inherit `routing.inference.dataplane`: re-parse them.
            self.vm_sigs.clear();
            self.reload_all_vms();
        }
    }

    fn reload_all_vms(&self) {
        if !self.vms_dir.exists() {
            return;
        }
        let Ok(read_dir) = fs::read_dir(&self.vms_dir) else {
            return;
        };
        let mut live_ids = HashSet::new();
        for entry in read_dir.flatten() {
            let path = entry.path();
            let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            if !is_vm_record_file(name) {
                continue;
            }
            if let Some(id) = self.reload_single_vm_file(&path) {
                live_ids.insert(id);
            }
        }
        self.vms
            .retain(|id, _| live_ids.contains(id) || self.vm_db_states.contains_key(id));
    }

    fn reload_single_vm_file(&self, path: &Path) -> Option<CompactString> {
        let Some(sig) = FileStatSig::from_path(path) else {
            // File deleted: derive id from stem and remove.
            self.vm_sigs.remove(path);
            if let Some(stem) = path.file_stem().and_then(|s| s.to_str()) {
                self.vms.remove(stem);
            }
            return None;
        };
        if self.vm_sigs.get(path).map(|s| *s == sig).unwrap_or(false) {
            if let Some(stem) = path.file_stem().and_then(|s| s.to_str()) {
                if self.vms.contains_key(stem) {
                    return Some(CompactString::from(stem));
                }
            }
        }
        let text = fs::read_to_string(path).ok()?;
        let val: serde_json::Value = serde_json::from_str(&text).ok()?;
        let routing = self.routing.load();
        let mut rec = parse_vm_runtime_record(&self.project_root, &val, &routing.source.raw)?;
        let id = rec.vm_id.clone();
        if let Some(overlay) = self.vm_db_states.get(&id) {
            apply_vm_db_overlay(&mut rec, overlay.value());
        }
        self.vm_sigs.insert(path.to_path_buf(), sig);
        self.vms.insert(id.clone(), Arc::new(rec));
        Some(id)
    }

    fn refresh_all_cached_files(&self) {
        let keys: Vec<PathBuf> = self.file_cache.iter().map(|e| e.key().clone()).collect();
        for path in keys {
            self.refresh_cached_file(&path);
        }
    }

    fn refresh_cached_file(&self, path: &Path) {
        let Some(sig) = FileStatSig::from_path(path) else {
            self.file_cache.remove(path);
            return;
        };
        if self
            .file_cache
            .get(path)
            .map(|e| e.sig == sig)
            .unwrap_or(false)
        {
            return;
        }
        if let Ok(text) = fs::read_to_string(path) {
            self.file_cache.insert(
                path.to_path_buf(),
                CachedFileEntry {
                    text: Arc::from(text),
                    sig,
                },
            );
        }
    }
}

fn is_kvm_runtime_type(raw: &str) -> bool {
    let trimmed = raw.trim();
    trimmed.eq_ignore_ascii_case("kvm")
        || trimmed.eq_ignore_ascii_case("qemu")
        || trimmed.eq_ignore_ascii_case("libvirt")
}

/// `normalizeKernelDataplane(raw)` (`vm2_slot::engine`): canonical Claude kernel dataplane, or
/// `None` for an inherit word (`""` / `inherit` / `global` / `default` / `auto`) or unknown value.
fn normalize_kernel_dataplane_word(raw: &str) -> Option<&'static str> {
    match raw.trim().to_ascii_lowercase().replace('_', "-").as_str() {
        "wrap" | "cli-node" | "native-messages" | "nativemessages" => Some("wrap"),
        "cc" | "cc-node" => Some("cc"),
        "crag" | "official-cli" | "official-cc" | "claude-code" => Some("crag"),
        _ => None,
    }
}

/// Global kernel dataplane inherited by VM records without an explicit one:
/// `routing.inference.dataplane`, falling back to `"wrap"` (`resolveKernelDataplane`).
fn inherited_kernel_dataplane(routing: &serde_json::Value) -> &'static str {
    routing
        .get("inference")
        .and_then(|i| i.get("dataplane"))
        .and_then(|v| v.as_str())
        .and_then(normalize_kernel_dataplane_word)
        .unwrap_or("wrap")
}

/// Resolve a VM record's `dataplane` with `vm2_slot::engine::resolve_kernel_dataplane` parity:
/// canonical kernel names are normalized; gateway-local transports (`shm`, `http`, `http_mock`,
/// `acp_http`, ...) are kept verbatim; a missing or inherit value inherits the routing default.
fn resolve_vm_dataplane(raw: Option<&str>, routing: &serde_json::Value) -> CompactString {
    let raw = raw.map(str::trim).unwrap_or("");
    if let Some(canonical) = normalize_kernel_dataplane_word(raw) {
        return CompactString::const_new(canonical);
    }
    let lowered = raw.to_ascii_lowercase();
    if matches!(
        lowered.as_str(),
        "" | "inherit" | "global" | "default" | "auto"
    ) {
        return CompactString::const_new(inherited_kernel_dataplane(routing));
    }
    CompactString::from(raw)
}

/// Kernel capabilities from a slot record (`collectVmHealthCapabilities` record sources):
/// `kernel_installation` / `workerStatus` / `worker_status` / `runtime` / top-level `capabilities`
/// (and a `gemini_env` `protocol_capabilities` boolean map), plus `headless_claude_bridge_v1`
/// implied by a `headless_bridge` transport.
fn parse_kernel_capabilities(obj: &serde_json::Value) -> Vec<CompactString> {
    let mut caps: Vec<CompactString> = Vec::new();
    let mut add = |name: &str| {
        let name = name.trim();
        if !name.is_empty() && !caps.iter().any(|c| c.as_str() == name) {
            caps.push(CompactString::from(name));
        }
    };
    let holders = [
        Some(obj),
        obj.get("kernel_installation"),
        obj.get("workerStatus"),
        obj.get("worker_status"),
        obj.get("runtime"),
    ];
    for holder in holders.into_iter().flatten() {
        if let Some(arr) = holder.get("capabilities").and_then(|v| v.as_array()) {
            for name in arr.iter().filter_map(|v| v.as_str()) {
                add(name);
            }
        }
        if let Some(map) = holder
            .get("protocol_capabilities")
            .and_then(|v| v.as_object())
        {
            for (name, on) in map {
                if on.as_bool() == Some(true) {
                    add(name);
                }
            }
        }
        if holder.get("transport").and_then(|v| v.as_str()) == Some("headless_bridge") {
            add(crate::models::CAP_HEADLESS_CLAUDE_BRIDGE_V1);
        }
    }
    caps
}

pub fn parse_vm_runtime_record(
    project_root: &Path,
    val: &serde_json::Value,
    routing: &serde_json::Value,
) -> Option<VmRuntimeRecord> {
    let obj = val.as_object()?;
    let id = obj.get("id")?.as_str()?.trim();
    if id.is_empty() || is_reserved_vm_id(id) {
        return None;
    }

    let is_gemini_env = obj
        .get("node_type")
        .and_then(|v| v.as_str())
        .is_some_and(|s| s.eq_ignore_ascii_case("gemini_env"))
        || obj
            .get("platform")
            .and_then(|v| v.as_str())
            .is_some_and(|s| s.eq_ignore_ascii_case("gemini") || s.eq_ignore_ascii_case("google"))
        || obj
            .get("family")
            .and_then(|v| v.as_str())
            .is_some_and(|s| s.eq_ignore_ascii_case("gemini"))
        || obj.get("gemini").is_some();

    // Delegate Codex vs Claude classification to the canonical `normalizeVmKind` logic
    // (`vm2_schedcfg::codex::is_codex_vm`) so Claude slots that still carry a leftover
    // `"codex": {}` / `{"installation_id": ...}` / `{"has_access": false, ...}` field
    // (e.g. after credential clear or legacy PG mirroring) are never misclassified as Codex
    // and pointed at a nonexistent `codex-kernel.sock`.
    let is_codex = !is_gemini_env && vm2_schedcfg::codex::is_codex_vm(val);

    let node_key = if is_gemini_env {
        CompactString::from(format!("gemini_env:{id}"))
    } else if is_codex {
        CompactString::from(format!("codex_vm:{id}"))
    } else {
        CompactString::from(format!("claude_vm:{id}"))
    };

    let status = CompactString::from(
        obj.get("status")
            .and_then(|v| v.as_str())
            .unwrap_or("unknown"),
    );
    let dataplane = resolve_vm_dataplane(obj.get("dataplane").and_then(|v| v.as_str()), routing);
    let kernel_capabilities = parse_kernel_capabilities(val);
    let crag_kernel_version = obj
        .get("crag_kernel_version")
        .and_then(|v| v.as_str())
        .map(CompactString::from);

    let vm_dir = project_root.join("vms").join(id);
    let kernel_socket = obj
        .get("kernel_socket")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            let rt = obj.get("runtime")?;
            let key = if is_codex {
                "codex_kernel_socket"
            } else {
                "kernel_socket"
            };
            rt.get(key)
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(PathBuf::from)
        })
        .or_else(|| {
            if is_codex {
                Some(vm_dir.join("run").join("codex-kernel.sock"))
            } else {
                Some(vm_dir.join("run").join("kernel.sock"))
            }
        });

    let worker_token_file = obj
        .get("worker_token_file")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            obj.get("runtime")
                .and_then(|r| r.get("worker_token_file"))
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(PathBuf::from)
        })
        .or_else(|| {
            if let Some(sock_dir) = kernel_socket.as_deref().and_then(Path::parent) {
                let sock_internal = sock_dir.join("internal.token");
                if sock_internal.exists() {
                    return Some(sock_internal);
                }
            }
            let run_internal = vm_dir.join("run").join("internal.token");
            if run_internal.exists() {
                return Some(run_internal);
            }
            let legacy_tok = vm_dir.join("run").join("worker.token");
            if legacy_tok.exists() {
                return Some(legacy_tok);
            }
            None
        });

    let credentials_file = obj
        .get("credentials_file")
        .and_then(|v| v.as_str())
        .map(PathBuf::from)
        .or_else(|| {
            let claude_cred = vm_dir
                .join("cli-home")
                .join(".claude")
                .join(".credentials.json");
            if claude_cred.exists() {
                Some(claude_cred)
            } else {
                Some(vm_dir.join("cli-home").join("credentials.json"))
            }
        });

    let account_id = if is_gemini_env {
        obj.get("gemini")
            .and_then(|g| g.get("account_id").or_else(|| g.get("email")))
            .or_else(|| obj.get("account_id"))
            .and_then(|v| v.as_str())
            .map(CompactString::from)
    } else if is_codex {
        obj.get("codex")
            .and_then(|c| c.get("chatgpt_account_id"))
            .and_then(|v| v.as_str())
            .map(CompactString::from)
    } else {
        obj.get("claude")
            .and_then(|c| c.get("account_uuid"))
            .and_then(|v| v.as_str())
            .map(CompactString::from)
    };
    let codex_credential_present = is_codex
        && (obj.get("codex").is_some_and(|codex| {
            codex.get("has_access").and_then(Value::as_bool) == Some(true)
                || codex.get("has_refresh").and_then(Value::as_bool) == Some(true)
                || codex
                    .get("access_token")
                    .and_then(Value::as_str)
                    .is_some_and(|token| !token.trim().is_empty())
                || codex
                    .get("refresh_token")
                    .and_then(Value::as_str)
                    .is_some_and(|token| !token.trim().is_empty())
        }) || obj.get("has_token").and_then(Value::as_bool) == Some(true)
            || obj.get("has_refresh").and_then(Value::as_bool) == Some(true));

    let plan_tier = if is_codex {
        // A fresh login only carries `codex.chatgpt_plan_type` until its first usage refresh.
        let codex = obj.get("codex");
        [
            codex.and_then(|c| c.get("plan_type")),
            codex.and_then(|c| c.get("chatgpt_plan_type")),
            obj.get("plan_type"),
            obj.get("chatgpt_plan_type"),
            obj.get("account_tier"),
        ]
        .into_iter()
        .flatten()
        .filter_map(|v| v.as_str())
        .map(str::trim)
        .find(|s| !s.is_empty())
        .map(CompactString::from)
    } else {
        obj.get("claude")
            .and_then(|c| c.get("account_tier").or_else(|| c.get("subscription_type")))
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(CompactString::from)
    };

    let proxy_id = obj
        .get("proxy")
        .and_then(|p| p.get("id"))
        .or_else(|| obj.get("proxy_id"))
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(CompactString::from);

    let proxy_url = obj.get("proxy").and_then(|p| {
        if let Some(raw_url) = p
            .get("url")
            .or_else(|| p.get("raw"))
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            if raw_url
                .get(..9)
                .is_some_and(|prefix| prefix.eq_ignore_ascii_case("socks5://"))
            {
                return Some(format!("socks5h://{}", &raw_url[9..]));
            }
            if raw_url
                .get(..10)
                .is_some_and(|prefix| prefix.eq_ignore_ascii_case("socks5h://"))
            {
                return Some(format!("socks5h://{}", &raw_url[10..]));
            }
            return Some(raw_url.to_owned());
        }
        let host = p.get("host")?.as_str()?.trim();
        if host.is_empty() {
            return None;
        }
        let port = p.get("port").and_then(|v| {
            v.as_u64()
                .or_else(|| v.as_str().and_then(|s| s.trim().parse().ok()))
        })?;
        if port == 0 {
            return None;
        }
        let raw_scheme = p
            .get("protocol")
            .or_else(|| p.get("scheme"))
            .or_else(|| p.get("type"))
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("socks5h");
        let scheme = if raw_scheme.eq_ignore_ascii_case("http") {
            "http"
        } else if raw_scheme.eq_ignore_ascii_case("https") {
            "https"
        } else {
            "socks5h"
        };
        let formatted_host = if host.contains(':') && !host.starts_with('[') {
            format!("[{host}]")
        } else {
            host.to_owned()
        };
        Some(format!("{scheme}://{formatted_host}:{port}"))
    });

    // Matches `src/lib/vm/proxy-policy.mjs` (`!proxyBlockedReason(vm.proxy)`):
    // VMs bound via control-plane egress `proxy_id` or direct egress do not carry inline
    // `proxy.url` or `proxy_ready` on disk and remain `proxy_ready = true` unless explicitly false.
    let proxy_ready = obj
        .get("proxy_ready")
        .and_then(|v| v.as_bool())
        .unwrap_or(true);

    let owner_id = obj
        .get("owner_user_id")
        .or_else(|| obj.get("owner_id"))
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(CompactString::from);

    let schedulable = obj
        .get("schedulable")
        .and_then(|v| v.as_bool())
        .unwrap_or(true);

    let is_kvm = obj
        .get("runtime")
        .and_then(|r| r.get("type"))
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or_else(|| {
            obj.get("runtime_type")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
        })
        .is_some_and(is_kvm_runtime_type);

    let guest_machine_id = obj
        .get("fingerprint")
        .and_then(|f| f.get("guest_machine_id"))
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or_else(|| {
            obj.get("machine_profile")
                .and_then(|m| m.get("guest_machine_id"))
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
        })
        .map(CompactString::from);

    // Parity with `kvmGuestId` in `src/lib/vm/crag-license.mjs`: prefer `fingerprint.guest_machine_id`
    // over legacy `fingerprint.machine_id` so KVM slots with a stale `machine_id` do not trigger
    // false `license_binding_mismatch` denials.
    let fingerprint_machine_id = guest_machine_id.clone().or_else(|| {
        obj.get("fingerprint")
            .and_then(|f| f.get("machine_id"))
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .or_else(|| {
                obj.get("machine_profile")
                    .and_then(|m| m.get("machine_id"))
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
            })
            .map(CompactString::from)
    });

    // 3-OS virtual CWD mapping is deprecated on KVM slots: real KVM VMs always forward
    // the caller's real `pwd` verbatim (or fall back to the guest VM's own system path
    // when absent), never a residual 3-OS `machine_profile` virtual CWD.
    let virtual_cwd = if is_kvm {
        None
    } else {
        obj.get("virtual_cwd")
            .or_else(|| obj.get("workspace_cwd"))
            .or_else(|| obj.get("cwd"))
            .and_then(|v| v.as_str())
            .or_else(|| {
                obj.get("fingerprint")
                    .and_then(|f| f.get("cwd").or_else(|| f.get("virtual_cwd")))
                    .and_then(|v| v.as_str())
            })
            .or_else(|| {
                obj.get("machine_profile")
                    .and_then(|m| m.get("cwd").or_else(|| m.get("virtual_cwd")))
                    .and_then(|v| v.as_str())
            })
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
    };

    // 3-OS emulation is retired: Linux Docker/KVM Claude VMs always coerce `slot_os_family`
    // to `"linux"` and discard any stale macOS (`/Users/...`, `/Volumes/...`, `/Applications/...`,
    // `/Library/...`) or Windows (`C:\...`, `\\...`) `work_root` / `machine_home` persisted on
    // legacy `vms/*.json` records. Native (non-Docker, non-KVM) hosts preserve their real host OS.
    let is_native_host = !is_kvm
        && obj
            .get("runtime")
            .and_then(|r| {
                r.as_str()
                    .or_else(|| r.get("type").and_then(|v| v.as_str()))
            })
            .or_else(|| obj.get("runtime_type").and_then(|v| v.as_str()))
            .is_some_and(|t| {
                matches!(
                    t.trim().to_ascii_lowercase().as_str(),
                    "native" | "host" | "host-kernel"
                )
            });
    let parse_os_family_token = |raw: &str| -> Option<CompactString> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "linux" => Some(CompactString::const_new("linux")),
            "darwin" | "macos" | "osx" => Some(CompactString::const_new("darwin")),
            "win32" | "windows" | "win" => Some(CompactString::const_new("win32")),
            _ => None,
        }
    };
    let is_known_os_family = |raw: &str| -> bool {
        matches!(
            raw.trim().to_ascii_lowercase().as_str(),
            "linux" | "darwin" | "macos" | "osx" | "win32" | "windows" | "win" | "auto"
        )
    };
    let path_matches_linux = |path: &str| -> bool {
        let trimmed = path.trim();
        if trimmed.is_empty() || trimmed.len() > 512 || trimmed.chars().any(|c| c.is_control()) {
            return false;
        }
        let b = trimmed.as_bytes();
        let is_win =
            (b.len() >= 2 && b[0].is_ascii_alphabetic() && b[1] == b':') || trimmed.contains('\\');
        let is_mac_users = trimmed.eq_ignore_ascii_case("/users")
            || trimmed
                .get(..7)
                .is_some_and(|p| p.eq_ignore_ascii_case("/users/"));
        let is_mac = is_mac_users
            || trimmed.starts_with("/Volumes/")
            || trimmed.starts_with("/Applications/")
            || trimmed.starts_with("/Library/");
        trimmed.starts_with('/') && !is_win && !is_mac
    };
    let path_matches_os = |path: &str, os: &str| -> bool {
        let trimmed = path.trim();
        if trimmed.is_empty() || trimmed.len() > 512 || trimmed.chars().any(|c| c.is_control()) {
            return false;
        }
        match os {
            "darwin" => {
                trimmed
                    .get(..7)
                    .is_some_and(|p| p.eq_ignore_ascii_case("/users/"))
                    || trimmed.starts_with("/Volumes/")
                    || trimmed.starts_with("/Applications/")
                    || trimmed.starts_with("/Library/")
            }
            "win32" => {
                let b = trimmed.as_bytes();
                (b.len() >= 3
                    && b[0].is_ascii_alphabetic()
                    && b[1] == b':'
                    && matches!(b[2], b'\\' | b'/'))
                    || trimmed.starts_with(r"\\")
            }
            _ => path_matches_linux(trimmed),
        }
    };
    let mp_str = |key: &str| -> Option<&str> {
        obj.get("machine_profile")
            .and_then(|m| m.get(key))
            .or_else(|| obj.get("fingerprint").and_then(|f| f.get(key)))
            .or_else(|| obj.get(key))
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
    };
    let has_computer_os = ["target_computer_os", "computer_os"].iter().any(|k| {
        obj.get(*k)
            .and_then(|v| v.as_str())
            .is_some_and(is_known_os_family)
    });
    let raw_os_family_candidates = [
        obj.get("host_os").and_then(|v| v.as_str()),
        obj.get("runtime")
            .and_then(|r| r.get("guest_platform"))
            .and_then(|v| v.as_str()),
        obj.get("os").and_then(|v| v.as_str()),
        obj.get("platform").and_then(|v| v.as_str()),
        obj.get("machine_profile")
            .and_then(|m| m.get("os_family"))
            .and_then(|v| v.as_str()),
        obj.get("fingerprint")
            .and_then(|f| f.get("os_family"))
            .and_then(|v| v.as_str()),
        obj.get("os_family").and_then(|v| v.as_str()),
    ];
    let has_raw_os_family = [
        obj.get("host_os").and_then(|v| v.as_str()),
        obj.get("runtime")
            .and_then(|r| r.get("guest_platform"))
            .and_then(|v| v.as_str()),
        obj.get("machine_profile")
            .and_then(|m| m.get("os_family"))
            .and_then(|v| v.as_str()),
        obj.get("fingerprint")
            .and_then(|f| f.get("os_family"))
            .and_then(|v| v.as_str()),
        obj.get("os_family").and_then(|v| v.as_str()),
    ]
    .into_iter()
    .flatten()
    .any(is_known_os_family);
    let slot_os_family = if is_native_host {
        raw_os_family_candidates
            .into_iter()
            .flatten()
            .find_map(parse_os_family_token)
            .or_else(|| {
                ["target_computer_os", "computer_os"].iter().find_map(|k| {
                    obj.get(*k)
                        .and_then(|v| v.as_str())
                        .and_then(parse_os_family_token)
                })
            })
            .or_else(|| {
                mp_str("machine_home")
                    .or_else(|| mp_str("work_root"))
                    .or_else(|| mp_str("effective_work_root"))
                    .and_then(|p| {
                        if path_matches_os(p, "darwin") {
                            Some(CompactString::const_new("darwin"))
                        } else if path_matches_os(p, "win32") {
                            Some(CompactString::const_new("win32"))
                        } else if path_matches_linux(p) {
                            Some(CompactString::const_new("linux"))
                        } else {
                            None
                        }
                    })
            })
            .or_else(|| {
                (has_computer_os || has_raw_os_family).then_some(CompactString::const_new("linux"))
            })
    } else {
        ["target_computer_os", "computer_os"]
            .iter()
            .find_map(|k| {
                obj.get(*k)
                    .and_then(|v| v.as_str())
                    .and_then(parse_os_family_token)
            })
            .or_else(|| {
                [
                    obj.get("machine_profile")
                        .and_then(|m| m.get("os_family"))
                        .and_then(|v| v.as_str()),
                    obj.get("fingerprint")
                        .and_then(|f| f.get("os_family"))
                        .and_then(|v| v.as_str()),
                    obj.get("os_family").and_then(|v| v.as_str()),
                ]
                .into_iter()
                .flatten()
                .find_map(parse_os_family_token)
            })
            .or_else(|| {
                (is_kvm || has_computer_os || has_raw_os_family)
                    .then_some(CompactString::const_new("linux"))
            })
    };
    let siwc = obj.get("codex").and_then(|codex| codex.get("siwc"));
    let siwc_present = siwc.is_some_and(Value::is_object);
    let siwc_enabled = siwc
        .and_then(|metadata| metadata.get("enabled"))
        .and_then(Value::as_bool)
        == Some(true);
    let siwc_global_enabled = Some(
        routing
            .pointer("/codex/siwc/enabled")
            .and_then(Value::as_bool)
            != Some(false),
    );
    let siwc_available = siwc.map(|metadata| {
        !matches!(
            metadata.get("refresh_error").and_then(Value::as_str),
            Some("reauth_required" | "subscription_sharing_user_not_eligible")
        )
    });
    let effective_os_str = slot_os_family.as_deref().unwrap_or("linux");
    let format_home_for_os = |user: &str, os: &str| -> String {
        match os {
            "darwin" => format!("/Users/{user}"),
            "win32" => format!(r"C:\Users\{user}"),
            _ => format!("/home/{user}"),
        }
    };
    let format_work_root_for_os = |user: &str, os: &str| -> String {
        match os {
            "darwin" => format!("/Users/{user}/work"),
            "win32" => format!(r"C:\Users\{user}\work"),
            _ => format!("/home/{user}/work"),
        }
    };
    let candidate_work_root = mp_str("effective_work_root")
        .or_else(|| mp_str("work_root"))
        .map(str::to_owned)
        .or_else(|| {
            mp_str("machine_home").map(|home| {
                if effective_os_str == "win32" {
                    format!(r"{}\work", home.trim_end_matches(['\\', '/']))
                } else {
                    format!("{}/work", home.trim_end_matches(['\\', '/']))
                }
            })
        })
        .or_else(|| mp_str("username").map(|user| format_work_root_for_os(user, effective_os_str)));
    let slot_work_root = candidate_work_root
        .filter(|root| path_matches_os(root, effective_os_str))
        .or_else(|| {
            // If a legacy Docker/KVM record carried a stale macOS/Windows `work_root`,
            // discard it and derive a clean root matching `effective_os_str` when `username` is present.
            mp_str("username")
                .map(|user| format_work_root_for_os(user, effective_os_str))
                .filter(|root| path_matches_os(root, effective_os_str))
        });
    // Actual guest/container `HOME` from `fingerprint.username` (`vm2-slot/src/kind.rs:438`),
    // falling back to `machine_profile.machine_home` / `machine_profile.username` when absent.
    let valid_guest_user = |u: &str| -> bool {
        !u.is_empty()
            && u.len() <= 32
            && !matches!(
                u.to_ascii_lowercase().as_str(),
                "root" | "nobody" | "daemon" | "bin" | "sys"
            )
            && u.bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'))
    };
    let slot_guest_home = obj
        .get("fingerprint")
        .and_then(|f| f.get("username"))
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|u| valid_guest_user(u))
        .map(|user| format_home_for_os(user, effective_os_str))
        .or_else(|| {
            mp_str("machine_home")
                .filter(|h| path_matches_os(h, effective_os_str))
                .map(|h| h.trim_end_matches(['\\', '/']).to_owned())
        })
        .or_else(|| {
            mp_str("username")
                .filter(|u| valid_guest_user(u))
                .map(|user| format_home_for_os(user, effective_os_str))
        });

    let persona_preset = obj
        .get("persona_preset")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let prompt_mask_override = obj
        .get("prompt_mask_override")
        .and_then(|v| v.as_str())
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| matches!(s.as_str(), "on" | "off" | "inherit"));
    let model_denied_until = parse_model_denied_until(
        obj.get("unified")
            .and_then(|u| u.get("model_denied_until"))
            .or_else(|| obj.get("model_denied_until")),
    );
    let model_states = parse_model_states(
        obj.get("model_states")
            .or_else(|| obj.get("runtime").and_then(|r| r.get("model_states"))),
    );
    let allowed_models = parse_string_vec(
        obj.get("allowed_models")
            .or_else(|| obj.get("policy").and_then(|p| p.get("allowed_models"))),
    );
    let (quota_group, model_group, bypass_model_group_quota) = parse_gemini_group_fields(val);
    let session_id_seed = obj
        .get("machine_profile")
        .and_then(|m| m.get("session_id_seed"))
        .or_else(|| {
            obj.get("slot_profile")
                .and_then(|m| m.get("session_id_seed"))
        })
        .or_else(|| obj.get("session_id_seed"))
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(CompactString::from);
    let slot_epoch = obj.get("slot_epoch").and_then(|v| v.as_u64()).unwrap_or(0);
    // Dedicated KVM probes may omit both fields. Prefer the configured VM over
    // older records that store these facts only in the fingerprint or profile.
    let slot_setting = |key: &str, limit: usize| {
        [
            obj.get(key),
            obj.get("fingerprint").and_then(|fp| fp.get(key)),
            obj.get("machine_profile").and_then(|mp| mp.get(key)),
        ]
        .into_iter()
        .flatten()
        .filter_map(|v| v.as_str())
        .map(str::trim)
        .find(|s| {
            !s.is_empty()
                && s.len() <= limit
                && s.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"_-+./@".contains(&b))
        })
        .map(str::to_owned)
    };

    Some(VmRuntimeRecord {
        vm_id: CompactString::from(id),
        node_key,
        status,
        dataplane,
        crag_kernel_version,
        kernel_socket,
        worker_token_file,
        credentials_file,
        account_id,
        plan_tier,
        siwc_present,
        siwc_enabled,
        siwc_global_enabled,
        codex_credential_present,
        siwc_available,
        proxy_id,
        proxy_url,
        proxy_ready,
        owner_id,
        schedulable,
        fingerprint_machine_id,
        guest_machine_id,
        is_kvm,
        virtual_cwd,
        slot_os_family,
        slot_work_root,
        slot_guest_home,
        slot_timezone: slot_setting("timezone", 128),
        slot_locale: slot_setting("locale", 64),
        persona_preset,
        prompt_mask_override,
        model_denied_until,
        model_states,
        allowed_models,
        quota_group,
        model_group,
        bypass_model_group_quota,
        session_id_seed,
        slot_epoch,
        kernel_capabilities,
    })
}

/// Derives the target slot's real OS family and 2-layer guest home directory from a raw
/// `KIN_GEMINI_HOST_SOCKET` `POST /list` environment JSON object.
///
/// - Preserves real native macOS (`darwin`) / Windows (`win32`) host OS and home paths when
///   reported via explicit runtime/host fields (`slot_os_family`, `host_os`, `guest_os`,
///   `runtime.*`, `os`, `os_family`, `machine_profile.*`, `fingerprint.*`, `slot_guest_home`,
///   `guest_home`, `host_home`, `home`, `agy_home`).
/// - Intentionally ignores `computer_profile.platform`, which is a spoofed device fingerprint on
///   Linux bwrap hosts.
/// - Defaults Linux bwrap `gemini-host.py` environments (`HOME=/home/agy`) to `linux` +
///   `/home/agy` when no explicit 2-layer home or username is supplied.
pub fn parse_gemini_env_host_profile(raw_env: &serde_json::Value) -> GeminiEnvHostProfile {
    let Some(obj) = raw_env.as_object() else {
        return GeminiEnvHostProfile {
            slot_os_family: Some(CompactString::const_new("linux")),
            slot_guest_home: Some("/home/agy".to_owned()),
            slot_work_root: None,
        };
    };

    let parse_os_token = |raw: &str| -> Option<CompactString> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "linux" => Some(CompactString::const_new("linux")),
            "darwin" | "macos" | "osx" => Some(CompactString::const_new("darwin")),
            "win32" | "windows" | "win" => Some(CompactString::const_new("win32")),
            _ => None,
        }
    };
    fn clean_str(v: Option<&serde_json::Value>) -> Option<&str> {
        v.and_then(|x| x.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty() && s.len() <= 512 && !s.chars().any(|c| c.is_control()))
    }
    let valid_username = |u: &str| -> bool {
        !u.is_empty()
            && u != "."
            && u != ".."
            && u.len() <= 64
            && !matches!(
                u.to_ascii_lowercase().as_str(),
                "root" | "nobody" | "daemon" | "bin" | "sys" | "public" | "default" | "shared"
            )
            && u.bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'))
    };
    let two_layer_home_for_os = |path: &str, os: &str| -> Option<String> {
        let fwd = path.trim().replace('\\', "/");
        match os {
            "darwin" => {
                if fwd
                    .get(..7)
                    .is_some_and(|p| p.eq_ignore_ascii_case("/Users/"))
                {
                    let user = fwd[7..].split('/').next().filter(|u| valid_username(u))?;
                    Some(format!("/Users/{user}"))
                } else {
                    None
                }
            }
            "win32" => {
                let b = fwd.as_bytes();
                if b.len() >= 9
                    && b[0].is_ascii_alphabetic()
                    && b[1] == b':'
                    && b[2..9].eq_ignore_ascii_case(b"/users/")
                {
                    let drive = (b[0] as char).to_ascii_uppercase();
                    let user = fwd[9..].split('/').next().filter(|u| valid_username(u))?;
                    Some(format!(r"{drive}:\Users\{user}"))
                } else {
                    None
                }
            }
            _ => {
                let rest = fwd.strip_prefix("/home/")?;
                let user = rest.split('/').next().filter(|u| valid_username(u))?;
                Some(format!("/home/{user}"))
            }
        }
    };
    let infer_os_from_path = |path: &str| -> Option<CompactString> {
        let trimmed = path.trim();
        let b = trimmed.as_bytes();
        if (b.len() >= 3
            && b[0].is_ascii_alphabetic()
            && b[1] == b':'
            && matches!(b[2], b'\\' | b'/'))
            || trimmed.starts_with(r"\\")
        {
            return Some(CompactString::const_new("win32"));
        }
        if trimmed
            .get(..7)
            .is_some_and(|p| p.eq_ignore_ascii_case("/Users/"))
            || trimmed.starts_with("/Volumes/")
            || trimmed.starts_with("/Applications/")
            || trimmed.starts_with("/Library/")
        {
            return Some(CompactString::const_new("darwin"));
        }
        if trimmed.starts_with("/home/") {
            return Some(CompactString::const_new("linux"));
        }
        None
    };
    let work_path_matches_os = |path: &str, os: &str| -> bool {
        let trimmed = path.trim();
        let b = trimmed.as_bytes();
        let is_win = (b.len() >= 3
            && b[0].is_ascii_alphabetic()
            && b[1] == b':'
            && matches!(b[2], b'\\' | b'/'))
            || trimmed.starts_with(r"\\");
        let is_mac = trimmed
            .get(..7)
            .is_some_and(|p| p.eq_ignore_ascii_case("/Users/"))
            || trimmed.starts_with("/Volumes/")
            || trimmed.starts_with("/Applications/")
            || trimmed.starts_with("/Library/");
        match os {
            "darwin" => is_mac,
            "win32" => is_win,
            _ => trimmed.starts_with('/') && !is_win && !is_mac,
        }
    };

    let home_candidates = [
        clean_str(obj.get("slot_guest_home")),
        clean_str(obj.get("guest_home")),
        clean_str(obj.get("host_home")),
        clean_str(obj.get("home")),
        clean_str(obj.get("agy_home")),
        clean_str(
            obj.get("machine_profile")
                .and_then(|m| m.get("machine_home")),
        ),
        clean_str(obj.get("fingerprint").and_then(|f| f.get("home"))),
    ];
    let work_candidates = [
        clean_str(obj.get("slot_work_root")),
        clean_str(obj.get("work_root")),
        clean_str(obj.get("work_dir")),
        clean_str(obj.get("machine_profile").and_then(|m| m.get("work_root"))),
    ];

    let explicit_os = [
        clean_str(obj.get("slot_os_family")),
        clean_str(obj.get("host_os")),
        clean_str(obj.get("guest_os")),
        clean_str(obj.get("runtime").and_then(|r| r.get("guest_platform"))),
        clean_str(obj.get("runtime").and_then(|r| r.get("os"))),
        clean_str(obj.get("runtime").and_then(|r| r.get("platform"))),
        clean_str(obj.get("os")),
        clean_str(obj.get("os_family")),
        clean_str(obj.get("machine_profile").and_then(|m| m.get("os_family"))),
        clean_str(obj.get("fingerprint").and_then(|f| f.get("os_family"))),
        clean_str(obj.get("platform")),
    ]
    .into_iter()
    .flatten()
    .find_map(parse_os_token);

    let resolved_os = explicit_os
        .or_else(|| {
            home_candidates
                .into_iter()
                .chain(work_candidates)
                .flatten()
                .find_map(infer_os_from_path)
        })
        .unwrap_or_else(|| CompactString::const_new("linux"));

    let username = [
        clean_str(obj.get("fingerprint").and_then(|f| f.get("username"))),
        clean_str(obj.get("machine_profile").and_then(|m| m.get("username"))),
        clean_str(obj.get("username")),
    ]
    .into_iter()
    .flatten()
    .find(|u| valid_username(u));

    let slot_guest_home = home_candidates
        .into_iter()
        .chain(work_candidates)
        .flatten()
        .find_map(|p| two_layer_home_for_os(p, resolved_os.as_str()))
        .or_else(|| {
            username.map(|u| match resolved_os.as_str() {
                "darwin" => format!("/Users/{u}"),
                "win32" => format!(r"C:\Users\{u}"),
                _ => format!("/home/{u}"),
            })
        })
        .or_else(|| (resolved_os.as_str() == "linux").then(|| "/home/agy".to_owned()));

    let slot_work_root = work_candidates
        .into_iter()
        .flatten()
        .find(|p| work_path_matches_os(p, resolved_os.as_str()))
        .map(str::to_owned);

    GeminiEnvHostProfile {
        slot_os_family: Some(resolved_os),
        slot_guest_home,
        slot_work_root,
    }
}

#[derive(Clone, Debug, Default)]
struct VmDbRuntimeOverlay {
    has_account_row: bool,
    account_id: Option<CompactString>,
    platform: Option<CompactString>,
    status: Option<CompactString>,
    schedulable: Option<bool>,
    prompt_mask_override: Option<String>,
    model_denied_until: BTreeMap<String, u64>,
    model_states: BTreeMap<String, ModelStateRecord>,
    allowed_models: Vec<CompactString>,
    quota_group: Option<CompactString>,
    model_group: Option<CompactString>,
    bypass_model_group_quota: bool,
}

pub(crate) fn parse_timestamp_str(raw: &str) -> Option<u64> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Ok(ms) = trimmed.parse::<u64>() {
        return Some(ms);
    }
    parse_iso_to_ms(trimmed)
}

fn parse_timestamp_value(val: &serde_json::Value) -> Option<u64> {
    if let Some(u) = val.as_u64() {
        return Some(u);
    }
    if let Some(f) = val.as_f64() {
        if f.is_finite() && f >= 0.0 {
            return Some(f as u64);
        }
    }
    val.as_str().and_then(parse_timestamp_str)
}

fn parse_model_denied_until(val: Option<&serde_json::Value>) -> BTreeMap<String, u64> {
    let mut out = BTreeMap::new();
    let Some(obj) = val.and_then(|v| v.as_object()) else {
        return out;
    };
    for (model, ts_val) in obj {
        let key = model.trim();
        if key.is_empty() {
            continue;
        }
        if let Some(ts_ms) = parse_timestamp_value(ts_val) {
            out.insert(key.to_owned(), ts_ms);
        }
    }
    out
}

fn parse_model_states(val: Option<&serde_json::Value>) -> BTreeMap<String, ModelStateRecord> {
    let mut out = BTreeMap::new();
    let Some(obj) = val.and_then(|v| v.as_object()) else {
        return out;
    };
    for (model, entry) in obj {
        let key = model.trim();
        let Some(entry_obj) = entry.as_object() else {
            continue;
        };
        if key.is_empty() {
            continue;
        }
        let status = entry_obj
            .get("status")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .unwrap_or("")
            .into();
        let cooldown_until_ms = entry_obj
            .get("cooldown_until_ms")
            .or_else(|| entry_obj.get("cooldown_until"))
            .or_else(|| entry_obj.get("cooldownUntil"))
            .and_then(parse_timestamp_value);
        let reason = entry_obj
            .get("reason")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(CompactString::from);
        out.insert(
            key.to_owned(),
            ModelStateRecord {
                status,
                cooldown_until_ms,
                reason,
            },
        );
    }
    out
}

fn parse_string_vec(val: Option<&serde_json::Value>) -> Vec<CompactString> {
    let Some(arr) = val.and_then(|v| v.as_array()) else {
        return Vec::new();
    };
    let mut out: Vec<CompactString> = Vec::with_capacity(arr.len());
    for item in arr {
        let Some(s) = item.as_str().map(str::trim).filter(|s| !s.is_empty()) else {
            continue;
        };
        if !out.iter().any(|existing| existing.eq_ignore_ascii_case(s)) {
            out.push(CompactString::from(s));
        }
    }
    out
}

fn parse_gemini_group_fields(
    val: &serde_json::Value,
) -> (Option<CompactString>, Option<CompactString>, bool) {
    let gemini_obj = val.get("gemini");
    let policy_obj = val.get("policy");
    let pick_str = |key: &str| -> Option<CompactString> {
        val.get(key)
            .or_else(|| gemini_obj.and_then(|g| g.get(key)))
            .or_else(|| policy_obj.and_then(|p| p.get(key)))
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(CompactString::from)
    };
    let quota_group = pick_str("quota_group");
    let model_group = pick_str("model_group");
    let bypass = val
        .get("bypass_model_group_quota")
        .or_else(|| gemini_obj.and_then(|g| g.get("bypass_model_group_quota")))
        .or_else(|| policy_obj.and_then(|p| p.get("bypass_model_group_quota")))
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    (quota_group, model_group, bypass)
}

fn merge_extra_json_into_overlay(overlay: &mut VmDbRuntimeOverlay, extra_raw: Option<&str>) {
    let Some(raw) = extra_raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return;
    };
    let Ok(val) = serde_json::from_str::<serde_json::Value>(raw) else {
        return;
    };
    let denied = parse_model_denied_until(
        val.get("unified")
            .and_then(|u| u.get("model_denied_until"))
            .or_else(|| val.get("model_denied_until")),
    );
    for (k, ts) in denied {
        overlay
            .model_denied_until
            .entry(k)
            .and_modify(|prev| *prev = (*prev).max(ts))
            .or_insert(ts);
    }
    for m in parse_string_vec(
        val.get("allowed_models")
            .or_else(|| val.get("policy").and_then(|p| p.get("allowed_models"))),
    ) {
        if !overlay
            .allowed_models
            .iter()
            .any(|existing| existing.eq_ignore_ascii_case(m.as_str()))
        {
            overlay.allowed_models.push(m);
        }
    }
    let (qg, mg, bypass) = parse_gemini_group_fields(&val);
    if overlay.quota_group.is_none() {
        overlay.quota_group = qg;
    }
    if overlay.model_group.is_none() {
        overlay.model_group = mg;
    }
    overlay.bypass_model_group_quota |= bypass;
}

fn apply_vm_db_overlay(rec: &mut VmRuntimeRecord, overlay: &VmDbRuntimeOverlay) {
    for (k, &ts) in &overlay.model_denied_until {
        rec.model_denied_until
            .entry(k.clone())
            .and_modify(|prev| *prev = (*prev).max(ts))
            .or_insert(ts);
    }
    for (k, st) in &overlay.model_states {
        rec.model_states.insert(k.clone(), st.clone());
    }
    if rec.allowed_models.is_empty() && !overlay.allowed_models.is_empty() {
        rec.allowed_models = overlay.allowed_models.clone();
    }
    if rec.quota_group.is_none() {
        rec.quota_group = overlay.quota_group.clone();
    }
    if rec.model_group.is_none() {
        rec.model_group = overlay.model_group.clone();
    }
    if overlay.prompt_mask_override.is_some() {
        rec.prompt_mask_override = overlay.prompt_mask_override.clone();
    }
    rec.bypass_model_group_quota |= overlay.bypass_model_group_quota;
}

fn synthesize_vm_record_from_overlay(
    project_root: &Path,
    vm_id: &str,
    overlay: &VmDbRuntimeOverlay,
    routing: &serde_json::Value,
) -> VmRuntimeRecord {
    let platform = overlay.platform.as_deref().unwrap_or("claude");
    let is_codex_platform =
        platform.eq_ignore_ascii_case("openai") || platform.eq_ignore_ascii_case("codex");
    let node_key = if platform.eq_ignore_ascii_case("gemini")
        || platform.eq_ignore_ascii_case("google")
        || platform.eq_ignore_ascii_case("gemini_env")
    {
        CompactString::from(format!("gemini_env:{vm_id}"))
    } else if is_codex_platform {
        CompactString::from(format!("codex_vm:{vm_id}"))
    } else {
        CompactString::from(format!("claude_vm:{vm_id}"))
    };
    let vm_dir = project_root.join("vms").join(vm_id);
    let default_sock = if is_codex_platform {
        vm_dir.join("run").join("codex-kernel.sock")
    } else {
        vm_dir.join("run").join("kernel.sock")
    };
    let mut rec = VmRuntimeRecord {
        vm_id: CompactString::from(vm_id),
        node_key,
        status: overlay
            .status
            .clone()
            .unwrap_or_else(|| CompactString::const_new("active")),
        dataplane: resolve_vm_dataplane(None, routing),
        kernel_socket: Some(default_sock),
        account_id: overlay.account_id.clone(),
        codex_credential_present: is_codex_platform && overlay.account_id.is_some(),
        proxy_ready: true,
        schedulable: overlay.schedulable.unwrap_or(true),
        ..Default::default()
    };
    apply_vm_db_overlay(&mut rec, overlay);
    rec
}

async fn pg_table_columns(client: &deadpool_postgres::Object, table: &str) -> HashSet<String> {
    try_pg_table_columns(client, table)
        .await
        .unwrap_or_default()
}

/// Keeps "the lookup failed" apart from "an older schema without the column".
async fn try_pg_table_columns(
    client: &deadpool_postgres::Object,
    table: &str,
) -> Result<HashSet<String>, StoreError> {
    let rows = client
        .query(
            "SELECT column_name
             FROM information_schema.columns
             WHERE table_schema = current_schema() AND table_name = $1",
            &[&table],
        )
        .await
        .map_err(|e| StoreError::Database(e.to_string()))?;
    Ok(rows.iter().filter_map(|r| r.try_get(0).ok()).collect())
}

async fn load_vm_db_overlays_pg(
    pool: &deadpool_postgres::Pool,
) -> Result<BTreeMap<CompactString, VmDbRuntimeOverlay>, StoreError> {
    let deadline = tokio::time::Instant::now() + crate::db::LOCKED_QUERY_TIMEOUT;
    let raw_client = tokio::time::timeout_at(deadline, pool.get())
        .await
        .map_err(|_| StoreError::Timeout("load_vm_db_overlays_pg pool checkout timed out".into()))?
        .map_err(|e| StoreError::Database(format!("pg pool get failed: {e}")))?;
    let client = crate::db::InUse::new(raw_client);
    let load = async {
        let mut out: BTreeMap<CompactString, VmDbRuntimeOverlay> = BTreeMap::new();

        let account_rows = client
            .query(
                "SELECT id, vm_id, COALESCE(platform, 'claude'), COALESCE(status, 'active'),
                        COALESCE(schedulable, 1), extra
                 FROM accounts
                 WHERE deleted_at IS NULL AND vm_id IS NOT NULL AND BTRIM(vm_id) <> ''",
                &[],
            )
            .await
            .map_err(|e| StoreError::Database(e.to_string()))?;
        for r in account_rows {
            let acc_id: Option<String> = r.get(0);
            let vm_id: String = r.get(1);
            let platform: String = r.get(2);
            let status: String = r.get(3);
            let schedulable: i32 = r.get(4);
            let extra: Option<String> = r.get(5);
            let vm_key = CompactString::from(vm_id.trim());
            if vm_key.is_empty() {
                continue;
            }
            let ov = out.entry(vm_key).or_default();
            ov.has_account_row = true;
            if ov.account_id.is_none() {
                ov.account_id = acc_id
                    .map(|s| s.trim().to_owned())
                    .filter(|s| !s.is_empty())
                    .map(CompactString::from);
            }
            if ov.platform.is_none() && !platform.trim().is_empty() {
                ov.platform = Some(CompactString::from(platform.trim()));
            }
            if ov.status.is_none() && !status.trim().is_empty() {
                ov.status = Some(CompactString::from(status.trim()));
            }
            ov.schedulable = Some(schedulable != 0);
            merge_extra_json_into_overlay(ov, extra.as_deref());
        }

        let runtime_rows = client
            .query(
                "SELECT vm_id, model_states_json
                 FROM account_runtime
                 WHERE vm_id IS NOT NULL AND BTRIM(vm_id) <> ''",
                &[],
            )
            .await
            .map_err(|e| StoreError::Database(e.to_string()))?;
        for r in runtime_rows {
            let vm_id: String = r.get(0);
            let states_raw: Option<String> = r.get(1);
            let vm_key = CompactString::from(vm_id.trim());
            if vm_key.is_empty() {
                continue;
            }
            let Some(val) = states_raw
                .as_deref()
                .and_then(|s| serde_json::from_str::<serde_json::Value>(s).ok())
            else {
                continue;
            };
            let parsed = parse_model_states(Some(&val));
            if parsed.is_empty() {
                continue;
            }
            let ov = out.entry(vm_key).or_default();
            for (k, st) in parsed {
                ov.model_states.insert(k, st);
            }
        }

        let vm_cols = try_pg_table_columns(&client, "vms").await?;
        if vm_cols.contains("prompt_mask_override") {
            let vm_rows = client
                .query(
                    "SELECT id, prompt_mask_override
                     FROM vms
                     WHERE prompt_mask_override IS NOT NULL AND BTRIM(prompt_mask_override) <> ''",
                    &[],
                )
                .await
                .map_err(|e| StoreError::Database(e.to_string()))?;
            for r in vm_rows {
                let vm_id: String = r.get(0);
                let raw_mask: Option<String> = r.get(1);
                let vm_key = CompactString::from(vm_id.trim());
                if vm_key.is_empty() {
                    continue;
                }
                if let Some(norm) = raw_mask
                    .as_deref()
                    .map(|s| s.trim().to_ascii_lowercase())
                    .filter(|s| matches!(s.as_str(), "on" | "off" | "inherit"))
                {
                    let ov = out.entry(vm_key).or_default();
                    ov.prompt_mask_override = Some(norm);
                }
            }
        }

        Ok::<_, StoreError>(out)
    };

    let res = tokio::time::timeout_at(deadline, load)
        .await
        .map_err(|_| StoreError::Timeout("load_vm_db_overlays_pg query timed out".into()))?;
    let _ = client.release();
    res
}

pub(crate) async fn persist_api_endpoint_key_cooldown(
    db: &StoreDatabase,
    key_id: &str,
    cooldown_until_ms: Option<u64>,
) -> Result<bool, StoreError> {
    let key_id_owned = key_id.trim().to_owned();
    if key_id_owned.is_empty() {
        return Ok(false);
    }
    let cooldown_iso = cooldown_until_ms.map(ms_to_iso);
    match db {
        StoreDatabase::Postgres(pool) => {
            let client = pool
                .get()
                .await
                .map_err(|e| StoreError::Database(format!("pg pool get failed: {e}")))?;
            let cols = pg_table_columns(&client, "api_endpoint_keys").await;
            if !cols.contains("cooldown_until") {
                return Ok(false);
            }
            let changed = client
                .execute(
                    "UPDATE api_endpoint_keys SET cooldown_until = $1 WHERE id = $2",
                    &[&cooldown_iso, &key_id_owned],
                )
                .await
                .map_err(|e| StoreError::Database(e.to_string()))?;
            Ok(changed > 0)
        }
    }
}

fn select_legacy_endpoint_key(
    entries: &[ApiEndpointKeyRecord],
    disable_cooling: bool,
    now_ms: u64,
) -> (String, Option<String>) {
    let usable = |k: &&ApiEndpointKeyRecord| !k.disabled && k.proxy_unavailable.is_none();
    let ready = entries.iter().find(|k| {
        usable(k) && (disable_cooling || k.cooldown_until_ms.is_none_or(|until| until <= now_ms))
    });
    let chosen = ready.or_else(|| entries.iter().find(usable));
    chosen
        .map(|k| (k.api_key.clone(), k.proxy_url.clone()))
        .unwrap_or_default()
}

fn insert_endpoint_model_alias(
    model_map_by_ep: &mut BTreeMap<String, BTreeMap<String, String>>,
    model_aliases_by_ep: &mut BTreeMap<String, BTreeMap<String, Vec<String>>>,
    ep_id: &str,
    alias: &str,
    upstream: &str,
) {
    let alias_trimmed = alias.trim();
    let upstream_trimmed = upstream.trim();
    if alias_trimmed.is_empty() || upstream_trimmed.is_empty() {
        return;
    }
    model_map_by_ep
        .entry(ep_id.to_owned())
        .or_default()
        .entry(alias_trimmed.to_owned())
        .or_insert_with(|| upstream_trimmed.to_owned());
    let targets = model_aliases_by_ep
        .entry(ep_id.to_owned())
        .or_default()
        .entry(alias_trimmed.to_owned())
        .or_default();
    if !targets
        .iter()
        .any(|existing| existing.eq_ignore_ascii_case(upstream_trimmed))
    {
        targets.push(upstream_trimmed.to_owned());
    }
}

async fn load_api_endpoints_pg(
    pool: &deadpool_postgres::Pool,
) -> Result<Vec<ApiEndpointRecord>, StoreError> {
    let client = pool
        .get()
        .await
        .map_err(|e| StoreError::Database(format!("pg pool get failed: {e}")))?;

    let ep_cols = try_pg_table_columns(&client, "api_endpoints").await?;
    if ep_cols.is_empty() {
        return Ok(Vec::new());
    }
    let prefix_sel = if ep_cols.contains("prefix") {
        "prefix"
    } else {
        "NULL::text"
    };
    let dc_sel = if ep_cols.contains("disable_cooling") {
        "COALESCE(disable_cooling, 0)"
    } else {
        "0"
    };
    let mc_sel = if ep_cols.contains("max_concurrency") {
        "max_concurrency"
    } else {
        "NULL::integer"
    };
    let ep_sql = format!(
        "SELECT id, base_url, COALESCE(protocol, 'anthropic'), headers_json, body_policy,
                COALESCE(disabled, 0), {prefix_sel}, {dc_sel}, {mc_sel}
         FROM api_endpoints
         ORDER BY priority DESC, created_at, id"
    );
    let ep_rows = client
        .query(&ep_sql, &[])
        .await
        .map_err(|e| StoreError::Database(e.to_string()))?;

    let key_cols = try_pg_table_columns(&client, "api_endpoint_keys").await?;
    let cd_sel = if key_cols.contains("cooldown_until") {
        "cooldown_until"
    } else {
        "NULL::text"
    };
    let pid_sel = if key_cols.contains("proxy_id") {
        "COALESCE(proxy_id, '')"
    } else {
        "''::text"
    };
    let key_sql = format!(
        "SELECT id, endpoint_id, api_key, COALESCE(proxy_url, ''), {cd_sel}, {pid_sel}
         FROM api_endpoint_keys
         WHERE COALESCE(disabled, 0) = 0
         ORDER BY created_at, id"
    );
    let key_rows = if key_cols.is_empty() {
        Vec::new()
    } else {
        client
            .query(&key_sql, &[])
            .await
            .map_err(|e| StoreError::Database(e.to_string()))?
    };
    let proxies =
        ProxyDirectory::load_with(&client, key_rows.iter().map(|r| r.get::<_, &str>(5))).await?;
    let mut keys_by_ep: BTreeMap<String, Vec<ApiEndpointKeyRecord>> = BTreeMap::new();
    for r in key_rows {
        let id: String = r.get(0);
        let ep_id: String = r.get(1);
        let api_key: String = r.get(2);
        let (proxy_url, proxy_unavailable) = match proxies.egress(r.get(5), r.get(3)) {
            KeyEgress::Direct => (None, None),
            KeyEgress::Proxy(url) => (Some(url), None),
            KeyEgress::Unavailable(why) => (None, Some(why)),
        };
        let cooldown_raw: Option<String> = r.get(4);
        let cooldown_until_ms = cooldown_raw.as_deref().and_then(parse_timestamp_str);
        keys_by_ep
            .entry(ep_id)
            .or_default()
            .push(ApiEndpointKeyRecord {
                id: CompactString::from(id),
                api_key,
                proxy_url,
                disabled: false,
                cooldown_until_ms,
                proxy_unavailable,
            });
    }

    let model_rows = client
        .query(
            "SELECT endpoint_id, alias, upstream_name FROM api_endpoint_models ORDER BY sort, id",
            &[],
        )
        .await
        .unwrap_or_default();
    let mut model_map_by_ep: BTreeMap<String, BTreeMap<String, String>> = BTreeMap::new();
    let mut model_aliases_by_ep: BTreeMap<String, BTreeMap<String, Vec<String>>> = BTreeMap::new();
    for r in model_rows {
        let ep_id: String = r.get(0);
        let alias: String = r.get(1);
        let upstream: String = r.get(2);
        insert_endpoint_model_alias(
            &mut model_map_by_ep,
            &mut model_aliases_by_ep,
            &ep_id,
            &alias,
            &upstream,
        );
    }

    let now_ms = current_time_ms();
    let mut out = Vec::with_capacity(ep_rows.len());
    for r in ep_rows {
        let id: String = r.get(0);
        let base_url: String = r.get(1);
        let protocol: String = r.get(2);
        let headers_json: Option<String> = r.get(3);
        let body_policy: Option<String> = r.get(4);
        let disabled: i32 = r.get(5);
        let prefix: Option<String> = r.get(6);
        let disable_cooling: i32 = r.get(7);
        let max_concurrency: Option<i32> = r.get(8);
        let headers: BTreeMap<String, String> = headers_json
            .as_deref()
            .and_then(|s| serde_json::from_str(s).ok())
            .unwrap_or_default();
        let disable_cooling = disable_cooling != 0;
        let api_key_entries = keys_by_ep.remove(&id).unwrap_or_default();
        let (api_key, proxy_url) =
            select_legacy_endpoint_key(&api_key_entries, disable_cooling, now_ms);
        let model_map = model_map_by_ep.remove(&id).unwrap_or_default();
        let model_aliases = model_aliases_by_ep.remove(&id).unwrap_or_default();
        out.push(ApiEndpointRecord {
            node_key: CompactString::from(format!("api_endpoint:{id}")),
            id: CompactString::from(id),
            base_url,
            api_key,
            protocol: CompactString::from(protocol),
            proxy_url,
            headers,
            body_policy: body_policy.map(serde_json::Value::String),
            model_map,
            enabled: disabled == 0,
            api_key_entries,
            disable_cooling,
            prefix: prefix
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty()),
            model_aliases,
            max_concurrency: max_concurrency.and_then(|n| u32::try_from(n).ok()),
        });
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_vm_runtime_record_extracts_per_vm_persona_preset() {
        let with_preset = serde_json::json!({
            "id": "vm-c1",
            "type": "claude_vm",
            "persona_preset": "official"
        });
        let rec = parse_vm_runtime_record(
            Path::new("/tmp/vms/vm-c1.json"),
            &with_preset,
            &serde_json::json!({}),
        )
        .expect("vm record");
        assert_eq!(rec.persona_preset.as_deref(), Some("official"));

        let without_preset = serde_json::json!({
            "id": "vm-default",
            "type": "claude_vm",
            "persona_preset": "   "
        });
        let rec2 = parse_vm_runtime_record(
            Path::new("/tmp/vms/vm-default.json"),
            &without_preset,
            &serde_json::json!({}),
        )
        .expect("vm record");
        assert_eq!(rec2.persona_preset, None);
    }

    #[test]
    fn parse_vm_runtime_record_dataplane_inherits_routing_and_collects_kernel_capabilities() {
        use serde_json::json;
        let root = Path::new("/opt/vm2api");
        let parse = |raw: serde_json::Value, routing: serde_json::Value| {
            parse_vm_runtime_record(root, &raw, &routing).expect("vm record")
        };

        // 1. Omitted / inherit-word `dataplane` follows `routing.inference.dataplane`, then `wrap`
        //    (`vm2_slot::engine::resolve_kernel_dataplane`), never a hard-coded `crag`.
        let bare = json!({ "id": "vm-bare", "status": "running" });
        assert_eq!(parse(bare.clone(), json!({})).dataplane, "wrap");
        assert_eq!(
            parse(bare.clone(), json!({ "inference": { "engine": "rust" } })).dataplane,
            "wrap"
        );
        assert_eq!(
            parse(
                bare.clone(),
                json!({ "inference": { "dataplane": "crag" } })
            )
            .dataplane,
            "crag"
        );
        assert_eq!(
            parse(bare, json!({ "inference": { "dataplane": "bogus" } })).dataplane,
            "wrap"
        );
        assert_eq!(
            parse(
                json!({ "id": "vm-inh", "dataplane": "inherit" }),
                json!({ "inference": { "dataplane": "official-cli" } })
            )
            .dataplane,
            "crag"
        );
        // Explicit values win (canonicalized) and gateway transports are kept verbatim.
        let explicit = |dp: &str| {
            parse(
                json!({ "id": "vm-x", "dataplane": dp }),
                json!({ "inference": { "dataplane": "crag" } }),
            )
            .dataplane
        };
        assert_eq!(explicit("wrap"), "wrap");
        assert_eq!(explicit("cli_node"), "wrap");
        assert_eq!(explicit("cc"), "cc");
        assert_eq!(explicit("CRAG"), "crag");
        assert_eq!(explicit("shm"), "shm");
        assert_eq!(explicit("http_mock"), "http_mock");
        // Overlay-synthesized slots inherit the same routing default.
        let synth = synthesize_vm_record_from_overlay(
            root,
            "vm-db-only",
            &VmDbRuntimeOverlay::default(),
            &json!({}),
        );
        assert_eq!(synth.dataplane, "wrap");

        // 2. Capabilities: union of record lists + `headless_bridge` transport; none => fail-safe.
        let crag_6 = parse(
            json!({
                "id": "vm-crag6",
                "dataplane": "crag",
                "kernel_installation": {
                    "kernel": "crag",
                    "capabilities": ["headless_claude_bridge_v1", "prompt_spec_v1"],
                    "transport": "headless_bridge"
                },
                "workerStatus": { "capabilities": ["native_multisession_v51"] }
            }),
            json!({}),
        );
        assert_eq!(
            crag_6.kernel_capabilities,
            vec![
                "headless_claude_bridge_v1",
                "prompt_spec_v1",
                "native_multisession_v51"
            ]
        );
        assert_eq!(crag_6.crag_body_caps(), crate::CragBodyCaps::ALL);

        let transport_only = parse(
            json!({
                "id": "vm-crag-transport",
                "dataplane": "crag",
                "runtime": { "transport": "headless_bridge" }
            }),
            json!({}),
        );
        assert_eq!(
            transport_only.crag_body_caps(),
            crate::CragBodyCaps {
                headless_bridge: true,
                prompt_spec_v1: false
            }
        );

        let legacy_crag = parse(
            json!({ "id": "vm-crag-v3", "dataplane": "crag" }),
            json!({}),
        );
        assert!(legacy_crag.kernel_capabilities.is_empty());
        assert_eq!(legacy_crag.crag_body_caps(), crate::CragBodyCaps::default());

        // Non-CRAG kernels never get `body.crag_*`, even when caps are (mis)reported.
        let wrap = parse(
            json!({
                "id": "vm-wrap",
                "dataplane": "wrap",
                "capabilities": ["headless_claude_bridge_v1", "prompt_spec_v1"]
            }),
            json!({}),
        );
        assert_eq!(wrap.crag_body_caps(), crate::CragBodyCaps::default());

        // Live scheduler `runtime_capabilities` (kernel `/health`, installed manifest) also count.
        let mut live = BTreeMap::new();
        live.insert("headless_claude_bridge_v1".to_owned(), true);
        live.insert("prompt_spec_v1".to_owned(), true);
        assert_eq!(
            legacy_crag.crag_body_caps_with_runtime(&live),
            crate::CragBodyCaps::ALL
        );
        assert_eq!(
            wrap.crag_body_caps_with_runtime(&live),
            crate::CragBodyCaps::default()
        );

        // `gemini_env` host records may carry `protocol_capabilities` as a boolean map.
        let genv = parse(
            json!({
                "id": "genv-1",
                "node_type": "gemini_env",
                "capabilities": ["acp_custom_agent_v1"],
                "protocol_capabilities": { "acp_admission_v1": true, "per_session_mcp": false }
            }),
            json!({}),
        );
        assert!(genv.has_kernel_capability("acp_custom_agent_v1"));
        assert!(genv.has_kernel_capability("acp_admission_v1"));
        assert!(!genv.has_kernel_capability("per_session_mcp"));

        // KVM slots ignore deprecated residual 3-OS `virtual_cwd` / `machine_profile.virtual_cwd`
        // so real KVM VM paths and caller `pwd` pass through untouched.
        let kvm_stale = parse(
            json!({
                "id": "vm-kvm-stale-3os",
                "dataplane": "crag",
                "runtime": { "type": "kvm" },
                "virtual_cwd": "/Users/stale3os/work",
                "timezone": "Asia/Tokyo",
                "fingerprint": { "timezone": "UTC", "locale": " " },
                "machine_profile": { "virtual_cwd": "/Users/stale3os/work", "locale": "ja-JP" },
                "capabilities": ["caller_cwd_env_passthrough_v1"]
            }),
            json!({}),
        );
        assert_eq!(kvm_stale.virtual_cwd, None);
        assert_eq!(kvm_stale.slot_timezone.as_deref(), Some("Asia/Tokyo"));
        assert_eq!(kvm_stale.slot_locale.as_deref(), Some("ja-JP"));
        assert!(kvm_stale.accepts_caller_cwd());
    }

    /// 3-OS retirement: legacy Docker and KVM Claude VMs on disk carrying `darwin`/`win32`
    /// `machine_profile` or `computer_os: "macos"`/`"windows"` always coerce `slot_os_family`
    /// to `"linux"` and discard `/Users/...` and `C:\...` `work_root` paths.
    #[test]
    fn parse_vm_runtime_record_coerces_legacy_3os_docker_and_kvm_to_linux() {
        use serde_json::json;
        let root = Path::new("/tmp");
        let parse = |raw| parse_vm_runtime_record(root, &raw, &json!({})).unwrap();

        for (label, raw) in [
            (
                "crag-6033-kvm-macos",
                json!({
                    "id": "vm-kvm-macos-6033",
                    "dataplane": "crag",
                    "runtime": { "type": "kvm" },
                    "computer_os": "macos",
                    "kernel_installation": {
                        "version": "6.0.33",
                        "capabilities": ["slot_machine_profile_v1"]
                    },
                    "machine_profile": {
                        "os_family": "darwin",
                        "username": "macdev",
                        "machine_home": "/Users/macdev",
                        "work_root": "/Users/macdev/work"
                    }
                }),
            ),
            (
                "crag-6034-kvm-macos",
                json!({
                    "id": "vm-kvm-macos-6034",
                    "dataplane": "crag",
                    "runtime": { "type": "kvm" },
                    "computer_os": "macos",
                    "kernel_installation": { "version": "6.0.34" },
                    "machine_profile": {
                        "os_family": "darwin",
                        "username": "macdev",
                        "machine_home": "/Users/macdev",
                        "work_root": "/Users/macdev/work"
                    }
                }),
            ),
            (
                "docker-macos",
                json!({
                    "id": "vm-docker-macos",
                    "dataplane": "crag",
                    "runtime": { "type": "docker" },
                    "computer_os": "macos",
                    "machine_profile": {
                        "os_family": "darwin",
                        "username": "macdev",
                        "machine_home": "/Users/macdev",
                        "work_root": "/Users/macdev/work"
                    }
                }),
            ),
            (
                "docker-win32",
                json!({
                    "id": "vm-docker-win32",
                    "dataplane": "crag",
                    "runtime": { "type": "docker" },
                    "computer_os": "windows",
                    "machine_profile": {
                        "os_family": "win32",
                        "username": "macdev",
                        "machine_home": r"C:\Users\macdev",
                        "work_root": r"C:\Users\macdev\work"
                    }
                }),
            ),
        ] {
            let rec = parse(raw);
            let want_os = if label.contains("macos") {
                "darwin"
            } else if label.contains("win32") {
                "win32"
            } else {
                "linux"
            };
            let want_work = if want_os == "darwin" {
                "/Users/macdev/work"
            } else if want_os == "win32" {
                r"C:\Users\macdev\work"
            } else {
                "/home/macdev/work"
            };
            assert_eq!(rec.slot_os_family.as_deref(), Some(want_os), "{label}");
            assert_eq!(rec.slot_work_root.as_deref(), Some(want_work), "{label}");
        }

        // Non-Linux `work_root` aligned to its OS family is preserved.
        let mac_no_user = parse(json!({
            "id": "vm-docker-mac-nouser",
            "runtime": { "type": "docker" },
            "machine_profile": {
                "os_family": "darwin",
                "work_root": "/Users/ghost/work"
            }
        }));
        assert_eq!(mac_no_user.slot_os_family.as_deref(), Some("darwin"));
        assert_eq!(
            mac_no_user.slot_work_root.as_deref(),
            Some("/Users/ghost/work")
        );

        let win_no_user = parse(json!({
            "id": "vm-docker-win-nouser",
            "runtime": { "type": "docker" },
            "machine_profile": {
                "os_family": "win32",
                "work_root": r"C:\Users\ghost\work"
            }
        }));
        assert_eq!(win_no_user.slot_os_family.as_deref(), Some("win32"));
        assert_eq!(
            win_no_user.slot_work_root.as_deref(),
            Some(r"C:\Users\ghost\work")
        );

        let plain_linux = parse(json!({
            "id": "vm-4806-linux",
            "dataplane": "crag",
            "runtime": { "type": "kvm" },
            "fingerprint": { "username": "slotuser" }
        }));
        assert_eq!(plain_linux.slot_os_family.as_deref(), Some("linux"));
        assert_eq!(
            plain_linux.slot_guest_home.as_deref(),
            Some("/home/slotuser")
        );
        assert_eq!(
            plain_linux.slot_work_root.as_deref(),
            Some("/home/slotuser/work")
        );
    }

    #[test]
    fn parse_and_synthesize_codex_vm_defaults_to_codex_kernel_socket() {
        let root = Path::new("/opt/vm2api");
        let raw = serde_json::json!({
            "id": "vm-codex-01",
            "status": "running",
            "codex_kernel": true
        });
        let rec =
            parse_vm_runtime_record(root, &raw, &serde_json::json!({})).expect("codex vm record");
        assert_eq!(rec.node_key.as_str(), "codex_vm:vm-codex-01");
        assert_eq!(
            rec.kernel_socket.as_deref(),
            Some(Path::new(
                "/opt/vm2api/vms/vm-codex-01/run/codex-kernel.sock"
            ))
        );

        let ov = VmDbRuntimeOverlay {
            platform: Some(CompactString::const_new("openai")),
            ..Default::default()
        };
        let synth =
            synthesize_vm_record_from_overlay(root, "vm-codex-02", &ov, &serde_json::json!({}));
        assert_eq!(synth.node_key.as_str(), "codex_vm:vm-codex-02");
        assert_eq!(
            synth.kernel_socket.as_deref(),
            Some(Path::new(
                "/opt/vm2api/vms/vm-codex-02/run/codex-kernel.sock"
            ))
        );
    }

    #[test]
    fn parse_claude_vm_with_leftover_codex_field_keeps_claude_kind_and_socket() {
        let root = Path::new("/opt/vm2api");
        let remote_sock = "/opt/vm2api/data/cluster/node-demo/slots/vm-claude-01/kernel.sock";

        // 1. Explicit Claude slot (`platform: "anthropic"`, `family: "claude"`) carrying an
        //    empty or stripped `codex` object (e.g. left behind by credential clear or legacy
        //    record persistence) must stay `claude_vm` and keep `runtime.kernel_socket`.
        for leftover_codex in [
            serde_json::json!({}),
            serde_json::json!({ "has_access": false, "has_refresh": false }),
            serde_json::json!({ "installation_id": "inst-demo" }),
            serde_json::Value::Null,
        ] {
            let raw = serde_json::json!({
                "id": "vm-claude-01",
                "status": "running",
                "platform": "anthropic",
                "family": "claude",
                "codex": leftover_codex,
                "claude": {
                    "account_uuid": "acct-claude-01",
                    "account_tier": "max_5x"
                },
                "runtime": {
                    "type": "kvm",
                    "node_id": "node-demo",
                    "kernel_socket": remote_sock
                }
            });
            let rec = parse_vm_runtime_record(root, &raw, &serde_json::json!({}))
                .expect("claude vm record");
            assert_eq!(rec.node_key.as_str(), "claude_vm:vm-claude-01");
            assert_eq!(rec.kernel_socket.as_deref(), Some(Path::new(remote_sock)));
            assert_eq!(rec.account_id.as_deref(), Some("acct-claude-01"));
            assert_eq!(rec.plan_tier.as_deref(), Some("max_5x"));
        }

        // 2. Unlabeled legacy record with both `claude` and an empty `codex: {}` stays Claude,
        //    whereas a record with only `codex: { ... }` (no `claude` / no Claude labels) stays Codex.
        let both = serde_json::json!({
            "id": "vm-claude-legacy",
            "status": "running",
            "claude": { "account_uuid": "acct-legacy" },
            "codex": {}
        });
        let rec_both = parse_vm_runtime_record(root, &both, &serde_json::json!({}))
            .expect("legacy claude vm record");
        assert_eq!(rec_both.node_key.as_str(), "claude_vm:vm-claude-legacy");
        assert_eq!(
            rec_both.kernel_socket.as_deref(),
            Some(Path::new(
                "/opt/vm2api/vms/vm-claude-legacy/run/kernel.sock"
            ))
        );

        let codex_only = serde_json::json!({
            "id": "vm-codex-legacy",
            "status": "running",
            "codex": { "chatgpt_account_id": "acct-codex-01" }
        });
        let rec_codex = parse_vm_runtime_record(root, &codex_only, &serde_json::json!({}))
            .expect("legacy codex vm record");
        assert_eq!(rec_codex.node_key.as_str(), "codex_vm:vm-codex-legacy");
        assert_eq!(
            rec_codex.kernel_socket.as_deref(),
            Some(Path::new(
                "/opt/vm2api/vms/vm-codex-legacy/run/codex-kernel.sock"
            ))
        );
        assert_eq!(rec_codex.account_id.as_deref(), Some("acct-codex-01"));
    }

    #[test]
    fn a_fresh_codex_login_has_a_plan_before_its_first_usage_refresh() {
        for (codex, plan) in [
            (
                serde_json::json!({"plan_type": null, "chatgpt_plan_type": "plus"}),
                Some("plus"),
            ),
            (
                serde_json::json!({"plan_type": "", "chatgpt_plan_type": "free"}),
                Some("free"),
            ),
            (
                serde_json::json!({"plan_type": "pro", "chatgpt_plan_type": "plus"}),
                Some("pro"),
            ),
            (serde_json::json!({}), None),
        ] {
            let raw = serde_json::json!({
                "id": "vm-codex", "account_type": "codex", "codex": codex
            });
            let rec =
                parse_vm_runtime_record(Path::new("/opt/vm2api"), &raw, &serde_json::json!({}))
                    .expect("codex vm record");
            assert_eq!(rec.plan_tier.as_deref(), plan, "{raw}");
        }
    }

    #[test]
    fn parse_vm_runtime_record_prefers_guest_machine_id_over_legacy_machine_id() {
        let root = Path::new("/opt/vm2api");
        let raw = serde_json::json!({
            "id": "vm-10",
            "status": "running",
            "fingerprint": {
                "machine_id": "86a3d364000000000000000000000000",
                "guest_machine_id": "91a02985000000000000000000000000"
            }
        });
        let rec = parse_vm_runtime_record(root, &raw, &serde_json::json!({})).expect("vm record");
        assert_eq!(
            rec.fingerprint_machine_id.as_deref(),
            Some("91a02985000000000000000000000000")
        );

        let legacy_only = serde_json::json!({
            "id": "vm-legacy",
            "status": "running",
            "fingerprint": {
                "machine_id": "86a3d364000000000000000000000000"
            }
        });
        let rec2 = parse_vm_runtime_record(root, &legacy_only, &serde_json::json!({}))
            .expect("legacy vm record");
        assert_eq!(
            rec2.fingerprint_machine_id.as_deref(),
            Some("86a3d364000000000000000000000000")
        );
        assert_eq!(rec2.guest_machine_id, None);
    }

    #[test]
    fn parse_vm_runtime_record_reads_nested_runtime_socket_token_and_kvm_flag() {
        let tmp = std::env::temp_dir().join(format!(
            "gateway-store-runtime-view-nested-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&tmp);
        let vm_dir = tmp.join("vms").join("vm-claude-nested");
        let custom_run = tmp.join("slot-run").join("vm-claude-nested");
        fs::create_dir_all(vm_dir.join("worker")).unwrap();
        fs::create_dir_all(&custom_run).unwrap();
        // Legacy worker/config.json must never hijack internal.token fallback.
        fs::write(vm_dir.join("worker").join("config.json"), r#"{"x":1}"#).unwrap();

        // 1. Nested `vm.runtime.{kernel_socket, worker_token_file, type}` parsed for Claude CRAG slot.
        let nested_sock = custom_run.join("kernel.sock");
        let nested_tok = custom_run.join("internal.token");
        let raw_nested = serde_json::json!({
            "id": "vm-claude-nested",
            "status": "running",
            "runtime": {
                "type": "kvm",
                "kernel_socket": nested_sock.to_string_lossy(),
                "worker_token_file": nested_tok.to_string_lossy()
            },
            "fingerprint": {
                "guest_machine_id": "91a02985000000000000000000000000",
                "machine_id": "86a3d36488091877a1ea46a9cc91d4d6148cd35727dbee34ddfcde766152bd08"
            }
        });
        let rec = parse_vm_runtime_record(&tmp, &raw_nested, &serde_json::json!({}))
            .expect("nested vm record");
        assert_eq!(rec.kernel_socket.as_deref(), Some(nested_sock.as_path()));
        assert_eq!(rec.worker_token_file.as_deref(), Some(nested_tok.as_path()));
        assert!(rec.is_kvm);
        assert_eq!(
            rec.guest_machine_id.as_deref(),
            Some("91a02985000000000000000000000000")
        );

        // 2. Without explicit `worker_token_file` and before `internal.token` exists on disk,
        //    `worker_token_file` must be `None` (never `worker/config.json`) so `crag_uds` resolves
        //    `socket_path.parent()/internal.token`.
        let raw_no_tok = serde_json::json!({
            "id": "vm-claude-nested",
            "status": "running",
            "runtime": {
                "type": "docker",
                "kernel_socket": nested_sock.to_string_lossy()
            },
            "runtime_type": "kvm"
        });
        let rec_no_tok = parse_vm_runtime_record(&tmp, &raw_no_tok, &serde_json::json!({}))
            .expect("docker vm record");
        assert_eq!(
            rec_no_tok.kernel_socket.as_deref(),
            Some(nested_sock.as_path())
        );
        assert_eq!(rec_no_tok.worker_token_file, None);
        // `runtime.type` ("docker") takes precedence over `runtime_type` ("kvm"), matching `runtimeKind`.
        assert!(!rec_no_tok.is_kvm);

        // 3. Once `internal.token` exists beside `runtime.kernel_socket`, auto-discovery picks it up.
        fs::write(&nested_tok, "secret-internal-token\n").unwrap();
        let rec_with_tok = parse_vm_runtime_record(&tmp, &raw_no_tok, &serde_json::json!({}))
            .expect("docker vm with internal.token");
        assert_eq!(
            rec_with_tok.worker_token_file.as_deref(),
            Some(nested_tok.as_path())
        );

        // 4. `runtime_type` aliases (`qemu` / `libvirt`) set `is_kvm = true`; default is `false`.
        for rt in ["kvm", "qemu", "libvirt", "KVM"] {
            let v = serde_json::json!({ "id": "vm-kvm-alias", "runtime_type": rt });
            assert!(
                parse_vm_runtime_record(&tmp, &v, &serde_json::json!({}))
                    .unwrap()
                    .is_kvm,
                "expected is_kvm=true for runtime_type={rt}"
            );
        }
        let v_default = serde_json::json!({ "id": "vm-default-docker" });
        assert!(
            !parse_vm_runtime_record(&tmp, &v_default, &serde_json::json!({}))
                .unwrap()
                .is_kvm
        );

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn parse_vm_runtime_record_normalizes_socks5_proxy_urls_to_socks5h() {
        let root = Path::new("/tmp/gateway-store-proxy-norm-test");
        let cases = [
            (
                serde_json::json!({
                    "id": "vm-url-socks5",
                    "proxy": { "id": "px-1", "url": "socks5://alice:p%40ss@1.2.3.4:1080" }
                }),
                Some("socks5h://alice:p%40ss@1.2.3.4:1080"),
            ),
            (
                serde_json::json!({
                    "id": "vm-url-upper-socks5",
                    "proxy": { "url": "SOCKS5://[2001:db8::1]:1080" }
                }),
                Some("socks5h://[2001:db8::1]:1080"),
            ),
            (
                serde_json::json!({
                    "id": "vm-host-port-default",
                    "proxy": { "host": "1.2.3.4", "port": 1080 }
                }),
                Some("socks5h://1.2.3.4:1080"),
            ),
            (
                serde_json::json!({
                    "id": "vm-host-port-socks5-ipv6",
                    "proxy": { "host": "2001:db8::1", "port": 1080, "scheme": "socks5" }
                }),
                Some("socks5h://[2001:db8::1]:1080"),
            ),
            (
                serde_json::json!({
                    "id": "vm-http-preserved",
                    "proxy": { "url": "http://127.0.0.1:8080" }
                }),
                Some("http://127.0.0.1:8080"),
            ),
            (
                serde_json::json!({
                    "id": "vm-https-preserved",
                    "proxy": { "host": "proxy.example.com", "port": 8443, "protocol": "https" }
                }),
                Some("https://proxy.example.com:8443"),
            ),
        ];

        for (raw, expected) in cases {
            let rec = parse_vm_runtime_record(root, &raw, &serde_json::json!({}))
                .expect("vm record parses");
            assert_eq!(rec.proxy_url.as_deref(), expected, "raw={raw}");
        }
    }

    #[test]
    fn parse_vm_runtime_record_preserves_non_ascii_legacy_proxy_value() {
        let raw = serde_json::json!({
            "id": "vm-legacy-proxy",
            "proxy": { "id": "px-legacy", "raw": "代理出口:1080" }
        });
        let record = parse_vm_runtime_record(Path::new("/tmp"), &raw, &serde_json::json!({}))
            .expect("legacy VM record parses");
        assert_eq!(record.proxy_url.as_deref(), Some("代理出口:1080"));
    }

    #[test]
    fn parse_vm_runtime_record_preserves_native_host_os_and_machine_profile_home_fallback() {
        let root = Path::new("/tmp/gateway-store-native-os-test");

        let native_mac = serde_json::json!({
            "id": "vm-native-mac",
            "os": "macos",
            "runtime": { "type": "native" },
            "fingerprint": { "username": "techacc" }
        });
        let rec_mac = parse_vm_runtime_record(root, &native_mac, &serde_json::json!({}))
            .expect("native mac record");
        assert_eq!(rec_mac.slot_os_family.as_deref(), Some("darwin"));
        assert_eq!(rec_mac.slot_guest_home.as_deref(), Some("/Users/techacc"));
        assert_eq!(
            rec_mac.slot_work_root.as_deref(),
            Some("/Users/techacc/work")
        );

        let native_win = serde_json::json!({
            "id": "vm-native-win",
            "os": "win32",
            "runtime": { "type": "native" },
            "machine_profile": { "username": "techacc" }
        });
        let rec_win = parse_vm_runtime_record(root, &native_win, &serde_json::json!({}))
            .expect("native win record");
        assert_eq!(rec_win.slot_os_family.as_deref(), Some("win32"));
        assert_eq!(
            rec_win.slot_guest_home.as_deref(),
            Some(r"C:\Users\techacc")
        );
        assert_eq!(
            rec_win.slot_work_root.as_deref(),
            Some(r"C:\Users\techacc\work")
        );

        let native_mac_explicit_home = serde_json::json!({
            "id": "vm-native-mac-home",
            "os": "darwin",
            "runtime": { "type": "native" },
            "machine_profile": { "machine_home": "/Users/custommac" }
        });
        let rec_mac_home =
            parse_vm_runtime_record(root, &native_mac_explicit_home, &serde_json::json!({}))
                .expect("native mac explicit home");
        assert_eq!(
            rec_mac_home.slot_guest_home.as_deref(),
            Some("/Users/custommac")
        );

        // `fingerprint.username` keeps precedence over `machine_profile.machine_home`.
        let fp_wins = serde_json::json!({
            "id": "vm-kvm-fp-wins",
            "runtime": { "type": "kvm" },
            "fingerprint": { "username": "kvmtech" },
            "machine_profile": { "machine_home": "/home/fallback" }
        });
        let rec_fp =
            parse_vm_runtime_record(root, &fp_wins, &serde_json::json!({})).expect("kvm record");
        assert_eq!(rec_fp.slot_os_family.as_deref(), Some("linux"));
        assert_eq!(rec_fp.slot_guest_home.as_deref(), Some("/home/kvmtech"));

        // Real vm2api host runtime slots (`runtime_type: "host"` / `"host-kernel"`) preserve
        // macOS & Windows OS even when `platform` is `"gemini"` or `os_family` is `"auto"`.
        let host_mac_gemini = serde_json::json!({
            "id": "genv-host-mac",
            "platform": "gemini",
            "runtime_type": "host",
            "machine_profile": { "os_family": "auto" },
            "os": "macos",
            "fingerprint": { "username": "techacc" }
        });
        let rec_host_mac = parse_vm_runtime_record(root, &host_mac_gemini, &serde_json::json!({}))
            .expect("host mac record");
        assert_eq!(rec_host_mac.slot_os_family.as_deref(), Some("darwin"));
        assert_eq!(
            rec_host_mac.slot_guest_home.as_deref(),
            Some("/Users/techacc")
        );

        let host_kernel_inferred = serde_json::json!({
            "id": "vm-host-kernel-mac",
            "runtime": { "type": "host-kernel" },
            "machine_profile": { "machine_home": "/Users/inferredmac" }
        });
        let rec_inferred =
            parse_vm_runtime_record(root, &host_kernel_inferred, &serde_json::json!({}))
                .expect("host-kernel inferred record");
        assert_eq!(rec_inferred.slot_os_family.as_deref(), Some("darwin"));
        assert_eq!(
            rec_inferred.slot_guest_home.as_deref(),
            Some("/Users/inferredmac")
        );

        let host_win = serde_json::json!({
            "id": "vm-host-win",
            "runtime_type": "host",
            "host_os": "",
            "machine_profile": { "machine_home": r"C:\Users\wintech" }
        });
        let rec_host_win =
            parse_vm_runtime_record(root, &host_win, &serde_json::json!({})).expect("host win");
        assert_eq!(rec_host_win.slot_os_family.as_deref(), Some("win32"));
        assert_eq!(
            rec_host_win.slot_guest_home.as_deref(),
            Some(r"C:\Users\wintech")
        );
    }

    #[test]
    fn parse_gemini_env_host_profile_preserves_native_os_and_defaults_linux_bwrap_to_home_agy() {
        // 1. Bare Linux bwrap `gemini-host.py` env JSON (even with spoofed Windows
        //    `computer_profile.platform`) defaults to Linux `/home/agy`, never `/home/user`.
        let bare_bwrap = serde_json::json!({
            "id": "gemini-bwrap-01",
            "name": "g1",
            "computer_profile": { "platform": "windows" }
        });
        let p_bwrap = parse_gemini_env_host_profile(&bare_bwrap);
        assert_eq!(p_bwrap.slot_os_family.as_deref(), Some("linux"));
        assert_eq!(p_bwrap.slot_guest_home.as_deref(), Some("/home/agy"));

        // 2. Explicit Linux bwrap fields from updated `gemini-host.py` `/list`.
        let explicit_bwrap = serde_json::json!({
            "id": "gemini-bwrap-02",
            "slot_os_family": "linux",
            "slot_guest_home": "/home/agy",
            "agy_home": "/accounts/gemini-bwrap-02/home"
        });
        let p_exp = parse_gemini_env_host_profile(&explicit_bwrap);
        assert_eq!(p_exp.slot_os_family.as_deref(), Some("linux"));
        assert_eq!(p_exp.slot_guest_home.as_deref(), Some("/home/agy"));

        // 3. Shard non-2-layer `agy_home` still yields `/home/agy` on Linux.
        let shard_linux = serde_json::json!({
            "id": "gemini-shard-01",
            "agy_home": "/accounts/gemini-shard-01/home",
            "work_dir": "/accounts/gemini-shard-01/work"
        });
        let p_shard = parse_gemini_env_host_profile(&shard_linux);
        assert_eq!(p_shard.slot_os_family.as_deref(), Some("linux"));
        assert_eq!(p_shard.slot_guest_home.as_deref(), Some("/home/agy"));
        assert_eq!(
            p_shard.slot_work_root.as_deref(),
            Some("/accounts/gemini-shard-01/work")
        );

        // 4. Native macOS Gemini host preserves `darwin` + `/Users/<user>`.
        let native_mac = serde_json::json!({
            "id": "gemini-mac-01",
            "host_os": "macos",
            "fingerprint": { "username": "mactech" }
        });
        let p_mac = parse_gemini_env_host_profile(&native_mac);
        assert_eq!(p_mac.slot_os_family.as_deref(), Some("darwin"));
        assert_eq!(p_mac.slot_guest_home.as_deref(), Some("/Users/mactech"));

        // 5. Native Windows Gemini host inferred from `slot_guest_home` preserves `win32` +
        //    normalized `C:\Users\<user>`.
        let native_win = serde_json::json!({
            "id": "gemini-win-01",
            "slot_guest_home": "C:/Users/wintech"
        });
        let p_win = parse_gemini_env_host_profile(&native_win);
        assert_eq!(p_win.slot_os_family.as_deref(), Some("win32"));
        assert_eq!(p_win.slot_guest_home.as_deref(), Some(r"C:\Users\wintech"));

        // 6. Native macOS host without explicit home/username does NOT get Linux `/home/agy`.
        let mac_no_home = serde_json::json!({
            "id": "gemini-mac-02",
            "slot_os_family": "darwin"
        });
        let p_mac_nh = parse_gemini_env_host_profile(&mac_no_home);
        assert_eq!(p_mac_nh.slot_os_family.as_deref(), Some("darwin"));
        assert_eq!(p_mac_nh.slot_guest_home, None);

        // 7. System/shared usernames (`root`, `nobody`, `Shared`, `Public`) are rejected; Linux
        //    falls back to `/home/agy` and Windows/macOS extract 2-layer home from `work_root`.
        let linux_root = serde_json::json!({
            "id": "gemini-linux-root",
            "username": "root",
            "fingerprint": { "username": "nobody" }
        });
        let p_lroot = parse_gemini_env_host_profile(&linux_root);
        assert_eq!(p_lroot.slot_os_family.as_deref(), Some("linux"));
        assert_eq!(p_lroot.slot_guest_home.as_deref(), Some("/home/agy"));

        let win_work_only = serde_json::json!({
            "id": "gemini-win-work",
            "slot_os_family": "win32",
            "work_root": r"C:\Users\winwork\workspace",
            "username": "root"
        });
        let p_wwork = parse_gemini_env_host_profile(&win_work_only);
        assert_eq!(p_wwork.slot_os_family.as_deref(), Some("win32"));
        assert_eq!(
            p_wwork.slot_guest_home.as_deref(),
            Some(r"C:\Users\winwork")
        );

        let mac_shared = serde_json::json!({
            "id": "gemini-mac-shared",
            "slot_os_family": "darwin",
            "slot_guest_home": "/Users/Shared"
        });
        let p_mshared = parse_gemini_env_host_profile(&mac_shared);
        assert_eq!(p_mshared.slot_os_family.as_deref(), Some("darwin"));
        assert_eq!(p_mshared.slot_guest_home, None);
    }

    #[test]
    fn parse_gemini_env_host_profile_win32_utf8_multibyte_does_not_panic() {
        let win_multibyte = serde_json::json!({
            "id": "gemini-win-utf8",
            "slot_os_family": "win32",
            "work_root": r"D:\work项目"
        });
        let parsed = parse_gemini_env_host_profile(&win_multibyte);
        assert_eq!(parsed.slot_os_family.as_deref(), Some("win32"));
        assert_eq!(parsed.slot_guest_home, None);
        assert_eq!(parsed.slot_work_root.as_deref(), Some(r"D:\work项目"));
    }

    const CRED_V1: &str = r#"{"t":"v1"}"#;
    const CRED_V2: &str = r#"{"t":"v2-refreshed"}"#;

    fn runtime_view_fixture(
        name: &str,
        enable_watcher: bool,
        mtime_fallback_interval: Duration,
    ) -> (PathBuf, Arc<RuntimeViewStore>) {
        let root = std::env::temp_dir().join(format!(
            "gateway-store-runtime-view-{name}-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("config")).unwrap();
        fs::create_dir_all(root.join("vms/vm-1/cli-home")).unwrap();
        fs::write(root.join("config/routing.json"), "{}").unwrap();
        fs::write(root.join("vms/vm-1/cli-home/credentials.json"), CRED_V1).unwrap();
        let store = RuntimeViewStore::new(
            RuntimeViewConfig {
                project_root: root.clone(),
                routing_file: root.join("config/routing.json"),
                mtime_fallback_interval,
                enable_watcher,
            },
            None,
            None,
        )
        .expect("create runtime view");
        (root, store)
    }

    fn fs_event(path: &Path) -> Event {
        Event::new(notify::EventKind::Modify(notify::event::ModifyKind::Any))
            .add_path(path.to_path_buf())
    }

    #[test]
    fn fs_events_for_untracked_paths_do_not_rescan_cached_files() {
        let (root, store) = runtime_view_fixture("fs-noise", false, Duration::ZERO);
        let cred = root.join("vms/vm-1/cli-home/credentials.json");
        assert_eq!(&*store.read_file_cached(&cred).unwrap(), CRED_V1);
        fs::write(&cred, CRED_V2).unwrap();

        // Session logs, `.tmp` files and sibling directories inside `vms/` name no tracked file;
        // handling them must not stat every cached file.
        for noise in [
            root.join("vms/vm-1/cli-home/.claude/session.jsonl"),
            root.join("vms/vm-1/cli-home/credentials.json.tmp"),
            root.join("vms/vm-1.json.tmp"),
            root.join("vms/vm-2"),
        ] {
            store.inner.handle_fs_event(&fs_event(&noise));
        }
        assert_eq!(
            &*store.read_file_cached(&cred).unwrap(),
            CRED_V1,
            "noise events must not trigger a full cached-file rescan"
        );

        store.inner.handle_fs_event(&fs_event(&cred));
        assert_eq!(&*store.read_file_cached(&cred).unwrap(), CRED_V2);

        // A top-level VM record is still reloaded from its own event.
        let record = root.join("vms/vm-1.json");
        fs::write(&record, r#"{"id":"vm-1","status":"running"}"#).unwrap();
        store.inner.handle_fs_event(&fs_event(&record));
        assert!(store.get_vm("vm-1").is_some());

        store.close();
        let _ = fs::remove_dir_all(&root);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn vms_dir_watch_does_not_recurse_into_slot_homes() {
        let (root, store) = runtime_view_fixture("non-recursive", true, Duration::ZERO);
        let cred = root.join("vms/vm-1/cli-home/credentials.json");
        // Seed the cache directly so no per-directory watch is queued for this file's parent;
        // only the top-level `vms/` watch could then report a change under `vm-1/cli-home`.
        store.inner.file_cache.insert(
            cred.clone(),
            CachedFileEntry {
                text: Arc::from(CRED_V1),
                sig: FileStatSig::from_path(&cred).unwrap(),
            },
        );
        fs::write(&cred, CRED_V2).unwrap();
        tokio::time::sleep(Duration::from_millis(500)).await;
        assert_eq!(
            &*store.inner.file_cache.get(&cred).unwrap().text,
            CRED_V1,
            "vms/ must be watched non-recursively"
        );
        store.close();
        let _ = fs::remove_dir_all(&root);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn read_file_cached_does_not_wait_on_the_notify_watcher() {
        // Fallback polling is off, so a refreshed credential can only come from inotify.
        let (root, store) = runtime_view_fixture("no-block", true, Duration::ZERO);
        let cred = root.join("vms/vm-1/cli-home/credentials.json");

        // Stand-in for a busy notify thread: anything that calls `watch()` waits on this lock.
        let watcher_guard = store.inner.watcher.lock();
        let (tx, rx) = std::sync::mpsc::channel();
        let runtime = tokio::runtime::Handle::current();
        let reader = {
            let store = Arc::clone(&store);
            let cred = cred.clone();
            std::thread::spawn(move || {
                let _enter = runtime.enter();
                let _ = tx.send(store.read_file_cached(&cred).is_ok());
            })
        };
        let returned = rx.recv_timeout(Duration::from_secs(2));
        drop(watcher_guard);
        reader.join().unwrap();
        assert_eq!(
            returned,
            Ok(true),
            "read_file_cached must not block on watcher registration"
        );

        // Once the queued registration completes, inotify alone keeps the cache fresh.
        let mut refreshed = false;
        for _ in 0..40 {
            fs::write(&cred, CRED_V2).unwrap();
            if &*store.read_file_cached(&cred).unwrap() == CRED_V2 {
                refreshed = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        store.close();
        let _ = fs::remove_dir_all(&root);
        assert!(
            refreshed,
            "lazily registered watch never delivered an event"
        );
    }
}
