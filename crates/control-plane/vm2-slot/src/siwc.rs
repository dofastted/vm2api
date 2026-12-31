//! Slots signed in with ChatGPT (SIWC): credentials stay in the slot-local file while the slot
//! can be explicitly enabled for the OpenAI Responses pool.

use crate::jscompat_local::json::{JsObject, JsValue};
use std::path::Path;

/// `vms/<id>/siwc-credentials.json` (0600): the only place SIWC tokens are stored.
pub const CREDENTIAL_FILE: &str = "siwc-credentials.json";

/// The record carries SIWC sign-in metadata (`codex.siwc`, never a token).
pub fn is_siwc_slot(vm: &JsObject) -> bool {
    matches!(
        vm.get("codex").and_then(|c| c.get("siwc")),
        Some(JsValue::Object(_))
    )
}

/// Whether an administrator explicitly selected SIWC for this slot.
pub fn is_enabled(vm: &JsObject) -> bool {
    vm.get("codex")
        .and_then(|c| c.get("siwc"))
        .and_then(|s| s.get("enabled"))
        .and_then(JsValue::as_bool)
        == Some(true)
}

/// The slot holds a SIWC account: metadata, or a credential file whose metadata write was lost.
pub fn holds_credential(slot_dir: &Path, vm: &JsObject) -> bool {
    is_siwc_slot(vm) || slot_dir.join(CREDENTIAL_FILE).symlink_metadata().is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::json_bridge::from_serde;
    use crate::schedule_state::{
        apply_clear_unschedulable, apply_schedule_off, apply_unschedulable,
    };
    use serde_json::{Value, json};

    const NOW: i64 = 1_800_000_000_000;

    fn slot(siwc: Value) -> JsObject {
        let vm = json!({
            "id": "vm-c-01",
            "platform": "openai",
            "status": "running",
            "codex": { "installation_id": "iid", "siwc": siwc },
        });
        let JsValue::Object(vm) = from_serde(&vm) else {
            unreachable!()
        };
        vm
    }

    fn metadata() -> Value {
        json!({
            "client_id": "app_1", "subject": "user-1", "email": "a@example.invalid",
            "scopes": ["openid"], "expires_at": NOW, "refreshed_at": "2027-01-15T08:00:00.000Z",
            "earliest_refresh_at": null, "refresh_error": null,
        })
    }

    fn enabled_metadata() -> Value {
        let mut value = metadata();
        value["enabled"] = json!(true);
        value
    }

    fn reason(vm: &JsObject) -> Option<&str> {
        vm.get("unschedulable")?.get("reason")?.as_str()
    }

    /// Restart, recover, exit change, kernel switch and watchdog lift their marker through
    /// `apply_clear_unschedulable`; the panel switch goes through `apply_schedule_off`.
    #[test]
    fn a_siwc_slot_can_lift_an_old_unschedulable_marker() {
        for by in [
            "operator",
            "recover_ok",
            "runtime_recovered",
            "proxy_rebind",
            "credential_import",
        ] {
            for marker in ["runtime_start_failed", "proxy_required", "no_credential"] {
                let mut vm = slot(metadata());
                apply_unschedulable(&mut vm, marker, None, NOW).unwrap();
                apply_clear_unschedulable(&mut vm, by, NOW).unwrap();
                assert_eq!(reason(&vm), None, "{by} lifts {marker}");
                assert_eq!(vm.get("schedulable"), Some(&JsValue::Bool(true)));

                // The same call on a slot without the sign-in does lift the marker.
                let mut plain = slot(Value::Null);
                apply_unschedulable(&mut plain, marker, None, NOW).unwrap();
                apply_clear_unschedulable(&mut plain, by, NOW).unwrap();
                assert_eq!(reason(&plain), None, "{by} lifts {marker} of a plain slot");
            }
        }
    }

    #[test]
    fn the_schedule_switch_can_enable_a_siwc_slot() {
        let mut vm = slot(metadata());
        apply_unschedulable(&mut vm, "no_credential", None, NOW).unwrap();
        apply_schedule_off(&mut vm, true, None, NOW, false);
        assert_eq!(reason(&vm), Some("no_credential"));
        assert_eq!(vm.get("schedulable"), Some(&JsValue::Bool(false)));
        apply_schedule_off(&mut vm, false, None, NOW, false);
        assert_eq!(reason(&vm), None);
        assert_eq!(vm.get("schedulable"), Some(&JsValue::Bool(true)));
    }

    #[test]
    fn the_pg_row_of_a_siwc_slot_claims_no_credential() {
        let mut vm = slot(metadata());
        apply_unschedulable(&mut vm, "no_credential", None, NOW).unwrap();
        let row = crate::pg_mirror::safe_vm_row(&vm, None, "2027-01-15T08:00:00.000Z", None);
        let stored: Value = serde_json::from_str(&row.vm_json).unwrap();
        assert_eq!(stored["codex"]["has_access"], json!(false));
        assert_eq!(stored["codex"]["has_refresh"], json!(false));
        assert_eq!(stored["codex"]["siwc"], metadata());

        // The reason tokens are kept out of the metadata: one nested token key flips the flags.
        let mut leaky = metadata();
        leaky["refresh_token"] = json!("rt");
        let row = crate::pg_mirror::safe_vm_row(&slot(leaky), None, "", None);
        let stored: Value = serde_json::from_str(&row.vm_json).unwrap();
        assert_eq!(stored["codex"]["has_refresh"], json!(true));
    }

    #[test]
    fn a_credential_file_alone_marks_the_slot() {
        let dir =
            std::env::temp_dir().join(format!("vm2-siwc-{}", crate::util::random_hex(8).unwrap()));
        std::fs::create_dir_all(&dir).unwrap();
        let empty = slot(Value::Null);
        assert!(!holds_credential(&dir, &empty));
        assert!(holds_credential(&dir, &slot(metadata())));
        std::fs::write(dir.join(CREDENTIAL_FILE), "{}").unwrap();
        assert!(holds_credential(&dir, &empty));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_explicitly_enabled_siwc_slot_can_be_enabled_by_the_schedule_switch() {
        let mut vm = slot(enabled_metadata());
        apply_unschedulable(&mut vm, "no_credential", None, NOW).unwrap();

        apply_schedule_off(&mut vm, false, None, NOW, false);

        assert_eq!(reason(&vm), None);
        assert_eq!(vm.get("schedulable"), Some(&JsValue::Bool(true)));
    }
}
