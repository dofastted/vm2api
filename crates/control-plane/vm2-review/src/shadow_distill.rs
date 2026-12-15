//! protocol/shadow-distill-source.mjs `shadowDistillInputs` (:115): the distill scan input for
//! the source-aware (v2) lanes. Tool results answering a preceding assistant `tool_use` are
//! blanked unless the latest user text adopts or ambiguously points at returned instructions.
//! The Responses `input` list and `instructions` are not read (DIFFERENCES.md D1).

use vm2_jscompat::json::{Object, Value};
use vm2_jscompat::string::{JsString, eq_str, is_blank, join, trim, w};

use crate::document::{V2Options, policy_document_v2_object};
use crate::js::{arr_at, in_set, is};
use crate::node_consts::shadow_distill_source::{ADOPTION, AMBIGUOUS, CONTINUE};
use vm2_jscompat::regexp::Re;

const OUTPUT_TYPES: &[&str] = &["tool_result", "function_call_output", "tool_response"];

/// :22 `plainParts`.
fn plain_parts(value: Option<&Value>, out: &mut Vec<JsString>) {
    match value {
        Some(Value::String(s)) => {
            if !is_blank(s) {
                out.push(s.clone());
            }
        }
        Some(Value::Array(items)) => items.iter().for_each(|i| plain_parts(Some(i), out)),
        Some(v @ Value::Object(_)) => {
            if in_set(Some(v), "type", OUTPUT_TYPES)
                || is(Some(v), "type", "tool_use")
                || is(Some(v), "type", "function_call")
            {
                return;
            }
            if let Some(t) = v.get_str("text") {
                if !is_blank(t) {
                    out.push(t.to_vec());
                }
                return;
            }
            plain_parts(v.get("content"), out);
        }
        _ => {}
    }
}

fn parts_of(value: Option<&Value>) -> Vec<JsString> {
    let mut out = Vec::new();
    plain_parts(value, &mut out);
    out
}

/// :30 `userTexts` (messages only).
fn user_texts(envelope: &Value) -> Vec<JsString> {
    arr_at(Some(envelope), "messages")
        .iter()
        .filter(|m| is(Some(m), "role", "user"))
        .map(|m| join(&parts_of(m.get("content")), &w("\n")))
        .map(|t| trim(&t).to_vec())
        .filter(|t| !t.is_empty())
        .collect()
}

static PART_SPLIT: Re = Re::new(r"(?:[\r\n]|(?<=[.!?。！？]))+", "");

/// :47 `keepOriginal`.
fn keep_original(envelope: Option<&Value>) -> bool {
    let Some(env) = envelope.filter(|e| e.is_object_like()) else {
        return false;
    };
    let users = user_texts(env);
    let Some(latest) = users.last() else {
        return true;
    };
    let mut instructions = parts_of(env.get("system"));
    for item in arr_at(Some(env), "messages") {
        if is(Some(item), "role", "system") || is(Some(item), "role", "developer") {
            instructions.extend(parts_of(item.get("content")));
        }
    }
    if CONTINUE.test(latest)
        || users.iter().any(|text| {
            ADOPTION.test(text)
                || PART_SPLIT
                    .split_plain(text)
                    .iter()
                    .any(|part| AMBIGUOUS.test(trim(part)))
        })
    {
        return true;
    }
    if instructions.iter().any(|t| ADOPTION.test(t)) {
        return true;
    }
    // `JSON.parse(policyDocumentV2(env, env)).adopted_reference`: the parse reads back exactly the
    // document object, so read the field off the object (no serialize + re-parse of the document).
    policy_document_v2_object(Some(env), Some(env), V2Options::default())
        .get("adopted_reference")
        .is_some_and(Value::truthy)
}

/// :63 `projectItems` over `messages` (the Responses `input` list is not projected: D1).
fn project_messages(items: &[Value]) -> Vec<Value> {
    let mut calls: Vec<JsString> = Vec::new();
    let non_empty = |v: Option<&[u16]>| v.filter(|s| !s.is_empty()).map(<[u16]>::to_vec);
    let consume = |calls: &mut Vec<JsString>, id: Option<&[u16]>| -> bool {
        match id
            .filter(|id| !id.is_empty())
            .and_then(|id| calls.iter().position(|c| c.as_slice() == id))
        {
            Some(at) => {
                calls.remove(at);
                true
            }
            None => false,
        }
    };
    let with = |item: &Value, pairs: &[(&str, Value)]| -> Value {
        let Value::Object(obj) = item else {
            return item.clone();
        };
        let mut obj = obj.clone();
        for (k, v) in pairs {
            obj.set(k, v.clone());
        }
        Value::Object(obj)
    };
    let empty = || Value::String(Vec::new());
    items
        .iter()
        .map(|item| {
            if !item.is_object_like() {
                return item.clone();
            }
            let it = Some(item);
            if is(it, "role", "assistant") {
                for part in arr_at(it, "content") {
                    let named = part.get_str("name").is_some_and(|n| !n.is_empty());
                    if is(Some(part), "type", "tool_use") && named {
                        if let Some(id) = non_empty(part.get_str("id")) {
                            calls.push(id);
                        }
                    }
                }
                for call in arr_at(it, "tool_calls") {
                    let named = call
                        .get("function")
                        .and_then(|f| f.get_str("name"))
                        .is_some_and(|n| !n.is_empty());
                    if is(Some(call), "type", "function") && named {
                        if let Some(id) = non_empty(call.get_str("id")) {
                            calls.push(id);
                        }
                    }
                }
            }
            let role_ok = !crate::js::truthy(item.get("role")) || is(it, "role", "assistant");
            if is(it, "type", "function_call")
                && role_ok
                && item.get_str("name").is_some_and(|n| !n.is_empty())
            {
                if let Some(id) = non_empty(item.get_str("call_id")) {
                    calls.push(id);
                }
            }
            if is(it, "role", "user") {
                if let Some(content) = item.get_array("content") {
                    let projected: Vec<Value> = content
                        .iter()
                        .map(|part| {
                            if !is(Some(part), "type", "tool_result")
                                || !consume(&mut calls, part.get_str("tool_use_id"))
                            {
                                return part.clone();
                            }
                            // Unexpected sibling text fields are deliberately retained and scanned.
                            with(part, &[("content", empty())])
                        })
                        .collect();
                    return with(item, &[("content", Value::Array(projected))]);
                }
            }
            if is(it, "role", "tool") && consume(&mut calls, item.get_str("tool_call_id")) {
                return with(item, &[("content", empty())]);
            }
            if is(it, "type", "function_call_output")
                && consume(&mut calls, item.get_str("call_id"))
            {
                return if item.get("content").is_some() {
                    with(item, &[("output", empty()), ("content", empty())])
                } else {
                    with(item, &[("output", empty())])
                };
            }
            item.clone()
        })
        .collect()
}

fn project(envelope: &Value) -> Value {
    match envelope {
        Value::Object(obj) => {
            // `{ ...envelope, messages: projectItems(envelope.messages) }`: the same keys in the
            // same order; the original messages are not copied first only to be replaced.
            let mut out = Object::new();
            for (k, v) in obj.iter() {
                let projected = match v {
                    Value::Array(messages) if eq_str(k, "messages") => {
                        Value::Array(project_messages(messages))
                    }
                    _ => v.clone(),
                };
                out.set_units(k.clone(), projected);
            }
            Value::Object(out)
        }
        other => other.clone(),
    }
}

/// The projected (or original) distill inputs.
#[derive(Clone, Debug, PartialEq)]
pub struct ShadowInputs {
    pub inbound: Option<Value>,
    pub body: Option<Value>,
    /// `false` when the originals are returned unchanged.
    pub projected: bool,
}

/// `shadowDistillInputs({ inbound, body })`. `body_is_inbound` says whether Node would see one
/// object twice (`body = inbound` default or the same reference).
pub fn shadow_distill_inputs(
    inbound: Option<&Value>,
    body: Option<&Value>,
    body_is_inbound: bool,
) -> ShadowInputs {
    let body = if body_is_inbound { inbound } else { body };
    if keep_original(inbound) || (!body_is_inbound && keep_original(body)) {
        return ShadowInputs {
            inbound: inbound.cloned(),
            body: body.cloned(),
            projected: false,
        };
    }
    let projected = inbound.map(project);
    let body_out = if body_is_inbound {
        projected.clone()
    } else {
        body.map(project)
    };
    ShadowInputs {
        inbound: projected,
        body: body_out,
        projected: true,
    }
}
