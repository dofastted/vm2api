//! `hasCredentialPresence(claude)` (vm2-oauth `monitor.rs`), the credential presence check the 238
//! node gate reads. Pure over the slot record's `claude` block.

use serde_json::Value;

fn truthy(v: Option<&Value>) -> bool {
    match v {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_f64().is_some_and(|f| f != 0.0 && !f.is_nan()),
        Some(Value::String(s)) => !s.is_empty(),
        Some(Value::Array(_)) | Some(Value::Object(_)) => true,
    }
}

/// `a || b || …`: the first truthy value, else the last one.
fn or<'a>(values: &[Option<&'a Value>]) -> Option<&'a Value> {
    let mut last = None;
    for v in values {
        if truthy(*v) {
            return *v;
        }
        last = *v;
    }
    last
}

fn get<'a>(obj: Option<&'a Value>, key: &str) -> Option<&'a Value> {
    match obj {
        Some(Value::Object(m)) => m.get(key),
        _ => None,
    }
}

fn has_refresh_presence(claude: Option<&Value>) -> bool {
    truthy(or(&[
        get(claude, "has_refresh"),
        get(claude, "refresh_token"),
        get(claude, "refreshToken"),
    ]))
}

fn has_access_presence(claude: Option<&Value>) -> bool {
    truthy(or(&[
        get(claude, "has_access"),
        get(claude, "has_api_key"),
        get(claude, "access_token"),
        get(claude, "accessToken"),
        get(claude, "api_key"),
        get(claude, "apiKey"),
    ]))
}

/// `hasCredentialPresence(claude)`.
pub fn has_credential_presence(claude: Option<&Value>) -> bool {
    has_access_presence(claude) || has_refresh_presence(claude)
}
