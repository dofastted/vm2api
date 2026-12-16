//! `lastGoodInventory` (routes.mjs:3372, :4437, :6909-6925): the last inventory each owner /
//! supplier filter was shown, so a slow or restarting host does not blank a list the panel
//! already shows. Only the transient host errors qualify, for at most a minute; anything else
//! (denied socket, incompatible host) is shown at once.

use crate::answer::{PanelAnswer, ok};
use crate::error::{FAILURE_MESSAGE, PanelError};
use crate::gemini_host::host_tables::host_error;
use crate::request::query_param;
use parking_lot::Mutex;
use serde_json::{Map, Value};
use std::collections::HashMap;

pub const STALE_INVENTORY_TTL_MS: i64 = 60_000;

/// `TRANSIENT_HOST_ERRORS`.
pub const TRANSIENT_HOST_ERRORS: [&str; 3] = [
    "gemini_host_timeout",
    "gemini_host_socket_refused",
    "gemini_host_socket_missing",
];

/// `normalizeOwnerId(id)` (admin/resource-owner.mjs:79): `String(id || '').trim() || null`.
pub fn normalize_owner_id(id: Option<&str>) -> Option<String> {
    let s = vm2_catalog::gemini_policy::js::trim(id.unwrap_or(""));
    (!s.is_empty()).then(|| s.to_owned())
}

/// `inventoryKeyOf(req)`: `<owner>` or `<owner>|s:<supplier>`. A blank-after-trim owner keeps
/// Node's `String(null)` = `"null"`.
pub fn inventory_key_of(raw_url: &str) -> String {
    let owner = query_param(raw_url, "owner_user_id");
    let supplier = query_param(raw_url, "supplier_id");
    let owner_part = match owner.as_deref() {
        Some(raw) if !raw.is_empty() => {
            normalize_owner_id(Some(raw)).unwrap_or_else(|| "null".to_owned())
        }
        _ => String::new(),
    };
    let supplier_part = match supplier.as_deref() {
        Some(raw) if !raw.is_empty() => vm2_catalog::gemini_policy::js::trim(raw).to_owned(),
        _ => String::new(),
    };
    if supplier_part.is_empty() {
        owner_part
    } else {
        format!("{owner_part}|s:{supplier_part}")
    }
}

#[derive(Default)]
pub struct LastGoodInventory {
    map: Mutex<HashMap<String, (i64, Value)>>,
}

impl LastGoodInventory {
    pub fn new() -> Self {
        Self::default()
    }

    /// `lastGoodInventory.set(inventoryKeyOf(req), { at: now(), inventory })`.
    pub fn remember(&self, key: String, at: i64, inventory: Value) {
        self.map.lock().insert(key, (at, inventory));
    }

    pub fn get(&self, key: &str) -> Option<(i64, Value)> {
        self.map.lock().get(key).cloned()
    }

    pub fn len(&self) -> usize {
        self.map.lock().len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// The `GET /api/panel/gemini` branch of the catch block: the remembered inventory marked
    /// stale, or the empty "host unavailable" inventory.
    pub fn failure_answer(&self, key: &str, error: &PanelError, now: i64) -> PanelAnswer {
        let code = error.host_code();
        let message = host_error(code).map(|(_, m)| m);
        if let Some((at, inventory)) = self.get(key)
            && TRANSIENT_HOST_ERRORS.contains(&code)
            && now - at < STALE_INVENTORY_TTL_MS
        {
            let mut m = match inventory {
                Value::Object(m) => m,
                _ => Map::new(),
            };
            m.insert("stale".into(), Value::Bool(true));
            m.insert("stale_age_ms".into(), Value::from((now - at).max(0)));
            m.insert("host_error".into(), Value::from(code));
            m.insert("host_message".into(), Value::from(message.unwrap_or("")));
            return ok(Value::Object(m));
        }
        let mut m = Map::new();
        m.insert("available".into(), Value::Bool(false));
        m.insert("host_error".into(), Value::from(code));
        m.insert(
            "host_message".into(),
            Value::from(message.unwrap_or(FAILURE_MESSAGE)),
        );
        m.insert("environments".into(), Value::Array(Vec::new()));
        ok(Value::Object(m))
    }
}
