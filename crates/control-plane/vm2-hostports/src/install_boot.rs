use serde_json::{Map, Value, json};
use vm2_slot::jscompat_local::json::JsValue;
use vm2_slot::json_bridge::to_serde;
use vm2_slot::lifecycle::Boot;

/// Rollback checks `rust.ok === true && !rust.skipped`; synthesize `rust` when absent.
pub fn start_ready_answer(b: &Boot) -> Value {
    let mut out = Map::new();
    out.insert("ok".into(), json!(b.ok));
    out.insert("code".into(), json!(b.code));
    out.insert("error".into(), json!(b.error));
    out.insert(
        "runtime".into(),
        b.runtime
            .as_ref()
            .map(|r| to_serde(&JsValue::Object(r.clone())))
            .unwrap_or(Value::Null),
    );
    if let Some(rust) = rust_of(b) {
        let rust_ok = rust.get("ok") != Some(&Value::Bool(false))
            || rust.get("skipped") == Some(&Value::Bool(true));
        out.insert("rust_ok".into(), json!(rust_ok));
        out.insert("rust".into(), rust);
    }
    Value::Object(out)
}

fn rust_of(b: &Boot) -> Option<Value> {
    if let Some(JsValue::Object(r)) = b.public_view.as_ref().and_then(|p| p.get("rust")) {
        return Some(to_serde(&JsValue::Object(r.clone())));
    }
    if b.kernel_ok == Some(false) {
        return Some(json!({ "ok": false, "code": b.kernel_code, "error": b.kernel_error }));
    }
    if !b.ok {
        return None;
    }
    Some(match &b.kernel_skipped {
        Some(reason) => json!({ "ok": true, "skipped": true, "reason": reason }),
        None => json!({ "ok": true, "engine": "rust" }),
    })
}
