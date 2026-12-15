//! `PATCH /vms/:id` (panel-routes.mjs:6443): the orchestrated part.
//!
//! * a body `id` different from the slot id → 400 `slot_id_immutable`
//!   (Node renames the slot: new container, moved directory, rewritten
//!   tables — DIFFERENCES.md D2; the physical id is bound to the CRAG permit,
//!   the run dir, the uid and the container name);
//! * `name` (`parseVmDisplayName`, `patchVmRecord({ name })` when it differs);
//! * `weight` (`null` → 10 and unpinned, else pinned).
//!
//! The many scheduling knobs of the same route (concurrency, rpm, session
//! caps, allowed models, schedule level, active hours, timezone, memory,
//! engine policy …) are validated and applied by the panel package through
//! the same serial queue; the orchestrator reports them in
//! `extra.unhandled` instead of silently dropping them.

use crate::jscompat_local::json::{JsObject, JsValue};
use crate::slot_code::{
    SLOT_ID_IMMUTABLE, SLOT_ID_IMMUTABLE_MESSAGE, check_patch_keeps_id, parse_vm_display_name,
};
use crate::vm_file::Patch;

use super::{Done, SlotLifecycle, StepError};

impl SlotLifecycle {
    pub(crate) async fn patch_route(&self, id: &str, body: &JsObject) -> Result<Done, StepError> {
        let current = self
            .read(id)
            .ok_or_else(|| StepError::new(404, "vm_not_found", "vm not found"))?;
        let body_v = JsValue::Object(body.clone());
        // `String(body.id ?? '').trim()` non-empty and different → refused.
        let requested = body
            .get("id")
            .map(|v| {
                if v.is_null() {
                    String::new()
                } else {
                    crate::jscompat_local::json::js_trim(&v.to_js_string()).to_string()
                }
            })
            .unwrap_or_default();
        if !requested.is_empty() && requested != id && check_patch_keeps_id(id, &body_v).is_err() {
            return Err(StepError::new(
                400,
                SLOT_ID_IMMUTABLE,
                SLOT_ID_IMMUTABLE_MESSAGE,
            ));
        }
        let mut next_name = None;
        if let Some(n) = body.get("name") {
            match parse_vm_display_name(n) {
                Ok(v) => next_name = Some(v),
                Err(msg) => return Err(StepError::new(400, "invalid_name", msg)),
            }
        }
        if let Some(w) = body.get("weight") {
            if !w.is_null() {
                let ok = matches!(w, JsValue::Number(n) if n.is_finite() && n.fract() == 0.0 && (1.0..=100.0).contains(n));
                if !ok {
                    return Err(StepError::new(
                        400,
                        "invalid_request_error",
                        "weight must be between 1 and 100",
                    ));
                }
            }
        }
        if let Some(name) = &next_name {
            let cur = current
                .get("name")
                .filter(|v| v.truthy())
                .map(JsValue::to_js_string)
                .unwrap_or_default();
            if *name != cur {
                let name = name.clone();
                self.patch(id, move |r| {
                    r.set("name", name);
                    Patch::Mutated
                })
                .await
                .ok_or_else(|| StepError::new(404, "vm_not_found", "vm not found"))?;
            }
        }
        if let Some(w) = body.get("weight") {
            let unpin = w.is_null();
            let weight = if unpin {
                JsValue::from(10.0)
            } else {
                w.clone()
            };
            self.patch(id, move |r| {
                let mut policy = r
                    .get("policy")
                    .and_then(JsValue::as_object)
                    .cloned()
                    .unwrap_or_default();
                policy.set("weight", weight);
                if unpin {
                    policy.remove("weightPinned");
                } else {
                    policy.set("weightPinned", true);
                }
                let mut next = JsObject::new();
                next.set("policy", policy);
                Patch::Assign(next)
            })
            .await
            .ok_or_else(|| StepError::new(404, "vm_not_found", "vm not found"))?;
        }
        let unhandled: Vec<JsValue> = body
            .keys()
            .filter(|k| !matches!(*k, "id" | "name" | "weight"))
            .map(JsValue::from)
            .collect();
        let mut extra = JsObject::new();
        extra.set("unhandled", JsValue::Array(unhandled));
        Ok(Done {
            vm: self.read(id),
            extra,
            status: 200,
        })
    }
}
