use super::attribute_saturation;
use serde_json::json;

#[test]
fn legacy_single_seats_full_still_renamed() {
    let reasons = json!(["seats_full"]);
    let node = json!({
        "active_sessions": 1, "max_sessions": 20,
        "active_primary_sessions": 1, "max_primary_sessions": 20,
        "in_flight": 8, "max_concurrency": 8
    });
    assert_eq!(
        attribute_saturation(Some(&reasons), Some(&node)),
        vec!["concurrency_full"]
    );
}

#[test]
fn legacy_full_seat_book_keeps_seats_full() {
    let reasons = json!(["seats_full"]);
    let node = json!({
        "active_sessions": 20, "max_sessions": 20,
        "in_flight": 1, "max_concurrency": 8
    });
    assert_eq!(
        attribute_saturation(Some(&reasons), Some(&node)),
        vec!["seats_full"]
    );
}

#[test]
fn split_snapshot_is_never_rewritten() {
    let reasons = json!(["concurrency_full", "seats_full"]);
    let node = json!({
        "active_sessions": 1, "max_sessions": 20,
        "active_primary_sessions": 1, "max_primary_sessions": 20,
        "in_flight": 8, "max_concurrency": 8
    });
    assert_eq!(
        attribute_saturation(Some(&reasons), Some(&node)),
        vec!["concurrency_full", "seats_full"]
    );
}

#[test]
fn split_kernel_busy_rpm_pass_through() {
    let reasons = json!(["kernel_busy", "rpm_full"]);
    let node = json!({
        "active_sessions": 1, "max_sessions": 20,
        "in_flight": 1, "max_concurrency": 8
    });
    assert_eq!(
        attribute_saturation(Some(&reasons), Some(&node)),
        vec!["kernel_busy", "rpm_full"]
    );
}

#[test]
fn enrich_member_resolves_auto_weight_tier_for_codex_and_gemini() {
    use super::{LiveCtx, enrich_member};
    use crate::p10::NoPoolLive;
    use std::collections::HashMap;

    let now: i64 = 1_800_000_000_000;
    let iso = |delta_ms: f64| -> String {
        vm2_core::jscompat_local::time::iso_millis(now as f64 + delta_ms).unwrap()
    };
    let mut vm_by_id = HashMap::new();
    vm_by_id.insert(
        "vm-c1".into(),
        json!({
            "id": "vm-c1",
            "name": "Codex 1",
            "platform": "openai",
            "schedulable": true,
            "codex_usage": {
                "limits": { "reset_7d_at": iso(2.5 * 86_400_000.0) }
            }
        }),
    );
    let mut gemini_by_id = HashMap::new();
    gemini_by_id.insert(
            "gem-1".into(),
            json!({
                "id": "gem-1",
                "name": "Gemini 1",
                "enabled": true,
                "schedulable": true,
                "healthy": true,
                "account": {
                    "quota_groups": [{
                        "name": "gemini",
                        "windows": [
                            { "id": "gemini-5h", "period": "5h", "remaining_fraction": 0.9, "reset_at": iso(2.0 * 3_600_000.0) },
                            { "id": "gemini-weekly", "period": "weekly", "remaining_fraction": 0.5, "reset_at": iso(3.5 * 86_400_000.0) }
                        ]
                    }]
                }
            }),
        );
    let mut ctx = LiveCtx {
        routing: json!({ "pool": { "reset_priority": true } }),
        vms: vec![],
        vm_by_id,
        ep_by_id: HashMap::new(),
        account_snap: None,
        pool_snap: None,
        live_snap: None,
        live_nodes: HashMap::new(),
        gemini_by_id,
        gemini_prefs: json!({ "gem-1": { "schedule_level": 5, "schedule_level_mode": "auto" } }),
        penalties: HashMap::new(),
        credential_health: HashMap::new(),
        slot_identities: None,
        now_ms: now,
    };
    let codex_m = enrich_member(
        &json!({ "node_type": "codex_vm", "node_id": "vm-c1", "enabled": true }),
        &ctx,
        &NoPoolLive,
    );
    assert_eq!(codex_m["weight_tier_mode"], json!("auto_7d_reset"));
    assert_eq!(codex_m["base_weight_tier"], json!(5));
    assert_eq!(codex_m["effective_weight_tier"], json!(5));
    let overridden = json!({"node_type":"codex_vm","node_id":"vm-c1","weight_tier_override":10,"sub_weight_override":17});
    ctx.vm_by_id.get_mut("vm-c1").unwrap()["policy"] = json!({"priority":9});
    assert_eq!(
        enrich_member(&overridden, &ctx, &NoPoolLive)["effective_weight_tier"],
        5
    );
    ctx.vm_by_id.get_mut("vm-c1").unwrap()["policy"] = json!({"priority":10,"priorityPinned":true});
    let pinned = enrich_member(&overridden, &ctx, &NoPoolLive);
    assert_eq!(pinned["weight_tier_mode"], json!("manual"));
    assert_eq!(pinned["base_weight_tier"], 10);
    assert_eq!(pinned["effective_weight_tier"], 10);
    assert_eq!(pinned["schedule_level_manual"], 10);
    ctx.live_nodes.insert(
        "codex_vm:vm-c1".into(),
        json!({"openai_degraded":true,"weight_tier":7}),
    );
    let fixed = enrich_member(&overridden, &ctx, &NoPoolLive);
    assert_eq!(fixed["weight_tier_mode"], json!("fixed"));
    assert_eq!(fixed["effective_weight_tier"], 1);
    assert_eq!(fixed["base_weight_tier"], 1);
    assert_eq!(fixed["schedule_level_manual"], 10);
    assert_eq!(fixed["effective_sub_weight"], 17);

    let gem_m = enrich_member(
        &json!({ "node_type": "gemini_env", "node_id": "gem-1", "enabled": true }),
        &ctx,
        &NoPoolLive,
    );
    assert_eq!(gem_m["weight_tier_mode"], json!("auto_7d_reset"));
    assert_eq!(gem_m["base_weight_tier"], json!(4));
    assert_eq!(gem_m["effective_weight_tier"], json!(4));
    assert_eq!(gem_m["schedulable"], false);

    ctx.live_nodes.insert(
        "gemini_env:gem-1".into(),
        json!({
            "schedulable": false, "availability_state": "unavailable",
            "unschedulable_reason": "reauth_required",
            "health_verdict": {"gemini": {"status": "reauth_required"}}
        }),
    );

    ctx.gemini_prefs = json!({ "gem-1": { "schedule_level": 8, "schedule_level_mode": "manual" } });
    let gem_man = enrich_member(
        &json!({ "node_type": "gemini_env", "node_id": "gem-1", "enabled": true }),
        &ctx,
        &NoPoolLive,
    );
    assert_eq!(gem_man["weight_tier_mode"], json!("manual"));
    assert_eq!(gem_man["base_weight_tier"], json!(8));
    assert_eq!(gem_man["schedulable"], false);
    assert_eq!(gem_man["unschedulable_reason"], "reauth_required");

    ctx.vm_by_id.insert(
        "vm-c-p1".into(),
        json!({
            "id": "vm-c-p1",
            "name": "Codex P1",
            "platform": "openai",
            "schedulable": true,
            "codex_usage": {
                "limits": { "reset_7d_at": iso(6.5 * 86_400_000.0) }
            }
        }),
    );
    ctx.live_nodes
        .insert("codex_vm:vm-c-p1".into(), json!({ "weight_tier": 5 }));
    let codex_p1 = enrich_member(
        &json!({ "node_type": "codex_vm", "node_id": "vm-c-p1", "enabled": true }),
        &ctx,
        &NoPoolLive,
    );
    assert_eq!(codex_p1["weight_tier_mode"], json!("auto_7d_reset"));
    assert_eq!(codex_p1["base_weight_tier"], json!(1));
}

#[test]
fn pool_gemini_unschedulable_reason_preserves_terminal_root_cause_over_model_test_pending() {
    let ln = json!({
        "unschedulable_reason": "model_test_pending",
        "health_verdict": {
            "gemini": { "status": "initializing", "reason": "model_test_pending" },
            "findings": [{ "code": "account_banned" }]
        }
    });
    assert_eq!(
        super::resolve_pool_gemini_unschedulable_reason(Some(&ln), None, None),
        json!("permanent_ban")
    );

    let ln_pending = json!({ "unschedulable_reason": "model_test_pending" });
    let ch_verify = json!({ "code": "verify_account" });
    assert_eq!(
        super::resolve_pool_gemini_unschedulable_reason(Some(&ln_pending), None, Some(&ch_verify)),
        json!("verification_required")
    );

    let env_reauth = json!({ "remediation": { "reason_code": "oauth_reauth_required" } });
    assert_eq!(
        super::resolve_pool_gemini_unschedulable_reason(Some(&ln_pending), Some(&env_reauth), None),
        json!("reauth_required")
    );

    assert_eq!(
        super::resolve_pool_gemini_unschedulable_reason(Some(&ln_pending), None, None),
        json!("model_test_pending")
    );
}
