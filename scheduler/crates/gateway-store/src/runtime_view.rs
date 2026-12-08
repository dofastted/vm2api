use crate::auth::current_time_ms;
use crate::cache::GatewayCache;
use crate::config::StoreConfig;
use crate::db::StoreDatabase;
use crate::error::StoreError;
use crate::models::{ApiEndpointRecord, RoutingSnapshot, VmRuntimeRecord};
use crate::traits::FleetSnapshotStore;
use arc_swap::ArcSwap;
use compact_str::CompactString;
use dashmap::DashMap;
use notify::{Event, RecommendedWatcher, RecursiveMode, Watcher};
use parking_lot::Mutex;
use std::collections::{BTreeMap, HashSet};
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
            cfg.project_root.join(&cfg.routing_file)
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
    routing: ArcSwap<RoutingSnapshot>,
    routing_sig: Mutex<Option<FileStatSig>>,
    routing_version: AtomicU64,
    vms: DashMap<CompactString, Arc<VmRuntimeRecord>>,
    vm_sigs: DashMap<PathBuf, FileStatSig>,
    api_endpoints: DashMap<CompactString, Arc<ApiEndpointRecord>>,
    file_cache: DashMap<PathBuf, CachedFileEntry>,
    watched_dirs: Mutex<HashSet<PathBuf>>,
    watcher: Mutex<Option<RecommendedWatcher>>,
    closed: AtomicBool,
}

/// Lock-free in-memory runtime state store for `routing.json`, `vms/*.json`,
/// `api_endpoints`, and cached credential/token files (`cli-home/credentials.json`,
/// `worker/config.json`) backed by `notify` (inotify) + mtime fallback.
///
/// Guarantees ZERO per-request synchronous disk I/O on hot paths.
pub struct RuntimeViewStore {
    inner: Arc<RuntimeViewInner>,
    db: Option<StoreDatabase>,
}

impl RuntimeViewStore {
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
            routing: ArcSwap::from_pointee(RoutingSnapshot {
                version: 0,
                loaded_at_ms: current_time_ms(),
                raw: serde_json::Value::Object(serde_json::Map::new()),
            }),
            routing_sig: Mutex::new(None),
            routing_version: AtomicU64::new(0),
            vms: DashMap::new(),
            vm_sigs: DashMap::new(),
            api_endpoints: DashMap::new(),
            file_cache: DashMap::new(),
            watched_dirs: Mutex::new(HashSet::new()),
            watcher: Mutex::new(None),
            closed: AtomicBool::new(false),
        });

        let store = Arc::new(Self {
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

        // Wire cache invalidation listener (`sched:` / `entity:`).
        if let Some(cache) = cache {
            let store_weak = Arc::downgrade(&store);
            cache.register_listener(move |prefixes, _reason| {
                let hit = prefixes
                    .iter()
                    .any(|p| p.starts_with("sched:") || p.starts_with("entity:"));
                if !hit {
                    return;
                }
                if let Some(s) = store_weak.upgrade() {
                    if let Ok(rt) = tokio::runtime::Handle::try_current() {
                        rt.spawn(async move {
                            let _ = s.refresh_api_endpoints_from_db().await;
                        });
                    }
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
                if self.inner.vms_dir.exists()
                    && watcher
                        .watch(&self.inner.vms_dir, RecursiveMode::Recursive)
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

    fn watch_parent_dir(&self, path: &Path) {
        let Some(parent) = path.parent() else {
            return;
        };
        if !parent.exists() {
            return;
        }
        let mut watched = self.inner.watched_dirs.lock();
        if watched.contains(parent) {
            return;
        }
        if let Some(ref mut watcher) = *self.inner.watcher.lock() {
            if watcher.watch(parent, RecursiveMode::NonRecursive).is_ok() {
                watched.insert(parent.to_path_buf());
            }
        }
    }

    /// Trigger an immediate mtime check & reload across `routing.json`, `vms/*.json`,
    /// and all cached files (useful for explicit refreshes and deterministic tests).
    pub fn refresh_files_now(&self) {
        self.inner.poll_mtime_fallback();
    }

    /// Manually upsert an `ApiEndpointRecord` into the in-memory view.
    pub fn upsert_api_endpoint(&self, record: ApiEndpointRecord) {
        self.inner
            .api_endpoints
            .insert(record.id.clone(), Arc::new(record));
    }

    /// Load hydrated `api_endpoints` + `api_endpoint_keys` + `api_endpoint_models` asynchronously from DB.
    pub async fn refresh_api_endpoints_from_db(&self) -> Result<usize, StoreError> {
        let Some(ref db) = self.db else {
            return Ok(self.inner.api_endpoints.len());
        };
        let records = match db {
            StoreDatabase::Sqlite(sqlite) => sqlite.read(load_api_endpoints_sqlite).await?,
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
        *self.inner.watcher.lock() = None;
    }
}

impl Drop for RuntimeViewStore {
    fn drop(&mut self) {
        self.close();
    }
}

impl FleetSnapshotStore for RuntimeViewStore {
    fn routing(&self) -> Arc<RoutingSnapshot> {
        self.inner.routing.load_full()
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
}

impl RuntimeViewInner {
    fn handle_fs_event(&self, event: &Event) {
        let mut routing_touched = false;
        let mut vms_touched = false;

        for path in &event.paths {
            if path == &self.routing_file
                || path.file_name() == self.routing_file.file_name()
                    && path.parent() == self.routing_file.parent()
            {
                routing_touched = true;
            }
            if path.starts_with(&self.vms_dir) {
                if path.parent() == Some(self.vms_dir.as_path())
                    && path
                        .file_name()
                        .and_then(|n| n.to_str())
                        .map(is_vm_record_file)
                        .unwrap_or(false)
                {
                    self.reload_single_vm_file(path);
                } else {
                    vms_touched = true;
                }
            }
            if self.file_cache.contains_key(path) {
                self.refresh_cached_file(path);
            }
        }

        if routing_touched {
            self.reload_routing_if_changed();
        }
        if vms_touched {
            // Catch atomic renames inside vms/ or subdirectories.
            self.refresh_all_cached_files();
        }
    }

    fn poll_mtime_fallback(&self) {
        self.reload_routing_if_changed();
        self.reload_all_vms();
        self.refresh_all_cached_files();
    }

    fn reload_routing_if_changed(&self) {
        let Some(sig) = FileStatSig::from_path(&self.routing_file) else {
            return;
        };
        {
            let prev = self.routing_sig.lock();
            if *prev == Some(sig) {
                return;
            }
        }
        let Ok(raw_text) = fs::read_to_string(&self.routing_file) else {
            return;
        };
        let Ok(parsed) = serde_json::from_str::<serde_json::Value>(&raw_text) else {
            return;
        };
        let version = self.routing_version.fetch_add(1, Ordering::AcqRel) + 1;
        *self.routing_sig.lock() = Some(sig);
        self.routing.store(Arc::new(RoutingSnapshot {
            version,
            loaded_at_ms: current_time_ms(),
            raw: parsed,
        }));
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
        self.vms.retain(|id, _| live_ids.contains(id));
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
        let rec = parse_vm_runtime_record(&self.project_root, &val)?;
        let id = rec.vm_id.clone();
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

pub fn parse_vm_runtime_record(
    project_root: &Path,
    val: &serde_json::Value,
) -> Option<VmRuntimeRecord> {
    let obj = val.as_object()?;
    let id = obj.get("id")?.as_str()?.trim();
    if id.is_empty() || is_reserved_vm_id(id) {
        return None;
    }

    let is_codex = obj
        .get("platform")
        .and_then(|v| v.as_str())
        .map(|s| s.eq_ignore_ascii_case("openai"))
        .unwrap_or(false)
        || obj
            .get("family")
            .and_then(|v| v.as_str())
            .map(|s| s.eq_ignore_ascii_case("codex"))
            .unwrap_or(false)
        || obj.get("codex").is_some();

    let node_key = if is_codex {
        CompactString::from(format!("codex_vm:{id}"))
    } else {
        CompactString::from(format!("claude_vm:{id}"))
    };

    let status = CompactString::from(
        obj.get("status")
            .and_then(|v| v.as_str())
            .unwrap_or("unknown"),
    );
    let dataplane = CompactString::from(
        obj.get("dataplane")
            .and_then(|v| v.as_str())
            .unwrap_or("crag"),
    );
    let crag_kernel_version = obj
        .get("crag_kernel_version")
        .and_then(|v| v.as_str())
        .map(CompactString::from);

    let vm_dir = project_root.join("vms").join(id);
    let kernel_socket = obj
        .get("kernel_socket")
        .and_then(|v| v.as_str())
        .map(PathBuf::from)
        .or_else(|| Some(vm_dir.join("run").join("kernel.sock")));

    let worker_token_file = obj
        .get("worker_token_file")
        .and_then(|v| v.as_str())
        .map(PathBuf::from)
        .or_else(|| {
            let cfg = vm_dir.join("worker").join("config.json");
            let tok = vm_dir.join("run").join("worker.token");
            if tok.exists() { Some(tok) } else { Some(cfg) }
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

    let account_id = if is_codex {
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

    let plan_tier = if is_codex {
        obj.get("codex")
            .and_then(|c| c.get("plan_type"))
            .or_else(|| obj.get("plan_type"))
            .or_else(|| obj.get("chatgpt_plan_type"))
            .or_else(|| obj.get("account_tier"))
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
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
        p.get("url")
            .or_else(|| p.get("raw"))
            .and_then(|v| v.as_str())
            .map(ToString::to_string)
            .or_else(|| {
                let host = p.get("host")?.as_str()?;
                let port = p.get("port")?.as_u64()?;
                let scheme = p
                    .get("protocol")
                    .or_else(|| p.get("scheme"))
                    .and_then(|v| v.as_str())
                    .unwrap_or("socks5");
                Some(format!("{scheme}://{host}:{port}"))
            })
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

    let fingerprint_machine_id = obj
        .get("fingerprint")
        .and_then(|f| f.get("machine_id"))
        .and_then(|v| v.as_str())
        .or_else(|| {
            obj.get("machine_profile")
                .and_then(|m| m.get("machine_id"))
                .and_then(|v| v.as_str())
        })
        .map(CompactString::from);

    let virtual_cwd = obj
        .get("virtual_cwd")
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
        .map(str::to_owned);

    let persona_preset = obj
        .get("persona_preset")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);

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
        proxy_id,
        proxy_url,
        proxy_ready,
        owner_id,
        schedulable,
        fingerprint_machine_id,
        virtual_cwd,
        persona_preset,
    })
}

fn load_api_endpoints_sqlite(
    conn: &rusqlite::Connection,
) -> Result<Vec<ApiEndpointRecord>, StoreError> {
    let table_exists: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = 'api_endpoints'",
            [],
            |r| r.get(0),
        )
        .unwrap_or(0);
    if table_exists == 0 {
        return Ok(Vec::new());
    }

    let mut keys_by_ep: BTreeMap<String, (String, Option<String>)> = BTreeMap::new();
    if let Ok(mut stmt) = conn.prepare(
        "SELECT endpoint_id, api_key, proxy_url FROM api_endpoint_keys WHERE COALESCE(disabled, 0) = 0 ORDER BY created_at, id",
    ) {
        if let Ok(rows) = stmt.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, Option<String>>(2)?,
            ))
        }) {
            for row in rows.flatten() {
                keys_by_ep
                    .entry(row.0)
                    .or_insert((row.1, row.2.filter(|s| !s.is_empty())));
            }
        }
    }

    let mut models_by_ep: BTreeMap<String, BTreeMap<String, String>> = BTreeMap::new();
    if let Ok(mut stmt) = conn.prepare(
        "SELECT endpoint_id, alias, upstream_name FROM api_endpoint_models ORDER BY sort, id",
    ) {
        if let Ok(rows) = stmt.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
            ))
        }) {
            for (ep_id, alias, upstream) in rows.flatten() {
                models_by_ep
                    .entry(ep_id)
                    .or_default()
                    .insert(alias, upstream);
            }
        }
    }

    let mut stmt = conn
        .prepare(
            "SELECT id, base_url, COALESCE(protocol, 'anthropic'), headers_json, body_policy, COALESCE(disabled, 0)
             FROM api_endpoints
             ORDER BY priority DESC, created_at, id",
        )
        .map_err(|e| StoreError::Database(e.to_string()))?;
    let rows = stmt
        .query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, Option<String>>(3)?,
                r.get::<_, Option<String>>(4)?,
                r.get::<_, i64>(5)?,
            ))
        })
        .map_err(|e| StoreError::Database(e.to_string()))?;

    let mut out = Vec::new();
    for row in rows {
        let (id, base_url, protocol, headers_json, body_policy, disabled) =
            row.map_err(|e| StoreError::Database(e.to_string()))?;
        let headers: BTreeMap<String, String> = headers_json
            .as_deref()
            .and_then(|s| serde_json::from_str(s).ok())
            .unwrap_or_default();
        let (api_key, proxy_url) = keys_by_ep.get(&id).cloned().unwrap_or_default();
        let model_map = models_by_ep.remove(&id).unwrap_or_default();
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
        });
    }
    Ok(out)
}

async fn load_api_endpoints_pg(
    pool: &deadpool_postgres::Pool,
) -> Result<Vec<ApiEndpointRecord>, StoreError> {
    let client = pool
        .get()
        .await
        .map_err(|e| StoreError::Database(format!("pg pool get failed: {e}")))?;

    let ep_rows = client
        .query(
            "SELECT id, base_url, COALESCE(protocol, 'anthropic'), headers_json, body_policy, COALESCE(disabled, 0)
             FROM api_endpoints
             ORDER BY priority DESC, created_at, id",
            &[],
        )
        .await
        .map_err(|e| StoreError::Database(e.to_string()))?;

    let key_rows = client
        .query(
            "SELECT endpoint_id, api_key, proxy_url FROM api_endpoint_keys WHERE COALESCE(disabled, 0) = 0 ORDER BY created_at, id",
            &[],
        )
        .await
        .unwrap_or_default();
    let mut keys_by_ep: BTreeMap<String, (String, Option<String>)> = BTreeMap::new();
    for r in key_rows {
        let ep_id: String = r.get(0);
        let api_key: String = r.get(1);
        let proxy_url: Option<String> = r.get(2);
        keys_by_ep
            .entry(ep_id)
            .or_insert((api_key, proxy_url.filter(|s| !s.is_empty())));
    }

    let model_rows = client
        .query(
            "SELECT endpoint_id, alias, upstream_name FROM api_endpoint_models ORDER BY sort, id",
            &[],
        )
        .await
        .unwrap_or_default();
    let mut models_by_ep: BTreeMap<String, BTreeMap<String, String>> = BTreeMap::new();
    for r in model_rows {
        let ep_id: String = r.get(0);
        let alias: String = r.get(1);
        let upstream: String = r.get(2);
        models_by_ep
            .entry(ep_id)
            .or_default()
            .insert(alias, upstream);
    }

    let mut out = Vec::with_capacity(ep_rows.len());
    for r in ep_rows {
        let id: String = r.get(0);
        let base_url: String = r.get(1);
        let protocol: String = r.get(2);
        let headers_json: Option<String> = r.get(3);
        let body_policy: Option<String> = r.get(4);
        let disabled: i32 = r.get(5);
        let headers: BTreeMap<String, String> = headers_json
            .as_deref()
            .and_then(|s| serde_json::from_str(s).ok())
            .unwrap_or_default();
        let (api_key, proxy_url) = keys_by_ep.get(&id).cloned().unwrap_or_default();
        let model_map = models_by_ep.remove(&id).unwrap_or_default();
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
        let rec = parse_vm_runtime_record(Path::new("/tmp/vms/vm-c1.json"), &with_preset)
            .expect("vm record");
        assert_eq!(rec.persona_preset.as_deref(), Some("official"));

        let without_preset = serde_json::json!({
            "id": "vm-default",
            "type": "claude_vm",
            "persona_preset": "   "
        });
        let rec2 = parse_vm_runtime_record(Path::new("/tmp/vms/vm-default.json"), &without_preset)
            .expect("vm record");
        assert_eq!(rec2.persona_preset, None);
    }
}
