use super::*;

#[test]
fn primary_limit_uses_codex_capacity_and_claude_root_limit() {
    let codex = json!({"id":"cx", "platform":"openai", "codex":{},
            "policy":{"maxSessions":4, "sessionsOverride":true}});
    let out = enrich_vm(&codex, &ListInputs::default(), "admin", 0.0);
    assert_eq!(out["max_primary_sessions"], 4);
    let mut high = json!({"platform":"openai", "codex":{}, "policy":{
            "maxPrimarySessions":100, "maxPrimarySessionsOverride":true}});
    let mut inputs = ListInputs {
        routing: json!({"vendors":{
                "openai":{"scheduler":{"max_primary_sessions":200,"max_subagents_per_session":101}},
                "anthropic":{"scheduler":{}}}}),
        ..Default::default()
    };
    let out = enrich_vm(&high, &inputs, "admin", 0.0);
    assert_eq!(out["max_primary_sessions"], 100);
    assert_eq!(out["max_subagents_per_session"], 101);
    assert_eq!(out["scheduling_inherited"]["max_primary_sessions"], 200);
    high["platform"] = json!("anthropic");
    high.as_object_mut().unwrap().remove("codex");
    inputs.routing = Value::Null;
    let out = enrich_vm(&high, &inputs, "admin", 0.0);
    assert_ne!(out["max_primary_sessions"], 100);
    let inputs = ListInputs {
        routing: json!({"pool":{"max_primary_sessions":2,"max_subagents_per_session":3}}),
        pool: json!({"seats":{"cc":{"seats_used":2,"seats_max":6}}}),
        ..Default::default()
    };
    let out = enrich_vm(
        &json!({"id":"cc","platform":"anthropic","session_slots":6}),
        &inputs,
        "admin",
        0.0,
    );
    assert_eq!(out["seats_max"], 2);
}

#[test]
fn listed_codex_slot_carries_its_sanitized_computer_profile() {
    let mut i = ListInputs::default();
    let profile = json!({ "provider": "codex", "device": { "hostname": "h-1" } });
    i.codex_computer_profiles
        .insert("vm-c1".into(), profile.clone());
    let codex = json!({ "id": "vm-c1", "platform": "openai", "codex": {} });
    let out = enrich_vm(&codex, &i, "admin", 0.0);
    assert_eq!(out["computer_profile"], profile);
    let claude = json!({ "id": "vm-a1", "platform": "anthropic" });
    assert_eq!(
        enrich_vm(&claude, &i, "admin", 0.0)["computer_profile"],
        Value::Null
    );
}

#[test]
fn codex_recent_rows_are_not_held_seats() {
    let mut input = ListInputs::default();
    let node = json!({"online_sessions":0,"held_sessions":0,"active_sessions":2,
            "sessions":[{"session_id":"P","held_until_ms":90000},{"session_id":"Q","held_until_ms":90000}]});
    let vm = json!({"id":"c","platform":"openai","codex":{}});
    input.live_nodes.insert("codex_vm:c".into(), node);
    let out = enrich_vm(&vm, &input, "admin", 1000.0);
    assert_eq!(out["sessions"]["items"], json!([]));
    assert_eq!(out["sessions"]["active"], 0);
    input.pool = json!({"codex_seats":{"c":{"seats_used":0,"online_sessions":0,"held_sessions":0,
            "sessions":[{"state":"held","held_until":90000},{"state":"held","held_until":90000}]}}});
    let out = enrich_vm(&vm, &input, "admin", 1000.0);
    assert_eq!(out["sessions"]["items"], json!([]));
}

#[test]
fn codex_session_denominator_uses_tighter_positive_limit() {
    for (total, primary, expected) in [(0, 1, 1), (4, 2, 2), (2, 4, 2)] {
        let vm = json!({"id":"vm-c1","platform":"openai","codex":{},"policy":{
            "maxSessions":total,"sessionsOverride":true,
            "maxPrimarySessions":primary,"maxPrimarySessionsOverride":true
        }});
        let out = enrich_vm(&vm, &ListInputs::default(), "admin", 0.0);
        assert_eq!(out["sessions"]["max"], json!(expected));
        assert_eq!(out["session_max"], json!(expected));
    }
}

#[test]
fn codex_slot_reads_codex_seats_and_keeps_claude_seat_fields_null() {
    let i = ListInputs {
        pool: json!({
            "seats": {},
            "codex_seats": {
                "vm-c1": {
                    "inflight": 3,
                    "seats_used": 2,
                    "queue_depth": 1,
                    "schedule_rank": 1,
                    "schedule_rank_reason": "eligible"
                }
            }
        }),
        ..Default::default()
    };
    let codex = json!({
        "id": "vm-c1",
        "platform": "openai",
        "codex": {},
        "policy": { "maxSessions": 6, "sessionsOverride": true }
    });
    let out = enrich_vm(&codex, &i, "admin", 0.0);
    assert_eq!(out["inflight"], json!(3));
    assert_eq!(out["seats_max"], Value::Null);
    assert_eq!(out["seats_used"], Value::Null);
    assert_eq!(out["seat_sessions"], Value::Null);
    assert_eq!(out["queue_depth"], json!(1));
    assert_eq!(out["schedule_rank"], json!(1));
    assert_eq!(out["schedule_rank_reason"], json!("eligible"));
    assert_eq!(out["session_active"], json!(2));
    assert_eq!(out["session_max"], json!(6));
    assert_eq!(out["sessions"]["active"], json!(2));
    assert_eq!(out["sessions"]["max"], json!(6));
    assert_eq!(out["circuit"], Value::Null);
}

#[test]
fn codex_slot_falls_back_to_live_node_inflight_when_codex_seats_absent() {
    let mut i = ListInputs::default();
    i.live_nodes.insert(
        "codex_vm:vm-c2".into(),
        json!({ "in_flight": 4, "availability_state": "available" }),
    );
    let codex = json!({ "id": "vm-c2", "platform": "openai", "codex": {} });
    let out = enrich_vm(&codex, &i, "admin", 0.0);
    assert_eq!(out["inflight"], json!(4));
    assert_eq!(out["seats_max"], Value::Null);
    assert_eq!(out["seat_sessions"], Value::Null);
}

#[test]
fn codex_slot_carries_openai_degradation_and_claude_slot_stays_null() {
    let mut i = ListInputs::default();
    let deg = json!({
        "status": "degraded",
        "consecutive_degraded": 2,
        "last_probe_at": "2026-12-18T12:00:00Z",
        "last_probe_detail": "400/AUDIO_REJECT (120ms)"
    });
    i.openai_degradation.insert("vm-c1".into(), deg.clone());
    i.openai_degradation.insert("vm-a1".into(), deg.clone());
    let codex = json!({ "id": "vm-c1", "platform": "openai", "codex": {} });
    assert_eq!(
        enrich_vm(&codex, &i, "admin", 0.0)["openai_degradation"],
        deg
    );
    let unprobed = json!({ "id": "vm-c9", "platform": "openai", "codex": {} });
    assert_eq!(
        enrich_vm(&unprobed, &i, "admin", 0.0)["openai_degradation"],
        Value::Null
    );
    let claude = json!({ "id": "vm-a1", "platform": "anthropic" });
    assert_eq!(
        enrich_vm(&claude, &i, "admin", 0.0)["openai_degradation"],
        Value::Null
    );
}

#[test]
fn codex_list_and_detail_follow_the_same_verdict_and_clock() {
    use crate::handlers::slots::{detail, list};
    let now = 1_800_000_000_000.0;
    let raw =
        json!({"id":"cx", "platform":"openai", "codex":{}, "policy":{"priority":9,"weight":17}});
    let mut inputs = ListInputs::default();
    inputs.live_nodes.insert(
        "codex_vm:cx".into(),
        json!({"quota_reset_7d_at_ms":now+36.0*3_600_000.0,"restricted":true}),
    );
    for (status, tier, mode) in [
        ("unknown", 6, "auto"),
        ("degraded", 1, "fixed"),
        ("normal", 6, "auto"),
    ] {
        inputs
            .openai_degradation
            .insert("cx".into(), json!({"status":status,"restricted":false}));
        let list = list::build_vm_list(
            std::slice::from_ref(&raw),
            &inputs,
            crate::acl::PanelRole::Admin,
            None,
            now,
        );
        let detail = detail::build_vm_detail(
            "cx",
            Some(&raw),
            &[],
            &inputs,
            &detail::DetailFacts::default(),
            "admin",
            None,
            false,
            now,
        )
        .unwrap();
        for row in [&list["data"]["items"][0], &detail["data"]["vm"]] {
            assert_eq!(row["schedule_level"], tier);
            assert_eq!(row["schedule_level_mode"], mode);
            assert!(row["schedule_level_manual"].is_null());
            assert_eq!(row["weight"], 17);
        }
    }
    let pinned_raw = json!({"id":"cx", "platform":"openai", "codex":{}, "policy":{"priority":10,"priorityPinned":true,"weight":17}});
    for (status, tier, mode) in [
        ("unknown", 10, "manual"),
        ("degraded", 1, "fixed"),
        ("normal", 10, "manual"),
    ] {
        inputs
            .openai_degradation
            .insert("cx".into(), json!({"status":status,"restricted":false}));
        let list = list::build_vm_list(
            std::slice::from_ref(&pinned_raw),
            &inputs,
            crate::acl::PanelRole::Admin,
            None,
            now,
        );
        let detail = detail::build_vm_detail(
            "cx",
            Some(&pinned_raw),
            &[],
            &inputs,
            &detail::DetailFacts::default(),
            "admin",
            None,
            false,
            now,
        )
        .unwrap();
        for row in [&list["data"]["items"][0], &detail["data"]["vm"]] {
            assert_eq!(row["schedule_level"], tier);
            assert_eq!(row["schedule_level_mode"], mode);
            assert_eq!(row["schedule_level_manual"], 10);
            assert_eq!(row["weight"], 17);
        }
    }
}

#[test]
fn codex_auto_schedule_level_uses_codex_reset_7d_and_live_fallback() {
    let now = 1_800_000_000_000.0;
    let reset_2d = super::super::js::iso(now + 2.5 * 86_400_000.0);
    let codex = json!({
        "id": "vm-c-auto",
        "platform": "openai",
        "codex": {},
        "codex_usage": {
            "limits": { "reset_7d_at": reset_2d }
        }
    });
    let mut i = ListInputs {
        routing: json!({ "pool": { "reset_priority": true } }),
        ..ListInputs::default()
    };
    let out = enrich_vm(&codex, &i, "admin", now);
    assert_eq!(out["schedule_level"], json!(5));
    assert_eq!(out["schedule_level_mode"], json!("auto"));

    let codex_live_only = json!({ "id": "vm-c-live", "platform": "openai", "codex": {} });
    i.live_nodes.insert(
        "codex_vm:vm-c-live".into(),
        json!({ "quota_reset_7d_at_ms": (now + 12.0 * 3_600_000.0) as u64 }),
    );
    let out_live = enrich_vm(&codex_live_only, &i, "admin", now);
    assert_eq!(out_live["schedule_level"], json!(7));
    assert_eq!(out_live["schedule_level_mode"], json!("auto"));

    let codex_legacy = json!({
        "id": "vm-c-legacy",
        "platform": "openai",
        "codex": {},
        "policy": { "priority": 9 },
        "codex_usage": { "limits": { "reset_7d_at": reset_2d } }
    });
    let out_legacy = enrich_vm(&codex_legacy, &i, "admin", now);
    assert_eq!(out_legacy["schedule_level"], json!(5));
    assert_eq!(out_legacy["schedule_level_mode"], json!("auto"));
    assert!(out_legacy["schedule_level_manual"].is_null());

    let codex_manual = json!({
        "id": "vm-c-man",
        "platform": "openai",
        "codex": {},
        "policy": { "priority": 9, "priorityPinned": true },
        "codex_usage": { "limits": { "reset_7d_at": reset_2d } }
    });
    let out_man = enrich_vm(&codex_manual, &i, "admin", now);
    assert_eq!(out_man["schedule_level"], json!(9));
    assert_eq!(out_man["schedule_level_mode"], json!("manual"));
    assert_eq!(out_man["schedule_level_manual"], json!(9));

    i.routing = json!({ "pool": { "reset_priority": false } });
    let out_off = enrich_vm(&codex, &i, "admin", now);
    assert_eq!(out_off["schedule_level"], json!(5));
    assert_eq!(out_off["schedule_level_mode"], json!("auto"));
    for restricted in [false, true] {
        i.openai_degradation.insert(
            "vm-c-live".into(),
            json!({"status":"degraded", "restricted":restricted}),
        );
        let fixed = enrich_vm(&codex_live_only, &i, "admin", now);
        assert_eq!(fixed["schedule_level"], 1);
        assert_eq!(fixed["schedule_level_mode"], "fixed");
    }
    i.openai_degradation.insert(
        "vm-c-live".into(),
        json!({"status":"normal","last_probe_result":"degraded"}),
    );
    assert_eq!(
        enrich_vm(&codex_live_only, &i, "admin", now)["schedule_level"],
        7
    );
    i.live_nodes
        .insert("codex_vm:vm-c-live".into(), json!({"weight_tier":7}));
    assert_eq!(
        enrich_vm(&codex_live_only, &i, "admin", now)["schedule_level"],
        1
    );
}

#[test]
fn codex_spent_week_uses_live_gate_and_reset_even_without_a_5h_window() {
    let now = 1_800_000_000_000.0;
    let reset = now + 86_400_000.0;
    let vm = json!({
        "id": "vm-c9", "platform": "openai", "codex": {}, "has_refresh": true,
        "utilization_7d": 1.0, "reset_7d": reset,
    });
    let mut i = ListInputs::default();
    i.live_nodes.insert(
        "codex_vm:vm-c9".into(),
        json!({
            "availability_state": "available", "restricted": true,
            "restrict_reasons": ["quota_gate_reached", "quota_7d_exhausted"],
            "quota_util_7d_pct": 100, "quota_reset_7d_at_ms": reset,
            "restriction_until_ms": now + 30_000.0,
        }),
    );
    let out = enrich_vm(&vm, &i, "admin", now);
    assert_eq!(out["availability"]["accept"], false);
    assert_eq!(out["restriction_text"], "7 天额度已用尽");
    assert_eq!(out["restriction_until"].as_f64(), Some(reset));

    i.live_nodes.insert(
        "codex_vm:vm-c9".into(),
        json!({
            "availability_state": "available", "restricted": false, "restrict_reasons": [],
            "quota_util_7d_pct": 100, "quota_reset_7d_at_ms": reset,
        }),
    );
    let recovered = enrich_vm(&vm, &i, "admin", now);
    assert_eq!(recovered["restricted"], false);
    assert_eq!(recovered["availability"]["accept"], true);
}

#[test]
fn vm_view_projects_health_verdict_mode_model_cooldowns_live_rpm_and_codex_sessions() {
    let now = 1_800_000_000_000.0;
    let mut i = ListInputs {
        routing: json!({"pool":{"max_primary_sessions":2,"max_subagents_per_session":3}}),
        ..Default::default()
    };
    i.live_nodes.insert(
            "codex_vm:vm-c9".into(),
            json!({
                "in_flight": 1,
                "active_sessions": 2,
                "recent_rpm": 19,
                "online_sessions": 1, "held_sessions": 1,
                "effective_max_concurrency": 2,
                "max_subagents_per_session": 3,
                "health_mode": "enforce",
                "health_verdict": {
                    "credential": { "kind": "valid" },
                    "capacity": [],
                    "path": { "kind": "ok" },
                    "schedulability": { "kind": "eligible" },
                    "findings": []
                },
                "model_cooldowns": [{
                    "model_scope": "model:gpt-5.4",
                    "reason": "rate_limit_429",
                    "cooldown_until_ms": (now + 30_000.0) as u64,
                    "cooldown_left_ms": 30_000
                }],
                "sessions": [
                    { "session_id": "sess-1", "inflight": 1, "is_primary": true, "held_until_ms": null, "subagents_running": 2, "subagents_queued": 1 },
                    { "session_id": "sess-2", "inflight": 0, "is_primary": true, "held_until_ms": (now + 240_000.0) as u64 }
                ]
            }),
        );
    let codex = json!({
        "id": "vm-c9",
        "platform": "openai",
        "codex": {},
        "has_refresh": true,
        "warmup": { "phase": "active" },
        "policy": { "maxSessions": 6, "sessionsOverride": true }
    });
    let out = enrich_vm(&codex, &i, "admin", now);
    assert_eq!(out["has_token"], json!(true));
    assert_eq!(out["warmup"], Value::Null);
    assert_eq!(out["rpm"], json!(19));
    assert_eq!(out["inflight"], json!(1));
    assert_eq!(out["effective_max_concurrency"], json!(2));
    assert_eq!(out["session_active"], json!(1));
    assert_eq!(out["sessions"]["active"], json!(1));
    assert_eq!(out["sessions"]["max"], json!(2));
    assert_eq!(out["sessions"]["items"].as_array().unwrap().len(), 2);
    assert_eq!(out["sessions"]["items"][0]["state"], json!("active"));
    assert_eq!(out["sessions"]["items"][1]["state"], json!("held"));
    assert_eq!(out["sessions"]["items"][0]["subagents_running"], 2);
    assert_eq!(out["sessions"]["items"][0]["subagents_queued"], 1);
    assert_eq!(out["sessions"]["items"][0]["subagents_max"], 3);
    assert_eq!(out["online_sessions"], 1);
    assert_eq!(out["held_sessions"], 1);
    assert_eq!(out["max_primary_sessions"], 2);
    assert_eq!(out["max_subagents_per_session"], 3);
    assert_eq!(out["health_mode"], json!("enforce"));
    assert_eq!(out["health_verdict"]["credential"]["kind"], json!("valid"));
    assert_eq!(
        out["model_cooldowns"][0]["model_scope"],
        json!("model:gpt-5.4")
    );
}

#[test]
fn codex_view_isolates_claude_refresh_error_prefers_future_reset_and_live_queue_depth() {
    let now = 1_800_000_000_000.0;
    let expired = super::super::js::iso(now - 3_600_000.0);
    let fresh = super::super::js::iso(now + 2.5 * 86_400_000.0);
    let mut i = ListInputs {
        routing: json!({ "pool": { "reset_priority": true } }),
        ..ListInputs::default()
    };
    i.live_nodes.insert(
        "codex_vm:vm-cx-iso".into(),
        json!({ "in_flight": 1, "session_queue_depth": 3 }),
    );
    let codex = json!({
        "id": "vm-cx-iso",
        "platform": "openai",
        "codex": {},
        "claude": { "refresh_error": "credential_required" },
        "reset_7d": expired,
        "codex_usage": { "limits": { "reset_7d_at": fresh } }
    });
    let out = enrich_vm(&codex, &i, "admin", now);
    assert_eq!(out["refresh_error"], Value::Null);
    assert_eq!(out["schedule_level"], json!(5));
    assert_eq!(out["schedule_level_mode"], json!("auto"));
    assert_eq!(out["queue_depth"], json!(3));
}

#[test]
fn codex_weekly_reset_ms_does_not_treat_5h_secondary_as_7d_reset() {
    let now = 1_800_000_000_000.0;
    let reset_2h = super::super::js::iso(now + 2.0 * 3_600_000.0);
    let reset_4d = super::super::js::iso(now + 4.5 * 86_400_000.0);
    let i = ListInputs {
        routing: json!({ "pool": { "reset_priority": true } }),
        ..ListInputs::default()
    };

    let codex_5h_secondary = json!({
        "id": "vm-cx-5h-sec",
        "platform": "openai",
        "codex": {
            "extra": {
                "codex_primary_window_minutes": 10080,
                "codex_primary_reset_at": null,
                "codex_secondary_window_minutes": null,
                "codex_secondary_reset_at": reset_2h
            }
        }
    });
    assert_eq!(
        super::super::quota::codex_weekly_reset_ms(&codex_5h_secondary, now),
        None
    );
    let out_a = enrich_vm(&codex_5h_secondary, &i, "admin", now);
    assert_eq!(out_a["schedule_level"], json!(1));
    assert_eq!(out_a["schedule_level_mode"], json!("auto"));

    let codex_both_5h = json!({
        "id": "vm-cx-both-5h",
        "platform": "openai",
        "codex": {
            "extra": {
                "codex_primary_window_minutes": 300,
                "codex_secondary_window_minutes": 300,
                "codex_secondary_reset_at": reset_2h
            }
        }
    });
    assert_eq!(
        super::super::quota::codex_weekly_reset_ms(&codex_both_5h, now),
        None
    );

    let codex_inferred_7d = json!({
        "id": "vm-cx-inf-7d",
        "platform": "openai",
        "codex": {
            "extra": {
                "codex_primary_window_minutes": 300,
                "codex_primary_reset_at": reset_2h,
                "codex_secondary_reset_at": reset_4d
            }
        }
    });
    assert_eq!(
        super::super::quota::codex_weekly_reset_ms(&codex_inferred_7d, now),
        Some(now + 4.5 * 86_400_000.0)
    );
    let out_c = enrich_vm(&codex_inferred_7d, &i, "admin", now);
    assert_eq!(out_c["schedule_level"], json!(3));
}

#[test]
fn account_index_answers_exactly_what_the_account_scan_answers() {
    let probed = json!({ "last_probe": { "ok": true } });
    let seed = json!({});
    let row = |id: Value, vm: Value, email: Option<&str>, probe: &Value| {
        let mut a = json!({ "account_id": id, "vm_id": vm, "unified": probe });
        if let Some(e) = email {
            a["email"] = json!(e);
        }
        a
    };
    let accs = vec![
        row(json!("acct-seed"), json!("vm-1"), None, &seed),
        row(json!("vm-1"), Value::Null, None, &probed),
        row(json!("acct-1"), json!("vm-1"), Some("a@x"), &probed),
        row(json!("acct-1"), json!("vm-9"), Some("dup@x"), &probed),
        row(json!("vm-2"), json!("vm-x"), Some("b@x"), &probed),
        row(json!("acct-3"), Value::Null, None, &seed),
        row(json!(7), json!(7), Some("n@x"), &probed),
        row(json!("acct-4"), json!("vm-4"), Some("c@x"), &seed),
        row(json!("vm-4"), json!("vm-4"), Some("d@x"), &probed),
        row(json!("acct-5"), json!("vm-5"), Some("e@x"), &probed),
        row(json!("vm-5"), Value::Null, Some("f@x"), &probed),
    ];
    let vms = [
        json!({ "id": "vm-1" }),
        json!({ "id": "vm-1", "account_uuid": "acct-1" }),
        json!({ "id": "vm-1", "claude": { "account_uuid": "acct-1" } }),
        json!({ "id": "vm-1", "account_uuid": "acct-other" }),
        json!({ "id": "vm-2" }),
        json!({ "id": "vm-3", "account_uuid": "acct-3" }),
        json!({ "id": "vm-4" }),
        json!({ "id": "vm-4", "account_uuid": "acct-4" }),
        json!({ "id": "vm-5" }),
        json!({ "id": "vm-none", "account_uuid": "" }),
        json!({ "id": 7 }),
        json!({ "id": "vm-1", "account_uuid": 7 }),
        json!({}),
    ];
    let ix = AccountIndex::new(&accs);
    for vm in &vms {
        let scan = find_account(&accs, vm).map(|a| a as *const Value);
        let hit = ix.find(&accs, vm).map(|a| a as *const Value);
        assert_eq!(hit, scan, "vm {vm}");
    }
    assert_eq!(ix.find(&accs, &vms[3]), Some(&accs[2]));
    assert_eq!(ix.find(&accs, &vms[0]), Some(&accs[1]));
    assert_eq!(
        ix.find(&accs[..2], &vms[0]),
        find_account(&accs[..2], &vms[0])
    );
    let i = ListInputs {
        account_snapshot: Some(json!({ "accounts": accs.clone() })),
        ..Default::default()
    };
    let out = enrich_vm(
        &json!({ "id": "vm-2", "platform": "anthropic" }),
        &i,
        "admin",
        0.0,
    );
    assert!(i.account_index.get().is_some());
    assert_eq!(out["id"], "vm-2");
}
