//! `metadata.user_id` parsing: the lenient `parseUserId` (identity-rewrite.mjs:761) the session check uses,
//! and the strict `parseStrictOfficialUserId` (official-cc-verifier.mjs:368) behind `isValidOfficialUserId`.

use crate::js;
use crate::patterns::{
    HEX64_LOWER, LENIENT_LEGACY_USER_ID, STRICT_LEGACY_USER_ID, UUID_ANY_LOWER, UUIDV4_LOWER,
};
use serde_json::Value;

/// `parseUserId(raw)` result. Fields keep the JS values (`raw.session_id || raw.sessionId || ''`), which
/// for the object form can be any truthy JSON value.
#[derive(Clone, Debug, PartialEq)]
pub struct LenientUserId {
    pub device_id: Value,
    pub account_uuid: Value,
    pub session_id: Value,
    pub parent_session_id: Value,
    pub root_session_id: Value,
}

fn empty() -> Value {
    Value::String(String::new())
}

/// `a || b || ''`.
fn first_truthy(obj: &Value, keys: &[&str]) -> Value {
    keys.iter()
        .map(|k| js::prop(Some(obj), k))
        .find(|v| js::truthy(*v))
        .flatten()
        .cloned()
        .unwrap_or_else(empty)
}

fn lenient_from_object(raw: &Value) -> LenientUserId {
    LenientUserId {
        device_id: first_truthy(raw, &["device_id", "deviceId"]),
        account_uuid: first_truthy(raw, &["account_uuid", "accountUuid"]),
        session_id: first_truthy(raw, &["session_id", "sessionId"]),
        parent_session_id: first_truthy(raw, &["parent_session_id", "parentSessionId"]),
        root_session_id: first_truthy(raw, &["root_session_id", "rootSessionId"]),
    }
}

/// `parseUserId(raw)`; `None` is JS `null`.
pub fn parse_user_id(raw: Option<&Value>) -> Option<LenientUserId> {
    if !js::truthy(raw) {
        return None;
    }
    let raw = raw?;
    if matches!(raw, Value::Object(_) | Value::Array(_)) {
        return Some(lenient_from_object(raw));
    }
    let s = js::to_string(Some(raw));
    if let Ok(parsed @ (Value::Object(_) | Value::Array(_))) = serde_json::from_str::<Value>(&s) {
        return Some(lenient_from_object(&parsed));
    }
    let caps = LENIENT_LEGACY_USER_ID.captures(&s)?;
    let text = |i: usize| Value::String(caps.get(i).map_or("", |m| m.as_str()).to_string());
    Some(LenientUserId {
        device_id: text(1),
        account_uuid: text(2),
        session_id: text(3),
        parent_session_id: empty(),
        root_session_id: empty(),
    })
}

const USER_ID_MAX_BYTES: usize = 512;
const ALL_ZERO_UUID: &str = "00000000-0000-0000-0000-000000000000";

fn is_all_zero_hex64(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| b == b'0')
}

fn is_non_zero_uuid(s: &str) -> bool {
    UUID_ANY_LOWER.is_match(s) && s != ALL_ZERO_UUID
}

fn strict_object_ok(obj: &Value) -> bool {
    let Value::Object(map) = obj else {
        return false;
    };
    let device_id = js::as_str(map.get("device_id")).unwrap_or("");
    let session_id = js::as_str(map.get("session_id")).unwrap_or("");
    let account_uuid = match map.get("account_uuid") {
        None => Some(""),
        Some(Value::String(s)) => Some(s.as_str()),
        Some(_) => None,
    };
    if !HEX64_LOWER.is_match(device_id) || is_all_zero_hex64(device_id) {
        return false;
    }
    if !UUIDV4_LOWER.is_match(session_id) {
        return false;
    }
    let Some(account_uuid) = account_uuid else {
        return false;
    };
    if !account_uuid.is_empty() && !is_non_zero_uuid(account_uuid) {
        return false;
    }
    ["parent_session_id", "root_session_id"]
        .iter()
        .all(|key| match map.get(*key) {
            Some(Value::String(s)) => s.is_empty() || is_non_zero_uuid(s),
            _ => true,
        })
}

/// `isValidStrictOfficialUserId(raw)` (`parseStrictOfficialUserId(raw) !== null`).
pub fn is_valid_strict_official_user_id(raw: Option<&Value>) -> bool {
    match raw {
        None | Some(Value::Null) => false,
        Some(v @ (Value::Object(_) | Value::Array(_))) => {
            js::json_stringify_len(v) <= USER_ID_MAX_BYTES && strict_object_ok(v)
        }
        Some(Value::String(raw)) => {
            let s = js::trim(raw);
            if s.is_empty() || s.len() > USER_ID_MAX_BYTES {
                return false;
            }
            if s.starts_with('{') {
                return serde_json::from_str::<Value>(s).is_ok_and(|v| strict_object_ok(&v));
            }
            let Some(caps) = STRICT_LEGACY_USER_ID.captures(s) else {
                return false;
            };
            let device_id = caps.get(1).map_or("", |m| m.as_str());
            let account_uuid = caps.get(2).map_or("", |m| m.as_str());
            let session_id = caps.get(3).map_or("", |m| m.as_str());
            !is_all_zero_hex64(device_id)
                && (account_uuid.is_empty() || is_non_zero_uuid(account_uuid))
                && UUIDV4_LOWER.is_match(session_id)
        }
        Some(_) => false,
    }
}
