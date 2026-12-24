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
/// At most this many owner / supplier filters keep a last-good inventory (oldest dropped first).
pub const LAST_GOOD_MAX_ENTRIES: usize = 64;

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

    /// `lastGoodInventory.set(inventoryKeyOf(req), { at: now(), inventory })`. Entries that can no
    /// longer be served (older than [`STALE_INVENTORY_TTL_MS`]) are dropped, and the map keeps at
    /// most [`LAST_GOOD_MAX_ENTRIES`] filters, so arbitrary owner / supplier queries cannot grow it.
    pub fn remember(&self, key: String, at: i64, inventory: Value) {
        let mut map = self.map.lock();
        map.retain(|_, (t, _)| at - *t < STALE_INVENTORY_TTL_MS);
        map.insert(key, (at, inventory));
        while map.len() > LAST_GOOD_MAX_ENTRIES {
            let Some(oldest) = map
                .iter()
                .min_by_key(|(_, (t, _))| *t)
                .map(|(k, _)| k.clone())
            else {
                break;
            };
            map.remove(&oldest);
        }
    }

    pub fn get(&self, key: &str) -> Option<(i64, Value)> {
        self.map.lock().get(key).cloned()
    }

    /// A timeout immediately after a successful delete or disable must not resurrect a
    /// credential in any filter. Keep the original expiry of the other rows.
    pub(crate) fn revoke(&self, id: &str, deleted: bool) {
        for (_, inventory) in self.map.lock().values_mut() {
            let Some(rows) = inventory
                .get_mut("environments")
                .and_then(Value::as_array_mut)
            else {
                continue;
            };
            if deleted {
                rows.retain(|row| row["id"] != id);
            } else if let Some(row) = rows.iter_mut().find(|row| row["id"] == id) {
                row["status"] = "disabled".into();
                row["auth_state"] = "disabled".into();
                row["operator_disabled"] = true.into();
                row["runtime_ready"] = false.into();
                row["schedulable"] = false.into();
                row["schedule_state"] = "off".into();
                row["availability_state"] = "unavailable".into();
            }
        }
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

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn timeout_after_revocation_keeps_other_rows_and_original_age() {
        let lg = LastGoodInventory::new();
        let timeout = PanelError::host("gemini_host_timeout", 504);
        let data = json!({"available":true,"environments":[{"id":"a"},{"id":"b"},{"id":"c"}]});
        for key in ["", "owner"] {
            lg.remember(key.into(), 10, data.clone());
        }
        lg.revoke("a", true);
        lg.revoke("b", false);
        for key in ["", "owner"] {
            let body = lg.failure_answer(key, &timeout, 100).body.unwrap();
            let rows = &body["data"]["environments"];
            assert_eq!(rows[0]["auth_state"], "disabled");
            assert_eq!(rows[0]["schedulable"], false);
            assert_eq!(rows[1], json!({"id":"c"}));
            assert_eq!(body["data"]["stale_age_ms"], 90);
        }
    }

    /// Round 25 P1-3: the last-good map stays bounded under arbitrary filters and drops entries
    /// that can no longer be served.
    #[test]
    fn r25_p1_3_last_good_is_bounded_and_sweeps_expired_filters() {
        let lg = LastGoodInventory::new();
        for i in 0..1_000 {
            lg.remember(format!("owner-{i}"), 1_000 + i, json!({ "i": i }));
        }
        assert_eq!(lg.len(), LAST_GOOD_MAX_ENTRIES);
        assert!(lg.get("owner-999").is_some(), "newest kept");
        assert!(lg.get("owner-0").is_none(), "oldest evicted");
        // A minute later every earlier filter is past its TTL and goes on the next insert.
        lg.remember(
            "fresh".into(),
            1_000 + 999 + STALE_INVENTORY_TTL_MS,
            json!({}),
        );
        assert_eq!(lg.len(), 1);
        assert!(lg.get("fresh").is_some());
    }
}
