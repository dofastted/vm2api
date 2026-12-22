//! Cancel old auto-stop records when the operator reopens an environment.
use crate::collab::{AutoStopReaper, SchedulerView, SlotSync};
use crate::inventory::normalize_owner_id;
use crate::jsv::{to_js_string, trim, truthy};
use crate::prefs::{SlotPrefs, build_auto_stop_cancelled, sanitize_auto_stop};
use serde_json::{Map, Value};

/// `canonicalSlotId(id, 'gemini')`.
pub fn gemini_slot_id(env_id: &str) -> String {
    let s = trim(env_id);
    if s.is_empty() {
        String::new()
    } else if s.starts_with("gemini:") {
        s.to_owned()
    } else {
        format!("gemini:{s}")
    }
}

/// What a reconciliation / cancel needs from the panel's world.
pub struct ReconcileCtx<'a> {
    pub prefs: &'a SlotPrefs,
    pub scheduler: &'a dyn SchedulerView,
    pub slot_sync: &'a dyn SlotSync,
    pub reaper: Option<&'a dyn AutoStopReaper>,
    /// `getRoutingConfig()` (the whole routing view).
    pub routing: Value,
    pub now_ms: i64,
}

fn obj(entries: Vec<(&str, Value)>) -> Value {
    let mut m = Map::new();
    for (k, v) in entries {
        m.insert(k.to_owned(), v);
    }
    Value::Object(m)
}

fn opt(s: Option<String>) -> Value {
    s.map_or(Value::Null, Value::from)
}

fn event(f: &str, mut args: Value) -> Value {
    if let Value::Object(m) = &mut args {
        m.insert("fn".into(), Value::from(f));
    }
    args
}

/// The panel's `cancelPendingGeminiAutoStop(envId, { actor, reason, email, ownerUserId, clear })`
/// -> `{ cancelled, auto_stop }`. `owner` = `Some(..)` when the caller passed `ownerUserId`.
pub fn cancel_pending_auto_stop(
    ctx: &ReconcileCtx<'_>,
    env_id: &str,
    actor: &str,
    reason: &str,
    email: Option<&str>,
    owner: Option<String>,
    clear: bool,
) -> (bool, Value) {
    let pref = ctx.prefs.get(env_id);
    let Some(existing) = sanitize_auto_stop(pref.get("auto_stop")) else {
        return (false, Value::Null);
    };
    let owner = normalize_owner_id(owner.as_deref());
    let slot_code = pref
        .get("slot_code")
        .filter(|v| truthy(v))
        .cloned()
        .unwrap_or(Value::Null);
    if let Some(reaper) = ctx.reaper {
        let out = reaper.cancel_gemini_auto_stop(&obj(vec![
            ("envId", Value::from(env_id)),
            ("actor", Value::from(actor)),
            ("reason", Value::from(reason)),
            ("email", email.map_or(Value::Null, Value::from)),
            ("ownerUserId", opt(owner)),
            ("slotCode", slot_code),
            ("clear", Value::Bool(clear)),
        ]));
        return (
            out.get("cancelled").is_some_and(truthy),
            out.get("auto_stop").cloned().unwrap_or(Value::Null),
        );
    }
    if existing.get("state").and_then(Value::as_str) != Some("pending") {
        if clear {
            ctx.prefs.clear_auto_stop(env_id);
        }
        return (false, if clear { Value::Null } else { existing });
    }
    let Some(cancelled) = build_auto_stop_cancelled(Some(&existing), actor, reason, ctx.now_ms)
    else {
        return (false, Value::Null);
    };
    if clear {
        ctx.prefs.clear_auto_stop(env_id);
    } else {
        ctx.prefs.set_auto_stop(env_id, cancelled.clone());
    }
    let slot_id = gemini_slot_id(env_id);
    let c = |k: &str| cancelled.get(k).cloned().unwrap_or(Value::Null);
    ctx.slot_sync.lifecycle_event(event(
        "recordEvent",
        obj(vec![
            ("slotId", Value::from(slot_id.clone())),
            ("provider", Value::from("gemini")),
            ("slotCode", slot_code),
            ("email", email.map_or(Value::Null, Value::from)),
            ("ownerUserId", opt(owner)),
            ("eventType", Value::from("auto_close_cancelled")),
            ("reason", c("cancel_reason")),
            ("detail", c("reason")),
            ("actor", c("cancelled_by")),
            (
                "meta",
                obj(vec![
                    ("death_reason", c("reason")),
                    ("detected_at", c("detected_at")),
                    ("previous_due_at", c("due_at")),
                ]),
            ),
            (
                "idempotencyKey",
                Value::from(format!(
                    "auto_close_cancelled:{slot_id}:{}:{}",
                    to_js_string(&c("detected_at")),
                    to_js_string(&c("cancelled_at"))
                )),
            ),
            ("createdAt", c("cancelled_at")),
        ]),
    ));
    (true, if clear { Value::Null } else { cancelled })
}
