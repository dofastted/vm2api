//! `startSlotReady(vm, projectRoot, opts)`'s answer as the kernel installer and
//! `restoreCragRollback` read it (kernel-install.mjs:238-247 and :856-873), rebuilt from the
//! lifecycle's [`Boot`] (SLOTFIX 12-13).
//!
//! Node's object is `{ ...boot, rust, rust_ok }` (`attachInferenceRuntime`, slot-runtime.mjs:357-361):
//! `rust` is `ensureSlotInferenceRuntime`'s result (slot-runtime.mjs:255-345) — `{ ok: true,
//! engine: 'rust', rust }` for a started kernel, `{ ok: true, skipped: true, reason }` for a skip,
//! `{ ok: false, code, error, rust }` for a kernel that did not come up — and `rust_ok` is
//! `rust?.ok !== false || rust?.skipped === true`. A failed container start has no `rust` at all
//! (`if (!boot?.ok) return boot`, slot-runtime.mjs:93).
//!
//! The rollback's verdict is `healthy(boot) && boot.rust?.ok === true && boot.rust.skipped !== true`
//! (kernel-install.mjs:243-247): a successful start must carry `rust.ok === true`. Before this
//! module the answer carried `rust.ok: null` (`Boot::kernel_ok` is only ever `Some(false)`), so a
//! rollback that had brought the original CRAG back was judged failed and the restored slot was
//! stopped again with its restart policy suspended.

use serde_json::{Map, Value, json};
use vm2_slot::jscompat_local::json::JsValue;
use vm2_slot::json_bridge::to_serde;
use vm2_slot::lifecycle::Boot;

/// `startSlotReady(...)` → Node's answer object (see module docs).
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

/// `boot.rust`: the execution layer's own projection of it when it reported one (vm2d `boot_of`
/// → `publicSlotBoot`), else rebuilt from the boot's kernel fields with Node's shapes.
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
