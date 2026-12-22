//! The two panel stores P6 left unported (`src/lib/afo/backend-mode.mjs` `AfoBackendModeStore`,
//! `src/lib/afo/supplier-tags.mjs` `SupplierTagStore`), persisted in `settings` under
//! `afo_backend_mode` / `afo_supplier_tags` exactly like Node (same JSON shape, same keys).
//!
//! `SupplierTagStore` serves both kinds (`vm:<id>`, `gemini:<id>`) over one settings value, so
//! the slot panel and the Gemini panel never overwrite each other's entries: vm2-gemini-admin's
//! Gemini-only store and this one share a [`SettingsKv`]; hand the Gemini panel
//! [`GeminiSupplierTags`] (this store restricted to `gemini`) so there is one writer.

use crate::settings::SettingsKv;
use parking_lot::Mutex;
use serde_json::{Map, Value, json};
use std::sync::Arc;
use vm2_gemini_admin::jsv::{iso, to_js_string, trim};

pub const AFO_BACKEND_MODE_KEY: &str = "afo_backend_mode";
pub const AFO_SUPPLIER_TAGS_KEY: &str = "afo_supplier_tags";

/// `Date.now()`.
pub type Clock = Arc<dyn Fn() -> i64 + Send + Sync>;

/// `process.env[key]`.
pub type EnvLookup = Arc<dyn Fn(&str) -> Option<String> + Send + Sync>;

/// A thrown store error (`err.status`, `err.code`, `err.message`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StoreFault {
    pub status: u16,
    pub code: String,
    pub message: String,
}

impl StoreFault {
    fn new(status: u16, code: &str, message: impl Into<String>) -> Self {
        Self {
            status,
            code: code.to_owned(),
            message: message.into(),
        }
    }
}

fn now_iso(now: &Clock) -> String {
    iso(now() as f64).unwrap_or_default()
}

/// `{ ...obj }` of a stored value that must be a plain object.
fn plain_object(v: Option<Value>) -> Map<String, Value> {
    match v {
        Some(Value::Object(m)) => m,
        _ => Map::new(),
    }
}

/// `String(raw).trim().toLowerCase()` for a present, non-blank raw value.
fn lowered(raw: Option<&Value>) -> Option<String> {
    let raw = raw.filter(|v| !v.is_null())?;
    let s = to_js_string(raw);
    let t = trim(&s);
    (!t.is_empty()).then(|| t.to_lowercase())
}

// ================================================================================ backend mode

fn env_bool(raw: Option<&str>) -> Option<bool> {
    let raw = raw?;
    let t = trim(raw);
    if t.is_empty() {
        return None;
    }
    match t.to_lowercase().as_str() {
        "1" | "true" | "yes" | "on" => Some(true),
        "0" | "false" | "no" | "off" => Some(false),
        _ => None,
    }
}

fn normalize_mode(raw: Option<&Value>) -> Option<&'static str> {
    match lowered(raw)?.as_str() {
        "afo" => Some("afo"),
        "standalone" => Some("standalone"),
        _ => None,
    }
}

fn normalize_runtime(raw: Option<&Value>) -> Option<&'static str> {
    match lowered(raw)?.as_str() {
        "auto" => Some("auto"),
        "kvm" => Some("kvm"),
        "docker" => Some("docker"),
        _ => None,
    }
}

/// `normalizePanelUrl`: `Ok(None)` = null, `Err(())` = undefined (invalid).
fn normalize_panel_url(raw: Option<&Value>) -> Result<Option<String>, ()> {
    let s = match raw {
        None => return Err(()),
        Some(Value::Null) => return Ok(None),
        Some(Value::String(s)) if s.is_empty() => return Ok(None),
        Some(Value::String(s)) => s,
        Some(_) => return Err(()),
    };
    let t = trim(s);
    if t.is_empty() {
        return Ok(None);
    }
    if t.encode_utf16().count() > 512 {
        return Err(());
    }
    let parsed = url::Url::parse(t).map_err(|_| ())?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err(());
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err(());
    }
    Ok(Some(parsed.as_str().trim_end_matches('/').to_owned()))
}

/// `normalizePanelUrl(stored.panel_url ?? stored.afo_panel_url ?? null)` (an invalid stored URL
/// reads as `undefined`, then `?? null`).
fn stored_panel_url(stored: &Map<String, Value>) -> Option<String> {
    let raw = vm2_gemini_admin::jsv::coalesce(stored.get("panel_url"), stored.get("afo_panel_url"))
        .cloned()
        .unwrap_or(Value::Null);
    normalize_panel_url(Some(&raw)).ok().flatten()
}

/// `normalizeKernelOption`: `Ok(None)` = null, `Err(())` = undefined.
fn normalize_kernel_option(raw: Option<&Value>) -> Result<Option<String>, ()> {
    match raw {
        None => Err(()),
        Some(Value::Null) => Ok(None),
        Some(Value::String(s)) if s.is_empty() => Ok(None),
        Some(Value::String(s)) => {
            let n = vm2_slot::naming::normalize_os_kernel(s);
            if n.is_empty() { Err(()) } else { Ok(Some(n)) }
        }
        Some(_) => Err(()),
    }
}

/// `AfoBackendModeStore` (env overrides win and are reported in `env_locked`).
pub struct AfoBackendModeStore {
    settings: Option<Arc<dyn SettingsKv>>,
    env: EnvLookup,
    memory: Mutex<Option<Map<String, Value>>>,
    now: Clock,
}

impl AfoBackendModeStore {
    pub fn new(settings: Option<Arc<dyn SettingsKv>>, env: EnvLookup, now: Clock) -> Self {
        Self {
            settings,
            env,
            memory: Mutex::new(None),
            now,
        }
    }

    /// Over the process environment (`process.env`).
    pub fn from_process_env(settings: Option<Arc<dyn SettingsKv>>, now: Clock) -> Self {
        Self::new(settings, Arc::new(|k| std::env::var(k).ok()), now)
    }

    fn env(&self, k: &str) -> Option<String> {
        (self.env)(k)
    }

    fn read_stored(&self) -> Map<String, Value> {
        match &self.settings {
            Some(s) => plain_object(s.get(AFO_BACKEND_MODE_KEY)),
            None => self.memory.lock().clone().unwrap_or_default(),
        }
    }

    fn write_stored(&self, next: Map<String, Value>) {
        *self.memory.lock() = Some(next.clone());
        if let Some(s) = &self.settings {
            s.set(AFO_BACKEND_MODE_KEY, &Value::Object(next));
        }
    }

    /// `getConfig()`.
    pub fn get_config(&self) -> Value {
        let stored = self.read_stored();
        let mut env_locked: Vec<&str> = Vec::new();

        let env_mode = normalize_mode(self.env("VM2API_BACKEND_MODE").map(Value::from).as_ref());
        if env_mode.is_some() {
            env_locked.push("mode");
        }
        let mode = env_mode
            .or_else(|| normalize_mode(stored.get("mode")))
            .unwrap_or("standalone");
        let enabled = mode == "afo";

        let env_panel_raw = self.env("VM2API_AFO_PANEL_URL");
        let has_env_panel = env_panel_raw
            .as_deref()
            .is_some_and(|r| !trim(r).is_empty());
        let env_panel = if has_env_panel {
            normalize_panel_url(env_panel_raw.map(Value::from).as_ref())
        } else {
            Ok(None)
        };
        if has_env_panel && env_panel.is_ok() {
            env_locked.push("panel_url");
        }
        let panel_url = match (has_env_panel, env_panel) {
            (true, Ok(v)) => v,
            _ => stored_panel_url(&stored),
        };

        let env_kernel_raw = self.env("VM2API_AFO_DEFAULT_ANTHROPIC_KERNEL");
        let has_env_kernel = env_kernel_raw
            .as_deref()
            .is_some_and(|r| !trim(r).is_empty());
        let env_kernel = if has_env_kernel {
            normalize_kernel_option(env_kernel_raw.map(Value::from).as_ref())
                .ok()
                .flatten()
        } else {
            None
        };
        if has_env_kernel && env_kernel.is_some() {
            env_locked.push("default_anthropic_kernel");
        }
        let stored_kernel = normalize_kernel_option(Some(
            stored
                .get("default_anthropic_kernel")
                .unwrap_or(&Value::Null),
        ))
        .ok()
        .flatten();
        let default_kernel = env_kernel
            .or(stored_kernel)
            .or_else(|| enabled.then(|| vm2_slot::kind::CUSTOM_OS_DEFAULT_KERNEL.to_owned()));

        let env_runtime = normalize_runtime(
            self.env("VM2API_AFO_DEFAULT_ANTHROPIC_RUNTIME")
                .map(Value::from)
                .as_ref(),
        );
        if env_runtime.is_some() {
            env_locked.push("default_anthropic_runtime");
        }
        let default_runtime = env_runtime
            .or_else(|| normalize_runtime(stored.get("default_anthropic_runtime")))
            .unwrap_or("auto");

        let mut flag = |env_key: &str, key: &'static str, dflt: bool| -> bool {
            let e = env_bool(self.env(env_key).as_deref());
            if e.is_some() {
                env_locked.push(key);
            }
            e.unwrap_or_else(|| match stored.get(key) {
                Some(Value::Bool(b)) => *b,
                _ => dflt,
            })
        };
        let proxy_fallback = flag(
            "VM2API_AFO_ALLOW_PLATFORM_PROXY_FALLBACK",
            "allow_platform_proxy_fallback",
            enabled,
        );
        let auto_bind = flag(
            "VM2API_AFO_AUTO_BIND_CRAG_SUBSCRIPTION",
            "auto_bind_crag_subscription",
            enabled,
        );
        let external_owners = flag(
            "VM2API_AFO_ALLOW_EXTERNAL_OWNER_IDS",
            "allow_external_owner_ids",
            enabled,
        );
        let gemini_mock = flag("VM2API_AFO_GEMINI_MOCK", "gemini_mock", false);

        let opt = |v: Option<String>| v.map_or(Value::Null, Value::from);
        json!({
            "mode": mode,
            "enabled": enabled,
            "panel_url": opt(panel_url.clone()),
            "afo_panel_url": opt(panel_url),
            "default_anthropic_kernel": opt(default_kernel.clone()),
            "default_anthropic_runtime": default_runtime,
            "allow_platform_proxy_fallback": proxy_fallback,
            "auto_bind_crag_subscription": auto_bind,
            "allow_external_owner_ids": external_owners,
            "gemini_mock": enabled && gemini_mock,
            "gemini_mock_configured": gemini_mock,
            "env_locked": env_locked,
            "capabilities": {
                "crag_debian13_default": enabled
                    && default_kernel.as_deref() == Some(vm2_slot::kind::CUSTOM_OS_DEFAULT_KERNEL),
                "supplier_tags": true,
                "gemini_import": true,
                "gemini_mock": enabled && gemini_mock,
                "auto_bind_crag_subscription": auto_bind,
                "platform_proxy_fallback": proxy_fallback,
                "external_owner_ids": external_owners,
            },
        })
    }

    /// `getView()`.
    pub fn get_view(&self) -> Value {
        let cfg = self.get_config();
        json!({ "backend_mode": cfg["mode"].clone(), "afo_mode": cfg })
    }

    /// `updateConfig(patch)`.
    pub fn update_config(&self, patch: &Value) -> Result<Value, StoreFault> {
        let invalid = |m: &str| StoreFault::new(400, "invalid_afo_mode_config", m);
        let Value::Object(patch) = patch else {
            return Err(invalid("config patch must be a JSON object"));
        };
        let current = self.get_config();
        let locked: Vec<String> = current["env_locked"]
            .as_array()
            .map(|a| {
                a.iter()
                    .filter_map(|v| v.as_str().map(str::to_owned))
                    .collect()
            })
            .unwrap_or_default();
        let assert_not_locked = |key: &str, incoming: &Value, cur: &Value| {
            if locked.iter().any(|k| k == key) && incoming != cur {
                return Err(StoreFault::new(
                    409,
                    "afo_mode_env_locked",
                    format!("setting '{key}' is locked by environment variable"),
                ));
            }
            Ok(())
        };
        let mut next = self.read_stored();

        if patch.contains_key("mode") || patch.contains_key("backend_mode") {
            let raw = if patch.contains_key("mode") {
                patch.get("mode")
            } else {
                patch.get("backend_mode")
            };
            let Some(parsed) = normalize_mode(raw) else {
                return Err(invalid("mode must be 'afo' or 'standalone'"));
            };
            assert_not_locked("mode", &json!(parsed), &current["mode"])?;
            next.insert("mode".into(), json!(parsed));
        }

        if patch.contains_key("panel_url") || patch.contains_key("afo_panel_url") {
            let raw = if patch.contains_key("panel_url") {
                patch.get("panel_url")
            } else {
                patch.get("afo_panel_url")
            };
            let Ok(parsed) = normalize_panel_url(raw) else {
                return Err(invalid("panel_url must be a valid http(s) URL or null"));
            };
            let pv = parsed.map_or(Value::Null, Value::from);
            assert_not_locked("panel_url", &pv, &current["panel_url"])?;
            next.insert("panel_url".into(), pv);
            next.shift_remove("afo_panel_url");
        }

        if patch.contains_key("default_anthropic_kernel") {
            let Ok(parsed) = normalize_kernel_option(patch.get("default_anthropic_kernel")) else {
                return Err(invalid(
                    "default_anthropic_kernel must be a supported OS kernel or null",
                ));
            };
            let pv = parsed.clone().map_or(Value::Null, Value::from);
            assert_not_locked(
                "default_anthropic_kernel",
                &pv,
                &current["default_anthropic_kernel"],
            )?;
            match parsed {
                None => {
                    next.shift_remove("default_anthropic_kernel");
                }
                Some(k) => {
                    next.insert("default_anthropic_kernel".into(), Value::from(k));
                }
            }
        }

        if patch.contains_key("default_anthropic_runtime") {
            let Some(parsed) = normalize_runtime(patch.get("default_anthropic_runtime")) else {
                return Err(invalid(
                    "default_anthropic_runtime must be 'auto', 'kvm', or 'docker'",
                ));
            };
            assert_not_locked(
                "default_anthropic_runtime",
                &json!(parsed),
                &current["default_anthropic_runtime"],
            )?;
            next.insert("default_anthropic_runtime".into(), json!(parsed));
        }

        for key in [
            "allow_platform_proxy_fallback",
            "auto_bind_crag_subscription",
            "allow_external_owner_ids",
            "gemini_mock",
        ] {
            let Some(v) = patch.get(key) else { continue };
            let cur = if key == "gemini_mock" {
                &current["gemini_mock_configured"]
            } else {
                &current[key]
            };
            match v {
                Value::Null => {
                    assert_not_locked(key, &Value::Null, cur)?;
                    next.shift_remove(key);
                }
                Value::Bool(_) => {
                    assert_not_locked(key, v, cur)?;
                    next.insert(key.into(), v.clone());
                }
                _ => return Err(invalid(&format!("{key} must be a boolean or null"))),
            }
        }

        next.insert("updated_at".into(), Value::from(now_iso(&self.now)));
        self.write_stored(next);
        Ok(self.get_view())
    }
}

// ================================================================================ supplier tags

/// `cleanStr(value, maxLen)`: `Ok(None)` = null, `Err(())` = undefined (not text).
fn clean_str(v: Option<&Value>, max: usize) -> Result<Option<String>, ()> {
    vm2_gemini_admin::supplier::clean_str(v, max).map_err(|_| ())
}

fn cs(v: Option<&Value>, max: usize) -> Option<String> {
    clean_str(v, max).ok().flatten()
}

/// `resourceTagKey(kind, id)`.
pub fn resource_tag_key(kind: &str, id: &str) -> Option<String> {
    let k = trim(kind).to_lowercase();
    let rid = trim(id);
    if !matches!(k.as_str(), "vm" | "gemini" | "endpoint") || rid.is_empty() {
        return None;
    }
    Some(format!("{k}:{rid}"))
}

/// `sanitizeStoredTag(raw)`.
pub fn sanitize_stored_tag(raw: Option<&Value>, now_ms: i64) -> Option<Value> {
    vm2_gemini_admin::supplier::sanitize_stored_tag(raw, now_ms)
}

/// `parseSupplierTagInput(body, { fallbackOwnerId, defaultSource })` → `(present, clear, tag)`.
pub fn parse_supplier_tag_input(
    body: &Value,
    fallback_owner: Option<&str>,
    default_source: &str,
    now_ms: i64,
) -> Result<(bool, bool, Option<Value>), StoreFault> {
    vm2_gemini_admin::supplier::parse_tag_input(body, fallback_owner, default_source, now_ms)
        .map_err(|e| StoreFault::new(e.status, e.code, e.message))
}

/// `applyFromBody` options.
#[derive(Clone, Debug, Default)]
pub struct ApplyOpts<'a> {
    pub fallback_owner: Option<&'a str>,
    pub afo_mode: bool,
    pub default_source: Option<&'a str>,
}

/// `SupplierTagStore` (both kinds).
pub struct SupplierTagStore {
    settings: Option<Arc<dyn SettingsKv>>,
    memory: Mutex<Map<String, Value>>,
    on_change: Option<Arc<dyn Fn() + Send + Sync>>,
    now: Clock,
}

#[test]
fn legacy_supplier_aliases_keep_hidden_email_on_rename() {
    let settings = crate::settings::MemorySettingsKv::new();
    settings.set(
        AFO_SUPPLIER_TAGS_KEY,
        &json!({"endpoint:e":{"id":"vendor","email":"hidden@example.org"}}),
    );
    let tags = SupplierTagStore::new(Some(Arc::new(settings)), None, Arc::new(|| 1234));
    let mut tag = tags.get("endpoint", "e").unwrap();
    tag.as_object_mut().unwrap().remove("supplier_email");
    let body = json!({"name":"renamed","supplier":tag,"supplier_id":"vendor"});
    tags.apply_from_body("endpoint", "e", &body, &ApplyOpts::default())
        .unwrap();
    assert_eq!(
        tags.get("endpoint", "e").unwrap()["supplier_email"],
        "hidden@example.org"
    );
    let changed = json!({"supplier_id":"other"});
    tags.apply_from_body("endpoint", "e", &changed, &ApplyOpts::default())
        .unwrap();
    assert!(tags.get("endpoint", "e").unwrap()["supplier_email"].is_null());
}

#[test]
fn concurrent_supplier_updates_keep_distinct_tags() {
    let settings = Arc::new(crate::settings::MemorySettingsKv::new());
    let tags = SupplierTagStore::new(Some(settings), None, Arc::new(|| 1234));
    std::thread::scope(|threads| {
        let barrier = Arc::new(std::sync::Barrier::new(8));
        for id in 0..8 {
            let tags = &tags;
            let barrier = barrier.clone();
            threads.spawn(move || {
                let key = id.to_string();
                barrier.wait();
                tags.set(
                    "endpoint",
                    &key,
                    &json!({"supplier_id":format!("vendor-{id}")}),
                )
                .unwrap();
                tags.rename("endpoint", &key, &format!("next-{id}"))
                    .unwrap();
            });
        }
    });
    assert_eq!(tags.map_for("endpoint").len(), 8);
}

impl SupplierTagStore {
    pub fn new(
        settings: Option<Arc<dyn SettingsKv>>,
        on_change: Option<Arc<dyn Fn() + Send + Sync>>,
        now: Clock,
    ) -> Self {
        Self {
            settings,
            memory: Mutex::new(Map::new()),
            on_change,
            now,
        }
    }

    fn now(&self) -> i64 {
        (self.now)()
    }

    fn read_all(&self) -> Map<String, Value> {
        match &self.settings {
            Some(s) => plain_object(s.get(AFO_SUPPLIER_TAGS_KEY)),
            None => self.memory.lock().clone(),
        }
    }

    /// Serialize the snapshot read through publication to the ordered settings writer.
    fn update(&self, edit: impl FnOnce(&mut Map<String, Value>) -> Option<Value>) -> Option<Value> {
        let mut rows = self.memory.lock();
        if let Some(s) = &self.settings {
            *rows = plain_object(s.get(AFO_SUPPLIER_TAGS_KEY));
        }
        let result = edit(&mut rows)?;
        if let Some(s) = &self.settings {
            s.set(AFO_SUPPLIER_TAGS_KEY, &Value::Object(rows.clone()));
        }
        drop(rows);
        if let Some(cb) = &self.on_change {
            cb();
        }
        Some(result)
    }

    /// `get(kind, id)`.
    pub fn get(&self, kind: &str, id: &str) -> Option<Value> {
        let key = resource_tag_key(kind, id)?;
        sanitize_stored_tag(self.read_all().get(&key), self.now())
    }

    /// `set(kind, id, tag)`.
    pub fn set(&self, kind: &str, id: &str, tag: &Value) -> Option<Value> {
        self.set_from_body(kind, id, tag, tag)
    }

    /// Parsed tags use null for both absent and explicitly cleared email. Consult the original
    /// body and merge against the latest tag under the same lock as publication.
    pub fn set_from_body(&self, kind: &str, id: &str, tag: &Value, body: &Value) -> Option<Value> {
        let has_email = body.get("supplier_email").is_some()
            || body["supplier"].get("supplier_email").is_some()
            || body["supplier"].get("email").is_some()
            || body.get("email").is_some();
        let key = resource_tag_key(kind, id)?;
        let mut merged = Map::new();
        if let Value::Object(t) = tag {
            for (k, v) in t {
                merged.insert(k.clone(), v.clone());
            }
        }
        merged.insert("updated_at".into(), Value::from(now_iso(&self.now)));
        let Some(mut normalized) = sanitize_stored_tag(Some(&Value::Object(merged)), self.now())
        else {
            return self.remove(kind, id);
        };
        self.update(|store| {
            if !has_email
                && let Some(previous) = sanitize_stored_tag(store.get(&key), self.now())
                && previous["supplier_id"] == normalized["supplier_id"]
            {
                normalized["supplier_email"] = previous["supplier_email"].clone();
            }
            store.insert(key, normalized.clone());
            Some(normalized)
        })
    }

    /// `remove(kind, id)` (always `null`).
    pub fn remove(&self, kind: &str, id: &str) -> Option<Value> {
        let key = resource_tag_key(kind, id)?;
        self.update(|store| store.shift_remove(&key));
        None
    }

    /// `rename(kind, oldId, newId)`.
    pub fn rename(&self, kind: &str, old_id: &str, new_id: &str) -> Option<Value> {
        let old_key = resource_tag_key(kind, old_id)?;
        let new_key = resource_tag_key(kind, new_id)?;
        if old_key == new_key {
            return None;
        }
        self.update(|store| {
            let existing = sanitize_stored_tag(store.get(&old_key), self.now())?;
            store.shift_remove(&old_key);
            let mut moved = match existing {
                Value::Object(m) => m,
                _ => Map::new(),
            };
            moved.insert("updated_at".into(), Value::from(now_iso(&self.now)));
            let moved = Value::Object(moved);
            store.insert(new_key, moved.clone());
            Some(moved)
        })
    }

    /// `mapFor(kind)` → `[id, tag]` in stored order.
    pub fn map_for(&self, kind: &str) -> Vec<(String, Value)> {
        let prefix = format!("{}:", trim(kind).to_lowercase());
        let now = self.now();
        self.read_all()
            .iter()
            .filter_map(|(k, raw)| {
                let id = k.strip_prefix(&prefix)?;
                sanitize_stored_tag(Some(raw), now).map(|t| (id.to_owned(), t))
            })
            .collect()
    }

    /// `applyFromBody(kind, id, body, opts)`.
    pub fn apply_from_body(
        &self,
        kind: &str,
        id: &str,
        body: &Value,
        opts: &ApplyOpts<'_>,
    ) -> Result<Option<Value>, StoreFault> {
        let default_source = opts
            .default_source
            .filter(|s| !s.is_empty())
            .unwrap_or(if opts.afo_mode { "afo" } else { "manual" });
        let (present, clear, tag) =
            parse_supplier_tag_input(body, opts.fallback_owner, default_source, self.now())?;
        if present {
            if clear {
                return Ok(self.remove(kind, id));
            }
            return Ok(tag.and_then(|t| self.set_from_body(kind, id, &t, body)));
        }
        if let Some(existing) = self.get(kind, id) {
            return Ok(Some(existing));
        }
        let fallback = cs(opts.fallback_owner.map(Value::from).as_ref(), 128);
        if let (true, Some(f)) = (opts.afo_mode, fallback) {
            let source = opts
                .default_source
                .filter(|s| !s.is_empty())
                .unwrap_or("afo");
            return Ok(self.set(
                kind,
                id,
                &json!({
                    "supplier_id": f,
                    "supplier_name": null,
                    "supplier_email": null,
                    "supplier_tier": null,
                    "external_source": source,
                }),
            ));
        }
        Ok(None)
    }
}

/// [`SupplierTagStore`] restricted to Gemini environments, for vm2-gemini-admin's panel
/// (`SupplierTags`): the same store object, so `afo_supplier_tags` has one writer.
pub struct GeminiSupplierTags {
    pub tags: Arc<SupplierTagStore>,
    pub afo: Option<Arc<AfoBackendModeStore>>,
}

impl GeminiSupplierTags {
    pub fn new(tags: Arc<SupplierTagStore>) -> Self {
        Self { tags, afo: None }
    }

    pub fn with_afo(tags: Arc<SupplierTagStore>, afo: Arc<AfoBackendModeStore>) -> Self {
        Self {
            tags,
            afo: Some(afo),
        }
    }
}

impl vm2_gemini_admin::collab::SupplierTags for GeminiSupplierTags {
    fn get(&self, env_id: &str) -> Option<Value> {
        self.tags.get("gemini", env_id)
    }
    fn map(&self) -> std::collections::HashMap<String, Value> {
        self.tags.map_for("gemini").into_iter().collect()
    }
    fn set(&self, env_id: &str, tag: Option<&Value>) -> Option<Value> {
        match tag {
            Some(t) => self.tags.set("gemini", env_id, t),
            None => self.tags.remove("gemini", env_id),
        }
    }
    fn external_mode(&self) -> bool {
        self.afo
            .as_ref()
            .and_then(|a| a.get_config().get("enabled").and_then(Value::as_bool))
            .unwrap_or(false)
    }
    fn allow_platform_proxy_fallback(&self) -> bool {
        self.afo
            .as_ref()
            .filter(|_| self.external_mode())
            .and_then(|a| {
                a.get_config()
                    .get("allow_platform_proxy_fallback")
                    .and_then(Value::as_bool)
            })
            .unwrap_or(true)
    }
    fn allow_external_owner_ids(&self) -> bool {
        self.afo
            .as_ref()
            .filter(|_| self.external_mode())
            .and_then(|a| {
                a.get_config()
                    .get("allow_external_owner_ids")
                    .and_then(Value::as_bool)
            })
            .unwrap_or(false)
    }
    fn apply_from_body(
        &self,
        env_id: &str,
        body: &Value,
        fallback_owner: Option<&str>,
        default_source: &str,
    ) -> Result<Option<Value>, vm2_gemini_admin::supplier::TagError> {
        // Gemini panel: `afoMode: false`, explicit default source.
        let (present, clear, tag) = vm2_gemini_admin::supplier::parse_tag_input(
            body,
            fallback_owner,
            default_source,
            (self.tags.now)(),
        )?;
        if present {
            if clear {
                self.tags.remove("gemini", env_id);
                return Ok(None);
            }
            return Ok(tag.and_then(|t| self.tags.set_from_body("gemini", env_id, &t, body)));
        }
        Ok(self.tags.get("gemini", env_id))
    }
}

#[cfg(test)]
mod extension_tests {
    use super::*;
    use vm2_gemini_admin::collab::SupplierTags;
    #[test]
    fn gemini_supplier_defaults_and_live_mode_flags() {
        let tags = Arc::new(SupplierTagStore::new(None, None, Arc::new(|| 1)));
        let base = GeminiSupplierTags::new(tags.clone());
        assert!(!base.external_mode() && !base.allow_external_owner_ids());
        assert!(base.allow_platform_proxy_fallback());
        assert_eq!(base.default_schedule_level_for(&json!({})), None);
        let mode = Arc::new(AfoBackendModeStore::new(
            None,
            Arc::new(|name| match name {
                "VM2API_BACKEND_MODE" => Some("afo".into()),
                "VM2API_AFO_ALLOW_PLATFORM_PROXY_FALLBACK" => Some("false".into()),
                "VM2API_AFO_ALLOW_EXTERNAL_OWNER_IDS" | "VM2API_AFO_GEMINI_MOCK" => {
                    Some("true".into())
                }
                _ => None,
            }),
            Arc::new(|| 1),
        ));
        let live = GeminiSupplierTags::with_afo(tags.clone(), mode.clone());
        assert!(live.external_mode() && live.allow_external_owner_ids());
        assert!(!live.allow_platform_proxy_fallback());
        assert_eq!(mode.get_config()["gemini_mock"], true);
        tags.set("endpoint", "e1", &json!({"supplier_id":"s1"}));
        assert_eq!(tags.get("endpoint", "e1").unwrap()["supplier_id"], "s1");
    }
}
