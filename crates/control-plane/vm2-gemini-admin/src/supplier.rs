//! Supplier tags for Gemini environments (afo/supplier-tags.mjs `SupplierTagStore`, kind
//! `gemini`): settings key `afo_supplier_tags`, entries `gemini:<envId>`.

use crate::jsv::{iso, slice16, to_js_string, trim};
use crate::prefs::SettingsKv;
use parking_lot::Mutex;
use serde_json::{Map, Value};
use std::sync::Arc;

pub const AFO_SUPPLIER_TAGS_KEY: &str = "afo_supplier_tags";

/// Default schedule level for newly created/tagged AFO supplier-owned Gemini accounts
/// (`legacy/node/src/lib/afo/supplier-priority.mjs`).
pub const SUPPLIER_DEFAULT_SCHEDULE_LEVEL: i64 = 10;

/// Whether `tag` is an AFO supplier tag whose `supplier_id` matches the environment's owner.
pub fn is_supplier_owned_tag(tag: Option<&Value>, owner_user_id: Option<&str>) -> bool {
    let Some(t) = tag else {
        return false;
    };
    let source = t
        .get("external_source")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("");
    let supplier_id = t
        .get("supplier_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("");
    let owner = owner_user_id.map(str::trim).unwrap_or("");
    source == "afo" && !supplier_id.is_empty() && !owner.is_empty() && supplier_id == owner
}

/// Port of `applySupplierDefaultScheduleLevel` (`legacy/node/src/lib/afo/supplier-priority.mjs`):
/// writes `schedule_level: 10` once when an environment first becomes a supplier-owned AFO account
/// and neither the incoming request nor existing prefs already specify a manual `schedule_level`.
pub fn apply_supplier_default_schedule_level(
    slot_prefs: &crate::prefs::SlotPrefs,
    env_id: &str,
    previous_tag: Option<&Value>,
    previous_owner: Option<&str>,
    next_tag: Option<&Value>,
    next_owner: Option<&str>,
    body: Option<&Value>,
) -> bool {
    if env_id.is_empty() {
        return false;
    }
    if body
        .and_then(Value::as_object)
        .is_some_and(|m| m.contains_key("schedule_level"))
    {
        return false;
    }
    if !is_supplier_owned_tag(next_tag, next_owner) {
        return false;
    }
    if is_supplier_owned_tag(previous_tag, previous_owner) {
        return false;
    }
    let existing = slot_prefs.get(env_id);
    if existing.get("schedule_level").is_some_and(|v| !v.is_null()) {
        return false;
    }
    let mut patch = Map::new();
    patch.insert(
        "schedule_level".into(),
        Value::from(SUPPLIER_DEFAULT_SCHEDULE_LEVEL),
    );
    slot_prefs.patch(env_id, &patch).is_ok()
}

type Clock = Arc<dyn Fn() -> i64 + Send + Sync>;

/// `cleanStr` returned `undefined`: the value is neither a string nor a number.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NotText;

/// supplier-tags.mjs `cleanStr(value, maxLen)`: `Ok(None)` = null/empty, `Err(NotText)` = not
/// a string or number (`undefined` in Node).
pub fn clean_str(v: Option<&Value>, max: usize) -> Result<Option<String>, NotText> {
    let s = match v {
        None | Some(Value::Null) => return Ok(None),
        Some(Value::String(s)) => s.clone(),
        Some(n @ Value::Number(_)) => to_js_string(n),
        Some(_) => return Err(NotText),
    };
    let stripped: String = s
        .chars()
        .filter(|c| !matches!(*c as u32, 0..=0x1f | 0x7f))
        .collect();
    let t = trim(&stripped);
    Ok((!t.is_empty()).then(|| slice16(t, max)))
}

fn cs(v: Option<&Value>, max: usize) -> Option<String> {
    clean_str(v, max).ok().flatten()
}

/// `a ?? b` over optional JSON values.
fn nn<'v>(a: Option<&'v Value>, b: Option<&'v Value>) -> Option<&'v Value> {
    crate::jsv::coalesce(a, b)
}

/// `sanitizeStoredTag(raw)`.
pub fn sanitize_stored_tag(raw: Option<&Value>, now_ms: i64) -> Option<Value> {
    let r = crate::jsv::object(raw)?;
    let id = cs(nn(r.get("supplier_id"), r.get("id")), 128)?;
    let opt = |s: Option<String>| s.map_or(Value::Null, Value::from);
    let mut m = Map::new();
    m.insert("supplier_id".into(), Value::from(id));
    m.insert(
        "supplier_name".into(),
        opt(cs(nn(r.get("supplier_name"), r.get("name")), 120)),
    );
    m.insert(
        "supplier_email".into(),
        opt(cs(nn(r.get("supplier_email"), r.get("email")), 254)),
    );
    m.insert(
        "supplier_tier".into(),
        opt(cs(nn(r.get("supplier_tier"), r.get("tier")), 64)),
    );
    m.insert(
        "external_source".into(),
        Value::from(
            cs(nn(r.get("external_source"), r.get("source")), 64)
                .unwrap_or_else(|| "manual".into()),
        ),
    );
    m.insert(
        "updated_at".into(),
        Value::from(
            cs(r.get("updated_at"), 64).unwrap_or_else(|| iso(now_ms as f64).unwrap_or_default()),
        ),
    );
    Some(Value::Object(m))
}

/// `attachSupplierFields({}, tag)`.
pub fn supplier_fields(tag: Option<&Value>, now_ms: i64) -> Map<String, Value> {
    let normalized = sanitize_stored_tag(tag, now_ms);
    let get = |k: &str| {
        normalized
            .as_ref()
            .and_then(|n| n.get(k))
            .cloned()
            .unwrap_or(Value::Null)
    };
    let mut m = Map::new();
    m.insert("supplier".into(), normalized.clone().unwrap_or(Value::Null));
    m.insert("supplier_id".into(), get("supplier_id"));
    m.insert("supplier_name".into(), get("supplier_name"));
    m
}

/// A thrown `parseSupplierTagInput` error (`status`, `code`, `message`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TagError {
    pub status: u16,
    pub code: &'static str,
    pub message: &'static str,
}

fn tag_error(message: &'static str) -> TagError {
    TagError {
        status: 400,
        code: "invalid_supplier_tag",
        message,
    }
}

/// `parseSupplierTagInput(body, { fallbackOwnerId, defaultSource })` -> (present, clear, tag).
pub fn parse_tag_input(
    body: &Value,
    fallback_owner: Option<&str>,
    default_source: &str,
    now_ms: i64,
) -> Result<(bool, bool, Option<Value>), TagError> {
    let Value::Object(b) = body else {
        return Ok((false, false, None));
    };
    let has_nested = b.contains_key("supplier");
    let has_flat = [
        "supplier_id",
        "supplier_name",
        "supplier_email",
        "supplier_tier",
        "external_source",
    ]
    .iter()
    .any(|k| b.contains_key(*k));
    if !has_nested && !has_flat {
        return Ok((false, false, None));
    }
    if has_nested && b.get("supplier") == Some(&Value::Null) && !has_flat {
        return Ok((true, true, None));
    }
    let nested = match b.get("supplier") {
        None | Some(Value::Null) => None,
        Some(Value::Object(m)) => Some(m),
        Some(_) => return Err(tag_error("supplier must be an object or null")),
    };
    let pick = |a: &str, b2: &str, flat: &str| {
        let nv = nested.and_then(|n| nn(n.get(a), n.get(b2)));
        nn(nv, b.get(flat))
    };
    let id = clean_str(pick("supplier_id", "id", "supplier_id"), 128);
    let name = clean_str(pick("supplier_name", "name", "supplier_name"), 120);
    let email = clean_str(pick("supplier_email", "email", "supplier_email"), 254);
    let tier = clean_str(pick("supplier_tier", "tier", "supplier_tier"), 64);
    let source = clean_str(pick("external_source", "source", "external_source"), 64);
    let (Ok(id), Ok(name), Ok(email), Ok(tier), Ok(source)) = (id, name, email, tier, source)
    else {
        return Err(tag_error("supplier tag fields must be strings"));
    };
    if id.is_none() && name.is_none() && email.is_none() && tier.is_none() {
        return Ok((true, true, None));
    }
    let resolved = id.or_else(|| cs(fallback_owner.map(Value::from).as_ref(), 128));
    let Some(resolved) = resolved else {
        return Err(tag_error(
            "supplier_id is required when setting supplier metadata",
        ));
    };
    let opt = |s: Option<String>| s.map_or(Value::Null, Value::from);
    let mut m = Map::new();
    m.insert("supplier_id".into(), Value::from(resolved));
    m.insert("supplier_name".into(), opt(name));
    m.insert("supplier_email".into(), opt(email));
    m.insert("supplier_tier".into(), opt(tier));
    m.insert(
        "external_source".into(),
        Value::from(
            source
                .or_else(|| cs(Some(&Value::from(default_source)), 64))
                .unwrap_or_else(|| "manual".into()),
        ),
    );
    m.insert(
        "updated_at".into(),
        Value::from(iso(now_ms as f64).unwrap_or_default()),
    );
    Ok((true, false, Some(Value::Object(m))))
}

/// `SupplierTagStore` restricted to Gemini environments.
pub struct SupplierTagStore {
    settings: Option<Arc<dyn SettingsKv>>,
    memory: Mutex<Map<String, Value>>,
    now: Clock,
}

fn key(env_id: &str) -> Option<String> {
    let id = trim(env_id);
    (!id.is_empty()).then(|| format!("gemini:{id}"))
}

impl SupplierTagStore {
    pub fn new(settings: Option<Arc<dyn SettingsKv>>, now: Clock) -> Self {
        Self {
            settings,
            memory: Mutex::new(Map::new()),
            now,
        }
    }

    fn now(&self) -> i64 {
        (self.now)()
    }

    fn read_all(&self) -> Map<String, Value> {
        match &self.settings {
            Some(s) => match s.get(AFO_SUPPLIER_TAGS_KEY) {
                Some(Value::Object(m)) => m,
                _ => Map::new(),
            },
            None => self.memory.lock().clone(),
        }
    }

    fn write_all(&self, next: Map<String, Value>) {
        if let Some(s) = &self.settings {
            s.set(AFO_SUPPLIER_TAGS_KEY, &Value::Object(next.clone()));
        }
        *self.memory.lock() = next;
    }

    /// The raw stored map (keys `gemini:<id>` / `vm:<id>`).
    pub fn all(&self) -> Map<String, Value> {
        self.read_all()
    }

    /// `get('gemini', id)`.
    pub fn get(&self, env_id: &str) -> Option<Value> {
        let k = key(env_id)?;
        sanitize_stored_tag(self.read_all().get(&k), self.now())
    }

    /// `mapFor('gemini')`: every Gemini tag from one read (keyed by the trimmed env id).
    pub fn map(&self) -> std::collections::HashMap<String, Value> {
        let now = self.now();
        self.read_all()
            .iter()
            .filter_map(|(k, raw)| {
                let id = k.strip_prefix("gemini:")?;
                sanitize_stored_tag(Some(raw), now).map(|t| (id.to_owned(), t))
            })
            .collect()
    }

    /// `set('gemini', id, tag)`.
    pub fn set(&self, env_id: &str, tag: &Value) -> Option<Value> {
        let k = key(env_id)?;
        let mut merged = Map::new();
        crate::panel::spread_into(&mut merged, tag);
        merged.insert(
            "updated_at".into(),
            Value::from(iso(self.now() as f64).unwrap_or_default()),
        );
        let Some(normalized) = sanitize_stored_tag(Some(&Value::Object(merged)), self.now()) else {
            self.remove(env_id);
            return None;
        };
        let mut store = self.read_all();
        store.insert(k, normalized.clone());
        self.write_all(store);
        Some(normalized)
    }

    /// `remove('gemini', id)`.
    pub fn remove(&self, env_id: &str) {
        let Some(k) = key(env_id) else { return };
        let mut store = self.read_all();
        if store.shift_remove(&k).is_some() {
            self.write_all(store);
        }
    }

    /// `applyFromBody('gemini', id, body, { fallbackOwnerId, afoMode: false, defaultSource })`.
    pub fn apply_from_body(
        &self,
        env_id: &str,
        body: &Value,
        fallback_owner: Option<&str>,
        default_source: &str,
    ) -> Result<Option<Value>, TagError> {
        let (present, clear, tag) =
            parse_tag_input(body, fallback_owner, default_source, self.now())?;
        if present {
            if clear {
                self.remove(env_id);
                return Ok(None);
            }
            return Ok(tag.and_then(|t| self.set(env_id, &t)));
        }
        Ok(self.get(env_id))
    }
}

#[cfg(test)]
mod supplier_priority_tests {
    use super::*;
    use crate::prefs::SlotPrefs;
    use serde_json::json;

    #[test]
    fn supplier_default_schedule_level_sets_10_once_and_respects_manual_override() {
        let prefs = SlotPrefs::new(None, Arc::new(|| 1_750_000_000_000));
        let afo_tag = json!({ "supplier_id": "sup-1", "external_source": "afo" });

        // Platform account (owner != supplier_id): does not write default level.
        assert!(!apply_supplier_default_schedule_level(
            &prefs,
            "env-plat",
            None,
            None,
            Some(&afo_tag),
            None,
            Some(&json!({})),
        ));
        assert!(prefs.get("env-plat")["schedule_level"].is_null());

        // Supplier-owned AFO account: writes schedule_level = 10.
        assert!(apply_supplier_default_schedule_level(
            &prefs,
            "env-sup",
            None,
            None,
            Some(&afo_tag),
            Some("sup-1"),
            Some(&json!({})),
        ));
        assert_eq!(prefs.get("env-sup")["schedule_level"], json!(10));

        // Explicit schedule_level in request body wins (does not overwrite).
        assert!(!apply_supplier_default_schedule_level(
            &prefs,
            "env-explicit",
            None,
            None,
            Some(&afo_tag),
            Some("sup-1"),
            Some(&json!({ "schedule_level": 5 })),
        ));
        assert!(prefs.get("env-explicit")["schedule_level"].is_null());
    }
}
