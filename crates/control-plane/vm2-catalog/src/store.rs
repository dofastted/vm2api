//! The one model policy store of the process (Node: the module globals of model-policy.mjs and
//! gemini-model-policy.mjs plus models.mjs's catalogue cache).
//!
//! Each platform's document lives in one [`Live`] snapshot. Readers (data plane, Gemini dispatch,
//! BOOT, panel) call `load()` per request and see a write as soon as the writer returns, like
//! Node's synchronous module global. Writers (panel PUT / reset, catalogue syncs) are serialized
//! by one mutex (Node's single thread), persist through [`PolicySettings`] (settings rows
//! `model_policy` / `gemini_model_policy`, same values as Node writes), swap the snapshot, then run
//! the change listeners (BOOT's `model_effort` table, the Gemini dispatcher's copy, ...).

use std::sync::Arc;

use arc_swap::ArcSwap;
use parking_lot::Mutex;
use serde_json::{Value, json};

use crate::{claude, gemini};

/// A swappable snapshot read without locks.
pub struct Live<T> {
    cur: ArcSwap<T>,
}

impl<T> Live<T> {
    pub fn new(v: T) -> Self {
        Self {
            cur: ArcSwap::from_pointee(v),
        }
    }
    /// The current snapshot.
    pub fn load(&self) -> Arc<T> {
        self.cur.load_full()
    }
    pub fn store(&self, v: T) {
        self.cur.store(Arc::new(v));
    }
}

/// The settings rows the store owns (`SettingsRepo.get` / `.set`). `set` failures are logged and
/// ignored, like Node's `try { repo.set(...) } catch {}`.
pub trait PolicySettings: Send + Sync {
    fn get(&self, key: &str) -> Option<Value>;
    fn set(&self, key: &str, value: &Value) -> Result<(), String>;
}

/// In-memory settings (tests).
#[derive(Default)]
pub struct MemorySettings {
    pub rows: Mutex<serde_json::Map<String, Value>>,
    pub fail_writes: std::sync::atomic::AtomicBool,
}

impl PolicySettings for MemorySettings {
    fn get(&self, key: &str) -> Option<Value> {
        self.rows.lock().get(key).cloned()
    }
    fn set(&self, key: &str, value: &Value) -> Result<(), String> {
        if self.fail_writes.load(std::sync::atomic::Ordering::SeqCst) {
            return Err("settings write failed".into());
        }
        self.rows.lock().insert(key.to_owned(), value.clone());
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Which {
    Claude,
    Gemini,
}

type Listener = Box<dyn Fn(Which, &PolicyStore) + Send + Sync>;

/// The Claude + Gemini policy documents and their derived snapshots.
pub struct PolicyStore {
    settings: Arc<dyn PolicySettings>,
    clock: Arc<dyn Fn() -> String + Send + Sync>,
    write: Mutex<()>,
    claude_doc: Live<Value>,
    gemini_doc: Live<Value>,
    /// The data plane's Claude snapshot (`vm2_sched_helpers::dataplane::model_policy::ModelPolicy`).
    pub claude: Arc<Live<vm2_sched_helpers::dataplane::model_policy::ModelPolicy>>,
    /// The Gemini dispatcher's snapshot (`crate::gemini_policy::policy::ModelPolicy`).
    pub gemini: Arc<Live<crate::gemini_policy::policy::ModelPolicy>>,
    /// models.mjs `cache.ids` after `seedModelCatalog()` (the worker id list of
    /// `listOfficialModels` / `filterPublicModelIds` under `worker_only`).
    catalog_ids: Live<Vec<String>>,
    listeners: Mutex<Vec<Listener>>,
}

impl PolicyStore {
    /// `loadModelPolicy()` + `loadGeminiModelPolicy()` over the stored rows (migrations write
    /// back like Node).
    pub fn load(
        settings: Arc<dyn PolicySettings>,
        clock: Arc<dyn Fn() -> String + Send + Sync>,
    ) -> Self {
        let now = clock();
        let (c, cw) = claude::load(settings.get(claude::SETTINGS_KEY).as_ref(), &now);
        for w in &cw {
            persist(settings.as_ref(), claude::SETTINGS_KEY, w);
        }
        let (g, gw) = gemini::load(settings.get(gemini::SETTINGS_KEY).as_ref(), &now);
        if let Some(w) = &gw {
            persist(settings.as_ref(), gemini::SETTINGS_KEY, w);
        }
        let s = Self {
            settings,
            clock,
            write: Mutex::new(()),
            claude: Arc::new(Live::new(
                vm2_sched_helpers::dataplane::model_policy::ModelPolicy::new(c.clone()),
            )),
            gemini: Arc::new(Live::new(
                crate::gemini_policy::policy::ModelPolicy::from_json(&g),
            )),
            claude_doc: Live::new(c),
            gemini_doc: Live::new(g),
            catalog_ids: Live::new(Vec::new()),
            listeners: Mutex::new(Vec::new()),
        };
        s.seed_catalog();
        s
    }

    /// Run `f` after every committed change (in the writer's thread, before the write returns).
    pub fn on_change(&self, f: impl Fn(Which, &PolicyStore) + Send + Sync + 'static) {
        self.listeners.lock().push(Box::new(f));
    }

    fn now(&self) -> String {
        (self.clock)()
    }

    /// `getModelPolicy()`.
    pub fn claude_doc(&self) -> Arc<Value> {
        self.claude_doc.load()
    }

    /// `getGeminiModelPolicy()`.
    pub fn gemini_doc(&self) -> Arc<Value> {
        self.gemini_doc.load()
    }

    fn commit(&self, which: Which, doc: Value) {
        match which {
            Which::Claude => {
                self.claude.store(
                    vm2_sched_helpers::dataplane::model_policy::ModelPolicy::new(doc.clone()),
                );
                self.claude_doc.store(doc);
            }
            Which::Gemini => {
                self.gemini
                    .store(crate::gemini_policy::policy::ModelPolicy::from_json(&doc));
                self.gemini_doc.store(doc);
            }
        }
        for l in self.listeners.lock().iter() {
            l(which, self);
        }
    }

    /// `saveModelPolicy(next)`.
    pub fn save_claude(&self, next: &Value) -> Value {
        let _w = self.write.lock();
        let p = claude::save(next, &self.now());
        persist(self.settings.as_ref(), claude::SETTINGS_KEY, &p);
        self.commit(Which::Claude, p.clone());
        p
    }

    /// `resetModelPolicy()`.
    pub fn reset_claude(&self) -> Value {
        let _w = self.write.lock();
        let p = claude::seed(&self.now());
        persist(self.settings.as_ref(), claude::SETTINGS_KEY, &p);
        self.commit(Which::Claude, p.clone());
        p
    }

    /// `saveGeminiModelPolicy(next)`.
    pub fn save_gemini(&self, next: &Value) -> Value {
        let _w = self.write.lock();
        let p = gemini::save(&self.gemini_doc(), next, &self.now());
        persist(self.settings.as_ref(), gemini::SETTINGS_KEY, &p);
        self.commit(Which::Gemini, p.clone());
        p
    }

    /// `resetGeminiModelPolicy()`.
    pub fn reset_gemini(&self) -> Value {
        let _w = self.write.lock();
        let p = gemini::seed(&self.now());
        persist(self.settings.as_ref(), gemini::SETTINGS_KEY, &p);
        self.commit(Which::Gemini, p.clone());
        p
    }

    /// `syncWorkerModelsIntoPolicy(ids, { displayNameOf })` → `added`.
    pub fn sync_claude_ids(
        &self,
        ids: &[String],
        display_name_of: &dyn Fn(&str) -> Option<String>,
    ) -> Vec<String> {
        let _w = self.write.lock();
        let (p, added) =
            claude::sync_worker_ids(&self.claude_doc(), ids, display_name_of, &self.now());
        if !added.is_empty() {
            persist(self.settings.as_ref(), claude::SETTINGS_KEY, &p);
            self.commit(Which::Claude, p);
        }
        added
    }

    /// `syncGeminiIdsIntoPolicy(items, { displayNameOf, contextOf, source })`.
    pub fn sync_gemini_ids(
        &self,
        items: &[Value],
        display_name_of: &dyn Fn(&str) -> Option<String>,
        context_of: &dyn Fn(&str) -> Option<f64>,
        source: &str,
    ) -> Value {
        let _w = self.write.lock();
        let (next, result) = gemini::sync_ids(
            &self.gemini_doc(),
            items,
            display_name_of,
            context_of,
            source,
            &self.now(),
        );
        if let Some(p) = next {
            persist(self.settings.as_ref(), gemini::SETTINGS_KEY, &p);
            self.commit(Which::Gemini, p);
        }
        result
    }

    /// `seedModelCatalog()`: the catalogue id cache from the policy (`getPolicyCatalogIds()`, or
    /// the seed ids when empty), canonical dotted ids, catalogue ids only, deduplicated.
    pub fn seed_catalog(&self) {
        let policy = self.claude.load();
        let mut ids = vm2_sched_helpers::dataplane::catalog::policy_catalog_ids(&policy, false);
        if ids.is_empty() {
            let seed =
                vm2_sched_helpers::dataplane::model_policy::ModelPolicy::new(claude::seed(""));
            ids = vm2_sched_helpers::dataplane::catalog::policy_catalog_ids(&seed, false);
        }
        let mut out: Vec<String> = Vec::new();
        for id in ids {
            let c = canonicalize_dotted_claude_id(&id);
            if vm2_sched_helpers::dataplane::catalog::is_catalog_model_id(&c) && !out.contains(&c) {
                out.push(c);
            }
        }
        self.catalog_ids.store(out);
    }

    /// `listPolicyModels()`.
    pub fn claude_models(&self) -> Value {
        claude::list_models(&self.claude_doc())
    }

    /// `listOfficialModels()` (source `model-policy`).
    pub fn official_models(&self) -> Value {
        let policy = self.claude.load();
        Value::Array(vm2_sched_helpers::dataplane::catalog::list_official_models(
            &policy,
            &self.catalog_ids.load(),
            "model-policy",
        ))
    }

    /// `gatewayModelCatalog({ groupType: 'anthropic' })` (`GET /api/panel/models`).
    pub fn worker_models(&self) -> Value {
        self.seed_catalog();
        json!({ "object": "list", "data": self.official_models(), "source": "model-policy" })
    }

    /// `getPolicyCatalogIds()`.
    pub fn claude_catalog_ids(&self) -> Vec<String> {
        vm2_sched_helpers::dataplane::catalog::policy_catalog_ids(&self.claude.load(), false)
    }

    /// `listGeminiPolicyModels()`.
    pub fn gemini_models(&self) -> Value {
        gemini::list_models(&self.gemini_doc())
    }

    /// `getGeminiPolicyCatalogIds()`.
    pub fn gemini_catalog_ids(&self) -> Vec<String> {
        gemini::catalog_ids(&self.gemini_doc(), false)
    }

    /// The settings rows (catalogue sync state).
    pub fn settings(&self) -> &Arc<dyn PolicySettings> {
        &self.settings
    }
}

/// models.mjs `canonicalizeDottedClaudeId(raw)`.
pub fn canonicalize_dotted_claude_id(raw: &str) -> String {
    if !raw.to_ascii_lowercase().starts_with("claude-") {
        return raw.to_owned();
    }
    let b: Vec<char> = raw.chars().collect();
    let mut out = String::with_capacity(raw.len());
    let mut i = 0;
    while i < b.len() {
        // `/(\d)\.(\d)/g`: non-overlapping, left to right.
        if i + 2 < b.len() && b[i].is_ascii_digit() && b[i + 1] == '.' && b[i + 2].is_ascii_digit()
        {
            out.push(b[i]);
            out.push('-');
            out.push(b[i + 2]);
            i += 3;
            continue;
        }
        out.push(b[i]);
        i += 1;
    }
    out
}

fn persist(settings: &dyn PolicySettings, key: &str, v: &Value) {
    if let Err(e) = settings.set(key, v) {
        tracing::warn!(key, error = %e, "[model-policy] persist failed");
    }
}
