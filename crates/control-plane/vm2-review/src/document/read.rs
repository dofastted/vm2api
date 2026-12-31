use vm2_jscompat::json::{self, Object, Value};
use vm2_jscompat::string::{JsString, eq_str, starts_with, w};

use crate::node_consts::policy_document::DOCUMENT_KIND;

const PREFIX: &str = "{\"policy_document\":";

fn string_array(v: Option<&Value>) -> bool {
    matches!(v, Some(Value::Array(items)) if items.iter().all(|t| matches!(t, Value::String(_))))
}

pub fn read_policy_document(value: &[u16]) -> Option<Object> {
    if !starts_with(value, &w(PREFIX)) {
        return None;
    }
    let Ok(Value::Object(mut doc)) = json::parse_units(value) else {
        return None;
    };
    if !doc
        .get("policy_document")
        .and_then(Value::as_str)
        .is_some_and(|k| eq_str(k, DOCUMENT_KIND))
    {
        return None;
    }
    if !matches!(doc.get("current_user_request"), Some(Value::String(_))) {
        return None;
    }
    for key in ["client_instructions", "prior_user_requests"] {
        if !string_array(doc.get(key)) {
            return None;
        }
    }
    for key in ["adopted_reference", "assistant_context"] {
        if !matches!(
            doc.get(key),
            None | Some(Value::Null) | Some(Value::String(_))
        ) {
            return None;
        }
    }
    if !matches!(doc.get("tool_evidence"), None | Some(Value::Null))
        && !string_array(doc.get("tool_evidence"))
    {
        return None;
    }
    if !doc.get("adopted_reference").is_some_and(Value::truthy) {
        doc.set("adopted_reference", Value::String(Vec::new()));
    }
    Some(doc)
}

pub(crate) fn str_field<'a>(doc: &'a Object, key: &str) -> &'a [u16] {
    doc.get(key).and_then(Value::as_str).unwrap_or(&[])
}

pub(crate) fn list_field(doc: &Object, key: &str) -> Vec<JsString> {
    match doc.get(key) {
        Some(Value::Array(items)) => items
            .iter()
            .filter_map(|v| v.as_str().map(<[u16]>::to_vec))
            .collect(),
        _ => Vec::new(),
    }
}

pub fn map_policy_document(
    doc: &Object,
    mut transform: impl FnMut(&[u16]) -> JsString,
) -> JsString {
    let mut out = Object::new();
    for (key, value) in doc.iter() {
        let k = key.as_slice();
        let mapped = if eq_str(k, "client_instructions") || eq_str(k, "prior_user_requests") {
            Some(Value::Array(
                list_field(doc, &vm2_jscompat::string::lossy(k))
                    .iter()
                    .map(|t| Value::String(transform(t)))
                    .collect(),
            ))
        } else if eq_str(k, "current_user_request") {
            Some(Value::String(transform(str_field(
                doc,
                "current_user_request",
            ))))
        } else if eq_str(k, "adopted_reference") {
            let adopted = match value {
                v if v.truthy() => v.as_str().unwrap_or(&[]).to_vec(),
                _ => Vec::new(),
            };
            Some(Value::String(transform(&adopted)))
        } else if eq_str(k, "assistant_context") {
            match value {
                Value::String(ctx) => Some(Value::String(transform(ctx))),
                _ => None,
            }
        } else if eq_str(k, "tool_evidence") && value.truthy() {
            Some(Value::Array(
                list_field(doc, "tool_evidence")
                    .iter()
                    .map(|t| Value::String(transform(t)))
                    .collect(),
            ))
        } else {
            None
        };
        out.set_units(key.clone(), mapped.unwrap_or_else(|| value.clone()));
    }
    for (key, required) in [
        ("client_instructions", true),
        ("prior_user_requests", true),
        ("current_user_request", true),
        ("adopted_reference", true),
    ] {
        if required && !doc.has(key) {
            let v = match key {
                "current_user_request" | "adopted_reference" => Value::String(transform(&[])),
                _ => Value::Array(Vec::new()),
            };
            out.set(key, v);
        }
    }
    json::stringify(&Value::Object(out))
}
